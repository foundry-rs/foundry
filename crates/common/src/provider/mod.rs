//! Provider-related instantiation and usage utilities.

pub mod curl_transport;
pub mod fee;
pub mod mpp;
pub mod runtime_transport;

use crate::{
    ALCHEMY_FREE_TIER_CUPS, REQUEST_TIMEOUT,
    provider::{curl_transport::CurlTransport, runtime_transport::RuntimeTransportBuilder},
};
use alloy_chains::{Chain, NamedChain};
use alloy_json_rpc::{RequestPacket, ResponsePacket};
use alloy_network::{Network, NetworkWallet};
use alloy_provider::{
    Identity, Provider, ProviderBuilder as AlloyProviderBuilder, RootProvider,
    fillers::{FillProvider, JoinFill, RecommendedFillers, WalletFiller},
    network::{AnyNetwork, EthereumWallet},
};
use alloy_rpc_client::{ClientBuilder, RpcClient};
use alloy_transport::{
    TransportError, TransportFut,
    layers::{RateLimitRetryPolicy, RetryBackoffLayer, RetryPolicy},
    utils::guess_local_url,
};
use eyre::{Result, WrapErr};
use foundry_config::Config;
use reqwest::Url;
use serde::Serialize;
use std::{
    marker::PhantomData,
    net::SocketAddr,
    path::{Path, PathBuf},
    str::FromStr,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    task::{Context, Poll},
    time::Duration,
};
use tower::Service;
use url::ParseError;

/// The assumed block time for unknown chains.
/// We assume that these are chains have a faster block time.
const DEFAULT_UNKNOWN_CHAIN_BLOCK_TIME: Duration = Duration::from_secs(3);

/// The factor to scale the block time by to get the poll interval.
const POLL_INTERVAL_BLOCK_TIME_SCALE_FACTOR: f32 = 0.6;

/// The lowest poll interval picked from a chain's block time.
///
/// `forge script` waits on up to 10 receipts at once and each wait polls on its own, so the
/// interval multiplies its request rate. Of the alloy-chains block time hints, this only raises
/// those under about 417ms, for example the Arbitrum family's 260ms (156ms scaled) and Monad's
/// 400ms (240ms scaled). BSC's 450ms and Tempo's 500ms still poll at 270ms and 300ms. An explicit
/// `--poll-interval` is in whole seconds, so it never reaches this floor.
const MIN_REMOTE_POLL_INTERVAL: Duration = Duration::from_millis(250);

/// Helper type alias for a retry provider
pub type RetryProvider<N = AnyNetwork> = RootProvider<N>;

/// Helper type alias for a retry provider with a signer
pub type RetryProviderWithSigner<N = AnyNetwork, W = EthereumWallet> = FillProvider<
    JoinFill<JoinFill<Identity, <N as RecommendedFillers>::RecommendedFillers>, WalletFiller<W>>,
    RootProvider<N>,
    N,
>;

/// A round-robin transport that distributes requests across multiple transports.
///
/// Each request starts at the next transport in the rotation. When a transport fails to deliver
/// it, the request moves on to the following one, and the last error is returned once every
/// transport has failed. Responses and client errors (4xx other than 429) that carry a JSON-RPC
/// error code are returned as they arrive.
/// Since a failed request may have reached its endpoint, use it only for idempotent requests.
#[derive(Clone)]
pub struct RoundRobinService<S> {
    transports: Arc<Vec<S>>,
    next: Arc<AtomicUsize>,
}

impl<S> RoundRobinService<S> {
    /// Creates a new round-robin service from a non-empty list of transports.
    ///
    /// # Panics
    ///
    /// Panics if `transports` is empty.
    pub fn new(transports: Vec<S>) -> Self {
        assert!(!transports.is_empty(), "RoundRobinService requires at least one transport");
        Self { transports: Arc::new(transports), next: Arc::new(AtomicUsize::new(0)) }
    }
}

