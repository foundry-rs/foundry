//! Runtime transport that connects on first request, which can take either of an HTTP,
//! WebSocket, or IPC transport. Retries are handled by a client layer (e.g.,
//! `RetryBackoffLayer`) when used.

use crate::{
    DEFAULT_USER_AGENT, REQUEST_TIMEOUT,
    errors::dedup_chain,
    provider::{
        json_rpc_error_code,
        mpp::transport::{LazyMppHttpTransport, lazy_mpp_ws_connect},
        redact_url,
    },
};
use alloy_json_rpc::{RequestPacket, ResponsePacket};
use alloy_pubsub::{PubSubConnect, PubSubFrontend};
use alloy_rpc_types_engine::{Claims, JwtSecret};
use alloy_transport::{
    Authorization, BoxTransport, TransportError, TransportErrorKind, TransportFut,
    utils::guess_local_url,
};
use alloy_transport_ipc::IpcConnect;
use alloy_transport_ws::WsConnect;
use eyre::Chain;
use mpp::client::HttpError as MppHttpError;
use regex::{Captures, Regex};
use reqwest::header::{HeaderName, HeaderValue};
use std::{
    error::Error as StdError,
    fmt, io,
    path::PathBuf,
    str::FromStr,
    sync::{Arc, LazyLock},
    task::{Context, Poll, Waker},
};
use thiserror::Error;
use tokio::{
    runtime::{Handle, Id},
    sync::RwLock,
};
use tower::Service;
use url::Url;

static HTTP_URL_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"(?i)https?://[^\s<>"']+"#).expect("valid URL regex"));

/// An enum representing the different transports that can be used to connect to a runtime.
/// Only meant to be used internally by [RuntimeTransport].
#[derive(Clone, Debug)]
pub enum InnerTransport {
    /// HTTP transport with lazy MPP 402 handling.
    ///
    /// Unless MPP is disabled, for known Tempo endpoints the MPP layer additionally
    /// runs Tempo ID's device login on a 402 when no local access key
    /// is configured (see [`crate::tempo::ensure_access_key`]).
    Http(LazyMppHttpTransport),
    /// WebSocket transport
    Ws(PubSubFrontend),
    /// IPC transport
    Ipc(PubSubFrontend),
}

/// Error type for the runtime transport.
#[derive(Error, Debug)]
pub enum RuntimeTransportError {
    /// Internal transport error
    #[error("Internal transport error: {0} with {1}")]
    TransportError(TransportError, String),

    /// Invalid URL scheme
    #[error("URL scheme is not supported: {0}")]
    BadScheme(String),

    /// Invalid HTTP header
    #[error("Invalid HTTP header: {0}")]
    BadHeader(String),

    /// Invalid file path
    #[error("Invalid IPC file path: {0}")]
    BadPath(String),

    /// Invalid construction of Http provider
    #[error(transparent)]
    HttpConstructionError(#[from] reqwest::Error),

    /// Invalid JWT
    #[error("Invalid JWT: {0}")]
    InvalidJwt(String),
}

/// Runtime transport that only connects on first request.
///
/// A runtime transport is a custom [`alloy_transport::Transport`] that only connects when the
/// *first* request is made. When the first request is made, it will connect to the runtime using
/// either an HTTP WebSocket, or IPC transport depending on the URL used.
/// Retries for rate-limiting and timeout-related errors are handled by an external
/// client layer (e.g., `RetryBackoffLayer`) when configured.
#[derive(Clone, Debug)]
pub struct RuntimeTransport {
    /// The connection to the URL, established by the first request on each runtime.
    connection: Arc<RwLock<Connection>>,
    /// The URL to connect to.
    url: Url,
    /// The headers to use for requests.
    headers: Vec<String>,
    /// The JWT to use for requests.
    jwt: Option<String>,
    /// The timeout for requests.
    timeout: std::time::Duration,
    /// Whether to accept invalid certificates.
    accept_invalid_certs: bool,
    /// Whether to disable automatic proxy detection.
    no_proxy: bool,
    /// Whether to disable MPP: no `MPP_API_KEY` `x-api-key` header and no 402 payments.
    no_mpp: bool,
}

/// The connection state of a [RuntimeTransport].
#[derive(Debug)]
enum Connection {
    /// No request has connected yet.
    Disconnected,
    /// Connected from the Tokio runtime with ID `runtime`.
    ///
    /// Connections may own tasks and I/O resources on their originating runtime, so a request
    /// from another runtime reconnects.
    Connected { runtime: Id, transport: InnerTransport },
}

impl Connection {
    /// Returns the transport if it was connected from `runtime` and can still send requests.
    ///
    /// A WebSocket or IPC service stops for good once it runs out of reconnect attempts, so a
    /// request after that reconnects.
    fn transport_for(&self, runtime: Id) -> Option<InnerTransport> {
        match self {
            Self::Connected { runtime: connected, transport } if *connected == runtime => {
                match transport {
                    InnerTransport::Ws(pubsub) | InnerTransport::Ipc(pubsub)
                        if matches!(
                            pubsub.clone().poll_ready(&mut Context::from_waker(Waker::noop())),
                            Poll::Ready(Err(_))
                        ) =>
                    {
                        None
                    }
                    _ => Some(transport.clone()),
                }
            }
            Self::Connected { .. } | Self::Disconnected => None,
        }
    }
}

/// A builder for [RuntimeTransport].
#[derive(Debug)]
pub struct RuntimeTransportBuilder {
    url: Url,
    headers: Vec<String>,
    jwt: Option<String>,
    timeout: std::time::Duration,
    accept_invalid_certs: bool,
    no_proxy: bool,
    no_mpp: bool,
}

impl RuntimeTransportBuilder {
    /// Create a new builder with the given URL.
    pub const fn new(url: Url) -> Self {
        Self {
            url,
            headers: vec![],
            jwt: None,
            timeout: REQUEST_TIMEOUT,
            accept_invalid_certs: false,
            no_proxy: false,
            no_mpp: false,
        }
    }

