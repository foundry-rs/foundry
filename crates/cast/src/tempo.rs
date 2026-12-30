//! Tempo transaction helpers used by Cast-facing commands.

use crate::tx::SenderKind;
use alloy_eips::Decodable2718;
use alloy_json_rpc::{RequestPacket, ResponsePacket, SerializedRequest};
use alloy_network::{Ethereum, Network, TransactionBuilder};
use alloy_primitives::{Address, B256, hex};
use alloy_provider::Provider;
use alloy_rpc_client::BuiltInConnectionString;
use alloy_rpc_types::BlockId;
use alloy_transport::{
    BoxTransport, TransportConnect, TransportError, TransportErrorKind, TransportFut,
};
use eyre::Result;
use foundry_cli::{
    json::print_json_success,
    opts::{EthereumOpts, TempoOpts},
    utils::{LoadConfig, get_chain},
};
use foundry_common::{
    FoundryTransactionBuilder,
    provider::{ProviderBuilder, RetryProvider, fee::fill_transaction_gas_fees},
    shell,
    tempo::{
        TempoAccountSigner,
        configurable_account::{ConfigurableAccountSigner, largest_quorum_spec},
        is_tempo_hardfork_active, maybe_print_fee_token, resolve_and_set_fee_token,
    },
};
use foundry_config::{Chain, Config, Eip1559FeeEstimatePreset};
use foundry_evm_networks::NetworkVariant;
use foundry_wallets::{WalletOpts, WalletSigner};
use serde::Deserialize;
use serde_json::Value;
use std::{
    str::FromStr,
    sync::{Arc, Mutex, PoisonError},
    task::{Context, Poll},
};
use tempo_alloy::{
    TempoNetwork,
    accounts::TempoAccountsWallet,
    chainspec::hardfork::TempoHardfork,
    rpc::{ConfigurableAccountSimulationSpec, TempoTransactionRequest},
    transport::{RelayConnector, SponsorshipMode},
};
use tempo_primitives::TempoTxEnvelope;

pub use foundry_common::tempo::TempoSponsor;

/// Loads the config for `opts` and builds a Tempo provider from it.
pub(crate) fn tempo_provider(
    opts: &impl LoadConfig,
) -> Result<(Config, RetryProvider<TempoNetwork>)> {
    let config = opts.load_config()?;
    let provider = ProviderBuilder::<TempoNetwork>::from_config(&config)?.build()?;
    Ok((config, provider))
}

/// Attaches the fee payment to a built transaction: the sponsor signature when a sponsor is
/// configured, otherwise the resolved fee token for `payer` (printing it when it was resolved).
pub(crate) async fn apply_fee_payment<N, P>(
    sponsor: Option<&TempoSponsor>,
    provider: Option<&P>,
    tx: &mut N::TransactionRequest,
    payer: Address,
) -> Result<()>
where
    N: Network,
    N::TransactionRequest: FoundryTransactionBuilder<N>,
    P: Provider<N>,
{
    if tx.gas_price().is_some() {
        eyre::ensure!(
            sponsor.is_none() && !tx.is_tempo_aa(),
            "Tempo transaction options cannot be combined with a legacy transaction"
        );
        return Ok(());
    }

    if sponsor.is_some() {
        maybe_attach_sponsor(sponsor, provider, tx, payer).await
    } else {
        resolve_and_print_fee_token(provider, tx, Some(payer)).await
    }
}

/// Resolves the sponsored fee token and attaches the sponsor signature preview for `payer` when a
/// sponsor is configured.
pub(crate) async fn maybe_attach_sponsor<N, P>(
    sponsor: Option<&TempoSponsor>,
    provider: Option<&P>,
    tx: &mut N::TransactionRequest,
    payer: Address,
) -> Result<()>
where
    N: Network,
    N::TransactionRequest: FoundryTransactionBuilder<N>,
    P: Provider<N>,
{
    if let Some(sponsor) = sponsor {
        let provider = provider.map(|p| p as &dyn Provider<N>);
        sponsor.resolve_and_set_fee_token(provider, tx).await?;
        sponsor.attach_and_print::<N>(tx, payer).await?;
    }
    Ok(())
}

