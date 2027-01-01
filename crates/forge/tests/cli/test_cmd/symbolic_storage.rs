use alloy_primitives::{Address, B256, U256, bytes};
use anvil::{NodeConfig, spawn};
use foundry_compilers::artifacts::EvmVersion;
use foundry_config::{CompilationRestrictions, SettingsOverrides};
use foundry_test_utils::{
    TestCommand, TestProject, forgetest_init,
    snapbox::IntoData,
    str,
    util::{OTHER_SOLC_VERSION, OutputExt},
};

use super::symbolic_helpers::{
    assert_symbolic, assert_symbolic_engine, assert_symbolic_witness, json_test_result,
    read_artifact_ref, symbolic_contract, symbolic_contract_json, symbolic_test_json,
};

/// Legacy unsupported-feature messages that storage symbolic execution no longer reports.
const UNSUPPORTED: [&str; 6] = [
    "symbolic SHA3",
    "symbolic SSTORE key",
    "symbolic SLOAD key",
    "symbolic vm.store slot",
    "symbolic vm.load slot",
    "symbolic Halmos compatibility cheatcode",
];

/// A `FoldedStore` whose `readFive` reads a slot the optimizer folds, after `five()` is in scope.
const FOLDED_STORE: &str = r#"
contract FoldedStore {
    mapping(uint256 => uint256) public values;

    function set(uint256 key, uint256 value) external {
        values[key] = value;
    }

    function readFive() external view returns (uint256) {
        return values[five()];
    }
}
"#;

const FIVE: &str = r#"
function five() pure returns (uint256) {
    return 5;
}
"#;

/// Asserts that none of the [`UNSUPPORTED`] messages appear in `stdout`.
fn assert_absent(stdout: &str) {
    for reason in UNSUPPORTED {
        assert!(!stdout.contains(reason), "{stdout}");
    }
}

/// Asserts that each of `signatures` in the `contract` suite fails with a counterexample whose
/// replay confirmed it.
fn assert_confirmed_counterexamples(cmd: &mut TestCommand, contract: &str, signatures: &[&str]) {
    let output = cmd
        .forge_fuse()
        .args(symbolic_contract_json(contract))
        .assert_failure()
        .get_output()
        .stdout
        .clone();
    for signature in signatures {
        let result = json_test_result(&output, signature);
        assert_eq!(result["symbolic"]["status"], "fail_counterexample", "{signature}: {result}");
        assert_eq!(result["symbolic"]["replay"]["status"], "confirmed", "{signature}: {result}");
    }
}

/// Adds `src/{name}.sol`, whose `pick` branches on `count` distinct literals.
fn add_literals(prj: &TestProject, name: &str, count: u64) {
    let literals = (1..=count)
        .map(|i| format!("        if (i == {}) return {};\n", i * 7919, i * 104729))
        .collect::<String>();
    prj.add_source(
        &format!("{name}.sol"),
        &format!(
            r#"
contract {name} {{
    function pick(uint256 i) external pure returns (uint256) {{
{literals}        return 0;
    }}
}}
"#
        ),
    );
}

/// Returns a test contract `name` that writes through a symbolic key of a new `FoldedStore` and
/// expects its folded slot to stay zero.
fn folded_store_test(name: &str) -> String {
    format!(
        r#"
contract {name} {{
    FoldedStore store = new FoldedStore();

    function checkFoldedSlotAliases(uint256 key) public {{
        store.set(key, 1);
        assert(store.readFive() == 0);
    }}
}}
"#
    )
}

/// Replays each counterexample artifact saved under `cache/symbolic/{suite}`, expecting
/// `expected`, and returns how many there were.
fn replay_artifacts(
    prj: &TestProject,
    cmd: &mut TestCommand,
    suite: &str,
    expected: impl IntoData,
) -> usize {
    let expected = expected.into_data();
    let artifacts = std::fs::read_dir(prj.root().join("cache/symbolic").join(suite))
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .collect::<Vec<_>>();
    for artifact in &artifacts {
        assert_symbolic_witness(cmd.forge_fuse().args([
            "test",
            "--replay-symbolic-artifact",
            artifact.to_str().unwrap(),
        ]))
        .failure()
        .stdout_eq(expected.clone());
    }
    artifacts.len()
}

#[forgetest_init]
fn symbolic_mapping_array_and_slot_storage_round_trips(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicMappingStorage.t.sol",
        r#"
contract SymbolicMappingStorage {
    mapping(address => uint256) values;

    function checkMapping(address who, uint256 value) public {
        values[who] = value;
        if (values[who] == 7) {
            assert(false);
        }
    }
}
"#,
    );
    prj.add_test(
        "SymbolicNestedMappingStorage.t.sol",
        r#"
contract SymbolicNestedMappingStorage {
    mapping(address => mapping(address => uint256)) allowances;

    function checkNestedMapping(address owner, address spender, uint256 value) public {
        allowances[owner][spender] = value;
        assert(allowances[owner][spender] == value);
    }
}
"#,
    );
    prj.add_test(
        "SymbolicVmStoreLoadSlot.t.sol",
        r#"
import "forge-std/Test.sol";

contract SymbolicVmStoreLoadSlot is Test {
    function checkStoreLoad(bytes32 slot, bytes32 value) public {
        vm.store(address(this), slot, value);
        assert(vm.load(address(this), slot) == value);
    }
}
"#,
    );
    prj.add_test(
        "SymbolicMappingDynamicArrayStorage.t.sol",
        r#"
import "forge-std/Test.sol";

contract SymbolicMappingDynamicArrayStorage is Test {
    mapping(address => uint256[]) values;

    function checkMappingArray(address owner, uint256 index, uint256 value) public {
        values[owner].push(0);
        values[owner].push(0);
        values[owner].push(0);

        vm.assume(index < values[owner].length);
        values[owner][index] = value;
        assert(values[owner][index] == value);
    }
}
"#,
    );
    prj.add_test(
        "SymbolicErc20Storage.t.sol",
        r#"
contract SymbolicErc20Storage {
    mapping(address => uint256) balanceOf;
    mapping(address => mapping(address => uint256)) allowance;

    function checkErc20Storage(address owner, address spender, uint256 amount) public {
        balanceOf[owner] = amount;
        allowance[owner][spender] = amount;

        assert(balanceOf[owner] == amount);
        assert(allowance[owner][spender] == amount);
        assert(balanceOf[owner] == allowance[owner][spender]);
    }
}
"#,
    );
    prj.add_test(
        "SymbolicSvmStorageHelpers.t.sol",
        r#"
interface Svm {
    function enableSymbolicStorage(address target) external;
    function setArbitraryStorage(address target) external;
    function snapshotStorage(address target) external returns (uint256);
    function snapshotState() external returns (uint256);
}

contract SymbolicSvmStorageHelpers {
    address constant SVM_ADDRESS = address(0xF3993A62377BCd56AE39D773740A5390411E8BC9);

    function checkSvmStorageHelpers(bytes32 slot, bytes32 value) public {
        Svm(SVM_ADDRESS).enableSymbolicStorage(address(this));
        Svm(SVM_ADDRESS).setArbitraryStorage(address(this));
        uint256 stateSnapshot = Svm(SVM_ADDRESS).snapshotState();
        uint256 storageSnapshot = Svm(SVM_ADDRESS).snapshotStorage(address(this));

        bytes32 loaded;
        assembly {
            sstore(slot, value)
            loaded := sload(slot)
        }

        assert(loaded == value);
        assert(storageSnapshot == stateSnapshot + 1);
    }
}
"#,
    );

    let stdout = assert_symbolic_witness(cmd.args(symbolic_contract(
        "^(SymbolicMappingStorage|SymbolicNestedMappingStorage|SymbolicVmStoreLoadSlot|SymbolicMappingDynamicArrayStorage|SymbolicErc20Storage|SymbolicSvmStorageHelpers)$",
    )))
    .failure()
    .stdout_eq(
        str![[r#"
...
Ran 1 test for test/SymbolicMappingStorage.t.sol:SymbolicMappingStorage
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkMapping(address,uint256) ([METRICS])
Suite result: FAILED. 0 passed; 1 failed; 0 skipped; [ELAPSED]

Ran 1 test for test/SymbolicNestedMappingStorage.t.sol:SymbolicNestedMappingStorage
[PASS] checkNestedMapping(address,address,uint256) ([METRICS])
Suite result: ok. 1 passed; 0 failed; 0 skipped; [ELAPSED]

Ran 1 test for test/SymbolicVmStoreLoadSlot.t.sol:SymbolicVmStoreLoadSlot
[PASS] checkStoreLoad(bytes32,bytes32) ([METRICS])
Suite result: ok. 1 passed; 0 failed; 0 skipped; [ELAPSED]

Ran 1 test for test/SymbolicMappingDynamicArrayStorage.t.sol:SymbolicMappingDynamicArrayStorage
[PASS] checkMappingArray(address,uint256,uint256) ([METRICS])
Suite result: ok. 1 passed; 0 failed; 0 skipped; [ELAPSED]

Ran 1 test for test/SymbolicErc20Storage.t.sol:SymbolicErc20Storage
[PASS] checkErc20Storage(address,address,uint256) ([METRICS])
Suite result: ok. 1 passed; 0 failed; 0 skipped; [ELAPSED]

Ran 1 test for test/SymbolicSvmStorageHelpers.t.sol:SymbolicSvmStorageHelpers
[PASS] checkSvmStorageHelpers(bytes32,bytes32) ([METRICS])
Suite result: ok. 1 passed; 0 failed; 0 skipped; [ELAPSED]
...
"#]]
        .unordered(),
    )
    .get_output()
    .stdout_lossy();
    assert_absent(&stdout);
}

// Each write to a packed member replaces its old value, so a slot that a loop updates holds one
// value per member. Keeping the overwritten values made every overflow check of the loop a solver
// query that repeats all the updates before it.
#[forgetest_init]
fn symbolic_packed_updates_replace_old_values(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicPackedUpdates.t.sol",
        r#"
contract SymbolicPackedUpdates {
    struct Pool {
        uint112 reserve0;
        uint112 reserve1;
        uint32 updated;
    }

    Pool pool;

    function deposit(uint96 amount0, uint96 amount1, uint256 rounds) internal {
        for (uint256 i; i < rounds; ++i) {
            pool.reserve0 += amount0;
            pool.reserve1 += amount1;
            pool.updated = uint32(i);
        }
    }

    function checkReserves(uint96 amount0, uint96 amount1) public {
        deposit(amount0, amount1, 8);
        assert(pool.reserve0 == uint256(amount0) * 8 && pool.updated == 7);
    }

    function checkReservesDiffer(uint96 amount0, uint96 amount1) public {
        deposit(amount0, amount1, 2);
        assert(pool.reserve0 != pool.reserve1 || amount0 == 0);
    }
}
"#,
    );

    let output = cmd
        .args(symbolic_contract_json("SymbolicPackedUpdates"))
        .assert_failure()
        .get_output()
        .stdout
        .clone();
    let result = json_test_result(&output, "checkReserves(uint96,uint96)");
    assert_eq!(result["symbolic"]["status"], "pass", "{result}");
    // Only the assertion about the sum may need the solver.
    let smt_queries = result["symbolic"]["solver"]["stats"]["smt_queries"].as_u64().unwrap();
    assert!(smt_queries <= 1, "{result}");
    let result = json_test_result(&output, "checkReservesDiffer(uint96,uint96)");
    assert_eq!(result["symbolic"]["status"], "fail_counterexample", "{result}");
    assert_eq!(result["symbolic"]["replay"]["status"], "confirmed", "{result}");
}

// Packed members and `transferFrom` paths round trip through storage, and an uninitialized generic
// or arbitrary storage read is arbitrary. A short `bytes` keeps its length beside its data, so
// reading it back from storage must fold the length out of a slot whose other bytes are symbolic.
#[forgetest_init]
fn symbolic_packed_generic_and_short_bytes_storage(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicPackedStorage.t.sol",
        r#"
contract SymbolicPackedStorage {
    uint128 left;
    uint128 right;
    bool flag;
    address owner;

    function checkPacked(uint128 a, uint128 b, bool enabled, address who) public {
        left = a;
        right = b;
        flag = enabled;
        owner = who;

        assert(left == a);
        assert(right == b);
        assert(flag == enabled);
        assert(owner == who);
    }
}
"#,
    );
    prj.add_test(
        "SymbolicErc20TransferFromStorage.t.sol",
        r#"
contract SymbolicErc20TransferFromStorage {
    mapping(address => uint256) balanceOf;
    mapping(address => mapping(address => uint256)) allowance;

    function checkTransferFromStorage(
        address owner,
        address spender,
        address recipient,
        uint96 balance,
        uint96 approval,
        uint96 amount
    ) public {
        balanceOf[owner] = balance;
        allowance[owner][spender] = approval;

        uint256 beforeTotal = balanceOf[owner] + balanceOf[recipient];
        if (owner != recipient && amount <= balanceOf[owner] && amount <= allowance[owner][spender]) {
            allowance[owner][spender] -= amount;
            balanceOf[owner] -= amount;
            balanceOf[recipient] += amount;

            assert(balanceOf[owner] + balanceOf[recipient] == beforeTotal);
            assert(allowance[owner][spender] == uint256(approval) - amount);
        }
    }
}
"#,
    );
    prj.add_test(
        "SymbolicGenericStorage.t.sol",
        r#"
interface Svm {
    function setArbitraryStorage(address target) external;
}

contract SymbolicGenericStorage {
    address constant SVM_ADDRESS = address(0xF3993A62377BCd56AE39D773740A5390411E8BC9);

    mapping(address => uint256) balanceOf;

    /// forge-config: default.symbolic.storage_layout = "generic"
    function checkNativeGenericStorage(address owner) public view {
        assert(balanceOf[owner] == 0);
    }

    function checkSvmArbitraryStorage(address owner) public {
        Svm(SVM_ADDRESS).setArbitraryStorage(address(this));
        assert(balanceOf[owner] == 0);
    }
}
"#,
    );
    prj.add_test(
        "SymbolicShortBytesStorage.t.sol",
        r#"
contract Token {
    string public uri;

    function setURI(string memory value) external {
        uri = value;
    }
}

contract SymbolicShortBytesStorage {
    Token token = new Token();

    function checkUriRoundTrip(string memory value) public {
        token.setURI(value);
        bytes memory stored = bytes(token.uri());
        assert(stored.length == bytes(value).length);
        assert(stored[1] == bytes(value)[1]);
    }

    function checkUriWitness(string memory value) public {
        token.setURI(value);
        assert(bytes(token.uri())[1] != 0x42);
    }
}
"#,
    );

    let stdout = assert_symbolic_witness(cmd.args(symbolic_contract(
        "^(SymbolicPackedStorage|SymbolicErc20TransferFromStorage|SymbolicGenericStorage|SymbolicShortBytesStorage)$",
    )))
    .failure()
    .stdout_eq(
        str![[r#"
...
Ran 1 test for test/SymbolicPackedStorage.t.sol:SymbolicPackedStorage
[PASS] checkPacked(uint128,uint128,bool,address) ([METRICS])
Suite result: ok. 1 passed; 0 failed; 0 skipped; [ELAPSED]

Ran 1 test for test/SymbolicErc20TransferFromStorage.t.sol:SymbolicErc20TransferFromStorage
[PASS] checkTransferFromStorage(address,address,address,uint96,uint96,uint96) ([METRICS])
Suite result: ok. 1 passed; 0 failed; 0 skipped; [ELAPSED]

Ran 2 tests for test/SymbolicGenericStorage.t.sol:SymbolicGenericStorage
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkNativeGenericStorage(address) ([METRICS])
[FAIL: incomplete symbolic execution (Error): symbolic counterexample did not replay] checkSvmArbitraryStorage(address) ([METRICS])
Suite result: FAILED. 0 passed; 2 failed; 0 skipped; [ELAPSED]

Ran 2 tests for test/SymbolicShortBytesStorage.t.sol:SymbolicShortBytesStorage
[PASS] checkUriRoundTrip(string) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkUriWitness(string) ([METRICS])
Suite result: FAILED. 1 passed; 1 failed; 0 skipped; [ELAPSED]
...
"#]]
        .unordered(),
    )
    .get_output()
    .stdout_lossy();
    assert_absent(&stdout);
}

// Once the path fixes a symbolic key, its read uses the concrete slot, and two key terms can
// fix to one slot: the address word a getter hashes as is and the masked word of a pranked
// `msg.sender`. Both must read the same arbitrary value, also after a reverted call or
// `vm.revertToState`, also when an address alias settled in between, and so must a read made
// before the path fixed the key, while a wrong balance claim still replays as a counterexample.
// A slot that `vm.store` wrote stays explicit across the revert and no longer reads the value
// drawn before, so a claim that it does still fails, whether the value was read in the reverted
// region, tied to the key there, or read in an earlier reverted call. A value read and saved
// before the region, or read again after a reverted call tied it to the key, still holds after it.
// `vm.load` of a fixed key reads the value that a read of its constant slot drew.
#[forgetest_init]
fn symbolic_arbitrary_storage_fixed_keys_read_one_slot(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicFixedKeys.t.sol",
        r#"
interface Vm {
    function assume(bool condition) external pure;
    function load(address target, bytes32 slot) external view returns (bytes32);
    function makePersistent(address account) external;
    function prank(address sender) external;
    function revokePersistent(address account) external;
    function setArbitraryStorage(address target) external;
    function snapshotState() external returns (uint256);
    function store(address target, bytes32 slot, bytes32 value) external;
    function revertToState(uint256 id) external returns (bool);
}

contract Balances {
    mapping(address => uint256) balances;

    function sub(uint256 value) external {
        balances[msg.sender] -= value;
    }

    function balanceOf(address account) external view returns (uint256) {
        return balances[account];
    }

    function balanceOfWord(uint256 account) external view returns (uint256 value) {
        assembly {
            mstore(0, account)
            mstore(0x20, 0)
            value := sload(keccak256(0, 0x40))
        }
    }

    function readWord(uint256 key) external view returns (uint256 value) {
        assembly {
            value := sload(key)
        }
    }

    function revertWithBalance(address account) external view {
        uint256 value = balances[account];
        assembly {
            mstore(0, value)
            revert(0, 0x20)
        }
    }
}

contract SymbolicFixedKeys {
    Vm constant vm = Vm(0x7109709ECfa91a80626fF3989D68f67F5b1DD12D);
    Balances immutable balances = new Balances();

    function setUp() public {
        vm.setArbitraryStorage(address(balances));
    }

    // Fixes `account` to one of two accounts without making the word itself constant.
    function fixAccount(uint256 account) internal view {
        vm.assume(account == uint160(address(this)) || account == uint160(address(balances)));
        if (account != uint160(address(this)) && account != uint160(address(balances))) return;
    }

    function subtract(uint256 account, uint256 value) internal returns (uint256, uint256) {
        fixAccount(account);
        uint256 balance = balances.balanceOfWord(account);
        vm.assume(value != 0 && value <= balance);
        vm.prank(address(uint160(account)));
        balances.sub(value);
        return (balance, balances.balanceOfWord(account));
    }

    function checkFixedSenderKey(uint256 account, uint256 value) public {
        (uint256 before, uint256 afterSub) = subtract(account, value);
        assert(afterSub == before - value);
    }

    function checkFixedSenderKeyWrong(uint256 account, uint256 value) public {
        (uint256 before, uint256 afterSub) = subtract(account, value);
        assert(afterSub == before);
    }

    function checkFixedKeyAfterRevertedCall(uint256 account) public {
        fixAccount(account);
        uint256 seen;
        try balances.revertWithBalance(address(uint160(account))) {} catch (bytes memory data) {
            seen = abi.decode(data, (uint256));
        }
        assert(balances.balanceOfWord(account) == seen);
    }

    function checkFixedKeyAfterRevertToState(uint256 account) public {
        fixAccount(account);
        uint256 id = vm.snapshotState();
        uint256 seen = balances.balanceOf(address(uint160(account)));
        vm.revertToState(id);
        assert(balances.balanceOfWord(account) == seen);
    }

    // Reading through the alias of `other` before the snapshot and dropping it once the path
    // fixes `other` leaves as many first slot reads as the snapshot has, but not the same ones.
    /// forge-config: default.symbolic.storage_layout = "generic"
    function checkFixedKeyAfterSettledRevertToState(address other, uint256 account) public {
        vm.makePersistent(other);
        vm.revokePersistent(other);
        vm.load(other, bytes32(0));
        uint256 id = vm.snapshotState();
        if (other != address(0xCA201)) return;
        fixAccount(account);
        uint256 seen = balances.balanceOfWord(account);
        vm.revertToState(id);
        assert(balances.balanceOf(address(uint160(account))) == seen);
    }

    function readStoreRevert(uint256 key) external {
        uint256 value = balances.readWord(key);
        vm.store(address(balances), bytes32(uint256(5)), bytes32(uint256(1)));
        assembly {
            mstore(0, value)
            revert(0, 0x20)
        }
    }

    function checkFixedKeyAfterStoreInRevertedCall(uint256 key) public {
        vm.assume(key == 5);
        uint256 seen;
        try this.readStoreRevert(key) {} catch (bytes memory data) {
            seen = abi.decode(data, (uint256));
        }
        assert(seen == balances.readWord(5));
    }

    function checkGuardedStoreOtherAccount(address target, uint256 key) public {
        vm.assume(target == address(balances) || target == address(this));
        vm.store(target, bytes32(uint256(5)), bytes32(uint256(1)));
        if (target == address(balances)) return;
        vm.assume(key == 5);
        assert(balances.readWord(key) == balances.readWord(5));
    }

    function checkSameKeyAfterRevertedStore() public {
        uint256 seen;
        try this.readStoreRevert(5) {} catch (bytes memory data) {
            seen = abi.decode(data, (uint256));
        }
        vm.assume(seen != 0);
        assert(seen == balances.readWord(5));
    }

    function checkLinkedKeyAfterStoreAndRevertToState(uint256 key) public {
        vm.assume(key == 5);
        uint256 id = vm.snapshotState();
        uint256 seen = balances.readWord(5);
        balances.readWord(key);
        vm.store(address(balances), bytes32(uint256(5)), bytes32(uint256(1)));
        vm.revertToState(id);
        assert(seen == balances.readWord(key));
    }

    function readRevert(uint256 key) external view {
        uint256 value = balances.readWord(key);
        assembly {
            mstore(0, value)
            revert(0, 0x20)
        }
    }

    function checkReadInRevertedCallBeforeStore(uint256 key) public {
        vm.assume(key == 5);
        uint256 seen;
        try this.readRevert(key) {} catch (bytes memory data) {
            seen = abi.decode(data, (uint256));
        }
        uint256 id = vm.snapshotState();
        vm.store(address(balances), bytes32(uint256(5)), bytes32(uint256(1)));
        vm.revertToState(id);
        assert(seen == balances.readWord(5));
    }

    function checkSavedReadAfterLinkAndRevertToState(uint256 key) public {
        vm.assume(key == 5);
        uint256 saved = balances.readWord(5);
        uint256 id = vm.snapshotState();
        balances.readWord(key);
        vm.store(address(balances), bytes32(uint256(5)), bytes32(uint256(1)));
        vm.revertToState(id);
        assert(saved == balances.readWord(5));
    }

    function linkStoreRevert(uint256 key) external {
        balances.readWord(key);
        vm.store(address(balances), bytes32(uint256(5)), bytes32(uint256(1)));
        revert();
    }

    function checkSavedReadAfterLinkInRevertedCall(uint256 key) public {
        vm.assume(key == 5);
        uint256 saved = balances.readWord(5);
        try this.linkStoreRevert(key) {} catch {}
        assert(saved == balances.readWord(5));
    }

    function linkRevert(uint256 key) external view {
        balances.readWord(5);
        balances.readWord(key);
        revert();
    }

    function storeRevert() external {
        vm.store(address(balances), bytes32(uint256(5)), bytes32(uint256(1)));
        revert();
    }

    function checkResavedReadAfterRevertedLink(uint256 key) public {
        vm.assume(key == 5);
        try this.linkRevert(key) {} catch {}
        uint256 saved = balances.readWord(5);
        try this.storeRevert() {} catch {}
        assert(saved == balances.readWord(5));
    }

    function checkResavedKeyReadAfterRevertedLink(uint256 key) public {
        vm.assume(key == 5);
        try this.linkRevert(key) {} catch {}
        uint256 saved = balances.readWord(key);
        try this.storeRevert() {} catch {}
        assert(saved == balances.readWord(key));
    }

    function checkReadBeforeFixedKey(uint256 account) public view {
        uint256 before = balances.balanceOfWord(account);
        fixAccount(account);
        balances.balanceOf(address(this));
        balances.balanceOf(address(balances));
        assert(balances.balanceOfWord(account) == before);
    }

    function checkLoadAfterFixedKey(uint256 key) public view {
        uint256 value = balances.readWord(5);
        vm.assume(key == 5);
        if (key != 5) return;
        assert(uint256(vm.load(address(balances), bytes32(key))) == value);
    }
}
"#,
    );

    assert_symbolic_witness(cmd.args(symbolic_contract("SymbolicFixedKeys")))
        .failure()
        .stdout_eq(str![[r#"
...
Ran 16 tests for test/SymbolicFixedKeys.t.sol:SymbolicFixedKeys
[PASS] checkFixedKeyAfterRevertToState(uint256) ([METRICS])
[PASS] checkFixedKeyAfterRevertedCall(uint256) ([METRICS])
[PASS] checkFixedKeyAfterSettledRevertToState(address,uint256) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: [..]] checkFixedKeyAfterStoreInRevertedCall(uint256) ([METRICS])
[PASS] checkFixedSenderKey(uint256,uint256) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: [..]] checkFixedSenderKeyWrong(uint256,uint256) ([METRICS])
[PASS] checkGuardedStoreOtherAccount(address,uint256) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: [..]] checkLinkedKeyAfterStoreAndRevertToState(uint256) ([METRICS])
[PASS] checkLoadAfterFixedKey(uint256) ([METRICS])
[PASS] checkReadBeforeFixedKey(uint256) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: [..]] checkReadInRevertedCallBeforeStore(uint256) ([METRICS])
[PASS] checkResavedKeyReadAfterRevertedLink(uint256) ([METRICS])
[PASS] checkResavedReadAfterRevertedLink(uint256) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: [..]] checkSameKeyAfterRevertedStore() ([METRICS])
[PASS] checkSavedReadAfterLinkAndRevertToState(uint256) ([METRICS])
[PASS] checkSavedReadAfterLinkInRevertedCall(uint256) ([METRICS])
Suite result: FAILED. 11 passed; 5 failed; 0 skipped; [ELAPSED]
...
"#]]);

    // Reads of the restored state differ from the reads before it, so the counterexamples replay.
    assert_confirmed_counterexamples(
        &mut cmd,
        "SymbolicFixedKeys",
        &[
            "checkFixedKeyAfterStoreInRevertedCall(uint256)",
            "checkLinkedKeyAfterStoreAndRevertToState(uint256)",
            "checkReadInRevertedCallBeforeStore(uint256)",
            "checkSameKeyAfterRevertedStore()",
        ],
    );
}

// `vm.load` through a symbolic address reads each account only where the address denotes it,
// so it saves no value drawn in reverted code, and a reverted `vm.store` still hides that value,
// whatever the order of the load. Where the address is the account, Forge's save is not modeled,
// so that claim is incomplete rather than proven.
#[forgetest_init]
fn symbolic_load_at_symbolic_address_saves_no_slot(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicLoadSaves.t.sol",
        r#"
interface Vm {
    function assume(bool condition) external pure;
    function load(address target, bytes32 slot) external view returns (bytes32);
    function revertToState(uint256 id) external returns (bool);
    function setArbitraryStorage(address target) external;
    function snapshotState() external returns (uint256);
    function store(address target, bytes32 slot, bytes32 value) external;
}

contract Words {
    function readWord(uint256 key) external view returns (uint256 value) {
        assembly {
            value := sload(key)
        }
    }

    function readRevert(uint256 key) external view {
        assembly {
            mstore(0, sload(key))
            revert(0, 0x20)
        }
    }
}

contract SymbolicLoadSaves {
    Vm constant vm = Vm(0x7109709ECfa91a80626fF3989D68f67F5b1DD12D);
    Words immutable words = new Words();

    function setUp() public {
        vm.setArbitraryStorage(address(words));
    }

    function storeRevert() external {
        vm.store(address(words), bytes32(uint256(5)), bytes32(uint256(1)));
        revert();
    }

    function revertedRead(uint256 key) internal view returns (uint256 seen) {
        try words.readRevert(key) {} catch (bytes memory data) {
            seen = abi.decode(data, (uint256));
        }
    }

    function checkLoadBeforeRevertedStore(address t) public {
        uint256 seen = revertedRead(5);
        vm.load(t, bytes32(uint256(5)));
        try this.storeRevert() {} catch {}
        assert(seen == words.readWord(5));
    }

    function checkLoadBeforeRevertedStoreAtFixedKey(address t, uint256 key) public {
        vm.assume(key == 5);
        uint256 seen = revertedRead(key);
        vm.load(t, bytes32(uint256(5)));
        try this.storeRevert() {} catch {}
        assert(seen == words.readWord(5));
    }

    function checkLoadBeforeRevertToState(address t) public {
        uint256 seen = revertedRead(5);
        vm.load(t, bytes32(uint256(5)));
        uint256 id = vm.snapshotState();
        vm.store(address(words), bytes32(uint256(5)), bytes32(uint256(1)));
        vm.revertToState(id);
        assert(seen == words.readWord(5));
    }

    function checkLoadFirstBeforeRevertedStore(address t) public {
        vm.load(t, bytes32(uint256(5)));
        uint256 seen = revertedRead(5);
        try this.storeRevert() {} catch {}
        assert(seen == words.readWord(5));
    }

    function checkLoadOfWordsBeforeRevertedStore(address t) public {
        uint256 seen = revertedRead(5);
        vm.load(t, bytes32(uint256(5)));
        try this.storeRevert() {} catch {}
        if (t == address(words)) assert(seen == words.readWord(5));
    }

    function loadRevert(address t) external view {
        uint256 value = uint256(vm.load(t, bytes32(uint256(5))));
        assembly {
            mstore(0, value)
            revert(0, 0x20)
        }
    }

    function checkRevertedLoadOfWordsBeforeRevertedStore(address t) public {
        uint256 seen;
        try this.loadRevert(t) {} catch (bytes memory data) {
            seen = abi.decode(data, (uint256));
        }
        try this.storeRevert() {} catch {}
        if (t == address(words)) assert(seen == words.readWord(5));
    }

    function checkLoadValue(address t) public view {
        assert(uint256(vm.load(t, bytes32(uint256(5)))) != 42);
    }

    function checkNoLoad() public {
        uint256 seen = revertedRead(5);
        try this.storeRevert() {} catch {}
        assert(seen == words.readWord(5));
    }

    function checkLoadOtherSlot(address t) public {
        uint256 seen = revertedRead(5);
        vm.load(t, bytes32(uint256(6)));
        try this.storeRevert() {} catch {}
        assert(seen == words.readWord(5));
    }

    function checkLoadAfterRevertedStore(address t) public {
        uint256 seen = revertedRead(5);
        try this.storeRevert() {} catch {}
        vm.load(t, bytes32(uint256(5)));
        assert(seen == words.readWord(5));
    }
}
"#,
    );

    assert_symbolic_witness(cmd.args(symbolic_contract("SymbolicLoadSaves$")))
        .failure()
        .stdout_eq(str![[r#"
...
Ran 10 tests for test/SymbolicLoadSaves.t.sol:SymbolicLoadSaves
[FAIL: panic: assertion failed (0x01); counterexample: [..]] checkLoadAfterRevertedStore(address) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: [..]] checkLoadBeforeRevertToState(address) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: [..]] checkLoadBeforeRevertedStore(address) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: [..]] checkLoadBeforeRevertedStoreAtFixedKey(address,uint256) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: [..]] checkLoadFirstBeforeRevertedStore(address) ([METRICS])
[PASS] checkLoadOfWordsBeforeRevertedStore(address) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: [..]] checkLoadOtherSlot(address) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: [..]] checkLoadValue(address) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: [..]] checkNoLoad() ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: [..]] checkRevertedLoadOfWordsBeforeRevertedStore(address) ([METRICS])
Suite result: FAILED. 1 passed; 9 failed; 0 skipped; [ELAPSED]
...
"#]]);
}

