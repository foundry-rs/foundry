//! Tests for the `cast erc4337` subcommands.

use anvil::NodeConfig;
use foundry_test_utils::{str, util::OutputExt};

/// A v0.7 UserOperation with a factory and a paymaster, whose gas values differ so that swapped
/// halves of a packed word change the hash.
const USER_OP: &str = r#"{"sender":"0x1111111111111111111111111111111111111111","nonce":"0x70000000000000003","factory":"0x2222222222222222222222222222222222222222","factoryData":"0xdeadbeef","callData":"0x12345678","callGasLimit":"0x11111","verificationGasLimit":"0x22222","preVerificationGas":"0x33333","maxFeePerGas":"0x44444444","maxPriorityFeePerGas":"0x5555","paymaster":"0x3333333333333333333333333333333333333333","paymasterVerificationGasLimit":"0x6666","paymasterPostOpGasLimit":"0x7777","paymasterData":"0xcafe","signature":"0xabcd"}"#;

/// The same UserOperation in the v0.6 format.
const USER_OP_V06: &str = r#"{"sender":"0x1111111111111111111111111111111111111111","nonce":"0x70000000000000003","initCode":"0x2222222222222222222222222222222222222222deadbeef","callData":"0x12345678","callGasLimit":"0x11111","verificationGasLimit":"0x22222","preVerificationGas":"0x33333","maxFeePerGas":"0x44444444","maxPriorityFeePerGas":"0x5555","paymasterAndData":"0x3333333333333333333333333333333333333333cafe","signature":"0xabcd"}"#;