    /// Set the URL for the transport.
    pub fn with_headers(mut self, headers: Vec<String>) -> Self {
        self.headers = headers;
        self
    }

    /// Set the JWT for the transport.
    pub fn with_jwt(mut self, jwt: Option<String>) -> Self {
        self.jwt = jwt;
        self
    }

    /// Set the timeout for the transport.
    pub const fn with_timeout(mut self, timeout: std::time::Duration) -> Self {
        self.timeout = timeout;
        self
    }

    /// Set whether to accept invalid certificates.
    pub const fn accept_invalid_certs(mut self, accept_invalid_certs: bool) -> Self {
        self.accept_invalid_certs = accept_invalid_certs;
        self
    }

    /// Set whether to disable automatic proxy detection.
    ///
    /// This can help in sandboxed environments (e.g., Cursor IDE sandbox, macOS App Sandbox)
    /// where system proxy detection via SCDynamicStore causes crashes.
    pub const fn no_proxy(mut self, no_proxy: bool) -> Self {
        self.no_proxy = no_proxy;
        self
    }

    /// Set whether to disable MPP: no `MPP_API_KEY` `x-api-key` header and no 402 payments.
    pub const fn no_mpp(mut self, no_mpp: bool) -> Self {
        self.no_mpp = no_mpp;
        self
    }

    /// Builds the [RuntimeTransport] and returns it in a disconnected state.
    /// The runtime transport will then connect when the first request happens.
    pub fn build(self) -> RuntimeTransport {
        RuntimeTransport {
            connection: Arc::new(RwLock::new(Connection::Disconnected)),
            url: self.url,
            headers: self.headers,
            jwt: self.jwt,
            timeout: self.timeout,
            accept_invalid_certs: self.accept_invalid_certs,
            no_proxy: self.no_proxy,
            no_mpp: self.no_mpp,
        }
    }
}

impl fmt::Display for RuntimeTransport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "RuntimeTransport {}", redact_url(self.url.as_str()))
    }
}

impl RuntimeTransport {
    /// Connects the underlying transport, depending on the URL scheme.
    pub async fn connect(&self) -> Result<InnerTransport, RuntimeTransportError> {
        match self.url.scheme() {
            "http" | "https" => self.connect_http(),
            "ws" | "wss" => self.connect_ws().await,
            "file" => self.connect_ipc().await,
            _ => Err(RuntimeTransportError::BadScheme(self.url.scheme().to_string())),
        }
    }

    fn reqwest_headers(&self) -> Result<reqwest::header::HeaderMap, RuntimeTransportError> {
        let mut headers = reqwest::header::HeaderMap::new();

        // If there's a JWT, add it to the headers if we can decode it.
        if let Some(jwt) = self.jwt.clone() {
            let auth =
                build_auth(jwt).map_err(|e| RuntimeTransportError::InvalidJwt(e.to_string()))?;

            let mut auth_value: HeaderValue =
                HeaderValue::from_str(&auth.to_string()).expect("Header should be valid string");
            auth_value.set_sensitive(true);

            headers.insert(reqwest::header::AUTHORIZATION, auth_value);
        };

        // Add any custom headers.
        // Errors never echo the entry: header values, and malformed names, may hold credentials.
        for header in &self.headers {
            let (key, val) = header.split_once(':').ok_or_else(|| {
                RuntimeTransportError::BadHeader("expected `name: value`".to_string())
            })?;
            let name = HeaderName::from_str(key.trim())
                .map_err(|_| RuntimeTransportError::BadHeader("invalid name".to_string()))?;
            let value = HeaderValue::from_str(val.trim()).map_err(|_| {
                RuntimeTransportError::BadHeader(format!("invalid value for `{name}`"))
            })?;

            headers.insert(name, value);
        }

        if !headers.contains_key(reqwest::header::USER_AGENT) {
            headers.insert(
                reqwest::header::USER_AGENT,
                HeaderValue::from_str(DEFAULT_USER_AGENT)
                    .expect("User-Agent should be valid string"),
            );
        }

        // If MPP_API_KEY is set, attach it as x-api-key for gated MPP proxies.
        // Does not override an explicit x-api-key header from the user.
        if !self.no_mpp
            && !headers.contains_key(HeaderName::from_static("x-api-key"))
            && let Ok(api_key) = std::env::var("MPP_API_KEY")
        {
            let api_key = api_key.trim();
            if !api_key.is_empty() {
                let mut value = HeaderValue::from_str(api_key)
                    .map_err(|_| RuntimeTransportError::BadHeader("MPP_API_KEY".to_string()))?;
                value.set_sensitive(true);
                headers.insert(HeaderName::from_static("x-api-key"), value);
            }
        }

        Ok(headers)
    }

