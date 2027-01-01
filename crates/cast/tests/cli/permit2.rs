//! Tests for the `cast permit2` subcommands.

use alloy_primitives::hex;
use anvil::NodeConfig;
use foundry_test_utils::{TestCommand, str};
use std::fs;

/// First Anvil account, which owns the allowances.
const PK1: &str = "0xac0974bec39a17e36ba4a6b4d238ff944bacb478cbed5efcae784d7bf4f2ff80";
const ADDR1: &str = "0xf39Fd6e51aad88F6F4ce6aB8827279cffFb92266";
/// Second Anvil account, the spender and relayer.
const PK2: &str = "0x59c6995e998f97a5a0044966f0945389dc9e86dae88c7a8412f4603b6b78690d";
const ADDR2: &str = "0x70997970C51812dc3A010C7d01b50e0d17dc79C8";
/// Canonical Permit2 address, which `cast permit2` uses without `--permit2`.
const PERMIT2: &str = "0x000000000022D473030F116dDEE9F6B43aC78BA3";
/// Uniswap's Permit2 runtime code: `eth_getCode` of PERMIT2 on Ethereum mainnet at block 26742016,
/// whose keccak256 is the account's codeHash from `eth_getProof` at that block,
/// 0xc67d1657868aa5146eaf24fb879fb1fdec3d2d493b3683a61c9c2f4fb2851131. It matches the runtime code
/// in test/utils/DeployPermit2.sol of Uniswap/permit2 at a5c928d037ff41b6940bf5e51ccf00e50d621bec
/// except for the immutable cached chain id and domain separator. These are for chain 1, so on
/// Anvil's chain 31337 Permit2 recomputes its domain separator for PERMIT2.
const PERMIT2_CODE: &str = include_str!("../fixtures/Permit2.hex");
/// Any address works as the token, since these Permit2 calls only record allowances.
const TOKEN: &str = "0x00000000000000000000000000000000000000aa";

fn cast<'a>(cmd: &'a mut TestCommand, rpc: &str, args: &[&str]) -> &'a mut TestCommand {
    cmd.cast_fuse().args(args).args(["--rpc-url", rpc])
}

#[casttest]
async fn permit2_allowances_and_permits(cmd: _) {
    let (api, handle) = anvil::spawn(NodeConfig::test()).await;
    let rpc = &handle.http_endpoint();

    // The canonical address has no code on a fresh Anvil node, so writes fail before sending
    // instead of succeeding as no-ops.
    cast(&mut cmd, rpc, &["permit2", "lockdown", TOKEN, ADDR2, "--private-key", PK1])
        .assert_failure()
        .stderr_eq(str![[r#"
Error: Could not read DOMAIN_SEPARATOR() from Permit2 at 0x000000000022D473030F116dDEE9F6B43aC78BA3; set --permit2
...
"#]]);
    cast(&mut cmd, rpc, &["permit2", "permit", TOKEN, ADDR2, "1", "--expiration", "1"])
        .args(["--deadline", "1", "--private-key", PK1])
        .assert_failure()
        .stderr_eq(str![[r#"
Error: Could not read DOMAIN_SEPARATOR() from Permit2 at 0x000000000022D473030F116dDEE9F6B43aC78BA3; set --permit2
...
"#]]);

    let code = hex::decode(PERMIT2_CODE.trim()).unwrap();
    api.anvil_set_code(PERMIT2.parse().unwrap(), code.into()).await.unwrap();
    let allowance = ["permit2", "allowance", TOKEN, ADDR1, ADDR2];

    cast(&mut cmd, rpc, &["permit2", "approve", TOKEN, ADDR2, "1000"])
        .args(["--expiration", "4000000000", "--private-key", PK1])
        .assert_success();
    cast(&mut cmd, rpc, &allowance).assert_success().stdout_eq(str![[r#"
1000	4000000000	0

"#]]);

    // The relayer submits the signed calldata, so only Permit2's signature check authorizes it.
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
    "signature": "0xb1fc6da01dbfe13c3ef8e2b25a99420ebd43f2d148fd4518d97c9fe369d22bb81136115378017ba9872a046b5b61fe81f84fe9c1fead267e678544f8b5a658851b",
    "calldata": "0x2b67b570000000000000000000000000f39fd6e51aad88f6f4ce6ab8827279cfffb9226600000000000000000000000000000000000000000000000000000000000000aa00000000000000000000000000000000000000000000000000000000000001f400000000000000000000000000000000000000000000000000000000ee6b2801000000000000000000000000000000000000000000000000000000000000000000000000000000000000000070997970c51812dc3a010c7d01b50e0d17dc79c800000000000000000000000000000000000000000000000000000000ee6b280200000000000000000000000000000000000000000000000000000000000001000000000000000000000000000000000000000000000000000000000000000041b1fc6da01dbfe13c3ef8e2b25a99420ebd43f2d148fd4518d97c9fe369d22bb81136115378017ba9872a046b5b61fe81f84fe9c1fead267e678544f8b5a658851b00000000000000000000000000000000000000000000000000000000000000",
    "typed_data": "{...}",
    "permit2": "0x000000000022d473030f116ddee9f6b43ac78ba3",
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
        .assert_failure()
        .stderr_eq(str![[r#"
Error: Failed to estimate gas: server returned an error response: error code 3: execution reverted: custom error 0x756688fe, data: "0x756688fe"[..]
...
"#]]);
}

#[casttest]
async fn permit2_permit_broadcast_prints_config_warnings_once(prj: _, cmd: _) {
    let (api, handle) = anvil::spawn(NodeConfig::test()).await;
    let rpc = &handle.http_endpoint();
    let code = hex::decode(PERMIT2_CODE.trim()).unwrap();
    api.anvil_set_code(PERMIT2.parse().unwrap(), code.into()).await.unwrap();
    fs::write(prj.root().join("foundry.toml"), "[profile.default]\nunknown_key = 1\n").unwrap();

    cast(&mut cmd, rpc, &["permit2", "permit", TOKEN, ADDR2, "700"])
        .args(["--expiration", "4000000003", "--deadline", "4000000002", "--private-key", PK1])
        .arg("--broadcast")
        .current_dir(prj.root())
        .assert_success()
        .stderr_eq(str![[r#"
Warning: Found unknown `unknown_key` config for profile `default` defined in foundry.toml.

"#]]);
}