impl<S> Service<RequestPacket> for RoundRobinService<S>
where
    S: Service<
            RequestPacket,
            Response = ResponsePacket,
            Error = TransportError,
            Future = TransportFut<'static>,
        > + Clone
        + Send
        + Sync
        + 'static,
{
    type Response = ResponsePacket;
    type Error = TransportError;
    type Future = TransportFut<'static>;

    fn poll_ready(&mut self, _cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        Poll::Ready(Ok(()))
    }

    fn call(&mut self, req: RequestPacket) -> Self::Future {
        let transports = self.transports.clone();
        let start = self.next.fetch_add(1, Ordering::Relaxed) % transports.len();
        Box::pin(async move {
            let mut last_error = None;
            for offset in 0..transports.len() {
                let idx = (start + offset) % transports.len();
                let mut transport = transports[idx].clone();
                match transport.call(req.clone()).await {
                    Ok(response) => return Ok(response),
                    // An endpoint that rejected the request with a JSON-RPC error delivered it,
                    // unless it is rate limited or failing itself.
                    Err(error)
                        if json_rpc_error_code(&error).is_some()
                            && error
                                .as_transport_err()
                                .and_then(|error| error.as_http_error())
                                .is_none_or(|error| error.status < 500 && error.status != 429) =>
                    {
                        return Err(error);
                    }
                    Err(error) => {
                        // The error can echo the endpoint's URL, so log only its HTTP status.
                        let status = error
                            .as_transport_err()
                            .and_then(|error| error.as_http_error())
                            .map(|error| error.status);
                        debug!(target: "provider", idx, ?status, "transport failed, trying the next one");
                        // Keep a retryable error over a later one that isn't, so the retry layer
                        // still backs off when every endpoint fails.
                        let policy = RateLimitRetryPolicy::default();
                        if last_error.as_ref().is_none_or(|last| {
                            !policy.should_retry(last) || policy.should_retry(&error)
                        }) {
                            last_error = Some(error);
                        }
                    }
                }
            }
            Err(last_error.expect("RoundRobinService has at least one transport"))
        })
    }
}

/// Helper type to construct a `RetryProvider`
///
/// This builder is generic over the network type `N`, defaulting to `AnyNetwork`.
#[derive(Debug)]
pub struct ProviderBuilder<N: Network = AnyNetwork> {
    // Note: this is a result, so we can easily chain builder calls
    url: Result<Url>,
    chain: NamedChain,
    max_retry: u32,
    initial_backoff: u64,
    timeout: Duration,
    /// available CUPS
    compute_units_per_second: u64,
    /// JWT Secret
    jwt: Option<String>,
    headers: Vec<String>,
    is_local: bool,
    /// Whether to accept invalid certificates.
    accept_invalid_certs: bool,
    /// Whether to disable automatic proxy detection.
    no_proxy: bool,
    /// Whether to output curl commands instead of making requests.
    curl_mode: bool,
    /// Whether to disable MPP: no `MPP_API_KEY` `x-api-key` header and no 402 payments.
    no_mpp: bool,
    /// Phantom data for the network type.
    _network: PhantomData<N>,
}

impl<N: Network> ProviderBuilder<N> {
    /// Creates a new ProviderBuilder helper instance.
    pub fn new(url_str: &str) -> Self {
        // a copy is needed for the next lines to work
        let mut url_str = url_str;

        // invalid url: non-prefixed URL scheme is not allowed, so we prepend the default http
        // prefix
        let storage;
        if url_str.starts_with("localhost:") {
            storage = format!("http://{url_str}");
            url_str = storage.as_str();
        }

        let url = Url::parse(url_str)
            .or_else(|err| match err {
                ParseError::RelativeUrlWithoutBase => {
                    if SocketAddr::from_str(url_str).is_ok() {
                        Url::parse(&format!("http://{url_str}"))
                    } else {
                        let path = Path::new(url_str);

                        if let Ok(path) = resolve_path(path) {
                            Url::parse(&format!("file://{}", path.display()))
                        } else {
                            Err(err)
                        }
                    }
                }
                _ => Err(err),
            })
            .wrap_err_with(|| format!("invalid provider URL: {:?}", redact_url(url_str)));
        // An empty URL resolves to the current directory as an IPC path.
        let url =
            if url_str.trim().is_empty() { Err(eyre::eyre!("the RPC URL is empty")) } else { url };

        // Use the final URL string to guess if it's a local URL.
        let is_local = url.as_ref().is_ok_and(|url| guess_local_url(url.as_str()));

        Self {
            url,
            chain: NamedChain::Mainnet,
            max_retry: 8,
            initial_backoff: 800,
            timeout: REQUEST_TIMEOUT,
            // alchemy max cpus <https://docs.alchemy.com/reference/compute-units#what-are-cups-compute-units-per-second>
            compute_units_per_second: ALCHEMY_FREE_TIER_CUPS,
            jwt: None,
            headers: vec![],
            is_local,
            accept_invalid_certs: false,
            no_proxy: false,
            curl_mode: false,
            no_mpp: false,
            _network: PhantomData,
        }
    }

    /// Constructs a [ProviderBuilder] instantiated using [Config] values.
    ///
    /// Defaults to `http://localhost:8545` and `Mainnet`.
    pub fn from_config(config: &Config) -> Result<Self> {
        let url = config.get_rpc_url_or_localhost_http()?;
        let mut builder = Self::from_config_with_url(config, url.as_ref())?;

        if let Ok(chain) = config.chain.unwrap_or_default().try_into() {
            builder = builder.chain(chain);
        }

        Ok(builder)
    }

