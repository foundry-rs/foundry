//! Tests for the `cast permit2` subcommands.

use anvil::NodeConfig;
use foundry_test_utils::{TestCommand, str};

/// First Anvil account, which deploys the mock and owns the allowances.
const PK1: &str = "0xac0974bec39a17e36ba4a6b4d238ff944bacb478cbed5efcae784d7bf4f2ff80";
const ADDR1: &str = "0xf39Fd6e51aad88F6F4ce6aB8827279cffFb92266";
/// Second Anvil account, the spender and relayer.
const PK2: &str = "0x59c6995e998f97a5a0044966f0945389dc9e86dae88c7a8412f4603b6b78690d";
const ADDR2: &str = "0x70997970C51812dc3A010C7d01b50e0d17dc79C8";
/// Mock Permit2 deployed by ADDR1 with nonce 0.
const PERMIT2: &str = "0x5FbDB2315678afecb367f032d93F642f64180aa3";
/// Any address works as the token, since the mock only records allowances.
const TOKEN: &str = "0x00000000000000000000000000000000000000aa";

fn cast<'a>(cmd: &'a mut TestCommand, rpc: &str, args: &[&str]) -> &'a mut TestCommand {
    cmd.cast_fuse().args(args).args(["--permit2", PERMIT2, "--rpc-url", rpc])
}

