//! Retries of failed RPC requests.

use alloy_json_rpc::{RequestPacket, ResponsePacket};
use alloy_transport::{
    TransportError, TransportFut,
    layers::{RateLimitRetryPolicy, RetryBackoffLayer, RetryBackoffService, RetryPolicy},
};
use std::{
    task::{Context, Poll, ready},
    time::Duration,
};
use tower::{Layer, Service};

use super::json_rpc_error_code;

/// A layer that retries requests with backoff, as [`RequestRetryPolicy`] decides for each request.
#[derive(Clone, Copy, Debug)]
pub(super) struct RetryLayer {
    max_retry: u32,
    initial_backoff: u64,
    compute_units_per_second: u64,
}

impl RetryLayer {
    /// Creates a layer that retries a request up to `max_retry` times, waiting `initial_backoff`
    /// milliseconds unless the endpoint asks for another delay.
    pub(super) const fn new(
        max_retry: u32,
        initial_backoff: u64,
        compute_units_per_second: u64,
    ) -> Self {
        Self { max_retry, initial_backoff, compute_units_per_second }
    }
}

impl<S: Clone> Layer<S> for RetryLayer {
    type Service = RetryService<S>;

    fn layer(&self, inner: S) -> Self::Service {
        let service = |inner, repeatable| {
            RetryBackoffLayer::new_with_policy(
                self.max_retry,
                self.initial_backoff,
                self.compute_units_per_second,
                RequestRetryPolicy { repeatable },
            )
            .layer(inner)
        };
        RetryService { repeatable: service(inner.clone(), true), other: service(inner, false) }
    }
}

/// The service of [`RetryLayer`].
///
/// A [`RetryPolicy`] only sees the error, so each kind of request has its own service.
#[derive(Clone, Debug)]
pub(super) struct RetryService<S> {
    repeatable: RetryBackoffService<S, RequestRetryPolicy>,
    other: RetryBackoffService<S, RequestRetryPolicy>,
}

impl<S> Service<RequestPacket> for RetryService<S>
where
    S: Service<
            RequestPacket,
            Response = ResponsePacket,
            Error = TransportError,
            Future = TransportFut<'static>,
        > + Clone
        + Send
        + 'static,
{
    type Response = ResponsePacket;
    type Error = TransportError;
    type Future = TransportFut<'static>;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        ready!(self.repeatable.poll_ready(cx))?;
        self.other.poll_ready(cx)
    }

    fn call(&mut self, request: RequestPacket) -> Self::Future {
        if RequestRetryPolicy::new(&request).repeatable {
            self.repeatable.call(request)
        } else {
            self.other.call(request)
        }
    }
}

/// Decides whether to retry a request: on the errors [`RateLimitRetryPolicy`] retries, and on a
/// bad gateway if the request is repeatable.
///
/// A gateway also answers with a 502 when it loses the connection to a node that already ran the
/// request. Sending a transaction again would then submit it twice or replace the outcome with an
/// "already known" rejection, so callers that send transactions handle a 502 themselves.
#[derive(Clone, Copy, Debug)]
pub(super) struct RequestRetryPolicy {
    /// Whether every method in the request can run again without another effect.
    repeatable: bool,
}

impl RequestRetryPolicy {
    /// Creates the policy for `request`.
    pub(super) fn new(request: &RequestPacket) -> Self {
        Self { repeatable: request.method_names().all(is_repeatable_method) }
    }
}

impl RetryPolicy for RequestRetryPolicy {
    fn should_retry(&self, error: &TransportError) -> bool {
        RateLimitRetryPolicy::default().should_retry(error)
            || (self.repeatable && is_bad_gateway(error))
    }

    fn backoff_hint(&self, error: &TransportError) -> Option<Duration> {
        RateLimitRetryPolicy::default().backoff_hint(error)
    }
}

