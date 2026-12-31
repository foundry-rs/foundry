//! Contains various tests for checking cast erc20 subcommands

use alloy_primitives::U256;
use anvil::{NodeConfig, NodeHandle};
use foundry_test_utils::{str, util::OutputExt};

mod anvil_const {
    /// First Anvil account
    pub const PK1: &str = "0xac0974bec39a17e36ba4a6b4d238ff944bacb478cbed5efcae784d7bf4f2ff80";
    pub const ADDR1: &str = "0xf39Fd6e51aad88F6F4ce6aB8827279cffFb92266";

    /// Second Anvil account
    pub const _PK2: &str = "0x59c6995e998f97a5a0044966f0945389dc9e86dae88c7a8412f4603b6b78690d";
    pub const ADDR2: &str = "0x70997970C51812dc3A010C7d01b50e0d17dc79C8";

    /// Contract address deploying from ADDR1 with nonce 0
    pub const TOKEN: &str = "0x5FbDB2315678afecb367f032d93F642f64180aa3";
}

fn get_u256_from_cmd(cmd: &mut foundry_test_utils::TestCommand, args: &[&str]) -> U256 {
    let output = cmd.cast_fuse().args(args).assert_success().get_output().stdout_lossy();

    // Parse balance from output (format: "100000000000000000000 [1e20]")
    output.split_whitespace().next().unwrap().parse().unwrap()
}

fn get_balance(
    cmd: &mut foundry_test_utils::TestCommand,
    token: &str,
    address: &str,
    rpc: &str,
) -> U256 {
    get_u256_from_cmd(cmd, &["erc20", "balance", token, address, "--rpc-url", rpc])
}

fn get_allowance(
    cmd: &mut foundry_test_utils::TestCommand,
    token: &str,
    owner: &str,
    spender: &str,
    rpc: &str,
) -> U256 {
    get_u256_from_cmd(cmd, &["erc20", "allowance", token, owner, spender, "--rpc-url", rpc])
}

/// Helper function to deploy TestToken contract
fn deploy_test_token(
    cmd: &mut foundry_test_utils::TestCommand,
    rpc: &str,
    private_key: &str,
) -> String {
    cmd.args([
        "create",
        "--private-key",
        private_key,
        "--rpc-url",
        rpc,
        "--broadcast",
        "src/TestToken.sol:TestToken",
    ])
    .assert_success();

    // Return the standard deployment address (nonce 0 from first account)
    anvil_const::TOKEN.to_string()
}

/// Helper to setup anvil node and deploy test token
async fn setup_token_test(
    prj: &foundry_test_utils::TestProject,
    cmd: &mut foundry_test_utils::TestCommand,
) -> (String, String, NodeHandle) {
    let (_, handle) = anvil::spawn(NodeConfig::test()).await;
    let rpc = handle.http_endpoint();

    // Deploy TestToken contract
    foundry_test_utils::util::initialize(prj.root());
    prj.add_source("TestToken.sol", include_str!("../fixtures/TestToken.sol"));
    let token = deploy_test_token(cmd, &rpc, anvil_const::PK1);

    (rpc, token, handle)
}

