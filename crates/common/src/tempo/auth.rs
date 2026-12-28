//! Tempo ID device login for Tempo access keys.
//!
//! Implements the CLI side of Tempo ID's device grant (RFC 8628), as `device.authorize` of the
//! `accounts` SDK does it: Foundry generates a secp256k1 access key, requests a device code with a
//! key authorization request for that key, shows the user code and opens Tempo ID's device page,
//! polls the token endpoint until the user approves with their passkey, checks the signed key
//! authorization, and writes the key to Foundry's Tempo Accounts store.

use crate::tempo::{PATH_USD_ADDRESS, tempo_accounts_store};
use alloy_primitives::{Address, Selector, U256};
use alloy_signer_local::PrivateKeySigner;
use alloy_sol_types::SolCall;
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use eyre::{Result, eyre};
use reqwest::{StatusCode, redirect::Policy};
use serde::{Deserialize, Serialize};
use std::{
    env, fs,
    process::Command,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use tempo_alloy::contracts::precompiles::{
    IStablecoinDEX, ITIP20, ITIP20ChannelReserve, STABLECOIN_DEX_ADDRESS,
    TIP20_CHANNEL_RESERVE_ADDRESS,
};
use tempo_primitives::transaction::{KeyAuthorization, SignatureType, SignedKeyAuthorization};
use url::Url;

/// Tempo ID's production origin.
const DEFAULT_TEMPO_ID_URL: &str = "https://id.tempo.xyz";

/// Env var to override Tempo ID's origin, such as for a staging instance or a test server.
const TEMPO_ID_URL_ENV: &str = "TEMPO_ID_URL";

/// Foundry's client ID: an unregistered CLI, which Tempo ID signs in only with the device grant.
const CLIENT_ID: &str = "cli:foundry";

/// Grant type of a device code poll (RFC 8628 §3.4).
const DEVICE_CODE_GRANT_TYPE: &str = "urn:ietf:params:oauth:grant-type:device_code";

/// Seconds between polls when Tempo ID names none (RFC 8628 §3.2).
const DEFAULT_POLL_INTERVAL: u64 = 5;

/// Seconds that a `slow_down` answer adds to the poll interval (RFC 8628 §3.5).
const SLOW_DOWN_SECONDS: u64 = 5;

/// How much of each token the access key may spend: 10 units of a 6-decimal TIP-20 stablecoin.
///
/// Tempo charges an access key's fees to its limit of the fee token, and Foundry pays MPP fees in
/// pathUSD, so the pathUSD limit covers the fees too.
const DEFAULT_SPEND_LIMIT: u64 = 10_000_000;

/// How long the access key stays valid: 30 days, as Tempo's own CLI requests.
const DEFAULT_KEY_LIFETIME: Duration = Duration::from_secs(30 * 24 * 60 * 60);

/// The longest device name that Tempo ID accepts.
const MAX_DEVICE_NAME_LEN: usize = 64;

/// Timeout of each request to Tempo ID.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

/// How long the revocation of the refresh token waits for its response, as the SDK's does.
const REVOKE_TIMEOUT: Duration = Duration::from_secs(10);

/// Configuration for [`ensure_access_key`].
#[derive(Clone, Debug)]
pub struct EnsureAccessKeyConfig {
    /// Chain ID the access key is being authorized for.
    pub chain_id: u64,
    /// TIP-20 tokens the access key may spend, each up to the same limit. The first is pathUSD,
    /// which pays Foundry's MPP fees and its swaps on the stablecoin DEX.
    pub tokens: Vec<Address>,
    /// If `true`, print the device page's URL instead of opening a browser.
    pub no_browser: bool,
    /// Tempo ID's origin. Defaults to [`DEFAULT_TEMPO_ID_URL`].
    pub(crate) tempo_id_url: String,
    /// The length of one second of the protocol's intervals and expiries. Tests shorten it.
    pub(crate) second: Duration,
}

impl EnsureAccessKeyConfig {
    /// Build a config from the environment for the given chain.
    ///
    /// `no_browser` defaults to `true` under `CI`; callers (e.g. `cast tempo
    /// login --no-browser`) may override it.
    pub fn from_env(chain_id: u64) -> Self {
        Self {
            chain_id,
            tokens: vec![PATH_USD_ADDRESS],
            no_browser: env::var_os("CI").is_some(),
            tempo_id_url: env::var(TEMPO_ID_URL_ENV)
                .ok()
                .filter(|url| !url.is_empty())
                .unwrap_or_else(|| DEFAULT_TEMPO_ID_URL.to_string()),
            second: Duration::from_secs(1),
        }
    }

    /// Also let the access key spend `token`, such as the currency of a payment challenge.
    pub fn with_token(mut self, token: Address) -> Self {
        if !self.tokens.contains(&token) {
            self.tokens.push(token);
        }
        self
    }
}

/// Open `url` via the OS default browser handler. On platforms without a known
/// opener, this is a no-op (the URL is still printed by [`show_device_code`]).
fn open_browser(_url: &str) {
    #[cfg(target_os = "macos")]
    let _ = Command::new("open").arg(_url).spawn();
    #[cfg(target_os = "windows")]
    let _ = Command::new("rundll32").args(["url.dll,FileProtocolHandler", _url]).spawn();
    #[cfg(all(unix, not(target_os = "macos")))]
    let _ = Command::new("xdg-open").arg(_url).spawn();
}

/// Result of [`ensure_access_key`].
#[derive(Debug, Clone)]
pub struct AccessKeyOutcome {
    pub wallet_address: Address,
    pub key_address: Address,
    pub chain_id: u64,
}

/// Run Tempo ID's device login, persist the approved key to Foundry's Tempo Accounts store, and
/// return the new entry's identifying fields.
pub async fn ensure_access_key(cfg: EnsureAccessKeyConfig) -> Result<AccessKeyOutcome> {
    let signer = PrivateKeySigner::random();
    let key_address = signer.address();
    let tempo_id = Url::parse(&cfg.tempo_id_url)
        .map_err(|error| eyre!("invalid Tempo ID URL {:?}: {error}", cfg.tempo_id_url))?;
    // A redirect would send the device code to another origin, as the SDK refuses it too.
    let client =
        reqwest::Client::builder().timeout(REQUEST_TIMEOUT).redirect(Policy::none()).build()?;

    let store = tempo_accounts_store()?;
    if let Some(dir) = store.path().parent() {
        fs::create_dir_all(dir)
            .and_then(|()| tempfile::NamedTempFile::new_in(dir))
            .map_err(|error| eyre!("cannot save the access key in {}: {error}", dir.display()))?;
    }
    let request = key_authorization_request(&cfg, key_address, unix_now());
    let code = request_device_code(&client, &tempo_id, &request).await?;
    show_device_code(&code, cfg.no_browser);

    let approval = poll_for_approval(&client, &tempo_id, &cfg, &code).await?;
    // Foundry keeps only the access key, so no session holds the refresh token. Revoke it, as the
    // SDK revokes each refresh token that it does not keep.
    if let Some(refresh_token) = &approval.refresh_token {
        revoke_refresh_token(&client, &tempo_id, refresh_token).await;
    }

    let (account, signed) = approved_key_authorization(approval, &cfg, &request)?;
    store.upsert_secp256k1_access_key(account, &signer, &signed)?;
    Ok(AccessKeyOutcome { wallet_address: account, key_address, chain_id: cfg.chain_id })
}

/// Build the key authorization request of `device.authorize`, as `keyAuthorization` of the SDK
/// builds it.
///
/// The scopes are those that `Permissions.resolve` fills from limits: `transfer` and
/// `transferWithMemo` on each token, `approve` to each token's spenders, and `open` and `topUp` on
/// the TIP-1034 channel reserve, which MPP sessions pay through. Foundry's MPP autoswap approves
/// pathUSD to the stablecoin DEX and calls `swapExactAmountOut` there, so pathUSD names the DEX as
/// its spender and the DEX's swap is a scope too. Limits on a stablecoin hold the fees, so the
/// request carries no separate fee allowance.
fn key_authorization_request(
    cfg: &EnsureAccessKeyConfig,
    key_address: Address,
    now: u64,
) -> KeyAuthorizationRequest {
    let mut scopes = Vec::new();
    for &token in &cfg.tokens {
        scopes.push(ScopeRequest::call(token, ITIP20::transferCall::SELECTOR));
        scopes.push(ScopeRequest::call(token, ITIP20::transferWithMemoCall::SELECTOR));
        if token == PATH_USD_ADDRESS {
            scopes.push(ScopeRequest {
                recipients: vec![STABLECOIN_DEX_ADDRESS],
                ..ScopeRequest::call(token, ITIP20::approveCall::SELECTOR)
            });
        }
    }
    scopes.push(ScopeRequest::call(
        TIP20_CHANNEL_RESERVE_ADDRESS,
        ITIP20ChannelReserve::openCall::SELECTOR,
    ));
    scopes.push(ScopeRequest::call(
        TIP20_CHANNEL_RESERVE_ADDRESS,
        ITIP20ChannelReserve::topUpCall::SELECTOR,
    ));
    scopes.push(ScopeRequest::call(
        STABLECOIN_DEX_ADDRESS,
        IStablecoinDEX::swapExactAmountOutCall::SELECTOR,
    ));

    KeyAuthorizationRequest {
        address: key_address,
        chain_id: format!("{:#x}", cfg.chain_id),
        expiry: now + DEFAULT_KEY_LIFETIME.as_secs(),
        key_type: "secp256k1",
        limits: cfg
            .tokens
            .iter()
            .map(|&token| LimitRequest { limit: U256::from(DEFAULT_SPEND_LIMIT), token })
            .collect(),
        scopes,
    }
}

/// The key authorization that Tempo ID signs when the user approves the login for `key_address`
/// as requested, so tests can store the key that a login stores.
#[cfg(test)]
pub(crate) fn requested_key_authorization(
    cfg: &EnsureAccessKeyConfig,
    key_address: Address,
) -> KeyAuthorization {
    use tempo_primitives::transaction::{CallScope, SelectorRule, TokenLimit};

    let request = key_authorization_request(cfg, key_address, unix_now());
    let mut scopes: Vec<CallScope> = Vec::new();
    for scope in request.scopes {
        let rule = SelectorRule { selector: scope.selector.0, recipients: scope.recipients };
        match scopes.iter_mut().find(|call| call.target == scope.address) {
            Some(call) => call.selector_rules.push(rule),
            None => scopes.push(CallScope { target: scope.address, selector_rules: vec![rule] }),
        }
    }
    KeyAuthorization::unrestricted(cfg.chain_id, SignatureType::Secp256k1, key_address)
        .with_expiry(request.expiry)
        .with_limits(
            request
                .limits
                .into_iter()
                .map(|limit| TokenLimit { token: limit.token, limit: limit.limit, period: 0 })
                .collect(),
        )
        .with_allowed_calls(scopes)
}

/// Request a device code (RFC 8628 §3.1) for the access key that `request` names.
async fn request_device_code(
    client: &reqwest::Client,
    tempo_id: &Url,
    request: &KeyAuthorizationRequest,
) -> Result<DeviceCode> {
    let key_authorization = URL_SAFE_NO_PAD.encode(serde_json::to_vec(request)?);
    let device = device_name();
    let response = client
        .post(tempo_id.join("/device/code")?)
        .form(&[
            ("client_id", CLIENT_ID),
            ("device", device.as_str()),
            ("key_authorization", key_authorization.as_str()),
        ])
        .send()
        .await
        .map_err(|error| eyre!("Tempo ID device code request failed: {error}"))?;
    let status = response.status();
    if !status.is_success() {
        let refusal = refusal(response).await;
        eyre::bail!("Tempo ID refused the device code request ({status}): {refusal}");
    }
    let code: DeviceCode = response
        .json()
        .await
        .map_err(|error| eyre!("invalid Tempo ID device code response: {error}"))?;
    if code.device_code.is_empty()
        || code.user_code.is_empty()
        || code.verification_uri.is_empty()
        || code.expires_in == 0
    {
        eyre::bail!(
            "invalid Tempo ID device code response: missing device code, user code, verification URI, or lifetime"
        );
    }
    Ok(code)
}

/// Print the user code and the device page, and open the page unless `no_browser` is set.
fn show_device_code(code: &DeviceCode, no_browser: bool) {
    let url = code.verification_uri_complete.as_deref().unwrap_or(&code.verification_uri);
    let _ = crate::sh_eprintln!(
        "To authorize a Foundry access key, open {url}\nand confirm the code {}.",
        code.user_code
    );
    // Only a web page opens, never another scheme that the response could name.
    if !no_browser && Url::parse(url).is_ok_and(|url| matches!(url.scheme(), "https" | "http")) {
        open_browser(url);
    }
}

/// Poll the token endpoint (RFC 8628 §3.4) until the user approves or denies the code, or it
/// expires.
async fn poll_for_approval(
    client: &reqwest::Client,
    tempo_id: &Url,
    cfg: &EnsureAccessKeyConfig,
    code: &DeviceCode,
) -> Result<TokenResponse> {
    let token_url = tempo_id.join("/oauth2/token")?;
    let deadline = Instant::now() + cfg.second * code.expires_in.min(u32::MAX.into()) as u32;
    let mut interval =
        code.interval.filter(|&interval| interval > 0).unwrap_or(DEFAULT_POLL_INTERVAL);
    // Doubles at each transient failure in a row, and returns to 1 once a poll is answered.
    let mut backoff = 1;
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        let wait = cfg.second * (interval * backoff).min(u32::MAX.into()) as u32;
        tokio::time::sleep(wait.min(remaining)).await;
        if Instant::now() >= deadline {
            eyre::bail!("the Tempo ID device code expired before it was approved; log in again");
        }

        // No later poll redeems the code, so a poll ends at its expiry, as the SDK's does.
        let poll = client
            .post(token_url.clone())
            .form(&[
                ("client_id", CLIENT_ID),
                ("device_code", code.device_code.as_str()),
                ("grant_type", DEVICE_CODE_GRANT_TYPE),
            ])
            .send();
        let remaining = deadline.saturating_duration_since(Instant::now());
        let Ok(sent) = tokio::time::timeout(remaining, poll).await else {
            eyre::bail!("the Tempo ID device code expired before it was approved; log in again");
        };
        let response = match sent {
            Ok(response) => response,
            Err(error) => {
                tracing::debug!(%error, "Tempo ID poll received no response, retrying");
                backoff *= 2;
                continue;
            }
        };
        let status = response.status();
        if status.is_success() {
            return response
                .json()
                .await
                .map_err(|error| eyre!("invalid Tempo ID token response: {error}"));
        }
        if status.is_server_error() || status == StatusCode::TOO_MANY_REQUESTS {
            tracing::debug!(%status, "transient Tempo ID poll failure, retrying");
            backoff *= 2;
            continue;
        }
        backoff = 1;
        let refusal = refusal(response).await;
        match refusal.error.as_str() {
            "authorization_pending" => {}
            "slow_down" => interval += SLOW_DOWN_SECONDS,
            "access_denied" => eyre::bail!("the access key request was denied on Tempo ID"),
            "expired_token" => {
                eyre::bail!("the Tempo ID device code expired before it was approved; log in again")
            }
            _ => eyre::bail!("Tempo ID refused the device code poll ({status}): {refusal}"),
        }
    }
}