#[forgetest]
async fn permit2_allowances_and_permits(prj: _, cmd: _) {
    let (_, handle) = anvil::spawn(NodeConfig::test()).await;
    let rpc = &handle.http_endpoint();
    foundry_test_utils::util::initialize(prj.root());
    prj.add_source("MockPermit2.sol", include_str!("../fixtures/MockPermit2.sol"));
    cmd.args(["create", "--private-key", PK1, "--rpc-url", rpc, "--broadcast"])
        .arg("src/MockPermit2.sol:MockPermit2")
        .assert_success();
    let allowance = ["permit2", "allowance", TOKEN, ADDR1, ADDR2];

    cast(&mut cmd, rpc, &["permit2", "approve", TOKEN, ADDR2, "1000"])
        .args(["--expiration", "4000000000", "--private-key", PK1])
        .assert_success();
    cast(&mut cmd, rpc, &allowance).assert_success().stdout_eq(str![[r#"
1000	4000000000	0

"#]]);

    // The relayer submits the signed calldata, so only the mock's signature check authorizes it.
    let output = cast(&mut cmd, rpc, &["--json", "permit2", "permit", TOKEN, ADDR2, "500"])
        .args(["--expiration", "4000000001", "--deadline", "4000000002", "--private-key", PK1])
        .assert_json_stdout_with_status(
            true,
            str![[r#"
{
  "schema_version": 1,
  "success": true,
  "data": {
    "token": "0x00000000000000000000000000000000000000aa",
    "owner": "0xf39fd6e51aad88f6f4ce6ab8827279cfffb92266",
    "spender": "0x70997970c51812dc3a010c7d01b50e0d17dc79c8",
    "amount": "500",
    "nonce": "0",
    "deadline": "4000000002",
    "signature": "0xf809a8cb0d5eac5c92cc48a78fcfc86488e5c7701e07132c149d205bd03245dc1d853998030facd9b79dedc039441217d681e62809d68564540edf53823489341b",
    "calldata": "0x2b67b570000000000000000000000000f39fd6e51aad88f6f4ce6ab8827279cfffb9226600000000000000000000000000000000000000000000000000000000000000aa00000000000000000000000000000000000000000000000000000000000001f400000000000000000000000000000000000000000000000000000000ee6b2801000000000000000000000000000000000000000000000000000000000000000000000000000000000000000070997970c51812dc3a010c7d01b50e0d17dc79c800000000000000000000000000000000000000000000000000000000ee6b280200000000000000000000000000000000000000000000000000000000000001000000000000000000000000000000000000000000000000000000000000000041f809a8cb0d5eac5c92cc48a78fcfc86488e5c7701e07132c149d205bd03245dc1d853998030facd9b79dedc039441217d681e62809d68564540edf53823489341b00000000000000000000000000000000000000000000000000000000000000",
    "typed_data": "{...}",
    "permit2": "0x5fbdb2315678afecb367f032d93f642f64180aa3",
    "expiration": "4000000001"
  },
  "errors": [],
  "warnings": []
}
"#]],
        );
    let output = serde_json::from_slice::<serde_json::Value>(&output.get_output().stdout).unwrap();
    let calldata = output["data"]["calldata"].as_str().unwrap();
    cmd.cast_fuse()
        .args(["send", PERMIT2, "--data", calldata, "--private-key", PK2, "--rpc-url", rpc])
        .assert_success();
    cast(&mut cmd, rpc, &allowance).assert_success().stdout_eq(str![[r#"
500	4000000001	1

"#]]);

    // The next permit signs nonce 1 and goes through Permit2 itself with --broadcast.
    cast(&mut cmd, rpc, &["permit2", "permit", TOKEN, ADDR2, "700"])
        .args(["--expiration", "4000000003", "--deadline", "4000000002", "--private-key", PK1])
        .arg("--broadcast")
        .assert_success();
    cast(&mut cmd, rpc, &["--json", "permit2", "allowance", TOKEN, ADDR1, ADDR2])
        .assert_json_stdout(str![[r#"
{
  "schema_version": 1,
  "success": true,
  "data": {
    "amount": "700",
    "expiration": "4000000003",
    "nonce": "2"
  },
  "errors": [],
  "warnings": []
}
"#]]);

    cast(&mut cmd, rpc, &["permit2", "lockdown", TOKEN, ADDR2, "--private-key", PK1])
        .assert_success();
    cast(&mut cmd, rpc, &allowance).assert_success().stdout_eq(str![[r#"
0	4000000003	2

"#]]);

    // Lockdown keeps the nonce, so a signed permit could still restore the allowance; moving the
    // nonce past it cancels it.
    let output = cast(&mut cmd, rpc, &["--json", "permit2", "permit", TOKEN, ADDR2, "900"])
        .args(["--expiration", "4000000004", "--deadline", "4000000002", "--private-key", PK1])
        .assert_success();
    let output = serde_json::from_slice::<serde_json::Value>(&output.get_output().stdout).unwrap();
    let calldata = output["data"]["calldata"].as_str().unwrap();
    cast(&mut cmd, rpc, &["permit2", "invalidate-nonces", TOKEN, ADDR2, "5", "--private-key", PK1])
        .assert_success();
    cast(&mut cmd, rpc, &allowance).assert_success().stdout_eq("0\t4000000003\t5\n");
    cmd.cast_fuse()
        .args(["send", PERMIT2, "--data", calldata, "--private-key", PK2, "--rpc-url", rpc])
        .assert_failure();

    // Without --permit2, the canonical address has no code on a fresh Anvil node, so writes fail
    // before sending instead of succeeding as no-ops.
    cmd.cast_fuse()
        .args(["permit2", "lockdown", TOKEN, ADDR2, "--private-key", PK1, "--rpc-url", rpc])
        .assert_failure()
        .stderr_eq(str![[r#"
Error: Could not read DOMAIN_SEPARATOR() from Permit2 at 0x000000000022D473030F116dDEE9F6B43aC78BA3; set --permit2
...
"#]]);

    cmd.cast_fuse()
        .args(["permit2", "permit", TOKEN, ADDR2, "1", "--expiration", "1", "--deadline", "1"])
        .args(["--private-key", PK1, "--rpc-url", rpc])
        .assert_failure()
        .stderr_eq(str![[r#"
Error: Could not read DOMAIN_SEPARATOR() from Permit2 at 0x000000000022D473030F116dDEE9F6B43aC78BA3; set --permit2
...
"#]]);
}