/// Resolves and sets the fee token paid by `fee_payer`, printing it when it was resolved.
pub(crate) async fn resolve_and_print_fee_token<N, P>(
    provider: Option<&P>,
    tx: &mut N::TransactionRequest,
    fee_payer: Option<Address>,
) -> Result<()>
where
    N: Network,
    N::TransactionRequest: FoundryTransactionBuilder<N>,
    P: Provider<N>,
{
    let dyn_provider = provider.map(|p| p as &dyn Provider<N>);
    let fee_token = resolve_and_set_fee_token(dyn_provider, tx, fee_payer).await?;
    maybe_print_fee_token(provider, fee_token).await
}

/// Computes the sponsor hash of a built transaction, resolving the fee token for `fee_payer` first
/// when one is configured. Used by `--tempo.print-sponsor-hash`.
pub(crate) async fn sponsor_hash<N, P>(
    provider: Option<&P>,
    tx: &mut N::TransactionRequest,
    from: Address,
    fee_payer: Option<Address>,
) -> Result<B256>
where
    N: Network,
    N::TransactionRequest: FoundryTransactionBuilder<N>,
    P: Provider<N>,
{
    if fee_payer.is_some() {
        let provider = provider.map(|p| p as &dyn Provider<N>);
        resolve_and_set_fee_token(provider, tx, fee_payer).await?;
    }
    tx.compute_sponsor_hash(from)
        .ok_or_else(|| eyre::eyre!("This network does not support sponsored transactions"))
}

/// Prints a command result: the raw payload in JSON mode, the human rendering otherwise.
pub(crate) fn print_payload<F>(payload: Value, human: F) -> Result<()>
where
    F: FnOnce(&Value) -> Result<()>,
{
    if shell::is_json() { print_json_success(payload) } else { human(&payload) }
}

pub(crate) fn print_expires(expires_at: Option<u64>) -> Result<()> {
    if let Some(ts) = expires_at {
        sh_status!("Transaction expires at unix timestamp {ts}")?;
    }
    Ok(())
}

/// Resolves a command signer, preferring an explicitly selected Tempo session.
///
/// Session resolution is fail-closed: when `--tempo.session` or `TEMPO_SESSION_ID` is set, wallet
/// signer options are rejected by [`TempoOpts::session_signer_for_wallet`] instead of falling back
/// to a long-lived signer.
pub(crate) async fn resolve_session_or_wallet_signer(
    tempo: &TempoOpts,
    wallet: &WalletOpts,
    chain_id: u64,
) -> Result<(Option<WalletSigner>, Option<TempoAccountsWallet>)> {
    // `--from` may name the parent of a configurable or post-quantum access key, whose own access
    // key in the Tempo Accounts store must not sign instead.
    let mut store_wallet = wallet.clone();
    if tempo.configurable_access_key.is_some() || tempo.pq_key.is_some() {
        store_wallet.from = None;
    }
    let (signer, access_key) = match tempo.session_signer_for_wallet(wallet, chain_id)? {
        Some(session) => (None, Some(session.access_key)),
        None => foundry_common::tempo::maybe_signer(&store_wallet, Some(chain_id)).await?,
    };
    ensure_access_key_sender(wallet.from, access_key.as_ref())?;
    Ok((signer, access_key))
}

pub(crate) fn ensure_session_not_browser(tempo: &TempoOpts, browser: bool) -> Result<()> {
    if browser && tempo.session_id()?.is_some() {
        eyre::bail!("--tempo.session/TEMPO_SESSION_ID cannot be combined with --browser");
    }
    Ok(())
}

/// Fails with `message` unless `hardfork` is active on the RPC.
pub(crate) async fn require_hardfork<P: Provider<TempoNetwork>>(
    provider: &P,
    hardfork: TempoHardfork,
    message: &str,
) -> Result<()> {
    eyre::ensure!(is_tempo_hardfork_active(provider, hardfork).await?, "{message}");
    Ok(())
}

/// Fails early with `requirement` when a Tempo precompile is not active yet: a pre-fork call
/// would succeed as a silent no-op instead of reverting. Prefers the hardfork query and falls
/// back to checking the precompile's code when the RPC lacks the method.
pub(crate) async fn ensure_tempo_precompile_active<P: Provider<TempoNetwork>>(
    provider: &P,
    hardfork: TempoHardfork,
    precompile: Address,
    requirement: &str,
) -> Result<()> {
    let active = match is_tempo_hardfork_active(provider, hardfork).await {
        Ok(active) => active,
        Err(_) => !provider.get_code_at(precompile).await?.is_empty(),
    };
    eyre::ensure!(active, "{requirement}");
    Ok(())
}