// Forge's copy read writes a value into its source only where it draws one, so not where the slot
// was drawn before (also in reverted code or `setUp`), a write to the copy serves it, or `vm.store`
// made it explicit. A source read that draws nothing (one its own write serves, a `vm.load` of a
// written or nonzero slot, or a store hook's read) leaves a later copy read to draw and write the
// source, and a store hook's old value is not the slot's draw. Each case must behave as in Forge.
// Reads the world cannot tell apart (symbolic keys, warmth, values `setUp` drew) are incomplete.
#[forgetest_init]
fn symbolic_copy_read_saves_no_drawn_source_slot(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicCopyReads.t.sol",
        r#"
interface Vm {
    function assume(bool condition) external pure;
    function copyStorage(address from, address to) external;
    function load(address target, bytes32 slot) external view returns (bytes32);
    function registerSstoreHook(address target, bytes4 callback) external;
    function setArbitraryStorage(address target) external;
    function setArbitraryStorage(address target, bool overwrite) external;
    function store(address target, bytes32 slot, bytes32 value) external;
    function warmSlot(address target, bytes32 slot) external;
}

interface Svm {
    function enableSymbolicStorage(address target) external;
}

contract Words {
    function readWord(uint256 key) external view returns (uint256 value) {
        assembly {
            value := sload(key)
        }
    }

    function writeWord(uint256 key, uint256 value) external {
        assembly {
            sstore(key, value)
        }
    }

    function readRevert(uint256 key) external view {
        assembly {
            mstore(0, sload(key))
            revert(0, 0x20)
        }
    }
}

contract SymbolicCopyReads {
    Vm constant vm = Vm(0x7109709ECfa91a80626fF3989D68f67F5b1DD12D);
    Words immutable words = new Words();
    Words immutable copy = new Words();
    Words immutable copy2 = new Words();

    function setUp() public {
        vm.setArbitraryStorage(address(words));
        vm.copyStorage(address(words), address(copy));
        vm.copyStorage(address(words), address(copy2));
    }

    function storeRevert() external {
        vm.store(address(words), bytes32(uint256(5)), bytes32(uint256(1)));
        revert();
    }

    function revertedRead(uint256 key) internal view returns (uint256 seen) {
        try words.readRevert(key) {} catch (bytes memory data) {
            seen = abi.decode(data, (uint256));
        }
    }

    function checkCopyReadBeforeRevertedStore() public {
        uint256 seen = revertedRead(5);
        copy.readWord(5);
        try this.storeRevert() {} catch {}
        assert(seen == words.readWord(5));
    }

    function checkCopyLoadBeforeRevertedStore() public {
        uint256 seen = revertedRead(5);
        vm.load(address(copy), bytes32(uint256(5)));
        try this.storeRevert() {} catch {}
        assert(seen == uint256(vm.load(address(words), bytes32(uint256(5)))));
    }

    function checkCopyValueBeforeRevertedStore() public {
        revertedRead(5);
        uint256 copied = copy.readWord(5);
        try this.storeRevert() {} catch {}
        assert(copied == words.readWord(5));
    }

    function checkNoCopyRead() public {
        uint256 seen = revertedRead(5);
        try this.storeRevert() {} catch {}
        assert(seen == words.readWord(5));
    }

    function checkCopyReadOtherSlot() public {
        uint256 seen = revertedRead(5);
        copy.readWord(6);
        try this.storeRevert() {} catch {}
        assert(seen == words.readWord(5));
    }

    function checkCopyReadAfterRevertedStore() public {
        uint256 seen = revertedRead(5);
        try this.storeRevert() {} catch {}
        copy.readWord(5);
        assert(seen == words.readWord(5));
    }

    function checkCopyReadsDrawnValue() public view {
        uint256 seen = revertedRead(5);
        assert(copy.readWord(5) == seen);
    }

    function checkCopyReadFirstWritesSource() public {
        uint256 copied = copy.readWord(5);
        try this.storeRevert() {} catch {}
        assert(copied == words.readWord(5));
    }

    function checkCopyReadAfterShadowedSourceRead() public {
        words.writeWord(5, 9);
        words.readWord(5);
        copy.readWord(5);
        assert(words.readWord(5) == 9);
    }

    function shadowedReadRevert() external {
        words.writeWord(5, 9);
        words.readWord(5);
        revert();
    }

    function checkCopyReadAfterCopyStoreAtOtherSlot(uint256 key) public {
        vm.assume(key != 5);
        vm.store(address(copy), bytes32(key), bytes32(0));
        words.writeWord(5, 9);
        copy.readWord(5);
        assert(words.readWord(5) == 9);
    }

    function storeCopyRevert(uint256 key) external {
        vm.store(address(copy), bytes32(key), bytes32(0));
        revert();
    }

    function checkOtherCopyReadAfterRevertedCopyStore(uint256 key) public {
        try this.storeCopyRevert(key) {} catch {}
        copy.readWord(5);
        words.writeWord(5, 9);
        copy2.readWord(5);
        assert(words.readWord(5) == 9);
    }

    function checkCopyReadAfterWarmSourceRead() public {
        vm.warmSlot(address(words), bytes32(uint256(5)));
        words.readWord(5);
        words.writeWord(5, 9);
        copy.readWord(5);
        assert(words.readWord(5) == 9);
    }

    function checkCopyReadAfterRevertedSymbolicKeyRead(uint256 key) public {
        uint256 seen = revertedRead(key);
        copy.readWord(5);
        try this.storeRevert() {} catch {}
        if (key == 5) assert(seen == words.readWord(5));
    }

    function checkCopyReadAfterCopyZeroWrite() public {
        copy.writeWord(5, 0);
        copy.readWord(5);
        uint256 seen = revertedRead(5);
        try this.storeRevert() {} catch {}
        assert(seen == words.readWord(5));
    }

    function checkCopyReadAtFixedKeyBeforeRevertedStore(uint256 key) public {
        vm.assume(key == 5);
        uint256 seen = revertedRead(5);
        copy.readWord(key);
        try this.storeRevert() {} catch {}
        assert(seen == words.readWord(key));
    }

    function checkCopyLoadAtFixedKeyBeforeRevertedStore(uint256 key) public {
        vm.assume(key == 5);
        uint256 seen = revertedRead(5);
        vm.load(address(copy), bytes32(key));
        try this.storeRevert() {} catch {}
        assert(seen == words.readWord(key));
    }

    function checkCopyReadAfterFixedKeyRevertedRead(uint256 key) public {
        vm.assume(key == 5);
        uint256 seen = revertedRead(key);
        copy.readWord(5);
        try this.storeRevert() {} catch {}
        assert(seen == words.readWord(5));
    }

    function checkCopyReadAfterRevertedShadowedRead() public {
        try this.shadowedReadRevert() {} catch {}
        uint256 copied = copy.readWord(5);
        try this.storeRevert() {} catch {}
        assert(copied == words.readWord(5));
    }

    function checkReadStoredCopyBeforeRevertedStore() public {
        vm.store(address(copy), bytes32(uint256(5)), bytes32(uint256(7)));
        copy.readWord(5);
        uint256 seen = revertedRead(5);
        try this.storeRevert() {} catch {}
        assert(seen == words.readWord(5));
    }

    function checkSymbolicLoadBeforeRevertedStore(address t) public {
        uint256 seen = revertedRead(5);
        vm.load(t, bytes32(uint256(5)));
        try this.storeRevert() {} catch {}
        assert(seen == words.readWord(5));
    }
}

contract SymbolicCopyReadsOverwrite {
    Vm constant vm = Vm(0x7109709ECfa91a80626fF3989D68f67F5b1DD12D);
    Words immutable words = new Words();
    Words immutable copy = new Words();

    function setUp() public {
        vm.setArbitraryStorage(address(words), true);
        vm.copyStorage(address(words), address(copy));
    }

    function checkCopyReadAfterLoadOfWrittenSource() public {
        words.writeWord(5, 9);
        vm.load(address(words), bytes32(uint256(5)));
        copy.readWord(5);
        assert(uint256(vm.load(address(words), bytes32(uint256(5)))) == 9);
    }
}

contract SymbolicCopyReadsBackend {
    Vm constant vm = Vm(0x7109709ECfa91a80626fF3989D68f67F5b1DD12D);
    Words immutable words = new Words();
    Words immutable copy = new Words();

    function setUp() public {
        vm.setArbitraryStorage(address(words), true);
        vm.copyStorage(address(words), address(copy));
        words.writeWord(5, 1);
    }

    function checkCopyReadAfterLoadOfNonzeroSource() public {
        vm.load(address(words), bytes32(uint256(5)));
        words.writeWord(5, 9);
        copy.readWord(5);
        assert(words.readWord(5) == 9);
    }
}

contract SymbolicCopyReadsHook {
    Vm constant vm = Vm(0x7109709ECfa91a80626fF3989D68f67F5b1DD12D);
    Words immutable words = new Words();
    Words immutable copy = new Words();

    function setUp() public {
        vm.setArbitraryStorage(address(words));
        vm.copyStorage(address(words), address(copy));
        vm.registerSstoreHook(address(words), this.onStore.selector);
    }

    uint256 oldValue;

    function onStore(address, bytes32, bytes32 old, bytes32) external {
        oldValue = uint256(old);
    }

    function storeRevert() external {
        vm.store(address(words), bytes32(uint256(5)), bytes32(uint256(1)));
        revert();
    }

    function hookedWriteRevert() external {
        words.writeWord(5, 9);
        revert();
    }

    function checkRevertedHookedWriteSavesNoDraw() public {
        uint256 seen;
        try words.readRevert(5) {} catch (bytes memory data) {
            seen = abi.decode(data, (uint256));
        }
        try this.hookedWriteRevert() {} catch {}
        try this.storeRevert() {} catch {}
        assert(seen == words.readWord(5));
    }

    function checkCopyReadAfterHookedSourceWrite() public {
        words.writeWord(5, 9);
        copy.readWord(5);
        assert(words.readWord(5) == 9);
    }

    function checkHookOldValueAfterRevertedRead() public {
        uint256 seen;
        try words.readRevert(5) {} catch (bytes memory data) {
            seen = abi.decode(data, (uint256));
        }
        words.writeWord(5, 1);
        assert(oldValue == seen);
    }

    function hookedOldValueRevert() external {
        words.writeWord(5, 9);
        uint256 old = oldValue;
        assembly {
            mstore(0, old)
            revert(0, 0x20)
        }
    }

    function checkRevertedHookOldValueIsNoDraw() public {
        uint256 old;
        try this.hookedOldValueRevert() {} catch (bytes memory data) {
            old = abi.decode(data, (uint256));
        }
        assert(old == words.readWord(5));
    }
}

contract SymbolicCopyReadsSetUpStore {
    Vm constant vm = Vm(0x7109709ECfa91a80626fF3989D68f67F5b1DD12D);
    Words immutable words = new Words();
    Words immutable copy = new Words();

    function setUp() public {
        vm.setArbitraryStorage(address(words));
        vm.copyStorage(address(words), address(copy));
        vm.store(address(words), bytes32(uint256(5)), bytes32(0));
    }

    function checkCopyReadAfterSourceReadOfSetUpStore() public {
        words.readWord(5);
        words.writeWord(5, 9);
        copy.readWord(5);
        assert(words.readWord(5) == 9);
    }

    function checkCopyReadAfterSvmRemarkOfSetUpStore() public {
        Svm(0xF3993A62377BCd56AE39D773740A5390411E8BC9).enableSymbolicStorage(address(words));
        words.readWord(5);
        words.writeWord(5, 9);
        copy.readWord(5);
        assert(words.readWord(5) == 9);
    }

    function checkCopyReadMatchesSourceReadOfSetUpStore() public view {
        uint256 stored = words.readWord(5);
        uint256 copied = copy.readWord(5);
        assert(stored == copied);
    }
}

contract SymbolicCopyReadsSetUpDraw {
    Vm constant vm = Vm(0x7109709ECfa91a80626fF3989D68f67F5b1DD12D);
    Words immutable words = new Words();
    Words immutable copy = new Words();

    function setUp() public {
        vm.setArbitraryStorage(address(words));
        vm.copyStorage(address(words), address(copy));
        try words.readRevert(5) {} catch {}
    }

    function storeRevert() external {
        vm.store(address(words), bytes32(uint256(5)), bytes32(uint256(1)));
        revert();
    }

    function checkCopyReadOfSetUpDraw() public {
        uint256 copied = copy.readWord(5);
        try this.storeRevert() {} catch {}
        assert(copied == words.readWord(5));
    }
}

contract SymbolicCopyReadsSetUpCopyStore {
    Vm constant vm = Vm(0x7109709ECfa91a80626fF3989D68f67F5b1DD12D);
    Words immutable words = new Words();
    Words immutable copy = new Words();

    function setUp() public {
        vm.setArbitraryStorage(address(words));
        vm.copyStorage(address(words), address(copy));
        vm.store(address(copy), bytes32(uint256(5)), bytes32(0));
    }

    function checkStoredCopyReadMatchesSourceRead() public view {
        uint256 drawn = words.readWord(5);
        uint256 copied = copy.readWord(5);
        assert(drawn == copied);
    }
}

contract SymbolicCopyReadsCopyHook {
    Vm constant vm = Vm(0x7109709ECfa91a80626fF3989D68f67F5b1DD12D);
    Words immutable words = new Words();
    Words immutable copy = new Words();
    Words immutable copy2 = new Words();
    uint256 oldValue;

    function setUp() public {
        vm.setArbitraryStorage(address(words));
        vm.copyStorage(address(words), address(copy));
        vm.copyStorage(address(words), address(copy2));
        vm.registerSstoreHook(address(copy), this.onStore.selector);
    }

    function onStore(address, bytes32, bytes32 old, bytes32) external {
        oldValue = uint256(old);
    }

    function checkHookedCopyWriteWritesNoSource() public {
        words.writeWord(5, 9);
        copy.writeWord(5, 1);
        uint256 w = words.readWord(5);
        assert(w == copy2.readWord(5));
    }

    function checkHookOldValueOfCopyIsNoSourceDraw() public {
        uint256 drawn = words.readWord(5);
        copy.writeWord(5, 1);
        assert(oldValue == drawn);
    }
}
"#,
    );

    assert_symbolic_witness(cmd.args(symbolic_contract("SymbolicCopyReads")))
        .failure()
        .stdout_eq(
            str![[r#"
...
Ran 20 tests for test/SymbolicCopyReads.t.sol:SymbolicCopyReads
[FAIL: panic: assertion failed (0x01); counterexample: [..]] checkCopyLoadAtFixedKeyBeforeRevertedStore(uint256) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: [..]] checkCopyLoadBeforeRevertedStore() ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: [..]] checkCopyReadAfterCopyStoreAtOtherSlot(uint256) ([METRICS])
[PASS] checkCopyReadAfterCopyZeroWrite() ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: [..]] checkCopyReadAfterFixedKeyRevertedRead(uint256) ([METRICS])
[PASS] checkCopyReadAfterRevertedShadowedRead() ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: [..]] checkCopyReadAfterRevertedStore() ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: [..]] checkCopyReadAfterRevertedSymbolicKeyRead(uint256) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: [..]] checkCopyReadAfterShadowedSourceRead() ([METRICS])
[FAIL: incomplete symbolic execution (Stuck): unsupported symbolic execution feature: symbolic read of warmed arbitrary storage that overwrites or copies not modeled] checkCopyReadAfterWarmSourceRead() ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: [..]] checkCopyReadAtFixedKeyBeforeRevertedStore(uint256) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: [..]] checkCopyReadBeforeRevertedStore() ([METRICS])
[PASS] checkCopyReadFirstWritesSource() ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: [..]] checkCopyReadOtherSlot() ([METRICS])
[PASS] checkCopyReadsDrawnValue() ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: [..]] checkCopyValueBeforeRevertedStore() ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: [..]] checkNoCopyRead() ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: [..]] checkOtherCopyReadAfterRevertedCopyStore(uint256) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: [..]] checkReadStoredCopyBeforeRevertedStore() ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: [..]] checkSymbolicLoadBeforeRevertedStore(address) ([METRICS])
Suite result: FAILED. 4 passed; 16 failed; 0 skipped; [ELAPSED]

Ran 1 test for test/SymbolicCopyReads.t.sol:SymbolicCopyReadsOverwrite
[FAIL: panic: assertion failed (0x01); counterexample: [..]] checkCopyReadAfterLoadOfWrittenSource() ([METRICS])
Suite result: FAILED. 0 passed; 1 failed; 0 skipped; [ELAPSED]

Ran 1 test for test/SymbolicCopyReads.t.sol:SymbolicCopyReadsBackend
[FAIL: panic: assertion failed (0x01); counterexample: [..]] checkCopyReadAfterLoadOfNonzeroSource() ([METRICS])
Suite result: FAILED. 0 passed; 1 failed; 0 skipped; [ELAPSED]

Ran 4 tests for test/SymbolicCopyReads.t.sol:SymbolicCopyReadsHook
[FAIL: panic: assertion failed (0x01); counterexample: [..]] checkCopyReadAfterHookedSourceWrite() ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: [..]] checkHookOldValueAfterRevertedRead() ([METRICS])
[FAIL: incomplete symbolic execution (Error): symbolic counterexample did not replay] checkRevertedHookOldValueIsNoDraw() ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: [..]] checkRevertedHookedWriteSavesNoDraw() ([METRICS])
Suite result: FAILED. 0 passed; 4 failed; 0 skipped; [ELAPSED]

Ran 1 test for test/SymbolicCopyReads.t.sol:SymbolicCopyReadsSetUpCopyStore
[FAIL: panic: assertion failed (0x01); counterexample: [..]] checkStoredCopyReadMatchesSourceRead() ([METRICS])
Suite result: FAILED. 0 passed; 1 failed; 0 skipped; [ELAPSED]

Ran 1 test for test/SymbolicCopyReads.t.sol:SymbolicCopyReadsSetUpDraw
[FAIL: panic: assertion failed (0x01); counterexample: [..]] checkCopyReadOfSetUpDraw() ([METRICS])
Suite result: FAILED. 0 passed; 1 failed; 0 skipped; [ELAPSED]

Ran 3 tests for test/SymbolicCopyReads.t.sol:SymbolicCopyReadsSetUpStore
[FAIL: panic: assertion failed (0x01); counterexample: [..]] checkCopyReadAfterSourceReadOfSetUpStore() ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: [..]] checkCopyReadAfterSvmRemarkOfSetUpStore() ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: [..]] checkCopyReadMatchesSourceReadOfSetUpStore() ([METRICS])
Suite result: FAILED. 0 passed; 3 failed; 0 skipped; [ELAPSED]

Ran 2 tests for test/SymbolicCopyReads.t.sol:SymbolicCopyReadsCopyHook
[FAIL: panic: assertion failed (0x01); counterexample: [..]] checkHookOldValueOfCopyIsNoSourceDraw() ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: [..]] checkHookedCopyWriteWritesNoSource() ([METRICS])
Suite result: FAILED. 0 passed; 2 failed; 0 skipped; [ELAPSED]
...
"#]]
            .unordered(),
        );
}

// Initial symbolic storage reads on the same account must be functionally consistent: equal
// keys read the same value, regardless of how each key is constructed (masked `msg.sender` vs
// raw ABI word, constant slot vs symbolic key, across reverts/snapshots, or indirect
// equalities that require lazy CEGAR refinement), while genuine counterexamples with distinct
// keys still replay cleanly.
#[forgetest_init]
fn symbolic_arbitrary_storage_relates_equal_symbolic_keys(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicEqualKeys.t.sol",
        r#"
interface Vm {
    function assume(bool condition) external pure;
    function prank(address sender) external;
    function setArbitraryStorage(address target) external;
    function snapshotState() external returns (uint256);
    function revertToState(uint256 id) external returns (bool);
}

contract Balances {
    mapping(address => uint256) balances;

    function sub(uint256 value) external {
        balances[msg.sender] -= value;
    }

    function balanceOf(address account) external view returns (uint256) {
        return balances[account];
    }

    function balanceOfSelf() external view returns (uint256) {
        return balances[address(this)];
    }

    function balanceOfWord(uint256 account) external view returns (uint256 value) {
        assembly {
            mstore(0, account)
            mstore(0x20, 0)
            value := sload(keccak256(0, 0x40))
        }
    }

    function revertWithSecond(uint256 first, uint256 second) external view {
        this.balanceOfWord(first);
        uint256 value = this.balanceOfWord(second);
        assembly {
            mstore(0, value)
            revert(0, 0x20)
        }
    }
}

contract SymbolicEqualKeys {
    Vm constant vm = Vm(0x7109709ECfa91a80626fF3989D68f67F5b1DD12D);
    Balances immutable arbitrary = new Balances();
    Balances immutable generic = new Balances();

    function setUp() public {
        vm.setArbitraryStorage(address(arbitrary));
    }

    function subtract(Balances balances, uint256 account, uint256 value) internal returns (uint256, uint256) {
        vm.assume(account < 1 << 160);
        uint256 balance = balances.balanceOfWord(account);
        vm.assume(value != 0 && value <= balance);
        vm.prank(address(uint160(account)));
        balances.sub(value);
        return (balance, balances.balanceOfWord(account));
    }

    function checkSenderKey(uint256 account, uint256 value) public {
        (uint256 before, uint256 afterSub) = subtract(arbitrary, account, value);
        assert(afterSub == before - value);
    }

    function checkSenderKeyWrong(uint256 account, uint256 value) public {
        (uint256 before, uint256 afterSub) = subtract(arbitrary, account, value);
        assert(afterSub == before);
    }

    function checkKeyAfterRevertedCall(uint256 first, uint256 second) public {
        uint256 seen;
        try arbitrary.revertWithSecond(first, second) {} catch (bytes memory data) {
            seen = abi.decode(data, (uint256));
        }
        assert(arbitrary.balanceOfWord(second) == seen);
    }

    function checkKeyAfterRevertToState(uint256 first, uint256 second) public {
        uint256 id = vm.snapshotState();
        arbitrary.balanceOfWord(first);
        uint256 seen = arbitrary.balanceOfWord(second);
        vm.revertToState(id);
        assert(arbitrary.balanceOfWord(second) == seen);
    }

    // Constant slot (`balances[address(this)]`) vs symbolic key (`balances[account]`) must agree
    // when `account == address(this)`.
    function checkConstantVsSymbolicKey(address account) public view {
        vm.assume(account == address(arbitrary));
        assert(arbitrary.balanceOf(account) == arbitrary.balanceOfSelf());
    }

    // Key equality implied only indirectly through arithmetic exercises the lazy CEGAR loop.
    function checkIndirectEqualKeys(uint256 a, uint256 b) public view {
        vm.assume(a | b == a & b);
        uint256 x = arbitrary.balanceOfWord(a);
        uint256 y = arbitrary.balanceOfWord(b);
        assert(x == y);
    }

    // Each refinement round is a solver query: the proof needs two, so a budget of three stops it.
    /// forge-config: default.symbolic.max_solver_queries = 3
    function checkIndirectEqualKeysQueryBudget(uint256 a, uint256 b) public view {
        checkIndirectEqualKeys(a, b);
    }

    /// forge-config: default.symbolic.storage_layout = "generic"
    function checkSenderKeyGeneric(uint256 account, uint256 value) public {
        (uint256 before, uint256 afterSub) = subtract(generic, account, value);
        assert(afterSub == before - value);
    }

    /// forge-config: default.symbolic.storage_layout = "generic"
    function checkSenderKeyGenericWrong(uint256 account, uint256 value) public {
        (uint256 before, uint256 afterSub) = subtract(generic, account, value);
        assert(afterSub == before);
    }

    // Key variables `a` and `b` appear only inside storage keys, never in branch conditions;
    // lazy CEGAR must pick distinct `a != b` so the counterexample replays cleanly.
    /// forge-config: default.symbolic.storage_layout = "generic"
    function checkDistinctKeysReplay(uint256 a, uint256 b) public view {
        uint256 x = generic.balanceOfWord(a);
        uint256 y = generic.balanceOfWord(b);
        if (x == 42 && y == 99) assert(false);
    }
}
"#,
    );

    assert_symbolic_witness(cmd.args(symbolic_contract("SymbolicEqualKeys")))
        .failure()
        .stdout_eq(str![[r#"
...
Ran 10 tests for test/SymbolicEqualKeys.t.sol:SymbolicEqualKeys
[PASS] checkConstantVsSymbolicKey(address) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: [..]] checkDistinctKeysReplay(uint256,uint256) ([METRICS])
[PASS] checkIndirectEqualKeys(uint256,uint256) ([METRICS])
[FAIL: incomplete symbolic execution (Stuck): symbolic solver query limit exceeded (3)] checkIndirectEqualKeysQueryBudget(uint256,uint256) ([METRICS])
[PASS] checkKeyAfterRevertToState(uint256,uint256) ([METRICS])
[PASS] checkKeyAfterRevertedCall(uint256,uint256) ([METRICS])
[PASS] checkSenderKey(uint256,uint256) ([METRICS])
[PASS] checkSenderKeyGeneric(uint256,uint256) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: [..]] checkSenderKeyGenericWrong(uint256,uint256) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: [..]] checkSenderKeyWrong(uint256,uint256) ([METRICS])
Suite result: FAILED. 6 passed; 4 failed; 0 skipped; [ELAPSED]
...
"#]]);

    // The generic counterexample only fails with the storage it read, so its artifact carries
    // that storage and replays from it.
    let output = cmd
        .forge_fuse()
        .args(symbolic_test_json("checkSenderKeyGenericWrong"))
        .assert_failure()
        .get_output()
        .stdout
        .clone();
    let result = json_test_result(&output, "checkSenderKeyGenericWrong(uint256,uint256)");
    let symbolic = &result["symbolic"];
    assert_eq!(symbolic["replay"]["status"], "confirmed", "{result}");
    let artifact = read_artifact_ref(&symbolic["artifact"]);
    assert!(!artifact["storage"].as_array().is_none_or(Vec::is_empty), "{artifact}");
    let artifact_path = symbolic["artifact"]["path"].as_str().unwrap().to_string();
    cmd.forge_fuse().args(["test", "--replay-symbolic-artifact", &artifact_path]).assert_failure().stdout_eq(str![[r#"
...
[FAIL: panic: assertion failed (0x01); counterexample: [..]] checkSenderKeyGenericWrong(uint256,uint256) ([GAS])
...
"#]]);
}

// Forge keeps the value arbitrary storage draws for a slot across reverts, but a read returns it
// only where Forge draws. A slot that `vm.store` wrote stays explicit after a revert drops the
// write and reads what the restored state holds, and a slot with `overwrite` whose draw reverted
// reads its value from before the run again. Claims that a value read in reverted code, or before
// `vm.revertToState`, matches a later read of such a slot must replay as counterexamples, also
// through nested calls, `DELEGATECALL`, a symbolic slot or target, `vm.load`, and a copy that
// holds its own value, while reads of the same storage state still agree.
#[forgetest_init]
fn symbolic_arbitrary_storage_reads_restored_state(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicRestoredStorage.t.sol",
        r#"
interface Vm {
    function assume(bool condition) external pure;
    function copyStorage(address from, address to) external;
    function load(address target, bytes32 slot) external view returns (bytes32);
    function revertToState(uint256 id) external returns (bool);
    function setArbitraryStorage(address target) external;
    function setArbitraryStorage(address target, bool overwrite) external;
    function snapshotState() external returns (uint256);
    function store(address target, bytes32 slot, bytes32 value) external;
}

contract Words {
    function readWord(uint256 key) external view returns (uint256 value) {
        assembly {
            value := sload(key)
        }
    }

    function writeWord(uint256 key, uint256 value) external {
        assembly {
            sstore(key, value)
        }
    }
}

contract WordsProxy {
    address immutable logic;

    constructor(address logic_) {
        logic = logic_;
    }

    function readWord(uint256 key) external view returns (uint256 value) {
        (bool ok, bytes memory data) =
            address(this).staticcall(abi.encodeCall(this.readWordAsLogic, (key)));
        require(ok);
        value = abi.decode(data, (uint256));
    }

    function readWordAsLogic(uint256 key) external returns (uint256 value) {
        (bool ok, bytes memory data) = logic.delegatecall(abi.encodeCall(Words.readWord, (key)));
        require(ok);
        value = abi.decode(data, (uint256));
    }
}

contract SymbolicRestoredStorage {
    Vm constant vm = Vm(0x7109709ECfa91a80626fF3989D68f67F5b1DD12D);
    Words words;
    Words other;
    Words overwritten;
    Words source;
    Words copy;
    Words proxy;

    function setUp() public {
        words = new Words();
        vm.setArbitraryStorage(address(words));
        other = new Words();
        vm.setArbitraryStorage(address(other));
        overwritten = new Words();
        overwritten.writeWord(5, 7);
        vm.setArbitraryStorage(address(overwritten), true);
        source = new Words();
        source.writeWord(5, 7);
        vm.setArbitraryStorage(address(source));
        copy = new Words();
        vm.copyStorage(address(source), address(copy));
        copy.writeWord(5, 9);
        proxy = Words(address(new WordsProxy(address(new Words()))));
        vm.setArbitraryStorage(address(proxy));
    }

    function readRevert(Words target, uint256 key) external view {
        uint256 value = target.readWord(key);
        assembly {
            mstore(0, value)
            revert(0, 0x20)
        }
    }

    function readStoreRevert(Words target, uint256 key) external {
        uint256 value = target.readWord(key);
        vm.store(address(target), bytes32(uint256(5)), bytes32(uint256(1)));
        assembly {
            mstore(0, value)
            revert(0, 0x20)
        }
    }

    function nestedReadStoreRevert(Words target, uint256 key) external {
        uint256 value = seen(abi.encodeCall(this.readRevert, (target, key)));
        vm.store(address(target), bytes32(uint256(5)), bytes32(uint256(1)));
        assembly {
            mstore(0, value)
            revert(0, 0x20)
        }
    }

    function storeRevert(address target, uint256 slot) external {
        vm.store(target, bytes32(slot), bytes32(uint256(1)));
        revert();
    }

    function seen(bytes memory call) internal returns (uint256 value) {
        (bool ok, bytes memory data) = address(this).call(call);
        require(!ok);
        value = abi.decode(data, (uint256));
    }

    function checkConstantKeyAfterRevertedStore(uint256 key) public {
        uint256 value = seen(abi.encodeCall(this.readStoreRevert, (words, key)));
        assert(key != 5 || value == words.readWord(5));
    }

    function checkDelegatecallAfterRevertedStore(uint256 key) public {
        vm.assume(key == 5);
        uint256 value = seen(abi.encodeCall(this.readStoreRevert, (proxy, key)));
        assert(value == proxy.readWord(5));
    }

    function checkTwoRevertedCalls(uint256 key) public {
        vm.assume(key == 5);
        uint256 value = seen(abi.encodeCall(this.readRevert, (words, key)));
        try this.storeRevert(address(words), 5) {} catch {}
        assert(value == words.readWord(5));
    }

    function checkNestedReverts(uint256 key) public {
        uint256 value = seen(abi.encodeCall(this.nestedReadStoreRevert, (words, key)));
        assert(key != 5 || value == words.readWord(5));
    }

    function checkReadAfterSnapshotThenStore(uint256 key) public {
        vm.assume(key == 5);
        uint256 id = vm.snapshotState();
        uint256 value = words.readWord(key);
        vm.revertToState(id);
        try this.storeRevert(address(words), 5) {} catch {}
        assert(value == words.readWord(5));
    }

    function checkLiveReadAndStoreBeforeRevertToState(uint256 key) public {
        uint256 id = vm.snapshotState();
        uint256 value = words.readWord(key);
        vm.store(address(words), bytes32(uint256(5)), bytes32(uint256(1)));
        vm.revertToState(id);
        assert(key != 5 || value == words.readWord(5));
    }

    function checkSymbolicSlotStore(uint256 key, uint256 slot) public {
        uint256 value = seen(abi.encodeCall(this.readRevert, (words, key)));
        try this.storeRevert(address(words), slot) {} catch {}
        assert(value == words.readWord(key));
    }

    function checkGuardedTargetStore(address target, uint256 key) public {
        vm.assume(target == address(words) || target == address(other));
        uint256 value = seen(abi.encodeCall(this.readRevert, (words, key)));
        try this.storeRevert(target, 5) {} catch {}
        assert(key != 5 || value == words.readWord(5));
    }

    function checkLoadAfterRevertedStore(uint256 key) public {
        uint256 value = seen(abi.encodeCall(this.readRevert, (words, key)));
        try this.storeRevert(address(words), 5) {} catch {}
        assert(key != 5 || value == uint256(vm.load(address(words), bytes32(uint256(5)))));
    }

    function checkOverwriteAfterRevertedRead(uint256 key) public {
        uint256 value = seen(abi.encodeCall(this.readRevert, (overwritten, key)));
        assert(key != 5 || value == overwritten.readWord(5));
    }

    function checkCopyAtSymbolicKey(uint256 key) public view {
        uint256 value = source.readWord(key);
        uint256 copied = copy.readWord(key);
        assert(key != 5 || value == copied);
    }

    function checkLiveReadBeforeRevertedStore(uint256 key) public {
        vm.assume(key == 5);
        uint256 value = words.readWord(key);
        try this.storeRevert(address(words), 5) {} catch {}
        assert(value == words.readWord(5));
    }

    function checkLiveReadBeforeNestedReverts(uint256 key) public {
        uint256 value = words.readWord(key);
        try this.nestedReadStoreRevert(words, key) {} catch {}
        assert(key != 5 || value == words.readWord(5));
    }

    function checkReadBeforeSnapshot(uint256 key) public {
        uint256 value = words.readWord(key);
        uint256 id = vm.snapshotState();
        vm.store(address(words), bytes32(uint256(5)), bytes32(uint256(1)));
        vm.revertToState(id);
        assert(key != 5 || value == words.readWord(5));
    }

    function checkRevertedStoreOtherAccount(uint256 key) public {
        uint256 value = seen(abi.encodeCall(this.readRevert, (words, key)));
        try this.storeRevert(address(other), 5) {} catch {}
        assert(key != 5 || value == words.readWord(5));
    }

    function checkOverwriteRestoresSetUpValue() public {
        seen(abi.encodeCall(this.readRevert, (overwritten, 5)));
        assert(overwritten.readWord(5) == 7);
    }

    function checkOverwriteZeroSlotAfterRevertedRead(uint256 key) public {
        uint256 value = seen(abi.encodeCall(this.readRevert, (overwritten, key)));
        assert(key != 6 || value == overwritten.readWord(6));
    }

    function checkRevertedReadsAgree(uint256 key) public {
        uint256 value = seen(abi.encodeCall(this.readRevert, (words, key)));
        assert(key != 5 || value == seen(abi.encodeCall(this.readRevert, (words, 5))));
    }
}
"#,
    );

    assert_symbolic_witness(cmd.args(symbolic_contract("SymbolicRestoredStorage")))
        .failure()
        .stdout_eq(str![[r#"
...
Ran 18 tests for test/SymbolicRestoredStorage.t.sol:SymbolicRestoredStorage
[FAIL: panic: assertion failed (0x01); counterexample: [..]] checkConstantKeyAfterRevertedStore(uint256) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: [..]] checkCopyAtSymbolicKey(uint256) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: [..]] checkDelegatecallAfterRevertedStore(uint256) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: [..]] checkGuardedTargetStore(address,uint256) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: [..]] checkLiveReadAndStoreBeforeRevertToState(uint256) ([METRICS])
[PASS] checkLiveReadBeforeNestedReverts(uint256) ([METRICS])
[PASS] checkLiveReadBeforeRevertedStore(uint256) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: [..]] checkLoadAfterRevertedStore(uint256) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: [..]] checkNestedReverts(uint256) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: [..]] checkOverwriteAfterRevertedRead(uint256) ([METRICS])
[PASS] checkOverwriteRestoresSetUpValue() ([METRICS])
[PASS] checkOverwriteZeroSlotAfterRevertedRead(uint256) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: [..]] checkReadAfterSnapshotThenStore(uint256) ([METRICS])
[PASS] checkReadBeforeSnapshot(uint256) ([METRICS])
[PASS] checkRevertedReadsAgree(uint256) ([METRICS])
[PASS] checkRevertedStoreOtherAccount(uint256) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: [..]] checkSymbolicSlotStore(uint256,uint256) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: [..]] checkTwoRevertedCalls(uint256) ([METRICS])
Suite result: FAILED. 7 passed; 11 failed; 0 skipped; [ELAPSED]
...
"#]]);

    assert_confirmed_counterexamples(
        &mut cmd,
        "SymbolicRestoredStorage",
        &[
            "checkConstantKeyAfterRevertedStore(uint256)",
            "checkCopyAtSymbolicKey(uint256)",
            "checkDelegatecallAfterRevertedStore(uint256)",
            "checkGuardedTargetStore(address,uint256)",
            "checkLiveReadAndStoreBeforeRevertToState(uint256)",
            "checkLoadAfterRevertedStore(uint256)",
            "checkNestedReverts(uint256)",
            "checkOverwriteAfterRevertedRead(uint256)",
            "checkReadAfterSnapshotThenStore(uint256)",
            "checkSymbolicSlotStore(uint256,uint256)",
            "checkTwoRevertedCalls(uint256)",
        ],
    );
}

