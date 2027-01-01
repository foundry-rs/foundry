//! Foundry policy for the canonical MPP Alloy HTTP transport.

use crate::provider::runtime_transport::http_error_status;
use alloy_chains::Chain;
use alloy_json_rpc::{RequestPacket, ResponsePacket, RpcError};
use alloy_primitives::{Address, U256};
use alloy_provider::Provider;
use alloy_sol_types::SolCall;
use alloy_transport::{TransportError, TransportErrorKind, TransportFut};
use alloy_transport_mpp::{MppHttpTransport, MppWsConnect};
use mpp::{
    MppError, PaymentErrorDetails,
    client::{
        PaymentContext, PaymentProvider, TempoAccountsProvider, channel_ops,
        tempo::{
            TempoClientError,
            autoswap::{AutoswapConfig, DEFAULT_SLIPPAGE_BPS},
            session::store::{SqliteChannelStore, SqliteChannelStoreOptions},
        },
    },
    protocol::{
        core::{PaymentChallenge, PaymentCredential},
        intents::{ChargeRequest, SessionRequest},
        methods::tempo::{
            TempoChargeExt, TempoSessionExt, Transfer, get_transfers,
            machine_token::{self, IMachineTokenSwapper, MACH},
            network::TempoNetwork as TempoChain,
        },
    },
    tempo_alloy::{TempoNetwork, accounts::TempoAccountsWallet},
};
use std::{
    cell::Cell,
    collections::{HashMap, HashSet},
    env, fmt, fs, io,
    io::IsTerminal,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    task,
    time::{SystemTime, UNIX_EPOCH},
};
use tempo_alloy::{
    accounts::TempoAccountsStore,
    contracts::precompiles::{ITIP20, ITIP20ChannelReserve, TIP20_CHANNEL_RESERVE_ADDRESS},
    provider::TempoProviderExt,
};
use tower::Service;
use url::Url;

alloy_sol_types::sol! {
    /// The escrow that mpp opens a legacy (pre-TIP-1034) session channel on.
    interface ILegacyEscrow {
        function open(
            address payee,
            address token,
            uint128 deposit,
            bytes32 salt,
            address authorizedSigner
        ) external;
    }
}

/// Keep high-fanout fork database reads from overwhelming paid RPC endpoints.
const MAX_CONCURRENT_MPP_HTTP_REQUESTS: usize = 4;

/// Open a channel with 0.02 tokens when the server does not suggest a deposit.
const DEFAULT_MPP_SESSION_DEPOSIT: u128 = 20_000;

/// Never let a paid RPC reserve more than one six-decimal token automatically.
const MAX_MPP_SESSION_DEPOSIT: u128 = 1_000_000;

/// Per-process serialization of 402 logins, so concurrent requests run one login, not one each.
static LOGIN_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

tokio::task_local! {
    /// Whether the current request sent a payment that the server did not refuse. Concurrent
    /// requests share one provider, and mpp pays in the future of the request.
    static PAID: Cell<bool>;
}

/// The MPP transport used by Foundry's runtime transport builder.
#[derive(Clone, Debug)]
pub struct LazyMppHttpTransport(MppHttpTransport<LazyAccountsProvider>);

impl LazyMppHttpTransport {
    /// Create a transport that opens Tempo Accounts only after a paid challenge. Without
    /// `payments`, or over plain HTTP, 402 challenges are never paid and no funding flow is
    /// started.
    pub fn lazy(
        client: reqwest::Client,
        url: Url,
        headers: reqwest::header::HeaderMap,
        payments: bool,
    ) -> Self {
        let provider =
            LazyAccountsProvider::new(url.to_string(), payments && url.scheme() == "https");
        Self(
            MppHttpTransport::new(client, url, provider.clone())
                .with_headers(with_accept_payment(headers, &provider))
                .with_max_concurrent_requests(MAX_CONCURRENT_MPP_HTTP_REQUESTS),
        )
    }

    /// Return the underlying HTTP client.
    pub const fn client(&self) -> &reqwest::Client {
        self.0.client()
    }
}

impl Service<RequestPacket> for LazyMppHttpTransport {
    type Response = ResponsePacket;
    type Error = TransportError;
    type Future = TransportFut<'static>;

    fn poll_ready(&mut self, cx: &mut task::Context<'_>) -> task::Poll<Result<(), Self::Error>> {
        self.0.poll_ready(cx)
    }

    fn call(&mut self, request: RequestPacket) -> Self::Future {
        let mut transport = self.0.clone();
        let provider = self.0.payment_provider().clone();
        Box::pin(PAID.scope(Cell::new(false), async move {
            match transport.call(request).await {
                // The server may have accepted the payment, and a retry would pay again.
                Err(error)
                    if PAID.with(Cell::get)
                        && http_error_status(&error).is_some_and(|status| status >= 500) =>
                {
                    Err(TransportErrorKind::non_retryable(PaymentOutcomeUnknown(error)))
                }
                Err(error) => {
                    let Some(problem) = insufficient_balance_details(&error).filter(|problem| {
                        provider.payments && problem.problem_type.ends_with("/insufficient-balance")
                    }) else {
                        return Err(error);
                    };
                    let context = provider.take_funding_context(problem.challenge_id.as_deref());
                    Err(with_transport_funding_help(error, &context))
                }
                result => result,
            }
        }))
    }
}

/// A server error in answer to a request that carried a payment.
#[derive(Debug, thiserror::Error)]
#[error("payment outcome unknown: the paid request returned {0}")]
struct PaymentOutcomeUnknown(#[source] TransportError);

/// Whether failing over to another endpoint could pay for the same request twice.
pub(in crate::provider) fn is_payment_outcome_unknown(error: &TransportError) -> bool {
    matches!(error.as_transport_err(), Some(TransportErrorKind::NonRetryable(source))
        if source.is::<PaymentOutcomeUnknown>())
}

/// Build the canonical MPP WebSocket connector with Foundry's lazy Accounts
/// provider. Without `payments`, or over plain `ws`, a challenge closes the connection without
/// paying.
pub(crate) fn lazy_mpp_ws_connect(url: &Url, payments: bool) -> MppWsConnect<LazyAccountsProvider> {
    let mut origin = url.clone();
    let http_scheme = match origin.scheme() {
        "ws" => Some("http"),
        "wss" => Some("https"),
        _ => None,
    };
    if let Some(http_scheme) = http_scheme {
        let _ = origin.set_scheme(http_scheme);
    }
    MppWsConnect::new(
        url.to_string(),
        LazyAccountsProvider::new(origin.to_string(), payments && url.scheme() == "wss"),
    )
}

/// Lazily resolves a chain-bound MPP Charge provider from Tempo Accounts.
///
/// HTTP payment mechanics live in `alloy-transport-mpp`; this wrapper contains
/// only Foundry CLI policy: account-store discovery, optional interactive login
/// and funding, and session channel configuration.
#[derive(Clone)]
pub struct LazyAccountsProvider {
    /// Providers by the key that pays through them.
    inner: Arc<Mutex<HashMap<PaymentKey, TempoAccountsProvider>>>,
    funding_by_challenge: Arc<Mutex<HashMap<String, FundingContext>>>,
    /// The provider that paid each challenge, so its commit or rollback reaches that provider even
    /// after a newer key would be selected.
    paid_by_challenge: Arc<Mutex<HashMap<String, TempoAccountsProvider>>>,
    origin: String,
    /// Whether 402 challenges from `origin` may be paid.
    payments: bool,
}

impl fmt::Debug for LazyAccountsProvider {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LazyAccountsProvider")
            .field("origin", &redacted_url(&self.origin))
            .finish_non_exhaustive()
    }
}

impl LazyAccountsProvider {
    /// Create a provider for payments requested by `origin`. Without `payments`, 402 challenges
    /// are never paid.
    pub fn new(origin: String, payments: bool) -> Self {
        Self {
            inner: Arc::new(Mutex::new(HashMap::new())),
            funding_by_challenge: Arc::new(Mutex::new(HashMap::new())),
            paid_by_challenge: Arc::new(Mutex::new(HashMap::new())),
            origin,
            payments,
        }
    }

    /// The provider that pays `challenge`, pinned to the key that [`payment_key`] selects for it
    /// when no account holds MACH.
    fn resolve(&self, challenge: &PaymentChallenge) -> Result<TempoAccountsProvider, MppError> {
        let store = crate::tempo::try_open_tempo_accounts_store()
            .map_err(|error| MppError::InvalidConfig(error.to_string()))?;
        let key = match &store {
            Some(store) => payment_key(store, challenge, &|_| false, &HashSet::new())?,
            None => None,
        };
        let (Some(store), Some((key, _))) = (&store, key) else {
            return Err(no_payment_key(challenge, None));
        };
        self.provider_for(store, key)
    }

    /// The key that pays `challenge` and its provider, from a key that may make the calls mpp
    /// will send: when an account holds the MACH that a charge's machine-token route spends, mpp
    /// pays through the MACH swapper, which a key needs scopes for. A key of `refused` never pays,
    /// and a limited key that the chain shows spent or revoked joins it, with `refusal` saying
    /// why, before the next key is selected.
    async fn resolve_for_payment(
        &self,
        challenge: &PaymentChallenge,
        refused: &mut HashSet<PaymentKey>,
        refusal: &mut Option<String>,
    ) -> Result<Option<(PaymentKey, TempoAccountsProvider)>, MppError> {
        let store = crate::tempo::try_open_tempo_accounts_store()
            .map_err(|error| MppError::InvalidConfig(error.to_string()))?;
        loop {
            let key = match (&store, mach_route(challenge)) {
                (Some(store), Some(route)) => {
                    // mpp decides on the route from the chain's own RPC, as Foundry sets no other.
                    let url = default_rpc_url(route.chain_id)?;
                    let rpc = alloy_provider::ProviderBuilder::<_, _, TempoNetwork>::default()
                        .connect_http(url);
                    mach_payment_key(store, challenge, &route, &rpc, refused).await?
                }
                (Some(store), None) => payment_key(store, challenge, &|_| false, refused)?,
                (None, _) => None,
            };
            let (Some(store), Some((key, limited))) = (&store, key) else {
                return Ok(None);
            };
            let (account, chain_id, key_address) = key;
            let provider = self.provider_for(store, key)?;
            if let Some((token, amount)) = limited {
                let url = match provider.rpc_url() {
                    Some(url) => url.clone(),
                    None => default_rpc_url(chain_id)?,
                };
                let rpc =
                    alloy_provider::ProviderBuilder::<_, _, tempo_alloy::TempoNetwork>::default()
                        .connect_http(url);
                let read_failed = |error: &dyn fmt::Display| {
                    MppError::Http(format!(
                        "failed to read the spending limit of Tempo access key {key_address} on \
                         {token}: {error}"
                    ))
                };
                let (remaining, _) =
                    match crate::tempo::remaining_limit(&rpc, account, key_address, token, true)
                        .await
                    {
                        Ok(limit) => limit,
                        Err(error) => {
                            crate::tempo::remaining_limit(&rpc, account, key_address, token, false)
                                .await
                                .map_err(|_| read_failed(&error))?
                        }
                    };
                if remaining < amount {
                    let info = rpc
                        .get_keychain_key(account, key_address)
                        .await
                        .map_err(|error| read_failed(&error))?;
                    let why = if info.isRevoked {
                        Some(format!("Tempo access key {key_address} was revoked"))
                    } else {
                        (!info.keyId.is_zero() && info.enforceLimits).then(|| {
                            format!(
                                "Tempo access key {key_address} has {remaining} of {token} left \
                                 to spend, but this payment needs {amount}"
                            )
                        })
                    };
                    if let Some(why) = why {
                        *refusal = Some(why);
                        refused.insert(key);
                        continue;
                    }
                }
            }
            return Ok(Some((key, provider)));
        }
    }

