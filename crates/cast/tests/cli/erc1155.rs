//! Tests for the `cast erc1155` subcommands.

use anvil::NodeConfig;
use foundry_test_utils::{TestCommand, str};

/// First Anvil account, which deploys the token and holds 100 of ID 1 and 50 of ID 2.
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
async fn erc1155_reads_and_writes(prj: _, cmd: _) {
    let (_, handle) = anvil::spawn(NodeConfig::test()).await;
    let rpc = &handle.http_endpoint();
    foundry_test_utils::util::initialize(prj.root());
    prj.add_source("TestMultiToken.sol", include_str!("../fixtures/TestMultiToken.sol"));
    cmd.args(["create", "--private-key", PK1, "--rpc-url", rpc, "--broadcast"])
        .arg("src/TestMultiToken.sol:TestMultiToken")
        .assert_success();

    // `{id}` becomes the ID as 64 lowercase hex digits, so 255 is `...ff`, not `255`.
    cast(&mut cmd, rpc, &["erc1155", "uri", TOKEN, "255"]).assert_success().stdout_eq(str![[r#"
ipfs://token/00000000000000000000000000000000000000000000000000000000000000ff.json

"#]]);
    cast(&mut cmd, rpc, &["erc1155", "balance", TOKEN, ADDR1, "1"]).assert_success().stdout_eq(
        str![[r#"
100

"#]],
    );
    cast(&mut cmd, rpc, &["--json", "erc1155", "balance", TOKEN, ADDR1, "2"]).assert_json_stdout(
        str![[r#"
{
  "schema_version": 1,
  "success": true,
  "data": "50",
  "errors": [],
  "warnings": []
}
"#]],
    );

    cast(&mut cmd, rpc, &["erc1155", "set-approval-for-all", TOKEN, ADDR2, "true"])
        .args(["--private-key", PK1])
        .assert_success();
    cast(&mut cmd, rpc, &["erc1155", "is-approved-for-all", TOKEN, ADDR1, ADDR2])
        .assert_success()
        .stdout_eq(str![[r#"
true

"#]]);

    // ADDR2 moves 30 of ID 1 as the approved operator, passing DATA to the token.
    cast(&mut cmd, rpc, &["erc1155", "safe-transfer-from", TOKEN, ADDR1, ADDR2, "1", "30"])
        .args(["0xbeef", "--private-key", PK2])
        .assert_success();
    cast(&mut cmd, rpc, &["call", TOKEN, "lastData()(bytes)"]).assert_success().stdout_eq(str![[
        r#"
0xbeef

"#
    ]]);

    // The batch pairs each ID with the amount at the same position, and DATA defaults to empty.
    cast(&mut cmd, rpc, &["erc1155", "safe-batch-transfer-from", TOKEN, ADDR1, ADDR2])
        .args(["--ids", "1,2", "--amounts", "10,5", "--private-key", PK1])
        .assert_success();
    cast(&mut cmd, rpc, &["call", TOKEN, "lastData()(bytes)"]).assert_success().stdout_eq(str![[
        r#"
0x

"#
    ]]);
    for (owner, id, expected) in [(ADDR1, "1", "60"), (ADDR1, "2", "45"), (ADDR2, "1", "40")] {
        cast(&mut cmd, rpc, &["erc1155", "balance", TOKEN, owner, id])
            .assert_success()
            .stdout_eq(format!("{expected}\n"));
    }

    cast(&mut cmd, rpc, &["erc1155", "safe-batch-transfer-from", TOKEN, ADDR1, ADDR2])
        .args(["--ids", "1,2", "--amounts", "10", "--private-key", PK1])
        .assert_failure()
        .stderr_eq(str![[r#"
Error: --ids and --amounts must have the same length

"#]]);

    cast(&mut cmd, rpc, &["erc1155", "set-approval-for-all", TOKEN, ADDR2, "false"])
        .args(["--private-key", PK1])
        .assert_success();
    cast(&mut cmd, rpc, &["erc1155", "is-approved-for-all", TOKEN, ADDR1, ADDR2])
        .assert_success()
        .stdout_eq(str![[r#"
false

"#]]);
}