// Forge draws for an arbitrary storage read by rules a symbolic model must follow before it may
// equate reads. A copy draws unless its own slot is explicit, also where its source's slot is,
// and saves the draw over its source only where the source has no cached value. `vm.load` draws
// only for a cold zero slot, also with `overwrite`, and a write to storage with `overwrite`
// does not keep a later read from drawing. Claims that hold only if these reads agree must replay
// as counterexamples, at constant and symbolic keys, while reads Forge keeps equal still pass. A
// concrete run can find a slot of a copy that an earlier call wrote to zero cold again and draw,
// which the model does not track, so such a read is incomplete unless the slot is explicit.
#[forgetest_init]
fn symbolic_arbitrary_storage_copy_and_load_rules(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicStorageDrawRules.t.sol",
        r#"
interface Vm {
    function copyStorage(address from, address to) external;
    function load(address target, bytes32 slot) external view returns (bytes32);
    function setArbitraryStorage(address target) external;
    function setArbitraryStorage(address target, bool overwrite) external;
    function store(address target, bytes32 slot, bytes32 value) external;
}

contract Words {
    function readWord(uint256 key) external view returns (uint256 value) {
        assembly {
            value := sload(key)
        }
    }

    function writeWord(uint256 key, uint256 value) external {
        assembly {
            sstore(key, value)
        }
    }
}

contract SymbolicStorageDrawRules {
    Vm constant vm = Vm(0x7109709ECfa91a80626fF3989D68f67F5b1DD12D);
    Words overwritten;
    Words source;
    Words copy;

    function setUp() public {
        overwritten = new Words();
        overwritten.writeWord(5, 7);
        vm.setArbitraryStorage(address(overwritten), true);
        source = new Words();
        vm.setArbitraryStorage(address(source));
        copy = new Words();
        vm.copyStorage(address(source), address(copy));
    }

    function storeRevert(address target, uint256 slot) external {
        vm.store(target, bytes32(slot), bytes32(uint256(1)));
        revert();
    }

    function checkCopyReadOverwritesStoredSource() public {
        vm.store(address(source), bytes32(uint256(6)), bytes32(uint256(1)));
        copy.readWord(6);
        assert(source.readWord(6) == 1);
    }

    function checkCopyReadOverwritesStoredSourceAtSymbolicKey(uint256 key) public {
        vm.store(address(source), bytes32(uint256(6)), bytes32(uint256(1)));
        copy.readWord(key);
        assert(source.readWord(6) == 1);
    }

    function checkCopyLoadOverwritesStoredSource() public {
        vm.store(address(source), bytes32(uint256(6)), bytes32(uint256(1)));
        vm.load(address(copy), bytes32(uint256(6)));
        assert(source.readWord(6) == 1);
    }

    function checkCopyReadOverwritesRestoredSource() public {
        try this.storeRevert(address(source), 6) {} catch {}
        uint256 copied = copy.readWord(6);
        assert(source.readWord(6) == 0 || copied == 0);
    }

    function checkCopyReadOfStoredSource(uint256 key) public {
        vm.store(address(source), bytes32(uint256(6)), bytes32(uint256(1)));
        uint256 copied = copy.readWord(key);
        assert(key != 6 || source.readWord(6) == copied);
    }

    function checkCopyReadKeepsSourceWrite(uint256 key) public {
        uint256 value = source.readWord(6);
        source.writeWord(6, 3);
        copy.readWord(key);
        assert(key != 6 || source.readWord(6) == value);
    }

    function checkCopyReadAfterSourceWrite() public {
        uint256 value = source.readWord(6);
        source.writeWord(6, 3);
        copy.readWord(6);
        assert(source.readWord(6) == value);
    }

    function checkCopyReadKeepsCachedSource() public {
        source.readWord(6);
        source.writeWord(6, 3);
        copy.readWord(6);
        assert(source.readWord(6) == 3);
    }

    function checkCopyReadAfterZeroWrite() public {
        copy.writeWord(6, 0);
        assert(copy.readWord(6) == 0);
    }

    function checkCopyReadAfterZeroStore() public {
        vm.store(address(copy), bytes32(uint256(6)), bytes32(0));
        assert(copy.readWord(6) == 0);
    }

    function checkLoadIgnoresOverwrite(uint256 key) public view {
        uint256 loaded = uint256(vm.load(address(overwritten), bytes32(key)));
        assert(key != 5 || loaded == overwritten.readWord(5));
    }

    function checkLoadIgnoresOverwriteBothSymbolic(uint256 loadKey, uint256 readKey) public view {
        uint256 loaded = uint256(vm.load(address(overwritten), bytes32(loadKey)));
        uint256 value = overwritten.readWord(readKey);
        assert(loadKey != readKey || loaded == value);
    }

    function checkLoadIgnoresOverwriteAtConstantKey() public view {
        uint256 loaded = uint256(vm.load(address(overwritten), bytes32(uint256(5))));
        assert(loaded == overwritten.readWord(5));
    }

    function checkLoadAfterOverwriteRead() public view {
        uint256 value = overwritten.readWord(5);
        assert(value == uint256(vm.load(address(overwritten), bytes32(uint256(5)))));
    }

    function checkLoadAfterOverwriteReadKeepsSetUpValue() public view {
        overwritten.readWord(5);
        assert(uint256(vm.load(address(overwritten), bytes32(uint256(5)))) == 7);
    }

    function checkOverwriteWriteThenRead(uint256 key) public {
        overwritten.writeWord(8, 3);
        uint256 value = overwritten.readWord(key);
        assert(key != 8 || value == 3);
    }

    function checkOverwriteReadWriteRead(uint256 key) public {
        overwritten.readWord(key);
        overwritten.writeWord(key, 3);
        assert(overwritten.readWord(key) == 3);
    }

    function checkOverwriteStoreThenRead() public {
        vm.store(address(overwritten), bytes32(uint256(8)), bytes32(uint256(3)));
        assert(overwritten.readWord(8) == 3);
    }
}
"#,
    );

    assert_symbolic_witness(cmd.args(symbolic_contract("SymbolicStorageDrawRules")))
        .failure()
        .stdout_eq(str![[r#"
...
Ran 18 tests for test/SymbolicStorageDrawRules.t.sol:SymbolicStorageDrawRules
[FAIL: panic: assertion failed (0x01); counterexample: [..]] checkCopyLoadOverwritesStoredSource() ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: [..]] checkCopyReadAfterSourceWrite() ([METRICS])
[PASS] checkCopyReadAfterZeroStore() ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: [..]] checkCopyReadAfterZeroWrite() ([METRICS])
[PASS] checkCopyReadKeepsCachedSource() ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: [..]] checkCopyReadKeepsSourceWrite(uint256) ([METRICS])
[PASS] checkCopyReadOfStoredSource(uint256) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: [..]] checkCopyReadOverwritesRestoredSource() ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: [..]] checkCopyReadOverwritesStoredSource() ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: [..]] checkCopyReadOverwritesStoredSourceAtSymbolicKey(uint256) ([METRICS])
[PASS] checkLoadAfterOverwriteRead() ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: [..]] checkLoadAfterOverwriteReadKeepsSetUpValue() ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: [..]] checkLoadIgnoresOverwrite(uint256) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: [..]] checkLoadIgnoresOverwriteAtConstantKey() ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: [..]] checkLoadIgnoresOverwriteBothSymbolic(uint256,uint256) ([METRICS])
[PASS] checkOverwriteReadWriteRead(uint256) ([METRICS])
[PASS] checkOverwriteStoreThenRead() ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: [..]] checkOverwriteWriteThenRead(uint256) ([METRICS])
Suite result: FAILED. 6 passed; 12 failed; 0 skipped; [ELAPSED]
...
"#]]);

    assert_confirmed_counterexamples(
        &mut cmd,
        "SymbolicStorageDrawRules",
        &[
            "checkCopyLoadOverwritesStoredSource()",
            "checkCopyReadAfterSourceWrite()",
            "checkCopyReadKeepsSourceWrite(uint256)",
            "checkCopyReadOverwritesRestoredSource()",
            "checkCopyReadOverwritesStoredSource()",
            "checkCopyReadOverwritesStoredSourceAtSymbolicKey(uint256)",
            "checkLoadAfterOverwriteReadKeepsSetUpValue()",
            "checkLoadIgnoresOverwrite(uint256)",
            "checkLoadIgnoresOverwriteAtConstantKey()",
            "checkLoadIgnoresOverwriteBothSymbolic(uint256,uint256)",
            "checkOverwriteWriteThenRead(uint256)",
        ],
    );
}

