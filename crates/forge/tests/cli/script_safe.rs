//! CLI integration tests for `forge script --safe`.

use alloy_network::{Ethereum, TransactionBuilder};
use alloy_primitives::{Address, B256, Bytes, Signature, U256, address, bytes, hex, keccak256};
use alloy_provider::{Provider, ProviderBuilder};
use alloy_rpc_types::TransactionRequest;
use anvil::{NodeConfig, spawn};
use axum::{
    Json, Router,
    body::to_bytes,
    extract::State,
    http::{Method, Request, StatusCode},
    response::{IntoResponse, Response},
};
use forge_script_sequence::ScriptSequence;
use foundry_common::safe::{
    SafeOperation,
    multisend::{MultiSendTx, encode_multisend_call},
};
use foundry_test_utils::util::OutputExt;
use serde_json::{Value, json};
use std::{
    path::Path,
    sync::{Arc, Mutex},
};
use tokio::task::JoinHandle;

const ANVIL_KEY: &str = "0xac0974bec39a17e36ba4a6b4d238ff944bacb478cbed5efcae784d7bf4f2ff80";
const ANVIL_PROPOSER: Address = address!("f39Fd6e51aad88F6F4ce6aB8827279cffFb92266");
const SAFE_API_KEY: &str = "forge-script-safe-test-key";

fn selector(sig: &str) -> [u8; 4] {
    keccak256(sig.as_bytes())[..4].try_into().unwrap()
}

fn encode_set_number(n: u64) -> Bytes {
    let mut data = Vec::with_capacity(36);
    data.extend_from_slice(&selector("setNumber(uint256)"));
    data.extend_from_slice(&U256::from(n).to_be_bytes::<32>());
    data.into()
}

const CONTRACTS_SOL: &str = r#"// SPDX-License-Identifier: MIT
pragma solidity ^0.8.20;

interface Vm {
    function startBroadcast() external;
    function stopBroadcast() external;
}

abstract contract ScriptBase {
    Vm internal constant vm = Vm(address(uint160(uint256(keccak256("hevm cheat code")))));
}

contract Counter {
    uint256 public count;

    function increment() external {
        count += 1;
    }

    function setNumber(uint256 n) external {
        count = n;
    }
}

contract MockSafe {
    bytes32 private constant DOMAIN_SEPARATOR_TYPEHASH =
        0x47e79534a245952e8b16893a336b85a3d9ea9fa8c573f3d803afb92a79469218;
    bytes32 private constant SAFE_TX_TYPEHASH =
        0xbb8310d486368db6bd6f849402fdd73ad53d316b5a4b2644ad6efe0f941286d8;

    uint256 public nonce;

    constructor(uint256 _nonce) {
        nonce = _nonce;
    }

    function domainSeparator() public view returns (bytes32) {
        return keccak256(abi.encode(DOMAIN_SEPARATOR_TYPEHASH, block.chainid, address(this)));
    }

    function getTransactionHash(
        address to,
        uint256 value,
        bytes calldata data,
        uint8 operation,
        uint256 safeTxGas,
        uint256 baseGas,
        uint256 gasPrice,
        address gasToken,
        address refundReceiver,
        uint256 _nonce
    ) external view returns (bytes32) {
        bytes32 safeTxHash = keccak256(
            abi.encode(
                SAFE_TX_TYPEHASH,
                to,
                value,
                keccak256(data),
                operation,
                safeTxGas,
                baseGas,
                gasPrice,
                gasToken,
                refundReceiver,
                _nonce
            )
        );
        return keccak256(abi.encodePacked(bytes1(0x19), bytes1(0x01), domainSeparator(), safeTxHash));
    }
}

contract MockMultiSendCallOnly {
    function multiSend(bytes memory) external payable {}
}
"#;

#[derive(Clone, Debug)]
struct RecordedRequest {
    method: Method,
    path: String,
    auth: Option<String>,
    body: Option<Value>,
}

