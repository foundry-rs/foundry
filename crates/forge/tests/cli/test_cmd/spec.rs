use alloy_network::ReceiptResponse;
use alloy_primitives::keccak256;
use foundry_compilers::artifacts::EvmVersion;
use foundry_evm::{
    core::tempo::PATH_USD_ADDRESS,
    hardforks::{FoundryHardfork, TempoHardfork},
};
use foundry_test_utils::{rpc, util::OTHER_SOLC_VERSION};
use tempo_contracts::precompiles::{
    INITIAL_FACTORY_OWNER, IZoneFactory, ZONE_FACTORY_ADDRESS, t14_zone_factory_state,
    t15_zone_factory_state,
};

#[cfg(feature = "monad")]
use alloy_primitives::{Address, B256};
#[cfg(feature = "monad")]
use alloy_rpc_types::TransactionRequest;

#[cfg(feature = "monad")]
async fn rpc_request(endpoint: &str, method: &str, params: serde_json::Value) -> serde_json::Value {
    reqwest::Client::new()
        .post(endpoint)
        .json(&serde_json::json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": method,
            "params": params,
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap()
}

#[cfg(feature = "monad")]
fn monad_staking_reward_input(block_author: alloy_primitives::Address) -> Vec<u8> {
    let mut input = alloy_primitives::keccak256("syscallReward(address)")[..4].to_vec();
    input.extend_from_slice(&[0u8; 12]);
    input.extend_from_slice(block_author.as_slice());
    input
}

#[cfg(feature = "monad")]
fn monad_staking_validator_id_key(address: alloy_primitives::Address) -> alloy_primitives::U256 {
    let mut key = [0u8; 32];
    key[0] = 0x06;
    key[1..21].copy_from_slice(address.as_slice());
    alloy_primitives::U256::from_be_bytes(key)
}

#[cfg(feature = "monad")]
fn monad_staking_validator_key(
    namespace: u8,
    validator_id: u64,
    offset: u8,
) -> alloy_primitives::U256 {
    let mut key = [0u8; 32];
    key[0] = namespace;
    key[1..9].copy_from_slice(&validator_id.to_be_bytes());
    alloy_primitives::U256::from_be_bytes(key) + alloy_primitives::U256::from(offset)
}

#[cfg(feature = "monad")]
fn left_aligned_u64(value: u64) -> alloy_primitives::U256 {
    let mut bytes = [0u8; 32];
    bytes[..8].copy_from_slice(&value.to_be_bytes());
    alloy_primitives::U256::from_be_bytes(bytes)
}

#[cfg(feature = "monad")]
fn address_and_flags(address: alloy_primitives::Address, flags: u64) -> alloy_primitives::U256 {
    let mut bytes = [0u8; 32];
    bytes[..20].copy_from_slice(address.as_slice());
    bytes[20..28].copy_from_slice(&flags.to_be_bytes());
    alloy_primitives::U256::from_be_bytes(bytes)
}

#[cfg(feature = "monad")]
fn override_rpc_transaction_chain_id(value: &mut serde_json::Value, target: &str, chain_id: &str) {
    match value {
        serde_json::Value::Array(values) => {
            for value in values {
                override_rpc_transaction_chain_id(value, target, chain_id);
            }
        }
        serde_json::Value::Object(object) => {
            if object.get("hash").and_then(serde_json::Value::as_str) == Some(target) {
                object
                    .insert("chainId".to_string(), serde_json::Value::String(chain_id.to_string()));
            }
            for value in object.values_mut() {
                override_rpc_transaction_chain_id(value, target, chain_id);
            }
        }
        _ => {}
    }
}

// Test evm version switch during tests / scripts.
// <https://github.com/foundry-rs/foundry/issues/9840>
// <https://github.com/foundry-rs/foundry/issues/6228>
#[forgetest_init]
fn test_set_evm_version(prj: _, cmd: _) {
    let endpoint = rpc::next_http_archive_rpc_url();
    prj.add_test(
        "TestEvmVersion.t.sol",
        &r#"
import {Test} from "forge-std/Test.sol";

interface EvmVm {
    function getEvmVersion() external pure returns (string memory evm);
    function setEvmVersion(string calldata evm) external;
}

interface ICreate2Deployer {
    function computeAddress(bytes32 salt, bytes32 codeHash) external view returns (address);
}

contract TestEvmVersion is Test {
    function test_evm_version() public {
        EvmVm evm = EvmVm(address(bytes20(uint160(uint256(keccak256("hevm cheat code"))))));
        vm.createSelectFork("<rpc>");

        evm.setEvmVersion("istanbul");
        evm.getEvmVersion();

        // revert with NotActivated for istanbul
        vm.expectRevert();
        compute();

        evm.setEvmVersion("shanghai");
        evm.getEvmVersion();
        compute();

        // switch to Paris, expect revert with NotActivated
        evm.setEvmVersion("paris");
        vm.expectRevert();
        compute();
    }

    function compute() internal view {
        ICreate2Deployer(0x35Da41c476fA5c6De066f20556069096A1F39364).computeAddress(bytes32(0), bytes32(0));
    }
}
   "#.replace("<rpc>", &endpoint),
    );

    cmd.args(["test", "--mc", "TestEvmVersion", "-vvvv"]).assert_success().stdout_eq(str![[r#"
[COMPILING_FILES] with [SOLC_VERSION]
[SOLC_VERSION] [ELAPSED]
Compiler run successful!

Ran 1 test for test/TestEvmVersion.t.sol:TestEvmVersion
[PASS] test_evm_version() ([GAS])
Traces:
  [..] TestEvmVersion::test_evm_version()
    ├─ [0] VM::createSelectFork("<rpc url>")
    │   └─ ← [Return] 0
    ├─ [0] VM::setEvmVersion("istanbul")
    │   └─ ← [Return]
    ├─ [0] VM::getEvmVersion() [staticcall]
    │   └─ ← [Return] "istanbul"
    ├─ [0] VM::expectRevert(custom error 0xf4844814)
    │   └─ ← [Return]
    ├─ [..] 0x35Da41c476fA5c6De066f20556069096A1F39364::computeAddress(0x0000000000000000000000000000000000000000000000000000000000000000, 0x0000000000000000000000000000000000000000000000000000000000000000) [staticcall]
    │   └─ ← [NotActivated] EvmError: NotActivated
    ├─ [0] VM::setEvmVersion("shanghai")
    │   └─ ← [Return]
    ├─ [0] VM::getEvmVersion() [staticcall]
    │   └─ ← [Return] "shanghai"
    ├─ [..] 0x35Da41c476fA5c6De066f20556069096A1F39364::computeAddress(0x0000000000000000000000000000000000000000000000000000000000000000, 0x0000000000000000000000000000000000000000000000000000000000000000) [staticcall]
    │   └─ ← [Return] 0x0f40d7B7669e3a6683EaB25358318fd42a9F2342
    ├─ [0] VM::setEvmVersion("paris")
    │   └─ ← [Return]
    ├─ [0] VM::expectRevert(custom error 0xf4844814)
    │   └─ ← [Return]
    ├─ [..] 0x35Da41c476fA5c6De066f20556069096A1F39364::computeAddress(0x0000000000000000000000000000000000000000000000000000000000000000, 0x0000000000000000000000000000000000000000000000000000000000000000) [staticcall]
    │   └─ ← [NotActivated] EvmError: NotActivated
    └─ ← [Stop]

Suite result: ok. 1 passed; 0 failed; 0 skipped; [ELAPSED]

Ran 1 test suite [ELAPSED]: 1 tests passed, 0 failed, 0 skipped (1 total tests)

"#]]);

    // Test evm version set in `setUp` is accounted in test.
    prj.add_test(
        "TestSetupEvmVersion.t.sol",
        &r#"
import {Test} from "forge-std/Test.sol";

interface EvmVm {
    function getEvmVersion() external pure returns (string memory evm);
    function setEvmVersion(string calldata evm) external;
}

interface ICreate2Deployer {
    function computeAddress(bytes32 salt, bytes32 codeHash) external view returns (address);
}

EvmVm constant evm = EvmVm(address(bytes20(uint160(uint256(keccak256("hevm cheat code"))))));

contract TestSetupEvmVersion is Test {
    function setUp() public {
        evm.setEvmVersion("istanbul");
    }

    function test_evm_version_in_setup() public {
        vm.createSelectFork("<rpc>");
        // revert with NotActivated for istanbul
        ICreate2Deployer(0x35Da41c476fA5c6De066f20556069096A1F39364).computeAddress(bytes32(0), bytes32(0));
    }
}
   "#.replace("<rpc>", &endpoint),
    );
    cmd.forge_fuse()
        .args(["test", "--mc", "TestSetupEvmVersion", "-vvvv"])
        .assert_failure()
        .stdout_eq(str![[r#"
...
[FAIL: EvmError: NotActivated] test_evm_version_in_setup() ([GAS])
Traces:
  [..] TestSetupEvmVersion::setUp()
    ├─ [0] VM::setEvmVersion("istanbul")
    │   └─ ← [Return]
    └─ ← [Stop]

  [..] TestSetupEvmVersion::test_evm_version_in_setup()
    └─ ← [NotActivated] EvmError: NotActivated
...

"#]]);

    // Test evm version set in constructor is accounted in test.
    prj.add_test(
        "TestConstructorEvmVersion.t.sol",
        &r#"
import {Test} from "forge-std/Test.sol";

interface EvmVm {
    function getEvmVersion() external pure returns (string memory evm);
    function setEvmVersion(string calldata evm) external;
}

interface ICreate2Deployer {
    function computeAddress(bytes32 salt, bytes32 codeHash) external view returns (address);
}

EvmVm constant evm = EvmVm(address(bytes20(uint160(uint256(keccak256("hevm cheat code"))))));

contract TestConstructorEvmVersion is Test {
    constructor() {
        evm.setEvmVersion("istanbul");
    }

    function test_evm_version_in_constructor() public {
        vm.createSelectFork("<rpc>");
        // revert with NotActivated for istanbul
        ICreate2Deployer(0x35Da41c476fA5c6De066f20556069096A1F39364).computeAddress(bytes32(0), bytes32(0));
    }
}
   "#.replace("<rpc>", &endpoint),
    );
    cmd.forge_fuse()
        .args(["test", "--mc", "TestConstructorEvmVersion", "-vvvv"])
        .assert_failure()
        .stdout_eq(str![[r#"
...
[FAIL: EvmError: NotActivated] test_evm_version_in_constructor() ([GAS])
Traces:
  [..] TestConstructorEvmVersion::test_evm_version_in_constructor()
    └─ ← [NotActivated] EvmError: NotActivated
...

"#]]);
}

// `vm.setEvmVersion` inside a test applies to the calls, creates and executed transactions started
// after it, isolated or not, and their end hooks, such as `expectRevert`'s, run once.
#[forgetest_init]
fn test_set_evm_version_applies_to_new_frames(prj: _, cmd: _) {
    prj.update_config(|config| config.evm_version = EvmVersion::Prague);
    prj.add_test(
        "EvmVersionFrames.t.sol",
        r#"
import {Test} from "forge-std/Test.sol";

contract Store {
    function set() external {}
}

contract EvmVersionFramesTest is Test {
    function test_new_frames_use_new_version() public {
        Store store = new Store();
        // This test and `Store` are compiled with PUSH0, which istanbul does not activate, so the
        // test only continues if its own frame keeps its version.
        vm.setEvmVersion("istanbul");
        vm.expectRevert(2);
        store.set{gas: 100_000}();
        store.set{gas: 100_000}();
        vm.expectRevert(2);
        new Store();
        new Store();
    }

    function test_executed_transaction_uses_new_version() public {
        this.executeTransactionAfterVersionChange();
    }

    function executeTransactionAfterVersionChange() external {
        vm.setEvmVersion("istanbul");
        // Legacy create of `PUSH1 1 PUSH0 RETURN`, signed for chain 31337 by the first anvil key.
        try vm.executeTransaction(
            hex"f8528080830186a080808460015ff382f4f5a0163754a7df29423d6f8bd4bf6f01698dd1a105fa44d7e97b4b313bd0cfe7da28a02241492692e0f6986a25cb0d03286526b9f6fe9afa7449b8ce382b6a5e058952"
        ) {
            revert("istanbul executed PUSH0");
        } catch (bytes memory reason) {
            assertEq(reason, abi.encodeWithSignature(
                "CheatcodeError(string)", "vm.executeTransaction: transaction halted: NotActivated"
            ));
        }
    }

    function test_broadcast_transaction_uses_new_version() public {
        address sender = 0xf39Fd6e51aad88F6F4ce6aB8827279cffFb92266;
        vm.deal(sender, 1 ether);
        vm.fee(1);
        this.broadcastTransactionAfterVersionChange();
        assertEq(address(0xbeef).balance, 17);
        assertEq(sender.balance, 1 ether - 21_016 - 17);
        assertEq(vm.getNonce(sender), 1);
    }

    function broadcastTransactionAfterVersionChange() external {
        vm.setEvmVersion("istanbul");
        // Legacy transfer of 17 wei with one nonzero calldata byte, signed by the first anvil
        // key for chain 31337. Its 21,016 gas covers Istanbul's intrinsic cost, not Prague's floor.
        vm.broadcastRawTransaction(
            hex"f861800182521894000000000000000000000000000000000000beef110182f4f5a0139546151de151d3d9c6a6d6c11c9534756a590e72203003c0539ad14008a1d2a013b9f73145239d6d8db8697470a4372b90f1d8974ee6d64c99885cea85984fc6"
        );
    }
}
   "#,
    );

    for isolate in [false, true] {
        prj.update_config(|config| config.isolate = isolate);
        cmd.forge_fuse().args(["test", "--mc", "EvmVersionFramesTest"]).assert_success().stdout_eq(
            str![[r#"
...
Ran 3 tests for test/EvmVersionFrames.t.sol:EvmVersionFramesTest
[PASS] test_broadcast_transaction_uses_new_version() ([GAS])
[PASS] test_executed_transaction_uses_new_version() ([GAS])
[PASS] test_new_frames_use_new_version() ([GAS])
Suite result: ok. 3 passed; 0 failed; 0 skipped; [ELAPSED]
...
"#]],
        );
    }
}

#[cfg(feature = "monad")]
#[forgetest_init]
fn test_set_evm_version_monad_hardfork(prj: _, cmd: _) {
    prj.add_test(
        "MonadEvmVersion.t.sol",
        r#"
import {Test} from "forge-std/Test.sol";

interface EvmVm {
    function getEvmVersion() external pure returns (string memory evm);
    function setEvmVersion(string calldata evm) external;
}

contract ModexpGasProbe {
    function measure() external view returns (uint256) {
        bytes memory input = abi.encodePacked(
            bytes32(uint256(32)),
            bytes32(uint256(32)),
            bytes32(uint256(32)),
            bytes32(type(uint256).max),
            bytes32(type(uint256).max),
            bytes32(type(uint256).max)
        );
        uint256 gasBefore = gasleft();
        (bool ok,) = address(5).staticcall(input);
        uint256 gasUsed = gasBefore - gasleft();
        require(ok, "MODEXP probe should succeed");
        return gasUsed;
    }
}

contract StorageGasProbe {
    function measureRead(uint256 secondSlot)
        external
        view
        returns (uint256 gasUsed, uint256 checksum)
    {
        assembly {
            let gasBefore := gas()
            let first := sload(0)
            let second := sload(secondSlot)
            gasUsed := sub(gasBefore, gas())
            checksum := add(first, second)
        }
    }

    function measureWrite(uint256 secondSlot) external returns (uint256 gasUsed) {
        assembly {
            let gasBefore := gas()
            sstore(0, 1)
            sstore(secondSlot, 1)
            gasUsed := sub(gasBefore, gas())
        }
    }
}

contract MonadEvmVersionTest is Test {
    EvmVm constant evm = EvmVm(address(bytes20(uint160(uint256(keccak256("hevm cheat code"))))));
    address constant CLZ_TARGET = address(uint160(0x0c17));
    address constant MEMORY_TARGET = address(uint160(0x3e3));
    address constant RESERVE_TARGET = address(uint160(0x1001));
    ModexpGasProbe immutable modexpGasProbe = new ModexpGasProbe();

    function test_set_monad_evm_version() public {
        assertEq(evm.getEvmVersion(), "monadten");
        assertMip8Active();

        evm.setEvmVersion("MonadEight");
        vm.etch(CLZ_TARGET, hex"60011e60005260206000f3");

        assertEq(evm.getEvmVersion(), "monadeight");
        assertEq(memoryExpansionGasDelta(), 897, "MonadEight should use Ethereum memory pricing");
        uint256 monadEightModexpGas = modexpGasProbe.measure();
        assertFalse(reservePrecompileActive(), "MonadEight should not expose the reserve precompile");
        (bool ok,) = CLZ_TARGET.staticcall(hex"");
        assertFalse(ok, "CLZ should be unavailable on MonadEight");

        evm.setEvmVersion("MonadNine");
        assertEq(evm.getEvmVersion(), "monadnine");
        assertEq(memoryExpansionGasDelta(), 128, "MonadNine should use MIP-3 memory pricing");
        uint256 monadNineModexpGas = modexpGasProbe.measure();
        assertGt(monadNineModexpGas, monadEightModexpGas, "MonadNine should use MIP-3 MODEXP pricing");
        assertTrue(reservePrecompileActive(), "MonadNine should expose the reserve precompile");
        bytes memory output;
        (ok, output) = CLZ_TARGET.staticcall(hex"");
        assertTrue(ok, "CLZ should be available on MonadNine");
        assertEq(abi.decode(output, (uint256)), 255);
        assertMip8Inactive();

        evm.setEvmVersion("monad:MonadTen");
        assertEq(evm.getEvmVersion(), "monadten");
        assertMip8Active();

        evm.setEvmVersion("monad:MonadEight");
        assertEq(evm.getEvmVersion(), "monadeight");
        assertEq(memoryExpansionGasDelta(), 897, "MonadEight memory pricing should be restored");
        assertEq(
            modexpGasProbe.measure(),
            monadEightModexpGas,
            "MonadEight MODEXP pricing should be restored exactly"
        );
        assertFalse(
            reservePrecompileActive(), "MonadEight should remove the reserve precompile again"
        );
        (ok,) = CLZ_TARGET.staticcall(hex"");
        assertFalse(ok, "CLZ should be disabled after switching back to MonadEight");
    }

    function assertMip8Active() internal {
        assertEq(storageReadGas(128) - storageReadGas(127), 8_000, "MIP-8 page read cost");
        assertEq(storageWriteGas(128) - storageWriteGas(1), 10_800, "MIP-8 page write cost");
    }

    function assertMip8Inactive() internal {
        assertEq(storageReadGas(128), storageReadGas(127), "legacy slot read cost");
        assertEq(storageWriteGas(128), storageWriteGas(1), "legacy slot write cost");
    }

    function storageReadGas(uint256 secondSlot) internal returns (uint256 gasUsed) {
        uint256 checksum;
        (gasUsed, checksum) = new StorageGasProbe().measureRead(secondSlot);
        assertEq(checksum, 0);
    }

    function storageWriteGas(uint256 secondSlot) internal returns (uint256) {
        return new StorageGasProbe().measureWrite(secondSlot);
    }

    function memoryExpansionGasDelta() internal returns (uint256) {
        // The probe measures gas around MSTORE at offsets 0 and 0x2000.
        uint256 base = memoryGas(hex"5a5f610000525a90035f5260205ff3");
        uint256 expanded = memoryGas(hex"5a5f612000525a90035f5260205ff3");
        return expanded - base;
    }

    function memoryGas(bytes memory code) internal returns (uint256) {
        vm.etch(MEMORY_TARGET, code);
        (bool ok, bytes memory output) = MEMORY_TARGET.staticcall(hex"");
        assertTrue(ok, "memory gas probe should succeed");
        return abi.decode(output, (uint256));
    }

    function reservePrecompileActive() internal returns (bool) {
        (bool ok, bytes memory output) = RESERVE_TARGET.call(hex"3a61584e");
        assertTrue(ok, "reserve probe should succeed");
        if (output.length == 0) return false;
        assertEq(output.length, 32, "reserve probe returned malformed output");
        assertFalse(abi.decode(output, (bool)), "fresh execution should not dip into reserve");
        return true;
    }
}
   "#,
    );

    cmd.args(["test", "--network", "monad", "--mc", "MonadEvmVersionTest"])
        .assert_success()
        .stdout_eq(str![[r#"
...
Ran 1 test for test/MonadEvmVersion.t.sol:MonadEvmVersionTest
[PASS] test_set_monad_evm_version() ([GAS])
Suite result: ok. 1 passed; 0 failed; 0 skipped; [ELAPSED]
...
"#]]);
}

#[cfg(feature = "monad")]
#[forgetest]
async fn explicit_network_warns_on_fork_of_another_family(prj: _, cmd: _) {
    prj.add_test(
        "ForkNetworkMismatch.t.sol",
        r#"
contract ForkNetworkMismatchTest {
    function test_runs() public {}
}
   "#,
    );

    let (_api, ethereum) = anvil::spawn(anvil::NodeConfig::test()).await;
    cmd.args(["test", "--network", "monad", "--fork-url", &ethereum.http_endpoint()])
        .assert_success()
        .stderr_eq(str![[r#"
Warning: fork of chain 31337 belongs to `ethereum`, but the selected network is `monad`, so the fork runs with `monad` rules

"#]]);

    // An endpoint without Anvil metadata belongs to the family of its recognized chain ID.
    let (_api, mainnet) = anvil::spawn(anvil::NodeConfig::test().with_chain_id(Some(1u64))).await;
    let mainnet =
        rpc::spawn_rpc_proxy_rejecting_method_after(mainnet.http_endpoint(), "anvil_nodeInfo", 0)
            .await;
    cmd.forge_fuse()
        .args(["test", "--network", "monad", "--fork-url", &mainnet])
        .assert_success()
        .stderr_eq(str![[r#"
Warning: fork of chain 1 belongs to `ethereum`, but the selected network is `monad`, so the fork runs with `monad` rules

"#]]);

    // The Ethereum EVM can serve an OP Stack fork, so a different family alone does not warn.
    let (_api, op) = anvil::spawn(anvil::NodeConfig::test().with_chain_id(Some(10u64))).await;
    let op =
        rpc::spawn_rpc_proxy_rejecting_method_after(op.http_endpoint(), "anvil_nodeInfo", 0).await;
    cmd.forge_fuse()
        .args(["test", "--network", "ethereum", "--fork-url", &op])
        .assert_success()
        .stderr_eq(str![""]);

    // Node info reports the family even when `anvil_metadata` is unavailable, so the chain ID
    // does not override it.
    let (_api, monad) =
        anvil::spawn(anvil::NodeConfig::test_monad().with_chain_id(Some(1u64))).await;
    let monad = rpc::spawn_rpc_proxy_method_not_found_before(
        monad.http_endpoint(),
        "anvil_metadata",
        usize::MAX,
    )
    .await;
    cmd.forge_fuse().args(["test", "--fork-url", &monad]).assert_success().stderr_eq(str![""]);
    cmd.forge_fuse()
        .args(["test", "--network", "monad", "--fork-url", &monad])
        .assert_success()
        .stderr_eq(str![""]);
}

#[cfg(feature = "monad")]
#[forgetest]
async fn fork_resolves_monad_hardfork_from_timestamp(prj: _, cmd: _) {
    let monad_nine_activation =
        foundry_evm::hardforks::MonadHardfork::MonadNine.mainnet_activation_timestamp().unwrap();
    let mainnet_activation =
        foundry_evm::hardforks::MonadHardfork::MonadTen.mainnet_activation_timestamp().unwrap();
    let testnet_activation =
        foundry_evm::hardforks::MonadHardfork::MonadTen.testnet_activation_timestamp().unwrap();
    prj.add_test(
        "MonadForkHardfork.t.sol",
        r#"
interface EvmVm {
    function getEvmVersion() external pure returns (string memory evm);
}

contract MonadForkHardforkTest {
    EvmVm constant evm = EvmVm(address(bytes20(uint160(uint256(keccak256("hevm cheat code"))))));

    function test_monad_eight() public {
        require(block.chainid == 1, "expected CHAINID override");
        require(
            keccak256(bytes(evm.getEvmVersion())) == keccak256("monadeight"),
            "expected MonadEight"
        );
    }

    function test_monad_nine() public {
        require(block.chainid == 1, "expected CHAINID override");
        require(
            keccak256(bytes(evm.getEvmVersion())) == keccak256("monadnine"),
            "expected MonadNine"
        );
    }

    function test_monad_ten() public {
        require(block.chainid == 1, "expected CHAINID override");
        require(
            keccak256(bytes(evm.getEvmVersion())) == keccak256("monadten"),
            "expected MonadTen"
        );
    }
}
   "#,
    );

    let (_api, before) = anvil::spawn(
        anvil::NodeConfig::test()
            .with_chain_id(Some(143u64))
            .with_genesis_timestamp(Some(monad_nine_activation - 1)),
    )
    .await;
    cmd.args([
        "test",
        "--network",
        "monad",
        "--fork-url",
        &before.http_endpoint(),
        "--chain-id",
        "1",
        "--mt",
        "test_monad_eight",
    ])
    .assert_success();

    let (_api, after) = anvil::spawn(
        anvil::NodeConfig::test()
            .with_chain_id(Some(143u64))
            .with_genesis_timestamp(Some(monad_nine_activation)),
    )
    .await;
    cmd.forge_fuse()
        .args([
            "test",
            "--network",
            "monad",
            "--fork-url",
            &after.http_endpoint(),
            "--chain-id",
            "1",
            "--mt",
            "test_monad_nine",
        ])
        .assert_success();

    let (_api, before) = anvil::spawn(
        anvil::NodeConfig::test()
            .with_chain_id(Some(143u64))
            .with_genesis_timestamp(Some(mainnet_activation - 1)),
    )
    .await;
    cmd.forge_fuse()
        .args([
            "test",
            "--network",
            "monad",
            "--fork-url",
            &before.http_endpoint(),
            "--chain-id",
            "1",
            "--mt",
            "test_monad_nine",
        ])
        .assert_success();

    let (_api, after) = anvil::spawn(
        anvil::NodeConfig::test()
            .with_chain_id(Some(143u64))
            .with_genesis_timestamp(Some(mainnet_activation)),
    )
    .await;
    cmd.forge_fuse()
        .args([
            "test",
            "--network",
            "monad",
            "--fork-url",
            &after.http_endpoint(),
            "--chain-id",
            "1",
            "--mt",
            "test_monad_ten",
        ])
        .assert_success();

    let (_api, before) = anvil::spawn(
        anvil::NodeConfig::test()
            .with_chain_id(Some(10143u64))
            .with_genesis_timestamp(Some(testnet_activation - 1)),
    )
    .await;
    cmd.forge_fuse()
        .args([
            "test",
            "--network",
            "monad",
            "--fork-url",
            &before.http_endpoint(),
            "--chain-id",
            "1",
            "--mt",
            "test_monad_nine",
        ])
        .assert_success();

    let (_api, after) = anvil::spawn(
        anvil::NodeConfig::test()
            .with_chain_id(Some(10143u64))
            .with_genesis_timestamp(Some(testnet_activation)),
    )
    .await;
    cmd.forge_fuse()
        .args([
            "test",
            "--network",
            "monad",
            "--fork-url",
            &after.http_endpoint(),
            "--chain-id",
            "1",
            "--mt",
            "test_monad_ten",
        ])
        .assert_success();

    let (_api, overridden) = anvil::spawn(
        anvil::NodeConfig::test_monad()
            .with_chain_id(Some(143u64))
            .with_genesis_timestamp(Some(mainnet_activation))
            .with_hardfork(Some(foundry_evm::hardforks::MonadHardfork::MonadNine.into())),
    )
    .await;
    cmd.forge_fuse()
        .args([
            "test",
            "--fork-url",
            &overridden.http_endpoint(),
            "--chain-id",
            "1",
            "--mt",
            "test_monad_nine",
        ])
        .assert_success()
        .stdout_eq(str![[r#"
...
Ran 1 test for test/MonadForkHardfork.t.sol:MonadForkHardforkTest
[PASS] test_monad_nine() ([GAS])
Suite result: ok. 1 passed; 0 failed; 0 skipped; [ELAPSED]
...
"#]]);
}

#[cfg(feature = "monad")]
#[forgetest_init]
fn test_monad_memory_limit(prj: _, cmd: _) {
    prj.update_config(|config| {
        config.hardfork = Some("monad:MonadNine".parse().unwrap());
        config.memory_limit = 128 * 1024 * 1024;
    });
    prj.add_test(
        "MonadMemoryLimit.t.sol",
        r#"
import {Test} from "forge-std/Test.sol";

contract MonadMemoryLimitTest is Test {
    function test_memory_ending_at_limit() public {
        uint256 value;
        assembly {
            // The stored word ends exactly at 8 MiB.
            mstore(0x7fffe0, 1)
            value := mload(0x7fffe0)
        }
        assertEq(value, 1);
    }

    function test_memory_ending_above_limit() public {
        uint256 value;
        assembly {
            // The stored word starts at 8 MiB and ends one word above the limit.
            mstore(0x800000, 1)
            value := mload(0x800000)
        }
        assertEq(value, 1);
    }
}
   "#,
    );

    cmd.args([
        "test",
        "--network",
        "monad",
        "--mc",
        "MonadMemoryLimitTest",
        "--mt",
        "test_memory_ending_at_limit",
    ])
    .assert_success();

    cmd.forge_fuse()
        .args([
            "test",
            "--network",
            "monad",
            "--mc",
            "MonadMemoryLimitTest",
            "--mt",
            "test_memory_ending_above_limit",
        ])
        .assert_failure()
        .stdout_eq(str![[r#"
...
[FAIL: EvmError: MemoryLimitOOG] test_memory_ending_above_limit() ([GAS])
...
"#]]);
}

#[cfg(feature = "monad")]
#[forgetest]
async fn execute_transaction_uses_monad_fork_context(prj: _, cmd: _) {
    use alloy_consensus::SignableTransaction as _;
    use alloy_network::TxSignerSync as _;
    use alloy_provider::Provider as _;

    const CHAIN_ID: u64 = 31_337;
    const GAS_LIMIT: u64 = 100_000;
    const MAX_FEE_PER_GAS: u128 = 2_000_000_000;
    const MAX_PRIORITY_FEE_PER_GAS: u128 = 1_000_000_000;

    let (_api, handle) = anvil::spawn(anvil::NodeConfig::test()).await;
    let provider = handle.http_provider();
    let wallets = handle.dev_wallets().collect::<Vec<_>>();
    let ancestor = wallets[0].address();
    let control = wallets[1].address();
    let tracked = wallets[3].address();
    let nested_only = wallets[5].address();
    let probe = alloy_primitives::Address::with_last_byte(0x20);
    let receiver = alloy_primitives::Address::with_last_byte(0x21);

    // Mine the ancestor in the block Forge will fork. The synthetic transaction should execute
    // in a child of this block, making this sender ineligible to dip into its reserve.
    let mut ancestor_marker = alloy_consensus::TxEip1559 {
        chain_id: CHAIN_ID,
        gas_limit: 21_000,
        max_fee_per_gas: MAX_FEE_PER_GAS,
        max_priority_fee_per_gas: MAX_PRIORITY_FEE_PER_GAS,
        to: alloy_primitives::TxKind::Call(wallets[2].address()),
        value: alloy_primitives::U256::ONE,
        ..Default::default()
    };
    let signature = wallets[0].sign_transaction_sync(&mut ancestor_marker).unwrap();
    let mut encoded = Vec::new();
    ancestor_marker.into_signed(signature).eip2718_encode(&mut encoded);
    provider.send_raw_transaction(&encoded).await.unwrap().get_receipt().await.unwrap();

    let value = alloy_primitives::U256::from(3_000_000_000_000_000_000u128);
    let mut ancestor_tx = alloy_consensus::TxEip1559 {
        chain_id: CHAIN_ID,
        nonce: 1,
        gas_limit: GAS_LIMIT,
        max_fee_per_gas: MAX_FEE_PER_GAS,
        max_priority_fee_per_gas: MAX_PRIORITY_FEE_PER_GAS,
        to: alloy_primitives::TxKind::Call(probe),
        value,
        ..Default::default()
    };
    let signature = wallets[0].sign_transaction_sync(&mut ancestor_tx).unwrap();
    let mut ancestor_raw = Vec::new();
    ancestor_tx.into_signed(signature).eip2718_encode(&mut ancestor_raw);

    let mut control_tx = alloy_consensus::TxEip1559 {
        chain_id: CHAIN_ID,
        nonce: 0,
        gas_limit: GAS_LIMIT,
        max_fee_per_gas: MAX_FEE_PER_GAS,
        max_priority_fee_per_gas: MAX_PRIORITY_FEE_PER_GAS,
        to: alloy_primitives::TxKind::Call(probe),
        value,
        ..Default::default()
    };
    let signature = wallets[1].sign_transaction_sync(&mut control_tx).unwrap();
    let mut control_raw = Vec::new();
    control_tx.into_signed(signature).eip2718_encode(&mut control_raw);

    let mut credit_tx = alloy_consensus::TxEip1559 {
        chain_id: CHAIN_ID,
        nonce: 0,
        gas_limit: GAS_LIMIT,
        max_fee_per_gas: MAX_FEE_PER_GAS,
        max_priority_fee_per_gas: MAX_PRIORITY_FEE_PER_GAS,
        to: alloy_primitives::TxKind::Call(tracked),
        value,
        ..Default::default()
    };
    let signature = wallets[2].sign_transaction_sync(&mut credit_tx).unwrap();
    let mut credit_raw = Vec::new();
    credit_tx.into_signed(signature).eip2718_encode(&mut credit_raw);

    let mut preserve_tx = alloy_consensus::TxEip1559 {
        chain_id: CHAIN_ID,
        nonce: 0,
        gas_limit: GAS_LIMIT,
        max_fee_per_gas: MAX_FEE_PER_GAS,
        max_priority_fee_per_gas: MAX_PRIORITY_FEE_PER_GAS,
        to: alloy_primitives::TxKind::Call(receiver),
        value: alloy_primitives::U256::ONE,
        ..Default::default()
    };
    let signature = wallets[4].sign_transaction_sync(&mut preserve_tx).unwrap();
    let mut preserve_raw = Vec::new();
    preserve_tx.into_signed(signature).eip2718_encode(&mut preserve_raw);

    let nested_only_balance = provider.get_balance(nested_only).await.unwrap();
    let nested_only_remaining = alloy_primitives::U256::from(7_000_000_000_000_000_000u128);
    let mut nested_only_tx = alloy_consensus::TxEip1559 {
        chain_id: CHAIN_ID,
        nonce: 0,
        gas_limit: GAS_LIMIT,
        max_fee_per_gas: MAX_FEE_PER_GAS,
        max_priority_fee_per_gas: MAX_PRIORITY_FEE_PER_GAS,
        to: alloy_primitives::TxKind::Call(receiver),
        value: nested_only_balance - nested_only_remaining,
        ..Default::default()
    };
    let signature = wallets[5].sign_transaction_sync(&mut nested_only_tx).unwrap();
    let mut nested_only_raw = Vec::new();
    nested_only_tx.into_signed(signature).eip2718_encode(&mut nested_only_raw);

    let source = r#"
interface Vm {
    function createSelectFork(string calldata url) external returns (uint256 forkId);
    function deal(address account, uint256 newBalance) external;
    function etch(address target, bytes calldata newRuntimeBytecode) external;
    function executeTransaction(bytes calldata rawTx) external returns (bytes memory);
    function prank(address msgSender) external;
}

interface IReserveBalance {
    function dippedIntoReserve() external returns (bool);
}

contract ExecuteTransactionMonadContextTest {
    Vm constant vm = Vm(address(uint160(uint256(keccak256("hevm cheat code")))));
    IReserveBalance constant RESERVE_BALANCE = IReserveBalance(address(0x1001));
    address constant ANCESTOR = <ancestor>;
    address constant CONTROL = <control>;
    address constant TRACKED = <tracked>;
    address constant NESTED_ONLY = <nested_only>;
    address constant PROBE = <probe>;
    address constant RECEIVER = <receiver>;

    function test_execute_transaction_uses_ancestor_context() public {
        vm.createSelectFork("<rpc>");
        vm.deal(ANCESTOR, 12 ether);
        vm.deal(CONTROL, 12 ether);

        // Calls dippedIntoReserve() after receiving value, then returns the result.
        vm.etch(PROBE, hex"633a61584e5f5260205f6004601c5f6110015af15060205ff3");

        bytes memory ancestorResult = vm.executeTransaction(hex"<ancestor_raw>");
        require(abi.decode(ancestorResult, (bool)), "ancestor sender must preserve reserve");
        require(ANCESTOR.balance == 9 ether, "unexpected ancestor balance");

        // The nested transaction's tracker must not replace the outer transaction's tracker.
        require(!RESERVE_BALANCE.dippedIntoReserve(), "nested tracker leaked into parent");

        bytes memory controlResult = vm.executeTransaction(hex"<control_raw>");
        require(!abi.decode(controlResult, (bool)), "fresh sender should be allowed to dip");
        require(CONTROL.balance == 9 ether, "unexpected control balance");
    }

    function test_execute_transaction_credit_clears_outer_violation() public {
        vm.createSelectFork("<rpc>");
        violateReserve(TRACKED);

        vm.executeTransaction(hex"<credit_raw>");

        require(TRACKED.balance == 12 ether, "unexpected credited balance");
        require(!RESERVE_BALANCE.dippedIntoReserve(), "credited violation was not cleared");
    }

    function test_execute_transaction_preserves_unaffected_outer_violation() public {
        vm.createSelectFork("<rpc>");
        violateReserve(TRACKED);

        vm.executeTransaction(hex"<preserve_raw>");

        require(RESERVE_BALANCE.dippedIntoReserve(), "unaffected violation was cleared");
    }

    function test_execute_transaction_does_not_track_nested_only_account() public {
        vm.createSelectFork("<rpc>");

        vm.executeTransaction(hex"<nested_only_raw>");

        require(NESTED_ONLY.balance == 7 ether, "unexpected nested sender balance");
        require(!RESERVE_BALANCE.dippedIntoReserve(), "nested-only account became tracked");
    }

    function violateReserve(address account) internal {
        vm.deal(account, 12 ether);
        vm.prank(account);
        (bool success,) = payable(RECEIVER).call{value: 3 ether}("");
        require(success, "debit failed");
        require(RESERVE_BALANCE.dippedIntoReserve(), "expected reserve violation");
    }
}
"#
    .replace("<ancestor>", &ancestor.to_string())
    .replace("<control>", &control.to_string())
    .replace("<tracked>", &tracked.to_string())
    .replace("<nested_only>", &nested_only.to_string())
    .replace("<probe>", &probe.to_string())
    .replace("<receiver>", &receiver.to_string())
    .replace("<rpc>", &handle.http_endpoint())
    .replace("<ancestor_raw>", &alloy_primitives::hex::encode(ancestor_raw))
    .replace("<control_raw>", &alloy_primitives::hex::encode(control_raw))
    .replace("<credit_raw>", &alloy_primitives::hex::encode(credit_raw))
    .replace("<preserve_raw>", &alloy_primitives::hex::encode(preserve_raw))
    .replace("<nested_only_raw>", &alloy_primitives::hex::encode(nested_only_raw));
    prj.add_test("ExecuteTransactionMonadContext.t.sol", &source);
    prj.update_config(|config| {
        config.hardfork = Some("monad:MonadNine".parse().unwrap());
    });

    cmd.args(["test", "--network", "monad", "--mc", "ExecuteTransactionMonadContextTest"])
        .assert_success()
        .stdout_eq(str![[r#"
...
Ran 4 tests for test/ExecuteTransactionMonadContext.t.sol:ExecuteTransactionMonadContextTest
[PASS] test_execute_transaction_credit_clears_outer_violation() ([GAS])
[PASS] test_execute_transaction_does_not_track_nested_only_account() ([GAS])
[PASS] test_execute_transaction_preserves_unaffected_outer_violation() ([GAS])
[PASS] test_execute_transaction_uses_ancestor_context() ([GAS])
Suite result: ok. 4 passed; 0 failed; 0 skipped; [ELAPSED]
...
"#]]);
}

#[cfg(feature = "monad")]
#[forgetest]
async fn transaction_fork_excludes_future_monad_participants(prj: _, cmd: _) {
    use alloy_consensus::SignableTransaction as _;
    use alloy_network::{ReceiptResponse as _, TxSignerSync as _};
    use alloy_provider::Provider as _;

    const CHAIN_ID: u64 = 31_337;
    const GAS_LIMIT: u64 = 100_000;
    const MAX_FEE_PER_GAS: u128 = 3_000_000_000;

    let (api, handle) = anvil::spawn(anvil::NodeConfig::test()).await;
    let provider = handle.http_provider();
    let wallets = handle.dev_wallets().collect::<Vec<_>>();
    let target_sender = wallets[3].address();
    let future_sender = wallets[0].address();
    let probe = alloy_primitives::Address::with_last_byte(0x21);
    let target_recipient = alloy_primitives::Address::with_last_byte(0x22);
    let future_recipient = alloy_primitives::Address::with_last_byte(0x23);
    let parent_block = provider.get_block_number().await.unwrap();

    let mut target_tx = alloy_consensus::TxEip1559 {
        chain_id: CHAIN_ID,
        gas_limit: 21_000,
        max_fee_per_gas: MAX_FEE_PER_GAS,
        max_priority_fee_per_gas: 2_000_000_000,
        to: alloy_primitives::TxKind::Call(target_recipient),
        value: alloy_primitives::U256::ONE,
        ..Default::default()
    };
    let signature = wallets[3].sign_transaction_sync(&mut target_tx).unwrap();
    let mut target_raw = Vec::new();
    target_tx.into_signed(signature).eip2718_encode(&mut target_raw);

    let mut future_marker = alloy_consensus::TxEip1559 {
        chain_id: CHAIN_ID,
        gas_limit: 21_000,
        max_fee_per_gas: MAX_FEE_PER_GAS,
        max_priority_fee_per_gas: 1_000_000_000,
        to: alloy_primitives::TxKind::Call(future_recipient),
        value: alloy_primitives::U256::ONE,
        ..Default::default()
    };
    let signature = wallets[0].sign_transaction_sync(&mut future_marker).unwrap();
    let mut future_marker_raw = Vec::new();
    future_marker.into_signed(signature).eip2718_encode(&mut future_marker_raw);

    let mut future_probe = alloy_consensus::TxEip1559 {
        chain_id: CHAIN_ID,
        gas_limit: GAS_LIMIT,
        max_fee_per_gas: MAX_FEE_PER_GAS,
        max_priority_fee_per_gas: 1_000_000_000,
        to: alloy_primitives::TxKind::Call(probe),
        value: alloy_primitives::U256::from(3_000_000_000_000_000_000u128),
        ..Default::default()
    };
    let signature = wallets[0].sign_transaction_sync(&mut future_probe).unwrap();
    let mut future_probe_raw = Vec::new();
    future_probe.into_signed(signature).eip2718_encode(&mut future_probe_raw);

    let mut target_probe = alloy_consensus::TxEip1559 {
        chain_id: CHAIN_ID,
        nonce: 1,
        gas_limit: GAS_LIMIT,
        max_fee_per_gas: MAX_FEE_PER_GAS,
        max_priority_fee_per_gas: 1_000_000_000,
        to: alloy_primitives::TxKind::Call(probe),
        value: alloy_primitives::U256::from(3_000_000_000_000_000_000u128),
        ..Default::default()
    };
    let signature = wallets[3].sign_transaction_sync(&mut target_probe).unwrap();
    let mut target_probe_raw = Vec::new();
    target_probe.into_signed(signature).eip2718_encode(&mut target_probe_raw);

    let mut replayed_future_probe = alloy_consensus::TxEip1559 {
        chain_id: CHAIN_ID,
        nonce: 1,
        gas_limit: GAS_LIMIT,
        max_fee_per_gas: MAX_FEE_PER_GAS,
        max_priority_fee_per_gas: 1_000_000_000,
        to: alloy_primitives::TxKind::Call(probe),
        value: alloy_primitives::U256::from(3_000_000_000_000_000_000u128),
        ..Default::default()
    };
    let signature = wallets[0].sign_transaction_sync(&mut replayed_future_probe).unwrap();
    let mut replayed_future_probe_raw = Vec::new();
    replayed_future_probe.into_signed(signature).eip2718_encode(&mut replayed_future_probe_raw);

    api.anvil_set_auto_mine(false).await.unwrap();
    let target_pending = provider.send_raw_transaction(&target_raw).await.unwrap();
    let target_hash = *target_pending.tx_hash();
    let future_pending = provider.send_raw_transaction(&future_marker_raw).await.unwrap();
    let future_hash = *future_pending.tx_hash();
    api.mine_one().await.unwrap();
    let target_receipt = target_pending.get_receipt().await.unwrap();
    let future_receipt = future_pending.get_receipt().await.unwrap();
    assert_eq!(target_receipt.block_number(), future_receipt.block_number());
    assert_eq!(target_receipt.block_number(), Some(parent_block + 1));
    assert_eq!(target_receipt.transaction_index(), Some(0));
    assert_eq!(future_receipt.transaction_index(), Some(1));

    let source = r#"
interface Vm {
    function createSelectFork(string calldata url) external returns (uint256 forkId);
    function createSelectFork(string calldata url, bytes32 transaction) external returns (uint256);
    function deal(address account, uint256 newBalance) external;
    function etch(address target, bytes calldata newRuntimeBytecode) external;
    function executeTransaction(bytes calldata rawTx) external returns (bytes memory);
    function getNonce(address account) external view returns (uint64 nonce);
    function rollFork(uint256 forkId, uint256 blockNumber) external;
    function transact(uint256 forkId, bytes32 txHash) external;
}

interface IReserveBalance {
    function dippedIntoReserve() external returns (bool);
}

contract TransactionForkMonadContextTest {
    Vm constant vm = Vm(address(uint160(uint256(keccak256("hevm cheat code")))));
    address constant TARGET_SENDER = <target_sender>;
    address constant FUTURE_SENDER = <future_sender>;
    address constant PROBE = <probe>;
    address constant TARGET_RECIPIENT = <target_recipient>;
    address constant FUTURE_RECIPIENT = <future_recipient>;
    bytes32 constant TARGET_HASH = <target_hash>;
    bytes32 constant FUTURE_HASH = <future_hash>;
    uint256 constant PARENT_BLOCK = <parent_block>;

    function test_future_transaction_is_not_an_ancestor() public {
        vm.createSelectFork("<rpc>", TARGET_HASH);
        vm.deal(FUTURE_SENDER, 12 ether);

        // Calls dippedIntoReserve() after receiving value, then returns the result.
        vm.etch(PROBE, hex"633a61584e5f5260205f6004601c5f6110015af15060205ff3");
        bytes memory result = vm.executeTransaction(hex"<future_probe_raw>");
        require(!abi.decode(result, (bool)), "future sender must be allowed to dip");
        require(FUTURE_SENDER.balance == 9 ether, "unexpected future sender balance");
    }

    function test_parent_block_transact_advances_to_next_transaction() public {
        uint256 forkId = vm.createSelectFork("<rpc>");
        vm.rollFork(forkId, PARENT_BLOCK);
        uint64 targetNonce = vm.getNonce(TARGET_SENDER);
        uint256 targetRecipientBalance = TARGET_RECIPIENT.balance;
        uint256 futureRecipientBalance = FUTURE_RECIPIENT.balance;

        vm.transact(forkId, TARGET_HASH);

        require(vm.getNonce(TARGET_SENDER) == targetNonce + 1, "target nonce was not advanced");
        require(TARGET_RECIPIENT.balance == targetRecipientBalance + 1, "target was not committed");
        require(FUTURE_RECIPIENT.balance == futureRecipientBalance, "future tx was committed");

        vm.deal(TARGET_SENDER, 12 ether);
        vm.deal(FUTURE_SENDER, 12 ether);
        vm.etch(PROBE, hex"633a61584e5f5260205f6004601c5f6110015af15060205ff3");

        bytes memory targetResult = vm.executeTransaction(hex"<target_probe_raw>");
        require(abi.decode(targetResult, (bool)), "replayed sender was treated as fresh");
        require(TARGET_SENDER.balance == 9 ether, "unexpected replayed sender balance");

        bytes memory futureResult = vm.executeTransaction(hex"<future_probe_raw>");
        require(!abi.decode(futureResult, (bool)), "future sender became an ancestor");
        require(FUTURE_SENDER.balance == 9 ether, "unexpected future sender balance");
    }

    function test_sequential_transacts_advance_past_block() public {
        uint256 forkId = vm.createSelectFork("<rpc>");
        vm.rollFork(forkId, PARENT_BLOCK);
        uint64 targetNonce = vm.getNonce(TARGET_SENDER);
        uint64 futureNonce = vm.getNonce(FUTURE_SENDER);
        uint256 targetRecipientBalance = TARGET_RECIPIENT.balance;
        uint256 futureRecipientBalance = FUTURE_RECIPIENT.balance;

        vm.transact(forkId, TARGET_HASH);
        vm.transact(forkId, FUTURE_HASH);

        require(vm.getNonce(TARGET_SENDER) == targetNonce + 1, "target nonce was not advanced");
        require(vm.getNonce(FUTURE_SENDER) == futureNonce + 1, "future nonce was not advanced");
        require(TARGET_RECIPIENT.balance == targetRecipientBalance + 1, "target was not committed");
        require(FUTURE_RECIPIENT.balance == futureRecipientBalance + 1, "future was not committed");

        vm.deal(FUTURE_SENDER, 12 ether);
        vm.etch(PROBE, hex"633a61584e5f5260205f6004601c5f6110015af15060205ff3");
        bytes memory result = vm.executeTransaction(hex"<replayed_future_probe_raw>");
        require(abi.decode(result, (bool)), "last replayed sender was treated as fresh");
        require(FUTURE_SENDER.balance == 9 ether, "unexpected last sender balance");
    }

    function test_non_immediate_transact_rejects_without_mutation() public {
        uint256 forkId = vm.createSelectFork("<rpc>");
        vm.rollFork(forkId, PARENT_BLOCK);
        uint64 targetNonce = vm.getNonce(TARGET_SENDER);
        uint64 futureNonce = vm.getNonce(FUTURE_SENDER);
        uint256 targetRecipientBalance = TARGET_RECIPIENT.balance;
        uint256 futureRecipientBalance = FUTURE_RECIPIENT.balance;

        bool reverted;
        try vm.transact(forkId, FUTURE_HASH) {
            reverted = false;
        } catch {
            reverted = true;
        }

        require(reverted, "non-immediate transaction was replayed");
        require(vm.getNonce(TARGET_SENDER) == targetNonce, "target nonce changed");
        require(vm.getNonce(FUTURE_SENDER) == futureNonce, "future nonce changed");
        require(TARGET_RECIPIENT.balance == targetRecipientBalance, "target balance changed");
        require(FUTURE_RECIPIENT.balance == futureRecipientBalance, "future balance changed");

        vm.transact(forkId, TARGET_HASH);
        require(vm.getNonce(TARGET_SENDER) == targetNonce + 1, "cursor changed on rejection");
        require(TARGET_RECIPIENT.balance == targetRecipientBalance + 1, "target was not committed");
        require(vm.getNonce(FUTURE_SENDER) == futureNonce, "future nonce changed after target");
        require(
            FUTURE_RECIPIENT.balance == futureRecipientBalance,
            "future balance changed after target"
        );

        vm.transact(forkId, FUTURE_HASH);
        require(vm.getNonce(FUTURE_SENDER) == futureNonce + 1, "future nonce was not advanced");
        require(
            FUTURE_RECIPIENT.balance == futureRecipientBalance + 1,
            "future was not committed"
        );
    }
}
"#
    .replace("<target_sender>", &target_sender.to_string())
    .replace("<future_sender>", &future_sender.to_string())
    .replace("<probe>", &probe.to_string())
    .replace("<target_recipient>", &target_recipient.to_string())
    .replace("<future_recipient>", &future_recipient.to_string())
    .replace("<rpc>", &handle.http_endpoint())
    .replace("<target_hash>", &target_hash.to_string())
    .replace("<future_hash>", &future_hash.to_string())
    .replace("<parent_block>", &parent_block.to_string())
    .replace("<future_probe_raw>", &alloy_primitives::hex::encode(future_probe_raw))
    .replace("<target_probe_raw>", &alloy_primitives::hex::encode(target_probe_raw))
    .replace(
        "<replayed_future_probe_raw>",
        &alloy_primitives::hex::encode(replayed_future_probe_raw),
    );
    prj.add_test("TransactionForkMonadContext.t.sol", &source);
    prj.update_config(|config| {
        config.hardfork = Some("monad:MonadNine".parse().unwrap());
    });

    cmd.args(["test", "--network", "monad", "--mc", "TransactionForkMonadContextTest"])
        .assert_success()
        .stdout_eq(str![[r#"
...
Ran 4 tests for test/TransactionForkMonadContext.t.sol:TransactionForkMonadContextTest
[PASS] test_future_transaction_is_not_an_ancestor() ([GAS])
[PASS] test_non_immediate_transact_rejects_without_mutation() ([GAS])
[PASS] test_parent_block_transact_advances_to_next_transaction() ([GAS])
[PASS] test_sequential_transacts_advance_past_block() ([GAS])
Suite result: ok. 4 passed; 0 failed; 0 skipped; [ELAPSED]
...
"#]]);
}

#[cfg(feature = "monad")]
#[forgetest]
async fn monad_fork_aux_lifecycle_tracks_outer_context(prj: _, cmd: _) {
    use alloy_consensus::SignableTransaction as _;
    use alloy_network::{ReceiptResponse as _, TxSignerSync as _};
    use alloy_provider::Provider as _;

    const CHAIN_ID: u64 = 31_337;
    const MAX_FEE_PER_GAS: u128 = 3_000_000_000;

    let (api, handle) = anvil::spawn(anvil::NodeConfig::test()).await;
    let provider = handle.http_provider();
    let wallets = handle.dev_wallets().collect::<Vec<_>>();
    let sender = wallets[0].address();
    let spender = wallets[3].address();
    let unrelated = wallets[2].address();
    let marker_recipient = wallets[4].address();
    let target_recipient = wallets[5].address();
    let receiver = wallets[6].address();
    let later_marker_recipient = alloy_primitives::Address::with_last_byte(0x30);
    let later_replay_recipient = alloy_primitives::Address::with_last_byte(0x31);
    let later_target_recipient = alloy_primitives::Address::with_last_byte(0x32);
    let fresh_block = provider.get_block_number().await.unwrap();

    let mut marker_tx = alloy_consensus::TxEip1559 {
        chain_id: CHAIN_ID,
        gas_limit: 21_000,
        max_fee_per_gas: MAX_FEE_PER_GAS,
        max_priority_fee_per_gas: 2_000_000_000,
        to: alloy_primitives::TxKind::Call(marker_recipient),
        value: alloy_primitives::U256::ONE,
        ..Default::default()
    };
    let signature = wallets[0].sign_transaction_sync(&mut marker_tx).unwrap();
    let mut marker_raw = Vec::new();
    marker_tx.into_signed(signature).eip2718_encode(&mut marker_raw);

    let mut target_tx = alloy_consensus::TxEip1559 {
        chain_id: CHAIN_ID,
        gas_limit: 21_000,
        max_fee_per_gas: MAX_FEE_PER_GAS,
        max_priority_fee_per_gas: 1_000_000_000,
        to: alloy_primitives::TxKind::Call(target_recipient),
        value: alloy_primitives::U256::ONE,
        ..Default::default()
    };
    let signature = wallets[1].sign_transaction_sync(&mut target_tx).unwrap();
    let mut target_raw = Vec::new();
    target_tx.into_signed(signature).eip2718_encode(&mut target_raw);

    let mut credit_tx = alloy_consensus::TxEip1559 {
        chain_id: CHAIN_ID,
        gas_limit: 21_000,
        max_fee_per_gas: MAX_FEE_PER_GAS,
        max_priority_fee_per_gas: 1_000_000_000,
        to: alloy_primitives::TxKind::Call(spender),
        value: alloy_primitives::U256::from(3_000_000_000_000_000_000u128),
        ..Default::default()
    };
    let signature = wallets[2].sign_transaction_sync(&mut credit_tx).unwrap();
    let mut credit_raw = Vec::new();
    credit_tx.into_signed(signature).eip2718_encode(&mut credit_raw);

    api.anvil_set_auto_mine(false).await.unwrap();
    let marker_pending = provider.send_raw_transaction(&marker_raw).await.unwrap();
    let marker_hash = *marker_pending.tx_hash();
    let target_pending = provider.send_raw_transaction(&target_raw).await.unwrap();
    let target_hash = *target_pending.tx_hash();
    api.mine_one().await.unwrap();
    let marker_receipt = marker_pending.get_receipt().await.unwrap();
    let target_receipt = target_pending.get_receipt().await.unwrap();

    let restricted_block = marker_receipt.block_number().unwrap();
    assert_eq!(restricted_block, fresh_block + 1);
    assert_eq!(marker_receipt.transaction_index(), Some(0));
    assert_eq!(target_receipt.block_number(), Some(restricted_block));
    assert_eq!(target_receipt.transaction_index(), Some(1));

    let mut later_marker_tx = alloy_consensus::TxEip1559 {
        chain_id: CHAIN_ID,
        gas_limit: 21_000,
        max_fee_per_gas: MAX_FEE_PER_GAS,
        max_priority_fee_per_gas: 2_000_000_000,
        to: alloy_primitives::TxKind::Call(later_marker_recipient),
        value: alloy_primitives::U256::ONE,
        ..Default::default()
    };
    let signature = wallets[7].sign_transaction_sync(&mut later_marker_tx).unwrap();
    let mut later_marker_raw = Vec::new();
    later_marker_tx.into_signed(signature).eip2718_encode(&mut later_marker_raw);

    let mut later_replay_tx = alloy_consensus::TxEip1559 {
        chain_id: CHAIN_ID,
        gas_limit: 21_000,
        max_fee_per_gas: MAX_FEE_PER_GAS,
        max_priority_fee_per_gas: 1_000_000_000,
        to: alloy_primitives::TxKind::Call(later_replay_recipient),
        value: alloy_primitives::U256::ONE,
        ..Default::default()
    };
    let signature = wallets[8].sign_transaction_sync(&mut later_replay_tx).unwrap();
    let mut later_replay_raw = Vec::new();
    later_replay_tx.into_signed(signature).eip2718_encode(&mut later_replay_raw);

    let mut later_target_tx = alloy_consensus::TxEip1559 {
        chain_id: CHAIN_ID,
        gas_limit: 21_000,
        max_fee_per_gas: MAX_FEE_PER_GAS,
        max_priority_fee_per_gas: 1_000_000_000,
        to: alloy_primitives::TxKind::Call(later_target_recipient),
        value: alloy_primitives::U256::ONE,
        ..Default::default()
    };
    let signature = wallets[9].sign_transaction_sync(&mut later_target_tx).unwrap();
    let mut later_target_raw = Vec::new();
    later_target_tx.into_signed(signature).eip2718_encode(&mut later_target_raw);

    let later_marker_pending = provider.send_raw_transaction(&later_marker_raw).await.unwrap();
    let later_replay_pending = provider.send_raw_transaction(&later_replay_raw).await.unwrap();
    let later_replay_hash = *later_replay_pending.tx_hash();
    let later_target_pending = provider.send_raw_transaction(&later_target_raw).await.unwrap();
    let later_target_hash = *later_target_pending.tx_hash();
    api.mine_one().await.unwrap();
    let later_marker_receipt = later_marker_pending.get_receipt().await.unwrap();
    let later_replay_receipt = later_replay_pending.get_receipt().await.unwrap();
    let later_target_receipt = later_target_pending.get_receipt().await.unwrap();
    api.anvil_set_auto_mine(true).await.unwrap();

    assert_eq!(later_marker_receipt.block_number(), Some(restricted_block + 1));
    assert_eq!(later_marker_receipt.transaction_index(), Some(0));
    assert_eq!(later_replay_receipt.block_number(), Some(restricted_block + 1));
    assert_eq!(later_replay_receipt.transaction_index(), Some(1));
    assert_eq!(later_target_receipt.block_number(), Some(restricted_block + 1));
    assert_eq!(later_target_receipt.transaction_index(), Some(2));

    let upstream = handle.http_endpoint();
    let failing_replay_hash_string = later_replay_hash.to_string();
    let block_requests_armed = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let block_requests = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let corrupt_replay_chain_id = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let client = reqwest::Client::new();
    let proxy_armed = std::sync::Arc::clone(&block_requests_armed);
    let proxy_requests = std::sync::Arc::clone(&block_requests);
    let proxy_corrupt_chain_id = std::sync::Arc::clone(&corrupt_replay_chain_id);
    let app = axum::Router::new().fallback(move |body: axum::body::Bytes| {
        let upstream = upstream.clone();
        let failing_replay_hash = failing_replay_hash_string.clone();
        let client = client.clone();
        let armed = std::sync::Arc::clone(&proxy_armed);
        let block_requests = std::sync::Arc::clone(&proxy_requests);
        let corrupt_chain_id = std::sync::Arc::clone(&proxy_corrupt_chain_id);
        async move {
            let request: serde_json::Value = serde_json::from_slice(&body).unwrap();
            match request.get("method").and_then(serde_json::Value::as_str) {
                Some("test_armBlockRequests") => {
                    armed.store(true, std::sync::atomic::Ordering::SeqCst)
                }
                Some("test_corruptReplayChainId") => {
                    corrupt_chain_id.store(true, std::sync::atomic::Ordering::SeqCst)
                }
                Some("test_restoreReplayChainId") => {
                    corrupt_chain_id.store(false, std::sync::atomic::Ordering::SeqCst)
                }
                _ => {
                    if armed.load(std::sync::atomic::Ordering::SeqCst) {
                        let count = request.as_array().map_or_else(
                            || {
                                usize::from(
                                    request
                                        .get("method")
                                        .and_then(serde_json::Value::as_str)
                                        .is_some_and(|method| method.starts_with("eth_getBlockBy")),
                                )
                            },
                            |requests| {
                                requests
                                    .iter()
                                    .filter(|request| {
                                        request
                                            .get("method")
                                            .and_then(serde_json::Value::as_str)
                                            .is_some_and(|method| {
                                                method.starts_with("eth_getBlockBy")
                                            })
                                    })
                                    .count()
                            },
                        );
                        block_requests.fetch_add(count, std::sync::atomic::Ordering::SeqCst);
                    }

                    let response = client
                        .post(upstream)
                        .header("content-type", "application/json")
                        .body(body)
                        .send()
                        .await
                        .unwrap()
                        .bytes()
                        .await
                        .unwrap();
                    if !corrupt_chain_id.load(std::sync::atomic::Ordering::SeqCst) {
                        return response;
                    }

                    let mut response: serde_json::Value =
                        serde_json::from_slice(&response).unwrap();
                    override_rpc_transaction_chain_id(&mut response, &failing_replay_hash, "0x1");
                    return axum::body::Bytes::from(serde_json::to_vec(&response).unwrap());
                }
            }

            axum::body::Bytes::from(
                serde_json::to_vec(&serde_json::json!({
                    "jsonrpc": "2.0",
                    "id": request.get("id").cloned().unwrap_or(serde_json::Value::Null),
                    "result": "0x",
                }))
                .unwrap(),
            )
        }
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let rpc_endpoint = format!("http://{}", listener.local_addr().unwrap());
    let _proxy = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let source = r#"
interface Vm {
    function activeFork() external view returns (uint256);
    function broadcastRawTransaction(bytes calldata data) external;
    function createFork(string calldata url, uint256 blockNumber) external returns (uint256);
    function createSelectFork(string calldata url, uint256 blockNumber)
        external
        returns (uint256);
    function createSelectFork(string calldata url, bytes32 transaction)
        external
        returns (uint256);
    function deal(address account, uint256 newBalance) external;
    function makePersistent(address account) external;
    function prank(address msgSender) external;
    function revertToState(uint256 snapshotId) external returns (bool);
    function rpc(string calldata method, string calldata params) external returns (bytes memory);
    function rollFork(uint256 blockNumber) external;
    function rollFork(bytes32 transaction) external;
    function rollFork(uint256 forkId, uint256 blockNumber) external;
    function rollFork(uint256 forkId, bytes32 transaction) external;
    function selectFork(uint256 forkId) external;
    function snapshotState() external returns (uint256);
    function transact(bytes32 txHash) external;
    function transact(uint256 forkId, bytes32 txHash) external;
}

interface IReserveBalance {
    function dippedIntoReserve() external returns (bool);
}

contract MonadForkAuxLifecycleTest {
    Vm constant vm = Vm(address(uint160(uint256(keccak256("hevm cheat code")))));
    IReserveBalance constant RESERVE_BALANCE = IReserveBalance(address(0x1001));
    string constant RPC = "<rpc>";
    address constant SENDER = <sender>;
    address constant SPENDER = <spender>;
    address constant UNRELATED = <unrelated>;
    address constant MARKER_RECIPIENT = <marker_recipient>;
    address constant LATER_MARKER_RECIPIENT = <later_marker_recipient>;
    address constant RECEIVER = <receiver>;
    uint256 constant FRESH_BLOCK = <fresh_block>;
    uint256 constant RESTRICTED_BLOCK = <restricted_block>;
    bytes32 constant MARKER_HASH = <marker_hash>;
    bytes32 constant TARGET_HASH = <target_hash>;
    bytes32 constant LATER_TARGET_HASH = <later_target_hash>;

    function test_fork_create_select_block_refreshes_fresh_to_restricted() public {
        vm.createSelectFork(RPC, FRESH_BLOCK);
        vm.createSelectFork(RPC, RESTRICTED_BLOCK);
        assertSenderReserve(true);
    }

    function test_fork_create_select_block_refreshes_restricted_to_fresh() public {
        vm.createSelectFork(RPC, RESTRICTED_BLOCK);
        vm.createSelectFork(RPC, FRESH_BLOCK);
        assertSenderReserve(false);
    }

    function test_fork_create_select_hash_refreshes_fresh_to_restricted() public {
        vm.createSelectFork(RPC, MARKER_HASH);
        vm.createSelectFork(RPC, TARGET_HASH);
        assertSenderReserve(true);
    }

    function test_fork_create_select_hash_refreshes_restricted_to_fresh() public {
        vm.createSelectFork(RPC, TARGET_HASH);
        vm.createSelectFork(RPC, MARKER_HASH);
        assertSenderReserve(false);
    }

    function test_fork_select_refreshes_fresh_to_restricted() public {
        uint256 fresh = vm.createFork(RPC, FRESH_BLOCK);
        uint256 restricted = vm.createFork(RPC, RESTRICTED_BLOCK);
        vm.selectFork(fresh);
        vm.selectFork(restricted);
        assertSenderReserve(true);
    }

    function test_fork_select_refreshes_restricted_to_fresh() public {
        uint256 fresh = vm.createFork(RPC, FRESH_BLOCK);
        uint256 restricted = vm.createFork(RPC, RESTRICTED_BLOCK);
        vm.selectFork(restricted);
        vm.selectFork(fresh);
        assertSenderReserve(false);
    }

    function test_fork_select_same_id_preserves_tracker() public {
        uint256 restricted = vm.createSelectFork(RPC, RESTRICTED_BLOCK);
        debit(SENDER);
        require(RESERVE_BALANCE.dippedIntoReserve(), "expected initial violation");

        vm.rpc("test_armBlockRequests", "[]");
        vm.selectFork(restricted);

        require(RESERVE_BALANCE.dippedIntoReserve(), "same-fork select changed tracker");
    }

    function test_fork_roll_block_refreshes_fresh_to_restricted() public {
        uint256 active = vm.createSelectFork(RPC, FRESH_BLOCK);
        vm.rollFork(active, RESTRICTED_BLOCK);
        assertSenderReserve(true);
    }

    function test_fork_roll_block_refreshes_restricted_to_fresh() public {
        vm.createSelectFork(RPC, RESTRICTED_BLOCK);
        vm.rollFork(FRESH_BLOCK);
        assertSenderReserve(false);
    }

    function test_fork_roll_hash_refreshes_fresh_to_restricted() public {
        uint256 active = vm.createSelectFork(RPC, MARKER_HASH);
        vm.rollFork(active, TARGET_HASH);
        assertSenderReserve(true);
    }

    function test_fork_roll_hash_refreshes_restricted_to_fresh() public {
        vm.createSelectFork(RPC, TARGET_HASH);
        vm.rollFork(MARKER_HASH);
        assertSenderReserve(false);
    }

    function test_fork_inactive_roll_does_not_change_active_context() public {
        vm.createSelectFork(RPC, FRESH_BLOCK);
        uint256 inactive = vm.createFork(RPC, FRESH_BLOCK);

        vm.rollFork(inactive, RESTRICTED_BLOCK);
        vm.rollFork(inactive, TARGET_HASH);

        assertSenderReserve(false);
    }

    function test_fork_inactive_hash_roll_rebases_state_and_preserves_active_context() public {
        vm.createSelectFork(RPC, FRESH_BLOCK);
        uint256 inactive = vm.createFork(RPC, FRESH_BLOCK);
        violateMarkerRecipient();

        vm.rollFork(inactive, TARGET_HASH);

        require(
            MARKER_RECIPIENT.balance > 10 ether - 1,
            "inactive replay state was not merged"
        );
        require(!RESERVE_BALANCE.dippedIntoReserve(), "merged credit left stale violation");
        assertSenderReserve(false);
    }

    function test_fork_active_transact_advances_outer_context() public {
        vm.createSelectFork(RPC, FRESH_BLOCK);
        vm.transact(MARKER_HASH);
        assertSenderReserve(true);
    }

    function test_fork_explicit_active_transact_advances_outer_context() public {
        uint256 active = vm.createSelectFork(RPC, FRESH_BLOCK);
        vm.transact(active, MARKER_HASH);
        assertSenderReserve(true);
    }

    function test_fork_inactive_transact_rebases_state_and_preserves_active_context() public {
        vm.createSelectFork(RPC, FRESH_BLOCK);
        uint256 inactive = vm.createFork(RPC, FRESH_BLOCK);
        violateMarkerRecipient();

        vm.transact(inactive, MARKER_HASH);

        require(
            MARKER_RECIPIENT.balance > 10 ether - 1,
            "inactive replay state was not merged"
        );
        require(!RESERVE_BALANCE.dippedIntoReserve(), "merged credit left stale violation");
        assertSenderReserve(false);
    }

    function violateMarkerRecipient() internal {
        vm.deal(MARKER_RECIPIENT, 10 ether);
        vm.prank(MARKER_RECIPIENT);
        (bool success,) = payable(RECEIVER).call{value: 1}("");
        require(success, "debit failed");
        require(RESERVE_BALANCE.dippedIntoReserve(), "expected recipient violation");
    }

    function test_fork_failed_transact_preserves_outer_context() public {
        vm.createSelectFork(RPC, FRESH_BLOCK);

        bool reverted;
        try vm.transact(TARGET_HASH) {
            reverted = false;
        } catch {
            reverted = true;
        }

        require(reverted, "non-immediate transaction was replayed");
        assertSenderReserve(false);

        // The failed target must not advance the cursor or block the immediate transaction.
        vm.transact(MARKER_HASH);
        assertSenderReserve(true);
    }

    function test_fork_failed_hash_roll_is_atomic() public {
        vm.createSelectFork(RPC, FRESH_BLOCK);
        uint256 laterMarkerBalance = LATER_MARKER_RECIPIENT.balance;
        debit(SPENDER);
        require(RESERVE_BALANCE.dippedIntoReserve(), "expected initial violation");

        bool reverted = attemptCorruptedHashRoll(0, false);

        require(reverted, "invalid replay transaction succeeded");
        require(block.number == FRESH_BLOCK, "failed roll changed block environment");
        require(
            LATER_MARKER_RECIPIENT.balance == laterMarkerBalance,
            "partial replay state leaked"
        );
        require(RESERVE_BALANCE.dippedIntoReserve(), "failed roll changed tracker");

        // The failed roll must leave the original cursor able to execute its immediate target.
        vm.transact(MARKER_HASH);
        assertSenderReserve(true);
    }

    function test_fork_failed_hash_roll_retries_without_partial_replay() public {
        uint256 active = vm.createSelectFork(RPC, FRESH_BLOCK);
        uint256 laterMarkerBalance = LATER_MARKER_RECIPIENT.balance;

        require(attemptCorruptedHashRoll(active, true), "invalid replay transaction succeeded");
        require(
            LATER_MARKER_RECIPIENT.balance == laterMarkerBalance,
            "partial replay state leaked"
        );

        vm.rollFork(active, LATER_TARGET_HASH);

        require(
            LATER_MARKER_RECIPIENT.balance == laterMarkerBalance + 1,
            "successful retry did not replay predecessor exactly once"
        );
    }

    function test_fork_failed_inactive_hash_roll_is_atomic() public {
        uint256 active = vm.createSelectFork(RPC, FRESH_BLOCK);
        uint256 inactive = vm.createFork(RPC, FRESH_BLOCK);
        uint256 laterMarkerBalance = LATER_MARKER_RECIPIENT.balance;
        debit(SPENDER);
        require(RESERVE_BALANCE.dippedIntoReserve(), "expected initial violation");

        require(attemptCorruptedHashRoll(inactive, true), "invalid replay transaction succeeded");
        require(vm.activeFork() == active, "failed roll changed active fork");
        require(block.number == FRESH_BLOCK, "failed roll changed block environment");
        require(
            LATER_MARKER_RECIPIENT.balance == laterMarkerBalance,
            "inactive partial replay state leaked"
        );
        require(RESERVE_BALANCE.dippedIntoReserve(), "failed roll changed tracker");

        vm.selectFork(inactive);
        vm.transact(MARKER_HASH);
        assertSenderReserve(true);
    }

    function attemptCorruptedHashRoll(uint256 forkId, bool explicitFork)
        internal
        returns (bool reverted)
    {
        vm.rpc("test_corruptReplayChainId", "[]");
        if (explicitFork) {
            try vm.rollFork(forkId, LATER_TARGET_HASH) {
                reverted = false;
            } catch {
                reverted = true;
            }
        } else {
            try vm.rollFork(LATER_TARGET_HASH) {
                reverted = false;
            } catch {
                reverted = true;
            }
        }
        vm.rpc("test_restoreReplayChainId", "[]");
    }

    function test_broadcast_raw_transaction_rebases_without_advancing_cursor() public {
        vm.createSelectFork(RPC, FRESH_BLOCK);
        debit(SPENDER);
        require(RESERVE_BALANCE.dippedIntoReserve(), "expected initial violation");

        vm.broadcastRawTransaction(hex"<credit_raw>");

        require(SPENDER.balance == 12 ether, "unexpected credited balance");
        require(!RESERVE_BALANCE.dippedIntoReserve(), "credited violation was not cleared");

        vm.transact(MARKER_HASH);
        assertSenderReserve(true);
    }

    function test_fork_persistent_violation_survives_select() public {
        uint256 first = vm.createFork(RPC, FRESH_BLOCK);
        uint256 second = vm.createFork(RPC, FRESH_BLOCK);
        vm.selectFork(first);
        vm.makePersistent(SPENDER);
        debit(SPENDER);
        require(RESERVE_BALANCE.dippedIntoReserve(), "expected persistent violation");

        vm.selectFork(second);

        require(RESERVE_BALANCE.dippedIntoReserve(), "persistent violation was dropped");
    }

    function test_fork_nonpersistent_violation_drops_on_select() public {
        uint256 first = vm.createFork(RPC, FRESH_BLOCK);
        uint256 second = vm.createFork(RPC, FRESH_BLOCK);
        vm.selectFork(first);
        debit(SPENDER);
        require(RESERVE_BALANCE.dippedIntoReserve(), "expected old-fork violation");

        vm.selectFork(second);

        require(!RESERVE_BALANCE.dippedIntoReserve(), "old-fork violation leaked");
    }

    function test_fork_unrelated_loaded_account_remains_untracked() public {
        uint256 first = vm.createFork(RPC, FRESH_BLOCK);
        uint256 second = vm.createFork(RPC, FRESH_BLOCK);
        vm.selectFork(first);
        vm.makePersistent(UNRELATED);
        vm.deal(UNRELATED, 9 ether);

        vm.selectFork(second);

        require(!RESERVE_BALANCE.dippedIntoReserve(), "loaded account became tracked");
    }

    function test_fork_snapshot_restores_chain_and_tracker() public {
        uint256 fresh = vm.createFork(RPC, FRESH_BLOCK);
        uint256 restricted = vm.createFork(RPC, RESTRICTED_BLOCK);
        vm.selectFork(restricted);
        debit(SENDER);
        require(RESERVE_BALANCE.dippedIntoReserve(), "expected snapshotted violation");
        uint256 snapshot = vm.snapshotState();

        vm.selectFork(fresh);
        require(!RESERVE_BALANCE.dippedIntoReserve(), "fresh context retained violation");

        require(vm.revertToState(snapshot), "snapshot revert failed");
        require(RESERVE_BALANCE.dippedIntoReserve(), "snapshot did not restore tracker");
    }

    function assertSenderReserve(bool expected) internal {
        debit(SENDER);
        require(
            RESERVE_BALANCE.dippedIntoReserve() == expected,
            "unexpected sender reserve state"
        );
    }

    function debit(address account) internal {
        vm.deal(account, 12 ether);
        vm.prank(account);
        (bool success,) = payable(RECEIVER).call{value: 3 ether}("");
        require(success, "debit failed");
    }
}
"#
    .replace("<rpc>", &rpc_endpoint)
    .replace("<sender>", &sender.to_string())
    .replace("<spender>", &spender.to_string())
    .replace("<unrelated>", &unrelated.to_string())
    .replace("<marker_recipient>", &marker_recipient.to_string())
    .replace("<later_marker_recipient>", &later_marker_recipient.to_string())
    .replace("<receiver>", &receiver.to_string())
    .replace("<fresh_block>", &fresh_block.to_string())
    .replace("<restricted_block>", &restricted_block.to_string())
    .replace("<marker_hash>", &marker_hash.to_string())
    .replace("<target_hash>", &target_hash.to_string())
    .replace("<later_target_hash>", &later_target_hash.to_string())
    .replace("<credit_raw>", &alloy_primitives::hex::encode(credit_raw));
    prj.add_test("MonadForkAuxLifecycle.t.sol", &source);
    prj.update_config(|config| {
        config.hardfork = Some("monad:MonadNine".parse().unwrap());
        config.sender = sender;
    });

    cmd.args(["test", "--network", "monad", "--mc", "MonadForkAuxLifecycleTest", "--threads", "1"])
        .assert_success();

    block_requests_armed.store(false, std::sync::atomic::Ordering::SeqCst);
    block_requests.store(0, std::sync::atomic::Ordering::SeqCst);
    cmd.forge_fuse()
        .args([
            "test",
            "--network",
            "monad",
            "--mc",
            "MonadForkAuxLifecycleTest",
            "--mt",
            "test_fork_select_same_id_preserves_tracker",
        ])
        .assert_success();
    assert_eq!(
        block_requests.load(std::sync::atomic::Ordering::SeqCst),
        0,
        "same-active select fetched a block"
    );

    cmd.forge_fuse()
        .args([
            "test",
            "--network",
            "monad",
            "--mc",
            "MonadForkAuxLifecycleTest",
            "--mt",
            "test_fork_active_transact_advances_outer_context",
            "--isolate",
        ])
        .assert_success()
        .stdout_eq(str![[r#"
...
Ran 1 test for test/MonadForkAuxLifecycle.t.sol:MonadForkAuxLifecycleTest
[PASS] test_fork_active_transact_advances_outer_context() ([GAS])
Suite result: ok. 1 passed; 0 failed; 0 skipped; [ELAPSED]
...
"#]]);
}

#[cfg(feature = "monad")]
#[forgetest]
async fn transact_replays_monad_protocol_system_target_forks(prj: _, cmd: _) {
    use alloy_network::{ReceiptResponse as _, TransactionBuilder as _};
    use alloy_provider::Provider as _;

    const SYSTEM_ADDRESS: alloy_primitives::Address =
        alloy_primitives::address!("0x6f49a8F621353f12378d0046E7d7e4b9B249DC9e");
    const STAKING_ADDRESS: alloy_primitives::Address =
        alloy_primitives::address!("0x0000000000000000000000000000000000001000");
    const BLOCK_AUTHOR: alloy_primitives::Address = Address::repeat_byte(0x11);
    const VALIDATOR_AUTH: alloy_primitives::Address = Address::repeat_byte(0x22);
    const UNKNOWN_BLOCK_AUTHOR: alloy_primitives::Address = Address::repeat_byte(0x33);
    const VALIDATOR_ID: u64 = 7;

    let (api, handle) = anvil::spawn(anvil::NodeConfig::test()).await;
    let provider = handle.http_provider();
    let mon = alloy_primitives::U256::from(1_000_000_000_000_000_000u128);
    let reward = alloy_primitives::U256::from(25) * mon;
    let initial_system_balance = alloy_primitives::U256::from(100) * mon;
    let initial_staking_balance = alloy_primitives::U256::from(3) * mon;
    api.anvil_impersonate_account(SYSTEM_ADDRESS).await.unwrap();
    api.anvil_set_nonce(SYSTEM_ADDRESS, alloy_primitives::U256::from(11)).await.unwrap();
    api.anvil_set_balance(SYSTEM_ADDRESS, initial_system_balance).await.unwrap();
    api.anvil_set_balance(STAKING_ADDRESS, initial_staking_balance).await.unwrap();
    api.anvil_set_storage_at(
        STAKING_ADDRESS,
        monad_staking_validator_id_key(BLOCK_AUTHOR),
        left_aligned_u64(VALIDATOR_ID).into(),
    )
    .await
    .unwrap();
    api.anvil_set_storage_at(
        STAKING_ADDRESS,
        monad_staking_validator_key(0x04, VALIDATOR_ID, 0),
        (alloy_primitives::U256::from(100) * mon).into(),
    )
    .await
    .unwrap();
    api.anvil_set_storage_at(
        STAKING_ADDRESS,
        monad_staking_validator_key(0x04, VALIDATOR_ID, 1),
        B256::ZERO,
    )
    .await
    .unwrap();
    api.anvil_set_storage_at(
        STAKING_ADDRESS,
        monad_staking_validator_key(0x09, VALIDATOR_ID, 6),
        address_and_flags(VALIDATOR_AUTH, 0).into(),
    )
    .await
    .unwrap();

    api.mine_one().await.unwrap();
    let parent_block = provider.get_block_number().await.unwrap();

    let request = TransactionRequest::default()
        .with_from(SYSTEM_ADDRESS)
        .with_to(STAKING_ADDRESS)
        .with_value(reward)
        .with_input(monad_staking_reward_input(BLOCK_AUTHOR))
        .with_gas_limit(1_000_000)
        .with_gas_price(2_000_000_000);
    let receipt =
        provider.send_transaction(request.into()).await.unwrap().get_receipt().await.unwrap();
    assert!(receipt.status());
    assert_eq!(receipt.block_number(), Some(parent_block + 1));

    let target_hash = receipt.transaction_hash;
    let endpoint = foundry_test_utils::rpc::spawn_canonical_monad_system_rpc(
        handle.http_endpoint(),
        target_hash,
    )
    .await;
    let transaction =
        rpc_request(&endpoint, "eth_getTransactionByHash", serde_json::json!([target_hash])).await;
    assert_eq!(transaction["result"]["gas"], "0x0");
    assert_eq!(transaction["result"]["gasPrice"], "0x0");
    assert_ne!(transaction["result"]["r"], "0x0");
    assert_ne!(transaction["result"]["s"], "0x0");
    assert_eq!(transaction["result"]["type"], "0x0");
    assert_ne!(transaction["result"]["v"], "0x0");
    assert_eq!(transaction["result"]["value"], format!("{reward:#x}"));

    let canonical_receipt =
        rpc_request(&endpoint, "eth_getTransactionReceipt", serde_json::json!([target_hash])).await;
    assert_eq!(canonical_receipt["result"]["status"], "0x1");
    assert_eq!(canonical_receipt["result"]["gasUsed"], "0x0");
    assert_eq!(canonical_receipt["result"]["effectiveGasPrice"], "0x0");

    let target_block = rpc_request(
        &endpoint,
        "eth_getBlockByNumber",
        serde_json::json!([format!("{:#x}", parent_block + 1), true]),
    )
    .await;
    assert_ne!(target_block["result"]["baseFeePerGas"], "0x0");
    assert_eq!(target_block["result"]["transactions"][0]["hash"], target_hash.to_string());
    assert_eq!(target_block["result"]["transactions"][0]["gas"], "0x0");
    assert_eq!(target_block["result"]["transactions"][0]["gasPrice"], "0x0");
    assert_eq!(target_block["result"]["transactions"][0]["r"], transaction["result"]["r"]);
    assert_eq!(target_block["result"]["transactions"][0]["s"], transaction["result"]["s"]);
    assert_eq!(target_block["result"]["transactions"][0]["v"], transaction["result"]["v"]);

    let (failed_api, failed_handle) = anvil::spawn(anvil::NodeConfig::test()).await;
    let failed_provider = failed_handle.http_provider();
    failed_api.anvil_impersonate_account(SYSTEM_ADDRESS).await.unwrap();
    failed_api.anvil_set_nonce(SYSTEM_ADDRESS, alloy_primitives::U256::from(11)).await.unwrap();
    failed_api.anvil_set_balance(SYSTEM_ADDRESS, initial_system_balance).await.unwrap();
    failed_api.anvil_set_balance(STAKING_ADDRESS, initial_staking_balance).await.unwrap();
    failed_api.mine_one().await.unwrap();
    let failed_parent_block = failed_provider.get_block_number().await.unwrap();
    let failed_request = TransactionRequest::default()
        .with_from(SYSTEM_ADDRESS)
        .with_to(STAKING_ADDRESS)
        .with_value(reward)
        .with_input(monad_staking_reward_input(UNKNOWN_BLOCK_AUTHOR))
        .with_gas_limit(1_000_000)
        .with_gas_price(2_000_000_000);
    let failed_receipt = failed_provider
        .send_transaction(failed_request.into())
        .await
        .unwrap()
        .get_receipt()
        .await
        .unwrap();
    assert!(failed_receipt.status());
    assert_eq!(failed_receipt.block_number(), Some(failed_parent_block + 1));
    let failed_target_hash = failed_receipt.transaction_hash;
    let failed_endpoint = foundry_test_utils::rpc::spawn_canonical_monad_system_rpc(
        failed_handle.http_endpoint(),
        failed_target_hash,
    )
    .await;

    let source = r#"
interface Vm {
    struct Log {
        bytes32[] topics;
        bytes data;
        address emitter;
    }

    function createSelectFork(string calldata url, bytes32 txHash) external returns (uint256 forkId);
    function createSelectFork(string calldata url, uint256 blockNumber) external returns (uint256 forkId);
    function recordLogs() external;
    function getRecordedLogs() external returns (Log[] memory entries);
    function getNonce(address account) external view returns (uint64 nonce);
    function transact(bytes32 txHash) external;
}

interface IMonadStaking {
    function getProposerValId() external returns (uint64 validatorId);
    function getValidator(uint64 validatorId) external;
}

contract MonadProtocolSystemTargetTest {
    Vm constant vm = Vm(address(uint160(uint256(keccak256("hevm cheat code")))));
    address constant SYSTEM = 0x6f49a8F621353f12378d0046E7d7e4b9B249DC9e;
    IMonadStaking constant STAKING = IMonadStaking(address(0x1000));
    bytes32 constant TARGET_HASH = <tx_hash>;
    bytes32 constant FAILED_TARGET_HASH = <failed_tx_hash>;
    uint256 constant PARENT_BLOCK = <parent_block>;
    uint256 constant FAILED_PARENT_BLOCK = <failed_parent_block>;
    uint64 constant VALIDATOR_ID = 7;
    uint256 constant REWARD = 25 ether;

    function test_reward_target_from_transaction_hash_fork() public {
        vm.createSelectFork("<rpc>", TARGET_HASH);
        _assertRewardReplay();
    }

    function test_reward_target_from_parent_block_fork() public {
        vm.createSelectFork("<rpc>", PARENT_BLOCK);
        _assertRewardReplay();
    }

    function test_gas_paying_system_sender_target_fork_is_rejected() public {
        vm.createSelectFork("<origin_rpc>", TARGET_HASH);
        uint256 systemBalanceBefore = SYSTEM.balance;
        uint256 stakingBalanceBefore = address(STAKING).balance;
        uint64 nonceBefore = vm.getNonce(SYSTEM);

        bool reverted;
        try vm.transact(TARGET_HASH) {
            reverted = false;
        } catch {
            reverted = true;
        }

        require(reverted, "noncanonical system envelope was replayed");
        require(SYSTEM.balance == systemBalanceBefore, "protocol caller balance changed");
        require(address(STAKING).balance == stakingBalanceBefore, "staking balance changed");
        require(vm.getNonce(SYSTEM) == nonceBefore, "protocol caller nonce changed");
    }

    function test_failed_reward_target_from_transaction_hash_fork_rolls_back() public {
        vm.createSelectFork("<failed_rpc>", FAILED_TARGET_HASH);
        _assertFailedRewardRollback();
    }

    function test_failed_reward_target_from_parent_block_fork_rolls_back() public {
        vm.createSelectFork("<failed_rpc>", FAILED_PARENT_BLOCK);
        _assertFailedRewardRollback();
    }

    function _assertFailedRewardRollback() internal {
        uint256 systemBalanceBefore = SYSTEM.balance;
        uint256 stakingBalanceBefore = address(STAKING).balance;
        uint64 nonceBefore = vm.getNonce(SYSTEM);

        bool reverted;
        try vm.transact(FAILED_TARGET_HASH) {
            reverted = false;
        } catch {
            reverted = true;
        }

        require(reverted, "invalid reward target was replayed");
        require(SYSTEM.balance == systemBalanceBefore, "protocol caller balance changed");
        require(address(STAKING).balance == stakingBalanceBefore, "reward mint was committed");
        require(vm.getNonce(SYSTEM) == nonceBefore, "protocol caller nonce was committed");
    }

    function _assertRewardReplay() internal {
        uint256 systemBalanceBefore = SYSTEM.balance;
        uint256 stakingBalanceBefore = address(STAKING).balance;
        uint64 nonceBefore = vm.getNonce(SYSTEM);
        (uint256 accumulatorBefore, uint256 unclaimedBefore) = _validatorRewards();
        require(nonceBefore == 11, "unexpected protocol caller nonce");
        require(stakingBalanceBefore == 3 ether, "unexpected staking prestate balance");
        require(accumulatorBefore == 0, "unexpected reward accumulator");
        require(unclaimedBefore == 0, "unexpected unclaimed rewards");

        vm.recordLogs();
        vm.transact(TARGET_HASH);
        Vm.Log[] memory logs = vm.getRecordedLogs();

        require(SYSTEM.balance == systemBalanceBefore, "protocol caller paid gas or value");
        require(vm.getNonce(SYSTEM) == nonceBefore + 1, "protocol caller nonce was not advanced");
        require(address(STAKING).balance == stakingBalanceBefore + REWARD, "reward was not minted");
        require(STAKING.getProposerValId() == VALIDATOR_ID, "proposer validator was not updated");

        (uint256 accumulatorAfter, uint256 unclaimedAfter) = _validatorRewards();
        require(accumulatorAfter > accumulatorBefore, "reward accumulator was not updated");
        require(unclaimedAfter == unclaimedBefore + REWARD, "validator reward was not credited");

        require(logs.length == 1, "unexpected reward log count");
        require(logs[0].emitter == address(STAKING), "unexpected reward log emitter");
        require(logs[0].topics.length == 3, "unexpected reward log topics");
        require(
            logs[0].topics[0] == keccak256("ValidatorRewarded(uint64,address,uint256,uint64)"),
            "unexpected reward event"
        );
        require(uint256(logs[0].topics[1]) == uint256(VALIDATOR_ID), "unexpected validator topic");
        require(
            logs[0].topics[2] == bytes32(uint256(uint160(SYSTEM))),
            "unexpected reward sender topic"
        );
        (uint256 amount, uint64 epoch) = abi.decode(logs[0].data, (uint256, uint64));
        require(amount == REWARD, "unexpected logged reward");
        require(epoch == 0, "unexpected reward epoch");
    }

    function _validatorRewards() internal returns (uint256 accumulator, uint256 unclaimed) {
        (bool ok, bytes memory result) = address(STAKING).call(
            abi.encodeWithSelector(IMonadStaking.getValidator.selector, VALIDATOR_ID)
        );
        require(ok && result.length >= 192, "failed to read validator");
        assembly {
            accumulator := mload(add(result, 128))
            unclaimed := mload(add(result, 192))
        }
    }
}
"#
    .replace("<rpc>", &endpoint)
    .replace("<failed_rpc>", &failed_endpoint)
    .replace("<origin_rpc>", &handle.http_endpoint())
    .replace("<tx_hash>", &target_hash.to_string())
    .replace("<failed_tx_hash>", &failed_target_hash.to_string())
    .replace("<parent_block>", &parent_block.to_string())
    .replace("<failed_parent_block>", &failed_parent_block.to_string());
    prj.add_test("MonadProtocolSystemTarget.t.sol", &source);
    prj.update_config(|config| {
        config.hardfork = Some("monad:MonadNine".parse().unwrap());
    });

    cmd.args(["test", "--network", "monad", "--mc", "MonadProtocolSystemTargetTest"])
        .assert_success()
        .stdout_eq(str![[r#"
...
Ran 5 tests for test/MonadProtocolSystemTarget.t.sol:MonadProtocolSystemTargetTest
[PASS] test_failed_reward_target_from_parent_block_fork_rolls_back() ([GAS])
[PASS] test_failed_reward_target_from_transaction_hash_fork_rolls_back() ([GAS])
[PASS] test_gas_paying_system_sender_target_fork_is_rejected() ([GAS])
[PASS] test_reward_target_from_parent_block_fork() ([GAS])
[PASS] test_reward_target_from_transaction_hash_fork() ([GAS])
Suite result: ok. 5 passed; 0 failed; 0 skipped; [ELAPSED]
...
"#]]);
}

#[forgetest_init]
fn test_set_evm_version_tempo_hardfork(prj: _, cmd: _) {
    prj.update_config(|config| {
        config.solc = Some(OTHER_SOLC_VERSION.into());
    });

    prj.add_test(
        "TempoEvmVersion.t.sol",
        r#"
pragma solidity >=0.8.20;

import {Test} from "forge-std/Test.sol";

interface EvmVm {
    function getEvmVersion() external pure returns (string memory evm);
    function setEvmVersion(string calldata evm) external;
}

contract TempoEvmVersionTest is Test {
    EvmVm constant evm = EvmVm(address(bytes20(uint160(uint256(keccak256("hevm cheat code"))))));

    function test_set_tempo_evm_version() public {
        evm.setEvmVersion("T3");
        assertEq(evm.getEvmVersion(), "t3");

        evm.setEvmVersion("tempo:T2");
        assertEq(evm.getEvmVersion(), "t2");
    }
}
   "#,
    );

    cmd.args(["test", "--network", "tempo", "--mc", "TempoEvmVersionTest"])
        .assert_success()
        .stdout_eq(str![[r#"
...
Ran 1 test for test/TempoEvmVersion.t.sol:TempoEvmVersionTest
[PASS] test_set_tempo_evm_version() ([GAS])
Suite result: ok. 1 passed; 0 failed; 0 skipped; [ELAPSED]
...
"#]]);
}

#[forgetest_init]
fn test_set_evm_version_tempo_gas(prj: _, cmd: _) {
    prj.update_config(|config| {
        config.solc = Some(OTHER_SOLC_VERSION.into());
    });
    prj.add_test(
        "TempoEvmVersionGas.t.sol",
        include_str!("../../fixtures/TempoEvmVersionGas.t.sol"),
    );
    for hardfork in ["tempo:T3", "tempo:T7", "tempo:T14"] {
        cmd.forge_fuse()
            .args([
                "test",
                "--network",
                "tempo",
                "--hardfork",
                hardfork,
                "--mc",
                "TempoEvmVersionGasTest",
            ])
            .assert_success()
            .stdout_eq(str![[r#"
...
Ran 5 tests for test/TempoEvmVersionGas.t.sol:TempoEvmVersionGasTest
[PASS] testCodeDepositGas() ([GAS])
[PASS] testEmptyAccountGas() ([GAS])
[PASS] testLegacyEthereumAliasGas() ([GAS])
[PASS] testLegacyNativeRevisionChange() ([GAS])
[PASS] testNewStorageSlotGas() ([GAS])
Suite result: ok. 5 passed; 0 failed; 0 skipped; [ELAPSED]
...
"#]]);
    }
}

#[forgetest_init]
fn test_network_tempo_defaults_to_latest_hardfork(prj: _, cmd: _) {
    prj.update_config(|config| {
        config.solc = Some(OTHER_SOLC_VERSION.into());
    });

    let expected =
        foundry_evm::hardforks::latest_active_tempo_hardfork().to_string().to_lowercase();
    prj.add_test(
        "TempoDefaultEvmVersion.t.sol",
        &format!(
            r#"
pragma solidity >=0.8.20;

import {{Test}} from "forge-std/Test.sol";

interface EvmVm {{
    function getEvmVersion() external pure returns (string memory evm);
}}

contract TempoDefaultEvmVersionTest is Test {{
    EvmVm constant evm = EvmVm(address(bytes20(uint160(uint256(keccak256("hevm cheat code"))))));

    function test_network_tempo_defaults_to_latest_hardfork() public {{
        assertEq(evm.getEvmVersion(), "{expected}");
    }}
}}
   "#
        ),
    );

    cmd.args(["test", "--network", "tempo", "--mc", "TempoDefaultEvmVersionTest"])
        .assert_success()
        .stdout_eq(str![[r#"
...
Ran 1 test for test/TempoDefaultEvmVersion.t.sol:TempoDefaultEvmVersionTest
[PASS] test_network_tempo_defaults_to_latest_hardfork() ([GAS])
Suite result: ok. 1 passed; 0 failed; 0 skipped; [ELAPSED]
...
"#]]);
}

// Validates T5 implicit-approval wiring: the cheatcodes, the AddressRegistry selector,
// unchanged standard approve/transferFrom behavior, an implicit pull through StablecoinDEX,
// and a non-implicit spender control case.
#[forgetest_init]
fn test_tempo_implicit_approval_t5(prj: _, cmd: _) {
    prj.update_config(|config| {
        config.solc = Some(OTHER_SOLC_VERSION.into());
        // Pinning T5 activates the T5 precompiles and selectors for the whole test;
        // `vm.setEvmVersion` only applies to the calls started after it.
        config.hardfork = Some(FoundryHardfork::Tempo(TempoHardfork::T5));
    });

    let fixture = include_str!("../../fixtures/TempoImplicitApproval.t.sol");
    prj.add_test("TempoImplicitApproval.t.sol", fixture);

    cmd.args(["test", "--network", "tempo", "--mc", "TempoImplicitApprovalTest"])
        .assert_success()
        .stdout_eq(str![[r#"
...
Ran 7 tests for test/TempoImplicitApproval.t.sol:TempoImplicitApprovalTest
[PASS] test_assumeImplicitApproval_positive_t5() ([GAS])
[PASS] test_cheatcode_isImplicitlyApproved_reports_pre_t5() ([GAS])
[PASS] test_cheatcode_matches_registry_selector_t5() ([GAS])
[PASS] test_implicit_spender_pulls_without_approve_t5() ([GAS])
[PASS] test_isImplicitlyApproved_t5() ([GAS])
[PASS] test_non_implicit_spender_requires_approve_t5() ([GAS])
[PASS] test_standard_approve_flow_unchanged_t5() ([GAS])
Suite result: ok. 7 passed; 0 failed; 0 skipped; [ELAPSED]
...
"#]]);
}

// `vm.chainId` inside a test applies to the native precompiles of the calls started after it,
// including after a call that sets the same chain ID again and after a state snapshot restore.
#[forgetest_init]
fn test_tempo_chain_id_applies_to_new_frames(prj: _, cmd: _) {
    prj.update_config(|config| {
        config.solc = Some(OTHER_SOLC_VERSION.into());
    });
    prj.add_test(
        "TempoChainId.t.sol",
        r#"
pragma solidity >=0.8.20;

import {Test} from "forge-std/Test.sol";

interface ITIP20 {
    function DOMAIN_SEPARATOR() external view returns (bytes32);
}

contract TempoChainIdTest is Test {
    ITIP20 constant PATH_USD = ITIP20(0x20C0000000000000000000000000000000000000);

    function test_domain_separator_follows_chain_id() public {
        uint256 original = block.chainid;
        bytes32 originalDomain = PATH_USD.DOMAIN_SEPARATOR();

        vm.chainId(original + 1);
        bytes32 newDomain = PATH_USD.DOMAIN_SEPARATOR();
        assertTrue(newDomain != originalDomain, "TIP-20 domain uses the new chain ID");

        this.setChainId(original + 1);
        assertEq(PATH_USD.DOMAIN_SEPARATOR(), newDomain);
    }

    function test_domain_separator_survives_state_restore() public {
        vm.chainId(block.chainid + 1);
        uint256 snapshot = vm.snapshotState();
        bytes32 domain = PATH_USD.DOMAIN_SEPARATOR();

        vm.revertToState(snapshot);
        assertEq(PATH_USD.DOMAIN_SEPARATOR(), domain);
    }

    function setChainId(uint256 chainId) external {
        vm.chainId(chainId);
    }
}
   "#,
    );

    cmd.args(["test", "--network", "tempo", "--mc", "TempoChainIdTest"])
        .assert_success()
        .stdout_eq(str![[r#"
...
Ran 2 tests for test/TempoChainId.t.sol:TempoChainIdTest
[PASS] test_domain_separator_follows_chain_id() ([GAS])
[PASS] test_domain_separator_survives_state_restore() ([GAS])
Suite result: ok. 2 passed; 0 failed; 0 skipped; [ELAPSED]
...
"#]]);
}

// A pathUSD transfer from an empty account reverts with the precompile's custom error:
// `vm.tryExecuteTransaction` returns its exact bytes, `vm.executeTransaction` names it in the
// failure, and validation errors stay cheatcode errors.
#[forgetest_init]
fn test_tempo_execute_transaction_revert_data(prj: _, cmd: _) {
    prj.update_config(|config| {
        config.solc = Some(OTHER_SOLC_VERSION.into());
    });
    prj.add_test(
        "TempoExecuteTransaction.t.sol",
        r#"
pragma solidity >=0.8.20;

import {Test} from "forge-std/Test.sol";

interface ITIP20 {
    error InsufficientBalance(uint256 available, uint256 required, address token);
    function transfer(address to, uint256 amount) external returns (bool);
}

// Not yet declared in forge-std's `Vm`.
interface ITryExecuteTransaction {
    function tryExecuteTransaction(bytes calldata rawTx) external returns (bool success, bytes memory output);
}

contract TempoExecuteTransactionTest is Test {
    address constant PATH_USD = 0x20C0000000000000000000000000000000000000;

    function test_try_returns_exact_revert_data() public {
        (bool success, bytes memory output) = ITryExecuteTransaction(address(vm)).tryExecuteTransaction(transfer(hex"0f4240"));
        assertFalse(success);
        assertEq(output, abi.encodeWithSelector(ITIP20.InsufficientBalance.selector, 0, 1000000, PATH_USD));
    }

    function test_try_validation_error_reverts() public {
        try ITryExecuteTransaction(address(vm)).tryExecuteTransaction(transfer(hex"030d40")) {
            revert("expected a cheatcode error");
        } catch (bytes memory reason) {
            assertEq(
                reason,
                abi.encodeWithSignature(
                    "CheatcodeError(string)",
                    "vm.tryExecuteTransaction: transaction execution failed: transaction validation error: call gas cost (271380) exceeds the gas limit (200000)"
                )
            );
        }
    }

    function test_execute_names_custom_error() public {
        vm.executeTransaction(transfer(hex"0f4240"));
    }

    // A payment in a reverted transaction is rolled back, so it does not fail the test under
    // `--tempo.deny-native-value`.
    function test_try_reverted_payment() public {
        // A call to a contract pays its fee in pathUSD.
        deal(PATH_USD, vm.addr(0xA11CE), 1e18);
        vm.deal(address(this), 1);
        bytes memory raw = signed(address(this), abi.encodeCall(this.payThenRevert, ()), hex"0f4240");
        (bool success, bytes memory output) = ITryExecuteTransaction(address(vm)).tryExecuteTransaction(raw);
        assertFalse(success);
        assertEq(output, abi.encodeWithSignature("Error(string)", "rollback"));
    }

    function payThenRevert() external {
        (bool ok,) = address(0xABCD).call{value: 1}("");
        require(ok);
        revert("rollback");
    }

    function transfer(bytes memory gasLimit) internal returns (bytes memory) {
        return signed(PATH_USD, abi.encodeCall(ITIP20.transfer, (address(0xB0B), 1000000)), gasLimit);
    }

    function signed(address to, bytes memory data, bytes memory gasLimit) internal returns (bytes memory) {
        uint256 pk = 0xA11CE;
        bytes[] memory u = new bytes[](9);
        u[0] = trim(bytes32(uint256(vm.getNonce(vm.addr(pk)))));
        u[1] = hex"01";
        u[2] = gasLimit;
        u[3] = abi.encodePacked(to);
        u[5] = data;
        u[6] = trim(bytes32(block.chainid));
        (uint8 v, bytes32 r, bytes32 s) = vm.sign(pk, keccak256(vm.toRlp(u)));
        u[6] = trim(bytes32(uint256(v) - 27 + 35 + 2 * block.chainid));
        u[7] = trim(r);
        u[8] = trim(s);
        return vm.toRlp(u);
    }

    function trim(bytes32 x) internal pure returns (bytes memory out) {
        uint256 o;
        while (o < 32 && x[o] == 0) o++;
        out = new bytes(32 - o);
        for (uint256 i; i < out.length; i++) out[i] = x[o + i];
    }
}
   "#,
    );

    cmd.args(["test", "--network", "tempo", "--mc", "TempoExecuteTransactionTest"])
        .assert_failure()
        .stdout_eq(str![[r#"
...
Ran 4 tests for test/TempoExecuteTransaction.t.sol:TempoExecuteTransactionTest
[FAIL: vm.executeTransaction: transaction reverted: 0x832f98b5000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000f424000000000000000000000000020c0000000000000000000000000000000000000 (InsufficientBalance(0, 1000000 [1e6], 0x20C0000000000000000000000000000000000000))] test_execute_names_custom_error() ([GAS])
[PASS] test_try_returns_exact_revert_data() ([GAS])
[PASS] test_try_reverted_payment() ([GAS])
[PASS] test_try_validation_error_reverts() ([GAS])
Suite result: FAILED. 3 passed; 1 failed; 0 skipped; [ELAPSED]
...
"#]]);

    cmd.forge_fuse()
        .args(["test", "--network", "tempo", "--tempo.deny-native-value", "--no-isolate"])
        .args(["--mt", "test_try_reverted_payment"])
        .assert_success()
        .stdout_eq(str![[r#"
...
[PASS] test_try_reverted_payment() ([GAS])
...
"#]]);
}

// An account that a test or `setUp` upgrades to a configurable account keeps its configuration
// commitment.
#[forgetest_init]
fn test_tempo_configurable_account_upgrade(prj: _, cmd: _) {
    prj.update_config(|config| {
        config.solc = Some(OTHER_SOLC_VERSION.into());
    });
    prj.add_test(
        "TempoConfigurableAccount.t.sol",
        r#"
pragma solidity >=0.8.20;

import {Test} from "forge-std/Test.sol";

interface IConfigurableAccount {
    struct ConfigurableAccountOwner {
        address owner;
        uint8 weight;
    }

    function upgradeAccount(uint8 threshold, ConfigurableAccountOwner[] calldata owners)
        external
        returns (bytes32 commitment);
    function getConfigCommitment(address account) external view returns (bytes32);
}

/// forge-config: default.hardfork = "tempo:T14"
contract TempoConfigurableAccountTest is Test {
    IConfigurableAccount constant ACCOUNTS =
        IConfigurableAccount(0xAACC000000000000000000000000000000000000);

    address alice = makeAddr("alice");
    address bob = makeAddr("bob");
    bytes32 aliceCommitment;

    function setUp() public {
        aliceCommitment = upgrade(alice);
    }

    function upgrade(address account) internal returns (bytes32) {
        IConfigurableAccount.ConfigurableAccountOwner[] memory owners =
            new IConfigurableAccount.ConfigurableAccountOwner[](1);
        owners[0] = IConfigurableAccount.ConfigurableAccountOwner(address(0x1234), 1);
        vm.prank(account, account);
        return ACCOUNTS.upgradeAccount(1, owners);
    }

    function check(address account, bytes32 commitment) internal view {
        assertNotEq(commitment, bytes32(0));
        assertEq(ACCOUNTS.getConfigCommitment(account), commitment);
        assertEq(account.code, hex"ef");
    }

    function test_upgrade_in_set_up() public view {
        check(alice, aliceCommitment);
    }

    function test_upgrade_in_test() public {
        assertEq(ACCOUNTS.getConfigCommitment(bob), bytes32(0));
        check(bob, upgrade(bob));
    }

    function test_upgrade_reverts_to_snapshot() public {
        uint256 snapshot = vm.snapshotState();
        check(bob, upgrade(bob));
        vm.revertToState(snapshot);
        assertEq(ACCOUNTS.getConfigCommitment(bob), bytes32(0));
        check(alice, aliceCommitment);
    }
}
   "#,
    );

    cmd.args(["test", "--network", "tempo", "--mc", "TempoConfigurableAccountTest"])
        .assert_success()
        .stdout_eq(str![[r#"
...
Ran 3 tests for test/TempoConfigurableAccount.t.sol:TempoConfigurableAccountTest
[PASS] test_upgrade_in_set_up() ([GAS])
[PASS] test_upgrade_in_test() ([GAS])
[PASS] test_upgrade_reverts_to_snapshot() ([GAS])
Suite result: ok. 3 passed; 0 failed; 0 skipped; [ELAPSED]
...
"#]]);
}

// The local Tempo genesis has the zone contracts of the suite's hardfork, and the test contract
// owns the ZoneFactory.
#[forgetest_init]
fn test_tempo_zone_contracts(prj: _, cmd: _) {
    prj.update_config(|config| {
        config.solc = Some(OTHER_SOLC_VERSION.into());
    });
    prj.add_test(
        "TempoZone.t.sol",
        r#"
pragma solidity >=0.8.20;

import {Test} from "forge-std/Test.sol";

interface IZoneFactory {
    struct CreateZoneParams {
        address initialToken;
        bool accessMode;
        bool gatewayMode;
        address[] allowedAccounts;
        address[] zoneGateways;
        address admin;
        address[] sequencers;
        uint8 threshold;
        string rpcUrl;
    }

    function createZone(CreateZoneParams calldata params) external returns (uint32 zoneId, address portal);
}

interface IZonePortal {
    function zoneId() external view returns (uint32);
    function paused() external view returns (bool);
    function isTokenEnabled(address token) external view returns (bool);
    function depositCount() external view returns (uint64);
}

interface ITIP20 {
    function balanceOf(address account) external view returns (uint256);
    function transfer(address to, uint256 amount) external returns (bool);
}

abstract contract TempoZoneBase is Test {
    IZoneFactory constant FACTORY = IZoneFactory(0x5aF2000000000000000000000000000000000000);
    address constant PORTAL_IMPL = 0x5AD1000000000000000000000000000000000000;
    ITIP20 constant PATH_USD = ITIP20(0x20C0000000000000000000000000000000000000);
}

/// forge-config: default.hardfork = "tempo:T15"
contract TempoZoneTest is TempoZoneBase {
    function test_create_zone_and_deposit() public {
        IZoneFactory.CreateZoneParams memory params;
        params.initialToken = address(PATH_USD);
        params.admin = address(this);
        params.sequencers = new address[](1);
        params.sequencers[0] = address(this);
        params.threshold = 1;
        (uint32 zoneId, address portal) = FACTORY.createZone(params);

        assertEq(zoneId, 1);
        assertEq(IZonePortal(portal).zoneId(), zoneId);
        assertFalse(IZonePortal(portal).paused());
        assertTrue(IZonePortal(portal).isTokenEnabled(address(PATH_USD)));

        // A TIP-1094 deposit address of zone 1.
        PATH_USD.transfer(0x00000001fCFCFCfcFCFcFcfCfC01000000000000, 1e6);
        assertEq(IZonePortal(portal).depositCount(), 1);
        assertEq(PATH_USD.balanceOf(portal), 1e6);
    }
}

/// forge-config: default.hardfork = "tempo:T9"
contract TempoBeforeZonesTest is TempoZoneBase {
    function test_no_zone_contracts() public view {
        assertEq(address(FACTORY).code.length, 0);
        assertEq(PORTAL_IMPL.code.length, 0);
    }
}
   "#,
    );

    cmd.args(["test", "-j1", "--network", "tempo", "--mc", "TempoZoneTest|TempoBeforeZonesTest"])
        .assert_success()
        .stdout_eq(str![[r#"
...
Ran 1 test for test/TempoZone.t.sol:TempoBeforeZonesTest
[PASS] test_no_zone_contracts() ([GAS])
Suite result: ok. 1 passed; 0 failed; 0 skipped; [ELAPSED]

Ran 1 test for test/TempoZone.t.sol:TempoZoneTest
[PASS] test_create_zone_and_deposit() ([GAS])
Suite result: ok. 1 passed; 0 failed; 0 skipped; [ELAPSED]
...
"#]]);
}

// A fork that runs at a later hardfork than its chain has the zone contracts of that hardfork, as
// if its next block activated it, and keeps the chain's zones and factory owner.
#[forgetest_init]
async fn test_tempo_fork_zone_contracts(prj: _, cmd: _) {
    let (_api, origin) = anvil::spawn(
        anvil::NodeConfig::test_tempo().with_hardfork(Some(TempoHardfork::T14.into())),
    )
    .await;
    let (_api, before_zones) =
        anvil::spawn(anvil::NodeConfig::test_tempo().with_hardfork(Some(TempoHardfork::T9.into())))
            .await;
    let owner = origin.dev_accounts().next().unwrap();
    let factory = IZoneFactory::new(ZONE_FACTORY_ADDRESS, origin.http_provider());
    let receipt = factory
        .createZone(IZoneFactory::CreateZoneParams {
            initialToken: PATH_USD_ADDRESS,
            accessMode: false,
            gatewayMode: false,
            allowedAccounts: vec![],
            zoneGateways: vec![],
            admin: owner,
            sequencers: vec![owner],
            threshold: 1,
            rpcUrl: String::new(),
        })
        .from(owner)
        .send()
        .await
        .unwrap()
        .get_receipt()
        .await
        .unwrap();
    assert!(receipt.status());
    let zone = factory.zones(1).call().await.unwrap().portal;
    let [t14_portal, t15_portal] = [t14_zone_factory_state(owner), t15_zone_factory_state(owner)]
        .map(|[_factory, portal, ..]| keccak256(portal.code));

    let origin = origin.http_endpoint();
    let source = r#"
pragma solidity >=0.8.20;

import {Test} from "forge-std/Test.sol";

interface IZoneFactory {
    function owner() external view returns (address);
    function nextZoneId() external view returns (uint32);
}

interface IZonePortal {
    function zoneId() external view returns (uint32);
    // Added by the T15 portal.
    function isIdentityEnforced() external view returns (bool);
}

abstract contract TempoZoneForkBase is Test {
    IZoneFactory constant FACTORY = IZoneFactory(0x5aF2000000000000000000000000000000000000);
    address constant PORTAL_IMPL = 0x5AD1000000000000000000000000000000000000;
    bytes32 constant T14_PORTAL = T14_PORTAL_HASH;
    bytes32 constant T15_PORTAL = T15_PORTAL_HASH;
    IZonePortal constant ZONE = IZonePortal(ZONE_ADDRESS);

    function assertFork(bytes32 portal, uint32 nextZoneId) internal view {
        assertEq(PORTAL_IMPL.codehash, portal);
        assertEq(FACTORY.owner(), OWNER_ADDRESS);
        assertEq(FACTORY.nextZoneId(), nextZoneId);
    }
}

contract TempoZoneActiveForkTest is TempoZoneForkBase {
    function setUp() public view {
        assertFork(T14_PORTAL, 2);
    }

    function test_active_hardfork() public {
        assertFork(T14_PORTAL, 2);
        assertEq(ZONE.zoneId(), 1);
        vm.expectRevert();
        ZONE.isIdentityEnforced();
    }

    /// forge-config: default.hardfork = "tempo:T15"
    function test_later_function_hardfork() public view {
        assertFork(T15_PORTAL, 2);
        assertEq(ZONE.zoneId(), 1);
        assertFalse(ZONE.isIdentityEnforced());
    }
}

contract TempoZoneLaterForkTest is TempoZoneForkBase {
    function test_active_fork() public view {
        assertFork(T15_PORTAL, 2);
        assertEq(ZONE.zoneId(), 1);
        assertFalse(ZONE.isIdentityEnforced());
    }

    function test_cheatcode_forks() public {
        vm.selectFork(vm.createFork("ORIGIN_URL"));
        assertFork(T15_PORTAL, 2);
        assertFalse(ZONE.isIdentityEnforced());

        vm.rollFork(uint256(0));
        assertFork(T15_PORTAL, 1);

        vm.createSelectFork("ORIGIN_URL", 1);
        assertFork(T15_PORTAL, 2);
    }

    function test_cheatcode_transaction_forks() public {
        vm.createSelectFork("ORIGIN_URL", CREATE_ZONE_TX);
        assertFork(T15_PORTAL, 1);
        vm.transact(CREATE_ZONE_TX);
        assertFork(T15_PORTAL, 2);
        assertFalse(ZONE.isIdentityEnforced());

        // The first use of this fork is a transaction that runs while it is inactive.
        uint256 inactive = vm.createFork("ORIGIN_URL", CREATE_ZONE_TX);
        vm.transact(inactive, CREATE_ZONE_TX);
        vm.selectFork(inactive);
        assertFork(T15_PORTAL, 2);
        assertFalse(ZONE.isIdentityEnforced());

        vm.selectFork(vm.createFork("ORIGIN_URL"));
        vm.rollFork(CREATE_ZONE_TX);
        assertFork(T15_PORTAL, 1);
    }

    function test_fork_from_before_zones() public {
        vm.createSelectFork("BEFORE_ZONES_URL");
        assertEq(PORTAL_IMPL.codehash, T15_PORTAL);
        assertEq(FACTORY.owner(), INITIAL_OWNER_ADDRESS);
        assertEq(FACTORY.nextZoneId(), 1);
    }
}
   "#;
    let source = [
        ("T14_PORTAL_HASH", t14_portal.to_string()),
        ("T15_PORTAL_HASH", t15_portal.to_string()),
        ("ZONE_ADDRESS", zone.to_string()),
        ("INITIAL_OWNER_ADDRESS", INITIAL_FACTORY_OWNER.to_string()),
        ("OWNER_ADDRESS", owner.to_string()),
        ("CREATE_ZONE_TX", format!("bytes32({})", receipt.transaction_hash)),
        ("ORIGIN_URL", origin.clone()),
        ("BEFORE_ZONES_URL", before_zones.http_endpoint()),
    ]
    .into_iter()
    .fold(source.to_string(), |source, (name, value)| source.replace(name, &value));
    prj.update_config(|config| {
        config.solc = Some(OTHER_SOLC_VERSION.into());
    });
    prj.add_test("TempoZoneFork.t.sol", &source);

    cmd.args(["test", "--fork-url", &origin, "--mc", "TempoZoneActiveForkTest"])
        .assert_success()
        .stdout_eq(str![[r#"
...
Ran 2 tests for test/TempoZoneFork.t.sol:TempoZoneActiveForkTest
[PASS] test_active_hardfork() ([GAS])
[PASS] test_later_function_hardfork() ([GAS])
Suite result: ok. 2 passed; 0 failed; 0 skipped; [ELAPSED]
...
"#]]);

    prj.update_config(|config| {
        config.hardfork = Some(TempoHardfork::T15.into());
    });
    cmd.forge_fuse()
        .args(["test", "--fork-url", &origin, "--mc", "TempoZoneLaterForkTest"])
        .assert_success()
        .stdout_eq(str![[r#"
...
Ran 4 tests for test/TempoZoneFork.t.sol:TempoZoneLaterForkTest
[PASS] test_active_fork() ([GAS])
[PASS] test_cheatcode_forks() ([GAS])
[PASS] test_cheatcode_transaction_forks() ([GAS])
[PASS] test_fork_from_before_zones() ([GAS])
Suite result: ok. 4 passed; 0 failed; 0 skipped; [ELAPSED]
...
"#]]);
}

#[forgetest_init]
async fn tempo_native_value_local_and_fork(prj: _, cmd: _) {
    prj.create_file("foundry.toml", "[profile.default]"); // Remove the template's explicit balance.
    prj.add_test(
        "NativeValue.t.sol",
        r#"import {TestBase} from "forge-std/Base.sol";

contract Jar is TestBase {
    constructor() payable {}
    function restore(uint256 id) external payable { require(vm.revertToState(id)); }
    function destroy(address payable to) external { selfdestruct(to); }
    function pay() external returns (bool, bytes memory) {
        return address(0xABCD).call{value: 1}("");
    }
}

contract NativeValueTest is TestBase {
    function test_tempo() external {
        vm.assertEq(address(this).balance, 0);
        vm.assertEq(msg.sender.balance, 0);
        (bool ok, bytes memory data) = address(0xABCD).call{value: 1}("");
        vm.assertFalse(ok);
        vm.assertEq(data.length, 0);

        Jar jar = new Jar();
        (ok, data) = jar.pay();
        vm.assertFalse(ok);
        vm.assertEq(data.length, 0);

        // Manual state overrides still work and can make a nested payment succeed.
        vm.deal(address(jar), 5);
        (ok,) = jar.pay();
        vm.assertTrue(ok);
        vm.assertEq(address(jar).balance, 4);
        vm.deal(address(jar), 1);
    }

    function deploy() external payable { new Jar{value: 1}(); }
    function test_deal() public { vm.deal(address(this), 1); vm.assertEq(address(this).balance, 1); }
    function test_create() public { test_deal(); this.deploy(); }
    function test_direct() public { this.deploy{value: 1}(); }
    function test_revert_after_expect() external { vm.expectRevert(); test_direct(); revert(); }

    function payThenRevert() external {
        (bool ok,) = address(0xABCD).call{value: 1}("");
        require(ok);
        revert("rollback");
    }
    function test_rollback() public {
        test_deal();
        vm.expectRevert("rollback");
        this.payThenRevert();
    }
    function payAndRestore(Jar jar, uint256 id) external { jar.restore{value: 1}(id); }
    function test_snapshot() external {
        Jar jar = new Jar();
        test_deal();
        uint256 id = vm.snapshotState();
        this.deploy();
        require(vm.revertToState(id));
        this.payAndRestore(jar, id);
        require(address(jar).balance == 0);
    }
    function destroyFunded(address to) internal {
        Jar jar = new Jar();
        vm.deal(address(jar), 1);
        jar.destroy(payable(to == address(0) ? address(jar) : to));
    }
    function test_selfdestruct() external { destroyFunded(address(0xABCD)); }
    function test_selfdestruct_self() external { destroyFunded(address(0)); }
    function test_sibling() external { test_create(); test_rollback(); }
    function test_callcode() external {
        test_deal();
        bool ok;
        assembly { ok := callcode(gas(), 0xabcd, 1, 0, 0, 0, 0) }
        require(ok);
    }
    function test_handled() external {
        (bool ok,) = address(0xABCD).call{value: 1}("");
        require(!ok);
        revert();
    }
    function testFuzz_create(uint256) external { test_create(); }
    function prove_payment() external { test_create(); }

    /// forge-config: default.networks.network = "ethereum"
    function test_ethereum() external {
        vm.assertEq(address(this).balance, type(uint96).max);
        vm.deal(address(this), 1);
        test_direct();
    }

    function test_override() external {
        vm.assertEq(address(this).balance, type(uint96).max);
        vm.assertEq(msg.sender.balance, type(uint96).max);
        vm.deal(address(this), 0);
    }
}
"#,
    );

    let (_api, handle) = anvil::spawn(anvil::NodeConfig::test_tempo()).await;
    for args in [
        ["--network", "tempo", "--no-isolate"],
        ["--fork-url", &handle.http_endpoint(), "--isolate"],
    ] {
        cmd.forge_fuse().args(["test", "--mt", "test_tempo"]).args(args).env("RUST_LOG", "error");
        cmd.assert_success().stderr_eq(str![[r#"
Warning: vm.deal set a native balance. Tempo has no native token, so payments from this balance may succeed only in tests. Use forge-std's deal(token, to, amount) for token payments.

"#]]);

        let strict = [
            "test",
            "--tempo.deny-native-value",
            "--nmt",
            "test_(ethereum|override)|testFuzz|prove_",
        ];
        cmd.forge_fuse().args(strict).args(args).assert_failure().stdout_eq(str![[r#"
...
[FAIL: nonzero native value is not allowed in this test] test_callcode()[..] ([GAS])
[FAIL: nonzero native value is not allowed in this test] test_create()[..] ([GAS])
[PASS] test_deal()[..] ([GAS])
[FAIL: EvmError: Revert (earlier operation with native value failed: [..])] test_direct()[..] ([GAS])
[FAIL: EvmError: Revert (earlier operation with native value failed: [..])] test_handled()[..] ([GAS])
[FAIL: EvmError: Revert] test_revert_after_expect()[..] ([GAS])
[PASS] test_rollback()[..] ([GAS])
[FAIL: nonzero native value is not allowed in this test] test_selfdestruct()[..] ([GAS])
[PASS] test_selfdestruct_self()[..] ([GAS])
[FAIL: nonzero native value is not allowed in this test] test_sibling()[..] ([GAS])
[PASS] test_snapshot()[..] ([GAS])
[FAIL: nonzero native value is not allowed in this test] test_tempo()[..] ([GAS])
...
"#]]);
    }

    prj.create_file("foundry.toml", "[profile.default]\ndeny_tempo_native_value = true");
    let fuzz = ["fuzz", "run", "--network", "tempo", "--mt", "testFuzz_create", "--runs", "1"];
    cmd.forge_fuse().args(fuzz).assert_failure().stdout_eq(str![[r#"
...
[FAIL: nonzero native value is not allowed in this test; counterexample: [..]] testFuzz_create(uint256) [..]
...
"#]]);
    cmd.forge_fuse().args(fuzz).arg("--tempo.deny-native-value=false").assert_success();
    cmd.forge_fuse()
        .args(["test", "--network", "tempo", "--symbolic", "--mt", "prove_payment"])
        .assert_failure()
        .stdout_eq(str![[r#"
...
[FAIL: deny_tempo_native_value (--tempo.deny-native-value) is not supported with symbolic execution] prove_payment()[..]
...
"#]]);

    // The Ethereum pass keeps its own default and does not warn on a nonzero deal.
    cmd.forge_fuse()
        .args(["test", "--network", "tempo", "--mt", "test_ethereum"])
        .arg("--tempo.deny-native-value")
        .assert_success()
        .stderr_eq(str![""]);
    // Supplying the Ethereum default explicitly must override the Tempo default.
    cmd.forge_fuse()
        .args([
            "test",
            "--network",
            "tempo",
            "--mt",
            "test_override",
            "--initial-balance",
            "0xffffffffffffffffffffffff",
        ])
        .assert_success()
        .stderr_eq(str![""]);
}

// Inline config cannot change the native value check, so it fails instead of having no effect.
#[forgetest_init]
fn tempo_native_value_rejects_inline_config(prj: _, cmd: _) {
    prj.add_test(
        "InlineNativeValue.t.sol",
        r#"
contract InlineFunctionTest {
    /// forge-config: default.deny_tempo_native_value = true
    function test_inline() external {}
    function test_plain() external {}
}

/// forge-config: default.deny_tempo_native_value = true
contract InlineSuiteTest {
    function test_suite() external {}
}
"#,
    );

    cmd.args(["test", "-j1", "--network", "tempo"]).assert_failure().stdout_eq(str![[r#"
...
Ran 2 tests for test/InlineNativeValue.t.sol:InlineFunctionTest
[FAIL: deny_tempo_native_value cannot be changed in inline config; set it in foundry.toml or pass --tempo.deny-native-value] test_inline() ([GAS])
[PASS] test_plain() ([GAS])
Suite result: FAILED. 1 passed; 1 failed; 0 skipped; [ELAPSED]

Ran 1 test for test/InlineNativeValue.t.sol:InlineSuiteTest
[FAIL: deny_tempo_native_value cannot be changed in inline config; set it in foundry.toml or pass --tempo.deny-native-value] setUp() ([GAS])
Suite result: FAILED. 0 passed; 1 failed; 0 skipped; [ELAPSED]
...
"#]]);
    cmd.forge_fuse()
        .args(["test", "--network", "tempo", "--tempo.deny-native-value"])
        .assert_success();
}

// A fork switch inside a Tempo transaction keeps the fee token the transaction resolved, so it
// still settles on the selected fork.
#[forgetest_init]
async fn tempo_fork_switch_keeps_resolved_fee_token(prj: _, cmd: _) {
    let (api, handle) = anvil::spawn(anvil::NodeConfig::test().with_tempo()).await;
    api.mine_one().await.unwrap();
    api.mine_one().await.unwrap();
    let endpoint = handle.http_endpoint();
    prj.add_test(
        "TempoForkSwitch.t.sol",
        &format!(
            r#"
import {{Test}} from "forge-std/Test.sol";

contract TempoForkSwitchTest is Test {{
    function test_fork_switches() public {{
        uint256 fork = vm.createFork("{endpoint}", 2);
        vm.createSelectFork("{endpoint}", 1);
        assertEq(block.number, 1);
        vm.selectFork(fork);
        vm.rollFork(1);
        assertEq(block.number, 1);
    }}
}}
"#
        ),
    );

    cmd.args(["test", "--network", "tempo", "--mc", "TempoForkSwitchTest"])
        .assert_success()
        .stdout_eq(str![[r#"
...
Ran 1 test for test/TempoForkSwitch.t.sol:TempoForkSwitchTest
[PASS] test_fork_switches() ([GAS])
Suite result: ok. 1 passed; 0 failed; 0 skipped; [ELAPSED]
...
"#]]);
}

// Regression test for <https://github.com/foundry-rs/foundry/issues/13040>:
// configured evm_version must be preserved after createSelectFork / rollFork.
#[forgetest_init]
fn test_fork_preserves_evm_version(prj: _, cmd: _) {
    let endpoint = rpc::next_http_archive_rpc_url();

    prj.update_config(|config| {
        config.evm_version = EvmVersion::Cancun;
    });

    prj.add_test(
        "ForkEvmVersion.t.sol",
        &r#"
import {Test} from "forge-std/Test.sol";

contract ForkEvmVersionTest is Test {
    function test_evm_version_preserved_after_fork() public {
        assertEq(vm.getEvmVersion(), "cancun", "before fork");
        uint256 forkId = vm.createSelectFork("<rpc>", 21000000);
        assertEq(vm.getEvmVersion(), "cancun", "after createSelectFork");
        vm.rollFork(21000001);
        assertEq(vm.getEvmVersion(), "cancun", "after rollFork");
    }
}
   "#
        .replace("<rpc>", &endpoint),
    );

    cmd.args(["test", "--mc", "ForkEvmVersionTest", "-vvvv"]).assert_success().stdout_eq(str![[
        r#"
...
Ran 1 test for test/ForkEvmVersion.t.sol:ForkEvmVersionTest
[PASS] test_evm_version_preserved_after_fork() ([GAS])
Traces:
  [12097] ForkEvmVersionTest::test_evm_version_preserved_after_fork()
    ├─ [0] VM::getEvmVersion() [staticcall]
    │   └─ ← [Return] "cancun"
    ├─ [0] VM::assertEq("cancun", "cancun", "before fork") [staticcall]
    │   └─ ← [Return]
    ├─ [0] VM::createSelectFork("<rpc url>", 21000000 [2.1e7])
    │   └─ ← [Return] 0
    ├─ [0] VM::getEvmVersion() [staticcall]
    │   └─ ← [Return] "cancun"
    ├─ [0] VM::assertEq("cancun", "cancun", "after createSelectFork") [staticcall]
    │   └─ ← [Return]
    ├─ [0] VM::rollFork(21000001 [2.1e7])
    │   └─ ← [Return]
    ├─ [0] VM::getEvmVersion() [staticcall]
    │   └─ ← [Return] "cancun"
    ├─ [0] VM::assertEq("cancun", "cancun", "after rollFork") [staticcall]
    │   └─ ← [Return]
    └─ ← [Stop]

Suite result: ok. 1 passed; 0 failed; 0 skipped; [ELAPSED]
...
"#
    ]]);
}

// Access lists do not exist before Berlin, so `vm.accessList` must not break isolated calls there.
#[forgetest]
fn test_access_list_before_berlin(prj: _, cmd: _) {
    prj.add_test(
        "AccessListBeforeBerlin.t.sol",
        r#"
interface Vm {
    struct AccessListItem {
        address target;
        bytes32[] storageKeys;
    }

    function accessList(AccessListItem[] calldata access) external;
}

contract Counter {
    uint256 public number;

    function increment() external {
        number++;
    }
}

contract AccessListBeforeBerlinTest {
    Vm constant vm = Vm(address(uint160(uint256(keccak256("hevm cheat code")))));

    function test_access_list_call() public {
        Counter counter = new Counter();
        Vm.AccessListItem[] memory accessList = new Vm.AccessListItem[](1);
        accessList[0] = Vm.AccessListItem(address(counter), new bytes32[](0));
        vm.accessList(accessList);

        counter.increment();
        require(counter.number() == 1, "increment");
    }
}
"#,
    );

    for isolate in [false, true] {
        prj.update_config(|config| {
            config.evm_version = EvmVersion::Istanbul;
            config.isolate = isolate;
        });
        cmd.forge_fuse()
            .args(["test", "--mc", "AccessListBeforeBerlinTest"])
            .assert_success()
            .stdout_eq(str![[r#"
...
Ran 1 test for test/AccessListBeforeBerlin.t.sol:AccessListBeforeBerlinTest
[PASS] test_access_list_call() ([GAS])
Suite result: ok. 1 passed; 0 failed; 0 skipped; [ELAPSED]
...
"#]]);
    }
}

// The reported test gas subtracts the intrinsic gas of the access list
// `vm.accessList` applied to the test transaction, which its execution never pays, but not of one
// only a nested transaction's calls applied.
#[forgetest]
fn test_access_list_stipend(prj: _, cmd: _) {
    prj.add_test(
        "AccessListStipend.t.sol",
        r#"
interface Vm {
    struct AccessListItem {
        address target;
        bytes32[] storageKeys;
    }

    function accessList(AccessListItem[] calldata access) external;
    function executeTransaction(bytes calldata raw) external returns (bytes memory);
}

contract Counter {
    uint256 public number;

    function increment() external {
        number++;
    }
}

contract AccessListStipendTest {
    Vm constant vm = Vm(address(uint160(uint256(keccak256("hevm cheat code")))));

    function test_access_list_stipend() public {
        Counter counter = new Counter();
        Vm.AccessListItem[] memory accessList = new Vm.AccessListItem[](1);
        accessList[0] = Vm.AccessListItem(address(counter), new bytes32[](1));
        vm.accessList(accessList);
        counter.increment();
    }

    function test_nested_transaction_access_list() public {
        Vm.AccessListItem[] memory accessList = new Vm.AccessListItem[](1);
        accessList[0] = Vm.AccessListItem(address(this), new bytes32[](1));
        vm.accessList(accessList);
        // A contract creation whose initcode calls 0x1234.
        vm.executeTransaction(hex"f8598080830186a080808b5f5f5f5f5f6112345af10082f4f5a0a179c1ebd288da19ddfa85cb1771c4ae040734caf301e41b5100b9041c775cfea0084528766ecf99513cb32ab48cfb49b61939187b049917c079700ba4c39e8743");
    }
}
"#,
    );

    for (isolate, gas) in [("--no-isolate", 124392), ("--isolate", 206120)] {
        cmd.forge_fuse()
            .args(["test", "--mc", "AccessListStipendTest", isolate])
            .with_no_redact()
            .assert_success()
            .stdout_eq(format!(
                "...
Ran 2 tests for test/AccessListStipend.t.sol:AccessListStipendTest
[PASS] test_access_list_stipend() (gas: {gas})
[PASS] test_nested_transaction_access_list() (gas: 6201)
...
"
            ));
    }
}

// A frame that `vm.setEvmVersion` moves the running transaction onto reads the shared fork
// database with its own empty-account policy, and the caller gets its policy back on return.
#[forgetest]
async fn fork_set_evm_version_frame_uses_its_empty_account_policy(prj: _, cmd: _) {
    prj.add_test(
        "EmptyAccountPolicy.t.sol",
        r#"
interface Vm {
    function etch(address target, bytes calldata newRuntimeBytecode) external;
    function setEvmVersion(string calldata evm) external;
    function executeTransaction(bytes calldata raw) external returns (bytes memory);
}

contract EmptyAccountPolicyTest {
    Vm constant vm = Vm(address(uint160(uint256(keccak256("hevm cheat code")))));

    function noop() external {}

    // Runs on Prague: a Homestead frame loads the empty account 0x55aa11 as existing.
    function test_frame_policy() public {
        // Homestead runtime returning the gas of a zero-value CALL to 0x55aa11.
        vm.etch(address(0x777777), hex"5a6000600060006000600073000000000000000000000000000000000055aa116103e8f1505a900360005260206000f3");
        vm.setEvmVersion("homestead");
        bool success;
        uint256 used;
        assembly {
            success := call(gas(), 0x777777, 0, 0, 0, 0, 32)
            used := mload(0)
        }
        require(success && used > 0 && used < 25_000, "frame: empty account absent");
    }

    // Runs on Homestead: after a Prague frame or transaction, empty accounts still exist.
    function test_caller_policy() public {
        vm.setEvmVersion("prague");
        for (uint256 i; i < 2; ++i) {
            if (i == 0) this.noop();
            else vm.executeTransaction(hex"f8528080830186a080808460015ff382f4f5a0163754a7df29423d6f8bd4bf6f01698dd1a105fa44d7e97b4b313bd0cfe7da28a02241492692e0f6986a25cb0d03286526b9f6fe9afa7449b8ce382b6a5e058952");
            uint256 used;
            assembly {
                used := gas()
                pop(call(1000, add(0x55aa22, i), 0, 0, 0, 0, 0))
                used := sub(used, gas())
            }
            require(used < 25_000, "caller: empty account absent");
        }
    }
}
"#,
    );

    let (_api, handle) = anvil::spawn(anvil::NodeConfig::test()).await;
    for (evm_version, test) in
        [(EvmVersion::Prague, "test_frame_policy"), (EvmVersion::Homestead, "test_caller_policy")]
    {
        for isolate in [false, true] {
            prj.update_config(|config| {
                config.evm_version = evm_version;
                config.isolate = isolate;
            });
            cmd.forge_fuse()
                .args(["test", "--fork-url", &handle.http_endpoint(), "--mt", test])
                .assert_success()
                .stdout_eq(format!(
                    r#"...
Ran 1 test for test/EmptyAccountPolicy.t.sol:EmptyAccountPolicyTest
[PASS] {test}() ([GAS])
Suite result: ok. 1 passed; 0 failed; 0 skipped; [ELAPSED]
...
"#
                ));
        }
    }
}

#[cfg(feature = "monad")]
#[forgetest]
fn monad_isolated_calls_preserve_execution_gas(prj: _, cmd: _) {
    prj.add_test(
        "MonadGas.t.sol",
        r#"
contract MonadGasChild {
    function noop() external pure {}
    function fail() external pure { revert(); }
}

contract MonadGasTest {
    function test_repeated_calls_and_creates() public {
        uint256 before = gasleft();
        for (uint256 i; i < 3; ++i) {
            MonadGasChild child = new MonadGasChild();
            child.noop();
            try child.fail() { revert("expected revert"); } catch {}
        }
        require(gasleft() > before / 2, "receipt charge consumed parent gas");
    }
}
"#,
    );
    for isolate in [false, true] {
        prj.update_config(|config| config.isolate = isolate);
        cmd.forge_fuse()
            .args(["test", "--network", "monad", "--mc", "MonadGasTest", "--gas-limit", "10000000"])
            .assert_success()
            .stdout_eq(str![[r#"
...
Ran 1 test for test/MonadGas.t.sol:MonadGasTest
[PASS] test_repeated_calls_and_creates() ([GAS])
Suite result: ok. 1 passed; 0 failed; 0 skipped; [ELAPSED]
...
"#]]);
    }
}

#[cfg(feature = "monad")]
#[forgetest_init]
fn monad_storage_warmth_cheatcodes(prj: _, cmd: _) {
    prj.add_test(
        "MonadStorageWarmth.t.sol",
        include_str!("../../fixtures/MonadStorageWarmth.t.sol"),
    );
    for isolate in [false, true] {
        prj.update_config(|config| {
            config.hardfork = Some("monad:MonadTen".parse().unwrap());
            config.isolate = isolate;
        });
        cmd.forge_fuse()
            .args(["test", "--network", "monad", "--mc", "MonadStorageWarmthTest"])
            .assert_success()
            .stdout_eq(str![[r#"
...
Ran 12 tests for test/MonadStorageWarmth.t.sol:MonadStorageWarmthTest
[PASS] test_arbitrary_storage_retains_page_warmth() ([GAS])
[PASS] test_cool_clears_loaded_pages() ([GAS])
[PASS] test_copy_storage_retains_native_page_warmth() ([GAS])
[PASS] test_explicit_slot_warmth_updates_page() ([GAS])
[PASS] test_isolation_resets_native_page_warmth() ([GAS])
[PASS] test_isolation_resets_page_write_charges() ([GAS])
[PASS] test_load_warms_only_its_page() ([GAS])
[PASS] test_snapshot_restores_page_warmth() ([GAS])
[PASS] test_store_preserves_first_write_charge() ([GAS])
[PASS] test_store_seeds_warm_pages() ([GAS])
[PASS] test_store_warmth_reverts_with_frame() ([GAS])
[PASS] test_warmth_preserves_write_and_growth_accounting() ([GAS])
Suite result: ok. 12 passed; 0 failed; 0 skipped; [ELAPSED]
...
"#]]);
    }

    for hardfork in ["monad:MonadNine", "prague"] {
        prj.update_config(|config| config.hardfork = Some(hardfork.parse().unwrap()));
        let network = if hardfork == "prague" { "ethereum" } else { "monad" };
        cmd.forge_fuse()
            .args(["test", "--network", network, "--mc", "StorageSlotWarmthTest"])
            .assert_success()
            .stdout_eq(str![[r#"
...
Ran 1 test for test/MonadStorageWarmth.t.sol:StorageSlotWarmthTest
[PASS] test_store_retains_slot_warmth_before_monad_ten() ([GAS])
Suite result: ok. 1 passed; 0 failed; 0 skipped; [ELAPSED]
...
"#]]);
    }
}

#[forgetest_init]
fn isolated_calls_retain_calldata_floor(prj: _, cmd: _) {
    prj.add_test(
        "IsolatedFloor.t.sol",
        r#"
import {Test} from "forge-std/Test.sol";

contract IsolatedFloorTest is Test {
    address constant TARGET = address(0xBEEF1);

    function setUp() public {
        vm.etch(TARGET, hex"00");
    }

    function test_calldata_floor_with_sufficient_gas() public {
        checkCalldataFloor(100_000);
    }

    function test_calldata_floor_with_tight_gas() public {
        checkCalldataFloor(1_000);
    }

    function checkCalldataFloor(uint256 gasLimit) internal {
        bytes memory data = new bytes(1_000);
        for (uint256 i; i < data.length; ++i) data[i] = 0x01;
        (bool success,) = TARGET.call{gas: gasLimit}(data);
        assertTrue(success);
        assertEq(vm.snapshotGasLastCall("calldataFloor"), 61_000);
    }
}
"#,
    );
    for (network, hardfork) in [
        ("ethereum", "prague"),
        #[cfg(feature = "monad")]
        ("monad", "monad:MonadTen"),
    ] {
        prj.update_config(|config| {
            config.evm_version = EvmVersion::Prague;
            config.hardfork = Some(hardfork.parse().unwrap());
            config.isolate = true;
        });
        cmd.forge_fuse()
            .args(["test", "--network", network, "--mc", "IsolatedFloorTest"])
            .assert_success()
            .stdout_eq(str![[r#"
...
Ran 2 tests for test/IsolatedFloor.t.sol:IsolatedFloorTest
[PASS] test_calldata_floor_with_sufficient_gas() ([GAS])
[PASS] test_calldata_floor_with_tight_gas() ([GAS])
Suite result: ok. 2 passed; 0 failed; 0 skipped; [ELAPSED]
...
"#]]);
    }
}

#[cfg(feature = "monad")]
#[forgetest_init]
async fn monad_storage_warmth_survives_fork_switch(prj: _, cmd: _) {
    let (_api, handle) = anvil::spawn(anvil::NodeConfig::test_monad()).await;
    prj.add_test(
        "MonadStorageWarmth.t.sol",
        include_str!("../../fixtures/MonadStorageWarmth.t.sol"),
    );
    for isolate in [false, true] {
        prj.update_config(|config| {
            config.hardfork = Some("monad:MonadTen".parse().unwrap());
            config.isolate = isolate;
        });
        cmd.forge_fuse().env("MONAD_WARMTH_RPC", handle.http_endpoint());
        cmd.args(["test", "--network", "monad", "--mc", "MonadForkStorageWarmthTest"])
            .assert_success()
            .stdout_eq(str![[r#"
...
Ran 1 test for test/MonadStorageWarmth.t.sol:MonadForkStorageWarmthTest
[PASS] test_fork_switch_retains_persistent_page_warmth() ([GAS])
Suite result: ok. 1 passed; 0 failed; 0 skipped; [ELAPSED]
...
"#]]);
    }
}

// Test transactions enforce Amsterdam's EIP-8037 total gas cap only with `enable_tx_gas_limit`.
#[forgetest]
fn test_amsterdam_tx_total_gas_cap(prj: _, cmd: _) {
    prj.add_test(
        "TxTotalGasCap.t.sol",
        r#"
interface Vm {
    function executeTransaction(bytes calldata rawTx) external returns (bytes memory);
}

contract TxTotalGasCapTest {
    Vm constant vm = Vm(address(uint160(uint256(keccak256("hevm cheat code")))));

    function test_over_tx_total_gas_cap() public view {
        uint256 start = gasleft();
        // Expanding memory to 48 MB costs more than 2^32 - 1 gas.
        assembly {
            mstore(48000000, 1)
        }
        require(start - gasleft() > type(uint32).max, "used too little gas");
    }

    // Signed transactions keep the spec's caps.
    function test_execute_transaction_keeps_tx_total_gas_cap() public {
        // Legacy call to 0xdead with a 2^32 gas limit, signed for chain 31337 by the first anvil key:
        // cast mktx --legacy --chain 31337 --nonce 0 --gas-price 1 --gas-limit 4294967296
        //   --private-key 0xac0974bec39a17e36ba4a6b4d238ff944bacb478cbed5efcae784d7bf4f2ff80
        //   0x000000000000000000000000000000000000dEaD
        try vm.executeTransaction(
            hex"f864800185010000000094000000000000000000000000000000000000dead808082f4f6a046c7ace55fa7045f4c340d19623983d1d82aea7b644707759ce1bab3fe5bba33a073747c4b28bec5df83d8fb254b4914e4bf94270b277bec1990980289b1340812"
        ) {
            revert("executed over the cap");
        } catch (bytes memory reason) {
            require(keccak256(reason) == keccak256(abi.encodeWithSignature(
                "CheatcodeError(string)",
                "vm.executeTransaction: transaction execution failed: transaction validation error: transaction gas limit (4294967296) is greater than the cap (4294967295)"
            )), "wrong error");
        }
    }
}
"#,
    );

    prj.update_config(|config| {
        config.hardfork = Some("amsterdam".parse().unwrap());
        config.gas_limit = (1u64 << 33).into();
    });
    cmd.args(["test", "--mc", "TxTotalGasCapTest"]).assert_success().stdout_eq(str![[r#"
...
Ran 2 tests for test/TxTotalGasCap.t.sol:TxTotalGasCapTest
[PASS] test_execute_transaction_keeps_tx_total_gas_cap() ([GAS])
[PASS] test_over_tx_total_gas_cap() ([GAS])
Suite result: ok. 2 passed; 0 failed; 0 skipped; [ELAPSED]
...
"#]]);

    prj.update_config(|config| config.enable_tx_gas_limit = true);
    cmd.forge_fuse().args(["test", "--mc", "TxTotalGasCapTest"]).assert_failure().stdout_eq(str![[r#"
...
Ran 1 test for test/TxTotalGasCap.t.sol:TxTotalGasCapTest
[FAIL: EVM error; transaction validation error: transaction [GAS_LIMIT] is greater than the cap (4294967295)] setUp() ([GAS])
Suite result: FAILED. 0 passed; 1 failed; 0 skipped; [ELAPSED]
...
"#]]);
}

// Test transactions enforce EIP-7825's gas cap with `enable_tx_gas_limit` on a network whose
// default spec has no cap.
#[forgetest]
fn test_optimism_karst_tx_gas_limit_cap(prj: _, cmd: _) {
    prj.add_test(
        "TxGasLimitCap.t.sol",
        r#"
contract TxGasLimitCapTest {
    function test_pass() public pure {}
}
"#,
    );

    prj.update_config(|config| {
        config.hardfork = Some("optimism:karst".parse().unwrap());
        config.gas_limit = 26_000_000.into();
    });
    cmd.args(["test", "--mc", "TxGasLimitCapTest"]).assert_success().stdout_eq(str![[r#"
...
Ran 1 test for test/TxGasLimitCap.t.sol:TxGasLimitCapTest
[PASS] test_pass() ([GAS])
Suite result: ok. 1 passed; 0 failed; 0 skipped; [ELAPSED]
...
"#]]);

    prj.update_config(|config| config.enable_tx_gas_limit = true);
    cmd.forge_fuse().args(["test", "--mc", "TxGasLimitCapTest"]).assert_failure().stdout_eq(str![[r#"
...
Ran 1 test for test/TxGasLimitCap.t.sol:TxGasLimitCapTest
[FAIL: EVM error; transaction validation error: transaction [GAS_LIMIT] is greater than the cap (16777216)] setUp() ([GAS])
Suite result: FAILED. 0 passed; 1 failed; 0 skipped; [ELAPSED]
...
"#]]);
}
