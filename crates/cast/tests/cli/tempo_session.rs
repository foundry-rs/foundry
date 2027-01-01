//! CLI tests for `cast tempo session`.

use alloy_primitives::{Address, B256, address};
use axum::{
    Json, Router,
    extract::State,
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
    routing::post,
};
use foundry_common::tempo::{TEMPO_HOME_ENV, tempo_accounts_store_path};
use foundry_test_utils::TestCommand;
use mpp::{
    client::tempo::session::{
        channel_ops::compute_precompile_channel_id_from_descriptor_with_escrow,
        store::{ChannelStore, SqliteChannelStore, SqliteChannelStoreOptions, StoredChannelEntry},
    },
    protocol::{
        core::{
            Base64UrlJson, IntentName, MethodName, PaymentChallenge, format_www_authenticate,
            parse_authorization,
        },
        methods::tempo::{SessionReceipt, session::ChannelDescriptor},
    },
};
use serde_json::{Value, json};
use std::{
    env, fs,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};
use tempo_contracts::precompiles::TIP20_CHANNEL_RESERVE_ADDRESS;

const CHAIN_ID: u64 = 42431;
const PAYER: Address = address!("0xf39Fd6e51aad88F6F4ce6aB8827279cffFb92266");
const ACCESS_KEY: Address = address!("0x70997970C51812dc3A010C7d01b50e0d17dc79C8");
const ACCESS_KEY_PK: &str = "0x59c6995e998f97a5a0044966f0945389dc9e86dae88c7a8412f4603b6b78690d";
const OTHER_ACCOUNT: Address = address!("0x90F79bf6EB2c4f870365E785982E1f101E93b906");
const OTHER_KEY: Address = address!("0x3C44CdDdB6a900fa2b585dd299e03d12FA4293BC");
const OTHER_KEY_PK: &str = "0x5de4111afa1a4b94908f83103eb1f1706367c2e68ca870fc3fb9a804cdab365a";
const PAYEE: Address = address!("0x00000000000000000000000000000000000000aa");
const TOKEN: Address = address!("0x20c0000000000000000000000000000000000000");
const DEPOSIT: u128 = 20_000;
const SPENT: u128 = 1_000;
const CLOSE_TX: &str = "0x1111111111111111111111111111111111111111111111111111111111111111";

/// Serializes the tests that point `TEMPO_HOME` at their fixture to find the store paths.
static TEMPO_HOME_LOCK: Mutex<()> = Mutex::new(());

/// How the mock server behaves.
struct Mock {
    /// Answer close requests with an error.
    refuse_close: bool,
    /// The payee the server's challenge pays.
    payee: Address,
    /// On-chain channel deposit.
    deposit: u128,
    /// The chain ID the chain RPC reports.
    chain_id: u64,
}

impl Default for Mock {
    fn default() -> Self {
        Self { refuse_close: false, payee: PAYEE, deposit: DEPOSIT, chain_id: CHAIN_ID }
    }
}

/// A paid RPC at `/rpc` that answers Tempo session credentials, and the chain at `/chain` that
/// holds the channel.
struct MockServer {
    url: String,
    challenge: String,
    refuse_close: bool,
    deposit: Mutex<u128>,
    chain_id: u64,
    /// Every credential the paid RPC received.
    credentials: Mutex<Vec<Value>>,
}

impl MockServer {
    async fn spawn(mock: Mock) -> Arc<Self> {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let challenge = PaymentChallenge {
            id: "challenge".to_owned(),
            realm: "127.0.0.1".to_owned(),
            method: MethodName::new("tempo"),
            intent: IntentName::new("session"),
            request: Base64UrlJson::from_value(&json!({
                "amount": "100",
                "unitType": "request",
                "currency": TOKEN,
                "recipient": mock.payee,
                "suggestedDeposit": DEPOSIT.to_string(),
                "methodDetails": {
                    "chainId": CHAIN_ID,
                    "escrowContract": TIP20_CHANNEL_RESERVE_ADDRESS,
                },
            }))
            .unwrap(),
            expires: None,
            description: None,
            digest: None,
            opaque: None,
            header: None,
            legacy_unicode_escape: false,
        };
        let server = Arc::new(Self {
            url,
            challenge: format_www_authenticate(&challenge).unwrap(),
            refuse_close: mock.refuse_close,
            deposit: Mutex::new(mock.deposit),
            chain_id: mock.chain_id,
            credentials: Mutex::default(),
        });
        let app = Router::new()
            .route("/rpc", post(paid_rpc))
            .route("/chain", post(chain_rpc))
            .with_state(server.clone());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        server
    }