#[derive(Clone)]
struct MockSafeServiceState {
    requests: Arc<Mutex<Vec<RecordedRequest>>>,
    queued_nonce: Option<u64>,
    post_error: Option<(StatusCode, String)>,
}

struct MockSafeService {
    endpoint: String,
    requests: Arc<Mutex<Vec<RecordedRequest>>>,
    task: JoinHandle<()>,
}

impl Drop for MockSafeService {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn spawn_mock_safe_service(
    queued_nonce: Option<u64>,
    post_error: Option<(StatusCode, String)>,
) -> MockSafeService {
    let requests = Arc::new(Mutex::new(Vec::new()));
    let state = MockSafeServiceState { requests: Arc::clone(&requests), queued_nonce, post_error };

    let router = Router::new()
        .fallback(
            |State(state): State<MockSafeServiceState>, req: Request<axum::body::Body>| async move {
                let method = req.method().clone();
                let path = req.uri().path().to_string();
                let auth = req
                    .headers()
                    .get("authorization")
                    .and_then(|v| v.to_str().ok())
                    .map(str::to_string);
                let bytes = to_bytes(req.into_body(), 1024 * 1024).await.unwrap_or_default();
                let body = if bytes.is_empty() {
                    None
                } else {
                    serde_json::from_slice::<Value>(&bytes).ok()
                };
                state.requests.lock().unwrap().push(RecordedRequest {
                    method: method.clone(),
                    path: path.clone(),
                    auth,
                    body,
                });

                if method == Method::GET {
                    let results = match state.queued_nonce {
                        Some(n) => json!([{ "nonce": n }]),
                        None => json!([]),
                    };
                    return Json(json!({ "results": results })).into_response();
                }

                if let Some((status, msg)) = &state.post_error {
                    return Response::builder()
                        .status(*status)
                        .body(axum::body::Body::from(msg.clone()))
                        .unwrap();
                }

                (StatusCode::CREATED, "").into_response()
            },
        )
        .with_state(state);

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());
    let task = tokio::spawn(async move {
        let _ = axum::serve(listener, router).await;
    });
    MockSafeService { endpoint, requests, task }
}

async fn deploy_contract(
    provider: &impl Provider<Ethereum>,
    from: Address,
    bytecode: Bytes,
) -> Address {
    let tx = TransactionRequest::default().from(from).with_deploy_code(bytecode);
    let receipt = provider.send_transaction(tx).await.unwrap().get_receipt().await.unwrap();
    receipt.contract_address.expect("deployed contract address")
}

fn read_artifact_bytecode(root: &Path, file: &str, contract: &str) -> Bytes {
    let path = root.join("out").join(file).join(format!("{contract}.json"));
    let json: Value = foundry_common::fs::read_json_file(&path).unwrap();
    let obj = json["bytecode"]["object"].as_str().unwrap();
    hex::decode(obj).unwrap().into()
}

fn latest_broadcast_sequence(root: &Path, script_file: &str) -> ScriptSequence<Ethereum> {
    let path = root.join("broadcast").join(script_file).join("31337").join("run-latest.json");
    foundry_common::fs::read_json_file(&path).unwrap()
}

