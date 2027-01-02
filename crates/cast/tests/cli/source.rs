//! CLI tests for source commands.

use super::*;
use alloy_primitives::{bytes, map::HashMap};
use axum::{Json, Router, extract::Query, routing::get};
use foundry_config::Config;
use foundry_test_utils::{
    TestCommand,
    rpc::{blockscout_api_key, spawn_rpc_proxy_canned_method, spawn_rpc_proxy_method_error},
};

#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;

// tests that `cast interface` excludes the constructor
// <https://github.com/alloy-rs/core/issues/555>
#[casttest]
fn interface_no_constructor(prj: _, cmd: _) {
    let interface = include_str!("../fixtures/interface.json");

    let path = prj.root().join("interface.json");
    fs::write(&path, interface).unwrap();
    // Call `cast find-block`
    cmd.arg("interface").arg(&path).assert_success().stdout_eq(str![[
        r#"// SPDX-License-Identifier: UNLICENSED
pragma solidity >=0.8.4 <0.10.0;

library IIntegrationManager {
    type SpendAssetsHandleType is uint8;
}

interface Interface {
    function getIntegrationManager() external view returns (address integrationManager_);
    function lend(address _vaultProxy, bytes memory, bytes memory _assetData) external;
    function parseAssetsForAction(address, bytes4 _selector, bytes memory _actionData)
        external
        view
        returns (
            IIntegrationManager.SpendAssetsHandleType spendAssetsHandleType_,
            address[] memory spendAssets_,
            uint256[] memory spendAssetAmounts_,
            address[] memory incomingAssets_,
            uint256[] memory minIncomingAssetAmounts_
        );
    function redeem(address _vaultProxy, bytes memory, bytes memory _assetData) external;
}

"#
    ]]);
}