    /// Pays `challenge` with `pay` from the key that [`Self::resolve_for_payment`] selects. A key
    /// that mpp finds spent while it estimates the payment, before it signs anything, is refused,
    /// and the next key pays.
    async fn pay_from_store<F: Future<Output = Result<PaymentCredential, MppError>>>(
        &self,
        challenge: &PaymentChallenge,
        pay: impl Fn(TempoAccountsProvider) -> F,
    ) -> Result<PaymentCredential, MppError> {
        let mut refused = HashSet::new();
        let mut refusal = None;
        loop {
            let Some((key, provider)) =
                self.resolve_for_payment(challenge, &mut refused, &mut refusal).await?
            else {
                return Err(no_payment_key(challenge, refusal.as_deref()));
            };
            let funding = self.funding_context(challenge, Some(key.0));
            insert_bounded(&self.paid_by_challenge, &challenge.id, provider.clone());
            match pay(provider).await {
                Err(MppError::Tempo(TempoClientError::SpendingLimitExceeded { .. })) => {
                    refused.insert(key);
                    refusal =
                        Some(format!("Tempo access key {} has used up its spending limit", key.2));
                }
                result => {
                    // Payments outside a request of the transport have no flag to set.
                    if result.is_ok() {
                        let _ = PAID.try_with(|paid| paid.set(true));
                    }
                    return result.map_err(|error| with_payment_help(error, &funding));
                }
            }
        }
    }

    /// The provider that pays from `key` of `store`, built once per key.
    fn provider_for(
        &self,
        accounts_store: &TempoAccountsStore,
        key: PaymentKey,
    ) -> Result<TempoAccountsProvider, MppError> {
        let mut providers = lock_map(&self.inner);
        if let Some(provider) = providers.get(&key) {
            return Ok(provider.clone());
        }

        let (account, chain_id, key_address) = key;
        // A wallet pinned to the key signs sessions and proofs with it, which Tempo Accounts would
        // not select for them, and pays from its account.
        let wallet = TempoAccountsWallet::from_store(accounts_store.path())
            .and_then(|wallet| wallet.access_key(account, chain_id, key_address))
            .map(TempoAccountsWallet::from_access_key)
            .map_err(|error| {
                MppError::InvalidConfig(format!(
                    "failed to load Tempo access key {key_address}: {error}"
                ))
            })?;
        let mut provider = TempoAccountsProvider::new(wallet).with_expected_chain_id(chain_id);
        let request_url =
            Url::parse(&self.origin).map_err(|error| MppError::InvalidConfig(error.to_string()))?;
        let store = SqliteChannelStore::open(SqliteChannelStoreOptions {
            namespace: request_url.origin().ascii_serialization(),
            // Beside Foundry's key store, whose keys opened the channels.
            path: Some(accounts_store.path().with_file_name(crate::tempo::CHANNELS_FILE)),
            request_url: Some(redacted_url(&self.origin)),
        })
        .map_err(|error| {
            MppError::InvalidConfig(format!("failed to open Tempo channel store: {error}"))
        })?;
        provider = provider
            .with_autoswap(
                AutoswapConfig::new(crate::tempo::PATH_USD_ADDRESS, DEFAULT_SLIPPAGE_BPS)
                    .with_fallback(false),
            )
            // Without a swap, MPP pays session gas in the session currency, which leaves a
            // wallet holding exactly the deposit short. Pay it in pathUSD, the token autoswap
            // spends.
            .with_session_fee_token(crate::tempo::PATH_USD_ADDRESS)
            .with_session_store(Arc::new(store))
            .with_session_default_deposit(DEFAULT_MPP_SESSION_DEPOSIT)
            .with_session_top_up_amount(DEFAULT_MPP_SESSION_DEPOSIT)
            .with_session_max_deposit(MAX_MPP_SESSION_DEPOSIT);
        providers.insert(key, provider.clone());
        Ok(provider)
    }

    fn invalidate(&self) {
        lock_map(&self.inner).clear();
    }

    /// The provider that paid `challenge`, or the one that would pay it now.
    fn take_paid_provider(
        &self,
        challenge: &PaymentChallenge,
    ) -> Result<TempoAccountsProvider, MppError> {
        match lock_map(&self.paid_by_challenge).remove(&challenge.id) {
            Some(provider) => Ok(provider),
            None => self.resolve(challenge),
        }
    }

    /// Records how to fund `challenge` from `payer`, the account that pays it once known.
    fn funding_context(
        &self,
        challenge: &PaymentChallenge,
        payer: Option<Address>,
    ) -> FundingContext {
        let (chain_id, token) = extract_challenge_chain_and_currency(challenge);
        let context =
            FundingContext { wallet_address: payer, token, chain_id: chain_id.map(Chain::from_id) };
        insert_bounded(&self.funding_by_challenge, &challenge.id, context.clone());
        context
    }

    fn take_funding_context(&self, challenge_id: Option<&str>) -> FundingContext {
        let mut contexts = lock_map(&self.funding_by_challenge);
        let context =
            challenge_id.and_then(|challenge_id| contexts.remove(challenge_id)).or_else(|| {
                (contexts.len() == 1)
                    .then(|| contexts.keys().next().cloned())
                    .flatten()
                    .and_then(|challenge_id| contexts.remove(&challenge_id))
            });
        context.unwrap_or_else(|| FundingContext {
            wallet_address: crate::tempo::try_open_tempo_accounts_store()
                .ok()
                .flatten()
                .and_then(|store| store.active_account().ok()),
            ..Default::default()
        })
    }

    /// Whether no key in Foundry's store can pay `challenge`, whether or not its account holds
    /// MACH. A login never authorizes the MACH swapper, so MACH alone never calls for one.
    fn needs_access_key(challenge: &PaymentChallenge) -> Result<bool, MppError> {
        let none = HashSet::new();
        match crate::tempo::try_open_tempo_accounts_store() {
            Ok(None) => Ok(true),
            Ok(Some(store)) => Ok(payment_key(&store, challenge, &|_| false, &none)?.is_none()
                && payment_key(&store, challenge, &|_| true, &none)?.is_none()),
            Err(error) => Err(MppError::InvalidConfig(format!(
                "failed to inspect Tempo Accounts store: {error}"
            ))),
        }
    }

    /// Whether a login must authorize a key for `challenge`: no stored key pays it, or each key
    /// that would is spent or revoked on chain.
    async fn needs_login(&self, challenge: &PaymentChallenge) -> Result<bool, MppError> {
        Ok(Self::needs_access_key(challenge)?
            || self.resolve_for_payment(challenge, &mut HashSet::new(), &mut None).await?.is_none())
    }
}

impl PaymentProvider for LazyAccountsProvider {
    fn supports(&self, method: &str, intent: &str) -> bool {
        self.payments && method == "tempo" && matches!(intent, "session" | "charge")
    }

    /// The first offer, in `Accept-Payment` order, that a stored key can pay whether or not its
    /// account holds MACH; else the first that a key can pay unless MACH routes it through the
    /// MACH swapper; else the first offer, for which a login authorizes a key. A server that
    /// offers several currencies is then paid from the key that exists instead of asking for
    /// another, and a charge that MACH may route is paid only when nothing surer is offered.
    fn select_challenge<'a>(
        &self,
        challenges: &[&'a PaymentChallenge],
    ) -> Option<&'a PaymentChallenge> {
        let store = crate::tempo::try_open_tempo_accounts_store().ok().flatten();
        let pays = |challenge: &PaymentChallenge, holds_mach: bool| {
            store.as_ref().is_some_and(|store| {
                payment_key(store, challenge, &|_| holds_mach, &HashSet::new())
                    .is_ok_and(|key| key.is_some())
            })
        };
        challenges
            .iter()
            .copied()
            .find(|challenge| pays(challenge, false) && pays(challenge, true))
            .or_else(|| challenges.iter().copied().find(|challenge| pays(challenge, false)))
            .or_else(|| challenges.first().copied())
    }

    async fn pay(&self, challenge: &PaymentChallenge) -> Result<PaymentCredential, MppError> {
        self.pay_from_store(challenge, |provider| async move { provider.pay(challenge).await })
            .await
    }

    async fn pay_with_context(
        &self,
        challenge: &PaymentChallenge,
        context: PaymentContext,
    ) -> Result<PaymentCredential, MppError> {
        self.pay_from_store(challenge, |provider| {
            let context = context.clone();
            async move { provider.pay_with_context(challenge, context).await }
        })
        .await
    }

    async fn prepare_http_payment_challenge(
        &self,
        challenge: &PaymentChallenge,
        _context: PaymentContext,
    ) -> Result<Option<PaymentChallenge>, MppError> {
        let (Some(chain_id), currency) = extract_challenge_chain_and_currency(challenge) else {
            return Ok(Some(challenge.clone()));
        };
        if !interactive_login_allowed()
            || !Url::parse(&self.origin)
                .is_ok_and(|origin| crate::tempo::is_known_tempo_endpoint(&origin))
        {
            return Ok(Some(challenge.clone()));
        }

        if !self.needs_login(challenge).await? {
            return Ok(Some(challenge.clone()));
        }
        let _login = LOGIN_LOCK.lock().await;
        let _login_file = lock_login_file().await?;
        if !self.needs_login(challenge).await? {
            return Ok(None);
        }

        let mut config = crate::tempo::EnsureAccessKeyConfig::from_env(chain_id);
        // The key pays in the challenge's currency, beside the pathUSD that pays its fees.
        if let Some(currency) = currency.and_then(|currency| currency.parse().ok()) {
            config = config.with_token(currency);
        }
        let outcome = crate::tempo::ensure_access_key(config).await.map_err(|error| {
            MppError::InvalidConfig(format!("Tempo access key authorization failed: {error}"))
        })?;
        self.invalidate();
        // Another login would end the same way, so a key that cannot pay ends the request here.
        if Self::needs_access_key(challenge)? {
            let reason = crate::tempo::try_open_tempo_accounts_store()
                .ok()
                .flatten()
                .and_then(|store| TempoAccountsWallet::from_store(store.path()).ok())
                .and_then(|wallet| {
                    wallet.access_key(outcome.wallet_address, chain_id, outcome.key_address).err()
                })
                .map_or_else(
                    || "its scopes, spending limits or expiry do not cover the payment".to_owned(),
                    |error| format!("the key does not load: {error}"),
                );
            return Err(MppError::InvalidConfig(format!(
                "Tempo ID authorized access key {} for {}, but it cannot pay this {} challenge: \
                 {reason}",
                outcome.key_address, outcome.wallet_address, challenge.intent,
            )));
        }
        Ok(None)
    }

    async fn commit_payment(
        &self,
        challenge: &PaymentChallenge,
        credential: &PaymentCredential,
    ) -> Result<(), MppError> {
        lock_map(&self.funding_by_challenge).remove(&challenge.id);
        self.take_paid_provider(challenge)?.commit_payment(challenge, credential).await
    }

    async fn rollback_payment(
        &self,
        challenge: &PaymentChallenge,
        credential: &PaymentCredential,
    ) -> Result<(), MppError> {
        // The server refused the payment or never got it, and mpp can send the request again
        // without one.
        let _ = PAID.try_with(|paid| paid.set(false));
        self.take_paid_provider(challenge)?.rollback_payment(challenge, credential).await
    }

    fn abandon_payment(&self, challenge: &PaymentChallenge, credential: &PaymentCredential) {
        // A commit or rollback may still follow, so the paying provider stays.
        let paid = lock_map(&self.paid_by_challenge).get(&challenge.id).cloned();
        if let Ok(provider) = paid.map_or_else(|| self.resolve(challenge), Ok) {
            provider.abandon_payment(challenge, credential);
        }
    }

    fn accept_payment_header(&self) -> Option<String> {
        self.payments.then(|| "tempo/session, tempo/charge;q=0.5".to_owned())
    }
}