#[forgetest]
async fn script_safe_propose_single_call(prj: _, cmd: _) {
    prj.add_source("Contracts.sol", CONTRACTS_SOL);
    prj.add_script(
        "SingleCall.s.sol",
        r#"// SPDX-License-Identifier: MIT
pragma solidity ^0.8.20;
import {Counter, ScriptBase} from "../src/Contracts.sol";

contract SingleCallScript is ScriptBase {
    function run(address counter) external {
        vm.startBroadcast();
        Counter(counter).increment();
        vm.stopBroadcast();
    }
}
"#,
    );

    cmd.args(["build"]).assert_success();

    let (_api, handle) = spawn(NodeConfig::test()).await;
    let provider = ProviderBuilder::new().connect_http(handle.http_endpoint().parse().unwrap());
    let deployer = handle.dev_wallets().next().unwrap().address();

    let counter_addr = deploy_contract(
        &provider,
        deployer,
        read_artifact_bytecode(prj.root(), "Contracts.sol", "Counter"),
    )
    .await;

    let mut safe_init = read_artifact_bytecode(prj.root(), "Contracts.sol", "MockSafe").to_vec();
    safe_init.extend_from_slice(&U256::from(3u64).to_be_bytes::<32>());
    let safe_addr = deploy_contract(&provider, deployer, safe_init.into()).await;

    let service = spawn_mock_safe_service(Some(4), None).await;

    let output = cmd
        .forge_fuse()
        .args([
            "script",
            "script/SingleCall.s.sol:SingleCallScript",
            "--sig",
            "run(address)",
            &counter_addr.to_string(),
            "--rpc-url",
            &handle.http_endpoint(),
            "--safe",
            &safe_addr.to_string(),
            "--safe-service-url",
            &service.endpoint,
            "--safe-api-key",
            SAFE_API_KEY,
            "--private-key",
            ANVIL_KEY,
            "--broadcast",
        ])
        .assert_success();

    let stdout = output.get_output().stdout_lossy();
    assert!(stdout.contains("Safe proposal submitted"), "stdout: {stdout}");
    assert_eq!(stdout.matches("Transactions saved to:").count(), 1, "stdout: {stdout}");
    assert_eq!(stdout.matches("Sensitive values saved to:").count(), 1, "stdout: {stdout}");

    // Nothing was sent onchain to Counter.
    let count_data = provider
        .call(
            TransactionRequest::default()
                .to(counter_addr)
                .input(Bytes::copy_from_slice(&selector("count()")).into()),
        )
        .await
        .unwrap();
    assert_eq!(U256::from_be_slice(&count_data), U256::ZERO);

    // Verify GET next_nonce and POST proposal requests.
    let requests = service.requests.lock().unwrap().clone();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[0].method, Method::GET);
    assert_eq!(requests[0].auth.as_deref(), Some("Bearer forge-script-safe-test-key"));

    let post = &requests[1];
    assert_eq!(post.method, Method::POST);
    assert!(post.path.ends_with(&format!(
        "/api/v2/safes/{}/multisig-transactions/",
        safe_addr.to_checksum(None)
    )));
    let body = post.body.as_ref().expect("POST body");
    assert_eq!(body["to"].as_str(), Some(counter_addr.to_checksum(None).as_str()));
    assert_eq!(body["operation"].as_u64(), Some(0));
    assert_eq!(body["nonce"].as_str(), Some("5"));
    assert_eq!(body["value"].as_str(), Some("0"));
    assert_eq!(body["data"].as_str(), Some(hex::encode_prefixed(selector("increment()")).as_str()));
    assert_eq!(body["sender"].as_str(), Some(ANVIL_PROPOSER.to_checksum(None).as_str()));

    // Verify Safe eth_sign signature (v = 31 or 32) recovers ANVIL_PROPOSER.
    let safe_tx_hash: B256 = body["contractTransactionHash"].as_str().unwrap().parse().unwrap();
    let sig_hex = body["signature"].as_str().unwrap();
    let mut sig_bytes = hex::decode(sig_hex).unwrap();
    assert_eq!(sig_bytes.len(), 65);
    assert!(matches!(sig_bytes[64], 31 | 32));
    sig_bytes[64] -= 4;
    let sig = Signature::from_raw(&sig_bytes).unwrap();
    assert_eq!(sig.recover_address_from_msg(safe_tx_hash.as_slice()).unwrap(), ANVIL_PROPOSER);

    // Verify broadcast artifact has safeProposal and no fake receipts/pending.
    let sequence = latest_broadcast_sequence(prj.root(), "SingleCall.s.sol");
    assert!(sequence.receipts.is_empty());
    assert!(sequence.pending.is_empty());
    let proposal = sequence.safe_proposal.expect("safe_proposal saved");
    assert_eq!(proposal.safe, safe_addr);
    assert_eq!(proposal.proposer, ANVIL_PROPOSER);
    assert_eq!(proposal.safe_tx_hash, safe_tx_hash);
    assert_eq!(proposal.nonce, "5");
    assert_eq!(proposal.to, counter_addr);
    assert_eq!(proposal.operation, 0);
}

