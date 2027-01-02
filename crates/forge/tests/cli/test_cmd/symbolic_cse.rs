use super::symbolic_helpers::json_test_result;
use foundry_test_utils::forgetest_init;

// Multi-contract calls reuse a cached compositional summary via `--symbolic-cse`,
// `FOUNDRY_SYMBOLIC_CSE`, and inline `forge-config: default.symbolic.cse = true`.
#[forgetest_init]
fn symbolic_cse_multi_contract_reuses_summary(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicCseVault.t.sol",
        r#"
// SPDX-License-Identifier: UNLICENSED
pragma solidity ^0.8.20;

import "forge-std/Test.sol";

contract Vault {
    mapping(address => uint256) public balances;
    uint256 public totalDeposits;

    function deposit(address user, uint256 amount) external returns (uint256) {
        require(amount > 0 && amount <= 1e18);
        balances[user] += amount;
        totalDeposits += amount;
        return balances[user];
    }
}

contract SymbolicCseVaultTest is Test {
    Vault vault;

    function setUp() public {
        vault = new Vault();
    }

    /// forge-config: default.symbolic.storage_layout = "zero_init"
    function check_two_deposits(address u1, address u2, uint256 a1, uint256 a2) external {
        uint256 b1 = vault.deposit(u1, a1);
        uint256 b2 = vault.deposit(u2, a2);
        assertEq(vault.totalDeposits(), a1 + a2);
        if (u1 == u2) {
            assertEq(b2, a1 + a2);
        } else {
            assertEq(b1, a1);
            assertEq(b2, a2);
        }
    }

    /// forge-config: default.symbolic.cse = true
    /// forge-config: default.symbolic.storage_layout = "zero_init"
    function check_inline_config_cse(address u1, address u2, uint256 a1, uint256 a2) external {
        vault.deposit(u1, a1);
        vault.deposit(u2, a2);
        assertEq(vault.totalDeposits(), a1 + a2);
    }
}
"#,
    );

    // 1. CLI flag `--symbolic-cse`.
    let output = cmd
        .args([
            "test",
            "--symbolic",
            "--symbolic-cse",
            "--json",
            "--match-test",
            "check_two_deposits",
        ])
        .assert_success()
        .get_output()
        .stdout
        .clone();
    let result = json_test_result(&output, "check_two_deposits(address,address,uint256,uint256)");
    assert_eq!(result["status"], "Success", "{result}");
    assert_eq!(result["symbolic"]["status"], "pass", "{result}");
    let stats = &result["symbolic"]["solver"]["stats"];
    assert!(
        stats["summaries_built"].as_u64().unwrap_or(0) >= 1,
        "expected summaries_built >= 1: {stats}"
    );
    assert!(
        stats["summary_hits"].as_u64().unwrap_or(0) >= 1,
        "expected summary_hits >= 1: {stats}"
    );

    // 2. Environment variable `FOUNDRY_SYMBOLIC_CSE=true`.
    cmd.forge_fuse();
    cmd.env("FOUNDRY_SYMBOLIC_CSE", "true");
    let output = cmd
        .args(["test", "--symbolic", "--json", "--match-test", "check_two_deposits"])
        .assert_success()
        .get_output()
        .stdout
        .clone();
    let result = json_test_result(&output, "check_two_deposits(address,address,uint256,uint256)");
    assert_eq!(result["symbolic"]["status"], "pass", "{result}");
    let stats = &result["symbolic"]["solver"]["stats"];
    assert!(stats["summaries_built"].as_u64().unwrap_or(0) >= 1, "{stats}");
    assert!(stats["summary_hits"].as_u64().unwrap_or(0) >= 1, "{stats}");

    // 3. Inline `forge-config: default.symbolic.cse = true` (without CLI flag or env var).
    cmd.forge_fuse();
    let output = cmd
        .args(["test", "--symbolic", "--json", "--match-test", "check_inline_config_cse"])
        .assert_success()
        .get_output()
        .stdout
        .clone();
    let result =
        json_test_result(&output, "check_inline_config_cse(address,address,uint256,uint256)");
    assert_eq!(result["symbolic"]["status"], "pass", "{result}");
    let stats = &result["symbolic"]["solver"]["stats"];
    assert!(stats["summaries_built"].as_u64().unwrap_or(0) >= 1, "{stats}");
    assert!(stats["summary_hits"].as_u64().unwrap_or(0) >= 1, "{stats}");
}

