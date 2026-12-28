//! Tests for `cast multicall`.

use alloy_primitives::{Address, bytes};
use alloy_provider::MULTICALL3_ADDRESS;
use anvil::NodeConfig;
use foundry_test_utils::str;
use tempo_contracts::Multicall3;

/// First Anvil account, which funds the second one.
const PK1: &str = "0xac0974bec39a17e36ba4a6b4d238ff944bacb478cbed5efcae784d7bf4f2ff80";
/// Second Anvil account, whose balance changes in each block.
const ADDR2: &str = "0x70997970C51812dc3A010C7d01b50e0d17dc79C8";
/// A contract whose every call reverts with `Error("nope")`.
const REVERTER: &str = "0x00000000000000000000000000000000000000bb";

#[casttest]
async fn multicall_decodes_results_reports_failures_and_pins_block(cmd: _) {
    let (api, handle) = anvil::spawn(NodeConfig::test()).await;
    let rpc = &handle.http_endpoint();
    api.anvil_set_code(MULTICALL3_ADDRESS, Multicall3::DEPLOYED_BYTECODE.clone()).await.unwrap();
    // CODECOPY the 100-byte `Error("nope")` payload after this 12-byte prefix, then REVERT with it.
    api.anvil_set_code(
        Address::with_last_byte(0xbb),
        bytes!(
            "0x6064600c60003960646000fd08c379a0000000000000000000000000000000000000000000000000000000000000002000000000000000000000000000000000000000000000000000000000000000046e6f706500000000000000000000000000000000000000000000000000000000"
        ),
    )
    .await
    .unwrap();
    // Block 1 leaves the second account with 101 ether, block 2 with 103 ether.
    for value in ["1ether", "2ether"] {
        cmd.cast_fuse()
            .args(["send", ADDR2, "--value", value, "--private-key", PK1, "--rpc-url", rpc])
            .assert_success();
    }

    let mc3 = MULTICALL3_ADDRESS.to_string();
    let balance = format!("{mc3}::getEthBalance(address)(uint256):{ADDR2}");
    let block_number = format!("{mc3}::getBlockNumber()(uint256)");
    let fail = format!("{REVERTER}::fail()");
    let chain_id = format!("{mc3}::getChainId()");
    // Several return values print tab-separated; `blockhash(block.number)` is always zero.
    let block_and_aggregate =
        format!("{mc3}::blockAndAggregate((address,bytes)[])(uint256,bytes32,(bool,bytes)[]):[]");
    let calls = [&balance, &block_number, &fail, &chain_id, &block_and_aggregate];
    let multicall = |cmd: &mut foundry_test_utils::TestCommand| {
        cmd.cast_fuse().args(["multicall", "--rpc-url", rpc]);
        for call in calls {
            cmd.args(["--call", call]);
        }
    };

    multicall(&mut cmd);
    cmd.args(["--allow-failure", "--block", "1"])
        .assert_success()
        .stdout_eq(str![[r#"
101000000000000000000 [1.01e20]
1

0x0000000000000000000000000000000000000000000000000000000000007a69
1	0x0000000000000000000000000000000000000000000000000000000000000000	[]

"#]])
        .stderr_eq(str![[r#"
Warning: call 3 (0x00000000000000000000000000000000000000bb::fail()) reverted: nope

"#]]);

    multicall(&mut cmd);
    cmd.args(["--json", "--allow-failure"]).assert_json_stdout(str![[r#"
{
  "schema_version": 1,
  "success": true,
  "data": [
    {
      "success": true,
      "return_data": "0x00000000000000000000000000000000000000000000000595698248593c0000",
      "decoded": [
        "103000000000000000000"
      ]
    },
    {
      "success": true,
      "return_data": "0x0000000000000000000000000000000000000000000000000000000000000002",
      "decoded": [
        "2"
      ]
    },
    {
      "success": false,
      "return_data": "0x08c379a0000000000000000000000000000000000000000000000000000000000000002000000000000000000000000000000000000000000000000000000000000000046e6f706500000000000000000000000000000000000000000000000000000000",
      "error": "reverted: nope"
    },
    {
      "success": true,
      "return_data": "0x0000000000000000000000000000000000000000000000000000000000007a69"
    },
    {
      "success": true,
      "return_data": "0x0000000000000000000000000000000000000000000000000000000000000002000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000600000000000000000000000000000000000000000000000000000000000000000",
      "decoded": [
        "2",
        "0x0000000000000000000000000000000000000000000000000000000000000000",
        []
      ]
    }
  ],
  "errors": [],
  "warnings": []
}
"#]]);

    // Without --allow-failure, a reverted call fails the command and nothing reaches stdout.
    multicall(&mut cmd);
    cmd.assert_failure().stdout_eq(str![""]).stderr_eq(str![[r#"
Error: 1 of 5 calls failed; pass --allow-failure to report them per call
call 3 (0x00000000000000000000000000000000000000bb::fail()) reverted: nope

"#]]);

    multicall(&mut cmd);
    cmd.arg("--json").assert_json_stdout_with_status(false, str![[r#"
{
  "schema_version": 1,
  "success": false,
  "data": [
    {
      "success": true,
      "return_data": "0x00000000000000000000000000000000000000000000000595698248593c0000",
      "decoded": [
        "103000000000000000000"
      ]
    },
    {
      "success": true,
      "return_data": "0x0000000000000000000000000000000000000000000000000000000000000002",
      "decoded": [
        "2"
      ]
    },
    {
      "success": false,
      "return_data": "0x08c379a0000000000000000000000000000000000000000000000000000000000000002000000000000000000000000000000000000000000000000000000000000000046e6f706500000000000000000000000000000000000000000000000000000000",
      "error": "reverted: nope"
    },
    {
      "success": true,
      "return_data": "0x0000000000000000000000000000000000000000000000000000000000007a69"
    },
    {
      "success": true,
      "return_data": "0x0000000000000000000000000000000000000000000000000000000000000002000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000600000000000000000000000000000000000000000000000000000000000000000",
      "decoded": [
        "2",
        "0x0000000000000000000000000000000000000000000000000000000000000000",
        []
      ]
    }
  ],
  "errors": [
    {
      "level": "error",
      "code": "multicall.call_failed",
      "message": "1 of 5 calls failed; pass --allow-failure to report them per call"
    }
  ],
  "warnings": []
}
"#]]).stderr_eq(str![""]);

    // Without a contract at the Multicall3 address, its code runs through a state override.
    cmd.cast_fuse()
        .args(["multicall", "--rpc-url", rpc, "--call", &block_number])
        .args(["--multicall-address", "0x000000000000000000000000000000000000dEaD"])
        .assert_success()
        .stdout_eq(str![[r#"
2

"#]])
        .stderr_eq(str![[r#"
No contract at 0x000000000000000000000000000000000000dEaD at block latest; running Multicall3 through a state override

"#]]);
}