#[forgetest]
async fn script_safe_propose_multisend_batch(prj: _, cmd: _) {
    prj.add_source("Contracts.sol", CONTRACTS_SOL);
    prj.add_script(
        "BatchCalls.s.sol",
        r#"// SPDX-License-Identifier: MIT
pragma solidity ^0.8.20;
import {Counter, ScriptBase} from "../src/Contracts.sol";

contract BatchCallsScript is ScriptBase {
    function run(address counter) external {
        vm.startBroadcast();
        Counter(counter).increment();
        Counter(counter).setNumber(42);
        vm.stopBroadcast();
    }
}
"#,
    );

    cmd.args(["build"]).assert_success();

    let (_api, handle) = spawn(NodeConfig::test()).await;
    let provider = ProviderBuilder::new().connect_http(handle.http_endpoint().parse().unwrap());
    let deployer = handle.dev_wallets().next().unwrap().address();

    let counter_addr = deploy_contract(
        &provider,
        deployer,
        read_artifact_bytecode(prj.root(), "Contracts.sol", "Counter"),
    )
    .await;
    let mut safe_init = read_artifact_bytecode(prj.root(), "Contracts.sol", "MockSafe").to_vec();
    safe_init.extend_from_slice(&U256::ZERO.to_be_bytes::<32>());
    let safe_addr = deploy_contract(&provider, deployer, safe_init.into()).await;
    let multisend_addr = deploy_contract(
        &provider,
        deployer,
        read_artifact_bytecode(prj.root(), "Contracts.sol", "MockMultiSendCallOnly"),
    )
    .await;

    let service = spawn_mock_safe_service(None, None).await;

    let output = cmd
        .forge_fuse()
        .args([
            "script",
            "script/BatchCalls.s.sol:BatchCallsScript",
            "--sig",
            "run(address)",
            &counter_addr.to_string(),
            "--rpc-url",
            &handle.http_endpoint(),
            "--safe",
            &safe_addr.to_string(),
            "--safe-service-url",
            &service.endpoint,
            "--safe-multisend",
            &multisend_addr.to_string(),
            "--safe-nonce",
            "9",
            "--safe-origin",
            "ci-deploy",
            "--private-key",
            ANVIL_KEY,
            "--broadcast",
        ])
        .arg("--json")
        .assert_success();

    let stdout = output.get_output().stdout_lossy();
    let lines: Vec<Value> = stdout
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| {
            serde_json::from_str(line)
                .unwrap_or_else(|err| panic!("invalid JSON line {line:?}: {err}"))
        })
        .collect();
    let saved: Vec<_> = lines.iter().filter(|line| line.get("sensitive").is_some()).collect();
    assert_eq!(saved.len(), 1, "stdout: {stdout}");
    let proposals: Vec<_> = lines.iter().filter(|line| line.get("safeTxHash").is_some()).collect();
    assert_eq!(proposals.len(), 1, "stdout: {stdout}");

    // Explicit --safe-nonce skips the GET next_nonce query, so only POST is sent.
    let requests = service.requests.lock().unwrap().clone();
    assert_eq!(requests.len(), 1);
    let body = requests[0].body.as_ref().expect("POST body");
    assert_eq!(body["to"].as_str(), Some(multisend_addr.to_checksum(None).as_str()));
    assert_eq!(body["operation"].as_u64(), Some(1));
    assert_eq!(body["value"].as_str(), Some("0"));
    assert_eq!(body["nonce"].as_str(), Some("9"));
    assert_eq!(body["origin"].as_str(), Some("ci-deploy"));

    let call_bytes: Bytes = body["data"].as_str().unwrap().parse().unwrap();
    let expected_call = encode_multisend_call(&[
        MultiSendTx {
            operation: SafeOperation::Call,
            to: counter_addr,
            value: U256::ZERO,
            data: Bytes::copy_from_slice(&selector("increment()")),
        },
        MultiSendTx {
            operation: SafeOperation::Call,
            to: counter_addr,
            value: U256::ZERO,
            data: encode_set_number(42),
        },
    ]);
    assert_eq!(call_bytes, expected_call);
    assert_eq!(&call_bytes[..4], &bytes!("8d80ff0a")[..]);

    let sequence = latest_broadcast_sequence(prj.root(), "BatchCalls.s.sol");
    assert!(sequence.receipts.is_empty());
    assert_eq!(sequence.safe_proposal.unwrap().operation, 1);
}