/// Revoke `refresh_token` (RFC 7009) once, without waiting on or reporting the outcome.
///
/// A second revocation of one token counts as a reuse to Tempo ID, so a failure is never retried.
/// The revocation waits at most [`REVOKE_TIMEOUT`], so it never holds up the login.
async fn revoke_refresh_token(client: &reqwest::Client, tempo_id: &Url, refresh_token: &str) {
    let Ok(url) = tempo_id.join("/oauth2/revoke") else { return };
    let result = client
        .post(url)
        .timeout(REVOKE_TIMEOUT)
        .form(&[
            ("client_id", CLIENT_ID),
            ("token", refresh_token),
            ("token_type_hint", "refresh_token"),
        ])
        .send()
        .await;
    if let Err(error) = result {
        tracing::debug!(%error, "failed to revoke the Tempo ID refresh token");
    }
}

/// Check the approved key authorization against the request, and return it with its account.
///
/// A mismatch is refused before anything is persisted, since an unusable store entry would
/// silently break the next 402 retry.
fn approved_key_authorization(
    approval: TokenResponse,
    cfg: &EnsureAccessKeyConfig,
    request: &KeyAuthorizationRequest,
) -> Result<(Address, SignedKeyAuthorization)> {
    let key_address = request.address;
    let (Some(account), Some(key_authorization)) = (approval.account, approval.key_authorization)
    else {
        eyre::bail!("Tempo ID approved the code but returned no account or key authorization");
    };
    // The parser's error can quote the response, so it is not shown.
    let signed: SignedKeyAuthorization =
        serde_json::from_value(key_authorization).map_err(|_| {
            eyre!("Tempo ID returned a key authorization that does not parse; update Foundry")
        })?;
    let authorization = signed.authorization();
    if authorization.key_id != key_address {
        eyre::bail!(
            "Tempo ID authorized key {} but the locally generated key is {key_address}",
            authorization.key_id,
        );
    }
    if authorization.chain_id != cfg.chain_id {
        eyre::bail!(
            "Tempo ID authorized chain {} but {} was requested",
            authorization.chain_id,
            cfg.chain_id,
        );
    }
    if authorization.key_type != SignatureType::Secp256k1 {
        eyre::bail!(
            "Tempo ID returned keyType {:?} but secp256k1 was requested",
            authorization.key_type,
        );
    }
    // A 402 access key is a limited key; an admin key is never valid here.
    if authorization.is_admin() {
        eyre::bail!("Tempo ID returned an admin key authorization, expected a limited access key");
    }
    // An account-bound authorization must target the authorizing account.
    if let Some(bound) = authorization.account
        && bound != account
    {
        eyre::bail!("Tempo ID authorized account {bound} but the authorizing account is {account}");
    }
    // Tempo Accounts, and so MPP, pays only with a key whose unbound authorization the account
    // signed, directly or through a configurable account's owners.
    if authorization.account.is_none() && signed.authorizing_account().ok() != Some(account) {
        eyre::bail!("Tempo ID returned a key authorization that account {account} did not sign");
    }
    check_bounds(authorization, request)?;
    Ok((account, signed))
}