// `DELEGATECALL` summaries mutate caller storage (not the implementation contract's storage), and
// `STATICCALL` summaries reject state-changing branches while allowing read-only calls.
#[forgetest_init]
fn symbolic_cse_delegatecall_and_staticcall(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicCseCallKinds.t.sol",
        r#"
// SPDX-License-Identifier: UNLICENSED
pragma solidity ^0.8.20;

import "forge-std/Test.sol";

contract CounterLogic {
    uint256 public count;

    function add(uint256 delta) external returns (uint256) {
        require(delta <= 1000);
        count += delta;
        return count;
    }

    function readCount() external view returns (uint256) {
        return count;
    }
}

contract CounterProxy {
    // Slot 0 matches `CounterLogic.count`.
    uint256 public count;
    CounterLogic public immutable logic;

    constructor(CounterLogic _logic) {
        logic = _logic;
    }

    function addViaDelegate(uint256 delta) external returns (uint256) {
        (bool ok, bytes memory out) =
            address(logic).delegatecall(abi.encodeCall(CounterLogic.add, (delta)));
        require(ok);
        return abi.decode(out, (uint256));
    }
}

contract SymbolicCseCallKindsTest is Test {
    CounterLogic logic;
    CounterProxy proxy;

    function setUp() public {
        logic = new CounterLogic();
        proxy = new CounterProxy(logic);
    }

    function check_delegatecall_updates_caller_storage(uint256 a, uint256 b) external {
        uint256 r1 = proxy.addViaDelegate(a);
        uint256 r2 = proxy.addViaDelegate(b);

        assertEq(r1, a);
        assertEq(r2, a + b);
        assertEq(proxy.count(), a + b);
        // Implementation contract's own storage must remain untouched.
        assertEq(logic.readCount(), 0);
    }

    function check_staticcall_rejects_state_change(uint256 delta) external {
        require(delta <= 1000);
        logic.add(7);
        (bool ok1,) = address(logic).staticcall(abi.encodeCall(CounterLogic.add, (delta)));
        (bool ok2,) = address(logic).staticcall(abi.encodeCall(CounterLogic.add, (delta)));
        assertFalse(ok1);
        assertFalse(ok2);
        assertEq(logic.readCount(), 7);
    }
}
"#,
    );

    let output = cmd
        .args([
            "test",
            "--symbolic",
            "--symbolic-cse",
            "--json",
            "--match-contract",
            "SymbolicCseCallKindsTest",
        ])
        .assert_success()
        .get_output()
        .stdout
        .clone();

    let delegate_res =
        json_test_result(&output, "check_delegatecall_updates_caller_storage(uint256,uint256)");
    assert_eq!(delegate_res["symbolic"]["status"], "pass", "{delegate_res}");
    let delegate_stats = &delegate_res["symbolic"]["solver"]["stats"];
    assert!(delegate_stats["summaries_built"].as_u64().unwrap_or(0) >= 1, "{delegate_stats}");
    assert!(delegate_stats["summary_hits"].as_u64().unwrap_or(0) >= 1, "{delegate_stats}");

    let static_res = json_test_result(&output, "check_staticcall_rejects_state_change(uint256)");
    assert_eq!(static_res["symbolic"]["status"], "pass", "{static_res}");
    let static_stats = &static_res["symbolic"]["solver"]["stats"];
    assert!(static_stats["summaries_built"].as_u64().unwrap_or(0) >= 1, "{static_stats}");
    assert!(static_stats["summary_hits"].as_u64().unwrap_or(0) >= 1, "{static_stats}");
}

// A callee with both a reverting branch (after a storage write) and a succeeding branch must roll
// back storage on the reverting branch and never drop it.
#[forgetest_init]
fn symbolic_cse_revert_branch_rollback_and_soundness(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicCseRevertBranch.t.sol",
        r#"
// SPDX-License-Identifier: UNLICENSED
pragma solidity ^0.8.20;

import "forge-std/Test.sol";

contract GuardedStore {
    uint256 public value;

    function setGuarded(uint256 x) external returns (uint256) {
        value = 999;
        if (x > 100) {
            revert("too big");
        }
        value = x;
        return x;
    }
}

contract SymbolicCseRevertBranchTest is Test {
    GuardedStore store;

    function setUp() public {
        store = new GuardedStore();
        store.setGuarded(10);
    }

    function check_revert_rolls_back_storage(uint256 a, uint256 b) external {
        (bool ok1,) = address(store).call(abi.encodeCall(GuardedStore.setGuarded, (a)));
        if (ok1) {
            assertLe(a, 100);
            assertEq(store.value(), a);
        } else {
            assertGt(a, 100);
            assertEq(store.value(), 10);
        }

        uint256 beforeSecond = store.value();
        (bool ok2,) = address(store).call(abi.encodeCall(GuardedStore.setGuarded, (b)));
        if (ok2) {
            assertLe(b, 100);
            assertEq(store.value(), b);
        } else {
            assertGt(b, 100);
            assertEq(store.value(), beforeSecond);
        }
    }

    // Negative test: assuming the call always succeeds must fail with a replay-confirmed witness.
    function check_revert_branch_not_dropped(uint256 x) external {
        (bool ok,) = address(store).call(abi.encodeCall(GuardedStore.setGuarded, (x)));
        assertTrue(ok);
    }
}
"#,
    );

    let output = cmd
        .args([
            "test",
            "--symbolic",
            "--symbolic-cse",
            "--json",
            "--match-test",
            "check_revert_rolls_back_storage",
        ])
        .assert_success()
        .get_output()
        .stdout
        .clone();
    let pass_res = json_test_result(&output, "check_revert_rolls_back_storage(uint256,uint256)");
    assert_eq!(pass_res["symbolic"]["status"], "pass", "{pass_res}");
    assert!(
        pass_res["symbolic"]["solver"]["stats"]["summary_hits"].as_u64().unwrap_or(0) >= 1,
        "{pass_res}"
    );

    cmd.forge_fuse();
    let output = cmd
        .args([
            "test",
            "--symbolic",
            "--symbolic-cse",
            "--json",
            "--match-test",
            "check_revert_branch_not_dropped",
        ])
        .assert_failure()
        .get_output()
        .stdout
        .clone();
    let fail_res = json_test_result(&output, "check_revert_branch_not_dropped(uint256)");
    assert_eq!(fail_res["symbolic"]["status"], "fail_counterexample", "{fail_res}");
    assert_eq!(fail_res["symbolic"]["replay"]["status"], "confirmed", "{fail_res}");
}