/// An access key that pays, as `(account, chain ID, key)`.
type PaymentKey = (Address, u64, Address);

/// A [`PaymentKey`] with the token and least amount of a charge that its limits must cover.
type LimitedPaymentKey = (PaymentKey, Option<(Address, U256)>);

/// The access key that pays `challenge`: the first unexpired,
/// locally signable key of `store` on the challenge's chain whose scopes and limits allow the
/// payment.
///
/// Without calls to match, Tempo Accounts selects only unscoped keys, so it would never pick a
/// Tempo ID key, which is always scoped, for a session or a proof. Each login, import or session
/// key is stored first, so the newest key that covers the payment pays, from its own account,
/// whatever the store's active account is.
///
/// `holds_mach` says whether an account holds the MACH that a charge's machine-token route
/// spends, in which case mpp pays through the MACH swapper instead of a transfer.
fn payment_key(
    store: &TempoAccountsStore,
    challenge: &PaymentChallenge,
    holds_mach: &dyn Fn(Address) -> bool,
    refused: &HashSet<PaymentKey>,
) -> Result<Option<LimitedPaymentKey>, MppError> {
    let (chain_id, currency) = extract_challenge_chain_and_currency(challenge);
    let chain_id = chain_id.unwrap_or_else(|| channel_ops::resolve_chain_id(challenge));
    let currency = currency.and_then(|currency| currency.parse::<Address>().ok());
    // The calls that pay, each with the recipient its scope must allow, and the token they spend
    // with the least amount they spend of it. A charge of zero proves the account with a
    // signature and spends nothing.
    let charge = (challenge.intent.as_str() == "charge")
        .then(|| challenge.request.decode::<ChargeRequest>().ok())
        .flatten();
    let (calls, spends) = match (challenge.intent.as_str(), &charge) {
        ("session", _) => {
            let amount = challenge
                .request
                .decode::<SessionRequest>()
                .ok()
                .and_then(|request| request.amount.parse::<U256>().ok())
                .unwrap_or_default();
            // mpp opens a channel on the escrow it resolves: TIP-1034's reserve, or a legacy
            // escrow that the deposit is approved to first. An escrow it refuses pays nothing.
            let calls = match (channel_ops::resolve_escrow(challenge, chain_id, None), currency) {
                (Ok(TIP20_CHANNEL_RESERVE_ADDRESS), _) => vec![
                    (TIP20_CHANNEL_RESERVE_ADDRESS, ITIP20ChannelReserve::openCall::SELECTOR, None),
                    (
                        TIP20_CHANNEL_RESERVE_ADDRESS,
                        ITIP20ChannelReserve::topUpCall::SELECTOR,
                        None,
                    ),
                ],
                (Ok(escrow), Some(currency)) => vec![
                    (currency, ITIP20::approveCall::SELECTOR, Some(escrow)),
                    (escrow, ILegacyEscrow::openCall::SELECTOR, None),
                ],
                _ => return Ok(None),
            };
            (calls, currency.map(|currency| (currency, amount)))
        }
        // mpp attributes each charge with a memo, so it pays with `transferWithMemo`.
        (_, Some(request))
            if let Ok(amount) = request.amount.parse::<U256>()
                && !amount.is_zero() =>
        {
            let recipient = request.recipient.as_deref().and_then(|to| to.parse::<Address>().ok());
            let calls = currency.map_or_else(Vec::new, |currency| {
                vec![(currency, ITIP20::transferWithMemoCall::SELECTOR, recipient)]
            });
            (calls, currency.map(|currency| (currency, amount)))
        }
        _ => (Vec::new(), None),
    };
    // The machine-token route approves MACH to the swapper and swaps it into the currency.
    let mach = mach_route(challenge).map(|route| {
        (
            vec![
                (MACH, ITIP20::approveCall::SELECTOR, Some(route.swapper)),
                (route.swapper, IMachineTokenSwapper::swapToCall::SELECTOR, None),
            ],
            Some((MACH, route.amount)),
        )
    });
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs();
    let keys = store.access_keys().map_err(|error| {
        MppError::InvalidConfig(format!(
            "failed to read Foundry's Tempo Accounts store at {}: {error}\nRemove or repair the \
             entry it names, or log in with a fresh TEMPO_HOME.",
            store.path().display()
        ))
    })?;
    // The wallet that pays loads the key, so a key that it refuses, such as one whose
    // authorization its account did not sign, is skipped.
    let wallet = TempoAccountsWallet::from_store(store.path()).map_err(|error| {
        MppError::InvalidConfig(format!("failed to open Tempo Accounts store: {error}"))
    })?;
    Ok(keys.into_iter().find_map(|key| {
        let (calls, spends) = match &mach {
            Some((calls, spends)) if holds_mach(key.account()) => (calls, *spends),
            _ => (&calls, spends),
        };
        (key.chain_id() == chain_id
                && !refused.contains(&(key.account(), chain_id, key.address()))
                && key.is_locally_signable()
                && key.expiry().is_none_or(|expiry| expiry > now)
                && key.allowed_calls().is_none_or(|scopes| {
                    calls.iter().all(|(target, selector, recipient)| {
                        scopes.iter().any(|scope| {
                            scope.target == *target
                                && (scope.selector_rules.is_empty()
                                    || scope.selector_rules.iter().any(|rule| {
                                        rule.selector == *selector
                                            && (rule.recipients.is_empty()
                                                || recipient.is_some_and(|recipient| {
                                                    rule.recipients.contains(&recipient)
                                                }))
                                    }))
                        })
                    })
                })
                // A key without limits spends any token; a limited key spends only its tokens,
                // each up to its limit.
                && spends.is_none_or(|(token, amount)| {
                    key.limits().is_empty()
                        || key
                            .limits()
                            .iter()
                            .any(|limit| limit.token == token && limit.limit >= amount)
                })
                && wallet.access_key(key.account(), chain_id, key.address()).is_ok())
        .then(|| {
            let limited = spends.filter(|_| charge.is_some() && !key.limits().is_empty());
            ((key.account(), chain_id, key.address()), limited)
        })
    }))
}

/// A charge that mpp pays through the MACH swapper when its payer holds `amount` of MACH and
/// the route simulates.
struct MachRoute {
    chain_id: u64,
    amount: U256,
    swapper: Address,
    currency: Address,
    transfers: Vec<Transfer>,
}

/// The machine-token route of `challenge`, as mpp's `fund_routed` takes it: a non-zero,
/// `machineTokenEnabled` charge without splits on a chain with a MACH swapper. mpp's attribution
/// memo gives it the one memo-bearing transfer that the route needs. mpp takes it when the payer
/// holds the amount in MACH and the route simulates.
fn mach_route(challenge: &PaymentChallenge) -> Option<MachRoute> {
    if challenge.method.as_str() != "tempo" || challenge.intent.as_str() != "charge" {
        return None;
    }
    let request = challenge.request.decode::<ChargeRequest>().ok()?;
    let amount = request.amount.parse::<U256>().ok().filter(|amount| !amount.is_zero())?;
    let chain_id = request.chain_id().unwrap_or_else(|| channel_ops::resolve_chain_id(challenge));
    if !request.machine_token_enabled() || !matches!(request.splits(), Ok(None)) {
        return None;
    }
    let currency = request.currency.parse().ok()?;
    let recipient = request.recipient.as_deref()?.parse().ok()?;
    // The memo only labels the swapper's transfer, so any memo simulates as mpp's does.
    let transfers = get_transfers(amount, recipient, Some([0; 32]), None).ok()?;
    let swapper = machine_token::route(chain_id, currency, &transfers)?.settlement_sender;
    Some(MachRoute { chain_id, amount, swapper, currency, transfers })
}

/// The key of `store` that pays `challenge`, a charge that `route` may pay. Each candidate key's
/// account is checked as mpp checks the account it pays from, and an account that would take the
/// route needs a key scoped for the swapper, which a Tempo ID login never grants.
async fn mach_payment_key<P: Provider<TempoNetwork>>(
    store: &TempoAccountsStore,
    challenge: &PaymentChallenge,
    route: &MachRoute,
    rpc: &P,
    refused: &HashSet<PaymentKey>,
) -> Result<Option<LimitedPaymentKey>, MppError> {
    let mut checked = HashSet::new();
    let mut holders = Vec::new();
    loop {
        match payment_key(store, challenge, &|account| holders.contains(&account), refused)? {
            Some(((account, ..), _)) if checked.insert(account) => {
                if machine_token::find_route(
                    rpc,
                    account,
                    route.chain_id,
                    route.currency,
                    &route.transfers,
                )
                .await?
                .is_some()
                {
                    holders.push(account);
                }
            }
            None if let Some(holder) = holders.first() => {
                return Err(MppError::InvalidConfig(format!(
                    "account {holder} holds MACH, so mpp would pay this machine-token charge \
                     through the MACH swapper {}, but its Tempo ID access key may not approve \
                     MACH to the swapper or call its swapTo, and the server offered no other \
                     payment the key covers. Move the MACH out of the account, then rerun the \
                     command",
                    route.swapper
                )));
            }
            key => return Ok(key),
        }
    }
}

#[derive(Clone, Debug, Default)]
struct FundingContext {
    wallet_address: Option<alloy_primitives::Address>,
    token: Option<String>,
    chain_id: Option<Chain>,
}

impl FundingContext {
    /// Tempo's CLI funds only its own account, so the hint names a plain transfer to the
    /// account that Foundry's access key pays from.
    fn help(&self) -> String {
        let account = self
            .wallet_address
            .map_or_else(|| "the account of your Tempo ID login".to_owned(), |a| a.to_string());
        let chain = self
            .chain_id
            .filter(|chain| chain.is_tempo())
            .map(|chain| format!(" on {chain}"))
            .unwrap_or_default();
        let token = self.token.as_deref().unwrap_or("the payment token");
        format!(
            "\n\nThe Tempo account that pays for this RPC request cannot cover the payment.\n\n\
             Transfer {token}{chain} to {account} from any funded wallet, then rerun the command. \
             `cast keychain list` shows the accounts that hold access keys."
        )
    }
}

