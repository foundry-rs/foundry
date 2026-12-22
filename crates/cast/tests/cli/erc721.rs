//! Tests for the `cast erc721` subcommands.

use anvil::NodeConfig;
use foundry_test_utils::{TestCommand, str};

/// First Anvil account, which deploys the token and owns token 1.
const PK1: &str = "0xac0974bec39a17e36ba4a6b4d238ff944bacb478cbed5efcae784d7bf4f2ff80";
const ADDR1: &str = "0xf39Fd6e51aad88F6F4ce6aB8827279cffFb92266";
/// Second Anvil account.
const PK2: &str = "0x59c6995e998f97a5a0044966f0945389dc9e86dae88c7a8412f4603b6b78690d";
const ADDR2: &str = "0x70997970C51812dc3A010C7d01b50e0d17dc79C8";
/// Contract deployed by ADDR1 with nonce 0.
const TOKEN: &str = "0x5FbDB2315678afecb367f032d93F642f64180aa3";

fn cast<'a>(cmd: &'a mut TestCommand, rpc: &str, args: &[&str]) -> &'a mut TestCommand {
    cmd.cast_fuse().args(args).args(["--rpc-url", rpc])
}

#[forgetest]
async fn erc721_reads_and_writes(prj: _, cmd: _) {
    let (_, handle) = anvil::spawn(NodeConfig::test()).await;
    let rpc = &handle.http_endpoint();
    foundry_test_utils::util::initialize(prj.root());
    prj.add_source("TestNFT.sol", include_str!("../fixtures/TestNFT.sol"));
    cmd.args(["create", "--private-key", PK1, "--rpc-url", rpc, "--broadcast"])
        .arg("src/TestNFT.sol:TestNFT")
        .assert_success();

    cast(&mut cmd, rpc, &["erc721", "token-uri", TOKEN, "1"]).assert_success().stdout_eq(str![[
        r#"
ipfs://token/1

"#
    ]]);
    cast(&mut cmd, rpc, &["erc721", "owner-of", TOKEN, "1"]).assert_success().stdout_eq(str![[
        r#"
0xf39Fd6e51aad88F6F4ce6aB8827279cffFb92266

"#
    ]]);
    cast(&mut cmd, rpc, &["erc721", "balance", TOKEN, ADDR1]).assert_success().stdout_eq(str![[
        r#"
1

"#
    ]]);
    cast(&mut cmd, rpc, &["--json", "erc721", "balance", TOKEN, ADDR1]).assert_json_stdout(str![[
        r#"
{
  "schema_version": 1,
  "success": true,
  "data": "1",
  "errors": [],
  "warnings": []
}
"#
    ]]);
    cast(&mut cmd, rpc, &["--json", "erc721", "owner-of", TOKEN, "1"]).assert_json_stdout(str![[
        r#"
{
  "schema_version": 1,
  "success": true,
  "data": "0xf39Fd6e51aad88F6F4ce6aB8827279cffFb92266",
  "errors": [],
  "warnings": []
}
"#
    ]]);

    cast(&mut cmd, rpc, &["erc721", "approve", TOKEN, ADDR2, "1", "--private-key", PK1])
        .assert_success();
    cast(&mut cmd, rpc, &["erc721", "get-approved", TOKEN, "1"]).assert_success().stdout_eq(str![
        [r#"
0x70997970C51812dc3A010C7d01b50e0d17dc79C8

"#]
    ]);

    cast(&mut cmd, rpc, &["erc721", "set-approval-for-all", TOKEN, ADDR2, "true"])
        .args(["--private-key", PK1])
        .assert_success();
    cast(&mut cmd, rpc, &["erc721", "is-approved-for-all", TOKEN, ADDR1, ADDR2])
        .assert_success()
        .stdout_eq(str![[r#"
true

"#]]);

    // ADDR2 moves the token as the approved operator.
    cast(&mut cmd, rpc, &["erc721", "transfer-from", TOKEN, ADDR1, ADDR2, "1"])
        .args(["--private-key", PK2])
        .assert_success();
    cast(&mut cmd, rpc, &["erc721", "owner-of", TOKEN, "1"]).assert_success().stdout_eq(str![[
        r#"
0x70997970C51812dc3A010C7d01b50e0d17dc79C8

"#
    ]]);

    // Without DATA, the 3-argument overload runs; with DATA, even empty, the 4-argument one.
    let last_overload = ["call", TOKEN, "lastSafeTransferArgs()(uint256)"];
    cast(&mut cmd, rpc, &["erc721", "safe-transfer-from", TOKEN, ADDR2, ADDR1, "1"])
        .args(["--private-key", PK2])
        .assert_success();
    cast(&mut cmd, rpc, &last_overload).assert_success().stdout_eq(str![[r#"
3

"#]]);
    cast(&mut cmd, rpc, &["erc721", "safe-transfer-from", TOKEN, ADDR1, ADDR2, "1", "0x"])
        .args(["--private-key", PK1])
        .assert_success();
    cast(&mut cmd, rpc, &last_overload).assert_success().stdout_eq(str![[r#"
4

"#]]);
}