    fn rpc_url(&self) -> String {
        format!("{}/rpc", self.url)
    }

    fn chain_url(&self) -> String {
        format!("{}/chain", self.url)
    }

    fn credentials(&self) -> Vec<Value> {
        self.credentials.lock().unwrap().clone()
    }
}

async fn paid_rpc(State(server): State<Arc<MockServer>>, headers: HeaderMap) -> Response {
    let Some(authorization) = headers.get(header::AUTHORIZATION) else {
        return (
            StatusCode::PAYMENT_REQUIRED,
            [(header::WWW_AUTHENTICATE, server.challenge.clone())],
            "payment required",
        )
            .into_response();
    };
    let credential = parse_authorization(authorization.to_str().unwrap()).unwrap();
    server.credentials.lock().unwrap().push(serde_json::to_value(&credential).unwrap());
    let payload = &credential.payload;
    if payload["action"] != "close" {
        return (StatusCode::BAD_REQUEST, "only closes are expected").into_response();
    }
    if server.refuse_close {
        return (StatusCode::BAD_REQUEST, "close refused").into_response();
    }
    let cumulative = payload["cumulativeAmount"].as_str().unwrap();
    let mut receipt = SessionReceipt::new(
        "2026-01-01T00:00:00Z",
        &credential.challenge.id,
        payload["channelId"].as_str().unwrap(),
        cumulative,
        cumulative,
    );
    receipt.tx_hash = Some(CLOSE_TX.to_owned());
    *server.deposit.lock().unwrap() = 0;
    ([("payment-receipt", receipt.to_header().unwrap())], "{}").into_response()
}

async fn chain_rpc(
    State(server): State<Arc<MockServer>>,
    Json(request): Json<Value>,
) -> Json<Value> {
    let result = match request["method"].as_str().unwrap() {
        "eth_chainId" => json!(format!("{:#x}", server.chain_id)),
        // `getChannelState` returns (settled, deposit, closeRequestedAt).
        "eth_call" => {
            let deposit = *server.deposit.lock().unwrap();
            json!(format!("0x{:064x}{deposit:064x}{:064x}", 0, 0))
        }
        method => {
            return Json(json!({
                "jsonrpc": "2.0",
                "id": request["id"],
                "error": {"code": -32601, "message": format!("unexpected {method}")},
            }));
        }
    };
    Json(json!({"jsonrpc": "2.0", "id": request["id"], "result": result}))
}

/// The Tempo Accounts store path that `cast` uses with `tempo_home` as its Tempo home.
fn accounts_store_path(tempo_home: &Path) -> PathBuf {
    let _guard = TEMPO_HOME_LOCK.lock().unwrap();
    // SAFETY: these tests run under nextest, one process per test, and the lock serializes them
    // under `cargo test`, where another test's thread could still read the environment.
    unsafe { env::set_var(TEMPO_HOME_ENV, tempo_home) };
    let path = tempo_accounts_store_path().unwrap();
    // SAFETY: as above.
    unsafe { env::remove_var(TEMPO_HOME_ENV) };
    path
}

/// Write an Accounts store whose active account is the first of `keys`, given as
/// (account, access key address, access key private key).
fn write_accounts(tempo_home: &Path, keys: &[(Address, Address, &str)]) {
    let path = accounts_store_path(tempo_home);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let store = json!({
        "tempo-cli.store": {
            "state": {
                "activeAccount": 0,
                "chainId": CHAIN_ID,
                "accounts": keys.iter().map(|(account, ..)| json!({"address": account})).collect::<Vec<_>>(),
                "accessKeys": keys.iter().map(|(account, key, private_key)| json!({
                    "access": account,
                    "address": key,
                    "chainId": CHAIN_ID,
                    "keyType": "secp256k1",
                    "privateKey": private_key,
                })).collect::<Vec<_>>(),
            },
        },
    });
    fs::write(path, serde_json::to_vec(&store).unwrap()).unwrap();
}