fn with_payment_help(error: MppError, funding: &FundingContext) -> MppError {
    match error {
        MppError::InsufficientBalance(_) => {
            MppError::InsufficientBalance(Some(format!("{error}{}", funding.help())))
        }
        MppError::Tempo(TempoClientError::InsufficientBalance {
            token,
            available,
            required,
            funding_url: None,
        }) => {
            let short = FundingContext {
                token: Some(token.clone())
                    .filter(|token| !token.is_empty())
                    .or_else(|| funding.token.clone()),
                ..funding.clone()
            };
            MppError::Tempo(TempoClientError::InsufficientBalance {
                required: format!("{required}{}", short.help()),
                token,
                available,
                funding_url: None,
            })
        }
        error => error,
    }
}

/// The error for a challenge that no key of Foundry's store pays, after `refusal` refused one.
fn no_payment_key(challenge: &PaymentChallenge, refusal: Option<&str>) -> MppError {
    let reason = match refusal {
        Some(refusal) => format!(
            "{refusal}; no other access key in Foundry's Tempo Accounts store can pay this RPC \
             request"
        ),
        None => "RPC endpoint returned HTTP 402 Payment Required, but Foundry's Tempo Accounts \
                 store has no access key that can pay it"
            .to_owned(),
    };
    let (chain_id, currency) = extract_challenge_chain_and_currency(challenge);
    let chain_id = chain_id.unwrap_or_else(|| channel_ops::resolve_chain_id(challenge));
    let token = currency
        .and_then(|currency| currency.parse::<Address>().ok())
        .filter(|currency| *currency != crate::tempo::PATH_USD_ADDRESS)
        .map(|currency| format!(" --token {currency}"))
        .unwrap_or_default();
    MppError::InvalidConfig(format!(
        "{reason}\n\nAuthorize an access key with:\n  cast tempo login --chain-id \
         {chain_id}{token}\n\nIn a headless environment, use:\n  cast tempo login --chain-id \
         {chain_id}{token} --no-browser"
    ))
}

fn insufficient_balance_details(error: &TransportError) -> Option<PaymentErrorDetails> {
    let RpcError::Transport(kind) = error else {
        return None;
    };
    let http = kind.as_http_error().filter(|http| http.status == 402)?;
    let mut deserializer = serde_json::Deserializer::from_str(&http.body);
    <PaymentErrorDetails as serde::Deserialize>::deserialize(&mut deserializer).ok()
}

fn with_transport_funding_help(error: TransportError, context: &FundingContext) -> TransportError {
    match error {
        RpcError::Transport(TransportErrorKind::HttpError(http)) => {
            TransportErrorKind::http_error(http.status, format!("{}{}", http.body, context.help()))
        }
        error => error,
    }
}

fn interactive_login_allowed() -> bool {
    !cfg!(test) && env::var_os("CI").is_none() && io::stderr().is_terminal()
}

/// Extract `(chainId, currency)` from a Tempo Charge or Session challenge.
pub(super) fn extract_challenge_chain_and_currency(
    challenge: &PaymentChallenge,
) -> (Option<u64>, Option<String>) {
    if challenge.method.as_str() != "tempo" {
        return (None, None);
    }
    match challenge.intent.as_str() {
        "charge" => challenge
            .request
            .decode::<ChargeRequest>()
            .map(|request| (request.chain_id(), Some(request.currency)))
            .unwrap_or_default(),
        "session" => challenge
            .request
            .decode::<SessionRequest>()
            .map(|request| (request.chain_id(), Some(request.currency)))
            .unwrap_or_default(),
        _ => (None, None),
    }
}

/// MPP only pays a 402 answering a request that carries `Accept-Payment`, so add the provider's
/// preference unless the user set one.
fn with_accept_payment(
    mut headers: reqwest::header::HeaderMap,
    provider: &LazyAccountsProvider,
) -> reqwest::header::HeaderMap {
    if let Some(accept) = provider.accept_payment_header()
        && let Ok(value) = reqwest::header::HeaderValue::from_str(&accept)
    {
        headers.entry("accept-payment").or_insert(value);
    }
    headers
}

fn default_rpc_url(chain_id: u64) -> Result<Url, MppError> {
    TempoChain::from_chain_id(chain_id)
        .ok_or_else(|| MppError::InvalidConfig(format!("unknown Tempo chain {chain_id}")))?
        .default_rpc_url()
        .parse()
        .map_err(|error| MppError::InvalidConfig(format!("invalid Tempo RPC URL: {error}")))
}

async fn lock_login_file() -> Result<Option<fs::File>, MppError> {
    let Some(store) = crate::tempo::tempo_accounts_store_path() else { return Ok(None) };
    let path = store.with_file_name("login.lock");
    let shown = path.display().to_string();
    tokio::task::spawn_blocking(move || {
        if let Some(dir) = path.parent() {
            fs::create_dir_all(dir)?;
        }
        let file = fs::OpenOptions::new().create(true).truncate(false).write(true).open(&path)?;
        file.lock()?;
        io::Result::Ok(Some(file))
    })
    .await
    .map_err(|error| MppError::InvalidConfig(error.to_string()))?
    .map_err(|error| {
        MppError::InvalidConfig(format!("failed to lock the Tempo ID login at {shown}: {error}"))
    })
}

fn lock_map<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

fn insert_bounded<T>(map: &Mutex<HashMap<String, T>>, id: &str, value: T) {
    let mut map = lock_map(map);
    if map.len() >= 32
        && !map.contains_key(id)
        && let Some(evicted) = map.keys().next().cloned()
    {
        map.remove(&evicted);
    }
    map.insert(id.to_owned(), value);
}