// Write-after-read and read-after-write aliasing between caller slot `k1` and summarized callee
// slot `k2` must be exact: no false `PASS` when `k1` and `k2` can alias.
#[forgetest_init]
fn symbolic_cse_storage_aliasing_soundness(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicCseAliasing.t.sol",
        r#"
// SPDX-License-Identifier: UNLICENSED
pragma solidity ^0.8.20;

import "forge-std/Test.sol";

contract SlotMutator {
    function readAndIncrement(uint256 slot) external returns (uint256 oldVal) {
        assembly {
            oldVal := sload(slot)
            sstore(slot, add(oldVal, 1))
        }
    }
}

contract SymbolicCseAliasingTest is Test {
    SlotMutator mutator;

    function setUp() public {
        mutator = new SlotMutator();
    }

    function _delegateMutate(uint256 slot) internal returns (uint256) {
        (bool ok, bytes memory out) =
            address(mutator).delegatecall(abi.encodeCall(SlotMutator.readAndIncrement, (slot)));
        require(ok);
        return abi.decode(out, (uint256));
    }

    /// forge-config: default.symbolic.storage_layout = "zero_init"
    function check_aliasing_relations_hold(uint256 k1, uint256 k2) external {
        // Keep slots above slot 0 (which holds `mutator`).
        require(k1 >= 100 && k2 >= 100);
        assembly {
            sstore(k1, 42)
        }
        uint256 observed1 = _delegateMutate(k2);
        uint256 observed2 = _delegateMutate(k2);
        uint256 afterK1;
        assembly {
            afterK1 := sload(k1)
        }
        if (k1 == k2) {
            assertEq(observed1, 42);
            assertEq(observed2, 43);
            assertEq(afterK1, 44);
        } else {
            assertEq(observed1, 0);
            assertEq(observed2, 1);
            assertEq(afterK1, 42);
        }
    }

    // Negative soundness test: assuming `k1` and `k2` do not alias must produce a confirmed
    // counterexample where `k1 == k2`.
    /// forge-config: default.symbolic.storage_layout = "zero_init"
    function check_aliasing_not_missed(uint256 k1, uint256 k2) external {
        require(k1 >= 100 && k2 >= 100);
        assembly {
            sstore(k1, 42)
        }
        uint256 observed = _delegateMutate(k2);
        assertTrue(observed != 42);
    }
}
"#,
    );

    let output = cmd
        .args([
            "test",
            "--symbolic",
            "--symbolic-cse",
            "--json",
            "--match-test",
            "check_aliasing_relations_hold",
        ])
        .assert_success()
        .get_output()
        .stdout
        .clone();
    let pass_res = json_test_result(&output, "check_aliasing_relations_hold(uint256,uint256)");
    assert_eq!(pass_res["symbolic"]["status"], "pass", "{pass_res}");
    assert!(
        pass_res["symbolic"]["solver"]["stats"]["summary_hits"].as_u64().unwrap_or(0) >= 1,
        "{pass_res}"
    );

    cmd.forge_fuse();
    let output = cmd
        .args([
            "test",
            "--symbolic",
            "--symbolic-cse",
            "--json",
            "--match-test",
            "check_aliasing_not_missed",
        ])
        .assert_failure()
        .get_output()
        .stdout
        .clone();
    let fail_res = json_test_result(&output, "check_aliasing_not_missed(uint256,uint256)");
    assert_eq!(fail_res["symbolic"]["status"], "fail_counterexample", "{fail_res}");
    assert_eq!(fail_res["symbolic"]["replay"]["status"], "confirmed", "{fail_res}");
}

// A buggy multi-contract flow executed through function summaries must produce a concrete
// counterexample that replays cleanly on revm.
#[forgetest_init]
fn symbolic_cse_buggy_multi_contract_replays_counterexample(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicCseBuggyFlow.t.sol",
        r#"
// SPDX-License-Identifier: UNLICENSED
pragma solidity ^0.8.20;

import "forge-std/Test.sol";

contract Pool {
    mapping(address => uint256) public shares;
    uint256 public totalShares;

    function mint(address to, uint256 amount) external returns (uint256) {
        require(amount > 0 && amount <= 100);
        shares[to] += amount;
        totalShares += amount;
        return shares[to];
    }
}

contract SymbolicCseBuggyFlowTest is Test {
    Pool pool;

    function setUp() public {
        pool = new Pool();
    }

    /// forge-config: default.symbolic.storage_layout = "zero_init"
    function check_buggy_cap(address u1, address u2, uint256 a1, uint256 a2) external {
        pool.mint(u1, a1);
        pool.mint(u2, a2);
        // Bug: two deposits up to 100 each can reach 200, violating `< 150`.
        assertLt(pool.totalShares(), 150);
    }
}
"#,
    );

    let output = cmd
        .args(["test", "--symbolic", "--symbolic-cse", "--json", "--match-test", "check_buggy_cap"])
        .assert_failure()
        .get_output()
        .stdout
        .clone();
    let res = json_test_result(&output, "check_buggy_cap(address,address,uint256,uint256)");
    assert_eq!(res["symbolic"]["status"], "fail_counterexample", "{res}");
    assert_eq!(res["symbolic"]["replay"]["status"], "confirmed", "{res}");
    let stats = &res["symbolic"]["solver"]["stats"];
    assert!(stats["summaries_built"].as_u64().unwrap_or(0) >= 1, "{stats}");
    assert!(stats["summary_hits"].as_u64().unwrap_or(0) >= 1, "{stats}");
}