    /// Constructs a [ProviderBuilder] for `url`, applying transport options from [Config].
    pub fn from_config_with_url(config: &Config, url: &str) -> Result<Self> {
        let mut builder = Self::new(url)
            .accept_invalid_certs(config.eth_rpc_accept_invalid_certs)
            .no_proxy(config.eth_rpc_no_proxy)
            .curl_mode(config.eth_rpc_curl);

        if let Some(jwt) = config.get_rpc_jwt_secret()? {
            builder = builder.jwt(jwt.as_ref());
        }

        if let Some(rpc_timeout) = config.eth_rpc_timeout {
            builder = builder.timeout(Duration::from_secs(rpc_timeout));
        }

        // Matches how a cheatcode fork of the same `rpc_endpoints` entry connects, so a script
        // broadcasts with the credentials it simulated with.
        if let Some(endpoint) = config.rpc_endpoints.resolve_by_url(url) {
            builder = builder
                .maybe_max_retry(endpoint.config.retries)
                .maybe_initial_backoff(endpoint.config.retry_backoff);
        }

        Ok(builder.maybe_headers(config.get_rpc_headers(url)))
    }

    /// Enables a request timeout.
    ///
    /// The timeout is applied from when the request starts connecting until the
    /// response body has finished.
    ///
    /// Defaults to 45 seconds ([`REQUEST_TIMEOUT`]).
    pub const fn timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    /// Sets the chain of the node the provider will connect to
    pub const fn chain(mut self, chain: NamedChain) -> Self {
        self.chain = chain;
        self
    }

    /// How often to retry a failed request
    pub const fn max_retry(mut self, max_retry: u32) -> Self {
        self.max_retry = max_retry;
        self
    }

    /// How often to retry a failed request. If `None`, defaults to the already-set value.
    pub fn maybe_max_retry(mut self, max_retry: Option<u32>) -> Self {
        self.max_retry = max_retry.unwrap_or(self.max_retry);
        self
    }

    /// The starting backoff delay to use after the first failed request. If `None`, defaults to
    /// the already-set value.
    pub fn maybe_initial_backoff(mut self, initial_backoff: Option<u64>) -> Self {
        self.initial_backoff = initial_backoff.unwrap_or(self.initial_backoff);
        self
    }

    /// The starting backoff delay to use after the first failed request
    pub const fn initial_backoff(mut self, initial_backoff: u64) -> Self {
        self.initial_backoff = initial_backoff;
        self
    }

    /// Sets the number of assumed available compute units per second
    ///
    /// See also, <https://docs.alchemy.com/reference/compute-units#what-are-cups-compute-units-per-second>
    pub const fn compute_units_per_second(mut self, compute_units_per_second: u64) -> Self {
        self.compute_units_per_second = compute_units_per_second;
        self
    }

    /// Sets the number of assumed available compute units per second
    ///
    /// See also, <https://docs.alchemy.com/reference/compute-units#what-are-cups-compute-units-per-second>
    pub const fn compute_units_per_second_opt(
        mut self,
        compute_units_per_second: Option<u64>,
    ) -> Self {
        if let Some(cups) = compute_units_per_second {
            self.compute_units_per_second = cups;
        }
        self
    }

    /// Sets the provider to be local.
    ///
    /// This is useful for local dev nodes.
    pub const fn local(mut self, is_local: bool) -> Self {
        self.is_local = is_local;
        self
    }

    /// Sets aggressive `max_retry` and `initial_backoff` values
    ///
    /// This is only recommend for local dev nodes
    pub const fn aggressive(self) -> Self {
        self.max_retry(100).initial_backoff(100).local(true)
    }

    /// Sets the JWT secret
    pub fn jwt(mut self, jwt: impl Into<String>) -> Self {
        self.jwt = Some(jwt.into());
        self
    }

    /// Sets http headers
    pub fn headers(mut self, headers: Vec<String>) -> Self {
        self.headers = headers;

        self
    }

    /// Sets http headers. If `None`, defaults to the already-set value.
    pub fn maybe_headers(mut self, headers: Option<Vec<String>>) -> Self {
        self.headers = headers.unwrap_or(self.headers);
        self
    }

    /// Sets whether to accept invalid certificates.
    pub const fn accept_invalid_certs(mut self, accept_invalid_certs: bool) -> Self {
        self.accept_invalid_certs = accept_invalid_certs;
        self
    }

    /// Sets whether to disable automatic proxy detection.
    ///
    /// This can help in sandboxed environments (e.g., Cursor IDE sandbox, macOS App Sandbox)
    /// where system proxy detection via SCDynamicStore causes crashes.
    pub const fn no_proxy(mut self, no_proxy: bool) -> Self {
        self.no_proxy = no_proxy;
        self
    }

    /// Sets whether to output curl commands instead of making requests.
    ///
    /// When enabled, the provider will print equivalent curl commands to stdout
    /// instead of actually executing the RPC requests.
    pub const fn curl_mode(mut self, curl_mode: bool) -> Self {
        self.curl_mode = curl_mode;
        self
    }