/// Store a channel to `payee` that `PAYER`'s `ACCESS_KEY` opened with `rpc_url`, having paid
/// `SPENT`.
async fn write_channel(tempo_home: &Path, rpc_url: &str, payee: Address) -> B256 {
    let descriptor = ChannelDescriptor {
        payer: PAYER.to_string(),
        payee: payee.to_string(),
        operator: Address::ZERO.to_string(),
        token: TOKEN.to_string(),
        salt: B256::repeat_byte(1).to_string(),
        authorized_signer: ACCESS_KEY.to_string(),
        expiring_nonce_hash: B256::repeat_byte(2).to_string(),
    };
    let channel_id = compute_precompile_channel_id_from_descriptor_with_escrow(
        &descriptor,
        TIP20_CHANNEL_RESERVE_ADDRESS,
        CHAIN_ID,
    )
    .unwrap();
    let path = accounts_store_path(tempo_home).with_file_name("channels.db");
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let origin = url::Url::parse(rpc_url).unwrap().origin().ascii_serialization();
    SqliteChannelStore::open(SqliteChannelStoreOptions {
        namespace: origin.clone(),
        path: Some(path),
        request_url: Some(rpc_url.to_owned()),
    })
    .unwrap()
    .set(&StoredChannelEntry {
        channel_id,
        cumulative_amount: SPENT,
        deposit: DEPOSIT,
        descriptor,
        settlement_route: None,
        escrow: TIP20_CHANNEL_RESERVE_ADDRESS,
        chain_id: CHAIN_ID,
        opened: true,
        pending_open: None,
        origin: Some(origin),
    })
    .await
    .unwrap();
    channel_id
}

/// Write the default fixture: `PAYER`'s key alone in the store, and its channel.
async fn write_stores(tempo_home: &Path, server: &MockServer) -> B256 {
    write_accounts(tempo_home, &[(PAYER, ACCESS_KEY, ACCESS_KEY_PK)]);
    write_channel(tempo_home, &server.rpc_url(), PAYEE).await
}

/// Start `cast tempo session` with `tempo_home` as the Tempo home.
fn session<'a>(cmd: &'a mut TestCommand, tempo_home: &Path) -> &'a mut TestCommand {
    let cmd = cmd.cast_fuse();
    cmd.env(TEMPO_HOME_ENV, tempo_home);
    cmd.args(["tempo", "session"])
}

fn channel_row(server: &MockServer, channel_id: B256) -> String {
    format!("{channel_id}\t{}\t{CHAIN_ID}\t{TOKEN}\t0.020000\t0.001000\tactive\n", server.url)
}

#[casttest]
async fn tempo_session_list_shows_stored_channels(cmd: _) {
    let server = MockServer::spawn(Mock::default()).await;
    let tempo_home = tempfile::tempdir().unwrap();
    let channel_id = write_stores(tempo_home.path(), &server).await;

    session(&mut cmd, tempo_home.path())
        .arg("list")
        .assert_success()
        .stdout_eq(channel_row(&server, channel_id));
    session(&mut cmd, tempo_home.path())
        .args(["list", "--rpc-url", &server.rpc_url()])
        .assert_success()
        .stdout_eq(channel_row(&server, channel_id));
    session(&mut cmd, tempo_home.path()).args(["list", "--json"]).assert_json_stdout(
        json!({
            "schema_version": 1,
            "success": true,
            "data": [{
                "channelId": channel_id,
                "origin": server.url,
                "chainId": CHAIN_ID,
                "token": TOKEN,
                "deposit": DEPOSIT.to_string(),
                "cumulativeAmount": SPENT.to_string(),
                "state": "active",
            }],
            "errors": [],
            "warnings": [],
        })
        .to_string(),
    );
    session(&mut cmd, tempo_home.path())
        .args(["list", "--rpc-url", "https://other.example/rpc"])
        .assert_success()
        .stdout_eq("")
        .stderr_eq("No session channels\n");
}