// Bottom-up nested summaries, storage hooks, and fallback on unsummarizable callees all preserve
// exact symbolic semantics.
#[forgetest_init]
fn symbolic_cse_nested_hooks_and_fallback(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicCseAdvanced.t.sol",
        r#"
// SPDX-License-Identifier: UNLICENSED
pragma solidity ^0.8.20;

import "forge-std/Test.sol";

contract Ledger {
    uint256 public total;

    function credit(uint256 amount) external returns (uint256) {
        require(amount <= 1e12);
        total += amount;
        return total;
    }
}

contract Router {
    Ledger public immutable ledger;

    constructor(Ledger _ledger) {
        ledger = _ledger;
    }

    function forward(uint256 amount) external returns (uint256) {
        return ledger.credit(amount);
    }
}

contract FactoryCallee {
    uint256 public createdCount;

    function deployChild() external returns (address) {
        Ledger child = new Ledger();
        createdCount += 1;
        return address(child);
    }
}

contract SymbolicCseAdvancedTest is Test {
    Ledger ledger;
    Router router;
    FactoryCallee factory;
    uint256 ghostTotal;

    function setUp() public {
        ledger = new Ledger();
        router = new Router(ledger);
        factory = new FactoryCallee();
    }

    function onLedgerStore(address account, bytes32 slot, bytes32 oldVal, bytes32 newVal) external {
        require(msg.sender == address(vm));
        if (account == address(ledger) && slot == bytes32(0)) {
            ghostTotal = ghostTotal - uint256(oldVal) + uint256(newVal);
        }
    }

    function check_nested_router_summary(uint256 a, uint256 b) external {
        uint256 r1 = router.forward(a);
        uint256 r2 = router.forward(b);
        assertEq(r1, a);
        assertEq(r2, a + b);
        assertEq(ledger.total(), a + b);
    }

    function check_router_only_summary(uint256 a, uint256 b) external {
        uint256 r1 = router.forward(a);
        uint256 r2 = router.forward(b);
        assertEq(r1, a);
        assertEq(r2, a + b);
    }

    function check_storage_hook_with_cse(uint256 a, uint256 b) external {
        vm.registerSstoreHook(address(ledger), this.onLedgerStore.selector);
        ledger.credit(a);
        ledger.credit(b);
        assertEq(ghostTotal, a + b);
        assertEq(ledger.total(), ghostTotal);
    }

    function check_unsummarizable_create_falls_back() external {
        address c1 = factory.deployChild();
        address c2 = factory.deployChild();
        assertTrue(c1 != address(0) && c2 != address(0) && c1 != c2);
        assertEq(factory.createdCount(), 2);
    }
}
"#,
    );

    let output = cmd
        .args([
            "test",
            "--symbolic",
            "--symbolic-cse",
            "--json",
            "--match-contract",
            "SymbolicCseAdvancedTest",
        ])
        .assert_success()
        .get_output()
        .stdout
        .clone();

    let nested = json_test_result(&output, "check_nested_router_summary(uint256,uint256)");
    assert_eq!(nested["symbolic"]["status"], "pass", "{nested}");
    let nested_stats = &nested["symbolic"]["solver"]["stats"];
    // `Router.forward` is summarized on its second call, composing `Ledger.credit` bottom-up.
    assert!(nested_stats["summaries_built"].as_u64().unwrap_or(0) >= 2, "{nested_stats}");
    assert!(nested_stats["summary_hits"].as_u64().unwrap_or(0) >= 2, "{nested_stats}");

    // Without direct `ledger.total()`, summarizing `Router.forward` on its second call builds 2
    // summaries (`Ledger.credit` + `Router.forward`) and scores 2 hits (1 inner + 1 outer).
    let router_only = json_test_result(&output, "check_router_only_summary(uint256,uint256)");
    assert_eq!(router_only["symbolic"]["status"], "pass", "{router_only}");
    let router_stats = &router_only["symbolic"]["solver"]["stats"];
    assert_eq!(router_stats["summaries_built"].as_u64(), Some(2), "{router_stats}");
    assert_eq!(router_stats["summary_hits"].as_u64(), Some(2), "{router_stats}");

    let hooked = json_test_result(&output, "check_storage_hook_with_cse(uint256,uint256)");
    assert_eq!(hooked["symbolic"]["status"], "pass", "{hooked}");
    // Hooked callees fall back to inline execution so storage-hook mutations, reverts, and
    // mapping provenance chains run faithfully.
    assert_eq!(
        hooked["symbolic"]["solver"]["stats"]["summary_hits"].as_u64().unwrap_or(0),
        0,
        "{hooked}"
    );

    let fallback = json_test_result(&output, "check_unsummarizable_create_falls_back()");
    assert_eq!(fallback["symbolic"]["status"], "pass", "{fallback}");
}