    /// Sets whether to disable MPP: no `MPP_API_KEY` `x-api-key` header and no 402 payments.
    pub const fn no_mpp(mut self, no_mpp: bool) -> Self {
        self.no_mpp = no_mpp;
        self
    }

    /// Returns the normalized endpoint URL, or `None` if the URL is invalid.
    pub fn url(&self) -> Option<&Url> {
        self.url.as_ref().ok()
    }

    /// Constructs the `RetryProvider` taking all configs into account.
    pub fn build(self) -> Result<RetryProvider<N>> {
        Ok(RootProvider::new(self.build_client()?))
    }

    /// Constructs a shared RPC client with the configured transport, authentication, and retries.
    pub fn build_client(self) -> Result<RpcClient> {
        let Self {
            url,
            chain,
            max_retry,
            initial_backoff,
            timeout,
            compute_units_per_second,
            jwt,
            headers,
            is_local,
            accept_invalid_certs,
            no_proxy,
            curl_mode,
            no_mpp,
            ..
        } = self;
        let url = url?;
        let no_proxy = no_proxy || is_local;

        let retry_layer =
            RetryBackoffLayer::new(max_retry, initial_backoff, compute_units_per_second);

        // If curl_mode is enabled, use CurlTransport instead of RuntimeTransport
        if curl_mode {
            let transport = CurlTransport::new(url).with_headers(headers).with_jwt(jwt);
            let client = ClientBuilder::default().layer(retry_layer).transport(transport, is_local);

            return Ok(client);
        }

        let transport = RuntimeTransportBuilder::new(url)
            .with_timeout(timeout)
            .with_headers(headers)
            .with_jwt(jwt)
            .accept_invalid_certs(accept_invalid_certs)
            .no_proxy(no_proxy)
            .no_mpp(no_mpp)
            .build();
        let client = ClientBuilder::default().layer(retry_layer).transport(transport, is_local);

        if !is_local {
            client.set_poll_interval(remote_poll_interval(chain.into()));
        }

        Ok(client)
    }
}

impl<N: Network> ProviderBuilder<N> {
    /// Constructs a `RetryProvider` backed by multiple URLs using round-robin load balancing.
    ///
    /// Each request starts at the next transport in the rotation via [`RoundRobinService`] and
    /// moves on to the following ones when a transport fails to deliver it. There is no health
    /// scoring or endpoint deprioritization. The `RetryBackoffLayer` above retries rate-limited
    /// or temporarily unavailable requests with backoff.
    pub fn build_fallback(self, urls: Vec<String>) -> Result<RetryProvider<N>> {
        let Self {
            chain,
            max_retry,
            initial_backoff,
            timeout,
            compute_units_per_second,
            jwt,
            headers,
            accept_invalid_certs,
            no_proxy,
            curl_mode,
            no_mpp,
            ..
        } = self;

        eyre::ensure!(!urls.is_empty(), "at least one fork URL is required");
        eyre::ensure!(!curl_mode, "curl mode is not supported with multiple fork URLs");

        // Build a RuntimeTransport for each URL, using the same URL normalization
        // as ProviderBuilder::new() (handles localhost:port, raw socket addrs, IPC paths)
        let mut parsed_urls = Vec::with_capacity(urls.len());
        let transports: Vec<_> = urls
            .iter()
            .map(|url_str| {
                let builder = Self::new(url_str);
                let url = builder.url?;
                let transport_no_proxy = no_proxy || builder.is_local;
                parsed_urls.push(url.clone());
                Ok(RuntimeTransportBuilder::new(url)
                    .with_timeout(timeout)
                    .with_headers(headers.clone())
                    .with_jwt(jwt.clone())
                    .accept_invalid_certs(accept_invalid_certs)
                    .no_proxy(transport_no_proxy)
                    .no_mpp(no_mpp)
                    .build())
            })
            .collect::<Result<Vec<_>>>()?;

        let round_robin = RoundRobinService::new(transports);

        let retry_layer =
            RetryBackoffLayer::new(max_retry, initial_backoff, compute_units_per_second);
        // Use normalized/parsed URLs for local detection, consistent with build()
        let is_local = parsed_urls.iter().all(|url| guess_local_url(url.as_str()));
        let client = ClientBuilder::default().layer(retry_layer).transport(round_robin, is_local);

        if !is_local {
            client.set_poll_interval(remote_poll_interval(chain.into()));
        }

        let provider =
            AlloyProviderBuilder::<_, _, N>::default().connect_provider(RootProvider::new(client));

        Ok(provider)
    }