/// Connector for reusing an already-configured RPC transport.
///
/// This preserves Foundry transport behavior such as MPP payment handling when a sponsor relay is
/// layered over the default RPC.
#[derive(Clone, Debug)]
pub(crate) struct ExistingTransportConnector {
    transport: BoxTransport,
    is_local: bool,
}

impl TransportConnect for ExistingTransportConnector {
    fn is_local(&self) -> bool {
        self.is_local
    }

    async fn get_transport(&self) -> Result<BoxTransport, TransportError> {
        Ok(self.transport.clone())
    }
}

/// Connector routing sponsored transaction submissions through a sponsor relay.
pub(crate) type SponsorRelayConnector =
    RelayConnector<ExistingTransportConnector, BuiltInConnectionString>;

/// Connects to the sponsor relay at `sponsor_url`, which signs transactions submitted through it
/// as their fee payer before they are broadcast through `provider`'s transport.
///
/// With `fee_token_guard`, a transaction the relay signed with another fee token than the guard
/// expects is not broadcast: the submission fails and the guard records the relay's fee token.
pub(crate) fn sponsor_relay_connector<N: Network>(
    provider: &impl Provider<N>,
    sponsor_url: &str,
    fee_token_guard: Option<RelayFeeTokenGuard>,
) -> Result<SponsorRelayConnector> {
    let mut transport = provider.client().transport().clone();
    if let Some(guard) = fee_token_guard {
        transport = BoxTransport::new(RelayFeeTokenCheck { inner: transport, guard });
    }
    let default = ExistingTransportConnector { transport, is_local: provider.client().is_local() };
    let relay = BuiltInConnectionString::from_str(sponsor_url)?;
    Ok(RelayConnector::with_config(default, relay, SponsorshipMode::SignOnly, false))
}

/// Requires a sponsor relay to sign a transaction with the fee token its gas was estimated for.
///
/// The fee token is part of the estimated execution: the node resolves and reads it before the
/// calls run, which warms storage the calls may touch too, so a transaction the relay pays for
/// with another token can run out of gas.
#[derive(Clone, Debug)]
pub(crate) struct RelayFeeTokenGuard {
    estimated: Address,
    refused: Arc<Mutex<Option<Option<Address>>>>,
}

impl RelayFeeTokenGuard {
    /// Expects the relay to sign with `estimated`, the fee token the gas was estimated for.
    pub(crate) fn new(estimated: Address) -> Self {
        Self { estimated, refused: Default::default() }
    }

    /// Returns the fee token the gas was estimated for.
    pub(crate) const fn estimated(&self) -> Address {
        self.estimated
    }