    fn reqwest_client_with_headers(
        &self,
        headers: reqwest::header::HeaderMap,
    ) -> Result<reqwest::Client, RuntimeTransportError> {
        let mut client_builder = reqwest::Client::builder()
            .timeout(self.timeout)
            .danger_accept_invalid_certs(self.accept_invalid_certs);

        // Custom headers and `x-api-key` may contain credentials that reqwest does not strip on
        // redirects, so only same-origin redirects are followed when they are sent.
        if !self.headers.is_empty() || headers.contains_key(HeaderName::from_static("x-api-key")) {
            client_builder =
                client_builder.redirect(reqwest::redirect::Policy::custom(|attempt| {
                    if attempt
                        .previous()
                        .last()
                        .is_some_and(|previous| previous.origin() != attempt.url().origin())
                    {
                        attempt.error("cross-origin RPC redirects are not allowed")
                    } else {
                        reqwest::redirect::Policy::default().redirect(attempt)
                    }
                }));
        }

        // Disable automatic proxy detection if requested. This helps in sandboxed environments
        // (e.g., Cursor IDE sandbox, macOS App Sandbox) where system proxy detection via
        // SCDynamicStore causes crashes. See: https://github.com/foundry-rs/foundry/issues/12733
        if self.no_proxy || guess_local_url(self.url.as_str()) {
            client_builder = client_builder.no_proxy();
        }

        client_builder = client_builder.default_headers(headers);

        Ok(client_builder.build()?)
    }

    /// Creates a new reqwest client from this transport.
    pub fn reqwest_client(&self) -> Result<reqwest::Client, RuntimeTransportError> {
        self.reqwest_client_with_headers(self.reqwest_headers()?)
    }

    /// Connects to an HTTP transport with lazy MPP 402 handling.
    fn connect_http(&self) -> Result<InnerTransport, RuntimeTransportError> {
        let headers = self.reqwest_headers()?;
        let client = self.reqwest_client_with_headers(headers.clone())?;
        Ok(InnerTransport::Http(LazyMppHttpTransport::lazy(
            client,
            self.url.clone(),
            headers,
            !self.no_mpp,
        )))
    }

    /// Connects to a WS transport.
    ///
    /// Uses the canonical Alloy MPP WebSocket transport when the endpoint is a
    /// known MPP service; it only pays challenges when MPP is not disabled.
    /// Otherwise falls back to alloy's plain [`WsConnect`] with zero overhead.
    async fn connect_ws(&self) -> Result<InnerTransport, RuntimeTransportError> {
        let auth = self
            .jwt
            .as_ref()
            .map(|jwt| build_auth(jwt.clone()))
            .transpose()
            .map_err(|e| RuntimeTransportError::InvalidJwt(e.to_string()))?;

        let service = if mpp_rpc_alias(&self.url).is_some() {
            let mut ws = lazy_mpp_ws_connect(&self.url, !self.no_mpp);
            if let Some(auth) = auth {
                ws = ws.with_auth(auth);
            }
            ws.into_service().await.map_err(|e| {
                RuntimeTransportError::TransportError(e, redact_url(self.url.as_str()))
            })?
        } else {
            // Longer than the request deadline, so a stalled first connect fails with the timeout
            // that `is_transient_transport_error` recognizes, while reconnects stay bounded.
            let mut ws = WsConnect::new(self.url.to_string())
                .with_connect_timeout(self.timeout.saturating_mul(2));
            if let Some(auth) = auth {
                ws = ws.with_auth(auth);
            }
            ws.into_service().await.map_err(|e| {
                RuntimeTransportError::TransportError(e, redact_url(self.url.as_str()))
            })?
        };

        Ok(InnerTransport::Ws(service))
    }

    /// Connects to an IPC transport.
    async fn connect_ipc(&self) -> Result<InnerTransport, RuntimeTransportError> {
        let path = url_to_file_path(&self.url)
            .map_err(|_| RuntimeTransportError::BadPath(self.url.to_string()))?;
        let ipc_connector = IpcConnect::new(path.clone());
        let ipc = ipc_connector.into_service().await.map_err(|e| {
            RuntimeTransportError::TransportError(e, path.clone().display().to_string())
        })?;
        Ok(InnerTransport::Ipc(ipc))
    }

    /// Sends a request using the underlying transport.
    /// If this is the first request, it will connect to the appropriate transport depending on the
    /// URL scheme. Retries are performed by an external client layer (e.g., `RetryBackoffLayer`),
    /// if such a layer is configured by the caller.
    /// For sending the actual request, this action is delegated down to the
    /// underlying transport through Tower's [tower::Service::call]. See tower's [tower::Service]
    /// trait for more information.
    pub fn request(&self, req: RequestPacket) -> TransportFut<'static> {
        let this = self.clone();
        let limit = self.timeout;
        let pubsub = !matches!(self.url.scheme(), "http" | "https");
        let request = async move {
            let runtime = Handle::current().id();
            let connected = this.connection.read().await.transport_for(runtime);
            let transport = match connected {
                Some(transport) => transport,
                None => {
                    let mut connection = this.connection.write().await;
                    // Another request may have connected while waiting for the write lock.
                    match connection.transport_for(runtime) {
                        Some(transport) => transport,
                        None => {
                            let transport =
                                this.connect().await.map_err(TransportErrorKind::custom)?;
                            *connection =
                                Connection::Connected { runtime, transport: transport.clone() };
                            transport
                        }
                    }
                }
            };

            match transport {
                InnerTransport::Http(mut http) => http
                    .call(req)
                    .await
                    .map_err(|error| format_http_transport_error(error, &this.url)),
                InnerTransport::Ws(mut ws) => ws.call(req).await,
                InnerTransport::Ipc(mut ipc) => ipc.call(req).await,
            }
        };
        if !pubsub {
            return Box::pin(request);
        }
        // Reqwest enforces the timeout on HTTP. A WebSocket or IPC request gets one deadline that
        // also covers waiting for and opening the connection, since it waits forever without it.
        Box::pin(async move {
            tokio::time::timeout(limit, request)
                .await
                .unwrap_or_else(|_| Err(TransportErrorKind::timeout(limit)))
        })
    }

    /// Convert this transport into a boxed trait object.
    pub fn boxed(self) -> BoxTransport {
        BoxTransport::new(self)
    }
}