// Cached summaries must fall back to inline execution whenever a callee or any transitive
// dependency has an active `vm.mockCall` or `vm.expectCall`.
#[forgetest_init]
fn symbolic_cse_respects_nested_mock_call_and_expect_call(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicCseNestedMocks.t.sol",
        r#"
// SPDX-License-Identifier: UNLICENSED
pragma solidity ^0.8.20;

import "forge-std/Test.sol";

contract MockedLedger {
    uint256 public total;

    function credit(uint256 amount) external returns (uint256) {
        require(amount <= 1e12);
        total += amount;
        return total;
    }
}

contract MockedRouter {
    MockedLedger public immutable ledger;

    constructor(MockedLedger _ledger) {
        ledger = _ledger;
    }

    function forward(uint256 amount) external returns (uint256) {
        return ledger.credit(amount);
    }
}

contract SymbolicCseNestedMocks is Test {
    MockedLedger ledger;
    MockedRouter router;

    function setUp() public {
        ledger = new MockedLedger();
        router = new MockedRouter(ledger);
    }

    function check_nested_mock_call_after_router_summary(uint256 a, uint256 b) external {
        // Two calls warm the summary cache for `Router.forward` (and `Ledger.credit`).
        uint256 r0 = router.forward(0);
        uint256 r1 = router.forward(a);
        assertEq(r0, 0);
        assertEq(r1, a);

        // Mock the transitive dependency `ledger.credit`; the next `router.forward` must fall
        // back to inline execution so the mock takes effect.
        vm.mockCall(
            address(ledger),
            abi.encodeWithSelector(MockedLedger.credit.selector),
            abi.encode(uint256(777))
        );
        uint256 r2 = router.forward(b);
        assertEq(r2, 777);
    }

    function check_nested_expect_call_after_router_summary(uint256 a, uint256 b) external {
        uint256 r0 = router.forward(0);
        uint256 r1 = router.forward(a);
        assertEq(r0, 0);
        assertEq(r1, a);

        vm.expectCall(address(ledger), abi.encodeCall(MockedLedger.credit, (b)));
        uint256 r2 = router.forward(b);
        assertEq(r2, a + b);
    }

    function check_nested_unmet_expect_call_after_router_summary(uint256 a, uint256 b) external {
        require(b < 1e12);
        uint256 r0 = router.forward(0);
        uint256 r1 = router.forward(a);
        assertEq(r0, 0);
        assertEq(r1, a);

        vm.expectCall(address(ledger), abi.encodeCall(MockedLedger.credit, (b + 1)));
        router.forward(b);
    }
}
"#,
    );

    let pass_out = cmd
        .forge_fuse()
        .args([
            "test",
            "--symbolic",
            "--symbolic-cse",
            "--json",
            "--match-test",
            "^check_nested_(mock_call|expect_call)_after_router_summary\\(",
        ])
        .assert_success()
        .get_output()
        .stdout
        .clone();
    let mock_res =
        json_test_result(&pass_out, "check_nested_mock_call_after_router_summary(uint256,uint256)");
    assert_eq!(mock_res["symbolic"]["status"], "pass", "{mock_res}");
    let expect_res = json_test_result(
        &pass_out,
        "check_nested_expect_call_after_router_summary(uint256,uint256)",
    );
    assert_eq!(expect_res["symbolic"]["status"], "pass", "{expect_res}");

    let fail_out = cmd
        .forge_fuse()
        .args([
            "test",
            "--symbolic",
            "--symbolic-cse",
            "--json",
            "--match-test",
            "^check_nested_unmet_expect_call_after_router_summary\\(",
        ])
        .assert_failure()
        .get_output()
        .stdout
        .clone();
    let unmet = json_test_result(
        &fail_out,
        "check_nested_unmet_expect_call_after_router_summary(uint256,uint256)",
    );
    assert_eq!(unmet["symbolic"]["status"], "fail_counterexample", "{unmet}");
    assert_eq!(unmet["symbolic"]["replay"]["status"], "confirmed", "{unmet}");
}

// Lazy 2nd-call extraction avoids wasting summary-building work on single-call entrypoints while
// still summarizing repeated calls, and `--symbolic-timeout` bounds wall-clock CSE runs.
#[forgetest_init]
fn symbolic_cse_lazy_second_call_and_timeout_enforcement(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicCseLazyAndTimeout.t.sol",
        r#"
// SPDX-License-Identifier: UNLICENSED
pragma solidity ^0.8.20;

import "forge-std/Test.sol";

contract AccumulatorCallee {
    uint256 public total;

    function add(uint256 x) external returns (uint256) {
        require(x <= 1e12);
        total += x;
        return total;
    }

    function branchy(uint256 x) external pure returns (uint256 acc) {
        for (uint256 i = 0; i < 16; i++) {
            if (((x >> i) & 1) != 0) {
                acc += (x * (i + 3)) / (i + 2);
            } else {
                acc ^= (x + i);
            }
        }
    }
}

contract SymbolicCseLazyAndTimeoutTest is Test {
    AccumulatorCallee callee;

    function setUp() public {
        callee = new AccumulatorCallee();
    }

    function check_single_call_skips_summary(uint256 a) external {
        uint256 r = callee.add(a);
        assertEq(r, a);
    }

    function check_three_calls_build_once_hit_twice(uint256 a, uint256 b, uint256 c) external {
        uint256 r1 = callee.add(a);
        uint256 r2 = callee.add(b);
        uint256 r3 = callee.add(c);
        assertEq(r1, a);
        assertEq(r2, a + b);
        assertEq(r3, a + b + c);
    }

    /// forge-config: default.symbolic.max_paths = 65536
    /// forge-config: default.symbolic.max_solver_queries = 100000
    function check_cse_respects_timeout(uint256 a, uint256 b) external view {
        uint256 r1 = callee.branchy(a);
        uint256 r2 = callee.branchy(b);
        assert(r1 == r2 || r1 != r2);
    }
}
"#,
    );

    let pass_out = cmd
        .forge_fuse()
        .args([
            "test",
            "--symbolic",
            "--symbolic-cse",
            "--json",
            "--match-test",
            "^check_(single_call_skips_summary|three_calls_build_once_hit_twice)\\(",
        ])
        .assert_success()
        .get_output()
        .stdout
        .clone();

    let single = json_test_result(&pass_out, "check_single_call_skips_summary(uint256)");
    assert_eq!(single["symbolic"]["status"], "pass", "{single}");
    assert_eq!(single["symbolic"]["solver"]["stats"]["summaries_built"].as_u64().unwrap_or(0), 0);
    assert_eq!(single["symbolic"]["solver"]["stats"]["summary_hits"].as_u64().unwrap_or(0), 0);

    let three = json_test_result(
        &pass_out,
        "check_three_calls_build_once_hit_twice(uint256,uint256,uint256)",
    );
    assert_eq!(three["symbolic"]["status"], "pass", "{three}");
    assert_eq!(three["symbolic"]["solver"]["stats"]["summaries_built"].as_u64(), Some(1));
    assert_eq!(three["symbolic"]["solver"]["stats"]["summary_hits"].as_u64(), Some(2));

    let started = std::time::Instant::now();
    let timeout_out = cmd
        .forge_fuse()
        .args([
            "test",
            "--symbolic",
            "--symbolic-cse",
            "--symbolic-timeout",
            "2",
            "--json",
            "--match-test",
            "^check_cse_respects_timeout\\(",
        ])
        .execute();
    let elapsed = started.elapsed();
    let timeout_res =
        json_test_result(&timeout_out.stdout, "check_cse_respects_timeout(uint256,uint256)");
    assert!(
        timeout_res["symbolic"]["status"] == "pass"
            || (timeout_res["symbolic"]["status"] == "incomplete"
                && timeout_res["symbolic"]["incomplete"]["kind"] == "timeout"),
        "expected pass or clean timeout, got: {timeout_res}"
    );
    assert!(
        elapsed < std::time::Duration::from_secs(20),
        "expected `--symbolic-cse --symbolic-timeout 2` to finish promptly, took {elapsed:?}"
    );
}