    /// Returns the fee token of a relay-signed transaction that was not broadcast, if any.
    pub(crate) fn refused_fee_token(&self) -> Option<Option<Address>> {
        *self.refused.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// Transport below a sponsor relay that broadcasts only the transactions a
/// [`RelayFeeTokenGuard`] accepts.
#[derive(Clone, Debug)]
struct RelayFeeTokenCheck {
    inner: BoxTransport,
    guard: RelayFeeTokenGuard,
}

impl tower::Service<RequestPacket> for RelayFeeTokenCheck {
    type Response = ResponsePacket;
    type Error = TransportError;
    type Future = TransportFut<'static>;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        self.inner.poll_ready(cx)
    }

    fn call(&mut self, request: RequestPacket) -> Self::Future {
        if let RequestPacket::Single(request) = &request
            && let Some(fee_token) = submitted_tempo_fee_token(request)
            && fee_token != Some(self.guard.estimated)
        {
            *self.guard.refused.lock().unwrap_or_else(PoisonError::into_inner) = Some(fee_token);
            return Box::pin(async {
                Err(TransportErrorKind::custom_str(
                    "the sponsor relay signed with another fee token than the gas was estimated for",
                ))
            });
        }
        self.inner.call(request)
    }
}

/// Returns the fee token of the Tempo AA transaction `request` submits, or `None` when it submits
/// none.
fn submitted_tempo_fee_token(request: &SerializedRequest) -> Option<Option<Address>> {
    #[derive(Deserialize)]
    struct SendRawTransaction<'a> {
        #[serde(borrow)]
        params: [&'a str; 1],
    }

    if !matches!(request.method(), "eth_sendRawTransaction" | "eth_sendRawTransactionSync") {
        return None;
    }
    let SendRawTransaction { params: [raw_tx] } =
        serde_json::from_str(request.serialized().get()).ok()?;
    let raw_tx = hex::decode(raw_tx).ok()?;
    match TempoTxEnvelope::decode_2718(&mut raw_tx.as_slice()).ok()? {
        TempoTxEnvelope::AA(tx) => Some(tx.tx().fee_token),
        _ => None,
    }
}

/// Resolves the transaction network and any configured signer without letting an unrelated Tempo
/// Accounts store change ordinary Ethereum commands.
///
/// Explicit signer options are resolved with `from` cleared so the store fallback is not consulted.
/// The fallback is only enabled after selecting Tempo from transaction options, configuration,
/// or the RPC (see [`resolve_sender_network`]).
///
/// Also returns the chain when it is configured or was read from the RPC, so that callers do not
/// request it again.
pub(crate) async fn resolve_transaction_network_and_signer(
    tempo: &TempoOpts,
    eth: &EthereumOpts,
) -> Result<(NetworkVariant, Option<Chain>, Option<WalletSigner>, Option<TempoAccountsWallet>)> {
    let config = eth.load_config()?;
    resolve_transaction_network_and_signer_with_config(tempo, eth, &config).await
}

/// Resolves the transaction network and signer using an already loaded configuration.
pub(crate) async fn resolve_transaction_network_and_signer_with_config(
    tempo: &TempoOpts,
    eth: &EthereumOpts,
    config: &Config,
) -> Result<(NetworkVariant, Option<Chain>, Option<WalletSigner>, Option<TempoAccountsWallet>)> {
    let has_session = tempo.session_id()?.is_some();
    let requires_tempo = tempo.is_tempo() || has_session;
    foundry_cli::utils::validate_tempo_network(config, requires_tempo)?;
    if has_session {
        return Ok((NetworkVariant::Tempo, config.chain, None, None));
    }

    let mut explicit_wallet = eth.wallet.clone();
    explicit_wallet.from = None;
    let (signer, access_key) = foundry_common::tempo::maybe_signer(&explicit_wallet, None).await?;
    let (network, chain) =
        resolve_sender_network(config, requires_tempo || access_key.is_some(), tempo, &eth.wallet)
            .await?;
    ensure_access_key_sender(eth.wallet.from, access_key.as_ref())?;
    // `--from` may name the parent of a configurable or post-quantum access key, which signs
    // instead of its keys.
    if !network.is_tempo()
        || signer.is_some()
        || access_key.is_some()
        || eth.wallet.from.is_none()
        || tempo.configurable_access_key.is_some()
        || tempo.pq_key.is_some()
    {
        return Ok((network, chain, signer, access_key));
    }

    // Only consult the Accounts store after selecting Tempo.
    let provider = ProviderBuilder::<Ethereum>::from_config(config)?.build()?;
    let chain = get_chain(chain, &provider).await?;
    let (signer, access_key) =
        foundry_common::tempo::maybe_signer(&eth.wallet, Some(chain.id())).await?;
    if let Some(access_key) = &access_key {
        let from = eth.wallet.from.expect("checked above");
        eyre::ensure!(
            access_key.account() == from,
            "sender {from} does not match active Tempo account {}",
            access_key.account()
        );
    }
    Ok((network, Some(chain), signer, access_key))
}

/// Resolves the network and chain like
/// [`foundry_cli::utils::resolve_transaction_network_and_chain`], for a transaction sent from
/// `wallet`, whose keystore may be linked to a configurable account on a Tempo node that its chain
/// ID does not identify (see [`TempoOpts::linked_account_on_tempo`]).
pub(crate) async fn resolve_sender_network(
    config: &Config,
    requires_tempo: bool,
    tempo: &TempoOpts,
    wallet: &WalletOpts,
) -> Result<(NetworkVariant, Option<Chain>)> {
    let (network, chain) =
        foundry_cli::utils::resolve_transaction_network_and_chain(config, requires_tempo).await?;
    if network == NetworkVariant::Ethereum
        && let Some(id) = chain
        && tempo.linked_account_on_tempo(config, wallet, id).await?
    {
        return Ok((NetworkVariant::Tempo, chain));
    }
    Ok((network, chain))
}

/// How a Cast command tells the owners of a configurable account that are not local how to sign.
const CAST_OWNERS_HINT: &str = "Pass the other owner keys with --tempo.owner, or have each owner \
     sign the digest from `cast mktx --raw-unsigned --tempo.digest` with \
     `cast wallet sign --no-hash` and combine the signatures with `cast wallet assemble`.";

/// How a Cast command tells the owners of a configurable account that are not local how to sign
/// when its signature cannot be assembled from signatures made elsewhere: for a configurable
/// access key's keychain signature, and for zone commands.
pub(crate) const CAST_LOCAL_OWNERS_HINT: &str =
    "Pass the other owner keys with --tempo.owner, or keep them in the Tempo Accounts store.";

/// Fails when Tempo configurable account options or a post-quantum key are given to a transaction
/// signed by `signer`, such as `--unlocked`, which cannot sign for the account.
pub(crate) fn ensure_no_account_signer(tempo: &TempoOpts, signer: &str) -> Result<()> {
    eyre::ensure!(
        !tempo.has_configurable_account_options(),
        "Tempo configurable accounts cannot be combined with {signer}"
    );
    eyre::ensure!(tempo.pq_key.is_none(), "--tempo.pq-key cannot be combined with {signer}");
    Ok(())
}

/// Selects the `keyId` of an access-key transaction. One signed externally, such as by the node or
/// not at all, keeps the account's first unscoped key, which it requires. Otherwise that key is
/// only a default; without one, wallet preparation selects a key from the encoded calls.
pub(crate) fn set_access_key_id(
    tempo: &mut TempoOpts,
    access_key: Option<&TempoAccountsWallet>,
    externally_signed: bool,
) -> Result<()> {
    if let Some(access_key) = access_key {
        if externally_signed {
            tempo.key_id = Some(access_key.key_id()?);
        } else if tempo.key_id.is_none() {
            tempo.key_id = access_key.key_id().ok();
        }
    }
    Ok(())
}

/// Fails when `--tempo.pq-key` is given to `command`, which only signs with a wallet.
pub(crate) fn ensure_no_pq_key(tempo: &TempoOpts, command: &str) -> Result<()> {
    eyre::ensure!(tempo.pq_key.is_none(), "--tempo.pq-key is not supported by {command}");
    Ok(())
}

/// Fails when `--tempo.configurable-account` names another sender than `--from`, as `cast send`
/// does.
pub(crate) fn ensure_configurable_account_is_from(
    tempo: &TempoOpts,
    from: Option<Address>,
) -> Result<()> {
    if let (Some(account), Some(from)) = (tempo.configurable.account, from) {
        eyre::ensure!(
            account == from,
            "--tempo.configurable-account {account} does not match the sender {from}"
        );
    }
    Ok(())
}

/// Returns whether Tempo configurable account senders can be detected: on a Tempo network, and
/// not in `--curl` mode, whose transport answers with placeholders. Fails when configurable
/// account options are given where they cannot be.
fn configurable_accounts_supported<N: Network>(tempo: &TempoOpts, config: &Config) -> Result<bool>
where
    N::TransactionRequest: FoundryTransactionBuilder<N>,
{
    // Only Tempo requests carry a fee token.
    let is_tempo = N::TransactionRequest::default().supports_fee_token();
    tempo.configurable_accounts_supported(is_tempo, config.eth_rpc_curl)
}

/// Resolves a Tempo sender that a wallet cannot sign for: the `--tempo.pq-key` signer, or a
/// detected configurable account with its local owners, taking `signer` when it is one of them.
///
/// A configurable account sender is `--tempo.configurable-account`, `--from`, the account linked to
/// the signer's keystore when T14 is active, or the signer's address. Detection only runs on Tempo,
/// and not in `--curl` mode, whose transport answers with placeholders.
pub(crate) async fn resolve_account_signer<N: Network>(
    tempo: &TempoOpts,
    config: &Config,
    wallet: &WalletOpts,
    signer: &mut Option<WalletSigner>,
) -> Result<Option<TempoAccountSigner>>
where
    N::TransactionRequest: FoundryTransactionBuilder<N>,
{
    if let Some(signer) = tempo.pq_account_signer(config, wallet).await? {
        let sender = signer.sender();
        match signer.access_key() {
            None => sh_status!("Sending from post-quantum key {sender}")?,
            Some(key) => sh_status!("Sending as {sender} with post-quantum access key {key}")?,
        }
        return Ok(Some(signer.into()));
    }
    if !configurable_accounts_supported::<N>(tempo, config)? {
        return Ok(None);
    }
    let hint = if tempo.configurable_access_key.is_some() {
        CAST_LOCAL_OWNERS_HINT
    } else {
        CAST_OWNERS_HINT
    };
    let account = tempo.configurable_account_signer(config, wallet, signer, hint).await?;
    if let Some(account) = &account {
        if account.sender() == account.account() {
            sh_status!("Sending as Tempo configurable account {}", account.account())?;
        } else {
            sh_status!(
                "Sending as {} with Tempo configurable access key {}",
                account.sender(),
                account.account()
            )?;
        }
    }
    Ok(account.map(Into::into))
}

/// Returns the Tempo configurable account that sends for `sender`, which is `sender` itself or the
/// account linked to its keystore, with the owner quorum that gas estimation models: the local
/// owners when they reach the threshold, as `cast send` signs, otherwise the largest quorum
/// ([`largest_quorum_spec`]). `signer` is the wallet signer the sender already resolved,
/// and the account's configuration is read at `block`, where the estimate runs.
pub(crate) async fn configurable_account_simulation<N: Network>(
    tempo: &TempoOpts,
    config: &Config,
    wallet: &WalletOpts,
    sender: Address,
    signer: Option<Arc<WalletSigner>>,
    block: BlockId,
) -> Result<Option<(Address, ConfigurableAccountSimulationSpec)>>
where
    N::TransactionRequest: FoundryTransactionBuilder<N>,
{
    if !configurable_accounts_supported::<N>(tempo, config)? {
        return Ok(None);
    }
    let provider = ProviderBuilder::<TempoNetwork>::from_config(config)?.build()?;
    // The sender resolves the signer unless `--from` names it, so that a keystore or hardware
    // wallet is unlocked once.
    let signer = match signer {
        Some(signer) => Some(signer),
        None if wallet.from.is_some() => {
            let mut explicit_wallet = wallet.clone();
            explicit_wallet.from = None;
            explicit_wallet.maybe_signer().await?.0.map(Arc::new)
        }
        None => None,
    };
    let signers = signer.into_iter().collect::<Vec<_>>();
    // A sender that is the linked keystore's own key was not named with `--from`.
    let linked = tempo.configurable.linked_account(wallet)?;
    let from = if tempo.configurable_access_key.is_some() {
        // A configurable access key signs for the account `--from` names, never for its owner.
        wallet.from
    } else {
        (!linked.is_some_and(|(_, owner)| owner == sender)).then_some(sender)
    };
    let Some((account, config, keys)) =
        tempo.configurable_account_owners(&provider, from, linked, &signers, block).await?
    else {
        return Ok(None);
    };
    let spec = match ConfigurableAccountSigner::new(account, config.clone(), keys, "") {
        Ok(signer) => signer.simulation_spec(),
        Err(_) => largest_quorum_spec(&provider, account, &config).await,
    };
    Ok(Some((account, spec)))
}

/// Returns the sender of a read-only request (`cast call`, `cast access-list`) from `sender`, as
/// `cast send` sends it: the configurable account `--tempo.configurable-account` names, or the one
/// linked to the keystore of the sender's key once T14 is active. With
/// `--tempo.configurable-access-key`, `sender` is the account it signs for and stays. With
/// `--tempo.pq-key`, it is the key's account or the one it signs for.
pub(crate) async fn read_only_configurable_account_sender<N: Network>(
    tempo: &TempoOpts,
    config: &Config,
    wallet: &WalletOpts,
    sender: SenderKind<'static>,
    is_browser: bool,
    block: BlockId,
) -> Result<SenderKind<'static>>
where
    N::TransactionRequest: FoundryTransactionBuilder<N>,
{
    // `--curl` stops at the lookup's first request, and these senders are not the account.
    if is_browser || config.eth_rpc_curl || wallet.tempo_access_key.is_some() {
        ensure_no_account_signer(tempo, "--browser, --curl or a Tempo access key")?;
        return Ok(sender);
    }
    if let Some(signer) = tempo.pq_account_signer(config, wallet).await? {
        return Ok(signer.sender().into());
    }
    ensure_configurable_account_is_from(tempo, wallet.from)?;
    // Other networks have no configurable accounts, so they never read the keystore's link.
    if !configurable_accounts_supported::<N>(tempo, config)? {
        return Ok(sender);
    }
    // Only these change the sender, so other senders cost no lookup.
    let linked = tempo
        .configurable
        .linked_account(wallet)?
        .is_some_and(|(_, owner)| owner == sender.address());
    if !linked && !tempo.has_configurable_account_options() {
        return Ok(sender);
    }
    let address = tempo.configurable.account.unwrap_or_else(|| sender.address());
    // Share the resolved signer with the lookup, so that a keystore is unlocked once.
    let (sender, signer) = match sender {
        SenderKind::OwnedSigner(signer) => (None, Some(Arc::new(*signer))),
        sender => (Some(sender), None),
    };
    let simulation =
        configurable_account_simulation::<N>(tempo, config, wallet, address, signer.clone(), block)
            .await?;
    if let Some((account, _)) = simulation
        && tempo.configurable_access_key.is_none()
    {
        return Ok(account.into());
    }
    Ok(match sender {
        Some(sender) => sender,
        None => Arc::into_inner(signer.expect("an owned signer"))
            .expect("the lookup releases the signer")
            .into(),
    })
}

/// Fills a Tempo transaction request that was built outside [`crate::tx::CastTxBuilder`] before
/// access-key signing.
pub(crate) async fn fill_access_key_transaction<P>(
    provider: &P,
    tx: &mut TempoTransactionRequest,
    access_key: &TempoAccountsWallet,
    chain: Chain,
    eip1559_fee_estimate: Eip1559FeeEstimatePreset,
) -> Result<TempoAccountsWallet>
where
    P: Provider<TempoNetwork>,
{
    tx.set_chain_id(chain.id());
    let prepared = access_key.prepare_request(provider, tx).await?;

    if tx.nonce().is_none() {
        tx.set_nonce(provider.get_transaction_count(prepared.account()).await?);
    }
    fill_transaction_gas_fees(provider, tx, chain.is_legacy(), false, eip1559_fee_estimate, false)
        .await?;
    if tx.gas_limit().is_none() {
        tx.set_gas_limit(provider.estimate_gas(tx.clone()).await?);
    }

    Ok(prepared)
}

/// Rejects a `--from` sender that is not the account of the Tempo access key signing for it.
fn ensure_access_key_sender(
    from: Option<Address>,
    access_key: Option<&TempoAccountsWallet>,
) -> Result<()> {
    if let (Some(from), Some(access_key)) = (from, access_key) {
        eyre::ensure!(
            access_key.account() == from,
            "sender {from} does not match Tempo account {}",
            access_key.account()
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy_provider::{ProviderBuilder as AlloyProviderBuilder, mock::Asserter};
    use alloy_rpc_client::RpcClient;

    #[tokio::test]
    async fn legacy_fee_payment_skips_stored_token_and_rejects_tempo_fields() {
        let asserter = Asserter::new();
        let provider =
            AlloyProviderBuilder::new().network::<TempoNetwork>().connect_mocked_client(asserter);
        let payer = Address::repeat_byte(0x11);
        let mut tx = TempoTransactionRequest::default();
        tx.set_gas_price(1);

        apply_fee_payment(None, Some(&provider), &mut tx, payer).await.unwrap();
        assert!(tx.fee_token().is_none());

        tx.set_fee_token(Address::repeat_byte(0x22));
        assert_eq!(
            apply_fee_payment(None, Some(&provider), &mut tx, payer).await.unwrap_err().to_string(),
            "Tempo transaction options cannot be combined with a legacy transaction"
        );
    }

    #[tokio::test]
    async fn sponsor_relay_reuses_existing_default_transport() {
        let asserter = Asserter::new();
        asserter.push_success(&alloy_primitives::U64::from(42));
        let provider = AlloyProviderBuilder::new().connect_mocked_client(asserter);
        let connector =
            sponsor_relay_connector(&provider, "http://127.0.0.1:1", None).expect("valid relay");
        let transport = connector.get_transport().await.expect("relay transport");
        let client = RpcClient::builder().transport(transport, true);
        let relayed = AlloyProviderBuilder::new().connect_client(client);

        assert_eq!(relayed.get_block_number().await.unwrap(), 42);
    }
}