/// Returns the network alias for a known Tempo payment endpoint.
fn mpp_rpc_alias(url: &Url) -> Option<&'static str> {
    let host = url.host_str()?;
    if host.ends_with(".mpp.tempo.xyz") {
        Some("tempo")
    } else if host.ends_with(".mpp.moderato.tempo.xyz") {
        Some("moderato")
    } else {
        None
    }
}

fn append_public_rpc_hint(message: &mut String, endpoint: &Url) {
    if let Some(url) = mpp_rpc_alias(endpoint).and_then(foundry_config::builtin_rpc_url) {
        message.push_str("\n\nFor public RPC access, use --rpc-url ");
        message.push_str(url);
    }
}

fn format_http_transport_error(mut error: TransportError, endpoint: &Url) -> TransportError {
    if let alloy_json_rpc::RpcError::Transport(TransportErrorKind::HttpError(http)) = &mut error
        && matches!(http.status, 401 | 402)
    {
        append_public_rpc_hint(&mut http.body, endpoint);
    }
    let alloy_json_rpc::RpcError::Transport(TransportErrorKind::Custom(source)) = &error else {
        return error;
    };
    let safe_endpoint = redact_url(endpoint.as_str());

    let source: &(dyn StdError + 'static) = source.as_ref();
    // An error that shows its source in its own message, as mpp's payment errors do, would
    // otherwise repeat it.
    let mut message = dedup_chain(source).join(": ");
    let transient = Chain::new(source).any(|source| {
        source.downcast_ref::<reqwest::Error>().is_some_and(|error| {
            error.is_connect() || error.is_timeout() || error.is_request() || error.is_body()
        })
    });
    if Chain::new(source).any(|cause| {
        matches!(
            cause.downcast_ref::<MppHttpError>(),
            Some(MppHttpError::Payment(_) | MppHttpError::NoSupportedChallenge(_))
        )
    }) {
        append_public_rpc_hint(&mut message, endpoint);
    }
    let message = HTTP_URL_RE.replace_all(&message, |captures: &Captures<'_>| {
        let candidate = &captures[0];
        let Ok(url) = Url::parse(candidate) else { return candidate.to_owned() };
        if url.host() == endpoint.host()
            && url.port_or_known_default() == endpoint.port_or_known_default()
        {
            safe_endpoint.clone()
        } else {
            candidate.to_owned()
        }
    });
    TransportErrorKind::custom(RedactedHttpError { message: message.into_owned(), transient })
}

/// An HTTP transport error without its source, which could reveal the endpoint.
#[derive(Debug, Error)]
#[error("{message}")]
struct RedactedHttpError {
    message: String,
    /// Whether the connection failed, closed before the response was read, or timed out, so the
    /// request may succeed later.
    transient: bool,
}