/// Returns whether `method` can run again without another effect. Unknown methods can't.
fn is_repeatable_method(method: &str) -> bool {
    match method.split_once('_') {
        Some(("eth", name)) => !name.starts_with("send") && name != "resend",
        Some(("tempo", name)) => matches!(name, "forkSchedule" | "simulateV1"),
        Some((namespace, _)) => {
            matches!(namespace, "consensus" | "debug" | "net" | "trace" | "txpool" | "web3")
        }
        None => false,
    }
}

/// Returns whether a gateway could not get a response from the node behind it.
///
/// A JSON-RPC error in the body is the node's response.
fn is_bad_gateway(error: &TransportError) -> bool {
    error
        .as_transport_err()
        .and_then(|error| error.as_http_error())
        .is_some_and(|error| error.status == 502)
        && json_rpc_error_code(error).is_none()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::provider::ProviderBuilder;
    use alloy_network::AnyNetwork;
    use alloy_provider::Provider;
    use axum::{Json, Router, http::StatusCode, response::IntoResponse, routing::post};
    use serde_json::{Value, json};
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    /// Sends `method` to an endpoint that fails twice with `status` and `body` before it answers.
    /// Returns the result and the number of requests the endpoint got.
    async fn request(
        method: &'static str,
        status: StatusCode,
        body: &'static str,
    ) -> (Result<Value, TransportError>, usize) {
        let calls = Arc::new(AtomicUsize::new(0));
        let router = Router::new().route(
            "/",
            post({
                let calls = calls.clone();
                move |Json(request): Json<Value>| async move {
                    if calls.fetch_add(1, Ordering::Relaxed) < 2 {
                        return (status, body).into_response();
                    }
                    Json(json!({ "jsonrpc": "2.0", "id": request["id"], "result": "0x1" }))
                        .into_response()
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });

        let provider = ProviderBuilder::<AnyNetwork>::new(&url)
            .max_retry(2)
            .initial_backoff(1)
            .build()
            .unwrap();
        let result = provider.raw_request::<_, Value>(method.into(), ()).await;
        server.abort();
        (result, calls.load(Ordering::Relaxed))
    }

    #[tokio::test]
    async fn retries_bad_gateway_for_repeatable_requests() {
        let (result, calls) =
            request("eth_getTransactionReceipt", StatusCode::BAD_GATEWAY, "error code: 502").await;
        assert_eq!(result.unwrap(), json!("0x1"));
        assert_eq!(calls, 3);

        // The node may have run these before the gateway lost its response.
        for method in ["eth_sendRawTransaction", "eth_sendTransaction", "tempo_fundAddress"] {
            let (result, calls) = request(method, StatusCode::BAD_GATEWAY, "error code: 502").await;
            let error = result.unwrap_err();
            let error = error.as_transport_err().and_then(|error| error.as_http_error()).unwrap();
            assert_eq!((error.status, calls), (502, 1), "{method}");
        }

        // The node's own error is not a gateway failure.
        let body =
            r#"{"jsonrpc":"2.0","id":0,"error":{"code":-32000,"message":"missing trie node"}}"#;
        let (result, calls) = request("eth_call", StatusCode::BAD_GATEWAY, body).await;
        assert_eq!((json_rpc_error_code(&result.unwrap_err()), calls), (Some(-32000), 1));
    }

    #[tokio::test]
    async fn retries_unavailable_endpoint_for_every_request() {
        for method in ["eth_getTransactionReceipt", "eth_sendRawTransaction"] {
            let (result, calls) = request(method, StatusCode::SERVICE_UNAVAILABLE, "").await;
            assert_eq!(result.unwrap(), json!("0x1"), "{method}");
            assert_eq!(calls, 3, "{method}");
        }
    }

    #[test]
    fn batch_is_repeatable_if_every_request_is() {
        let batch = |methods: &[&'static str]| {
            let requests = methods.iter().map(|method| {
                alloy_json_rpc::Request::new(*method, alloy_json_rpc::Id::Number(0), ())
                    .serialize()
                    .unwrap()
            });
            RequestRetryPolicy::new(&requests.collect()).repeatable
        };
        assert!(batch(&["eth_chainId", "eth_call"]));
        assert!(!batch(&["eth_chainId", "eth_sendRawTransaction"]));
    }
}
