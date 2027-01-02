//! CLI tests for estimate commands.

use super::*;
use alloy_primitives::bytes;

// tests that `cast estimate` is working correctly.
#[casttest]
fn estimate_function_gas(cmd: _) {
    let eth_rpc_url = next_http_rpc_endpoint();

    // ensure we get a positive non-error value for gas estimate
    let output: u32 = cmd
        .args([
            "estimate",
            "0xd8dA6BF26964aF9D7eEd9e03E53415D37aA96045", // vitalik.eth
            "--value",
            "100",
            "deposit()",
            "--rpc-url",
            eth_rpc_url.as_str(),
        ])
        .assert_success()
        .get_output()
        .stdout_lossy()
        .trim()
        .parse()
        .unwrap();
    assert!(output.ge(&0));
}

// tests that `cast estimate --cost` is working correctly.
#[casttest]
fn estimate_function_cost(cmd: _) {
    let eth_rpc_url = next_http_rpc_endpoint();

    // ensure we get a positive non-error value for cost estimate
    let output: f64 = cmd
        .args([
            "estimate",
            "0xd8dA6BF26964aF9D7eEd9e03E53415D37aA96045", // vitalik.eth
            "--value",
            "100",
            "deposit()",
            "--rpc-url",
            eth_rpc_url.as_str(),
            "--cost",
        ])
        .assert_success()
        .get_output()
        .stdout_lossy()
        .trim()
        .parse()
        .unwrap();
    assert!(output > 0f64);
}

// tests that `cast estimate --create` is working correctly.
#[casttest]
fn estimate_contract_deploy_gas(cmd: _) {
    let eth_rpc_url = next_http_rpc_endpoint();
    // sample contract code bytecode. Wouldn't run but is valid bytecode that the estimate method
    // accepts and could be deployed.
    let output = cmd
        .args([
            "estimate",
            "--rpc-url",
            eth_rpc_url.as_str(),
            "--create",
            "0000",
            "ERC20(uint256,string,string)",
            "100",
            "Test",
            "TST",
        ])
        .assert_success()
        .get_output()
        .stdout_lossy();

    // ensure we get a positive non-error value for gas estimate
    let output: u32 = output.trim().parse().unwrap();
    assert!(output > 0);
}

#[casttest]
fn estimate_eip7702_auth_disclosure_declined(prj: _, cmd: _) {
    prj.update_config(|config| config.chain = Some(31337.into()));

    cmd.args([
        "estimate",
        "0x3C44CdDdB6a900fa2b585dd299e03d12FA4293BC",
        "--auth",
        "0x70997970C51812dc3A010C7d01b50e0d17dc79C8",
        "--private-key",
        "0xac0974bec39a17e36ba4a6b4d238ff944bacb478cbed5efcae784d7bf4f2ff80",
        "--rpc-url",
        "http://127.0.0.1:1",
    ])
    .stdin("n\n")
    .assert_success()
    .stdout_eq(str![""])
    .stderr_eq(format!("{EIP7702_PROMPT}Aborted.\n"));
}