#[casttest]
fn interface_reports_invalid_json(prj: _, cmd: _) {
    fs::write(prj.root().join("broken.json"), r#"{"abi": ["#).unwrap();

    cmd.args(["interface", "broken.json"]).assert_failure().stderr_eq(str![[r#"
Error: failed to parse json file: "broken.json": EOF while parsing a list at line 1 column 9

"#]]);
}

#[casttest]
fn interface_accepts_abi_without_json_extension(prj: _, cmd: _) {
    fs::write(prj.root().join("contract-abi"), "[]").unwrap();

    cmd.args(["interface", "contract-abi", "--name", "Extensionless"]).assert_success().stdout_eq(
        str![[r#"
// SPDX-License-Identifier: UNLICENSED
pragma solidity >=0.8.4 <0.10.0;

interface Extensionless {}

"#]],
    );
}

// tests that `cast interface --flatten` inlines inherited struct types into the interface
// <https://github.com/foundry-rs/foundry/issues/9960>
#[casttest]
fn interface_flatten(prj: _, cmd: _) {
    let interface = include_str!("../fixtures/interface_inherited_struct.json");

    let path = prj.root().join("interface_inherited_struct.json");
    fs::write(&path, interface).unwrap();

    // Without --flatten, a separate library is generated for the struct
    cmd.arg("interface").arg(&path).assert_success().stdout_eq(str![[
        r#"// SPDX-License-Identifier: UNLICENSED
pragma solidity >=0.8.4 <0.10.0;

library IBase {
    struct TestStruct {
        address asset;
    }
}

interface Interface {
    function test(IBase.TestStruct memory param) external;
}

"#
    ]]);

    // With --flatten, the struct is inlined into the interface
    cmd.cast_fuse().arg("interface").arg("--flatten").arg(&path).assert_success().stdout_eq(str![
        [r#"// SPDX-License-Identifier: UNLICENSED
pragma solidity >=0.8.4 <0.10.0;

interface Interface {
    // Types from `IBase`
    struct TestStruct {
        address asset;
    }

    function test(TestStruct memory param) external;
}

"#]
    ]);
}

#[casttest]
fn interface_with_function_pointer_in_struct(prj: _, cmd: _) {
    let abi = r#"[
        {
            "anonymous": false,
            "inputs": [
                {
                    "components": [
                        {"internalType": "uint256", "name": "id", "type": "uint256"},
                        {
                            "internalType": "function (uint256) external",
                            "name": "callback",
                            "type": "function"
                        }
                    ],
                    "indexed": false,
                    "internalType": "struct StructWithFunctionEvent.Action",
                    "name": "action",
                    "type": "tuple"
                }
            ],
            "name": "ActionLogged",
            "type": "event"
        }
    ]"#;
    let path = prj.root().join("function_event_abi.json");
    fs::write(&path, abi).unwrap();

    cmd.arg("interface")
        .arg(&path)
        .arg("--name")
        .arg("StructWithFunctionEvent")
        .assert_success()
        .stdout_eq(str![[r#"
// SPDX-License-Identifier: UNLICENSED
pragma solidity >=0.8.4 <0.10.0;

interface StructWithFunctionEvent {
    struct Action {
        uint256 id;
        function(uint256) external callback;
    }

    event ActionLogged(Action action);
}

"#]]);
}

#[casttest]
fn interface_local_contract_does_not_write_artifacts(prj: _, cmd: _) {
    foundry_test_utils::util::initialize(prj.root());
    prj.add_source(
        "InterfaceTarget",
        r#"
// SPDX-License-Identifier: UNLICENSED
pragma solidity ^0.8.13;

contract InterfaceTarget {
    event ValueSet(uint256 value);

    function setValue(uint256 value) external {
        emit ValueSet(value);
    }
}
    "#,
    );

    let source = prj.root().join("src/InterfaceTarget.sol");
    let artifact = prj.root().join("out/InterfaceTarget.sol/InterfaceTarget.json");
    let output =
        cmd.cast_fuse().arg("interface").arg(&source).assert_success().get_output().stdout_lossy();
    assert!(output.contains("interface InterfaceTarget"), "{output}");
    assert!(output.contains("event ValueSet(uint256 value);"), "{output}");
    assert!(!artifact.exists());

    fs::create_dir_all(artifact.parent().unwrap()).unwrap();
    fs::write(&artifact, b"sentinel").unwrap();

    cmd.cast_fuse().arg("interface").arg(&source).assert_success();
    let after = fs::read(&artifact).unwrap();
    assert_eq!(after, b"sentinel");
}

#[casttest]
fn interface_selects_contract_from_requested_source(prj: _, cmd: _) {
    prj.add_source("Base", "interface Token { function legacy() external; }");
    prj.add_source(
        "Derived",
        r#"
import {Token as BaseToken} from "./Base.sol";
interface Other {}
interface Token is BaseToken { function current() external; }
"#,
    );

    cmd.args(["interface", "src/Derived.sol:Token"]).assert_success().stdout_eq(str![[r#"
// SPDX-License-Identifier: UNLICENSED
pragma solidity >=0.8.4 <0.10.0;

interface Token {
    function current() external;
    function legacy() external;
}

"#]]);
}

// tests that fetches WETH interface from etherscan
// <https://etherscan.io/token/0xc02aaa39b223fe8d0a0e5c4f27ead9083c756cc2>
#[casttest]
fn flaky_fetch_weth_interface_from_etherscan(cmd: _) {
    cmd.args([
        "interface",
        "--etherscan-api-key",
        &next_etherscan_api_key(),
        "0xc02aaa39b223fe8d0a0e5c4f27ead9083c756cc2",
    ])
    .assert_success()
    .stdout_eq(str![[r#"
// SPDX-License-Identifier: UNLICENSED
pragma solidity >=0.8.4 <0.10.0;

interface WETH9 {
    event Approval(address indexed src, address indexed guy, uint256 wad);
    event Deposit(address indexed dst, uint256 wad);
    event Transfer(address indexed src, address indexed dst, uint256 wad);
    event Withdrawal(address indexed src, uint256 wad);

    fallback() external payable;

    function allowance(address, address) external view returns (uint256);
    function approve(address guy, uint256 wad) external returns (bool);
    function balanceOf(address) external view returns (uint256);
    function decimals() external view returns (uint8);
    function deposit() external payable;
    function name() external view returns (string memory);
    function symbol() external view returns (string memory);
    function totalSupply() external view returns (uint256);
    function transfer(address dst, uint256 wad) external returns (bool);
    function transferFrom(address src, address dst, uint256 wad) external returns (bool);
    function withdraw(uint256 wad) external;
}

"#]]);
}

#[casttest]
async fn creation_code_selects_contract_from_deployment(prj: _) {
    let (api, handle) = anvil::spawn(NodeConfig::test()).await;
    let sender = handle.dev_accounts().next().unwrap();
    api.anvil_set_nonce(sender, U256::ONE).await.unwrap();
    // The child returns a single STOP byte. The parent stores the child's four init code
    // bytes at the end of a word, then executes CREATE(0, 28, 4).
    let child_init = bytes!("60015ff3");
    let parent_init = bytes!("6360015ff35f526004601c5ff000");
    let receipt = handle
        .http_provider()
        .send_transaction(
            TransactionRequest::default()
                .from(sender)
                .with_deploy_code(parent_init.clone())
                .gas_limit(1_000_000)
                .into(),
        )
        .await
        .unwrap()
        .get_receipt()
        .await
        .unwrap();
    let parent = receipt.contract_address().unwrap();
    let child = parent.create(1);
    assert_eq!(handle.http_provider().get_code_at(child).await.unwrap(), bytes!("00"));
    let tx_hash = receipt.transaction_hash();

    // The explorer returns the same deployment transaction for both addresses.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/api", listener.local_addr().unwrap());
    let indexed =
        HashMap::<_, _>::from_iter([(parent, parent_init.clone()), (child, child_init.clone())]);
    let app = Router::new().route(
        "/api",
        get(move |Query(query): Query<HashMap<String, String>>| {
            assert_eq!(query["action"], "getcontractcreation");
            assert_eq!(query["module"], "contract");
            let address = query["contractaddresses"].parse::<Address>().unwrap();
            let mut record = json!({
                "contractAddress": address, "contractCreator": sender, "txHash": tx_hash,
            });
            if query.contains_key("indexed") {
                record["creationBytecode"] = json!(indexed[&address]);
            } else if address == child {
                record["creationBytecode"] = json!("0x");
            }
            async move { Json(json!({ "status": "1", "message": "OK", "result": [record] })) }
        }),
    );
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    fs::write(
        prj.config(),
        format!("[etherscan]\nlocal = {{ key = 'test', chain = 31337, url = '{url}' }}\n"),
    )
    .unwrap();

    let endpoint = handle.http_endpoint();
    // A deposit to a factory skips the receipt. A creation deposit can fall back to its trace.
    let receipt_method = "eth_getTransactionReceipt";
    let no_receipt = spawn_rpc_proxy_method_error(
        endpoint.clone(),
        receipt_method,
        -32000,
        "receipt unavailable",
    )
    .await;
    let mut deposit = json!({
        "type": "0x7e", "sourceHash": B256::ZERO, "hash": tx_hash, "from": sender,
        "to": null, "nonce": "0x1", "input": parent_init,
    });
    for (to, expected_receipts) in [(Some(parent), 0), (None, 1)] {
        let mut tx = deposit.clone();
        tx["to"] = json!(to);
        let (rpc, _) =
            spawn_rpc_proxy_canned_method(no_receipt.clone(), "eth_getTransactionByHash", tx).await;
        let (rpc, receipts) = spawn_rpc_proxy_recording_method(rpc, receipt_method).await;
        prj.cast_command()
            .args(["creation-code", &child.to_string(), "--rpc-url", &rpc])
            .assert_success()
            .stdout_eq(format!("{child_init}\n"));
        assert_eq!(receipts.lock().unwrap().len(), expected_receipts);
    }

    let (pruned, _) =
        spawn_rpc_proxy_canned_method(endpoint.clone(), "eth_getTransactionReceipt", json!(null))
            .await;
    let untraced =
        spawn_rpc_proxy_method_not_found_before(pruned, "trace_transaction", usize::MAX).await;
    let (direct_deposit, _) = spawn_rpc_proxy_canned_method(
        untraced.clone(),
        "eth_getTransactionByHash",
        deposit.clone(),
    )
    .await;
    // Without the stored receipt op-geth reports zero and omits depositReceiptVersion.
    deposit["nonce"] = json!("0x0");
    let (pruned_deposit, _) =
        spawn_rpc_proxy_canned_method(untraced.clone(), "eth_getTransactionByHash", deposit).await;
    for (address, init, rpc) in [
        (parent, &parent_init, direct_deposit),
        (parent, &parent_init, untraced),
        (child, &child_init, endpoint),
    ] {
        prj.cast_command()
            .args(["creation-code", &address.to_string(), "--rpc-url", &rpc])
            .assert_success()
            .stdout_eq(format!("{init}\n"));
    }
    // With no address-specific bytecode or trace, the parent input cannot identify the child.
    prj.cast_command()
        .args(["creation-code", &child.to_string(), "--rpc-url", &pruned_deposit])
        .assert_failure()
        .stdout_eq("")
        .stderr_eq(format!(
            "Error: Could not fetch traces for transaction {tx_hash}: server returned an error response: error code -32601: method not found\n"
        ));

    fs::write(
        prj.config(),
        format!(
            "[etherscan]\nlocal = {{ key = 'test', chain = 31337, url = '{url}?indexed=1' }}\n"
        ),
    )
    .unwrap();
    for (address, init) in [(parent, parent_init), (child, child_init)] {
        prj.cast_command()
            .args(["creation-code", &address.to_string(), "--rpc-url", &pruned_deposit])
            .assert_success()
            .stdout_eq(format!("{init}\n"));
    }
    server.abort();
}

// tests that fetches a sample contract creation code
// <https://etherscan.io/address/0x0923cad07f06b2d0e5e49e63b8b35738d4156b95>
#[casttest]
fn flaky_fetch_creation_code_from_etherscan(cmd: _) {
    let eth_rpc_url = next_http_rpc_endpoint();
    cmd.args([
        "creation-code",
        "--etherscan-api-key",
        &next_etherscan_api_key(),
        "0x0923cad07f06b2d0e5e49e63b8b35738d4156b95",
        "--rpc-url",
        eth_rpc_url.as_str(),
    ])
    .assert_success()
    .stdout_eq(str![[r#"
0x60566050600b82828239805160001a6073146043577f4e487b7100000000000000000000000000000000000000000000000000000000600052600060045260246000fd5b30600052607381538281f3fe73000000000000000000000000000000000000000030146080604052600080fdfea264697066735822122074c61e8e4eefd410ca92eec26e8112ec6e831d0a4bf35718fdd78b45d68220d064736f6c63430008070033

"#]]);
}

// tests that fetches a sample contract creation args bytes
// <https://etherscan.io/address/0x0923cad07f06b2d0e5e49e63b8b35738d4156b95>
#[casttest]
fn flaky_fetch_creation_code_only_args_from_etherscan(cmd: _) {
    let eth_rpc_url = next_http_rpc_endpoint();
    cmd.args([
        "creation-code",
        "--etherscan-api-key",
        &next_etherscan_api_key(),
        "0x6982508145454ce325ddbe47a25d4ec3d2311933",
        "--rpc-url",
        eth_rpc_url.as_str(),
        "--only-args",
    ])
    .assert_success()
    .stdout_eq(str![[r#"
0x00000000000000000000000000000000000014bddab3e51a57cff87a50000000

"#]]);
}

// tests that displays a sample contract creation args
// <https://etherscan.io/address/0x0923cad07f06b2d0e5e49e63b8b35738d4156b95>
#[casttest]
fn flaky_fetch_constructor_args_from_etherscan(cmd: _) {
    let eth_rpc_url = next_http_rpc_endpoint();
    cmd.args([
        "constructor-args",
        "--etherscan-api-key",
        &next_etherscan_api_key(),
        "0x6982508145454ce325ddbe47a25d4ec3d2311933",
        "--rpc-url",
        eth_rpc_url.as_str(),
    ])
    .assert_success()
    .stdout_eq(str![[r#"
0x00000000000000000000000000000000000014bddab3e51a57cff87a50000000 → Uint(420690000000000000000000000000000, 256)

"#]]);
}

// tests that displays a sample contract artifact
// <https://etherscan.io/address/0x0923cad07f06b2d0e5e49e63b8b35738d4156b95>
#[casttest]
fn flaky_fetch_artifact_from_etherscan(cmd: _) {
    let eth_rpc_url = next_http_rpc_endpoint();
    cmd.args([
        "artifact",
        "--etherscan-api-key",
        &next_etherscan_api_key(),
        "0x0923cad07f06b2d0e5e49e63b8b35738d4156b95",
        "--rpc-url",
        eth_rpc_url.as_str(),
    ])
    .assert_success()
    .stdout_eq(str![[r#"{
  "abi": [],
  "bytecode": {
    "object": "0x60566050600b82828239805160001a6073146043577f4e487b7100000000000000000000000000000000000000000000000000000000600052600060045260246000fd5b30600052607381538281f3fe73000000000000000000000000000000000000000030146080604052600080fdfea264697066735822122074c61e8e4eefd410ca92eec26e8112ec6e831d0a4bf35718fdd78b45d68220d064736f6c63430008070033"
  }
}

"#]]);
}

// <https://github.com/foundry-rs/foundry/issues/4776>
#[casttest]
fn flaky_fetch_src_blockscout(cmd: _) {
    let url = "https://api.blockscout.com/1/api";

    let weth = address!("0xC02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2");

    cmd.args([
        "source",
        &weth.to_string(),
        "--chain-id",
        "1",
        "--explorer-api-url",
        url,
        "--etherscan-api-key",
        &blockscout_api_key(),
        "--flatten",
    ])
    .assert_success()
    .stdout_eq(str![[r#"
...
contract WETH9 {
    string public name     = "Wrapped Ether";
    string public symbol   = "WETH";
    uint8  public decimals = 18;
..."#]]);
}

#[casttest]
fn flaky_fetch_src_default(cmd: _) {
    let weth = address!("0xC02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2");
    let etherscan_api_key = next_etherscan_api_key();

    cmd.args(["source", &weth.to_string(), "--flatten", "--etherscan-api-key", &etherscan_api_key])
        .assert_success()
        .stdout_eq(str![[r#"
...
contract WETH9 {
    string public name     = "Wrapped Ether";
    string public symbol   = "WETH";
    uint8  public decimals = 18;
..."#]]);
}

#[casttest]
async fn source_plain_and_directory(prj: _, cmd: _) {
    let source = "pragma solidity ^0.8.0; contract Example {}";
    let response = json!({
        "status": "1", "message": "OK", "result": [{
            "SourceCode": source, "ABI": "[]", "ContractName": "Example",
            "CompilerVersion": "v0.8.30+commit.73712a01", "OptimizationUsed": "0",
            "Runs": "200", "EVMVersion": "Default", "Proxy": "0"
        }]
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let app = Router::new().route(
        "/api",
        get(move || {
            let response = response.clone();
            async move { Json(response) }
        }),
    );
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    cmd.args([
        "source",
        "0x0000000000000000000000000000000000000001",
        "--explorer-api-url",
        &format!("{url}/api"),
        "--explorer-url",
        &url,
    ])
    .assert_success()
    .stdout_eq(format!("{source}\n"));

    let directory = prj.root().join("sources");
    cmd.arg("-d").arg(&directory).assert_empty_stdout();
    let parent = directory.join("Example");
    let file = parent.join("Contract.sol");
    assert_eq!(fs::read_to_string(&file).unwrap(), source);
    #[cfg(unix)]
    fs::set_permissions(&parent, fs::Permissions::from_mode(0o555)).unwrap();
    cmd.assert_success().stdout_eq("").stderr_eq("");

    let edited = "// local edits\n";
    fs::write(&file, edited).unwrap();
    cmd.assert_failure().stdout_eq("").stderr_eq(
        format!(
            "Error: {} differs from the verified source; pass --overwrite to replace it\n",
            file.display()
        )
        .raw(),
    );
    assert_eq!(fs::read_to_string(&file).unwrap(), edited);
    cmd.arg("--overwrite").assert_empty_stdout();
    #[cfg(unix)]
    fs::set_permissions(&parent, fs::Permissions::from_mode(0o755)).unwrap();
    assert_eq!(fs::read_to_string(file).unwrap(), source);
    server.abort();
}

// Explorer replies must have a non-hidden contract root and nonempty sanitized source paths
// before they can be expanded or used as a project source root.
#[casttest]
async fn source_directory_rejects_unsafe_contract_names(prj: _, cmd: _) {
    let directory = prj.root().join("sources");
    fs::create_dir_all(&directory).unwrap();
    let sentinel = directory.join("foundry.toml");
    let sentinel_contents = "[profile.default]\nffi = false\n";
    fs::write(&sentinel, sentinel_contents).unwrap();
    let external = prj.root().join("external");
    let source = "[profile.default]\nffi = true\n";
    let source_code = json!({ "foundry.toml": { "content": source } });

    // Full name boundaries are covered in core; exercise each CLI validation entry point:
    // `-d` writes the source tree, and `--flatten` uses it as the project source root.
    for (contract_name, source_code, flatten, expected_error) in [
        (
            "",
            source_code.clone(),
            false,
            "Error: invalid contract name from explorer: \"\"\n".to_string(),
        ),
        (
            external.to_str().unwrap(),
            source_code,
            true,
            format!(
                "Error: invalid contract name from explorer: {:?}\n",
                external.to_str().unwrap()
            ),
        ),
        (
            "foundry.toml",
            json!({ "": { "content": source } }),
            false,
            format!(
                "Error: invalid source path from explorer: {:?}\n",
                Path::new("foundry.toml").join("")
            ),
        ),
    ] {
        let response = json!({
            "status": "1", "message": "OK", "result": [{
                "SourceCode": source_code,
                "ABI": "[]", "ContractName": contract_name,
                "CompilerVersion": "v0.8.30+commit.73712a01", "OptimizationUsed": "0",
                "Runs": "200", "EVMVersion": "Default", "Proxy": "0"
            }]
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let app = Router::new().route(
            "/api",
            get(move || {
                let response = response.clone();
                async move { Json(response) }
            }),
        );
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let command = cmd.cast_fuse().args([
            "source",
            "0x0000000000000000000000000000000000000001",
            "--explorer-api-url",
            &format!("{url}/api"),
            "--explorer-url",
            &url,
            "-d",
        ]);
        if flatten {
            command.arg(&sentinel).arg("--flatten");
        } else {
            command.arg(&directory);
        }
        command.assert_failure().stdout_eq("").stderr_eq(expected_error.raw());
        assert_eq!(fs::read_to_string(&sentinel).unwrap(), sentinel_contents);
        assert!(!external.exists());
        server.abort();
    }
}

// Tests that proxy interfaces include the implementation and remain valid Solidity.
#[casttest]
async fn interface_follows_etherscan_proxy_implementation(prj: _, cmd: _) {
    let orphan_proxy = Address::random();
    let unverified = Address::random();
    let malformed_proxy = Address::random();
    let malformed = Address::random();
    let collision_proxy = Address::random();
    let collision_impl = Address::random();

    let metadata = |name: &str, abi: &serde_json::Value, implementation: Option<Address>| {
        json!({
            "status": "1", "message": "OK", "result": [{
                "SourceCode": "", "ABI": abi.to_string(), "ContractName": name,
                "CompilerVersion": "v0.8.30+commit.73712a01", "OptimizationUsed": "0",
                "Runs": "200", "EVMVersion": "Default",
                "Proxy": if implementation.is_some() { "1" } else { "0" },
                "Implementation": implementation.map(|address| address.to_string()).unwrap_or_default(),
            }]
        })
    };
    let proxy_abi = json!([
        {"type": "function", "name": "implementation", "inputs": [], "outputs": [{"name": "", "type": "address"}], "stateMutability": "view"},
        {"type": "event", "name": "Upgraded", "inputs": [{"name": "implementation", "type": "address", "indexed": true}], "anonymous": false},
        {"type": "fallback", "stateMutability": "payable"}
    ]);
    let mut malformed_metadata = metadata("Malformed", &json!([]), None);
    malformed_metadata["result"][0]["ABI"] = json!("invalid JSON");
    let shared = json!({
        "name": "value", "type": "tuple", "internalType": "struct Shared.Data",
        "components": [{"name": "amount", "type": "uint256", "internalType": "uint256"}]
    });
    let nested = json!({
        "name": "result", "type": "tuple", "internalType": "struct Token.State",
        "components": [shared.clone()]
    });
    let mut event_param = shared.clone();
    event_param["indexed"] = json!(false);
    let collision_abi = json!([
        {"type": "function", "name": "consume", "inputs": [shared.clone()], "outputs": [nested], "stateMutability": "view"},
        {"type": "function", "name": "Token_1", "inputs": [], "outputs": [], "stateMutability": "nonpayable"},
        {"type": "event", "name": "Changed", "inputs": [event_param], "anonymous": false},
        {"type": "error", "name": "Invalid", "inputs": [shared.clone()]},
        {"type": "error", "name": "Invalid", "inputs": [shared]}
    ]);
    let mut implementation_abi = collision_abi.clone();
    implementation_abi.as_array_mut().unwrap().push(json!({
        "type": "function", "name": "totalSupply", "inputs": [],
        "outputs": [{"name": "", "type": "uint256"}], "stateMutability": "view"
    }));
    let responses = HashMap::from([
        (orphan_proxy, metadata("OrphanProxy", &proxy_abi, Some(unverified))),
        (malformed_proxy, metadata("MalformedProxy", &proxy_abi, Some(malformed))),
        (malformed, malformed_metadata),
        (collision_proxy, metadata("Token", &collision_abi, Some(collision_impl))),
        (collision_impl, metadata("Token", &implementation_abi, None)),
    ]);
    let not_verified =
        json!({"status": "0", "message": "NOTOK", "result": "Contract source code not verified"});

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let app = Router::new().route(
        "/api",
        get(move |Query(query): Query<HashMap<String, String>>| {
            let address = query["address"].parse::<Address>().unwrap();
            let response = responses.get(&address).cloned().unwrap_or_else(|| not_verified.clone());
            async move { Json(response) }
        }),
    );
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    fs::write(
        prj.root().join("foundry.toml"),
        format!(
            r#"[profile.default]
etherscan_api_key = "local"
eth_rpc_no_proxy = true

[etherscan]
local = {{ key = "test", url = "{url}/api" }}
"#
        ),
    )
    .unwrap();

    let proxy_interface = r#"// SPDX-License-Identifier: UNLICENSED
pragma solidity >=0.8.4 <0.10.0;

interface {name} {
    event Upgraded(address indexed implementation);

    fallback() external payable;

    function implementation() external view returns (address);
}
"#;
    let following = |proxy: Address, implementation: Address| {
        format!("Contract at {proxy} is a proxy, fetching implementation at {implementation}...\n")
    };
    let scenarios = [
        // An invalid implementation ABI only costs its own interface.
        (
            malformed_proxy,
            proxy_interface.replace("{name}", "MalformedProxy"),
            format!(
                "{}Warning: Could not fetch implementation ABI: Failed to deserialize content: expected value at line 1 column 1\ninvalid JSON\n",
                following(malformed_proxy, malformed)
            ),
        ),
        // An unverified implementation only costs its own interface.
        (
            orphan_proxy,
            proxy_interface.replace("{name}", "OrphanProxy"),
            format!(
                "{}Warning: Could not fetch implementation ABI: Contract source code not verified: {unverified}\n",
                following(orphan_proxy, unverified)
            ),
        ),
    ];
    let compile = |source: &str| {
        prj.add_source("Generated.sol", source);
        let compiled = Config::load_with_root(prj.root())
            .unwrap()
            .sanitized()
            .project()
            .unwrap()
            .compile()
            .unwrap();
        assert!(!compiled.has_compiler_errors(), "{compiled}");
    };
    let prepare = |cmd: &mut TestCommand| {
        cmd.cast_fuse().current_dir(prj.root());
        for var in ["CHAIN", "ETHERSCAN_API_KEY", "FOUNDRY_CONFIG", "FOUNDRY_ETHERSCAN_API_KEY"] {
            cmd.unset_env(var);
        }
    };
    for (target, stdout, stderr) in scenarios {
        prepare(&mut cmd);
        cmd.args(["interface", &target.to_string()])
            .assert_success()
            .stdout_eq(stdout)
            .stderr_eq(stderr);
    }
    prepare(&mut cmd);
    let output = cmd
        .args(["interface", &collision_proxy.to_string()])
        .assert_success()
        .stderr_eq(following(collision_proxy, collision_impl))
        .stdout_eq(str![[r#"
// SPDX-License-Identifier: UNLICENSED
pragma solidity >=0.8.4 <0.10.0;

library Shared {
    struct Data {
        uint256 amount;
    }
}

interface Token {
    struct State {
        Shared.Data value;
    }

    error Invalid(Shared.Data value);

    event Changed(Shared.Data value);

    function Token_1() external;
    function consume(Shared.Data memory value) external view returns (State memory result);
}

library Shared_1 {
    struct Data {
        uint256 amount;
    }
}

interface Token_2 {
    struct State {
        Shared_1.Data value;
    }

    error Invalid(Shared_1.Data value);

    event Changed(Shared_1.Data value);

    function Token_1() external;
    function consume(Shared_1.Data memory value) external view returns (State memory result);
    function totalSupply() external view returns (uint256);
}

"#]])
        .get_output()
        .stdout_lossy();
    compile(&output);

    prepare(&mut cmd);
    let output = cmd
        .args(["interface", &collision_proxy.to_string(), "--flatten"])
        .assert_success()
        .stderr_eq(following(collision_proxy, collision_impl))
        .stdout_eq(str![[r#"
// SPDX-License-Identifier: UNLICENSED
pragma solidity >=0.8.4 <0.10.0;

interface Token {
    // Types from `Shared`
    struct Data {
        uint256 amount;
    }

    struct State {
        Data value;
    }

    error Invalid(Data value);

    event Changed(Data value);

    function Token_1() external;
    function consume(Data memory value) external view returns (State memory result);
}

interface Token_2 {
    // Types from `Shared`
    struct Data {
        uint256 amount;
    }

    struct State {
        Data value;
    }

    error Invalid(Data value);

    event Changed(Data value);

    function Token_1() external;
    function consume(Data memory value) external view returns (State memory result);
    function totalSupply() external view returns (uint256);
}

"#]])
        .get_output()
        .stdout_lossy();
    compile(&output);

    // Solidity-only renaming must preserve the explorer's original JSON ABI.
    prepare(&mut cmd);
    cmd.args(["interface", &collision_proxy.to_string(), "--json"]).assert_json_stdout(
        json!({
            "schema_version": 1, "success": true,
            "data": [collision_abi, implementation_abi], "errors": [], "warnings": []
        })
        .to_string(),
    );
    server.abort();
}