#[casttest]
async fn erc20_balance_applies_call_overrides(cmd: _) {
    let (_, handle) = anvil::spawn(NodeConfig::test()).await;
    let rpc = handle.http_endpoint();
    let token = "0x00000000000000000000000000000000000000aa";

    cmd.cast_fuse()
        .args([
            "erc20-token",
            "balance",
            token,
            anvil_const::ADDR1,
            "--block",
            "latest",
            "--override-code",
            // Runtime that returns the current block number.
            &format!("{token}:0x4360005260206000f3"),
            "--block.number",
            "1234",
            "--rpc-url",
            &rpc,
        ])
        .assert_success()
        .stdout_eq(str![[r#"
1234

"#]]);
}

#[casttest]
async fn deprecated_erc20_balance_applies_call_overrides(cmd: _) {
    let (_, handle) = anvil::spawn(NodeConfig::test()).await;
    let rpc = handle.http_endpoint();
    let token = "0x00000000000000000000000000000000000000aa";

    cmd.cast_fuse()
        .args([
            "balance",
            anvil_const::ADDR1,
            "--erc20",
            token,
            "--block",
            "latest",
            "--override-code",
            // Runtime that returns the current block number.
            &format!("{token}:0x4360005260206000f3"),
            "--block.number",
            "1234",
            "--rpc-url",
            &rpc,
        ])
        .assert_success()
        .stdout_eq(str![[r#"
1234

"#]]);
}

#[casttest]
fn native_balance_rejects_call_overrides(cmd: _) {
    cmd.cast_fuse()
        .args([
            "balance",
            anvil_const::ADDR1,
            "--block.number",
            "1234",
            "--rpc-url",
            "http://127.0.0.1:1",
        ])
        .assert_failure()
        .stderr_eq(str![[r#"
Error: call overrides require `--erc20` when using `cast balance`

"#]]);
}

// tests that `balance` and `transfer` commands works correctly
#[forgetest]
async fn erc20_transfer_approve_success(prj: _, cmd: _) {
    let (rpc, token, _handle) = setup_token_test(&prj, &mut cmd).await;

    // Test constants
    let transfer_amount = U256::from(100_000_000_000_000_000_000u128); // 100 tokens (18 decimals)
    let initial_supply = U256::from(1_000_000_000_000_000_000_000u128); // 1000 tokens total supply

    // Verify initial balances
    let addr1_balance_before = get_balance(&mut cmd, &token, anvil_const::ADDR1, &rpc);
    let addr2_balance_before = get_balance(&mut cmd, &token, anvil_const::ADDR2, &rpc);
    assert_eq!(addr1_balance_before, initial_supply);
    assert_eq!(addr2_balance_before, U256::ZERO);

    // Test ERC20 transfer from ADDR1 to ADDR2
    cmd.cast_fuse()
        .args([
            "erc20",
            "transfer",
            &token,
            anvil_const::ADDR2,
            &transfer_amount.to_string(),
            "--rpc-url",
            &rpc,
            "--private-key",
            anvil_const::PK1,
        ])
        .assert_success();

    // Verify balance changes after transfer
    let addr1_balance_after = get_balance(&mut cmd, &token, anvil_const::ADDR1, &rpc);
    let addr2_balance_after = get_balance(&mut cmd, &token, anvil_const::ADDR2, &rpc);
    assert_eq!(addr1_balance_after, addr1_balance_before - transfer_amount);
    assert_eq!(addr2_balance_after, addr2_balance_before + transfer_amount);
}

// tests that `approve` and `allowance` commands works correctly
#[forgetest]
async fn erc20_approval_allowance(prj: _, cmd: _) {
    let (rpc, token, _handle) = setup_token_test(&prj, &mut cmd).await;

    // ADDR1 approves ADDR2 to spend their tokens
    let approve_amount = U256::from(50_000_000_000_000_000_000u128); // 50 tokens
    cmd.cast_fuse()
        .args([
            "erc20",
            "approve",
            &token,
            anvil_const::ADDR2,
            &approve_amount.to_string(),
            "--rpc-url",
            &rpc,
            "--private-key",
            anvil_const::PK1,
        ])
        .assert_success();

    // Verify allowance was set
    let allowance = get_allowance(&mut cmd, &token, anvil_const::ADDR1, anvil_const::ADDR2, &rpc);
    assert_eq!(allowance, approve_amount);
}

// tests that `name`, `symbol`, `decimals`, and `totalSupply` commands work correctly
#[forgetest]
async fn erc20_metadata_success(prj: _, cmd: _) {
    let (rpc, token, _handle) = setup_token_test(&prj, &mut cmd).await;

    // Test name
    let output = cmd
        .cast_fuse()
        .args(["erc20", "name", &token, "--rpc-url", &rpc])
        .assert_success()
        .get_output()
        .stdout_lossy();
    assert_eq!(output.trim(), "Test Token");

    // Test symbol
    let output = cmd
        .cast_fuse()
        .args(["erc20", "symbol", &token, "--rpc-url", &rpc])
        .assert_success()
        .get_output()
        .stdout_lossy();
    assert_eq!(output.trim(), "TEST");

    // Test decimals
    let output = cmd
        .cast_fuse()
        .args(["erc20", "decimals", &token, "--rpc-url", &rpc])
        .assert_success()
        .get_output()
        .stdout_lossy();
    assert_eq!(output.trim(), "18");

    // Test totalSupply
    let total_supply =
        get_u256_from_cmd(&mut cmd, &["erc20", "total-supply", &token, "--rpc-url", &rpc]);
    assert_eq!(total_supply, U256::from(1_000_000_000_000_000_000_000u128));
}

// tests that `mint` command works correctly
#[forgetest]
async fn erc20_mint_success(prj: _, cmd: _) {
    let (rpc, token, _handle) = setup_token_test(&prj, &mut cmd).await;

    let mint_amount = U256::from(500_000_000_000_000_000_000u128); // 500 tokens
    let initial_supply = U256::from(1_000_000_000_000_000_000_000u128); // 1000 tokens

    // Get initial balance and supply
    let addr2_balance_before = get_balance(&mut cmd, &token, anvil_const::ADDR2, &rpc);
    assert_eq!(addr2_balance_before, U256::ZERO);

    // Mint tokens to ADDR2 (only owner can mint)
    cmd.cast_fuse()
        .args([
            "erc20",
            "mint",
            &token,
            anvil_const::ADDR2,
            &mint_amount.to_string(),
            "--rpc-url",
            &rpc,
            "--private-key",
            anvil_const::PK1, // PK1 is the owner/deployer
        ])
        .assert_success();

    // Verify balance increased
    let addr2_balance_after = get_balance(&mut cmd, &token, anvil_const::ADDR2, &rpc);
    assert_eq!(addr2_balance_after, mint_amount);

    // Verify totalSupply increased
    let total_supply =
        get_u256_from_cmd(&mut cmd, &["erc20", "total-supply", &token, "--rpc-url", &rpc]);
    assert_eq!(total_supply, initial_supply + mint_amount);
}

// tests that `burn` command works correctly
#[forgetest]
async fn erc20_burn_success(prj: _, cmd: _) {
    let (rpc, token, _handle) = setup_token_test(&prj, &mut cmd).await;

    let burn_amount = U256::from(200_000_000_000_000_000_000u128); // 200 tokens
    let initial_supply = U256::from(1_000_000_000_000_000_000_000u128); // 1000 tokens

    // Get initial balance
    let addr1_balance_before = get_balance(&mut cmd, &token, anvil_const::ADDR1, &rpc);
    assert_eq!(addr1_balance_before, initial_supply);

    // Burn tokens from ADDR1
    cmd.cast_fuse()
        .args([
            "erc20",
            "burn",
            &token,
            &burn_amount.to_string(),
            "--rpc-url",
            &rpc,
            "--private-key",
            anvil_const::PK1,
        ])
        .assert_success();

    // Verify balance decreased
    let addr1_balance_after = get_balance(&mut cmd, &token, anvil_const::ADDR1, &rpc);
    assert_eq!(addr1_balance_after, addr1_balance_before - burn_amount);

    // Verify totalSupply decreased
    let total_supply =
        get_u256_from_cmd(&mut cmd, &["erc20", "total-supply", &token, "--rpc-url", &rpc]);
    assert_eq!(total_supply, initial_supply - burn_amount);
}

// tests that `transfer` command works with gas options
#[forgetest]
async fn erc20_transfer_with_gas_opts(prj: _, cmd: _) {
    let (rpc, token, _handle) = setup_token_test(&prj, &mut cmd).await;

    let transfer_amount = U256::from(100_000_000_000_000_000_000u128); // 100 tokens

    // Transfer with explicit gas limit and gas price
    cmd.cast_fuse()
        .args([
            "erc20",
            "transfer",
            &token,
            anvil_const::ADDR2,
            &transfer_amount.to_string(),
            "--rpc-url",
            &rpc,
            "--private-key",
            anvil_const::PK1,
            "--gas-limit",
            "100000",
            "--gas-price",
            "2000000000",
        ])
        .assert_success();

    // Verify transfer succeeded
    let balance = get_balance(&mut cmd, &token, anvil_const::ADDR2, &rpc);
    assert_eq!(balance, transfer_amount);
}

// tests that `transfer` command fails with insufficient gas limit
#[forgetest]
async fn erc20_transfer_insufficient_gas(prj: _, cmd: _) {
    let (rpc, token, _handle) = setup_token_test(&prj, &mut cmd).await;

    let transfer_amount = U256::from(50_000_000_000_000_000_000u128); // 50 tokens

    // Transfer with insufficient gas limit (ERC20 transfer needs ~50k gas)
    cmd.cast_fuse()
        .args([
            "erc20",
            "transfer",
            &token,
            anvil_const::ADDR2,
            &transfer_amount.to_string(),
            "--rpc-url",
            &rpc,
            "--private-key",
            anvil_const::PK1,
            "--gas-limit",
            "1000", // Way too low for ERC20 transfer
        ])
        .assert_failure();

    // Verify transfer did NOT occur
    let balance = get_balance(&mut cmd, &token, anvil_const::ADDR2, &rpc);
    assert_eq!(balance, U256::ZERO);
}

// tests that `transfer` command fails with incorrect nonce
#[forgetest]
async fn erc20_transfer_incorrect_nonce(prj: _, cmd: _) {
    let (rpc, token, _handle) = setup_token_test(&prj, &mut cmd).await;

    let transfer_amount = U256::from(50_000_000_000_000_000_000u128); // 50 tokens

    cmd.cast_fuse()
        .args([
            "erc20",
            "transfer",
            &token,
            anvil_const::ADDR2,
            &transfer_amount.to_string(),
            "--rpc-url",
            &rpc,
            "--private-key",
            anvil_const::PK1,
        ])
        .assert_success();

    // Transfer with nonce too low
    cmd.cast_fuse()
        .args([
            "erc20",
            "transfer",
            &token,
            anvil_const::ADDR2,
            &transfer_amount.to_string(),
            "--rpc-url",
            &rpc,
            "--private-key",
            anvil_const::PK1,
            "--nonce",
            "0", // Too low nonce
        ])
        .assert_failure();

    // Verify transfer did NOT occur
    let balance = get_balance(&mut cmd, &token, anvil_const::ADDR2, &rpc);
    assert_eq!(balance, transfer_amount); // 2nd transfer failed
}

#[casttest]
fn erc20_curl_reads(cmd: _) {
    let dead = "0xdead000000000000000000000000000000000000";
    let beef = "0xbeef000000000000000000000000000000000000";
    let usdc = "0xA0b86991c6218b36c1d19D4a2e9Eb0cE3606eB48";
    let rpc = "https://eth.example.com";

    for (token, owner) in [(dead, beef), (usdc, dead)] {
        for (method, selector) in [
            ("balance", "70a08231"),
            ("name", "06fdde03"),
            ("decimals", "313ce567"),
            ("total-supply", "18160ddd"),
        ] {
            cmd.cast_fuse().args(["erc20", method, token]);
            let input = if method == "balance" {
                cmd.arg(owner);
                format!("0x{selector}{:0>64}", &owner[2..])
            } else {
                format!("0x{selector}")
            };
            let payload = serde_json::json!({
                "method": "eth_call",
                "params": [{"to": token.to_lowercase(), "input": input}, "latest"],
                "id": 0,
                "jsonrpc": "2.0",
            });
            cmd.args(["--rpc-url", rpc, "--curl"]).assert_success().stdout_eq(format!(
                "curl -X POST -H 'Content-Type: application/json' --data-raw '{payload}' '{rpc}/'\n"
            ));
        }
    }
}

#[casttest]
fn erc20_transfer_help_includes_tempo_expires(cmd: _) {
    let output =
        cmd.args(["erc20", "transfer", "--help"]).assert_success().get_output().stdout_lossy();

    assert!(
        output.contains("--tempo.expires <SECONDS>"),
        "expected erc20 transfer help to expose --tempo.expires, got:\n{output}",
    );
}

#[forgetest]
async fn erc20_transfer_prints_tempo_sponsor_hash(cmd: _) {
    let (_, _handle) = anvil::spawn(NodeConfig::test()).await;
    let rpc = _handle.http_endpoint();

    let output = cmd
        .cast_fuse()
        .args([
            "erc20",
            "transfer",
            anvil_const::TOKEN,
            anvil_const::ADDR2,
            "1",
            "--rpc-url",
            &rpc,
            "--private-key",
            anvil_const::PK1,
            "--tempo.print-sponsor-hash",
            "--nonce",
            "0",
            "--gas-limit",
            "100000",
            "--gas-price",
            "1",
            "--priority-gas-price",
            "1",
        ])
        .assert_success()
        .get_output()
        .stdout_lossy();

    let hash = output.trim();
    assert!(hash.starts_with("0x") && hash.len() == 66, "expected sponsor hash, got:\n{output}",);
}

// tests that `balance` command works correctly with --json flag
#[forgetest]
async fn erc20_balance_json(prj: _, cmd: _) {
    let (rpc, token, _handle) = setup_token_test(&prj, &mut cmd).await;

    let output = cmd
        .cast_fuse()
        .args(["--json", "erc20", "balance", &token, anvil_const::ADDR1, "--rpc-url", &rpc])
        .assert_success()
        .get_output()
        .stdout_lossy();

    let v: serde_json::Value = serde_json::from_str(&output).expect("valid json");
    let balance_str = v["data"].as_str().expect("string data");
    let balance: U256 = balance_str.parse().unwrap();
    assert_eq!(balance, U256::from(1_000_000_000_000_000_000_000u128));
}

// tests that `allowance` command works correctly with --json flag
#[forgetest]
async fn erc20_allowance_json(prj: _, cmd: _) {
    let (rpc, token, _handle) = setup_token_test(&prj, &mut cmd).await;

    // First approve some tokens
    let approve_amount = U256::from(50_000_000_000_000_000_000u128);
    cmd.cast_fuse()
        .args([
            "erc20",
            "approve",
            &token,
            anvil_const::ADDR2,
            &approve_amount.to_string(),
            "--rpc-url",
            &rpc,
            "--private-key",
            anvil_const::PK1,
        ])
        .assert_success();

    // Check allowance with JSON flag
    let output = cmd
        .cast_fuse()
        .args([
            "--json",
            "erc20",
            "allowance",
            &token,
            anvil_const::ADDR1,
            anvil_const::ADDR2,
            "--rpc-url",
            &rpc,
        ])
        .assert_success()
        .get_output()
        .stdout_lossy();

    let v: serde_json::Value = serde_json::from_str(&output).expect("valid json");
    let allowance_str = v["data"].as_str().expect("string data");
    let allowance: U256 = allowance_str.parse().unwrap();
    assert_eq!(allowance, approve_amount);
}

// tests that `name`, `symbol`, `decimals`, and `totalSupply` commands work correctly with --json
// flag
#[forgetest]
async fn erc20_metadata_json(prj: _, cmd: _) {
    let (rpc, token, _handle) = setup_token_test(&prj, &mut cmd).await;

    // Test name with --json
    let output = cmd
        .cast_fuse()
        .args(["--json", "erc20", "name", &token, "--rpc-url", &rpc])
        .assert_success()
        .get_output()
        .stdout_lossy();
    let v: serde_json::Value = serde_json::from_str(&output).expect("valid json");
    assert_eq!(v["data"].as_str().expect("string data"), "Test Token");

    // Test symbol with --json
    let output = cmd
        .cast_fuse()
        .args(["--json", "erc20", "symbol", &token, "--rpc-url", &rpc])
        .assert_success()
        .get_output()
        .stdout_lossy();
    let v: serde_json::Value = serde_json::from_str(&output).expect("valid json");
    assert_eq!(v["data"].as_str().expect("string data"), "TEST");

    // Test decimals with --json
    let output = cmd
        .cast_fuse()
        .args(["--json", "erc20", "decimals", &token, "--rpc-url", &rpc])
        .assert_success()
        .get_output()
        .stdout_lossy();
    let v: serde_json::Value = serde_json::from_str(&output).expect("valid json");
    assert_eq!(v["data"].as_u64().expect("numeric data"), 18);

    // Test totalSupply with --json
    let output = cmd
        .cast_fuse()
        .args(["--json", "erc20", "total-supply", &token, "--rpc-url", &rpc])
        .assert_success()
        .get_output()
        .stdout_lossy();
    let v: serde_json::Value = serde_json::from_str(&output).expect("valid json");
    let total_supply: U256 = v["data"].as_str().expect("string data").parse().unwrap();
    assert_eq!(total_supply, U256::from(1_000_000_000_000_000_000_000u128));
}

async fn setup_permit_test(
    prj: &foundry_test_utils::TestProject,
    cmd: &mut foundry_test_utils::TestCommand,
    source: &str,
) -> (String, String, NodeHandle) {
    let (_, handle) = anvil::spawn(NodeConfig::test()).await;
    let rpc = handle.http_endpoint();
    foundry_test_utils::util::initialize(prj.root());
    prj.add_source("TestToken.sol", source);
    cmd.forge_fuse();
    let token = deploy_test_token(cmd, &rpc, anvil_const::PK1);
    (rpc, token, handle)
}

#[casttest]
async fn erc20_permit_sign_and_relay(prj: _, cmd: _) {
    let (rpc, token, _handle) =
        setup_permit_test(&prj, &mut cmd, include_str!("../fixtures/PermitToken.sol")).await;
    let output = cmd
        .cast_fuse()
        .args([
            "erc20",
            "permit",
            &token,
            anvil_const::ADDR2,
            "123",
            "--deadline",
            "4000000000",
            "--private-key",
            anvil_const::PK1,
            "--rpc-url",
            &rpc,
            "--json",
        ])
        .assert_json_stdout_with_status(
            true,
            str![[r#"
{
  "schema_version": 1,
  "success": true,
  "data": {
    "token": "0x5fbdb2315678afecb367f032d93f642f64180aa3",
    "owner": "0xf39fd6e51aad88f6f4ce6ab8827279cfffb92266",
    "spender": "0x70997970c51812dc3a010c7d01b50e0d17dc79c8",
    "value": "123",
    "nonce": "0",
    "deadline": "4000000000",
    "signature": "[..]",
    "calldata": "[..]",
    "typed_data": "{...}"
  },
  "errors": [],
  "warnings": []
}
"#]],
        );
    // Extract calldata for a real submission by another account, not just a snapshot assertion.
    let output = serde_json::from_slice::<serde_json::Value>(&output.get_output().stdout).unwrap();
    let calldata = output["data"]["calldata"].as_str().unwrap();
    let signature = output["data"]["signature"].as_str().unwrap();
    cmd.cast_fuse()
        .args([
            "erc20",
            "permit",
            &token,
            anvil_const::ADDR2,
            "123",
            "--deadline",
            "4000000000",
            "--private-key",
            anvil_const::PK1,
            "--rpc-url",
            &rpc,
        ])
        .assert_success()
        .stdout_eq(format!("{signature}\n"));
    assert_eq!(
        get_allowance(&mut cmd, &token, anvil_const::ADDR1, anvil_const::ADDR2, &rpc),
        U256::ZERO
    );
    cmd.cast_fuse()
        .args([
            "send",
            &token,
            "--data",
            calldata,
            "--private-key",
            anvil_const::_PK2,
            "--rpc-url",
            &rpc,
        ])
        .assert_success();
    assert_eq!(
        get_allowance(&mut cmd, &token, anvil_const::ADDR1, anvil_const::ADDR2, &rpc),
        U256::from(123)
    );
    cmd.cast_fuse()
        .args(["call", &token, "nonces(address)(uint256)", anvil_const::ADDR1, "--rpc-url", &rpc])
        .assert_success()
        .stdout_eq(str![[r#"
1

"#]]);
    // A consumed permit cannot be replayed.
    cmd.cast_fuse()
        .args([
            "send",
            &token,
            "--data",
            calldata,
            "--private-key",
            anvil_const::_PK2,
            "--rpc-url",
            &rpc,
        ])
        .assert_failure();
}

#[casttest]
async fn erc20_permit_broadcast_and_domain_fallback(prj: _, cmd: _) {
    let (rpc, token, _handle) =
        setup_permit_test(&prj, &mut cmd, include_str!("../fixtures/PermitToken.sol")).await;
    for (version, discovery, extra) in [
        ("2", "true", vec![]),
        ("1", "false", vec![]),
        ("2", "false", vec!["--domain-version", "2"]),
    ] {
        cmd.cast_fuse()
            .args([
                "send",
                &token,
                "setDomain(string,bool)",
                version,
                discovery,
                "--private-key",
                anvil_const::PK1,
                "--rpc-url",
                &rpc,
            ])
            .assert_success();
        cmd.cast_fuse()
            .args([
                "erc20",
                "permit",
                &token,
                anvil_const::ADDR2,
                "456",
                "--deadline",
                "4000000000",
                "--private-key",
                anvil_const::PK1,
                "--rpc-url",
                &rpc,
                "--broadcast",
            ])
            .args(extra)
            .assert_success();
        assert_eq!(
            get_allowance(&mut cmd, &token, anvil_const::ADDR1, anvil_const::ADDR2, &rpc),
            U256::from(456)
        );
    }
    cmd.cast_fuse()
        .args([
            "erc20",
            "permit",
            &token,
            anvil_const::ADDR2,
            "456",
            "--deadline",
            "4000000000",
            "--private-key",
            anvil_const::PK1,
            "--rpc-url",
            &rpc,
        ])
        .assert_failure()
        .stderr_eq(str![[r#"
Error: EIP-712 domain does not match DOMAIN_SEPARATOR(); check --domain-name and --domain-version

"#]]);
}

#[casttest]
async fn erc20_permit_rejects_wrong_owner_and_expired_submission(prj: _, cmd: _) {
    let (rpc, token, _handle) =
        setup_permit_test(&prj, &mut cmd, include_str!("../fixtures/PermitToken.sol")).await;
    cmd.cast_fuse()
        .args([
            "erc20",
            "permit",
            &token,
            anvil_const::ADDR2,
            "123",
            "--deadline",
            "4000000000",
            "--private-key",
            anvil_const::PK1,
            "--chain",
            "mainnet",
            "--rpc-url",
            &rpc,
        ])
        .assert_failure()
        .stderr_eq(str![[r#"
Error: Configured chain does not match the RPC chain

"#]]);
    cmd.cast_fuse()
        .args([
            "erc20",
            "permit",
            &token,
            anvil_const::ADDR2,
            "123",
            "--deadline",
            "4000000000",
            "--private-key",
            anvil_const::PK1,
            "--from",
            anvil_const::ADDR2,
            "--rpc-url",
            &rpc,
        ])
        .assert_failure()
        .stderr_eq(str![[r#"
Error: --from must match the permit signing wallet

"#]]);
    cmd.cast_fuse()
        .args([
            "erc20",
            "permit",
            &token,
            anvil_const::ADDR2,
            "123",
            "--deadline",
            "0",
            "--private-key",
            anvil_const::PK1,
            "--rpc-url",
            &rpc,
            "--broadcast",
        ])
        .assert_failure();
    assert_eq!(
        get_allowance(&mut cmd, &token, anvil_const::ADDR1, anvil_const::ADDR2, &rpc),
        U256::ZERO
    );
}

#[casttest]
async fn erc20_permit_dai_relay_and_revoke(prj: _, cmd: _) {
    let (rpc, token, _handle) =
        setup_permit_test(&prj, &mut cmd, include_str!("../fixtures/DaiPermitToken.sol")).await;
    let max = U256::MAX.to_string();
    let permit = |amount: &str, deadline: &str| {
        [
            "erc20",
            "permit",
            token.as_str(),
            anvil_const::ADDR2,
            amount,
            "--dai",
            "--deadline",
            deadline,
            "--private-key",
            anvil_const::PK1,
            "--rpc-url",
            rpc.as_str(),
        ]
        .map(str::to_string)
    };
    cmd.cast_fuse().args(permit("123", "4000000000")).assert_failure().stderr_eq(str![[r#"
Error: DAI-style permits set an unlimited or zero allowance; pass $(cast max-uint) or 0

"#]]);

    let output = cmd
        .cast_fuse()
        .args(permit(&max, "4000000000"))
        .arg("--json")
        .assert_json_stdout_with_status(
            true,
            str![[r#"
{
  "schema_version": 1,
  "success": true,
  "data": {
    "token": "0x5fbdb2315678afecb367f032d93f642f64180aa3",
    "owner": "0xf39fd6e51aad88f6f4ce6ab8827279cfffb92266",
    "spender": "0x70997970c51812dc3a010c7d01b50e0d17dc79c8",
    "allowed": true,
    "nonce": "0",
    "deadline": "4000000000",
    "signature": "[..]",
    "calldata": "[..]",
    "typed_data": "{...}"
  },
  "errors": [],
  "warnings": []
}
"#]],
        );
    // Another account relays the signed permit to the token, which verifies it as DAI does.
    let output = serde_json::from_slice::<serde_json::Value>(&output.get_output().stdout).unwrap();
    let calldata = output["data"]["calldata"].as_str().unwrap();
    let relay =
        ["send", &token, "--data", calldata, "--private-key", anvil_const::_PK2, "--rpc-url", &rpc];
    cmd.cast_fuse().args(relay).assert_success();
    assert_eq!(
        get_allowance(&mut cmd, &token, anvil_const::ADDR1, anvil_const::ADDR2, &rpc),
        U256::MAX
    );
    cmd.cast_fuse().args(relay).assert_failure().stderr_eq(str![[r#"
Error: [..]Dai/invalid-nonce[..]

"#]]);

    // A zero amount signs allowed=false, and DAI treats a zero expiry as never expiring.
    cmd.cast_fuse().args(permit("0", "0")).arg("--broadcast").assert_success();
    assert_eq!(
        get_allowance(&mut cmd, &token, anvil_const::ADDR1, anvil_const::ADDR2, &rpc),
        U256::ZERO
    );
    cmd.cast_fuse()
        .args(["call", &token, "nonces(address)(uint256)", anvil_const::ADDR1, "--rpc-url", &rpc])
        .assert_success()
        .stdout_eq(str![[r#"
2

"#]]);
}

#[casttest]
async fn erc20_permit_polygon_dai_relay_and_revoke(prj: _, cmd: _) {
    let (rpc, token, _handle) =
        setup_permit_test(&prj, &mut cmd, include_str!("../fixtures/PolygonDaiPermitToken.sol"))
            .await;
    let max = U256::MAX.to_string();
    let permit = |amount: &str, deadline: &str| {
        [
            "erc20",
            "permit",
            token.as_str(),
            anvil_const::ADDR2,
            amount,
            "--dai",
            "--deadline",
            deadline,
            "--private-key",
            anvil_const::PK1,
            "--rpc-url",
            rpc.as_str(),
        ]
        .map(str::to_string)
    };
    // Only DAI-style permits read Polygon DAI's getters, so an ERC-2612 permit still fails.
    let erc2612 = permit(&max, "4000000000").into_iter().filter(|arg| arg != "--dai");
    cmd.cast_fuse().args(erc2612).assert_failure().stderr_eq(str![[r#"
Error: Could not read ERC-2612 DOMAIN_SEPARATOR()
...
"#]]);

    // The domain puts the chain ID in the salt and has no chainId field.
    let output = cmd
        .cast_fuse()
        .args(permit(&max, "4000000000"))
        .arg("--json")
        .assert_json_stdout_with_status(
            true,
            str![[r#"
{
  "schema_version": 1,
  "success": true,
  "data": {
    "token": "0x5fbdb2315678afecb367f032d93f642f64180aa3",
    "owner": "0xf39fd6e51aad88f6f4ce6ab8827279cfffb92266",
    "spender": "0x70997970c51812dc3a010c7d01b50e0d17dc79c8",
    "allowed": true,
    "nonce": "0",
    "deadline": "4000000000",
    "signature": "[..]",
    "calldata": "[..]",
    "typed_data": {
      "domain": {
        "name": "(PoS) Dai Stablecoin",
        "version": "1",
        "verifyingContract": "0x5fbdb2315678afecb367f032d93f642f64180aa3",
        "salt": "0x0000000000000000000000000000000000000000000000000000000000007a69"
      },
      "types": "{...}",
      "primaryType": "Permit",
      "message": "{...}"
    }
  },
  "errors": [],
  "warnings": []
}
"#]],
        );
    // Another account relays the signed permit to the token, which verifies it as Polygon DAI does.
    let output = serde_json::from_slice::<serde_json::Value>(&output.get_output().stdout).unwrap();
    let calldata = output["data"]["calldata"].as_str().unwrap();
    let relay =
        ["send", &token, "--data", calldata, "--private-key", anvil_const::_PK2, "--rpc-url", &rpc];
    cmd.cast_fuse().args(relay).assert_success();
    assert_eq!(
        get_allowance(&mut cmd, &token, anvil_const::ADDR1, anvil_const::ADDR2, &rpc),
        U256::MAX
    );
    cmd.cast_fuse().args(relay).assert_failure().stderr_eq(str![[r#"
Error: [..]UChildDAI: INVALID-NONCE[..]

"#]]);

    cmd.cast_fuse().args(permit("0", "0")).arg("--broadcast").assert_success();
    assert_eq!(
        get_allowance(&mut cmd, &token, anvil_const::ADDR1, anvil_const::ADDR2, &rpc),
        U256::ZERO
    );
    cmd.cast_fuse()
        .args(["call", &token, "getNonce(address)(uint256)", anvil_const::ADDR1, "--rpc-url", &rpc])
        .assert_success()
        .stdout_eq(str![[r#"
2

"#]]);
}
