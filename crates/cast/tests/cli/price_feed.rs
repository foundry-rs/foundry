//! Tests for `cast price-feed`.

use anvil::NodeConfig;
use foundry_test_utils::{TestCommand, str};

/// First Anvil account, which deploys and updates the mock feed.
const PK1: &str = "0xac0974bec39a17e36ba4a6b4d238ff944bacb478cbed5efcae784d7bf4f2ff80";
/// Mock aggregator deployed by the first Anvil account with nonce 0.
const FEED: &str = "0x5FbDB2315678afecb367f032d93F642f64180aa3";

fn price_feed<'a>(cmd: &'a mut TestCommand, rpc: &str, args: &[&str]) -> &'a mut TestCommand {
    cmd.cast_fuse().arg("price-feed").arg(FEED).args(args).args(["--rpc-url", rpc])
}

#[forgetest]
async fn price_feed_reads_rounds_and_flags_bad_answers(prj: _, cmd: _) {
    let (api, handle) = anvil::spawn(NodeConfig::test()).await;
    let rpc = &handle.http_endpoint();
    foundry_test_utils::util::initialize(prj.root());
    prj.add_source("MockAggregator.sol", include_str!("../fixtures/MockAggregator.sol"));
    cmd.args(["create", "--private-key", PK1, "--rpc-url", rpc, "--broadcast"])
        .arg("src/MockAggregator.sol:MockAggregator")
        .args(["--constructor-args", "8", "ETH / USD"])
        .assert_success();
    let mut set_round = |timestamp: u64, args: &[&str]| {
        api.evm_set_next_block_timestamp(timestamp).unwrap();
        cmd.cast_fuse()
            .args(["send", FEED, "setRound(uint80,int256,uint256,uint80)"])
            .args(args)
            .args(["--private-key", PK1, "--rpc-url", rpc])
            .assert_success();
    };

    // Each round lands in its own block, an hour apart: block 2 is healthy, block 3 is negative
    // and carries round 1's answer over, block 4 is dated after its block, and block 5 is
    // incomplete.
    set_round(2_000_000_000, &["1", "200012345678", "2000000000", "1"]);
    set_round(2_000_003_600, &["2", "-5", "2000003600", "1"]);
    set_round(2_000_007_200, &["3", "1", "2000007300", "3"]);
    set_round(2_000_010_800, &["4", "1", "0", "4"]);

    price_feed(&mut cmd, rpc, &["--block", "2"])
        .assert_success()
        .stdout_eq(str![[r#"
2000.12345678	1	2000000000	0	ETH / USD

"#]])
        .stderr_eq("");

    price_feed(&mut cmd, rpc, &["--block", "3"])
        .assert_success()
        .stdout_eq(str![[r#"
-0.00000005	2	2000003600	0	ETH / USD

"#]])
        .stderr_eq(str![[r#"
Warning: answer -5 is not positive
Warning: answer was carried over from round 1 into round 2

"#]]);

    cmd.cast_fuse()
        .args(["--json", "price-feed", FEED, "--block", "3", "--rpc-url", rpc])
        .assert_json_stdout(str![[r#"
{
  "schema_version": 1,
  "success": true,
  "data": {
    "feed": "0x5FbDB2315678afecb367f032d93F642f64180aa3",
    "description": "ETH / USD",
    "decimals": 8,
    "round_id": "2",
    "answer": "-5",
    "price": "-0.00000005",
    "started_at": "2000003600",
    "updated_at": "2000003600",
    "answered_in_round": "1",
    "age": 0,
    "block": 3,
    "block_timestamp": 2000003600
  },
  "errors": [],
  "warnings": [
    {
      "level": "warning",
      "code": "price_feed.non_positive_answer",
      "message": "answer -5 is not positive"
    },
    {
      "level": "warning",
      "code": "price_feed.carried_over_answer",
      "message": "answer was carried over from round 1 into round 2"
    }
  ]
}
"#]]);

    price_feed(&mut cmd, rpc, &["--block", "4"])
        .assert_success()
        .stdout_eq(str![[r#"
0.00000001	3	2000007300	-100	ETH / USD

"#]])
        .stderr_eq(str![[r#"
Warning: updatedAt 2000007300 is after the block timestamp 2000007200

"#]]);

    price_feed(&mut cmd, rpc, &[]).assert_failure().stderr_eq(str![[r#"
Error: round 4 of 0x5FbDB2315678afecb367f032d93F642f64180aa3 is not complete: updatedAt is 0

"#]]);

    // The age counts from the queried block, three hours after round 1.
    cmd.cast_fuse()
        .args(["--json", "price-feed", FEED, "--round", "1", "--rpc-url", rpc])
        .assert_json_stdout(str![[r#"
{
  "schema_version": 1,
  "success": true,
  "data": {
    "feed": "0x5FbDB2315678afecb367f032d93F642f64180aa3",
    "description": "ETH / USD",
    "decimals": 8,
    "round_id": "1",
    "answer": "200012345678",
    "price": "2000.12345678",
    "started_at": "2000000000",
    "updated_at": "2000000000",
    "answered_in_round": "1",
    "age": 10800,
    "block": 5,
    "block_timestamp": 2000010800
  },
  "errors": [],
  "warnings": []
}
"#]]);

    price_feed(&mut cmd, rpc, &["--round", "1", "--max-age", "10800"]).assert_success().stdout_eq(
        str![[r#"
2000.12345678	1	2000000000	10800	ETH / USD

"#]],
    );
    price_feed(&mut cmd, rpc, &["--round", "1", "--max-age", "10799"]).assert_failure().stderr_eq(
        str![[r#"
Error: answer of 0x5FbDB2315678afecb367f032d93F642f64180aa3 is 10800 seconds old, more than --max-age 10799

"#]],
    );

    price_feed(&mut cmd, rpc, &["--round", "7"]).assert_failure().stderr_eq(str![[r#"
Error: getRoundData(7) failed on 0x5FbDB2315678afecb367f032d93F642f64180aa3
...
"#]]);
}