// Reading an unwritten mapping at a symbolic key must yield a fresh symbolic
// value, not a concrete zero. The assertion below claims that no caller is an
// admin; because nothing has ever written to `isAdmin`, the solver can satisfy
// `isAdmin[user] == true`. That candidate does not replay concretely from the
// default concrete storage value, so Forge must report Incomplete instead of a
// user-facing counterexample. The same holds when the candidate's concrete
// replay stops at the `vm.assume` that the symbolic path satisfied. An entry that
// `setUp` wrote is known state, so a symbolic key that hits it reads the written
// value: a bounded burn proves safe and a real burn replays.
#[forgetest_init]
fn symbolic_sload_unwritten_mapping_default_layout(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicSLoadUnwrittenMapping.t.sol",
        r#"
interface Vm {
    function assume(bool condition) external pure;
}

contract Token {
    mapping(address => uint256) public balanceOf;

    constructor(address holder, uint256 amount) {
        balanceOf[holder] = amount;
    }

    function burn(address from, uint256 amount) external {
        require(balanceOf[from] >= amount);
        balanceOf[from] -= amount;
    }
}

contract SymbolicSLoadUnwrittenMapping {
    Vm constant vm = Vm(0x7109709ECfa91a80626fF3989D68f67F5b1DD12D);

    mapping(address => bool) isAdmin;
    Token token;

    function setUp() public {
        token = new Token(address(this), 100);
    }

    function checkNoUserIsAdmin(address user) public view {
        assert(!isAdmin[user]);
    }

    function checkAssumedAdminIsUnreachable(address user) public view {
        vm.assume(isAdmin[user]);
        assert(false);
    }

    // A read at a symbolic key that hits the entry `setUp` wrote returns the written balance.
    function checkBurnFromSetUpHolderIsBounded(address from, uint256 amount) public {
        (bool ok,) = address(token).call(abi.encodeCall(Token.burn, (from, amount)));
        if (ok && from == address(this)) assert(amount <= 100);
    }

    function checkSetUpHolderKeepsBalance(address from, uint256 amount) public {
        (bool ok,) = address(token).call(abi.encodeCall(Token.burn, (from, amount)));
        ok;
        assert(token.balanceOf(address(this)) == 100);
    }
}
"#,
    );

    assert_symbolic_witness(cmd.args(symbolic_contract("SymbolicSLoadUnwrittenMapping")))
    .failure()
    .stdout_eq(str![[r#"
...
Failing tests:
Encountered 3 failing tests in test/SymbolicSLoadUnwrittenMapping.t.sol:SymbolicSLoadUnwrittenMapping
[FAIL: incomplete symbolic execution (Error): symbolic counterexample did not replay: rejected by `vm.assume`] checkAssumedAdminIsUnreachable(address) ([METRICS])
[FAIL: incomplete symbolic execution (Error): symbolic counterexample did not replay: it needs a nonzero value in storage that was never written, which `symbolic.storage_layout = "zero_init"` reads as zero] checkNoUserIsAdmin(address) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkSetUpHolderKeepsBalance(address,uint256) ([METRICS])

Encountered a total of 3 failing tests, 1 tests succeeded

Tip: Run `forge test --symbolic --rerun` to retry only the 3 failed tests

"#]]);
}

// An access at `keccak(key, slot) + index` with an unbounded `index` can reach any slot, here the
// owner at slot 0 and another mapping's slot, and a bounded `index` reaches the folded constant
// slots `keccak(7, 1) + 1` and `keccak(keccak(7, 1)) + 1` for both a concrete and a symbolic `key`.
// These must not be proven safe.
#[forgetest_init]
fn symbolic_storage_layout_offset_aliases_fixed_slot(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicStorageLayoutAlias.t.sol",
        r#"
contract Registry {
    address public owner = address(0xBEEF);
    mapping(uint256 => uint256[]) internal lists;
    mapping(uint256 => uint256) public balances;

    function setAt(uint256 key, uint256 index, uint256 value) external {
        assembly {
            mstore(0, key)
            mstore(32, 1)
            sstore(add(keccak256(0, 64), index), value)
        }
    }

    function getAt(uint256 key, uint256 index) external view returns (uint256 value) {
        assembly {
            mstore(0, key)
            mstore(32, 1)
            value := sload(add(keccak256(0, 64), index))
        }
    }

    function setListAt(uint256 key, uint256 index, uint256 value) external {
        assembly {
            mstore(0, key)
            mstore(32, 1)
            mstore(0, keccak256(0, 64))
            sstore(add(keccak256(0, 32), index), value)
        }
    }

    function getListAt(uint256 key, uint256 index) external view returns (uint256 value) {
        assembly {
            mstore(0, key)
            mstore(32, 1)
            mstore(0, keccak256(0, 64))
            value := sload(add(keccak256(0, 32), index))
        }
    }
}

contract SymbolicStorageLayoutAlias {
    Registry registry;

    function setUp() public {
        registry = new Registry();
    }

    function checkConstantKeyIndexCannotReachOwner(uint256 index, uint256 value) public {
        registry.setAt(7, index, value);
        assert(registry.owner() == address(0xBEEF));
    }

    function checkSymbolicKeyIndexCannotReachOwner(uint256 key, uint256 index, uint256 value)
        public
    {
        registry.setAt(key, index, value);
        assert(registry.owner() == address(0xBEEF));
    }

    function checkIndexCannotReachOtherMapping(uint256 index, uint256 value) public {
        registry.setAt(7, index, value);
        assert(registry.balances(7) == 0);
    }

    function checkSymbolicKeyBoundedIndexCannotReachOwner(
        uint256 key,
        uint256 index,
        uint256 value
    ) public {
        require(index < 3);
        registry.setAt(key, index, value);
        assert(registry.owner() == address(0xBEEF));
    }

    function checkBoundedIndexCannotReachNextSlot(uint256 index, uint256 value) public {
        require(index < 3);
        registry.setAt(7, index, value);
        assert(registry.getAt(7, 1) == 0);
    }

    function checkSymbolicKeyBoundedIndexCannotReachNextSlot(
        uint256 key,
        uint256 index,
        uint256 value
    ) public {
        require(index < 3);
        registry.setAt(key, index, value);
        assert(registry.getAt(7, 1) == 0);
    }

    function checkSymbolicKeyBoundedIndexCannotReachListElement(
        uint256 key,
        uint256 index,
        uint256 value
    ) public {
        require(index < 3);
        registry.setListAt(key, index, value);
        assert(registry.getListAt(7, 1) == 0);
    }
}
"#,
    );

    assert_symbolic_witness(cmd.args(symbolic_contract("SymbolicStorageLayoutAlias")))
    .failure()
    .stdout_eq(str![[r#"
...
Ran 7 tests for test/SymbolicStorageLayoutAlias.t.sol:SymbolicStorageLayoutAlias
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkBoundedIndexCannotReachNextSlot(uint256,uint256) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkConstantKeyIndexCannotReachOwner(uint256,uint256) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkIndexCannotReachOtherMapping(uint256,uint256) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkSymbolicKeyBoundedIndexCannotReachListElement(uint256,uint256,uint256) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkSymbolicKeyBoundedIndexCannotReachNextSlot(uint256,uint256,uint256) ([METRICS])
[PASS] checkSymbolicKeyBoundedIndexCannotReachOwner(uint256,uint256,uint256) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkSymbolicKeyIndexCannotReachOwner(uint256,uint256,uint256) ([METRICS])
Suite result: FAILED. 1 passed; 6 failed; 0 skipped; [ELAPSED]
...
"#]]);
}

// The slots of a fixed-size array and of the lists of a mapping, of an entry that a condition
// selects, and of an index that a hash gives are no other mapping entry, unless the index is large.
#[forgetest_init]
fn symbolic_storage_layout_compares_indices_and_conditions(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicStorageKeys.t.sol",
        r#"
contract SymbolicFixedArrayIndex {
    uint256[4] quarter;
    mapping(uint256 => uint256)[2] books;
    mapping(address => mapping(address => uint256)) claims;
    mapping(address => uint256) balance;

    function checkArrayWriteKeepsBalance(address user, uint256 amount, uint256 i, uint256 value)
        public
    {
        balance[user] = amount;
        quarter[i] = value;
        assert(balance[user] == amount);
    }

    function checkBalanceWriteKeepsArray(address user, uint256 amount, uint256 i) public {
        require(i < 4);
        uint256 before = quarter[i];
        balance[user] = amount;
        assert(quarter[i] == before);
    }

    function checkBookWriteKeepsClaims(address a, address b, uint256 i, uint256 id, uint256 value)
        public
    {
        uint256 before = claims[a][b];
        books[i][id] = value;
        assert(claims[a][b] == before);
    }

    function checkHashedIndexKeepsBalance(address user, uint256 amount, uint256 seed) public {
        balance[user] = amount;
        quarter[uint256(keccak256(abi.encode(seed))) % 4] = 7;
        assert(balance[user] == amount);
    }

    // `i == j`.
    function checkElementsAreDistinct(uint256 i, uint256 j) public {
        quarter[i] = 1;
        quarter[j] = 2;
        assert(quarter[i] == 1);
    }

    // `i == j`.
    function checkBooksAreDistinct(uint256 i, uint256 j, uint256 id) public {
        books[i][id] = 1;
        books[j][id] = 2;
        assert(books[i][id] == 1);
    }

    // `index == keccak(user, 7) - quarter.slot`.
    function checkRawIndexReachesNoBalance(address user, uint256 index) public {
        balance[user] = 1;
        assembly {
            sstore(add(quarter.slot, index), 2)
        }
        assert(balance[user] == 1);
    }
}

/// forge-config: default.symbolic.storage_layout = "zero_init"
contract SymbolicListTail {
    mapping(address => uint256[]) lists;
    mapping(address => uint256) balance;

    function fill(uint256[] storage list) internal {
        list.push(1);
        list.push(2);
        list.push(3);
    }

    function checkSwapAndPopKeepsOtherList(address owner, address other, uint256 i) public {
        require(owner != other);
        lists[other].push(9);
        uint256[] storage list = lists[owner];
        fill(list);
        list[i] = list[list.length - 1];
        list.pop();
        assert(lists[other][0] == 9);
    }

    function checkPushAfterWriteKeepsBalance(address user, address owner, uint256 amount, uint256 i)
        public
    {
        balance[user] = amount;
        uint256[] storage list = lists[owner];
        fill(list);
        list[i] = 5;
        list.push(4);
        assert(balance[user] == amount);
    }

    function checkHashedIndexKeepsBalance(address user, address owner, uint256 amount, uint256 seed)
        public
    {
        uint256[] storage list = lists[owner];
        fill(list);
        balance[user] = amount;
        list[uint256(keccak256(abi.encode(seed))) % list.length] = 7;
        assert(balance[user] == amount);
    }

    // `owner == other` and `i == 0`.
    function checkSwapAndPopKeepsFirst(address owner, address other, uint256 i) public {
        lists[other].push(9);
        uint256[] storage list = lists[owner];
        fill(list);
        list[i] = list[list.length - 1];
        list.pop();
        assert(lists[other][0] == 9);
    }
}

contract SymbolicOneBitIndex {
    uint256[] slots;
    mapping(uint256 => uint256[2]) rounds;
    mapping(address => uint256[3]) book;
    mapping(address => uint256) balance;

    function checkDynamicArray(address user, uint256 amount, uint256 epoch) public {
        slots.push(0);
        slots.push(0);
        balance[user] = amount;
        slots[epoch % 2] = 1;
        assert(balance[user] == amount);
    }

    function checkArrayInMapping(address user, uint256 amount, uint256 epoch) public {
        balance[user] = amount;
        rounds[7][epoch % 2] = 1;
        assert(balance[user] == amount);
    }

    function checkBoolIndex(address user, address other, uint256 amount, uint256 x) public {
        balance[user] = amount;
        uint256 i;
        assembly {
            i := lt(x, 5)
        }
        book[other][i] = 7;
        assert(balance[user] == amount);
    }

    // `epoch % 2 == 1`.
    function checkElementsAreDistinct(uint256 epoch) public {
        rounds[7][1] = 1;
        rounds[7][epoch % 2] = 2;
        assert(rounds[7][1] == 1);
    }
}

contract SymbolicChosenPointer {
    struct Pool {
        uint256 reserve;
        uint256 volume;
    }

    mapping(address => Pool) pools;
    mapping(address => uint256) balance;
    Pool main;

    function checkChosenPoolsKeepBalance(
        address user,
        address x,
        address y,
        uint256 amount,
        bool flip
    ) public {
        balance[user] = amount;
        Pool storage a = pools[x];
        Pool storage b = pools[y];
        (Pool storage from, Pool storage to) = flip ? (a, b) : (b, a);
        from.volume = 7;
        to.volume = 8;
        assert(balance[user] == amount);
    }

    function checkMainOrPoolKeepsBalance(address user, address x, uint256 amount, bool useMain)
        public
    {
        balance[user] = amount;
        Pool storage pool = pools[x];
        Pool storage target = useMain ? main : pool;
        target.volume = 1;
        assert(balance[user] == amount);
    }

    // `x == y`.
    function checkChosenPoolsAreDistinct(address x, address y, bool flip) public {
        Pool storage a = pools[x];
        Pool storage b = pools[y];
        (Pool storage from, Pool storage to) = flip ? (a, b) : (b, a);
        from.volume = 7;
        to.volume = 8;
        assert(from.volume == 7);
    }
}

contract SymbolicFoldedArrayEntry {
    mapping(uint256 => mapping(uint256 => uint256[4])) values;

    // `a == 7`, `b == 9` and `i == j`.
    function checkEntriesAreDistinct(uint256 a, uint256 b, uint256 i, uint256 j) public {
        require(i < 4 && j < 4);
        values[7][9][i] = 1;
        values[a][b][j] = 2;
        assert(values[7][9][i] == 1);
    }
}
"#,
    );

    // No source spells the key of `RESERVE`, whose slot the optimizer folds.
    prj.add_lib(
        "book/Book.sol",
        r#"
library Accounts {
    address internal constant RESERVE = address(uint160(uint256(keccak256("book.reserve"))));
}
"#,
    );
    prj.add_test(
        "SymbolicChosenFoldedKey.t.sol",
        r#"
import {Accounts} from "../lib/book/Book.sol";

contract SymbolicChosenFoldedKey {
    struct Position {
        uint256 assets;
        uint256 debt;
    }

    mapping(address => Position) positions;

    // `owner == RESERVE` and `isReserve`.
    function checkOtherDebt(address owner, address other, bool isReserve) public {
        require(owner != other);
        Position storage reserve = positions[Accounts.RESERVE];
        Position storage position = positions[other];
        positions[owner].debt = 5;
        (isReserve ? reserve : position).debt = 7;
        assert(positions[owner].debt == 5);
    }
}
"#,
    );

    assert_symbolic_witness(cmd.args(symbolic_contract("SymbolicFixedArrayIndex")))
        .failure()
        .stdout_eq(str![[r#"
...
Ran 7 tests for test/SymbolicStorageKeys.t.sol:SymbolicFixedArrayIndex
[PASS] checkArrayWriteKeepsBalance(address,uint256,uint256,uint256) ([METRICS])
[PASS] checkBalanceWriteKeepsArray(address,uint256,uint256) ([METRICS])
[PASS] checkBookWriteKeepsClaims(address,address,uint256,uint256,uint256) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkBooksAreDistinct(uint256,uint256,uint256) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkElementsAreDistinct(uint256,uint256) ([METRICS])
[PASS] checkHashedIndexKeepsBalance(address,uint256,uint256) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkRawIndexReachesNoBalance(address,uint256) ([METRICS])
Suite result: FAILED. 4 passed; 3 failed; 0 skipped; [ELAPSED]
...
"#]]);
    assert_symbolic_witness(cmd.forge_fuse().args(symbolic_contract("SymbolicListTail")))
        .failure()
        .stdout_eq(str![[r#"
...
Ran 4 tests for test/SymbolicStorageKeys.t.sol:SymbolicListTail
[PASS] checkHashedIndexKeepsBalance(address,address,uint256,uint256) ([METRICS])
[PASS] checkPushAfterWriteKeepsBalance(address,address,uint256,uint256) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkSwapAndPopKeepsFirst(address,address,uint256) ([METRICS])
[PASS] checkSwapAndPopKeepsOtherList(address,address,uint256) ([METRICS])
Suite result: FAILED. 3 passed; 1 failed; 0 skipped; [ELAPSED]
...
"#]]);
    assert_symbolic_witness(cmd.forge_fuse().args(symbolic_contract("SymbolicOneBitIndex")))
        .failure()
        .stdout_eq(str![[r#"
...
Ran 4 tests for test/SymbolicStorageKeys.t.sol:SymbolicOneBitIndex
[PASS] checkArrayInMapping(address,uint256,uint256) ([METRICS])
[PASS] checkBoolIndex(address,address,uint256,uint256) ([METRICS])
[PASS] checkDynamicArray(address,uint256,uint256) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkElementsAreDistinct(uint256) ([METRICS])
Suite result: FAILED. 3 passed; 1 failed; 0 skipped; [ELAPSED]
...
"#]]);
    assert_symbolic_witness(cmd.forge_fuse().args(symbolic_contract("SymbolicChosenPointer")))
        .failure()
        .stdout_eq(str![[r#"
...
Ran 3 tests for test/SymbolicStorageKeys.t.sol:SymbolicChosenPointer
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkChosenPoolsAreDistinct(address,address,bool) ([METRICS])
[PASS] checkChosenPoolsKeepBalance(address,address,address,uint256,bool) ([METRICS])
[PASS] checkMainOrPoolKeepsBalance(address,address,uint256,bool) ([METRICS])
Suite result: FAILED. 2 passed; 1 failed; 0 skipped; [ELAPSED]
...
"#]]);

    // The optimizer folds the slot of `values[7][9]` into a constant that is no fixed slot.
    prj.update_config(|config| config.optimizer = Some(true));
    assert_symbolic_witness(cmd.forge_fuse().args(symbolic_contract("SymbolicFoldedArrayEntry")))
        .failure()
        .stdout_eq(str![[r#"
...
Ran 1 test for test/SymbolicStorageKeys.t.sol:SymbolicFoldedArrayEntry
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkEntriesAreDistinct(uint256,uint256,uint256,uint256) ([METRICS])
Suite result: FAILED. 0 passed; 1 failed; 0 skipped; [ELAPSED]
...
"#]]);
    // Nor is the slot for a key that no search finds, so the words of the two slots decide.
    assert_symbolic(cmd.forge_fuse().args(symbolic_contract("SymbolicChosenFoldedKey")))
        .failure()
        .stdout_eq(str![[r#"
...
Ran 1 test for test/SymbolicChosenFoldedKey.t.sol:SymbolicChosenFoldedKey
[FAIL: incomplete symbolic execution ([..]] checkOtherDebt(address,address,bool) ([METRICS])
Suite result: FAILED. 0 passed; 1 failed; 0 skipped; [ELAPSED]
...
"#]]);
}

// Only a search finds the inputs of a hash. It tries many of them before it changes another
// argument, whichever entry the test writes first.
#[forgetest_init]
fn symbolic_search_varies_hash_inputs_fastest(prj: _, cmd: _) {
    // The optimizer folds the slot of `values[7][9]` into a constant.
    prj.update_config(|config| config.optimizer = Some(true));
    prj.add_test(
        "SymbolicHashInputSearch.t.sol",
        r#"
contract SymbolicHashInputSearch {
    mapping(uint256 => mapping(uint256 => uint256[4])) values;

    // `a == 7`, `b == 9` and `i == j`.
    function checkEntriesAreDistinct(uint256 a, uint256 b, uint256 i, uint256 j) public {
        values[a][b][i] = 1;
        values[7][9][j] = 2;
        assert(values[a][b][i] == 1);
    }

    // `a == 7`, `b == 9` and `i == j`.
    function checkHashesAreDistinct(uint256 a, uint256 b, uint256 i, uint256 j) public pure {
        require(i < 8 && j < 8);
        unchecked {
            uint256 slot = uint256(keccak256(abi.encode(a, b))) + i;
            assert(slot != uint256(keccak256(abi.encode(uint256(7), uint256(9)))) + j);
        }
    }
}
"#,
    );

    assert_symbolic_witness(cmd.args(symbolic_contract("SymbolicHashInputSearch")))
        .failure()
        .stdout_eq(str![[r#"
...
Ran 2 tests for test/SymbolicHashInputSearch.t.sol:SymbolicHashInputSearch
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkEntriesAreDistinct(uint256,uint256,uint256,uint256) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkHashesAreDistinct(uint256,uint256,uint256,uint256) ([METRICS])
Suite result: FAILED. 0 passed; 2 failed; 0 skipped; [ELAPSED]
...
"#]]);
}

// A symbolic Keccak compared with a hash computed during the run, or with a symbolic Keccak over a
// different input length, is decided by its input instead of a free alias. The optimizer folds the
// slots of `balances[KEY]` and `nested[KEY][1]` into constants. The storage layout and source
// literals give them their preimages, so a write through a symbolic key still reaches them, also
// when a proxy delegates to the contract whose code holds the folded slot.
#[forgetest_init]
fn symbolic_keccak_known_preimage_bases_do_not_alias(prj: _, cmd: _) {
    prj.update_config(|config| config.optimizer = Some(true));
    prj.add_test(
        "SymbolicKeccakPreimage.t.sol",
        r#"
contract SymbolicKeccakPreimage {
    address constant KEY = address(0xD00D);

    mapping(address => uint256) balances;
    address[] holders;
    mapping(address => uint256[]) deposits;
    mapping(string => uint256) names;
    FoldedNested proxy;

    constructor() {
        holders.push(address(1));
        holders.push(address(2));
        new FixedSlot();
        proxy = FoldedNested(address(new DelegatingProxy(address(new FoldedNested()))));
    }

    function checkArrayElementSurvivesMappingWrite(address who, uint256 amount, uint256 i) public {
        require(i < holders.length);
        address before = holders[i];
        balances[who] = amount;
        assert(holders[i] == before);
    }

    function checkNestedArraySurvivesMappingWrite(
        address user,
        address who,
        uint256 value,
        uint256 amount
    ) public {
        deposits[user].push(value);
        uint256 before = deposits[user][0];
        balances[who] = amount;
        assert(deposits[user][0] == before);
    }

    function checkKnownKeccakPreimage(uint256 x) public pure {
        assert(keccak256(abi.encode(x)) != keccak256(abi.encode(uint256(42))));
    }

    // A common offset on two hashes, as in `keccak(key, slot) + 1`, keeps them distinct.
    function checkKeccakPlusOffsetDiffers(uint256 a, uint256 b) public pure {
        require(a != b);
        assert(uint256(keccak256(abi.encode(a))) + 1 != uint256(keccak256(abi.encode(b))) + 1);
    }

    function checkKeccakPlusOffsetCanCollide(uint256 a, uint256 b) public pure {
        assert(uint256(keccak256(abi.encode(a))) + 1 != uint256(keccak256(abi.encode(b))) + 1);
    }

    // The pinned key folds to a constant slot that must still alias the symbolic-key write.
    function checkPinnedKeyAliasesSymbolicWrite(address who) public {
        require(who == address(4));
        balances[who] = 39;
        assert(balances[who] != 39);
    }

    // The literal key hashes a 34-byte preimage that must still alias the symbolic-key write.
    /// forge-config: default.symbolic.default_bytes_lengths = [2]
    function checkStringKeyAliasesLiteralRead(string memory k) public {
        names[k] = 5;
        assert(names["ab"] != 5);
    }

    function checkFoldedConstantKeySlotAliases(address who) public {
        balances[who] = 5;
        assert(balances[KEY] == 0);
    }

    function checkFoldedNestedConstantKeySlotAliases(address who, uint256 id) public {
        proxy.write(who, id);
        assert(proxy.readFolded() == 0);
    }
}

contract FoldedNested {
    address constant KEY = address(0xD00D);

    mapping(address => mapping(uint256 => uint256)) nested;

    function write(address who, uint256 id) external {
        nested[who][id] = 3;
    }

    function readFolded() external view returns (uint256) {
        return nested[KEY][1];
    }
}

// The nested[KEY][1] entry above is also the declared slot of an unrelated contract.
contract FixedSlot layout at 0xe630a7a43cc9c09210962c79a00952852b06f41e70dc0c6b5692d61f040d24bb {
    uint256 public value;
}

contract DelegatingProxy {
    address immutable implementation;

    constructor(address implementation_) {
        implementation = implementation_;
    }

    fallback() external {
        address target = implementation;
        assembly {
            calldatacopy(0, 0, calldatasize())
            let ok := delegatecall(gas(), target, 0, calldatasize(), 0, 0)
            returndatacopy(0, 0, returndatasize())
            if iszero(ok) { revert(0, returndatasize()) }
            return(0, returndatasize())
        }
    }
}
"#,
    );

    assert_symbolic(cmd.args(symbolic_contract("SymbolicKeccakPreimage")))
        .failure()
        .stdout_eq(str![[r#"
...
Ran 9 tests for test/SymbolicKeccakPreimage.t.sol:SymbolicKeccakPreimage
[PASS] checkArrayElementSurvivesMappingWrite(address,uint256,uint256) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] calldata=0x622f5688000000000000000000000000000000000000000000000000000000000000d00d args=[0x000000000000000000000000000000000000D00d]] checkFoldedConstantKeySlotAliases(address) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] calldata=[..] args=[0x000000000000000000000000000000000000D00d, 1]] checkFoldedNestedConstantKeySlotAliases(address,uint256) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [..]] checkKeccakPlusOffsetCanCollide(uint256,uint256) ([METRICS])
[PASS] checkKeccakPlusOffsetDiffers(uint256,uint256) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] calldata=0x4df8b26f000000000000000000000000000000000000000000000000000000000000002a args=[42]] checkKnownKeccakPreimage(uint256) ([METRICS])
[PASS] checkNestedArraySurvivesMappingWrite(address,address,uint256,uint256) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] calldata=[..] args=[0x0000000000000000000000000000000000000004]] checkPinnedKeyAliasesSymbolicWrite(address) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] calldata=[..] args=["ab"]] checkStringKeyAliasesLiteralRead(string) ([METRICS])
Suite result: FAILED. 3 passed; 6 failed; 0 skipped; [ELAPSED]
...
"#]]);
}

// A custom layout base can name a folded entry in an independent namespace of the same contract.
#[forgetest_init]
fn symbolic_custom_layout_can_share_a_folded_slot(prj: _, cmd: _) {
    prj.update_config(|config| config.optimizer = Some(true));
    prj.add_test(
        "CustomLayout.t.sol",
        r#"
contract CustomLayout layout at 0xfec507784df8a9f4fe69ac9195e2b98d84aca62ba859568d86694ac851a8eaa6 {
    // This base equals the entry for (address(0xD00D), 1) in the mapping below.
    uint256 public value;

    /// @custom:storage-location erc7201:example.storage.ERC20
    struct Store { mapping(address => mapping(uint256 => uint256)) entries; }

    function store() private pure returns (Store storage s) {
        assembly { s.slot := 0x792b309ed1024743406dc085f9859a5c6895fd893b6d7dafa1a05c10ff9c8f00 }
    }

    function write(address owner, uint256 id) external {
        store().entries[owner][id] = 3;
    }

    function readFolded() external view returns (uint256) {
        return store().entries[address(0xD00D)][1];
    }
}

contract SymbolicCustomLayout {
    CustomLayout target = new CustomLayout();

    function checkFoldedRead(address owner, uint256 id) public {
        target.write(owner, id);
        assert(target.readFolded() == 0);
    }
}
"#,
    );
    assert_symbolic(cmd.args(symbolic_contract("SymbolicCustomLayout")))
        .failure()
        .stdout_eq(str![[r#"
...
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] calldata=[..] args=[0x000000000000000000000000000000000000D00d, 1]] checkFoldedRead(address,uint256) ([METRICS])
...
"#]]);
}

// The members of an ERC-7201 namespace are fixed slots the storage layout declares, so accessing
// them skips the nested folded-mapping search. With a nested mapping in the namespace and many
// source literals, the search would exhaust its budget and leave every run incomplete.
#[forgetest_init]
fn symbolic_erc7201_member_slot_skips_folded_mapping_search(prj: _, cmd: _) {
    add_literals(&prj, "Literals", 600);
    prj.add_test(
        "SymbolicNamespacedToken.t.sol",
        r#"
import "forge-std/Test.sol";

contract NamespacedToken {
    /// @custom:storage-location erc7201:example.storage.ERC20
    struct ERC20Storage {
        mapping(address => uint256) balances;
        mapping(address => mapping(address => uint256)) allowances;
        uint256 totalSupply;
    }

    /// @custom:storage-location erc7201:example.Config
    struct ConfigStorage {
        bool paused;
    }

    // keccak256(abi.encode(uint256(keccak256("example.storage.ERC20")) - 1)) & ~bytes32(uint256(0xff))
    bytes32 private constant ERC20_LOCATION = 0x792b309ed1024743406dc085f9859a5c6895fd893b6d7dafa1a05c10ff9c8f00;
    // keccak256(abi.encode(uint256(keccak256("example.Config")) - 1)) & ~bytes32(uint256(0xff))
    bytes32 private constant CONFIG_LOCATION = 0xad5f12b6f2da3f140fa73432525af77e82ef6cf189251aab860ba0f4444fa300;

    function _erc20() private pure returns (ERC20Storage storage $) {
        assembly {
            $.slot := ERC20_LOCATION
        }
    }

    function _config() private pure returns (ConfigStorage storage $) {
        assembly {
            $.slot := CONFIG_LOCATION
        }
    }

    function isPaused() external view returns (bool) {
        return _config().paused;
    }

    function balanceOf(address account) external view returns (uint256) {
        return _erc20().balances[account];
    }

    function totalSupply() external view returns (uint256) {
        return _erc20().totalSupply;
    }

    function transfer(address to, uint256 value) external {
        require(!_config().paused);
        ERC20Storage storage $ = _erc20();
        uint256 fromBalance = $.balances[msg.sender];
        require(fromBalance >= value);
        unchecked {
            $.balances[msg.sender] = fromBalance - value;
            $.balances[to] += value;
        }
    }
}

contract SymbolicNamespacedToken is Test {
    // Nested mapping on the test contract: without skipping globally registered ERC-7201 slots in
    // `resolve_nested`, pushing `CONFIG_LOCATION` here via `vm.load` would search this mapping
    // across all 600 literals.
    mapping(uint256 => mapping(uint256 => uint256)) internal records;
    NamespacedToken token;

    bytes32 private constant CONFIG_LOCATION =
        0xad5f12b6f2da3f140fa73432525af77e82ef6cf189251aab860ba0f4444fa300;

    function setUp() public {
        token = new NamespacedToken();
        vm.setArbitraryStorage(address(token));
    }

    function checkTransferKeepsOthers(address from, address to, address other, uint256 value) public {
        vm.load(address(token), CONFIG_LOCATION);
        require(!token.isPaused());
        require(from != to && other != from && other != to);
        uint256 supply = token.totalSupply();
        uint256 fromBalance = token.balanceOf(from);
        uint256 toBalance = token.balanceOf(to);
        uint256 otherBalance = token.balanceOf(other);
        require(fromBalance <= supply && toBalance <= supply - fromBalance && value <= fromBalance);
        vm.prank(from);
        token.transfer(to, value);
        assertEq(token.balanceOf(from), fromBalance - value);
        assertEq(token.balanceOf(to), toBalance + value);
        assertEq(token.balanceOf(other), otherBalance);
        assertEq(token.totalSupply(), supply);
    }

    function checkTransferKeepsReceiver(address from, address to, uint256 value) public {
        require(!token.isPaused());
        require(from != to);
        uint256 toBalance = token.balanceOf(to);
        vm.prank(from);
        token.transfer(to, value);
        assertEq(token.balanceOf(to), toBalance);
    }
}
"#,
    );

    assert_symbolic(cmd.args(symbolic_contract("SymbolicNamespacedToken"))).failure().stdout_eq(
        str![[r#"
...
Ran 2 tests for test/SymbolicNamespacedToken.t.sol:SymbolicNamespacedToken
[PASS] checkTransferKeepsOthers(address,address,address,uint256) ([METRICS])
[FAIL: [..]; counterexample: [..]] checkTransferKeepsReceiver(address,address,uint256) ([METRICS])
Suite result: FAILED. 1 passed; 1 failed; 0 skipped; [ELAPSED]
...
"#]],
    );
}

// Every call through an EIP-1967 proxy reads the implementation slot, and a UUPS implementation
// pushes it, so the slot is a large constant of a contract with a nested mapping. It is
// `keccak256(label) - 1`, never a folded nested mapping entry, so it skips the search. With many
// source literals, the search would exhaust its budget and leave every run incomplete.
#[forgetest_init]
fn symbolic_eip1967_slot_skips_folded_mapping_search(prj: _, cmd: _) {
    add_literals(&prj, "Literals", 600);
    prj.add_test(
        "SymbolicProxiedToken.t.sol",
        r#"
import "forge-std/Test.sol";

// bytes32(uint256(keccak256("eip1967.proxy.implementation")) - 1)
bytes32 constant IMPLEMENTATION_SLOT = 0x360894a13ba1a3210667c828492db98dca3e2076cc3735a920a3ca505d382bbc;

contract UupsToken {
    mapping(address => uint256) public balanceOf;
    mapping(address => mapping(address => uint256)) public allowance;

    function proxiableUUID() external pure returns (bytes32) {
        return IMPLEMENTATION_SLOT;
    }

    function transfer(address to, uint256 value) external {
        uint256 fromBalance = balanceOf[msg.sender];
        require(fromBalance >= value);
        unchecked {
            balanceOf[msg.sender] = fromBalance - value;
            balanceOf[to] += value;
        }
    }
}

contract Proxy {
    constructor(address implementation) {
        assembly {
            sstore(IMPLEMENTATION_SLOT, implementation)
        }
    }

    fallback() external {
        assembly {
            calldatacopy(0, 0, calldatasize())
            let ok := delegatecall(gas(), sload(IMPLEMENTATION_SLOT), 0, calldatasize(), 0, 0)
            returndatacopy(0, 0, returndatasize())
            if iszero(ok) { revert(0, returndatasize()) }
            return(0, returndatasize())
        }
    }
}

contract SymbolicProxiedToken is Test {
    UupsToken token;

    function setUp() public {
        address proxy = address(new Proxy(address(new UupsToken())));
        bytes32 implementation = vm.load(proxy, IMPLEMENTATION_SLOT);
        vm.setArbitraryStorage(proxy);
        vm.store(proxy, IMPLEMENTATION_SLOT, implementation);
        token = UupsToken(proxy);
    }

    function checkTransferKeepsOthers(address from, address to, address other, uint256 value) public {
        require(from != to && other != from && other != to);
        uint256 fromBalance = token.balanceOf(from);
        uint256 toBalance = token.balanceOf(to);
        uint256 otherBalance = token.balanceOf(other);
        require(value <= fromBalance && toBalance <= type(uint256).max - value);
        vm.prank(from);
        token.transfer(to, value);
        assertEq(token.balanceOf(from), fromBalance - value);
        assertEq(token.balanceOf(to), toBalance + value);
        assertEq(token.balanceOf(other), otherBalance);
    }
}
"#,
    );

    assert_symbolic(cmd.args(symbolic_contract("SymbolicProxiedToken"))).success().stdout_eq(str![
        [r#"
...
Ran 1 test for test/SymbolicProxiedToken.t.sol:SymbolicProxiedToken
[PASS] checkTransferKeepsOthers(address,address,address,uint256) ([METRICS])
Suite result: ok. 1 passed; 0 failed; 0 skipped; [ELAPSED]
...
"#]
    ]);
}

// Each solver model takes the `assert(false)` branch with a nonzero unwritten balance, but the
// concrete replay reads zero and runs out of gas in a loop, at the SSTORE sentry, or while
// expanding memory. The engine does not model gas, so those halts do not confirm the model and
// the run must report incomplete. A replay that failed a soft assertion before running out of
// gas still confirms it, and so does a modeled memory-limit halt that replays as out of gas at the
// same instruction, but not one whose replay runs out of gas elsewhere or within the limit.
#[forgetest_init]
fn symbolic_replay_out_of_gas_is_incomplete(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicReplayOutOfGas.t.sol",
        r#"
contract SymbolicReplayOutOfGas {
    mapping(address => uint256) balanceOf;

    function checkReplayOutOfGas(address owner) public view {
        if (balanceOf[owner] == 0) {
            uint256 acc;
            for (uint256 i; i < 5000; i++) {
                acc += i;
            }
            require(acc != 1);
            return;
        }
        assert(false);
    }

    function checkReplayOutOfGasBeforeMemoryHalt(address owner) public view {
        if (balanceOf[owner] == 0) {
            uint256 acc;
            for (uint256 i; i < 5000; i++) {
                acc += i;
            }
            require(acc != 1);
            return;
        }
        assembly {
            mstore(0x10000000000, 1)
        }
    }

    function checkReplayOutOfGasAtMemoryHalt(address owner) public view {
        uint256 offset = balanceOf[owner] == 0 ? 0x100000 : 0x10000000000;
        assembly {
            mstore(offset, 1)
        }
    }
}
"#,
    );

    prj.add_test(
        "SymbolicReplayGasHalts.t.sol",
        r#"
interface Vm {
    function assertTrue(bool condition) external pure;
}

contract SymbolicReplayGasHalts {
    Vm constant vm = Vm(0x7109709ECfa91a80626fF3989D68f67F5b1DD12D);

    mapping(address => uint256) balanceOf;
    uint256 counter;

    function checkReplaySstoreOutOfGas(address owner) public {
        if (balanceOf[owner] == 0) {
            for (uint256 i; i < 5000; i++) {
                counter = i + 1;
            }
            return;
        }
        assert(false);
    }

    function checkReplayMemoryOutOfGas(address owner) public view {
        if (balanceOf[owner] == 0) {
            assembly {
                mstore(0x100000, 1)
            }
            return;
        }
        assert(false);
    }

    /// forge-config: default.assertions_revert = false
    function checkSoftAssertThenOutOfGas(uint256 x) public pure {
        vm.assertTrue(x != 7);
        assembly {
            mstore(0x100000, 1)
        }
    }
}
"#,
    );

    prj.add_test(
        "SymbolicReplayMemoryLimit.t.sol",
        r#"
contract SymbolicReplayMemoryLimit {
    function checkNewBytes(uint256 n) public pure {
        bytes memory b = new bytes(n);
        assert(b.length == n);
    }
}
"#,
    );

    assert_symbolic(cmd.args([
        "test",
        "--symbolic",
        "--match-contract",
        "^(SymbolicReplayOutOfGas|SymbolicReplayGasHalts)$",
        "--gas-limit",
        "300000",
    ]))
    .failure()
    .stdout_eq(
        str![[r#"
...
Ran 3 tests for test/SymbolicReplayOutOfGas.t.sol:SymbolicReplayOutOfGas
[FAIL: incomplete symbolic execution (Error): symbolic counterexample did not replay: ran out of gas] checkReplayOutOfGas(address) ([METRICS])
[FAIL: incomplete symbolic execution (Error): symbolic counterexample did not replay: ran out of gas] checkReplayOutOfGasAtMemoryHalt(address) ([METRICS])
[FAIL: incomplete symbolic execution (Error): symbolic counterexample did not replay: ran out of gas] checkReplayOutOfGasBeforeMemoryHalt(address) ([METRICS])
Suite result: FAILED. 0 passed; 3 failed; 0 skipped; [ELAPSED]

Ran 3 tests for test/SymbolicReplayGasHalts.t.sol:SymbolicReplayGasHalts
[FAIL: incomplete symbolic execution (Error): symbolic counterexample did not replay: ran out of gas] checkReplayMemoryOutOfGas(address) ([METRICS])
[FAIL: incomplete symbolic execution (Error): symbolic counterexample did not replay: ran out of gas] checkReplaySstoreOutOfGas(address) ([METRICS])
[FAIL: EvmError: MemoryOOG; counterexample: 		[SENDER] [SENDER] calldata=[..] args=[7]] checkSoftAssertThenOutOfGas(uint256) ([METRICS])
Suite result: FAILED. 0 passed; 3 failed; 0 skipped; [ELAPSED]
...
"#]]
        .unordered(),
    );

    // Concrete execution charges copy gas before it checks `memory_limit`, so the modeled
    // memory-limit halt replays as out of gas and still confirms and minimizes the model.
    assert_symbolic(cmd.forge_fuse().args(symbolic_contract("SymbolicReplayMemoryLimit")))
    .failure()
    .stdout_eq(str![[r#"
...
Ran 1 test for test/SymbolicReplayMemoryLimit.t.sol:SymbolicReplayMemoryLimit
[FAIL: EvmError: OutOfGas; counterexample: 		[SENDER] [SENDER] calldata=[..] args=[11453013985 [1.145e10]]] checkNewBytes(uint256) ([METRICS])
Suite result: FAILED. 0 passed; 1 failed; 0 skipped; [ELAPSED]
...
"#]]);
}

// A constant slot whose top 128 bits are all zeros or all ones, read in assembly, is a fixed slot,
// not a folded nested mapping entry, so it is not searched against the layout's nested mappings.
// The 256 branches add enough candidate keys that the search would exhaust its budget. The default
// profile is unoptimized, so solc pushes the owner slot whole instead of as `not(0x8b78c6d8)`.
#[forgetest_init]
fn symbolic_non_hash_constant_slot_skips_folded_mapping_search(prj: _, cmd: _) {
    let branches: String =
        (0..256).map(|i| format!("        if (x == {}) return {i};\n", 1000 + i)).collect();
    prj.add_test(
        "SymbolicNonHashConstantSlot.t.sol",
        &format!(
            r#"
contract ConstantSlotCounter {{
    struct Buckets {{
        mapping(uint256 => uint256) a;
        mapping(uint256 => uint256) b;
        mapping(uint256 => uint256) c;
        mapping(uint256 => uint256) d;
    }}

    mapping(uint256 => Buckets) buckets;

    function add(uint256 amount) external {{
        assembly {{
            sstore(0x05345cdf77eb68f44c, add(sload(0x05345cdf77eb68f44c), amount))
        }}
    }}

    function total() external view returns (uint256 value) {{
        assembly {{
            value := sload(0x05345cdf77eb68f44c)
        }}
    }}

    function setOwner(address owner) external {{
        assembly {{
            sstore(0xffffffffffffffffffffffffffffffffffffffffffffffffffffffff74873927, owner)
        }}
    }}

    function getOwner() external view returns (address owner) {{
        assembly {{
            owner := sload(0xffffffffffffffffffffffffffffffffffffffffffffffffffffffff74873927)
        }}
    }}

    function index(uint256 x) external pure returns (uint256) {{
{branches}        return type(uint256).max;
    }}
}}

contract SymbolicNonHashConstantSlot {{
    ConstantSlotCounter counter = new ConstantSlotCounter();

    function checkAddSetsTotal(uint256 amount) public {{
        counter.add(amount);
        assert(counter.total() == amount);
    }}

    function checkAddChangesTotal(uint256 amount) public {{
        counter.add(amount);
        assert(counter.total() != amount);
    }}

    function checkSetOwnerSetsOwner(address owner) public {{
        counter.setOwner(owner);
        assert(counter.getOwner() == owner);
    }}
}}
"#
        ),
    );

    assert_symbolic_witness(cmd.args(symbolic_contract("SymbolicNonHashConstantSlot")))
    .failure()
    .stdout_eq(str![[r#"
...
Ran 3 tests for test/SymbolicNonHashConstantSlot.t.sol:SymbolicNonHashConstantSlot
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkAddChangesTotal(uint256) ([METRICS])
[PASS] checkAddSetsTotal(uint256) ([METRICS])
[PASS] checkSetOwnerSetsOwner(address) ([METRICS])
Suite result: FAILED. 2 passed; 1 failed; 0 skipped; [ELAPSED]
...
"#]]);
}

// A build without storage layouts after an edit keeps the cached symbolic profile, so the next
// symbolic run must recompile the artifacts it wrote without layouts.
#[forgetest_init]
fn symbolic_recompiles_cached_artifacts_without_storage_layouts(prj: _, cmd: _) {
    prj.update_config(|config| {
        config.optimizer = Some(true);
        config.ast = true;
    });
    // A source without contracts has an artifact without a layout, which must stay cached.
    prj.add_source("Helpers.sol", "function five() pure returns (uint256) { return 5; }");
    let source = format!(
        "import {{five}} from \"../src/Helpers.sol\";\n{FOLDED_STORE}{}",
        folded_store_test("SymbolicStaleLayout"),
    );
    prj.add_test("SymbolicStaleLayout.t.sol", &source);
    let args = symbolic_contract("SymbolicStaleLayout");
    let failure = str![[r#"
...
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkFoldedSlotAliases(uint256) ([METRICS])
...
"#]];
    assert_symbolic_witness(cmd.args(args)).failure().stdout_eq(failure.clone());

    prj.add_test("SymbolicStaleLayout.t.sol", &format!("{source}// Edited.\n"));
    cmd.forge_fuse().arg("build").assert_success();

    assert_symbolic_witness(cmd.forge_fuse().args(args)).failure().stdout_eq(failure);

    // The recompiled artifacts have layouts, so the next run reuses them.
    assert_symbolic_witness(cmd.forge_fuse().args(args)).failure().stdout_eq(str![[r#"
No files changed, compilation skipped

Ran 1 test for test/SymbolicStaleLayout.t.sol:SymbolicStaleLayout
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkFoldedSlotAliases(uint256) ([METRICS])
...
"#]]);
}

// Tests that inline config makes symbolic need the storage layouts as much as `--symbolic` runs, in
// either spelling of a key: a layout tells that the folded slot is an entry of `limits`, which a
// write through a symbolic key reaches.
#[forgetest_init]
fn symbolic_inline_config_requests_storage_layouts(prj: _, cmd: _) {
    prj.update_config(|config| config.optimizer = Some(true));
    prj.add_source(
        "Accounts.sol",
        r#"
contract Accounts {
    mapping(uint256 => uint256) limits;

    function setLimit(uint256 account, uint256 amount) external {
        limits[account] = amount;
    }

    function fixedLimit() external view returns (uint256) {
        return limits[62837400007];
    }
}
"#,
    );

    for (key, test) in [("enabled", "checkLimit"), ("use-fuzz-corpus", "testFuzz_checkLimit")] {
        prj.add_test(
            "SymbolicInlineLayout.t.sol",
            &format!(
                r#"
import {{Accounts}} from "../src/Accounts.sol";

/// forge-config: default.symbolic.{key} = true
contract SymbolicInlineLayout {{
    Accounts accounts = new Accounts();

    function {test}(uint256 account) public {{
        accounts.setLimit(account, 1);
        assert(accounts.fixedLimit() == 0);
    }}
}}
"#
            ),
        );

        assert_symbolic_engine(cmd.forge_fuse().arg("test")).failure().stdout_eq(str![[r#"
...
Ran 1 test for test/SymbolicInlineLayout.t.sol:SymbolicInlineLayout
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] calldata=[..] args=[62837400007 [6.283e10]]] [..]checkLimit(uint256) ([METRICS])
Suite result: FAILED. 0 passed; 1 failed; 0 skipped; [ELAPSED]
...
"#]]);
    }
}

// A filtered symbolic run must only recompile the artifacts of the compiler profiles it uses, or
// the cache keeps pointing at deleted artifacts of other profiles and every run recompiles. The
// kept artifact of the other profile has no layout, so it must take the default profile's layout.
#[forgetest_init]
fn symbolic_keeps_cached_artifacts_of_other_profiles(prj: _, cmd: _) {
    prj.update_config(|config| {
        config.optimizer = Some(true);
        config.ast = true;
        config.additional_compiler_profiles = vec![SettingsOverrides {
            name: "cancun".to_string(),
            via_ir: None,
            evm_version: Some(EvmVersion::Cancun),
            optimizer: None,
            optimizer_runs: None,
            bytecode_hash: None,
        }];
        config.compilation_restrictions = vec![CompilationRestrictions {
            paths: "test/Cancun.t.sol".parse().unwrap(),
            version: None,
            compiler: None,
            via_ir: None,
            bytecode_hash: None,
            min_optimizer_runs: None,
            optimizer_runs: None,
            max_optimizer_runs: None,
            min_evm_version: None,
            evm_version: None,
            max_evm_version: Some(EvmVersion::Cancun),
        }];
    });
    let source = format!("{FIVE}{FOLDED_STORE}");
    prj.add_source("FoldedStore.sol", &source);
    prj.add_test(
        "Default.t.sol",
        r#"
import {FoldedStore} from "../src/FoldedStore.sol";

interface Vm {
    function deployCode(string calldata artifactPath) external returns (address);
}

contract SymbolicDefaultProfile {
    Vm constant vm = Vm(address(uint160(uint256(keccak256("hevm cheat code")))));
    FoldedStore store = FoldedStore(vm.deployCode("FoldedStore.sol:FoldedStore:cancun"));

    function checkFoldedSlotAliases(uint256 key) public {
        store.set(key, 1);
        assert(store.readFive() == 0);
    }
}
"#,
    );
    prj.add_test(
        "Cancun.t.sol",
        r#"
import {FoldedStore} from "../src/FoldedStore.sol";

contract CancunProfile {
    FoldedStore store = new FoldedStore();
}
"#,
    );
    let failure = str![[r#"
...
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkFoldedSlotAliases(uint256) ([METRICS])
...
"#]];
    assert_symbolic_witness(cmd.args(["test", "--symbolic"])).failure().stdout_eq(failure.clone());

    prj.add_source("FoldedStore.sol", &format!("{source}// Edited.\n"));
    cmd.forge_fuse().arg("build").assert_success();

    let args = ["test", "--symbolic", "--match-path", "test/Default.t.sol"];
    assert_symbolic_witness(cmd.forge_fuse().args(args)).failure().stdout_eq(failure).stderr_eq(
        str![[r#"
Recompiling cached artifacts without storage layouts...
...
"#]],
    );
    assert_symbolic_witness(cmd.forge_fuse().args(args)).failure().stdout_eq(str![[r#"
No files changed, compilation skipped
...
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkFoldedSlotAliases(uint256) ([METRICS])
...
"#]]);
}

// When filtered roots hit solc error 2449, the retry compiles every root and can select another
// solc version, so the stale artifacts of that compilation must be recompiled.
#[forgetest_init]
fn symbolic_recompiles_cached_artifacts_after_source_order_fallback(prj: _, cmd: _) {
    prj.update_config(|config| {
        config.solc = None;
        config.optimizer = Some(true);
        config.ast = true;
    });
    let source = format!("pragma solidity ^0.8.24;\n{FIVE}{FOLDED_STORE}");
    prj.add_source("FoldedStore.sol", &source);
    prj.add_test(
        "SymbolicFallback.t.sol",
        &format!(
            "pragma solidity ^0.8.24;\nimport {{FoldedStore}} from \"../src/FoldedStore.sol\";\n{}",
            folded_store_test("SymbolicFallback"),
        ),
    );
    prj.add_test(
        "helpers/Base.sol",
        r#"
pragma solidity ^0.8.24;
import "./Derived.sol";
contract Base {}
"#,
    );
    prj.add_test(
        "helpers/Derived.sol",
        r#"
pragma solidity ^0.8.24;
import "./Base.sol";
contract Derived is Base {}
"#,
    );
    // Without this root, solc visits the import cycle in the order that produces error 2449. It
    // also pins the shared sources to another solc version in the retry.
    prj.add_test(
        "Anchor.t.sol",
        &format!(
            r#"
pragma solidity ={OTHER_SOLC_VERSION};
import "./helpers/Derived.sol";
import {{SymbolicFallback}} from "./SymbolicFallback.t.sol";
contract Anchor {{}}
"#
        ),
    );
    let expected = str![[r#"
...
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkFoldedSlotAliases(uint256) ([METRICS])
...
"#]];
    assert_symbolic_witness(cmd.args(["test", "--symbolic"])).failure().stdout_eq(expected.clone());

    prj.add_source("FoldedStore.sol", &format!("{source}// Edited.\n"));
    cmd.forge_fuse().arg("build").assert_success();

    let args = ["test", "--symbolic", "--match-path", "test/SymbolicFallback.t.sol"];
    assert_symbolic_witness(cmd.forge_fuse().args(args)).failure().stdout_eq(expected);
}

// A counterexample that depends on arbitrary storage, including a mapping slot keyed by calldata,
// replays only when replay applies the solver model's storage instead of fresh arbitrary values.
// Replay draws the modeled values only where arbitrary storage would draw a fresh one, so slots
// that setUp fixed, nonzero slots read with `vm.load`, and storage that the test itself makes
// arbitrary keep their values, and the first read of a copy still writes back to its source. The
// model keeps the slots that setUp fixed or read and nonzero slots read with `vm.load` as well, so
// the claims about them pass.
#[forgetest_init]
fn symbolic_single_call_replays_arbitrary_storage(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicStorageReplay.t.sol",
        r#"
interface Vm {
    function assertGe(uint256 left, uint256 right) external pure;
    function assume(bool condition) external pure;
    function setArbitraryStorage(address target, bool overwrite) external;
    function store(address target, bytes32 slot, bytes32 value) external;
    function load(address target, bytes32 slot) external view returns (bytes32);
    function copyStorage(address from, address to) external;
}

interface Svm {
    function enableSymbolicStorage(address target) external;
}

contract Token {
    uint256 public totalSupply;
    mapping(address => uint256) public balanceOf;

    function mint(address to, uint256 amount) external {
        totalSupply += amount;
        unchecked {
            balanceOf[to] += amount;
        }
    }
}

contract Box {
    uint256 public val;
    mapping(uint256 => uint256) public values;

    function set(uint256 value) external {
        val = value;
    }

    // Not `view`, so that a call is a transaction of its own under `isolate`.
    function read() external returns (uint256) {
        return val;
    }
}

contract SymbolicStorageReplay {
    Vm constant vm = Vm(address(uint160(uint256(keccak256("hevm cheat code")))));
    Svm constant svm = Svm(0xF3993A62377BCd56AE39D773740A5390411E8BC9);
    Token token;
    Token concreteToken;
    Token pinnedToken;
    Box readBox;
    uint256 seen;
    Box loadBox;
    Box clearedBox;
    Box copySource;
    Box copyTarget;

    function setUp() public {
        token = new Token();
        concreteToken = new Token();
        pinnedToken = new Token();
        vm.setArbitraryStorage(address(token), true);
        vm.setArbitraryStorage(address(pinnedToken), true);
        vm.store(address(pinnedToken), bytes32(0), bytes32(uint256(5)));

        readBox = new Box();
        vm.setArbitraryStorage(address(readBox), true);
        seen = readBox.val();

        loadBox = new Box();
        loadBox.set(5);
        vm.setArbitraryStorage(address(loadBox), true);

        clearedBox = new Box();
        vm.setArbitraryStorage(address(clearedBox), false);

        copySource = new Box();
        copyTarget = new Box();
        vm.setArbitraryStorage(address(copySource), true);
        vm.copyStorage(address(copySource), address(copyTarget));
    }

    function checkMint(uint256 amount, address account) public {
        uint256 balanceBefore = token.balanceOf(account);
        token.mint(account, amount);
        vm.assertGe(token.balanceOf(account), balanceBefore);
    }

    function checkMintNonZero(uint256 amount, address account) public {
        vm.assume(amount != 0);
        uint256 balanceBefore = token.balanceOf(account);
        token.mint(account, amount);
        vm.assertGe(token.balanceOf(account), balanceBefore);
    }

    // Arbitrary storage keeps a value that setUp already read, so the assertion cannot fail.
    function checkSetUpRead() public view {
        assert(readBox.val() == seen);
    }

    // `vm.load` keeps a nonzero slot of arbitrary storage, so the assertion cannot fail.
    function checkLoad() public view {
        assert(uint256(vm.load(address(loadBox), bytes32(0))) == 5);
    }

    // Forge draws a value again in the transaction after the one that left the slot at zero.
    function checkClearedSlot() public {
        clearedBox.set(0);
        assert(clearedBox.read() == 0);
    }

    // Both reads use one slot, so they cannot take the values the assertion needs.
    function checkAliased(uint256 a, uint256 b) public view {
        uint256 x = readBox.values(a);
        uint256 y = readBox.values(b);
        vm.assume(a == b && a < 10);
        if (x == 42 && y == 99) assert(false);
        if (x == 42 || y == 99) revert("ordinary revert");
    }

    // The copy reads the value its source drew for the slot, so the assertion cannot fail.
    function checkCopyAfterSourceKeys(uint256 a, uint256 b) public view {
        copySource.values(a);
        uint256 value = copySource.values(b);
        assert(copyTarget.values(b) == value);
    }

    // The same holds when the copy reads the slot through another key.
    function checkCopyCrossKey(uint256 a, uint256 b) public view {
        uint256 value = copySource.values(a);
        if (a == b) assert(copyTarget.values(b) == value);
    }

    // The first read of the copy writes its value back to the source.
    function checkCopyWriteBack() public {
        copySource.set(5);
        uint256 value = copyTarget.val();
        if (value != 5) assert(copySource.val() != value);
    }

    // Arbitrary storage keeps a slot written with `vm.store`, so the assertion cannot fail.
    function checkPinnedSlot() public view {
        assert(pinnedToken.totalSupply() == 5);
    }

    // The storage was concrete when the call started, so the first assertion cannot fail.
    function checkStorageMadeArbitraryByTest() public {
        assert(concreteToken.totalSupply() == 0);
        svm.enableSymbolicStorage(address(concreteToken));
        if (concreteToken.totalSupply() == 7) assert(false);
    }
}
"#,
    );

    assert_symbolic_witness(cmd.args(["test", "--symbolic"])).failure().stdout_eq(str![[r#"
...
[PASS] checkAliased(uint256,uint256) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkClearedSlot() ([METRICS])
[PASS] checkCopyAfterSourceKeys(uint256,uint256) ([METRICS])
[PASS] checkCopyCrossKey(uint256,uint256) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkCopyWriteBack() ([METRICS])
[PASS] checkLoad() ([METRICS])
[FAIL: assertion failed: [..]; counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkMint(uint256,address) ([METRICS])
[FAIL: assertion failed: [..]; counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkMintNonZero(uint256,address) ([METRICS])
[PASS] checkPinnedSlot() ([METRICS])
[PASS] checkSetUpRead() ([METRICS])
[FAIL: incomplete symbolic execution (Error): symbolic counterexample did not replay] checkStorageMadeArbitraryByTest() ([METRICS])
...
"#]]);

    let replayed = replay_artifacts(
        &prj,
        &mut cmd,
        "test_SymbolicStorageReplay_t_sol_SymbolicStorageReplay",
        str![[r#"
...
[FAIL: [..]assertion failed[..]; counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] check[..] ([GAS])
...
"#]],
    );
    assert_eq!(replayed, 4);
}

// `vm.setArbitraryStorage` in a test marks storage from there on, as in Forge: slots that the test
// wrote before keep their values without `overwrite`, and a revert or a restored snapshot does not
// undo the mark. Where Forge may draw again for a slot that already has a value, the run is
// incomplete.
#[forgetest_init]
fn symbolic_arbitrary_storage_marked_in_test(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicStorageMark.t.sol",
        r#"
interface Vm {
    function computeCreateAddress(address deployer, uint256 nonce) external pure returns (address);
    function cool(address target) external;
    function getNonce(address account) external view returns (uint64);
    function load(address target, bytes32 slot) external view returns (bytes32);
    function revertToState(uint256 id) external returns (bool);
    function setArbitraryStorage(address target) external;
    function setArbitraryStorage(address target, bool overwrite) external;
    function snapshotState() external returns (uint256);
    function store(address target, bytes32 slot, bytes32 value) external;
    function warmSlot(address target, bytes32 slot) external;
}

interface Svm {
    function enableSymbolicStorage(address target) external;
}

contract Counter {
    uint256 public count;
    mapping(address => uint256) public balances;
    uint256 public limit = 5;

    function set(uint256 value) external {
        count = value;
    }

    function setLimit(uint256 value) external {
        limit = value;
    }

    // Not `view`, so that a call is a transaction of its own under `isolate`.
    function read() external returns (uint256) {
        return count;
    }

    function readLimit() external returns (uint256) {
        return limit;
    }

    function setAndRead(uint256 value) external returns (uint256) {
        count = value;
        return count;
    }
}

abstract contract SymbolicStorageMark {
    Vm constant vm = Vm(address(uint160(uint256(keccak256("hevm cheat code")))));
    Counter counter;

    function setUp() public {
        counter = new Counter();
    }

    function markAndRevert(bool overwrite) external {
        vm.setArbitraryStorage(address(counter), overwrite);
        revert();
    }
}

contract SymbolicStorageMarkFail is SymbolicStorageMark {
    function checkValue() public {
        vm.setArbitraryStorage(address(counter));
        assert(counter.count() != 7);
    }

    function checkMappingValue(address who) public {
        vm.setArbitraryStorage(address(counter));
        assert(counter.balances(who) != 7);
    }

    function checkOverwrittenValue() public {
        counter.set(5);
        vm.setArbitraryStorage(address(counter), true);
        assert(counter.count() != 7);
    }

    // The mark in the call that reverts also lets `count` be drawn over the stored value.
    function checkOverwrittenStore() public {
        vm.store(address(counter), 0, bytes32(uint256(5)));
        try this.markAndRevert(true) {} catch {}
        assert(counter.count() != 7);
    }

    function checkLaterContract() public {
        address later = vm.computeCreateAddress(address(this), vm.getNonce(address(this)));
        vm.setArbitraryStorage(later);
        counter = new Counter();
        assert(address(counter) == later);
        assert(counter.count() != 7);
    }

    function checkMarkSurvivesRevert() public {
        try this.markAndRevert(false) {} catch {}
        assert(counter.count() == 0);
    }

    function checkMarkSurvivesSnapshot() public {
        uint256 id = vm.snapshotState();
        vm.setArbitraryStorage(address(counter));
        vm.revertToState(id);
        assert(counter.count() == 0);
    }

    // A later transaction finds the slot cold, so Forge draws again where the write left zero.
    function checkEarlierWriteInNextCall(uint256 value) public {
        counter.set(value);
        vm.setArbitraryStorage(address(counter));
        assert(counter.read() == value);
    }

    function checkEarlierStoreInNextCall(uint256 value) public {
        vm.store(address(counter), 0, bytes32(value));
        vm.setArbitraryStorage(address(counter));
        assert(counter.read() == value);
    }

    function checkLaterWriteInNextCall(uint256 value) public {
        vm.setArbitraryStorage(address(counter));
        counter.set(value);
        assert(counter.read() == value);
    }

    function checkClearedSlotInNextCall() public {
        vm.setArbitraryStorage(address(counter));
        counter.setLimit(0);
        assert(counter.readLimit() == 0);
    }
}

contract SymbolicStorageMarkPass is SymbolicStorageMark {
    function checkEarlierWrite(uint256 value) public {
        counter.set(value);
        vm.setArbitraryStorage(address(counter));
        assert(counter.count() == value);
    }

    function checkEarlierStore(uint256 value) public {
        vm.store(address(counter), 0, bytes32(value));
        vm.setArbitraryStorage(address(counter));
        assert(counter.count() == value);
    }

    function checkLaterWrite(uint256 value) public {
        vm.setArbitraryStorage(address(counter));
        counter.set(value);
        assert(counter.count() == value);
    }

    function checkOneValuePerSlot(address a, address b) public {
        vm.setArbitraryStorage(address(counter));
        if (a == b) assert(counter.balances(a) == counter.balances(b));
    }

    function checkZeroWriteInOneCall() public {
        vm.setArbitraryStorage(address(counter));
        assert(counter.setAndRead(0) == 0);
    }

    function checkExplicitZeroInNextCall() public {
        vm.setArbitraryStorage(address(counter));
        vm.store(address(counter), 0, 0);
        assert(counter.read() == 0);
    }

    function checkNextCallKeepsDraw() public {
        counter.set(0);
        vm.setArbitraryStorage(address(counter));
        uint256 value = counter.read();
        assert(counter.count() == value);
        assert(counter.read() == value);
    }

    // Forge draws the value that it cached, also with `overwrite`.
    function checkNextCallDrawsCachedValue(bool overwrite) public {
        if (overwrite) vm.setArbitraryStorage(address(counter), true);
        else vm.setArbitraryStorage(address(counter));
        uint256 value = counter.read();
        counter.set(0);
        assert(counter.count() == 0);
        assert(counter.read() == value);
    }

    // Forge does not know the storage that only the SVM helper made arbitrary.
    function checkSvmStorageKeepsZero() public {
        Svm(0xF3993A62377BCd56AE39D773740A5390411E8BC9).enableSymbolicStorage(address(counter));
        counter.set(0);
        assert(counter.read() == 0);
    }

    // `vm.warmSlot` does nothing for a slot that nothing loaded.
    function checkUnloadedWarmSlot() public {
        vm.warmSlot(address(counter), 0);
        vm.setArbitraryStorage(address(counter), true);
        assert(uint256(vm.load(address(counter), 0)) == counter.count());
    }
}

contract SymbolicStorageMarkIncomplete is SymbolicStorageMark {
    function checkSecondMark() public {
        vm.setArbitraryStorage(address(counter), true);
        uint256 value = counter.count();
        vm.setArbitraryStorage(address(counter), true);
        assert(counter.count() == value);
    }

    function checkCooledSlot() public {
        counter.set(0);
        vm.cool(address(counter));
        vm.setArbitraryStorage(address(counter));
        assert(counter.count() == 0);
    }

    function checkReadBefore(address who) public {
        uint256 value = counter.balances(who);
        vm.setArbitraryStorage(address(counter), true);
        assert(counter.balances(who) == value);
    }

    function checkRevertedReadBefore(address who) public {
        uint256 value;
        try this.readAndRevert(who) {} catch (bytes memory data) {
            value = abi.decode(data, (uint256));
        }
        vm.setArbitraryStorage(address(counter));
        assert(counter.balances(who) == value);
    }

    // `vm.load` draws nothing for the warm slot, but `count` then does.
    function checkWarmSlot() public {
        counter.count();
        vm.setArbitraryStorage(address(counter), true);
        uint256 value = uint256(vm.load(address(counter), 0));
        assert(counter.count() == value);
    }

    // The slot stays warm when the call reverts, but without the value that the call wrote.
    function checkWarmSlotAfterRevert() public {
        counter.count();
        try this.setMarkAndRevert() {} catch {}
        uint256 value = uint256(vm.load(address(counter), 0));
        assert(counter.count() == value);
    }

    // The slot that an earlier transaction wrote is warm in this one.
    function checkWarmZeroInNextCall() public {
        counter.set(0);
        this.readMarkAndRead();
    }

    function readMarkAndRead() external {
        counter.count();
        vm.setArbitraryStorage(address(counter));
        assert(counter.count() == 0);
    }

    function setMarkAndRevert() external {
        counter.set(1);
        vm.setArbitraryStorage(address(counter), true);
        revert();
    }

    function checkWarmSlotOfNewContract() public {
        counter = new Counter();
        checkWarmSlot();
    }

    function readAndRevert(address who) external view {
        uint256 value = counter.balances(who);
        assembly {
            mstore(0, value)
            revert(0, 32)
        }
    }
}
"#,
    );

    assert_symbolic_witness(cmd.args(symbolic_contract("SymbolicStorageMarkFail")))
        .failure()
        .stdout_eq(str![[r#"
...
Ran 11 tests for test/SymbolicStorageMark.t.sol:SymbolicStorageMarkFail
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkClearedSlotInNextCall() ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkEarlierStoreInNextCall(uint256) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkEarlierWriteInNextCall(uint256) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkLaterContract() ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkLaterWriteInNextCall(uint256) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkMappingValue(address) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkMarkSurvivesRevert() ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkMarkSurvivesSnapshot() ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkOverwrittenStore() ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkOverwrittenValue() ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkValue() ([METRICS])
Suite result: FAILED. 0 passed; 11 failed; 0 skipped; [ELAPSED]
...
"#]]);
    let replayed = replay_artifacts(
        &prj,
        &mut cmd,
        "test_SymbolicStorageMark_t_sol_SymbolicStorageMarkFail",
        str![[r#"
...
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] check[..] ([GAS])
...
"#]],
    );
    assert_eq!(replayed, 11);

    assert_symbolic(cmd.forge_fuse().args(symbolic_contract("SymbolicStorageMarkPass")))
        .success()
        .stdout_eq(str![[r#"
...
Ran 10 tests for test/SymbolicStorageMark.t.sol:SymbolicStorageMarkPass
[PASS] checkEarlierStore(uint256) ([METRICS])
[PASS] checkEarlierWrite(uint256) ([METRICS])
[PASS] checkExplicitZeroInNextCall() ([METRICS])
[PASS] checkLaterWrite(uint256) ([METRICS])
[PASS] checkNextCallDrawsCachedValue(bool) ([METRICS])
[PASS] checkNextCallKeepsDraw() ([METRICS])
[PASS] checkOneValuePerSlot(address,address) ([METRICS])
[PASS] checkSvmStorageKeepsZero() ([METRICS])
[PASS] checkUnloadedWarmSlot() ([METRICS])
[PASS] checkZeroWriteInOneCall() ([METRICS])
Suite result: ok. 10 passed; 0 failed; 0 skipped; [ELAPSED]
...
"#]]);
    assert_symbolic(cmd.forge_fuse().args(symbolic_contract("SymbolicStorageMarkIncomplete")))
        .failure()
        .stdout_eq(str![[r#"
...
Ran 8 tests for test/SymbolicStorageMark.t.sol:SymbolicStorageMarkIncomplete
[FAIL: incomplete symbolic execution (Stuck): unsupported symbolic execution feature: symbolic vm.setArbitraryStorage of storage that is already arbitrary or was read at a symbolic key, or after vm.cool, not modeled] checkCooledSlot() ([METRICS])
[FAIL: incomplete symbolic execution (Stuck): unsupported symbolic execution feature: symbolic vm.setArbitraryStorage of storage that is already arbitrary or was read at a symbolic key, or after vm.cool, not modeled] checkReadBefore(address) ([METRICS])
[FAIL: incomplete symbolic execution (Stuck): unsupported symbolic execution feature: symbolic vm.setArbitraryStorage of storage that is already arbitrary or was read at a symbolic key, or after vm.cool, not modeled] checkRevertedReadBefore(address) ([METRICS])
[FAIL: incomplete symbolic execution (Stuck): unsupported symbolic execution feature: symbolic vm.setArbitraryStorage of storage that is already arbitrary or was read at a symbolic key, or after vm.cool, not modeled] checkSecondMark() ([METRICS])
[FAIL: incomplete symbolic execution (Stuck): unsupported symbolic execution feature: symbolic read of warmed arbitrary storage that overwrites or copies not modeled] checkWarmSlot() ([METRICS])
[FAIL: incomplete symbolic execution (Stuck): unsupported symbolic execution feature: symbolic read of warmed arbitrary storage that overwrites or copies not modeled] checkWarmSlotAfterRevert() ([METRICS])
[FAIL: incomplete symbolic execution (Stuck): unsupported symbolic execution feature: symbolic read of warmed arbitrary storage that overwrites or copies not modeled] checkWarmSlotOfNewContract() ([METRICS])
[FAIL: incomplete symbolic execution (Stuck): unsupported symbolic execution feature: symbolic read of warmed arbitrary storage that a write may have left at zero not modeled] checkWarmZeroInNextCall() ([METRICS])
Suite result: FAILED. 0 passed; 8 failed; 0 skipped; [ELAPSED]
...
"#]]);

    // A Solidity test would draw random values after the mark.
    cmd.forge_fuse()
        .args(["test", "--symbolic", "--emit-regression", "--mt", "checkValue"])
        .assert_failure()
        .stderr_eq(str![[r#"
...
Warning: Skipping regression test for checkValue(): a Solidity test cannot choose the values of storage that the test makes arbitrary
...
"#]]);
}

// Two members of a struct in a mapping, `keccak(key, slot)` and `keccak(key', slot) + 1`, do not
// alias when `key'` is the same value as `key` in another expression, here a masked copy.
// A nested entry `keccak(id, keccak(key, root) + 1)` does not alias a top-level entry
// `keccak(other, root)` when `id == other`, for a root at slot 0 and at a fixed namespaced slot.
#[forgetest_init]
fn symbolic_struct_member_and_nested_mapping_roots_do_not_alias(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicStructMemberRoots.t.sol",
        r#"
struct Pair {
    mapping(uint256 => uint256) first;
    mapping(uint256 => uint256) second;
}

contract Store {
    mapping(uint256 => Pair) pairs;

    function setSecond(uint256 key, uint256 id, uint256 amount) external {
        pairs[key].second[id] = amount;
    }

    function getSecond(uint256 key, uint256 id) external view returns (uint256) {
        return pairs[key].second[id];
    }

    function setMaskedFirst(uint256 key, uint256 id, uint256 amount) external {
        pairs[uint160(key)].first[id] = amount;
    }

    function setMaskedSecond(uint256 key, uint256 id, uint256 amount) external {
        pairs[uint160(key)].second[id] = amount;
    }
}

contract SymbolicStructMemberRoots {
    Store store = new Store();

    function checkOtherMemberKeepsValue(uint256 key, uint256 id, uint256 a, uint256 b) public {
        require(key <= type(uint160).max);
        store.setSecond(key, id, a);
        store.setMaskedFirst(key, id, b);
        assert(store.getSecond(key, id) == a);
    }

    function checkSameMemberOverwritesValue(uint256 key, uint256 id, uint256 a, uint256 b) public {
        require(key <= type(uint160).max);
        store.setSecond(key, id, a);
        store.setMaskedSecond(key, id, b);
        assert(store.getSecond(key, id) == a);
    }
}
"#,
    );
    prj.add_test(
        "SymbolicNestedFixedRoot.t.sol",
        r#"
struct Node {
    uint32 tag;
    mapping(uint256 => uint256) inner;
}

contract SlotZeroStore {
    mapping(uint256 => Node) outer;

    function setTag(uint256 key, uint32 tag) external {
        outer[key].tag = tag;
    }

    function setInner(uint256 key, uint256 id, uint256 value) external {
        outer[key].inner[id] = value;
    }

    function getInner(uint256 key, uint256 id) external view returns (uint256) {
        return outer[key].inner[id];
    }
}

contract NamespacedStore {
    struct Layout {
        mapping(uint256 => Node) outer;
    }

    function layout() internal pure returns (Layout storage l) {
        assembly {
            l.slot := 0x183a6125c38840424c4a85fa12bab2ab606c4b6d0e7cc73c0c06ba5300eab514
        }
    }

    function setTag(uint256 key, uint32 tag) external {
        layout().outer[key].tag = tag;
    }

    function setInner(uint256 key, uint256 id, uint256 value) external {
        layout().outer[key].inner[id] = value;
    }

    function getInner(uint256 key, uint256 id) external view returns (uint256) {
        return layout().outer[key].inner[id];
    }
}

contract SymbolicNestedFixedRoot {
    SlotZeroStore slotZero = new SlotZeroStore();
    NamespacedStore namespaced = new NamespacedStore();

    function checkSlotZeroTagKeepsInner(uint256 key, uint256 id, uint256 other, uint256 value, uint32 tag) public {
        slotZero.setInner(key, id, value);
        slotZero.setTag(other, tag);
        assert(slotZero.getInner(key, id) == value);
    }

    function checkNamespacedTagKeepsInner(uint256 key, uint256 id, uint256 other, uint256 value, uint32 tag) public {
        namespaced.setInner(key, id, value);
        namespaced.setTag(other, tag);
        assert(namespaced.getInner(key, id) == value);
    }

    function checkNamespacedInnerOverwritesInner(uint256 key, uint256 id, uint256 value, uint256 next) public {
        namespaced.setInner(key, id, value);
        namespaced.setInner(key, id, next);
        assert(namespaced.getInner(key, id) == value);
    }
}
"#,
    );

    assert_symbolic(cmd.args(symbolic_contract("^(SymbolicStructMemberRoots|SymbolicNestedFixedRoot)$")))
        .failure()
        .stdout_eq(
            str![[r#"
...
Ran 2 tests for test/SymbolicStructMemberRoots.t.sol:SymbolicStructMemberRoots
[PASS] checkOtherMemberKeepsValue(uint256,uint256,uint256,uint256) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [..]] checkSameMemberOverwritesValue(uint256,uint256,uint256,uint256) ([METRICS])
Suite result: FAILED. 1 passed; 1 failed; 0 skipped; [ELAPSED]

Ran 3 tests for test/SymbolicNestedFixedRoot.t.sol:SymbolicNestedFixedRoot
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [..]] checkNamespacedInnerOverwritesInner(uint256,uint256,uint256,uint256) ([METRICS])
[PASS] checkNamespacedTagKeepsInner(uint256,uint256,uint256,uint256,uint32) ([METRICS])
[PASS] checkSlotZeroTagKeepsInner(uint256,uint256,uint256,uint256,uint32) ([METRICS])
Suite result: FAILED. 2 passed; 1 failed; 0 skipped; [ELAPSED]
...
"#]]
            .unordered(),
        );
}

// A member of an ERC-7201 namespace, `flags.enabled` at `root + 1`, is a fixed slot even though no
// hash base is recorded for it, so inside a preimage it does not compare as a word equality with
// the struct member `keccak(id, otherRoot) + 1` of another namespace. As a word equality the solver
// could pick a model with equal words, which replay rejects, leaving the run incomplete.
#[forgetest_init]
fn symbolic_erc7201_member_is_a_fixed_slot_in_mapping_preimages(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicNamespaceMember.t.sol",
        r#"
contract Registry {
    /// @custom:storage-location erc7201:example.flags
    struct Flags {
        uint256 count;
        mapping(address => uint256) enabled;
    }

    /// @custom:storage-location erc7201:example.sets
    struct Sets {
        mapping(uint256 => Group) groups;
    }

    struct Group {
        uint256 config;
        mapping(address => uint256) members;
    }

    function flags() private pure returns (Flags storage $) {
        assembly { $.slot := 0xf4cc006d3b0cc7d2df1f7bb0238b9114ccbeff2400ef6dbab03a813ed1111f00 }
    }

    function sets() private pure returns (Sets storage $) {
        assembly { $.slot := 0xa934e078aaabc3c818fe03a5ad5ad4713489d130a918d2dcbe314d7d10c44e00 }
    }

    function setEnabled(address account, uint256 value) external {
        flags().enabled[account] = value;
    }

    function enabled(address account) external view returns (uint256) {
        return flags().enabled[account];
    }

    function setMember(uint256 id, address account, uint256 value) external {
        sets().groups[id].members[account] = value;
    }
}

contract SymbolicNamespaceMember {
    Registry registry = new Registry();

    function checkMemberWriteKeepsFlag(address account, uint256 id, address member, uint256 a, uint256 b) public {
        registry.setEnabled(account, a);
        registry.setMember(id, member, b);
        assert(registry.enabled(account) == a);
    }
}
"#,
    );

    assert_symbolic(cmd.args(symbolic_contract("SymbolicNamespaceMember"))).success().stdout_eq(
        str![[r#"
...
Ran 1 test for test/SymbolicNamespaceMember.t.sol:SymbolicNamespaceMember
[PASS] checkMemberWriteKeepsFlag(address,uint256,address,uint256,uint256) ([METRICS])
Suite result: ok. 1 passed; 0 failed; 0 skipped; [ELAPSED]
...
"#]],
    );
}

// The optimizer folds the inner mapping root of `cells[7][9]` into a constant. Compared inside a
// preimage with the symbolic root of `cells[k1][k2]`, it may be that entry, so it stays a word
// equality instead of a fixed slot and the write through `k1 = 7, k2 = 9` still aliases.
#[forgetest_init]
fn symbolic_folded_nested_mapping_root_is_not_a_fixed_slot(prj: _, cmd: _) {
    prj.update_config(|config| config.optimizer = Some(true));
    prj.add_test(
        "SymbolicFoldedNestedRoot.t.sol",
        r#"
struct Cell {
    uint32 tag;
    mapping(uint256 => uint256) inner;
}

contract Store {
    mapping(uint256 => mapping(uint256 => Cell)) cells;

    function setConstCell(uint256 id, uint256 value) external {
        cells[7][9].inner[id] = value;
    }

    function getConstCell(uint256 id) external view returns (uint256) {
        return cells[7][9].inner[id];
    }

    function setCell(uint256 k1, uint256 k2, uint256 id, uint256 value) external {
        cells[k1][k2].inner[id] = value;
    }
}

contract SymbolicFoldedNestedRoot {
    Store store = new Store();

    function checkStructMemberEntryAliases(uint256 k1, uint256 k2, uint256 id, uint256 a, uint256 b) public {
        store.setConstCell(id, a);
        store.setCell(k1, k2, id, b);
        assert(store.getConstCell(id) == a);
    }
}
"#,
    );

    assert_symbolic(cmd.args(symbolic_contract("SymbolicFoldedNestedRoot")))
        .failure()
        .stdout_eq(str![[r#"
...
Ran 1 test for test/SymbolicFoldedNestedRoot.t.sol:SymbolicFoldedNestedRoot
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [..]] checkStructMemberEntryAliases(uint256,uint256,uint256,uint256,uint256) ([METRICS])
Suite result: FAILED. 0 passed; 1 failed; 0 skipped; [ELAPSED]
...
"#]]);
}

// With the optimizer on, solc folds `values[7][9]` in a 3-level mapping into a constant slot base
// inside `keccak(id, C)`. Resolving that folded root when the entry is accessed lets a symbolic
// write alias the folded entry and proves disjointness for symbolic, concrete, struct-member, and
// `vm.load` accesses.
#[forgetest_init]
fn symbolic_folded_nested_mapping_aliases_symbolic_write(prj: _, cmd: _) {
    prj.update_config(|config| config.optimizer = Some(true));
    prj.add_test(
        "SymbolicFoldedNestedMapping.t.sol",
        r#"
import "forge-std/Test.sol";

struct Entry {
    uint256 a;
    uint256 b;
}

contract Store {
    mapping(uint256 => mapping(uint256 => mapping(uint256 => uint256))) values;
    mapping(uint256 => mapping(uint256 => mapping(uint256 => Entry))) entries;

    function setConst(uint256 id, uint256 value) external {
        values[7][9][id] = value;
    }

    function getConst(uint256 id) external view returns (uint256) {
        return values[7][9][id];
    }

    function constEntrySlot(uint256 id) external view returns (bytes32 slot) {
        mapping(uint256 => uint256) storage inner = values[7][9];
        assembly {
            mstore(0x00, id)
            mstore(0x20, inner.slot)
            slot := keccak256(0x00, 0x40)
        }
    }

    function set(uint256 k1, uint256 k2, uint256 id, uint256 value) external {
        values[k1][k2][id] = value;
    }

    function setEntryConstB(uint256 id, uint256 value) external {
        entries[7][9][id].b = value;
    }

    function getEntryConstB(uint256 id) external view returns (uint256) {
        return entries[7][9][id].b;
    }

    function setEntryB(uint256 k1, uint256 k2, uint256 id, uint256 value) external {
        entries[k1][k2][id].b = value;
    }
}

contract SymbolicFoldedNestedMapping is Test {
    Store store = new Store();

    function checkAlias(uint256 k1, uint256 k2, uint256 id, uint256 a, uint256 b) public {
        store.setConst(id, a);
        store.set(k1, k2, id, b);
        assert(store.getConst(id) == a);
    }

    function checkReadBeforeWrite(uint256 k1, uint256 k2, uint256 id, uint256 value) public {
        require(value != 0);
        uint256 before = store.getConst(id);
        store.set(k1, k2, id, value);
        assert(store.getConst(id) == before);
    }

    function checkOtherKeyKeepsValue(uint256 k1, uint256 k2, uint256 id, uint256 a, uint256 b) public {
        require(k1 != 7 || k2 != 9);
        store.setConst(id, a);
        store.set(k1, k2, id, b);
        assert(store.getConst(id) == a);
    }

    function checkConcreteOuterKeyDisjoint(uint256 k1, uint256 k2, uint256 id, uint256 a, uint256 b) public {
        require(k1 != 7 || k2 != 9);
        store.setConst(42, a);
        store.set(k1, k2, id, b);
        assert(store.getConst(42) == a);
    }

    function checkConcreteOuterKeyAliases(uint256 k1, uint256 k2, uint256 a, uint256 b) public {
        store.setConst(42, a);
        store.set(k1, k2, 42, b);
        assert(store.getConst(42) == a);
    }

    function checkCheatcodeLoadAliases(uint256 k1, uint256 k2, uint256 id, uint256 b) public {
        require(b != 0);
        bytes32 slot = store.constEntrySlot(id);
        uint256 before = uint256(vm.load(address(store), slot));
        store.set(k1, k2, id, b);
        assert(uint256(vm.load(address(store), slot)) == before);
    }

    function checkCheatcodeLoadDisjoint(uint256 k1, uint256 k2, uint256 id, uint256 b) public {
        require(k1 != 7 || k2 != 9);
        bytes32 slot = store.constEntrySlot(id);
        uint256 before = uint256(vm.load(address(store), slot));
        store.set(k1, k2, id, b);
        assert(uint256(vm.load(address(store), slot)) == before);
    }

    function checkStructMemberDisjoint(uint256 k1, uint256 k2, uint256 id, uint256 a, uint256 b) public {
        require(k1 != 7 || k2 != 9);
        store.setEntryConstB(id, a);
        store.setEntryB(k1, k2, id, b);
        assert(store.getEntryConstB(id) == a);
    }

    function checkStructMemberAliases(uint256 k1, uint256 k2, uint256 id, uint256 a, uint256 b) public {
        store.setEntryConstB(id, a);
        store.setEntryB(k1, k2, id, b);
        assert(store.getEntryConstB(id) == a);
    }
}
"#,
    );

    assert_symbolic(cmd.args(symbolic_contract("SymbolicFoldedNestedMapping")))
    .failure()
    .stdout_eq(str![[r#"
...
Ran 9 tests for test/SymbolicFoldedNestedMapping.t.sol:SymbolicFoldedNestedMapping
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [..]] checkAlias(uint256,uint256,uint256,uint256,uint256) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [..]] checkCheatcodeLoadAliases(uint256,uint256,uint256,uint256) ([METRICS])
[PASS] checkCheatcodeLoadDisjoint(uint256,uint256,uint256,uint256) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [..]] checkConcreteOuterKeyAliases(uint256,uint256,uint256,uint256) ([METRICS])
[PASS] checkConcreteOuterKeyDisjoint(uint256,uint256,uint256,uint256,uint256) ([METRICS])
[PASS] checkOtherKeyKeepsValue(uint256,uint256,uint256,uint256,uint256) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [..]] checkReadBeforeWrite(uint256,uint256,uint256,uint256) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [..]] checkStructMemberAliases(uint256,uint256,uint256,uint256,uint256) ([METRICS])
[PASS] checkStructMemberDisjoint(uint256,uint256,uint256,uint256,uint256) ([METRICS])
Suite result: FAILED. 4 passed; 5 failed; 0 skipped; [ELAPSED]
...
"#]]);
}

// The code uses the folded slot of `limits[7][9]` so often that solc keeps it in the data of the
// code and copies it from there.
#[forgetest_init]
fn symbolic_folded_slot_in_code_data_aliases_symbolic_write(prj: _, cmd: _) {
    prj.update_config(|config| config.optimizer = Some(true));
    prj.add_test(
        "SymbolicFoldedSlotInData.t.sol",
        r#"
contract Limits {
    mapping(uint256 => mapping(uint256 => mapping(uint256 => uint256))) limits;

    function init(uint256 id, uint256 limit) external {
        limits[7][9][id] = limit;
    }

    function raise(uint256 id) external {
        limits[7][9][id] += 1;
    }

    function lower(uint256 id) external {
        limits[7][9][id] -= 1;
    }

    function clear(uint256 id) external {
        delete limits[7][9][id];
    }

    function get(uint256 id) external view returns (uint256) {
        return limits[7][9][id];
    }

    function set(uint256 chain, uint256 token, uint256 id, uint256 limit) external {
        limits[chain][token][id] = limit;
    }
}

contract SymbolicFoldedSlotInData {
    Limits limits = new Limits();

    function checkAlias(uint256 chain, uint256 token, uint256 id, uint256 limit) public {
        limits.init(id, 1);
        limits.set(chain, token, id, limit);
        assert(limits.get(id) == 1);
    }

    function checkOtherKeys(uint256 chain, uint256 token, uint256 id, uint256 limit) public {
        require(chain != 7 || token != 9);
        limits.init(id, 1);
        limits.set(chain, token, id, limit);
        assert(limits.get(id) == 1);
    }
}
"#,
    );

    assert_symbolic(cmd.args(symbolic_contract("SymbolicFoldedSlotInData"))).failure().stdout_eq(
        str![[r#"
...
Ran 2 tests for test/SymbolicFoldedSlotInData.t.sol:SymbolicFoldedSlotInData
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] calldata=[..] args=[7, 9, 0, 0]] checkAlias(uint256,uint256,uint256,uint256) ([METRICS])
[PASS] checkOtherKeys(uint256,uint256,uint256,uint256) ([METRICS])
Suite result: FAILED. 1 passed; 1 failed; 0 skipped; [ELAPSED]
...
"#]],
    );
}

// The optimizer also folds the slots of entries whose constant key is no literal of the sources: a
// value of an enum, the interface id of a contract, the selector of an error, and a literal whose
// slot the constructor pushes as its complement, as it starts with ones. The code that uses such a
// slot may have data behind it, so that no artifact matches it. As each function goes on to another
// entry, no code holds the first key.
#[forgetest]
fn symbolic_folded_keys_of_types_alias_symbolic_writes(prj: _, cmd: _) {
    prj.update_config(|config| config.optimizer = Some(true));
    prj.add_test(
        "SymbolicTypeKeys.t.sol",
        r#"
interface Vm {
    function etch(address target, bytes calldata code) external;
}

interface IFlashReceiver {
    function onFlash(address token, uint256 amount) external returns (bytes32);
    function maxFlash(address token) external view returns (uint256);
}

interface ISwapReceiver {
    function onSwap(address token, uint256 amount) external returns (bytes32);
}

interface IVault is IFlashReceiver, ISwapReceiver {
    function deposit(uint256 amount) external;
}

contract Registry {
    error Paused(address by);

    enum Month {
        January,
        February,
        March,
        April,
        May,
        June,
        July,
        August,
        September,
        October,
        November,
        December
    }

    mapping(uint256 => mapping(uint256 => uint256)) public rates;
    mapping(Month => uint256) fees;
    mapping(bytes4 => bool) supported;
    mapping(bytes4 => bool) ignored;

    constructor() {
        rates[7][8389] = 5;
        fees[Month.January] = 1;
    }

    function setFee(Month month, uint256 fee) external {
        fees[month] = fee;
    }

    function lastFees() external view returns (uint256 november, uint256 december) {
        return (fees[Month.November], fees[Month.December]);
    }

    function support(bytes4 id) external {
        supported[id] = true;
    }

    function receivers() external view returns (bool flash, bool swap) {
        return (
            supported[type(IFlashReceiver).interfaceId], supported[type(ISwapReceiver).interfaceId]
        );
    }

    function isVault() external view returns (bool vault, bool swap) {
        return (supported[type(IVault).interfaceId], supported[type(ISwapReceiver).interfaceId]);
    }

    function ignore(bytes4 error) external {
        ignored[error] = true;
    }

    function ignores() external view returns (bool paused, bool other) {
        return (ignored[Paused.selector], ignored[this.ignores.selector]);
    }
}

contract SymbolicTypeKeys {
    Vm constant vm = Vm(address(uint160(uint256(keccak256("hevm cheat code")))));

    function checkEnum(Registry.Month month, uint256 fee) public {
        Registry registry = new Registry();
        registry.setFee(month, fee);
        (uint256 november,) = registry.lastFees();
        assert(november == 0);
    }

    function checkOtherEnum(Registry.Month month, uint256 fee) public {
        require(month != Registry.Month.November);
        Registry registry = new Registry();
        registry.setFee(month, fee);
        (uint256 november,) = registry.lastFees();
        assert(november == 0);
    }

    function checkInterface(bytes4 id) public {
        Registry registry = new Registry();
        registry.support(id);
        (bool flash,) = registry.receivers();
        assert(!flash);
    }

    function checkOtherInterface(bytes4 id) public {
        require(id != type(IFlashReceiver).interfaceId);
        Registry registry = new Registry();
        registry.support(id);
        (bool flash,) = registry.receivers();
        assert(!flash);
    }

    function checkOtherThanVault(bytes4 id) public {
        require(id != type(IVault).interfaceId);
        Registry registry = new Registry();
        registry.support(id);
        (bool vault,) = registry.isVault();
        assert(!vault);
    }

    function checkOtherError(bytes4 error) public {
        require(error != Registry.Paused.selector);
        Registry registry = new Registry();
        registry.ignore(error);
        (bool paused,) = registry.ignores();
        assert(!paused);
    }

    function checkConstructor(uint256 from, uint256 to) public {
        assert(new Registry().rates(from, to) == 0);
    }

    function checkCodeWithData(Registry.Month month, uint256 fee) public {
        Registry registry = Registry(address(0x1234567));
        vm.etch(address(registry), abi.encodePacked(address(new Registry()).code, "v2"));
        registry.setFee(month, fee);
        (uint256 november,) = registry.lastFees();
        assert(november == 0);
    }
}
"#,
    );

    assert_symbolic(cmd.args(symbolic_contract("SymbolicTypeKeys"))).failure().stdout_eq(str![[
        r#"
...
Ran 8 tests for test/SymbolicTypeKeys.t.sol:SymbolicTypeKeys
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] calldata=[..] args=[10, 1]] checkCodeWithData(uint8,uint256) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] calldata=[..] args=[7, 8389]] checkConstructor(uint256,uint256) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] calldata=[..] args=[10, 1]] checkEnum(uint8,uint256) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] calldata=[..] args=[0xeb3c6901]] checkInterface(bytes4) ([METRICS])
[PASS] checkOtherEnum(uint8,uint256) ([METRICS])
[PASS] checkOtherError(bytes4) ([METRICS])
[PASS] checkOtherInterface(bytes4) ([METRICS])
[PASS] checkOtherThanVault(bytes4) ([METRICS])
Suite result: FAILED. 4 passed; 4 failed; 0 skipped; [ELAPSED]
...
"#
    ]]);
}

// `setUp` writes entries of mappings behind constant keys, of which the code only holds the folded
// slot. Also with zeros for unwritten storage, a symbolic key may name such a mapping, and the run
// does not claim the contrary where no search finds the constant keys.
#[forgetest_init]
fn symbolic_zero_init_keeps_entries_of_folded_mappings(prj: _, cmd: _) {
    prj.update_config(|config| config.optimizer = Some(true));
    prj.add_test(
        "SymbolicFoldedSetupEntries.t.sol",
        r#"
interface IReceiver {
    function onFlash(address token, uint256 amount) external returns (bytes32);
    function onSwap(address token, uint256 amount) external returns (bytes32);
}

contract Limits {
    mapping(bytes4 => mapping(uint256 => uint256)) public limits;

    function set(uint256 kind, uint256 limit) external {
        limits[IReceiver.onFlash.selector][kind] = limit;
    }
}

contract Hooks {
    mapping(bytes4 => mapping(bytes4 => mapping(uint256 => uint256))) public hooks;

    function set(uint256 kind, uint256 hook) external {
        hooks[IReceiver.onFlash.selector][IReceiver.onSwap.selector][kind] = hook;
    }
}

/// forge-config: default.symbolic.storage_layout = "zero_init"
contract SymbolicFoldedSetupEntries {
    Limits limits;
    Hooks hooks;

    function setUp() public {
        limits = new Limits();
        limits.set(4, 1);
        hooks = new Hooks();
        hooks.set(4, 1);
    }

    function checkLimit(bytes4 selector) public view {
        assert(limits.limits(selector, 4) == 0);
    }

    function checkOtherKind(bytes4 selector, uint256 kind) public view {
        require(kind != 4);
        assert(limits.limits(selector, kind) == 0);
    }

    function checkOtherSelector(bytes4 selector, uint256 kind) public view {
        require(selector != IReceiver.onFlash.selector);
        assert(limits.limits(selector, kind) == 0);
    }

    // No search finds two selectors as keys.
    function checkHook(bytes4 first, bytes4 second) public view {
        assert(hooks.hooks(first, second, 4) == 0);
    }

    function checkOtherHook(bytes4 first, bytes4 second, uint256 kind) public view {
        require(kind != 4);
        assert(hooks.hooks(first, second, kind) == 0);
    }
}
"#,
    );

    assert_symbolic(cmd.args(symbolic_contract("SymbolicFoldedSetupEntries")))
        .failure()
        .stdout_eq(str![[r#"
...
Ran 5 tests for test/SymbolicFoldedSetupEntries.t.sol:SymbolicFoldedSetupEntries
[FAIL: incomplete symbolic execution (Stuck): unsupported symbolic execution feature: symbolic Keccak counterexample model did not validate] checkHook(bytes4,bytes4) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] calldata=[..] args=[0x307d3b11]] checkLimit(bytes4) ([METRICS])
[PASS] checkOtherHook(bytes4,bytes4,uint256) ([METRICS])
[PASS] checkOtherKind(bytes4,uint256) ([METRICS])
[PASS] checkOtherSelector(bytes4,uint256) ([METRICS])
Suite result: FAILED. 3 passed; 2 failed; 0 skipped; [ELAPSED]
...
"#]]);
}

// The optimizer also folds the entries of mappings that no storage layout of a deployed contract
// declares: those of diamond storage, those of a contract that the test creates, and those that
// assembly keeps in transient storage. A symbolic key that goes through such a mapping reaches the
// folded entry of a constant key all the same.
#[forgetest_init]
fn symbolic_folded_entry_without_layout_aliases_symbolic_write(prj: _, cmd: _) {
    prj.update_config(|config| config.optimizer = Some(true));
    prj.add_test(
        "SymbolicFoldedEntryWithoutLayout.t.sol",
        r#"
library LimitStorage {
    struct Layout {
        mapping(uint256 => uint256) limits;
        mapping(uint256 => mapping(uint256 => uint256)) nested;
    }

    function layout() internal pure returns (Layout storage $) {
        bytes32 slot = keccak256("example.storage.limits");
        assembly {
            $.slot := slot
        }
    }
}

contract Diamond {
    function setLimit(uint256 id, uint256 value) external {
        LimitStorage.layout().limits[id] = value;
    }

    function defaultLimit() external view returns (uint256) {
        return LimitStorage.layout().limits[7];
    }

    function setNested(uint256 outer, uint256 inner, uint256 value) external {
        LimitStorage.layout().nested[outer][inner] = value;
    }

    function defaultNested() external view returns (uint256) {
        return LimitStorage.layout().nested[7][9];
    }

    function innerNested(uint256 inner) external view returns (uint256) {
        return LimitStorage.layout().nested[7][inner];
    }

    function senderNested() external view returns (uint256) {
        return LimitStorage.layout().nested[7][uint160(msg.sender)];
    }
}

contract Token {
    address constant COLLECTOR = address(0xC011EC7);
    mapping(address => uint256) balanceOf;
    mapping(address => mapping(address => uint256)) allowance;

    function mint(address to, uint256 amount) external {
        balanceOf[to] = amount;
    }

    function collected() external view returns (uint256) {
        return balanceOf[COLLECTOR];
    }

    function approve(address owner, address spender, uint256 amount) external {
        allowance[owner][spender] = amount;
    }

    function collectorAllowance() external view returns (uint256) {
        return allowance[COLLECTOR][address(0x5BE)];
    }
}

contract Transient {
    function setThenRead(uint256 key, uint256 value) external returns (uint256 result) {
        assembly {
            mstore(0x00, key)
            mstore(0x20, 3)
            tstore(keccak256(0x00, 0x40), value)
            mstore(0x00, 7)
            mstore(0x20, 3)
            result := tload(keccak256(0x00, 0x40))
        }
    }
}

contract SymbolicFoldedEntryWithoutLayout {
    Diamond diamond = new Diamond();
    Transient store = new Transient();

    function checkDiamondEntry(uint256 id, uint256 value) public {
        diamond.setLimit(id, value);
        assert(diamond.defaultLimit() == 0);
    }

    function checkDiamondOtherEntry(uint256 id, uint256 value) public {
        require(id != 7);
        diamond.setLimit(id, value);
        assert(diamond.defaultLimit() == 0);
    }

    function checkDiamondNestedEntry(uint256 outer, uint256 inner, uint256 value) public {
        diamond.setNested(outer, inner, value);
        assert(diamond.defaultNested() == 0);
    }

    function checkDiamondNestedRoot(uint256 outer, uint256 inner, uint256 value) public {
        diamond.setNested(outer, inner, value);
        assert(diamond.innerNested(inner) == 0);
    }

    function checkDiamondNestedRootAtSender(uint256 outer, uint256 value) public {
        diamond.setNested(outer, uint160(address(this)), value);
        assert(diamond.senderNested() == 0);
    }

    function checkCreatedEntry(address to, uint256 amount) public {
        Token token = new Token();
        token.mint(to, amount);
        assert(token.collected() == 0);
    }

    function checkCreatedNestedEntry(address owner, address spender, uint256 amount) public {
        Token token = new Token();
        token.approve(owner, spender, amount);
        assert(token.collectorAllowance() == 0);
    }

    function checkTransientEntry(uint256 key, uint256 value) public {
        assert(store.setThenRead(key, value) == 0);
    }

    function checkTransientOtherEntry(uint256 key, uint256 value) public {
        require(key != 7);
        assert(store.setThenRead(key, value) == 0);
    }
}
"#,
    );

    assert_symbolic(cmd.args(symbolic_contract("SymbolicFoldedEntryWithoutLayout")))
        .failure()
        .stdout_eq(str![[r#"
...
Ran 9 tests for test/SymbolicFoldedEntryWithoutLayout.t.sol:SymbolicFoldedEntryWithoutLayout
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] calldata=[..] args=[0x000000000000000000000000000000000C011ec7, 1]] checkCreatedEntry(address,uint256) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] calldata=[..] args=[0x000000000000000000000000000000000C011ec7, 0x00000000000000000000000000000000000005BE, 1]] checkCreatedNestedEntry(address,address,uint256) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] calldata=[..] args=[7, 1]] checkDiamondEntry(uint256,uint256) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] calldata=[..] args=[7, 9, 1]] checkDiamondNestedEntry(uint256,uint256,uint256) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] calldata=[..] args=[7, 0, 1]] checkDiamondNestedRoot(uint256,uint256,uint256) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] calldata=[..] args=[7, 1]] checkDiamondNestedRootAtSender(uint256,uint256) ([METRICS])
[PASS] checkDiamondOtherEntry(uint256,uint256) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] calldata=[..] args=[7, 1]] checkTransientEntry(uint256,uint256) ([METRICS])
[PASS] checkTransientOtherEntry(uint256,uint256) ([METRICS])
Suite result: FAILED. 2 passed; 7 failed; 0 skipped; [ELAPSED]
...
"#]]);
}

// The code of a folded slot need not push the key of its entry: it builds a selector or an array
// element from pieces, and a slot that `cast index` printed stands alone. The key then comes from
// the scratch space, the storage layout, the accessed slots, or the literals of the sources.
#[forgetest_init]
fn symbolic_folded_slots_alias_symbolic_writes(prj: _, cmd: _) {
    prj.update_config(|config| config.optimizer = Some(true));
    prj.add_test(
        "SymbolicFoldedSlots.t.sol",
        r#"
interface Vm {
    function load(address target, bytes32 slot) external view returns (bytes32);
}

address constant TREASURY = address(0xBEEF);
address constant SPENDER = address(0xCAFE);

contract Market {
    mapping(address => uint256)[2] shares;
    mapping(bytes4 => uint256) limits;

    function mint(uint256 outcome, address user, uint256 amount) external {
        shares[outcome][user] = amount;
    }

    function treasuryShares() external view returns (uint256) {
        return shares[1][TREASURY];
    }

    function setLimit(bytes4 selector, uint256 limit) external {
        limits[selector] = limit;
    }

    function mintLimit() external view returns (uint256) {
        return limits[this.mint.selector];
    }
}

contract Book {
    uint256[][2] orders;

    function place(uint256 side, uint256 amount) external {
        orders[side].push(amount);
    }

    // The first word of `orders[1]` is at `keccak256(uint256(1))`.
    function firstAsk() external view returns (uint256 amount) {
        if (orders[1].length == 0) return 0;
        assembly {
            amount := sload(0xb10e2d527612073b26eecdfd717e6a320cf44b4afac2b0732d9fcbe2b7fa0cf6)
        }
    }
}

contract Token {
    uint256 supply;
    mapping(address => mapping(address => uint256)) allowance;

    function approve(address owner, address spender, uint256 amount) external {
        allowance[owner][spender] = amount;
    }
}

contract SymbolicFoldedSlots {
    Vm constant vm = Vm(address(uint160(uint256(keccak256("hevm cheat code")))));
    // The slot of `allowance[TREASURY][SPENDER]`.
    bytes32 constant ALLOWANCE = 0x1977078c0583085679b11112ff54a93eedb42611988e1a56b6513ecd6ab50417;
    Market market = new Market();

    function checkTreasuryShares(uint256 outcome, address user, uint256 amount) public {
        market.mint(outcome, user, amount);
        assert(market.treasuryShares() == 0);
    }

    function checkOtherShares(uint256 outcome, address user, uint256 amount) public {
        require(outcome != 1 || user != TREASURY);
        market.mint(outcome, user, amount);
        assert(market.treasuryShares() == 0);
    }

    function checkMintLimit(bytes4 selector, uint256 limit) public {
        market.setLimit(selector, limit);
        assert(market.mintLimit() == 0);
    }

    function checkFirstAsk(uint256 side, uint256 amount) public {
        Book book = new Book();
        book.place(side, amount);
        assert(book.firstAsk() == 0);
    }

    function checkLoadedAllowance(address owner, address spender, uint256 amount) public {
        Token token = new Token();
        token.approve(owner, spender, amount);
        assert(vm.load(address(token), ALLOWANCE) == 0);
    }

    function checkOtherLoadedAllowance(address owner, address spender, uint256 amount) public {
        require(owner != TREASURY || spender != SPENDER);
        Token token = new Token();
        token.approve(owner, spender, amount);
        assert(vm.load(address(token), ALLOWANCE) == 0);
    }
}
"#,
    );

    assert_symbolic(cmd.args(symbolic_contract("SymbolicFoldedSlots"))).failure().stdout_eq(str![
        [r#"
...
Ran 6 tests for test/SymbolicFoldedSlots.t.sol:SymbolicFoldedSlots
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] calldata=[..] args=[1, 1]] checkFirstAsk(uint256,uint256) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] calldata=[..] args=[0x000000000000000000000000000000000000bEEF, 0x000000000000000000000000000000000000cafE, 1]] checkLoadedAllowance(address,address,uint256) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] calldata=[..] args=[0x836a1040, 1]] checkMintLimit(bytes4,uint256) ([METRICS])
[PASS] checkOtherLoadedAllowance(address,address,uint256) ([METRICS])
[PASS] checkOtherShares(uint256,address,uint256) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] calldata=[..] args=[1, 0x000000000000000000000000000000000000bEEF, 1]] checkTreasuryShares(uint256,address,uint256) ([METRICS])
Suite result: FAILED. 2 passed; 4 failed; 0 skipped; [ELAPSED]
...
"#]
    ]);
}

// A dependency names the key of `vaultAllowance`, which the search only tries for a folded slot
// that nothing else explains. No source gives that of `reserveAllowance`, so a write through a
// symbolic key may reach its slot, also where a condition selects it. The slots that a source
// spells, as a label or as a literal, are no entries of a mapping.
#[forgetest_init]
fn symbolic_folded_slot_with_unknown_key_is_incomplete(prj: _, cmd: _) {
    prj.update_config(|config| config.optimizer = Some(true));
    prj.add_lib(
        "book/Book.sol",
        r#"
library Accounts {
    address internal constant VAULT = 0xBA12222222228d8Ba445958a75a0704d566BF2C8;
    address internal constant RESERVE = address(uint160(uint256(keccak256("book.reserve"))));
}

library Slots {
    bytes32 internal constant PAUSED = keccak256("book.storage.paused");
    bytes32 internal constant FEE = 0x5a5a35acfbc15ff81a39ae7d344fd709f28e8600b4aa8c65c6b64bfe7fe36b07;
}
"#,
    );
    prj.add_test(
        "SymbolicFoldedUnknownKey.t.sol",
        r#"
import {Accounts, Slots} from "../lib/book/Book.sol";

contract Token {
    mapping(address => mapping(address => uint256)) allowance;

    function approve(address owner, address spender, uint256 amount) external {
        allowance[owner][spender] = amount;
    }

    function vaultAllowance(address spender) external view returns (uint256) {
        return allowance[Accounts.VAULT][spender];
    }

    function reserveAllowance(address spender) external view returns (uint256) {
        return allowance[Accounts.RESERVE][spender];
    }

    function settings() external view returns (uint256 paused, uint256 fee) {
        bytes32 pausedSlot = Slots.PAUSED;
        bytes32 feeSlot = Slots.FEE;
        assembly {
            paused := sload(pausedSlot)
            fee := sload(feeSlot)
        }
    }
}

contract SymbolicFoldedUnknownKey {
    Token token = new Token();

    function checkVaultAllowance(address owner, address spender, uint256 amount) public {
        token.approve(owner, spender, amount);
        assert(token.vaultAllowance(spender) == 0);
    }

    function checkCreatedVaultAllowance(address owner, address spender, uint256 amount) public {
        Token created = new Token();
        created.approve(owner, spender, amount);
        assert(created.vaultAllowance(spender) == 0);
    }

    function checkReserveAllowance(address owner, address spender, uint256 amount) public {
        Token created = new Token();
        created.approve(owner, spender, amount);
        assert(created.reserveAllowance(spender) == 0);
    }

    function checkSettings(address owner, address spender, uint256 amount) public {
        token.approve(owner, spender, amount);
        (uint256 paused, uint256 fee) = token.settings();
        assert(paused == 0 && fee == 0);
    }
}

contract Pool {
    struct Position {
        uint256 assets;
        uint256 debt;
    }

    mapping(address => Position) positions;
    mapping(address => mapping(address => uint256)) shares;

    function set(address owner, uint256 debt) external {
        positions[owner].debt = debt;
    }

    function setShares(address owner, address token, uint256 amount) external {
        shares[owner][token] = amount;
    }

    function debtOf(bool isReserve, address owner) external view returns (uint256) {
        Position storage reserve = positions[Accounts.RESERVE];
        Position storage position = positions[owner];
        Position storage selected = isReserve ? reserve : position;
        return selected.debt;
    }

    function debtOfOther(bool isOther, address owner) external view returns (uint256) {
        Position storage reserve = positions[Accounts.RESERVE];
        Position storage position = positions[owner];
        Position storage selected = isOther ? position : reserve;
        return selected.debt;
    }

    function sharesOf(bool isReserve, address owner, address token) external view returns (uint256) {
        mapping(address => uint256) storage reserve = shares[Accounts.RESERVE];
        mapping(address => uint256) storage position = shares[owner];
        mapping(address => uint256) storage selected = isReserve ? reserve : position;
        return selected[token];
    }
}

/// forge-config: default.symbolic.storage_layout = "zero_init"
contract SymbolicSelectedFoldedKey {
    Pool pool = new Pool();

    function checkDebt(address owner, address other, bool isReserve) public {
        require(owner != other);
        pool.set(owner, 5);
        assert(pool.debtOf(isReserve, other) != 5);
    }

    function checkDebtOfOther(address owner, address other, bool isOther) public {
        require(owner != other);
        pool.set(owner, 5);
        assert(pool.debtOfOther(isOther, other) != 5);
    }

    function checkShares(address owner, address other, address token, bool isReserve) public {
        require(owner != other);
        pool.setShares(owner, token, 5);
        assert(pool.sharesOf(isReserve, other, token) != 5);
    }
}
"#,
    );

    assert_symbolic(cmd.args(symbolic_contract("SymbolicFoldedUnknownKey"))).failure().stdout_eq(
        str![[r#"
...
Ran 4 tests for test/SymbolicFoldedUnknownKey.t.sol:SymbolicFoldedUnknownKey
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] calldata=[..] args=[0xBA12222222228d8Ba445958a75a0704d566BF2C8, [..]]] checkCreatedVaultAllowance(address,address,uint256) ([METRICS])
[FAIL: incomplete symbolic execution (Stuck): unsupported symbolic execution feature: folded mapping slot with an unknown key] checkReserveAllowance(address,address,uint256) ([METRICS])
[PASS] checkSettings(address,address,uint256) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] calldata=[..] args=[0xBA12222222228d8Ba445958a75a0704d566BF2C8, [..]]] checkVaultAllowance(address,address,uint256) ([METRICS])
Suite result: FAILED. 1 passed; 3 failed; 0 skipped; [ELAPSED]
...
"#]],
    );

    cmd.forge_fuse();
    assert_symbolic(cmd.args(symbolic_contract("SymbolicSelectedFoldedKey"))).failure().stdout_eq(
        str![[r#"
...
Ran 3 tests for test/SymbolicFoldedUnknownKey.t.sol:SymbolicSelectedFoldedKey
[FAIL: incomplete symbolic execution (Stuck): unsupported symbolic execution feature: folded mapping slot with an unknown key] checkDebt(address,address,bool) ([METRICS])
[FAIL: incomplete symbolic execution (Stuck): unsupported symbolic execution feature: folded mapping slot with an unknown key] checkDebtOfOther(address,address,bool) ([METRICS])
[FAIL: incomplete symbolic execution (Stuck): unsupported symbolic execution feature: folded mapping slot with an unknown key] checkShares(address,address,address,bool) ([METRICS])
Suite result: FAILED. 0 passed; 3 failed; 0 skipped; [ELAPSED]
...
"#]],
    );
}

// No symbolic key of these checks names the constant slot next to it, although no source spells
// that slot in hexadecimal: an entry whose key a dependency names, the folded root of the holders
// of a role, a slot whose label the contract hashes, a label that is the slot, a slot that the
// code computes from two hashes, a slot that is a decimal number, a variable at a custom base, and
// a member of an entry to which the code keeps a pointer. Nor does a key in another storage name
// an entry whose key no search finds.
#[forgetest_init]
fn symbolic_keys_do_not_name_explained_constant_slots(prj: _, cmd: _) {
    prj.update_config(|config| config.optimizer = Some(true));
    prj.add_lib(
        "book/Book.sol",
        r#"
library Tokens {
    address internal constant WETH = 0xC02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2;
}

library Kinds {
    uint256 internal constant FEE = (4711 << 20) + 321;
    uint256 internal constant TAX = (4711 << 20) + 322;
}
"#,
    );
    prj.add_test(
        "SymbolicExplainedSlots.t.sol",
        r#"
import {Kinds, Tokens} from "../lib/book/Book.sol";

contract Reserves {
    mapping(address => uint256) reserves;
    mapping(address => uint256) public balances;

    function sync(uint256 amount) external {
        reserves[Tokens.WETH] = amount;
    }

    function reserve() external view returns (uint256) {
        return reserves[Tokens.WETH];
    }

    function credit(address user, uint256 amount) external {
        balances[user] = amount;
    }
}

library AccessStorage {
    bytes32 constant MINTER = keccak256("MINTER");

    struct Layout {
        mapping(bytes32 => mapping(address => bool)) roles;
        mapping(address => uint256) balances;
    }

    function layout() internal pure returns (Layout storage $) {
        bytes32 slot = keccak256("example.storage.access");
        assembly {
            $.slot := slot
        }
    }
}

contract Diamond {
    constructor() {
        AccessStorage.layout().roles[AccessStorage.MINTER][msg.sender] = true;
    }

    function mint(address to, uint256 amount) external {
        require(AccessStorage.layout().roles[AccessStorage.MINTER][msg.sender]);
        AccessStorage.layout().balances[to] = amount;
    }

    function balanceOf(address user) external view returns (uint256) {
        return AccessStorage.layout().balances[user];
    }
}

contract NamedProxy {
    mapping(address => uint256) balances;
    string name = "vault";

    function ownerSlot() internal view returns (bytes32) {
        return bytes32(uint256(keccak256(abi.encodePacked("proxy.", name))) - 1);
    }

    function setOwner(uint256 owner) external {
        bytes32 slot = ownerSlot();
        assembly {
            sstore(slot, owner)
        }
    }

    function getOwner() external view returns (uint256 owner) {
        bytes32 slot = ownerSlot();
        assembly {
            owner := sload(slot)
        }
    }

    function credit(address user, uint256 amount) external {
        balances[user] = amount;
    }
}

contract LabelSlot {
    bytes32 constant FEE = "vault.settings.fee";

    mapping(address => uint256) balances;

    function setFee(uint256 fee) external {
        bytes32 slot = FEE;
        assembly {
            sstore(slot, fee)
        }
    }

    function getFee() external view returns (uint256 fee) {
        bytes32 slot = FEE;
        assembly {
            fee := sload(slot)
        }
    }

    function credit(address user, uint256 amount) external {
        balances[user] = amount;
    }
}

contract Records {
    bytes32 constant RECORDS = keccak256("records");

    mapping(address => uint256) balances;

    function slotOf(bytes32 table) internal pure returns (bytes32) {
        return RECORDS ^ keccak256(abi.encodePacked(table));
    }

    function setRecord(bytes32 table, uint256 record) external {
        bytes32 slot = slotOf(table);
        assembly {
            sstore(slot, record)
        }
    }

    function getRecord(bytes32 table) external view returns (uint256 record) {
        bytes32 slot = slotOf(table);
        assembly {
            record := sload(slot)
        }
    }

    function credit(address user, uint256 amount) external {
        balances[user] = amount;
    }
}

contract DecimalSlot {
    uint256 constant CAP = 97302481566420197813559764028145937720618853940271665518204937716025839140711;

    mapping(address => uint256) balances;

    function setCap(uint256 cap) external {
        assembly {
            sstore(CAP, cap)
        }
    }

    function getCap() external view returns (uint256 cap) {
        assembly {
            cap := sload(CAP)
        }
    }

    function credit(address user, uint256 amount) external {
        balances[user] = amount;
    }
}

contract CustomBase layout at 2 ** 200 {
    uint256 public total;
    mapping(address => uint256) balances;

    function credit(address user, uint256 amount) external {
        balances[user] = amount;
        total = amount;
    }
}

contract Volumes {
    struct Volume {
        uint256 day;
        uint256 total;
    }

    mapping(uint256 => mapping(uint256 => Volume)) volumes;
    mapping(address => uint256) balances;

    function send(address user, uint256 amount, bool native) external {
        Volume storage volume = native ? volumes[1][7] : volumes[1][9];
        balances[user] = amount;
        volume.total = amount;
    }

    function balanceOf(address user) external view returns (uint256) {
        return balances[user];
    }
}

contract Hooks {
    mapping(uint256 => uint256) hooks;

    function setHooks(uint256 fee, uint256 tax) external {
        hooks[Kinds.FEE] = fee;
        hooks[Kinds.TAX] = tax;
    }

    function getHooks() external view returns (uint256 fee, uint256 tax) {
        return (hooks[Kinds.FEE], hooks[Kinds.TAX]);
    }

    function lock(address user) external {
        assembly {
            mstore(0, user)
            mstore(0x20, 0)
            tstore(keccak256(0, 0x40), 1)
        }
    }
}

contract SymbolicExplainedSlots {
    Reserves reserves = new Reserves();
    Diamond diamond = new Diamond();
    NamedProxy proxy = new NamedProxy();
    LabelSlot label = new LabelSlot();
    Records records = new Records();
    DecimalSlot decimal = new DecimalSlot();
    CustomBase base = new CustomBase();
    Volumes volumes = new Volumes();
    Hooks hooks = new Hooks();

    function checkEntryAtKeyOfDependency(address user, uint256 amount, uint256 reserve) public {
        reserves.sync(reserve);
        reserves.credit(user, amount);
        assert(reserves.reserve() == reserve);
    }

    function checkRootOfRole(address user, uint256 amount) public {
        diamond.mint(user, amount);
        assert(diamond.balanceOf(user) == amount);
    }

    function checkHashedLabel(address user, uint256 amount, uint256 owner) public {
        proxy.setOwner(owner);
        proxy.credit(user, amount);
        assert(proxy.getOwner() == owner);
    }

    function checkLabel(address user, uint256 amount, uint256 fee) public {
        label.setFee(fee);
        label.credit(user, amount);
        assert(label.getFee() == fee);
    }

    function checkComputedSlot(address user, uint256 amount, uint256 version) public {
        records.setRecord("version", version);
        records.credit(user, amount);
        assert(records.getRecord("version") == version);
    }

    function checkDecimalSlot(address user, uint256 amount, uint256 cap) public {
        decimal.setCap(cap);
        decimal.credit(user, amount);
        assert(decimal.getCap() == cap);
    }

    function checkCustomBase(address user, uint256 amount) public {
        base.credit(user, amount);
        assert(base.total() == amount);
    }

    function checkEntryBehindPointer(address user, uint256 amount, bool native) public {
        volumes.send(user, amount, native);
        assert(volumes.balanceOf(user) == amount);
    }

    function checkEntryInOtherStorage(address user, uint256 amount, uint256 hook) public {
        hooks.setHooks(hook, 1);
        hooks.lock(user);
        reserves.credit(user, amount);
        (uint256 fee,) = hooks.getHooks();
        assert(fee == hook);
    }
}
"#,
    );

    assert_symbolic(cmd.args(symbolic_contract("SymbolicExplainedSlots"))).success().stdout_eq(
        str![[r#"
...
Ran 9 tests for test/SymbolicExplainedSlots.t.sol:SymbolicExplainedSlots
[PASS] checkComputedSlot(address,uint256,uint256) ([METRICS])
[PASS] checkCustomBase(address,uint256) ([METRICS])
[PASS] checkDecimalSlot(address,uint256,uint256) ([METRICS])
[PASS] checkEntryAtKeyOfDependency(address,uint256,uint256) ([METRICS])
[PASS] checkEntryBehindPointer(address,uint256,bool) ([METRICS])
[PASS] checkEntryInOtherStorage(address,uint256,uint256) ([METRICS])
[PASS] checkHashedLabel(address,uint256,uint256) ([METRICS])
[PASS] checkLabel(address,uint256,uint256) ([METRICS])
[PASS] checkRootOfRole(address,uint256) ([METRICS])
Suite result: ok. 9 passed; 0 failed; 0 skipped; [ELAPSED]
...
"#]],
    );
}

// The optimizer folds the slots of a table with constant keys. One search explains all of them, so
// that none counts as a possible balance, whether a layout declares the table or it is only next to
// the balances, in a struct that no layout declares.
#[forgetest_init]
fn symbolic_keys_do_not_name_entries_of_constant_table(prj: _, cmd: _) {
    prj.update_config(|config| config.optimizer = Some(true));
    add_literals(&prj, "ManyLiterals", 150);
    let table = |name: &str, header: &str, prefix: &str| {
        let keys = (1..=4u64).flat_map(|kind| (1..=3u64).map(move |tier| (kind, tier)));
        let set = keys
            .clone()
            .map(|(kind, tier)| format!("        {prefix}rates[{kind}][{tier}] = {tier};\n"))
            .collect::<String>();
        let sum = keys
            .map(|(kind, tier)| format!("{prefix}rates[{kind}][{tier}]"))
            .collect::<Vec<_>>()
            .join(" + ");
        format!(
            r#"
contract {name} {{
{header}

    function init() external {{
{set}    }}

    function sum() external view returns (uint256) {{
        return {sum};
    }}

    function credit(address user, uint256 amount) external {{
        {prefix}balances[user] = amount;
    }}
}}
"#
        )
    };
    let declared = table(
        "RateTable",
        r#"    mapping(uint256 => mapping(uint256 => uint256)) rates;
    mapping(address => uint256) balances;"#,
        "",
    );
    let facet = table(
        "RateFacet",
        r#"    struct Store {
        uint256 total;
        mapping(uint256 => mapping(uint256 => uint256)) rates;
        mapping(address => uint256) balances;
    }

    function store() private pure returns (Store storage s) {
        bytes32 slot = keccak256("rates.storage");
        assembly {
            s.slot := slot
        }
    }"#,
        "store().",
    );
    prj.add_test(
        "SymbolicRateTable.t.sol",
        &format!(
            r#"
{declared}
{facet}
contract SymbolicRateTable {{
    RateTable table = new RateTable();
    RateFacet facet = new RateFacet();

    function setUp() public {{
        table.init();
        facet.init();
    }}

    function checkTable(address user, uint256 amount) public {{
        table.credit(user, amount);
        assert(table.sum() == 24);
    }}

    function checkFacet(address user, uint256 amount) public {{
        facet.credit(user, amount);
        assert(facet.sum() == 24);
    }}
}}
"#
        ),
    );

    assert_symbolic(cmd.args(symbolic_contract("SymbolicRateTable"))).success().stdout_eq(str![[
        r#"
...
Ran 2 tests for test/SymbolicRateTable.t.sol:SymbolicRateTable
[PASS] checkFacet(address,uint256) ([METRICS])
[PASS] checkTable(address,uint256) ([METRICS])
Suite result: ok. 2 passed; 0 failed; 0 skipped; [ELAPSED]
...
"#
    ]]);
}

// A constant mapping root is only searched when it is compared with a written key under another
// root, only in variables that nest a mapping three levels deep, and ERC-7201 namespace roots are
// skipped, so high pushed bases in contracts with two-level mappings, namespaces, or unused
// three-level mappings do not exhaust the nested folded-slot budget even with many project
// literals. A folded root that the search does not reach within its own budget, such as
// `values[62837400007][62837400009]` behind every pair of the many candidate keys, reports
// incomplete instead of a fixed slot that a write through `values[k1][k2]` never reaches.
#[forgetest_init]
fn symbolic_mapping_root_resolution_skips_non_matching_layouts(prj: _, cmd: _) {
    add_literals(&prj, "ManyLiterals", 800);
    prj.add_test(
        "SymbolicBudgetSafeMappingRoots.t.sol",
        r#"
contract TwoLevelAndDiamond {
    mapping(uint256 => mapping(uint256 => uint256)) allowances;
    bytes32 private constant DIAMOND_SLOT =
        0x4444444444444444444444444444444444444444444444444444444444444444;

    function setDiamond(uint256 k, uint256 v) external {
        bytes32 slot = keccak256(abi.encode(k, DIAMOND_SLOT));
        assembly {
            sstore(slot, v)
        }
    }

    function getDiamond(uint256 k) external view returns (uint256 v) {
        bytes32 slot = keccak256(abi.encode(k, DIAMOND_SLOT));
        assembly {
            v := sload(slot)
        }
    }

    function setThreeLevelRaw(uint256 k1, uint256 k2, uint256 id, uint256 v) external {
        bytes32 slot = keccak256(abi.encode(id, keccak256(abi.encode(k2, keccak256(abi.encode(k1, uint256(0)))))));
        assembly {
            sstore(slot, v)
        }
    }
}

contract ThreeLevelWithNamespace {
    mapping(uint256 => mapping(uint256 => mapping(uint256 => uint256))) values;

    /// @custom:storage-location erc7201:example.storage.ERC20
    struct OuterStorage {
        InnerStorage inner;
    }

    struct InnerStorage {
        mapping(uint256 => uint256) balances;
    }

    bytes32 private constant ERC20_SLOT =
        0x792b309ed1024743406dc085f9859a5c6895fd893b6d7dafa1a05c10ff9c8f00;

    function _outer() private pure returns (OuterStorage storage $) {
        assembly {
            $.slot := ERC20_SLOT
        }
    }

    function setNamespaced(uint256 k, uint256 v) external {
        _outer().inner.balances[k] = v;
    }

    function getNamespaced(uint256 k) external view returns (uint256) {
        return _outer().inner.balances[k];
    }

    function set(uint256 k1, uint256 k2, uint256 id, uint256 v) external {
        values[k1][k2][id] = v;
    }
}

contract UnusedThreeLevelAndDiamond {
    mapping(uint256 => mapping(uint256 => mapping(uint256 => uint256))) values;
    mapping(uint256 => uint256) other;
    bytes32 private constant DIAMOND_SLOT =
        0x5555555555555555555555555555555555555555555555555555555555555555;

    function setDiamond(uint256 k, uint256 v) external {
        bytes32 slot = keccak256(abi.encode(k, DIAMOND_SLOT));
        assembly {
            sstore(slot, v)
        }
    }

    function setOther(uint256 k, uint256 v) external {
        other[k] = v;
    }

    function getDiamond(uint256 k) external view returns (uint256 v) {
        bytes32 slot = keccak256(abi.encode(k, DIAMOND_SLOT));
        assembly {
            v := sload(slot)
        }
    }
}

contract FarFoldedRoot {
    mapping(uint256 => mapping(uint256 => mapping(uint256 => uint256))) values;
    uint256 private constant OUTER = 62837400007;
    uint256 private constant INNER = 62837400009;
    // `values[OUTER][INNER]`, as the optimizer folds it.
    bytes32 private constant FOLDED_SLOT =
        0xadc12205bda06b57eb79e07b4ca24497e4f2ea89117360420a28a86f09243cf7;

    function setFoldedEntry(uint256 id, uint256 v) external {
        bytes32 slot = keccak256(abi.encode(id, FOLDED_SLOT));
        assembly {
            sstore(slot, v)
        }
    }

    function getFoldedEntry(uint256 id) external view returns (uint256 v) {
        bytes32 slot = keccak256(abi.encode(id, FOLDED_SLOT));
        assembly {
            v := sload(slot)
        }
    }

    function set(uint256 k1, uint256 k2, uint256 id, uint256 v) external {
        values[k1][k2][id] = v;
    }
}

contract SymbolicBudgetSafeMappingRoots {
    TwoLevelAndDiamond twoLevel = new TwoLevelAndDiamond();
    ThreeLevelWithNamespace namespaced = new ThreeLevelWithNamespace();
    UnusedThreeLevelAndDiamond unusedThreeLevel = new UnusedThreeLevelAndDiamond();
    FarFoldedRoot farFolded = new FarFoldedRoot();

    function checkDiamondAgainstThreeLevelInTwoLevelContract(
        uint256 k,
        uint256 k1,
        uint256 k2,
        uint256 id,
        uint256 a,
        uint256 b
    ) public {
        twoLevel.setDiamond(k, a);
        twoLevel.setThreeLevelRaw(k1, k2, id, b);
        assert(twoLevel.getDiamond(k) == a);
    }

    function checkNestedErc7201AgainstThreeLevelWithManyLiterals(
        uint256 k,
        uint256 k1,
        uint256 k2,
        uint256 id,
        uint256 a,
        uint256 b
    ) public {
        namespaced.setNamespaced(k, a);
        namespaced.set(k1, k2, id, b);
        assert(namespaced.getNamespaced(k) == a);
    }

    function checkDiamondNextToUnusedThreeLevel(uint256 k, uint256 a, uint256 b) public {
        unusedThreeLevel.setDiamond(k, a);
        unusedThreeLevel.setOther(k, b);
        assert(unusedThreeLevel.getDiamond(k) == a);
    }

    function checkFoldedRootPastBudget(uint256 k1, uint256 k2, uint256 id, uint256 a, uint256 b) public {
        farFolded.setFoldedEntry(id, a);
        farFolded.set(k1, k2, id, b);
        assert(farFolded.getFoldedEntry(id) == a);
    }
}
"#,
    );

    assert_symbolic(cmd.args(symbolic_contract("SymbolicBudgetSafeMappingRoots")))
    .failure()
    .stdout_eq(str![[r#"
...
Ran 4 tests for test/SymbolicBudgetSafeMappingRoots.t.sol:SymbolicBudgetSafeMappingRoots
[PASS] checkDiamondAgainstThreeLevelInTwoLevelContract(uint256,uint256,uint256,uint256,uint256,uint256) ([METRICS])
[PASS] checkDiamondNextToUnusedThreeLevel(uint256,uint256,uint256) ([METRICS])
[FAIL: incomplete symbolic execution (Stuck): unsupported symbolic execution feature: folded mapping slot search incomplete] checkFoldedRootPastBudget(uint256,uint256,uint256,uint256,uint256) ([METRICS])
[PASS] checkNestedErc7201AgainstThreeLevelWithManyLiterals(uint256,uint256,uint256,uint256,uint256,uint256) ([METRICS])
Suite result: FAILED. 3 passed; 1 failed; 0 skipped; [ELAPSED]
...
"#]]);
}

// The search for the preimage of a constant slot does not finish with this many literals. It is
// only needed next to a symbolic key that may name a nested entry, and never for the slot of
// OpenZeppelin's `ReentrancyGuard`.
#[forgetest_init]
fn symbolic_constant_slots_past_search_budget(prj: _, cmd: _) {
    add_literals(&prj, "ManyLiterals", 700);
    prj.add_test(
        "SymbolicConstantSlots.t.sol",
        r#"
contract Vault {
    mapping(address => uint256) public balances;
    mapping(address => mapping(address => uint256)) public allowance;

    // The namespace root `openzeppelin.storage.ReentrancyGuard`.
    bytes32 private constant GUARD_SLOT =
        0x9b779b17422d0df92223018b32b4d1fa46e071723d6817e2486d003becc55f00;
    bytes32 private constant FEE_SLOT =
        0x5555555555555555555555555555555555555555555555555555555555555555;

    modifier nonReentrant() {
        bytes32 slot = GUARD_SLOT;
        uint256 entered;
        assembly {
            entered := sload(slot)
        }
        require(entered != 2);
        assembly {
            sstore(slot, 2)
        }
        _;
        assembly {
            sstore(slot, 1)
        }
    }

    function deposit(address to, uint256 amount) external nonReentrant {
        balances[to] = amount;
    }

    function approve(address owner, address spender, uint256 amount) external nonReentrant {
        allowance[owner][spender] = amount;
    }

    function depositWithFee(address to, uint256 amount) external {
        uint256 fee;
        bytes32 slot = FEE_SLOT;
        assembly {
            sstore(slot, 3)
        }
        balances[to] = amount;
        assembly {
            fee := sload(slot)
        }
        balances[to] -= fee;
    }

    function approveWithFee(address owner, address spender, uint256 amount) external {
        uint256 fee;
        bytes32 slot = FEE_SLOT;
        assembly {
            sstore(slot, 3)
        }
        allowance[owner][spender] = amount;
        assembly {
            fee := sload(slot)
        }
        allowance[owner][spender] -= fee;
    }
}

interface Vm {
    function load(address target, bytes32 slot) external view returns (bytes32);
}

contract SymbolicConstantSlots {
    Vm constant vm = Vm(address(uint160(uint256(keccak256("hevm cheat code")))));

    Vault vault = new Vault();

    function checkGuard(address to, uint256 amount) public {
        vault.deposit(to, amount);
        assert(vault.balances(to) == amount);
    }

    function checkGuardNextToNestedEntry(address owner, address spender, uint256 amount) public {
        vault.approve(owner, spender, amount);
        assert(vault.allowance(owner, spender) == amount);
    }

    function checkOtherConstant(address to, uint256 amount) public {
        if (amount < 3) return;
        vault.depositWithFee(to, amount);
        assert(vault.balances(to) == amount - 3);
    }

    // The entry may be the constant slot, as far as the unfinished search can tell.
    function checkOtherConstantNextToNestedEntry(address owner, address spender, uint256 amount) public {
        if (amount < 3) return;
        vault.approveWithFee(owner, spender, amount);
        assert(vault.allowance(owner, spender) == amount - 3);
    }

    // The search starts in a cheatcode call that forks on its slot and runs again for each slot.
    function checkOtherConstantBeforeForkedLoad(address owner, address spender, uint256 x) public {
        Vault created = new Vault();
        created.depositWithFee(address(this), 3);
        uint256 slot;
        assembly {
            slot := eq(x, 7)
        }
        vm.load(address(created), bytes32(slot));
        assert(created.allowance(owner, spender) == 0);
    }
}
"#,
    );

    assert_symbolic(cmd.args(symbolic_contract("SymbolicConstantSlots"))).failure().stdout_eq(str![[
        r#"
...
Ran 5 tests for test/SymbolicConstantSlots.t.sol:SymbolicConstantSlots
[PASS] checkGuard(address,uint256) ([METRICS])
[PASS] checkGuardNextToNestedEntry(address,address,uint256) ([METRICS])
[PASS] checkOtherConstant(address,uint256) ([METRICS])
[FAIL: incomplete symbolic execution (Stuck): unsupported symbolic execution feature: folded mapping slot search incomplete] checkOtherConstantBeforeForkedLoad(address,address,uint256) ([METRICS])
[FAIL: incomplete symbolic execution (Stuck): unsupported symbolic execution feature: folded mapping slot search incomplete] checkOtherConstantNextToNestedEntry(address,address,uint256) ([METRICS])
Suite result: FAILED. 3 passed; 2 failed; 0 skipped; [ELAPSED]
...
"#
    ]]);
}

// A diamond-style root compared with a written three-level mapping is searched against every pair
// of candidate keys. With a few hundred keys, as an unoptimized ERC721 has, that search completes
// within the root budget, kept apart from the budget of constant slots, so the diamond entry
// proves disjoint and the folded `values[7][9]` still aliases a write through `values[k1][k2]`.
#[forgetest_init]
fn symbolic_folded_root_search_covers_hundreds_of_keys(prj: _, cmd: _) {
    add_literals(&prj, "ManyLiterals", 300);
    prj.add_test(
        "SymbolicRootSearchBudget.t.sol",
        r#"
contract ThreeLevelAndDiamond {
    mapping(uint256 => mapping(uint256 => mapping(uint256 => uint256))) values;
    // `keccak256("diamond.standard.diamond.storage")`, not spelled as a literal so the root search
    // runs.
    bytes32 private constant DIAMOND_SLOT =
        0xc8fcad8db84d3cc18b4c41d551ea0ee66dd599cde068d998e57d5e09332c131c;
    uint256 private constant OUTER = 7;
    uint256 private constant INNER = 9;
    // `values[OUTER][INNER]`, as the optimizer folds it.
    bytes32 private constant FOLDED_SLOT =
        0x2d390500d99c0cb105fe18b4a7720295aed43a41f81c807ea7d6911c81d571c5;

    function setDiamond(uint256 k, uint256 v) external {
        bytes32 slot = keccak256(abi.encode(k, DIAMOND_SLOT));
        assembly {
            sstore(slot, v)
        }
    }

    function getDiamond(uint256 k) external view returns (uint256 v) {
        bytes32 slot = keccak256(abi.encode(k, DIAMOND_SLOT));
        assembly {
            v := sload(slot)
        }
    }

    function setFoldedEntry(uint256 id, uint256 v) external {
        bytes32 slot = keccak256(abi.encode(id, FOLDED_SLOT));
        assembly {
            sstore(slot, v)
        }
    }

    function getFoldedEntry(uint256 id) external view returns (uint256 v) {
        bytes32 slot = keccak256(abi.encode(id, FOLDED_SLOT));
        assembly {
            v := sload(slot)
        }
    }

    function set(uint256 k1, uint256 k2, uint256 id, uint256 v) external {
        values[k1][k2][id] = v;
    }
}

contract SymbolicRootSearchBudget {
    ThreeLevelAndDiamond store = new ThreeLevelAndDiamond();

    function checkDiamondAgainstWrittenThreeLevel(uint256 k, uint256 k1, uint256 k2, uint256 id, uint256 a, uint256 b) public {
        store.setDiamond(k, a);
        store.set(k1, k2, id, b);
        assert(store.getDiamond(k) == a);
    }

    function checkFoldedEntryAliasesAfterDiamond(uint256 k, uint256 k1, uint256 k2, uint256 id, uint256 a, uint256 b) public {
        store.setDiamond(k, a);
        store.setFoldedEntry(id, a);
        store.set(k1, k2, id, b);
        assert(store.getFoldedEntry(id) == a);
    }
}
"#,
    );

    assert_symbolic(cmd.args(symbolic_contract("SymbolicRootSearchBudget")))
        .failure()
        .stdout_eq(str![[r#"
...
Ran 2 tests for test/SymbolicRootSearchBudget.t.sol:SymbolicRootSearchBudget
[PASS] checkDiamondAgainstWrittenThreeLevel(uint256,uint256,uint256,uint256,uint256,uint256) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [..]] checkFoldedEntryAliasesAfterDiamond(uint256,uint256,uint256,uint256,uint256,uint256) ([METRICS])
Suite result: FAILED. 1 passed; 1 failed; 0 skipped; [ELAPSED]
...
"#]]);
}

// Storage made arbitrary without `overwrite` keeps its `setUp` values, and replay only draws a
// modeled value where it would draw a random one, so a counterexample that depends on a slot keyed
// by calldata replays there too, and so does its artifact. A calldata key that resolves to a slot
// read at a concrete key reads its own symbol, which the model can set differently, and that slot
// still replays the value the concrete key needs, along with the other storage the model needs.
#[forgetest_init]
fn symbolic_replays_calldata_keys_of_kept_arbitrary_storage(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicKeptStorageReplay.t.sol",
        r#"
interface Vm {
    function assume(bool condition) external pure;
    function setArbitraryStorage(address target) external;
    function setArbitraryStorage(address target, bool overwrite) external;
}

contract Ledger {
    mapping(address => uint256) public balanceOf;
    mapping(address => mapping(address => uint256)) public allowance;
    mapping(uint256 => uint256) public amounts;
}

contract SymbolicKeptStorageReplay {
    Vm constant vm = Vm(0x7109709ECfa91a80626fF3989D68f67F5b1DD12D);
    Ledger immutable ledger = new Ledger();
    Ledger immutable overwritten = new Ledger();

    function setUp() public {
        vm.setArbitraryStorage(address(ledger));
        vm.setArbitraryStorage(address(overwritten), true);
    }

    function checkBalance(address account) public view {
        assert(ledger.balanceOf(account) != 42);
    }

    function checkAllowance(address owner, address spender) public view {
        assert(ledger.allowance(owner, spender) != 42);
    }

    function checkUnconstrainedKey(uint256 id) public view {
        assert(ledger.amounts(id) != 42);
    }

    function checkAliasedBalance(address account, address holder) public view {
        uint256 own = ledger.balanceOf(address(this));
        uint256 aliased = ledger.balanceOf(account);
        vm.assume(account == address(this));
        if (aliased > 1000) return;
        assert(own != 42 || overwritten.balanceOf(holder) != 7);
    }
}
"#,
    );

    assert_symbolic_witness(cmd.args(symbolic_contract("SymbolicKeptStorageReplay")))
    .failure()
    .stdout_eq(str![[r#"
...
Ran 4 tests for test/SymbolicKeptStorageReplay.t.sol:SymbolicKeptStorageReplay
[FAIL: panic: assertion failed (0x01); counterexample: [..]] checkAliasedBalance(address,address) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: [..]] checkAllowance(address,address) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: [..]] checkBalance(address) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: [..]] checkUnconstrainedKey(uint256) ([METRICS])
Suite result: FAILED. 0 passed; 4 failed; 0 skipped; [ELAPSED]
...
"#]]);

    let replayed = replay_artifacts(
        &prj,
        &mut cmd,
        "test_SymbolicKeptStorageReplay_t_sol_SymbolicKeptStorageReplay",
        str![[r#"
...
[FAIL: panic: assertion failed (0x01); counterexample: [..]] check[..] ([GAS])
...
"#]],
    );
    assert_ne!(replayed, 0);
}

// Without a fork, a slot the backend has not loaded holds zero, so a counterexample that reads one
// at a symbolic key replays where the model keeps it zero. A property that only fails for a nonzero
// value of such a slot still has no replayable counterexample.
#[forgetest_init]
fn symbolic_counterexample_prefers_zero_unloaded_storage(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicUnloadedStorage.t.sol",
        r#"
contract SymbolicUnloadedStorage {
    mapping(uint256 => uint256) values;
    mapping(uint256 => uint256) empty;
    uint256 total = 5;
    mapping(uint256 => uint256) otherEmpty;

    function setUp() public {
        values[1] = 11;
        bytes32 slot = keccak256(abi.encode(uint256(7), uint256(12345)));
        assembly {
            sstore(slot, 5)
        }
    }

    function checkEmptyPlusTotal(uint256 key, uint256 amount) public view {
        uint256 sum;
        unchecked {
            sum = empty[key] + total + amount;
        }
        assert(sum != 21);
    }

    function checkTwoUnloadedSlots(uint256 key, uint256 amount) public view {
        unchecked {
            assert(empty[key] + otherEmpty[key] + amount != 21);
        }
    }

    function checkValuesAtKey(uint256 key, uint256 amount) public view {
        uint256 sum;
        unchecked {
            sum = values[key % 4] + total + amount;
        }
        assert(sum != 21);
    }

    function checkValueIsNotSeven(uint256 key) public view {
        assert(values[key] != 7);
    }

    // Only a nonzero unwritten value fails the first branch, but the second fails with zero.
    function checkRealFailureBesideUnwritten(uint256 key, uint256 amount) public view {
        if (amount != 9) {
            assert(empty[key] == 0);
        } else {
            assert(empty[key] + amount != 9);
        }
    }

    // The fallback symbol stands for a slot `setUp` wrote, which replay reads at key 7.
    function checkAliasedHashSlot(uint256 key) public view {
        bytes32 slot = keccak256(abi.encode(key, uint256(12345)));
        uint256 value;
        assembly {
            value := sload(slot)
        }
        assert(key != 7 || value != 5);
    }

    // The other branch fails without unwritten storage, but its replay runs out of gas expanding
    // memory, so replay falls back to the aliased slot.
    /// forge-config: default.symbolic.exploration_order = "dfs"
    function checkAliasedBesideMemoryExpansion(uint256 key, bool flag) public view {
        if (flag) {
            bytes32 slot = keccak256(abi.encode(key, uint256(12345)));
            uint256 value;
            assembly {
                value := sload(slot)
            }
            assert(key != 7 || value != 5);
        } else {
            uint256[] memory words = new uint256[](100000);
            assert(words.length == 0);
        }
    }

    // The zero-storage model costs no queries beyond the counterexample's own.
    /// forge-config: default.symbolic.max_solver_queries = 3
    function checkEmptyAboveSeven(uint256 key) public view {
        assert(empty[key] > 7);
    }
}
"#,
    );

    assert_symbolic_witness(cmd.args([
        "test",
        "--symbolic",
        "--match-contract",
        "SymbolicUnloadedStorage",
        "--gas-limit",
        "2000000",
    ]))
    .failure()
    .stdout_eq(str![[r#"
...
Ran 8 tests for test/SymbolicUnloadedStorage.t.sol:SymbolicUnloadedStorage
[FAIL: panic: assertion failed (0x01); counterexample: [..]] checkAliasedBesideMemoryExpansion(uint256,bool) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: [..]] checkAliasedHashSlot(uint256) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: [..]] checkEmptyAboveSeven(uint256) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: [..]] checkEmptyPlusTotal(uint256,uint256) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: [..]] checkRealFailureBesideUnwritten(uint256,uint256) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: [..]] checkTwoUnloadedSlots(uint256,uint256) ([METRICS])
[FAIL: incomplete symbolic execution (Error): symbolic counterexample did not replay: it needs a nonzero value in storage that was never written, which `symbolic.storage_layout = "zero_init"` reads as zero] checkValueIsNotSeven(uint256) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: [..]] checkValuesAtKey(uint256,uint256) ([METRICS])
Suite result: FAILED. 0 passed; 8 failed; 0 skipped; [ELAPSED]
...
"#]]);
}

// A contract that the test deploys on a fork has no storage on the chain, so counterexamples prefer
// zero there as well. Another contract's slot may hold any value, so the reason does not suggest to
// read it as zero.
#[forgetest_init]
async fn symbolic_counterexample_prefers_zero_storage_on_fork(prj: _, cmd: _) {
    let (_api, handle) = spawn(NodeConfig::test()).await;
    prj.add_test(
        "SymbolicForkStorage.t.sol",
        r#"
contract Coin {
    mapping(address => uint256) public balanceOf;

    function mint(address to, uint256 amount) external {
        balanceOf[to] += amount;
    }

    // A transfer to the sender adds the amount.
    function transfer(address to, uint256 amount) external {
        uint256 sent = balanceOf[msg.sender];
        uint256 received = balanceOf[to];
        require(sent >= amount);
        balanceOf[msg.sender] = sent - amount;
        balanceOf[to] = received + amount;
    }
}

contract SymbolicForkStorage {
    Coin coin = new Coin();

    function checkBalance(address to, uint256 amount) public {
        coin.mint(address(this), 100);
        coin.transfer(to, amount);
        assert(coin.balanceOf(to) <= 100);
    }

    function checkBalanceIsNotSeven(address account) public view {
        assert(coin.balanceOf(account) != 7);
    }
}
"#,
    );

    let endpoint = handle.http_endpoint();
    let args = ["--fork-url", &endpoint];
    assert_symbolic_witness(cmd.args(symbolic_contract("SymbolicForkStorage")).args(args))
        .failure()
        .stdout_eq(str![[r#"
...
Ran 2 tests for test/SymbolicForkStorage.t.sol:SymbolicForkStorage
[FAIL: panic: assertion failed (0x01); counterexample: [..]] checkBalance(address,uint256) (block: 0) ([METRICS])
[FAIL: incomplete symbolic execution (Error): symbolic counterexample did not replay] checkBalanceIsNotSeven(address) (block: 0) ([METRICS])
Suite result: FAILED. 0 passed; 2 failed; 0 skipped; [ELAPSED]
...
"#]]);
}

// The slots `setUp` read are known, including those of its own contract that it read as zero after
// an isolated call.
#[forgetest_init]
fn symbolic_knows_zero_slots_read_after_isolated_calls(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicZeroSlots.t.sol",
        r#"
contract Target {}

contract SymbolicZeroSlots {
    mapping(uint256 => uint256) seen;

    function setUp() public {
        new Target();
        for (uint256 i; i < 4; i++) {
            require(seen[i] == 0);
        }
    }

    function checkSmallKeys(uint256 key) public view {
        assert(key >= 4 || seen[key] == 0);
    }
}
"#,
    );

    assert_symbolic(cmd.args(symbolic_contract("SymbolicZeroSlots"))).success().stdout_eq(str![[
        r#"
...
[PASS] checkSmallKeys(uint256) ([METRICS])
...
"#
    ]]);
}

// The zero preference for unloaded storage only applies to counterexamples, so it does not spend
// the query budget that corpus seeding needs.
#[forgetest_init]
fn symbolic_zero_storage_preference_keeps_seed_budget(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicSeedBudget.t.sol",
        r#"
contract SymbolicSeedBudget {
    mapping(uint256 => uint256) values;
    uint256 result;

    /// forge-config: default.symbolic.max_solver_queries = 3
    function testSeed(uint256 key) public {
        if (values[key] == 7) return;
        result = key;
    }

    /// forge-config: default.symbolic.max_solver_queries = 7
    function testSeedSum(uint256 key, uint256 amount) public {
        uint256 sum;
        unchecked {
            sum = values[key] + amount;
        }
        if (sum == 7) return;
        if (sum == 9) return;
        if (sum == 11) return;
        result = key;
    }

    function checkZeroValue(uint256 key) public view {
        assert(values[key] != 0);
    }
}
"#,
    );

    cmd.args([
        "test",
        "--match-test",
        "testSeed",
        "--symbolic-seed-corpus",
        "--fuzz-corpus-dir",
        "fuzz_corpus",
    ])
    .assert_success();

    // The inputs of the symbolic paths that do not return early, `testSeed(0)` and
    // `testSeedSum(0, 0)`, end their calldata with zero words.
    for (test, args) in [("testSeed", 1), ("testSeedSum", 2)] {
        let seed = format!("{}\"", "0".repeat(64 * args));
        let corpus_dir =
            prj.root().join(format!("fuzz_corpus/SymbolicSeedBudget/{test}/worker0/corpus"));
        let seeded = std::fs::read_dir(&corpus_dir)
            .unwrap()
            .any(|entry| std::fs::read_to_string(entry.unwrap().path()).unwrap().contains(&seed));
        assert!(seeded, "no symbolic seed in {}", corpus_dir.display());
    }

    // The plain model already keeps the slot zero, so no preference query adds to the two
    // satisfiability queries and the model query.
    let output = cmd
        .forge_fuse()
        .args(symbolic_test_json("checkZeroValue"))
        .assert_failure()
        .get_output()
        .stdout
        .clone();
    let result = json_test_result(&output, "checkZeroValue(uint256)");
    assert_eq!(result["symbolic"]["status"], "fail_counterexample");
    assert_eq!(result["symbolic"]["solver"]["stats"]["solver_queries"], 3);
}

// Under zero-init, an entry `setUp` wrote through a hashed key, such as a `makeAddr` actor or a
// nested mapping, compares with a symbolic key by the hash `setUp` computed. A symbolic key may
// still name an entry `setUp` wrote at a slot the run does not recognize, so a property that entry
// breaks is not proven, while a property it keeps still passes.
// Arbitrary storage reads of a `setUp` mapping entry prefer a hashed key that does not alias it,
// while a raw key may still name its slot.
#[forgetest_init]
fn symbolic_zero_init_keeps_setup_mapping_entries(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicZeroInitSetupEntries.t.sol",
        r#"
import "forge-std/Test.sol";

contract ZeroInitToken {
    mapping(address => uint256) public balanceOf;
    mapping(address => mapping(address => uint256)) public allowance;
    uint256 public totalSupply;

    constructor() {
        allowance[address(0xA11CE)][address(0xB0B)] = 1;
    }

    function mint(address to, uint256 amount) external {
        balanceOf[to] += amount;
        totalSupply += amount;
    }

    function approveFixed() external {
        allowance[address(this)][msg.sender] = 5;
    }
}

/// forge-config: default.symbolic.storage_layout = "zero_init"
contract SymbolicZeroInitSetupEntries is Test {
    ZeroInitToken token;

    function setUp() public {
        token = new ZeroInitToken();
        token.mint(makeAddr("alice"), 100);
        vm.prank(makeAddr("bob"));
        token.approveFixed();
        // The balance slot of `0x5EED`, written without hashing its key.
        vm.store(
            address(token),
            0x1b60e4b6efa5b3b2081a077a39c73f26d078de36942c6b7d19bb24716589c26f,
            bytes32(uint256(7))
        );
    }

    function checkSetupBalance(address account) public view {
        assert(token.balanceOf(account) != 100);
    }

    function checkOnlyAliceBalance(address account) public {
        assert(account == makeAddr("alice") || token.balanceOf(account) != 100);
    }

    function checkStoredBalance(address account) public view {
        assert(token.balanceOf(account) != 7);
    }

    function checkConstructorAllowance(address owner, address spender) public view {
        assert(token.allowance(owner, spender) == 0);
    }

    function checkSetupAllowance(address owner, address spender) public view {
        assert(token.allowance(owner, spender) != 5);
    }

    function checkBalanceWithinSupply(address account) public view {
        assert(token.balanceOf(account) <= token.totalSupply());
    }

    function checkRunAllowance(address owner, address spender) public {
        token.approveFixed();
        assert(token.allowance(owner, spender) == 0);
    }
}
"#,
    );
    prj.add_test(
        "SymbolicZeroInitArbitraryEntries.t.sol",
        r#"
import "forge-std/Test.sol";

contract ArbitraryBalances {
    mapping(address => uint256) public balances;

    function setBalance(address who, uint256 amount) external {
        balances[who] = amount;
    }

    function rawLoad(uint256 slot) external view returns (uint256 value) {
        assembly {
            value := sload(slot)
        }
    }
}

/// forge-config: default.symbolic.storage_layout = "zero_init"
contract SymbolicZeroInitArbitraryEntries is Test {
    // The slot of `balances[makeAddr("alice")]`.
    uint256 constant ALICE_SLOT =
        0xd3751b735d9edcdf3462f9493be94138f68ee6a5bfd2c14f7e1a7b0b58f11cca;

    ArbitraryBalances source;
    ArbitraryBalances copy;

    function setUp() public {
        source = new ArbitraryBalances();
        copy = new ArbitraryBalances();
        vm.setArbitraryStorage(address(source));
        source.setBalance(makeAddr("alice"), 100);
        vm.copyStorage(address(source), address(copy));
    }

    function checkMappingEntry(address account) public view {
        uint256 balance = source.balances(account);
        assert(balance % 50 != 0 || balance == 0 || balance > 100);
    }

    function checkRawSlot(uint256 slot) public view {
        vm.assume(slot >= ALICE_SLOT && slot <= ALICE_SLOT + 1);
        uint256 balance = copy.rawLoad(slot);
        assert(balance % 50 != 0 || balance == 0 || balance > 100);
    }
}
"#,
    );

    assert_symbolic_witness(cmd.args(symbolic_contract("SymbolicZeroInit")))
        .failure()
        .stdout_eq(
            str![[r#"
...
Ran 7 tests for test/SymbolicZeroInitSetupEntries.t.sol:SymbolicZeroInitSetupEntries
[PASS] checkBalanceWithinSupply(address) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkConstructorAllowance(address,address) ([METRICS])
[PASS] checkOnlyAliceBalance(address) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkRunAllowance(address,address) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkSetupAllowance(address,address) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkSetupBalance(address) ([METRICS])
[FAIL: incomplete symbolic execution (Stuck): unsupported symbolic execution feature: symbolic Keccak counterexample model did not validate] checkStoredBalance(address) ([METRICS])
Suite result: FAILED. 2 passed; 5 failed; 0 skipped; [ELAPSED]

Ran 2 tests for test/SymbolicZeroInitArbitraryEntries.t.sol:SymbolicZeroInitArbitraryEntries
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkMappingEntry(address) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkRawSlot(uint256) ([METRICS])
Suite result: FAILED. 0 passed; 2 failed; 0 skipped; [ELAPSED]
...
"#]]
            .unordered(),
        );
}

// Under zero-init, a symbolic mapping key never names a fixed slot that `setUp` wrote, such as
// solady's `_OWNER_SLOT`, whose top 128 bits are all ones, or the EIP-1967 implementation slot.
#[forgetest_init]
fn symbolic_zero_init_fixed_slots_do_not_alias_mapping_entries(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicZeroInitFixedSlots.t.sol",
        r#"
import "forge-std/Test.sol";

contract HighSlotOwner {
    mapping(address => uint256) public bal;

    constructor() {
        assembly {
            sstore(0xffffffffffffffffffffffffffffffffffffffffffffffffffffffff74873927, 1)
        }
    }

    function depFor(address who, uint256 a) external {
        bal[who] += a;
    }
}

contract ImplementationSlotOwner {
    mapping(address => uint256) public bal;

    constructor() {
        assembly {
            sstore(0x360894a13ba1a3210667c828492db98dca3e2076cc3735a920a3ca505d382bbc, 1)
        }
    }

    function depFor(address who, uint256 a) external {
        bal[who] += a;
    }
}

/// forge-config: default.symbolic.storage_layout = "zero_init"
contract SymbolicZeroInitFixedSlots is Test {
    HighSlotOwner high;
    ImplementationSlotOwner proxy;

    function setUp() public {
        high = new HighSlotOwner();
        proxy = new ImplementationSlotOwner();
    }

    function checkHighSlot(uint256 a, address who) public {
        a %= 1e30;
        high.depFor(who, a);
        assert(high.bal(who) == a);
    }

    function checkImplementationSlot(uint256 a, address who) public {
        a %= 1e30;
        proxy.depFor(who, a);
        assert(proxy.bal(who) == a);
    }
}
"#,
    );

    assert_symbolic(cmd.args(symbolic_contract("SymbolicZeroInitFixedSlots"))).success().stdout_eq(
        str![[r#"
...
[PASS] checkHighSlot(uint256,address) ([METRICS])
[PASS] checkImplementationSlot(uint256,address) ([METRICS])
...
"#]]
        .unordered(),
    );
}

// Each entry of the mapping is a choice between all entries written before it, so the conditions
// and words of its zero check share most of their parts.
#[forgetest_init]
fn symbolic_checks_zero_of_entry_after_many_moves(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicMappingMoves.t.sol",
        r#"
contract SymbolicMappingMoves {
    mapping(uint256 => uint256) values;

    function checkClearsMovedEntry(
        uint256[24] calldata to,
        uint256[24] calldata from,
        uint256 key
    ) public {
        for (uint256 i; i < 24; ++i) {
            values[to[i]] = values[from[i]];
        }
        if (values[key] != 0) {
            values[key] = 0;
        }
        assert(values[key] == 0);
    }
}
"#,
    );

    assert_symbolic(cmd.args(symbolic_contract("SymbolicMappingMoves"))).success().stdout_eq(str![
        [r#"
...
[PASS] checkClearsMovedEntry(uint256[24],uint256[24],uint256) ([METRICS])
...
"#]
    ]);
}

// z3 reports an error for the model request after `unsat`, which leaves its answer valid however
// the configuration names z3.
#[forgetest_init]
fn symbolic_named_z3_proves_aliasing_reads(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicAliasingReads.t.sol",
        r#"
contract SymbolicAliasingReads {
    mapping(uint256 => uint256) values;

    function checkEqualKeys(uint256 left, uint256 right) public view {
        uint256 a = values[left];
        uint256 b = values[right];
        // Only the solver sees that this makes the keys equal.
        if (left & right == left | right) assert(a & 0xff == b & 0xff);
    }
}
"#,
    );

    let z3 = std::env::split_paths(&std::env::var_os("PATH").unwrap())
        .map(|dir| dir.join("z3").with_extension(std::env::consts::EXE_EXTENSION))
        .find(|path| path.is_file())
        .expect("z3 is installed");
    let z3 = z3.to_str().unwrap();
    for solver in [["--symbolic-solver", z3], ["--symbolic-solver-command", "z3 -in -smt2 -v:0"]] {
        cmd.forge_fuse().args(symbolic_contract("SymbolicAliasingReads"));
        assert_symbolic(cmd.args(solver)).success().stdout_eq(str![[r#"
...
[PASS] checkEqualKeys(uint256,uint256) ([METRICS])
...
"#]]);
    }
}

// Code that reverts also gives up the arbitrary storage that it asked for. A value drawn there is
// none that the account holds after the revert.
#[forgetest_init]
fn symbolic_revert_ends_arbitrary_storage(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicRevertedStorage.t.sol",
        r#"
import "forge-std/Test.sol";

interface Svm {
    function enableSymbolicStorage(address target) external;
}

contract Box {
    mapping(uint256 => uint256) public values;
}

contract SymbolicRevertedStorage is Test {
    Svm constant svm = Svm(0xF3993A62377BCd56AE39D773740A5390411E8BC9);

    Box box = new Box();

    function revertWithDraw(uint256 key) external {
        svm.enableSymbolicStorage(address(box));
        uint256 drawn = box.values(key);
        assembly {
            mstore(0, drawn)
            revert(0, 32)
        }
    }

    function draw(uint256 key) internal returns (uint256 drawn) {
        try this.revertWithDraw(key) {} catch (bytes memory data) {
            drawn = abi.decode(data, (uint256));
        }
    }

    function checkRevertedCall(uint256 key) public {
        uint256 drawn = draw(key);
        assert(box.values(key) == drawn);
    }

    function checkStateRevert(uint256 key) public {
        uint256 snapshot = vm.snapshotState();
        svm.enableSymbolicStorage(address(box));
        uint256 drawn = box.values(key);
        vm.revertToState(snapshot);
        assert(box.values(key) == drawn);
    }

    function checkFixedKey(uint256 key) public {
        uint256 drawn = draw(5);
        uint256 value = box.values(key);
        assert(box.values(5) == drawn || value == 77);
    }

    function checkReadsAfterRevert(uint256 key) public {
        draw(key);
        assert(box.values(key) == box.values(key));
    }
}
"#,
    );

    assert_symbolic(cmd.args(symbolic_contract("SymbolicRevertedStorage"))).failure().stdout_eq(
        str![[r#"
...
Ran 4 tests for test/SymbolicRevertedStorage.t.sol:SymbolicRevertedStorage
[FAIL: incomplete symbolic execution (Error): symbolic counterexample did not replay[..]] checkFixedKey(uint256) ([METRICS])
[PASS] checkReadsAfterRevert(uint256) ([METRICS])
[FAIL: incomplete symbolic execution (Error): symbolic counterexample did not replay[..]] checkRevertedCall(uint256) ([METRICS])
[FAIL: incomplete symbolic execution (Error): symbolic counterexample did not replay[..]] checkStateRevert(uint256) ([METRICS])
Suite result: FAILED. 1 passed; 3 failed; 0 skipped; [ELAPSED]
...
"#]],
    );
}

// Only the backend knows what an unwritten slot holds, so a read at a symbolic key returns an
// unknown value. A read at a key that the path fixes returns the backend's, which is the same
// value where both keys name one slot.
#[forgetest_init]
fn symbolic_relates_reads_of_one_unwritten_slot(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicReadsOfOneSlot.t.sol",
        r#"
import "forge-std/Test.sol";

contract Token {
    mapping(address => uint256) public balanceOf;

    constructor(address owner) {
        balanceOf[owner] = 100 ether;
    }

    function transfer(address to, uint256 amount) external {
        balanceOf[msg.sender] -= amount;
        balanceOf[to] += amount;
    }

    function revertWithBalance(address user) external view {
        uint256 value = balanceOf[user];
        assembly {
            mstore(0, value)
            revert(0, 32)
        }
    }
}

contract SymbolicReadsOfOneSlot is Test {
    Token token = new Token(address(0xA11CE));
    mapping(address => uint256) balances;
    mapping(uint256 => uint256[]) lists;

    function checkBranchFixesKey(address user) public view {
        uint256 balance = balances[user];
        if (user == address(0xBEEF)) assert(balances[user] == balance);
    }

    function checkSymbolicKeyFirst(address user) public view {
        uint256 balance = balances[user];
        uint256 fixedBalance = balances[address(0xBEEF)];
        assert(user != address(0xBEEF) || balance == fixedBalance);
    }

    function checkFixedKeyFirst(address user) public view {
        uint256 fixedBalance = balances[address(0xBEEF)];
        uint256 balance = balances[user];
        assert(user != address(0xBEEF) || balance == fixedBalance);
    }

    function checkArrayElement(uint256 id, uint256 index) public view {
        uint256 length = lists[id].length;
        if (id == 7) assert(lists[7].length == length);
        if (id == 7 && index == 3) assert(length == 0);
    }

    // The prank tells the sender from the accounts that the run knows, whose balances it then
    // reads at fixed keys.
    function checkTransfer(address from, address to, uint256 amount) public {
        uint256 balance = token.balanceOf(from);
        vm.assume(from != to && amount <= balance);
        vm.prank(from);
        token.transfer(to, amount);
        assertEq(token.balanceOf(from), balance - amount);
    }

    function checkReadInRevertedCall(address user) public view {
        uint256 balance;
        try token.revertWithBalance(user) {} catch (bytes memory data) {
            balance = abi.decode(data, (uint256));
        }
        if (user == address(0xBEEF)) assert(token.balanceOf(address(0xBEEF)) == balance);
    }

    function checkReadBeforeStateRevert(address user) public {
        uint256 snapshot = vm.snapshotState();
        uint256 balance = balances[user];
        vm.revertToState(snapshot);
        if (user == address(0xBEEF)) assert(balances[address(0xBEEF)] == balance);
    }

    // The slot of the fixed key holds zero, so no path that assumes another value reads it.
    function checkAssumedBalance(address user) public view {
        vm.assume(balances[user] != 0);
        if (user == address(0xBEEF)) assertGt(balances[address(0xBEEF)], 0);
    }

    // Other keys keep an unknown value.
    function checkOtherKey(address user) public view {
        uint256 fixedBalance = balances[address(0xBEEF)];
        assert(balances[user] == fixedBalance);
    }

    function revertWithSlot(address account, uint256 slot) external view {
        bytes32 value = vm.load(account, bytes32(slot));
        assembly {
            mstore(0, value)
            revert(0, 32)
        }
    }

    // Arbitrary storage may hold another value than the slot that the reverted call read.
    function checkArbitraryStorage(address user, uint256 slot) public {
        vm.deal(user, 1);
        try this.revertWithSlot(address(0xBEEF), 7) {} catch {}
        vm.load(user, bytes32(slot + 1));
        vm.setArbitraryStorage(address(0xBEEF));
        vm.assume(user == address(0xBEEF));
        bytes32 drawn = vm.load(address(0xBEEF), bytes32(slot));
        assert(slot != 7 || drawn == 0);
    }

    // The free address may name the account with arbitrary storage.
    function checkArbitraryStorageOfUser(address user, uint256 slot) public {
        vm.setArbitraryStorage(address(0xBEEF));
        bytes32 value = vm.load(user, bytes32(slot));
        vm.assume(slot == 7);
        vm.load(user, bytes32(uint256(7)));
        if (user == address(0xBEEF)) assert(value == 0);
    }

    function checkOwnerBalance(address user) public view {
        uint256 balance = token.balanceOf(user);
        if (user == address(0xA11CE)) assert(balance != 100 ether);
    }
}
"#,
    );

    assert_symbolic(cmd.args(symbolic_contract("SymbolicReadsOfOneSlot"))).failure().stdout_eq(
        str![[r#"
...
Ran 12 tests for test/SymbolicReadsOfOneSlot.t.sol:SymbolicReadsOfOneSlot
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] calldata=[..] args=[0x000000000000000000000000000000000000bEEF, 7]] checkArbitraryStorage(address,uint256) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] calldata=[..] args=[0x000000000000000000000000000000000000bEEF, 7]] checkArbitraryStorageOfUser(address,uint256) ([METRICS])
[PASS] checkArrayElement(uint256,uint256) ([METRICS])
[PASS] checkAssumedBalance(address) ([METRICS])
[PASS] checkBranchFixesKey(address) ([METRICS])
[PASS] checkFixedKeyFirst(address) ([METRICS])
[FAIL: incomplete symbolic execution (Error): symbolic counterexample did not replay[..]] checkOtherKey(address) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] calldata=[..] args=[0x00000000000000000000000000000000000A11cE]] checkOwnerBalance(address) ([METRICS])
[PASS] checkReadBeforeStateRevert(address) ([METRICS])
[PASS] checkReadInRevertedCall(address) ([METRICS])
[PASS] checkSymbolicKeyFirst(address) ([METRICS])
[PASS] checkTransfer(address,address,uint256) ([METRICS])
Suite result: FAILED. 8 passed; 4 failed; 0 skipped; [ELAPSED]
...
"#]],
    );
}

// A path that assumed another value for a slot than the one it reads there ends, whatever reads the
// slot, and hides no failure of another path.
#[forgetest_init]
fn symbolic_reads_end_paths_that_assumed_another_value(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicReadsOfAssumedSlot.t.sol",
        r#"
import "forge-std/Test.sol";

interface Svm {
    function snapshotStorage(address target) external returns (uint256);
}

contract Token {
    mapping(address => uint256) public balanceOf;

    constructor(address owner) {
        balanceOf[owner] = 100;
    }

    function set(address user, uint256 balance) external {
        balanceOf[user] = balance;
    }
}

contract SymbolicReadsOfAssumedSlot is Test {
    Svm constant svm = Svm(0xF3993A62377BCd56AE39D773740A5390411E8BC9);

    Token token = new Token(address(0xA11CE));
    Token hooked = new Token(address(0xA11CE));
    uint256 replaced;

    function setUp() public {
        vm.registerSstoreHook(address(hooked), this.onStore.selector);
    }

    function onStore(address, bytes32, bytes32 value, bytes32) external {
        replaced = uint256(value);
    }

    // Each of these fails for the owner and the amount 7 only.
    function checkLoad(address user, uint256 amount) public view {
        vm.assume(token.balanceOf(user) != 0);
        bytes32 slot = keccak256(abi.encode(address(0xBEEF), 0));
        if (user == address(0xBEEF)) assert(vm.load(address(token), slot) != 0);
        assert(amount != 7);
    }

    function checkStoreHook(address user, uint256 amount) public {
        vm.assume(hooked.balanceOf(user) != 0);
        if (user == address(0xBEEF)) {
            hooked.set(address(0xBEEF), 3);
            assert(replaced != 0);
        }
        assert(amount != 7);
    }

    function checkSnapshots(address user, uint256 amount) public {
        vm.assume(token.balanceOf(user) != 0);
        if (user == address(0xBEEF)) {
            uint256 snapshot = svm.snapshotStorage(address(token));
            token.set(address(0xBEEF), 3);
            assert(svm.snapshotStorage(address(token)) == snapshot);
        }
        assert(amount != 7);
    }

    // The path that needs the symbolic exponent assumed another balance than it read.
    function checkUnsupportedStep(address user, uint256 amount) public view {
        vm.assume(token.balanceOf(user) != 0);
        if (user == address(0xBEEF)) {
            uint256 balance = uint256(vm.load(address(token), keccak256(abi.encode(user, 0))));
            unchecked {
                if (balance == 0) amount = amount ** amount;
            }
        }
        assert(amount == amount);
    }
}
"#,
    );

    assert_symbolic(cmd.args(symbolic_contract("SymbolicReadsOfAssumedSlot")))
        .failure()
        .stdout_eq(str![[r#"
...
Ran 4 tests for test/SymbolicReadsOfAssumedSlot.t.sol:SymbolicReadsOfAssumedSlot
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] calldata=[..] args=[0x00000000000000000000000000000000000A11cE, 7]] checkLoad(address,uint256) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] calldata=[..] args=[0x00000000000000000000000000000000000A11cE, 7]] checkSnapshots(address,uint256) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] calldata=[..] args=[0x00000000000000000000000000000000000A11cE, 7]] checkStoreHook(address,uint256) ([METRICS])
[PASS] checkUnsupportedStep(address,uint256) ([METRICS])
Suite result: FAILED. 1 passed; 3 failed; 0 skipped; [ELAPSED]
...
"#]]);
}

// Zero-init storage reads an unwritten slot as zero at a symbolic key, also where the fork holds
// another value. The fork's value at the fixed key must not end that path.
#[forgetest_init]
async fn symbolic_relates_reads_of_one_fork_slot(prj: _, cmd: _) {
    let (api, handle) = spawn(NodeConfig::test()).await;
    let token = Address::repeat_byte(0x70);
    api.anvil_set_code(token, bytes!("00")).await.unwrap();
    api.anvil_set_storage_at(token, U256::from(3), B256::from(U256::from(7))).await.unwrap();
    prj.add_test(
        "SymbolicForkSlot.t.sol",
        r#"
import "forge-std/Test.sol";

contract SymbolicForkSlot is Test {
    function read(uint256 slot) internal view returns (uint256) {
        return uint256(vm.load(0x7070707070707070707070707070707070707070, bytes32(slot)));
    }

    function checkForkValue(uint256 slot) public view {
        uint256 value = read(slot);
        if (slot == 3) assert(value == read(3));
    }

    /// forge-config: default.symbolic.storage_layout = "zero_init"
    function checkZeroInit(uint256 slot) public view {
        read(slot);
        if (slot == 3) assert(read(3) != 7);
    }
}
"#,
    );

    let endpoint = handle.http_endpoint();
    let args = ["--fork-url", &endpoint];
    assert_symbolic(cmd.args(symbolic_contract("SymbolicForkSlot")).args(args))
        .failure()
        .stdout_eq(str![[r#"
...
Ran 2 tests for test/SymbolicForkSlot.t.sol:SymbolicForkSlot
[PASS] checkForkValue(uint256) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] calldata=[..] args=[3]] checkZeroInit(uint256) (block: 0) ([METRICS])
Suite result: FAILED. 1 passed; 1 failed; 0 skipped; [ELAPSED]
...
"#]]);
}