#[casttest]
async fn tempo_session_list_imports_tempo_wallet_channels(cmd: _) {
    let server = MockServer::spawn(Mock::default()).await;
    let tempo_home = tempfile::tempdir().unwrap();
    let channel_id = write_stores(tempo_home.path(), &server).await;
    // Only the Tempo Wallet 0.x store holds the key and its channel.
    let store = accounts_store_path(tempo_home.path());
    let legacy = tempo_home.path().join("wallet").join("store.json");
    fs::rename(store.parent().unwrap(), legacy.parent().unwrap()).unwrap();

    session(&mut cmd, tempo_home.path())
        .arg("list")
        .assert_success()
        .stdout_eq(channel_row(&server, channel_id))
        .stderr_eq(format!(
            "Imported Tempo access keys from {0} into {1}. {0} still holds their private keys, \
             so `cast wallet session revoke --local` does not erase them there; delete it once \
             nothing else uses it\n",
            // Snapbox normalizes the separators in the output to `/`.
            legacy.display().to_string().replace('\\', "/"),
            store.display().to_string().replace('\\', "/"),
        ));
}

#[casttest]
async fn tempo_session_close_refunds_unspent_deposit(cmd: _) {
    let server = MockServer::spawn(Mock::default()).await;
    let tempo_home = tempfile::tempdir().unwrap();
    let channel_id = write_stores(tempo_home.path(), &server).await;

    // The close settles what the channel already paid and pays nothing more.
    session(&mut cmd, tempo_home.path())
        .args(["close", &channel_id.to_string(), "--rpc-url", &server.rpc_url()])
        .args(["--settlement-rpc-url", &server.chain_url()])
        .assert_success()
        .stdout_eq(format!("{channel_id}\t{CLOSE_TX}\t0.019000\n"))
        .stderr_eq(format!(
            "Closed channel {channel_id}: refunded 0.019000 of 0.020000 (spent 0.001000) in \
             {CLOSE_TX}\n"
        ));
    let credentials = server.credentials();
    assert_eq!(credentials.len(), 1, "{credentials:?}");
    assert_eq!(credentials[0]["payload"]["cumulativeAmount"], SPENT.to_string());

    session(&mut cmd, tempo_home.path())
        .arg("list")
        .assert_success()
        .stdout_eq("")
        .stderr_eq("No session channels\n");
}

#[casttest]
async fn tempo_session_close_signs_with_the_channels_key(cmd: _) {
    let server = MockServer::spawn(Mock::default()).await;
    let tempo_home = tempfile::tempdir().unwrap();
    // The active account holds another key, which cannot sign for the channel.
    write_accounts(
        tempo_home.path(),
        &[(OTHER_ACCOUNT, OTHER_KEY, OTHER_KEY_PK), (PAYER, ACCESS_KEY, ACCESS_KEY_PK)],
    );
    let channel_id = write_channel(tempo_home.path(), &server.rpc_url(), PAYEE).await;

    session(&mut cmd, tempo_home.path())
        .args(["close", "--all", "--rpc-url", &server.rpc_url()])
        .args(["--settlement-rpc-url", &server.chain_url()])
        .assert_success()
        .stdout_eq(format!("{channel_id}\t{CLOSE_TX}\t0.019000\n"));
    let credentials = server.credentials();
    assert_eq!(credentials.len(), 1, "{credentials:?}");
    assert_eq!(credentials[0]["source"], format!("did:pkh:eip155:{CHAIN_ID}:{PAYER}"));
}