// Nested bottom-up summaries must keep pre-state transient storage (`TLOAD`) isolated across
// distinct contracts so an outer summary calling an inner summarized callee never conflates
// `outer`'s transient slot 0 with `inner`'s transient slot 0.
#[forgetest_init]
fn symbolic_cse_nested_transient_storage_stays_isolated_across_accounts(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicCseNestedTransient.t.sol",
        r#"
// SPDX-License-Identifier: UNLICENSED
pragma solidity ^0.8.24;

import "forge-std/Test.sol";

contract InnerTransient {
    function setT0(uint256 v) external {
        assembly {
            tstore(0, v)
        }
    }

    function getT0() external view returns (uint256 v) {
        assembly {
            v := tload(0)
        }
    }
}

contract OuterTransient {
    InnerTransient public immutable inner;

    constructor(InnerTransient _inner) {
        inner = _inner;
    }

    function setT0(uint256 v) external {
        assembly {
            tstore(0, v)
        }
    }

    function diffT0() external view returns (uint256) {
        uint256 ownVal;
        assembly {
            ownVal := tload(0)
        }
        uint256 innerVal = inner.getT0();
        return ownVal ^ innerVal;
    }
}

contract TransientDriver {
    OuterTransient public immutable outer;
    InnerTransient public immutable inner;

    constructor(OuterTransient _outer, InnerTransient _inner) {
        outer = _outer;
        inner = _inner;
    }

    function run(uint256 a, uint256 b) external returns (uint256 d1, uint256 d2) {
        outer.setT0(a);
        inner.setT0(b);
        d1 = outer.diffT0();
        d2 = outer.diffT0();
    }
}

contract SymbolicCseNestedTransientTest is Test {
    TransientDriver driver;

    function setUp() public {
        InnerTransient inner = new InnerTransient();
        OuterTransient outer = new OuterTransient(inner);
        driver = new TransientDriver(outer, inner);
    }

    function check_nested_transient_distinct_accounts(uint256 a, uint256 b) external {
        // Warm up both summaries in a single transaction so `outer.diffT0()` instantiates a
        // bottom-up summary over `inner.getT0()` and its own `TLOAD(0)`.
        (uint256 d1, uint256 d2) = driver.run(a, b);
        assertEq(d1, d2);
        // Must NOT be falsely proven Safe: `outer` holds `a` and `inner` holds `b`.
        assertEq(d2, 0);
    }
}
"#,
    );

    let out = cmd
        .forge_fuse()
        .args([
            "test",
            "--symbolic",
            "--symbolic-unbounded",
            "--symbolic-cse",
            "--json",
            "--match-contract",
            "SymbolicCseNestedTransientTest$",
        ])
        .assert_failure()
        .get_output()
        .stdout
        .clone();
    let res = json_test_result(&out, "check_nested_transient_distinct_accounts(uint256,uint256)");
    assert_eq!(res["symbolic"]["status"], "fail_counterexample", "{res}");
    assert_eq!(res["symbolic"]["replay"]["status"], "confirmed", "{res}");
}

