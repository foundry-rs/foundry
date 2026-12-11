//! Foundry policy for the canonical MPP Alloy HTTP transport.

use alloy_chains::Chain;
use alloy_json_rpc::{RequestPacket, ResponsePacket, RpcError};
use alloy_transport::{TransportError, TransportErrorKind, TransportFut};
use alloy_transport_mpp::{MppHttpTransport, MppWsConnect};
use mpp::{
    MppError, PaymentErrorDetails,
    client::{
        PaymentContext, PaymentProvider, TempoAccountsProvider,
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
};
use tempo_alloy::accounts::{TempoAccountsError, TempoAccountsStore, TempoAccountsWallet};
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
    /// `payments`, 402 challenges are never paid and no funding flow is started.
    pub fn lazy(
        client: reqwest::Client,
        url: Url,
        mut headers: reqwest::header::HeaderMap,
        payments: bool,
    ) -> Self {
        let provider = LazyAccountsProvider::new(url.to_string(), payments);
        // MPP only pays a 402 answering a request that carries `Accept-Payment`.
        if let Some(accept) = provider.accept_payment_header()
            && let Ok(value) = reqwest::header::HeaderValue::from_str(&accept)
        {
            headers.entry("accept-payment").or_insert(value);
        }
        Self(
            MppHttpTransport::new(client, url, provider)
                .with_headers(headers)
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
/// provider. Without `payments`, a challenge closes the connection without paying.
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
    MppWsConnect::new(url.to_string(), LazyAccountsProvider::new(origin.to_string(), payments))
}

/// Lazily resolves a chain-bound MPP Charge provider from Tempo Accounts.
///
/// HTTP payment mechanics live in `alloy-transport-mpp`; this wrapper contains
/// only Foundry CLI policy: account-store discovery, optional interactive login
/// and funding, and session channel configuration.
#[derive(Clone)]
pub struct LazyAccountsProvider {
    inner: Arc<Mutex<HashMap<Option<u64>, TempoAccountsProvider>>>,
    funding_by_challenge: Arc<Mutex<HashMap<String, FundingContext>>>,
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
            origin,
            payments,
        }
    }

    fn resolve(&self, chain_id: Option<u64>) -> Result<TempoAccountsProvider, MppError> {
        let mut providers = lock_map(&self.inner);
        if let Some(provider) = providers.get(&chain_id) {
            return Ok(provider.clone());
        }

        let mut provider = TempoAccountsProvider::from_default_store().map_err(|error| {
            MppError::InvalidConfig(format!(
                "RPC endpoint returned HTTP 402 Payment Required, but the Tempo Accounts store \
                 could not provide a Charge wallet: {error}\n\nAuthorize an access key with:\n  \
                 cast tempo login\n\nIn a headless environment, use:\n  cast tempo login --no-browser"
            ))
        })?;
        if let Some(chain_id) = chain_id {
            provider = provider.with_expected_chain_id(chain_id);
        }
        let request_url =
            Url::parse(&self.origin).map_err(|error| MppError::InvalidConfig(error.to_string()))?;
        let store = SqliteChannelStore::open(SqliteChannelStoreOptions {
            namespace: request_url.origin().ascii_serialization(),
            path: None,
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
        providers.insert(chain_id, provider.clone());
        Ok(provider)
    }

    fn invalidate(&self) {
        lock_map(&self.inner).clear();
    }

    fn funding_context(&self, challenge: &PaymentChallenge) -> FundingContext {
        let (chain_id, token) = extract_challenge_chain_and_currency(challenge);
        let context = FundingContext {
            wallet_address: lock_map(&self.inner)
                .values()
                .next()
                .and_then(|provider| provider.wallet().active_account().ok())
                .or_else(|| {
                    TempoAccountsStore::try_open_default().ok().flatten()?.active_account().ok()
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
            wallet_address: TempoAccountsStore::try_open_default()
                .ok()
                .flatten()
                .and_then(|store| store.active_account().ok()),
            ..Default::default()
        })
    }

    async fn needs_access_key(
        &self,
        challenge: &PaymentChallenge,
        chain_id: u64,
    ) -> Result<bool, MppError> {
        match TempoAccountsStore::try_open_default() {
            Ok(None) => Ok(true),
            Ok(Some(_)) => {
                let provider = self.resolve(Some(chain_id))?;
                has_access_key_for_challenge(&provider, challenge, chain_id)
                    .await
                    .map(|has_access_key| !has_access_key)
            }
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

    async fn pay(&self, challenge: &PaymentChallenge) -> Result<PaymentCredential, MppError> {
        let (chain_id, _) = extract_challenge_chain_and_currency(challenge);
        let provider = self.resolve(chain_id)?;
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
        let (chain_id, _) = extract_challenge_chain_and_currency(challenge);
        let provider = self.resolve(chain_id)?;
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
        let (Some(chain_id), _) = extract_challenge_chain_and_currency(challenge) else {
            return Ok(Some(challenge.clone()));
        };
        if !interactive_login_allowed()
            || !Url::parse(&self.origin)
                .is_ok_and(|origin| crate::tempo::is_known_tempo_endpoint(&origin))
        {
            return Ok(Some(challenge.clone()));
        }

        if !self.needs_access_key(challenge, chain_id).await? {
            return Ok(Some(challenge.clone()));
        }

        let config = crate::tempo::EnsureAccessKeyConfig::from_env(chain_id);
        crate::tempo::ensure_access_key(config).await.map_err(|error| {
            MppError::InvalidConfig(format!("Tempo access key authorization failed: {error}"))
        })?;
        self.invalidate();
        Ok(None)
    }

    async fn commit_payment(
        &self,
        challenge: &PaymentChallenge,
        credential: &PaymentCredential,
    ) -> Result<(), MppError> {
        lock_map(&self.funding_by_challenge).remove(&challenge.id);
        let (chain_id, _) = extract_challenge_chain_and_currency(challenge);
        self.resolve(chain_id)?.commit_payment(challenge, credential).await
    }

    async fn rollback_payment(
        &self,
        challenge: &PaymentChallenge,
        credential: &PaymentCredential,
    ) -> Result<(), MppError> {
        let (chain_id, _) = extract_challenge_chain_and_currency(challenge);
        self.resolve(chain_id)?.rollback_payment(challenge, credential).await
    }

    fn abandon_payment(&self, challenge: &PaymentChallenge, credential: &PaymentCredential) {
        let (chain_id, _) = extract_challenge_chain_and_currency(challenge);
        if let Ok(provider) = self.resolve(chain_id) {
            provider.abandon_payment(challenge, credential);
        }
    }

    fn accept_payment_header(&self) -> Option<String> {
        self.payments.then(|| "tempo/session, tempo/charge;q=0.5".to_owned())
    }
}

async fn has_access_key_for_challenge(
    provider: &TempoAccountsProvider,
    challenge: &PaymentChallenge,
    chain_id: u64,
) -> Result<bool, MppError> {
    if challenge.intent.as_str() == "charge" {
        return provider.has_access_key_for_challenge(challenge).await;
    }
    // Read the store with Foundry's own `tempo-alloy` rather than through `provider.wallet()`:
    // mpp may link a different `tempo-alloy`, whose error type Foundry cannot match on.
    let wallet = TempoAccountsWallet::from_default_store().map_err(|error| {
        MppError::InvalidConfig(format!("failed to open Tempo Accounts store: {error}"))
    })?;
    match wallet.with_chain_id(chain_id).active_access_key() {
        Ok(_) => Ok(true),
        Err(TempoAccountsError::MissingAccessKey { .. }) => Ok(false),
        Err(error) => Err(MppError::InvalidConfig(format!(
            "failed to inspect Tempo Accounts access key: {error}"
        ))),
    }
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
    use mpp::protocol::core::{Base64UrlJson, IntentName, MethodName};
    use std::fs;

    fn challenge(method: &str, intent: &str) -> PaymentChallenge {
        PaymentChallenge {
            id: "test".to_owned(),
            realm: "rpc.example".to_owned(),
            method: MethodName::new(method),
            intent: IntentName::new(intent),
            request: Base64UrlJson::from_value(&serde_json::json!({
                "amount": "1",
                "currency": "0x20c0000000000000000000000000000000000000",
                "recipient": "0x0000000000000000000000000000000000000001",
                "methodDetails": {"chainId": 42431}
            }))
            .unwrap(),
            expires: None,
            description: None,
            digest: None,
            opaque: None,
            header: None,
        }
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

    #[tokio::test]
    async fn missing_accounts_store_is_detected_before_provider_resolution() {
        let _guard = crate::tempo::test_env_mutex().lock().await;
        let directory = tempfile::tempdir().unwrap();
        // SAFETY: serialized with every other test that mutates TEMPO_HOME.
        unsafe { env::set_var(crate::tempo::TEMPO_HOME_ENV, directory.path()) };

        let provider = LazyAccountsProvider::new("https://rpc.mpp.tempo.xyz".to_owned(), true);
        assert!(provider.needs_access_key(&challenge("tempo", "charge"), 42431).await.unwrap());
        assert!(lock_map(&provider.inner).is_empty());

        // SAFETY: serialized with every other test that mutates TEMPO_HOME.
        unsafe { env::remove_var(crate::tempo::TEMPO_HOME_ENV) };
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

    #[tokio::test]
    async fn rpc_autoswap_only_spends_path_usd() {
        let _guard = crate::tempo::test_env_mutex().lock().await;
        let directory = tempfile::tempdir().unwrap();
        // SAFETY: serialized with every other test that mutates TEMPO_HOME.
        unsafe { env::set_var(crate::tempo::TEMPO_HOME_ENV, directory.path()) };
        let path = TempoAccountsStore::default_path().unwrap();
        fs::create_dir_all(path.path().parent().unwrap()).unwrap();
        fs::write(
            path.path(),
            serde_json::to_vec(&serde_json::json!({
                "activeAccount": 0,
                "chainId": 42431,
                "accounts": [{"address": "0x0000000000000000000000000000000000000042"}],
                "accessKeys": []
            }))
            .unwrap(),
        )
        .unwrap();

        let provider = LazyAccountsProvider::new("https://rpc.example".to_owned(), true);
        let resolved = provider.resolve(Some(42431));
        // SAFETY: serialized with every other test that mutates TEMPO_HOME.
        unsafe { env::remove_var(crate::tempo::TEMPO_HOME_ENV) };

        assert_eq!(
            resolved.unwrap().autoswap().unwrap().candidates(),
            vec![crate::tempo::PATH_USD_ADDRESS]
        );
    }

    #[tokio::test]
    async fn requests_opt_into_payment_only_when_payments_are_enabled() {
        for (payments, expected) in
            [(true, Some("tempo/session, tempo/charge;q=0.5")), (false, None)]
        {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let url = Url::parse(&format!("http://{}", listener.local_addr().unwrap())).unwrap();
            let seen = Arc::new(Mutex::new(None));
            let router = axum::Router::new().route(
                "/",
                axum::routing::post({
                    let seen = seen.clone();
                    move |headers: reqwest::header::HeaderMap| async move {
                        *seen.lock().unwrap() = Some(
                            headers
                                .get("accept-payment")
                                .map(|value| value.to_str().unwrap().to_owned()),
                        );
                        axum::Json(serde_json::json!({"jsonrpc": "2.0", "id": 1, "result": "0x1"}))
                    }
                }),
            );
            let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });

            let mut transport = LazyMppHttpTransport::lazy(
                reqwest::Client::new(),
                url,
                reqwest::header::HeaderMap::new(),
                payments,
            );
            let request =
                alloy_json_rpc::Request::new("eth_chainId", 1u64.into(), ()).serialize().unwrap();
            transport.call(request.into()).await.unwrap();
            server.abort();

            assert_eq!(seen.lock().unwrap().take().unwrap().as_deref(), expected);
        }
    }
}