#[casttest]
async fn tempo_session_close_needs_the_channels_key(cmd: _) {
    let server = MockServer::spawn(Mock::default()).await;
    let tempo_home = tempfile::tempdir().unwrap();
    // The payer's only key in the store is not the one that opened the channel.
    write_accounts(tempo_home.path(), &[(PAYER, OTHER_KEY, OTHER_KEY_PK)]);
    let channel_id = write_channel(tempo_home.path(), &server.rpc_url(), PAYEE).await;
    let store = accounts_store_path(tempo_home.path());

    session(&mut cmd, tempo_home.path())
        .args(["close", &channel_id.to_string(), "--rpc-url", &server.rpc_url()])
        .args(["--settlement-rpc-url", &server.chain_url()])
        .assert_failure()
        .stdout_eq("")
        .stderr_eq(format!(
            "Error: failed to close channel {channel_id}: the access key {ACCESS_KEY} of account \
             {PAYER} that opened this channel on chain {CHAIN_ID} is not in the Tempo key store \
             at {}, or has expired; nothing was closed\nError: failed to close 1 of 1 session \
             channels\n",
            // Snapbox normalizes the separators in the output to `/`.
            store.display().to_string().replace('\\', "/")
        ));
    assert!(server.credentials().is_empty());
    session(&mut cmd, tempo_home.path())
        .arg("list")
        .assert_success()
        .stdout_eq(channel_row(&server, channel_id));
}

#[casttest]
async fn tempo_session_close_never_pays_another_payee(cmd: _) {
    let other_payee = Address::repeat_byte(0xbb);
    let server = MockServer::spawn(Mock { payee: other_payee, ..Default::default() }).await;
    let tempo_home = tempfile::tempdir().unwrap();
    let channel_id = write_stores(tempo_home.path(), &server).await;
    // The server's challenge restores this other channel, which must not stand in for ours.
    write_channel(tempo_home.path(), &server.rpc_url(), other_payee).await;

    session(&mut cmd, tempo_home.path())
        .args(["close", &channel_id.to_string(), "--rpc-url", &server.rpc_url()])
        .args(["--settlement-rpc-url", &server.chain_url()])
        .assert_failure()
        .stderr_eq(format!(
            "Error: failed to close channel {channel_id}: the server's session challenge does \
             not pay this channel (HTTP 402 Payment Required), so it cannot close it\nError: \
             failed to close 1 of 1 session channels\n"
        ));
    assert!(server.credentials().is_empty());
}

#[casttest]
async fn tempo_session_close_forgets_channel_already_closed_on_chain(cmd: _) {
    let server = MockServer::spawn(Mock { deposit: 0, ..Default::default() }).await;
    let tempo_home = tempfile::tempdir().unwrap();
    let channel_id = write_stores(tempo_home.path(), &server).await;

    session(&mut cmd, tempo_home.path())
        .args(["close", &channel_id.to_string(), "--rpc-url", &server.rpc_url()])
        .args(["--settlement-rpc-url", &server.chain_url()])
        .assert_success()
        .stdout_eq("")
        .stderr_eq(format!(
            "Channel {channel_id} is already closed on chain; removed it from the store\n"
        ));
    assert!(server.credentials().is_empty());
    session(&mut cmd, tempo_home.path()).arg("list").assert_success().stdout_eq("");
}

#[casttest]
async fn tempo_session_close_keeps_channel_when_settlement_rpc_is_another_chain(cmd: _) {
    // Another network shows no deposit for the channel.
    let server = MockServer::spawn(Mock { deposit: 0, chain_id: 4217, ..Default::default() }).await;
    let tempo_home = tempfile::tempdir().unwrap();
    let channel_id = write_stores(tempo_home.path(), &server).await;

    session(&mut cmd, tempo_home.path())
        .args(["close", &channel_id.to_string(), "--rpc-url", &server.rpc_url()])
        .args(["--settlement-rpc-url", &server.chain_url()])
        .assert_failure()
        .stdout_eq("")
        .stderr_eq(format!(
            "Error: failed to close channel {channel_id}: the settlement RPC is on chain 4217, \
             but the channel is on chain {CHAIN_ID}\nError: failed to close 1 of 1 session \
             channels\n"
        ));
    assert!(server.credentials().is_empty());
    session(&mut cmd, tempo_home.path())
        .arg("list")
        .assert_success()
        .stdout_eq(channel_row(&server, channel_id));
}