// CSE summary instantiation must observe `vm.prank(sender, origin)` / `vm.startPrank(sender,
// origin)` overrides via `child.origin()` rather than substituting the unpranked `origin_word`.
#[forgetest_init]
fn symbolic_cse_respects_prank_origin_override(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicCsePrankOrigin.t.sol",
        r#"
// SPDX-License-Identifier: UNLICENSED
pragma solidity ^0.8.20;

import "forge-std/Test.sol";

contract OriginCallee {
    function isBeefOrigin() external view returns (bool) {
        return tx.origin == address(0xBEEF);
    }

    function readOrigin() external view returns (address) {
        return tx.origin;
    }
}

contract SymbolicCsePrankOriginTest is Test {
    OriginCallee callee;

    function setUp() public {
        callee = new OriginCallee();
    }

    function check_prank_origin_override_caught(address caller) external {
        vm.assume(caller != address(0));
        // Warm up the summary on the first two calls so the pranked third call hits the cache.
        assertFalse(callee.isBeefOrigin());
        assertFalse(callee.isBeefOrigin());
        vm.prank(caller, address(0xBEEF));
        assertFalse(callee.isBeefOrigin());
    }

    function check_prank_origin_override_observed(address caller) external {
        vm.assume(caller != address(0));
        address orig = tx.origin;
        assertEq(callee.readOrigin(), orig);
        assertEq(callee.readOrigin(), orig);
        vm.prank(caller, address(0xBEEF));
        assertEq(callee.readOrigin(), address(0xBEEF));
    }
}
"#,
    );

    let fail_out = cmd
        .forge_fuse()
        .args([
            "test",
            "--symbolic",
            "--symbolic-unbounded",
            "--symbolic-cse",
            "--json",
            "--match-test",
            "^check_prank_origin_override_caught\\(",
        ])
        .assert_failure()
        .get_output()
        .stdout
        .clone();
    let fail = json_test_result(&fail_out, "check_prank_origin_override_caught(address)");
    assert_eq!(fail["symbolic"]["status"], "fail_counterexample", "{fail}");
    assert_eq!(fail["symbolic"]["replay"]["status"], "confirmed", "{fail}");
    assert!(
        fail["symbolic"]["solver"]["stats"]["summary_hits"].as_u64().unwrap_or(0) >= 2,
        "expected summary cache hits including pranked call: {fail}"
    );

    let pass_out = cmd
        .forge_fuse()
        .args([
            "test",
            "--symbolic",
            "--symbolic-unbounded",
            "--symbolic-cse",
            "--json",
            "--match-test",
            "^check_prank_origin_override_observed\\(",
        ])
        .assert_success()
        .get_output()
        .stdout
        .clone();
    let pass = json_test_result(&pass_out, "check_prank_origin_override_observed(address)");
    assert_eq!(pass["symbolic"]["status"], "pass", "{pass}");
    assert!(
        pass["symbolic"]["solver"]["stats"]["summary_hits"].as_u64().unwrap_or(0) >= 2,
        "expected summary cache hits including pranked call: {pass}"
    );
}

// Summarized `TLOAD` reads must record folded transient-slot accesses and defer missed aliases so
// a symbolic `tstore(keccak256(x, 0), v)` followed by a summarized folded-constant `tload(...)`
// never falsely proves safe.
#[forgetest_init]
fn symbolic_cse_folded_transient_slot_aliasing(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicCseFoldedTransient.t.sol",
        r#"
// SPDX-License-Identifier: UNLICENSED
pragma solidity ^0.8.24;

contract FoldedTransientTarget {
    // Compile-time folded `keccak256(abi.encode(uint256(5), uint256(0)))` without spelling the
    // 256-bit hash literal directly in source, matching solc's optimizer folding a mapping slot.
    uint256 constant KEY = 5;
    bytes32 constant SPELLED_SLOT = bytes32(
        uint256(0x2b232c97452f0950c94e2539fdc7e69d * 2 ** 128 + 0x21166113cf7a9bcb99b220a3fe5d720a)
    );
    bytes32 constant UNKNOWN_SLOT = bytes32(
        uint256(0x11112222333344445555666677778888 * 2 ** 128 + 0x9999aaaabbbbccccddddeeeeffff1234)
    );

    function w(uint256 x, uint256 v) external {
        assembly {
            mstore(0, x)
            mstore(32, 0)
            tstore(keccak256(0, 64), v)
        }
    }

    function rSpelled() external view returns (uint256 v) {
        bytes32 slot = SPELLED_SLOT;
        assembly {
            v := tload(slot)
        }
    }

    function rUnknown() external view returns (uint256 v) {
        bytes32 slot = UNKNOWN_SLOT;
        assembly {
            v := tload(slot)
        }
    }
}

contract FoldedTransientDriver {
    FoldedTransientTarget public immutable warmup;
    FoldedTransientTarget public immutable target;

    constructor(FoldedTransientTarget _warmup, FoldedTransientTarget _target) {
        warmup = _warmup;
        target = _target;
    }

    function runSpelled(uint256 x, uint256 v) external returns (uint256) {
        // Warm and build the summary on `warmup` so `target.rSpelled()` hits the cache directly
        // without ever running inline on `target`, all within one transaction.
        require(warmup.rSpelled() == 0);
        require(warmup.rSpelled() == 0);
        target.w(x, v);
        return target.rSpelled();
    }

    function runUnknown(uint256 x, uint256 v) external returns (uint256) {
        // Warm and build the summary on `warmup` so `target.rUnknown()` hits the cache directly
        // without ever running inline on `target`, all within one transaction.
        require(warmup.rUnknown() == 0);
        require(warmup.rUnknown() == 0);
        target.w(x, v);
        return target.rUnknown();
    }
}

contract SymbolicCseFoldedTransientTest {
    FoldedTransientDriver driver;

    function setUp() public {
        FoldedTransientTarget warmup = new FoldedTransientTarget();
        FoldedTransientTarget target = new FoldedTransientTarget();
        driver = new FoldedTransientDriver(warmup, target);
    }

    function check_folded_transient_spelled_key(uint256 x, uint256 v) external {
        assert(driver.runSpelled(x, v) == 0);
    }

    function check_folded_transient_unknown_key(uint256 x, uint256 v) external {
        assert(driver.runUnknown(x, v) == 0);
    }
}
"#,
    );

    let out = cmd
        .forge_fuse()
        .args([
            "test",
            "--symbolic",
            "--symbolic-unbounded",
            "--symbolic-cse",
            "--json",
            "--match-contract",
            "SymbolicCseFoldedTransientTest$",
        ])
        .assert_failure()
        .get_output()
        .stdout
        .clone();

    let spelled = json_test_result(&out, "check_folded_transient_spelled_key(uint256,uint256)");
    assert_eq!(spelled["symbolic"]["status"], "fail_counterexample", "{spelled}");
    assert_eq!(spelled["symbolic"]["replay"]["status"], "confirmed", "{spelled}");
    assert!(
        spelled["symbolic"]["solver"]["stats"]["summary_hits"].as_u64().unwrap_or(0) >= 2,
        "expected summary cache hit on target.rSpelled(): {spelled}"
    );

    let unknown = json_test_result(&out, "check_folded_transient_unknown_key(uint256,uint256)");
    assert_eq!(unknown["symbolic"]["status"], "incomplete", "{unknown}");
    assert_eq!(
        unknown["symbolic"]["incomplete"]["reason"],
        "unsupported symbolic execution feature: folded mapping slot with an unknown key",
        "{unknown}"
    );
    assert!(
        unknown["symbolic"]["solver"]["stats"]["summary_hits"].as_u64().unwrap_or(0) >= 2,
        "expected summary cache hit on target.rUnknown(): {unknown}"
    );
}