/// Check that the signed expiry, limits and scopes are those of `request` or narrower.
///
/// Foundry spends with the key without asking, so Tempo ID must not widen what the user saw.
fn check_bounds(authorization: &KeyAuthorization, request: &KeyAuthorizationRequest) -> Result<()> {
    match authorization.expiry {
        Some(expiry) if expiry.get() <= unix_now() => {
            eyre::bail!("Tempo ID approved an access key that expired at {expiry}")
        }
        Some(expiry) if expiry.get() <= request.expiry => {}
        Some(expiry) => eyre::bail!(
            "Tempo ID approved expiry {expiry}, later than the requested {}",
            request.expiry
        ),
        None => eyre::bail!("Tempo ID approved an access key that never expires"),
    }
    let Some(limits) = authorization.limits.as_ref().filter(|limits| !limits.is_empty()) else {
        eyre::bail!("Tempo ID approved an access key without spending limits");
    };
    for limit in limits {
        // A periodic limit renews, so it spends more than the requested one-time limit.
        if limit.period != 0
            || !request
                .limits
                .iter()
                .any(|requested| requested.token == limit.token && limit.limit <= requested.limit)
        {
            eyre::bail!(
                "Tempo ID approved a limit of {} on {} (period {}s) that Foundry did not request",
                limit.limit,
                limit.token,
                limit.period,
            );
        }
    }
    let Some(scopes) = &authorization.allowed_calls else {
        eyre::bail!("Tempo ID approved an access key that may call any contract");
    };
    for scope in scopes {
        if scope.selector_rules.is_empty() {
            eyre::bail!(
                "Tempo ID approved any call to {}, which Foundry did not request",
                scope.target
            );
        }
        for rule in &scope.selector_rules {
            let selector = Selector::from(rule.selector);
            let Some(requested) = request.scopes.iter().find(|requested| {
                requested.address == scope.target && requested.selector == selector
            }) else {
                eyre::bail!(
                    "Tempo ID approved calls to {selector} on {}, which Foundry did not request",
                    scope.target
                );
            };
            // An empty allowlist admits every recipient.
            if !requested.recipients.is_empty()
                && (rule.recipients.is_empty()
                    || rule
                        .recipients
                        .iter()
                        .any(|recipient| !requested.recipients.contains(recipient)))
            {
                eyre::bail!(
                    "Tempo ID approved {selector} on {} to recipients that Foundry did not request",
                    scope.target
                );
            }
        }
    }
    Ok(())
}