#[casttest]
async fn tempo_session_close_errors_hide_the_rpc_api_key(cmd: _) {
    let server = MockServer::spawn(Mock::default()).await;
    // A paid RPC that refuses connections, with an API key in its path and query.
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    drop(listener);
    let rpc_url = format!("{origin}/rpc/SECRET_PATH_KEY?key=SECRET_QUERY_KEY");
    let tempo_home = tempfile::tempdir().unwrap();
    write_accounts(tempo_home.path(), &[(PAYER, ACCESS_KEY, ACCESS_KEY_PK)]);
    let channel_id = write_channel(tempo_home.path(), &rpc_url, PAYEE).await;

    let output = session(&mut cmd, tempo_home.path())
        .args(["close", &channel_id.to_string(), "--rpc-url", &rpc_url])
        .args(["--settlement-rpc-url", &server.chain_url()])
        .assert_failure()
        .stderr_eq(format!(
            "Error: failed to close channel {channel_id}: [..]\nError: failed to close 1 of 1 \
             session channels\n"
        ))
        .get_output()
        .stderr
        .clone();
    let stderr = String::from_utf8(output).unwrap();
    assert!(!stderr.contains("SECRET"), "{stderr}");

    // Nor does a settlement RPC that refuses connections.
    let settlement_rpc_url = format!("{origin}/chain/SECRET_PATH_KEY?key=SECRET_QUERY_KEY");
    let output = session(&mut cmd, tempo_home.path())
        .args(["close", &channel_id.to_string(), "--rpc-url", &rpc_url])
        .args(["--settlement-rpc-url", &settlement_rpc_url])
        .assert_failure()
        .get_output()
        .stderr
        .clone();
    let stderr = String::from_utf8(output).unwrap();
    assert!(!stderr.contains("SECRET"), "{stderr}");
}

#[casttest]
async fn tempo_session_close_rejects_unknown_channel(cmd: _) {
    let server = MockServer::spawn(Mock::default()).await;
    let tempo_home = tempfile::tempdir().unwrap();
    write_stores(tempo_home.path(), &server).await;

    let unknown = B256::repeat_byte(0xcc);
    session(&mut cmd, tempo_home.path())
        .args(["close", &unknown.to_string(), "--rpc-url", &server.rpc_url()])
        .assert_failure()
        .stderr_eq(format!(
            "Error: no session channel {unknown} for {} in the channel store; see `cast tempo \
             session list`\n",
            server.url
        ));
}

#[casttest]
async fn tempo_session_close_keeps_channel_the_server_refuses_to_close(cmd: _) {
    let server = MockServer::spawn(Mock { refuse_close: true, ..Default::default() }).await;
    let tempo_home = tempfile::tempdir().unwrap();
    let channel_id = write_stores(tempo_home.path(), &server).await;

    session(&mut cmd, tempo_home.path())
        .args(["close", "--all", "--rpc-url", &server.rpc_url()])
        .args(["--settlement-rpc-url", &server.chain_url()])
        .assert_failure()
        .stdout_eq("")
        .stderr_eq(format!(
            "Error: failed to close channel {channel_id}: close request returned 400 Bad \
             Request: close refused\nError: failed to close 1 of 1 session channels\n"
        ));
    session(&mut cmd, tempo_home.path())
        .arg("list")
        .assert_success()
        .stdout_eq(channel_row(&server, channel_id));

    // With `--json`, stdout holds one failure document.
    session(&mut cmd, tempo_home.path())
        .args(["close", "--all", "--json", "--rpc-url", &server.rpc_url()])
        .args(["--settlement-rpc-url", &server.chain_url()])
        .assert_json_stdout_with_status(
            false,
            json!({
                "schema_version": 1,
                "success": false,
                "data": [],
                "errors": [{
                    "level": "error",
                    "code": "tempo.session.close_failed",
                    "message": format!(
                        "failed to close channel {channel_id}: close request returned 400 Bad \
                         Request: close refused"
                    ),
                }],
                "warnings": [],
            })
            .to_string(),
        );
}
