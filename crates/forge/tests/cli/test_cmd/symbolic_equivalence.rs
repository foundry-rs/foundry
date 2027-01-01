//! `forge equivalence` checks of two runtime bytecodes.

use foundry_compilers::artifacts::EvmVersion;
use foundry_evm::hardfork::TempoHardfork;
use foundry_evm_networks::NetworkConfigs;
use foundry_test_utils::{TestCommand, forgetest, str, util::OutputExt};
use std::time::{Duration, Instant};

#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;

// Returns `calldataload(4) + 1` with the addition's operands in either order.
const ADD_ONE: &str = "0x60043560010160005260206000f3";
const ADD_ONE_COMMUTED: &str = "0x60016004350160005260206000f3";
// Returns `calldataload(4) | 1`.
const OR_ONE: &str = "0x60043560011760005260206000f3";
// `sstore(0, calldataload(4))`, and the same followed by `sstore(1, 0)`.
const STORE: &str = "0x60043560005500";
const STORE_AND_CLEAR: &str = "0x600435600055600060015500";

fn equivalence<'a>(
    cmd: &'a mut TestCommand,
    code_a: &str,
    code_b: &str,
    args: &[&str],
) -> &'a mut TestCommand {
    cmd.forge_fuse().args(["equivalence", "--code-a", code_a, "--code-b", code_b]).args(args)
}