#[forgetest]
async fn script_safe_rejects_contract_creation(prj: _, cmd: _) {
    prj.add_source("Contracts.sol", CONTRACTS_SOL);
    prj.add_script(
        "Create.s.sol",
        r#"// SPDX-License-Identifier: MIT
pragma solidity ^0.8.20;
import {Counter, ScriptBase} from "../src/Contracts.sol";

contract CreateScript is ScriptBase {
    function run() external {
        vm.startBroadcast();
        new Counter();
        vm.stopBroadcast();
    }
}
"#,
    );

    cmd.args(["build"]).assert_success();

    let (_api, handle) = spawn(NodeConfig::test()).await;
    let provider = ProviderBuilder::new().connect_http(handle.http_endpoint().parse().unwrap());
    let deployer = handle.dev_wallets().next().unwrap().address();
    let mut safe_init = read_artifact_bytecode(prj.root(), "Contracts.sol", "MockSafe").to_vec();
    safe_init.extend_from_slice(&U256::ZERO.to_be_bytes::<32>());
    let safe_addr = deploy_contract(&provider, deployer, safe_init.into()).await;

    let service = spawn_mock_safe_service(None, None).await;

    let output = cmd
        .forge_fuse()
        .args([
            "script",
            "script/Create.s.sol:CreateScript",
            "--rpc-url",
            &handle.http_endpoint(),
            "--safe",
            &safe_addr.to_string(),
            "--safe-service-url",
            &service.endpoint,
            "--private-key",
            ANVIL_KEY,
            "--broadcast",
        ])
        .assert_failure();

    let stderr = output.get_output().stderr_lossy();
    assert!(stderr.contains("does not support contract creation yet"), "stderr: {stderr}");
    assert!(service.requests.lock().unwrap().is_empty());
}