    /// Constructs the `RetryProvider` with a wallet.
    pub fn build_with_wallet<W: NetworkWallet<N> + Clone>(
        self,
        wallet: W,
    ) -> Result<RetryProviderWithSigner<N, W>>
    where
        N: RecommendedFillers,
    {
        let provider = self.build()?;
        Ok(AlloyProviderBuilder::<_, _, N>::default()
            .with_recommended_fillers()
            .wallet(wallet)
            .connect_provider(provider))
    }
}

/// Returns whether an RPC transport error reports JSON-RPC method-not-found.
///
/// Some providers encode JSON-RPC errors inside an HTTP error response instead of returning a
/// normal JSON-RPC response. Only the exact `-32601` code is treated as method unavailability;
/// authentication, internal, and transport errors must remain visible to callers.
pub fn is_rpc_method_not_found(error: &TransportError) -> bool {
    rpc_error_code(error) == Some(-32601)
}

/// Returns an RPC URL safe for display by retaining only its scheme, host, and port.
pub fn redact_url(raw: &str) -> String {
    let Ok(mut redacted) = Url::parse(raw) else {
        return "<redacted>".to_owned();
    };
    let _ = redacted.set_username("");
    let _ = redacted.set_password(None);
    redacted.set_path("");
    redacted.set_query(None);
    redacted.set_fragment(None);
    redacted.to_string()
}

fn rpc_error_code(error: &TransportError) -> Option<i64> {
    if let Some(response) = error.as_error_resp() {
        return Some(response.code);
    }
    let TransportError::Transport(error) = error else { return None };
    error.as_http_error().and_then(|error| rpc_error_code_from_body(&error.body))
}

fn rpc_error_code_from_body(body: &str) -> Option<i64> {
    // HTTP transports may append human-readable diagnostics after the JSON-RPC body. Parse the
    // first complete JSON value instead of requiring the entire body to be JSON.
    let value =
        serde_json::Deserializer::from_str(body).into_iter::<serde_json::Value>().next()?.ok()?;
    let error = value.get("error").unwrap_or(&value);
    error.get("code")?.as_i64()
}

/// Returns the code of a JSON-RPC error response, including one in an HTTP error body.
///
/// Unlike [`rpc_error_code`], an HTTP error body counts only as a JSON-RPC response, so gateway
/// JSON with its own `code`, such as `{"status":401,"code":401}`, has none.
fn json_rpc_error_code(error: &TransportError) -> Option<i64> {
    if let Some(response) = error.as_error_resp() {
        return Some(response.code);
    }
    let body = &error.as_transport_err()?.as_http_error()?.body;
    let value =
        serde_json::Deserializer::from_str(body).into_iter::<serde_json::Value>().next()?.ok()?;
    value.get("jsonrpc")?;
    value.get("error")?.get("code")?.as_i64()
}

/// How an RPC request failed, for programs that decide whether to retry.
#[derive(Clone, Debug, Default, Serialize)]
pub struct RpcFailure {
    /// Whether the endpoint answered, with an error or with null where a value must exist. When
    /// it did not, the connection failed or timed out, or it returned an HTTP error without a
    /// JSON-RPC error.
    #[serde(skip)]
    pub answered: bool,
    /// The JSON-RPC error code, when the endpoint sent one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub code: Option<i64>,
    /// The HTTP status, when the endpoint returned an HTTP error.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status: Option<u16>,
}

impl RpcFailure {
    /// Returns the machine-readable kind of this failure.
    pub const fn kind(&self) -> &'static str {
        if self.answered { "rpc.error" } else { "rpc.transport" }
    }
}

/// An endpoint answered without a block that must exist, such as a load-balanced endpoint whose
/// backend has not seen that block yet.
#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub struct BlockNotFound(pub String);

