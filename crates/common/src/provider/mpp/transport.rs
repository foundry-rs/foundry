//! Foundry policy for the canonical MPP Alloy HTTP transport.

use alloy_chains::Chain;
use alloy_json_rpc::{RequestPacket, ResponsePacket, RpcError};
use alloy_primitives::{Address, U256};
use alloy_sol_types::SolCall;
use alloy_transport::{TransportError, TransportErrorKind, TransportFut};
use alloy_transport_mpp::{MppHttpTransport, MppWsConnect};
use mpp::{
    MppError, PaymentErrorDetails,
    client::{
        PaymentContext, PaymentProvider, TempoAccountsProvider, channel_ops,
        tempo::{
            autoswap::{AutoswapConfig, DEFAULT_SLIPPAGE_BPS},
            session::store::{SqliteChannelStore, SqliteChannelStoreOptions},
        },
    },
    protocol::{
        core::{PaymentChallenge, PaymentCredential},
        intents::{ChargeRequest, SessionRequest},
        methods::tempo::{TempoChargeExt, TempoSessionExt},
    },
};
use std::{
    collections::HashMap,
    env, fmt, io,
    io::IsTerminal,
    process::{Command, Stdio},
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    task,
    time::{SystemTime, UNIX_EPOCH},
};
use tempo_alloy::{
    accounts::{TempoAccountsStore, TempoAccountsWallet},
    contracts::precompiles::{ITIP20, ITIP20ChannelReserve, TIP20_CHANNEL_RESERVE_ADDRESS},
};
use tower::Service;
use url::Url;

/// Keep high-fanout fork database reads from overwhelming paid RPC endpoints.
const MAX_CONCURRENT_MPP_HTTP_REQUESTS: usize = 4;

/// Open a channel with 0.02 tokens when the server does not suggest a deposit.
const DEFAULT_MPP_SESSION_DEPOSIT: u128 = 20_000;