// Summarized callees must fall back to inline execution when a storage hook is registered on the
// target, so a reverting `registerSstoreHook` callback rolls back the call instead of falsely
// committing the write or passing.
#[forgetest_init]
fn symbolic_cse_reverting_storage_hook_falls_back_soundly(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicCseStorageHook.t.sol",
        r#"
// SPDX-License-Identifier: UNLICENSED
pragma solidity ^0.8.20;

interface StorageHookVm {
    function registerSstoreHook(address target, bytes4 callback) external;
}

contract HookedCounter {
    uint256 public value;

    function set(uint256 v) external returns (uint256) {
        value = v;
        return value;
    }
}

contract RevertingStoreHook {
    StorageHookVm constant hookVm =
        StorageHookVm(address(uint160(uint256(keccak256("hevm cheat code")))));

    function install(address target) external {
        hookVm.registerSstoreHook(target, RevertingStoreHook.onStore.selector);
    }

    function onStore(address, bytes32, bytes32, bytes32 newValue) external pure {
        require(uint256(newValue) != 42, "forbidden value");
    }
}

contract SymbolicCseStorageHookTest {
    HookedCounter counter;
    RevertingStoreHook hook;

    function setUp() public {
        counter = new HookedCounter();
        hook = new RevertingStoreHook();
    }

    function check_reverting_hook_after_summary_warmup(uint256 a, uint256 b) external {
        // Warm up the summary cache on two unhooked calls.
        counter.set(a);
        counter.set(a);

        // Install the reverting storage hook; the next call must fall back to inline execution
        // and revert when `b == 42`, rather than falsely returning success.
        hook.install(address(counter));
        (bool ok,) = address(counter).call(abi.encodeCall(HookedCounter.set, (b)));
        assert(ok);
    }
}
"#,
    );

    let out = cmd
        .forge_fuse()
        .args([
            "test",
            "--symbolic",
            "--symbolic-unbounded",
            "--symbolic-cse",
            "--json",
            "--match-contract",
            "SymbolicCseStorageHookTest$",
        ])
        .assert_failure()
        .get_output()
        .stdout
        .clone();
    let res = json_test_result(&out, "check_reverting_hook_after_summary_warmup(uint256,uint256)");
    assert_eq!(res["symbolic"]["status"], "fail_counterexample", "{res}");
    assert_eq!(res["symbolic"]["replay"]["status"], "confirmed", "{res}");
}

// Whether a `vm.recordLogs` filter accepts a summarized log may depend on a symbolic topic, so
// summaries that emit logs must fall back to inline execution, which forks on it.
#[forgetest_init]
fn symbolic_cse_record_logs_filter_falls_back(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicCseRecordLogsFilter.t.sol",
        r#"
// SPDX-License-Identifier: UNLICENSED
pragma solidity ^0.8.20;

interface RecordLogsVm {
    struct Log {
        bytes32[] topics;
        bytes data;
        address emitter;
    }

    function recordLogs(address[] calldata emitters, bytes32[] calldata selectors) external;
    function getRecordedLogs() external returns (Log[] memory);
}

contract AnonymousEmitter {
    event Anonymous(bytes32 indexed topic) anonymous;

    function log(bytes32 topic) external {
        emit Anonymous(topic);
    }
}

contract SymbolicCseRecordLogsFilterTest {
    RecordLogsVm constant logsVm =
        RecordLogsVm(address(uint160(uint256(keccak256("hevm cheat code")))));
    bytes32 constant SELECTED = keccak256("selected");

    AnonymousEmitter emitter;

    function setUp() public {
        emitter = new AnonymousEmitter();
    }

    function check_symbolic_topics(bytes32 a, bytes32 b) external {
        // Warm up the summary cache on two unfiltered calls.
        emitter.log(a);
        emitter.log(a);

        bytes32[] memory selectors = new bytes32[](1);
        selectors[0] = SELECTED;
        logsVm.recordLogs(new address[](0), selectors);
        emitter.log(a);
        emitter.log(b);
        uint256 expected = (a == SELECTED ? 1 : 0) + (b == SELECTED ? 1 : 0);
        assert(logsVm.getRecordedLogs().length == expected);
    }
}
"#,
    );

    let out = cmd
        .forge_fuse()
        .args([
            "test",
            "--symbolic",
            "--symbolic-unbounded",
            "--symbolic-cse",
            "--json",
            "--match-contract",
            "SymbolicCseRecordLogsFilterTest$",
        ])
        .assert_success()
        .get_output()
        .stdout
        .clone();
    let res = json_test_result(&out, "check_symbolic_topics(bytes32,bytes32)");
    assert_eq!(res["symbolic"]["status"], "pass", "{res}");
    assert!(
        res["symbolic"]["solver"]["stats"]["summary_hits"].as_u64().unwrap_or(0) >= 1,
        "expected a summary cache hit on the unfiltered calls: {res}"
    );
}
