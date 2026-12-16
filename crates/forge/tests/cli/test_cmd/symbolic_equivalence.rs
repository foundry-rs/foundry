//! `forge equivalence` checks of two runtime bytecodes.

use foundry_compilers::artifacts::EvmVersion;
use foundry_evm::hardfork::TempoHardfork;
use foundry_test_utils::{forgetest, str, util::OutputExt};

// Returns `calldataload(4) + 1` with the addition's operands in either order.
const ADD_ONE: &str = "0x60043560010160005260206000f3";
const ADD_ONE_COMMUTED: &str = "0x60016004350160005260206000f3";
// Returns `calldataload(4) | 1`.
const OR_ONE: &str = "0x60043560011760005260206000f3";
// `sstore(0, calldataload(4))`, and the same followed by `sstore(1, 0)`.
const STORE: &str = "0x60043560005500";
const STORE_AND_CLEAR: &str = "0x600435600055600060015500";

#[forgetest]
fn equivalence_proves_commuted_addition(cmd: _) {
    let out = cmd
        .args(["equivalence", "--code-a", ADD_ONE, "--code-b", ADD_ONE_COMMUTED])
        .assert_success()
        .get_output()
        .stdout_lossy();
    assert!(out.contains("Equivalent: no explored input distinguishes"), "{out}");
}

#[forgetest]
fn equivalence_reports_replayed_counterexample(cmd: _) {
    let out = cmd
        .args(["equivalence", "--code-a", ADD_ONE, "--code-b", OR_ONE])
        .assert_failure()
        .get_output()
        .stdout_lossy();
    assert!(out.contains("Not equivalent: the contracts differ on calldata 0x"), "{out}");
    assert!(out.contains("code-a: returned 0x"), "{out}");
    assert!(out.contains("code-b: returned 0x"), "{out}");
}

#[forgetest]
fn equivalence_limits_calldata_to_signature(cmd: _) {
    let out = cmd
        .args([
            "equivalence",
            "--code-a",
            ADD_ONE,
            "--code-b",
            OR_ONE,
            "--sig",
            "f(uint256)",
            "--json",
        ])
        .assert_failure()
        .get_output()
        .stdout_lossy();
    let json: serde_json::Value = serde_json::from_str(out.trim()).unwrap();
    assert_eq!(json["status"], "not_equivalent");
    assert!(json["calldata"].as_str().unwrap().starts_with("0xb3de648b"), "{json}");
    assert_eq!(json["args"].as_array().unwrap().len(), 1);
}

#[forgetest]
fn equivalence_compares_storage_from_empty_or_symbolic_state(cmd: _) {
    // Clearing an empty slot changes nothing when storage starts empty.
    cmd.args(["equivalence", "--code-a", STORE, "--code-b", STORE_AND_CLEAR, "--empty-storage"])
        .assert_success();

    // From arbitrary storage, the default, slot 1 may hold a value that only the second code
    // clears.
    let out = cmd
        .forge_fuse()
        .args(["equivalence", "--code-a", STORE, "--code-b", STORE_AND_CLEAR])
        .assert_failure()
        .get_output()
        .stdout_lossy();
    assert!(out.contains("storage slot 0x1: code-a "), "{out}");
    assert!(out.contains(", code-b 0x0"), "{out}");
}

#[forgetest]
fn equivalence_finds_checked_overflow_in_solidity(prj: _, cmd: _) {
    prj.add_source(
        "Counters.sol",
        r#"
contract Checked {
    uint256 public x;
    function set(uint256 v) external { x = v; }
    function inc() external { x += 1; }
}

contract Unchecked {
    uint256 public x;
    function set(uint256 v) external { assembly { sstore(0, v) } }
    function inc() external { unchecked { x = x + 1; } }
}
"#,
    );
    let checked = cmd
        .args(["inspect", "Checked", "deployedBytecode"])
        .assert_success()
        .get_output()
        .stdout_lossy();
    let unchecked = cmd
        .forge_fuse()
        .args(["inspect", "Unchecked", "deployedBytecode"])
        .assert_success()
        .get_output()
        .stdout_lossy();
    let (checked, unchecked) = (checked.trim().to_string(), unchecked.trim().to_string());

    // From empty storage one call cannot overflow the counter.
    cmd.forge_fuse()
        .args(["equivalence", "--code-a", &checked, "--code-b", &unchecked, "--empty-storage"])
        .assert_success();

    // From arbitrary storage the checked increment reverts with Panic(0x11) where the other wraps.
    let out = cmd
        .forge_fuse()
        .args(["equivalence", "--code-a", &checked, "--code-b", &unchecked])
        .assert_failure()
        .get_output()
        .stdout_lossy();
    assert!(
        out.contains(
            "code-a: reverted with \
             0x4e487b710000000000000000000000000000000000000000000000000000000000000011"
        ),
        "{out}"
    );
    assert!(out.contains("code-b: returned no data"), "{out}");
}

fn deployed_bytecode(cmd: &mut foundry_test_utils::TestCommand, contract: &str) -> String {
    cmd.forge_fuse()
        .args(["inspect", contract, "deployedBytecode"])
        .assert_success()
        .get_output()
        .stdout_lossy()
        .trim()
        .to_string()
}