/// Never let a paid RPC reserve more than one six-decimal token automatically.
const MAX_MPP_SESSION_DEPOSIT: u128 = 1_000_000;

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
        let retry = request.clone();
        let mut transport = self.0.clone();
        let provider = self.0.payment_provider().clone();
        Box::pin(async move {
            match transport.call(request).await {
                Err(error) => {
                    let Some(problem) = insufficient_balance_details(&error).filter(|problem| {
                        provider.payments && problem.problem_type.ends_with("/insufficient-balance")
                    }) else {
                        return Err(error);
                    };
                    let context = provider.take_funding_context(problem.challenge_id.as_deref());
                    if run_interactive_tempo_fund(&context)
                        .await
                        .map_err(TransportErrorKind::custom)?
                    {
                        match transport.call(retry).await {
                            Err(error) => {
                                let Some(problem) =
                                    insufficient_balance_details(&error).filter(|problem| {
                                        problem.problem_type.ends_with("/insufficient-balance")
                                    })
                                else {
                                    return Err(error);
                                };
                                let context =
                                    provider.take_funding_context(problem.challenge_id.as_deref());
                                Err(with_transport_funding_help(error, &context))
                            }
                            result => result,
                        }
                    } else {
                        Err(with_transport_funding_help(error, &context))
                    }
                }
                result => result,
            }
        })
    }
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

    /// The provider that pays `challenge`, pinned to the key that [`payment_key`] selects for it.
    fn resolve(&self, challenge: &PaymentChallenge) -> Result<TempoAccountsProvider, MppError> {
        let accounts_store = crate::tempo::try_open_tempo_accounts_store()
            .map_err(|error| MppError::InvalidConfig(error.to_string()))?;
        let key = match &accounts_store {
            Some(store) => payment_key(store, challenge)?,
            None => None,
        };
        let (Some(accounts_store), Some(key)) = (accounts_store, key) else {
            return Err(MppError::InvalidConfig(
                "RPC endpoint returned HTTP 402 Payment Required, but Foundry's Tempo Accounts \
                 store has no access key that can pay it\n\nAuthorize an access key with:\n  \
                 cast tempo login\n\nIn a headless environment, use:\n  \
                 cast tempo login --no-browser"
                    .to_owned(),
            ));
        };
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

    /// Resolve the provider that pays `challenge`, and keep it for the challenge's commit or
    /// rollback.
    fn resolve_to_pay(
        &self,
        challenge: &PaymentChallenge,
    ) -> Result<TempoAccountsProvider, MppError> {
        let provider = self.resolve(challenge)?;
        let mut paid = lock_map(&self.paid_by_challenge);
        if paid.len() >= 32
            && !paid.contains_key(&challenge.id)
            && let Some(oldest) = paid.keys().next().cloned()
        {
            paid.remove(&oldest);
        }
        paid.insert(challenge.id.clone(), provider.clone());
        Ok(provider)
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

    fn funding_context(&self, challenge: &PaymentChallenge) -> FundingContext {
        let (chain_id, token) = extract_challenge_chain_and_currency(challenge);
        let store = crate::tempo::try_open_tempo_accounts_store().ok().flatten();
        let context = FundingContext {
            // The account that pays, or the store's active account when no key can pay yet.
            wallet_address: store.and_then(|store| {
                payment_key(&store, challenge)
                    .ok()
                    .flatten()
                    .map(|(account, ..)| account)
                    .or_else(|| store.active_account().ok())
            }),
            token,
            chain_id: chain_id.map(Chain::from_id),
        };
        let mut contexts = lock_map(&self.funding_by_challenge);
        if contexts.len() >= 32
            && !contexts.contains_key(&challenge.id)
            && let Some(oldest) = contexts.keys().next().cloned()
        {
            contexts.remove(&oldest);
        }
        contexts.insert(challenge.id.clone(), context.clone());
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

    /// Whether no key in Foundry's store can pay `challenge`.
    fn needs_access_key(challenge: &PaymentChallenge) -> Result<bool, MppError> {
        match crate::tempo::try_open_tempo_accounts_store() {
            Ok(None) => Ok(true),
            Ok(Some(store)) => payment_key(&store, challenge).map(|key| key.is_none()),
            Err(error) => Err(MppError::InvalidConfig(format!(
                "failed to inspect Tempo Accounts store: {error}"
            ))),
        }
    }
}

impl PaymentProvider for LazyAccountsProvider {
    fn supports(&self, method: &str, intent: &str) -> bool {
        self.payments && method == "tempo" && matches!(intent, "session" | "charge")
    }

    /// The first offer, in `Accept-Payment` order, that a stored key can pay, or else the first
    /// offer, for which a login authorizes a key. A server that offers several currencies is then
    /// paid from the key that exists instead of asking for another.
    fn select_challenge<'a>(
        &self,
        challenges: &[&'a PaymentChallenge],
    ) -> Option<&'a PaymentChallenge> {
        let store = crate::tempo::try_open_tempo_accounts_store().ok().flatten();
        challenges
            .iter()
            .copied()
            .find(|challenge| {
                store.as_ref().is_some_and(|store| {
                    payment_key(store, challenge).is_ok_and(|key| key.is_some())
                })
            })
            .or_else(|| challenges.first().copied())
    }

    async fn pay(&self, challenge: &PaymentChallenge) -> Result<PaymentCredential, MppError> {
        let provider = self.resolve_to_pay(challenge)?;
        match provider.pay(challenge).await {
            Ok(credential) => Ok(credential),
            Err(error @ MppError::InsufficientBalance(_)) => {
                let context = self.funding_context(challenge);
                if run_interactive_tempo_fund(&context).await? {
                    provider.pay(challenge).await
                } else {
                    Err(with_funding_help(error, &context))
                }
            }
            Err(error) => Err(error),
        }
    }

    async fn pay_with_context(
        &self,
        challenge: &PaymentChallenge,
        context: PaymentContext,
    ) -> Result<PaymentCredential, MppError> {
        let provider = self.resolve_to_pay(challenge)?;
        match provider.pay_with_context(challenge, context.clone()).await {
            Ok(credential) => Ok(credential),
            Err(error @ MppError::InsufficientBalance(_)) => {
                let funding = self.funding_context(challenge);
                if run_interactive_tempo_fund(&funding).await? {
                    provider.pay_with_context(challenge, context).await
                } else {
                    Err(with_funding_help(error, &funding))
                }
            }
            Err(error) => Err(error),
        }
    }

    async fn prepare_http_payment_challenge(
        &self,
        challenge: &PaymentChallenge,
        _context: PaymentContext,
    ) -> Result<Option<PaymentChallenge>, MppError> {
        self.funding_context(challenge);
        let (Some(chain_id), currency) = extract_challenge_chain_and_currency(challenge) else {
            return Ok(Some(challenge.clone()));
        };
        if !interactive_login_allowed()
            || !Url::parse(&self.origin)
                .is_ok_and(|origin| crate::tempo::is_known_tempo_endpoint(&origin))
        {
            return Ok(Some(challenge.clone()));
        }

        if !Self::needs_access_key(challenge)? {
            return Ok(Some(challenge.clone()));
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

/// The access key that pays `challenge`: the first unexpired,
/// locally signable key of `store` on the challenge's chain whose scopes and limits allow the
/// payment.
///
/// Without calls to match, Tempo Accounts selects only unscoped keys, so it would never pick a
/// Tempo ID key, which is always scoped, for a session or a proof. Each login puts its key first,
/// so the latest login pays, from its account.
fn payment_key(
    store: &TempoAccountsStore,
    challenge: &PaymentChallenge,
) -> Result<Option<PaymentKey>, MppError> {
    let (chain_id, currency) = extract_challenge_chain_and_currency(challenge);
    let chain_id = chain_id.unwrap_or_else(|| channel_ops::resolve_chain_id(challenge));
    let currency = currency.and_then(|currency| currency.parse::<Address>().ok());
    // The calls that pay, each with the recipient its scope must allow, and the token they spend.
    // A charge of zero proves the account with a signature and spends nothing.
    let charge = (challenge.intent.as_str() == "charge")
        .then(|| challenge.request.decode::<ChargeRequest>().ok())
        .flatten();
    let (calls, spends) = match (challenge.intent.as_str(), &charge) {
        ("session", _) => (
            vec![
                (TIP20_CHANNEL_RESERVE_ADDRESS, ITIP20ChannelReserve::openCall::SELECTOR, None),
                (TIP20_CHANNEL_RESERVE_ADDRESS, ITIP20ChannelReserve::topUpCall::SELECTOR, None),
            ],
            currency,
        ),
        // mpp attributes each charge with a memo, so it pays with `transferWithMemo`.
        (_, Some(request))
            if request.amount.parse::<U256>().is_ok_and(|amount| !amount.is_zero()) =>
        {
            let recipient = request.recipient.as_deref().and_then(|to| to.parse::<Address>().ok());
            let calls = currency.map_or_else(Vec::new, |currency| {
                vec![(currency, ITIP20::transferWithMemoCall::SELECTOR, recipient)]
            });
            (calls, currency)
        }
        _ => (Vec::new(), None),
    };
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs();
    let failed = |error| {
        MppError::InvalidConfig(format!(
            "failed to read Foundry's Tempo Accounts store at {}: {error}\nRemove or repair the \
             entry it names, or log in with a fresh TEMPO_HOME.",
            store.path().display()
        ))
    };
    let keys = store.access_keys().map_err(failed)?;
    // The wallet that pays loads the key, so a key that it refuses, such as one whose
    // authorization its account did not sign, is skipped.
    let wallet = TempoAccountsWallet::from_store(store.path()).map_err(|error| {
        MppError::InvalidConfig(format!("failed to open Tempo Accounts store: {error}"))
    })?;
    Ok(keys
        .into_iter()
        .find(|key| {
            key.chain_id() == chain_id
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
                // A key without limits spends any token; a limited key spends only its tokens.
                && spends.is_none_or(|token| {
                    key.limits().is_empty() || key.limits().iter().any(|limit| limit.token == token)
                })
                && wallet.access_key(key.account(), chain_id, key.address()).is_ok()
        })
        .map(|key| (key.account(), chain_id, key.address())))
}

#[derive(Clone, Debug, Default)]
struct FundingContext {
    wallet_address: Option<alloy_primitives::Address>,
    token: Option<String>,
    chain_id: Option<Chain>,
}

impl FundingContext {
    fn help(&self) -> String {
        let mut command = "tempo wallet fund".to_owned();
        if let Some(address) = self.wallet_address {
            command.push_str(&format!(" --address {address}"));
        }
        if let Some(chain) = self.chain_id.filter(|chain| chain.is_tempo()) {
            command.push_str(&format!(" --network {chain}"));
        }
        let token = self
            .token
            .as_ref()
            .map(|token| format!("Requested payment token: {token}\n\n"))
            .unwrap_or_default();
        format!(
            "\n\nTempo wallet payment could not be funded for this paid RPC request.\n\n{token}\
             Fund the wallet, then rerun the command:\n  {command}\n\n\
             If this CLI is running on a remote or headless host, use:\n  {command} --no-browser"
        )
    }
}

fn with_funding_help(error: MppError, context: &FundingContext) -> MppError {
    MppError::InsufficientBalance(Some(format!("{error}{}", context.help())))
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

fn interactive_fund_allowed() -> bool {
    if cfg!(test) || env::var_os("CI").is_some() {
        return false;
    }
    if env::var("FOUNDRY_MPP_NO_AUTO_FUND").ok().is_some_and(|value| {
        !(value == "0" || value.eq_ignore_ascii_case("false") || value.eq_ignore_ascii_case("off"))
    }) {
        return false;
    }
    io::stdin().is_terminal() && io::stderr().is_terminal()
}

async fn run_interactive_tempo_fund(context: &FundingContext) -> Result<bool, MppError> {
    if !interactive_fund_allowed() {
        return Ok(false);
    }

    let binary = env::var("TEMPO_BIN").unwrap_or_else(|_| "tempo".to_owned());
    let mut args = vec!["wallet".to_owned(), "fund".to_owned()];
    if let Some(address) = context.wallet_address {
        args.push("--address".to_owned());
        args.push(address.to_string());
    }
    if let Some(chain) = context.chain_id.filter(|chain| chain.is_tempo()) {
        args.push("--network".to_owned());
        args.push(chain.to_string());
    }
    let help = context.help();
    let status = tokio::task::spawn_blocking(move || {
        Command::new(binary)
            .args(args)
            .stdin(Stdio::inherit())
            .stdout(Stdio::inherit())
            .stderr(Stdio::inherit())
            .status()
    })
    .await
    .map_err(|error| MppError::InvalidConfig(format!("failed to join wallet fund: {error}{help}")))?
    .map_err(|error| {
        MppError::InvalidConfig(format!("failed to run wallet fund: {error}{help}"))
    })?;
    if status.success() {
        Ok(true)
    } else {
        Err(MppError::InvalidConfig(format!("wallet fund exited with status {status}{help}")))
    }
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

fn lock_map<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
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
    use crate::tempo::{
        EnsureAccessKeyConfig, PATH_USD_ADDRESS, auth::requested_key_authorization,
    };
    use alloy_primitives::{B256, address};
    use alloy_signer::SignerSync;
    use alloy_signer_local::PrivateKeySigner;
    use mpp::protocol::core::{Base64UrlJson, IntentName, MethodName};
    use tempo_primitives::transaction::{
        AccountSignature, ConfigurableAccountConfig, ConfigurableAccountOwner,
        ConfigurableAccountSignature, KeyAuthorization, PrimitiveSignature,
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
                token: Some("0x20c0000000000000000000000000000000000000".to_owned()),
                chain_id: Some(Chain::from_id(42431)),
                ..Default::default()
            },
        );
        let RpcError::Transport(kind) = error else { panic!("expected transport error") };
        let http = kind.as_http_error().expect("expected HTTP error");
        assert_eq!(http.status, 402);
        assert!(http.body.contains("insufficient-balance"));
        assert!(http.body.contains("Requested payment token"));
        assert!(http.body.contains("tempo wallet fund"));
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

        provider.funding_context(&first);
        provider.funding_context(&second);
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

    /// A Tempo challenge on Moderato to pay `amount` of `currency`.
    fn paid(intent: &str, amount: &str, currency: Address) -> PaymentChallenge {
        PaymentChallenge {
            request: Base64UrlJson::from_value(&serde_json::json!({
                "amount": amount,
                "currency": currency,
                "recipient": "0x0000000000000000000000000000000000000001",
                "methodDetails": {"chainId": 42431}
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
        payment_key(&store, challenge).unwrap().map(|(_, _, key)| key)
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
        provider.invalidate();
        for challenge in challenges {
            // The retry finds the key, so it pays without another login.
            assert!(!LazyAccountsProvider::needs_access_key(challenge).unwrap());
            let resolved = provider.resolve(challenge).unwrap();
            let pinned = resolved.wallet().active_access_key().unwrap();
            assert_eq!((pinned.account(), pinned.address()), (payer().address(), key));
            assert_eq!(provider.funding_context(challenge).wallet_address, Some(payer().address()));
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
        let pinned = provider.resolve(&charge).unwrap().wallet().active_access_key().unwrap();
        assert_eq!((pinned.account(), pinned.address()), (other.address(), newer));
        assert_eq!(provider.funding_context(&charge).wallet_address, Some(other.address()));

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
