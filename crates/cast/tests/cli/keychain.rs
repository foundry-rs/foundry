//! CLI tests for `cast keychain` subcommands.

use crate::{EIP7702_PROMPT, PRECOMPUTED_VADDR_SALT_FOR_ADDR1};
use alloy_consensus::{TxEnvelope, transaction::SignerRecoverable};
use alloy_eips::{Decodable2718, Encodable2718};
use alloy_primitives::{Address, B256, U256, hex};
use alloy_rlp::{Header, PayloadView};
use alloy_rpc_types::Authorization;
use alloy_signer::SignerSync;
use alloy_signer_local::PrivateKeySigner;
use anvil::NodeConfig;
use foundry_cli::utils::parse_json;
use foundry_evm::core::tempo::PATH_USD_ADDRESS;
use foundry_test_utils::{TestCommand, str, util::OutputExt};
use path_slash::PathExt;
use serde_json::json;
use std::{
    fs,
    io::{Read, Write},
    net::TcpListener,
    path::Path,
    thread,
    time::Duration,
};
use tempo_alloy::accounts::TempoAccountsStore;
use tempo_contracts::precompiles::TIP20_FACTORY_ADDRESS;
use tempo_hardfork::TempoHardfork;
use tempo_primitives::{
    TempoTxEnvelope,
    transaction::{KeychainSignature, PrimitiveSignature, TempoSignature},
};

/// Anvil test accounts (standard mnemonic).
mod accounts {
    pub const PK1: &str = "0xac0974bec39a17e36ba4a6b4d238ff944bacb478cbed5efcae784d7bf4f2ff80";
    pub const PK2: &str = "0x59c6995e998f97a5a0044966f0945389dc9e86dae88c7a8412f4603b6b78690d";
    pub const PK3: &str = "0x5de4111afa1a4b94908f83103eb1f1706367c2e68ca870fc3fb9a804cdab365a";
    pub const ADDR1: &str = "0xf39Fd6e51aad88F6F4ce6aB8827279cffFb92266";
    pub const ADDR2: &str = "0x70997970C51812dc3A010C7d01b50e0d17dc79C8";
    pub const ADDR3: &str = "0x3C44CdDdB6a900fa2b585dd299e03d12FA4293BC";
}

fn path_usd() -> String {
    PATH_USD_ADDRESS.to_string()
}

pub(crate) fn signed_eip7702_authorization() -> String {
    let signer: PrivateKeySigner = accounts::PK2.parse().unwrap();
    let authorization = Authorization {
        chain_id: U256::from(31337),
        address: accounts::ADDR3.parse().unwrap(),
        nonce: 0,
    };
    let signature = signer.sign_hash_sync(&authorization.signature_hash()).unwrap();
    hex::encode_prefixed(alloy_rlp::encode(authorization.into_signed(signature)))
}

fn write_accounts_store(tempo_home: &Path, chain_id: u64) {
    let wallet = tempo_home.join("foundry");
    fs::create_dir_all(&wallet).expect("create Foundry Tempo store dir");
    let store = serde_json::json!({
        "tempo-cli.store": {
            "state": {
                "activeAccount": 0,
                "chainId": chain_id,
                "accounts": [{"address": accounts::ADDR1}],
                "accessKeys": [{
                    "access": accounts::ADDR1,
                    "address": accounts::ADDR2,
                    "chainId": chain_id,
                    "keyType": "secp256k1",
                    "privateKey": accounts::PK2,
                }],
            },
        },
    });
    fs::write(
        wallet.join("store.json"),
        serde_json::to_vec(&store).expect("serialize Tempo Accounts store"),
    )
    .expect("write Tempo Accounts store");
}

fn spawn_fee_payer_service(
    fee_payer: PrivateKeySigner,
    fee_token: Address,
) -> (String, thread::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind fee payer service");
    let address = listener.local_addr().expect("fee payer service address");
    let handle = thread::spawn(move || {
        let (mut stream, _) = listener.accept().expect("accept fee payer request");
        stream
            .set_read_timeout(Some(Duration::from_secs(10)))
            .expect("set fee payer service timeout");

        let mut request = Vec::new();
        let (body_offset, content_length) = loop {
            let mut chunk = [0u8; 4096];
            let read = stream.read(&mut chunk).expect("read fee payer request");
            assert_ne!(read, 0, "fee payer request ended before its body");
            request.extend_from_slice(&chunk[..read]);

            let Some(header_end) = request.windows(4).position(|window| window == b"\r\n\r\n")
            else {
                continue;
            };
            let headers =
                std::str::from_utf8(&request[..header_end]).expect("HTTP headers are UTF-8");
            let content_length = headers
                .lines()
                .find_map(|line| {
                    let (name, value) = line.split_once(':')?;
                    name.eq_ignore_ascii_case("content-length")
                        .then(|| value.trim().parse::<usize>().expect("valid content length"))
                })
                .expect("fee payer request has content length");
            let body_offset = header_end + 4;
            if request.len() >= body_offset + content_length {
                break (body_offset, content_length);
            }
        };

        let rpc: serde_json::Value =
            serde_json::from_slice(&request[body_offset..body_offset + content_length])
                .expect("valid fee payer JSON-RPC request");
        assert_eq!(rpc["method"], "eth_signRawTransaction");
        let raw = rpc["params"][0].as_str().expect("raw transaction parameter");
        let bytes = hex::decode(raw).expect("decode fee payer transaction");
        assert_eq!(bytes.first(), Some(&0x76), "fee payer request is a Tempo AA transaction");
        let mut encoded_fields = &bytes[1..];
        let PayloadView::List(fields) =
            Header::decode_raw(&mut encoded_fields).expect("decode fee payer transaction fields")
        else {
            panic!("fee payer request must contain an RLP list")
        };
        assert!(encoded_fields.is_empty(), "fee payer request has trailing bytes");
        assert_eq!(fields[11], [0x00], "fee payer request has the signature placeholder");

        // The fee-payer service encoding uses 0x00 as a signature marker. Normalize that
        // sponsor-owned field to an empty value so the standard envelope decoder can recover the
        // user signature before the mock sponsor fills it.
        let mut payload = Vec::new();
        for (index, field) in fields.into_iter().enumerate() {
            if index == 11 {
                payload.push(0x80);
            } else {
                payload.extend_from_slice(field);
            }
        }
        let mut normalized = vec![0x76];
        Header { list: true, payload_length: payload.len() }.encode(&mut normalized);
        normalized.extend_from_slice(&payload);
        let TempoTxEnvelope::AA(unsigned) =
            TempoTxEnvelope::decode_2718(&mut normalized.as_slice())
                .expect("decode Tempo transaction")
        else {
            panic!("fee payer request must contain a Tempo AA transaction")
        };
        let user = unsigned.recover_signer().expect("recover transaction signer");
        let (mut tx, user_signature, _) = unsigned.into_parts();
        tx.fee_token = Some(fee_token);
        tx.fee_payer_signature = Some(
            fee_payer
                .sign_hash_sync(&tx.fee_payer_signature_hash(user))
                .expect("sign fee payer authorization"),
        );

        let signed = TempoTxEnvelope::AA(tx.into_signed(user_signature));
        let mut encoded = Vec::new();
        signed.encode_2718(&mut encoded);
        let response = serde_json::json!({
            "jsonrpc": "2.0",
            "id": rpc["id"],
            "result": hex::encode_prefixed(encoded),
        })
        .to_string();
        write!(
            stream,
            "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
            response.len(),
            response,
        )
        .expect("write fee payer response");
    });
    (format!("http://{address}"), handle)
}

const ADDRESS_REGISTRY: &str = "0xFDC0000000000000000000000000000000000000";

fn tip20_factory() -> String {
    TIP20_FACTORY_ADDRESS.to_string()
}

const MISSING_SESSION_ID: &str =
    "0x5555555555555555555555555555555555555555555555555555555555555555";

fn batch_send_transfer_call(path_usd: &str) -> String {
    format!("{path_usd}::transfer(address,uint256):{},0", accounts::ADDR3)
}

fn assert_wrong_chain_error(stderr: &str) {
    assert!(stderr.contains("is for chain 31338"), "unexpected stderr:\n{stderr}");
    assert!(stderr.contains("command is using chain 31337"), "unexpected stderr:\n{stderr}");
}

fn cast_send_session_script(path_usd: &str) -> String {
    format!(
        r#"#!/bin/sh
set -eu
test -n "${{TEMPO_SESSION_ID:-}}"
tx_hash=$("${{CAST_BIN}}" send "{path_usd}" 'transfer(address,uint256)' "{recipient}" 0 --rpc-url "${{RPC_URL}}" --tempo.fee-token "{path_usd}" --async)
"${{CAST_BIN}}" receipt "$tx_hash" --rpc-url "${{RPC_URL}}" >/dev/null
printf '%s\n' "$tx_hash"
"#,
        recipient = accounts::ADDR3,
    )
}

fn create_session(cmd: &mut TestCommand, tempo_home: &Path, chain_id: &str) -> (String, String) {
    create_session_with_scope(cmd, tempo_home, chain_id, &path_usd())
}

fn create_session_with_scope(
    cmd: &mut TestCommand,
    tempo_home: &Path,
    chain_id: &str,
    scope: &str,
) -> (String, String) {
    cmd.cast_fuse();
    cmd.env("TEMPO_HOME", tempo_home);
    let create_output = cmd
        .args([
            "--json",
            "wallet",
            "session",
            "create",
            "--root",
            accounts::ADDR1,
            "--chain-id",
            chain_id,
            "--expires",
            "10m",
            "--scope",
            scope,
            "--spend-limit",
            "PathUSD=1000000",
            "--spend-limit",
            "AlphaUSD=1000000",
            "--private-key",
            accounts::PK1,
        ])
        .assert_success()
        .get_output()
        .stdout_lossy();

    let created: serde_json::Value =
        serde_json::from_str(create_output.trim()).expect("session create emits JSON");
    let session_id = created["session_id"].as_str().expect("session_id").to_string();
    let key_address = created["key_address"].as_str().expect("key_address").to_string();
    (session_id, key_address)
}

fn assert_accounts_store_key_retired(tempo_home: &Path, context: &str) {
    let store_file = tempo_home.join("foundry/store.json");
    let contents = fs::read_to_string(&store_file).expect("store.json exists");
    let store: serde_json::Value = serde_json::from_str(&contents).expect("valid store.json");
    let keys =
        store["tempo-cli.store"]["state"]["accessKeys"].as_array().expect("accessKeys array");
    assert!(
        keys.iter().all(|key| key.get("privateKey").is_none()),
        "{context} managed key must not retain private key material:\n{contents}"
    );
    assert!(!tempo_home.join("foundry/sessions.toml").exists());
}

fn assert_accounts_store_key_signable(tempo_home: &Path, context: &str) {
    let store_file = tempo_home.join("foundry/store.json");
    let contents = fs::read_to_string(&store_file).expect("store.json exists");
    let store: serde_json::Value = serde_json::from_str(&contents).expect("valid store.json");
    let keys =
        store["tempo-cli.store"]["state"]["accessKeys"].as_array().expect("accessKeys array");
    assert!(
        keys.iter().any(|key| key.get("privateKey").is_some()),
        "{context} managed key should retain private key material:\n{contents}"
    );
    assert!(!tempo_home.join("foundry/sessions.toml").exists());
}

fn assert_async_tx_hash(stdout: &str, command: &str) {
    assert!(
        stdout.trim().starts_with("0x"),
        "expected {command} --async to print a tx hash, got:\n{stdout}"
    );
}

fn assert_contains_tx_hash(stdout: &str, command: &str) {
    assert!(
        stdout.lines().any(|line| {
            let line = line.trim();
            line.len() == 66
                && line.starts_with("0x")
                && line[2..].chars().all(|c| c.is_ascii_hexdigit())
        }),
        "expected {command} to print a tx hash, got:\n{stdout}"
    );
}

fn assert_session_cleanup_failure(stderr: &str) {
    assert!(
        stderr.contains("failed to clean up Tempo session after inner command"),
        "unexpected stderr:\n{stderr}"
    );
    assert!(
        stderr.contains("session key is not provisioned on-chain yet"),
        "unexpected stderr:\n{stderr}"
    );
}

// `cast keychain rl --json` must emit `{"remaining":"<value>"}`, not a bare string.
#[casttest]
async fn keychain_rl_json_is_object(cmd: _) {
    let (_, handle) = anvil::spawn(NodeConfig::test_tempo()).await;
    let rpc = handle.http_endpoint();
    let path_usd = path_usd();

    let output = cmd
        .args([
            "keychain",
            "rl",
            accounts::ADDR1,
            accounts::ADDR2,
            &path_usd,
            "--rpc-url",
            &rpc,
            "--rpc-timeout",
            "5",
            "--json",
        ])
        .assert_success()
        .get_output()
        .stdout_lossy();

    let parsed: serde_json::Value =
        parse_json(output.trim()).expect("cast keychain rl --json should emit valid JSON");
    assert!(parsed.is_object(), "expected JSON object, got: {output}");
    assert!(
        parsed.get("remaining").is_some(),
        "expected 'remaining' key in JSON output, got: {output}"
    );
    // Must not be a bare string (old bug: `"0"`)
    assert!(!parsed.is_string(), "JSON output must not be a bare string, got: {output}");
}

// `cast keychain authorize --tempo.print-sponsor-hash --json` must emit
// `{"sponsor_hash":"0x..."}`, not a raw hex string.
#[casttest]
async fn keychain_authorize_sponsor_hash_json_is_object(cmd: _) {
    let (_, handle) = anvil::spawn(NodeConfig::test_tempo()).await;
    let rpc = handle.http_endpoint();

    let output = cmd
        .args([
            "keychain",
            "authorize",
            accounts::ADDR2, // key to authorize
            "--private-key",
            accounts::PK1,
            "--rpc-url",
            &rpc,
            "--tempo.print-sponsor-hash",
            "--json",
        ])
        .assert_success()
        .get_output()
        .stdout_lossy();

    let parsed: serde_json::Value = parse_json(output.trim())
        .expect("cast keychain authorize --tempo.print-sponsor-hash --json should emit valid JSON");
    assert!(parsed.is_object(), "expected JSON object, got: {output}");
    let hash = parsed
        .get("sponsor_hash")
        .and_then(|v| v.as_str())
        .unwrap_or_else(|| panic!("expected 'sponsor_hash' key in JSON output, got: {output}"));
    assert!(hash.starts_with("0x"), "sponsor_hash should be 0x-prefixed, got: {hash}");
    assert_eq!(hash.len(), 66, "sponsor_hash should be 32-byte hex (66 chars), got: {hash}");
}