/// Read an OAuth error response, or describe a response that holds none.
async fn refusal(response: reqwest::Response) -> OAuthError {
    let status = response.status();
    let body = response.text().await.unwrap_or_default();
    serde_json::from_str(&body).unwrap_or_else(|_| OAuthError {
        error: if status.is_redirection() {
            "redirect_refused".to_string()
        } else {
            "invalid_response".to_string()
        },
        error_description: None,
    })
}

/// The device name that Tempo ID's page shows: the hostname, within its 64 characters.
fn device_name() -> String {
    let hostname = Command::new("hostname")
        .output()
        .ok()
        .filter(|output| output.status.success())
        .map(|output| String::from_utf8_lossy(&output.stdout).trim().to_string())
        .filter(|hostname| !hostname.is_empty());
    let name = hostname.unwrap_or_else(|| "Unknown device".to_string());
    name.chars().take(MAX_DEVICE_NAME_LEN).collect()
}

fn unix_now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs()
}

/// The access key that a device code requests, as the SDK's `keyAuthorization` writes it.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct KeyAuthorizationRequest {
    address: Address,
    /// `0x`-hex, as the SDK sends it.
    chain_id: String,
    /// Unix seconds.
    expiry: u64,
    key_type: &'static str,
    limits: Vec<LimitRequest>,
    scopes: Vec<ScopeRequest>,
}

/// A one-time spend limit, in the token's base units.
#[derive(Debug, Serialize)]
struct LimitRequest {
    limit: U256,
    token: Address,
}

/// A call that the access key may make.
#[derive(Debug, Serialize)]
struct ScopeRequest {
    address: Address,
    selector: Selector,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    recipients: Vec<Address>,
}

impl ScopeRequest {
    fn call(address: Address, selector: [u8; 4]) -> Self {
        Self { address, selector: selector.into(), recipients: Vec::new() }
    }
}

/// A device authorization response (RFC 8628 §3.2).
#[derive(Deserialize)]
struct DeviceCode {
    device_code: String,
    user_code: String,
    verification_uri: String,
    verification_uri_complete: Option<String>,
    expires_in: u64,
    interval: Option<u64>,
}

/// The fields of Tempo ID's token response that Foundry reads. Tokens are never logged.
#[derive(Deserialize)]
struct TokenResponse {
    account: Option<Address>,
    key_authorization: Option<serde_json::Value>,
    refresh_token: Option<String>,
}

/// An OAuth error response.
#[derive(Debug, Deserialize)]
struct OAuthError {
    error: String,
    error_description: Option<String>,
}

impl std::fmt::Display for OAuthError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.error)?;
        if let Some(description) = &self.error_description {
            write!(f, ": {description}")?;
        }
        Ok(())
    }
}