fn redacted_url(raw: &str) -> String {
    let Ok(mut redacted) = Url::parse(raw) else {
        return "<invalid>".to_owned();
    };
    let _ = redacted.set_username("");
    let _ = redacted.set_password(None);
    redacted.set_query(None);
    redacted.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        provider::{
            RoundRobinService, retry::RetryLayer, runtime_transport::is_transient_transport_error,
        },
        tempo::{EnsureAccessKeyConfig, PATH_USD_ADDRESS, auth::requested_key_authorization},
    };
    use alloy_primitives::{B256, address};
    use alloy_provider::{ProviderBuilder, mock::Asserter};
    use alloy_rpc_client::ClientBuilder;
    use alloy_signer::SignerSync;
    use alloy_signer_local::PrivateKeySigner;
    use alloy_sol_types::SolError;
    use axum::{
        Json, Router,
        http::{HeaderMap, StatusCode},
        response::IntoResponse,
        routing::post,
    };
    use mpp::{
        format_www_authenticate,
        protocol::core::{Base64UrlJson, IntentName, MethodName},
    };
    use serde_json::{Value, json};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tempo_alloy::contracts::precompiles::IAccountKeychain;
    use tempo_primitives::transaction::{
        AccountSignature, CallScope, ConfigurableAccountConfig, ConfigurableAccountOwner,
        ConfigurableAccountSignature, KeyAuthorization, PrimitiveSignature, SelectorRule,
        configurable_account_digest,
    };

    fn challenge(method: &str, intent: &str) -> PaymentChallenge {
        PaymentChallenge::new(
            "test",
            "rpc.example",
            MethodName::new(method),
            IntentName::new(intent),
            Base64UrlJson::from_value(&serde_json::json!({
                "amount": "1",
                "currency": "0x20c0000000000000000000000000000000000000",
                "recipient": "0x0000000000000000000000000000000000000001",
                "methodDetails": {"chainId": 42431}
            }))
            .unwrap(),
        )
    }

    #[test]
    fn extracts_tempo_charge_routing() {
        assert_eq!(
            extract_challenge_chain_and_currency(&challenge("tempo", "charge")),
            (Some(42431), Some("0x20c0000000000000000000000000000000000000".to_owned()))
        );
        assert_eq!(
            extract_challenge_chain_and_currency(&challenge("tempo", "session")),
            (Some(42431), Some("0x20c0000000000000000000000000000000000000".to_owned()))
        );
        assert_eq!(
            extract_challenge_chain_and_currency(&challenge("stripe", "charge")),
            (None, None)
        );
    }

    #[test]
    fn advertises_sessions_before_charges() {
        let provider = LazyAccountsProvider::new("https://rpc.example".to_owned(), true);
        assert_eq!(
            provider.accept_payment_header().as_deref(),
            Some("tempo/session, tempo/charge;q=0.5")
        );

        // Endpoints without payments must not advertise or accept any challenge.
        let provider = LazyAccountsProvider::new("https://rpc.example".to_owned(), false);
        assert_eq!(provider.accept_payment_header(), None);
        assert!(!provider.supports("tempo", "session"));
        assert!(!provider.supports("tempo", "charge"));
    }

    #[test]
    fn debug_redacts_origin_secrets() {
        let provider = LazyAccountsProvider::new(
            "https://user:password@example.com/rpc?token=secret".to_owned(),
            true,
        );
        let debug = format!("{provider:?}");
        assert!(!debug.contains("password"));
        assert!(!debug.contains("secret"));
        assert!(debug.contains("https://example.com/rpc"));
    }

    #[test]
    fn recognizes_structured_insufficient_balance_with_http_diagnostics() {
        let error = TransportErrorKind::http_error(
            402,
            concat!(
                r#"{"type":"https://paymentauth.org/problems/insufficient-balance","#,
                r#""title":"Insufficient Balance","status":402,"detail":"fund me"}"#,
                "\n\nHTTP diagnostics:\nserver: test"
            )
            .to_owned(),
        );
        let problem = insufficient_balance_details(&error).unwrap();
        assert!(problem.problem_type.ends_with("/insufficient-balance"));
    }

    #[test]
    fn appends_funding_help_to_structured_402() {
        let error = TransportErrorKind::http_error(
            402,
            r#"{"type":"https://paymentauth.org/problems/insufficient-balance"}"#.to_owned(),
        );
        let error = with_transport_funding_help(
            error,
            &FundingContext {
                wallet_address: Some(address!("0x00000000000000000000000000000000000000aa")),
                token: Some("0x20c0000000000000000000000000000000000000".to_owned()),
                chain_id: Some(Chain::from_id(42431)),
            },
        );
        let RpcError::Transport(kind) = error else { panic!("expected transport error") };
        let http = kind.as_http_error().expect("expected HTTP error");
        assert_eq!(http.status, 402);
        assert_eq!(
            http.body,
            concat!(
                r#"{"type":"https://paymentauth.org/problems/insufficient-balance"}"#,
                "\n\nThe Tempo account that pays for this RPC request cannot cover the payment.\n\n",
                "Transfer 0x20c0000000000000000000000000000000000000 on tempo-moderato to ",
                "0x00000000000000000000000000000000000000AA from any funded wallet, then rerun the ",
                "command. `cast keychain list` shows the accounts that hold access keys."
            )
        );
    }

    #[test]
    fn funding_contexts_are_selected_by_challenge_id() {
        let provider = LazyAccountsProvider::new("https://rpc.mpp.tempo.xyz".to_owned(), true);
        let first = challenge("tempo", "charge");
        let mut second = challenge("tempo", "charge");
        second.id = "second".to_owned();
        second.request = Base64UrlJson::from_value(&serde_json::json!({
            "amount": "1",
            "currency": "0x20c0000000000000000000000000000000000001",
            "recipient": "0x0000000000000000000000000000000000000001",
            "methodDetails": {"chainId": 4217}
        }))
        .unwrap();

        provider.funding_context(&first, None);
        provider.funding_context(&second, None);
        let second_context = provider.take_funding_context(Some("second"));
        let first_context = provider.take_funding_context(Some("test"));

        assert_eq!(second_context.chain_id, Some(Chain::from_id(4217)));
        assert_eq!(
            second_context.token.as_deref(),
            Some("0x20c0000000000000000000000000000000000001")
        );
        assert_eq!(first_context.chain_id, Some(Chain::from_id(42431)));
        assert_eq!(
            first_context.token.as_deref(),
            Some("0x20c0000000000000000000000000000000000000")
        );
    }

    /// The root key of the account that pays.
    fn payer() -> PrivateKeySigner {
        PrivateKeySigner::from_bytes(&B256::repeat_byte(0x42)).unwrap()
    }
    const ALPHA_USD: Address = address!("0x20c0000000000000000000000000000000000001");

    /// A challenge to pay `amount` of `currency`, whose sessions open on TIP-1034's reserve.
    fn paid(intent: &str, amount: &str, currency: Address) -> PaymentChallenge {
        let mut details = serde_json::json!({"chainId": 42431});
        if intent == "session" {
            details["escrowContract"] = serde_json::json!(TIP20_CHANNEL_RESERVE_ADDRESS);
        }
        PaymentChallenge {
            request: Base64UrlJson::from_value(&serde_json::json!({
                "amount": amount,
                "currency": currency,
                "recipient": "0x0000000000000000000000000000000000000001",
                "methodDetails": details
            }))
            .unwrap(),
            ..challenge("tempo", intent)
        }
    }

    /// Store the key that `cast tempo login` stores for the account of `root` when the user
    /// approves it as requested for `tokens` on `chain_id`, after `edit`. Returns the key's
    /// address.
    fn store_login_key(
        root: &PrivateKeySigner,
        chain_id: u64,
        tokens: &[Address],
        edit: impl FnOnce(KeyAuthorization) -> KeyAuthorization,
    ) -> Address {
        let signer = PrivateKeySigner::random();
        let cfg = tokens
            .iter()
            .fold(EnsureAccessKeyConfig::from_env(chain_id), |cfg, &token| cfg.with_token(token));
        let authorization = edit(requested_key_authorization(&cfg, signer.address()));
        let signature = root.sign_hash_sync(&authorization.signature_hash()).unwrap();
        crate::tempo::tempo_accounts_store()
            .unwrap()
            .upsert_secp256k1_access_key(
                root.address(),
                &signer,
                &authorization.into_signed(PrimitiveSignature::Secp256k1(signature)),
            )
            .unwrap();
        signer.address()
    }

    fn selected(challenge: &PaymentChallenge) -> Option<Address> {
        let store = crate::tempo::tempo_accounts_store().unwrap();
        payment_key(&store, challenge, &|_| false, &HashSet::new())
            .unwrap()
            .map(|((_, _, key), _)| key)
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn tempo_id_key_pays_sessions_and_charges_after_login() {
        let _guard = crate::tempo::test_env_mutex().lock().await;
        let directory = tempfile::tempdir().unwrap();
        // SAFETY: serialized with every other test that mutates TEMPO_HOME.
        unsafe { env::set_var(crate::tempo::TEMPO_HOME_ENV, directory.path()) };
        let provider = LazyAccountsProvider::new("https://rpc.mpp.tempo.xyz".to_owned(), true);
        let session = paid("session", "1000", ALPHA_USD);
        let charge = paid("charge", "1000", ALPHA_USD);
        let proof = paid("charge", "0", PATH_USD_ADDRESS);
        let challenges = [&session, &charge, &proof];

        // Before the login, each challenge asks for one.
        for challenge in challenges {
            assert!(LazyAccountsProvider::needs_access_key(challenge).unwrap());
        }

        // The login for the session's currency, whose key Tempo ID always scopes.
        let key = store_login_key(&payer(), 42431, &[ALPHA_USD], |auth| auth);
        let (url, _) =
            paying_rpc(Some(Vec::new()), Some(U256::MAX), false, (Address::ZERO, false)).await;
        provider.invalidate();
        for challenge in challenges {
            // The retry finds the key, so it pays without another login.
            assert!(!LazyAccountsProvider::needs_access_key(challenge).unwrap());
            let resolved = provider.resolve(challenge).unwrap().with_rpc_url(url.clone());
            lock_map(&provider.inner).insert((payer().address(), 42431, key), resolved.clone());
            let pinned = resolved.wallet().active_access_key().unwrap();
            assert_eq!((pinned.account(), pinned.address()), (payer().address(), key));
            assert_eq!(
                provider
                    .resolve_for_payment(challenge, &mut HashSet::new(), &mut None)
                    .await
                    .unwrap()
                    .unwrap()
                    .0
                    .0,
                payer().address()
            );
        }
        // Of several offers, the first that the key can pay is chosen: not a session in another
        // currency, though `Accept-Payment` ranks it first.
        let other_currency = PaymentChallenge {
            id: "other".to_owned(),
            ..paid("session", "1000", address!("0x20c000000000000000000000b9537d11c60e8b50"))
        };
        let charge = PaymentChallenge { id: "charge".to_owned(), ..charge.clone() };
        let chosen =
            |offers: &[&PaymentChallenge]| provider.select_challenge(offers).unwrap().id.clone();
        assert_eq!(chosen(&[&other_currency, &charge, &session]), "charge");
        // Without a key that can pay, the first offer is chosen, and a login authorizes its
        // currency.
        assert_eq!(chosen(&[&other_currency]), "other");

        // One provider pays them all, so the session's channels stay with it.
        assert_eq!(lock_map(&provider.inner).len(), 1);
        let resolved = provider.resolve(&session).unwrap();
        // mpp signs the session with the key that it selects without calls.
        resolved.session().unwrap();
        assert!(resolved.has_access_key_for_challenge(&proof).await.unwrap());
        // Autoswap and session fees spend only pathUSD, which the login's limits name.
        assert_eq!(resolved.autoswap().unwrap().candidates(), vec![PATH_USD_ADDRESS]);

        // A later login pays from then on, from its account.
        let other = PrivateKeySigner::random();
        let newer = store_login_key(&other, 42431, &[ALPHA_USD], |auth| auth);
        provider.invalidate();
        let resolved = provider.resolve(&charge).unwrap().with_rpc_url(url);
        lock_map(&provider.inner).insert((other.address(), 42431, newer), resolved.clone());
        let pinned = resolved.wallet().active_access_key().unwrap();
        assert_eq!((pinned.account(), pinned.address()), (other.address(), newer));
        assert_eq!(
            provider
                .resolve_for_payment(&charge, &mut HashSet::new(), &mut None)
                .await
                .unwrap()
                .unwrap()
                .0
                .0,
            other.address()
        );

        // SAFETY: serialized with every other test that mutates TEMPO_HOME.
        unsafe { env::remove_var(crate::tempo::TEMPO_HOME_ENV) };
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn configurable_account_key_pays() {
        let _guard = crate::tempo::test_env_mutex().lock().await;
        let directory = tempfile::tempdir().unwrap();
        // SAFETY: serialized with every other test that mutates TEMPO_HOME.
        unsafe { env::set_var(crate::tempo::TEMPO_HOME_ENV, directory.path()) };

        // Tempo ID binds the key to the user's configurable account, whose owner signs it.
        let owner = PrivateKeySigner::random();
        let config = ConfigurableAccountConfig {
            salt: B256::repeat_byte(7),
            version: 0,
            threshold: 1,
            owners: vec![ConfigurableAccountOwner { owner: owner.address(), weight: 1 }],
        };
        let account = config.derive_account().unwrap();
        let signer = PrivateKeySigner::random();
        let cfg = EnsureAccessKeyConfig::from_env(42431).with_token(ALPHA_USD);
        let mut authorization = requested_key_authorization(&cfg, signer.address());
        authorization.account = Some(account);
        let digest = configurable_account_digest(authorization.signature_hash(), account, 0);
        let approval = PrimitiveSignature::Secp256k1(owner.sign_hash_sync(&digest).unwrap());
        let signature =
            ConfigurableAccountSignature::try_new(account, config, vec![approval]).unwrap();
        crate::tempo::tempo_accounts_store()
            .unwrap()
            .upsert_secp256k1_access_key(
                account,
                &signer,
                &authorization.into_signed(AccountSignature::ConfigurableAccount(signature)),
            )
            .unwrap();

        let provider = LazyAccountsProvider::new("https://rpc.mpp.tempo.xyz".to_owned(), true);
        for challenge in [
            &paid("session", "1000", ALPHA_USD),
            &paid("charge", "1000", ALPHA_USD),
            &paid("charge", "0", PATH_USD_ADDRESS),
        ] {
            assert_eq!(selected(challenge), Some(signer.address()));
            let pinned = provider.resolve(challenge).unwrap().wallet().active_access_key().unwrap();
            assert_eq!((pinned.account(), pinned.address()), (account, signer.address()));
        }
        // mpp's session provider loads the key and its authorization.
        provider.resolve(&paid("session", "1000", ALPHA_USD)).unwrap().session().unwrap();

        // SAFETY: serialized with every other test that mutates TEMPO_HOME.
        unsafe { env::remove_var(crate::tempo::TEMPO_HOME_ENV) };
    }

    /// A Moderato charge of 1000 AlphaUSD that MACH may pay through its swapper.
    fn mach_charge(details: serde_json::Value) -> PaymentChallenge {
        let mut method_details =
            serde_json::json!({ "chainId": 42431, "machineTokenEnabled": true });
        method_details.as_object_mut().unwrap().extend(details.as_object().unwrap().clone());
        PaymentChallenge {
            id: "mach".to_owned(),
            request: Base64UrlJson::from_value(&serde_json::json!({
                "amount": "1000",
                "currency": ALPHA_USD,
                "recipient": "0x0000000000000000000000000000000000000001",
                "methodDetails": method_details,
            }))
            .unwrap(),
            ..challenge("tempo", "charge")
        }
    }

    #[test]
    fn mach_route_follows_mpp() {
        let route = mach_route(&mach_charge(serde_json::json!({}))).unwrap();
        assert_eq!(route.chain_id, 42431);
        assert_eq!(route.amount, U256::from(1000));
        assert_eq!(route.swapper, address!("0xd05f8EdFBB54Da0d765C9fE9b2B3f7d2E3a8C466"));
        // mpp pays these by transfer: no `machineTokenEnabled`, splits, a chain without a
        // swapper, zero (a proof), or a session.
        for challenge in [
            mach_charge(serde_json::json!({ "machineTokenEnabled": false })),
            mach_charge(serde_json::json!({ "splits": [
                { "amount": "500", "recipient": "0x0000000000000000000000000000000000000002" },
            ] })),
            mach_charge(serde_json::json!({ "chainId": 31337 })),
            PaymentChallenge {
                request: Base64UrlJson::from_value(&serde_json::json!({
                    "amount": "0",
                    "currency": ALPHA_USD,
                    "recipient": "0x0000000000000000000000000000000000000001",
                    "methodDetails": { "chainId": 42431, "machineTokenEnabled": true },
                }))
                .unwrap(),
                ..mach_charge(serde_json::json!({}))
            },
            paid("session", "1000", ALPHA_USD),
        ] {
            assert!(mach_route(&challenge).is_none());
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn mach_held_charge_needs_swapper_scopes() {
        let _guard = crate::tempo::test_env_mutex().lock().await;
        let directory = tempfile::tempdir().unwrap();
        // SAFETY: serialized with every other test that mutates TEMPO_HOME.
        unsafe { env::set_var(crate::tempo::TEMPO_HOME_ENV, directory.path()) };
        let charge = mach_charge(serde_json::json!({}));
        let session =
            PaymentChallenge { id: "session".to_owned(), ..paid("session", "1000", ALPHA_USD) };
        let key = store_login_key(&payer(), 42431, &[ALPHA_USD], |auth| auth);
        let store = crate::tempo::tempo_accounts_store().unwrap();
        let pays = |holds: bool| {
            payment_key(&store, &charge, &|_| holds, &HashSet::new())
                .unwrap()
                .map(|((_, _, key), _)| key)
        };

        // Without MACH the login's key pays by transfer; with it, mpp would approve MACH to the
        // swapper and call `swapTo`, which the login does not authorize.
        assert_eq!(pays(false), Some(key));
        assert_eq!(pays(true), None);
        // So a session that the key surely pays wins over the charge, though offered later.
        let provider = LazyAccountsProvider::new("https://rpc.mpp.tempo.xyz".to_owned(), true);
        let chosen =
            |offers: &[&PaymentChallenge]| provider.select_challenge(offers).unwrap().id.clone();
        assert_eq!(chosen(&[&charge, &session]), "session");
        // Alone, the charge is still tried, and paid when the account holds no MACH.
        assert_eq!(chosen(&[&charge]), "mach");
        // A login never adds the swapper's scopes, so MACH alone asks for none.
        assert!(!LazyAccountsProvider::needs_access_key(&charge).unwrap());

        // A key that may use the swapper and spend MACH pays it either way.
        let swapper = mach_route(&charge).unwrap().swapper;
        let with_swapper = store_login_key(&payer(), 42431, &[ALPHA_USD, MACH], |mut auth| {
            // Tempo ID groups scopes by target, so the approval joins MACH's transfers.
            let scopes = auth.allowed_calls.as_mut().unwrap();
            scopes.iter_mut().find(|scope| scope.target == MACH).unwrap().selector_rules.push(
                SelectorRule { selector: ITIP20::approveCall::SELECTOR, recipients: vec![swapper] },
            );
            scopes.push(CallScope {
                target: swapper,
                selector_rules: vec![SelectorRule {
                    selector: IMachineTokenSwapper::swapToCall::SELECTOR,
                    recipients: vec![],
                }],
            });
            auth
        });
        assert_eq!(pays(true), Some(with_swapper));
        assert_eq!(chosen(&[&charge, &session]), "mach");

        // SAFETY: serialized with every other test that mutates TEMPO_HOME.
        unsafe { env::remove_var(crate::tempo::TEMPO_HOME_ENV) };
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn mach_payment_key_checks_the_route_like_mpp() {
        let _guard = crate::tempo::test_env_mutex().lock().await;
        let directory = tempfile::tempdir().unwrap();
        // SAFETY: serialized with every other test that mutates TEMPO_HOME.
        unsafe { env::set_var(crate::tempo::TEMPO_HOME_ENV, directory.path()) };
        let charge = mach_charge(serde_json::json!({}));
        let route = mach_route(&charge).unwrap();
        let key = store_login_key(&payer(), 42431, &[ALPHA_USD], |auth| auth);
        let store = crate::tempo::tempo_accounts_store().unwrap();
        let blocked = format!(
            "Invalid configuration: account {} holds MACH, so mpp would pay this machine-token charge \
             through the MACH swapper {}, but its Tempo ID access key may not approve MACH to the \
             swapper or call its swapTo, and the server offered no other payment the key covers. \
             Move the MACH out of the account, then rerun the command",
            payer().address(),
            route.swapper
        );
        let balance = |amount: u64| serde_json::to_value(B256::from(U256::from(amount))).unwrap();
        let simulated = serde_json::to_value(alloy_primitives::Bytes::new()).unwrap();
        let reverted = None;
        // The RPC's answers to the balance read and the route's simulation, and the outcome.
        let cases = [
            // Less MACH than the charge: mpp pays by transfer, without reading further.
            (vec![Some(balance(999))], Ok(Some(key))),
            // Enough MACH and a route that simulates: mpp swaps, which the key may not do.
            (vec![Some(balance(1000)), Some(simulated.clone())], Err(blocked)),
            // A route that reverts: mpp pays by transfer.
            (vec![Some(balance(1000)), reverted], Ok(Some(key))),
        ];
        for (answers, expected) in cases {
            let asserter = Asserter::new();
            for answer in &answers {
                match answer {
                    Some(value) => asserter.push_success(value),
                    None => asserter.push_failure_msg("execution reverted"),
                }
            }
            let rpc = ProviderBuilder::<_, _, TempoNetwork>::default()
                .connect_mocked_client(asserter.clone());
            let paid = mach_payment_key(&store, &charge, &route, &rpc, &HashSet::new())
                .await
                .map(|key| key.map(|((.., key), _)| key))
                .map_err(|error| error.to_string());
            assert_eq!(paid, expected, "answers {answers:?}");
            assert!(asserter.read_q().is_empty(), "unread answers after {answers:?}");
        }

        // A read that fails, rather than reverts, stops the payment: mpp's own read may succeed
        // and take the route.
        for answers in [vec![], vec![balance(1000)]] {
            let asserter = Asserter::new();
            for answer in &answers {
                asserter.push_success(answer);
            }
            let rpc =
                ProviderBuilder::<_, _, TempoNetwork>::default().connect_mocked_client(asserter);
            let error =
                mach_payment_key(&store, &charge, &route, &rpc, &HashSet::new()).await.unwrap_err();
            assert!(matches!(error, MppError::Http(_)), "{error}");
        }

        // A later login on an account without MACH pays when the first account holds MACH, and
        // only the accounts whose keys could pay are read.
        let other = PrivateKeySigner::random();
        store_login_key(&other, 42431, &[ALPHA_USD], |auth| auth);
        let store = crate::tempo::tempo_accounts_store().unwrap();
        let asserter = Asserter::new();
        // The latest login is tried first, so `other` is read first.
        asserter.push_success(&balance(1000));
        asserter.push_success(&simulated);
        asserter.push_success(&balance(0));
        let rpc = ProviderBuilder::<_, _, TempoNetwork>::default()
            .connect_mocked_client(asserter.clone());
        let paid = mach_payment_key(&store, &charge, &route, &rpc, &HashSet::new()).await.unwrap();
        assert_eq!(paid.map(|(key, _)| key), Some((payer().address(), 42431, key)));
        assert!(asserter.read_q().is_empty());

        // SAFETY: serialized with every other test that mutates TEMPO_HOME.
        unsafe { env::remove_var(crate::tempo::TEMPO_HOME_ENV) };
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn payment_key_needs_scopes_limits_and_freshness() {
        let _guard = crate::tempo::test_env_mutex().lock().await;
        let directory = tempfile::tempdir().unwrap();
        // SAFETY: serialized with every other test that mutates TEMPO_HOME.
        unsafe { env::set_var(crate::tempo::TEMPO_HOME_ENV, directory.path()) };
        let session = paid("session", "1000", ALPHA_USD);
        let charge = paid("charge", "1000", ALPHA_USD);
        let proof = paid("charge", "0", ALPHA_USD);
        let path_usd_session = paid("session", "1000", PATH_USD_ADDRESS);

        // Keys that cannot pay: expired, on another chain, or for pathUSD only.
        store_login_key(&payer(), 42431, &[ALPHA_USD], |auth| auth.with_expiry(1));
        store_login_key(&payer(), 4217, &[ALPHA_USD], |auth| auth);
        let path_usd_only = store_login_key(&payer(), 42431, &[], |auth| auth);
        assert_eq!(selected(&session), None);
        assert_eq!(selected(&charge), None);
        // A key without the challenge's currency still pays pathUSD and proofs.
        assert_eq!(selected(&path_usd_session), Some(path_usd_only));
        assert_eq!(selected(&proof), Some(path_usd_only));

        // A key that may only transfer pays charges, not sessions.
        let transfers_only = store_login_key(&payer(), 42431, &[ALPHA_USD], |mut auth| {
            auth.allowed_calls.as_mut().unwrap().retain(|scope| scope.target == ALPHA_USD);
            auth
        });
        assert_eq!(selected(&charge), Some(transfers_only));
        assert_eq!(selected(&session), None);

        // A session needs `topUp` beside `open`, and a charge `transferWithMemo`, not `transfer`.
        let drop = |selector: [u8; 4]| {
            move |mut auth: KeyAuthorization| {
                for scope in auth.allowed_calls.as_mut().unwrap() {
                    scope.selector_rules.retain(|rule| rule.selector != selector);
                }
                auth
            }
        };
        store_login_key(
            &payer(),
            42431,
            &[ALPHA_USD],
            drop(ITIP20ChannelReserve::topUpCall::SELECTOR),
        );
        assert_eq!(selected(&session), None);
        let memo_only =
            store_login_key(&payer(), 42431, &[ALPHA_USD], drop(ITIP20::transferCall::SELECTOR));
        assert_eq!(selected(&charge), Some(memo_only));
        let no_memo = store_login_key(
            &payer(),
            42431,
            &[ALPHA_USD],
            drop(ITIP20::transferWithMemoCall::SELECTOR),
        );
        assert_eq!(selected(&charge), Some(memo_only));
        // The newest key pays what it can, such as a session in pathUSD.
        assert_eq!(selected(&path_usd_session), Some(no_memo));

        // A newer key whose transfers reach only other recipients is passed over for the charge.
        store_login_key(&payer(), 42431, &[ALPHA_USD], |mut auth| {
            for scope in auth.allowed_calls.as_mut().unwrap() {
                if scope.target == ALPHA_USD {
                    for rule in &mut scope.selector_rules {
                        rule.recipients =
                            vec![address!("0x000000000000000000000000000000000000dead")];
                    }
                }
            }
            auth
        });
        assert_eq!(selected(&charge), Some(memo_only));

        // A key whose transfers reach the charge's recipient pays it.
        let to_recipient = store_login_key(&payer(), 42431, &[ALPHA_USD], |mut auth| {
            for scope in auth.allowed_calls.as_mut().unwrap() {
                if scope.target == ALPHA_USD {
                    for rule in &mut scope.selector_rules {
                        rule.recipients =
                            vec![address!("0x0000000000000000000000000000000000000001")];
                    }
                }
            }
            auth
        });
        assert_eq!(selected(&charge), Some(to_recipient));

        // A newer key that its account did not sign is passed over too.
        let stranger = PrivateKeySigner::random();
        let signer = PrivateKeySigner::random();
        let cfg = EnsureAccessKeyConfig::from_env(42431).with_token(ALPHA_USD);
        let authorization = requested_key_authorization(&cfg, signer.address());
        let signature = stranger.sign_hash_sync(&authorization.signature_hash()).unwrap();
        crate::tempo::tempo_accounts_store()
            .unwrap()
            .upsert_secp256k1_access_key(
                payer().address(),
                &signer,
                &authorization.into_signed(PrimitiveSignature::Secp256k1(signature)),
            )
            .unwrap();
        assert_eq!(selected(&charge), Some(to_recipient));

        // A limit must cover the amount: no login key, limited to 10 tokens, pays 20.
        assert_eq!(selected(&paid("charge", "20000000", ALPHA_USD)), None);
        assert_eq!(selected(&paid("session", "20000000", ALPHA_USD)), None);

        // A session that names no TIP-1034 reserve opens on the legacy escrow, approving the
        // deposit to it first, which a login key may not do.
        assert_eq!(selected(&session), Some(to_recipient));
        let legacy_session = PaymentChallenge {
            intent: IntentName::new("session"),
            ..paid("charge", "1000", ALPHA_USD)
        };
        assert_eq!(selected(&legacy_session), None);

        // An unscoped, unlimited key, such as one imported from Tempo Wallet, pays everything.
        let unscoped = store_login_key(&payer(), 42431, &[], |mut auth| {
            auth.allowed_calls = None;
            auth.limits = None;
            auth
        });
        for challenge in [&session, &charge, &proof] {
            assert_eq!(selected(challenge), Some(unscoped));
        }

        // SAFETY: serialized with every other test that mutates TEMPO_HOME.
        unsafe { env::remove_var(crate::tempo::TEMPO_HOME_ENV) };
    }

    /// Serves a chain on which a payment reverts with `revert`, or succeeds without it. Returns its
    /// URL and the calls it served.
    async fn paying_rpc(
        revert: Option<Vec<u8>>,
        remaining: Option<U256>,
        pre_t3: bool,
        (key_id, revoked): (Address, bool),
    ) -> (Url, Arc<Mutex<Vec<String>>>) {
        let served = Arc::new(Mutex::new(Vec::new()));
        let log = served.clone();
        let rpc = Router::new().route(
            "/",
            post(move |Json(request): Json<Value>| async move {
                let method = request["method"].as_str().unwrap_or_default().to_owned();
                let call = &request["params"][0];
                let input = call["input"].as_str().or(call["data"].as_str()).unwrap_or_default();
                let calls = |selector: [u8; 4]| {
                    input.starts_with(&alloy_primitives::hex::encode_prefixed(selector))
                };
                let (name, reply) = match method.as_str() {
                    "eth_chainId" => (method.clone(), json!({"result": "0xa5bf"})),
                    "eth_estimateGas" if revert.is_some() => (
                        method.clone(),
                        json!({"error": {
                            "code": 3,
                            "message": "execution reverted",
                            "data": alloy_primitives::hex::encode_prefixed(revert.as_ref().unwrap()),
                        }}),
                    ),
                    "eth_call"
                        if calls(IAccountKeychain::getRemainingLimitWithPeriodCall::SELECTOR) =>
                    {
                        let reply = match remaining {
                            Some(remaining) if !pre_t3 => {
                                let output =
                                    IAccountKeychain::getRemainingLimitWithPeriodCall::abi_encode_returns(
                                        &IAccountKeychain::getRemainingLimitWithPeriodReturn {
                                            remaining,
                                            periodEnd: 0,
                                        },
                                    );
                                json!({"result": alloy_primitives::hex::encode_prefixed(output)})
                            }
                            Some(_) => json!({"error": {"code": 3, "message": "execution reverted"}}),
                            None => json!({"error": {"code": -32000, "message": "node is down"}}),
                        };
                        ("getRemainingLimitWithPeriod".to_owned(), reply)
                    }
                    "eth_call" if calls(IAccountKeychain::getRemainingLimitCall::SELECTOR) => {
                        let reply = match remaining {
                            Some(remaining) if pre_t3 => json!({"result": B256::from(remaining)}),
                            _ => json!({"error": {"code": 3, "message": "execution reverted"}}),
                        };
                        ("getRemainingLimit".to_owned(), reply)
                    }
                    "eth_call" if calls(IAccountKeychain::getKeyCall::SELECTOR) => {
                        let info = IAccountKeychain::KeyInfo {
                            signatureType: IAccountKeychain::SignatureType::Secp256k1,
                            keyId: key_id,
                            expiry: u64::MAX,
                            enforceLimits: true,
                            isRevoked: revoked,
                        };
                        let output = IAccountKeychain::getKeyCall::abi_encode_returns(&info);
                        (
                            "getKey".to_owned(),
                            json!({"result": alloy_primitives::hex::encode_prefixed(output)}),
                        )
                    }
                    "eth_call" => {
                        let output = if calls(ITIP20::balanceOfCall::SELECTOR) {
                            U256::from(u64::MAX).to_be_bytes::<32>().to_vec()
                        } else {
                            vec![0; 32 * 16]
                        };
                        (
                            method.clone(),
                            json!({"result": alloy_primitives::hex::encode_prefixed(output)}),
                        )
                    }
                    _ => (method.clone(), json!({"result": "0x1"})),
                };
                lock_map(&log).push(name);
                let mut reply = reply;
                reply["jsonrpc"] = json!("2.0");
                reply["id"] = request["id"].clone();
                Json(reply)
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap()).parse().unwrap();
        tokio::spawn(async move { axum::serve(listener, rpc).await });
        (url, served)
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn spent_limit_asks_for_login() {
        let _guard = crate::tempo::test_env_mutex().lock().await;
        let directory = tempfile::tempdir().unwrap();
        // SAFETY: serialized with every other test that mutates TEMPO_HOME.
        unsafe { env::set_var(crate::tempo::TEMPO_HOME_ENV, directory.path()) };
        let key = store_login_key(&payer(), 42431, &[ALPHA_USD], |auth| auth);
        let mut errors = Vec::new();
        for challenge in [
            paid("charge", "1000", PATH_USD_ADDRESS),
            paid("charge", "1000", ALPHA_USD),
            paid("session", "1000", ALPHA_USD),
        ] {
            let (url, _) = paying_rpc(
                Some(IAccountKeychain::SpendingLimitExceeded::SELECTOR.to_vec()),
                Some(U256::MAX),
                false,
                (Address::ZERO, false),
            )
            .await;
            let provider = LazyAccountsProvider::new("https://rpc.mpp.tempo.xyz".to_owned(), true);
            let paying = provider.resolve(&challenge).unwrap().with_rpc_url(url);
            lock_map(&provider.inner).insert((payer().address(), 42431, key), paying);
            errors.push(provider.pay(&challenge).await.unwrap_err().to_string());
        }
        // SAFETY: serialized with every other test that mutates TEMPO_HOME.
        unsafe { env::remove_var(crate::tempo::TEMPO_HOME_ENV) };

        let spent = |token: &str| {
            format!(
                "Invalid configuration: Tempo access key {key} has used up its spending limit; no \
                 other access key in Foundry's Tempo Accounts store can pay this RPC request\n\n\
                 Authorize an access key with:\n  cast tempo login --chain-id 42431{token}\n\nIn \
                 a headless environment, use:\n  cast tempo login --chain-id 42431{token} \
                 --no-browser"
            )
        };
        let alpha = format!(" --token {ALPHA_USD}");
        assert_eq!(errors, [spent(""), spent(&alpha), spent(&alpha)]);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn short_balance_names_the_token_to_fund() {
        let _guard = crate::tempo::test_env_mutex().lock().await;
        let directory = tempfile::tempdir().unwrap();
        // SAFETY: serialized with every other test that mutates TEMPO_HOME.
        unsafe { env::set_var(crate::tempo::TEMPO_HOME_ENV, directory.path()) };
        let key = store_login_key(&payer(), 42431, &[ALPHA_USD], |auth| auth);
        let revert = ITIP20::InsufficientBalance {
            available: U256::ZERO,
            required: U256::from(20200),
            token: PATH_USD_ADDRESS,
        };
        let (url, _) =
            paying_rpc(Some(revert.abi_encode()), Some(U256::MAX), false, (Address::ZERO, false))
                .await;
        let provider = LazyAccountsProvider::new("https://rpc.mpp.tempo.xyz".to_owned(), true);
        let charge = paid("charge", "1000", ALPHA_USD);
        let paying = provider.resolve(&charge).unwrap().with_rpc_url(url);
        lock_map(&provider.inner).insert((payer().address(), 42431, key), paying);
        let error = provider.pay(&charge).await.unwrap_err().to_string();
        // SAFETY: serialized with every other test that mutates TEMPO_HOME.
        unsafe { env::remove_var(crate::tempo::TEMPO_HOME_ENV) };

        assert_eq!(
            error,
            format!(
                "Insufficient {PATH_USD_ADDRESS} balance: have 0, need 20200\n\nThe Tempo account \
                 that pays for this RPC request cannot cover the payment.\n\nTransfer \
                 {PATH_USD_ADDRESS} on tempo-moderato to {} from any funded wallet, then rerun the \
                 command. `cast keychain list` shows the accounts that hold access keys.",
                payer().address()
            )
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn spent_key_is_refused_before_paying() {
        let _guard = crate::tempo::test_env_mutex().lock().await;
        let directory = tempfile::tempdir().unwrap();
        // SAFETY: serialized with every other test that mutates TEMPO_HOME.
        unsafe { env::set_var(crate::tempo::TEMPO_HOME_ENV, directory.path()) };
        let key = store_login_key(&payer(), 42431, &[ALPHA_USD], |auth| auth);
        let pay = |challenge: PaymentChallenge, remaining: Option<U256>, pre_t3: bool, info| async move {
            let (url, served) = paying_rpc(Some(Vec::new()), remaining, pre_t3, info).await;
            let provider = LazyAccountsProvider::new("https://rpc.mpp.tempo.xyz".to_owned(), true);
            let paying = provider.resolve(&challenge).unwrap().with_rpc_url(url);
            let pinned = paying.wallet().active_access_key().unwrap();
            let paid_by = (pinned.account(), 42431, pinned.address());
            lock_map(&provider.inner).insert(paid_by, paying);
            let error = provider.pay(&challenge).await.unwrap_err().to_string();
            let served = lock_map(&served).clone();
            (paid_by.2, error, served)
        };
        let charge = |currency| paid("charge", "1000", currency);
        let on_chain = (key, false);
        let refused = |served: &[String]| {
            served == ["getRemainingLimitWithPeriod", "getKey"]
                || served == ["getRemainingLimitWithPeriod", "getRemainingLimit", "getKey"]
        };
        let refusal = |reason: String, token: &str| {
            format!(
                "Invalid configuration: Tempo access key {key} {reason}; no other access key \
                 in Foundry's Tempo Accounts store can pay this RPC request\n\nAuthorize an \
                 access key with:\n  cast tempo login --chain-id 42431{token}\n\nIn a headless \
                 environment, use:\n  cast tempo login --chain-id 42431{token} --no-browser"
            )
        };

        let alpha = format!(" --token {ALPHA_USD}");
        for (currency, pre_t3, token) in [
            (PATH_USD_ADDRESS, false, ""),
            (PATH_USD_ADDRESS, true, ""),
            (ALPHA_USD, false, &alpha),
        ] {
            let (_, error, served) =
                pay(charge(currency), Some(U256::from(999)), pre_t3, on_chain).await;
            assert_eq!(
                error,
                refusal(
                    format!("has 999 of {currency} left to spend, but this payment needs 1000"),
                    token
                )
            );
            assert!(refused(&served), "{served:?}");
        }

        let revoked = (Address::ZERO, true);
        let (_, error, served) =
            pay(charge(PATH_USD_ADDRESS), Some(U256::ZERO), false, revoked).await;
        assert_eq!(error, refusal("was revoked".to_owned(), ""));
        assert!(refused(&served), "{served:?}");

        let (_, error, served) = pay(charge(PATH_USD_ADDRESS), None, false, on_chain).await;
        assert_eq!(
            error,
            format!(
                "HTTP error: failed to read the spending limit of Tempo access key {key} on \
                 {PATH_USD_ADDRESS}: server returned an error response: error code -32000: node \
                 is down"
            )
        );
        assert_eq!(served, ["getRemainingLimitWithPeriod", "getRemainingLimit"]);

        for (remaining, pre_t3, info) in [
            (Some(U256::from(1000)), false, on_chain),
            (Some(U256::from(1000)), true, on_chain),
            (Some(U256::ZERO), false, (Address::ZERO, false)),
        ] {
            let (paid_by, _, served) = pay(charge(PATH_USD_ADDRESS), remaining, pre_t3, info).await;
            assert_eq!(paid_by, key);
            assert!(served.iter().any(|method| method == "eth_estimateGas"), "{served:?}");
        }

        let session = paid("session", "1000", ALPHA_USD);
        let (paid_by, _, served) = pay(session, Some(U256::ZERO), false, on_chain).await;
        assert_eq!(paid_by, key);
        assert!(!served.iter().any(|method| method.starts_with("getRemainingLimit")), "{served:?}");

        let directory = tempfile::tempdir().unwrap();
        // SAFETY: serialized with every other test that mutates TEMPO_HOME.
        unsafe { env::set_var(crate::tempo::TEMPO_HOME_ENV, directory.path()) };
        let unlimited = store_login_key(&payer(), 42431, &[ALPHA_USD], |auth| KeyAuthorization {
            limits: None,
            allowed_calls: None,
            ..auth
        });
        let (paid_by, _, served) =
            pay(charge(PATH_USD_ADDRESS), Some(U256::ZERO), false, (unlimited, false)).await;
        assert_eq!(paid_by, unlimited);
        assert!(!served.iter().any(|method| method.starts_with("getRemainingLimit")), "{served:?}");
        assert!(served.iter().any(|method| method == "eth_estimateGas"), "{served:?}");

        // SAFETY: serialized with every other test that mutates TEMPO_HOME.
        unsafe { env::remove_var(crate::tempo::TEMPO_HOME_ENV) };
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn refused_key_leaves_the_payment_to_the_next_key() {
        let _guard = crate::tempo::test_env_mutex().lock().await;
        let directory = tempfile::tempdir().unwrap();
        // SAFETY: serialized with every other test that mutates TEMPO_HOME.
        unsafe { env::set_var(crate::tempo::TEMPO_HOME_ENV, directory.path()) };
        let older = store_login_key(&payer(), 42431, &[ALPHA_USD], |auth| auth);
        let newer = store_login_key(&payer(), 42431, &[ALPHA_USD], |auth| auth);
        let store = crate::tempo::tempo_accounts_store().unwrap();
        let charge = paid("charge", "1000", ALPHA_USD);
        let session = paid("session", "1000", ALPHA_USD);
        let spent_estimate = IAccountKeychain::SpendingLimitExceeded::SELECTOR.to_vec();
        for (challenge, revert, info, refused_by) in [
            (&charge, Vec::new(), (newer, false), "getKey"),
            (&charge, Vec::new(), (Address::ZERO, true), "getKey"),
            (&session, spent_estimate, (newer, false), "eth_estimateGas"),
        ] {
            assert_eq!(selected(challenge), Some(newer));
            let provider = LazyAccountsProvider::new("https://rpc.mpp.tempo.xyz".to_owned(), true);
            let (newer_url, newer_log) =
                paying_rpc(Some(revert), Some(U256::from(999)), false, info).await;
            let (older_url, older_served) =
                paying_rpc(Some(Vec::new()), Some(U256::MAX), false, (older, false)).await;
            for (key, url) in [(newer, newer_url), (older, older_url)] {
                let key = (payer().address(), 42431, key);
                let paying = provider.provider_for(&store, key).unwrap().with_rpc_url(url);
                lock_map(&provider.inner).insert(key, paying);
            }
            let error = provider.pay(challenge).await.unwrap_err().to_string();

            assert!(!error.contains("no other access key"), "{error}");
            let older_served = lock_map(&older_served).clone();
            assert!(
                older_served.iter().any(|method| method == "eth_estimateGas"),
                "{older_served:?}"
            );
            let newer_served = lock_map(&newer_log).split_off(0);
            assert_eq!(
                newer_served.last().map(String::as_str),
                Some(refused_by),
                "{newer_served:?}"
            );

            if info == (newer, false) && challenge.intent.as_str() == "charge" {
                let _ = provider.pay(&paid("charge", "10", ALPHA_USD)).await;
                let newer_served = lock_map(&newer_log).clone();
                assert!(newer_served.iter().any(|method| method == "eth_estimateGas"));
            }
        }

        // SAFETY: serialized with every other test that mutates TEMPO_HOME.
        unsafe { env::remove_var(crate::tempo::TEMPO_HOME_ENV) };
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn paid_request_is_not_retried_after_a_server_error() {
        let _guard = crate::tempo::test_env_mutex().lock().await;
        let directory = tempfile::tempdir().unwrap();
        // SAFETY: serialized with every other test that mutates TEMPO_HOME.
        unsafe { env::set_var(crate::tempo::TEMPO_HOME_ENV, directory.path()) };
        let key = store_login_key(&payer(), 42431, &[ALPHA_USD], |auth| auth);
        let charge = paid("charge", "1000", ALPHA_USD);
        let mut outcomes = Vec::new();
        let mut refused = Vec::new();
        // The server rejects a payment with a 429, so the request can be paid again.
        for status in [
            StatusCode::SERVICE_UNAVAILABLE,
            StatusCode::BAD_GATEWAY,
            StatusCode::TOO_MANY_REQUESTS,
        ] {
            let credentials = Arc::new(AtomicUsize::new(0));
            let endpoint = Router::new().route(
                "/",
                post({
                    let (credentials, charge) = (credentials.clone(), charge.clone());
                    move |headers: HeaderMap| async move {
                        if headers.contains_key("authorization") {
                            credentials.fetch_add(1, Ordering::Relaxed);
                            return (status, "overloaded").into_response();
                        }
                        let id = format!("challenge-{}", credentials.load(Ordering::Relaxed));
                        let challenge = PaymentChallenge { id, ..charge };
                        let header = format_www_authenticate(&challenge).unwrap();
                        (StatusCode::PAYMENT_REQUIRED, [("www-authenticate", header)])
                            .into_response()
                    }
                }),
            );
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let url = Url::parse(&format!("http://{}", listener.local_addr().unwrap())).unwrap();
            tokio::spawn(async move { axum::serve(listener, endpoint).await });

            let (rpc_url, _) = paying_rpc(None, Some(U256::MAX), false, (key, false)).await;
            let provider = LazyAccountsProvider::new(url.to_string(), true);
            let paying = provider.resolve(&charge).unwrap().with_rpc_url(rpc_url);
            lock_map(&provider.inner).insert((payer().address(), 42431, key), paying);
            // `LazyMppHttpTransport::lazy` does not pay over plain HTTP.
            let transport = LazyMppHttpTransport(
                MppHttpTransport::new(reqwest::Client::new(), url, provider.clone())
                    .with_headers(with_accept_payment(HeaderMap::new(), &provider)),
            );
            let mut endpoints = vec![transport.clone()];
            if status.is_server_error() {
                endpoints.push(transport);
            }
            let client = ClientBuilder::default()
                .layer(RetryLayer::new(2, 1, 1000))
                .transport(RoundRobinService::new(endpoints), true);
            let error = client.request_noparams::<U256>("eth_blockNumber").await.unwrap_err();
            outcomes.push((
                credentials.load(Ordering::Relaxed),
                http_error_status(&error),
                error.to_string(),
                is_transient_transport_error(&error),
            ));
            // A payment that is rolled back leaves the request unpaid.
            refused.push(
                PAID.scope(Cell::new(false), async {
                    let credential = provider.pay(&charge).await.unwrap();
                    let paid = PAID.with(Cell::get);
                    provider.rollback_payment(&charge, &credential).await.unwrap();
                    (paid, PAID.with(Cell::get))
                })
                .await,
            );
        }
        // SAFETY: serialized with every other test that mutates TEMPO_HOME.
        unsafe { env::remove_var(crate::tempo::TEMPO_HOME_ENV) };

        assert_eq!(
            outcomes[0],
            (
                1,
                Some(503),
                "payment outcome unknown: the paid request returned HTTP error 503 with body: \
                 overloaded"
                    .to_owned(),
                // Anvil does not defer a forked transaction to run it again.
                false
            )
        );
        assert_eq!((outcomes[1].0, outcomes[1].1), (1, Some(502)), "{outcomes:?}");
        assert_eq!(outcomes[2].0, 3, "{outcomes:?}");
        assert_eq!(refused, [(true, false); 3]);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn login_file_lock_waits_for_the_other_login() {
        let _guard = crate::tempo::test_env_mutex().lock().await;
        let directory = tempfile::tempdir().unwrap();
        // SAFETY: serialized with every other test that mutates TEMPO_HOME.
        unsafe { env::set_var(crate::tempo::TEMPO_HOME_ENV, directory.path()) };
        let first = lock_login_file().await.unwrap();
        let second = tokio::spawn(lock_login_file());
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        let waited = !second.is_finished();
        drop(first);
        let second = tokio::time::timeout(std::time::Duration::from_secs(10), second).await;
        // SAFETY: serialized with every other test that mutates TEMPO_HOME.
        unsafe { env::remove_var(crate::tempo::TEMPO_HOME_ENV) };

        assert!(waited);
        assert!(second.unwrap().unwrap().unwrap().is_some());
        assert!(directory.path().join("foundry/login.lock").exists());
    }

    #[test]
    fn requests_opt_into_payment_only_over_https() {
        for (url, payments, expected) in [
            ("https://rpc.example", true, Some("tempo/session, tempo/charge;q=0.5")),
            ("https://rpc.example", false, None),
            ("http://rpc.example", true, None),
        ] {
            let transport = LazyMppHttpTransport::lazy(
                reqwest::Client::new(),
                Url::parse(url).unwrap(),
                reqwest::header::HeaderMap::new(),
                payments,
            );
            let headers = with_accept_payment(
                reqwest::header::HeaderMap::new(),
                transport.0.payment_provider(),
            );
            assert_eq!(
                headers.get("accept-payment").map(|value| value.to_str().unwrap()),
                expected,
                "{url} with payments={payments}"
            );
        }

        // A preference the user set is kept.
        let provider = LazyAccountsProvider::new("https://rpc.example".to_owned(), true);
        let mut headers = reqwest::header::HeaderMap::new();
        headers.insert("accept-payment", "tempo/charge".parse().unwrap());
        assert_eq!(with_accept_payment(headers, &provider)["accept-payment"], "tempo/charge");
    }
}