/// The expected hashes were read from getUserOpHash of the eth-infinitism EntryPoint releases,
/// etched at their canonical addresses on an Anvil node with chain ID 1, and match viem's
/// getUserOperationHash.
#[casttest]
fn erc4337_hash_matches_entry_point(cmd: _) {
    cmd.args(["erc4337", "hash", USER_OP, "--chain", "1"]).assert_success().stdout_eq(str![[r#"
0xde9d335f911ed597bd31cf4ce87b1d76d75468f1e82730dfd92245105ce268c2

"#]]);
    cmd.cast_fuse()
        .args(["erc4337", "hash", USER_OP, "--chain", "1", "--entry-point-version", "0.8"])
        .assert_success()
        .stdout_eq(str![[r#"
0x7e8d21e5bf2ddfd2139db0cc463781a95b99c23286a5ef09e7c28bf05d6a88b7

"#]]);
    cmd.cast_fuse()
        .args(["erc4337", "hash", USER_OP_V06, "--chain", "1", "--entry-point-version", "0.6"])
        .assert_success()
        .stdout_eq(str![[r#"
0xae8efcfbf112839959d5167aae37736a95a5408e4f89019ab5b72ececc1530f5

"#]]);

    // The signature is not hashed, so an unsigned UserOperation hashes the same.
    let unsigned = USER_OP.replace(r#","signature":"0xabcd""#, "");
    cmd.cast_fuse()
        .args(["erc4337", "hash", &unsigned, "--chain", "1"])
        .assert_success()
        .stdout_eq(str![[r#"
0xde9d335f911ed597bd31cf4ce87b1d76d75468f1e82730dfd92245105ce268c2

"#]]);

    // A v0.6 UserOperation is not hashed as v0.7 without its initCode and paymasterAndData.
    cmd.cast_fuse()
        .args(["erc4337", "hash", USER_OP_V06, "--chain", "1"])
        .assert_failure()
        .stderr_eq(str![[r#"
Error: initCode belongs to another EntryPoint version; set --entry-point-version

"#]]);

    // ERC-7769 marks an EIP-7702 account with the factory 0x7702.
    let eip7702 = USER_OP.replace("0x2222222222222222222222222222222222222222", "0x7702");
    cmd.cast_fuse()
        .args(["erc4337", "hash", &eip7702, "--chain", "1", "--entry-point-version", "0.8"])
        .assert_failure()
        .stderr_eq(str![[r#"
Error: UserOperations of EIP-7702 accounts are not supported

"#]]);
}

#[casttest]
async fn erc4337_hash_reads_chain_id_from_rpc(cmd: _) {
    let (_, handle) = anvil::spawn(NodeConfig::test().with_chain_id(Some(1u64))).await;
    cmd.args(["--json", "erc4337", "hash", USER_OP, "--rpc-url", &handle.http_endpoint()])
        .assert_json_stdout(str![[r#"
{
  "schema_version": 1,
  "success": true,
  "data": "0xde9d335f911ed597bd31cf4ce87b1d76d75468f1e82730dfd92245105ce268c2",
  "errors": [],
  "warnings": []
}
"#]]);
}

#[casttest]
fn erc4337_decode_handle_ops(cmd: _) {
    let calldata = cmd
        .args(["calldata", "handleOps((address,uint256,bytes,bytes,bytes32,uint256,bytes32,bytes,bytes)[],address)"])
        .arg("[(0x1111111111111111111111111111111111111111,0x70000000000000003,0x2222222222222222222222222222222222222222deadbeef,0x12345678,0x0000000000000000000000000002222200000000000000000000000000011111,0x33333,0x0000000000000000000000000000555500000000000000000000000044444444,0x33333333333333333333333333333333333333330000000000000000000000000000666600000000000000000000000000007777cafe,0xabcd)]")
        .arg("0x00000000000000000000000000000000000000be")
        .assert_success()
        .get_output()
        .stdout_lossy();
    let decoded = cmd
        .cast_fuse()
        .args(["erc4337", "decode", calldata.trim()])
        .assert_success()
        .stdout_eq(str![[r#"
{
  "beneficiary": "0x00000000000000000000000000000000000000be",
  "ops": [
    {
      "sender": "0x1111111111111111111111111111111111111111",
      "nonce": "0x70000000000000003",
      "factory": "0x2222222222222222222222222222222222222222",
      "factoryData": "0xdeadbeef",
      "callData": "0x12345678",
      "callGasLimit": "0x11111",
      "verificationGasLimit": "0x22222",
      "preVerificationGas": "0x33333",
      "maxFeePerGas": "0x44444444",
      "maxPriorityFeePerGas": "0x5555",
      "paymaster": "0x3333333333333333333333333333333333333333",
      "paymasterVerificationGasLimit": "0x6666",
      "paymasterPostOpGasLimit": "0x7777",
      "paymasterData": "0xcafe",
      "signature": "0xabcd"
    }
  ]
}

"#]])
        .get_output()
        .stdout_lossy();

    // The decoded UserOperation, piped as pretty JSON, hashes like the original.
    let decoded = serde_json::from_str::<serde_json::Value>(&decoded).unwrap();
    cmd.cast_fuse()
        .args(["erc4337", "hash", "--chain", "1"])
        .stdin(serde_json::to_string_pretty(&decoded["ops"][0]).unwrap())
        .assert_success()
        .stdout_eq(str![[r#"
0xde9d335f911ed597bd31cf4ce87b1d76d75468f1e82730dfd92245105ce268c2

"#]]);

    // v0.6 calldata decodes to v0.6 UserOperations.
    let calldata = cmd
        .cast_fuse()
        .args(["calldata", "handleOps((address,uint256,bytes,bytes,uint256,uint256,uint256,uint256,uint256,bytes,bytes)[],address)"])
        .arg("[(0x1111111111111111111111111111111111111111,0x70000000000000003,0x2222222222222222222222222222222222222222deadbeef,0x12345678,0x11111,0x22222,0x33333,0x44444444,0x5555,0x3333333333333333333333333333333333333333cafe,0xabcd)]")
        .arg("0x00000000000000000000000000000000000000be")
        .assert_success()
        .get_output()
        .stdout_lossy();
    let decoded = cmd
        .cast_fuse()
        .args(["--json", "erc4337", "decode", calldata.trim()])
        .assert_success()
        .get_output()
        .stdout_lossy();
    let decoded = serde_json::from_str::<serde_json::Value>(&decoded).unwrap();
    cmd.cast_fuse()
        .args(["erc4337", "hash", "--chain", "1", "--entry-point-version", "0.6"])
        .arg(decoded["data"]["ops"][0].to_string())
        .assert_success()
        .stdout_eq(str![[r#"
0xae8efcfbf112839959d5167aae37736a95a5408e4f89019ab5b72ececc1530f5

"#]]);

    // v0.8 calldata with a shortened EIP-7702 marker decodes to the ERC-7769 factory 0x7702.
    let calldata = cmd
        .cast_fuse()
        .args(["calldata", "handleOps((address,uint256,bytes,bytes,bytes32,uint256,bytes32,bytes,bytes)[],address)"])
        .arg("[(0x1111111111111111111111111111111111111111,0,0x7702,0x,0x0000000000000000000000000000000200000000000000000000000000000001,3,0x0000000000000000000000000000000500000000000000000000000000000004,0x,0x)]")
        .arg("0x00000000000000000000000000000000000000be")
        .assert_success()
        .get_output()
        .stdout_lossy();
    cmd.cast_fuse().args(["erc4337", "decode", calldata.trim()]).assert_success().stdout_eq(str![
        [r#"
{
  "beneficiary": "0x00000000000000000000000000000000000000be",
  "ops": [
    {
      "sender": "0x1111111111111111111111111111111111111111",
      "nonce": "0x0",
      "factory": "0x7702",
      "callData": "0x",
      "callGasLimit": "0x1",
      "verificationGasLimit": "0x2",
      "preVerificationGas": "0x3",
      "maxFeePerGas": "0x4",
      "maxPriorityFeePerGas": "0x5",
      "signature": "0x"
    }
  ]
}

"#]
    ]);

    cmd.cast_fuse().args(["erc4337", "decode", "0x12345678"]).assert_failure().stderr_eq(str![[
        r#"
Error: calldata is not an EntryPoint handleOps call

"#
    ]]);
}