#[forgetest]
fn equivalence_compares_logs(prj: _, cmd: _) {
    prj.add_source(
        "Logs.sol",
        r#"
contract Emit {
    event Set(uint256 v);
    function set(uint256 v) external { emit Set(v); }
}

contract EmitOffByOne {
    event Set(uint256 v);
    function set(uint256 v) external { emit Set(v == 7 ? 8 : v); }
}

contract EmitAfterLoop {
    event Set(uint256 v);
    function set(uint256 v) external {
        uint256 w = v;
        for (uint256 i; i < 3; i++) {
            w = w ^ i ^ i;
        }
        emit Set(w);
    }
}
"#,
    );
    let emit = deployed_bytecode(&mut cmd, "Emit");
    let off_by_one = deployed_bytecode(&mut cmd, "EmitOffByOne");
    let after_loop = deployed_bytecode(&mut cmd, "EmitAfterLoop");

    let out = cmd
        .forge_fuse()
        .args(["equivalence", "--code-a", &emit, "--code-b", &off_by_one, "--sig", "set(uint256)"])
        .assert_failure()
        .get_output()
        .stdout_lossy();
    assert!(out.contains("args:   (7)"), "{out}");
    assert!(out.contains("code-a logs:"), "{out}");
    assert!(
        out.contains("data 0x0000000000000000000000000000000000000000000000000000000000000008"),
        "{out}"
    );

    // Spending more gas on the same events is not a difference.
    cmd.forge_fuse()
        .args(["equivalence", "--code-a", &emit, "--code-b", &after_loop, "--sig", "set(uint256)"])
        .assert_success();
}

#[forgetest]
fn equivalence_compares_balances_without_gas(prj: _, cmd: _) {
    prj.add_source(
        "Refunds.sol",
        r#"
contract Refund {
    function pay(uint256 amt) external {
        require(amt <= 100);
        (bool ok,) = msg.sender.call{value: amt}("");
        require(ok);
    }
}

contract RefundShort {
    function pay(uint256 amt) external {
        require(amt <= 100);
        (bool ok,) = msg.sender.call{value: amt == 42 ? 41 : amt}("");
        require(ok);
    }
}

contract RefundAfterLoop {
    function pay(uint256 amt) external {
        require(amt <= 100);
        uint256 x;
        for (uint256 i; i < 5; i++) {
            x += i;
        }
        (bool ok,) = msg.sender.call{value: amt + x - 10}("");
        require(ok);
    }
}

contract KeepChange {
    function buy() external payable {
        require(msg.value >= 10);
        (bool ok,) = msg.sender.call{value: msg.value - 10}("");
        require(ok);
    }
}

contract KeepAll {
    function buy() external payable {
        require(msg.value >= 10);
    }
}
"#,
    );
    let refund = deployed_bytecode(&mut cmd, "Refund");
    let short = deployed_bytecode(&mut cmd, "RefundShort");
    let after_loop = deployed_bytecode(&mut cmd, "RefundAfterLoop");
    let keep_change = deployed_bytecode(&mut cmd, "KeepChange");
    let keep_all = deployed_bytecode(&mut cmd, "KeepAll");

    let out = cmd
        .forge_fuse()
        .args([
            "equivalence",
            "--code-a",
            &refund,
            "--code-b",
            &short,
            "--sig",
            "pay(uint256)",
            "--promise-no-reent",
        ])
        .assert_failure()
        .get_output()
        .stdout_lossy();
    // The contract's balance is symbolic too, so the solver may also pick one that covers only
    // the shorter refund.
    assert!(out.contains("args:   (42)"), "{out}");

    // Gas is not priced, so a costlier refund of the same amount is equivalent.
    cmd.forge_fuse()
        .args([
            "equivalence",
            "--code-a",
            &refund,
            "--code-b",
            &after_loop,
            "--sig",
            "pay(uint256)",
            "--promise-no-reent",
        ])
        .assert_success();

    // Even a call that sends nothing lets the unknown callee send ether back, as in hevm, but
    // plain execution can't replay that, so the check is incomplete.
    cmd.forge_fuse()
        .args([
            "equivalence",
            "--code-a",
            &keep_change,
            "--code-b",
            &keep_all,
            "--sig",
            "buy()",
            "--promise-no-reent",
            "--value",
            "10",
        ])
        .assert_failure();
    let out = cmd
        .forge_fuse()
        .args([
            "equivalence",
            "--code-a",
            &keep_change,
            "--code-b",
            &keep_all,
            "--sig",
            "buy()",
            "--promise-no-reent",
            "--value",
            "25",
        ])
        .assert_failure()
        .get_output()
        .stdout_lossy();
    assert!(out.contains("Not equivalent"), "{out}");
}