#[forgetest]
async fn script_safe_surfaces_service_error(prj: _, cmd: _) {
    prj.add_source("Contracts.sol", CONTRACTS_SOL);
    prj.add_script(
        "SingleCall.s.sol",
        r#"// SPDX-License-Identifier: MIT
pragma solidity ^0.8.20;
import {Counter, ScriptBase} from "../src/Contracts.sol";

contract SingleCallScript is ScriptBase {
    function run(address counter) external {
        vm.startBroadcast();
        Counter(counter).increment();
        vm.stopBroadcast();
    }
}
"#,
    );

    cmd.args(["build"]).assert_success();

    let (_api, handle) = spawn(NodeConfig::test()).await;
    let provider = ProviderBuilder::new().connect_http(handle.http_endpoint().parse().unwrap());
    let deployer = handle.dev_wallets().next().unwrap().address();
    let counter_addr = deploy_contract(
        &provider,
        deployer,
        read_artifact_bytecode(prj.root(), "Contracts.sol", "Counter"),
    )
    .await;
    let mut safe_init = read_artifact_bytecode(prj.root(), "Contracts.sol", "MockSafe").to_vec();
    safe_init.extend_from_slice(&U256::ZERO.to_be_bytes::<32>());
    let safe_addr = deploy_contract(&provider, deployer, safe_init.into()).await;

    let service = spawn_mock_safe_service(
        None,
        Some((
            StatusCode::BAD_REQUEST,
            r#"{"nonFieldErrors":["Sender is not an owner or delegate"]}"#.to_string(),
        )),
    )
    .await;

    let output = cmd
        .forge_fuse()
        .args([
            "script",
            "script/SingleCall.s.sol:SingleCallScript",
            "--sig",
            "run(address)",
            &counter_addr.to_string(),
            "--rpc-url",
            &handle.http_endpoint(),
            "--safe",
            &safe_addr.to_string(),
            "--safe-service-url",
            &service.endpoint,
            "--private-key",
            ANVIL_KEY,
            "--broadcast",
        ])
        .assert_failure();

    let stderr = output.get_output().stderr_lossy();
    assert!(stderr.contains("Sender is not an owner or delegate"), "stderr: {stderr}");
}

#[forgetest]
async fn script_safe_ignores_safe_env_without_safe(prj: _, cmd: _) {
    prj.add_source("Contracts.sol", CONTRACTS_SOL);
    prj.add_script(
        "Normal.s.sol",
        r#"// SPDX-License-Identifier: MIT
pragma solidity ^0.8.20;
import {Counter, ScriptBase} from "../src/Contracts.sol";

contract NormalScript is ScriptBase {
    function run() external {
        vm.startBroadcast();
        new Counter();
        vm.stopBroadcast();
    }
}
"#,
    );

    let (_api, handle) = spawn(NodeConfig::test()).await;
    let sender = handle.dev_wallets().next().unwrap().address();
    let service = spawn_mock_safe_service(None, None).await;

    let cases: [&[(&str, &str)]; 3] = [
        &[("SAFE_API_KEY", SAFE_API_KEY)],
        &[("SAFE_TRANSACTION_SERVICE_URL", service.endpoint.as_str())],
        &[
            ("SAFE_API_KEY", SAFE_API_KEY),
            ("SAFE_TRANSACTION_SERVICE_URL", service.endpoint.as_str()),
        ],
    ];
    for case in cases {
        for (key, value) in case {
            cmd.env(key, value);
        }
        cmd.args([
            "script",
            "script/Normal.s.sol:NormalScript",
            "--rpc-url",
            &handle.http_endpoint(),
            "--private-key",
            ANVIL_KEY,
            "--broadcast",
        ])
        .assert_success();
        cmd.forge_fuse();
        cmd.unset_env("SAFE_API_KEY");
        cmd.unset_env("SAFE_TRANSACTION_SERVICE_URL");
    }

    // Normal scripts still send their transactions onchain and don't contact the Safe service.
    assert_eq!(handle.http_provider().get_transaction_count(sender).await.unwrap(), 3);
    assert!(service.requests.lock().unwrap().is_empty());
    let sequence = latest_broadcast_sequence(prj.root(), "Normal.s.sol");
    assert_eq!(sequence.receipts.len(), 1);
    assert!(sequence.safe_proposal.is_none());
}

#[forgetest]
fn script_safe_help_hides_api_key(cmd: _) {
    cmd.env("SAFE_API_KEY", SAFE_API_KEY);
    cmd.env("SAFE_TRANSACTION_SERVICE_URL", "http://127.0.0.1:1");
    let output = cmd.args(["script", "--help"]).assert_success();
    let stdout = output.get_output().stdout_lossy();
    assert!(stdout.contains("SAFE_API_KEY"), "stdout: {stdout}");
    assert!(!stdout.contains(SAFE_API_KEY), "help output leaked the Safe API key");
    assert!(!output.get_output().stderr_lossy().contains(SAFE_API_KEY));
}
