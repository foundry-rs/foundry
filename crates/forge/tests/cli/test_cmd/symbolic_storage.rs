use foundry_common::sh_eprintln;
use foundry_compilers::artifacts::EvmVersion;
use foundry_config::{CompilationRestrictions, SettingsOverrides};
use foundry_test_utils::{
    forgetest_init, str,
    util::{OTHER_SOLC_VERSION, OutputExt},
};

use super::symbolic_helpers::{assert_symbolic, assert_symbolic_witness, z3_available};
use crate::skip_unless_z3;

#[forgetest_init]
fn symbolic_mapping_storage_finds_counterexample(prj: _, cmd: _) {
    if !z3_available() {
        let _ = sh_eprintln!(
            "skipping symbolic_mapping_storage_finds_counterexample because z3 is not available"
        );
        return;
    }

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

    let stdout = assert_symbolic_witness(cmd.args(["test", "--symbolic", "--match-test", "checkMapping"]))
        .failure()
        .stdout_eq(str![[r#"
...
Ran 1 test for test/SymbolicMappingStorage.t.sol:SymbolicMappingStorage
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkMapping(address,uint256) ([METRICS])
Suite result: FAILED. 0 passed; 1 failed; 0 skipped; [ELAPSED]
...
"#]])
        .get_output()
        .stdout_lossy();

    assert!(!stdout.contains("symbolic SHA3"), "{stdout}");
    assert!(!stdout.contains("symbolic SSTORE key"), "{stdout}");
    assert!(!stdout.contains("symbolic SLOAD key"), "{stdout}");
}

#[forgetest_init]
fn symbolic_nested_mapping_storage_round_trips(prj: _, cmd: _) {
    if !z3_available() {
        let _ = sh_eprintln!(
            "skipping symbolic_nested_mapping_storage_round_trips because z3 is not available"
        );
        return;
    }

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

    let stdout = assert_symbolic_witness(cmd.args([
        "test",
        "--symbolic",
        "--match-test",
        "checkNestedMapping",
    ]))
    .success()
    .stdout_eq(str![[r#"
...
Ran 1 test for test/SymbolicNestedMappingStorage.t.sol:SymbolicNestedMappingStorage
[PASS] checkNestedMapping(address,address,uint256) ([METRICS])
Suite result: ok. 1 passed; 0 failed; 0 skipped; [ELAPSED]
...
"#]])
    .get_output()
    .stdout_lossy();

    assert!(!stdout.contains("symbolic SHA3"), "{stdout}");
}

#[forgetest_init]
fn symbolic_vm_store_load_accepts_symbolic_slot(prj: _, cmd: _) {
    if !z3_available() {
        let _ = sh_eprintln!(
            "skipping symbolic_vm_store_load_accepts_symbolic_slot because z3 is not available"
        );
        return;
    }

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

    let stdout =
        assert_symbolic_witness(cmd.args(["test", "--symbolic", "--match-test", "checkStoreLoad"]))
            .success()
            .stdout_eq(str![[r#"
...
Ran 1 test for test/SymbolicVmStoreLoadSlot.t.sol:SymbolicVmStoreLoadSlot
[PASS] checkStoreLoad(bytes32,bytes32) ([METRICS])
Suite result: ok. 1 passed; 0 failed; 0 skipped; [ELAPSED]
...
"#]])
            .get_output()
            .stdout_lossy();

    assert!(!stdout.contains("symbolic vm.store slot"), "{stdout}");
    assert!(!stdout.contains("symbolic vm.load slot"), "{stdout}");
}

#[forgetest_init]
fn symbolic_mapping_dynamic_array_storage_round_trips(prj: _, cmd: _) {
    if !z3_available() {
        let _ = sh_eprintln!(
            "skipping symbolic_mapping_dynamic_array_storage_round_trips because z3 is not available"
        );
        return;
    }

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

    let stdout = assert_symbolic_witness(cmd.args([
        "test",
        "--symbolic",
        "--match-test",
        "checkMappingArray",
    ]))
    .success()
    .stdout_eq(str![[r#"
...
Ran 1 test for test/SymbolicMappingDynamicArrayStorage.t.sol:SymbolicMappingDynamicArrayStorage
[PASS] checkMappingArray(address,uint256,uint256) ([METRICS])
Suite result: ok. 1 passed; 0 failed; 0 skipped; [ELAPSED]
...
"#]])
    .get_output()
    .stdout_lossy();

    assert!(!stdout.contains("symbolic SHA3"), "{stdout}");
    assert!(!stdout.contains("symbolic SSTORE key"), "{stdout}");
    assert!(!stdout.contains("symbolic SLOAD key"), "{stdout}");
}

#[forgetest_init]
fn symbolic_packed_storage_round_trips(prj: _, cmd: _) {
    if !z3_available() {
        let _ = sh_eprintln!(
            "skipping symbolic_packed_storage_round_trips because z3 is not available"
        );
        return;
    }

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

    assert_symbolic_witness(cmd.args(["test", "--symbolic", "--match-test", "checkPacked"]))
        .success()
        .stdout_eq(str![[r#"
...
Ran 1 test for test/SymbolicPackedStorage.t.sol:SymbolicPackedStorage
[PASS] checkPacked(uint128,uint128,bool,address) ([METRICS])
Suite result: ok. 1 passed; 0 failed; 0 skipped; [ELAPSED]
...
"#]]);
}

#[forgetest_init]
fn symbolic_erc20_storage_paths_round_trip(prj: _, cmd: _) {
    if !z3_available() {
        let _ = sh_eprintln!(
            "skipping symbolic_erc20_storage_paths_round_trip because z3 is not available"
        );
        return;
    }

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

    let stdout = assert_symbolic_witness(cmd.args([
        "test",
        "--symbolic",
        "--match-test",
        "checkErc20Storage",
    ]))
    .success()
    .stdout_eq(str![[r#"
...
Ran 1 test for test/SymbolicErc20Storage.t.sol:SymbolicErc20Storage
[PASS] checkErc20Storage(address,address,uint256) ([METRICS])
Suite result: ok. 1 passed; 0 failed; 0 skipped; [ELAPSED]
...
"#]])
    .get_output()
    .stdout_lossy();

    assert!(!stdout.contains("symbolic SHA3"), "{stdout}");
    assert!(!stdout.contains("symbolic SSTORE key"), "{stdout}");
    assert!(!stdout.contains("symbolic SLOAD key"), "{stdout}");
}

#[forgetest_init]
fn symbolic_erc20_transfer_from_storage_paths_do_not_alias(prj: _, cmd: _) {
    if !z3_available() {
        let _ = sh_eprintln!(
            "skipping symbolic_erc20_transfer_from_storage_paths_do_not_alias because z3 is not available"
        );
        return;
    }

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

    assert_symbolic(cmd.args(["test", "--symbolic", "--match-test", "checkTransferFromStorage"]))
        .success()
        .stdout_eq(str![[r#"
...
Ran 1 test for test/SymbolicErc20TransferFromStorage.t.sol:SymbolicErc20TransferFromStorage
[PASS] checkTransferFromStorage(address,address,address,uint96,uint96,uint96) ([METRICS])
...
"#]]);
}

#[forgetest_init]
fn symbolic_svm_storage_helpers_are_supported(prj: _, cmd: _) {
    if !z3_available() {
        let _ = sh_eprintln!(
            "skipping symbolic_svm_storage_helpers_are_supported because z3 is not available"
        );
        return;
    }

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

    let stdout = assert_symbolic_witness(cmd.args([
        "test",
        "--symbolic",
        "--match-test",
        "checkSvmStorageHelpers",
    ]))
    .success()
    .stdout_eq(str![[r#"
...
Ran 1 test for test/SymbolicSvmStorageHelpers.t.sol:SymbolicSvmStorageHelpers
[PASS] checkSvmStorageHelpers(bytes32,bytes32) ([METRICS])
Suite result: ok. 1 passed; 0 failed; 0 skipped; [ELAPSED]
...
"#]])
    .get_output()
    .stdout_lossy();

    assert!(!stdout.contains("symbolic Halmos compatibility cheatcode"), "{stdout}");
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
#[forgetest_init]
fn symbolic_arbitrary_storage_fixed_keys_read_one_slot(prj: _, cmd: _) {
    skip_unless_z3!("symbolic_arbitrary_storage_fixed_keys_read_one_slot");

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
}
"#,
    );

    assert_symbolic_witness(cmd.args(["test", "--symbolic", "--match-contract", "SymbolicFixedKeys"]))
        .failure()
        .stdout_eq(str![[r#"
...
Ran 15 tests for test/SymbolicFixedKeys.t.sol:SymbolicFixedKeys
[PASS] checkFixedKeyAfterRevertToState(uint256) ([METRICS])
[PASS] checkFixedKeyAfterRevertedCall(uint256) ([METRICS])
[PASS] checkFixedKeyAfterSettledRevertToState(address,uint256) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: [..]] checkFixedKeyAfterStoreInRevertedCall(uint256) ([METRICS])
[PASS] checkFixedSenderKey(uint256,uint256) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: [..]] checkFixedSenderKeyWrong(uint256,uint256) ([METRICS])
[PASS] checkGuardedStoreOtherAccount(address,uint256) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: [..]] checkLinkedKeyAfterStoreAndRevertToState(uint256) ([METRICS])
[PASS] checkReadBeforeFixedKey(uint256) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: [..]] checkReadInRevertedCallBeforeStore(uint256) ([METRICS])
[PASS] checkResavedKeyReadAfterRevertedLink(uint256) ([METRICS])
[PASS] checkResavedReadAfterRevertedLink(uint256) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: [..]] checkSameKeyAfterRevertedStore() ([METRICS])
[PASS] checkSavedReadAfterLinkAndRevertToState(uint256) ([METRICS])
[PASS] checkSavedReadAfterLinkInRevertedCall(uint256) ([METRICS])
Suite result: FAILED. 10 passed; 5 failed; 0 skipped; [ELAPSED]
...
"#]]);
}

// `vm.load` through a symbolic address reads each account it may denote only where it denotes
// that account, so it does not save a value drawn in reverted code for the others, and a slot
// that a reverted `vm.store` marked no longer reads that value. Loading another slot, loading
// after the store, loading first, or not loading at all must fail the same way, and a loaded value
// still replays. Where the address is the account, the load saves the value in Forge, but the
// read cannot save it only there, so that claim is incomplete rather than proven. A load of the
// account itself made in reverted code saves nothing either, so a reverted store still hides it.
// A copy read draws a value into its source even after the source wrote the slot, but draws
// nothing at a slot of the copy that `vm.store` wrote.
#[forgetest_init]
fn symbolic_load_at_symbolic_address_saves_no_slot(prj: _, cmd: _) {
    skip_unless_z3!("symbolic_load_at_symbolic_address_saves_no_slot");

    prj.add_test(
        "SymbolicLoadSaves.t.sol",
        r#"
interface Vm {
    function assume(bool condition) external pure;
    function copyStorage(address from, address to) external;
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

contract LoadBase {
    Vm constant vm = Vm(0x7109709ECfa91a80626fF3989D68f67F5b1DD12D);
    Words immutable words = new Words();

    function storeRevert() external {
        vm.store(address(words), bytes32(uint256(5)), bytes32(uint256(1)));
        revert();
    }

    function revertedRead(uint256 key) internal view returns (uint256 seen) {
        try words.readRevert(key) {} catch (bytes memory data) {
            seen = abi.decode(data, (uint256));
        }
    }
}

contract SymbolicLoadSaves is LoadBase {
    function setUp() public {
        vm.setArbitraryStorage(address(words));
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

contract SymbolicLoadSavesCopy is LoadBase {
    Words immutable copy = new Words();

    function setUp() public {
        vm.setArbitraryStorage(address(words));
        vm.copyStorage(address(words), address(copy));
    }

    function checkLoadCopyBeforeRevertedStore(address t) public {
        uint256 seen = revertedRead(5);
        vm.load(t, bytes32(uint256(5)));
        try this.storeRevert() {} catch {}
        assert(seen == words.readWord(5));
    }

    function checkCopyReadAfterSourceWrite() public {
        words.writeWord(5, 9);
        words.readWord(5);
        copy.readWord(5);
        assert(words.readWord(5) == 9);
    }

    function checkReadStoredCopyBeforeRevertedStore() public {
        vm.store(address(copy), bytes32(uint256(5)), bytes32(uint256(7)));
        copy.readWord(5);
        uint256 seen = revertedRead(5);
        try this.storeRevert() {} catch {}
        assert(seen == words.readWord(5));
    }
}
"#,
    );

    assert_symbolic_witness(cmd.args(["test", "--symbolic", "--match-contract", "SymbolicLoadSaves$"]))
        .failure()
        .stdout_eq(str![[r#"
...
Ran 10 tests for test/SymbolicLoadSaves.t.sol:SymbolicLoadSaves
[FAIL: panic: assertion failed (0x01); counterexample: [..]] checkLoadAfterRevertedStore(address) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: [..]] checkLoadBeforeRevertToState(address) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: [..]] checkLoadBeforeRevertedStore(address) ([METRICS])
[FAIL: incomplete symbolic execution (Error): symbolic counterexample did not replay] checkLoadBeforeRevertedStoreAtFixedKey(address,uint256) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: [..]] checkLoadFirstBeforeRevertedStore(address) ([METRICS])
[FAIL: incomplete symbolic execution (Error): symbolic counterexample did not replay] checkLoadOfWordsBeforeRevertedStore(address) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: [..]] checkLoadOtherSlot(address) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: [..]] checkLoadValue(address) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: [..]] checkNoLoad() ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: [..]] checkRevertedLoadOfWordsBeforeRevertedStore(address) ([METRICS])
Suite result: FAILED. 0 passed; 10 failed; 0 skipped; [ELAPSED]
...
"#]]);

    cmd.forge_fuse();
    assert_symbolic_witness(cmd.args([
        "test",
        "--symbolic",
        "--match-contract",
        "SymbolicLoadSavesCopy",
    ]))
    .failure()
    .stdout_eq(str![[r#"
...
Ran 3 tests for test/SymbolicLoadSaves.t.sol:SymbolicLoadSavesCopy
[FAIL: panic: assertion failed (0x01); counterexample: [..]] checkCopyReadAfterSourceWrite() ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: [..]] checkLoadCopyBeforeRevertedStore(address) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: [..]] checkReadStoredCopyBeforeRevertedStore() ([METRICS])
Suite result: FAILED. 0 passed; 3 failed; 0 skipped; [ELAPSED]
...
"#]]);
}

// A copy read of a slot whose source value was already drawn, here in reverted code, returns that
// value but neither saves it in the source nor writes the source, as Forge's copy does. So after
// a reverted `vm.store` of the source slot, the source no longer reads the drawn value, through
// `readWord` or `vm.load` of the copy alike, and with no copy read, a copy read of another slot or
// after the store, or a copy value compared with the source. A source read that its own write
// serves draws nothing, also in reverted code, so a copy read after it draws the value and writes
// it to the source, as a copy read that draws first does, also after a `vm.store` of another slot
// of the copy, and a copy read returns a value drawn before. Where a reverted `vm.store` at a free
// slot of the copy may have written its slot, a copy read records no draw, so another copy still
// writes the source, and the claim is not proven. A `vm.warmSlot` that may decide whether a source
// read draws is incomplete. Overwrite mode redraws a written slot only for an `SLOAD`, so a
// `vm.load` of a written or nonzero source draws nothing, nor does a store hook's read of the old
// value, which saves nothing either, so a copy read still writes the source. Under isolation, a
// copy slot an earlier call wrote to zero is cold again, so a copy read draws and writes the
// source. Reads of a copy or its source at a key the path does not fix are incomplete, since the
// world does not record whether they draw. A copy read through a key the path fixes to the slot
// saves nothing either. A source slot that `setUp` stored is explicit, so a source read of it draws
// nothing and reads its stored value, and a copy read of a value `setUp` drew is incomplete. A
// store hook's old value is what storage holds, which is a drawn value only where a read saved it,
// so it is not the slot's draw, and a hooked write to a copy writes no source.
#[forgetest_init]
fn symbolic_copy_read_saves_no_drawn_source_slot(prj: _, cmd: _) {
    skip_unless_z3!("symbolic_copy_read_saves_no_drawn_source_slot");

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

    assert_symbolic_witness(cmd.args(["test", "--symbolic", "--match-contract", "SymbolicCopyReads$"]))
        .failure()
        .stdout_eq(str![[r#"
...
Ran 18 tests for test/SymbolicCopyReads.t.sol:SymbolicCopyReads
[FAIL: panic: assertion failed (0x01); counterexample: [..]] checkCopyLoadAtFixedKeyBeforeRevertedStore(uint256) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: [..]] checkCopyLoadBeforeRevertedStore() ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: [..]] checkCopyReadAfterCopyStoreAtOtherSlot(uint256) ([METRICS])
[PASS] checkCopyReadAfterCopyZeroWrite() ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: [..]] checkCopyReadAfterFixedKeyRevertedRead(uint256) ([METRICS])
[PASS] checkCopyReadAfterRevertedShadowedRead() ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: [..]] checkCopyReadAfterRevertedStore() ([METRICS])
[FAIL: incomplete symbolic execution (Stuck): unsupported symbolic execution feature: symbolic key reads of copied arbitrary storage] checkCopyReadAfterRevertedSymbolicKeyRead(uint256) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: [..]] checkCopyReadAfterShadowedSourceRead() ([METRICS])
[FAIL: incomplete symbolic execution (Stuck): unsupported symbolic execution feature: symbolic warmth of copied arbitrary storage] checkCopyReadAfterWarmSourceRead() ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: [..]] checkCopyReadAtFixedKeyBeforeRevertedStore(uint256) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: [..]] checkCopyReadBeforeRevertedStore() ([METRICS])
[PASS] checkCopyReadFirstWritesSource() ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: [..]] checkCopyReadOtherSlot() ([METRICS])
[PASS] checkCopyReadsDrawnValue() ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: [..]] checkCopyValueBeforeRevertedStore() ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: [..]] checkNoCopyRead() ([METRICS])
[FAIL: incomplete symbolic execution (Error): symbolic counterexample did not replay] checkOtherCopyReadAfterRevertedCopyStore(uint256) ([METRICS])
Suite result: FAILED. 4 passed; 14 failed; 0 skipped; [ELAPSED]
...
"#]]);

    cmd.forge_fuse();
    assert_symbolic_witness(cmd.args([
        "test",
        "--symbolic",
        "--match-contract",
        "SymbolicCopyReadsOverwrite",
    ]))
    .failure()
    .stdout_eq(str![[r#"
...
Ran 1 test for test/SymbolicCopyReads.t.sol:SymbolicCopyReadsOverwrite
[FAIL: panic: assertion failed (0x01); counterexample: [..]] checkCopyReadAfterLoadOfWrittenSource() ([METRICS])
Suite result: FAILED. 0 passed; 1 failed; 0 skipped; [ELAPSED]
...
"#]]);

    cmd.forge_fuse();
    assert_symbolic_witness(cmd.args(["test", "--symbolic", "--match-contract", "SymbolicCopyReadsBackend"]))
        .failure()
        .stdout_eq(str![[r#"
...
Ran 1 test for test/SymbolicCopyReads.t.sol:SymbolicCopyReadsBackend
[FAIL: panic: assertion failed (0x01); counterexample: [..]] checkCopyReadAfterLoadOfNonzeroSource() ([METRICS])
Suite result: FAILED. 0 passed; 1 failed; 0 skipped; [ELAPSED]
...
"#]]);

    cmd.forge_fuse();
    assert_symbolic_witness(cmd.args(["test", "--symbolic", "--match-contract", "SymbolicCopyReadsHook$"]))
        .failure()
        .stdout_eq(str![[r#"
...
Ran 4 tests for test/SymbolicCopyReads.t.sol:SymbolicCopyReadsHook
[FAIL: panic: assertion failed (0x01); counterexample: [..]] checkCopyReadAfterHookedSourceWrite() ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: [..]] checkHookOldValueAfterRevertedRead() ([METRICS])
[FAIL: incomplete symbolic execution (Error): symbolic counterexample did not replay] checkRevertedHookOldValueIsNoDraw() ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: [..]] checkRevertedHookedWriteSavesNoDraw() ([METRICS])
Suite result: FAILED. 0 passed; 4 failed; 0 skipped; [ELAPSED]
...
"#]]);

    cmd.forge_fuse();
    assert_symbolic_witness(cmd.args(["test", "--symbolic", "--match-contract", "SymbolicCopyReadsSetUpCopyStore$"]))
        .failure()
        .stdout_eq(str![[r#"
...
Ran 1 test for test/SymbolicCopyReads.t.sol:SymbolicCopyReadsSetUpCopyStore
[FAIL: panic: assertion failed (0x01); counterexample: [..]] checkStoredCopyReadMatchesSourceRead() ([METRICS])
Suite result: FAILED. 0 passed; 1 failed; 0 skipped; [ELAPSED]
...
"#]]);

    cmd.forge_fuse();
    assert_symbolic_witness(cmd.args(["test", "--symbolic", "--match-contract", "SymbolicCopyReadsSetUpDraw$"]))
        .failure()
        .stdout_eq(str![[r#"
...
Ran 1 test for test/SymbolicCopyReads.t.sol:SymbolicCopyReadsSetUpDraw
[FAIL: incomplete symbolic execution (Stuck): unsupported symbolic execution feature: symbolic copy reads of arbitrary values drawn in setUp] checkCopyReadOfSetUpDraw() ([METRICS])
Suite result: FAILED. 0 passed; 1 failed; 0 skipped; [ELAPSED]
...
"#]]);

    cmd.forge_fuse();
    assert_symbolic_witness(cmd.args(["test", "--symbolic", "--match-contract", "SymbolicCopyReadsSetUpStore$"]))
        .failure()
        .stdout_eq(str![[r#"
...
Ran 3 tests for test/SymbolicCopyReads.t.sol:SymbolicCopyReadsSetUpStore
[FAIL: panic: assertion failed (0x01); counterexample: [..]] checkCopyReadAfterSourceReadOfSetUpStore() ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: [..]] checkCopyReadAfterSvmRemarkOfSetUpStore() ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: [..]] checkCopyReadMatchesSourceReadOfSetUpStore() ([METRICS])
Suite result: FAILED. 0 passed; 3 failed; 0 skipped; [ELAPSED]
...
"#]]);

    cmd.forge_fuse();
    assert_symbolic_witness(cmd.args(["test", "--symbolic", "--match-contract", "SymbolicCopyReadsCopyHook$"]))
        .failure()
        .stdout_eq(str![[r#"
...
Ran 2 tests for test/SymbolicCopyReads.t.sol:SymbolicCopyReadsCopyHook
[FAIL: panic: assertion failed (0x01); counterexample: [..]] checkHookOldValueOfCopyIsNoSourceDraw() ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: [..]] checkHookedCopyWriteWritesNoSource() ([METRICS])
Suite result: FAILED. 0 passed; 2 failed; 0 skipped; [ELAPSED]
...
"#]]);
}

#[forgetest_init]
fn symbolic_generic_storage_exposes_arbitrary_uninitialized_reads(prj: _, cmd: _) {
    if !z3_available() {
        let _ = sh_eprintln!(
            "skipping symbolic_generic_storage_exposes_arbitrary_uninitialized_reads because z3 is not available"
        );
        return;
    }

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

    let stdout = assert_symbolic_witness(cmd.args([
        "test",
        "--symbolic",
        "--match-contract",
        "SymbolicGenericStorage",
    ]))
    .failure()
    .stdout_eq(str![[r#"
...
Ran 2 tests for test/SymbolicGenericStorage.t.sol:SymbolicGenericStorage
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkNativeGenericStorage(address) ([METRICS])
[FAIL: incomplete symbolic execution (Error): symbolic counterexample did not replay] checkSvmArbitraryStorage(address) ([METRICS])
Suite result: FAILED. 0 passed; 2 failed; 0 skipped; [ELAPSED]
...
"#]])
    .get_output()
    .stdout_lossy();

    assert!(!stdout.contains("symbolic SLOAD key"), "{stdout}");
    assert!(!stdout.contains("symbolic Halmos compatibility cheatcode"), "{stdout}");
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
    skip_unless_z3!("symbolic_sload_unwritten_mapping_default_layout");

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

    assert_symbolic_witness(cmd.args([
        "test",
        "--symbolic",
        "--match-contract",
        "SymbolicSLoadUnwrittenMapping",
    ]))
    .failure()
    .stdout_eq(str![[r#"
...
Failing tests:
Encountered 3 failing tests in test/SymbolicSLoadUnwrittenMapping.t.sol:SymbolicSLoadUnwrittenMapping
[FAIL: incomplete symbolic execution (Error): symbolic counterexample did not replay: rejected by `vm.assume`] checkAssumedAdminIsUnreachable(address) ([METRICS])
[FAIL: incomplete symbolic execution (Error): symbolic counterexample did not replay] checkNoUserIsAdmin(address) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkSetUpHolderKeepsBalance(address,uint256) ([METRICS])

Encountered a total of 3 failing tests, 1 tests succeeded

Tip: Run `forge test --rerun` to retry only the 3 failed tests

"#]]);
}

// An access at `keccak(key, slot) + index` with an unbounded `index` can reach any slot, here the
// owner at slot 0 and another mapping's slot, and a bounded `index` reaches the folded constant
// slots `keccak(7, 1) + 1` and `keccak(keccak(7, 1)) + 1` for both a concrete and a symbolic `key`.
// These must not be proven safe.
#[forgetest_init]
fn symbolic_storage_layout_offset_aliases_fixed_slot(prj: _, cmd: _) {
    skip_unless_z3!("symbolic_storage_layout_offset_aliases_fixed_slot");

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

    assert_symbolic_witness(cmd.args([
        "test",
        "--symbolic",
        "--match-contract",
        "SymbolicStorageLayoutAlias",
    ]))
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
[FAIL: incomplete symbolic execution (Error): solver error: solver model does not satisfy path constraints involving symbolic Keccak heuristic] checkSymbolicKeyIndexCannotReachOwner(uint256,uint256,uint256) ([METRICS])
Suite result: FAILED. 1 passed; 6 failed; 0 skipped; [ELAPSED]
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
    skip_unless_z3!("symbolic_keccak_known_preimage_bases_do_not_alias");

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

    assert_symbolic(cmd.args(["test", "--symbolic", "--match-contract", "SymbolicKeccakPreimage"]))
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
    skip_unless_z3!("symbolic_custom_layout_can_share_a_folded_slot");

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
    assert_symbolic(cmd.args(["test", "--symbolic", "--match-contract", "SymbolicCustomLayout"]))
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
    skip_unless_z3!("symbolic_erc7201_member_slot_skips_folded_mapping_search");

    let literals = (1..=600u64)
        .map(|i| format!("        if (i == {}) return {};\n", i * 7919, i * 104729))
        .collect::<String>();
    prj.add_source(
        "Literals.sol",
        &r#"
contract Literals {
    function pick(uint256 i) external pure returns (uint256) {
LITERALS        return 0;
    }
}
"#
        .replace("LITERALS", &literals),
    );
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
    NamespacedToken token;

    function setUp() public {
        token = new NamespacedToken();
        vm.setArbitraryStorage(address(token));
    }

    function checkTransferKeepsOthers(address from, address to, address other, uint256 value) public {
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

    assert_symbolic(cmd.args([
        "test",
        "--symbolic",
        "--match-contract",
        "SymbolicNamespacedToken",
    ]))
    .failure()
    .stdout_eq(str![[r#"
...
Ran 2 tests for test/SymbolicNamespacedToken.t.sol:SymbolicNamespacedToken
[PASS] checkTransferKeepsOthers(address,address,address,uint256) ([METRICS])
[FAIL: [..]; counterexample: [..]] checkTransferKeepsReceiver(address,address,uint256) ([METRICS])
Suite result: FAILED. 1 passed; 1 failed; 0 skipped; [ELAPSED]
...
"#]]);
}

// Every call through an EIP-1967 proxy reads the implementation slot, and a UUPS implementation
// pushes it, so the slot is a large constant of a contract with a nested mapping. It is
// `keccak256(label) - 1`, never a folded nested mapping entry, so it skips the search. With many
// source literals, the search would exhaust its budget and leave every run incomplete.
#[forgetest_init]
fn symbolic_eip1967_slot_skips_folded_mapping_search(prj: _, cmd: _) {
    skip_unless_z3!("symbolic_eip1967_slot_skips_folded_mapping_search");

    let literals = (1..=600u64)
        .map(|i| format!("        if (i == {}) return {};\n", i * 7919, i * 104729))
        .collect::<String>();
    prj.add_source(
        "Literals.sol",
        &r#"
contract Literals {
    function pick(uint256 i) external pure returns (uint256) {
LITERALS        return 0;
    }
}
"#
        .replace("LITERALS", &literals),
    );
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

    assert_symbolic(cmd.args(["test", "--symbolic", "--match-contract", "SymbolicProxiedToken"]))
        .success()
        .stdout_eq(str![[r#"
...
Ran 1 test for test/SymbolicProxiedToken.t.sol:SymbolicProxiedToken
[PASS] checkTransferKeepsOthers(address,address,address,uint256) ([METRICS])
Suite result: ok. 1 passed; 0 failed; 0 skipped; [ELAPSED]
...
"#]]);
}

// Each solver model takes the `assert(false)` branch with a nonzero unwritten balance, but the
// concrete replay reads zero and runs out of gas in a loop, at the SSTORE sentry, or while
// expanding memory. The engine does not model gas, so those halts do not confirm the model and
// the run must report incomplete. A replay that failed a soft assertion before running out of
// gas still confirms it, and so does a modeled memory-limit halt that replays as out of gas at the
// same instruction, but not one whose replay runs out of gas elsewhere or within the limit.
#[forgetest_init]
fn symbolic_replay_out_of_gas_is_incomplete(prj: _, cmd: _) {
    skip_unless_z3!("symbolic_replay_out_of_gas_is_incomplete");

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

    assert_symbolic(cmd.args([
        "test",
        "--symbolic",
        "--match-contract",
        "SymbolicReplayOutOfGas",
        "--gas-limit",
        "300000",
    ]))
    .failure()
    .stdout_eq(str![[r#"
...
Ran 3 tests for test/SymbolicReplayOutOfGas.t.sol:SymbolicReplayOutOfGas
[FAIL: incomplete symbolic execution (Error): symbolic counterexample did not replay: ran out of gas] checkReplayOutOfGas(address) ([METRICS])
[FAIL: incomplete symbolic execution (Error): symbolic counterexample did not replay: ran out of gas] checkReplayOutOfGasAtMemoryHalt(address) ([METRICS])
[FAIL: incomplete symbolic execution (Error): symbolic counterexample did not replay: ran out of gas] checkReplayOutOfGasBeforeMemoryHalt(address) ([METRICS])
Suite result: FAILED. 0 passed; 3 failed; 0 skipped; [ELAPSED]
...
"#]]);

    assert_symbolic(cmd.forge_fuse().args([
        "test",
        "--symbolic",
        "--match-contract",
        "SymbolicReplayGasHalts",
        "--gas-limit",
        "300000",
    ]))
    .failure()
    .stdout_eq(str![[r#"
...
Ran 3 tests for test/SymbolicReplayGasHalts.t.sol:SymbolicReplayGasHalts
[FAIL: incomplete symbolic execution (Error): symbolic counterexample did not replay: ran out of gas] checkReplayMemoryOutOfGas(address) ([METRICS])
[FAIL: incomplete symbolic execution (Error): symbolic counterexample did not replay: ran out of gas] checkReplaySstoreOutOfGas(address) ([METRICS])
[FAIL: EvmError: MemoryOOG; counterexample: 		[SENDER] [SENDER] calldata=[..] args=[7]] checkSoftAssertThenOutOfGas(uint256) ([METRICS])
Suite result: FAILED. 0 passed; 3 failed; 0 skipped; [ELAPSED]
...
"#]]);

    // Concrete execution charges copy gas before it checks `memory_limit`, so the modeled
    // memory-limit halt replays as out of gas and still confirms and minimizes the model.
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

    assert_symbolic(cmd.forge_fuse().args([
        "test",
        "--symbolic",
        "--match-contract",
        "SymbolicReplayMemoryLimit",
    ]))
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
    skip_unless_z3!("symbolic_non_hash_constant_slot_skips_folded_mapping_search");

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

    assert_symbolic_witness(cmd.args([
        "test",
        "--symbolic",
        "--match-contract",
        "SymbolicNonHashConstantSlot",
    ]))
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
    skip_unless_z3!("symbolic_recompiles_cached_artifacts_without_storage_layouts");

    prj.update_config(|config| {
        config.optimizer = Some(true);
        config.ast = true;
    });
    // A source without contracts has an artifact without a layout, which must stay cached.
    prj.add_source("Helpers.sol", "function five() pure returns (uint256) { return 5; }");
    let source = r#"
import {five} from "../src/Helpers.sol";

contract FoldedStore {
    mapping(uint256 => uint256) public values;

    function set(uint256 key, uint256 value) external {
        values[key] = value;
    }

    function readFive() external view returns (uint256) {
        return values[five()];
    }
}

contract SymbolicStaleLayout {
    FoldedStore store = new FoldedStore();

    function checkFoldedSlotAliases(uint256 key) public {
        store.set(key, 1);
        assert(store.readFive() == 0);
    }
}
"#;
    prj.add_test("SymbolicStaleLayout.t.sol", source);
    let args = ["test", "--symbolic", "--match-contract", "SymbolicStaleLayout"];
    assert_symbolic_witness(cmd.args(args)).failure().stdout_eq(str![[r#"
...
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkFoldedSlotAliases(uint256) ([METRICS])
...
"#]]);

    prj.add_test("SymbolicStaleLayout.t.sol", &format!("{source}// Edited.\n"));
    cmd.forge_fuse().arg("build").assert_success();

    assert_symbolic_witness(cmd.forge_fuse().args(args)).failure().stdout_eq(str![[r#"
...
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkFoldedSlotAliases(uint256) ([METRICS])
...
"#]]);

    // The recompiled artifacts have layouts, so the next run reuses them.
    assert_symbolic_witness(cmd.forge_fuse().args(args)).failure().stdout_eq(str![[r#"
No files changed, compilation skipped

Ran 1 test for test/SymbolicStaleLayout.t.sol:SymbolicStaleLayout
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkFoldedSlotAliases(uint256) ([METRICS])
...
"#]]);
}

// A filtered symbolic run must only recompile the artifacts of the compiler profiles it uses, or
// the cache keeps pointing at deleted artifacts of other profiles and every run recompiles. The
// kept artifact of the other profile has no layout, so it must take the default profile's layout.
#[forgetest_init]
fn symbolic_keeps_cached_artifacts_of_other_profiles(prj: _, cmd: _) {
    skip_unless_z3!("symbolic_keeps_cached_artifacts_of_other_profiles");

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
    let source = r#"
function five() pure returns (uint256) {
    return 5;
}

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
    prj.add_source("FoldedStore.sol", source);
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
    skip_unless_z3!("symbolic_recompiles_cached_artifacts_after_source_order_fallback");

    prj.update_config(|config| {
        config.solc = None;
        config.optimizer = Some(true);
        config.ast = true;
    });
    let source = r#"
pragma solidity ^0.8.24;

function five() pure returns (uint256) {
    return 5;
}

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
    prj.add_source("FoldedStore.sol", source);
    prj.add_test(
        "SymbolicFallback.t.sol",
        r#"
pragma solidity ^0.8.24;
import {FoldedStore} from "../src/FoldedStore.sol";

contract SymbolicFallback {
    FoldedStore store = new FoldedStore();

    function checkFoldedSlotAliases(uint256 key) public {
        store.set(key, 1);
        assert(store.readFive() == 0);
    }
}
"#,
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
// arbitrary keep their values, and the first read of a copy still writes back to its source.
#[forgetest_init]
fn symbolic_single_call_replays_arbitrary_storage(prj: _, cmd: _) {
    skip_unless_z3!("symbolic_single_call_replays_arbitrary_storage");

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

    // Both reads use one slot, so they cannot take the values the assertion needs.
    function checkAliased(uint256 a, uint256 b) public view {
        uint256 x = readBox.values(a);
        uint256 y = readBox.values(b);
        vm.assume(a == b && a < 10);
        if (x == 42 && y == 99) assert(false);
        if (x == 42 || y == 99) revert("ordinary revert");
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
[FAIL: incomplete symbolic execution (Error): symbolic counterexample did not replay] checkAliased(uint256,uint256) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkCopyWriteBack() ([METRICS])
[FAIL: incomplete symbolic execution (Error): symbolic counterexample did not replay] checkLoad() ([METRICS])
[FAIL: assertion failed: [..]; counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkMint(uint256,address) ([METRICS])
[FAIL: assertion failed: [..]; counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkMintNonZero(uint256,address) ([METRICS])
[PASS] checkPinnedSlot() ([METRICS])
[FAIL: incomplete symbolic execution (Error): symbolic counterexample did not replay] checkSetUpRead() ([METRICS])
[FAIL: incomplete symbolic execution (Error): symbolic counterexample did not replay] checkStorageMadeArbitraryByTest() ([METRICS])
...
"#]]);

    let artifact_dir =
        prj.root().join("cache/symbolic/test_SymbolicStorageReplay_t_sol_SymbolicStorageReplay");
    let mut artifacts = std::fs::read_dir(artifact_dir)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .collect::<Vec<_>>();
    artifacts.sort();
    assert_eq!(artifacts.len(), 3, "{artifacts:?}");
    for artifact in artifacts {
        assert_symbolic_witness(cmd.forge_fuse().args([
            "test",
            "--replay-symbolic-artifact",
            artifact.to_str().unwrap(),
        ]))
        .failure()
        .stdout_eq(str![[r#"
...
[FAIL: [..]assertion failed[..]; counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] check[..] ([GAS])
...
"#]]);
    }
}

// Two members of a struct in a mapping, `keccak(key, slot)` and `keccak(key', slot) + 1`, do not
// alias when `key'` is the same value as `key` in another expression, here a masked copy.
#[forgetest_init]
fn symbolic_struct_member_mapping_roots_do_not_alias(prj: _, cmd: _) {
    skip_unless_z3!("symbolic_struct_member_mapping_roots_do_not_alias");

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

    assert_symbolic(cmd.args(["test", "--symbolic", "--match-contract", "SymbolicStructMemberRoots"]))
        .failure()
        .stdout_eq(str![[r#"
...
Ran 2 tests for test/SymbolicStructMemberRoots.t.sol:SymbolicStructMemberRoots
[PASS] checkOtherMemberKeepsValue(uint256,uint256,uint256,uint256) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [..]] checkSameMemberOverwritesValue(uint256,uint256,uint256,uint256) ([METRICS])
Suite result: FAILED. 1 passed; 1 failed; 0 skipped; [ELAPSED]
...
"#]]);
}

// A nested entry `keccak(id, keccak(key, root) + 1)` does not alias a top-level entry
// `keccak(other, root)` when `id == other`, for a root at slot 0 and at a fixed namespaced slot.
#[forgetest_init]
fn symbolic_nested_mapping_entry_does_not_alias_fixed_root_entry(prj: _, cmd: _) {
    skip_unless_z3!("symbolic_nested_mapping_entry_does_not_alias_fixed_root_entry");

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

    assert_symbolic(cmd.args(["test", "--symbolic", "--match-contract", "SymbolicNestedFixedRoot"]))
        .failure()
        .stdout_eq(str![[r#"
...
Ran 3 tests for test/SymbolicNestedFixedRoot.t.sol:SymbolicNestedFixedRoot
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [..]] checkNamespacedInnerOverwritesInner(uint256,uint256,uint256,uint256) ([METRICS])
[PASS] checkNamespacedTagKeepsInner(uint256,uint256,uint256,uint256,uint32) ([METRICS])
[PASS] checkSlotZeroTagKeepsInner(uint256,uint256,uint256,uint256,uint32) ([METRICS])
Suite result: FAILED. 2 passed; 1 failed; 0 skipped; [ELAPSED]
...
"#]]);
}

// The optimizer folds the inner mapping root of `cells[7][9]` into a constant. Compared inside a
// preimage with the symbolic root of `cells[k1][k2]`, it may be that entry, so it stays a word
// equality instead of a fixed slot and the write through `k1 = 7, k2 = 9` still aliases.
#[forgetest_init]
fn symbolic_folded_nested_mapping_root_is_not_a_fixed_slot(prj: _, cmd: _) {
    skip_unless_z3!("symbolic_folded_nested_mapping_root_is_not_a_fixed_slot");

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

    assert_symbolic(cmd.args(["test", "--symbolic", "--match-contract", "SymbolicFoldedNestedRoot"]))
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
    skip_unless_z3!("symbolic_folded_nested_mapping_aliases_symbolic_write");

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

    assert_symbolic(cmd.args([
        "test",
        "--symbolic",
        "--match-contract",
        "SymbolicFoldedNestedMapping",
    ]))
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

// A constant mapping root is only searched when it is compared with a written key under another
// root, only in variables that nest a mapping three levels deep, and ERC-7201 namespace roots are
// skipped, so high pushed bases in contracts with two-level mappings, namespaces, or unused
// three-level mappings do not exhaust the nested folded-slot budget even with many project
// literals. A folded root that the search does not reach within its own budget, such as
// `values[62837400007][62837400009]` behind every pair of the many candidate keys, reports
// incomplete instead of a fixed slot that a write through `values[k1][k2]` never reaches.
#[forgetest_init]
fn symbolic_mapping_root_resolution_skips_non_matching_layouts(prj: _, cmd: _) {
    skip_unless_z3!("symbolic_mapping_root_resolution_skips_non_matching_layouts");

    let literals = (1..=800u64)
        .map(|i| format!("        if (i == {}) return {};\n", i * 7919, i * 104729))
        .collect::<String>();
    prj.add_source(
        "ManyLiterals.sol",
        &r#"
contract ManyLiterals {
    function pick(uint256 i) external pure returns (uint256) {
LITERALS        return 0;
    }
}
"#
        .replace("LITERALS", &literals),
    );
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

    assert_symbolic(cmd.args([
        "test",
        "--symbolic",
        "--match-contract",
        "SymbolicBudgetSafeMappingRoots",
    ]))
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

// A diamond-style root compared with a written three-level mapping is searched against every pair
// of candidate keys. With a few hundred keys, as an unoptimized ERC721 has, that search completes
// within the root budget, kept apart from the budget of constant slots, so the diamond entry
// proves disjoint and the folded `values[7][9]` still aliases a write through `values[k1][k2]`.
#[forgetest_init]
fn symbolic_folded_root_search_covers_hundreds_of_keys(prj: _, cmd: _) {
    skip_unless_z3!("symbolic_folded_root_search_covers_hundreds_of_keys");

    let literals = (1..=300u64)
        .map(|i| format!("        if (i == {}) return {};\n", i * 7919, i * 104729))
        .collect::<String>();
    prj.add_source(
        "ManyLiterals.sol",
        &r#"
contract ManyLiterals {
    function pick(uint256 i) external pure returns (uint256) {
LITERALS        return 0;
    }
}
"#
        .replace("LITERALS", &literals),
    );
    prj.add_test(
        "SymbolicRootSearchBudget.t.sol",
        r#"
contract ThreeLevelAndDiamond {
    mapping(uint256 => mapping(uint256 => mapping(uint256 => uint256))) values;
    bytes32 private constant DIAMOND_SLOT = keccak256("diamond.standard.diamond.storage");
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

    assert_symbolic(cmd.args(["test", "--symbolic", "--match-contract", "SymbolicRootSearchBudget"]))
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
    skip_unless_z3!("symbolic_replays_calldata_keys_of_kept_arbitrary_storage");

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

    assert_symbolic_witness(cmd.args([
        "test",
        "--symbolic",
        "--match-contract",
        "SymbolicKeptStorageReplay",
    ]))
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

    let artifact_dir = prj
        .root()
        .join("cache/symbolic/test_SymbolicKeptStorageReplay_t_sol_SymbolicKeptStorageReplay");
    let artifacts = std::fs::read_dir(artifact_dir)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .collect::<Vec<_>>();
    assert!(!artifacts.is_empty());
    for artifact in artifacts {
        assert_symbolic_witness(cmd.forge_fuse().args([
            "test",
            "--replay-symbolic-artifact",
            artifact.to_str().unwrap(),
        ]))
        .failure()
        .stdout_eq(str![[r#"
...
[FAIL: panic: assertion failed (0x01); counterexample: [..]] check[..] ([GAS])
...
"#]]);
    }
}