// Fixing the caller and then reaching a CALL-family opcode on one side only must not make the
// two sides compare different caller accounts.
#[forgetest]
fn equivalence_fixed_caller_with_call_on_one_side(prj: _, cmd: _) {
    prj.add_source(
        "Gated.sol",
        r#"
contract GatedCall {
    function f() external {
        require(msg.sender == address(0xB0B));
        assembly {
            pop(staticcall(gas(), 0x4, 0, 0, 0, 0))
            sstore(0, caller())
        }
    }
}

contract Gated {
    function f() external {
        require(msg.sender == address(0xB0B));
        assembly {
            sstore(0, 0xB0B)
        }
    }
}

contract GatedOther {
    function f() external {
        require(msg.sender == address(0xB0B));
        assembly {
            sstore(0, 0xB0C)
        }
    }
}
"#,
    );
    let gated_call = deployed_bytecode(&mut cmd, "GatedCall");
    let gated = deployed_bytecode(&mut cmd, "Gated");
    let gated_other = deployed_bytecode(&mut cmd, "GatedOther");

    let out = cmd
        .forge_fuse()
        .args(["equivalence", "--code-a", &gated_call, "--code-b", &gated, "--sig", "f()"])
        .assert_success()
        .get_output()
        .stdout_lossy();
    assert!(out.contains("Equivalent: no explored input distinguishes"), "{out}");

    let out = cmd
        .forge_fuse()
        .args(["equivalence", "--code-a", &gated_call, "--code-b", &gated_other, "--sig", "f()"])
        .assert_failure()
        .get_output()
        .stdout_lossy();
    assert!(out.contains("Not equivalent"), "{out}");
}

// A replayed counterexample keeps the sender's modeled balance when the caller is settled, and
// paths that both revert compare only their revert data.
#[forgetest]
fn equivalence_fixed_caller_replays_balance_and_reverts(prj: _, cmd: _) {
    prj.add_source(
        "Fallbacks.sol",
        r#"
contract BalanceGated {
    fallback() external payable {
        if (tx.origin == msg.sender && msg.sender.balance > 10 && msg.sender == address(0xB0B)) {
            assembly {
                mstore(0, 1)
                return(0, 32)
            }
        }
    }
}

contract Silent {
    fallback() external payable {}
}
"#,
    );
    let gated = deployed_bytecode(&mut cmd, "BalanceGated");
    let silent = deployed_bytecode(&mut cmd, "Silent");
    let out = cmd
        .forge_fuse()
        .args([
            "equivalence",
            "--code-a",
            &gated,
            "--code-b",
            &silent,
            "--value",
            "1",
            "--calldata-lengths",
            "0",
        ])
        .assert_failure()
        .get_output()
        .stdout_lossy();
    assert!(out.contains("Not equivalent"), "{out}");

    // Reads 0xB0B's balance, branches on `caller() == 0xB0B`, and reverts empty either way.
    let out = cmd
        .forge_fuse()
        .args([
            "equivalence",
            "--code-a",
            "0x610b0b315033610b0b146010575f5ffd5b5f5ffd",
            "--code-b",
            "0x5f5ffd",
            "--calldata-lengths",
            "0",
        ])
        .assert_success()
        .get_output()
        .stdout_lossy();
    assert!(out.contains("Equivalent: no explored input distinguishes"), "{out}");

    // Only A succeeds, self-destructing to 0xB0B when it holds a balance and is the caller, so
    // replay must keep 0xB0B's modeled balance.
    let out = cmd
        .forge_fuse()
        .args([
            "equivalence",
            "--code-a",
            "0x610b0b31151533610b0b1416323314166016575f5ffd5b610b0bff",
            "--code-b",
            "0x5f5ffd",
            "--calldata-lengths",
            "0",
            "--value",
            "0",
        ])
        .assert_failure()
        .get_output()
        .stdout_lossy();
    assert!(out.contains("Not equivalent"), "{out}");

    // A reads 0xB0B's balance, then returns 0x01 when 0xB0B is the caller; B returns nothing.
    let out = cmd
        .forge_fuse()
        .args([
            "equivalence",
            "--code-a",
            "0x610b0b315033610b0b14600e57005b60015f5360015ff3",
            "--code-b",
            "0x00",
            "--calldata-lengths",
            "0",
        ])
        .assert_failure()
        .get_output()
        .stdout_lossy();
    assert!(out.contains("Not equivalent"), "{out}");

    // A fixes the caller to the default sender, whose balance the call value already changed,
    // and stops either way.
    let out = cmd
        .forge_fuse()
        .args([
            "equivalence",
            "--code-a",
            "0x33731804c8ab1f12e6bbf3894d4083f33e07309d1f3814601b57005b00",
            "--code-b",
            "0x00",
            "--calldata-lengths",
            "0",
            "--value",
            "1",
        ])
        .assert_success()
        .get_output()
        .stdout_lossy();
    assert!(out.contains("Equivalent: no explored input distinguishes"), "{out}");

    // Both succeed without a call value; only A self-destructs to 0xB0B when it is the caller
    // and holds a balance, so replay must keep 0xB0B's modeled balance.
    let out = cmd
        .forge_fuse()
        .args([
            "equivalence",
            "--code-a",
            "0x610b0b31151533610b0b141632331416601457005b610b0bff",
            "--code-b",
            "0x00",
            "--calldata-lengths",
            "0",
            "--value",
            "0",
        ])
        .assert_failure()
        .get_output()
        .stdout_lossy();
    assert!(out.contains("Not equivalent"), "{out}");
}

// hevm's equivalence cases: STATICCALL(gas, 0x1234, 0, size, 0, 0) with the size pushed by `size`,
// then revert with the call's return data.
fn static_call_then_revert(size: &str) -> String {
    format!("0x5f5f{size}5f6112345afa503d5f5f3e3d5ffd")
}

#[forgetest]
fn equivalence_treats_block_values_as_symbolic(cmd: _) {
    // sstore(1, 0) vs sstore(1, number()), and the same with timestamp().
    for code_b in ["0x43600155", "0x42600155"] {
        cmd.forge_fuse()
            .args(["equivalence", "--code-a", "0x5f600155", "--code-b", code_b])
            .assert_failure();
    }
}

