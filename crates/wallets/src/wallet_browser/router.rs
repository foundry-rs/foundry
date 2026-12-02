use std::sync::Arc;

use alloy_network::Network;
use axum::{
    Router,
    extract::{Request, State},
    http::{HeaderValue, Method, StatusCode, header},
    middleware::{self, Next},
    response::Response,
    routing::{get, post},
};
use tower::ServiceBuilder;
use tower_http::{cors::CorsLayer, set_header::SetResponseHeaderLayer};

use crate::wallet_browser::{handlers, state::BrowserWalletState};

pub async fn build_router<N: Network>(state: Arc<BrowserWalletState<N>>, port: u16) -> Router {
    let api = Router::new()
        .route("/transaction/request", get(handlers::get_next_transaction_request))
        .route("/transaction/response", post(handlers::post_transaction_response))
        .route("/signing/request", get(handlers::get_next_signing_request))
        .route("/signing/response", post(handlers::post_signing_response))
        .route("/chain/request", get(handlers::get_next_chain_switch_request))
        .route("/chain/response", post(handlers::post_chain_switch_response))
        .route("/connection", get(handlers::get_connection_info))
        .route("/connection", post(handlers::post_connection_update))
        .route("/session", get(handlers::get_session_info));

    #[cfg(feature = "tempo")]
    let api = api
        .route("/key-authorization/request", get(handlers::get_next_key_authorization_request))
        .route("/key-authorization/response", post(handlers::post_key_authorization_response));

    let api = api
        .route_layer(middleware::from_fn_with_state(state.clone(), require_session_token))
        .with_state(state.clone());

    let mut origins = vec![format!("http://127.0.0.1:{port}").parse().unwrap()];

    // Allow default port of 5173 in development mode.
    if state.is_development() {
        origins.push("http://localhost:5173".to_string().parse().unwrap());
    }

    let security_headers = ServiceBuilder::new()
        .layer(SetResponseHeaderLayer::if_not_present(
            header::CONTENT_SECURITY_POLICY,
            HeaderValue::from_static(concat!(
                "default-src 'none'; ",
                "object-src 'none'; ",
                "base-uri 'none'; ",
                "frame-ancestors 'none'; ",
                "img-src 'self'; ",
                "font-src 'none'; ",
                "connect-src 'self' https: http: wss: ws:;",
                "style-src 'self'; ",
                "script-src 'self'; ",
                "form-action 'none'; ",
                "worker-src 'none'; ",
                "frame-src 'none';"
            )),
        ))
        .layer(SetResponseHeaderLayer::if_not_present(
            header::REFERRER_POLICY,
            HeaderValue::from_static("no-referrer"),
        ))
        .layer(SetResponseHeaderLayer::if_not_present(
            header::X_CONTENT_TYPE_OPTIONS,
            HeaderValue::from_static("nosniff"),
        ))
        .layer(
            CorsLayer::new()
                .allow_origin(origins)
                .allow_methods([Method::GET, Method::POST, Method::OPTIONS])
                .allow_headers([header::CONTENT_TYPE])
                .allow_credentials(false),
        );

    Router::new()
        .route("/", get(handlers::serve_index))
        .route("/styles.css", get(handlers::serve_css))
        .route("/main.js", get(handlers::serve_js))
        .route("/banner.png", get(handlers::serve_banner_png))
        .route("/logo.png", get(handlers::serve_logo_png))
        .nest("/api", api)
        .layer(security_headers)
        .layer(middleware::from_fn_with_state(port, require_loopback_host))
        .with_state(state)
}

/// Rejects requests whose `Host` is not the loopback address and port the bridge serves.
async fn require_loopback_host(
    State(port): State<u16>,
    req: Request,
    next: Next,
) -> Result<Response, StatusCode> {
    let host = req.headers().get(header::HOST).and_then(|v| v.to_str().ok());
    // Browsers omit the default HTTP port from `Host`.
    let name = host.and_then(|host| match host.strip_suffix(&format!(":{port}")) {
        Some(name) => Some(name),
        None if port == 80 => Some(host),
        None => None,
    });
    if !matches!(name, Some("127.0.0.1" | "localhost")) {
        return Err(StatusCode::FORBIDDEN);
    }

    Ok(next.run(req).await)
}

async fn require_session_token<N: Network>(
    State(state): State<Arc<BrowserWalletState<N>>>,
    req: Request,
    next: Next,
) -> Result<Response, StatusCode> {
    if req.method() == Method::OPTIONS {
        return Ok(next.run(req).await);
    }

    // In development mode, skip session token check.
    if state.is_development() {
        return Ok(next.run(req).await);
    }

    let expected = state.session_token();
    let provided = req
        .headers()
        .get("X-Session-Token")
        .and_then(|v| v.to_str().ok())
        .ok_or(StatusCode::FORBIDDEN)?;

    if provided != expected {
        return Err(StatusCode::FORBIDDEN);
    }

    Ok(next.run(req).await)
}

#[cfg(test)]
mod tests {
    use alloy_network::Ethereum;
    use axum::body::{Body, to_bytes};
    use tower::ServiceExt;

    use super::*;
    use crate::wallet_browser::app::contents;

    #[tokio::test]
    async fn rejects_non_loopback_host() {
        for (port, host, status) in [
            (9545, "evil.example:9545", StatusCode::FORBIDDEN),
            (9545, "127.0.0.1:9546", StatusCode::FORBIDDEN),
            (9545, "127.0.0.1", StatusCode::FORBIDDEN),
            (9545, "127.0.0.1:9545", StatusCode::OK),
            (9545, "localhost:9545", StatusCode::OK),
            (80, "evil.example", StatusCode::FORBIDDEN),
            (80, "127.0.0.1:81", StatusCode::FORBIDDEN),
            (80, "127.0.0.1", StatusCode::OK),
            (80, "localhost", StatusCode::OK),
            (80, "127.0.0.1:80", StatusCode::OK),
        ] {
            let state = Arc::new(BrowserWalletState::<Ethereum>::new("token".to_string(), false));
            let router = build_router(state, port).await;
            let req =
                Request::get("/main.js").header(header::HOST, host).body(Body::empty()).unwrap();
            let resp = router.oneshot(req).await.unwrap();
            assert_eq!(resp.status(), status, "{port} {host}");
        }
    }

    #[tokio::test]
    async fn public_assets_do_not_leak_session_token() {
        let state = Arc::new(BrowserWalletState::<Ethereum>::new("token".to_string(), false));
        let router = build_router(state, 9545).await;
        for (path, contents) in
            [("/", contents::INDEX_HTML.as_bytes()), ("/main.js", contents::MAIN_JS.as_bytes())]
        {
            let req = Request::get(path)
                .header(header::HOST, "127.0.0.1:9545")
                .body(Body::empty())
                .unwrap();
            let resp = router.clone().oneshot(req).await.unwrap();
            let body = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
            assert!(body == contents, "{path} is not served as built");
        }
    }
}