/// Returns `true` if `url`'s host is `tempo.xyz` or a subdomain of it.
pub(crate) fn is_known_tempo_endpoint(url: &url::Url) -> bool {
    url.host_str().is_some_and(|host| host == "tempo.xyz" || host.ends_with(".tempo.xyz"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tempo::{TEMPO_HOME_ENV, read_tempo_accounts_store, test_env_mutex};
    use alloy_primitives::{B256, address};
    use alloy_signer::SignerSync;
    use axum::{
        Form, Json, Router,
        extract::State,
        http::{StatusCode as HttpStatus, header::LOCATION},
        response::IntoResponse,
        routing::post,
    };
    use p256::ecdsa::signature::hazmat::PrehashSigner;
    use serde_json::{Value, json};
    use sha2::{Digest, Sha256};
    use std::{
        collections::{HashMap, VecDeque},
        sync::{Arc, Mutex as StdMutex},
    };
    use tempo_primitives::{
        crypto::derive_p256_address,
        transaction::{
            AccountSignature, ConfigurableAccountConfig, ConfigurableAccountOwner,
            ConfigurableAccountSignature, PrimitiveSignature, configurable_account_digest,
            tt_signature::WebAuthnSignature,
        },
    };

    /// A change to the key authorization that the mock approves.
    type Edit = fn(&mut Value);

    /// The secp256k1 root key of the Tempo account that the mock approves for.
    fn account_key() -> PrivateKeySigner {
        PrivateKeySigner::from_bytes(&B256::repeat_byte(0x42)).unwrap()
    }

    /// The passkey of the Tempo account that the passkey test approves for.
    fn passkey() -> p256::ecdsa::SigningKey {
        p256::ecdsa::SigningKey::from_bytes(&[0x24; 32].into()).unwrap()
    }

    /// The account of `passkey`, as Tempo derives it from the public key.
    fn passkey_account() -> Address {
        let point = passkey().verifying_key().to_encoded_point(false);
        derive_p256_address(
            &B256::from_slice(point.x().unwrap()),
            &B256::from_slice(point.y().unwrap()),
        )
    }

    /// The mock's placeholder signatures: the mock replaces each with a real signature by the
    /// account's key, its passkey, or a key of another account.
    const SIGN_AS_ACCOUNT: &str = "0x1";
    const SIGN_WITH_PASSKEY: &str = "0x3";
    const SIGN_AS_STRANGER: &str = "0x2";
    const SIGN_AS_CONFIGURABLE: &str = "0x4";

    /// The configurable account whose owner is `account_key`, as Tempo ID's accounts are.
    fn configurable_account() -> (Address, ConfigurableAccountConfig) {
        let config = ConfigurableAccountConfig {
            salt: B256::repeat_byte(7),
            version: 0,
            threshold: 1,
            owners: vec![ConfigurableAccountOwner { owner: account_key().address(), weight: 1 }],
        };
        (config.derive_account().unwrap(), config)
    }

    /// A WebAuthn assertion by `passkey` over `hash`, as a passkey signs a key authorization.
    fn passkey_signature(hash: B256) -> PrimitiveSignature {
        // rpIdHash, then the user present and verified flags and a zero sign count.
        let mut data = vec![0u8; 32];
        data.extend([0x05, 0, 0, 0, 0]);
        let client_data = format!(
            r#"{{"type":"webauthn.get","challenge":"{}","origin":"https://id.tempo.xyz","crossOrigin":false}}"#,
            URL_SAFE_NO_PAD.encode(hash)
        );
        let mut message = data.clone();
        message.extend(Sha256::digest(client_data.as_bytes()));
        let digest = Sha256::digest(&message);
        let signature: p256::ecdsa::Signature = passkey().sign_prehash(&digest).unwrap();
        let signature = signature.normalize_s().unwrap_or(signature);
        let point = passkey().verifying_key().to_encoded_point(false);
        data.extend(client_data.as_bytes());
        PrimitiveSignature::WebAuthn(WebAuthnSignature {
            r: B256::from_slice(&signature.r().to_bytes()),
            s: B256::from_slice(&signature.s().to_bytes()),
            pub_key_x: B256::from_slice(point.x().unwrap()),
            pub_key_y: B256::from_slice(point.y().unwrap()),
            webauthn_data: data.into(),
        })
    }

    /// Replace the placeholder signature of `authorization` with a real one, and return the
    /// account that Tempo ID reports. An authorization that does not parse keeps its signature.
    fn sign(authorization: &mut Value) -> Address {
        let placeholder = authorization["signature"]["r"].as_str().unwrap_or_default().to_owned();
        let Ok(signed) = serde_json::from_value::<SignedKeyAuthorization>(authorization.clone())
        else {
            return account_key().address();
        };
        let mut unsigned = signed.authorization().clone();
        if placeholder == SIGN_AS_CONFIGURABLE {
            // Tempo ID binds the key to the configurable account, and its owner signs.
            let (account, config) = configurable_account();
            unsigned.account = Some(account);
            let digest = configurable_account_digest(unsigned.signature_hash(), account, 0);
            let approval =
                PrimitiveSignature::Secp256k1(account_key().sign_hash_sync(&digest).unwrap());
            let signature =
                ConfigurableAccountSignature::try_new(account, config, vec![approval]).unwrap();
            *authorization = serde_json::to_value(
                unsigned.into_signed(AccountSignature::ConfigurableAccount(signature)),
            )
            .unwrap();
            return account;
        }
        let hash = unsigned.signature_hash();
        let (account, signature) = match placeholder.as_str() {
            SIGN_WITH_PASSKEY => (passkey_account(), passkey_signature(hash)),
            SIGN_AS_STRANGER => (
                account_key().address(),
                PrimitiveSignature::Secp256k1(
                    PrivateKeySigner::random().sign_hash_sync(&hash).unwrap(),
                ),
            ),
            _ => (
                account_key().address(),
                PrimitiveSignature::Secp256k1(account_key().sign_hash_sync(&hash).unwrap()),
            ),
        };
        *authorization = serde_json::to_value(unsigned.into_signed(signature)).unwrap();
        account
    }

    /// One answer of the mock token endpoint.
    #[derive(Clone, Copy)]
    enum Step {
        /// An RFC 8628 error, such as `authorization_pending`, with HTTP 400.
        Refuse(&'static str),
        /// A transient failure, which the poll retries.
        Unavailable,
        /// An approval, whose key authorization (in the SDK's RPC form) `edit` may change.
        Approve(Edit),
    }

    #[derive(Default)]
    struct Recorded {
        code_form: HashMap<String, String>,
        polls: Vec<(Instant, HashMap<String, String>)>,
        revoked: Vec<HashMap<String, String>>,
    }

    #[derive(Clone)]
    struct Mock {
        steps: Arc<StdMutex<VecDeque<Step>>>,
        recorded: Arc<StdMutex<Recorded>>,
        expires_in: u64,
    }

    async fn device_code(
        State(mock): State<Mock>,
        Form(form): Form<HashMap<String, String>>,
    ) -> Json<Value> {
        mock.recorded.lock().unwrap().code_form = form;
        Json(json!({
            "device_code": "device-secret",
            "user_code": "ZZVF-JWQT",
            "verification_uri": "https://id.tempo.xyz/device",
            "verification_uri_complete": "https://id.tempo.xyz/device?code=ZZVF-JWQT",
            "expires_in": mock.expires_in,
            "interval": 1,
        }))
    }

    async fn token(
        State(mock): State<Mock>,
        Form(form): Form<HashMap<String, String>>,
    ) -> (HttpStatus, Json<Value>) {
        let mut recorded = mock.recorded.lock().unwrap();
        recorded.polls.push((Instant::now(), form));
        let step =
            mock.steps.lock().unwrap().pop_front().unwrap_or(Step::Refuse("authorization_pending"));
        match step {
            Step::Refuse(error) => (HttpStatus::BAD_REQUEST, Json(json!({ "error": error }))),
            Step::Unavailable => {
                (HttpStatus::SERVICE_UNAVAILABLE, Json(json!({ "error": "server_error" })))
            }
            Step::Approve(edit) => {
                let request = requested_key(&recorded.code_form);
                // The RPC form of ox's `KeyAuthorization.toRpc`, which Tempo ID returns, of the
                // requested key: its scopes grouped by target into `allowedCalls`.
                let mut allowed_calls: Vec<Value> = Vec::new();
                for scope in request["scopes"].as_array().unwrap() {
                    let mut rule = json!({ "selector": scope["selector"] });
                    if let Some(recipients) = scope.get("recipients") {
                        rule["recipients"] = recipients.clone();
                    }
                    match allowed_calls.iter_mut().find(|call| call["target"] == scope["address"]) {
                        Some(call) => call["selectorRules"].as_array_mut().unwrap().push(rule),
                        None => allowed_calls
                            .push(json!({ "target": scope["address"], "selectorRules": [rule] })),
                    }
                }
                let mut authorization = json!({
                    "allowedCalls": allowed_calls,
                    "chainId": request["chainId"],
                    "expiry": format!("{:#x}", request["expiry"].as_u64().unwrap()),
                    "keyId": request["address"],
                    "keyType": "secp256k1",
                    "limits": request["limits"],
                    "signature": {
                        "type": "secp256k1",
                        "r": SIGN_AS_ACCOUNT,
                        "s": "0x1",
                        "yParity": "0x0",
                    },
                });
                edit(&mut authorization);
                let account = sign(&mut authorization);
                (
                    HttpStatus::OK,
                    Json(json!({
                        "access_token": "access-secret",
                        "token_type": "Bearer",
                        "expires_in": 3600,
                        "refresh_token": "refresh-secret",
                        "account": account,
                        "key_authorization": authorization,
                    })),
                )
            }
        }
    }

    async fn revoke(State(mock): State<Mock>, Form(form): Form<HashMap<String, String>>) {
        mock.recorded.lock().unwrap().revoked.push(form);
    }

    /// Decode the `key_authorization` parameter of the code request.
    fn requested_key(form: &HashMap<String, String>) -> Value {
        let encoded = &form["key_authorization"];
        assert!(!encoded.contains('='), "key_authorization must be unpadded: {encoded}");
        serde_json::from_slice(&URL_SAFE_NO_PAD.decode(encoded).unwrap()).unwrap()
    }

    /// Run the login against a mock Tempo ID that answers the polls with `steps`, in a fresh
    /// `TEMPO_HOME`. The caller holds the env mutex.
    async fn login(
        steps: &[Step],
        expires_in: u64,
        tokens: &[Address],
    ) -> (Result<AccessKeyOutcome>, Arc<StdMutex<Recorded>>, tempfile::TempDir) {
        let home = tempfile::tempdir().unwrap();
        // SAFETY: serialized with other tests that mutate TEMPO_HOME by the caller's guard.
        unsafe { env::set_var(TEMPO_HOME_ENV, home.path()) };
        let mock = Mock {
            steps: Arc::new(StdMutex::new(steps.iter().copied().collect())),
            recorded: Arc::default(),
            expires_in,
        };
        let recorded = mock.recorded.clone();
        let app = Router::new()
            .route("/device/code", post(device_code))
            .route("/oauth2/token", post(token))
            .route("/oauth2/revoke", post(revoke))
            .with_state(mock);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let cfg = EnsureAccessKeyConfig {
            chain_id: 4217,
            tokens: tokens.to_vec(),
            no_browser: true,
            tempo_id_url: url,
            second: Duration::from_millis(5),
        };
        let result = ensure_access_key(cfg).await;
        server.abort();
        (result, recorded, home)
    }

    fn nothing_stored() -> bool {
        read_tempo_accounts_store().is_none_or(|store| store.keys.is_empty())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn login_requests_key_and_stores_approval() {
        let _guard = test_env_mutex().lock().await;
        let (result, recorded, home) =
            login(&[Step::Approve(|_| {})], 600, &[PATH_USD_ADDRESS]).await;
        let outcome = result.unwrap();
        let recorded = recorded.lock().unwrap();

        // The code request, as `device.authorize` sends it.
        let form = &recorded.code_form;
        assert_eq!(form["client_id"], "cli:foundry");
        assert!(!form["device"].is_empty() && form["device"].chars().count() <= 64);
        let mut request = requested_key(form);
        let expiry = request.as_object_mut().unwrap().remove("expiry").unwrap().as_u64().unwrap();
        let lifetime = expiry.saturating_sub(unix_now());
        assert!((29 * 86_400..=30 * 86_400).contains(&lifetime), "expiry {expiry}");
        // Selectors from viem's `Selectors`; scopes as `Permissions.resolve` fills them, plus the
        // DEX approval and swap of Foundry's MPP autoswap.
        let reserve = TIP20_CHANNEL_RESERVE_ADDRESS;
        assert_eq!(
            request,
            json!({
                "address": outcome.key_address,
                "chainId": "0x1079",
                "keyType": "secp256k1",
                "limits": [{ "limit": "0x989680", "token": PATH_USD_ADDRESS }],
                "scopes": [
                    { "address": PATH_USD_ADDRESS, "selector": "0xa9059cbb" },
                    { "address": PATH_USD_ADDRESS, "selector": "0x95777d59" },
                    {
                        "address": PATH_USD_ADDRESS,
                        "selector": "0x095ea7b3",
                        "recipients": [STABLECOIN_DEX_ADDRESS],
                    },
                    { "address": reserve, "selector": "0xedc53b00" },
                    { "address": reserve, "selector": "0xdc48471e" },
                    { "address": STABLECOIN_DEX_ADDRESS, "selector": "0xf0122b75" },
                ],
            })
        );

        // The poll, as RFC 8628 §3.4 sends it.
        let (_, poll) = &recorded.polls[0];
        assert_eq!(poll["grant_type"], "urn:ietf:params:oauth:grant-type:device_code");
        assert_eq!(poll["device_code"], "device-secret");
        assert_eq!(poll["client_id"], "cli:foundry");

        // Foundry keeps no session, so it revokes the refresh token once.
        assert_eq!(recorded.revoked.len(), 1);
        assert_eq!(recorded.revoked[0]["token"], "refresh-secret");
        assert_eq!(recorded.revoked[0]["token_type_hint"], "refresh_token");

        assert_eq!(outcome.wallet_address, account_key().address());
        assert_eq!(outcome.chain_id, 4217);
        let store = read_tempo_accounts_store().expect("store written");
        assert_eq!(store.keys.len(), 1);
        let entry = &store.keys[0];
        assert_eq!(entry.wallet_address, account_key().address());
        assert_eq!(entry.key_address, outcome.key_address);
        assert_eq!(entry.chain_id, 4217);
        assert_eq!(entry.expiry, Some(expiry));
        assert!(entry.has_inline_key());
        assert!(home.path().join("foundry/store.json").exists());

        // SAFETY: serialized by the guard.
        unsafe { env::remove_var(TEMPO_HOME_ENV) };
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn login_waits_through_pending_slow_down_and_outages() {
        let _guard = test_env_mutex().lock().await;
        let steps = [
            Step::Refuse("authorization_pending"),
            Step::Refuse("slow_down"),
            Step::Unavailable,
            Step::Approve(|_| {}),
        ];
        let (result, recorded, _home) = login(&steps, 600, &[PATH_USD_ADDRESS]).await;
        result.unwrap();
        let polls: Vec<_> = recorded.lock().unwrap().polls.iter().map(|(at, _)| *at).collect();
        assert_eq!(polls.len(), 4);
        // After `slow_down` the interval is 1 + 5 seconds of 5 ms each.
        assert!(polls[2] - polls[1] >= Duration::from_millis(30), "{:?}", polls[2] - polls[1]);
        // A transient failure doubles the next wait.
        assert!(polls[3] - polls[2] >= Duration::from_millis(60), "{:?}", polls[3] - polls[2]);
        // SAFETY: serialized by the guard.
        unsafe { env::remove_var(TEMPO_HOME_ENV) };
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn login_ends_on_denial_and_expiry() {
        let _guard = test_env_mutex().lock().await;
        for (steps, expires_in, expected) in [
            (&[Step::Refuse("access_denied")][..], 600, "denied"),
            (&[Step::Refuse("expired_token")][..], 600, "expired"),
            // Tempo ID never decides, so the code's own lifetime ends the wait.
            (&[][..], 3, "expired"),
            (&[Step::Refuse("invalid_grant")][..], 600, "invalid_grant"),
        ] {
            let (result, recorded, _home) = login(steps, expires_in, &[PATH_USD_ADDRESS]).await;
            let error = result.unwrap_err().to_string();
            assert!(error.contains(expected), "expected {expected:?}, got: {error}");
            assert!(recorded.lock().unwrap().revoked.is_empty());
            assert!(nothing_stored());
        }
        // SAFETY: serialized by the guard.
        unsafe { env::remove_var(TEMPO_HOME_ENV) };
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn login_ends_on_a_bad_device_code_response() {
        let _guard = test_env_mutex().lock().await;
        let elsewhere_hits = Arc::new(StdMutex::new(0));
        let hits = elsewhere_hits.clone();
        let elsewhere = Router::new().fallback(move || {
            *hits.lock().unwrap() += 1;
            async { HttpStatus::OK }
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let elsewhere_url = format!("http://{}/device/code", listener.local_addr().unwrap());
        let elsewhere = tokio::spawn(async move { axum::serve(listener, elsewhere).await });
        let code = json!({
            "device_code": "",
            "user_code": "ZZVF-JWQT",
            "verification_uri": "https://id.tempo.xyz/device",
            "expires_in": 600,
        });
        for (status, location, body, expected) in [
            (
                HttpStatus::BAD_REQUEST,
                None,
                json!({ "error": "invalid_client", "error_description": "unknown client" }),
                "Tempo ID refused the device code request (400 Bad Request): invalid_client: \
                 unknown client",
            ),
            (
                HttpStatus::OK,
                None,
                code,
                "invalid Tempo ID device code response: missing device code, user code, \
                 verification URI, or lifetime",
            ),
            (
                HttpStatus::TEMPORARY_REDIRECT,
                Some(elsewhere_url),
                Value::Null,
                "Tempo ID refused the device code request (307 Temporary Redirect): \
                 redirect_refused",
            ),
        ] {
            let home = tempfile::tempdir().unwrap();
            // SAFETY: serialized by the guard.
            unsafe { env::set_var(TEMPO_HOME_ENV, home.path()) };
            let app = Router::new().route(
                "/device/code",
                post(move || async move {
                    let mut response = (status, Json(body)).into_response();
                    if let Some(location) = location {
                        response.headers_mut().insert(LOCATION, location.parse().unwrap());
                    }
                    response
                }),
            );
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let url = format!("http://{}", listener.local_addr().unwrap());
            let server = tokio::spawn(async move { axum::serve(listener, app).await });
            let cfg = EnsureAccessKeyConfig {
                chain_id: 4217,
                tokens: vec![PATH_USD_ADDRESS],
                no_browser: true,
                tempo_id_url: url,
                second: Duration::from_millis(5),
            };
            let error = ensure_access_key(cfg).await.unwrap_err().to_string();
            server.abort();
            assert_eq!(error, expected);
            assert!(nothing_stored());
        }
        elsewhere.abort();
        assert_eq!(*elsewhere_hits.lock().unwrap(), 0);
        // SAFETY: serialized by the guard.
        unsafe { env::remove_var(TEMPO_HOME_ENV) };
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn login_rejects_mismatched_authorizations() {
        let _guard = test_env_mutex().lock().await;
        let cases: [(Edit, &str); 20] = [
            (
                |auth| auth["keyId"] = json!("0x000000000000000000000000000000000000beef"),
                "locally generated key",
            ),
            (|auth| auth["chainId"] = json!("0xa5bf"), "authorized chain 42431 but 4217"),
            (|auth| auth["keyType"] = json!("p256"), "keyType P256"),
            (
                |auth| {
                    auth["isAdmin"] = json!(true);
                    auth["account"] = json!(account_key().address());
                },
                "admin key",
            ),
            (
                |auth| auth["account"] = json!("0x000000000000000000000000000000000000dead"),
                "authorizing account is",
            ),
            (|auth| auth["signature"] = json!({ "type": "unknown" }), "does not parse"),
            (|auth| auth["signature"]["r"] = json!(SIGN_AS_STRANGER), "did not sign"),
            (|auth| auth["limits"] = Value::Null, "without spending limits"),
            (|auth| auth["limits"] = json!([]), "without spending limits"),
            (|auth| auth["expiry"] = Value::Null, "never expires"),
            (|auth| auth["expiry"] = json!("0x2540be3ff"), "later than the requested"),
            (|auth| auth["expiry"] = json!("0x1"), "expired at 1"),
            (
                |auth| {
                    auth["allowedCalls"][0]["selectorRules"][2]["recipients"]
                        .as_array_mut()
                        .unwrap()
                        .push(json!("0x000000000000000000000000000000000000dead"));
                },
                "to recipients",
            ),
            (|auth| auth["limits"][0]["limit"] = json!("0x989681"), "limit of 10000001"),
            (|auth| auth["limits"][0]["period"] = json!("0x15180"), "period 86400s"),
            (
                |auth| {
                    let token = "0x20c0000000000000000000000000000000000001";
                    auth["limits"]
                        .as_array_mut()
                        .unwrap()
                        .push(json!({ "token": token, "limit": "0x1" }));
                },
                "limit of 1 on 0x20C0000000000000000000000000000000000001",
            ),
            (
                |auth| {
                    auth.as_object_mut().unwrap().remove("allowedCalls");
                },
                "may call any contract",
            ),
            (
                |auth| {
                    auth["allowedCalls"][0].as_object_mut().unwrap().remove("selectorRules");
                },
                "any call to",
            ),
            (
                |auth| {
                    auth["allowedCalls"][0]["selectorRules"][0]["selector"] = json!("0x40c10f19")
                },
                "calls to 0x40c10f19",
            ),
            (
                |auth| {
                    auth["allowedCalls"][0]["selectorRules"][2]
                        .as_object_mut()
                        .unwrap()
                        .remove("recipients");
                },
                "to recipients",
            ),
        ];
        for (edit, expected) in cases {
            let (result, recorded, _home) =
                login(&[Step::Approve(edit)], 600, &[PATH_USD_ADDRESS]).await;
            let error = result.unwrap_err().to_string();
            assert!(error.contains(expected), "expected {expected:?}, got: {error}");
            assert!(nothing_stored(), "a rejected authorization must not be stored");
            // The refused approval's refresh token is revoked, as the SDK revokes it.
            assert_eq!(recorded.lock().unwrap().revoked.len(), 1);
        }
        // SAFETY: serialized by the guard.
        unsafe { env::remove_var(TEMPO_HOME_ENV) };
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn login_accepts_passkey_signed_authorization() {
        let _guard = test_env_mutex().lock().await;
        // A Tempo account's passkey signs a narrowed authorization, with the WebAuthn data that
        // ox's `KeyAuthorization.toRpc` carries.
        let (result, _, _home) = login(
            &[Step::Approve(|auth| {
                auth["allowedCalls"] = json!([{
                    "target": PATH_USD_ADDRESS,
                    "selectorRules": [{ "selector": "0xa9059cbb" }],
                }]);
                // Tempo ID may shorten the expiry and lower the limit.
                auth["expiry"] = json!(format!("{:#x}", unix_now() + 86_400));
                auth["limits"][0]["limit"] = json!("0x1");
                auth["signature"]["r"] = json!(SIGN_WITH_PASSKEY);
            })],
            600,
            &[PATH_USD_ADDRESS],
        )
        .await;
        result.unwrap();
        let entry = &read_tempo_accounts_store().expect("store written").keys[0];
        assert_eq!(entry.wallet_address, passkey_account());
        // SAFETY: serialized by the guard.
        unsafe { env::remove_var(TEMPO_HOME_ENV) };
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn login_accepts_configurable_account_authorization() {
        let _guard = test_env_mutex().lock().await;
        // Tempo ID's accounts are configurable accounts: the authorization names the account, and
        // its owner signs with a `configurableAccount` signature.
        let (result, _, _home) = login(
            &[Step::Approve(|auth| auth["signature"]["r"] = json!(SIGN_AS_CONFIGURABLE))],
            600,
            &[PATH_USD_ADDRESS],
        )
        .await;
        let outcome = result.unwrap();
        let (account, _) = configurable_account();
        assert_eq!(outcome.wallet_address, account);
        let wallet = crate::tempo::try_tempo_accounts_wallet().unwrap().unwrap();
        wallet.access_key(account, 4217, outcome.key_address).unwrap();
        // SAFETY: serialized by the guard.
        unsafe { env::remove_var(TEMPO_HOME_ENV) };
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn login_requests_challenge_currency() {
        let _guard = test_env_mutex().lock().await;
        // AlphaUSD, a 402 challenge's currency other than pathUSD.
        let currency = address!("0x20c0000000000000000000000000000000000001");
        let cfg = EnsureAccessKeyConfig::from_env(4217).with_token(currency).with_token(currency);
        assert_eq!(cfg.tokens, [PATH_USD_ADDRESS, currency]);
        let (result, recorded, _home) = login(&[Step::Approve(|_| {})], 600, &cfg.tokens).await;
        result.unwrap();
        let request = requested_key(&recorded.lock().unwrap().code_form);
        // Each token gets a limit and its transfers; only pathUSD may approve the DEX for swaps.
        assert_eq!(
            request["limits"],
            json!([
                { "limit": "0x989680", "token": PATH_USD_ADDRESS },
                { "limit": "0x989680", "token": currency },
            ])
        );
        let scopes: Vec<_> = request["scopes"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|scope| scope["address"] == json!(currency))
            .cloned()
            .collect();
        assert_eq!(
            scopes,
            [
                json!({ "address": currency, "selector": "0xa9059cbb" }),
                json!({ "address": currency, "selector": "0x95777d59" }),
            ]
        );
        // SAFETY: serialized by the guard.
        unsafe { env::remove_var(TEMPO_HOME_ENV) };
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn login_fails_before_device_code_when_store_is_unwritable() {
        let _guard = test_env_mutex().lock().await;
        let home = tempfile::NamedTempFile::new().unwrap();
        // SAFETY: serialized by the guard.
        unsafe { env::set_var(TEMPO_HOME_ENV, home.path()) };
        let cfg = EnsureAccessKeyConfig {
            tempo_id_url: "http://127.0.0.1:1".to_owned(),
            no_browser: true,
            ..EnsureAccessKeyConfig::from_env(4217)
        };
        let error = ensure_access_key(cfg).await.unwrap_err().to_string();
        // SAFETY: serialized by the guard.
        unsafe { env::remove_var(TEMPO_HOME_ENV) };

        let dir = home.path().join("foundry");
        let expected = format!("cannot save the access key in {}: ", dir.display());
        assert!(error.starts_with(&expected), "{error}");
    }
}