#[casttest]
fn estimate_eip7702_auth_disclosure_requires_signer(prj: _, cmd: _) {
    prj.update_config(|config| config.chain = Some(31337.into()));

    cmd.args([
        "estimate",
        "0xf39Fd6e51aad88F6F4ce6aB8827279cffFb92266",
        "--auth",
        "0x70997970C51812dc3A010C7d01b50e0d17dc79C8",
        "--from",
        "0xf39Fd6e51aad88F6F4ce6aB8827279cffFb92266",
        "--nonce",
        "0",
        "--rpc-url",
        "http://127.0.0.1:1",
    ])
    .assert_failure()
    .stdout_eq(str![""])
    .stderr_eq(str![[r#"
Error: No signer available to sign authorization. Provide a pre-signed authorization (hex-encoded) instead.

"#]]);
}

#[casttest]
async fn estimate_eip7702_auth_disclosure_accepted_and_forced(cmd: _) {
    let (api, handle) =
        anvil::spawn(NodeConfig::test().with_hardfork(Some(EthereumHardfork::Prague.into()))).await;
    let endpoint = handle.http_endpoint();
    api.anvil_set_code(
        address!("0x70997970C51812dc3A010C7d01b50e0d17dc79C8"),
        bytes!("0x602a5f5260205ff3"),
    )
    .await
    .unwrap();
    let args = [
        "estimate",
        "0xf39Fd6e51aad88F6F4ce6aB8827279cffFb92266",
        "--auth",
        "0x70997970C51812dc3A010C7d01b50e0d17dc79C8",
        "--private-key",
        "0xac0974bec39a17e36ba4a6b4d238ff944bacb478cbed5efcae784d7bf4f2ff80",
        "--rpc-url",
        &endpoint,
    ];

    let output = cmd
        .args(args)
        .arg("--json")
        .stdin("y\n")
        .assert_success()
        .stderr_eq(EIP7702_PROMPT)
        .get_output()
        .stdout_lossy();
    let output: serde_json::Value = serde_json::from_str(&output).unwrap();
    assert!(output["data"].as_u64().unwrap() > 21_000);

    let output = cmd
        .cast_fuse()
        .args(args)
        .arg("--force")
        .assert_success()
        .stderr_eq(str![""])
        .get_output()
        .stdout_lossy();
    assert!(output.trim().parse::<u64>().unwrap() > 21_000);

    let output = cmd
        .cast_fuse()
        .args(args)
        .args(["--quiet", "--force"])
        .assert_success()
        .stderr_eq(str![""])
        .get_output()
        .stdout_lossy();
    assert!(output.trim().parse::<u64>().unwrap() > 21_000);
}

// <https://basescan.org/block/30558838>
#[casttest]
fn flaky_estimate_base_da(cmd: _) {
    cmd.args(["da-estimate", "30558838", "-r", next_rpc_endpoint(NamedChain::Base).as_str()])
        .assert_success()
        .stdout_eq(str![[r#"
52916546100

"#]])
        .stderr_eq(str![[r#"
Estimated data availability size for block 30558838 with 225 transactions:

"#]]);
}

// Test that cast estimate --create works correctly with constructor arguments
// <https://github.com/foundry-rs/foundry/issues/10947>
#[casttest]
fn cast_estimate_create_with_constructor_args(prj: _, cmd: _) {
    let eth_rpc_url = next_http_rpc_endpoint();

    // Add a simple contract with constructor arguments
    prj.add_source(
        "EstimateContract",
        r#"
contract EstimateContract {
    uint256 public value;
    string public name;

    constructor(uint256 _value, string memory _name) {
        value = _value;
        name = _name;
    }
}
"#,
    );

    // Compile to get bytecode
    cmd.forge_fuse().args(["build"]).assert_success();

    // Get the compiled bytecode
    let bytecode_path = prj.root().join("out/EstimateContract.sol/EstimateContract.json");
    let contract_json = std::fs::read_to_string(bytecode_path).unwrap();
    let contract_data: serde_json::Value = serde_json::from_str(&contract_json).unwrap();
    let bytecode = contract_data["bytecode"]["object"].as_str().unwrap();

    let output = cmd
        .cast_fuse()
        .args([
            "estimate",
            "--rpc-url",
            eth_rpc_url.as_str(),
            "--create",
            bytecode,
            "constructor(uint256,string)",
            "100",
            "TestContract",
        ])
        .assert_success()
        .get_output()
        .stdout_lossy();

    // Parse the gas estimate
    let gas_estimate = output.trim().parse::<u64>().expect("Failed to parse gas estimate");

    // Gas estimate should be positive and reasonable for contract deployment
    assert!(gas_estimate > 50000, "Gas estimate too low for contract deployment");
    assert!(gas_estimate < 5000000, "Gas estimate unreasonably high");
}

// Tests for negative number argument parsing
// Ensures that negative numbers in function arguments are properly parsed
// instead of being treated as command flags

// Test cast estimate with negative numbers
#[casttest]
fn cast_estimate_negative_numbers(cmd: _) {
    let rpc = next_rpc_endpoint(NamedChain::Sepolia);
    cmd.args([
        "estimate",
        "0xBbBbBbBbBbBbBbBbBbBbBbBbBbBbBbBbBbBbBbBb",
        "rebalance(int64)",
        "-8888",
        "--rpc-url",
        rpc.as_str(),
    ])
    .assert_success();
}

#[cfg(any(feature = "base", feature = "optimism"))]
#[casttest]
fn cast_da_estimate_honors_config_and_cli_override(prj: _, cmd: _) {
    prj.update_config(|config| {
        config.networks = foundry_evm_networks::NetworkConfigs::with_tempo();
    });
    cmd.args(["da-estimate", "latest", "--rpc-url", "http://127.0.0.1:1"])
        .assert_failure()
        .stdout_eq(str![""])
        .stderr_eq(str![[r#"
Error: DA estimation is not supported for Tempo: EIP-4844 blob transactions are not available on this network

"#]]);
    cmd.cast_fuse().current_dir(prj.root())
        .args(["da-estimate", "latest", "--network", "ethereum", "--rpc-url", "http://127.0.0.1:1", "--curl"])
        .assert_success()
        .stdout_eq(str![[r#"
curl -X POST -H 'Content-Type: application/json' --data-raw '{"method":"eth_getBlockByNumber","params":["latest",true],"id":0,"jsonrpc":"2.0"}' 'http://127.0.0.1:1/'

"#]])
        .stderr_eq(str![""]);
}

// An access key estimate sends its authorizations to the RPC too, so declining stops it first.
#[casttest]
fn estimate_access_key_eip7702_auth_disclosure_declined(prj: _, cmd: _) {
    prj.update_config(|config| config.chain = Some(31337.into()));

    let authorization = super::keychain::signed_eip7702_authorization();
    cmd.args([
        "estimate",
        "0x3C44CdDdB6a900fa2b585dd299e03d12FA4293BC",
        "--auth",
        &authorization,
        "--tempo.access-key",
        "0x59c6995e998f97a5a0044966f0945389dc9e86dae88c7a8412f4603b6b78690d",
        "--tempo.root-account",
        "0xf39Fd6e51aad88F6F4ce6aB8827279cffFb92266",
        "--rpc-url",
        "http://127.0.0.1:1",
    ])
    .stdin("n\n")
    .assert_success()
    .stdout_eq(str![""])
    .stderr_eq(format!("{EIP7702_PROMPT}Aborted.\n"));
}

// `--curl` prints the estimate request of a sponsored transaction, not a sponsor lookup.
#[casttest]
fn estimate_sponsored_curl_prints_estimate(prj: _, cmd: _) {
    prj.update_config(|config| config.chain = Some(4217.into()));

    cmd.args([
        "estimate",
        "0x3C44CdDdB6a900fa2b585dd299e03d12FA4293BC",
        "--from",
        "0xf39Fd6e51aad88F6F4ce6aB8827279cffFb92266",
        "--tempo.sponsor",
        "0x70997970C51812dc3A010C7d01b50e0d17dc79C8",
        "--rpc-url",
        "http://127.0.0.1:1",
        "--curl",
    ])
    .assert_success()
    .stderr_eq(str![""])
    .stdout_eq(str![[r#"
curl -X POST -H 'Content-Type: application/json' --data-raw '{"method":"eth_estimateGas","params":[{"from":"0xf39fd6e51aad88f6f4ce6ab8827279cfffb92266","to":"0x3c44cdddb6a900fa2b585dd299e03d12fa4293bc","input":"0x","data":"0x","chainId":"0x1079","feeToken":null,"nonceKey":"0x0","calls":[],"keyType":null,"keyData":null},"latest"],"id":0,"jsonrpc":"2.0"}' 'http://127.0.0.1:1/'

"#]]);
}

// On an OP-stack chain the cost includes the L1 data and operator fees of the gas price oracle.
#[cfg(feature = "optimism")]
#[casttest]
async fn estimate_cost_includes_op_stack_fees(cmd: _) {
    let oracle = address!("0x420000000000000000000000000000000000000F");
    // `getL1Fee(bytes)` returns 1e12 wei per byte of its argument, and `getOperatorFee(uint256)`
    // returns 1e9 wei per unit of gas.
    let oracle_code = bytes!(
        "0x5f3560e01c" // Load the selector.
        "8063275aedd214601b57" // Jump to `getOperatorFee` at 0x1b.
        "6349948e0e14602b57" // Jump to `getL1Fee` at 0x2b.
        "5f5ffd" // Revert on any other selector.
        "5b600435633b9aca00025f5260205ff3" // Return `_gasUsed * 1e9`.
        "5b60243564e8d4a51000025f5260205ff3" // Return `_data.length * 1e12`.
    );
    // Reverts on `getOperatorFee(uint256)`, like an oracle deployed before Isthmus.
    let pre_isthmus_oracle_code = bytes!(
        "0x5f3560e01c"
        "8063275aedd214601b57"
        "6349948e0e14601f57" // Jump to `getL1Fee` at 0x1f.
        "5f5ffd"
        "5b5f5ffd" // Revert on `getOperatorFee`.
        "5b60243564e8d4a51000025f5260205ff3"
    );
    let args = [
        "estimate",
        "0x70997970C51812dc3A010C7d01b50e0d17dc79C8",
        "--from",
        "0xf39Fd6e51aad88F6F4ce6aB8827279cffFb92266",
        "--cost",
        "--rpc-url",
    ];

    let (api, handle) = anvil::spawn(
        NodeConfig::test()
            .with_chain_id(Some(10u64))
            .with_networks(foundry_evm_networks::NetworkConfigs::with_optimism()),
    )
    .await;
    // Without an oracle the cost is the execution fee alone, with a warning.
    cmd.args(args).arg(handle.http_endpoint()).assert_success().stdout_eq(str![[r#"
0.000042

"#]]).stderr_eq(str![[r#"
Warning: no GasPriceOracle at 0x420000000000000000000000000000000000000F, so the cost includes only the execution fee

"#]]);
    api.anvil_set_code(oracle, oracle_code.clone()).await.unwrap();
    cmd.cast_fuse()
        .args(args)
        .arg(handle.http_endpoint())
        .assert_success()
        .stdout_eq(str![[r#"
0.0001

"#]])
        .stderr_eq(str![""]);
    api.anvil_set_code(oracle, pre_isthmus_oracle_code).await.unwrap();
    cmd.cast_fuse()
        .args(args)
        .arg(handle.http_endpoint())
        .assert_success()
        .stdout_eq(str![[r#"
0.000079

"#]])
        .stderr_eq(str![""]);

    // Other networks leave the oracle out.
    let (api, handle) = anvil::spawn(NodeConfig::test()).await;
    api.anvil_set_code(oracle, oracle_code).await.unwrap();
    cmd.cast_fuse().args(args).arg(handle.http_endpoint()).assert_success().stdout_eq(str![[r#"
0.000042

"#]]);
}

// `cast estimate`, `cast access-list` and `cast mktx` ask the node for its chain ID once, as
// `cast send` does.
#[casttest]
async fn tx_commands_read_chain_id_once(cmd: _) {
    let (_api, handle) = anvil::spawn(NodeConfig::test()).await;
    let (rpc, chain_ids) =
        spawn_rpc_proxy_recording_method(handle.http_endpoint(), "eth_chainId").await;
    let to = "0x70997970C51812dc3A010C7d01b50e0d17dc79C8";
    let from = "0xf39Fd6e51aad88F6F4ce6aB8827279cffFb92266";
    let key = "0xac0974bec39a17e36ba4a6b4d238ff944bacb478cbed5efcae784d7bf4f2ff80";

    for args in [
        ["estimate", to, "--from", from],
        ["access-list", to, "--from", from],
        ["mktx", to, "--private-key", key],
    ] {
        chain_ids.lock().unwrap().clear();
        cmd.cast_fuse().args(args).args(["--rpc-url", &rpc]).assert_success();
        assert_eq!(chain_ids.lock().unwrap().len(), 1, "{args:?}");
    }
}