// A `--from` that does not match the resolved root signer must be rejected, as in `cast send`.
#[casttest]
async fn keychain_authorize_rejects_mismatched_from(cmd: _) {
    let (_, handle) = anvil::spawn(NodeConfig::test_tempo()).await;
    let rpc = handle.http_endpoint();

    cmd.args([
        "keychain",
        "authorize",
        accounts::ADDR2,
        "--private-key",
        accounts::PK1,
        "--from",
        accounts::ADDR3,
        "--rpc-url",
        &rpc,
        "--tempo.print-sponsor-hash",
    ])
    .assert_failure()
    .stderr_eq(str![[r#"
Error: AccountKeychain transaction must be signed by root account 0x3C44CdDdB6a900fa2b585dd299e03d12FA4293BC; resolved signer is 0xf39Fd6e51aad88F6F4ce6aB8827279cffFb92266

"#]]);
}

// `policy add-call` merges into the scope read from `--root-account`, so a signer for another root
// must not install that scope on its own copy of the key.
#[casttest]
async fn keychain_policy_add_call_rejects_signer_for_other_root(cmd: _) {
    let (_, handle) = anvil::spawn(NodeConfig::test_tempo()).await;
    let rpc = handle.http_endpoint();
    let path_usd = path_usd();
    let root3_scopes = json!([{ "target": path_usd, "selectors": ["transfer(address,uint256)"] }]);
    let root1_scopes = json!([{ "target": accounts::ADDR3 }]);

    for (pk, scopes) in [(accounts::PK3, &root3_scopes), (accounts::PK1, &root1_scopes)] {
        cmd.cast_fuse()
            .args([
                "keychain",
                "authorize",
                accounts::ADDR2,
                "--scopes",
                &scopes.to_string(),
                "--private-key",
                pk,
                "--rpc-url",
                &rpc,
            ])
            .assert_success();
    }

    cmd.cast_fuse()
        .args([
            "keychain",
            "policy",
            "add-call",
            accounts::ADDR2,
            "--root-account",
            accounts::ADDR3,
            "--target",
            &path_usd,
            "--selector",
            "approve(address,uint256)",
            "--private-key",
            accounts::PK1,
            "--rpc-url",
            &rpc,
        ])
        .assert_failure()
        .stderr_eq(str![[r#"
Error: AccountKeychain transaction must be signed by root account 0x3C44CdDdB6a900fa2b585dd299e03d12FA4293BC; resolved signer is 0xf39Fd6e51aad88F6F4ce6aB8827279cffFb92266

"#]]);

    // The root signer must still match a requested `--from`.
    cmd.cast_fuse()
        .args([
            "keychain",
            "policy",
            "add-call",
            accounts::ADDR2,
            "--root-account",
            accounts::ADDR3,
            "--target",
            &path_usd,
            "--selector",
            "approve(address,uint256)",
            "--private-key",
            accounts::PK3,
            "--from",
            accounts::ADDR1,
            "--rpc-url",
            &rpc,
        ])
        .assert_failure()
        .stderr_eq(str![[r#"
Error: AccountKeychain transaction must be signed by root account 0xf39Fd6e51aad88F6F4ce6aB8827279cffFb92266; resolved signer is 0x3C44CdDdB6a900fa2b585dd299e03d12FA4293BC

"#]]);

    let output = cmd
        .cast_fuse()
        .args([
            "keychain",
            "inspect",
            accounts::ADDR2,
            "--root-account",
            accounts::ADDR1,
            "--rpc-url",
            &rpc,
            "--json",
        ])
        .assert_success()
        .get_output()
        .stdout_lossy();
    let parsed: serde_json::Value = parse_json(output.trim()).unwrap();
    let scopes = parsed["data"]["allowed_calls"]["scopes"].as_array().unwrap();
    assert_eq!(scopes.len(), 1, "root 1 scopes changed: {output}");
    assert_eq!(
        scopes[0]["target"].as_str().map(str::to_lowercase),
        Some(accounts::ADDR3.to_lowercase()),
        "root 1 scopes changed: {output}"
    );
}

#[casttest]
async fn keychain_rejects_remote_sponsor_instead_of_ignoring_it(cmd: _) {
    let (_, handle) = anvil::spawn(NodeConfig::test_tempo()).await;
    let rpc = handle.http_endpoint();

    let stderr = cmd
        .cast_fuse()
        .args([
            "keychain",
            "authorize",
            accounts::ADDR2,
            "--private-key",
            accounts::PK1,
            "--rpc-url",
            &rpc,
            "--sponsor-url",
            "http://localhost:1",
        ])
        .assert_failure()
        .get_output()
        .stderr_lossy();

    assert!(stderr.contains("--sponsor-url is not supported by cast keychain"), "{stderr}");
}

#[casttest]
fn key_authorization_signed_admin_round_trip(cmd: _) {
    let sign = [
        "key-authorization",
        "sign",
        accounts::ADDR2,
        "--chain-id",
        "31337",
        "--admin",
        "--private-key",
        accounts::PK1,
    ];
    let signed = cmd.args(sign).assert_success().get_output().stdout_lossy();
    let signed = signed.trim();
    assert!(signed.starts_with("0x"));

    // The signer binds the authorization to its own account, not the authorized key.
    let root = accounts::ADDR1.to_lowercase();
    cmd.cast_fuse().args(sign).arg("--json").assert_json_stdout(
        json!({
            "signed_key_authorization": signed,
            "signature_hash": "0xf9240b1b25e75cf9a56824e55dc3c7c8a13913786d4c28d4b1bee408ba79f9a4",
            "rlp_length": 121,
            "signer": root,
            "authorized_key_type": "secp256k1",
            "signature_type": "secp256k1",
            "witness": null,
            "is_admin": true,
            "account": root,
        })
        .to_string(),
    );

    let inspect = ["key-authorization", "inspect", signed];
    cmd.cast_fuse().args(inspect).arg("--json").assert_json_stdout(
        json!({
            "signed": true,
            "signer": root,
            "chain_id": 31337,
            "key_address": accounts::ADDR2.to_lowercase(),
            "key_type": "secp256k1",
            "is_admin": true,
            "account": root,
            "expiry": null,
            "witness": null,
            "enforce_limits": false,
            "scoped_calls": false,
        })
        .to_string(),
    );

    cmd.cast_fuse().args(inspect).args(["--account", accounts::ADDR2]).assert_failure().stderr_eq(
        format!(
            "Error: key authorization is bound to account {} but {} was expected\n",
            accounts::ADDR1,
            accounts::ADDR2
        ),
    );
}

#[casttest]
fn key_authorization_encode_admin_constraints(cmd: _) {
    let encode = ["key-authorization", "encode", accounts::ADDR2, "--chain-id", "31337", "--admin"];
    cmd.args(encode).assert_failure().stderr_eq("Error: --admin requires --account\n");
    cmd.cast_fuse()
        .args(encode)
        .args(["--account", accounts::ADDR1, "--expiry", "1782647677"])
        .assert_failure()
        .stderr_eq("Error: --admin cannot be combined with --expiry\n");
}

// On-chain (T6): authorize an admin key, then confirm it via `keychain is-admin --json`.
#[casttest]
async fn keychain_authorize_admin_then_is_admin(cmd: _) {
    let (_, handle) =
        anvil::spawn(NodeConfig::test_tempo().with_hardfork(Some(TempoHardfork::T6.into()))).await;
    let rpc = handle.http_endpoint();

    cmd.cast_fuse()
        .args([
            "keychain",
            "authorize",
            accounts::ADDR2, // admin key to authorize
            "--admin",
            "--private-key",
            accounts::PK1, // root account ADDR1
            "--rpc-url",
            &rpc,
        ])
        .assert_success();

    let output = cmd
        .cast_fuse()
        .args([
            "keychain",
            "is-admin",
            accounts::ADDR1, // root account
            accounts::ADDR2, // admin key
            "--rpc-url",
            &rpc,
            "--json",
        ])
        .assert_success()
        .get_output()
        .stdout_lossy();

    let parsed: serde_json::Value =
        parse_json(output.trim()).expect("cast keychain is-admin --json should emit valid JSON");
    assert!(parsed.is_object(), "expected JSON object, got: {output}");
    assert_eq!(parsed["is_admin"], serde_json::Value::Bool(true), "got: {output}");
}

// On-chain (T14): TIP-1137 retires admin keys, so `--admin` fails before sending.
#[casttest]
async fn keychain_authorize_admin_rejected_on_t14(cmd: _) {
    let (_, handle) =
        anvil::spawn(NodeConfig::test_tempo().with_hardfork(Some(TempoHardfork::T14.into()))).await;
    let rpc = handle.http_endpoint();

    cmd.cast_fuse()
        .args([
            "keychain",
            "authorize",
            accounts::ADDR2,
            "--admin",
            "--private-key",
            accounts::PK1,
            "--rpc-url",
            &rpc,
        ])
        .assert_failure()
        .stderr_eq(str![[r#"
Error: --admin is not supported on Tempo T14 or later: TIP-1137 retires admin keys; authorize a regular access key without --admin instead

"#]]);
}

// On-chain (T16): TIP-1209 disables self-grants, so authorizing the sender fails before sending.
#[casttest]
async fn keychain_authorize_self_grant_rejected_on_t16(cmd: _) {
    let (_, handle) =
        anvil::spawn(NodeConfig::test_tempo().with_hardfork(Some(TempoHardfork::T16.into()))).await;
    let rpc = handle.http_endpoint();

    cmd.cast_fuse()
        .args(["keychain", "authorize", accounts::ADDR1, "--private-key", accounts::PK1])
        .args(["--rpc-url", &rpc])
        .assert_failure()
        .stderr_eq(str![[r#"
Error: cannot authorize 0xf39Fd6e51aad88F6F4ce6aB8827279cffFb92266 as its own access key: Tempo T16 disables self-grants (TIP-1209); sign as the account directly or authorize a distinct key

"#]]);
}

// On-chain (T16): a self-grant made before T16 stays readable and revocable, but cannot sign.
#[casttest]
async fn keychain_reports_self_grant_unusable_on_t16(cmd: _) {
    // Anvil's pre-T16 genesis grants each dev account its own address as an access key.
    let (api, handle) =
        anvil::spawn(NodeConfig::test_tempo().with_hardfork(Some(TempoHardfork::T15.into()))).await;
    let rpc = handle.http_endpoint();
    let check = ["keychain", "check", accounts::ADDR1, accounts::ADDR1, "--rpc-url"];
    cmd.cast_fuse().args(check).args([&rpc, "--json"]).assert_json_stdout(str![[r#"
{
  "success": true,
  "data": {
    "provisioned": true,
    "is_revoked": false,
    "unusable_self_grant": false,
    "...": "{...}"
  },
  "...": "{...}"
}
"#]]);

    let state = api.serialized_state(false).await.unwrap();
    let (_, handle) = anvil::spawn(
        NodeConfig::test_tempo()
            .with_hardfork(Some(TempoHardfork::T16.into()))
            .with_init_state(Some(state)),
    )
    .await;
    let rpc = handle.http_endpoint();
    let tempo_home = tempfile::tempdir().unwrap();

    cmd.cast_fuse().args(check).arg(&rpc).assert_success().stdout_eq(str![[r#"
Wallet:         0xf39Fd6e51aad88F6F4ce6aB8827279cffFb92266
Key:            0xf39Fd6e51aad88F6F4ce6aB8827279cffFb92266
Status:         ✗ unusable: Tempo T16 disables self-grants (TIP-1209); it can still be revoked
Signature Type: secp256k1
Key ID:         0xf39Fd6e51aad88F6F4ce6aB8827279cffFb92266
Expiry:         never
Spending Limits: none

"#]]);
    cmd.cast_fuse().args(check).args([&rpc, "--json"]).assert_json_stdout(str![[r#"
{
  "success": true,
  "data": {
    "provisioned": true,
    "is_revoked": false,
    "unusable_self_grant": true,
    "...": "{...}"
  },
  "...": "{...}"
}
"#]]);
    let inspect = ["keychain", "inspect", accounts::ADDR1, "--root-account", accounts::ADDR1];
    cmd.cast_fuse().args(inspect).args(["--rpc-url", &rpc]).assert_success().stdout_eq(str![[r#"
Root account: 0xf39Fd6e51aad88F6F4ce6aB8827279cffFb92266
Key id:       0xf39Fd6e51aad88F6F4ce6aB8827279cffFb92266
Type:         Secp256k1
Role:         root
Status:       unusable: Tempo T16 disables self-grants (TIP-1209); it can still be revoked
Expiry:       never
Limits:       none
Allowed calls: any

"#]]);
    cmd.cast_fuse().args(inspect).args(["--rpc-url", &rpc, "--json"]).assert_json_stdout(str![[
        r#"
{
  "success": true,
  "data": {
    "provisioned": true,
    "is_revoked": false,
    "unusable_self_grant": true,
    "...": "{...}"
  },
  "...": "{...}"
}
"#
    ]]);
    cmd.cast_fuse().env("TEMPO_HOME", tempo_home.path());
    cmd.args(["keychain", "doctor", accounts::ADDR1, "--root-account", accounts::ADDR1])
        .args(["--rpc-url", &rpc])
        .assert_success()
        .stdout_eq(str![[r#"
✓ Accounts store         could not read [..]/foundry/store.json; using explicit root/key
✓ RPC reachable          chain id 31337
✓ Chain ID match         using explicit root 0xf39Fd6e51aad88F6F4ce6aB8827279cffFb92266 and key 0xf39Fd6e51aad88F6F4ce6aB8827279cffFb92266 on RPC chain 31337
! Local signing          not verified; using explicit root/key absent from the Accounts store
  hint: pass --tempo.access-key in the send command or run `cast tempo login`
✗ Key registration       the key is the root account itself; Tempo T16 disables self-grants (TIP-1209)
  hint: sign as the root account directly or authorize a distinct access key; revoke any remaining self-grant with `cast keychain revoke`

✗ access-key signing path has issues (see above)

"#]]);

    cmd.cast_fuse()
        .args(["keychain", "revoke", accounts::ADDR1, "--private-key", accounts::PK1])
        .args(["--rpc-url", &rpc])
        .assert_success();
    cmd.cast_fuse().args(check).args([&rpc, "--json"]).assert_json_stdout(str![[r#"
{
  "success": true,
  "data": {
    "is_revoked": true,
    "unusable_self_grant": false,
    "...": "{...}"
  },
  "...": "{...}"
}
"#]]);
}

// On-chain: authorize a regular access key, then use the real `cast send` binary to sign,
// broadcast, and mine an account transaction with it.
#[casttest]
async fn send_with_authorized_access_key_succeeds(cmd: _) {
    let (_, handle) = anvil::spawn(NodeConfig::test_tempo()).await;
    let rpc = handle.http_endpoint();
    let path_usd = path_usd();

    cmd.cast_fuse()
        .args([
            "keychain",
            "authorize",
            accounts::ADDR2,
            "--private-key",
            accounts::PK1,
            "--rpc-url",
            &rpc,
        ])
        .assert_success();

    let output = cmd
        .cast_fuse()
        .args([
            "send",
            &path_usd,
            "approve(address,uint256)",
            accounts::ADDR3,
            "0",
            "--tempo.access-key",
            accounts::PK2,
            "--tempo.root-account",
            accounts::ADDR1,
            "--tempo.fee-token",
            &path_usd,
            "--rpc-url",
            &rpc,
            "--json",
        ])
        .assert_success()
        .get_output()
        .stdout_lossy();

    let receipt: serde_json::Value =
        parse_json(output.trim()).expect("cast send emits a JSON receipt");
    assert!(receipt["transactionHash"].is_string(), "unexpected receipt: {output}");
    assert_eq!(receipt["status"], "0x1", "unexpected receipt: {output}");
}

// On-chain: key authorization and `keychain set-scope` keep the tuple ABI through T14.
#[casttest]
async fn keychain_set_scope_succeeds_through_t14(cmd: _) {
    for hardfork in [
        TempoHardfork::T10,
        TempoHardfork::T11,
        TempoHardfork::T12,
        TempoHardfork::T13,
        TempoHardfork::T14,
    ] {
        let (_, handle) =
            anvil::spawn(NodeConfig::test_tempo().with_hardfork(Some(hardfork.into()))).await;
        let rpc = handle.http_endpoint();

        cmd.cast_fuse()
            .args([
                "keychain",
                "authorize",
                accounts::ADDR2,
                "--private-key",
                accounts::PK1,
                "--rpc-url",
                &rpc,
            ])
            .assert_success();

        cmd.cast_fuse()
            .args([
                "keychain",
                "set-scope",
                accounts::ADDR2,
                "--scope",
                accounts::ADDR3,
                "--private-key",
                accounts::PK1,
                "--rpc-url",
                &rpc,
            ])
            .assert_success();

        let output = cmd
            .cast_fuse()
            .args([
                "keychain",
                "inspect",
                accounts::ADDR2,
                "--root-account",
                accounts::ADDR1,
                "--rpc-url",
                &rpc,
                "--json",
            ])
            .assert_success()
            .get_output()
            .stdout_lossy();
        let parsed: serde_json::Value = parse_json(output.trim()).unwrap();
        assert_eq!(
            parsed["data"]["allowed_calls"]["scopes"][0]["target"].as_str().map(str::to_lowercase),
            Some(accounts::ADDR3.to_lowercase()),
            "unexpected {hardfork:?} key info: {output}"
        );
    }
}

// Scope presence is preserved by both ordinary and witness-based authorization.
#[casttest]
async fn keychain_authorize_preserves_empty_scopes(cmd: _) {
    for (hardfork, witness) in [(TempoHardfork::T3, false), (TempoHardfork::T5, true)] {
        for (scope_args, mode) in [(&[][..], "any"), (&["--scopes", "[]"][..], "none")] {
            let (_, handle) =
                anvil::spawn(NodeConfig::test_tempo().with_hardfork(Some(hardfork.into()))).await;
            let rpc = handle.http_endpoint();
            let authorize = cmd.cast_fuse();
            authorize
                .args([
                    "keychain",
                    "authorize",
                    accounts::ADDR2,
                    "--private-key",
                    accounts::PK1,
                    "--rpc-url",
                    &rpc,
                ])
                .args(scope_args);
            if witness {
                authorize.args([
                    "--witness",
                    "0x0000000000000000000000000000000000000000000000000000000000000000",
                ]);
            }
            authorize.assert_success();

            cmd.cast_fuse()
                .args([
                    "keychain",
                    "inspect",
                    accounts::ADDR2,
                    "--root-account",
                    accounts::ADDR1,
                    "--rpc-url",
                    &rpc,
                    "--json",
                ])
                .assert_json_stdout(
                    json!({
                        "schema_version": 1,
                        "success": true,
                        "data": {
                            "root_account": accounts::ADDR1.to_lowercase(),
                            "key_id": accounts::ADDR2.to_lowercase(),
                            "provisioned": true,
                            "type": "secp256k1",
                            "role": "limited",
                            "is_admin": false,
                            "expiry": u64::MAX,
                            "expiry_human": "never",
                            "enforce_limits": false,
                            "is_revoked": false,
                            "unusable_self_grant": false,
                            "limits": [],
                            "allowed_calls": { "mode": mode, "scopes": [] }
                        },
                        "errors": [],
                        "warnings": []
                    })
                    .to_string(),
                );
        }
    }
}

#[casttest]
async fn keychain_authorize_rejects_scopes_before_t3(cmd: _) {
    let (_, handle) =
        anvil::spawn(NodeConfig::test_tempo().with_hardfork(Some(TempoHardfork::T2.into()))).await;
    let rpc = handle.http_endpoint();
    for scope_args in [["--scopes", "[]"], ["--scope", accounts::ADDR3]] {
        cmd.cast_fuse()
            .args(["keychain", "authorize", accounts::ADDR2, "--rpc-url", &rpc])
            .args(scope_args)
            .assert_failure()
            .stderr_eq(str![[r#"
Error: call scopes (--scope / --scopes) require a Tempo T3-capable chain

"#]])
            .stdout_eq(str![""]);
    }
}

#[casttest]
async fn send_with_local_sponsor_reports_sponsor_as_fee_payer(cmd: _) {
    let (_, handle) = anvil::spawn(NodeConfig::test_tempo()).await;
    let rpc = handle.http_endpoint();
    let path_usd = path_usd();

    let output = cmd
        .cast_fuse()
        .args([
            "send",
            &path_usd,
            "approve(address,uint256)",
            accounts::ADDR3,
            "0",
            "--private-key",
            accounts::PK1,
            "--tempo.fee-token",
            &path_usd,
            "--tempo.sponsor",
            accounts::ADDR2,
            "--tempo.sponsor-signer",
            &format!("private-key://{}", accounts::PK2),
            "--rpc-url",
            &rpc,
            "--json",
        ])
        .assert_success()
        .get_output()
        .stdout_lossy();

    let receipt: serde_json::Value =
        parse_json(output.trim()).expect("cast send emits a JSON receipt");
    let fee_payer: alloy_primitives::Address =
        receipt["feePayer"].as_str().expect("feePayer").parse().expect("valid feePayer");
    assert_eq!(
        fee_payer,
        accounts::ADDR2.parse::<alloy_primitives::Address>().unwrap(),
        "unexpected receipt: {output}"
    );
    let fee_token: alloy_primitives::Address =
        receipt["feeToken"].as_str().expect("feeToken").parse().expect("valid feeToken");
    assert_eq!(
        fee_token,
        path_usd.parse::<alloy_primitives::Address>().unwrap(),
        "unexpected receipt: {output}"
    );
}

#[casttest]
async fn send_uses_access_key_from_accounts_store(cmd: _) {
    let (_, handle) = anvil::spawn(NodeConfig::test_tempo()).await;
    let rpc = handle.http_endpoint();
    let path_usd = path_usd();

    cmd.cast_fuse()
        .args([
            "keychain",
            "authorize",
            accounts::ADDR2,
            "--private-key",
            accounts::PK1,
            "--rpc-url",
            &rpc,
        ])
        .assert_success();

    let tempo_home = tempfile::tempdir().unwrap();
    write_accounts_store(tempo_home.path(), 31337);
    cmd.cast_fuse();
    cmd.env("TEMPO_HOME", tempo_home.path());
    let output = cmd
        .args([
            "send",
            &path_usd,
            "approve(address,uint256)",
            accounts::ADDR3,
            "0",
            "--from",
            accounts::ADDR1,
            "--tempo.fee-token",
            &path_usd,
            "--rpc-url",
            &rpc,
            "--json",
        ])
        .assert_success()
        .get_output()
        .stdout_lossy();

    let receipt: serde_json::Value =
        parse_json(output.trim()).expect("cast send emits a JSON receipt");
    assert_eq!(receipt["status"], "0x1", "unexpected receipt: {output}");
}

// A key from the Tempo Accounts store that may only transfer PathUSD fails a call outside its
// scope, and fails its spending limit when the fee is paid in another token.
#[casttest]
async fn send_explains_access_key_scope_and_limit_errors(cmd: _) {
    let (_, handle) = anvil::spawn(NodeConfig::test_tempo()).await;
    let rpc = handle.http_endpoint();
    let path_usd = path_usd();
    // Reverts with its calldata, so a call encoded as an error reverts with that error.
    let reverter = Address::repeat_byte(0xc0).to_string();
    cmd.cast_fuse()
        .args(["rpc", "anvil_setCode", &reverter, "0x365f5f37365ffd", "--rpc-url", &rpc])
        .assert_success();

    cmd.cast_fuse()
        .args(["keychain", "authorize", accounts::ADDR2, "--enforce-limits"])
        .args(["--limit", &format!("{path_usd}:1000000")])
        .args(["--scope", &format!("{path_usd}:transfer"), "--scope", &reverter])
        .args(["--private-key", accounts::PK1, "--rpc-url", &rpc])
        .assert_success();

    let tempo_home = tempfile::tempdir().unwrap();
    write_accounts_store(tempo_home.path(), 31337);
    cmd.cast_fuse().env("TEMPO_HOME", tempo_home.path());
    cmd.args(["send", &path_usd, "approve(address,uint256)", accounts::ADDR3, "0"])
        .args(["--from", accounts::ADDR1, "--tempo.fee-token", &path_usd, "--rpc-url", &rpc])
        .assert_failure()
        .stderr_eq(str![[r#"
Error: the call likely falls outside the Tempo access key's scopes; send it with the owner key or a key whose scopes allow it

Context:
- Failed to estimate gas: server returned an error response: error code 3: execution reverted: custom error 0x576b38b4, data: "0x576b38b4"[..]

"#]]);

    cmd.cast_fuse().env("TEMPO_HOME", tempo_home.path());
    cmd.args(["send", &path_usd, "transfer(address,uint256)", accounts::ADDR3, "2000000"])
        .args(["--from", accounts::ADDR1, "--tempo.fee-token", &path_usd, "--rpc-url", &rpc])
        .assert_failure()
        .stderr_eq(str![[r#"
Error: a call in the transaction likely spends more of a token than the Tempo access key's remaining spending limit allows

Context:
- Failed to estimate gas: server returned an error response: error code 3: execution reverted: custom error 0x8a9e71ea, data: "0x8a9e71ea"[..]

"#]]);

    // The key has no AlphaUSD limit, and AlphaUSD is the default fee token.
    cmd.cast_fuse().env("TEMPO_HOME", tempo_home.path());
    cmd.args(["send", &path_usd, "transfer(address,uint256)", accounts::ADDR3, "1"])
        .args(["--from", accounts::ADDR1, "--tempo.expires", "60", "--rpc-url", &rpc])
        .assert_failure()
        .stderr_eq(str![[r#"
Transaction expires at unix timestamp [..]
Paying gas in AlphaUSD (0x20C0000000000000000000000000000000000001)
Error: the transaction exceeds the Tempo access key's spending limit. Fees the sender pays count against the limit for the fee token, so pass --tempo.fee-token with a token the key may spend

Context:
- server returned an error response: error code -32603: tempo transaction error: Account keychain error: SpendingLimitExceeded(SpendingLimitExceeded)

"#]]);

    // A contract's own errors of the same names are not the key's, even when decoded by name.
    let home = tempo_home.path().join("home");
    let cache_dir = home.join(".foundry/cache");
    fs::create_dir_all(&cache_dir).unwrap();
    let errors = json!({
        "0x4557d165": "SpendingLimitExceeded(uint256,uint256)",
        "0xd097b523": "CallNotAllowed(address)",
    });
    let cache = json!({ "functions": {}, "errors": errors, "events": {} });
    fs::write(cache_dir.join("signatures"), serde_json::to_vec(&cache).unwrap()).unwrap();
    cmd.cast_fuse().env("TEMPO_HOME", tempo_home.path());
    cmd.env("HOME", &home);
    cmd.args(["send", &reverter, "SpendingLimitExceeded(uint256,uint256)", "5", "10"])
        .args(["--from", accounts::ADDR1, "--tempo.fee-token", &path_usd, "--rpc-url", &rpc])
        .assert_failure()
        .stderr_eq(str![[r#"
Error: Failed to estimate gas: server returned an error response: error code 3: execution reverted: custom error 0x4557d165: [..], data: "0x4557d165[..]": SpendingLimitExceeded(5, 10)

"#]]);

    cmd.cast_fuse().env("TEMPO_HOME", tempo_home.path());
    cmd.env("HOME", &home);
    cmd.args(["send", &reverter, "CallNotAllowed(address)", accounts::ADDR3])
        .args(["--from", accounts::ADDR1, "--tempo.fee-token", &path_usd, "--rpc-url", &rpc])
        .assert_failure()
        .stderr_eq(str![[r#"
Error: Failed to estimate gas: server returned an error response: error code 3: execution reverted: custom error 0xd097b523: [..], data: "0xd097b523[..]": CallNotAllowed(0x3C44CdDdB6a900fa2b585dd299e03d12FA4293BC)

"#]]);
}

#[casttest]
async fn send_with_accounts_store_and_remote_sponsor_sync_succeeds(cmd: _) {
    let (_, handle) = anvil::spawn(NodeConfig::test_tempo()).await;
    let rpc = handle.http_endpoint();
    let path_usd = path_usd();

    cmd.cast_fuse()
        .args([
            "keychain",
            "authorize",
            accounts::ADDR2,
            "--private-key",
            accounts::PK1,
            "--rpc-url",
            &rpc,
        ])
        .assert_success();

    let fee_payer: PrivateKeySigner = accounts::PK3.parse().unwrap();
    let (sponsor_url, sponsor) = spawn_fee_payer_service(fee_payer.clone(), PATH_USD_ADDRESS);
    let tempo_home = tempfile::tempdir().unwrap();
    write_accounts_store(tempo_home.path(), 31337);
    cmd.cast_fuse();
    cmd.env("TEMPO_HOME", tempo_home.path());
    let output = cmd
        .args([
            "send",
            &path_usd,
            "approve(address,uint256)",
            accounts::ADDR3,
            "0",
            "--from",
            accounts::ADDR1,
            "--rpc-url",
            &rpc,
            "--sponsor-url",
            &sponsor_url,
            // The relay pays with PathUSD. Estimating for it spares a second signing request,
            // which this relay does not serve.
            "--tempo.fee-token",
            &path_usd,
            "--sync",
            "--json",
        ])
        .assert_success()
        .get_output()
        .stdout_lossy();
    sponsor.join().expect("fee payer service completed");

    let receipt: serde_json::Value =
        parse_json(output.trim()).expect("cast send emits a JSON receipt");
    assert_eq!(receipt["status"], "0x1", "unexpected receipt: {output}");
    assert_eq!(
        receipt["feePayer"].as_str().map(str::to_lowercase),
        Some(fee_payer.address().to_string().to_lowercase()),
        "unexpected receipt: {output}"
    );
    assert_eq!(
        receipt["feeToken"].as_str().map(str::to_lowercase),
        Some(path_usd.to_lowercase()),
        "unexpected receipt: {output}"
    );
}

#[casttest]
async fn tempo_unlocked_send_does_not_require_accounts_store_entry(cmd: _) {
    let (_, handle) = anvil::spawn(NodeConfig::test_tempo()).await;
    let rpc = handle.http_endpoint();
    let path_usd = path_usd();
    let tempo_home = tempfile::tempdir().unwrap();
    write_accounts_store(tempo_home.path(), 31337);

    cmd.cast_fuse();
    cmd.env("TEMPO_HOME", tempo_home.path());
    let output = cmd
        .args([
            "send",
            &path_usd,
            "approve(address,uint256)",
            accounts::ADDR3,
            "0",
            "--from",
            accounts::ADDR2,
            "--unlocked",
            "--tempo.fee-token",
            &path_usd,
            "--rpc-url",
            &rpc,
            "--json",
        ])
        .assert_success()
        .get_output()
        .stdout_lossy();

    let receipt: serde_json::Value =
        parse_json(output.trim()).expect("cast send emits a JSON receipt");
    assert_eq!(receipt["status"], "0x1", "unexpected receipt: {output}");
}

#[casttest]
async fn tempo_accounts_store_does_not_change_ethereum_send_or_mktx(cmd: _) {
    let (_, handle) = anvil::spawn(NodeConfig::test()).await;
    let rpc = handle.http_endpoint();
    let tempo_home = tempfile::tempdir().unwrap();
    write_accounts_store(tempo_home.path(), 31337);

    cmd.cast_fuse();
    cmd.env("TEMPO_HOME", tempo_home.path());
    let output = cmd
        .args([
            "send",
            accounts::ADDR3,
            "--value",
            "1",
            "--from",
            accounts::ADDR1,
            "--unlocked",
            "--rpc-url",
            &rpc,
            "--json",
        ])
        .assert_success()
        .get_output()
        .stdout_lossy();
    let receipt: serde_json::Value =
        parse_json(output.trim()).expect("cast send emits a JSON receipt");
    assert_eq!(receipt["status"], "0x1", "unexpected receipt: {output}");

    cmd.cast_fuse();
    cmd.env("TEMPO_HOME", tempo_home.path());
    let output = cmd
        .args([
            "mktx",
            accounts::ADDR3,
            "--value",
            "1",
            "--from",
            accounts::ADDR1,
            "--ethsign",
            "--rpc-url",
            &rpc,
        ])
        .assert_success()
        .get_output()
        .stdout_lossy();
    let raw = alloy_primitives::hex::decode(output.trim()).expect("decode raw transaction");
    TxEnvelope::decode_2718(&mut raw.as_slice()).expect("decode Ethereum transaction");
}

#[casttest]
async fn corrupt_tempo_store_does_not_break_ethereum_unlocked_send(cmd: _) {
    let (_, handle) = anvil::spawn(NodeConfig::test()).await;
    let rpc = handle.http_endpoint();
    let tempo_home = tempfile::tempdir().unwrap();
    let wallet_dir = tempo_home.path().join("wallet");
    fs::create_dir_all(&wallet_dir).unwrap();
    fs::write(wallet_dir.join("store.json"), b"not json").unwrap();

    cmd.cast_fuse();
    cmd.env("TEMPO_HOME", tempo_home.path());
    cmd.args([
        "send",
        accounts::ADDR3,
        "--value",
        "1",
        "--from",
        accounts::ADDR1,
        "--unlocked",
        "--rpc-url",
        &rpc,
    ])
    .assert_success();

    cmd.cast_fuse();
    cmd.env("TEMPO_HOME", tempo_home.path());
    cmd.args(["call", accounts::ADDR3, "--from", accounts::ADDR1, "--rpc-url", &rpc])
        .assert_success()
        .stdout_eq("0x\n");
}

// On-chain (T6): a keychain signature from an authorized admin key passes `verify-admin`.
#[casttest]
async fn keychain_verify_admin_accepts_admin_signature(cmd: _) {
    let (_, handle) =
        anvil::spawn(NodeConfig::test_tempo().with_hardfork(Some(TempoHardfork::T6.into()))).await;
    let rpc = handle.http_endpoint();

    // Authorize ADDR2 as an admin key for ADDR1 (PK1).
    cmd.cast_fuse()
        .args([
            "keychain",
            "authorize",
            accounts::ADDR2,
            "--admin",
            "--private-key",
            accounts::PK1,
            "--rpc-url",
            &rpc,
        ])
        .assert_success();

    // Build a keychain signature over an arbitrary hash, signed by the admin key (PK2) for ADDR1.
    let account: Address = accounts::ADDR1.parse().unwrap();
    let hash = B256::repeat_byte(0x42);
    let key: PrivateKeySigner = accounts::PK2.parse().unwrap();
    let signing_hash = KeychainSignature::signing_hash(hash, account);
    let inner = key.sign_hash_sync(&signing_hash).unwrap();
    let signature = TempoSignature::Keychain(KeychainSignature::new(
        account,
        PrimitiveSignature::Secp256k1(inner),
    ))
    .to_bytes();
    let signature_hex = hex::encode_prefixed(signature);

    let output = cmd
        .cast_fuse()
        .args([
            "keychain",
            "verify-admin",
            accounts::ADDR1,
            &hash.to_string(),
            &signature_hex,
            "--rpc-url",
            &rpc,
            "--json",
        ])
        .assert_success()
        .get_output()
        .stdout_lossy();

    let parsed: serde_json::Value = parse_json(output.trim())
        .expect("cast keychain verify-admin --json should emit valid JSON");
    assert_eq!(parsed["valid"], serde_json::Value::Bool(true), "got: {output}");
}

// On-chain (T6): `keychain authorize --admin` rejects spending limits before submitting.
#[casttest]
async fn keychain_authorize_admin_rejects_limits(cmd: _) {
    let (_, handle) =
        anvil::spawn(NodeConfig::test_tempo().with_hardfork(Some(TempoHardfork::T6.into()))).await;
    let rpc = handle.http_endpoint();

    let stderr = cmd
        .args([
            "keychain",
            "authorize",
            accounts::ADDR2,
            "--admin",
            "--enforce-limits",
            "--private-key",
            accounts::PK1,
            "--rpc-url",
            &rpc,
        ])
        .assert_failure()
        .get_output()
        .stderr_lossy();

    assert!(stderr.contains("spending limits"), "unexpected stderr:\n{stderr}");
}

// An access-key signer is rejected for admin-gated keychain mutators even when it is an active
// admin key, because submitting the mutator as access-key-signed calldata reverts on-chain with
// `UnauthorizedCaller()` on the pinned Tempo build.
#[casttest]
async fn keychain_access_key_cannot_submit_admin_mutator(cmd: _) {
    let (_, handle) =
        anvil::spawn(NodeConfig::test_tempo().with_hardfork(Some(TempoHardfork::T6.into()))).await;
    let rpc = handle.http_endpoint();

    // Root ADDR1 (PK1) authorizes ADDR2 (PK2) as an admin key.
    cmd.cast_fuse()
        .args([
            "keychain",
            "authorize",
            accounts::ADDR2,
            "--admin",
            "--private-key",
            accounts::PK1,
            "--rpc-url",
            &rpc,
        ])
        .assert_success();

    // ADDR2 is an active admin key, but the access-key mutator is still rejected locally.
    let stderr = cmd
        .cast_fuse()
        .args([
            "keychain",
            "authorize",
            accounts::ADDR3,
            "--tempo.access-key",
            accounts::PK2,
            "--tempo.root-account",
            accounts::ADDR1,
            "--rpc-url",
            &rpc,
        ])
        .assert_failure()
        .get_output()
        .stderr_lossy();

    assert!(
        stderr.contains("currently reverts on-chain with UnauthorizedCaller()"),
        "unexpected stderr:\n{stderr}"
    );
}

// Offline (T6): an admin access key signing a child authorization binds the authorization to the
// root account it manages, not to the signing admin key. This covers the delegated admin-signing
// path in `run_key_auth_sign`.
#[casttest]
fn key_authorization_sign_admin_access_key_binds_root_account(cmd: _) {
    let output = cmd
        .args([
            "key-authorization",
            "sign",
            accounts::ADDR3, // the child key being authorized
            "--chain-id",
            "31337",
            "--admin",
            "--tempo.access-key",
            accounts::PK2, // admin key ADDR2 signs
            "--tempo.root-account",
            accounts::ADDR1, // on behalf of root ADDR1
            "--json",
        ])
        .assert_success()
        .get_output()
        .stdout_lossy();

    let parsed: serde_json::Value = parse_json(output.trim())
        .expect("cast key-authorization sign --json should emit valid JSON");
    assert_eq!(parsed["is_admin"], serde_json::Value::Bool(true), "got: {output}");
    // The signer is the admin key (ADDR2)...
    assert_eq!(
        parsed["signer"].as_str().map(str::to_lowercase),
        Some(accounts::ADDR2.to_lowercase()),
        "got: {output}"
    );
    // ...but the bound account is the root account being modified (ADDR1), not the signer.
    assert_eq!(
        parsed["account"].as_str().map(str::to_lowercase),
        Some(accounts::ADDR1.to_lowercase()),
        "got: {output}"
    );
}

#[casttest]
fn tempo_import_access_key_writes_accounts_store(prj: _, cmd: _) {
    let tempo_home = prj.root().join("tempo-home");
    let authorization = cmd
        .args([
            "key-authorization",
            "sign",
            accounts::ADDR2,
            "--chain-id",
            "42431",
            "--private-key",
            accounts::PK1,
            "--bind-account",
            accounts::ADDR1,
        ])
        .assert_success()
        .get_output()
        .stdout_lossy()
        .trim()
        .to_owned();

    cmd.cast_fuse();
    cmd.env("TEMPO_HOME", &tempo_home);
    cmd.args([
        "tempo",
        "import-access-key",
        "--account",
        accounts::ADDR1,
        "--access-key",
        accounts::PK2,
        "--authorization",
        &authorization,
    ])
    .assert_success();

    let store = TempoAccountsStore::open(tempo_home.join("foundry/store.json"))
        .expect("open Accounts store");
    assert_eq!(store.active_account().unwrap().to_string(), accounts::ADDR1);
    let keys = store.access_keys().expect("read imported access key");
    assert_eq!(keys.len(), 1);
    assert_eq!(keys[0].address().to_string(), accounts::ADDR2);
    assert_eq!(keys[0].chain_id(), 42431);
    assert!(keys[0].key_authorization().is_some());
    assert!(keys[0].is_locally_signable());
}

/// A malformed access key is rejected without echoing the secret value.
#[casttest]
fn tempo_import_access_key_rejects_malformed_key_without_echoing_it(prj: _, cmd: _) {
    // PK2 with its last nibble replaced by a non-hex character.
    let malformed = "0x59c6995e998f97a5a0044966f0945389dc9e86dae88c7a8412f4603b6b78690z";
    cmd.env("TEMPO_HOME", prj.root().join("tempo-home"));
    cmd.args(["tempo", "import-access-key", "--account", accounts::ADDR1])
        .args(["--access-key", malformed, "--authorization", "0x"])
        .assert_failure()
        .stderr_eq(str![[r#"
Error: Failed to decode private key

"#]]);

    // An unprefixed input that names an existing env var is not echoed either.
    let named = "59c6995e998f97a5a0044966f0945389dc9e86dae88c7a8412f4603b6b78690z";
    cmd.cast_fuse().env(named, "1");
    cmd.args(["tempo", "import-access-key", "--account", accounts::ADDR1])
        .args(["--access-key", named, "--authorization", "0x"])
        .assert_failure()
        .stderr_eq(str![[r#"
Error: Failed to decode private key

"#]]);
}

#[casttest]
async fn keychain_doctor_json_keeps_report_schema_version(cmd: _) {
    let output = cmd
        .args([
            "keychain",
            "doctor",
            accounts::ADDR2,
            "--root-account",
            accounts::ADDR1,
            "--rpc-url",
            "http://127.0.0.1:1",
            "--json",
        ])
        .assert_success()
        .get_output()
        .stdout_lossy();

    let parsed: serde_json::Value = serde_json::from_str(output.trim())
        .expect("cast keychain doctor --json should emit valid JSON");
    assert_eq!(parsed["schema_version"], 1);
}

#[casttest]
fn keychain_show_json_no_match_returns_empty_array(prj: _, cmd: _) {
    let tempo_home = prj.root().join("tempo-home");
    fs::create_dir_all(tempo_home.join("foundry")).expect("create Foundry Tempo store dir");
    let store = serde_json::json!({
        "tempo-cli.store": {
            "state": {
                "activeAccount": 0,
                "chainId": 4217,
                "accounts": [{"address": accounts::ADDR2}],
                "accessKeys": [],
            },
        },
    });
    fs::write(
        tempo_home.join("foundry/store.json"),
        serde_json::to_vec(&store).expect("serialize store"),
    )
    .expect("write store.json");

    cmd.env("TEMPO_HOME", &tempo_home);

    let output = cmd
        .args(["keychain", "show", accounts::ADDR1, "--json"])
        .assert_success()
        .get_output()
        .stdout_lossy();

    let parsed: serde_json::Value = serde_json::from_str(output.trim())
        .expect("cast keychain show --json should emit valid JSON");
    assert_eq!(parsed["schema_version"], 1);
    assert_eq!(
        parsed["data"].as_array().expect("keychain show --json data should be an array").len(),
        0
    );
}

// Keys in the Tempo Wallet 0.x store carry over to Foundry's store, which leaves the old file.
#[casttest]
fn keychain_imports_legacy_tempo_wallet_store(prj: _, cmd: _) {
    let tempo_home = prj.root().join("tempo-home");
    write_accounts_store(&tempo_home, 4217);
    fs::rename(tempo_home.join("foundry"), tempo_home.join("wallet")).unwrap();
    let legacy = fs::read(tempo_home.join("wallet/store.json")).unwrap();

    cmd.env("TEMPO_HOME", &tempo_home);
    let output = cmd
        .args(["keychain", "show", accounts::ADDR1, "--json"])
        .assert_success()
        .get_output()
        .stdout_lossy();

    let parsed: serde_json::Value = serde_json::from_str(output.trim()).unwrap();
    let keys = parsed["data"].as_array().expect("keychain show --json data should be an array");
    assert_eq!(keys.len(), 1);
    assert_eq!(
        keys[0]["key_address"].as_str().unwrap().to_lowercase(),
        accounts::ADDR2.to_lowercase()
    );
    assert_eq!(fs::read(tempo_home.join("foundry/store.json")).unwrap(), legacy);
    assert_eq!(fs::read(tempo_home.join("wallet/store.json")).unwrap(), legacy);
}

#[casttest]
fn keychain_eip7702_auth_disclosure(cmd: _) {
    let authorization = signed_eip7702_authorization();
    let args = [
        "keychain",
        "revoke",
        accounts::ADDR2,
        "--auth",
        &authorization,
        "--private-key",
        accounts::PK1,
        "--chain",
        "31337",
        "--rpc-url",
        "http://127.0.0.1:1",
    ];

    cmd.args(args)
        .stdin("n\n")
        .assert_success()
        .stdout_eq(str![""])
        .stderr_eq(format!("{EIP7702_PROMPT}Aborted.\n"));

    let stderr =
        cmd.cast_fuse().args(args).arg("--force").assert_failure().get_output().stderr_lossy();
    assert!(!stderr.contains("Continue anyway?"), "unexpected stderr:\n{stderr}");
    assert!(stderr.contains("error sending request"), "unexpected stderr:\n{stderr}");
}

#[casttest]
async fn keychain_eip7702_address_auth_uses_wallet_signer(cmd: _) {
    let (_, handle) = anvil::spawn(NodeConfig::test_tempo()).await;
    let rpc = handle.http_endpoint();

    cmd.cast_fuse()
        .args([
            "keychain",
            "authorize",
            accounts::ADDR2,
            "--auth",
            accounts::ADDR3,
            "--private-key",
            accounts::PK1,
            "--rpc-url",
            &rpc,
            "--force",
        ])
        .assert_success();

    let output = cmd
        .cast_fuse()
        .args(["keychain", "check", accounts::ADDR1, accounts::ADDR2, "--rpc-url", &rpc, "--json"])
        .assert_success()
        .get_output()
        .stdout_lossy();
    let checked: serde_json::Value =
        serde_json::from_str(output.trim()).expect("keychain check emits JSON");
    assert_eq!(checked["data"]["provisioned"], true);
}

#[casttest]
async fn wallet_session_revoke_revokes_provisioned_key_on_chain(cmd: _) {
    let (_, handle) = anvil::spawn(NodeConfig::test_tempo()).await;
    let rpc = handle.http_endpoint();
    let tempo_home = tempfile::tempdir().unwrap();
    let (session_id, key_address) = create_session(&mut cmd, tempo_home.path(), "31337");

    cmd.cast_fuse()
        .args([
            "keychain",
            "authorize",
            &key_address,
            "--private-key",
            accounts::PK1,
            "--rpc-url",
            &rpc,
        ])
        .assert_success();

    cmd.cast_fuse();
    cmd.env("TEMPO_HOME", tempo_home.path());
    let authorization = signed_eip7702_authorization();
    cmd.args([
        "wallet",
        "session",
        "revoke",
        &session_id,
        "--auth",
        &authorization,
        "--private-key",
        accounts::PK1,
        "--rpc-url",
        &rpc,
    ])
    .stdin("n\n")
    .assert_success()
    .stdout_eq(str![""])
    .stderr_eq(format!("{EIP7702_PROMPT}Aborted.\n"));
    assert_accounts_store_key_signable(tempo_home.path(), "aborted revoke");

    cmd.cast_fuse();
    cmd.env("TEMPO_HOME", tempo_home.path());
    cmd.args([
        "wallet",
        "session",
        "revoke",
        &session_id,
        "--private-key",
        accounts::PK1,
        "--rpc-url",
        &rpc,
    ])
    .assert_success();

    let check_output = cmd
        .cast_fuse()
        .args(["keychain", "check", accounts::ADDR1, &key_address, "--rpc-url", &rpc, "--json"])
        .assert_success()
        .get_output()
        .stdout_lossy();
    let checked: serde_json::Value =
        serde_json::from_str(check_output.trim()).expect("keychain check emits JSON");
    let checked = &checked["data"];
    assert_eq!(checked["provisioned"], false);
    assert_eq!(checked["is_revoked"], true);

    assert_accounts_store_key_retired(tempo_home.path(), "revoked");
}

#[casttest]
async fn wallet_session_revoke_sponsor_hash_does_not_mark_revoked(cmd: _) {
    let (_, handle) = anvil::spawn(NodeConfig::test_tempo()).await;
    let rpc = handle.http_endpoint();
    let tempo_home = tempfile::tempdir().unwrap();
    let (session_id, key_address) = create_session(&mut cmd, tempo_home.path(), "31337");

    cmd.cast_fuse()
        .args([
            "keychain",
            "authorize",
            &key_address,
            "--private-key",
            accounts::PK1,
            "--rpc-url",
            &rpc,
        ])
        .assert_success();

    cmd.cast_fuse();
    cmd.env("TEMPO_HOME", tempo_home.path());
    let output = cmd
        .args([
            "wallet",
            "session",
            "revoke",
            &session_id,
            "--private-key",
            accounts::PK1,
            "--rpc-url",
            &rpc,
            "--tempo.print-sponsor-hash",
        ])
        .assert_failure()
        .get_output()
        .stderr_lossy();
    assert!(
        output.contains("--tempo.print-sponsor-hash only prints a sponsor hash"),
        "unexpected stderr:\n{output}"
    );

    let check_output = cmd
        .cast_fuse()
        .args(["keychain", "check", accounts::ADDR1, &key_address, "--rpc-url", &rpc, "--json"])
        .assert_success()
        .get_output()
        .stdout_lossy();
    let checked: serde_json::Value =
        serde_json::from_str(check_output.trim()).expect("keychain check emits JSON");
    let checked = &checked["data"];
    assert_eq!(checked["provisioned"], true);
    assert_eq!(checked["is_revoked"], false);

    assert_accounts_store_key_signable(tempo_home.path(), "active");
}

#[casttest]
async fn wallet_session_revoke_marks_unprovisioned_key_revoked_locally(cmd: _) {
    let (_, handle) = anvil::spawn(NodeConfig::test_tempo()).await;
    let rpc = handle.http_endpoint();
    let tempo_home = tempfile::tempdir().unwrap();
    let (session_id, key_address) = create_session(&mut cmd, tempo_home.path(), "31337");

    cmd.cast_fuse();
    cmd.env("TEMPO_HOME", tempo_home.path());
    let output = cmd
        .args([
            "--json",
            "wallet",
            "session",
            "revoke",
            &session_id,
            "--private-key",
            accounts::PK1,
            "--rpc-url",
            &rpc,
        ])
        .assert_success()
        .get_output()
        .stdout_lossy();
    let revoked: serde_json::Value =
        serde_json::from_str(output.trim()).expect("session revoke emits JSON");
    assert_eq!(revoked["status"], "revoked");
    assert_eq!(revoked["reason"], "not_provisioned");

    let check_output = cmd
        .cast_fuse()
        .args(["keychain", "check", accounts::ADDR1, &key_address, "--rpc-url", &rpc, "--json"])
        .assert_success()
        .get_output()
        .stdout_lossy();
    let checked: serde_json::Value =
        serde_json::from_str(check_output.trim()).expect("keychain check emits JSON");
    let checked = &checked["data"];
    assert_eq!(checked["provisioned"], false);
    assert_eq!(checked["is_revoked"], false);

    assert_accounts_store_key_retired(tempo_home.path(), "revoked");
}

#[casttest]
async fn wallet_session_revoke_local_cleans_key_without_rpc(cmd: _) {
    let tempo_home = tempfile::tempdir().unwrap();
    let (session_id, _) = create_session(&mut cmd, tempo_home.path(), "31337");

    cmd.cast_fuse();
    cmd.env("TEMPO_HOME", tempo_home.path());
    let output = cmd
        .args(["--json", "wallet", "session", "revoke", &session_id, "--local"])
        .assert_success()
        .get_output()
        .stdout_lossy();
    let revoked: serde_json::Value =
        serde_json::from_str(output.trim()).expect("session revoke --local emits JSON");
    assert_eq!(revoked["status"], "revoked");
    assert_eq!(revoked["reason"], "local");

    assert_accounts_store_key_retired(tempo_home.path(), "revoked");
}

#[casttest]
async fn wallet_session_store_preserves_existing_access_keys(prj: _, cmd: _) {
    let tempo_home = prj.root().join("tempo-home");
    write_accounts_store(&tempo_home, 31337);
    let before = fs::read_to_string(tempo_home.join("foundry/store.json")).unwrap();
    let before: serde_json::Value = serde_json::from_str(&before).unwrap();
    let existing = before["tempo-cli.store"]["state"]["accessKeys"][0].clone();

    let (session_id, key_address) = create_session(&mut cmd, &tempo_home, "31337");
    cmd.cast_fuse();
    cmd.env("TEMPO_HOME", &tempo_home);
    cmd.args(["--json", "wallet", "session", "revoke", &session_id, "--local"]).assert_success();

    let after = fs::read_to_string(tempo_home.join("foundry/store.json")).unwrap();
    let after: serde_json::Value = serde_json::from_str(&after).unwrap();
    let keys = after["tempo-cli.store"]["state"]["accessKeys"].as_array().unwrap();
    assert_eq!(keys.len(), 2);
    assert_eq!(
        keys.iter()
            .find(|key| {
                key["address"]
                    .as_str()
                    .is_some_and(|address| address.eq_ignore_ascii_case(accounts::ADDR2))
            })
            .unwrap(),
        &existing
    );
    let retired = keys
        .iter()
        .find(|key| {
            key["address"]
                .as_str()
                .is_some_and(|address| address.eq_ignore_ascii_case(&key_address))
        })
        .unwrap();
    assert!(retired.get("privateKey").is_none());
    assert!(retired.get("keyAuthorization").is_some());
    assert!(!tempo_home.join("foundry/sessions.toml").exists());
}

#[casttest]
async fn wallet_session_revoke_wrong_chain_preserves_local_key(cmd: _) {
    let (_, handle) = anvil::spawn(NodeConfig::test_tempo()).await;
    let rpc = handle.http_endpoint();
    let tempo_home = tempfile::tempdir().unwrap();
    let (session_id, _) = create_session(&mut cmd, tempo_home.path(), "31338");

    cmd.cast_fuse();
    cmd.env("TEMPO_HOME", tempo_home.path());
    cmd.args([
        "wallet",
        "session",
        "revoke",
        &session_id,
        "--private-key",
        accounts::PK1,
        "--rpc-url",
        &rpc,
    ])
    .assert_failure();

    assert_accounts_store_key_signable(tempo_home.path(), "active");
}

#[casttest]
async fn wallet_session_run_for_without_key_use_fails_closed_and_cleans_key_material(cmd: _) {
    let (_, handle) = anvil::spawn(NodeConfig::test_tempo()).await;
    let rpc = handle.http_endpoint();
    let tempo_home = tempfile::tempdir().unwrap();
    let path_usd = path_usd();
    let child_dir = tempfile::tempdir().unwrap();
    let child_script = child_dir.path().join("session-child.sh");
    let child_session_out = child_dir.path().join("child-session-id.txt");
    fs::write(
        &child_script,
        r#"#!/bin/sh
set -eu
test -n "${TEMPO_SESSION_ID:-}"
store_file="${TEMPO_HOME}/foundry/store.json"
test ! -e "${TEMPO_HOME}/foundry/sessions.toml"
grep -q '"privateKey":' "${store_file}"
grep -q '"keyAuthorization":' "${store_file}"
printf '%s\n' "${TEMPO_SESSION_ID}" > "$1"
"#,
    )
    .expect("write child script");

    // Git Bash (the `sh` on Windows) treats backslashes as escapes, so embed the script
    // paths with forward slashes; `to_slash_lossy` is a no-op on Unix.
    let for_command =
        format!("sh {} {}", child_script.to_slash_lossy(), child_session_out.to_slash_lossy());

    cmd.cast_fuse();
    cmd.env("TEMPO_HOME", tempo_home.path());
    let stderr = cmd
        .args([
            "wallet",
            "session",
            "--root",
            accounts::ADDR1,
            "--expires",
            "10m",
            "--scope",
            &path_usd,
            "--spend-limit",
            "PathUSD=0",
            "--for",
            &for_command,
            "--private-key",
            accounts::PK1,
            "--rpc-url",
            &rpc,
        ])
        .assert_failure()
        .get_output()
        .stderr_lossy();
    assert_session_cleanup_failure(&stderr);

    let child_session_id =
        fs::read_to_string(&child_session_out).expect("child wrote TEMPO_SESSION_ID");
    assert!(
        child_session_id.trim().starts_with("0x"),
        "unexpected child session id: {child_session_id}"
    );
    assert_accounts_store_key_retired(tempo_home.path(), "revoking");
}

#[casttest]
async fn wallet_session_run_for_cast_send_submits_with_session_key(prj: _, cmd: _) {
    let (_, handle) = anvil::spawn(NodeConfig::test_tempo()).await;
    let rpc = handle.http_endpoint();
    let tempo_home = tempfile::tempdir().unwrap();
    let child_dir = tempfile::tempdir().unwrap();
    let child_script = child_dir.path().join("session-cast-send.sh");
    let path_usd = path_usd();
    fs::write(&child_script, cast_send_session_script(&path_usd)).expect("write child script");

    let for_command = format!("sh {}", child_script.to_slash_lossy());

    cmd.cast_fuse();
    cmd.env("TEMPO_HOME", tempo_home.path());
    cmd.env("CAST_BIN", prj.foundry_bin_path("cast"));
    cmd.env("RPC_URL", &rpc);
    let assertion = cmd
        .args([
            "wallet",
            "session",
            "--root",
            accounts::ADDR1,
            "--expires",
            "10m",
            "--scope",
            &path_usd,
            "--spend-limit",
            "PathUSD=1000000",
            "--for",
            &for_command,
            "--private-key",
            accounts::PK1,
            "--rpc-url",
            &rpc,
        ])
        .assert_success();
    let stdout = assertion.get_output().stdout_lossy();

    assert_contains_tx_hash(&stdout, "child cast send");
    assert_accounts_store_key_retired(tempo_home.path(), "revoked");
}

#[casttest]
async fn wallet_session_run_for_batch_send_submits_with_session_key(prj: _, cmd: _) {
    let (_, handle) = anvil::spawn(NodeConfig::test_tempo()).await;
    let rpc = handle.http_endpoint();
    let tempo_home = tempfile::tempdir().unwrap();
    let child_dir = tempfile::tempdir().unwrap();
    let child_script = child_dir.path().join("session-batch-send.sh");
    let path_usd = path_usd();
    let call = batch_send_transfer_call(&path_usd);
    fs::write(
        &child_script,
        format!(
            r#"#!/bin/sh
set -eu
test -n "${{TEMPO_SESSION_ID:-}}"
tx_hash=$("${{CAST_BIN}}" batch-send --call "{call}" --rpc-url "${{RPC_URL}}" --tempo.fee-token "{path_usd}" --async)
"${{CAST_BIN}}" receipt "$tx_hash" --rpc-url "${{RPC_URL}}" >/dev/null
printf '%s\n' "$tx_hash"
"#,
        ),
    )
    .expect("write child script");

    let for_command = format!("sh {}", child_script.to_slash_lossy());

    cmd.cast_fuse();
    cmd.env("TEMPO_HOME", tempo_home.path());
    cmd.env("CAST_BIN", prj.foundry_bin_path("cast"));
    cmd.env("RPC_URL", &rpc);
    let assertion = cmd
        .args([
            "wallet",
            "session",
            "--root",
            accounts::ADDR1,
            "--expires",
            "10m",
            "--scope",
            &path_usd,
            "--spend-limit",
            "PathUSD=1000000",
            "--for",
            &for_command,
            "--private-key",
            accounts::PK1,
            "--rpc-url",
            &rpc,
        ])
        .assert_success();
    let stdout = assertion.get_output().stdout_lossy();

    assert_contains_tx_hash(&stdout, "child cast batch-send");
    assert_accounts_store_key_retired(tempo_home.path(), "revoked");
}

#[casttest]
async fn wallet_session_run_for_forge_script_submits_with_session_key(prj: _, cmd: _) {
    let (_, handle) = anvil::spawn(NodeConfig::test_tempo()).await;
    let rpc = handle.http_endpoint();
    let tempo_home = tempfile::tempdir().unwrap();
    let path_usd = path_usd();

    foundry_test_utils::util::initialize(prj.root());
    let script = prj.add_script(
        "SessionForgeScript.s.sol",
        &format!(
            r#"
import "forge-std/Script.sol";

interface PathUsdLike {{
    function transfer(address to, uint256 amount) external returns (bool);
}}

contract SessionForgeScript is Script {{
    function run() external {{
        vm.startBroadcast();
        PathUsdLike({path_usd}).transfer({recipient}, 0);
        vm.stopBroadcast();
    }}
}}
"#,
            recipient = accounts::ADDR3,
        ),
    );

    let for_command = format!(
        "{} script {} --tc SessionForgeScript --broadcast --timeout 1 --rpc-url {} --root {}",
        prj.ensure_foundry_bin("forge").to_slash_lossy(),
        script.to_slash_lossy(),
        rpc,
        prj.root().to_slash_lossy(),
    );

    cmd.cast_fuse();
    cmd.env("TEMPO_HOME", tempo_home.path());
    let assertion = cmd
        .args([
            "wallet",
            "session",
            "--root",
            accounts::ADDR1,
            "--expires",
            "10m",
            "--target",
            &path_usd,
            "--selector",
            "transfer(address,uint256)",
            "--spend-limit",
            "PathUSD=1000000",
            "--spend-limit",
            "AlphaUSD=1000000",
            "--for",
            &for_command,
            "--private-key",
            accounts::PK1,
            "--rpc-url",
            &rpc,
        ])
        .assert_success();
    let stdout = assertion.get_output().stdout_lossy();
    let stderr = assertion.get_output().stderr_lossy();

    assert!(
        stdout.contains("ONCHAIN EXECUTION COMPLETE & SUCCESSFUL."),
        "expected forge script broadcast completion\nstdout:\n{stdout}\nstderr:\n{stderr}"
    );

    let run_latest = foundry_common::fs::json_files(&prj.root().join("broadcast"))
        .find(|path| path.ends_with("run-latest.json"))
        .unwrap_or_else(|| {
            panic!("expected forge broadcast artifact\nstdout:\n{stdout}\nstderr:\n{stderr}")
        });
    let broadcast = fs::read_to_string(&run_latest).expect("read forge broadcast artifact");
    let broadcast: serde_json::Value =
        serde_json::from_str(&broadcast).expect("forge broadcast artifact is valid JSON");
    let tx = &broadcast["transactions"][0];

    assert_eq!(tx["transactionType"], "CALL", "unexpected forge broadcast tx: {tx}");
    assert_eq!(tx["function"], "transfer(address,uint256)", "unexpected forge broadcast tx: {tx}");
    assert_eq!(
        tx["functionAbi"], "function transfer(address to, uint256 amount) returns (bool)",
        "unexpected forge broadcast tx: {tx}"
    );
    assert_eq!(
        tx["contractAddress"].as_str().map(str::to_ascii_lowercase),
        Some(path_usd.to_ascii_lowercase()),
        "unexpected forge broadcast tx: {tx}"
    );
    assert!(
        tx["hash"].as_str().is_some_and(|hash| hash.starts_with("0x")),
        "forge broadcast tx should have a submitted hash: {tx}"
    );
    assert_accounts_store_key_retired(tempo_home.path(), "revoked");
}

#[casttest]
async fn batch_commands_validate_tempo_sender(cmd: _) {
    let (_, handle) = anvil::spawn(NodeConfig::test_tempo()).await;
    let rpc = handle.http_endpoint();
    let call = batch_send_transfer_call(&path_usd());
    cmd.args([
        "keychain",
        "authorize",
        accounts::ADDR2,
        "--private-key",
        accounts::PK1,
        "--rpc-url",
        &rpc,
    ])
    .assert_success();

    let tempo_home = tempfile::tempdir().unwrap();
    write_accounts_store(tempo_home.path(), 31337);
    let store_path = tempo_home.path().join("foundry/store.json");
    let mut store =
        serde_json::from_slice::<serde_json::Value>(&fs::read(&store_path).unwrap()).unwrap();
    store["tempo-cli.store"]["state"]["accounts"]
        .as_array_mut()
        .unwrap()
        .push(serde_json::json!({ "address": accounts::ADDR3 }));
    fs::write(&store_path, serde_json::to_vec(&store).unwrap()).unwrap();

    for wallet_args in [
        &[][..],
        &["--tempo.access-key", accounts::PK2, "--tempo.root-account", accounts::ADDR1][..],
    ] {
        for command in ["batch-send", "batch-mktx"] {
            for from in [accounts::ADDR3, accounts::ADDR1] {
                let batch = cmd.cast_fuse();
                batch.env("TEMPO_HOME", tempo_home.path());
                batch
                    .args([command, "--call", &call, "--from", from, "--rpc-url", &rpc])
                    .args(wallet_args);
                if from == accounts::ADDR3 {
                    batch.assert_failure().stdout_eq(str![""]).stderr_eq(str![[r#"
Error: sender 0x3C44CdDdB6a900fa2b585dd299e03d12FA4293BC does not match Tempo account 0xf39Fd6e51aad88F6F4ce6aB8827279cffFb92266

"#]]);
                } else {
                    batch.assert_success();
                }
            }
        }
    }
}

#[casttest]
async fn batch_send_uses_tempo_session_id_env(cmd: _) {
    let (_, handle) = anvil::spawn(NodeConfig::test_tempo()).await;
    let rpc = handle.http_endpoint();
    let tempo_home = tempfile::tempdir().unwrap();
    let path_usd = path_usd();
    let call = batch_send_transfer_call(&path_usd);
    let (session_id, _) = create_session(&mut cmd, tempo_home.path(), "31337");

    cmd.cast_fuse();
    cmd.env("TEMPO_HOME", tempo_home.path());
    cmd.env("TEMPO_SESSION_ID", &session_id);
    let stdout = cmd
        .args([
            "batch-send",
            "--call",
            &call,
            "--rpc-url",
            &rpc,
            "--tempo.fee-token",
            &path_usd,
            "--async",
        ])
        .assert_success()
        .get_output()
        .stdout_lossy();

    assert_async_tx_hash(&stdout, "cast batch-send");
}

#[casttest]
async fn batch_mktx_uses_tempo_session_id_env(cmd: _) {
    let (_, handle) = anvil::spawn(NodeConfig::test_tempo()).await;
    let rpc = handle.http_endpoint();
    let tempo_home = tempfile::tempdir().unwrap();
    let path_usd = path_usd();
    let call = batch_send_transfer_call(&path_usd);
    let (session_id, _) = create_session(&mut cmd, tempo_home.path(), "31337");

    cmd.cast_fuse();
    cmd.env("TEMPO_HOME", tempo_home.path());
    cmd.env("TEMPO_SESSION_ID", &session_id);
    let stdout = cmd
        .args(["batch-mktx", "--call", &call, "--rpc-url", &rpc, "--tempo.fee-token", &path_usd])
        .assert_success()
        .get_output()
        .stdout_lossy();

    assert!(
        stdout.trim().starts_with("0x"),
        "expected cast batch-mktx to print raw tx hex, got:\n{stdout}"
    );
}

#[casttest]
async fn batch_mktx_raw_unsigned_resolves_tempo_access_key_metadata(cmd: _) {
    let (_, handle) = anvil::spawn(NodeConfig::test_tempo()).await;
    let rpc = handle.http_endpoint();
    let path_usd = path_usd();
    let call = batch_send_transfer_call(&path_usd);

    cmd.cast_fuse();
    let stderr = cmd
        .args([
            "batch-mktx",
            "--call",
            &call,
            "--raw-unsigned",
            "--from",
            accounts::ADDR1,
            "--nonce",
            "0",
            "--gas-price",
            "1",
            "--rpc-url",
            &rpc,
            "--tempo.fee-token",
            &path_usd,
            "--tempo.access-key",
            accounts::PK2,
        ])
        .assert_failure()
        .get_output()
        .stderr_lossy();

    assert!(
        stderr.contains("--tempo.root-account is required when --tempo.access-key is set"),
        "raw unsigned must still resolve Tempo access-key metadata, got:\n{stderr}"
    );
}

#[casttest]
async fn virtual_master_registration_requires_t3(cmd: _) {
    for hardfork in [TempoHardfork::T2, TempoHardfork::T3] {
        for command in [
            ["vaddr", "create", "--owner", accounts::ADDR1],
            ["tip20", "mine", accounts::ADDR1, "--register"],
        ] {
            let (_, handle) =
                anvil::spawn(NodeConfig::test_tempo().with_hardfork(Some(hardfork.into()))).await;
            let rpc = handle.http_endpoint();
            let register = cmd.cast_fuse();
            register.args(command).args([
                "--salt",
                PRECOMPUTED_VADDR_SALT_FOR_ADDR1,
                "--private-key",
                accounts::PK1,
                "--rpc-url",
                &rpc,
            ]);
            if hardfork == TempoHardfork::T2 {
                register.assert_failure().stderr_eq(str![[r#"
Error: virtual master registration requires a Tempo T3-capable AddressRegistry RPC

"#]]);
            } else {
                register.assert_success();
            }
            cmd.cast_fuse()
                .args(["nonce", accounts::ADDR1, "--rpc-url", &rpc])
                .assert_success()
                .stdout_eq(if hardfork == TempoHardfork::T2 { "0\n" } else { "1\n" });
        }
    }
}

#[casttest]
async fn vaddr_create_sync_json_uses_tempo_session_id_env(cmd: _) {
    let (_, handle) = anvil::spawn(NodeConfig::test_tempo()).await;
    let rpc = handle.http_endpoint();
    let tempo_home = tempfile::tempdir().unwrap();
    let (session_id, _) =
        create_session_with_scope(&mut cmd, tempo_home.path(), "31337", ADDRESS_REGISTRY);

    cmd.cast_fuse();
    cmd.env("TEMPO_HOME", tempo_home.path());
    cmd.env("TEMPO_SESSION_ID", &session_id);
    let stdout = cmd
        .args([
            "--json",
            "vaddr",
            "create",
            "--owner",
            accounts::ADDR1,
            "--salt",
            PRECOMPUTED_VADDR_SALT_FOR_ADDR1,
            "--rpc-url",
            &rpc,
            "--sync",
        ])
        .assert_success()
        .get_output()
        .stdout_lossy();

    let envelope: serde_json::Value = parse_json(stdout.trim()).expect("vaddr create emits JSON");
    assert!(
        envelope["data"]["registration_tx_hash"]
            .as_str()
            .is_some_and(|hash| hash.starts_with("0x")),
        "expected vaddr create --json to include registration tx hash, got:\n{stdout}"
    );
}

#[casttest]
async fn tip20_create_uses_tempo_session_id_env(cmd: _) {
    let (_, handle) = anvil::spawn(NodeConfig::test_tempo()).await;
    let rpc = handle.http_endpoint();
    let tempo_home = tempfile::tempdir().unwrap();
    let path_usd = path_usd();
    let (session_id, _) =
        create_session_with_scope(&mut cmd, tempo_home.path(), "31337", &tip20_factory());

    cmd.cast_fuse();
    cmd.env("TEMPO_HOME", tempo_home.path());
    cmd.env("TEMPO_SESSION_ID", &session_id);
    let stdout = cmd
        .args([
            "tip20",
            "create",
            "Session Dollar",
            "SESS",
            "USD",
            &path_usd,
            accounts::ADDR1,
            "0x0000000000000000000000000000000000000000000000000000000000005151",
            "--rpc-url",
            &rpc,
            "--tempo.fee-token",
            &path_usd,
            "--async",
        ])
        .assert_success()
        .get_output()
        .stdout_lossy();

    assert_async_tx_hash(&stdout, "cast tip20 create");
}

#[casttest]
async fn tip20_mine_register_uses_tempo_session_id_env(cmd: _) {
    let (_, handle) = anvil::spawn(NodeConfig::test_tempo()).await;
    let rpc = handle.http_endpoint();
    let tempo_home = tempfile::tempdir().unwrap();
    let (session_id, _) =
        create_session_with_scope(&mut cmd, tempo_home.path(), "31337", ADDRESS_REGISTRY);

    cmd.cast_fuse();
    cmd.env("TEMPO_HOME", tempo_home.path());
    cmd.env("TEMPO_SESSION_ID", &session_id);
    let stdout = cmd
        .args([
            "tip20",
            "mine",
            accounts::ADDR1,
            "--salt",
            PRECOMPUTED_VADDR_SALT_FOR_ADDR1,
            "--register",
            "--rpc-url",
            &rpc,
            "--async",
        ])
        .assert_success()
        .get_output()
        .stdout_lossy();

    assert_contains_tx_hash(&stdout, "cast tip20 mine --register");
}

#[casttest]
async fn erc20_transfer_uses_tempo_session_id_env(cmd: _) {
    let (_, handle) = anvil::spawn(NodeConfig::test_tempo()).await;
    let rpc = handle.http_endpoint();
    let tempo_home = tempfile::tempdir().unwrap();
    let path_usd = path_usd();
    let (session_id, _) = create_session(&mut cmd, tempo_home.path(), "31337");

    cmd.cast_fuse();
    cmd.env("TEMPO_HOME", tempo_home.path());
    cmd.env("TEMPO_SESSION_ID", &session_id);
    let stdout = cmd
        .args([
            "erc20",
            "transfer",
            &path_usd,
            accounts::ADDR3,
            "0",
            "--rpc-url",
            &rpc,
            "--tempo.fee-token",
            &path_usd,
            "--async",
        ])
        .assert_success()
        .get_output()
        .stdout_lossy();

    assert_async_tx_hash(&stdout, "cast erc20 transfer");
}

#[casttest]
async fn batch_mktx_rejects_session_with_explicit_signer(cmd: _) {
    let (_, handle) = anvil::spawn(NodeConfig::test_tempo()).await;
    let rpc = handle.http_endpoint();
    let path_usd = path_usd();
    let call = batch_send_transfer_call(&path_usd);

    cmd.cast_fuse();
    let stderr = cmd
        .args([
            "batch-mktx",
            "--call",
            &call,
            "--tempo.session",
            MISSING_SESSION_ID,
            "--private-key",
            accounts::PK1,
            "--rpc-url",
            &rpc,
            "--tempo.fee-token",
            &path_usd,
        ])
        .assert_failure()
        .get_output()
        .stderr_lossy();

    assert!(stderr.contains("explicit wallet signer"), "unexpected stderr:\n{stderr}");
}

#[casttest]
async fn erc20_rejects_session_with_explicit_signer(cmd: _) {
    let (_, handle) = anvil::spawn(NodeConfig::test_tempo()).await;
    let rpc = handle.http_endpoint();
    let path_usd = path_usd();

    cmd.cast_fuse();
    let stderr = cmd
        .args([
            "erc20",
            "transfer",
            &path_usd,
            accounts::ADDR3,
            "0",
            "--tempo.session",
            MISSING_SESSION_ID,
            "--private-key",
            accounts::PK1,
            "--rpc-url",
            &rpc,
            "--tempo.fee-token",
            &path_usd,
        ])
        .assert_failure()
        .get_output()
        .stderr_lossy();

    assert!(stderr.contains("explicit wallet signer"), "unexpected stderr:\n{stderr}");
}

#[casttest]
fn batch_mktx_rejects_session_with_ethsign(cmd: _) {
    let path_usd = path_usd();
    let call = batch_send_transfer_call(&path_usd);

    cmd.cast_fuse();
    let stderr = cmd
        .args([
            "batch-mktx",
            "--call",
            &call,
            "--tempo.session",
            MISSING_SESSION_ID,
            "--ethsign",
            "--from",
            accounts::ADDR1,
        ])
        .assert_failure()
        .get_output()
        .stderr_lossy();

    assert!(stderr.contains("cannot be combined with --ethsign"), "unexpected stderr:\n{stderr}");
}

#[casttest]
fn batch_mktx_rejects_session_with_raw_unsigned(cmd: _) {
    let path_usd = path_usd();
    let call = batch_send_transfer_call(&path_usd);

    cmd.cast_fuse();
    let stderr = cmd
        .args([
            "batch-mktx",
            "--call",
            &call,
            "--tempo.session",
            MISSING_SESSION_ID,
            "--raw-unsigned",
        ])
        .assert_failure()
        .get_output()
        .stderr_lossy();

    assert!(
        stderr.contains("cannot be combined with --raw-unsigned"),
        "unexpected stderr:\n{stderr}"
    );
}

#[casttest]
async fn batch_mktx_rejects_session_on_wrong_chain(cmd: _) {
    let (_, handle) = anvil::spawn(NodeConfig::test_tempo()).await;
    let rpc = handle.http_endpoint();
    let tempo_home = tempfile::tempdir().unwrap();
    let path_usd = path_usd();
    let call = batch_send_transfer_call(&path_usd);
    let (session_id, _) = create_session(&mut cmd, tempo_home.path(), "31338");

    cmd.cast_fuse();
    cmd.env("TEMPO_HOME", tempo_home.path());
    let stderr = cmd
        .args([
            "batch-mktx",
            "--call",
            &call,
            "--tempo.session",
            &session_id,
            "--rpc-url",
            &rpc,
            "--tempo.fee-token",
            &path_usd,
        ])
        .assert_failure()
        .get_output()
        .stderr_lossy();

    assert_wrong_chain_error(&stderr);
}

#[casttest]
async fn vaddr_create_rejects_session_with_explicit_signer(cmd: _) {
    let (_, handle) = anvil::spawn(NodeConfig::test_tempo()).await;
    let rpc = handle.http_endpoint();

    cmd.cast_fuse();
    let stderr = cmd
        .args([
            "vaddr",
            "create",
            "--owner",
            accounts::ADDR1,
            "--salt",
            PRECOMPUTED_VADDR_SALT_FOR_ADDR1,
            "--tempo.session",
            MISSING_SESSION_ID,
            "--private-key",
            accounts::PK1,
            "--rpc-url",
            &rpc,
        ])
        .assert_failure()
        .get_output()
        .stderr_lossy();

    assert!(stderr.contains("explicit wallet signer"), "unexpected stderr:\n{stderr}");
}

#[casttest]
async fn vaddr_create_rejects_session_with_browser(cmd: _) {
    let (_, handle) = anvil::spawn(NodeConfig::test_tempo()).await;
    let rpc = handle.http_endpoint();

    cmd.cast_fuse();
    let stderr = cmd
        .args([
            "vaddr",
            "create",
            "--owner",
            accounts::ADDR1,
            "--salt",
            PRECOMPUTED_VADDR_SALT_FOR_ADDR1,
            "--tempo.session",
            MISSING_SESSION_ID,
            "--browser",
            "--rpc-url",
            &rpc,
        ])
        .assert_failure()
        .get_output()
        .stderr_lossy();

    assert!(stderr.contains("cannot be combined with --browser"), "unexpected stderr:\n{stderr}");
}

#[casttest]
async fn vaddr_create_rejects_session_on_wrong_chain(cmd: _) {
    let (_, handle) = anvil::spawn(NodeConfig::test_tempo()).await;
    let rpc = handle.http_endpoint();
    let tempo_home = tempfile::tempdir().unwrap();
    let (session_id, _) =
        create_session_with_scope(&mut cmd, tempo_home.path(), "31338", ADDRESS_REGISTRY);

    cmd.cast_fuse();
    cmd.env("TEMPO_HOME", tempo_home.path());
    let stderr = cmd
        .args([
            "vaddr",
            "create",
            "--owner",
            accounts::ADDR1,
            "--salt",
            PRECOMPUTED_VADDR_SALT_FOR_ADDR1,
            "--tempo.session",
            &session_id,
            "--rpc-url",
            &rpc,
        ])
        .assert_failure()
        .get_output()
        .stderr_lossy();

    assert_wrong_chain_error(&stderr);
}

#[casttest]
async fn tip20_create_rejects_session_with_explicit_signer(cmd: _) {
    let (_, handle) = anvil::spawn(NodeConfig::test_tempo()).await;
    let rpc = handle.http_endpoint();
    let path_usd = path_usd();

    cmd.cast_fuse();
    let stderr = cmd
        .args([
            "tip20",
            "create",
            "Session Dollar",
            "SESS",
            "USD",
            &path_usd,
            accounts::ADDR1,
            "0x0000000000000000000000000000000000000000000000000000000000005152",
            "--tempo.session",
            MISSING_SESSION_ID,
            "--private-key",
            accounts::PK1,
            "--rpc-url",
            &rpc,
            "--tempo.fee-token",
            &path_usd,
        ])
        .assert_failure()
        .get_output()
        .stderr_lossy();

    assert!(stderr.contains("explicit wallet signer"), "unexpected stderr:\n{stderr}");
}

#[casttest]
async fn tip20_create_rejects_session_with_browser(cmd: _) {
    let (_, handle) = anvil::spawn(NodeConfig::test_tempo()).await;
    let rpc = handle.http_endpoint();
    let path_usd = path_usd();

    cmd.cast_fuse();
    let stderr = cmd
        .args([
            "tip20",
            "create",
            "Session Dollar",
            "SESS",
            "USD",
            &path_usd,
            accounts::ADDR1,
            "0x0000000000000000000000000000000000000000000000000000000000005153",
            "--tempo.session",
            MISSING_SESSION_ID,
            "--browser",
            "--rpc-url",
            &rpc,
            "--tempo.fee-token",
            &path_usd,
        ])
        .assert_failure()
        .get_output()
        .stderr_lossy();

    assert!(stderr.contains("cannot be combined with --browser"), "unexpected stderr:\n{stderr}");
}

#[casttest]
async fn tip20_create_rejects_session_on_wrong_chain(cmd: _) {
    let (_, handle) = anvil::spawn(NodeConfig::test_tempo()).await;
    let rpc = handle.http_endpoint();
    let tempo_home = tempfile::tempdir().unwrap();
    let path_usd = path_usd();
    let (session_id, _) =
        create_session_with_scope(&mut cmd, tempo_home.path(), "31338", &tip20_factory());

    cmd.cast_fuse();
    cmd.env("TEMPO_HOME", tempo_home.path());
    let stderr = cmd
        .args([
            "tip20",
            "create",
            "Session Dollar",
            "SESS",
            "USD",
            &path_usd,
            accounts::ADDR1,
            "0x0000000000000000000000000000000000000000000000000000000000005154",
            "--tempo.session",
            &session_id,
            "--rpc-url",
            &rpc,
            "--tempo.fee-token",
            &path_usd,
        ])
        .assert_failure()
        .get_output()
        .stderr_lossy();

    assert_wrong_chain_error(&stderr);
}

#[casttest]
async fn tip20_mine_register_rejects_session_with_explicit_signer(cmd: _) {
    let (_, handle) = anvil::spawn(NodeConfig::test_tempo()).await;
    let rpc = handle.http_endpoint();

    cmd.cast_fuse();
    let stderr = cmd
        .args([
            "tip20",
            "mine",
            accounts::ADDR1,
            "--salt",
            PRECOMPUTED_VADDR_SALT_FOR_ADDR1,
            "--register",
            "--tempo.session",
            MISSING_SESSION_ID,
            "--private-key",
            accounts::PK1,
            "--rpc-url",
            &rpc,
        ])
        .assert_failure()
        .get_output()
        .stderr_lossy();

    assert!(stderr.contains("explicit wallet signer"), "unexpected stderr:\n{stderr}");
}

#[casttest]
async fn tip20_mine_register_rejects_session_with_browser(cmd: _) {
    let (_, handle) = anvil::spawn(NodeConfig::test_tempo()).await;
    let rpc = handle.http_endpoint();

    cmd.cast_fuse();
    let stderr = cmd
        .args([
            "tip20",
            "mine",
            accounts::ADDR1,
            "--salt",
            PRECOMPUTED_VADDR_SALT_FOR_ADDR1,
            "--register",
            "--tempo.session",
            MISSING_SESSION_ID,
            "--browser",
            "--rpc-url",
            &rpc,
        ])
        .assert_failure()
        .get_output()
        .stderr_lossy();

    assert!(stderr.contains("cannot be combined with --browser"), "unexpected stderr:\n{stderr}");
}

#[casttest]
async fn tip20_mine_register_rejects_session_on_wrong_chain(cmd: _) {
    let (_, handle) = anvil::spawn(NodeConfig::test_tempo()).await;
    let rpc = handle.http_endpoint();
    let tempo_home = tempfile::tempdir().unwrap();
    let (session_id, _) =
        create_session_with_scope(&mut cmd, tempo_home.path(), "31338", ADDRESS_REGISTRY);

    cmd.cast_fuse();
    cmd.env("TEMPO_HOME", tempo_home.path());
    let stderr = cmd
        .args([
            "tip20",
            "mine",
            accounts::ADDR1,
            "--salt",
            PRECOMPUTED_VADDR_SALT_FOR_ADDR1,
            "--register",
            "--tempo.session",
            &session_id,
            "--rpc-url",
            &rpc,
        ])
        .assert_failure()
        .get_output()
        .stderr_lossy();

    assert_wrong_chain_error(&stderr);
}

#[casttest]
async fn erc20_rejects_session_with_browser(cmd: _) {
    let (_, handle) = anvil::spawn(NodeConfig::test_tempo()).await;
    let rpc = handle.http_endpoint();
    let path_usd = path_usd();

    cmd.cast_fuse();
    let stderr = cmd
        .args([
            "erc20",
            "transfer",
            &path_usd,
            accounts::ADDR3,
            "0",
            "--tempo.session",
            MISSING_SESSION_ID,
            "--browser",
            "--rpc-url",
            &rpc,
            "--tempo.fee-token",
            &path_usd,
        ])
        .assert_failure()
        .get_output()
        .stderr_lossy();

    assert!(stderr.contains("cannot be combined with --browser"), "unexpected stderr:\n{stderr}");
}

#[casttest]
async fn erc20_rejects_session_on_wrong_chain(cmd: _) {
    let (_, handle) = anvil::spawn(NodeConfig::test_tempo()).await;
    let rpc = handle.http_endpoint();
    let tempo_home = tempfile::tempdir().unwrap();
    let path_usd = path_usd();
    let (session_id, _) = create_session(&mut cmd, tempo_home.path(), "31338");

    cmd.cast_fuse();
    cmd.env("TEMPO_HOME", tempo_home.path());
    let stderr = cmd
        .args([
            "erc20",
            "transfer",
            &path_usd,
            accounts::ADDR3,
            "0",
            "--tempo.session",
            &session_id,
            "--rpc-url",
            &rpc,
            "--tempo.fee-token",
            &path_usd,
        ])
        .assert_failure()
        .get_output()
        .stderr_lossy();

    assert_wrong_chain_error(&stderr);
}

#[casttest]
async fn wallet_session_run_for_grandchild_cast_send_inherits_session_key(prj: _, cmd: _) {
    let (_, handle) = anvil::spawn(NodeConfig::test_tempo()).await;
    let rpc = handle.http_endpoint();
    let tempo_home = tempfile::tempdir().unwrap();
    let child_dir = tempfile::tempdir().unwrap();
    let child_script = child_dir.path().join("session-child.sh");
    let grandchild_script = child_dir.path().join("session-grandchild-cast-send.sh");
    let path_usd = path_usd();

    fs::write(
        &child_script,
        r#"#!/bin/sh
set -eu
test -n "${TEMPO_SESSION_ID:-}"
sh "$1"
"#,
    )
    .expect("write child script");

    fs::write(&grandchild_script, cast_send_session_script(&path_usd))
        .expect("write grandchild script");

    let for_command =
        format!("sh {} {}", child_script.to_slash_lossy(), grandchild_script.to_slash_lossy());

    cmd.cast_fuse();
    cmd.env("TEMPO_HOME", tempo_home.path());
    cmd.env("CAST_BIN", prj.foundry_bin_path("cast"));
    cmd.env("RPC_URL", &rpc);
    let assertion = cmd
        .args([
            "wallet",
            "session",
            "--root",
            accounts::ADDR1,
            "--expires",
            "10m",
            "--scope",
            &path_usd,
            "--spend-limit",
            "PathUSD=1000000",
            "--for",
            &for_command,
            "--private-key",
            accounts::PK1,
            "--rpc-url",
            &rpc,
        ])
        .assert_success();
    let stdout = assertion.get_output().stdout_lossy();

    assert_contains_tx_hash(&stdout, "grandchild cast send");
    assert_accounts_store_key_retired(tempo_home.path(), "revoked");
}

#[casttest]
async fn cast_send_rejects_session_with_explicit_signer(cmd: _) {
    let (_, handle) = anvil::spawn(NodeConfig::test_tempo()).await;
    let rpc = handle.http_endpoint();

    cmd.cast_fuse();
    let stderr = cmd
        .args([
            "send",
            accounts::ADDR3,
            "--value",
            "1",
            "--tempo.session",
            MISSING_SESSION_ID,
            "--private-key",
            accounts::PK1,
            "--rpc-url",
            &rpc,
        ])
        .assert_failure()
        .get_output()
        .stderr_lossy();

    assert!(stderr.contains("explicit wallet signer"), "unexpected stderr:\n{stderr}");
}

#[casttest]
async fn batch_send_rejects_session_with_explicit_signer(cmd: _) {
    let (_, handle) = anvil::spawn(NodeConfig::test_tempo()).await;
    let rpc = handle.http_endpoint();
    let path_usd = path_usd();
    let call = batch_send_transfer_call(&path_usd);

    cmd.cast_fuse();
    let stderr = cmd
        .args([
            "batch-send",
            "--call",
            &call,
            "--tempo.session",
            MISSING_SESSION_ID,
            "--private-key",
            accounts::PK1,
            "--rpc-url",
            &rpc,
            "--tempo.fee-token",
            &path_usd,
        ])
        .assert_failure()
        .get_output()
        .stderr_lossy();

    assert!(stderr.contains("explicit wallet signer"), "unexpected stderr:\n{stderr}");
}

#[casttest]
async fn batch_send_rejects_session_with_unlocked(cmd: _) {
    let (_, handle) = anvil::spawn(NodeConfig::test_tempo()).await;
    let rpc = handle.http_endpoint();
    let path_usd = path_usd();
    let call = batch_send_transfer_call(&path_usd);

    cmd.cast_fuse();
    let stderr = cmd
        .args([
            "batch-send",
            "--call",
            &call,
            "--tempo.session",
            MISSING_SESSION_ID,
            "--unlocked",
            "--from",
            accounts::ADDR1,
            "--rpc-url",
            &rpc,
            "--tempo.fee-token",
            &path_usd,
        ])
        .assert_failure()
        .get_output()
        .stderr_lossy();

    assert!(stderr.contains("cannot be combined with --unlocked"), "unexpected stderr:\n{stderr}");
}

#[casttest]
async fn batch_send_rejects_session_on_wrong_chain(cmd: _) {
    let (_, handle) = anvil::spawn(NodeConfig::test_tempo()).await;
    let rpc = handle.http_endpoint();
    let tempo_home = tempfile::tempdir().unwrap();
    let path_usd = path_usd();
    let call = batch_send_transfer_call(&path_usd);
    let (session_id, _) = create_session(&mut cmd, tempo_home.path(), "31338");

    cmd.cast_fuse();
    cmd.env("TEMPO_HOME", tempo_home.path());
    let stderr = cmd
        .args([
            "batch-send",
            "--call",
            &call,
            "--tempo.session",
            &session_id,
            "--rpc-url",
            &rpc,
            "--tempo.fee-token",
            &path_usd,
        ])
        .assert_failure()
        .get_output()
        .stderr_lossy();

    assert!(stderr.contains("is for chain 31338"), "unexpected stderr:\n{stderr}");
    assert!(stderr.contains("command is using chain 31337"), "unexpected stderr:\n{stderr}");
}

#[casttest]
async fn wallet_session_run_for_cleans_key_material_when_child_fails(cmd: _) {
    let (_, handle) = anvil::spawn(NodeConfig::test_tempo()).await;
    let rpc = handle.http_endpoint();
    let tempo_home = tempfile::tempdir().unwrap();
    let path_usd = path_usd();
    let child_dir = tempfile::tempdir().unwrap();
    let child_script = child_dir.path().join("failing-session-child.sh");
    fs::write(
        &child_script,
        r#"#!/bin/sh
set -eu
test -n "${TEMPO_SESSION_ID:-}"
store_file="${TEMPO_HOME}/foundry/store.json"
test ! -e "${TEMPO_HOME}/foundry/sessions.toml"
grep -q '"privateKey":' "${store_file}"
exit 7
"#,
    )
    .expect("write child script");

    let for_command = format!("sh {}", child_script.to_slash_lossy());

    cmd.cast_fuse();
    cmd.env("TEMPO_HOME", tempo_home.path());
    let stderr = cmd
        .args([
            "wallet",
            "session",
            "--root",
            accounts::ADDR1,
            "--expires",
            "10m",
            "--scope",
            &path_usd,
            "--for",
            &for_command,
            "--private-key",
            accounts::PK1,
            "--rpc-url",
            &rpc,
        ])
        .assert_failure()
        .get_output()
        .stderr_lossy();
    assert!(stderr.contains("exited with code 7"), "unexpected stderr:\n{stderr}");
    assert_accounts_store_key_retired(tempo_home.path(), "failed");
}

#[casttest]
async fn wallet_session_run_for_retires_local_key_when_revoke_preflight_fails(cmd: _) {
    let (_, handle) = anvil::spawn(NodeConfig::test_tempo()).await;
    let rpc = handle.http_endpoint();
    let tempo_home = tempfile::tempdir().unwrap();
    let path_usd = path_usd();
    let child_dir = tempfile::tempdir().unwrap();
    let child_script = child_dir.path().join("session-child.sh");
    fs::write(
        &child_script,
        r#"#!/bin/sh
set -eu
test -n "${TEMPO_SESSION_ID:-}"
"#,
    )
    .expect("write child script");

    let for_command = format!("sh {}", child_script.to_slash_lossy());

    cmd.cast_fuse();
    cmd.env("TEMPO_HOME", tempo_home.path());
    let stderr = cmd
        .args([
            "wallet",
            "session",
            "--root",
            accounts::ADDR1,
            "--chain-id",
            "31338",
            "--expires",
            "10m",
            "--scope",
            &path_usd,
            "--for",
            &for_command,
            "--private-key",
            accounts::PK1,
            "--rpc-url",
            &rpc,
        ])
        .assert_failure()
        .get_output()
        .stderr_lossy();

    assert!(stderr.contains("created for chain 31338"), "unexpected stderr:\n{stderr}");
    assert_accounts_store_key_retired(tempo_home.path(), "revoking");
}

/// Authorizes `ADDR2` for `ADDR1` on chain, stores it, then imports a newer key limited to PathUSD
/// transfers with a pending authorization. Returns the newer key's address.
fn store_unscoped_and_transfer_keys(cmd: &mut TestCommand, tempo_home: &Path, rpc: &str) -> String {
    cmd.cast_fuse()
        .args(["keychain", "authorize", accounts::ADDR2, "--private-key", accounts::PK1])
        .args(["--rpc-url", rpc])
        .assert_success();
    write_accounts_store(tempo_home, 31337);
    store_transfer_key(cmd, tempo_home, rpc)
}

/// Imports a key for `ADDR1` limited to PathUSD transfers with a pending authorization. Returns
/// the key's address.
fn store_transfer_key(cmd: &mut TestCommand, tempo_home: &Path, rpc: &str) -> String {
    let key = PrivateKeySigner::from_bytes(&B256::repeat_byte(0x34)).unwrap();
    let key_address = key.address().to_string();
    let scope = format!("{PATH_USD_ADDRESS}:transfer");
    let authorization = cmd
        .cast_fuse()
        .args(["key-authorization", "sign", &key_address, "--chain-id", "31337"])
        .args(["--scope", &scope, "--bind-account", accounts::ADDR1])
        .args(["--private-key", accounts::PK1, "--rpc-url", rpc])
        .assert_success()
        .get_output()
        .stdout_lossy();
    cmd.cast_fuse();
    cmd.env("TEMPO_HOME", tempo_home);
    cmd.args(["tempo", "import-access-key", "--account", accounts::ADDR1])
        .args(["--access-key", &hex::encode_prefixed(key.to_bytes())])
        .args(["--authorization", authorization.trim()])
        .assert_success();
    key_address
}

/// Returns the access key that signed the transaction in a `cast send --json` receipt.
async fn signing_key(rpc: &str, receipt: &str) -> Address {
    let receipt: serde_json::Value = parse_json(receipt.trim()).unwrap();
    assert_eq!(receipt["status"], "0x1", "unexpected receipt: {receipt}");
    let hash = receipt["transactionHash"].as_str().unwrap().parse().unwrap();
    let provider = alloy_provider::ProviderBuilder::new().connect_http(rpc.parse().unwrap());
    let raw = alloy_provider::Provider::get_raw_transaction_by_hash(&provider, hash)
        .await
        .unwrap()
        .unwrap();
    let TempoTxEnvelope::AA(sent) = TempoTxEnvelope::decode_2718_exact(&raw).unwrap() else {
        panic!("expected a Tempo transaction");
    };
    sent.signature().as_keychain().unwrap().key_id(&sent.signature_hash()).unwrap()
}

/// A newer call-scoped key revoked on chain does not take a call from the older unscoped key.
#[casttest]
async fn send_prefers_unscoped_store_key_over_revoked_scoped_key(cmd: _) {
    let (_, handle) = anvil::spawn(NodeConfig::test_tempo()).await;
    let rpc = handle.http_endpoint();
    let path_usd = path_usd();
    let tempo_home = tempfile::tempdir().unwrap();
    let key = store_unscoped_and_transfer_keys(&mut cmd, tempo_home.path(), &rpc);
    let scope = format!("{path_usd}:transfer");
    for args in [&["authorize", &key, "--scope", &scope][..], &["revoke", &key]] {
        cmd.cast_fuse()
            .arg("keychain")
            .args(args)
            .args(["--private-key", accounts::PK1, "--rpc-url", &rpc])
            .assert_success();
    }

    cmd.cast_fuse();
    cmd.env("TEMPO_HOME", tempo_home.path());
    let receipt = cmd
        .args(["send", &path_usd, "transfer(address,uint256)", accounts::ADDR3, "1"])
        .args(["--from", accounts::ADDR1, "--tempo.fee-token", &path_usd, "--rpc-url", &rpc])
        .arg("--json")
        .assert_success()
        .get_output()
        .stdout_lossy();
    assert_eq!(signing_key(&rpc, &receipt).await.to_string(), accounts::ADDR2);
}

/// An unlocked send's sponsor hash preview commits to the transaction the unlocked send submits.
#[casttest]
async fn unlocked_sponsor_hash_matches_unlocked_send_with_scoped_store_key(cmd: _) {
    let (_, handle) = anvil::spawn(NodeConfig::test_tempo()).await;
    let rpc = handle.http_endpoint();
    let path_usd = path_usd();
    let tempo_home = tempfile::tempdir().unwrap();
    store_unscoped_and_transfer_keys(&mut cmd, tempo_home.path(), &rpc);
    let send = [
        "send",
        &path_usd,
        "transfer(address,uint256)",
        accounts::ADDR3,
        "1",
        "--from",
        accounts::ADDR1,
        "--unlocked",
        "--tempo.sponsor",
        accounts::ADDR3,
        "--nonce",
        "1",
        "--gas-limit",
        "1000000",
        "--gas-price",
        "100000000000",
        "--priority-gas-price",
        "1",
        "--rpc-url",
        &rpc,
    ];

    cmd.cast_fuse();
    cmd.env("TEMPO_HOME", tempo_home.path());
    let hash = cmd
        .args(send)
        .arg("--tempo.print-sponsor-hash")
        .assert_success()
        .get_output()
        .stdout_lossy();
    let signature = cmd
        .cast_fuse()
        .args(["wallet", "sign", "--no-hash", hash.trim(), "--private-key", accounts::PK3])
        .assert_success()
        .get_output()
        .stdout_lossy();
    cmd.cast_fuse();
    cmd.env("TEMPO_HOME", tempo_home.path());
    let receipt = cmd
        .args(send)
        .args(["--tempo.sponsor-sig", signature.trim(), "--json"])
        .assert_success()
        .get_output()
        .stdout_lossy();
    let receipt: serde_json::Value = parse_json(receipt.trim()).unwrap();
    assert_eq!(receipt["status"], "0x1", "unexpected receipt: {receipt}");
    assert_eq!(
        receipt["feePayer"].as_str().map(str::to_lowercase),
        Some(accounts::ADDR3.to_lowercase()),
        "unexpected receipt: {receipt}"
    );
}

/// A batch selects an account's only access key from its calls when that key is call-scoped.
#[casttest]
async fn batch_commands_select_scoped_store_key_by_calls(cmd: _) {
    let (_, handle) = anvil::spawn(NodeConfig::test_tempo()).await;
    let rpc = handle.http_endpoint();
    let path_usd = path_usd();
    let tempo_home = tempfile::tempdir().unwrap();
    let key = store_transfer_key(&mut cmd, tempo_home.path(), &rpc);
    let transfer = batch_send_transfer_call(&path_usd);
    let sender = ["--from", accounts::ADDR1, "--tempo.fee-token", &path_usd, "--rpc-url", &rpc];
    let unsignable = format!(
        "Tempo Accounts has no locally signable access key for account {} on chain 31337\n",
        accounts::ADDR1
    );

    cmd.cast_fuse();
    cmd.env("TEMPO_HOME", tempo_home.path());
    cmd.args(["batch-mktx", "--call", &transfer]).args(sender).assert_success();

    // The node signs an `--ethsign` transaction, so it cannot use a key selected by its calls.
    cmd.cast_fuse();
    cmd.env("TEMPO_HOME", tempo_home.path());
    cmd.args(["batch-mktx", "--call", &transfer, "--ethsign"])
        .args(sender)
        .assert_failure()
        .stderr_eq(format!("Error: {unsignable}"));

    cmd.cast_fuse();
    cmd.env("TEMPO_HOME", tempo_home.path());
    let receipt = cmd
        .args(["batch-send", "--call", &transfer])
        .args(sender)
        .arg("--json")
        .assert_success()
        .get_output()
        .stdout_lossy();
    assert_eq!(signing_key(&rpc, &receipt).await.to_string(), key);

    let approve = format!("{path_usd}::approve(address,uint256):{},1", accounts::ADDR3);
    cmd.cast_fuse();
    cmd.env("TEMPO_HOME", tempo_home.path());
    cmd.args(["batch-send", "--call", &transfer, "--call", &approve])
        .args(sender)
        .assert_failure()
        .stderr_eq(format!(
            "Building batch transaction with 2 call(s)...\nError: local usage error: {unsignable}"
        ));
}