/// Classifies the innermost [`TransportError`] in `error`'s chain.
///
/// The innermost one is the cause: a retry layer that gives up wraps the last error it got in a
/// transport error.
pub fn rpc_failure(error: &(dyn std::error::Error + 'static)) -> Option<RpcFailure> {
    let error = std::iter::successors(Some(error), |error| error.source())
        .filter_map(|error| error.downcast_ref::<TransportError>())
        .last()?;
    // These fail before a request is sent.
    if matches!(
        error,
        TransportError::LocalUsageError(_)
            | TransportError::SerError(_)
            | TransportError::UnsupportedFeature(_)
    ) {
        return None;
    }
    let code = json_rpc_error_code(error);
    let status = error.as_transport_err().and_then(|error| error.as_http_error()).map(|e| e.status);
    // A response that does not parse is still an answer.
    let answered = code.is_some()
        || matches!(
            error,
            TransportError::ErrorResp(_)
                | TransportError::NullResp
                | TransportError::DeserError { .. }
        );
    Some(RpcFailure { answered, code, status })
}

/// Constructs a provider using [`try_get_http_provider`].
///
/// # Panics
///
/// Panics if the URL is invalid.
///
/// # Examples
///
/// ```
/// use foundry_common::provider::get_http_provider;
///
/// let retry_provider = get_http_provider("http://localhost:8545");
/// ```
#[inline]
#[track_caller]
pub fn get_http_provider(builder: impl AsRef<str>) -> RetryProvider {
    try_get_http_provider(builder).unwrap()
}

/// Constructs a provider, retaining Alloy's default polling interval for local URLs.
///
/// For non-local URLs, the polling interval is 60% of the chain's average block time hint, capped
/// at 3 seconds before scaling (at most 1.8 seconds) and at least 250 milliseconds. If no hint is
/// available, 3 seconds is used before scaling.
#[inline]
pub fn try_get_http_provider(builder: impl AsRef<str>) -> Result<RetryProvider> {
    ProviderBuilder::new(builder.as_ref()).build()
}

/// Sets a remote `provider`'s receipt and block polling interval for `chain_id`.
///
/// [`ProviderBuilder`] picks the interval from its chain, which is mainnet unless
/// [`ProviderBuilder::from_config`] found one in the config, so a provider for a faster chain polls
/// too slowly until this runs. Call it once the chain ID is known, unless the user chose an
/// interval. Local endpoints keep Alloy's default.
pub fn set_chain_poll_interval<N: Network>(provider: &impl Provider<N>, chain_id: u64) {
    let client = provider.client();
    if !client.is_local() {
        client.set_poll_interval(remote_poll_interval(Chain::from_id(chain_id)));
    }
}

/// Returns 60% of `chain`'s block time hint, or of 3 seconds when the hint is missing or longer,
/// and at least [`MIN_REMOTE_POLL_INTERVAL`].
fn remote_poll_interval(chain: Chain) -> Duration {
    chain
        .average_blocktime_hint()
        .map(|hint| hint.min(DEFAULT_UNKNOWN_CHAIN_BLOCK_TIME))
        .unwrap_or(DEFAULT_UNKNOWN_CHAIN_BLOCK_TIME)
        .mul_f32(POLL_INTERVAL_BLOCK_TIME_SCALE_FACTOR)
        .max(MIN_REMOTE_POLL_INTERVAL)
}

#[cfg(not(windows))]
fn resolve_path(path: &Path) -> Result<PathBuf, ()> {
    if path.is_absolute() {
        Ok(path.to_path_buf())
    } else {
        std::env::current_dir().map(|d| d.join(path)).map_err(drop)
    }
}

#[cfg(windows)]
fn resolve_path(path: &Path) -> Result<PathBuf, ()> {
    if let Some(s) = path.to_str()
        && s.starts_with(r"\\.\pipe\")
    {
        return Ok(path.to_path_buf());
    }
    if path.is_absolute() {
        Ok(path.to_path_buf())
    } else {
        std::env::current_dir().map(|d| d.join(path)).map_err(drop)
    }
}

#[cfg(test)]
mod tests {
    use alloy_json_rpc::{ErrorPayload, Id, Request};
    use alloy_transport::TransportErrorKind;
    use axum::{Json, Router, routing::post};
    use reqwest::header::{AUTHORIZATION, HeaderMap};
    use serde_json::{Value, json};

    use super::*;

    #[test]
    fn redacts_url_credentials_and_resource() {
        let url = "https://user:password@example.com:8545/private-key?token=secret#fragment";

        assert_eq!(redact_url(url), "https://example.com:8545/");
        assert_eq!(redact_url("not a URL with secret"), "<redacted>");
    }

    #[test]
    fn invalid_provider_url_error_is_redacted() {
        let builder = ProviderBuilder::<AnyNetwork>::new(
            "https://example.com:bad/private-api-key?token=secret",
        );

        let error = builder.url.unwrap_err().to_string();
        assert!(error.contains("<redacted>"));
        assert!(!error.contains("private-api-key"));
        assert!(!error.contains("secret"));
    }

    #[test]
    fn empty_provider_url_is_rejected() {
        for url in ["", " "] {
            let builder = ProviderBuilder::<AnyNetwork>::new(url);
            assert_eq!(builder.url.unwrap_err().to_string(), "the RPC URL is empty");
        }
    }

    #[test]
    fn method_not_found_classification_is_exact() {
        let method_not_found = TransportError::ErrorResp(ErrorPayload::method_not_found());
        let internal_error = TransportError::ErrorResp(ErrorPayload::internal_error());
        let http_method_not_found = alloy_transport::TransportErrorKind::http_error(
            403,
            r#"{"jsonrpc":"2.0","error":{"code":-32601,"message":"method not allowed"}}"#
                .to_string(),
        );
        let http_internal_error = alloy_transport::TransportErrorKind::http_error(
            500,
            r#"{"jsonrpc":"2.0","error":{"code":-32603,"message":"internal error"}}"#.to_string(),
        );
        let http_method_not_found_with_diagnostics =
            alloy_transport::TransportErrorKind::http_error(
                403,
                concat!(
                    r#"{"jsonrpc":"2.0","error":{"code":-32601,"message":"method not allowed"}}"#,
                    "\n\nHTTP diagnostics:\nstatus: 403 Forbidden"
                )
                .to_string(),
            );
        let transport_error = alloy_transport::TransportErrorKind::backend_gone();

        assert!(is_rpc_method_not_found(&method_not_found));
        assert!(is_rpc_method_not_found(&http_method_not_found));
        assert!(is_rpc_method_not_found(&http_method_not_found_with_diagnostics));
        assert!(!is_rpc_method_not_found(&internal_error));
        assert!(!is_rpc_method_not_found(&http_internal_error));
        assert!(!is_rpc_method_not_found(&transport_error));
    }

    #[test]
    fn gateway_error_code_is_not_a_json_rpc_code() {
        for body in [
            r#"{"code":401,"title":"Unauthorized","type":"about:blank","status":401}"#,
            r#"{"status":401,"code":401,"message":"Unauthorized"}"#,
            r#"{"error":{"code":401,"message":"Unauthorized","status":"UNAUTHENTICATED"}}"#,
        ] {
            let error = alloy_transport::TransportErrorKind::http_error(401, body.to_string());
            let failure = rpc_failure(&error).unwrap();
            assert_eq!(
                (failure.kind(), failure.code, failure.status),
                ("rpc.transport", None, Some(401))
            );
        }
        let error = alloy_transport::TransportErrorKind::http_error(
            429,
            r#"{"jsonrpc":"2.0","id":1,"error":{"code":-32005,"message":"rate limited"}}"#
                .to_string(),
        );
        let failure = rpc_failure(&error).unwrap();
        assert_eq!(
            (failure.kind(), failure.code, failure.status),
            ("rpc.error", Some(-32005), Some(429))
        );
        // The endpoint answered with a body that does not parse.
        let error: TransportError = TransportError::DeserError {
            err: serde_json::from_str::<u64>("x").unwrap_err(),
            text: "<html>".into(),
        };
        assert_eq!(rpc_failure(&error).unwrap().kind(), "rpc.error");
    }

    #[test]
    fn can_auto_correct_missing_prefix() {
        let builder = ProviderBuilder::<AnyNetwork>::new("localhost:8545");
        assert!(builder.url.is_ok());

        let url = builder.url.unwrap();
        assert_eq!(url, Url::parse("http://localhost:8545").unwrap());
    }

    #[test]
    fn from_config_applies_rpc_transport_options() {
        let config = Config {
            eth_rpc_url: Some("http://example.com".to_string()),
            chain: Some(NamedChain::Polygon.into()),
            eth_rpc_accept_invalid_certs: true,
            eth_rpc_no_proxy: true,
            eth_rpc_timeout: Some(7),
            ..Default::default()
        };

        let builder = ProviderBuilder::<AnyNetwork>::from_config(&config).unwrap();

        assert!(builder.accept_invalid_certs);
        assert!(builder.no_proxy);
        assert_eq!(builder.timeout, Duration::from_secs(7));
        assert_eq!(builder.chain, NamedChain::Polygon);
    }

    #[test]
    fn from_config_with_url_overrides_rpc_url() {
        let config = Config {
            eth_rpc_url: Some("http://configured.example".to_string()),
            chain: Some(NamedChain::Polygon.into()),
            eth_rpc_timeout: Some(7),
            ..Default::default()
        };

        let builder =
            ProviderBuilder::<AnyNetwork>::from_config_with_url(&config, "http://sequence.example")
                .unwrap();

        assert_eq!(builder.url.unwrap().as_str(), "http://sequence.example/");
        assert_eq!(builder.timeout, Duration::from_secs(7));
        assert_eq!(builder.chain, NamedChain::Mainnet);
    }

    #[tokio::test]
    async fn from_config_with_url_applies_rpc_endpoint_settings() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/", listener.local_addr().unwrap());
        let router = Router::new().route(
            "/",
            post(|headers: HeaderMap, Json(request): Json<Value>| async move {
                let header =
                    |name| headers.get(name).map(|value| value.to_str().unwrap().to_owned());
                let result = (header(AUTHORIZATION.as_str()), header("x-global"));
                Json(json!({ "jsonrpc": "2.0", "id": request["id"], "result": result }))
            }),
        );
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let config = Config {
            eth_rpc_headers: Some(vec![
                "Authorization: Bearer global".to_string(),
                "x-global: kept".to_string(),
            ]),
            rpc_endpoints: serde_json::from_value(json!({
                "private": {
                    "endpoint": url,
                    "auth": "Bearer endpoint",
                    "retries": 2,
                    "retry_backoff": 5,
                },
            }))
            .unwrap(),
            ..Default::default()
        };

        let builder = ProviderBuilder::<AnyNetwork>::from_config_with_url(&config, &url).unwrap();
        assert_eq!((builder.max_retry, builder.initial_backoff), (2, 5));
        let headers: (Option<String>, Option<String>) =
            builder.build().unwrap().raw_request("headers".into(), ()).await.unwrap();
        assert_eq!(headers, (Some("Bearer endpoint".to_string()), Some("kept".to_string())));

        // Without the trailing slash the URL belongs to no entry.
        let headers: (Option<String>, Option<String>) =
            ProviderBuilder::<AnyNetwork>::from_config_with_url(&config, url.trim_end_matches('/'))
                .unwrap()
                .build()
                .unwrap()
                .raw_request("headers".into(), ())
                .await
                .unwrap();
        assert_eq!(headers, (Some("Bearer global".to_string()), Some("kept".to_string())));

        server.abort();
    }

    #[test]
    fn chain_poll_interval_follows_the_detected_chain() {
        let remote = ProviderBuilder::<AnyNetwork>::new("https://rpc.example").build().unwrap();
        assert_eq!(remote.client().poll_interval(), Duration::from_millis(1800));
        set_chain_poll_interval(&remote, NamedChain::Tempo as u64);
        assert_eq!(remote.client().poll_interval(), Duration::from_millis(300));
        // Arbitrum's 260ms hint scales to 156ms, below the floor.
        set_chain_poll_interval(&remote, NamedChain::Arbitrum as u64);
        assert_eq!(remote.client().poll_interval(), Duration::from_millis(250));

        let local = ProviderBuilder::<AnyNetwork>::new("http://localhost:8545").build().unwrap();
        let default = local.client().poll_interval();
        set_chain_poll_interval(&local, NamedChain::Tempo as u64);
        assert_eq!(local.client().poll_interval(), default);
    }

    #[tokio::test]
    async fn round_robin_fails_over_until_an_endpoint_answers() {
        // A transport that counts its calls and fails, with an HTTP status and a JSON-RPC error
        // body, a gateway's error for 401, or without either.
        fn endpoint(
            status: Option<u16>,
            calls: Arc<AtomicUsize>,
        ) -> impl Service<
            RequestPacket,
            Response = ResponsePacket,
            Error = TransportError,
            Future = TransportFut<'static>,
        > + Clone
        + Send
        + Sync
        + 'static {
            tower::service_fn(move |_: RequestPacket| {
                calls.fetch_add(1, Ordering::Relaxed);
                Box::pin(async move {
                    Err(match status {
                        // A gateway's own error, which is not a JSON-RPC response.
                        Some(401) => TransportErrorKind::http_error(
                            401,
                            r#"{"status":401,"code":401,"title":"Unauthorized"}"#.to_string(),
                        ),
                        Some(status) => TransportErrorKind::http_error(
                            status,
                            format!(
                                r#"{{"jsonrpc":"2.0","id":0,"error":{{"code":-{status},"message":"no"}}}}"#
                            ),
                        ),
                        None => TransportErrorKind::custom_str("refused"),
                    })
                }) as TransportFut<'static>
            })
        }

        let request = RequestPacket::Single(
            Request::new("eth_chainId", Id::Number(0), ()).serialize().unwrap(),
        );

        // The first request fails over to the rejecting endpoint, and the second starts there and
        // keeps its error code without trying the refusing endpoint.
        let refused_calls = Arc::new(AtomicUsize::new(0));
        let mut service = RoundRobinService::new(vec![
            endpoint(None, refused_calls.clone()),
            endpoint(Some(403), Arc::new(AtomicUsize::new(0))),
        ]);
        for _ in 0..2 {
            let error = service.call(request.clone()).await.unwrap_err();
            assert_eq!(error.error_code(), Some(-403));
        }
        assert_eq!(refused_calls.load(Ordering::Relaxed), 1);

        // A server error moves on even with a JSON-RPC error body, and so does a gateway error.
        for status in [500, 401] {
            let mut service = RoundRobinService::new(vec![
                endpoint(Some(status), Arc::new(AtomicUsize::new(0))),
                endpoint(Some(403), Arc::new(AtomicUsize::new(0))),
            ]);
            let error = service.call(request.clone()).await.unwrap_err();
            assert_eq!(error.error_code(), Some(-403), "status {status}");
        }

        // A rate limit outlives a later connection error, so the retry layer backs off.
        let mut service = RoundRobinService::new(vec![
            endpoint(Some(429), Arc::new(AtomicUsize::new(0))),
            endpoint(None, Arc::new(AtomicUsize::new(0))),
        ]);
        assert_eq!(service.call(request).await.unwrap_err().error_code(), Some(-429));
    }
}