#[forgetest]
fn equivalence_abstracts_calls_into_unknown_code(cmd: _) {
    let call = static_call_then_revert("5f");
    // The same call answers the same in both programs.
    cmd.args(["equivalence", "--code-a", &call, "--code-b", &format!("0x5b{}", &call[2..])])
        .assert_success();
    // A call with different calldata may answer differently, but plain execution can't replay
    // that answer, so the check is incomplete.
    cmd.forge_fuse()
        .args(["equivalence", "--code-a", &call, "--code-b", &static_call_then_revert("6001")])
        .assert_failure()
        .stderr_eq(str![[r#"
Error: equivalence check incomplete (Error): the solver's counterexample [..] did not replay concretely; it answers 2 calls into unknown code, depends on GAS[..]

"#]]);
}

#[forgetest]
fn equivalence_reads_calldata_past_its_end_as_zero(cmd: _) {
    // sstore(0, calldataload(2^256 - 1)) vs sstore(0, 0).
    let load = "0x7fffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff355f55";
    cmd.args(["equivalence", "--code-a", load, "--code-b", "0x5f5f55"]).assert_success();
}

#[forgetest]
fn equivalence_compares_modulo_gas_on_request(prj: _, cmd: _) {
    // mstore(x, mload(x)) for x = calldataload(0) runs out of gas for a large x, where stop
    // doesn't.
    let touch_memory = "0x5f3580519052600000";
    let out = cmd
        .args(["equivalence", "--code-a", touch_memory, "--code-b", "0x00"])
        .assert_failure()
        .get_output()
        .stdout_lossy();
    assert!(out.contains("code-a: ran out of gas"), "{out}");
    cmd.forge_fuse()
        .args(["equivalence", "--code-a", touch_memory, "--code-b", "0x00", "--ignore-out-of-gas"])
        .assert_success();

    // EIP-3860 halts `create(0, type(uint256).max, size)` for initcode above the limit before
    // the out-of-range offset runs out of gas, so the halt still counts modulo gas.
    prj.update_config(|config| config.code_size_limit = Some(24_576));
    let create_at = |size: &str| {
        format!(
            "0x61{size}7fffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff5ff000"
        )
    };
    cmd.forge_fuse()
        .args(["equivalence", "--code-a", &create_at("c000"), "--code-b", "0x00"])
        .arg("--ignore-out-of-gas")
        .assert_success();
    cmd.forge_fuse()
        .args(["equivalence", "--code-a", &create_at("c001"), "--code-b", "0x00"])
        .arg("--ignore-out-of-gas")
        .assert_failure()
        .stdout_eq(str![[r#"
Not equivalent: the contracts differ on calldata 0x
  sender 0x0000000000000000000000000000000000000000, value 0, block 0, timestamp 0
  code-a: reverted with no data
  code-b: returned no data
Explored [..]

"#]]);
    // The same create with a symbolic size above the limit, `calldataload(0) > 0xc000`.
    let symbolic_create = "0x5f358061c00010600b57005b7fffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff5ff000";
    cmd.forge_fuse()
        .args(["equivalence", "--code-a", symbolic_create, "--code-b", "0x00"])
        .arg("--ignore-out-of-gas")
        .assert_failure()
        .stderr_eq(str![[r#"
Error: equivalence check incomplete (Stuck): unsupported symbolic execution feature: symbolic CREATE initcode size beyond the EIP-3860 limit

"#]]);
    // A size beyond 64 bits runs out of gas before the limit check, `calldataload(0) > 2^64`.
    let out_of_gas_create = "0x5f35806801000000000000000010601257005b5f5ff000";
    cmd.forge_fuse()
        .args(["equivalence", "--code-a", out_of_gas_create, "--code-b", "0x00"])
        .arg("--ignore-out-of-gas")
        .assert_success();
}

#[forgetest]
fn equivalence_treats_unknown_code_as_symbolic(cmd: _) {
    // Returns `extcodesize(calldataload(0)) == 5`.
    let size_is_five = "0x5f353b6005145f5260205ff3";
    // Both codes read the same unknown account's size.
    cmd.args(["equivalence", "--code-a", size_is_five, "--code-b", "0x5b5f353b6005145f5260205ff3"])
        .assert_success();
    // Against returning zero: the size check above, the same with `extcodehash`, and the size
    // check of an address that equals one read before, 0xdead.
    for (code_a, code_b) in [
        (size_is_five, "0x60205ff3"),
        ("0x5f353f6005145f5260205ff3", "0x60205ff3"),
        (
            "0x61dead3b5061dead5f35146011575f5ffd5b5f353b6005145f5260205ff3",
            "0x61dead3b5061dead5f35146011575f5ffd5b60205ff3",
        ),
    ] {
        cmd.forge_fuse()
            .args(["equivalence", "--code-a", code_a, "--code-b", code_b])
            .assert_failure();
    }
}

#[forgetest]
fn equivalence_deletes_self_destructed_accounts(prj: _, cmd: _) {
    // Before Cancun, a self-destructed account is deleted with its storage at transaction end:
    // `sstore(0, 42)` followed by `selfdestruct(address())` against `sstore(0, 42)`, `stop`.
    prj.update_config(|config| config.evm_version = EvmVersion::Shanghai);
    let args = ["--value", "0", "--calldata-lengths", "0", "--empty-storage"];
    cmd.args(["equivalence", "--code-a", "0x602a60005530ff", "--code-b", "0x602a60005500"])
        .args(args)
        .assert_failure()
        .stdout_eq(str![[r#"
Not equivalent: the contracts differ on calldata 0x
  sender 0x0000000000000000000000000000000000000000, value 0, block 0, timestamp 0
  code-a: returned no data
  code-b: returned no data
  storage slot 0x0: code-a 0x0, code-b 0x2a
  account 0x7FA9385bE102ac3EAc297483Dd6233D62b3e1496: code-a nonce 0 code 0xc5d2460186f7233c927e7db2dcc703c0e500b653ca82273b7bfad8045d85a470, code-b nonce 0 code 0xac200f16708c3b5c9c2ebffbb1bc40de8df337d6389e49f6425292e9ae777d7e
Explored [..]

"#]]);
    // Deleting the account is the only difference: `if (selfbalance() == 0)
    // selfdestruct(address())` against `stop`.
    cmd.forge_fuse()
        .args(["equivalence", "--code-a", "0x4715600657005b30ff", "--code-b", "0x00"])
        .args(args)
        .assert_failure()
        .stdout_eq(str![[r#"
Not equivalent: the contracts differ on calldata 0x
  sender 0x0000000000000000000000000000000000000000, value 0, block 0, timestamp 0
  code-a: returned no data
  code-b: returned no data
  account 0x7FA9385bE102ac3EAc297483Dd6233D62b3e1496: code-a nonce 0 code 0xc5d2460186f7233c927e7db2dcc703c0e500b653ca82273b7bfad8045d85a470, code-b nonce 0 code 0xbc36789e7a1e281436464229828f817d6612f7b477d66591ff96a9e064bcc98a
Explored [..]

"#]]);
    // Both programs delete the account the same way.
    cmd.forge_fuse()
        .args(["equivalence", "--code-a", "0x602a60005530ff", "--code-b", "0x5b602a60005530ff"])
        .args(args)
        .assert_success();
    // A hardfork of another family can't run here, rather than falling back to `evm_version`.
    prj.update_config(|config| config.hardfork = Some(TempoHardfork::T3.into()));
    cmd.forge_fuse()
        .args(["equivalence", "--code-a", "0x602a60005530ff", "--code-b", "0x30ff"])
        .args(args)
        .assert_failure()
        .stderr_eq(str![[r#"
Error: forge equivalence only supports Ethereum hardforks, not `tempo:T3`

"#]]);
}

#[forgetest]
fn equivalence_proves_generic_call_forwarders(prj: _, cmd: _) {
    prj.add_source(
        "Forwarders.sol",
        r#"
contract Executor {
    function execute(address target, uint256 value, bytes calldata data)
        external
        payable
        returns (bool ok)
    {
        (ok,) = target.call{value: value}(data);
        if (!ok) {
            assembly {
                returndatacopy(0, 0, returndatasize())
                revert(0, returndatasize())
            }
        }
    }

    function relay(address target, bytes calldata data) external returns (bool ok) {
        (ok,) = target.call(data);
    }
}

contract Forwarder {
    function execute(address target, uint256 value, bytes calldata data)
        external
        payable
        returns (bool)
    {
        bytes memory payload = data;
        bool ok;
        assembly {
            ok := call(gas(), target, value, add(payload, 0x20), mload(payload), 0, 0)
            if iszero(ok) {
                let size := returndatasize()
                returndatacopy(0, 0, size)
                revert(0, size)
            }
        }
        return ok;
    }

    function relay(address target, bytes calldata data) external returns (bool ok) {
        assembly {
            let ptr := mload(0x40)
            calldatacopy(ptr, data.offset, data.length)
            ok := call(gas(), target, 0, ptr, data.length, 0, 0)
        }
    }
}
"#,
    );
    let executor = deployed_bytecode(&mut cmd, "Executor");
    let forwarder = deployed_bytecode(&mut cmd, "Forwarder");

    for sig in ["execute(address,uint256,bytes)", "relay(address,bytes)"] {
        cmd.forge_fuse()
            .args([
                "equivalence",
                "--code-a",
                &executor,
                "--code-b",
                &forwarder,
                "--sig",
                sig,
                "--promise-no-reent",
            ])
            .assert_success()
            .stdout_eq(str![[r#"
Equivalent: no explored input distinguishes the two contracts.
Explored [..]

"#]]);
    }
}

#[forgetest]
fn equivalence_treats_cheatcode_addresses_as_ordinary_external_accounts(prj: _, cmd: _) {
    prj.add_source(
        "CheatcodeTargets.sol",
        r#"
contract DirectExecutor {
    address constant VM = 0x7109709ECfa91a80626fF3989D68f67F5b1DD12D;
    address constant SVM = 0xF3993A62377BCd56AE39D773740A5390411E8BC9;
    address constant CONSOLE = 0x000000000000000000636F6e736F6c652e6c6f67;

    function forwardVm(uint256 value, bytes calldata data) external payable returns (bool ok) {
        (ok,) = VM.call{value: value}(data);
    }

    function forwardSvm(uint256 value, bytes calldata data) external payable returns (bool ok) {
        (ok,) = SVM.call{value: value}(data);
    }

    function forwardConsole(uint256 value, bytes calldata data) external payable returns (bool ok) {
        (ok,) = CONSOLE.call{value: value}(data);
    }

    function delegateVm(bytes calldata data) external returns (bool ok) {
        (ok,) = VM.delegatecall(data);
    }

    function warpAndRead() external returns (uint256) {
        (bool ok,) = VM.call(abi.encodeWithSignature("warp(uint256)", 123));
        require(ok);
        return block.timestamp;
    }

    function execute(address target, uint256 value, bytes calldata data) external payable {
        require(target != address(this));
        require(value <= address(this).balance);
        (bool ok,) = target.call{value: value}(data);
        require(ok);
    }

    function checkSender() external payable returns (uint256) {
        return 1;
    }

    function checkVmBalance(address target) external view returns (uint256) {
        require(target == VM);
        return target.balance;
    }

    function staticVm(bytes calldata data) external view returns (bool ok) {
        (ok,) = VM.staticcall(data);
    }

    function checkVmCodeHash(address target) external view returns (bytes32 hash) {
        require(target == VM);
        assembly {
            hash := extcodehash(target)
        }
    }

    function checkSvmCode() external view returns (uint256) {
        return SVM.code.length;
    }

    function callConsoleBadSelector() external returns (uint256) {
        (bool ok,) = CONSOLE.call(hex"deadbeef");
        return ok ? 1 : 0;
    }

    function callConsoleLog() external returns (uint256) {
        (bool ok,) = CONSOLE.call(abi.encodeWithSignature("log(string)", "hi"));
        return ok ? 1 : 0;
    }
}

contract DirectRelay {
    address constant VM = 0x7109709ECfa91a80626fF3989D68f67F5b1DD12D;
    address constant SVM = 0xF3993A62377BCd56AE39D773740A5390411E8BC9;
    address constant CONSOLE = 0x000000000000000000636F6e736F6c652e6c6f67;

    function forwardVm(uint256 value, bytes calldata data) external payable returns (bool ok) {
        assembly {
            let ptr := mload(0x40)
            calldatacopy(ptr, data.offset, data.length)
            ok := call(gas(), VM, value, ptr, data.length, 0, 0)
        }
    }

    function forwardSvm(uint256 value, bytes calldata data) external payable returns (bool ok) {
        assembly {
            let ptr := mload(0x40)
            calldatacopy(ptr, data.offset, data.length)
            ok := call(gas(), SVM, value, ptr, data.length, 0, 0)
        }
    }

    function forwardConsole(uint256 value, bytes calldata data) external payable returns (bool ok) {
        assembly {
            let ptr := mload(0x40)
            calldatacopy(ptr, data.offset, data.length)
            ok := call(gas(), CONSOLE, value, ptr, data.length, 0, 0)
        }
    }

    function delegateVm(bytes calldata data) external returns (bool ok) {
        assembly {
            let ptr := mload(0x40)
            calldatacopy(ptr, data.offset, data.length)
            ok := delegatecall(gas(), VM, ptr, data.length, 0, 0)
        }
    }

    function warpAndRead() external returns (uint256) {
        (bool ok,) = VM.call(abi.encodeWithSignature("warp(uint256)", 123));
        require(ok);
        return 123;
    }

    function execute(address target, uint256 value, bytes calldata data) external payable {
        require(target != address(this));
        require(value <= address(this).balance);
        if (target == VM && target.code.length == 0) {
            revert("blocked");
        }
        (bool ok,) = target.call{value: value}(data);
        require(ok);
    }

    function checkSender() external payable returns (uint256) {
        if (tx.origin == msg.sender && msg.sender.balance > 10 && msg.sender == VM) {
            return 2;
        }
        return 1;
    }

    function checkVmBalance(address target) external pure returns (uint256) {
        require(target == VM);
        return 1;
    }

    function staticVm(bytes calldata data) external view returns (bool ok) {
        assembly {
            let ptr := mload(0x40)
            calldatacopy(ptr, data.offset, data.length)
            ok := staticcall(gas(), VM, ptr, data.length, 0, 0)
        }
    }

    function checkVmCodeHash(address target) external pure returns (bytes32) {
        require(target == VM);
        return 0xb0450508e5a2349057c3b4c9c84524d62be4bb17e565dbe2df34725a26872291;
    }

    function checkSvmCode() external pure returns (uint256) {
        return 1;
    }

    function callConsoleBadSelector() external returns (uint256) {
        (bool ok,) = CONSOLE.call(hex"deadbeef");
        return ok ? 2 : 0;
    }

    function callConsoleLog() external returns (uint256) {
        (bool ok,) = CONSOLE.call(abi.encodeWithSignature("log(string)", "bye"));
        return ok ? 1 : 0;
    }
}

contract RevertedSubframeLogA {
    event E();

    function g() external {
        emit E();
        revert();
    }

    function f() external {
        try this.g() {} catch {}
    }
}

contract EmittedLogB {
    event E();

    function g() external {
        emit E();
        revert();
    }

    function f() external {
        emit E();
    }
}
"#,
    );
    let executor = deployed_bytecode(&mut cmd, "DirectExecutor");
    let relay = deployed_bytecode(&mut cmd, "DirectRelay");
    let reverted_log_a = deployed_bytecode(&mut cmd, "RevertedSubframeLogA");
    let emitted_log_b = deployed_bytecode(&mut cmd, "EmittedLogB");

    // Without `--promise-no-reent`, a state-changing CALL to `CHEATCODE_ADDRESS` stops as an
    // unknown external call rather than dispatching a cheatcode.
    cmd.forge_fuse()
        .args([
            "equivalence",
            "--code-a",
            &executor,
            "--code-b",
            &relay,
            "--sig",
            "forwardVm(uint256,bytes)",
        ])
        .assert_failure()
        .stderr_eq(str![[r#"
Error: equivalence check incomplete (Stuck): unsupported symbolic execution feature: CALL into unknown code, which may re-enter (pass --promise-no-reent)

"#]]);

    // A `DELEGATECALL` to `CHEATCODE_ADDRESS` stops as unknown external code instead of running the
    // one-byte cheatcode stub.
    cmd.forge_fuse()
        .args([
            "equivalence",
            "--code-a",
            &executor,
            "--code-b",
            &relay,
            "--sig",
            "delegateVm(bytes)",
        ])
        .assert_failure()
        .stderr_eq(str![[r#"
Error: equivalence check incomplete (Stuck): unsupported symbolic execution feature: DELEGATECALL or CALLCODE into unknown code

"#]]);

    // With `--promise-no-reent`, direct calls with symbolic value and calldata to
    // `CHEATCODE_ADDRESS`, `SYMBOLIC_VM_COMPAT_ADDRESS`, and `HARDHAT_CONSOLE_ADDRESS` are
    // abstracted identically.
    for sig in
        ["forwardVm(uint256,bytes)", "forwardSvm(uint256,bytes)", "forwardConsole(uint256,bytes)"]
    {
        cmd.forge_fuse()
            .args([
                "equivalence",
                "--code-a",
                &executor,
                "--code-b",
                &relay,
                "--sig",
                sig,
                "--promise-no-reent",
            ])
            .assert_success()
            .stdout_eq(str![[r#"
Equivalent: no explored input distinguishes the two contracts.
Explored [..]

"#]]);
    }

    // Calling `CHEATCODE_ADDRESS` with a Foundry cheatcode selector (`warp(uint256)`) does not
    // mutate the symbolic block environment, and replays concretely as an ordinary empty-account
    // call.
    cmd.forge_fuse()
        .args([
            "equivalence",
            "--code-a",
            &executor,
            "--code-b",
            &relay,
            "--sig",
            "warpAndRead()",
            "--promise-no-reent",
        ])
        .assert_failure()
        .stdout_eq(str![[r#"
Not equivalent: the contracts differ on calldata 0x[..]
  args:   ()
  sender [..], value 0, block [..], timestamp [..]
  code-a: returned 0x[..]
  code-b: returned 0x000000000000000000000000000000000000000000000000000000000000007b
Explored [..]

"#]]);

    // Diverging only when `target == CHEATCODE_ADDRESS && target.code.length == 0` finds the exact
    // counterexample and replays concretely with `CHEATCODE_ADDRESS` having empty code.
    cmd.forge_fuse()
        .args([
            "equivalence",
            "--code-a",
            &executor,
            "--code-b",
            &relay,
            "--sig",
            "execute(address,uint256,bytes)",
            "--promise-no-reent",
        ])
        .assert_failure()
        .stdout_eq(str![[r#"
Not equivalent: the contracts differ on calldata 0x[..]
  args:   (0x7109709ECfa91a80626fF3989D68f67F5b1DD12D, [..])
  sender [..], value [..], block [..], timestamp [..]
  code-a: returned no data
  code-b: reverted with 0x08c379a000000000000000000000000000000000000000000000000000000000000000200000000000000000000000000000000000000000000000000000000000000007626c6f636b656400000000000000000000000000000000000000000000000000
Explored [..]

"#]]);

    // `CHEATCODE_ADDRESS` can hold a nonzero balance and act as `msg.sender` in a counterexample
    // without triggering EIP-3607 caller-with-code rejection during concrete replay.
    cmd.forge_fuse()
        .args([
            "equivalence",
            "--code-a",
            &executor,
            "--code-b",
            &relay,
            "--sig",
            "checkSender()",
            "--value",
            "1",
        ])
        .assert_failure()
        .stdout_eq(str![[r#"
Not equivalent: the contracts differ on calldata 0x[..]
  args:   ()
  sender 0x7109709ECfa91a80626fF3989D68f67F5b1DD12D, value 1, block [..], timestamp [..]
  code-a: returned 0x0000000000000000000000000000000000000000000000000000000000000001
  code-b: returned 0x0000000000000000000000000000000000000000000000000000000000000002
Explored [..]

"#]]);

    // `BALANCE` on `CHEATCODE_ADDRESS` is symbolic and replays concretely as zero on the unfunded
    // empty account.
    cmd.forge_fuse()
        .args([
            "equivalence",
            "--code-a",
            &executor,
            "--code-b",
            &relay,
            "--sig",
            "checkVmBalance(address)",
        ])
        .assert_failure()
        .stdout_eq(str![[r#"
Not equivalent: the contracts differ on calldata 0x[..]
  args:   (0x7109709ECfa91a80626fF3989D68f67F5b1DD12D)
  sender [..], value 0, block [..], timestamp [..]
  code-a: returned 0x0000000000000000000000000000000000000000000000000000000000000000
  code-b: returned 0x0000000000000000000000000000000000000000000000000000000000000001
Explored [..]

"#]]);

    // A `STATICCALL` to `CHEATCODE_ADDRESS` is abstracted as an ordinary read-only external call
    // without needing `--promise-no-reent`.
    cmd.forge_fuse()
        .args([
            "equivalence",
            "--code-a",
            &executor,
            "--code-b",
            &relay,
            "--sig",
            "staticVm(bytes)",
        ])
        .assert_success()
        .stdout_eq(str![[r#"
Equivalent: no explored input distinguishes the two contracts.
Explored [..]

"#]]);

    // `EXTCODEHASH` on `CHEATCODE_ADDRESS` is symbolic rather than `CHEATCODE_CONTRACT_HASH`, and
    // replays concretely as zero on the empty account.
    cmd.forge_fuse()
        .args([
            "equivalence",
            "--code-a",
            &executor,
            "--code-b",
            &relay,
            "--sig",
            "checkVmCodeHash(address)",
        ])
        .assert_failure()
        .stdout_eq(str![[r#"
Not equivalent: the contracts differ on calldata 0x[..]
  args:   (0x7109709ECfa91a80626fF3989D68f67F5b1DD12D)
  sender [..], value 0, block [..], timestamp [..]
  code-a: returned 0x0000000000000000000000000000000000000000000000000000000000000000
  code-b: returned 0xb0450508e5a2349057c3b4c9c84524d62be4bb17e565dbe2df34725a26872291
Explored [..]

"#]]);

    // `SYMBOLIC_VM_COMPAT_ADDRESS` does not expose a synthetic one-byte `EXTCODESIZE` in
    // equivalence mode, and replays concretely with empty code.
    cmd.forge_fuse()
        .args(["equivalence", "--code-a", &executor, "--code-b", &relay, "--sig", "checkSvmCode()"])
        .assert_failure()
        .stdout_eq(str![[r#"
Not equivalent: the contracts differ on calldata 0x[..]
  args:   ()
  sender [..], value 0, block [..], timestamp [..]
  code-a: returned 0x0000000000000000000000000000000000000000000000000000000000000000
  code-b: returned 0x0000000000000000000000000000000000000000000000000000000000000001
Explored [..]

"#]]);

    // `HARDHAT_CONSOLE_ADDRESS` is not intercepted in symbolic execution or concrete replay: an
    // undecodable selector (`0xdeadbeef`) replays as an ordinary call to an empty external account
    // without reverting, and distinct `console.log` payloads neither short-circuit as `Equivalent`
    // symbolically nor emit synthetic `LogCollector` console events during concrete replay.
    cmd.forge_fuse()
        .args([
            "equivalence",
            "--code-a",
            &executor,
            "--code-b",
            &relay,
            "--sig",
            "callConsoleBadSelector()",
            "--promise-no-reent",
        ])
        .assert_failure()
        .stdout_eq(str![[r#"
Not equivalent: the contracts differ on calldata 0x[..]
  args:   ()
  sender [..], value 0, block [..], timestamp [..]
  code-a: returned 0x0000000000000000000000000000000000000000000000000000000000000001
  code-b: returned 0x0000000000000000000000000000000000000000000000000000000000000002
Explored [..]

"#]]);
    cmd.forge_fuse()
        .args([
            "equivalence",
            "--code-a",
            &executor,
            "--code-b",
            &relay,
            "--sig",
            "callConsoleLog()",
            "--promise-no-reent",
        ])
        .assert_failure()
        .stderr_eq(str![[r#"
Error: equivalence check incomplete (Error): the solver's counterexample 0x[..] did not replay concretely; it answers 2 calls into unknown code, depends on GAS[..]

"#]]);

    // Concrete replay drops logs emitted inside reverted subframes (`try this.g() {} catch {}`),
    // matching symbolic execution rather than `LogCollector`'s unfiltered capture.
    cmd.forge_fuse()
        .args([
            "equivalence",
            "--code-a",
            &reverted_log_a,
            "--code-b",
            &emitted_log_b,
            "--sig",
            "f()",
        ])
        .assert_failure()
        .stdout_eq(str![[r#"
Not equivalent: the contracts differ on calldata 0x[..]
  args:   ()
  sender [..], value [..], block [..], timestamp [..]
  code-a: returned no data
  code-b: returned no data
  code-a logs:
    (none)
  code-b logs:
    [..] topics [0x92bbf6e823a631f3c8e09b1c8df90f378fb56f7fbc9701827e1ff8aad7f6a028] data 0x
Explored [..]

"#]]);

    // Top-frame reverts carrying Forge's `MAGIC_ASSUME` (`FOUNDRY::ASSUME`) or `MAGIC_SKIP`
    // (`FOUNDRY::SKIP`) magic bytes are ordinary reverts in equivalence mode, not discarded runs.
    for (magic_revert, expected_hex) in [
        ("0x6e464f554e4452593a3a415353554d455f52600f6011fd", "0x464f554e4452593a3a415353554d45"),
        ("0x6c464f554e4452593a3a534b49505f52600d6013fd", "0x464f554e4452593a3a534b4950"),
    ] {
        let out = cmd
            .forge_fuse()
            .args(["equivalence", "--code-a", magic_revert, "--code-b", "0x00"])
            .assert_failure()
            .get_output()
            .stdout_lossy();
        assert!(out.contains("Not equivalent:"), "unexpected stdout: {out}");
        assert!(
            out.contains(&format!("code-a: reverted with {expected_hex}")),
            "expected {expected_hex} in stdout: {out}"
        );
    }
}