/// Returns whether a request failed in transport so that sending it again may succeed: an HTTP
/// server error, a timeout or rate limit, also one that rejects a WebSocket handshake, a
/// connection that failed or closed before the response was read, or a WebSocket or IPC
/// connection that failed, stopped, or timed out.
///
/// Error responses, also those in an HTTP error body, other HTTP client errors, and requests the
/// client rejects, such as a disallowed redirect, are not transient. Neither is a server error in
/// answer to a paid request, which would pay again.
pub fn is_transient_transport_error(error: &TransportError) -> bool {
    let Some(kind) = error.as_transport_err() else { return false };
    // A WebSocket or IPC service that stopped reconnects on the next request, and a WebSocket or
    // IPC request that timed out may get a response next time.
    if kind.is_backend_gone() || kind.is_timeout() {
        return true;
    }
    if let Some(http) = kind.as_http_error() {
        return is_transient_http_status(http.status) && json_rpc_error_code(error).is_none();
    }
    let TransportErrorKind::Custom(source) = kind else { return false };
    if let Some(error) = source.downcast_ref::<RedactedHttpError>() {
        return error.transient;
    }
    // A WebSocket or IPC connection that failed to connect.
    if let Some(error) = source.downcast_ref::<RuntimeTransportError>() {
        let RuntimeTransportError::TransportError(error, _) = error else { return false };
        return is_transient_transport_error(error);
    }
    // A WebSocket or IPC socket error, also the last one a stopped service hands to the requests
    // it could not send, or the last error a retry layer gave up on. Invalid data, such as a
    // rejected TLS certificate, does not go away on its own.
    let mut cause: Option<&(dyn StdError + 'static)> = Some(source.as_ref());
    while let Some(error) = cause {
        if let Some(error) = error.downcast_ref::<io::Error>() {
            return error.kind() != io::ErrorKind::InvalidData;
        }
        // A WebSocket handshake the server answered with an HTTP error.
        if let Some(tungstenite::Error::Http(response)) = error.downcast_ref() {
            return is_transient_http_status(response.status().as_u16());
        }
        if let Some(error) = error.downcast_ref::<TransportError>() {
            return is_transient_transport_error(error);
        }
        cause = error.source();
    }
    false
}

/// Returns whether a request that failed with this HTTP status may succeed later: a server
/// error, a timeout, or a rate limit.
const fn is_transient_http_status(status: u16) -> bool {
    status >= 500 || matches!(status, 408 | 429)
}

/// Returns the status of a request that failed with an HTTP error, also after a retry layer gave
/// up on it.
///
/// Report it instead of the error when the response body may echo secrets, such as an API key in
/// the endpoint path.
pub fn http_error_status(error: &TransportError) -> Option<u16> {
    let kind = error.as_transport_err()?;
    if let Some(http) = kind.as_http_error() {
        return Some(http.status);
    }
    let (TransportErrorKind::Custom(source) | TransportErrorKind::NonRetryable(source)) = kind
    else {
        return None;
    };
    source.source()?.downcast_ref::<TransportError>().and_then(http_error_status)
}

impl tower::Service<RequestPacket> for RuntimeTransport {
    type Response = ResponsePacket;
    type Error = TransportError;
    type Future = TransportFut<'static>;

    #[inline]
    fn poll_ready(
        &mut self,
        _cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Result<(), Self::Error>> {
        std::task::Poll::Ready(Ok(()))
    }

    #[inline]
    fn call(&mut self, req: RequestPacket) -> Self::Future {
        self.request(req)
    }
}

impl tower::Service<RequestPacket> for &RuntimeTransport {
    type Response = ResponsePacket;
    type Error = TransportError;
    type Future = TransportFut<'static>;

    #[inline]
    fn poll_ready(
        &mut self,
        _cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Result<(), Self::Error>> {
        std::task::Poll::Ready(Ok(()))
    }

    #[inline]
    fn call(&mut self, req: RequestPacket) -> Self::Future {
        self.request(req)
    }
}

fn build_auth(jwt: String) -> eyre::Result<Authorization> {
    // Decode jwt from hex, then generate claims (iat with current timestamp)
    let secret = JwtSecret::from_hex(jwt)?;
    let claims = Claims::default();
    let token = secret.encode(&claims)?;

    let auth = Authorization::Bearer(token);

    Ok(auth)
}

#[cfg(windows)]
fn url_to_file_path(url: &Url) -> Result<PathBuf, ()> {
    const PREFIX: &str = "file:///pipe/";

    let url_str = url.as_str();

    if let Some(pipe_name) = url_str.strip_prefix(PREFIX) {
        let pipe_path = format!(r"\\.\pipe\{pipe_name}");
        return Ok(PathBuf::from(pipe_path));
    }

    url.to_file_path()
}

#[cfg(not(windows))]
fn url_to_file_path(url: &Url) -> Result<PathBuf, ()> {
    url.to_file_path()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::provider::mpp::transport::LazyAccountsProvider;
    use alloy_json_rpc::{Id as RpcId, Request};
    use alloy_transport::SharedTransportError;
    use axum::{Json, Router, routing::post};
    use mpp::{
        client::PaymentProvider,
        protocol::core::{Base64UrlJson, IntentName, MethodName, PaymentChallenge},
    };
    use reqwest::header::HeaderMap;
    use serde_json::{Value, json};
    use std::time::Duration;
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        runtime::Builder,
        sync::Notify,
        time::timeout,
    };

    #[cfg(unix)]
    use std::sync::atomic::{AtomicUsize, Ordering};
    #[cfg(unix)]
    use tokio::{net::UnixListener, sync::mpsc};

    /// Wraps the last error like a retry layer that ran out of retries.
    #[derive(Debug, Error)]
    #[error("max retries exceeded")]
    struct RetriesExhausted(#[source] TransportError);

    #[derive(Debug, Error)]
    #[error("request to https://example.com/private-api-key failed")]
    struct ProviderError {
        #[source]
        source: io::Error,
    }

    #[test]
    fn public_rpc_hint_only_for_tempo_payment_failures() {
        for (host, status, expected) in [
            (
                "rpc.mpp.moderato.tempo.xyz",
                401,
                "denied\n\nFor public RPC access, use --rpc-url https://rpc.moderato.tempo.xyz",
            ),
            (
                "rpc.mpp.tempo.xyz",
                402,
                "denied\n\nFor public RPC access, use --rpc-url https://rpc.tempo.xyz",
            ),
            ("rpc.mpp.tempo.xyz", 429, "denied"),
            ("rpc.mpp.tempo.xyz.example.org", 402, "denied"),
        ] {
            let endpoint = Url::parse(&format!("https://{host}")).unwrap();
            let error = TransportErrorKind::http_error(status, "denied".to_owned());
            let error = format_http_transport_error(error, &endpoint);
            let http = error.as_transport_err().unwrap().as_http_error().unwrap();
            assert_eq!(http.status, status);
            assert_eq!(http.body, expected);
        }

        let endpoint = Url::parse("https://rpc.mpp.tempo.xyz").unwrap();
        let error = TransportErrorKind::custom(MppHttpError::NoSupportedChallenge("unpaid".into()));
        let error = format_http_transport_error(error, &endpoint);
        let TransportErrorKind::Custom(source) = error.as_transport_err().unwrap() else {
            panic!("expected a custom error");
        };
        assert_eq!(
            source.to_string(),
            "unpaid\n\nFor public RPC access, use --rpc-url https://rpc.tempo.xyz"
        );
    }

    #[test]
    fn http_transport_errors_preserve_provider_guidance() {
        let endpoint =
            Url::parse("https://user:password@example.com/private-api-key?token=secret").unwrap();
        let error = TransportErrorKind::custom(ProviderError {
            source: io::Error::other(
                "Authorize an access key with:\n  cast tempo login --no-browser",
            ),
        });

        let report = format_http_transport_error(error, &endpoint).to_string();

        assert!(report.contains("https://example.com/"));
        assert!(report.contains("cast tempo login --no-browser"));
        assert!(!report.contains("password"));
        assert!(!report.contains("private-api-key"));
        assert!(!report.contains("secret"));
    }

    /// Wraps a payment error as mpp's HTTP transport does.
    #[derive(Debug, Error)]
    #[error("MPP HTTP request to https://rpc.mpp.tempo.xyz/ failed")]
    struct MppHttpRequestError(#[source] mpp::client::HttpError);

    #[tokio::test(flavor = "multi_thread")]
    async fn unpaid_402_shows_login_guidance_once() {
        let _guard = crate::tempo::test_env_mutex().lock().await;
        let directory = tempfile::tempdir().unwrap();
        // SAFETY: serialized with every other test that mutates TEMPO_HOME.
        unsafe { std::env::set_var(crate::tempo::TEMPO_HOME_ENV, directory.path()) };
        let challenge = PaymentChallenge::new(
            "test",
            "rpc.mpp.tempo.xyz",
            MethodName::new("tempo"),
            IntentName::new("charge"),
            Base64UrlJson::from_value(&json!({
                "amount": "1000",
                "currency": "0x20c0000000000000000000000000000000000000",
                "recipient": "0x0000000000000000000000000000000000000001",
                "methodDetails": {"chainId": 42431}
            }))
            .unwrap(),
        );
        // An empty store has no key that can pay, which mpp reports as a payment error.
        let provider = LazyAccountsProvider::new("https://rpc.mpp.tempo.xyz".to_owned(), true);
        let payment = provider.pay(&challenge).await.unwrap_err();
        // SAFETY: serialized with every other test that mutates TEMPO_HOME.
        unsafe { std::env::remove_var(crate::tempo::TEMPO_HOME_ENV) };

        // mpp shows the payment error in its own message and as its source.
        let error = TransportErrorKind::custom(MppHttpRequestError(
            mpp::client::HttpError::Payment(payment),
        ));
        let endpoint = Url::parse("https://rpc.mpp.tempo.xyz").unwrap();
        assert_eq!(
            format_http_transport_error(error, &endpoint).to_string(),
            "MPP HTTP request to https://rpc.mpp.tempo.xyz/ failed: payment failed: Invalid \
             configuration: RPC endpoint returned HTTP 402 Payment Required, but Foundry's Tempo \
             Accounts store has no access key that can pay it\n\nAuthorize an access key \
             with:\n  cast tempo login --chain-id 42431\n\nIn a headless environment, use:\n  \
             cast tempo login --chain-id 42431 --no-browser\n\n\
             For public RPC access, use --rpc-url https://rpc.tempo.xyz"
        );
    }

    #[test]
    fn http_transport_errors_redact_endpoint_paths() {
        let endpoint =
            Url::parse("https://user:password@example.com/private-api-key?token=secret").unwrap();
        let error = TransportErrorKind::custom_str(concat!(
            "request to https://example.com/private-api-key failed: connection refused\n\n",
            "Authorize an access key with:\n  cast tempo login"
        ));

        let error = format_http_transport_error(error, &endpoint);
        let report = error.to_string();

        assert!(report.contains("https://example.com/"));
        assert!(!report.contains("password"));
        assert!(!report.contains("private-api-key"));
        assert!(!report.contains("secret"));
        assert!(report.to_lowercase().contains("connection refused"));
        assert!(report.contains("cast tempo login"));
    }

    #[test]
    fn http_transport_errors_redact_normalized_endpoint_variants() {
        let endpoint =
            Url::parse("https://user:password@example.com/private-api-key?token=secret").unwrap();
        let error = TransportErrorKind::custom_str(
            "request to https://USER:normalized@example.com:443/different%2Fpath?key=other failed",
        );

        let report = format_http_transport_error(error, &endpoint).to_string();

        assert!(report.contains("https://example.com/"));
        assert!(!report.contains("normalized"));
        assert!(!report.contains("different"));
        assert!(!report.contains("other"));
    }

    #[tokio::test]
    async fn websocket_error_redacts_url_credentials() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        drop(listener);
        let url = Url::parse(&format!(
            "ws://user:password@{address}/private-api-key?token=secret#fragment"
        ))
        .unwrap();
        let transport = RuntimeTransportBuilder::new(url).build();

        let error = transport.connect_ws().await.unwrap_err().to_string();

        assert!(error.contains(&format!("ws://{address}/")));
        assert!(!error.contains("user"));
        assert!(!error.contains("password"));
        assert!(!error.contains("private-api-key"));
        assert!(!error.contains("secret"));
    }

    #[tokio::test]
    async fn test_user_agent_header() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = Url::parse(&format!("http://{}", listener.local_addr().unwrap())).unwrap();

        let http_handler = axum::routing::get(|actual_headers: HeaderMap| {
            let user_agent = HeaderName::from_str("User-Agent").unwrap();
            assert_eq!(actual_headers[user_agent], HeaderValue::from_str("test-agent").unwrap());

            async { "" }
        });

        let server_task = tokio::spawn(async move {
            axum::serve(listener, http_handler.into_make_service()).await.unwrap()
        });

        let transport = RuntimeTransportBuilder::new(url.clone())
            .with_headers(vec!["User-Agent: test-agent".to_string()])
            .build();
        let inner = transport.connect_http().unwrap();

        match inner {
            InnerTransport::Http(http) => {
                let _ = http.client().get(url).send().await.unwrap();

                // assert inside http_handler
            }
            _ => unreachable!(),
        }

        server_task.abort();
    }

    #[tokio::test]
    async fn connect_rejects_invalid_jwt() {
        for scheme in ["http", "https", "ws", "wss"] {
            for jwt in ["not-hex", "00"] {
                let url = Url::parse(&format!("{scheme}://127.0.0.1:0")).unwrap();
                let transport =
                    RuntimeTransportBuilder::new(url).with_jwt(Some(jwt.to_string())).build();

                let error = transport.connect().await.unwrap_err();

                assert!(
                    matches!(error, RuntimeTransportError::InvalidJwt(_)),
                    "expected InvalidJwt for {scheme} with {jwt:?}, got {error:?}"
                );
            }
        }
    }

    #[tokio::test]
    async fn pending_request_does_not_block_another_runtime() {
        let started = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = Url::parse(&format!("http://{}", listener.local_addr().unwrap())).unwrap();
        let router = Router::new().route(
            "/",
            post({
                let started = started.clone();
                let release = release.clone();
                move |Json(request): Json<Value>| {
                    let started = started.clone();
                    let release = release.clone();
                    async move {
                        if request["method"] == "hold" {
                            started.notify_one();
                            release.notified().await;
                        }
                        Json(json!({"jsonrpc": "2.0", "id": request["id"], "result": "0x1"}))
                    }
                }
            }),
        );
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let transport = RuntimeTransportBuilder::new(url).build();
        let ready =
            RequestPacket::from(Request::new("ready", RpcId::Number(1), ()).serialize().unwrap());
        transport.request(ready.clone()).await.unwrap();
        let hold = Request::new("hold", RpcId::Number(2), ()).serialize().unwrap().into();
        let pending = tokio::spawn(transport.request(hold));
        started.notified().await;

        let result =
            tokio::task::spawn_blocking(move || {
                Builder::new_current_thread().enable_all().build().unwrap().block_on(async {
                    timeout(Duration::from_secs(2), transport.request(ready)).await
                })
            })
            .await
            .unwrap();
        release.notify_one();
        pending.await.unwrap().unwrap();
        server.abort();
        result.expect("another runtime waited for an in-flight request").unwrap();
    }

    #[test]
    fn bad_header_errors_omit_header_contents() {
        for (header, expected) in [
            ("Authorization Bearer secret", "Invalid HTTP header: expected `name: value`"),
            ("x-api-key=secret: value", "Invalid HTTP header: invalid name"),
            (
                "Authorization: Bearer\nsecret",
                "Invalid HTTP header: invalid value for `authorization`",
            ),
        ] {
            let transport = RuntimeTransportBuilder::new(Url::parse("http://127.0.0.1").unwrap())
                .with_headers(vec![header.to_string()])
                .build();

            let error = transport.reqwest_headers().unwrap_err().to_string();

            assert_eq!(error, expected, "for {header:?}");
        }
    }

    #[tokio::test]
    async fn classifies_transient_transport_errors() {
        let request = || -> RequestPacket {
            Request::new("eth_chainId", RpcId::Number(1), ()).serialize().unwrap().into()
        };

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let closed = Url::parse(&format!("http://{}", listener.local_addr().unwrap())).unwrap();
        drop(listener);
        let refused = RuntimeTransportBuilder::new(closed).build().request(request()).await;
        assert!(is_transient_transport_error(&refused.unwrap_err()));

        // A server that closes the connection before it responds.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = Url::parse(&format!("http://{}", listener.local_addr().unwrap())).unwrap();
        let server = tokio::spawn(async move {
            loop {
                drop(listener.accept().await.unwrap());
            }
        });
        let dropped = RuntimeTransportBuilder::new(url).build().request(request()).await;
        server.abort();
        assert!(is_transient_transport_error(&dropped.unwrap_err()));

        // A server that closes the connection while it sends the response body.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = Url::parse(&format!("http://{}", listener.local_addr().unwrap())).unwrap();
        let server = tokio::spawn(async move {
            loop {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut request = [0; 4096];
                let _ = stream.read(&mut request).await;
                let _ = stream.write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 100\r\n\r\n{").await;
            }
        });
        let truncated = RuntimeTransportBuilder::new(url).build().request(request()).await;
        server.abort();
        assert!(is_transient_transport_error(&truncated.unwrap_err()));

        // A cross-origin redirect is refused while custom headers are set.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = Url::parse(&format!("http://{}", listener.local_addr().unwrap())).unwrap();
        let router = Router::new().route(
            "/",
            post(|| async { axum::response::Redirect::temporary("http://localhost:1/") }),
        );
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let transport =
            RuntimeTransportBuilder::new(url).with_headers(vec!["x-test: 1".to_string()]).build();
        let redirected = transport.request(request()).await;
        server.abort();
        assert!(!is_transient_transport_error(&redirected.unwrap_err()));

        // A WebSocket connection that fails, and the errors of a WebSocket or IPC service that
        // stopped: the last socket error it hands to pending requests, and later sends.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let closed = Url::parse(&format!("ws://{}", listener.local_addr().unwrap())).unwrap();
        drop(listener);
        let refused = RuntimeTransportBuilder::new(closed).build().request(request()).await;
        assert!(is_transient_transport_error(&refused.unwrap_err()));

        // A WebSocket handshake the server rejects, transient for the same statuses as HTTP.
        for (status, transient) in [(503, true), (429, true), (401, false)] {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let url = Url::parse(&format!("ws://{}", listener.local_addr().unwrap())).unwrap();
            let server = tokio::spawn(async move {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut request = [0; 4096];
                let _ = stream.read(&mut request).await;
                let response = format!("HTTP/1.1 {status} Rejected\r\ncontent-length: 0\r\n\r\n");
                let _ = stream.write_all(response.as_bytes()).await;
                // Hold the socket until the client hangs up, so unread bytes do not reset it.
                let _ = stream.read(&mut request).await;
            });
            let rejected = RuntimeTransportBuilder::new(url).build().request(request()).await;
            server.abort();
            assert_eq!(is_transient_transport_error(&rejected.unwrap_err()), transient, "{status}");
        }

        let socket_error =
            TransportErrorKind::custom(io::Error::from(io::ErrorKind::ConnectionRefused));
        assert!(is_transient_transport_error(&SharedTransportError::new(socket_error).to_error()));
        assert!(is_transient_transport_error(&TransportErrorKind::backend_gone()));
        let certificate_error =
            io::Error::new(io::ErrorKind::InvalidData, "invalid peer certificate");
        assert!(!is_transient_transport_error(&TransportErrorKind::custom(certificate_error)));
        assert!(!is_transient_transport_error(&TransportErrorKind::non_retryable_str("bad auth")));
        assert!(!is_transient_transport_error(&TransportErrorKind::custom_str(
            "subscription not found"
        )));

        let error_response =
            r#"{"jsonrpc":"2.0","id":1,"error":{"code":-32000,"message":"missing trie node"}}"#;
        for (status, body, transient) in [
            (502, "bad gateway", true),
            (408, "", true),
            (429, "", true),
            (403, "", false),
            (500, error_response, false),
        ] {
            let error = TransportErrorKind::http_error(status, body.to_string());
            assert_eq!(is_transient_transport_error(&error), transient, "{status}");
            let exhausted = TransportErrorKind::custom(RetriesExhausted(error));
            assert_eq!(is_transient_transport_error(&exhausted), transient, "{status}");
            assert_eq!(http_error_status(&exhausted), Some(status));
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn reconnects_after_pubsub_service_stops() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("node.ipc");
        let listener = UnixListener::bind(&path).unwrap();
        let connections = Arc::new(AtomicUsize::new(0));
        let accepted = connections.clone();
        let server = tokio::spawn(async move {
            loop {
                let (mut stream, _) = listener.accept().await.unwrap();
                accepted.fetch_add(1, Ordering::Relaxed);
                tokio::spawn(async move {
                    let mut buf = Vec::new();
                    let mut chunk = [0; 4096];
                    while let Ok(n @ 1..) = stream.read(&mut chunk).await {
                        buf.extend_from_slice(&chunk[..n]);
                        let mut requests =
                            serde_json::Deserializer::from_slice(&buf).into_iter::<Value>();
                        let mut responses = Vec::new();
                        for request in requests.by_ref().map_while(Result::ok) {
                            let response =
                                json!({"jsonrpc": "2.0", "id": request["id"], "result": "0x1"});
                            responses.extend(serde_json::to_vec(&response).unwrap());
                        }
                        buf.drain(..requests.byte_offset());
                        stream.write_all(&responses).await.unwrap();
                    }
                });
            }
        });
        let transport = RuntimeTransportBuilder::new(Url::from_file_path(&path).unwrap()).build();
        // A frontend whose pubsub service has stopped, as after it runs out of reconnect attempts.
        let (stopped, _) = mpsc::unbounded_channel();
        *transport.connection.write().await = Connection::Connected {
            runtime: Handle::current().id(),
            transport: InnerTransport::Ipc(PubSubFrontend::new(stopped)),
        };

        let request = Request::new("eth_chainId", RpcId::Number(1), ()).serialize().unwrap();
        for _ in 0..2 {
            let response = transport.request(request.clone().into()).await;
            let ResponsePacket::Single(response) = response.unwrap() else { unreachable!() };
            assert_eq!(response.payload.as_success().unwrap().get(), r#""0x1""#);
        }
        server.abort();
        // The live connection is reused, since reconnecting each request costs a handshake.
        assert_eq!(connections.load(Ordering::Relaxed), 1);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn pubsub_request_times_out() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("node.ipc");
        let listener = UnixListener::bind(&path).unwrap();
        // A node that reads requests and never answers them.
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut chunk = [0; 4096];
            while let Ok(1..) = stream.read(&mut chunk).await {}
        });
        let transport = RuntimeTransportBuilder::new(Url::from_file_path(&path).unwrap())
            .with_timeout(Duration::from_millis(200))
            .build();

        let request = Request::new("eth_chainId", RpcId::Number(1), ()).serialize().unwrap();
        let response = timeout(Duration::from_secs(10), transport.request(request.into()))
            .await
            .expect("request outlived its timeout");
        server.abort();
        let error = response.unwrap_err();
        assert!(matches!(error, TransportError::Transport(TransportErrorKind::Timeout(_))));
        // Like an HTTP timeout, so an anvil fork defers the transaction instead of skipping it.
        assert!(is_transient_transport_error(&error));
    }

    #[tokio::test]
    async fn websocket_handshake_times_out() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = Url::parse(&format!("ws://{}", listener.local_addr().unwrap())).unwrap();
        // A node that accepts the connection and never answers the WebSocket upgrade.
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut chunk = [0; 4096];
            while let Ok(1..) = stream.read(&mut chunk).await {}
        });
        let transport =
            RuntimeTransportBuilder::new(url).with_timeout(Duration::from_millis(200)).build();

        let request = Request::new("eth_chainId", RpcId::Number(1), ()).serialize().unwrap();
        let response = timeout(Duration::from_secs(5), transport.request(request.into()))
            .await
            .expect("request outlived its timeout");
        server.abort();
        let error = response.unwrap_err();
        assert!(matches!(error, TransportError::Transport(TransportErrorKind::Timeout(_))));
        assert!(is_transient_transport_error(&error));
    }
}