fn assert_equivalent(cmd: &mut TestCommand, code_a: &str, code_b: &str, args: &[&str]) {
    equivalence(cmd, code_a, code_b, args).assert_success().stdout_eq(str![[r#"
Equivalent: no explored input distinguishes the two contracts.
Explored [..]

"#]]);
}

/// Asserts a replayed counterexample and returns stdout.
fn not_equivalent(cmd: &mut TestCommand, code_a: &str, code_b: &str, args: &[&str]) -> String {
    let out = equivalence(cmd, code_a, code_b, args).assert_failure().get_output().stdout_lossy();
    assert!(out.contains("Not equivalent: the contracts differ on calldata 0x"), "{out}");
    out
}

fn deployed_bytecodes<const N: usize>(cmd: &mut TestCommand, contracts: [&str; N]) -> [String; N] {
    contracts.map(|contract| {
        cmd.forge_fuse()
            .args(["inspect", contract, "deployedBytecode"])
            .assert_success()
            .get_output()
            .stdout_lossy()
            .trim()
            .to_string()
    })
}

#[forgetest]
fn equivalence_proves_and_refutes_add_one(cmd: _) {
    assert_equivalent(&mut cmd, ADD_ONE, ADD_ONE_COMMUTED, &[]);

    let out = not_equivalent(&mut cmd, ADD_ONE, OR_ONE, &[]);
    assert!(out.contains("code-a: returned 0x"), "{out}");
    assert!(out.contains("code-b: returned 0x"), "{out}");

    // `--sig` limits the calldata to the signature.
    let out = equivalence(&mut cmd, ADD_ONE, OR_ONE, &["--sig", "f(uint256)", "--json"])
        .assert_failure()
        .get_output()
        .stdout_lossy();
    let json: serde_json::Value = serde_json::from_str(out.trim()).unwrap();
    assert_eq!(json["status"], "not_equivalent");
    assert!(json["calldata"].as_str().unwrap().starts_with("0xb3de648b"), "{json}");
    assert_eq!(json["args"].as_array().unwrap().len(), 1);
}

// These codes compute words that nest so many operations that walking them recursively needs more
// stack than the main thread has left.
#[forgetest]
fn equivalence_compares_deeply_nested_results(prj: _, cmd: _) {
    // The second code adds one to the result of the first.
    let pair = |code: &str| ["", "600101"].map(|add_one| format!("0x{code}{add_one}5f5260205ff3"));
    let args = ["--calldata-lengths", "32"];

    // `h = (~h) ** 32`, 500 times from `h = x`. Each power expands into multiplications.
    let [code_a, code_b] = pair(&format!("5f35{}", "196020900a".repeat(500)));
    equivalence(&mut cmd, &code_a, &code_b, &args).assert_failure().stdout_eq(str![[r#"
Not equivalent: the contracts differ on calldata 0x0000000000000000000000000000000000000000000000000000000000000000
  sender 0x0000000000000000000000000000000000000000, value 0, block 0, timestamp 0
  code-a: returned 0xc9597394c8e4e25644ebe38015cd460000060f00000002000000000100000000
  code-b: returned 0xc9597394c8e4e25644ebe38015cd460000060f00000002000000000100000001
Explored [..]

"#]]);

    prj.update_config(|config| config.symbolic.max_depth = 1_000_000);

    // `storage[i] = i` for `i` from 30000 down to 1, then `h = storage[x]`, plus one unless
    // `h == x`.
    let [code_a, code_b] = pair("6175305b808055600190038061000357505f35805481811461001f576001015b");
    equivalence(&mut cmd, &code_a, &code_b, &args).assert_failure().stdout_eq(str![[r#"
Not equivalent: the contracts differ on calldata 0x0000000000000000000000000000000000000000000000000000000000000000
  sender 0x0000000000000000000000000000000000000000, value 0, block 0, timestamp 0
  code-a: returned 0x0000000000000000000000000000000000000000000000000000000000000000
  code-b: returned 0x0000000000000000000000000000000000000000000000000000000000000001
Explored [..]

"#]]);

    // `h = iszero((i < x) * h)` for `i` from 25000 down to 1, for an `x` above 0xffff, which
    // decides every comparison. Both codes branch on `h` and return `x`.
    let [code_a, code_b] =
        pair("5f3561ffff811161000c57005b5f6161a85b9082821002159060019003806100115750610027575b");
    equivalence(&mut cmd, &code_a, &code_b, &args).assert_failure().stdout_eq(str![[r#"
Not equivalent: the contracts differ on calldata 0x0000000000000000000000000000000000000000000000000000000000010000
  sender 0x0000000000000000000000000000000000000000, value 0, block 0, timestamp 0
  code-a: returned 0x0000000000000000000000000000000000000000000000000000000000010000
  code-b: returned 0x0000000000000000000000000000000000000000000000000000000000010001
Explored [..]

"#]]);

    // `h = i - h` for `i` from 40000 down to 1, starting from `h = x`, plus one unless
    // `h == 0x1234`, which holds for a single `x` that the solver has to find.
    let [code_a, code_b] =
        pair("5f35619c405b90810390600190038061000557506112348114610020576001015b");
    equivalence(&mut cmd, &code_a, &code_b, &args).assert_failure().stdout_eq(str![[r#"
Not equivalent: the contracts differ on calldata 0x0000000000000000000000000000000000000000000000000000000000006054
  sender 0x0000000000000000000000000000000000000000, value 0, block 0, timestamp 0
  code-a: returned 0x0000000000000000000000000000000000000000000000000000000000001234
  code-b: returned 0x0000000000000000000000000000000000000000000000000000000000001235
Explored [..]

"#]]);

    // The same from 1500, in the innermost of 150 nested calls, which take most of the stack. The
    // second calldata word counts the calls.
    let [code_a, code_b] = pair(
        "5f35602035806096146023576001016020525f5260205f60405f5f305af15060205ff3\
         5b506105dc5b9081039060019003806028575061123481146041576001015b",
    );
    equivalence(&mut cmd, &code_a, &code_b, &args).assert_failure().stdout_eq(str![[r#"
Not equivalent: the contracts differ on calldata 0x0000000000000000000000000000000000000000000000000000000000001522
  sender 0x0000000000000000000000000000000000000000, value 0, block 0, timestamp 0
  code-a: returned 0x0000000000000000000000000000000000000000000000000000000000001234
  code-b: returned 0x0000000000000000000000000000000000000000000000000000000000001235
Explored [..]

"#]]);

    // A read from 30000 nested mappings, also in the innermost call: `slot = keccak256(17 . slot)`
    // from slot 7, and `storage[slot]` after a write to `keccak256(x . 5)`.
    let [code_a, code_b] = pair(
        "5f35602035806096146023576001016020525f5260205f60405f5f305af15060205ff3\
         5b505060076175305b9060205260115f5260405f2090600190038061002b57505f355f52\
         6005602052600160405f205554",
    );
    equivalence(&mut cmd, &code_a, &code_b, &args).assert_failure().stdout_eq(str![[r#"
Not equivalent: the contracts differ on calldata 0x0000000000000000000000000000000000000000000000000000000000000000
  sender 0x0000000000000000000000000000000000000000, value 0, block 0, timestamp 0
  code-a: returned 0x0000000000000000000000000000000000000000000000000000000000000000
  code-b: returned 0x0000000000000000000000000000000000000000000000000000000000000001
Explored [..]

"#]]);
}

#[forgetest]
fn equivalence_compares_storage_from_empty_or_symbolic_state(cmd: _) {
    // Clearing an empty slot changes nothing when storage starts empty.
    assert_equivalent(&mut cmd, STORE, STORE_AND_CLEAR, &["--empty-storage"]);

    // From arbitrary storage, the default, slot 1 may hold a value that only the second code
    // clears.
    let out = not_equivalent(&mut cmd, STORE, STORE_AND_CLEAR, &[]);
    assert!(out.contains("storage slot 0x1: code-a "), "{out}");
    assert!(out.contains(", code-b 0x0"), "{out}");

    // So may a slot whose key depends on raw calldata, a block value or another slot, even where
    // any value of that input will do: `if (sload(key) != 0) revert(0, 32)` for the keys
    // `calldataload(32)`, `prevrandao()`, `blobbasefee()` and `sload(0) + 1`, each against
    // `revert(0, 0)`.
    for code_a in [
        "0x6020355461000d5760006000fd5b60206000fd",
        "0x445461000b5760006000fd5b60206000fd",
        "0x4a5461000b5760006000fd5b60206000fd",
        "0x5f546001015461000f5760006000fd5b60206000fd",
    ] {
        equivalence(&mut cmd, code_a, "0x60006000fd", &[]).assert_failure().stdout_eq(str![[r#"
Not equivalent: the contracts differ on calldata 0x
  sender 0x0000000000000000000000000000000000000000, value 0, block 0, timestamp 0
  code-a: reverted with 0x0000000000000000000000000000000000000000000000000000000000000000
  code-b: reverted with no data
Explored [..]

"#]]);
    }
}

// Checked against unchecked arithmetic, and reads of aliased mapping keys.
#[forgetest]
fn equivalence_compares_solidity_storage_accesses(prj: _, cmd: _) {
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
    prj.add_source(
        "Registry.sol",
        r#"
abstract contract Registry {
    mapping(address => uint256) idOf;
    mapping(uint256 => uint256) dataOf;

    function load(uint256 raw) internal view returns (uint256 again) {
        uint256 id = idOf[address(uint160(raw))];
        // Reaches `id` through the key of another read before constraining it directly.
        require(dataOf[id] > 5);
        require(id != 0);
        assembly {
            mstore(0, raw)
            mstore(32, idOf.slot)
            again := sload(keccak256(0, 64))
        }
    }
}

contract Clean is Registry {
    function probe(uint256 raw) external view returns (bool) {
        require(raw < 2 ** 160);
        return load(raw) == 0;
    }
}

contract CleanFalse is Registry {
    function probe(uint256 raw) external view returns (bool) {
        require(raw < 2 ** 160);
        load(raw);
        return false;
    }
}

contract Dirty is Registry {
    function probe(uint256 raw) external view returns (bool) {
        return load(raw) == 0;
    }
}

contract DirtyFalse is Registry {
    function probe(uint256 raw) external view returns (bool) {
        load(raw);
        return false;
    }
}
"#,
    );
    let [checked, unchecked, clean, clean_false, dirty, dirty_false] = deployed_bytecodes(
        &mut cmd,
        ["Checked", "Unchecked", "Clean", "CleanFalse", "Dirty", "DirtyFalse"],
    );

    // From empty storage one call cannot overflow the counter.
    assert_equivalent(&mut cmd, &checked, &unchecked, &["--empty-storage"]);

    // From arbitrary storage the checked increment reverts with Panic(0x11) where the other wraps.
    let out = not_equivalent(&mut cmd, &checked, &unchecked, &[]);
    assert!(
        out.contains(
            "code-a: reverted with \
             0x4e487b710000000000000000000000000000000000000000000000000000000000000011"
        ),
        "{out}"
    );
    assert!(out.contains("code-b: returned no data"), "{out}");

    // Both reads load the same slot, which is not zero.
    assert_equivalent(&mut cmd, &clean, &clean_false, &["--sig", "probe(uint256)"]);
    // With dirty upper bits, the raw word addresses another slot.
    not_equivalent(&mut cmd, &dirty, &dirty_false, &["--sig", "probe(uint256)"]);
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
    let [emit, off_by_one, after_loop] =
        deployed_bytecodes(&mut cmd, ["Emit", "EmitOffByOne", "EmitAfterLoop"]);
    let sig = ["--sig", "set(uint256)"];

    let out = not_equivalent(&mut cmd, &emit, &off_by_one, &sig);
    assert!(out.contains("args:   (7)"), "{out}");
    assert!(out.contains("code-a logs:"), "{out}");
    assert!(
        out.contains("data 0x0000000000000000000000000000000000000000000000000000000000000008"),
        "{out}"
    );

    // Spending more gas on the same events is not a difference.
    assert_equivalent(&mut cmd, &emit, &after_loop, &sig);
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
    let [refund, short, after_loop, keep_change, keep_all] = deployed_bytecodes(
        &mut cmd,
        ["Refund", "RefundShort", "RefundAfterLoop", "KeepChange", "KeepAll"],
    );
    let pay = ["--sig", "pay(uint256)", "--promise-no-reent"];

    let out = not_equivalent(&mut cmd, &refund, &short, &pay);
    // The contract's balance is symbolic too, so the solver may also pick one that covers only
    // the shorter refund.
    assert!(out.contains("args:   (42)"), "{out}");

    // Gas is not priced, so a costlier refund of the same amount is equivalent.
    assert_equivalent(&mut cmd, &refund, &after_loop, &pay);

    // Even a call that sends nothing lets the unknown callee send ether back, as in hevm, but
    // plain execution can't replay that, so the check is incomplete.
    equivalence(
        &mut cmd,
        &keep_change,
        &keep_all,
        &["--sig", "buy()", "--promise-no-reent", "--value", "10"],
    )
    .assert_failure();
    not_equivalent(
        &mut cmd,
        &keep_change,
        &keep_all,
        &["--sig", "buy()", "--promise-no-reent", "--value", "25"],
    );
}

// Fixing the caller and then reaching a CALL-family opcode on one side only must not make the
// two sides compare different caller accounts. A replayed counterexample keeps the sender's
// modeled balance when the caller is settled, and paths that both revert compare only their
// revert data.
#[forgetest]
fn equivalence_fixed_caller_calls_balances_and_reverts(prj: _, cmd: _) {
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
    let [gated_call, gated, gated_other, balance_gated, silent] = deployed_bytecodes(
        &mut cmd,
        ["GatedCall", "Gated", "GatedOther", "BalanceGated", "Silent"],
    );

    assert_equivalent(&mut cmd, &gated_call, &gated, &["--sig", "f()"]);
    not_equivalent(&mut cmd, &gated_call, &gated_other, &["--sig", "f()"]);

    not_equivalent(&mut cmd, &balance_gated, &silent, &["--value", "1", "--calldata-lengths", "0"]);

    // Reads 0xB0B's balance, branches on `caller() == 0xB0B`, and reverts empty either way.
    assert_equivalent(
        &mut cmd,
        "0x610b0b315033610b0b146010575f5ffd5b5f5ffd",
        "0x5f5ffd",
        &["--calldata-lengths", "0"],
    );

    // Only A succeeds, self-destructing to 0xB0B when it holds a balance and is the caller, so
    // replay must keep 0xB0B's modeled balance.
    not_equivalent(
        &mut cmd,
        "0x610b0b31151533610b0b1416323314166016575f5ffd5b610b0bff",
        "0x5f5ffd",
        &["--calldata-lengths", "0", "--value", "0"],
    );

    // A reads 0xB0B's balance, then returns 0x01 when 0xB0B is the caller; B returns nothing.
    not_equivalent(
        &mut cmd,
        "0x610b0b315033610b0b14600e57005b60015f5360015ff3",
        "0x00",
        &["--calldata-lengths", "0"],
    );

    // A fixes the caller to the default sender, whose balance the call value already changed,
    // and stops either way.
    assert_equivalent(
        &mut cmd,
        "0x33731804c8ab1f12e6bbf3894d4083f33e07309d1f3814601b57005b00",
        "0x00",
        &["--calldata-lengths", "0", "--value", "1"],
    );

    // Both succeed without a call value; only A self-destructs to 0xB0B when it is the caller
    // and holds a balance, so replay must keep 0xB0B's modeled balance.
    not_equivalent(
        &mut cmd,
        "0x610b0b31151533610b0b141632331416601457005b610b0bff",
        "0x00",
        &["--calldata-lengths", "0", "--value", "0"],
    );

    // The caller may differ from Foundry's default sender, whose account is not the caller's:
    // A returns the default sender's balance, B the caller's.
    let push_sender = "731804c8ab1f12e6bbf3894d4083f33e07309d1f38";
    not_equivalent(
        &mut cmd,
        &format!("0x{push_sender}315f5260205ff3"),
        "0x33315f5260205ff3",
        &["--calldata-lengths", "0"],
    );

    // B reads the caller's balance only when the caller is the default sender, so both return
    // the default sender's balance.
    assert_equivalent(
        &mut cmd,
        &format!("0x{push_sender}315f5260205ff3"),
        &format!("0x33{push_sender}14603357{push_sender}316036565b33315b5f5260205ff3"),
        &["--calldata-lengths", "0", "--value", "0"],
    );

    // Both create a child that self-destructs 1 wei to `d`; A then returns the caller's balance
    // change when the caller is `d`, B returns zero. A read through the caller must see the
    // refund to `d` whether or not `d` is the default sender.
    for d in [&push_sender[2..], "1111111111111111111111111111111111111111"] {
        let prefix = format!("0x33317573{d}ff5f526016600a6001f050");
        equivalence(
            &mut cmd,
            &format!("{prefix}33310373{d}3314025f5260205ff3"),
            &format!("{prefix}505f5f5260205ff3"),
            &["--calldata-lengths", "0", "--value", "1"],
        )
        .assert_failure();
    }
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
        equivalence(&mut cmd, "0x5f600155", code_b, &[]).assert_failure();
    }

    // `return gaslimit() == 30000000 && blobbasefee() == 7` vs `return 0`: the replay runs with
    // both values of the model, although its call may use more gas than that block gas limit.
    let block = "0x456301c9c380144a600714165f5260205ff3";
    let found = equivalence(&mut cmd, block, "0x5f5f5260205ff3", &["--json"])
        .assert_failure()
        .get_output()
        .stdout_lossy();
    let found: serde_json::Value = serde_json::from_str(found.trim()).unwrap();
    assert_eq!(found["status"], "not_equivalent", "{found}");
    assert_eq!(found["env"]["gas_limit"], "0x1c9c380", "{found}");
    assert_eq!(found["env"]["blob_basefee"], "0x7", "{found}");
}

#[forgetest]
fn equivalence_abstracts_calls_into_unknown_code(cmd: _) {
    let call = static_call_then_revert("5f");
    // The same call answers the same in both programs.
    assert_equivalent(&mut cmd, &call, &format!("0x5b{}", &call[2..]), &[]);
    // A call with different calldata may answer differently, but plain execution can't replay
    // that answer, so the check is incomplete.
    equivalence(&mut cmd, &call, &static_call_then_revert("6001"), &[])
        .assert_failure()
        .stderr_eq(str![[r#"
Error: equivalence check incomplete (Error): the solver's counterexample [..] did not replay concretely; it answers 2 calls into unknown code, depends on GAS[..]

"#]]);
}

#[forgetest]
fn equivalence_reads_calldata_past_its_end_as_zero(cmd: _) {
    // sstore(0, calldataload(2^256 - 1)) vs sstore(0, 0).
    let load = "0x7fffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff355f55";
    assert_equivalent(&mut cmd, load, "0x5f5f55", &[]);

    // calldatacopy(0, 0, 32) vs mstore(0, calldataload(0)), each before return(0, 32), where
    // calldata is the first 4 bytes of a symbolic word.
    let copy = "0x60205f5f3760205ff3";
    assert_equivalent(&mut cmd, copy, "0x5f355f5260205ff3", &["--calldata-lengths", "4"]);

    // The copy of 32 bytes of calldata vs the copy in a call to itself with the first 4 of them.
    let call_copy = "0x366004146019575f355f5260205f60045f305afa5060205ff35b60205f5f3760205ff3";
    not_equivalent(&mut cmd, copy, call_copy, &["--calldata-lengths", "32"]);
}

#[forgetest]
fn equivalence_loop_bound_ignores_constant_loops(prj: _, cmd: _) {
    prj.update_config(|config| config.symbolic.loop_bound = Some(1));

    // Stops if `calldataload(4)` is zero. Otherwise, counts down from three and then returns the
    // word plus one or, in the other code, the word or'ed with one.
    let [add_one, or_one] = ["01", "17"]
        .map(|op| format!("0x60043580600857005b60035b6001900380600b57506001{op}60005260206000f3"));
    not_equivalent(&mut cmd, &add_one, &or_one, &[]);
}

#[forgetest]
fn equivalence_compares_inputs_beside_an_endless_path(cmd: _) {
    // For x = calldataload(0), both loop forever if x == 1 and otherwise return x == 7 vs 0.
    let seven = "0x5f35806001146012576007145f5260205ff35b601256";
    let zero = "0x5f3580600114601157505f5f5260205ff35b601156";
    let out = not_equivalent(&mut cmd, seven, zero, &[]);
    assert!(
        out.contains(
            "differ on calldata 0x0000000000000000000000000000000000000000000000000000000000000007"
        ),
        "{out}"
    );
    // The same code with an unreachable byte: the endless path leaves the check incomplete.
    equivalence(&mut cmd, zero, &format!("{zero}00"), &[]).assert_failure().stderr_eq(str![[r#"
Error: equivalence check incomplete (Stuck): symbolic depth limit exceeded ([..])

"#]]);
}

#[forgetest]
fn equivalence_compares_modulo_gas_on_request(prj: _, cmd: _) {
    // mstore(x, mload(x)) for x = calldataload(0) runs out of gas for a large x, where stop
    // doesn't.
    let touch_memory = "0x5f3580519052600000";
    let out = not_equivalent(&mut cmd, touch_memory, "0x00", &[]);
    assert!(out.contains("code-a: ran out of gas"), "{out}");
    let ignore_oog = ["--ignore-out-of-gas"];
    assert_equivalent(&mut cmd, touch_memory, "0x00", &ignore_oog);
    // Returning `mload(32 MiB) + 1` differs from returning 0, but the replay can't pay for it.
    let distant_word = "0x6302000000516001015f5260205ff3";
    equivalence(&mut cmd, distant_word, "0x5f5f5260205ff3", &ignore_oog)
        .assert_failure()
        .stderr_eq(str![[r#"
Error: equivalence check incomplete (Error): the solver's counterexample 0x did not replay concretely; it runs out of gas

"#]]);

    // EIP-3860 halts `create(0, type(uint256).max, size)` for initcode above the limit before
    // the out-of-range offset runs out of gas, so the halt still counts modulo gas.
    prj.update_config(|config| config.code_size_limit = Some(24_576));
    let create_at = |size: &str| {
        format!(
            "0x61{size}7fffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff5ff000"
        )
    };
    assert_equivalent(&mut cmd, &create_at("c000"), "0x00", &ignore_oog);
    equivalence(&mut cmd, &create_at("c001"), "0x00", &ignore_oog).assert_failure().stdout_eq(
        str![[r#"
Not equivalent: the contracts differ on calldata 0x
  sender 0x0000000000000000000000000000000000000000, value 0, block 0, timestamp 0
  code-a: reverted with no data
  code-b: returned no data
Explored [..]

"#]],
    );
    // The same create with a symbolic size above the limit, `calldataload(0) > 0xc000`.
    let symbolic_create = "0x5f358061c00010600b57005b7fffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff5ff000";
    equivalence(&mut cmd, symbolic_create, "0x00", &ignore_oog).assert_failure().stderr_eq(str![[
        r#"
Error: equivalence check incomplete (Stuck): unsupported symbolic execution feature: symbolic CREATE initcode size beyond the EIP-3860 limit

"#
    ]]);
    // A size beyond 64 bits runs out of gas before the limit check, `calldataload(0) > 2^64`.
    let out_of_gas_create = "0x5f35806801000000000000000010601257005b5f5ff000";
    assert_equivalent(&mut cmd, out_of_gas_create, "0x00", &ignore_oog);

    // `returndatacopy(type(uint256).max, 0, 1)` halts on the empty return data before the
    // out-of-range destination runs out of gas.
    let copy_past_end =
        "0x60015f7fffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff3e00";
    equivalence(&mut cmd, copy_past_end, "0x00", &ignore_oog).assert_failure().stdout_eq(str![[
        r#"
Not equivalent: the contracts differ on calldata 0x
  sender 0x0000000000000000000000000000000000000000, value 0, block 0, timestamp 0
  code-a: reverted with no data
  code-b: returned no data
Explored [..]

"#
    ]]);
    // A size beyond 64 bits runs out of gas first, `returndatacopy(0, 0, 2^64)`.
    assert_equivalent(&mut cmd, "0x680100000000000000005f5f3e00", "0x00", &ignore_oog);

    // `return staticcall(gas(), address(), 0, 1, 0, 0)` against `return 1`. The static frame, which
    // has calldata, halts on the value of `call(gas(), 0, 1, type(uint256).max, 1, 0, 0)` before
    // the out-of-range input runs out of gas.
    let static_value = "0x366012575f5f60015f305afa5f5260205ff35b5f5f60015f1960015f5af100";
    equivalence(&mut cmd, static_value, "0x60015f5260205ff3", &ignore_oog)
        .assert_failure()
        .stdout_eq(str![[r#"
Not equivalent: the contracts differ on calldata 0x
  sender 0x0000000000000000000000000000000000000000, value 0, block 0, timestamp 0
  code-a: returned 0x0000000000000000000000000000000000000000000000000000000000000000
  code-b: returned 0x0000000000000000000000000000000000000000000000000000000000000001
Explored [..]

"#]]);
}

// `forge inspect` prints no code for an interface or an abstract contract.
#[forgetest]
fn equivalence_rejects_empty_code(cmd: _) {
    equivalence(&mut cmd, "0x", "0x", &[]).assert_failure().stderr_eq(str![[r#"
Error: --code-a is empty

"#]]);
}

#[forgetest]
fn equivalence_rejects_delegation_designators(cmd: _) {
    // Execution follows a designator, `0xef0100` and an address, to the delegate's code. evm2
    // rejects any other code with the prefix `0xef01`.
    equivalence(&mut cmd, "0xef0100", "0xfe", &[]).assert_failure().stderr_eq(str![[r#"
Error: --code-a is not valid runtime bytecode

Context:
- Eip7702 is not 23 bytes long

"#]]);
    let designator = "0xef01001111111111111111111111111111111111111111";
    equivalence(&mut cmd, "0xfe", designator, &[]).assert_failure().stderr_eq(str![[r#"
Error: --code-b is an EIP-7702 delegation designator; pass the code it delegates to instead

"#]]);
    // Other code that starts with 0xef halts at this undefined opcode.
    assert_equivalent(&mut cmd, "0xef00", "0xfe", &[]);
}

#[forgetest]
fn equivalence_keeps_symbolic_initcode_size(cmd: _) {
    // `create(0, 0, size)` of the initcode `sstore(0, codesize())`, once for the size
    // `4 + (callvalue() & 7)` and once for its maximum.
    let create = |size: &str| format!("0x63385f550060e01b5f52{size}5f5ff000");
    equivalence(&mut cmd, &create("34600716600401"), &create("600b"), &[])
        .assert_failure()
        .stdout_eq(str![[r#"
Not equivalent: the contracts differ on calldata 0x
  sender 0x0000000000000000000000000000000000000000, value 0, block 0, timestamp 0
  code-a: returned no data
  code-b: returned no data
  storage slot 0x0 of 0x5615dEB798BB3E4dFa0139dFa1b3D433Cc23b72f: code-a 0x4, code-b 0xb
Explored [..]

"#]]);
}

#[forgetest]
fn equivalence_treats_unknown_code_as_symbolic(cmd: _) {
    // Returns `extcodesize(calldataload(0)) == 5`.
    let size_is_five = "0x5f353b6005145f5260205ff3";
    // Both codes read the same unknown account's size.
    assert_equivalent(&mut cmd, size_is_five, "0x5b5f353b6005145f5260205ff3", &[]);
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
        equivalence(&mut cmd, code_a, code_b, &[]).assert_failure();
    }
}

#[forgetest]
fn equivalence_treats_slot_number_as_symbolic(prj: _, cmd: _) {
    prj.update_config(|config| config.evm_version = EvmVersion::Amsterdam);
    // Returns `slotnum() == 5` against zero.
    let slot_is_five = "0x4b6005145f5260205ff3";
    equivalence(&mut cmd, slot_is_five, "0x60205ff3", &[]).assert_failure().stdout_eq(str![[r#"
Not equivalent: the contracts differ on calldata 0x
  sender 0x0000000000000000000000000000000000000000, value 0, block 0, timestamp 0
  slot number 5
  code-a: returned 0x0000000000000000000000000000000000000000000000000000000000000001
  code-b: returned 0x0000000000000000000000000000000000000000000000000000000000000000
Explored [..]

"#]]);
    // Slot numbers fit in 64 bits: returns `slotnum() >> 64` against zero.
    assert_equivalent(&mut cmd, "0x4b60401c5f5260205ff3", "0x60205ff3", &[]);
    // Before Amsterdam the opcode is undefined, like INVALID.
    prj.update_config(|config| config.evm_version = EvmVersion::Osaka);
    assert_equivalent(&mut cmd, slot_is_five, "0xfe", &[]);
}

#[forgetest]
fn equivalence_treats_blob_hashes_as_unknown(prj: _, cmd: _) {
    // Return `blobhash(0)`, `blobhash(1)`, and `blobhash(calldataload(0))`.
    let first_hash = "0x5f495f5260205ff3";
    let second_hash = "0x6001495f5260205ff3";
    let hash_at_input = "0x5f35495f5260205ff3";
    let zero = "0x60205ff3";
    // The transaction may carry blobs, but replay has none.
    for (code_a, code_b) in [(first_hash, zero), (hash_at_input, zero), (first_hash, second_hash)] {
        equivalence(&mut cmd, code_a, code_b, &[]).assert_failure().stderr_eq(str![[r#"
Error: equivalence check incomplete (Error): the solver's counterexample 0x did not replay concretely; it depends on blob hashes

"#]]);
    }
    // Both codes read the same hash, also at an index that is only equal on a path:
    // `blobhash(calldataload(0) == calldataload(32) ? calldataload(32) : calldataload(0))`.
    assert_equivalent(&mut cmd, first_hash, "0x5b5f495f5260205ff3", &[]);
    let hash_at_equal_input = "0x602035805f3514600d57505f355b495f5260205ff3";
    assert_equivalent(&mut cmd, hash_at_input, hash_at_equal_input, &[]);
    // `blobhash(0) + (calldataload(0) == 5)` against `2 * blobhash(0)` differs without blobs too,
    // which replay confirms.
    let out = not_equivalent(
        &mut cmd,
        "0x5f356005145f49015f5260205ff3",
        "0x5f495f49015f5260205ff3",
        &["--calldata-lengths", "32"],
    );
    assert!(out.contains(&format!("calldata 0x{:064x}\n", 5)), "{out}");
    // Before Cancun the opcode is undefined, like INVALID.
    prj.update_config(|config| config.evm_version = EvmVersion::Shanghai);
    assert_equivalent(&mut cmd, first_hash, "0xfe", &[]);
}

#[forgetest]
fn equivalence_treats_transient_storage_at_entry_as_unknown(prj: _, cmd: _) {
    // Earlier calls of the transaction may have written transient storage, also when persistent
    // storage is still empty, but replay starts with none: `tload(0)` against zero and `tload(1)`.
    let entry = "0x5f5c5f5260205ff3";
    for (code_b, args) in [
        ("0x60205ff3", &[][..]),
        ("0x60205ff3", &["--empty-storage"]),
        ("0x60015c5f5260205ff3", &[]),
    ] {
        equivalence(&mut cmd, entry, code_b, args).assert_failure().stderr_eq(str![[r#"
Error: equivalence check incomplete (Error): the solver's counterexample 0x did not replay concretely; it depends on transient storage at entry

"#]]);
    }
    // `tload(0) != 0 ? 1 : calldataload(0) == 5` against zero also differs without a transient
    // value, which replay confirms.
    let out = not_equivalent(
        &mut cmd,
        "0x5f5c60105760055f35145f5260205ff35b60015f5260205ff3",
        "0x60205ff3",
        &["--calldata-lengths", "32"],
    );
    assert!(out.contains(&format!("calldata 0x{:064x}\n", 5)), "{out}");

    prj.add_source(
        "Transient.sol",
        r#"
contract Reader {
    fallback() external {
        assembly {
            mstore(0, tload(0))
            return(0, 32)
        }
    }
}

contract Frames {
    uint256 public transient entry;

    function setAndRevert(uint256 value) external {
        entry = value;
        revert();
    }

    function reverted(uint256 value) external returns (uint256) {
        try this.setAndRevert(value) {} catch {}
        return entry;
    }

    function viewed() external view returns (uint256) {
        return this.entry();
    }

    function delegated() external returns (uint256) {
        (, bytes memory data) = address(new Reader()).delegatecall("");
        return abi.decode(data, (uint256));
    }

    function overwritten(uint256 x, uint256 y) external returns (uint256 value) {
        assembly {
            tstore(x, 7)
            value := tload(y)
        }
    }

    function created() external returns (uint256) {
        (, bytes memory data) = address(new Reader()).call("");
        return abi.decode(data, (uint256));
    }

    function salted(bytes32 salt) external returns (uint256) {
        (, bytes memory data) = address(new Reader{salt: salt}()).call("");
        return abi.decode(data, (uint256));
    }
}

contract Direct {
    uint256 transient entry;

    function reverted(uint256) external view returns (uint256) {
        return entry;
    }

    function viewed() external view returns (uint256) {
        return entry;
    }

    function delegated() external returns (uint256) {
        new Reader();
        return entry;
    }

    function overwritten(uint256 x, uint256 y) external view returns (uint256 value) {
        assembly {
            value := tload(y)
        }
        if (x == y) value = 7;
    }

    function created() external returns (uint256) {
        new Reader();
        return 0;
    }

    function salted(bytes32 salt) external returns (uint256) {
        new Reader{salt: salt}();
        return 0;
    }
}

contract Swapped {
    uint256 transient entry;

    function reverted(uint256) external pure returns (uint256) {
        return 0;
    }

    function viewed() external pure returns (uint256) {
        return 0;
    }

    function delegated() external returns (uint256) {
        new Reader();
        return 0;
    }

    function overwritten(uint256 x, uint256 y) external pure returns (uint256) {
        return x == y ? 7 : 0;
    }

    function created() external returns (uint256) {
        new Reader();
        return entry;
    }

    function salted(bytes32 salt) external returns (uint256) {
        new Reader{salt: salt}();
        return entry;
    }
}

contract Guarded {
    bool transient locked;
    uint256 public total;

    modifier nonReentrant() {
        require(!locked);
        locked = true;
        _;
        locked = false;
    }

    function add(uint256 amount) external nonReentrant returns (uint256) {
        total += amount;
        return total;
    }
}
"#,
    );
    // Every frame at the contracts' account reads the same values, which reverts bring back, while
    // accounts created in the call start with none.
    let [frames, direct, swapped] = deployed_bytecodes(&mut cmd, ["Frames", "Direct", "Swapped"]);
    for sig in [
        "reverted(uint256)",
        "viewed()",
        "delegated()",
        "overwritten(uint256,uint256)",
        "created()",
        "salted(bytes32)",
    ] {
        let args = ["--sig", sig, "--value", "0"];
        assert_equivalent(&mut cmd, &frames, &direct, &args);
        equivalence(&mut cmd, &frames, &swapped, &args).assert_failure().stderr_eq(str![[r#"
Error: equivalence check incomplete (Error): the solver's counterexample 0x[..] did not replay concretely; it [..]depends on transient storage at entry

"#]]);
    }
    // A lock in transient storage may be taken at entry, for both builds alike.
    let [unoptimized] = deployed_bytecodes(&mut cmd, ["Guarded"]);
    prj.update_config(|config| config.optimizer = Some(true));
    let [optimized] = deployed_bytecodes(&mut cmd, ["Guarded"]);
    assert_ne!(unoptimized, optimized);
    assert_equivalent(&mut cmd, &unoptimized, &optimized, &[]);
}

#[forgetest]
fn equivalence_models_block_hashes(cmd: _) {
    // Equal block numbers have one hash: `blockhash(number - 1)`, also written as
    // `blockhash(~(~number + 1))`.
    let parent = "0x60014303405f5260205ff3";
    assert_equivalent(&mut cmd, parent, "0x431960010119405f5260205ff3", &[]);
    // The hashes of two blocks may differ, which replay confirms: `blockhash(number - 1)` against
    // `blockhash(number - 2)`, each multiplied by `number > 2` so that both blocks exist.
    let parent_after_two = "0x600243116001430340025f5260205ff3";
    not_equivalent(&mut cmd, parent_after_two, "0x600243116002430340025f5260205ff3", &[]);
    // The current block and `number - 257` read zero, but `number - 256` does not.
    for code_a in ["0x43405f5260205ff3", "0x6101014303405f5260205ff3"] {
        assert_equivalent(&mut cmd, code_a, "0x60205ff3", &[]);
    }
    not_equivalent(&mut cmd, "0x6101004303405f5260205ff3", "0x60205ff3", &[]);
    // `blockhash(n)` of an input `n` against `n < number && number - n <= 256 ? blockhash(n) : 0`.
    let checked = "0x435f3510156018576101005f354303116018575f35405f525b60205ff3";
    assert_equivalent(&mut cmd, "0x5f35405f5260205ff3", checked, &[]);
    // The solver may pick any hash, such as in `blockhash(number - 1) == 5`, but replay has its
    // own.
    equivalence(&mut cmd, "0x60056001430340145f5260205ff3", "0x60205ff3", &[])
        .assert_failure()
        .stderr_eq(str![[r#"
Error: equivalence check incomplete (Error): the solver's counterexample 0x did not replay concretely; it depends on block hashes

"#]]);
}

#[forgetest]
fn equivalence_deletes_self_destructed_accounts(prj: _, cmd: _) {
    // Before Cancun, a self-destructed account is deleted with its storage at transaction end:
    // `sstore(0, 42)` followed by `selfdestruct(address())` against `sstore(0, 42)`, `stop`.
    prj.update_config(|config| config.evm_version = EvmVersion::Shanghai);
    let args = ["--value", "0", "--calldata-lengths", "0", "--empty-storage"];
    equivalence(&mut cmd, "0x602a60005530ff", "0x602a60005500", &args).assert_failure().stdout_eq(
        str![[r#"
Not equivalent: the contracts differ on calldata 0x
  sender 0x0000000000000000000000000000000000000000, value 0, block 0, timestamp 0
  code-a: returned no data
  code-b: returned no data
  storage slot 0x0: code-a 0x0, code-b 0x2a
  account 0x7FA9385bE102ac3EAc297483Dd6233D62b3e1496: code-a nonce 0 code 0xc5d2460186f7233c927e7db2dcc703c0e500b653ca82273b7bfad8045d85a470, code-b nonce 1 code 0xac200f16708c3b5c9c2ebffbb1bc40de8df337d6389e49f6425292e9ae777d7e
Explored [..]

"#]],
    );
    // Deleting the account is the only difference: `if (selfbalance() == 0)
    // selfdestruct(address())` against `stop`.
    equivalence(&mut cmd, "0x4715600657005b30ff", "0x00", &args).assert_failure().stdout_eq(str![[
        r#"
Not equivalent: the contracts differ on calldata 0x
  sender 0x0000000000000000000000000000000000000000, value 0, block 0, timestamp 0
  code-a: returned no data
  code-b: returned no data
  account 0x7FA9385bE102ac3EAc297483Dd6233D62b3e1496: code-a nonce 0 code 0xc5d2460186f7233c927e7db2dcc703c0e500b653ca82273b7bfad8045d85a470, code-b nonce 1 code 0xbc36789e7a1e281436464229828f817d6612f7b477d66591ff96a9e064bcc98a
Explored [..]

"#
    ]]);
    // Both programs delete the account the same way.
    assert_equivalent(&mut cmd, "0x602a60005530ff", "0x5b602a60005530ff", &args);
    // A hardfork of another family can't run here, rather than falling back to `evm_version`.
    prj.update_config(|config| config.hardfork = Some(TempoHardfork::T3.into()));
    equivalence(&mut cmd, "0x602a60005530ff", "0x30ff", &args).assert_failure().stderr_eq(str![[
        r#"
Error: forge equivalence only supports Ethereum hardforks, not `tempo:T3`

"#
    ]]);
}

#[forgetest]
fn equivalence_follows_amsterdam_ether_rules(prj: _, cmd: _) {
    let args = ["--value", "0", "--calldata-lengths", "0", "--promise-no-reent"];
    // These codes stop unless the contract holds the ether that they send. Creates a contract with
    // 1 wei that self-destructs to its creator against to 0xdead, then self-destructs to 0xdead.
    let routed = [
        "0x47600114600857005b6133ff5f526002601e6001f061deadff",
        "0x47600114600857005b6361deadff5f526004601c6001f061deadff",
    ];
    // Sends 1 wei twice against 2 wei once to 0xdead, unless it has code.
    let split = [
        "0x61dead3b600247101715600e57005b5f5f5f5f600161dead5af1505f5f5f5f600161dead5af15000",
        "0x61dead3b600247101715600e57005b5f5f5f5f600261dead5af15000",
    ];
    // Creates a contract with 1 wei that self-destructs to itself, and returns its balance against
    // zero. If the creation fails, both return the balance of the zero address.
    let kept = [
        "0x47600557005b6130ff5f526002601e6001f0315f5260205ff3",
        "0x47600557005b6130ff5f526002601e6001f080159031025f5260205ff3",
    ];
    // Calls unknown code before against after 1 wei goes to a new contract, which sends it back.
    let bounced = [
        "0x3447151715600957005b70685f5f5f5f34335af1005f5260096017f35f526011600f5ff080602957005b5f5f5f5f5f61beef5af1505f5f5f5f6001855af15000",
        "0x3447151715600957005b70685f5f5f5f34335af1005f5260096017f35f526011600f5ff080602957005b5f5f5f5f6001855af1505f5f5f5f5f61beef5af15000",
    ];
    prj.update_config(|config| config.evm_version = EvmVersion::Osaka);
    for [code_a, code_b] in [routed, split, kept, bounced] {
        assert_equivalent(&mut cmd, code_a, code_b, &args);
    }

    // From Amsterdam onward each transfer emits a log (EIP-7708).
    prj.update_config(|config| config.evm_version = EvmVersion::Amsterdam);
    equivalence(&mut cmd, routed[0], routed[1], &args).assert_failure().stdout_eq(str![[r#"
Not equivalent: the contracts differ on calldata 0x
  sender [..], value 0, block 0, timestamp 0
  slot number 0
  code-a: returned no data
  code-b: returned no data
  code-a logs:
    0xffffFFFfFFffffffffffffffFfFFFfffFFFfFFfE topics [0xddf252ad1be2c89b69c2b068fc378daa952ba7f163c4a11628f55a4df523b3ef, 0x0000000000000000000000007fa9385be102ac3eac297483dd6233d62b3e1496, 0x0000000000000000000000005615deb798bb3e4dfa0139dfa1b3d433cc23b72f] data 0x0000000000000000000000000000000000000000000000000000000000000001
    0xffffFFFfFFffffffffffffffFfFFFfffFFFfFFfE topics [0xddf252ad1be2c89b69c2b068fc378daa952ba7f163c4a11628f55a4df523b3ef, 0x0000000000000000000000005615deb798bb3e4dfa0139dfa1b3d433cc23b72f, 0x0000000000000000000000007fa9385be102ac3eac297483dd6233d62b3e1496] data 0x0000000000000000000000000000000000000000000000000000000000000001
    0xffffFFFfFFffffffffffffffFfFFFfffFFFfFFfE topics [0xddf252ad1be2c89b69c2b068fc378daa952ba7f163c4a11628f55a4df523b3ef, 0x0000000000000000000000007fa9385be102ac3eac297483dd6233d62b3e1496, 0x000000000000000000000000000000000000000000000000000000000000dead] data 0x0000000000000000000000000000000000000000000000000000000000000001
  code-b logs:
    0xffffFFFfFFffffffffffffffFfFFFfffFFFfFFfE topics [0xddf252ad1be2c89b69c2b068fc378daa952ba7f163c4a11628f55a4df523b3ef, 0x0000000000000000000000007fa9385be102ac3eac297483dd6233d62b3e1496, 0x0000000000000000000000005615deb798bb3e4dfa0139dfa1b3d433cc23b72f] data 0x0000000000000000000000000000000000000000000000000000000000000001
    0xffffFFFfFFffffffffffffffFfFFFfffFFFfFFfE topics [0xddf252ad1be2c89b69c2b068fc378daa952ba7f163c4a11628f55a4df523b3ef, 0x0000000000000000000000005615deb798bb3e4dfa0139dfa1b3d433cc23b72f, 0x000000000000000000000000000000000000000000000000000000000000dead] data 0x0000000000000000000000000000000000000000000000000000000000000001
Explored [..]

"#]]);
    equivalence(&mut cmd, split[0], split[1], &args).assert_failure().stdout_eq(str![[r#"
Not equivalent: the contracts differ on calldata 0x
  sender [..], value 0, block 0, timestamp 0
  slot number 0
  code-a: returned no data
  code-b: returned no data
  code-a logs:
    0xffffFFFfFFffffffffffffffFfFFFfffFFFfFFfE topics [0xddf252ad1be2c89b69c2b068fc378daa952ba7f163c4a11628f55a4df523b3ef, 0x0000000000000000000000007fa9385be102ac3eac297483dd6233d62b3e1496, 0x000000000000000000000000000000000000000000000000000000000000dead] data 0x0000000000000000000000000000000000000000000000000000000000000001
    0xffffFFFfFFffffffffffffffFfFFFfffFFFfFFfE topics [0xddf252ad1be2c89b69c2b068fc378daa952ba7f163c4a11628f55a4df523b3ef, 0x0000000000000000000000007fa9385be102ac3eac297483dd6233d62b3e1496, 0x000000000000000000000000000000000000000000000000000000000000dead] data 0x0000000000000000000000000000000000000000000000000000000000000001
  code-b logs:
    0xffffFFFfFFffffffffffffffFfFFFfffFFFfFFfE topics [0xddf252ad1be2c89b69c2b068fc378daa952ba7f163c4a11628f55a4df523b3ef, 0x0000000000000000000000007fa9385be102ac3eac297483dd6233d62b3e1496, 0x000000000000000000000000000000000000000000000000000000000000dead] data 0x0000000000000000000000000000000000000000000000000000000000000002
Explored [..]

"#]]);
    // A contract that self-destructs to itself keeps its balance (EIP-8246).
    equivalence(&mut cmd, kept[0], kept[1], &args).assert_failure().stdout_eq(str![[r#"
Not equivalent: the contracts differ on calldata 0x
  sender [..], value 0, block 0, timestamp 0
  slot number 0
  code-a: returned 0x0000000000000000000000000000000000000000000000000000000000000001
  code-b: returned 0x0000000000000000000000000000000000000000000000000000000000000000
Explored [..]

"#]]);
    // The unknown code may emit a log before or after those of the transfers.
    equivalence(&mut cmd, bounced[0], bounced[1], &args).assert_failure().stderr_eq(str![[r#"
Error: equivalence check incomplete (Error): the solver's counterexample 0x did not replay concretely; it answers 2 calls into unknown code[..]

"#]]);
    // Sends its ether to 0xdead unless the timestamp is zero, by a product against by a branch,
    // then emits a log. A transfer of no ether emits none.
    let chosen = [
        "0x5f5f5f5f421515470261dead5af15f5fa000",
        "0x426012575f5f5f5f5f61dead5af15f5fa0005b5f5f5f5f4761dead5af15f5fa000",
    ];
    // Pays the sender, then the rest to 0xdead by creating a contract that self-destructs to it.
    // One code leaves the new address on the stack.
    let forced = [
        "0x5f5f5f5f42335af1506361deadff5f526004601c47f000",
        "0x5f5f5f5f42335af1506361deadff5f526004601c47f05000",
    ];
    for [code_a, code_b] in [chosen, forced] {
        assert_equivalent(&mut cmd, code_a, code_b, &args);
    }
    // Sends its ether to 0xdead before against after a log, unless 0xdead has code. This differs
    // only if there is any ether.
    let swapped = [
        "0x61dead3b15600957005b5f5f5f5f4761dead5af15f5fa000",
        "0x61dead3b15600957005b5f5fa05f5f5f5f4761dead5af100",
    ];
    // Creates a contract that self-destructs to 0xdead against one whose creation reverts, which
    // differs only if the address already holds ether.
    let funded = ["0x6361deadff5f526004601c5ff000", "0x625f5ffd5f526003601d5ff000"];
    for [code_a, code_b] in [swapped, funded] {
        not_equivalent(&mut cmd, code_a, code_b, &args);
    }
    // Pays 12 bytes of the input to one address, or the first of them to another one. Each may be
    // zero, so each code has 2^12 different lists of logs.
    let pay = |to: u8, byte: u8| format!("5f5f5f5f5f3560{byte:02x}1a60{to:02x}5af150");
    let rest = (1..12).map(|byte| pay(4, byte)).collect::<String>();
    let [code_a, code_b] = [4, 3].map(|to| format!("0x4761100010600957005b{}{rest}00", pay(to, 0)));
    let args = ["--value", "0", "--calldata-lengths", "32", "--promise-no-reent"];
    not_equivalent(&mut cmd, &code_a, &code_b, &args);
}

#[forgetest]
fn equivalence_bounds_memory_ranges_at_the_end_of_the_host_word(cmd: _) {
    // `size` is calldataload(0) & 63, and only an empty range fits at `offset`, 2^64 - 33.
    let (size, offset) = ("603f5f3516", "67ffffffffffffffdf");
    let args = ["--calldata-lengths", "32", "--ignore-out-of-gas"];
    for (program, empty) in [
        // CALLDATACOPY, CODECOPY, MCOPY and EXTCODECOPY to `offset`.
        (format!("0x{size}5f{offset}37"), "0x00"),
        (format!("0x{size}5f{offset}39"), "0x00"),
        (format!("0x{size}5f{offset}5e"), "0x00"),
        (format!("0x{size}5f{offset}303c"), "0x00"),
        // KECCAK256, LOG0, RETURN and CREATE of the range at `offset`.
        (format!("0x{size}{offset}2050"), "0x00"),
        (format!("0x{size}{offset}a0"), "0x5f5fa0"),
        (format!("0x{size}{offset}f3"), "0x5f5ff3"),
        (format!("0x{size}{offset}5ff0"), "0x5f5f5ff0"),
        // STATICCALL to the identity precompile with the range at `offset` as input.
        (format!("0x5f5f{size}{offset}60045afa"), "0x00"),
    ] {
        assert_equivalent(&mut cmd, &program, empty, &args);
    }
}

#[forgetest]
fn equivalence_past_end_calldatacopy_zero_fills_clean_and_dirty_memory(prj: _, cmd: _) {
    prj.update_config(|config| {
        config.via_ir = false;
        config.symbolic.loop_bound = Some(2);
    });
    prj.add_source(
        "Paginator.sol",
        r#"
contract Paginator {
    uint256[] internal items;

    function getSlice(uint256 offset, uint256 limit) external view returns (uint256[] memory page) {
        uint256 len = items.length;
        if (offset >= len || limit == 0) {
            return new uint256[](0);
        }
        uint256 count;
        unchecked {
            uint256 avail = len - offset;
            count = limit < avail ? limit : avail;
        }
        page = new uint256[](count);
        for (uint256 i; i < count; ++i) {
            page[i] = items[offset + i];
        }
    }
}

contract PaginatorAlt {
    uint256[] internal items;

    function getSlice(uint256 offset, uint256 limit) external view returns (uint256[] memory page) {
        uint256 len = items.length;
        if (limit == 0 || offset >= len) {
            return new uint256[](0);
        }
        uint256 avail = len - offset;
        uint256 count = avail < limit ? avail : limit;
        page = new uint256[](count);
        for (uint256 i = 0; i < count; i = i + 1) {
            page[i] = items[offset + i];
        }
    }
}

contract DirtyZeroFill {
    function probe(uint256 words) external pure returns (uint256 before, uint256 first, uint256 second) {
        require(words >= 1 && words <= 1024);
        assembly {
            mstore(0x80, 0xdeadbeef)
            mstore(0xa0, 0x1111)
            mstore(0xc0, 0x2222)
            calldatacopy(0xa0, calldatasize(), shl(5, words))
            before := mload(0x80)
            first := mload(0xa0)
            second := mload(0xc0)
        }
    }
}

contract DirtyZeroFillDirect {
    function probe(uint256 words) external pure returns (uint256 before, uint256 first, uint256 second) {
        require(words >= 1 && words <= 1024);
        before = 0xdeadbeef;
        first = 0;
        second = words == 1 ? 0x2222 : 0;
    }
}

contract DirtyZeroFillStale {
    function probe(uint256 words) external pure returns (uint256 before, uint256 first, uint256 second) {
        require(words >= 1 && words <= 1024);
        before = 0xdeadbeef;
        first = 0;
        second = 0x2222;
    }
}
"#,
    );

    let [paginator_legacy] = deployed_bytecodes(&mut cmd, ["Paginator"]);
    prj.update_config(|config| {
        config.via_ir = true;
    });
    cmd.forge_fuse().args(["build", "--force"]).assert_success();
    let [paginator, paginator_alt, dirty, dirty_direct, dirty_stale] = deployed_bytecodes(
        &mut cmd,
        ["Paginator", "PaginatorAlt", "DirtyZeroFill", "DirtyZeroFillDirect", "DirtyZeroFillStale"],
    );

    // Legacy `solc` zero-fills `new uint256[](count)` with past-end `CODECOPY`, while `--via-ir`
    // uses past-end `CALLDATACOPY`.
    let get_slice = ["--sig", "getSlice(uint256,uint256)", "--ignore-out-of-gas"];
    assert_equivalent(&mut cmd, &paginator_legacy, &paginator_alt, &get_slice);
    assert_equivalent(&mut cmd, &paginator, &paginator_alt, &get_slice);

    let probe = ["--sig", "probe(uint256)"];
    assert_equivalent(&mut cmd, &dirty, &dirty_direct, &probe);
    equivalence(&mut cmd, &dirty, &dirty_stale, &probe).assert_failure().stdout_eq(str![[r#"
Not equivalent: the contracts differ on calldata [..]
  args:   ([..])
  sender [..], value [..], block [..], timestamp [..]
  code-a: returned 0x00000000000000000000000000000000000000000000000000000000deadbeef00000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000
  code-b: returned 0x00000000000000000000000000000000000000000000000000000000deadbeef00000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000002222
Explored [..]

"#]]);
}

#[forgetest]
fn equivalence_shares_multi_call_token_pipeline_symbols(prj: _, cmd: _) {
    prj.add_source(
        "Pipelines.sol",
        r#"
interface IERC20Like {
    function transferFrom(address from, address to, uint256 amount) external returns (bool);
    function approve(address spender, uint256 amount) external returns (bool);
}

interface IVaultLike {
    function deposit(uint256 assets, address receiver) external returns (uint256);
}

contract HighLevelRouter {
    function _callOptionalReturnBool(address token, bytes memory data) private returns (bool ok) {
        assembly {
            mstore(0x00, 0)
            let success := call(gas(), token, 0, add(data, 0x20), mload(data), 0x00, 0x20)
            let rds := returndatasize()
            ok := and(success, or(iszero(rds), and(gt(rds, 31), eq(mload(0x00), 1))))
        }
    }

    function _safeTransferFrom(address token, address from, address to, uint256 amount) private {
        require(
            _callOptionalReturnBool(
                token,
                abi.encodeCall(IERC20Like.transferFrom, (from, to, amount))
            )
        );
    }

    function _forceApprove(address token, address spender, uint256 amount) private {
        bytes memory approveCall = abi.encodeCall(IERC20Like.approve, (spender, amount));
        if (!_callOptionalReturnBool(token, approveCall)) {
            require(
                _callOptionalReturnBool(token, abi.encodeCall(IERC20Like.approve, (spender, 0)))
            );
            require(_callOptionalReturnBool(token, approveCall));
        }
    }

    function supply(address token, address vault, uint256 amount) external returns (uint256 shares) {
        _safeTransferFrom(token, msg.sender, address(this), amount);
        _forceApprove(token, vault, amount);
        bytes memory dep = abi.encodeCall(IVaultLike.deposit, (amount, msg.sender));
        assembly {
            let success := call(gas(), vault, 0, add(dep, 0x20), mload(dep), 0x00, 0x20)
            if or(iszero(success), lt(returndatasize(), 0x20)) {
                revert(0, 0)
            }
            shares := mload(0x00)
        }
    }
}

contract AssemblyRouter {
    function _optionalBoolCall(address token, uint256 ptr, uint256 len) private returns (bool ok) {
        assembly {
            mstore(0x00, 0)
            let success := call(gas(), token, 0, ptr, len, 0x00, 0x20)
            let rds := returndatasize()
            ok := and(success, or(iszero(rds), and(gt(rds, 31), eq(mload(0x00), 1))))
        }
    }

    function supply(address token, address vault, uint256 amount) external returns (uint256 shares) {
        uint256 ptr;
        assembly {
            ptr := mload(0x40)
            // transferFrom(msg.sender, address(this), amount) — unmasked caller() tests bound folding
            mstore(ptr, shl(224, 0x23b872dd))
            mstore(add(ptr, 0x04), caller())
            mstore(add(ptr, 0x24), address())
            mstore(add(ptr, 0x44), amount)
        }
        require(_optionalBoolCall(token, ptr, 0x64));

        assembly {
            // approve(vault, amount)
            mstore(ptr, shl(224, 0x095ea7b3))
            mstore(add(ptr, 0x04), and(vault, 0xffffffffffffffffffffffffffffffffffffffff))
            mstore(add(ptr, 0x24), amount)
        }
        if (!_optionalBoolCall(token, ptr, 0x44)) {
            assembly {
                mstore(add(ptr, 0x24), 0)
            }
            require(_optionalBoolCall(token, ptr, 0x44));
            assembly {
                mstore(add(ptr, 0x24), amount)
            }
            require(_optionalBoolCall(token, ptr, 0x44));
        }

        assembly {
            // deposit(amount, msg.sender) -> uint256
            mstore(ptr, shl(224, 0x6e553f65))
            mstore(add(ptr, 0x04), amount)
            mstore(add(ptr, 0x24), caller())
            let success := call(gas(), vault, 0, ptr, 0x44, 0x00, 0x20)
            if or(iszero(success), lt(returndatasize(), 0x20)) {
                revert(0, 0)
            }
            shares := mload(0x00)
        }
    }
}

contract BrokenFallbackRouter {
    function _optionalBoolCall(address token, bytes memory data) private returns (bool ok) {
        assembly {
            mstore(0x00, 0)
            let success := call(gas(), token, 0, add(data, 0x20), mload(data), 0x00, 0x20)
            let rds := returndatasize()
            ok := and(success, or(iszero(rds), and(gt(rds, 31), eq(mload(0x00), 1))))
        }
    }

    function supply(address token, address vault, uint256 amount) external returns (uint256 shares) {
        require(
            _optionalBoolCall(
                token,
                abi.encodeCall(IERC20Like.transferFrom, (msg.sender, address(this), amount))
            )
        );
        bytes memory approveCall = abi.encodeCall(IERC20Like.approve, (vault, amount));
        if (!_optionalBoolCall(token, approveCall)) {
            // Bug: resets allowance to 1 instead of 0.
            require(_optionalBoolCall(token, abi.encodeCall(IERC20Like.approve, (vault, 1))));
            require(_optionalBoolCall(token, approveCall));
        }
        bytes memory dep = abi.encodeCall(IVaultLike.deposit, (amount, msg.sender));
        assembly {
            let success := call(gas(), vault, 0, add(dep, 0x20), mload(dep), 0x00, 0x20)
            if or(iszero(success), lt(returndatasize(), 0x20)) {
                revert(0, 0)
            }
            shares := mload(0x00)
        }
    }
}
"#,
    );

    let [high_level, assembly, broken] =
        deployed_bytecodes(&mut cmd, ["HighLevelRouter", "AssemblyRouter", "BrokenFallbackRouter"]);
    let supply = ["--sig", "supply(address,address,uint256)", "--promise-no-reent", "--value", "0"];

    let out = equivalence(&mut cmd, &high_level, &assembly, &supply)
        .arg("--json")
        .assert_success()
        .get_output()
        .stdout_lossy();
    let json: serde_json::Value = serde_json::from_str(out.trim()).unwrap();
    assert_eq!(json["status"], "equivalent", "{json}");
    // Symbol sharing prunes contradicting unknown-call branches on side B directly, keeping total
    // explored paths linear rather than quadratic in per-side call outcomes.
    let paths = json["stats"]["paths"].as_u64().unwrap();
    assert!(paths <= 250, "expected linear path count with symbol sharing, got {paths}: {json}");

    // Changing the fallback reset from `approve(vault, 0)` to `approve(vault, 1)` prevents call
    // matching on the fallback path and is caught.
    equivalence(&mut cmd, &high_level, &broken, &supply).assert_failure().stderr_eq(str![[r#"
Error: equivalence check incomplete (Error): the solver's counterexample 0x[..] did not replay concretely; it answers 8 calls into unknown code, depends on GAS

"#]]);
}

// Unknown calls are matched by ordinal, commute when independent, and match through aliased
// symbolic targets.
#[forgetest]
fn equivalence_matches_unknown_calls_by_ordinal_and_aliased_target(prj: _, cmd: _) {
    prj.add_source(
        "Ordinals.sol",
        r#"
contract RepeatReadA {
    function _readWord(address target, bytes memory payload) private view returns (uint256 word) {
        assembly {
            let ok := staticcall(gas(), target, add(payload, 0x20), mload(payload), 0x00, 0x20)
            if or(iszero(ok), lt(returndatasize(), 0x20)) { revert(0, 0) }
            word := mload(0x00)
        }
    }

    function readTwice(address target, uint256 key) external view returns (uint256) {
        bytes memory payload = abi.encodeWithSelector(bytes4(0x12345678), key);
        uint256 w1 = _readWord(target, payload);
        uint256 w2 = _readWord(target, payload);
        return w1 ^ w2;
    }
}

contract RepeatReadB {
    function readTwice(address target, uint256 key) external view returns (uint256 out) {
        assembly {
            let ptr := mload(0x40)
            mstore(ptr, shl(224, 0x12345678))
            mstore(add(ptr, 0x04), key)
            let ok1 := staticcall(gas(), target, ptr, 0x24, 0x00, 0x20)
            if or(iszero(ok1), lt(returndatasize(), 0x20)) { revert(0, 0) }
            let first := mload(0x00)
            let ok2 := staticcall(gas(), target, ptr, 0x24, 0x00, 0x20)
            if or(iszero(ok2), lt(returndatasize(), 0x20)) { revert(0, 0) }
            out := xor(first, mload(0x00))
        }
    }
}

contract AssumeRepeatIdentical {
    function readTwice(address target, uint256 key) external view returns (uint256) {
        assembly {
            let ptr := mload(0x40)
            mstore(ptr, shl(224, 0x12345678))
            mstore(add(ptr, 0x04), key)
            let ok1 := staticcall(gas(), target, ptr, 0x24, 0x00, 0x20)
            if or(iszero(ok1), lt(returndatasize(), 0x20)) { revert(0, 0) }
            let ok2 := staticcall(gas(), target, ptr, 0x24, 0x00, 0x20)
            if or(iszero(ok2), lt(returndatasize(), 0x20)) { revert(0, 0) }
        }
        return 0;
    }
}

contract CommutedAb {
    function sum(address a, address b, uint256 x) external view returns (uint256 out) {
        bytes memory payload = abi.encodeWithSelector(bytes4(0x12345678), x);
        assembly {
            let ptr := add(payload, 0x20)
            let len := mload(payload)
            let okA := staticcall(gas(), a, ptr, len, 0x00, 0x20)
            let rdsA := returndatasize()
            let valA := mload(0x00)
            let okB := staticcall(gas(), b, ptr, len, 0x00, 0x20)
            let rdsB := returndatasize()
            let valB := mload(0x00)
            if or(or(iszero(okA), iszero(okB)), or(lt(rdsA, 0x20), lt(rdsB, 0x20))) {
                revert(0, 0)
            }
            out := add(valA, valB)
        }
    }
}

contract CommutedBa {
    function sum(address a, address b, uint256 x) external view returns (uint256 out) {
        bytes memory payload = abi.encodeWithSelector(bytes4(0x12345678), x);
        assembly {
            let ptr := add(payload, 0x20)
            let len := mload(payload)
            let okB := staticcall(gas(), b, ptr, len, 0x00, 0x20)
            let rdsB := returndatasize()
            let valB := mload(0x00)
            let okA := staticcall(gas(), a, ptr, len, 0x00, 0x20)
            let rdsA := returndatasize()
            let valA := mload(0x00)
            if or(or(iszero(okA), iszero(okB)), or(lt(rdsA, 0x20), lt(rdsB, 0x20))) {
                revert(0, 0)
            }
            out := add(valA, valB)
        }
    }
}
"#,
    );
    prj.add_source(
        "AliasedTargets.sol",
        r#"
contract SymbolicAliasSecondCall {
    function pair(address a, address b, uint256 x) external view returns (bool out) {
        bytes memory payload = abi.encodeWithSelector(bytes4(0x12345678), x);
        bool ok1;
        assembly {
            ok1 := staticcall(gas(), a, add(payload, 0x20), mload(payload), 0x00, 0x00)
        }
        require(ok1);
        if (b == a) {
            assembly {
                out := staticcall(gas(), b, add(payload, 0x20), mload(payload), 0x00, 0x00)
            }
            return out;
        }
        return true;
    }
}

contract DirectAliasSecondCall {
    function pair(address a, address b, uint256 x) external view returns (bool out) {
        bytes memory payload = abi.encodeWithSelector(bytes4(0x12345678), x);
        bool ok1;
        assembly {
            ok1 := staticcall(gas(), a, add(payload, 0x20), mload(payload), 0x00, 0x00)
        }
        require(ok1);
        if (b == a) {
            assembly {
                out := staticcall(gas(), a, add(payload, 0x20), mload(payload), 0x00, 0x00)
            }
            return out;
        }
        return true;
    }
}

contract SymbolicCallerTarget {
    function ping(address target, uint256 x) external view returns (bool ok) {
        // Exclude pre-installed system/harness contracts so both sides reach unknown-code calls.
        require(uint160(target) >= uint160(0x1000000000000000000000000000000000000000));
        require(target != 0x7109709ECfa91a80626fF3989D68f67F5b1DD12D);
        require(target != 0xF3993A62377BCd56AE39D773740A5390411E8BC9);
        require(target != 0x4e59b44847b379578588920cA78FbF26c0B4956C);
        if (target == msg.sender) {
            bytes memory payload = abi.encodeWithSelector(bytes4(0x12345678), x);
            assembly {
                ok := staticcall(gas(), target, add(payload, 0x20), mload(payload), 0x00, 0x00)
            }
            return ok;
        }
        return false;
    }
}

contract DirectCallerTarget {
    function ping(address target, uint256 x) external view returns (bool ok) {
        require(uint160(target) >= uint160(0x1000000000000000000000000000000000000000));
        require(target != 0x7109709ECfa91a80626fF3989D68f67F5b1DD12D);
        require(target != 0xF3993A62377BCd56AE39D773740A5390411E8BC9);
        require(target != 0x4e59b44847b379578588920cA78FbF26c0B4956C);
        if (target == msg.sender) {
            bytes memory payload = abi.encodeWithSelector(bytes4(0x12345678), x);
            assembly {
                ok := staticcall(gas(), caller(), add(payload, 0x20), mload(payload), 0x00, 0x00)
            }
            return ok;
        }
        return false;
    }
}

contract HardcodedDefaultSenderTarget {
    function ping(address target, uint256 x) external view returns (bool ok) {
        require(uint160(target) >= uint160(0x1000000000000000000000000000000000000000));
        require(target != 0x7109709ECfa91a80626fF3989D68f67F5b1DD12D);
        require(target != 0xF3993A62377BCd56AE39D773740A5390411E8BC9);
        require(target != 0x4e59b44847b379578588920cA78FbF26c0B4956C);
        if (target == msg.sender) {
            bytes memory payload = abi.encodeWithSelector(bytes4(0x12345678), x);
            assembly {
                ok := staticcall(
                    gas(),
                    0x1804c8AB1F12E6bbf3894d4083f33e07309d1f38,
                    add(payload, 0x20),
                    mload(payload),
                    0x00,
                    0x00
                )
            }
            return ok;
        }
        return false;
    }
}
"#,
    );

    let [repeat_a, repeat_b, assume_same, commuted_ab, commuted_ba] = deployed_bytecodes(
        &mut cmd,
        ["RepeatReadA", "RepeatReadB", "AssumeRepeatIdentical", "CommutedAb", "CommutedBa"],
    );
    let [symbolic_alias, direct_alias, symbolic_caller, direct_caller, hardcoded_default] =
        deployed_bytecodes(
            &mut cmd,
            [
                "SymbolicAliasSecondCall",
                "DirectAliasSecondCall",
                "SymbolicCallerTarget",
                "DirectCallerTarget",
                "HardcodedDefaultSenderTarget",
            ],
        );

    let read_twice = ["--sig", "readTwice(address,uint256)", "--value", "0"];
    assert_equivalent(&mut cmd, &repeat_a, &repeat_b, &read_twice);

    // Two identical calls on the same path have ordinals 0 and 1, so their answers are not assumed
    // equal to each other.
    equivalence(&mut cmd, &repeat_a, &assume_same, &read_twice).assert_failure().stderr_eq(str![[
        r#"
Error: equivalence check incomplete (Error): the solver's counterexample 0x[..] did not replay concretely; it answers 4 calls into unknown code, depends on GAS

"#
    ]]);

    // Commuted independent STATICCALLs remain equivalent even when `a == b`.
    assert_equivalent(
        &mut cmd,
        &commuted_ab,
        &commuted_ba,
        &["--sig", "sum(address,address,uint256)", "--value", "0"],
    );

    assert_equivalent(
        &mut cmd,
        &symbolic_alias,
        &direct_alias,
        &["--sig", "pair(address,address,uint256)", "--value", "0"],
    );

    let ping = ["--sig", "ping(address,uint256)", "--value", "0"];
    assert_equivalent(&mut cmd, &symbolic_caller, &direct_caller, &ping);

    // The symbolic `msg.sender` is not the concrete default sender address; a candidate branch
    // `target == msg.sender` must record `env_caller`.
    equivalence(&mut cmd, &hardcoded_default, &symbolic_caller, &ping).assert_failure().stderr_eq(
        str![[r#"
Error: equivalence check incomplete (Error): the solver's counterexample 0x[..] did not replay concretely; it answers 2 calls into unknown code, depends on GAS

"#]],
    );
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
    let [executor, forwarder] = deployed_bytecodes(&mut cmd, ["Executor", "Forwarder"]);

    for sig in ["execute(address,uint256,bytes)", "relay(address,bytes)"] {
        assert_equivalent(&mut cmd, &executor, &forwarder, &["--sig", sig, "--promise-no-reent"]);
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
        require(target == VM && target.code.length == 0);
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

    function checkVmCodeHash(address target) external view returns (bytes32) {
        require(target == VM && target.code.length == 0);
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
    let [executor, relay, reverted_log_a, emitted_log_b] = deployed_bytecodes(
        &mut cmd,
        ["DirectExecutor", "DirectRelay", "RevertedSubframeLogA", "EmittedLogB"],
    );

    // Without `--promise-no-reent`, a state-changing CALL to `CHEATCODE_ADDRESS` stops as an
    // unknown external call rather than dispatching a cheatcode.
    equivalence(&mut cmd, &executor, &relay, &["--sig", "forwardVm(uint256,bytes)"])
        .assert_failure()
        .stderr_eq(str![[r#"
Error: equivalence check incomplete (Stuck): unsupported symbolic execution feature: CALL into unknown code, which may re-enter (pass --promise-no-reent)

"#]]);

    // A `DELEGATECALL` to `CHEATCODE_ADDRESS` stops as unknown external code instead of running the
    // one-byte cheatcode stub.
    equivalence(&mut cmd, &executor, &relay, &["--sig", "delegateVm(bytes)"])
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
        assert_equivalent(&mut cmd, &executor, &relay, &["--sig", sig, "--promise-no-reent"]);
    }

    // Calling `CHEATCODE_ADDRESS` with a Foundry cheatcode selector (`warp(uint256)`) does not
    // mutate the symbolic block environment, and replays concretely as an ordinary empty-account
    // call.
    equivalence(&mut cmd, &executor, &relay, &["--sig", "warpAndRead()", "--promise-no-reent"])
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
    equivalence(
        &mut cmd,
        &executor,
        &relay,
        &["--sig", "execute(address,uint256,bytes)", "--promise-no-reent"],
    )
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
    equivalence(&mut cmd, &executor, &relay, &["--sig", "checkSender()", "--value", "1"])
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
    equivalence(&mut cmd, &executor, &relay, &["--sig", "checkVmBalance(address)"])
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
    assert_equivalent(&mut cmd, &executor, &relay, &["--sig", "staticVm(bytes)"]);

    // `EXTCODEHASH` on `CHEATCODE_ADDRESS` is that of an account without code rather than
    // `CHEATCODE_CONTRACT_HASH`, also in the concrete replay.
    equivalence(&mut cmd, &executor, &relay, &["--sig", "checkVmCodeHash(address)"])
        .assert_failure()
        .stdout_eq(str![[r#"
Not equivalent: the contracts differ on calldata 0x[..]
  args:   (0x7109709ECfa91a80626fF3989D68f67F5b1DD12D)
  sender [..], value 0, block [..], timestamp [..]
...
  code-a: returned 0x[..]
  code-b: returned 0xb0450508e5a2349057c3b4c9c84524d62be4bb17e565dbe2df34725a26872291
Explored [..]

"#]]);

    // `SYMBOLIC_VM_COMPAT_ADDRESS` does not expose a synthetic one-byte `EXTCODESIZE` in
    // equivalence mode, and replays concretely with empty code.
    equivalence(&mut cmd, &executor, &relay, &["--sig", "checkSvmCode()"])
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
    equivalence(
        &mut cmd,
        &executor,
        &relay,
        &["--sig", "callConsoleBadSelector()", "--promise-no-reent"],
    )
    .assert_failure()
    .stdout_eq(str![[r#"
Not equivalent: the contracts differ on calldata 0x[..]
  args:   ()
  sender [..], value 0, block [..], timestamp [..]
  code-a: returned 0x0000000000000000000000000000000000000000000000000000000000000001
  code-b: returned 0x0000000000000000000000000000000000000000000000000000000000000002
Explored [..]

"#]]);
    equivalence(&mut cmd, &executor, &relay, &["--sig", "callConsoleLog()", "--promise-no-reent"])
        .assert_failure()
        .stderr_eq(str![[r#"
Error: equivalence check incomplete (Error): the solver's counterexample 0x[..] did not replay concretely; it answers 2 calls into unknown code, depends on GAS[..]

"#]]);

    // Concrete replay drops logs emitted inside reverted subframes (`try this.g() {} catch {}`),
    // matching symbolic execution rather than `LogCollector`'s unfiltered capture.
    equivalence(&mut cmd, &reverted_log_a, &emitted_log_b, &["--sig", "f()"])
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
        let out = not_equivalent(&mut cmd, magic_revert, "0x00", &[]);
        assert!(
            out.contains(&format!("code-a: reverted with {expected_hex}")),
            "expected {expected_hex} in stdout: {out}"
        );
    }
}

#[forgetest]
fn equivalence_proves_create2_address_prediction(prj: _, cmd: _) {
    prj.add_source(
        "ClonePredictor.sol",
        r#"
contract ClonePredictorSol {
    error Predicted(address addr);

    function predict(address deployer, bytes32 salt, bytes32 initCodeHash)
        external
        pure
        returns (address)
    {
        return address(
            uint160(uint256(keccak256(abi.encodePacked(bytes1(0xff), deployer, salt, initCodeHash))))
        );
    }

    function revertPredicted(address deployer, bytes32 salt, bytes32 initCodeHash)
        external
        pure
    {
        revert Predicted(
            address(
                uint160(uint256(keccak256(abi.encodePacked(bytes1(0xff), deployer, salt, initCodeHash))))
            )
        );
    }
}

contract ClonePredictorAsm {
    error Predicted(address addr);

    function predict(address, bytes32 salt, bytes32 initCodeHash)
        external
        pure
        returns (address predicted)
    {
        assembly {
            let ptr := mload(0x40)
            mstore(ptr, calldataload(0x04))
            mstore8(add(ptr, 0x0b), 0xff)
            mstore(add(ptr, 0x20), salt)
            mstore(add(ptr, 0x40), initCodeHash)
            predicted := and(keccak256(add(ptr, 0x0b), 0x55), sub(shl(160, 1), 1))
        }
    }

    function revertPredicted(address, bytes32 salt, bytes32 initCodeHash)
        external
        pure
    {
        bytes4 selector = Predicted.selector;
        assembly {
            let ptr := mload(0x40)
            mstore(ptr, calldataload(0x04))
            mstore8(add(ptr, 0x0b), 0xff)
            mstore(add(ptr, 0x20), salt)
            mstore(add(ptr, 0x40), initCodeHash)
            let addr := and(keccak256(add(ptr, 0x0b), 0x55), sub(shl(160, 1), 1))
            mstore(ptr, selector)
            mstore(add(ptr, 0x04), addr)
            revert(ptr, 0x24)
        }
    }
}

contract ClonePredictorWrongPrefix {
    function predict(address deployer, bytes32 salt, bytes32 initCodeHash)
        external
        pure
        returns (address)
    {
        return address(
            uint160(uint256(keccak256(abi.encodePacked(bytes1(0xfe), deployer, salt, initCodeHash))))
        );
    }
}
"#,
    );
    let [sol, asm, wrong] = deployed_bytecodes(
        &mut cmd,
        ["ClonePredictorSol", "ClonePredictorAsm", "ClonePredictorWrongPrefix"],
    );

    cmd.forge_fuse()
        .args([
            "equivalence",
            "--code-a",
            &sol,
            "--code-b",
            &asm,
            "--sig",
            "predict(address,bytes32,bytes32)",
        ])
        .assert_success();

    // 36-byte custom error revert data exercises byte-by-byte comparison on masked Keccak outputs.
    cmd.forge_fuse()
        .args([
            "equivalence",
            "--code-a",
            &sol,
            "--code-b",
            &asm,
            "--sig",
            "revertPredicted(address,bytes32,bytes32)",
        ])
        .assert_success();

    let out = cmd
        .forge_fuse()
        .args([
            "equivalence",
            "--code-a",
            &sol,
            "--code-b",
            &wrong,
            "--sig",
            "predict(address,bytes32,bytes32)",
        ])
        .assert_failure()
        .get_output()
        .stdout_lossy();
    assert!(out.contains("Not equivalent"), "{out}");
}

#[forgetest]
fn equivalence_proves_nested_eip712_and_precompile_hashes(prj: _, cmd: _) {
    prj.add_source(
        "Hasher.sol",
        r#"
contract HasherSol {
    bytes32 internal constant TYPEHASH =
        keccak256("Order(address maker,address taker,uint256 amount,uint256 nonce)");

    function digest(
        bytes32 domain,
        address maker,
        address taker,
        uint256 amount,
        uint256 nonce
    ) external pure returns (bytes32) {
        bytes32 structHash = keccak256(abi.encode(TYPEHASH, maker, taker, amount, nonce));
        return keccak256(abi.encodePacked("\x19\x01", domain, structHash));
    }

    function taggedHashes(address account, bytes32 salt) external pure returns (uint160) {
        bytes32 s = sha256(abi.encode(account, salt));
        bytes20 r = ripemd160(abi.encode(account, s));
        return uint160(uint256(s)) ^ uint160(r);
    }
}

contract HasherAsm {
    bytes32 internal constant TYPEHASH =
        keccak256("Order(address maker,address taker,uint256 amount,uint256 nonce)");

    function digest(
        bytes32 domain,
        address,
        address,
        uint256 amount,
        uint256 nonce
    ) external pure returns (bytes32 out) {
        bytes32 typehash = TYPEHASH;
        assembly {
            let ptr := mload(0x40)
            mstore(ptr, typehash)
            mstore(add(ptr, 0x20), calldataload(0x24))
            mstore(add(ptr, 0x40), calldataload(0x44))
            mstore(add(ptr, 0x60), amount)
            mstore(add(ptr, 0x80), nonce)
            let structHash := keccak256(ptr, 0xa0)

            mstore(ptr, 0x1901)
            mstore(add(ptr, 0x20), domain)
            mstore(add(ptr, 0x40), structHash)
            out := keccak256(add(ptr, 0x1e), 0x42)
        }
    }

    function taggedHashes(address, bytes32 salt) external view returns (uint160 out) {
        assembly {
            let ptr := mload(0x40)
            mstore(ptr, calldataload(0x04))
            mstore(add(ptr, 0x20), salt)
            if iszero(staticcall(gas(), 0x02, ptr, 0x40, add(ptr, 0x40), 0x20)) {
                revert(0, 0)
            }
            let s := mload(add(ptr, 0x40))
            mstore(ptr, calldataload(0x04))
            mstore(add(ptr, 0x20), s)
            if iszero(staticcall(gas(), 0x03, ptr, 0x40, add(ptr, 0x40), 0x20)) {
                revert(0, 0)
            }
            let r := mload(add(ptr, 0x40))
            out := and(xor(s, r), sub(shl(160, 1), 1))
        }
    }
}

contract HasherAsmSwapped {
    bytes32 internal constant TYPEHASH =
        keccak256("Order(address maker,address taker,uint256 amount,uint256 nonce)");

    function digest(
        bytes32 domain,
        address,
        address,
        uint256 amount,
        uint256 nonce
    ) external pure returns (bytes32 out) {
        bytes32 typehash = TYPEHASH;
        assembly {
            let ptr := mload(0x40)
            mstore(ptr, typehash)
            mstore(add(ptr, 0x20), calldataload(0x24))
            mstore(add(ptr, 0x40), calldataload(0x44))
            mstore(add(ptr, 0x60), nonce)
            mstore(add(ptr, 0x80), amount)
            let structHash := keccak256(ptr, 0xa0)

            mstore(ptr, 0x1901)
            mstore(add(ptr, 0x20), domain)
            mstore(add(ptr, 0x40), structHash)
            out := keccak256(add(ptr, 0x1e), 0x42)
        }
    }
}
"#,
    );
    let [sol, asm, swapped] =
        deployed_bytecodes(&mut cmd, ["HasherSol", "HasherAsm", "HasherAsmSwapped"]);

    cmd.forge_fuse()
        .args([
            "equivalence",
            "--code-a",
            &sol,
            "--code-b",
            &asm,
            "--sig",
            "digest(bytes32,address,address,uint256,uint256)",
        ])
        .assert_success();

    // Swapping `amount` and `nonce` keeps every constant byte equal, so the pair reaches the
    // congruence antecedents, which must stay strong enough to leave this counterexample.
    let swapped_out = cmd
        .forge_fuse()
        .args([
            "equivalence",
            "--code-a",
            &sol,
            "--code-b",
            &swapped,
            "--sig",
            "digest(bytes32,address,address,uint256,uint256)",
        ])
        .assert_failure()
        .get_output()
        .stdout_lossy();
    assert!(swapped_out.contains("Not equivalent"), "{swapped_out}");

    cmd.forge_fuse()
        .args([
            "equivalence",
            "--code-a",
            &sol,
            "--code-b",
            &asm,
            "--sig",
            "taggedHashes(address,bytes32)",
        ])
        .assert_success();
}

#[forgetest]
fn equivalence_proves_permit_ecrecover_on_nested_eip712_digest(prj: _, cmd: _) {
    prj.add_source(
        "PermitTarget.sol",
        r#"
contract PermitTargetSol {
    bytes32 internal constant PERMIT_TYPEHASH =
        keccak256("Permit(address owner,address spender,uint256 value,uint256 nonce,uint256 deadline)");

    mapping(address => uint256) public nonces;
    mapping(address => mapping(address => uint256)) public allowance;

    function recover(
        bytes32 domain,
        address owner,
        uint256 value,
        uint8 v,
        bytes32 r,
        bytes32 s
    ) external pure returns (address) {
        bytes32 structHash = keccak256(abi.encode(PERMIT_TYPEHASH, owner, value));
        bytes32 digest = keccak256(abi.encodePacked("\x19\x01", domain, structHash));
        return ecrecover(digest, v, r, s);
    }

    function permit(
        bytes32 domain,
        address owner,
        address spender,
        uint256 value,
        uint256 deadline,
        uint8 v,
        bytes32 r,
        bytes32 s
    ) external returns (address) {
        require(owner != address(0));
        uint256 nonce = nonces[owner]++;
        bytes32 structHash =
            keccak256(abi.encode(PERMIT_TYPEHASH, owner, spender, value, nonce, deadline));
        bytes32 digest = keccak256(abi.encodePacked("\x19\x01", domain, structHash));
        address signer = ecrecover(digest, v, r, s);
        require(signer == owner);
        allowance[owner][spender] = value;
        return signer;
    }
}

contract PermitTargetAsm {
    bytes32 internal constant PERMIT_TYPEHASH =
        keccak256("Permit(address owner,address spender,uint256 value,uint256 nonce,uint256 deadline)");

    mapping(address => uint256) public nonces;
    mapping(address => mapping(address => uint256)) public allowance;

    function recover(
        bytes32 domain,
        address,
        uint256 value,
        uint8,
        bytes32 r,
        bytes32 s
    ) external view returns (address signer) {
        bytes32 typehash = PERMIT_TYPEHASH;
        assembly {
            let ptr := mload(0x40)
            mstore(ptr, typehash)
            mstore(add(ptr, 0x20), calldataload(0x24))
            mstore(add(ptr, 0x40), value)
            let structHash := keccak256(ptr, 0x60)

            mstore(ptr, 0x1901)
            mstore(add(ptr, 0x20), domain)
            mstore(add(ptr, 0x40), structHash)
            let digest := keccak256(add(ptr, 0x1e), 0x42)

            mstore(ptr, digest)
            mstore(add(ptr, 0x20), calldataload(0x64))
            mstore(add(ptr, 0x40), r)
            mstore(add(ptr, 0x60), s)
            mstore(add(ptr, 0x80), 0)
            if iszero(staticcall(gas(), 0x01, ptr, 0x80, add(ptr, 0x80), 0x20)) {
                revert(0, 0)
            }
            signer := mul(mload(add(ptr, 0x80)), eq(returndatasize(), 0x20))
        }
    }

    function permit(
        bytes32 domain,
        address owner,
        address spender,
        uint256 value,
        uint256 deadline,
        uint8,
        bytes32 r,
        bytes32 s
    ) external returns (address signer) {
        require(owner != address(0));
        uint256 nonce = nonces[owner]++;
        bytes32 typehash = PERMIT_TYPEHASH;
        assembly {
            let ptr := mload(0x40)
            mstore(ptr, typehash)
            mstore(add(ptr, 0x20), calldataload(0x24))
            mstore(add(ptr, 0x40), calldataload(0x44))
            mstore(add(ptr, 0x60), value)
            mstore(add(ptr, 0x80), nonce)
            mstore(add(ptr, 0xa0), deadline)
            let structHash := keccak256(ptr, 0xc0)

            mstore(ptr, 0x1901)
            mstore(add(ptr, 0x20), domain)
            mstore(add(ptr, 0x40), structHash)
            let digest := keccak256(add(ptr, 0x1e), 0x42)

            mstore(ptr, digest)
            mstore(add(ptr, 0x20), calldataload(0xa4))
            mstore(add(ptr, 0x40), r)
            mstore(add(ptr, 0x60), s)
            mstore(add(ptr, 0x80), 0)
            if iszero(staticcall(gas(), 0x01, ptr, 0x80, add(ptr, 0x80), 0x20)) {
                revert(0, 0)
            }
            signer := mul(mload(add(ptr, 0x80)), eq(returndatasize(), 0x20))
        }
        require(signer == owner);
        allowance[owner][spender] = value;
        return signer;
    }
}
"#,
    );
    let [sol, asm] = deployed_bytecodes(&mut cmd, ["PermitTargetSol", "PermitTargetAsm"]);

    cmd.forge_fuse()
        .args([
            "equivalence",
            "--code-a",
            &sol,
            "--code-b",
            &asm,
            "--sig",
            "recover(bytes32,address,uint256,uint8,bytes32,bytes32)",
        ])
        .assert_success();

    cmd.forge_fuse()
        .args([
            "equivalence",
            "--code-a",
            &sol,
            "--code-b",
            &asm,
            "--sig",
            "permit(bytes32,address,address,uint256,uint256,uint8,bytes32,bytes32)",
        ])
        .assert_success();
}

#[forgetest]
fn equivalence_aligns_symbolic_create2_placeholders(prj: _, cmd: _) {
    prj.add_source(
        "Create2PlaceholderAlign.sol",
        r#"
contract Child {
    uint256 public value;

    event Created(uint256 value);

    constructor(uint256 v) {
        value = v;
        emit Created(v);
    }

    function bump() external {
        unchecked {
            value += 1;
        }
    }

    function set(uint256 v) external {
        value = v;
    }

    function touch(uint256) external {}

    function ping() external view returns (uint256 v) {
        assembly {
            mstore(0, 0)
            let ok := staticcall(gas(), 0x1234, 0, 0, 0, 32)
            v := xor(ok, mload(0))
        }
    }
}

contract FactorySumSalt {
    uint256 public observed;

    function deploy(uint256 x, uint256 y, uint256 v) external {
        uint256 s;
        unchecked {
            s = x + y;
        }
        require(y == 0);
        new Child{salt: bytes32(s)}(v);
    }

    function deployTouchPingReset(uint256 x, uint256 y) external {
        uint256 s;
        unchecked {
            s = x + y;
        }
        require(y == 0);
        Child child = new Child{salt: bytes32(s)}(0);
        child.touch(1);
        observed = child.ping();
        child.set(0);
    }

    function deploySetPingReset(uint256 x, uint256 y) external {
        uint256 s;
        unchecked {
            s = x + y;
        }
        require(y == 0);
        Child child = new Child{salt: bytes32(s)}(0);
        child.set(1);
        observed = child.ping();
        child.set(0);
    }
}

contract FactoryDirectSalt {
    uint256 public observed;

    function deploy(uint256 x, uint256 y, uint256 v) external {
        require(y == 0);
        new Child{salt: bytes32(x)}(v);
    }

    function deployTouchPingReset(uint256 x, uint256 y) external {
        require(y == 0);
        Child child = new Child{salt: bytes32(x)}(0);
        child.set(1);
        observed = child.ping();
        child.set(0);
    }

    function deploySetPingReset(uint256 x, uint256 y) external {
        require(y == 0);
        Child child = new Child{salt: bytes32(x)}(0);
        child.set(1);
        observed = child.ping();
        child.set(0);
    }
}

contract FactoryDirectSaltMutatesChild {
    function deploy(uint256 x, uint256 y, uint256 v) external {
        require(y == 0);
        Child child = new Child{salt: bytes32(x)}(v);
        child.bump();
    }
}
"#,
    );

    for via_ir in [false, true] {
        prj.update_config(|config| {
            config.via_ir = via_ir;
            config.optimizer = Some(via_ir);
        });
        let [sum_salt, direct_salt, mutates_child] = deployed_bytecodes(
            &mut cmd,
            ["FactorySumSalt", "FactoryDirectSalt", "FactoryDirectSaltMutatesChild"],
        );

        // The two factories compute provably equal CREATE2 addresses from syntactically distinct
        // salt expressions (`x + y` with `y == 0` vs `x`), so side A and side B allocate distinct
        // symbolic placeholders. Aligning them proves equivalence including child storage and logs.
        cmd.forge_fuse()
            .args([
                "equivalence",
                "--code-a",
                &sum_salt,
                "--code-b",
                &direct_salt,
                "--sig",
                "deploy(uint256,uint256,uint256)",
                "--value",
                "0",
            ])
            .assert_success()
            .stdout_eq(str![[r#"
Equivalent: no explored input distinguishes the two contracts.
Explored [..]

"#]]);

        // Negative control: once aligned onto the same account, a post-deploy storage mutation on
        // the created contract still yields a replay-confirmed counterexample.
        cmd.forge_fuse()
            .args([
                "equivalence",
                "--code-a",
                &sum_salt,
                "--code-b",
                &mutates_child,
                "--sig",
                "deploy(uint256,uint256,uint256)",
                "--value",
                "0",
            ])
            .assert_failure()
            .stdout_eq(str![[r#"
Not equivalent: the contracts differ on calldata [..]
  args:   ([..])
  sender [..], value 0, block [..], timestamp [..]
  code-a: returned [..]
  code-b: returned [..]
  storage slot 0x0 of [..]: code-a [..], code-b [..]
Explored [..]

"#]]);

        // Negative control for `caller_world` settlement: side B writes `child.value = 1` before
        // `child.ping()` (which staticcalls an unknown account that could observe `child`) and
        // resets it to `0` afterwards, while side A leaves `child.value = 0` across `ping`.
        // Settling `caller_world` keeps the two call snapshots distinct so this must not report
        // equivalent.
        cmd.forge_fuse()
            .args([
                "equivalence",
                "--code-a",
                &sum_salt,
                "--code-b",
                &direct_salt,
                "--sig",
                "deployTouchPingReset(uint256,uint256)",
                "--value",
                "0",
            ])
            .assert_failure()
            .stderr_eq(str![[r#"
Error: equivalence check incomplete (Error): the solver's counterexample 0x[..] did not replay concretely; it answers 2 calls into unknown code[..]

"#]]);

        // Matching positive control: when both sides write `child.value = 1` before `ping` and
        // reset to `0` afterwards, settling `caller_world` and equating pre-state balances proves
        // equivalence.
        cmd.forge_fuse()
            .args([
                "equivalence",
                "--code-a",
                &sum_salt,
                "--code-b",
                &direct_salt,
                "--sig",
                "deploySetPingReset(uint256,uint256)",
                "--value",
                "0",
            ])
            .assert_success()
            .stdout_eq(str![[r#"
Equivalent: no explored input distinguishes the two contracts.
Explored [..]

"#]]);
    }
}

#[forgetest]
fn equivalence_lets_creations_collide_with_existing_accounts(cmd: _) {
    // Both codes run `create`, after which one returns whether it failed and the other `result`.
    let failed = |create: &str, result: &str| {
        [format!("0x{create}155f5260205ff3"), format!("0x{create}50{result}5f5260205ff3")]
    };
    let args = ["--value", "0", "--calldata-lengths", "0", "--promise-no-reent"];

    // An earlier call may have deployed to the address of `create(0, 0, 0)`.
    let create = "5f5f5ff0";
    let [code_a, code_b] = failed(create, "5f");
    equivalence(&mut cmd, &code_a, &code_b, &args).assert_failure().stdout_eq(str![[r#"
Not equivalent: the contracts differ on calldata 0x
  sender [..], value 0, block 0, timestamp 0
  pre-state [..] of 0x5615dEB798BB3E4dFa0139dFa1b3D433Cc23b72f: [..]
  code-a: returned 0x0000000000000000000000000000000000000000000000000000000000000001
  code-b: returned 0x0000000000000000000000000000000000000000000000000000000000000000
Explored [..]

"#]]);

    // The same for `create2(0, 0, 0, 0)` and its address.
    let create2 = "5f5f5f5ff5";
    let address = "737a3d6f26c2a4bdd09dd9377a260f5a65f364bee8";
    let [code_a, code_b] = failed(create2, "5f");
    equivalence(&mut cmd, &code_a, &code_b, &args).assert_failure().stdout_eq(str![[r#"
Not equivalent: the contracts differ on calldata 0x
  sender [..], value 0, block 0, timestamp 0
  pre-state [..] of 0x7A3d6f26C2A4BdD09dD9377A260f5a65f364Bee8: [..]
  code-a: returned 0x0000000000000000000000000000000000000000000000000000000000000001
  code-b: returned 0x0000000000000000000000000000000000000000000000000000000000000000
Explored [..]

"#]]);

    // After `require(extcodehash(address) == keccak256(""))`, only a nonce can be there.
    let [code_a, code_b] = failed(&format!("{address}3f5f5f20146020575f5ffd5b{create2}"), "5f");
    equivalence(&mut cmd, &code_a, &code_b, &args).assert_failure().stdout_eq(str![[r#"
Not equivalent: the contracts differ on calldata 0x
  sender [..], value 0, block 0, timestamp 0
  pre-state nonce of 0x7A3d6f26C2A4BdD09dD9377A260f5a65f364Bee8: [..]
  code-a: returned 0x0000000000000000000000000000000000000000000000000000000000000001
  code-b: returned 0x0000000000000000000000000000000000000000000000000000000000000000
Explored [..]

"#]]);

    // The creation always fails if the address is the sender, which has a nonce, if a
    // `staticcall` to it returned data, if it has code after `call(gas(), 0xdead, 0, 0, 0, 0, 0)`,
    // and after the same creation.
    for taken in [
        format!("{address}3314601d575f5ffd5b"),
        format!("5f5f5f5f{address}5afa503d6023575f5ffd5b"),
        format!("5f5f5f5f5f61dead5af150{address}3b6027575f5ffd5b"),
        format!("{create2}50"),
    ] {
        let [code_a, code_b] = failed(&format!("{taken}{create2}"), "6001");
        assert_equivalent(&mut cmd, &code_a, &code_b, &args);
    }

    // A failed creation uses up the nonce, so after `require(extcodehash(next) == 0)`, the second
    // of two always succeeds.
    let next = "732e234dae75c793f67a35089c9d99245e1c58470b";
    let creates = format!("{next}3f15601d575f5ffd5b{create}50{create}");
    let [code_a, code_b] = failed(&creates, "5f");
    assert_equivalent(&mut cmd, &code_a, &code_b, &args);

    // The code size at the address of `create2(0, 0, 0, calldataload(0))` is the same before and
    // after it: the created contract has no code, and none is created where there is some.
    let create2 = "5f355f5f5ff5";
    let address = "305f5260ff600b535f356020525f5f206040526055600b20";
    assert_equivalent(
        &mut cmd,
        &format!("0x{address}3b{create2}505f5260205ff3"),
        &format!("0x{create2}50{address}3b5f5260205ff3"),
        &["--value", "0", "--calldata-lengths", "32"],
    );

    // `return(0, create2(0, 22, 10, salt))` for code that returns one byte: the sender pays the
    // call value, and is not at the created address.
    let clone =
        |salt: &str| format!("0x6960016000526001601ff35f525f35{salt}600a60165ff55f5260205ff3");
    let args = ["--calldata-lengths", "32"];
    assert_equivalent(&mut cmd, &clone(""), &clone("600118600118"), &args);
    not_equivalent(&mut cmd, &clone(""), &clone("600118"), &args);
}

#[forgetest]
fn equivalence_masks_dirty_upper_bits_on_target_operands(prj: _, cmd: _) {
    prj.add_source(
        "Managed.sol",
        r#"
interface Authority {
    function canCall(address user, address target, bytes4 sig) external view returns (bool);
}

contract ManagedMasked {
    Authority public authority;

    function restricted() external view returns (bool) {
        Authority auth = authority;
        if (address(auth).code.length == 0) return false;
        return auth.canCall(msg.sender, address(this), msg.sig);
    }
}

contract ManagedUnmasked {
    uint256 authoritySlot;

    function restricted() external view returns (bool allowed) {
        bytes4 sig = msg.sig;
        assembly {
            let raw := sload(0)
            if iszero(iszero(extcodesize(raw))) {
                let ptr := mload(0x40)
                mstore(ptr, 0xb700961300000000000000000000000000000000000000000000000000000000)
                mstore(add(ptr, 0x04), caller())
                mstore(add(ptr, 0x24), address())
                mstore(add(ptr, 0x44), sig)
                let ok := staticcall(gas(), raw, ptr, 0x64, 0x00, 0x20)
                if iszero(ok) {
                    returndatacopy(0x00, 0x00, returndatasize())
                    revert(0x00, returndatasize())
                }
                if lt(returndatasize(), 0x20) { revert(0x00, 0x00) }
                let value := mload(0x00)
                if gt(value, 1) { revert(0x00, 0x00) }
                allowed := value
            }
        }
    }
}
"#,
    );
    let [masked, unmasked] = deployed_bytecodes(&mut cmd, ["ManagedMasked", "ManagedUnmasked"]);

    assert_equivalent(&mut cmd, &masked, &unmasked, &["--sig", "restricted()"]);

    // Constrain `sload(0) & ADDRESS_MASK == 0x1234` while leaving bits 160..255 unconstrained,
    // then compare `extcodesize(0x1234)` against `extcodesize(sload(0))`.
    let fixed_concrete = "0x5f5473ffffffffffffffffffffffffffffffffffffffff16611234146022575f5ffd5b6112343b5f5260205ff3";
    let fixed_unmasked = "0x5f5473ffffffffffffffffffffffffffffffffffffffff16611234146022575f5ffd5b5f543b5f5260205ff3";
    assert_equivalent(&mut cmd, fixed_concrete, fixed_unmasked, &["--calldata-lengths", "0"]);

    // Constrain `sload(0) & ADDRESS_MASK == 0x1234` while leaving bits 160..255 unconstrained,
    // then compare `selfdestruct(0x1234)` against `selfdestruct(sload(0))`.
    let sd_concrete =
        "0x5f5473ffffffffffffffffffffffffffffffffffffffff16611234146022575f5ffd5b611234ff";
    let sd_unmasked =
        "0x5f5473ffffffffffffffffffffffffffffffffffffffff16611234146022575f5ffd5b5f54ff";
    assert_equivalent(&mut cmd, sd_concrete, sd_unmasked, &["--calldata-lengths", "0"]);
}

#[forgetest]
fn equivalence_replays_symbolic_external_code_size(prj: _, cmd: _) {
    prj.add_source(
        "InitializerTarget.sol",
        r#"
contract InitializerPreserveUpper {
    address authority;

    function init(address target) external {
        require(target.code.length != 0);
        authority = target;
    }
}

contract InitializerOverwriteWord {
    uint256 authoritySlot;

    function init(address target) external {
        require(target.code.length != 0);
        assembly {
            sstore(0, and(target, 0xffffffffffffffffffffffffffffffffffffffff))
        }
    }
}

contract InitializerOverwriteByCodehash {
    uint256 authoritySlot;

    function init(address target) external {
        bytes32 hash = target.codehash;
        require(hash != bytes32(0) && hash != keccak256(""));
        assembly {
            sstore(0, and(target, 0xffffffffffffffffffffffffffffffffffffffff))
        }
    }
}
"#,
    );
    let [preserve, overwrite, by_codehash] = deployed_bytecodes(
        &mut cmd,
        ["InitializerPreserveUpper", "InitializerOverwriteWord", "InitializerOverwriteByCodehash"],
    );

    // The solver may pick any target with code.
    let found = equivalence(&mut cmd, &preserve, &overwrite, &["--sig", "init(address)", "--json"])
        .assert_failure()
        .get_output()
        .stdout_lossy();
    let found: serde_json::Value = serde_json::from_str(found.trim()).unwrap();
    assert_eq!(found["status"], "not_equivalent", "{found}");
    assert_eq!(found["code_a"]["success"], true, "{found}");
    assert_eq!(found["code_b"]["success"], true, "{found}");
    assert_eq!(found["storage"][0]["slot"], "0x0", "{found}");
    let target = found["args"][0].as_str().unwrap().to_lowercase();
    assert!(found["env"]["code_sizes"][&target].as_u64() > Some(0), "{found}");

    // Checking `code.length != 0` is equivalent to EIP-1052 `codehash != 0 && codehash !=
    // keccak256("")`.
    assert_equivalent(&mut cmd, &overwrite, &by_codehash, &["--sig", "init(address)"]);
}

#[forgetest]
fn equivalence_replays_drained_eoa_and_harness_accounts(prj: _, cmd: _) {
    prj.add_source(
        "Eip1052Accounts.sol",
        r#"
contract DrainedEoaCheck {
    function check(address target) external view returns (bool) {
        return target != msg.sender && target.codehash == keccak256("") && target.balance == 0;
    }
}

contract AlwaysFalse {
    function check(address) external pure returns (bool) {
        return false;
    }
}

contract AlwaysTrue {
    function check(address) external pure returns (bool) {
        return true;
    }
}

contract CodehashZero {
    function check(address target) external view returns (bool) {
        return target.codehash == bytes32(0);
    }
}

contract ZeroBalanceAndCode {
    function check(address target) external view returns (bool) {
        return target.balance == 0 && target.code.length == 0;
    }
}

contract ConsoleCodehashZero {
    address constant CONSOLE = 0x000000000000000000636F6e736F6c652e6c6f67;

    function check(address) external view returns (bool) {
        return CONSOLE.codehash == bytes32(0);
    }
}
"#,
    );
    let [drained_eoa, always_false, always_true, codehash_zero, zero_bal_code, console_hash] =
        deployed_bytecodes(
            &mut cmd,
            [
                "DrainedEoaCheck",
                "AlwaysFalse",
                "AlwaysTrue",
                "CodehashZero",
                "ZeroBalanceAndCode",
                "ConsoleCodehashZero",
            ],
        );

    // A drained EOA (`balance == 0 && codesize == 0 && nonce > 0`) has `codehash == keccak256("")`.
    equivalence(&mut cmd, &drained_eoa, &always_false, &["--sig", "check(address)"])
        .assert_failure()
        .stdout_eq(str![[r#"
Not equivalent: the contracts differ on calldata [..]
  args:   ([..])
  sender [..], value [..], block [..], timestamp [..]
  pre-state nonce of [..]: [..]
  code-a: returned 0x0000000000000000000000000000000000000000000000000000000000000001
  code-b: returned 0x0000000000000000000000000000000000000000000000000000000000000000
Explored [..]

"#]]);
    let drained_json =
        equivalence(&mut cmd, &drained_eoa, &always_false, &["--sig", "check(address)", "--json"])
            .assert_failure()
            .get_output()
            .stdout_lossy();
    let drained_json: serde_json::Value = serde_json::from_str(drained_json.trim()).unwrap();
    assert_eq!(drained_json["status"], "not_equivalent");
    assert!(
        drained_json["env"]["nonces"].as_object().is_some_and(
            |nonces| !nonces.is_empty() && nonces.values().all(|n| n.as_u64() > Some(0))
        ),
        "{drained_json}"
    );

    // `t.codehash == 0` differs from `t.balance == 0 && t.code.length == 0` on a drained EOA.
    equivalence(&mut cmd, &codehash_zero, &zero_bal_code, &["--sig", "check(address)"])
        .assert_failure()
        .stdout_eq(str![[r#"
Not equivalent: the contracts differ on calldata [..]
  args:   ([..])
  sender [..], value [..], block [..], timestamp [..]
  pre-state nonce of [..]: [..]
  code-a: returned 0x0000000000000000000000000000000000000000000000000000000000000000
  code-b: returned 0x0000000000000000000000000000000000000000000000000000000000000001
Explored [..]

"#]]);

    // Hardhat console may be funded or drained.
    equivalence(&mut cmd, &console_hash, &always_true, &["--sig", "check(address)"])
        .assert_failure()
        .stdout_eq(str![[r#"
Not equivalent: the contracts differ on calldata [..]
...
  code-a: returned 0x0000000000000000000000000000000000000000000000000000000000000000
  code-b: returned 0x0000000000000000000000000000000000000000000000000000000000000001
Explored [..]

"#]]);

    // Specific non-empty unknown `EXTCODEHASH` equality explains why zero-filled placeholder code
    // cannot replay the arbitrary preimage.
    equivalence(&mut cmd, "0x5f353f6005145f5260205ff3", "0x60205ff3", &["--calldata-lengths", "32"])
        .assert_failure()
        .stderr_eq(str![[r#"
Error: equivalence check incomplete (Error): the solver's counterexample [..] did not replay concretely; it constrains EXTCODEHASH of unknown non-empty code (replay installs zero-filled placeholder bytecode)[..]

"#]]);
}

#[forgetest]
fn equivalence_keeps_active_precompile_codesize_zero(prj: _, cmd: _) {
    prj.update_config(|config| config.evm_version = EvmVersion::Osaka);
    prj.add_source(
        "PrecompileCodeSize.sol",
        r#"
contract PrecompileCheck {
    function check(address target) external view returns (uint256) {
        if (target.code.length != 0) {
            if (target == address(0x01) || target == address(0x0a) || target == address(0x100)) {
                return 1;
            }
        }
        if (address(0x01).code.length != 0) {
            return 2;
        }
        uint256 bal = target.balance;
        bytes32 hash = target.codehash;
        if (target == address(0x01)) {
            if (bal == 0 && hash != bytes32(0)) {
                return 3;
            }
            if (bal != 0 && hash != keccak256("")) {
                return 4;
            }
        }
        return 0;
    }
}

contract AlwaysZero {
    function check(address) external view returns (uint256) {
        return 0;
    }
}
"#,
    );
    let [check, zero] = deployed_bytecodes(&mut cmd, ["PrecompileCheck", "AlwaysZero"]);

    assert_equivalent(&mut cmd, &check, &zero, &["--sig", "check(address)"]);
}

#[forgetest]
fn equivalence_enforces_cancun_origin_codesize_and_preserves_contract_caller(prj: _, cmd: _) {
    prj.update_config(|config| config.evm_version = EvmVersion::Cancun);
    prj.add_source(
        "OriginAndSenderCode.sol",
        r#"
contract OriginHasCode {
    function check() external view returns (bool) {
        return tx.origin.code.length > 0;
    }
}

contract SenderHasCode {
    function check() external view returns (bool) {
        return msg.sender.code.length > 0;
    }
}

contract SubcallTarget {
    function check() external view returns (bool) {
        return msg.sender != tx.origin && msg.sender.code.length > 0 && tx.origin.code.length == 0;
    }
}

contract CallsTargetContract {
    function check() external returns (bool) {
        SubcallTarget target = new SubcallTarget();
        return target.check();
    }
}

contract CreatesOnlyAndFalse {
    function check() external returns (bool) {
        new SubcallTarget();
        return false;
    }
}

contract AlwaysFalse {
    function check() external pure returns (bool) {
        return false;
    }
}

contract SenderCodeReadsOriginA {
    function check() external view returns (uint256) {
        if (msg.sender.code.length == 0) {
            return 0;
        }
        return tx.origin.code.length > 0 ? 1 : 2;
    }
}

contract SenderCodeReadsOriginB {
    function check() external view returns (uint256) {
        if (msg.sender.code.length == 0) {
            return 0;
        }
        return tx.origin.code.length > 0 ? 4 : 3;
    }
}
"#,
    );
    let [
        origin_has_code,
        sender_has_code,
        calls_target,
        creates_only,
        always_false,
        sender_origin_a,
        sender_origin_b,
    ] = deployed_bytecodes(
        &mut cmd,
        [
            "OriginHasCode",
            "SenderHasCode",
            "CallsTargetContract",
            "CreatesOnlyAndFalse",
            "AlwaysFalse",
            "SenderCodeReadsOriginA",
            "SenderCodeReadsOriginB",
        ],
    );

    // On Cancun, EIP-3607 forbids deployed code at `tx.origin`, so `tx.origin.code.length > 0` is
    // unreachable and equivalent to `false`.
    assert_equivalent(&mut cmd, &origin_has_code, &always_false, &["--sig", "check()"]);

    // A contract calling the contract under test (`msg.sender != tx.origin`) can still have
    // deployed code on Cancun and replays concretely.
    let sender_json =
        equivalence(&mut cmd, &sender_has_code, &always_false, &["--sig", "check()", "--json"])
            .assert_failure()
            .get_output()
            .stdout_lossy();
    let sender_json: serde_json::Value = serde_json::from_str(sender_json.trim()).unwrap();
    assert_eq!(sender_json["status"], "not_equivalent", "{sender_json}");
    let caller = sender_json["env"]["caller"].as_str().unwrap();
    let origin = sender_json["env"]["origin"].as_str().unwrap();
    assert_ne!(caller, origin, "{sender_json}");
    assert!(
        sender_json["env"]["code_sizes"][caller].as_u64().is_some_and(|len| len > 0),
        "{sender_json}"
    );
    assert!(sender_json["env"]["code_sizes"][origin].is_null(), "{sender_json}");

    // When a contract calls another contract during the transaction, the callee observes
    // `msg.sender != tx.origin`, `msg.sender.code.length > 0`, and `tx.origin.code.length == 0`.
    equivalence(&mut cmd, &calls_target, &creates_only, &["--sig", "check()"])
        .assert_failure()
        .stdout_eq(str![[r#"
Not equivalent: the contracts differ on calldata [..]
  args:   ()
  sender [..], value [..], block [..], timestamp [..]
  code-a: returned 0x0000000000000000000000000000000000000000000000000000000000000001
  code-b: returned 0x0000000000000000000000000000000000000000000000000000000000000000
Explored [..]

"#]]);

    // When a top-level counterexample requires a contract caller (`env.caller != env.origin`) and
    // also reads `ORIGIN`, concrete replay sends the transaction from `env.caller` (setting
    // `tx.origin = env.caller`) and cannot faithfully replay `tx.origin`, so it stays incomplete.
    equivalence(&mut cmd, &sender_origin_a, &sender_origin_b, &["--sig", "check()"])
        .assert_failure()
        .stderr_eq(str![[r#"
Error: equivalence check incomplete (Error): the solver's counterexample [..] did not replay concretely; it needs tx.origin to differ from the sender

"#]]);
}

#[forgetest]
fn equivalence_allows_eip7702_origin_only_at_designator_length_on_osaka(prj: _, cmd: _) {
    prj.update_config(|config| config.evm_version = EvmVersion::Osaka);
    prj.add_source(
        "OsakaOriginCode.sol",
        r#"
contract OriginHasAnyCode {
    function check() external view returns (bool) {
        return tx.origin.code.length > 0;
    }
}

contract OriginHasOneByteCode {
    function check() external view returns (bool) {
        return tx.origin.code.length == 1;
    }
}

contract DirectOriginHasLongCode {
    function g(address) external view returns (bool) {
        return msg.sender == tx.origin && tx.origin.code.length > 23;
    }
}

contract OriginHasLongCode {
    function check() external view returns (bool) {
        return tx.origin.code.length > 23;
    }
}

contract OriginIsHistoryStorage {
    address constant HISTORY_STORAGE = 0x0000F90827F1C53a10cb7A02335B175320002935;

    function check() external view returns (bool) {
        return tx.origin == HISTORY_STORAGE;
    }
}

contract SenderHasLongCode {
    function check() external view returns (bool) {
        return msg.sender.code.length > 23;
    }
}

contract AlwaysFalse {
    function check() external pure returns (bool) {
        return false;
    }

    function g(address) external pure returns (bool) {
        return false;
    }
}
"#,
    );
    let [any_code, one_byte, direct_long, origin_long, origin_history, sender_long, always_false] =
        deployed_bytecodes(
            &mut cmd,
            [
                "OriginHasAnyCode",
                "OriginHasOneByteCode",
                "DirectOriginHasLongCode",
                "OriginHasLongCode",
                "OriginIsHistoryStorage",
                "SenderHasLongCode",
                "AlwaysFalse",
            ],
        );

    // On Osaka (EIP-7702), `tx.origin` cannot have arbitrary 1-byte contract code...
    assert_equivalent(&mut cmd, &one_byte, &always_false, &["--sig", "check()"]);

    // ...nor can `tx.origin` be placed on Prague+'s predeployed 68-byte EIP-2935 history storage
    // contract (`0x0000F90827F1C53a10cb7A02335B175320002935`), whether `msg.sender == tx.origin`
    // or not, or when tested by address directly.
    assert_equivalent(&mut cmd, &direct_long, &always_false, &["--sig", "g(address)"]);
    assert_equivalent(&mut cmd, &origin_long, &always_false, &["--sig", "check()"]);
    assert_equivalent(&mut cmd, &origin_history, &always_false, &["--sig", "check()"]);

    // A contract `msg.sender` (`msg.sender != tx.origin`) with >23 bytes of code still replays.
    let sender_long_json =
        equivalence(&mut cmd, &sender_long, &always_false, &["--sig", "check()", "--json"])
            .assert_failure()
            .get_output()
            .stdout_lossy();
    let sender_long_json: serde_json::Value =
        serde_json::from_str(sender_long_json.trim()).unwrap();
    assert_eq!(sender_long_json["status"], "not_equivalent", "{sender_long_json}");
    assert_ne!(
        sender_long_json["env"]["caller"], sender_long_json["env"]["origin"],
        "{sender_long_json}"
    );

    // ...and an EOA with a 23-byte EIP-7702 delegation designator can originate a transaction and
    // replays legally with EIP-3607 enabled.
    let osaka_json =
        equivalence(&mut cmd, &any_code, &always_false, &["--sig", "check()", "--json"])
            .assert_failure()
            .get_output()
            .stdout_lossy();
    let osaka_json: serde_json::Value = serde_json::from_str(osaka_json.trim()).unwrap();
    assert_eq!(osaka_json["status"], "not_equivalent", "{osaka_json}");
    let origin = osaka_json["env"]["origin"].as_str().unwrap();
    assert_eq!(osaka_json["env"]["code_sizes"][origin].as_u64(), Some(23), "{osaka_json}");
}

#[forgetest]
fn equivalence_leaves_unknown_codesize_unbounded_before_spurious_dragon(prj: _, cmd: _) {
    prj.update_config(|config| config.evm_version = EvmVersion::Homestead);
    // `gt(extcodesize(calldataload(0)), 24576)` vs `false` (no PUSH0 on Homestead).
    let gt_eip170 = "0x6000353b6160001060005260206000f3";
    let always_false = "0x600060005260206000f3";

    // On Homestead (before EIP-170), unknown code size is not capped at 24576.
    let found =
        equivalence(&mut cmd, gt_eip170, always_false, &["--calldata-lengths", "32", "--json"])
            .assert_failure()
            .get_output()
            .stdout_lossy();
    let found: serde_json::Value = serde_json::from_str(found.trim()).unwrap();
    assert_eq!(found["status"], "not_equivalent", "{found}");
    assert!(
        found["env"]["code_sizes"]
            .as_object()
            .is_some_and(|sizes| sizes.values().any(|size| size.as_u64() > Some(24576))),
        "{found}"
    );
}

#[forgetest]
fn equivalence_tracks_post_transfer_balance_and_codehash_for_aliased_accounts(prj: _, cmd: _) {
    prj.add_source(
        "PostTransferAlias.sol",
        r#"
contract CodehashAfterTransfer {
    function check(address e, address c) external returns (bool) {
        bytes32 h1 = e.codehash;
        (bool ok,) = c.call{value: 1}("");
        bytes32 h2 = c.codehash;
        require(ok && e == c && h1 == bytes32(0) && h2 != bytes32(0));
        return true;
    }
}

contract BalanceAfterTransfer {
    function check(address e, address c, address x) external returns (bool) {
        bytes32 h1 = e.codehash;
        (bool ok,) = c.call{value: 1}("");
        require(ok && x == e && e == c && h1 == bytes32(0) && x.balance == 1);
        return true;
    }
}

contract AlwaysRevertTwo {
    function check(address, address) external pure returns (bool) {
        revert();
    }
}

contract AlwaysRevertThree {
    function check(address, address, address) external pure returns (bool) {
        revert();
    }
}
"#,
    );
    let [codehash_after, balance_after, revert_two, revert_three] = deployed_bytecodes(
        &mut cmd,
        ["CodehashAfterTransfer", "BalanceAfterTransfer", "AlwaysRevertTwo", "AlwaysRevertThree"],
    );

    // Sending 1 wei to an empty account `c == e` changes `c.codehash` from 0 to keccak256("").
    equivalence(
        &mut cmd,
        &codehash_after,
        &revert_two,
        &["--sig", "check(address,address)", "--promise-no-reent"],
    )
    .assert_failure()
    .stdout_eq(str![[r#"
Not equivalent: the contracts differ on calldata [..]
  args:   ([..])
  sender [..], value [..], block [..], timestamp [..]
  code-a: returned 0x0000000000000000000000000000000000000000000000000000000000000001
  code-b: reverted with no data
...
Explored [..]

"#]]);

    // Reading `x.balance` with `x == e == c` after transferring 1 wei to `c` sees the updated
    // balance rather than `e`'s pre-state balance.
    equivalence(
        &mut cmd,
        &balance_after,
        &revert_three,
        &["--sig", "check(address,address,address)", "--promise-no-reent"],
    )
    .assert_failure()
    .stdout_eq(str![[r#"
Not equivalent: the contracts differ on calldata [..]
  args:   ([..])
  sender [..], value [..], block [..], timestamp [..]
  code-a: returned 0x0000000000000000000000000000000000000000000000000000000000000001
  code-b: reverted with no data
...
Explored [..]

"#]]);
}

#[forgetest]
fn equivalence_tracks_origin_read_per_path(prj: _, cmd: _) {
    prj.update_config(|config| config.evm_version = EvmVersion::Cancun);
    prj.add_source(
        "OriginOtherPath.sol",
        r#"
contract OriginOnUnrelatedPathA {
    function check(bool branch) external view returns (bool) {
        if (branch) {
            return tx.origin == address(0);
        }
        return msg.sender.code.length > 0;
    }
}

contract OriginOnUnrelatedPathB {
    function check(bool branch) external view returns (bool) {
        if (branch) {
            return tx.origin == address(0);
        }
        return false;
    }
}

contract OriginTernaryChain {
    function mix(uint16 mask) external view returns (uint256 acc) {
        unchecked {
            for (uint256 i = 0; i < 10; i++) {
                address picked = ((mask >> i) & 1) == 0 ? tx.origin : msg.sender;
                acc ^= uint256(uint160(picked)) << i;
            }
        }
    }
}

// Same code under another name, so its bytecode differs and the check really runs.
contract OriginTernaryChainCopy {
    function mix(uint16 mask) external view returns (uint256 acc) {
        unchecked {
            for (uint256 i = 0; i < 10; i++) {
                address picked = ((mask >> i) & 1) == 0 ? tx.origin : msg.sender;
                acc ^= uint256(uint160(picked)) << i;
            }
        }
    }
}
"#,
    );
    let [code_a, code_b, ternary_chain, ternary_chain_copy] = deployed_bytecodes(
        &mut cmd,
        [
            "OriginOnUnrelatedPathA",
            "OriginOnUnrelatedPathB",
            "OriginTernaryChain",
            "OriginTernaryChainCopy",
        ],
    );

    // `branch == true` reads `ORIGIN`, but the differing path (`branch == false`) does not, so a
    // contract-caller counterexample with `caller != origin` still replays faithfully.
    let found = equivalence(&mut cmd, &code_a, &code_b, &["--sig", "check(bool)", "--json"])
        .assert_failure()
        .get_output()
        .stdout_lossy();
    let found: serde_json::Value = serde_json::from_str(found.trim()).unwrap();
    assert_eq!(found["status"], "not_equivalent", "{found}");
    assert_ne!(found["env"]["caller"], found["env"]["origin"], "{found}");

    // Pure `c ? tx.origin : msg.sender` diamonds still merge in equivalence instead of forking
    // exponentially on every ternary.
    let merged = equivalence(
        &mut cmd,
        &ternary_chain,
        &ternary_chain_copy,
        &["--sig", "mix(uint16)", "--value", "0", "--json"],
    )
    .assert_success()
    .get_output()
    .stdout_lossy();
    let merged: serde_json::Value = serde_json::from_str(merged.trim()).unwrap();
    assert_eq!(merged["status"], "equivalent", "{merged}");
    assert!(merged["stats"]["paths"].as_u64().unwrap() <= 4, "{merged}");
}

#[forgetest]
fn equivalence_proves_nested_symbolic_length_keccak_congruence(prj: _, cmd: _) {
    prj.add_source(
        "ShortStringDomain.sol",
        r#"
contract ShortStringDomainA {
    string internal _name;

    function domainSeparator() external view returns (bytes32) {
        return separator();
    }

    function flippedByte() external view returns (bytes32) {
        return separator();
    }

    function extraByte() external view returns (bytes32) {
        return separator();
    }

    function separator() internal view returns (bytes32 out) {
        assembly {
            let data := sload(_name.slot)
            if and(data, 1) { revert(0, 0) }
            let len := shr(1, and(data, 0xff))
            // The looser bound gives a larger hash buffer than in the other contract.
            if gt(len, 32) { revert(0, 0) }
            mstore(0, and(data, not(0xff)))
            let nameHash := keccak256(0, len)
            if eq(len, 32) { revert(0, 0) }
            mstore(0, nameHash)
            mstore(32, address())
            out := keccak256(0, 64)
        }
    }
}

contract ShortStringDomainB {
    string internal _name;

    function domainSeparator() external view returns (bytes32) {
        return separator(0, 0);
    }

    function flippedByte() external view returns (bytes32) {
        return separator(1 << 248, 0);
    }

    function extraByte() external view returns (bytes32) {
        return separator(0, 1);
    }

    function separator(uint256 flip, uint256 extra) internal view returns (bytes32 out) {
        assembly {
            let data := sload(_name.slot)
            if and(data, 1) { revert(0, 0) }
            let len := div(and(data, 0xff), 2)
            if gt(len, 31) { revert(0, 0) }
            // Leaves the length byte in the memory past the string.
            mstore(0, xor(data, flip))
            mstore(0, keccak256(0, add(len, extra)))
            mstore(32, address())
            out := keccak256(0, 64)
        }
    }
}
"#,
    );
    let [a, b] = deployed_bytecodes(&mut cmd, ["ShortStringDomainA", "ShortStringDomainB"]);
    assert_equivalent(&mut cmd, &a, &b, &["--sig", "domainSeparator()", "--value", "0"]);
    not_equivalent(&mut cmd, &a, &b, &["--sig", "flippedByte()", "--value", "0"]);
    not_equivalent(&mut cmd, &a, &b, &["--sig", "extraByte()", "--value", "0"]);
}

#[forgetest]
fn equivalence_unknown_call_balance_order_matches_across_sides(prj: _, cmd: _) {
    prj.add_source(
        "UnknownCallBalanceOrder.sol",
        r#"
contract CallFixedThenSymbolicA {
    address constant FIXED = address(0x1111111111111111111111111111111111111111);

    function run(address receiver, uint256 amount) external {
        (bool ok1,) = FIXED.call("");
        require(ok1);
        (bool ok2,) = receiver.call{value: amount}("");
        require(ok2);
    }
}

contract CallFixedThenSymbolicB {
    address constant FIXED = address(0x1111111111111111111111111111111111111111);

    function run(address receiver, uint256 amount) external {
        (bool ok1,) = FIXED.call("");
        if (!ok1) revert();
        (bool ok2,) = receiver.call{value: amount}("");
        if (!ok2) revert();
    }
}
"#,
    );
    let [code_a, code_b] =
        deployed_bytecodes(&mut cmd, ["CallFixedThenSymbolicA", "CallFixedThenSymbolicB"]);

    // Side B inherits side A's `symbolic_code_accounts`, which already includes `receiver`. Reading
    // `FIXED`'s pre-state balance on side B must only wrap accounts recorded before `FIXED`, not
    // `receiver`, otherwise `FIXED == receiver` produces a spurious balance mismatch.
    assert_equivalent(
        &mut cmd,
        &code_a,
        &code_b,
        &["--sig", "run(address,uint256)", "--promise-no-reent", "--value", "0", "--empty-storage"],
    );
}

#[forgetest]
fn equivalence_models_codeless_unknown_calls(prj: _, cmd: _) {
    prj.add_source(
        "CodelessUnknownCall.sol",
        r#"
contract CodeCheckBeforeCall {
    function voidStaticCall(address target) external view {
        require(uint160(target) > 0x1000);
        assembly {
            if iszero(extcodesize(target)) { revert(0, 0) }
            let ok := staticcall(gas(), target, 0, 0, 0, 0)
            if iszero(ok) { revert(0, 0) }
        }
    }

    function voidStaticCallPrecompile(address target) external view {
        require(target == address(2) || target == address(0x2000));
        assembly {
            if iszero(extcodesize(target)) { revert(0, 0) }
            let ok := staticcall(gas(), target, 0, 0, 0, 0)
            if iszero(ok) { revert(0, 0) }
        }
    }

    function voidCall(address target) external payable {
        require(uint160(target) > 0x1000);
        assembly {
            if iszero(extcodesize(target)) { revert(0, 0) }
            let ok := call(gas(), target, callvalue(), 0, 0, 0, 0)
            if iszero(ok) { revert(0, 0) }
        }
    }

    function missingCodeCheck(address target) external view {
        require(uint160(target) > 0x1000);
        assembly {
            if iszero(extcodesize(target)) { revert(0, 0) }
            let ok := staticcall(gas(), target, 0, 0, 0, 0)
            if iszero(ok) { revert(0, 0) }
        }
    }

    function codelessZeroValueNoOp(address target, address observer) external returns (uint256 out) {
        require(uint160(target) > 0x1000);
        require(target.code.length == 0);
        assembly {
            let ok1 := call(gas(), target, 0, 0, 0, 0, 0)
            if iszero(ok1) { revert(0, 0) }
            let ok2 := staticcall(gas(), observer, 0, 0, 0, 0x20)
            if or(iszero(ok2), lt(returndatasize(), 0x20)) { revert(0, 0) }
            out := mload(0)
        }
    }

    function codelessValueChangesWorld(address t1, address t2, address observer) external payable returns (uint256 out) {
        require(msg.value == 2);
        require(uint160(t1) > 0x1000 && uint160(t2) > 0x1000 && uint160(observer) > 0x1000);
        require(t1 != t2 && t1 != observer && t2 != observer);
        require(t1.code.length == 0 && t2.code.length == 0);
        assembly {
            let ok1 := call(gas(), t1, 1, 0, 0, 0, 0)
            if iszero(ok1) { revert(0, 0) }
            let ok2 := staticcall(gas(), observer, 0, 0, 0, 0x20)
            if or(iszero(ok2), lt(returndatasize(), 0x20)) { revert(0, 0) }
            out := mload(0)
            let ok3 := call(gas(), t2, 1, 0, 0, 0, 0)
            if iszero(ok3) { revert(0, 0) }
        }
    }

    function deployedByEarlierCall(address target, address factory) external returns (uint256 out) {
        require(uint160(target) > 0x1000 && uint160(factory) > 0x1000 && target != factory);
        require(target.code.length == 0);
        assembly {
            let ok1 := call(gas(), factory, 0, 0, 0, 0, 0)
            if iszero(ok1) { revert(0, 0) }
            let ok2 := staticcall(gas(), target, 0, 0, 0, 0)
            if iszero(ok2) { revert(0, 0) }
            out := returndatasize()
        }
    }
}

contract CodeCheckAfterCall {
    function voidStaticCall(address target) external view {
        require(uint160(target) > 0x1000);
        assembly {
            let ok := staticcall(gas(), target, 0, 0, 0, 0)
            if iszero(ok) { revert(0, 0) }
            if iszero(returndatasize()) {
                if iszero(extcodesize(target)) { revert(0, 0) }
            }
        }
    }

    function voidStaticCallPrecompile(address target) external view {
        require(target == address(2) || target == address(0x2000));
        assembly {
            let ok := staticcall(gas(), target, 0, 0, 0, 0)
            if iszero(ok) { revert(0, 0) }
            if iszero(returndatasize()) {
                if iszero(extcodesize(target)) { revert(0, 0) }
            }
        }
    }

    function voidCall(address target) external payable {
        require(uint160(target) > 0x1000);
        assembly {
            let ok := call(gas(), target, callvalue(), 0, 0, 0, 0)
            if iszero(ok) { revert(0, 0) }
            if iszero(returndatasize()) {
                if iszero(extcodesize(target)) { revert(0, 0) }
            }
        }
    }

    function missingCodeCheck(address target) external view {
        require(uint160(target) > 0x1000);
        assembly {
            let ok := staticcall(gas(), target, 0, 0, 0, 0)
            if iszero(ok) { revert(0, 0) }
        }
    }

    function codelessZeroValueNoOp(address target, address observer) external returns (uint256 out) {
        require(uint160(target) > 0x1000);
        require(target.code.length == 0);
        assembly {
            let ok2 := staticcall(gas(), observer, 0, 0, 0, 0x20)
            if or(iszero(ok2), lt(returndatasize(), 0x20)) { revert(0, 0) }
            out := mload(0)
        }
    }

    function codelessValueChangesWorld(address t1, address t2, address observer) external payable returns (uint256 out) {
        require(msg.value == 2);
        require(uint160(t1) > 0x1000 && uint160(t2) > 0x1000 && uint160(observer) > 0x1000);
        require(t1 != t2 && t1 != observer && t2 != observer);
        require(t1.code.length == 0 && t2.code.length == 0);
        assembly {
            let ok1 := call(gas(), t2, 1, 0, 0, 0, 0)
            if iszero(ok1) { revert(0, 0) }
            let ok2 := staticcall(gas(), observer, 0, 0, 0, 0x20)
            if or(iszero(ok2), lt(returndatasize(), 0x20)) { revert(0, 0) }
            out := mload(0)
            let ok3 := call(gas(), t1, 1, 0, 0, 0, 0)
            if iszero(ok3) { revert(0, 0) }
        }
    }

    function deployedByEarlierCall(address target, address factory) external returns (uint256 out) {
        require(uint160(target) > 0x1000 && uint160(factory) > 0x1000 && target != factory);
        require(target.code.length == 0);
        assembly {
            let ok1 := call(gas(), factory, 0, 0, 0, 0, 0)
            if iszero(ok1) { revert(0, 0) }
            let ok2 := staticcall(gas(), target, 0, 0, 0, 0)
            if iszero(ok2) { revert(0, 0) }
            out := 0
        }
    }
}
"#,
    );
    let [before, after] =
        deployed_bytecodes(&mut cmd, ["CodeCheckBeforeCall", "CodeCheckAfterCall"]);

    // Checking `EXTCODESIZE(target) != 0` before the call is equivalent to checking it only when
    // the call returns empty data, because a codeless non-precompile account in the initial world
    // always succeeds with empty return data and no external side effects (in both code-a / code-b
    // orders).
    for (code_a, code_b) in [(&before, &after), (&after, &before)] {
        assert_equivalent(
            &mut cmd,
            code_a,
            code_b,
            &["--sig", "voidStaticCall(address)", "--value", "0", "--empty-storage"],
        );
        assert_equivalent(
            &mut cmd,
            code_a,
            code_b,
            &[
                "--sig",
                "voidCall(address)",
                "--promise-no-reent",
                "--value",
                "0",
                "--empty-storage",
            ],
        );
        assert_equivalent(
            &mut cmd,
            code_a,
            code_b,
            &[
                "--sig",
                "voidCall(address)",
                "--promise-no-reent",
                "--value",
                "1",
                "--empty-storage",
            ],
        );
    }

    // A zero-value call to a codeless non-precompile target leaves `unknown_world` and balances
    // unchanged, so a subsequent unknown `STATICCALL` observes the same world whether or not the
    // call happened.
    assert_equivalent(
        &mut cmd,
        &before,
        &after,
        &[
            "--sig",
            "codelessZeroValueNoOp(address,address)",
            "--promise-no-reent",
            "--value",
            "0",
            "--empty-storage",
        ],
    );

    // Negative control: omitting the post-call `EXTCODESIZE` check diverges on codeless targets.
    not_equivalent(
        &mut cmd,
        &before,
        &after,
        &["--sig", "missingCodeCheck(address)", "--value", "0", "--empty-storage"],
    );

    // Negative control: when a symbolic target can name SHA-256 (`0x02`), excluding active
    // precompiles from the codeless-call axiom forces the counterexample onto `0x02` (which has
    // zero `EXTCODESIZE` yet returns 32 bytes) and replays as `Not equivalent`.
    let precompile_diff = not_equivalent(
        &mut cmd,
        &before,
        &after,
        &["--sig", "voidStaticCallPrecompile(address)", "--value", "0", "--empty-storage"],
    );
    assert!(
        precompile_diff.contains("0000000000000000000000000000000000000002"),
        "{precompile_diff}"
    );

    // Negative control: sending nonzero value to codeless targets in different orders around an
    // observer leaves caller and final balances identical, so only the `value == 0` gate keeps the
    // observer from sharing `unknown_world_0` and falsely proving equivalence.
    equivalence(
        &mut cmd,
        &before,
        &after,
        &[
            "--sig",
            "codelessValueChangesWorld(address,address,address)",
            "--promise-no-reent",
            "--value",
            "2",
            "--empty-storage",
        ],
    )
    .assert_failure()
    .stderr_eq(str![[r#"
Error: equivalence check incomplete (Error): the solver's counterexample 0x[..] did not replay concretely; it answers [..] calls into unknown code[..]

"#]]);

    // Negative control: an earlier state-changing unknown call (`factory`) may deploy code at
    // `target`, so `target` may no longer be codeless when it is called.
    equivalence(
        &mut cmd,
        &before,
        &after,
        &[
            "--sig",
            "deployedByEarlierCall(address,address)",
            "--promise-no-reent",
            "--value",
            "0",
            "--empty-storage",
        ],
    )
    .assert_failure()
    .stderr_eq(str![[r#"
Error: equivalence check incomplete (Error): the solver's counterexample 0x[..] did not replay concretely; it answers [..] calls into unknown code[..]

"#]]);
}

#[forgetest]
fn equivalence_excludes_chain_precompiles_from_codeless_calls(prj: _, cmd: _) {
    prj.add_source(
        "ChainPrecompiles.sol",
        r#"
contract CallsPrecompile {
    function callsSender() external returns (uint256 out) {
        require(msg.sender.code.length == 0);
        assembly { out := call(gas(), caller(), 0, 0, 0, 0, 0) }
    }

    function celoTransfer() external returns (uint256 out) {
        assembly {
            if iszero(extcodesize(0xfd)) { out := call(gas(), 0xfd, 0, 0, 0, 0, 0) }
        }
    }

    function celoCodeSize() external view returns (uint256 out) {
        assembly { out := extcodesize(0xfd) }
    }

    function tempoFactory() external view returns (uint256 out) {
        address factory = 0x20Fc000000000000000000000000000000000000;
        assembly {
            if iszero(extcodesize(factory)) { out := staticcall(gas(), factory, 0, 0, 0, 0) }
        }
    }

    function bscP256Verify() external view returns (uint256 out) {
        require(block.chainid == 56 && block.timestamp == 1720000000);
        return p256Verify();
    }

    function p256Verify() public view returns (uint256 out) {
        bytes memory signature =
            hex"4cee90eb86eaa050036147a12d49004b6b9c72bd725d39d4785011fe190f0b4d"
            hex"a73bd4903f0ce3b639bbbf6e8e80d16931ff4bcf5993d58468e8fb19086e8cac"
            hex"36dbcd03009df8c59286b162af3bd7fcc0450c9aa81be5d10d312af6c66b1d60"
            hex"4aebd3099c618202fcfe16ae7770b0c49ab5eadf74b754204a3bb6060e44eff3"
            hex"7618b065f9832de4ca6ca971a7a1adc826d0f7c00181a5fb2ddf79ae00b4e10e";
        assembly {
            if iszero(extcodesize(0x100)) {
                pop(staticcall(gas(), 0x100, add(signature, 0x20), 160, 0, 0))
                out := returndatasize()
            }
        }
    }
}

contract AssumesEmptyAccount {
    function callsSender() external view returns (uint256) {
        require(msg.sender.code.length == 0);
        return 1;
    }

    function celoTransfer() external returns (uint256 out) {
        assembly {
            if iszero(extcodesize(0xfd)) { out := 1 }
        }
    }

    function celoCodeSize() external pure returns (uint256) {
        return 0;
    }

    function tempoFactory() external view returns (uint256 out) {
        assembly {
            if iszero(extcodesize(0x20Fc000000000000000000000000000000000000)) { out := 1 }
        }
    }

    function bscP256Verify() external view returns (uint256) {
        require(block.chainid == 56 && block.timestamp == 1720000000);
        return 0;
    }

    function p256Verify() external pure returns (uint256) {
        return 32;
    }
}
"#,
    );
    prj.update_config(|config| config.evm_version = EvmVersion::Prague);
    let [calls, assumes] = deployed_bytecodes(&mut cmd, ["CallsPrecompile", "AssumesEmptyAccount"]);
    let celo_args = ["--sig", "celoTransfer()", "--promise-no-reent", "--value", "0"];

    // The sender is never a precompile, so calling it back needs no exclusion.
    assert_equivalent(
        &mut cmd,
        &calls,
        &assumes,
        &["--sig", "callsSender()", "--promise-no-reent", "--value", "0"],
    );

    // Without Celo's transfer precompile, `0xfd` is an ordinary codeless account.
    assert_equivalent(&mut cmd, &calls, &assumes, &celo_args);

    // The chain ID is symbolic, so `0x100` may be BSC's `P256VERIFY` before Osaka.
    let out =
        not_equivalent(&mut cmd, &calls, &assumes, &["--sig", "bscP256Verify()", "--value", "0"]);
    assert!(
        out.contains("0000000000000000000000000000000000000000000000000000000000000020"),
        "{out}"
    );

    // A configured chain ID does not make it that precompile on every chain.
    let check = equivalence(&mut cmd, &calls, &assumes, &["--sig", "p256Verify()", "--value", "0"]);
    check.envs([("FOUNDRY_CHAIN_ID", "56"), ("FOUNDRY_BLOCK_TIMESTAMP", "1720000000")]);
    check.assert_failure().stdout_eq(str![[r#"
Not equivalent: the contracts differ on calldata 0x[..]
...
"#]]);

    // Celo's transfer precompile has no code either, but rejects empty input.
    prj.update_config(|config| config.networks = NetworkConfigs::with_celo());
    assert_equivalent(&mut cmd, &calls, &assumes, &["--sig", "celoCodeSize()", "--value", "0"]);
    not_equivalent(&mut cmd, &calls, &assumes, &celo_args);

    // Neither has Tempo's token factory, but the check does not run it.
    let args = ["--sig", "tempoFactory()", "--value", "0"];
    assert_equivalent(&mut cmd, &calls, &assumes, &args);
    prj.update_config(|config| config.networks = NetworkConfigs::with_tempo());
    equivalence(&mut cmd, &calls, &assumes, &args).assert_failure().stderr_eq(str![[r#"
Error: equivalence check incomplete (Error): the solver's counterexample 0x[..] did not replay concretely; it answers 1 calls into unknown code[..]

"#]]);
}

#[forgetest]
fn equivalence_forks_bounded_symbolic_jump_tables(prj: _, cmd: _) {
    // Arm outcome: return a 32-byte word containing `v`, revert with empty data, or halt via
    // INVALID.
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Arm {
        Return(u8),
        Revert,
        Invalid,
    }

    fn emit_arm(code: &mut Vec<u8>, arm: Arm) -> usize {
        let pc = code.len();
        code.push(0x5b); // JUMPDEST
        match arm {
            Arm::Return(v) => {
                // PUSH1 v; PUSH0; MSTORE; PUSH1 32; PUSH0; RETURN
                code.extend_from_slice(&[0x60, v, 0x5f, 0x52, 0x60, 0x20, 0x5f, 0xf3]);
            }
            Arm::Revert => {
                // PUSH0; PUSH0; REVERT
                code.extend_from_slice(&[0x5f, 0x5f, 0xfd]);
            }
            Arm::Invalid => {
                code.push(0xfe); // INVALID
            }
        }
        pc
    }

    fn emit_index(code: &mut Vec<u8>, use_mod: bool) {
        if use_mod {
            // PUSH1 4; PUSH0; CALLDATALOAD; MOD  => calldataload(0) % 4
            code.extend_from_slice(&[0x60, 0x04, 0x5f, 0x35, 0x06]);
        } else {
            // PUSH1 3; PUSH0; CALLDATALOAD; AND  => calldataload(0) & 3
            code.extend_from_slice(&[0x60, 0x03, 0x5f, 0x35, 0x16]);
        }
    }

    fn branch_dispatch(arms: [Arm; 4], use_mod: bool) -> String {
        let mut code = Vec::new();
        emit_index(&mut code, use_mod);
        let mut patches = [0usize; 3];
        for (i, patch) in patches.iter_mut().enumerate() {
            // DUP1; PUSH1 i; EQ; PUSH2 <arm_i>; JUMPI
            code.extend_from_slice(&[0x80, 0x60, i as u8, 0x14, 0x61]);
            *patch = code.len();
            code.extend_from_slice(&[0x00, 0x00, 0x57]);
        }
        // POP; fall through to arm 3
        code.push(0x50);
        let _ = emit_arm(&mut code, arms[3]);
        for (arm, patch) in arms.into_iter().zip(patches) {
            let target = emit_arm(&mut code, arm);
            code[patch..patch + 2].copy_from_slice(&(target as u16).to_be_bytes());
        }
        format!("0x{}", alloy_primitives::hex::encode(code))
    }

    fn jump_table_dispatch(
        arms: [Arm; 4],
        use_mod: bool,
        invalid_trampoline_for_invalid: bool,
    ) -> String {
        let mut code = Vec::new();
        emit_index(&mut code, use_mod);
        // PUSH1 5; MUL; PUSH2 <base>; ADD; JUMP
        code.extend_from_slice(&[0x60, 0x05, 0x02, 0x61]);
        let base_patch = code.len();
        code.extend_from_slice(&[0x00, 0x00, 0x01, 0x56]);

        let base = code.len();
        code[base_patch..base_patch + 2].copy_from_slice(&(base as u16).to_be_bytes());

        // Reserve 4 five-byte trampoline slots (`JUMPDEST; PUSH2 target; JUMP`, or `INVALID`
        // bytes).
        let mut slot_patches = [None; 4];
        for (arm, slot_patch) in arms.into_iter().zip(&mut slot_patches) {
            if invalid_trampoline_for_invalid && arm == Arm::Invalid {
                code.extend_from_slice(&[0xfe; 5]);
            } else {
                code.push(0x5b); // JUMPDEST
                code.push(0x61); // PUSH2
                *slot_patch = Some(code.len());
                code.extend_from_slice(&[0x00, 0x00, 0x56]); // target, JUMP
            }
        }

        // Deduplicate arm bodies so multiple trampoline entries share one target PC.
        let mut emitted: Vec<(Arm, usize)> = Vec::new();
        for (arm, slot_patch) in arms.into_iter().zip(slot_patches) {
            let Some(patch) = slot_patch else { continue };
            let target = if let Some(&(_, pc)) = emitted.iter().find(|(a, _)| *a == arm) {
                pc
            } else {
                let pc = emit_arm(&mut code, arm);
                emitted.push((arm, pc));
                pc
            };
            code[patch..patch + 2].copy_from_slice(&(target as u16).to_be_bytes());
        }
        format!("0x{}", alloy_primitives::hex::encode(code))
    }

    let args = ["--value", "0"];

    // 1. `% 4` trampoline jump table (with shared revert target for entries 2 and 3) matches the
    //    equivalent branch-chain dispatcher.
    let mod_arms = [Arm::Return(11), Arm::Return(22), Arm::Revert, Arm::Revert];
    let mod_branch = branch_dispatch(mod_arms, true);
    let mod_table = jump_table_dispatch(mod_arms, true, false);
    assert_equivalent(&mut cmd, &mod_branch, &mod_table, &args);

    // 2. Negative control: `& 3` trampoline jump table diverging on one arm reports a
    //    replay-confirmed counterexample.
    let mask_branch =
        branch_dispatch([Arm::Return(11), Arm::Return(22), Arm::Return(33), Arm::Revert], false);
    let mask_table_diff = jump_table_dispatch(
        [Arm::Return(11), Arm::Return(22), Arm::Return(34), Arm::Revert],
        false,
        false,
    );
    let mask = equivalence(&mut cmd, &mask_branch, &mask_table_diff, &args).assert_failure();
    mask.stdout_eq(str![[r#"
Not equivalent: the contracts differ on calldata [..]
  sender [..], value 0, block [..], timestamp [..]
  code-a: returned 0x0000000000000000000000000000000000000000000000000000000000000021
  code-b: returned 0x0000000000000000000000000000000000000000000000000000000000000022
Explored [..]

"#]]);

    // 3. Mixed valid and invalid jump-table targets: slots 2 and 3 land on non-JUMPDEST bytes
    //    (exceptional halt), matching a branch-chain dispatcher that executes `INVALID`.
    let mixed_arms = [Arm::Return(1), Arm::Return(2), Arm::Invalid, Arm::Invalid];
    let mixed_branch = branch_dispatch(mixed_arms, false);
    let mixed_table = jump_table_dispatch(mixed_arms, false, true);
    assert_equivalent(&mut cmd, &mixed_branch, &mixed_table, &args);

    // 4. An unconstrained symbolic `JUMP` still reports incomplete.
    // PUSH0; CALLDATALOAD; JUMP
    equivalence(&mut cmd, "0x5f3556", "0x00", &args).assert_failure().stderr_eq(str![[r#"
Error: equivalence check incomplete (Stuck): unsupported symbolic execution feature: symbolic JUMP destination

"#]]);

    // 5. A `JUMPDEST; PUSH0; JUMP` trampoline slot collapses on Shanghai+ (returning 1 for all
    //    inputs) but must not skip `PUSH0` below Shanghai, where odd calldata halts `code-a`.
    let push0_trampoline = "0x5b6000516023576001600052600160003516600502601901565b602356005b5f5600005b600160005260206000f3";
    let return_one = "0x600160005260206000f3";
    prj.update_config(|config| config.evm_version = EvmVersion::Shanghai);
    assert_equivalent(&mut cmd, push0_trampoline, return_one, &args);
    prj.update_config(|config| config.evm_version = EvmVersion::Paris);
    let paris = equivalence(&mut cmd, push0_trampoline, return_one, &args).assert_failure();
    paris.stdout_eq(str![[r#"
Not equivalent: the contracts differ on calldata [..]
  sender [..], value 0, block [..], timestamp [..]
  code-a: reverted with no data
  code-b: returned 0x0000000000000000000000000000000000000000000000000000000000000001
Explored [..]

"#]]);
}

#[forgetest]
fn equivalence_simplifies_bounded_call_output_mload(prj: _, cmd: _) {
    prj.add_source(
        "BoundedCallOutputMload.sol",
        r#"
contract ChainedCallScratchZero {
    uint256 constant REGISTRY = 0x1111;

    function query(uint256 id) external view returns (uint256 out) {
        assembly {
            mstore(0x00, 0)
            mstore(0x80, 0x1111111100000000000000000000000000000000000000000000000000000000)
            mstore(0x84, id)
            let ok1 := staticcall(gas(), REGISTRY, 0x80, 0x24, 0x00, 0x20)
            if or(iszero(ok1), lt(returndatasize(), 0x20)) { revert(0, 0) }
            let target := and(mload(0x00), 0xffffffffffffffffffffffffffffffffffffffff)

            mstore(0x00, 0)
            mstore(0x80, 0x2222222200000000000000000000000000000000000000000000000000000000)
            let ok2 := staticcall(gas(), target, 0x80, 0x04, 0x00, 0x20)
            if or(iszero(ok2), lt(returndatasize(), 0x20)) { revert(0, 0) }
            let key := mload(0x00)

            mstore(0x00, 0)
            mstore(0x80, 0x3333333300000000000000000000000000000000000000000000000000000000)
            mstore(0x84, key)
            let ok3 := staticcall(gas(), target, 0x80, 0x24, 0x00, 0x20)
            if or(iszero(ok3), lt(returndatasize(), 0x20)) { revert(0, 0) }
            out := mload(0x00)
        }
    }

    function shortReturnLeak() external view returns (uint256 out) {
        assembly {
            mstore(0x00, 0)
            let ok := staticcall(gas(), REGISTRY, 0x80, 0x04, 0x00, 0x20)
            if or(iszero(ok), lt(returndatasize(), 0x1f)) { revert(0, 0) }
            out := mload(0x00)
        }
    }
}

contract ChainedCallScratchDirty {
    uint256 constant REGISTRY = 0x1111;

    function query(uint256 id) external view returns (uint256 out) {
        assembly {
            mstore(0x00, 0xdeadbeefdeadbeefdeadbeefdeadbeefdeadbeefdeadbeefdeadbeefdeadbeef)
            mstore(0x80, 0x1111111100000000000000000000000000000000000000000000000000000000)
            mstore(0x84, id)
            let ok1 := staticcall(gas(), REGISTRY, 0x80, 0x24, 0x00, 0x20)
            if or(iszero(ok1), lt(returndatasize(), 0x20)) { revert(0, 0) }
            let target := and(mload(0x00), 0xffffffffffffffffffffffffffffffffffffffff)

            mstore(0x00, 0xcafebabecafebabecafebabecafebabecafebabecafebabecafebabecafebabe)
            mstore(0x80, 0x2222222200000000000000000000000000000000000000000000000000000000)
            let ok2 := staticcall(gas(), target, 0x80, 0x04, 0x00, 0x20)
            if or(iszero(ok2), lt(returndatasize(), 0x20)) { revert(0, 0) }
            let key := mload(0x00)

            mstore(0x00, 0x1234567812345678123456781234567812345678123456781234567812345678)
            mstore(0x80, 0x3333333300000000000000000000000000000000000000000000000000000000)
            mstore(0x84, key)
            let ok3 := staticcall(gas(), target, 0x80, 0x24, 0x00, 0x20)
            if or(iszero(ok3), lt(returndatasize(), 0x20)) { revert(0, 0) }
            out := mload(0x00)
        }
    }

    function shortReturnLeak() external view returns (uint256 out) {
        assembly {
            mstore(0x00, 0xdeadbeefdeadbeefdeadbeefdeadbeefdeadbeefdeadbeefdeadbeefdeadbeef)
            let ok := staticcall(gas(), REGISTRY, 0x80, 0x04, 0x00, 0x20)
            if or(iszero(ok), lt(returndatasize(), 0x1f)) { revert(0, 0) }
            out := mload(0x00)
        }
    }
}
"#,
    );
    prj.add_test(
        "BoundedCallOutputMload.t.sol",
        r#"
contract ShortReturnCallee {
    fallback() external {
        assembly {
            let n := and(calldataload(0), 63)
            return(0, n)
        }
    }
}

contract ShortReturnSoundnessTest {
    ShortReturnCallee immutable callee = new ShortReturnCallee();

    function callOverDirtyScratch(uint256 n) internal view {
        address target = address(callee);
        assembly {
            mstore(0x00, 0xdeadbeefdeadbeefdeadbeefdeadbeefdeadbeefdeadbeefdeadbeefdeadbeef)
            mstore(0x80, n)
            pop(staticcall(gas(), target, 0x80, 0x20, 0x00, 0x20))
        }
    }

    function checkExact32OverwritesDirtyScratch(uint256 n, uint256 flag) external view {
        callOverDirtyScratch(n);
        uint256 out;
        assembly {
            if or(flag, lt(returndatasize(), 0x20)) { return(0, 0) }
            out := mload(0x00)
        }
        assert(out == 0);
    }

    function check31LeavesDirtyTrailingByte(uint256 n, uint256 flag) external view {
        callOverDirtyScratch(n);
        uint256 out;
        assembly {
            if or(flag, lt(returndatasize(), 0x1f)) { return(0, 0) }
            out := mload(0x00)
        }
        assert(out == 0);
    }

    function checkNegatedLimbExact32(uint256 n, uint256 flag) external view {
        callOverDirtyScratch(n);
        uint256 out;
        assembly {
            if or(flag, iszero(gt(returndatasize(), 0x1f))) { return(0, 0) }
            out := mload(0x00)
        }
        assert(out == 0);
    }

    function checkNegatedLimb31LeavesDirtyTrailingByte(uint256 n, uint256 flag) external view {
        callOverDirtyScratch(n);
        uint256 out;
        assembly {
            if or(flag, iszero(gt(returndatasize(), 0x1e))) { return(0, 0) }
            out := mload(0x00)
        }
        assert(out == 0);
    }

    function checkOneGuardKeepsDirtyScratch(uint256 n, uint256 flag) external view {
        callOverDirtyScratch(n);
        uint256 out;
        assembly {
            if iszero(eq(or(flag, lt(returndatasize(), 0x20)), 1)) { return(0, 0) }
            out := mload(0x00)
        }
        assert(out == 0);
    }

    function checkRejectedSideKeepsDirtyScratch(uint256 n, uint256 flag) external view {
        callOverDirtyScratch(n);
        uint256 out;
        assembly {
            if iszero(or(flag, lt(returndatasize(), 0x20))) { return(0, 0) }
            out := mload(0x00)
        }
        assert(out == 0);
    }
}
"#,
    );
    let [clean, dirty] =
        deployed_bytecodes(&mut cmd, ["ChainedCallScratchZero", "ChainedCallScratchDirty"]);

    // After `returndatasize() >= 32`, `mload(0x00)` collapses every in-bounds return byte to the
    // return word, discarding the differing pre-call scratch bytes so side B reuses all three
    // unknown calls directly without path explosion or SMT queries.
    let res = equivalence(
        &mut cmd,
        &clean,
        &dirty,
        &["--sig", "query(uint256)", "--value", "0", "--empty-storage", "--json"],
    )
    .assert_success()
    .get_output()
    .stdout_lossy();
    let res: serde_json::Value = serde_json::from_str(res.trim()).unwrap();
    assert_eq!(res["status"], "equivalent", "{res}");
    assert_eq!(res["stats"]["paths"], 12, "{res}");
    assert_eq!(res["stats"]["smt_queries"], 0, "{res}");

    // Negative control: checking only `returndatasize() >= 31` leaves byte 31 of `mload(0x00)`
    // holding pre-call scratch memory when the callee returns 31 bytes, so an off-by-one bound
    // check (`<=` instead of `<`) would falsely report equivalence.
    equivalence(
        &mut cmd,
        &clean,
        &dirty,
        &["--sig", "shortReturnLeak()", "--value", "0", "--empty-storage"],
    )
    .assert_failure()
    .stderr_eq(str![[r#"
Error: equivalence check incomplete (Error): the solver's counterexample 0x[..] did not replay concretely; it answers 2 calls into unknown code[..]

"#]]);

    // Replayable soundness control against a concrete callee that returns `n & 63` zero bytes over
    // dirty scratch memory, where the symbolic `flag` keeps each guard an unresolved bit-OR:
    // `returndatasize() >= 32` proves `out == 0` in either spelling of the guard, while
    // `returndatasize() >= 31`, the side the guard rejects, and a guard equal to one, which only
    // says that some limb is set, must be refuted.
    cmd.forge_fuse()
        .args(["test", "--symbolic", "--match-contract", "ShortReturnSoundnessTest"])
        .assert_failure()
        .stdout_eq(str![[r#"
[COMPILING_FILES] with [SOLC_VERSION]
[SOLC_VERSION] [ELAPSED]
Compiler run successful!

Ran 6 tests for test/BoundedCallOutputMload.t.sol:ShortReturnSoundnessTest
[FAIL: panic: assertion failed (0x01); counterexample: [..] args=[31, 0]] check31LeavesDirtyTrailingByte(uint256,uint256) ([..])
[PASS] checkExact32OverwritesDirtyScratch(uint256,uint256) ([..] smt: 0, [..])
[FAIL: panic: assertion failed (0x01); counterexample: [..] args=[31, 0]] checkNegatedLimb31LeavesDirtyTrailingByte(uint256,uint256) ([..])
[PASS] checkNegatedLimbExact32(uint256,uint256) ([..] smt: 0, [..])
[FAIL: panic: assertion failed (0x01); counterexample: [..] args=[..]] checkOneGuardKeepsDirtyScratch(uint256,uint256) ([..])
[FAIL: panic: assertion failed (0x01); counterexample: [..] args=[..]] checkRejectedSideKeepsDirtyScratch(uint256,uint256) ([..])
Suite result: FAILED. 2 passed; 4 failed; 0 skipped; [ELAPSED]

Ran 1 test suite [ELAPSED]: 2 tests passed, 4 failed, 0 skipped (6 total tests)

Failing tests:
Encountered 4 failing tests in test/BoundedCallOutputMload.t.sol:ShortReturnSoundnessTest
[FAIL: panic: assertion failed (0x01); counterexample: [..] args=[31, 0]] check31LeavesDirtyTrailingByte(uint256,uint256) ([..])
[FAIL: panic: assertion failed (0x01); counterexample: [..] args=[31, 0]] checkNegatedLimb31LeavesDirtyTrailingByte(uint256,uint256) ([..])
[FAIL: panic: assertion failed (0x01); counterexample: [..] args=[..]] checkOneGuardKeepsDirtyScratch(uint256,uint256) ([..])
[FAIL: panic: assertion failed (0x01); counterexample: [..] args=[..]] checkRejectedSideKeepsDirtyScratch(uint256,uint256) ([..])

Encountered a total of 4 failing tests, 2 tests succeeded

Tip: Run `forge test --symbolic --rerun` to retry only the 4 failed tests

"#]]);
}

#[forgetest]
fn equivalence_canonicalizes_packed_bitfield_extractions(prj: _, cmd: _) {
    prj.add_source(
        "BitfieldExtract.sol",
        r#"
contract ShiftPairExtract {
    uint256 slot;

    function packedFields() external view returns (uint256 out) {
        assembly {
            let s := sload(0)
            let low := and(s, 0xffffffffffffffff)
            let mid := shr(224, shl(160, s))
            let high := shr(240, shl(144, s))
            if lt(timestamp(), mid) { revert(0, 0) }
            out := add(low, mul(sub(timestamp(), mid), mul(high, 10000)))
        }
    }

    function leftLargerThanRight() external view returns (uint256 out) {
        assembly {
            let s := sload(0)
            out := shr(64, shl(96, s))
        }
    }

    function bitSmear() external view returns (uint256 out) {
        assembly {
            let a := sload(0)
            let b := a
            for { let i := 0 } lt(i, 22) { i := add(i, 1) } {
                a := or(a, shr(1, a))
                b := or(b, shl(1, b))
            }
            out := xor(shr(1, a), shr(1, b))
        }
    }
}

contract ShiftMaskExtract {
    uint256 slot;

    function packedFields() external view returns (uint256 out) {
        assembly {
            let s := sload(0)
            let low := and(s, 0xffffffffffffffff)
            let mid := and(shr(64, s), 0xffffffff)
            let high := and(shr(96, s), 0xffff)
            if lt(timestamp(), mid) { revert(0, 0) }
            out := add(low, mul(sub(timestamp(), mid), mul(high, 10000)))
        }
    }

    function leftLargerThanRight() external view returns (uint256 out) {
        assembly {
            let s := sload(0)
            out := and(s, 0xffffffffffffffffffffffffffffffffffffffffffffffff)
        }
    }

    function bitSmear() external view returns (uint256 out) {
        assembly {
            let a := sload(0)
            let b := a
            for { let i := 0 } lt(i, 22) { i := add(i, 1) } {
                a := or(a, shr(1, a))
                b := or(b, shl(1, b))
            }
            out := xor(shr(1, a), shr(1, b))
        }
    }
}

contract ShiftPairOffByOne {
    uint256 slot;

    function packedFields() external view returns (uint256 out) {
        assembly {
            let s := sload(0)
            let low := and(s, 0xffffffffffffffff)
            let mid := shr(225, shl(160, s))
            let high := shr(240, shl(144, s))
            if lt(timestamp(), mid) { revert(0, 0) }
            out := add(low, mul(sub(timestamp(), mid), mul(high, 10000)))
        }
    }
}
"#,
    );
    let [shift_pair, shift_mask, off_by_one] =
        deployed_bytecodes(&mut cmd, ["ShiftPairExtract", "ShiftMaskExtract", "ShiftPairOffByOne"]);

    // `(s << l) >> r` and `(s >> (r - l)) & low_mask(256 - r)` canonicalize to one expression,
    // proving the nonlinear product without SMT queries.
    let packed = equivalence(
        &mut cmd,
        &shift_pair,
        &shift_mask,
        &["--sig", "packedFields()", "--value", "0", "--json"],
    )
    .assert_success()
    .get_output()
    .stdout_lossy();
    let packed: serde_json::Value = serde_json::from_str(packed.trim()).unwrap();
    assert_eq!(packed["status"], "equivalent", "{packed}");
    assert_eq!(packed["stats"]["smt_queries"], 0, "{packed}");

    // Negative controls: off-by-one shift width and `l > r` must still be refuted rather than
    // falsely canonicalized.
    for (sig, lhs) in [("packedFields()", &off_by_one), ("leftLargerThanRight()", &shift_pair)] {
        let diff =
            equivalence(&mut cmd, lhs, &shift_mask, &["--sig", sig, "--value", "0", "--json"])
                .assert_failure()
                .get_output()
                .stdout_lossy();
        let diff: serde_json::Value = serde_json::from_str(diff.trim()).unwrap();
        assert_eq!(diff["status"], "not_equivalent", "{sig}: {diff}");
    }

    // Regression: recursive shift folds must not distribute over OR chains (`x |= x >> 1` /
    // `x |= x << 1`) and cause exponential blowup.
    let smear = equivalence(
        &mut cmd,
        &shift_pair,
        &shift_mask,
        &["--sig", "bitSmear()", "--value", "0", "--json"],
    )
    .assert_success()
    .get_output()
    .stdout_lossy();
    let smear: serde_json::Value = serde_json::from_str(smear.trim()).unwrap();
    assert_eq!(smear["status"], "equivalent", "{smear}");
    assert_eq!(smear["stats"]["smt_queries"], 0, "{smear}");
}

#[forgetest]
fn equivalence_lets_unknown_calls_change_accounts(prj: _, cmd: _) {
    prj.add_source(
        "UnknownCallChangesAccounts.sol",
        r#"
abstract contract Distinct {
    modifier distinct(address target, address factory) {
        require(uint160(target) > 0x1000 && uint160(factory) > 0x1000 && target != factory);
        require(target != address(this) && factory != address(this));
        require(target != msg.sender && factory != msg.sender);
        // Two reads of an account that may be `vm` are not proven equal yet.
        require(target != 0x7109709ECfa91a80626fF3989D68f67F5b1DD12D);
        _;
    }
}

contract Child {
    receive() external payable {}

    function balance() external view returns (uint256) {
        return address(this).balance;
    }

    function pay(address to) external {
        (bool success,) = to.call{value: 1}("");
        require(success);
    }

    function destroy(address payable beneficiary) external {
        selfdestruct(beneficiary);
    }
}

contract ReadsAfterCall is Distinct {
    function size(address target, address factory) external distinct(target, factory) returns (uint256 r) {
        require(target.code.length == 0);
        assembly {
            pop(call(gas(), factory, 0, 0, 0, 0, 0))
            r := extcodesize(target)
        }
    }

    function hash(address target, address factory) external distinct(target, factory) returns (bool r) {
        assembly {
            let before := extcodehash(target)
            pop(call(gas(), factory, 0, 0, 0, 0, 0))
            r := eq(before, extcodehash(target))
        }
    }

    function precompileHash(address factory) external returns (bool r) {
        assembly {
            let before := extcodehash(1)
            pop(call(gas(), factory, 0, 0, 0, 0, 0))
            r := eq(before, extcodehash(1))
        }
    }

    function balance(address target, address factory) external distinct(target, factory) returns (bool r) {
        assembly {
            let before := balance(target)
            pop(call(gas(), factory, 0, 0, 0, 0, 0))
            r := eq(before, balance(target))
        }
    }

    function childBalance(address target, address factory) external distinct(target, factory) returns (uint256) {
        Child child = new Child();
        require(address(child).balance == 0);
        assembly { pop(call(gas(), factory, 0, 0, 0, 0, 0)) }
        return child.balance();
    }

    function childDestroyed(address target, address factory) external distinct(target, factory) {
        Child child = new Child();
        require(address(child).balance == 0);
        assembly { pop(call(gas(), factory, 0, 0, 0, 0, 0)) }
        child.destroy(payable(address(0x2000)));
    }

    function childSpent(address target, address factory) external distinct(target, factory) returns (bool) {
        Child child = new Child();
        require(address(child).balance == 0);
        assembly { pop(call(gas(), factory, 0, 0, 0, 0, 0)) }
        uint256 before = address(child).balance;
        child.destroy(payable(address(0x2000)));
        return before == address(child).balance;
    }

    function childFundedAgain(address target, address factory) external distinct(target, factory) returns (uint256) {
        Child child = new Child();
        assembly { pop(call(gas(), factory, 0, 0, 0, 0, 0)) }
        child.destroy(payable(address(0x2000)));
        assembly { pop(call(gas(), factory, 0, 0, 0, 0, 0)) }
        return address(child).balance;
    }

    function destroyedChildBalance(address target, address factory) external distinct(target, factory) returns (uint256) {
        Child child = new Child();
        assembly { pop(call(gas(), factory, 0, 0, 0, 0, 0)) }
        child.destroy(payable(address(0x2000)));
        return address(child).balance;
    }

    function childRefunded(address target, address factory) external distinct(target, factory) returns (bool) {
        Child child = new Child();
        assembly { pop(call(gas(), factory, 0, 0, 0, 0, 0)) }
        uint256 before = address(child).balance;
        require(before != 0);
        child.pay(factory);
        return before - 1 == address(child).balance;
    }

    function childPaidBack(address target, address factory) external distinct(target, factory) returns (bool) {
        Child child = new Child();
        Child other = new Child();
        assembly { pop(call(gas(), factory, 0, 0, 0, 0, 0)) }
        uint256 before = address(child).balance;
        require(before != 0);
        child.pay(address(other));
        other.pay(address(child));
        return before == address(child).balance;
    }

    function childInherits(address target, address factory) external distinct(target, factory) returns (bool) {
        Child child = new Child();
        Child other = new Child();
        assembly { pop(call(gas(), factory, 0, 0, 0, 0, 0)) }
        uint256 total;
        unchecked { total = address(child).balance + address(other).balance; }
        require(address(child).balance != 0);
        child.pay(address(other));
        other.destroy(payable(address(child)));
        return total == address(child).balance;
    }

    function callerCodeStays(address factory) external returns (uint256 size, bool sameHash) {
        require(msg.sender.code.length == 0);
        assembly {
            let before := extcodehash(caller())
            pop(call(gas(), factory, 0, 0, 0, 0, 0))
            size := extcodesize(caller())
            sameHash := eq(before, extcodehash(caller()))
        }
    }

    function senderCodeStays(address target, address factory) external returns (uint256) {
        require(target == msg.sender || target == tx.origin);
        require(target.code.length == 0);
        assembly { pop(call(gas(), factory, 0, 0, 0, 0, 0)) }
        return target.code.length;
    }

    function paysPrecompile(address target) external payable returns (bool r) {
        uint256 before = address(4).balance;
        require(before < 1e30);
        assembly { r := call(gas(), target, 1, 0, 0, 0, 0) }
        return r && target == address(4) && address(4).balance == before + 1;
    }

    function hoistedCheck(address target, address factory) external distinct(target, factory) {
        assembly {
            if iszero(extcodesize(target)) { revert(0, 0) }
            pop(call(gas(), factory, 0, 0, 0, 0, 0))
        }
    }

    function presentCodeStays(address target, address factory) external distinct(target, factory) returns (bool r) {
        require(target.code.length != 0);
        assembly {
            let sizeBefore := extcodesize(target)
            let hashBefore := extcodehash(target)
            pop(call(gas(), factory, 0, 0, 0, 0, 0))
            r := and(eq(sizeBefore, extcodesize(target)), eq(hashBefore, extcodehash(target)))
        }
    }

    function absentCodeWasAbsent(address target, address factory) external distinct(target, factory) returns (uint256 r) {
        r = target.code.length;
        assembly { pop(call(gas(), factory, 0, 0, 0, 0, 0)) }
        require(target.code.length == 0);
    }

    function codelessCallees(address first, address second) external distinct(first, second) returns (uint256 r) {
        require(first.code.length == 0 && second.code.length == 0);
        assembly {
            pop(call(gas(), first, 0, 0, 0, 0, 0))
            pop(call(gas(), second, 0, 0, 0, 0, 0))
            r := returndatasize()
        }
    }

    function twoCalls(address first, address second) external distinct(first, second) {
        assembly {
            if iszero(extcodesize(first)) { revert(0, 0) }
            if iszero(call(gas(), first, 0, 0, 0, 0, 0)) { revert(0, 0) }
            if iszero(extcodesize(second)) { revert(0, 0) }
            if iszero(call(gas(), second, 0, 0, 0, 0, 0)) { revert(0, 0) }
        }
    }

    function sameCall(address target, address factory, uint256 x, uint256 y)
        external
        distinct(target, factory)
        returns (uint256 size_, bytes32 hash_, uint256 balance_)
    {
        assembly {
            mstore(0, not(and(x, y)))
            pop(call(gas(), factory, 0, 0, 0x20, 0, 0))
            size_ := extcodesize(target)
            hash_ := extcodehash(target)
            balance_ := balance(target)
        }
    }

    function undoneDeploy(address target, address factory) external distinct(target, factory) returns (bool r) {
        require(target.code.length == 0);
        try this.callAndRevert(factory) {} catch {}
        assembly { r := call(gas(), target, 0, 0, 0, 0, 0) }
    }

    function callAfterUndone(address target, address factory) external distinct(target, factory) returns (bool r) {
        try this.callAndRevert(factory) {} catch {}
        assembly { r := call(gas(), target, 0, 0, 0, 0, 0) }
    }

    function revertedCall(address target, address factory) external distinct(target, factory) returns (bool r) {
        uint256 sizeBefore = target.code.length;
        uint256 balanceBefore = target.balance;
        try this.callAndRevert(factory) {} catch {}
        return sizeBefore == target.code.length && balanceBefore == target.balance;
    }

    function callAndRevert(address factory) external {
        assembly {
            pop(call(gas(), factory, 0, 0, 0, 0, 0))
            revert(0, 0)
        }
    }
}

contract AssumesUnchanged is Distinct {
    function size(address target, address factory) external distinct(target, factory) returns (uint256) {
        require(target.code.length == 0);
        assembly { pop(call(gas(), factory, 0, 0, 0, 0, 0)) }
        return 0;
    }

    function hash(address target, address factory) external distinct(target, factory) returns (bool) {
        assembly { pop(call(gas(), factory, 0, 0, 0, 0, 0)) }
        return true;
    }

    function precompileHash(address factory) external returns (bool) {
        assembly { pop(call(gas(), factory, 0, 0, 0, 0, 0)) }
        return true;
    }

    function balance(address target, address factory) external distinct(target, factory) returns (bool) {
        assembly { pop(call(gas(), factory, 0, 0, 0, 0, 0)) }
        return true;
    }

    function childBalance(address target, address factory) external distinct(target, factory) returns (uint256) {
        Child child = new Child();
        require(address(child).balance == 0);
        assembly { pop(call(gas(), factory, 0, 0, 0, 0, 0)) }
        return 0;
    }

    function childDestroyed(address target, address factory) external distinct(target, factory) {
        Child child = new Child();
        require(address(child).balance == 0);
        assembly { pop(call(gas(), factory, 0, 0, 0, 0, 0)) }
        child.destroy(payable(address(0x3000)));
    }

    function childSpent(address target, address factory) external distinct(target, factory) returns (bool) {
        Child child = new Child();
        require(address(child).balance == 0);
        assembly { pop(call(gas(), factory, 0, 0, 0, 0, 0)) }
        child.destroy(payable(address(0x2000)));
        return true;
    }

    function childFundedAgain(address target, address factory) external distinct(target, factory) returns (uint256) {
        Child child = new Child();
        assembly { pop(call(gas(), factory, 0, 0, 0, 0, 0)) }
        child.destroy(payable(address(0x2000)));
        assembly { pop(call(gas(), factory, 0, 0, 0, 0, 0)) }
        return 0;
    }

    function destroyedChildBalance(address target, address factory) external distinct(target, factory) returns (uint256) {
        Child child = new Child();
        assembly { pop(call(gas(), factory, 0, 0, 0, 0, 0)) }
        child.destroy(payable(address(0x2000)));
        return 0;
    }

    function childRefunded(address target, address factory) external distinct(target, factory) returns (bool) {
        Child child = new Child();
        assembly { pop(call(gas(), factory, 0, 0, 0, 0, 0)) }
        require(address(child).balance != 0);
        child.pay(factory);
        return true;
    }

    function childPaidBack(address target, address factory) external distinct(target, factory) returns (bool) {
        Child child = new Child();
        Child other = new Child();
        assembly { pop(call(gas(), factory, 0, 0, 0, 0, 0)) }
        require(address(child).balance != 0);
        child.pay(address(other));
        other.pay(address(child));
        return true;
    }

    function childInherits(address target, address factory) external distinct(target, factory) returns (bool) {
        Child child = new Child();
        Child other = new Child();
        assembly { pop(call(gas(), factory, 0, 0, 0, 0, 0)) }
        require(address(child).balance != 0);
        child.pay(address(other));
        other.destroy(payable(address(child)));
        return true;
    }

    function callerCodeStays(address factory) external returns (uint256, bool) {
        require(msg.sender.code.length == 0);
        assembly { pop(call(gas(), factory, 0, 0, 0, 0, 0)) }
        return (0, true);
    }

    function senderCodeStays(address target, address factory) external returns (uint256) {
        require(target == msg.sender || target == tx.origin);
        require(target.code.length == 0);
        assembly { pop(call(gas(), factory, 0, 0, 0, 0, 0)) }
        return 0;
    }

    function paysPrecompile(address target) external payable returns (bool) {
        require(address(4).balance < 1e30);
        assembly { pop(call(gas(), target, 1, 0, 0, 0, 0)) }
        return false;
    }

    function hoistedCheck(address target, address factory) external distinct(target, factory) {
        assembly {
            pop(call(gas(), factory, 0, 0, 0, 0, 0))
            if iszero(extcodesize(target)) { revert(0, 0) }
        }
    }

    function presentCodeStays(address target, address factory) external distinct(target, factory) returns (bool) {
        require(target.code.length != 0);
        assembly { pop(call(gas(), factory, 0, 0, 0, 0, 0)) }
        return true;
    }

    function absentCodeWasAbsent(address target, address factory) external distinct(target, factory) returns (uint256) {
        assembly { pop(call(gas(), factory, 0, 0, 0, 0, 0)) }
        require(target.code.length == 0);
        return 0;
    }

    function codelessCallees(address first, address second) external view distinct(first, second) returns (uint256) {
        require(first.code.length == 0 && second.code.length == 0);
        return 0;
    }

    function twoCalls(address first, address second) external distinct(first, second) {
        assembly {
            if iszero(call(gas(), first, 0, 0, 0, 0, 0)) { revert(0, 0) }
            if iszero(returndatasize()) { if iszero(extcodesize(first)) { revert(0, 0) } }
            if iszero(call(gas(), second, 0, 0, 0, 0, 0)) { revert(0, 0) }
            if iszero(returndatasize()) { if iszero(extcodesize(second)) { revert(0, 0) } }
        }
    }

    function sameCall(address target, address factory, uint256 x, uint256 y)
        external
        distinct(target, factory)
        returns (uint256 size_, bytes32 hash_, uint256 balance_)
    {
        assembly {
            mstore(0, or(not(x), not(y)))
            pop(call(gas(), factory, 0, 0, 0x20, 0, 0))
            size_ := extcodesize(target)
            hash_ := extcodehash(target)
            balance_ := balance(target)
        }
    }

    function undoneDeploy(address target, address factory) external distinct(target, factory) returns (bool r) {
        require(target.code.length == 0);
        try this.callAndKeep(factory) {} catch {}
        assembly { r := call(gas(), target, 0, 0, 0, 0, 0) }
    }

    function callAndKeep(address factory) external {
        uint256 before = address(this).balance;
        assembly { pop(call(gas(), factory, 0, 0, 0, 0, 0)) }
        require(address(this).balance == before);
    }

    function callAfterUndone(address target, address factory) external distinct(target, factory) returns (bool r) {
        assembly { r := call(gas(), target, 0, 0, 0, 0, 0) }
    }

    function revertedCall(address target, address factory) external distinct(target, factory) returns (bool) {
        try this.callAndRevert(factory) {} catch {}
        return true;
    }

    function callAndRevert(address factory) external {
        assembly {
            pop(call(gas(), factory, 0, 0, 0, 0, 0))
            revert(0, 0)
        }
    }
}
"#,
    );
    let [reads, assumes] = deployed_bytecodes(&mut cmd, ["ReadsAfterCall", "AssumesUnchanged"]);
    let args = |sig| ["--sig", sig, "--promise-no-reent", "--value", "0", "--empty-storage"];

    // `factory` may deploy code at `target`, and send ether to it or to a contract created here.
    for sig in [
        "size(address,address)",
        "hash(address,address)",
        "precompileHash(address)",
        "balance(address,address)",
        "childBalance(address,address)",
        "childDestroyed(address,address)",
        "childSpent(address,address)",
        "childFundedAgain(address,address)",
        "childRefunded(address,address)",
        "hoistedCheck(address,address)",
        "undoneDeploy(address,address)",
    ] {
        equivalence(&mut cmd, &reads, &assumes, &args(sig)).assert_failure().stderr_eq(str![[r#"
Error: equivalence check incomplete (Error): the solver's counterexample 0x[..] did not replay concretely; it answers [..] calls into unknown code[..]

"#]]);
    }

    // A symbolic target may be a known account, whose balance the call then changes.
    equivalence(&mut cmd, &reads, &assumes, &args("paysPrecompile(address)"))
        .assert_failure()
        .stdout_eq(str![[r#"
Not equivalent: the contracts differ on calldata 0x[..]
  args:   (0x0000000000000000000000000000000000000004)
  sender [..], value 0, block [..], timestamp [..]
  code-a: returned 0x0000000000000000000000000000000000000000000000000000000000000001
  code-b: returned 0x0000000000000000000000000000000000000000000000000000000000000000
Explored [..]

"#]]);

    // Deployed code neither changes nor goes away within a transaction, and none appears at an
    // account with a nonce, such as the sender. Self-destructing sends away the whole balance, a
    // codeless callee deploys nothing, equal calls have equal effects, and a revert undoes them.
    for sig in [
        "presentCodeStays(address,address)",
        "absentCodeWasAbsent(address,address)",
        "callerCodeStays(address)",
        "senderCodeStays(address,address)",
        "destroyedChildBalance(address,address)",
        "childPaidBack(address,address)",
        "childInherits(address,address)",
        "codelessCallees(address,address)",
        "twoCalls(address,address)",
        "sameCall(address,address,uint256,uint256)",
        "revertedCall(address,address)",
        "callAfterUndone(address,address)",
    ] {
        assert_equivalent(&mut cmd, &reads, &assumes, &args(sig));
    }
}

#[forgetest]
fn equivalence_merges_pure_loop_exits(prj: _, cmd: _) {
    prj.update_config(|config| config.evm_version = EvmVersion::Cancun);
    prj.add_source(
        "EquivalenceLoopMerge.sol",
        r#"
contract MultiLoopA {
    function _digits(uint32 x) internal pure returns (uint256 n) {
        unchecked {
            n = 1;
            while (x >= 10) {
                x /= 10;
                n += 1;
            }
        }
    }

    function sumDigits(uint32 a, uint32 b, uint32 c) external pure returns (uint256) {
        unchecked {
            return _digits(a) + _digits(b) + _digits(c);
        }
    }

    function originInLoop(uint32 a, uint32 b, uint32 c) external view returns (uint256) {
        require(msg.sender == address(0xB0B));
        unchecked {
            uint256 p = _digits(a);
            uint256 q = _digits(b);
            uint256 x = c;
            uint256 n = 1;
            uint256 tag;
            while (x >= 10) {
                x /= 10;
                n += 1;
                tag |= uint256(uint160(tx.origin));
            }
            return p + q + n + ((p >= 3 && q >= 3 && n >= 3) ? 1 : 0) + (tag == 1 ? 1 : 0);
        }
    }

    function undecidedFallback(uint32 a, uint32 b, uint32 c) external pure returns (uint256) {
        unchecked {
            uint256 p = _digits(a);
            uint256 q = _digits(b);
            uint256 r = _digits(c);
            uint256 x = c;
            if (p >= 6 && q >= 6) {
                while (x == 7) {
                    x = 7;
                }
            }
            return p + q + r;
        }
    }
}

contract MultiLoopB {
    function _digits(uint32 x) internal pure returns (uint256 n) {
        unchecked {
            n = 1;
            while (x > 9) {
                x = x / 10;
                n = n + 1;
            }
        }
    }

    function sumDigits(uint32 a, uint32 b, uint32 c) external pure returns (uint256) {
        unchecked {
            return _digits(c) + _digits(b) + _digits(a);
        }
    }

    function originInLoop(uint32 a, uint32 b, uint32 c) external view returns (uint256) {
        require(msg.sender == address(0xB0B));
        unchecked {
            return _digits(a) + _digits(b) + _digits(c);
        }
    }

    function undecidedFallback(uint32 a, uint32 b, uint32 c) external pure returns (uint256) {
        unchecked {
            uint256 p = _digits(a);
            uint256 q = _digits(b);
            uint256 r = _digits(c);
            uint256 x = c;
            if (p >= 6 && q >= 6) {
                while (x == 7) {
                    x = 7;
                }
            }
            return r + q + p;
        }
    }
}

contract MultiLoopDivergent {
    function _digits(uint32 x) internal pure returns (uint256 n) {
        unchecked {
            n = 1;
            while (x >= 10) {
                x /= 10;
                n += 1;
            }
        }
    }

    function sumDigits(uint32 a, uint32 b, uint32 c) external pure returns (uint256) {
        unchecked {
            uint256 da = _digits(a);
            uint256 db = _digits(b);
            uint256 dc = _digits(c);
            uint256 bonus = (da >= 3 && db >= 3 && dc >= 3) ? 1 : 0;
            return da + db + dc + bonus;
        }
    }
}
"#,
    );

    let [loop_a, loop_b, loop_div] =
        deployed_bytecodes(&mut cmd, ["MultiLoopA", "MultiLoopB", "MultiLoopDivergent"]);

    // Three sequential base-10 digit loops fork into 10^3 = 1,000 unmerged paths, exceeding
    // `max_paths = 128`. Retrying with pure loop-exit merging collapses each loop and proves
    // equivalence cleanly.
    prj.update_config(|config| config.symbolic.max_paths = 128);
    let eq = equivalence(
        &mut cmd,
        &loop_a,
        &loop_b,
        &["--sig", "sumDigits(uint32,uint32,uint32)", "--value", "0", "--json"],
    )
    .assert_success()
    .get_output()
    .stdout_lossy();
    let eq: serde_json::Value = serde_json::from_str(eq.trim()).unwrap();
    assert_eq!(eq["status"], "equivalent", "{eq}");

    // Negative control: a divergence reachable only after all three merged loops must still yield
    // a concrete counterexample.
    let diff = equivalence(
        &mut cmd,
        &loop_a,
        &loop_div,
        &["--sig", "sumDigits(uint32,uint32,uint32)", "--value", "0", "--json"],
    )
    .assert_failure()
    .get_output()
    .stdout_lossy();
    let diff: serde_json::Value = serde_json::from_str(diff.trim()).unwrap();
    assert_eq!(diff["status"], "not_equivalent", "{diff}");

    // Soundness: an `ORIGIN` read inside a merged pure loop must propagate `reads_origin` onto
    // the joined state so materialization pins `origin == caller` (`0xB0B`) for replay instead of
    // leaving `origin` unconstrained at zero.
    let origin = equivalence(
        &mut cmd,
        &loop_a,
        &loop_b,
        &["--sig", "originInLoop(uint32,uint32,uint32)", "--value", "0", "--json"],
    )
    .assert_failure()
    .get_output()
    .stdout_lossy();
    let origin: serde_json::Value = serde_json::from_str(origin.trim()).unwrap();
    assert_eq!(origin["status"], "not_equivalent", "{origin}");
    assert_eq!(origin["env"]["origin"], origin["env"]["caller"], "{origin}");

    // Fallback: when pass 2 remains undecided (e.g. an infinite loop on `c == 7` behind the
    // merged loops), the original path-limit incomplete result is preserved.
    let fallback = equivalence(
        &mut cmd,
        &loop_a,
        &loop_b,
        &["--sig", "undecidedFallback(uint32,uint32,uint32)", "--value", "0"],
    )
    .assert_failure()
    .get_output()
    .stderr_lossy();
    assert!(
        fallback.contains("equivalence check incomplete")
            && fallback.contains("symbolic path limit exceeded"),
        "{fallback}"
    );
}

#[forgetest]
fn equivalence_simplifies_shifted_field_masks_and_or_intervals(prj: _, cmd: _) {
    prj.update_config(|config| config.optimizer = Some(false));
    prj.add_source(
        "ShiftedFieldMasks.sol",
        r#"
contract MaskedPack {
    function packBoundedField(uint256 x) external pure returns (uint256 out) {
        require(x < 65536 * 1000);
        assembly {
            let v := or(shl(16, 3), div(x, 1000))
            out := and(shl(160, v), shl(160, 0xffffff))
        }
    }

    function shiftedOnly(uint256 x) external pure returns (uint256 out) {
        require(x < 65536 * 1000);
        assembly {
            out := and(shl(160, div(x, 1000)), shl(160, 0xffff))
        }
    }

    function shiftedOr(uint256 x, uint256 y) external pure returns (uint256 out) {
        require(x <= 0xff && y <= 0xf00);
        assembly {
            out := and(shl(160, or(x, y)), shl(160, 0xfff))
        }
    }

    function orBitLenBound(uint256 x, uint256 y) external pure returns (uint256 out) {
        require(x <= 0xff && y <= 0xff);
        assembly {
            out := and(shl(160, or(x, y)), shl(160, 0xff))
        }
    }

    function orMinBound(uint256 x, uint256 y) external pure returns (uint256 out) {
        require(x >= 1 && x < 100 && y >= 2);
        assembly {
            out := iszero(or(x, y))
        }
    }

    function orSumBound(uint256 x, uint256 y) external pure returns (uint256 out) {
        require(x <= 0x100 && y <= 1);
        assembly {
            out := gt(or(x, y), 0x101)
        }
    }

    function topFieldMask(uint256 x) external pure returns (uint256 out) {
        assembly {
            out := and(shl(240, x), shl(240, 0xffff))
        }
    }

    function packBoundaryOverflow(uint256 x) external pure returns (uint256 out) {
        require(x <= 65536 * 1000);
        assembly {
            out := and(shl(160, div(x, 1000)), shl(160, 0xffff))
        }
    }

    function shiftedOrOverflow(uint256 x, uint256 y) external pure returns (uint256 out) {
        require(x <= 0x100 && y <= 0xff);
        assembly {
            out := and(shl(160, or(x, y)), shl(160, 0xff))
        }
    }

    function orSumOffByOne(uint256 x, uint256 y) external pure returns (uint256 out) {
        require(x <= 0x100 && y <= 1);
        assembly {
            out := gt(or(x, y), 0x100)
        }
    }

    function highBitMaskMismatch(uint256 x) external pure returns (uint256 out) {
        require(x <= 0xffff);
        assembly {
            out := and(shl(240, x), shl(240, 0xfff))
        }
    }
}

contract UnmaskedPack {
    function packBoundedField(uint256 x) external pure returns (uint256 out) {
        require(x < 65536 * 1000);
        assembly {
            let v := or(shl(16, 3), div(x, 1000))
            out := shl(160, v)
        }
    }

    function shiftedOnly(uint256 x) external pure returns (uint256 out) {
        require(x < 65536 * 1000);
        assembly {
            out := shl(160, div(x, 1000))
        }
    }

    function shiftedOr(uint256 x, uint256 y) external pure returns (uint256 out) {
        require(x <= 0xff && y <= 0xf00);
        assembly {
            out := shl(160, or(x, y))
        }
    }

    function orBitLenBound(uint256 x, uint256 y) external pure returns (uint256 out) {
        require(x <= 0xff && y <= 0xff);
        assembly {
            out := shl(160, or(x, y))
        }
    }

    function orMinBound(uint256 x, uint256 y) external pure returns (uint256 out) {
        require(x >= 1 && x < 100 && y >= 2);
        out = 0;
    }

    function orSumBound(uint256 x, uint256 y) external pure returns (uint256 out) {
        require(x <= 0x100 && y <= 1);
        out = 0;
    }

    function topFieldMask(uint256 x) external pure returns (uint256 out) {
        assembly {
            out := shl(240, x)
        }
    }

    function packBoundaryOverflow(uint256 x) external pure returns (uint256 out) {
        require(x <= 65536 * 1000);
        assembly {
            out := shl(160, div(x, 1000))
        }
    }

    function shiftedOrOverflow(uint256 x, uint256 y) external pure returns (uint256 out) {
        require(x <= 0x100 && y <= 0xff);
        assembly {
            out := shl(160, or(x, y))
        }
    }

    function orSumOffByOne(uint256 x, uint256 y) external pure returns (uint256 out) {
        require(x <= 0x100 && y <= 1);
        out = 0;
    }

    function highBitMaskMismatch(uint256 x) external pure returns (uint256 out) {
        require(x <= 0xffff);
        assembly {
            out := shl(240, x)
        }
    }
}
"#,
    );

    let [masked, unmasked] = deployed_bytecodes(&mut cmd, ["MaskedPack", "UnmaskedPack"]);

    // Shifted field masks, top-aligned masks, and bounded bitwise-OR intervals normalize without
    // SMT queries.
    for sig in [
        "packBoundedField(uint256)",
        "shiftedOnly(uint256)",
        "shiftedOr(uint256,uint256)",
        "orBitLenBound(uint256,uint256)",
        "orMinBound(uint256,uint256)",
        "orSumBound(uint256,uint256)",
        "topFieldMask(uint256)",
    ] {
        let res =
            equivalence(&mut cmd, &masked, &unmasked, &["--sig", sig, "--value", "0", "--json"])
                .assert_success()
                .get_output()
                .stdout_lossy();
        let res: serde_json::Value = serde_json::from_str(res.trim()).unwrap();
        assert_eq!(res["status"], "equivalent", "{sig}: {res}");
        assert_eq!(res["stats"]["smt_queries"], 0, "{sig}: {res}");
    }

    // Negative controls: off-by-one bounds and narrower shifted masks must still be refuted.
    for sig in [
        "packBoundaryOverflow(uint256)",
        "shiftedOrOverflow(uint256,uint256)",
        "orSumOffByOne(uint256,uint256)",
        "highBitMaskMismatch(uint256)",
    ] {
        let diff =
            equivalence(&mut cmd, &masked, &unmasked, &["--sig", sig, "--value", "0", "--json"])
                .assert_failure()
                .get_output()
                .stdout_lossy();
        let diff: serde_json::Value = serde_json::from_str(diff.trim()).unwrap();
        assert_eq!(diff["status"], "not_equivalent", "{sig}: {diff}");
    }

    // Regression: walking a large `Or` dividend must not exhaust the interval budget before the
    // divisor's interval is evaluated in `URem` or `UDiv`.
    prj.update_config(|config| config.optimizer = Some(true));
    prj.add_test(
        "LargeOrIntervalBudget.t.sol",
        r#"
contract LargeOrIntervalBudgetTest {
    function checkLargeOrMod(uint256 x, uint256 y, uint256 d) external pure {
        require(x < 2 ** 100 && y < 2 ** 100 && d >= 5 && d < 2 ** 90);
        uint256 q;
        assembly {
            let a := x
            for { let i := 1 } lt(i, 120) { i := add(i, 1) } {
                a := or(a, mul(add(x, i), add(y, i)))
            }
            q := mod(a, add(d, 7))
        }
        assert(q < 2 ** 90 + 6);
    }

    function checkLargeOrDiv(uint256 x, uint256 d) external pure {
        require(x < 2 ** 100 && d >= 5 && d < 2 ** 90);
        uint256 q;
        assembly {
            let a := x
            for { let i := 1 } lt(i, 100) { i := add(i, 1) } {
                a := or(a, add(x, mul(3, i)))
            }
            q := div(a, add(d, 7))
        }
        assert(q <= type(uint256).max / 12);
    }

    function checkMultipleOrTreesMod(uint256 x, uint256 y, uint256 d, uint256 e) external pure {
        require(x < 2 ** 100 && y < 2 ** 100 && d >= 5 && d < 2 ** 80 && e >= 7 && e < 2 ** 80);
        uint256 q;
        assembly {
            {
                let a := x
                for { let i := 1 } lt(i, 36) { i := add(i, 1) } { a := or(a, add(x, mul(3, i))) }
                q := add(q, mod(a, 1000))
            }
            {
                let a := x
                for { let i := 1 } lt(i, 36) { i := add(i, 1) } { a := or(a, add(x, mul(5, i))) }
                q := add(q, mod(a, 1000))
            }
            {
                let a := x
                for { let i := 1 } lt(i, 36) { i := add(i, 1) } { a := or(a, add(x, mul(7, i))) }
                q := add(q, mod(a, 1000))
            }
            {
                let a := x
                for { let i := 1 } lt(i, 36) { i := add(i, 1) } { a := or(a, add(x, mul(9, i))) }
                q := add(q, mod(a, 1000))
            }
            q := add(q, mod(y, add(d, 7)))
        }
        assert(q < 2 ** 80 + 6 + 4000);
    }

    function checkSharedNodeOrSubBudget(uint256 x, uint256 y, uint256 d, uint256 e) external pure {
        require(
            x < 2 ** 100 && y < 2 ** 100 && d >= 5 && d < 2 ** 80 && e >= 7 && e < 2 ** 80
                && (d + 1) * (e + 2) < 2 ** 120
        );
        uint256 q;
        assembly {
            let s := mul(add(d, 1), add(e, 2))
            let a := s
            for { let i := 1 } lt(i, 29) { i := add(i, 1) } {
                a := or(a, add(x, mul(3, i)))
            }
            q := add(mod(a, 1000), div(y, s))
        }
        assert(q <= 999 + uint256(2 ** 100) / 9);
    }

    function checkLargeDivisorURem(uint256 x, uint256 y, uint256 d) external pure {
        require(x <= 100 && y < 2 ** 60 && d < 2 ** 60);
        uint256 q;
        assembly {
            let c := d
            for { let i := 1 } lt(i, 60) { i := add(i, 1) } {
                c := add(c, mul(add(y, i), add(y, mul(5, i))))
            }
            q := mod(add(mul(x, 3), 7), c)
        }
        assert(q <= 307);
    }

    function checkMainBudgetCachePreserved(uint256 y, uint256 d) external pure {
        require(y < 2 ** 60 && d < 2 ** 60);
        uint256 c = d;
        unchecked {
            for (uint256 i = 1; i < 60; ++i) {
                c += (y + i) * (y + 5 * i);
            }
        }
        uint256 m = uint128(c);
        uint256 q = m * m;
        assert(q <= uint256(type(uint128).max) * type(uint128).max);
    }

    function checkLargeDivisorUDiv(uint256 x, uint256 y, uint256 d) external pure {
        require(x <= 100 && y < 2 ** 60 && d < 2 ** 60);
        uint256 q;
        assembly {
            let c := d
            for { let i := 1 } lt(i, 60) { i := add(i, 1) } {
                c := add(c, mul(add(y, i), add(y, mul(5, i))))
            }
            q := div(add(mul(x, 3), 7), add(and(c, 0xffff), 1))
        }
        assert(q <= 307);
    }

    function checkTopAlignedShlAdd(uint256 x, uint256 y) external pure {
        require(y < 2 ** 200);
        uint256 t = uint256(bytes32(bytes4(uint32(x))));
        uint256 q = t + y;
        assert(q >= y);
    }

    function checkNestedOrUremMulDag(uint256 x, uint256 y, uint256 d) external pure {
        require(x < 2 ** 200 && y < 2 ** 200 && d >= 5 && d < 2 ** 200);
        uint256 q;
        assembly {
            let a := x
            let b := y
            for { let i := 1 } lt(i, 48) { i := add(i, 1) } {
                let c := or(mod(mul(a, b), b), mod(mul(b, a), a))
                b := a
                a := c
            }
            q := mod(a, add(d, 7))
        }
        assert(q < 2 ** 200 + 6);
    }
}
"#,
    );
    let output = cmd
        .forge_fuse()
        .args(["test", "--symbolic", "--match-contract", "LargeOrIntervalBudgetTest", "--json"])
        .assert_success()
        .get_output()
        .stdout
        .clone();
    for sig in [
        "checkLargeOrMod(uint256,uint256,uint256)",
        "checkLargeOrDiv(uint256,uint256)",
        "checkMultipleOrTreesMod(uint256,uint256,uint256,uint256)",
        "checkSharedNodeOrSubBudget(uint256,uint256,uint256,uint256)",
        "checkLargeDivisorURem(uint256,uint256,uint256)",
        "checkMainBudgetCachePreserved(uint256,uint256)",
        "checkLargeDivisorUDiv(uint256,uint256,uint256)",
        "checkTopAlignedShlAdd(uint256,uint256)",
        "checkNestedOrUremMulDag(uint256,uint256,uint256)",
    ] {
        let res = super::symbolic_helpers::json_test_result(&output, sig);
        assert_eq!(res["status"], "Success", "{sig}: {res}");
        assert_eq!(res["symbolic"]["solver"]["stats"]["smt_queries"], 0, "{sig}: {res}");
    }
}

#[forgetest]
fn equivalence_compares_effects_of_unknown_calls(prj: _, cmd: _) {
    prj.add_source(
        "UnknownCallEffects.sol",
        r#"
contract Store {
    uint256 public value;

    function set(uint256 newValue) external {
        value = newValue;
    }
}

contract Burner {
    constructor() payable {}

    function run(address target, bool enabled, uint256 word) external {
        if (enabled) {
            assembly {
                mstore(0, word)
                pop(call(gas(), target, 0, 0, 0x20, 0, 0))
            }
        }
        // Burns the ether that `target` may have sent, which would tell the call apart.
        selfdestruct(payable(address(this)));
    }

    function pay(address payable to) external {
        selfdestruct(to);
    }
}

abstract contract Calls {
    event Ping(uint256 value);

    function ask(address target) internal view returns (uint256 answer) {
        assembly {
            mstore(0, 0)
            pop(staticcall(gas(), target, 0, 0, 0, 0x20))
            answer := mload(0)
        }
    }

    function poke(address target, uint256 value) internal returns (bool success) {
        assembly { success := call(gas(), target, value, 0, 0, 0, 0) }
    }
}

contract EffectsA is Calls {
    function dropped(address target) external {
        new Burner().run(target, true, 0);
    }

    function otherInput(address target) external {
        new Burner().run(target, true, 1);
    }

    function eventMoved(address target) external {
        emit Ping(1);
        poke(target, 0);
    }

    function transientStorage(address target) external returns (uint256 answer) {
        assembly { tstore(0, 1) }
        answer = ask(target);
        assembly { tstore(0, 0) }
    }

    function childStorage(address target) external returns (uint256 answer) {
        Store store = new Store();
        store.set(1);
        answer = ask(target);
        store.set(2);
    }

    function childCreated() external returns (uint256 answer) {
        new Store();
        answer = ask(address(0x2000));
    }

    function childPayment() external returns (uint256 answer) {
        Burner burner = new Burner{value: 1}();
        burner.pay(payable(address(0x2000)));
        answer = ask(address(0x2000));
    }

    function sameEffects(address target, uint256 x, uint256 y) external returns (uint256 answer) {
        emit Ping(1);
        new Burner().run(target, true, ~(x & y));
        emit Ping(2);
        answer = ask(target);
    }

    function codelessCallee(address target) external {
        require(target.code.length == 0);
        emit Ping(1);
        poke(target, 0);
    }

    function failedCall(address target) external {
        emit Ping(1);
        require(!poke(target, 0));
    }

    function staticCall(address target) external returns (uint256 answer) {
        emit Ping(1);
        answer = ask(target);
    }

    function payments(address first, address second) external {
        require(first.code.length == 0 && uint160(first) > 0x1000);
        require(second.code.length == 0 && uint160(second) > 0x1000);
        require(poke(first, 1));
        require(poke(second, 1));
    }
}

contract EffectsB is Calls {
    function dropped(address target) external {
        new Burner().run(target, false, 0);
    }

    function otherInput(address target) external {
        new Burner().run(target, true, 2);
    }

    function eventMoved(address target) external {
        poke(target, 0);
        emit Ping(1);
    }

    function transientStorage(address target) external returns (uint256 answer) {
        answer = ask(target);
        assembly { tstore(0, 0) }
    }

    function childStorage(address target) external returns (uint256 answer) {
        Store store = new Store();
        answer = ask(target);
        store.set(1);
        store.set(2);
    }

    function childCreated() external returns (uint256 answer) {
        answer = ask(address(0x2000));
        new Store();
    }

    function childPayment() external returns (uint256 answer) {
        Burner burner = new Burner{value: 1}();
        answer = ask(address(0x2000));
        burner.pay(payable(address(0x2000)));
    }

    function sameEffects(address target, uint256 x, uint256 y) external returns (uint256 answer) {
        emit Ping(1);
        new Burner().run(target, true, ~x | ~y);
        emit Ping(2);
        answer = ask(target);
    }

    function codelessCallee(address target) external {
        require(target.code.length == 0);
        poke(target, 0);
        emit Ping(1);
    }

    function failedCall(address target) external {
        require(!poke(target, 0));
        emit Ping(1);
    }

    function staticCall(address target) external returns (uint256 answer) {
        answer = ask(target);
        emit Ping(1);
    }

    function payments(address first, address second) external {
        require(first.code.length == 0 && uint160(first) > 0x1000);
        require(second.code.length == 0 && uint160(second) > 0x1000);
        require(poke(second, 1));
        require(poke(first, 1));
    }
}
"#,
    );
    let [code_a, code_b] = deployed_bytecodes(&mut cmd, ["EffectsA", "EffectsB"]);
    let args = |sig| ["--sig", sig, "--promise-no-reent", "--value", "0", "--empty-storage"];

    // Unknown code sees whether it is called, with which input, and the state of all accounts at
    // that point, and may emit events and act on all of it.
    for sig in [
        "dropped(address)",
        "otherInput(address)",
        "eventMoved(address)",
        "transientStorage(address)",
        "childStorage(address)",
        "childCreated()",
        "childPayment()",
    ] {
        equivalence(&mut cmd, &code_a, &code_b, &args(sig)).assert_failure().stderr_eq(str![[r#"
Error: equivalence check incomplete (Error): the solver's counterexample 0x[..] did not replay concretely; it answers [..] calls into unknown code[..]

"#]]);
    }

    // Equal calls have equal effects. A call that fails, a static call, and one to an account
    // without code have none but the payment, so their order doesn't matter.
    for sig in [
        "sameEffects(address,uint256,uint256)",
        "codelessCallee(address)",
        "failedCall(address)",
        "staticCall(address)",
        "payments(address,address)",
    ] {
        assert_equivalent(&mut cmd, &code_a, &code_b, &args(sig));
    }
}

#[forgetest]
fn equivalence_tracks_balances_by_address(prj: _, cmd: _) {
    prj.add_source(
        "Balances.sol",
        r#"
contract Empty {}

contract Burner {
    constructor() payable {}

    function pay(address payable to) external {
        selfdestruct(to);
    }
}

abstract contract Payments {
    address constant PAYEE = address(0x2000);
    // Foundry's default sender, which is an ordinary account here.
    address constant DEFAULT_SENDER = 0x1804c8AB1F12E6bbf3894d4083f33e07309d1f38;

    function pay(address payee, uint256 value) internal returns (bool success) {
        assembly { success := call(gas(), payee, value, 0, 0, 0, 0) }
    }
}

contract BalancesA is Payments {
    function payment(address other) external returns (uint256 balance) {
        require(pay(other, 1));
        require(PAYEE.code.length == 0 && pay(PAYEE, 1));
        balance = other.balance;
    }

    function selfDestruct(address payable to) external returns (uint256 balance) {
        Burner burner = new Burner{value: 1}();
        burner.pay(to);
        balance = msg.sender.balance;
    }

    function fundedContract() external returns (uint256 balance) {
        balance = address(new Empty()).balance;
    }

    function defaultSender() external view returns (uint256 balance) {
        balance = DEFAULT_SENDER.balance;
    }

    function reads(address first, address second) external returns (uint256 a, uint256 b, uint256 size) {
        require(second != address(this));
        a = first.balance;
        require(pay(PAYEE, 0));
        b = second.balance;
        size = second.code.length;
    }

    function forward(address payee, address other, uint256 value) external returns (uint256 balance) {
        balance = other.balance;
        bool success = pay(payee, value);
        if (!success) revert();
    }

    function selfDestructs(address payable first, address payable second) external {
        Burner a = new Burner{value: 1}();
        Burner b = new Burner{value: 2}();
        require(first != address(a) && first != address(b));
        require(second != address(a) && second != address(b));
        a.pay(first);
        b.pay(second);
    }
}

contract BalancesB is Payments {
    function payment(address other) external returns (uint256 balance) {
        require(pay(other, 1));
        balance = other.balance;
        require(PAYEE.code.length == 0 && pay(PAYEE, 1));
    }

    function selfDestruct(address payable to) external returns (uint256 balance) {
        Burner burner = new Burner{value: 1}();
        balance = msg.sender.balance;
        burner.pay(to);
    }

    function fundedContract() external returns (uint256 balance) {
        new Empty();
        balance = 0;
    }

    function defaultSender() external view returns (uint256 balance) {
        balance = msg.sender.balance;
    }

    function reads(address first, address second) external returns (uint256 a, uint256 b, uint256 size) {
        require(second != address(this));
        a = first.balance;
        require(pay(PAYEE, 0));
        size = second.code.length;
        b = second.balance;
    }

    function forward(address payee, address other, uint256 value) external returns (uint256 balance) {
        balance = other.balance;
        require(pay(payee, value));
    }

    function selfDestructs(address payable first, address payable second) external {
        Burner a = new Burner{value: 1}();
        Burner b = new Burner{value: 2}();
        require(first != address(a) && first != address(b));
        require(second != address(a) && second != address(b));
        b.pay(second);
        a.pay(first);
    }
}
"#,
    );
    let [code_a, code_b] = deployed_bytecodes(&mut cmd, ["BalancesA", "BalancesB"]);
    let args = |sig| ["--sig", sig, "--promise-no-reent", "--value", "0", "--empty-storage"];

    // Two addresses may name one account, so a payment to either changes the balance of both. A
    // new contract may already have a balance.
    for sig in ["payment(address)", "selfDestruct(address)", "fundedContract()", "defaultSender()"]
    {
        not_equivalent(&mut cmd, &code_a, &code_b, &args(sig));
    }

    // Neither the order of reads and payments nor how the addresses overlap matters.
    for sig in [
        "reads(address,address)",
        "forward(address,address,uint256)",
        "selfDestructs(address,address)",
    ] {
        assert_equivalent(&mut cmd, &code_a, &code_b, &args(sig));
    }
}

// The programs write to memory at symbolic offsets and call contracts they create, so simplifying
// a single constraint takes longer than the timeout.
#[forgetest]
fn equivalence_timeout_ends_simplification(cmd: _) {
    let code = |target: &str| {
        format!(
            "0x6020361415610040576020355f1061001c5760203560b15261002e565b601f3560005d60046080fd601f35\
             60c0525b5f5c60015c106020350160055260405ff35b6098610091600039609860005ff061030052603d6101\
             29600039603d5f5ff0610320526001603b51601f60646080610320513c6040601f6020351660046060600261\
             03{target}515af16055526101005ff30061008c80600c6000396000f37f8000000000000000000000000000\
             0000000000000000000000000000000000007fffffffffffffffffffffffffffffffffffffffffffffffffff\
             ffffffffffffff6005040561005657603c35451860f552610085565b604060c0fd7f80000000000000000000\
             000000000000000000000000000000000000000000006001526020355f525b60216020f30061003180600c60\
             00396000f36001354a011561000f576005603b525b5f356101001a603c3560891216600255600460601b4301\
             6020536101006000f300"
        )
    };
    let (code_a, code_b) = (code("00"), code("01"));
    let args =
        ["--promise-no-reent", "--max-calldata", "96", "--max-returndata", "64", "--timeout", "1"];
    let started = Instant::now();
    // A replay can still find the difference once the time is up.
    equivalence(&mut cmd, &code_a, &code_b, &args).assert_failure();
    let elapsed = started.elapsed();
    assert!(elapsed < Duration::from_secs(20), "the check exceeded its timeout: {elapsed:?}");
}

// The optimizer folds the slot of a mapping entry at a constant key into one `PUSH32`. A write
// through the calldata reaches that entry too when it names the key, whether or not the code still
// pushes the key.
#[forgetest]
fn equivalence_folded_mapping_entry_aliases_symbolic_key(cmd: _) {
    // `keccak256(key . 0)` for a key on the stack.
    const HASH: &str = "5f525f60205260405f20";
    const ENTRY_7: &str = "870253054e3d98b71abec8fff9ebf8a15d167f15909091a800d4acaab9266d2b";
    const ENTRY_DEADBEEF: &str = "49361c85d50c86f43fdb7ff3f85f3cac00c47bda054279b6563a02b9b214ccf4";
    // Writes one to `values[calldataload(0)]` and returns the entry as it was after or before.
    let write_then_read = |entry: &str| format!("0x60015f35{HASH}557f{entry}545f5260205ff3");
    let read_then_write = |entry: &str| format!("0x7f{entry}5460015f35{HASH}555f5260205ff3");
    let args = ["--calldata-lengths", "32"];

    let (code_a, code_b) = (write_then_read(ENTRY_7), read_then_write(ENTRY_7));
    equivalence(&mut cmd, &code_a, &code_b, &args).assert_failure().stdout_eq(str![[r#"
Not equivalent: the contracts differ on calldata 0x0000000000000000000000000000000000000000000000000000000000000007
  sender 0x0000000000000000000000000000000000000000, value 0, block 0, timestamp 0
  code-a: returned 0x0000000000000000000000000000000000000000000000000000000000000001
  code-b: returned 0x0000000000000000000000000000000000000000000000000000000000000000
Explored [..]

"#]]);

    // Neither code tells which key gives this constant, so it stays a possible entry of any.
    let (code_a, code_b) = (write_then_read(ENTRY_DEADBEEF), read_then_write(ENTRY_DEADBEEF));
    equivalence(&mut cmd, &code_a, &code_b, &args).assert_failure().stderr_eq(str![[r#"
Error: equivalence check incomplete (Stuck): solver model does not satisfy path constraints involving symbolic Keccak heuristic

"#]]);

    // The same entry hashed at runtime by one of the codes.
    let hashed = format!("0x60015f35{HASH}5563deadbeef{HASH}545f5260205ff3");
    assert_equivalent(&mut cmd, &write_then_read(ENTRY_DEADBEEF), &hashed, &args);
}

// The check stands for the account at an unknown address by an address of its own. A code that
// names such an address means another account.
#[forgetest]
fn equivalence_rejects_addresses_of_symbolic_accounts(cmd: _) {
    let reserved = str![[r#"
Error: equivalence check incomplete (Stuck): unsupported symbolic execution feature: address reserved for symbolic accounts

"#]];

    // `BALANCE` of the address that stands for the sender, against that of the sender.
    let sender = "0xfe8d3ac56db7c0fa6a7a9ad0290cee096cb3ccb2";
    let args = ["--calldata-lengths", "0", "--value", "0"];
    let balance = format!("0x73{}315f5260205ff3", &sender[2..]);
    equivalence(&mut cmd, &balance, "0x33315f5260205ff3", &args)
        .assert_failure()
        .stderr_eq(reserved.clone());

    // `EXTCODESIZE` of the address in the calldata, against a code that returns the one of the
    // address that stands for it when both start with the same four bytes. Zeros give both codes
    // the same size, as the address may be their own.
    let account = "a9061eb335a66ecd3f0fb06d33eff28c";
    let size = format!(
        "0x73ffffffffffffffffffffffffffffffffffffffff5f35163b5f5260205ff3{}",
        "00".repeat(43)
    );
    let stand_in_size = format!(
        "0x73ffffffffffffffffffffffffffffffffffffffff5f35168060801c63fe8d3ac514602c573b5f5260205ff3\
         5b5073fe8d3ac5{account}3b5f5260205ff3"
    );
    equivalence(&mut cmd, &size, &stand_in_size, &["--calldata-lengths", "32"])
        .assert_failure()
        .stderr_eq(reserved);
}

// Some compiler versions fold the data slot of a dynamic array, so no code hashes the array's slot.
// An array element still differs from every mapping entry.
#[forgetest]
fn equivalence_folded_array_slot_is_no_mapping_entry(cmd: _) {
    // `list[calldataload(0) & 0xff] = calldataload(32)` for the array at slot zero.
    const WRITE_ELEMENT: &str =
        "60203560ff5f35167f290decd9548b62a8d60345a988386fc84ba6bc95484008f6362f93160ef3e5630155";
    // The slot of `balances[calldataload(32)]` for the mapping at slot one.
    const BALANCE_SLOT: &str = "6020355f52600160205260405f20";
    let args = ["--calldata-lengths", "64"];

    let write_then_read = format!("0x{WRITE_ELEMENT}{BALANCE_SLOT}545f5260205ff3");
    let read_then_write = format!("0x{BALANCE_SLOT}54608052{WRITE_ELEMENT}6080515f5260205ff3");
    assert_equivalent(&mut cmd, &write_then_read, &read_then_write, &args);
}

// The second code compares the values of two slots, which the check names after a hash of the slot.
// These two hashes share their first 64 bits.
#[forgetest]
fn equivalence_tells_slots_with_similar_hashes_apart(cmd: _) {
    let compare_slots = "0x673720926a0c2238a454676e91fb6a69d63e9354145f5260205ff3";
    not_equivalent(&mut cmd, "0x60015f5260205ff3", compare_slots, &[]);
}

// Where the salt is zero, one code creates the contract at a fixed address and the other at that of
// a free salt.
#[forgetest]
fn equivalence_matches_contracts_with_fixed_and_free_salts(prj: _, cmd: _) {
    prj.add_source(
        "Factories.sol",
        r#"
contract Wallet {
    uint256 public limit = 7;

    constructor() payable {}
}

contract Factory {
    function deploy(bytes32 salt) external payable returns (Wallet) {
        return new Wallet{salt: salt, value: msg.value}();
    }
}

contract FixedSaltFactory {
    function deploy(bytes32 salt) external payable returns (Wallet) {
        if (salt == 0) return new Wallet{salt: 0, value: msg.value}();
        return new Wallet{salt: salt, value: msg.value}();
    }
}

contract CheckedFactory {
    function deploy(bytes32 salt) external payable returns (Wallet wallet) {
        wallet = new Wallet{salt: salt, value: msg.value}();
        if (salt == 0) {
            bytes32 codeHash = keccak256(type(Wallet).creationCode);
            bytes32 hash = keccak256(abi.encodePacked(hex"ff", address(this), uint256(0), codeHash));
            require(address(wallet) == address(uint160(uint256(hash))));
        }
    }
}

contract HalfValueFactory {
    function deploy(bytes32 salt) external payable returns (Wallet) {
        if (salt == 0) return new Wallet{salt: 0, value: msg.value / 2}();
        return new Wallet{salt: salt, value: msg.value}();
    }
}
"#,
    );
    let [factory, fixed, checked, half] = deployed_bytecodes(
        &mut cmd,
        ["Factory", "FixedSaltFactory", "CheckedFactory", "HalfValueFactory"],
    );
    let args = ["--sig", "deploy(bytes32)"];
    for other in [&fixed, &checked] {
        assert_equivalent(&mut cmd, &factory, other, &args);
        assert_equivalent(&mut cmd, other, &factory, &args);
    }
    for (code_a, code_b) in [(&factory, &half), (&half, &factory)] {
        let out = not_equivalent(&mut cmd, code_a, code_b, &args);
        assert!(out.contains(&format!("args:   (0x{:064x})", 0)), "{out}");
    }
}

// The codes pay a literal address at which they created a contract if the salt is one. The check
// learns this only from the paths that fix the salt, after the payment. It then starts again, but
// keeps a difference that it found.
#[forgetest]
fn equivalence_creates_contracts_at_literal_addresses(prj: _, cmd: _) {
    prj.add_source(
        "Payments.sol",
        r#"
contract Payment {
    constructor(address payable to) payable {
        selfdestruct(to);
    }
}

abstract contract Payer {
    // The address for the salt 1.
    address payable constant WALLET = payable(0x7296d39DA0Bd59ac780483a616c0bec29f1cb223);

    // Returns whether the payment reached the contract with this salt.
    function pay(uint256 salt) internal returns (bool) {
        bytes memory code = hex"6003600c60003960036000f35f3556";
        address wallet;
        assembly {
            wallet := create2(0, add(code, 0x20), mload(code), salt)
        }
        require(wallet != address(0));
        uint256 balance = wallet.balance;
        new Payment{value: 1}(WALLET);
        return wallet.balance != balance;
    }
}

contract PaidWallet is Payer {
    function f(uint256 salt) external payable returns (bool) {
        return pay(salt) && salt == 1;
    }
}

contract PaidOne is Payer {
    function f(uint256 salt) external payable returns (bool) {
        pay(salt);
        return salt == 1;
    }
}

contract PaidNone is Payer {
    function f(uint256 salt) external payable returns (bool) {
        pay(salt);
        return false;
    }
}

// The code of the wallet jumps to a destination that the check does not model.
contract OneOrSeven is Payer {
    function g(uint256 salt, uint256 value) external payable returns (bool) {
        pay(salt);
        WALLET.staticcall(abi.encode(value));
        return salt == 1 || value == 7;
    }
}

contract OnlyOne is Payer {
    function g(uint256 salt, uint256) external payable returns (bool) {
        pay(salt);
        return salt == 1;
    }
}
"#,
    );
    let [wallet, one, none, one_or_seven, only_one] = deployed_bytecodes(
        &mut cmd,
        ["PaidWallet", "PaidOne", "PaidNone", "OneOrSeven", "OnlyOne"],
    );
    let args = ["--sig", "f(uint256)"];
    assert_equivalent(&mut cmd, &wallet, &one, &args);
    assert_equivalent(&mut cmd, &one, &wallet, &args);
    for (code_a, code_b) in [(&wallet, &none), (&none, &wallet)] {
        let out = not_equivalent(&mut cmd, code_a, code_b, &args);
        assert!(out.contains("args:   (1)"), "{out}");
    }
    let args = ["--sig", "g(uint256,uint256)"];
    let out = not_equivalent(&mut cmd, &one_or_seven, &only_one, &args);
    assert!(out.contains(", 7)"), "{out}");
}

// A callee may do less with an explicit gas limit than with all of the gas left, so the limit is
// an input of a call into unknown code. `--ignore-out-of-gas` compares the calls without it.
#[forgetest]
fn equivalence_compares_explicit_gas_limits(cmd: _) {
    // `return staticcall(gas, to, 0, 0, 0, 0)` for the code that pushes `gas`.
    let call = |gas: &str, to: &str| format!("0x5f5f5f5f61{to}{gas}fa5f5260205ff3");
    let modulo_gas = ["--ignore-out-of-gas"];
    let all_gas = call("5a", "1234");

    let stipend = call("6108fc", "1234");
    equivalence(&mut cmd, &all_gas, &stipend, &[]).assert_failure().stderr_eq(str![[r#"
Error: equivalence check incomplete (Error): the solver's counterexample 0x did not replay concretely; it answers 2 calls into unknown code, depends on GAS

"#]]);
    assert_equivalent(&mut cmd, &all_gas, &stipend, &modulo_gas);
    // The same limit, pushed as `2000 + 300`.
    assert_equivalent(&mut cmd, &stipend, &call("61012c6107d001", "1234"), &[]);
    // `not(0)` is more than any call can have.
    assert_equivalent(&mut cmd, &all_gas, &call("5f19", "1234"), &[]);

    // The identity precompile fails without gas, which the check does not model.
    let succeeds = "0x60015f5260205ff3";
    let no_gas = call("5f", "0004");
    equivalence(&mut cmd, &no_gas, succeeds, &[]).assert_failure().stderr_eq(str![[r#"
Error: equivalence check incomplete (Stuck): unsupported symbolic execution feature: explicit gas limit of a call into known code (pass --ignore-out-of-gas to ignore gas)

"#]]);
    assert_equivalent(&mut cmd, &no_gas, succeeds, &modulo_gas);
    // `gas() - 2000` depends on the cost of the code, which is not compared.
    assert_equivalent(&mut cmd, &call("6107d05a03", "0004"), succeeds, &[]);

    // Sends the ether of the call back to its sender, which may be the history contract of
    // EIP-2935. Its revert without data is like running out of gas.
    let send = |gas: &str| format!("0x5f5f5f5f3433{gas}f15f5260205ff3");
    let args = ["--promise-no-reent"];
    assert_equivalent(&mut cmd, &send("6108fc"), &send("61012c6107d001"), &args);
}

// Before EIP-150 a call with all of the gas left halts, since the call itself costs gas.
#[forgetest]
fn equivalence_before_eip150_does_not_cap_call_gas(prj: _, cmd: _) {
    prj.update_config(|config| config.evm_version = EvmVersion::Homestead);
    // `call(gas(), 4, 0, 0, 0, 0, 0)` and then `return 1`, against `return 1`.
    let succeeds = "0x600160005260206000f3";
    let calls = "0x6000600060006000600060045af150600160005260206000f3";
    equivalence(&mut cmd, calls, succeeds, &[]).assert_failure().stderr_eq(str![[r#"
Error: equivalence check incomplete (Stuck): unsupported symbolic execution feature: call with all of the gas left before EIP-150 (pass --ignore-out-of-gas to ignore gas)

"#]]);
    assert_equivalent(&mut cmd, calls, succeeds, &["--ignore-out-of-gas"]);
}

// The nonce of a contract starts at one, so its first creation is not the one for nonce zero.
#[forgetest]
fn equivalence_starts_with_contract_nonce(cmd: _) {
    // `return create(0, 0, 0)` against the address for `nonce`, or zero if the creation fails.
    let created = "0x5f5f5ff05f5260205ff3";
    let predicted = |address: &str| format!("0x73{address}5f5f5ff01515025f5260205ff3");

    let nonce_one = predicted("5615deb798bb3e4dfa0139dfa1b3d433cc23b72f");
    assert_equivalent(&mut cmd, created, &nonce_one, &[]);
}

// Every account holds less than 2^128 wei, so no input is left with a larger call value.
#[forgetest]
fn equivalence_rejects_unpayable_call_value(cmd: _) {
    let value = "340282366920938463463374607431768211456";
    equivalence(&mut cmd, "0x60015f5260205ff3", "0x5f5f5260205ff3", &["--value", value])
        .assert_failure()
        .stderr_eq(str![[r#"
Error: equivalence check incomplete (Stuck): unsupported symbolic execution feature: call value of 2^128 wei or more

"#]]);
}

// `--sig` gives an argument of dynamic length only the default length unless the configuration
// names others.
#[forgetest]
fn equivalence_warns_about_default_lengths(prj: _, cmd: _) {
    // Whether the length of `bytes` exceeds two, against `false`.
    let (code_a, code_b) = ("0x6024356002105f5260205ff3", "0x5f5f5260205ff3");
    let args = ["--sig", "f(bytes)"];
    equivalence(&mut cmd, code_a, code_b, &args)
        .assert_success()
        .stdout_eq(str![[r#"
Equivalent: no explored input distinguishes the two contracts.
Explored [..]

"#]])
        .stderr_eq(str![[r#"
Warning: the check covered some `bytes`, `string` or array arguments only at length 2; to cover other lengths, set `symbolic.default_bytes_lengths` and `symbolic.default_array_lengths`, or leave out `--sig`

"#]]);

    prj.update_config(|config| config.symbolic.default_bytes_lengths = vec![2, 3]);
    not_equivalent(&mut cmd, code_a, code_b, &args);
}

// A salt of five creates the contract at `first`.
#[forgetest]
fn equivalence_fixed_address_sees_code_created_with_symbolic_salt(prj: _, cmd: _) {
    prj.add_source(
        "Deploy.sol",
        r#"
contract Child {
    uint256 public x;
}

contract Deployer {
    function predict(bytes32 salt) internal view returns (address) {
        bytes32 codeHash = keccak256(type(Child).creationCode);
        bytes32 hash = keccak256(abi.encodePacked(hex"ff", address(this), salt, codeHash));
        return address(uint160(uint256(hash)));
    }
}

contract LooksAfter is Deployer {
    function deploy(bytes32 salt) external returns (bool) {
        address first = predict(bytes32(uint256(5)));
        new Child{salt: salt}();
        return first.code.length != 0;
    }
}

contract LooksBefore is Deployer {
    function deploy(bytes32 salt) external returns (bool) {
        address first = predict(bytes32(uint256(5)));
        bool exists = first.code.length != 0;
        new Child{salt: salt}();
        return exists;
    }
}
"#,
    );
    let [code_a, code_b] = deployed_bytecodes(&mut cmd, ["LooksAfter", "LooksBefore"]);
    equivalence(&mut cmd, &code_a, &code_b, &["--sig", "deploy(bytes32)"])
        .assert_failure()
        .stdout_eq(str![[r#"
Not equivalent: the contracts differ on calldata 0x2b85ba380000000000000000000000000000000000000000000000000000000000000005
  args:   (0x0000000000000000000000000000000000000000000000000000000000000005)
  sender [..], value 0, block 0, timestamp 0
  code-a: returned 0x0000000000000000000000000000000000000000000000000000000000000001
  code-b: returned 0x0000000000000000000000000000000000000000000000000000000000000000
Explored [..]

"#]]);
}

// An argument follows the four bytes of the selector, so loading it gives one symbol. Put together
// from two symbols, it kept the overflow check of a product from being decided.
#[forgetest]
fn equivalence_decides_checked_products_of_arguments(prj: _, cmd: _) {
    prj.add_source(
        "Products.sol",
        r#"
contract Product {
    function f(uint256 a, uint256 b) external pure returns (uint256) {
        return a * b;
    }
}

contract SwappedProduct {
    function f(uint256 a, uint256 b) external pure returns (uint256) {
        return b * a;
    }
}

contract SkippedProduct {
    function f(uint256 a, uint256 b) external pure returns (uint256) {
        return a == 77 ? 0 : a * b;
    }
}
"#,
    );
    let contracts = ["Product", "SwappedProduct", "SkippedProduct"];
    let [product, swapped, skipped] = deployed_bytecodes(&mut cmd, contracts);
    for args in [&["--timeout", "10"][..], &["--timeout", "10", "--calldata-lengths", "68"]] {
        assert_equivalent(&mut cmd, &product, &swapped, args);
        not_equivalent(&mut cmd, &product, &skipped, args);
    }

    // `f(calldataload(0), calldataload(32))` without a selector.
    assert_equivalent(
        &mut cmd,
        "0x5f3560203590818102918183041490151715601b575f5260205ff35b5f80fd",
        "0x6020355f35808202918183041490151715601c5760405260206040f35b5f80fd",
        &["--timeout", "10", "--calldata-lengths", "64"],
    );
}

// Each code stores a length at `0x80` and writes to the free memory pointer behind its data. The
// ranges of the length and of the rounded pointer show that the write keeps the length, so the
// check needs no answer from the solver.
#[cfg(unix)]
#[forgetest]
fn equivalence_bounds_free_memory_pointers(prj: _, cmd: _) {
    let solver = prj.root().join("unknown-solver");
    std::fs::write(&solver, "#!/bin/sh\ncat >/dev/null\nprintf 'unknown\\n'\n").unwrap();
    std::fs::set_permissions(&solver, std::fs::Permissions::from_mode(0o755)).unwrap();
    prj.update_config(|config| {
        config.symbolic.solver_command = Some(solver.display().to_string());
    });

    let mask = format!("{}e0", "ff".repeat(31));
    for code in [
        // `length = sload(0) >> 1` and `pointer = 0xa0 + (((length + 31) >> 5) << 5)`.
        "5f5460011c8060805280601f0160051c60051b60a001",
        // `length` is the size of returned data and `pointer = 0x80 + ((length + 63) & ~31)`.
        &format!("5f5f5f5f6412345678905afa503d8060805280603f017f{mask}16608001"),
    ] {
        // `mstore(pointer, 32)`, then `return mload(0x80) == length` or `return 1`.
        let [code_a, code_b] = ["608051145f5260205ff3", "5060015f5260205ff3"]
            .map(|end| format!("0x{code}60209052{end}"));
        assert_equivalent(&mut cmd, &code_a, &code_b, &[]);
    }
}

// The same lengths, which may wrap in the first code, with pointers that can reach the length.
#[forgetest]
fn equivalence_keeps_writes_that_reach_a_length(cmd: _) {
    for code in [
        "5f54806080528060a001",
        "5f5460011c8060805280603f16608001",
        "5f5460011c8060805280601f0160051c60051b606001",
    ] {
        let [code_a, code_b] = ["608051145f5260205ff3", "5060015f5260205ff3"]
            .map(|end| format!("0x{code}60209052{end}"));
        not_equivalent(&mut cmd, &code_a, &code_b, &[]);
    }
}
