use super::symbolic_helpers::{
    assert_symbolic, assert_symbolic_engine_witness, assert_symbolic_witness, json_test_result,
    symbolic_contract, symbolic_contract_json, symbolic_test, symbolic_test_json,
};
use alloy_primitives::{U256, address, bytes};
use anvil::{NodeConfig, spawn};
use foundry_test_utils::{forgetest_init, snapbox::IntoData, str, util::OutputExt};

#[forgetest_init]
fn symbolic_create_respects_configured_runtime_code_limit(prj: _, cmd: _) {
    prj.update_config(|config| config.code_size_limit = Some(24_576));
    prj.add_test(
        "SymbolicCreateCodeLimit.t.sol",
        r#"
import "forge-std/Test.sol";
import {VmSafe} from "forge-std/Vm.sol";

contract SymbolicCreateCodeLimit is Test {
    function checkRuntimeCodeLimit() public {
        address created;
        assembly ("memory-safe") {
            mstore(0, shl(208, 0x6160016000f3))
            created := create(0, 0, 6)
        }
        assert(created == address(0));
        assert(created.code.length == 0);
    }

    function checkConfiguredRuntimeCodeLimit() public {
        address created;
        assembly ("memory-safe") {
            mstore(0, shl(208, 0x6160006000f3))
            created := create(0, 0, 6)
        }
        assert(created == address(0));
        assert(created.code.length == 0);
    }

    function checkExpectRevertRuntimeCodeLimit() public {
        vm.expectRevert();
        new OversizedRuntime();

        vm.expectRevert();
        new OversizedRuntime{salt: bytes32(uint256(1))}();
    }

    Deployer deployer = new Deployer();

    function checkDeployCodeRuntimeCodeLimit() public {
        string memory oversized = "SymbolicCreateCodeLimit.t.sol:OversizedRuntime";
        uint64 nonce = vm.getNonce(address(this));
        address predicted = vm.computeCreateAddress(address(this), nonce);
        // Under isolation the create is its own transaction and reverts with no data.
        try vm.deployCode(oversized) returns (address) {
            assert(false);
        } catch (bytes memory err) {
            assert(err.length == 0);
        }
        assert(predicted.code.length == 0);
        assert(vm.getNonce(address(this)) == nonce + 1);

        // From a nested call, the cheatcode reverts with the runtime code.
        (uint256 len, uint64 nonceDelta) = deployer.tryDeployCode(oversized);
        assert(len == 24577);
        assert(nonceDelta == 1);

        // Forge records the cheatcode, not the created address, as the reverter. The constructor
        // ran a frame deeper, so the bubbled cheatcode revert meets the expectation when the test
        // call ends.
        vm.expectRevert(address(vm));
        vm.deployCode(oversized);
    }

    function checkDeployCodeInitcodeLimit() public {
        string memory small = "SymbolicCreateCodeLimit.t.sol:Small";
        uint64 nonce = vm.getNonce(address(this));
        vm.prank(address(0xbeef));
        try vm.deployCode(small, new bytes(49153 - type(Small).creationCode.length)) returns (address) {
            assert(false);
        } catch (bytes memory err) {
            assert(keccak256(err) == keccak256(abi.encodeWithSignature(
                "CheatcodeError(string)", "vm.deployCode: initcode size limit exceeded")));
        }
        // The cheatcode fails before it consumes the prank or increments the nonce.
        assert(deployer.whoami() == address(0xbeef));
        assert(vm.getNonce(address(this)) == nonce);

        address created = vm.deployCode(small, new bytes(49152 - type(Small).creationCode.length));
        assert(created.code.length != 0);

        // The failed cheatcode call is the reverter for an assumption the deploying frame set.
        try deployer.assumeNoRevertDeployCode(small, new bytes(49153 - type(Small).creationCode.length)) {
            assert(false);
        } catch (bytes memory err) {
            assert(keccak256(err) == keccak256("FOUNDRY::ASSUME"));
        }
    }

    function checkCreateInitcodeLimit() public {
        assert(deployer.create(49152) != address(0));
        assert(deployer.create2(49152) != address(0));
        (bool ok, bytes memory data) = address(deployer).call(abi.encodeCall(Deployer.create, (49153)));
        assert(!ok && data.length == 0);
        (ok, data) = address(deployer).call(abi.encodeCall(Deployer.create2, (49153)));
        assert(!ok && data.length == 0);
    }

    function checkNoInitcodeLimitBeforeShanghai() public {
        assert(deployer.create(49153) != address(0));
        assert(deployer.create2(49153) != address(0));
        bytes memory args = new bytes(49153 - type(Small).creationCode.length);
        assert(vm.deployCode("SymbolicCreateCodeLimit.t.sol:Small", args) != address(0));
    }

    function checkSymbolicInitcodeOverLimit(uint256 size) public {
        vm.assume(size <= 49153);
        deployer.create(size);
    }

    function checkSymbolicInitcodeWithinLimit(uint256 size) public {
        vm.assume(size <= 49152);
        deployer.create(size);
    }
}

contract OversizedRuntime {
    constructor() {
        assembly ("memory-safe") {
            return(0, 24577)
        }
    }
}

contract Small {}

contract Deployer {
    Vm constant vm = Vm(address(uint160(uint256(keccak256("hevm cheat code")))));

    function tryDeployCode(string memory what) external returns (uint256 len, uint64 nonceDelta) {
        uint64 nonce = vm.getNonce(address(this));
        try vm.deployCode(what) returns (address) {
            revert("deployed");
        } catch (bytes memory err) {
            len = err.length;
        }
        nonceDelta = vm.getNonce(address(this)) - nonce;
    }

    function create(uint256 size) external returns (address created) {
        assembly ("memory-safe") {
            created := create(0, 0, size)
        }
    }

    function create2(uint256 size) external returns (address created) {
        assembly ("memory-safe") {
            created := create2(0, 0, size, 0)
        }
    }

    function whoami() external view returns (address) {
        return msg.sender;
    }

    function assumeNoRevertDeployCode(string memory what, bytes memory args) external {
        vm.assumeNoRevert(VmSafe.PotentialRevert(address(vm), false, abi.encodeWithSignature(
            "CheatcodeError(string)", "vm.deployCode: initcode size limit exceeded")));
        vm.deployCode(what, args);
    }
}
"#,
    );

    cmd.args(symbolic_test(
        "checkRuntimeCodeLimit|checkExpectRevertRuntimeCodeLimit|checkDeployCodeRuntimeCodeLimit|checkDeployCodeInitcodeLimit|checkCreateInitcodeLimit",
    ))
    .assert_success();

    // A symbolic initcode size that may exceed the limit reports incomplete, also when the
    // calldata bound equals the limit.
    cmd.forge_fuse();
    assert_symbolic(cmd.args([
        "test",
        "--symbolic",
        "--symbolic-max-calldata-bytes",
        "49152",
        "--match-test",
        "checkSymbolicInitcode",
    ]))
    .failure()
    .stdout_eq(str![[r#"
...
Ran 2 tests for test/SymbolicCreateCodeLimit.t.sol:SymbolicCreateCodeLimit
[FAIL: incomplete symbolic execution (Stuck): unsupported symbolic execution feature: symbolic CREATE initcode size beyond the EIP-3860 limit] checkSymbolicInitcodeOverLimit(uint256) ([METRICS])
[PASS] checkSymbolicInitcodeWithinLimit(uint256) ([METRICS])
...
"#]]);

    // Before Shanghai there is no initcode size limit. Without MCOPY, ABI-encoding the
    // `deployCode` args copies them word by word, which needs a larger depth.
    cmd.forge_fuse();
    cmd.args([
        "test",
        "--symbolic",
        "--evm-version",
        "london",
        "--symbolic-max-depth",
        "40000",
        "--match-test",
        "checkNoInitcodeLimitBeforeShanghai",
    ])
    .assert_success();

    prj.update_config(|config| config.code_size_limit = Some(24_575));
    cmd.forge_fuse();
    cmd.args(symbolic_test("checkConfiguredRuntimeCodeLimit")).assert_success();
}

// CREATE and CREATE2 deploy and run helpers, a STATICCALL rejects CREATE, a constructor returning
// a symbolic-length runtime image fails closed at its RETURN instead of installing max-length
// bytecode, and the nonce cheatcodes track and reject nonce changes.
#[forgetest_init]
fn symbolic_create_deploys_helpers_and_tracks_nonces(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicCreate.t.sol",
        r#"
contract CreatedHelper {
    function inc(uint256 x) external pure returns (uint256) {
        return x + 1;
    }
}

contract SymbolicCreate {
    function checkCreate(uint256 x) public {
        CreatedHelper helper = new CreatedHelper();
        assert(helper.inc(x) != 9);
    }
}

contract SymbolicCreate2 {
    function checkCreate2(uint256 x) public {
        CreatedHelper helper = new CreatedHelper{salt: bytes32(uint256(123))}();
        assert(helper.inc(x) != 11);
    }

    function checkCreate2PredictedAddress(bytes32 salt) public {
        CreatedHelper helper = new CreatedHelper{salt: salt}();
        address predicted = address(uint160(uint256(keccak256(abi.encodePacked(
            bytes1(0xff), address(this), salt, keccak256(type(CreatedHelper).creationCode)
        )))));
        assert(address(helper) == predicted);
    }
}
"#,
    );
    prj.add_test(
        "SymbolicStaticCreate.t.sol",
        r#"
contract StaticCreated {}

contract Creator {
    function deploy() external returns (address created) {
        bytes memory code = type(StaticCreated).creationCode;
        assembly {
            created := create(0, add(code, 0x20), mload(code))
        }
    }
}

contract SymbolicStaticCreate {
    Creator creator;

    function setUp() public {
        creator = new Creator();
    }

    function checkStaticCreate() public view {
        (bool ok,) = address(creator).staticcall(abi.encodeWithSelector(Creator.deploy.selector));
        assert(!ok);
    }
}
"#,
    );
    prj.add_test(
        "SymbolicCreateRuntimeLen.t.sol",
        r#"
contract VariableLengthCtor {
    constructor(uint256 len) {
        assembly {
            // Write a STOP byte at memory 0 so the returned data is well-formed,
            // then return `len` bytes — a symbolic-length runtime image.
            mstore8(0, 0x00)
            return(0, len)
        }
    }
}

contract SymbolicCreateRuntimeLen {
    function checkCreateSymbolicRuntimeLen(uint256 len) public {
        new VariableLengthCtor(len);
    }
}
"#,
    );
    prj.add_test(
        "SymbolicNonceCheatcodes.t.sol",
        r#"
import "forge-std/Test.sol";

contract NonceTarget {}

contract NonceFactory {
    constructor() {
        new NonceTarget();
    }
}

contract SymbolicNonceCheatcodes is Test {
    function checkSetNonceCheatcodes(uint256) public {
        address account = address(0x1234);
        assertEq(vm.getNonce(account), 0);

        vm.setNonce(account, 7);
        assertEq(vm.getNonce(account), 7);

        vm.setNonceUnsafe(account, 2);
        assertEq(vm.getNonce(account), 2);
    }

    function setNonce(address account, uint64 nonce) external {
        vm.setNonce(account, nonce);
    }

    // The concrete twin pins the message.
    function checkSetNonceDecrementReverts() public {
        address account = address(0xcafe);
        vm.setNonce(account, 4);
        vm.expectRevert(
            "vm.setNonce: new nonce (3) must be strictly equal to or higher than the account's current nonce (4)"
        );
        this.setNonce(account, 3);
        assertEq(vm.getNonce(account), 4);
    }

    function testSetNonceDecrementReverts() public {
        checkSetNonceDecrementReverts();
    }

    function checkResetNonceCheatcode(uint256) public {
        address account = address(0xbeef);
        vm.setNonce(account, 3);
        vm.resetNonce(account);
        assertEq(vm.getNonce(account), 0);

        NonceTarget target = new NonceTarget();
        vm.setNonce(address(target), 9);
        vm.resetNonce(address(target));
        assertEq(vm.getNonce(address(target)), 1);
    }

    // Like revm, a CREATE in the constructor bumps the new contract's nonce.
    function checkConstructorCreateBumpsNonce(uint256) public {
        assertEq(vm.getNonce(address(new NonceFactory())), 2);
        assertEq(vm.getNonce(vm.deployCode("SymbolicNonceCheatcodes.t.sol:NonceFactory")), 2);
    }
}
"#,
    );
    prj.add_test(
        "SymbolicSetNonceRejectsDecrement.t.sol",
        r#"
import "forge-std/Test.sol";

contract SymbolicSetNonceRejectsDecrement is Test {
    function checkSetNonceRejectsDecrement(uint256) public {
        address account = address(0xcafe);
        vm.setNonce(account, 4);
        vm.setNonce(account, 3);
    }
}
"#,
    );

    let stdout = assert_symbolic_witness(cmd.args(symbolic_contract(
        "^(SymbolicCreate2?|SymbolicStaticCreate|SymbolicCreateRuntimeLen|SymbolicNonceCheatcodes|SymbolicSetNonceRejectsDecrement)$",
    )))
    .failure()
    .stdout_eq(str![[r#"
...
Ran 1 test for test/SymbolicCreate.t.sol:SymbolicCreate
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkCreate(uint256) ([METRICS])
Suite result: FAILED. 0 passed; 1 failed; 0 skipped; [ELAPSED]

Ran 2 tests for test/SymbolicCreate.t.sol:SymbolicCreate2
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkCreate2(uint256) ([METRICS])
[PASS] checkCreate2PredictedAddress(bytes32) ([METRICS])
Suite result: FAILED. 1 passed; 1 failed; 0 skipped; [ELAPSED]

Ran 1 test for test/SymbolicStaticCreate.t.sol:SymbolicStaticCreate
[PASS] checkStaticCreate() ([METRICS])
Suite result: ok. 1 passed; 0 failed; 0 skipped; [ELAPSED]

Ran 1 test for test/SymbolicCreateRuntimeLen.t.sol:SymbolicCreateRuntimeLen
[FAIL: incomplete symbolic execution (Stuck): unsupported symbolic execution feature: symbolic RETURN size] checkCreateSymbolicRuntimeLen(uint256) ([METRICS])
Suite result: FAILED. 0 passed; 1 failed; 0 skipped; [ELAPSED]

Ran 5 tests for test/SymbolicNonceCheatcodes.t.sol:SymbolicNonceCheatcodes
[PASS] checkConstructorCreateBumpsNonce(uint256) ([METRICS])
[PASS] checkResetNonceCheatcode(uint256) ([METRICS])
[PASS] checkSetNonceCheatcodes(uint256) ([METRICS])
[PASS] checkSetNonceDecrementReverts() ([METRICS])
[PASS] testSetNonceDecrementReverts() ([GAS])
Suite result: ok. 5 passed; 0 failed; 0 skipped; [ELAPSED]

Ran 1 test for test/SymbolicSetNonceRejectsDecrement.t.sol:SymbolicSetNonceRejectsDecrement
[FAIL: vm.setNonce: new nonce (3) must be strictly equal to or higher than the account's current nonce (4); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkSetNonceRejectsDecrement(uint256) ([METRICS])
Suite result: FAILED. 0 passed; 1 failed; 0 skipped; [ELAPSED]
...
"#]].unordered())
    .get_output()
    .stdout_lossy();
    for opcode in ["unsupported opcode: 0xf0", "unsupported opcode: 0xf5"] {
        assert!(!stdout.contains(opcode), "{stdout}");
    }
}

#[forgetest_init]
fn symbolic_create_respects_eip3541_runtime_prefix(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicCreateEip3541.t.sol",
        r#"
import "forge-std/Test.sol";
import {VmSafe} from "forge-std/Vm.sol";

contract SymbolicCreateEip3541 is Test {
    function checkRejectedPrefix() public {
        assert(deployCreate(0xef) == address(0));
        assert(deployCreate2(0xef) == address(0));
    }

    function checkRejectedPrefixPreservesWarp() public {
        bytes memory initcode = abi.encodePacked(type(WarpThenReject).creationCode, abi.encode(address(this)));
        address created;
        assembly ("memory-safe") {
            created := create(0, add(initcode, 32), mload(initcode))
        }
        assert(created == address(0));
        assert(block.timestamp == 123);
    }

    function checkRejectedPrefixPreservesMockProgress() public {
        checkMockProgress(address(0x1001), false);
        checkMockProgress(address(0x1002), true);
    }

    function checkRejectedPrefixKeepsConstructorExpectRevertError() public {
        // The constructor's unmet `vm.expectRevert` error is the CREATE's revert data.
        try new ExpectRevertThenReject() {
            assert(false);
        } catch (bytes memory err) {
            assert(keccak256(err) == keccak256(abi.encodeWithSignature(
                "CheatcodeError(string)", "call didn't revert at a lower depth than cheatcode call depth")));
        }
    }

    uint256 marker;

    function mark() external {
        marker = 1;
    }

    function checkDeployCodeRejectedPrefix() public {
        uint64 nonce = vm.getNonce(address(this));
        try vm.deployCode("SymbolicCreateEip3541.t.sol:MarkThenReject", abi.encode(address(this))) returns (address) {
            assert(false);
        } catch (bytes memory err) {
            assert(err.length == 0);
        }
        // The rejected deployment rolls back the constructor but keeps the nonce increment.
        assert(marker == 0);
        assert(vm.getNonce(address(this)) == nonce + 1);

        try new DeployCodeCaller().deployCode("SymbolicCreateEip3541.t.sol:MarkThenReject", abi.encode(address(this))) returns (address) {
            assert(false);
        } catch (bytes memory err) {
            assert(keccak256(err) == keccak256(hex"ef"));
        }
    }

    DeployCodeCaller caller = new DeployCodeCaller();

    function checkDeployCodeRejectedPrefixSettlesExpectRevert() public {
        string memory what = "SymbolicCreateEip3541.t.sol:MarkThenReject";
        // Like a native CREATE, the rejected deployment settles `vm.expectRevert`.
        vm.expectRevert(address(vm));
        assert(vm.deployCode(what, abi.encode(address(this))) == address(1));
        try caller.deployCode(what, abi.encode(address(this))) returns (address) {
            assert(false);
        } catch (bytes memory err) {
            assert(keccak256(err) == keccak256(hex"ef"));
        }
    }

    function checkDeployCodeRejectedPrefixExpectRevertAny() public {
        vm.expectRevert();
        vm.deployCode("SymbolicCreateEip3541.t.sol:MarkThenReject", abi.encode(address(this)));
    }

    function checkDeployCodeRejectedPrefixExpectRevertEmpty() public {
        vm.expectRevert(bytes(""));
        vm.deployCode("SymbolicCreateEip3541.t.sol:MarkThenReject", abi.encode(address(this)));
    }

    function checkDeployCodeRejectedPrefixExpectRevertHaltReason() public {
        // Like Forge, the reason matches the halt that rejected the runtime.
        vm.expectRevert(bytes("EvmError: CreateContractStartingWithEF"));
        address deployed =
            vm.deployCode("SymbolicCreateEip3541.t.sol:MarkThenReject", abi.encode(address(this)));
        assert(deployed == address(1));
    }

    function checkDeployCodeRejectedPrefixExpectRevertInCaller() public {
        // The rejected deployment settles the caller's expectation, so its call returns.
        caller.expectRevertDeployCode("SymbolicCreateEip3541.t.sol:MarkThenReject", abi.encode(address(this)));
    }

    function checkDeployCodeRejectedPrefixExpectRevertSettledInCaller() public {
        // The rejected deployment settles the caller's expectation, so the caller returns.
        caller.expectRevertCatchDeployCode("SymbolicCreateEip3541.t.sol:MarkThenReject", abi.encode(address(this)));
    }

    function checkOverlappingExpectRevertOnDeployCode() public {
        vm.expectRevert(bytes("other"));
        caller.expectRevertDeployCode("SymbolicCreateEip3541.t.sol:MarkThenReject", abi.encode(address(this)));
    }

    function checkAssumeNoRevertMissWithExpectRevert() public {
        // The rejected deployment settles the expectation before the assumption sees a revert.
        vm.assumeNoRevert(VmSafe.PotentialRevert(address(0x1234), false, ""));
        vm.expectRevert();
        vm.deployCode("SymbolicCreateEip3541.t.sol:MarkThenReject", abi.encode(address(this)));
    }

    function checkAssumeNoRevertMissWithExpectRevertInCaller() public {
        caller.assumeMissExpectRevertDeployCode("SymbolicCreateEip3541.t.sol:MarkThenReject", abi.encode(address(this)));
    }

    function checkSymbolicMismatchInCaller(uint256 x) public {
        (bool ok,) = address(caller).call(abi.encodeCall(
            DeployCodeCaller.expectOtherRevertThenRevert,
            ("SymbolicCreateEip3541.t.sol:MarkThenReject", abi.encode(address(this)), x)));
        assert(!ok);
    }

    function checkHaltAfterRejectedDeployCodeInCaller() public {
        // The rejected deployment settles the caller's expectation, so the caller's halt fails it.
        (bool ok,) = address(caller).call(abi.encodeCall(
            DeployCodeCaller.expectRevertCatchDeployCodeThenHalt,
            ("SymbolicCreateEip3541.t.sol:MarkThenReject", abi.encode(address(this)))));
        assert(!ok);
    }

    function checkMismatchedExpectRevertOnDeployCode() public {
        vm.expectRevert(bytes("other"));
        vm.deployCode("SymbolicCreateEip3541.t.sol:MarkThenReject", abi.encode(address(this)));
    }

    function checkDeployCodeRejectedPrefixAssumeNoRevert() public {
        try this.assumeNoRevertDeployCode() {
            assert(false);
        } catch (bytes memory err) {
            assert(keccak256(err) == keccak256("FOUNDRY::ASSUME"));
        }
    }

    function assumeNoRevertDeployCode() external {
        // The failed cheatcode call is the reverter, not the caller that bubbles its revert.
        vm.assumeNoRevert(VmSafe.PotentialRevert(address(vm), false, hex"ef"));
        caller.deployCode("SymbolicCreateEip3541.t.sol:MarkThenReject", abi.encode(address(this)));
    }

    function checkDeployCodeRejectedPrefixAssumeNoRevertInCaller() public {
        try caller.assumeNoRevertDeployCode("SymbolicCreateEip3541.t.sol:MarkThenReject", abi.encode(address(this))) {
            assert(false);
        } catch (bytes memory err) {
            assert(keccak256(err) == keccak256("FOUNDRY::ASSUME"));
        }
    }

    function checkDeployCodeRejectedPrefixExpectRevertMismatchInCaller() public {
        // The caller's expectation fails at the rejected deployment, which the test can catch.
        (bool ok, bytes memory err) = address(caller).call(abi.encodeCall(
            DeployCodeCaller.expectOtherRevertDeployCode,
            ("SymbolicCreateEip3541.t.sol:MarkThenReject", abi.encode(address(this)))));
        assert(!ok);
        assert(keccak256(err) == keccak256(abi.encodeWithSignature(
            "CheatcodeError(string)", "Error != expected error: EvmError: CreateContractStartingWithEF != other")));
    }

    function checkRejectedPrefixExpectedCallsAndRevert() public {
        checkExpectedCallAndRevert(address(0x2001), false);
        checkExpectedCallAndRevert(address(0x2002), true);
    }

    function warp(uint256 timestamp) external {
        vm.warp(timestamp);
    }

    function checkMockProgress(address target, bool useCreate2) internal {
        bytes[] memory returnValues = new bytes[](2);
        returnValues[0] = abi.encode(uint256(1));
        returnValues[1] = abi.encode(uint256(2));
        vm.mockCalls(target, abi.encodeCall(IMockSequenceTarget.value, ()), returnValues);

        bytes memory initcode = abi.encodePacked(type(ConsumeMockThenReject).creationCode, abi.encode(target));
        address created;
        if (useCreate2) {
            assembly ("memory-safe") {
                created := create2(0, add(initcode, 32), mload(initcode), 1)
            }
        } else {
            assembly ("memory-safe") {
                created := create(0, add(initcode, 32), mload(initcode))
            }
        }
        assert(created == address(0));
        assertEq(IMockSequenceTarget(target).value(), 2);
    }

    function checkExpectedCallAndRevert(address target, bool useCreate2) internal {
        bytes memory callData = abi.encodeCall(IMockSequenceTarget.value, ());
        vm.mockCall(target, callData, abi.encode(uint256(1)));
        vm.expectCall(target, callData);
        // Like Forge, a CREATE whose runtime is rejected fails with no data.
        vm.expectRevert(bytes(""));
        if (useCreate2) {
            new ConsumeMockThenReject{salt: bytes32(uint256(2))}(IMockSequenceTarget(target));
        } else {
            new ConsumeMockThenReject(IMockSequenceTarget(target));
        }
    }

    function checkAllowedPrefixBeforeLondon() public {
        address created = deployCreate(0xef);
        address created2 = deployCreate2(0xef);
        assert(created != address(0));
        assert(created2 != address(0));
        assert(created.code.length == 1);
        assert(created2.code.length == 1);
    }

    function checkAllowedPrefixBeforeLondonResetsNonce() public {
        address created = address(new DelegationPrefixRuntime());
        assertEq(created.code.length, 23);
        vm.setNonceUnsafe(created, 5);
        vm.resetNonce(created);
        assertEq(vm.getNonce(created), 1);
    }

    function checkAdjacentPrefixStillAllowed() public {
        address created = deployCreate(0xee);
        address created2 = deployCreate2(0xee);
        assert(created != address(0));
        assert(created2 != address(0));
        assert(created.code.length == 1);
        assert(created2.code.length == 1);
    }

    function deployCreate(uint256 runtimeByte) internal returns (address created) {
        assembly ("memory-safe") {
            mstore(0, shl(176, or(0x600060005360016000f3, shl(64, runtimeByte))))
            created := create(0, 0, 10)
        }
    }

    function deployCreate2(uint256 runtimeByte) internal returns (address created) {
        assembly ("memory-safe") {
            mstore(0, shl(176, or(0x600060005360016000f3, shl(64, runtimeByte))))
            created := create2(0, 0, 10, 123)
        }
    }
}

contract WarpThenReject {
    constructor(SymbolicCreateEip3541 test) {
        test.warp(123);
        assembly ("memory-safe") {
            mstore(0, shl(248, 0xef))
            return(0, 1)
        }
    }
}

contract DelegationPrefixRuntime {
    constructor() {
        assembly ("memory-safe") {
            mstore(0, shl(232, 0xef0100))
            return(0, 23)
        }
    }
}

interface IMockSequenceTarget {
    function value() external returns (uint256);
}

contract ConsumeMockThenReject {
    constructor(IMockSequenceTarget target) {
        require(target.value() == 1);
        assembly ("memory-safe") {
            mstore(0, shl(248, 0xef))
            return(0, 1)
        }
    }
}

contract ExpectRevertThenReject {
    Vm constant vm = Vm(address(uint160(uint256(keccak256("hevm cheat code")))));

    constructor() {
        vm.expectRevert();
        assembly ("memory-safe") {
            mstore8(0, 0xef)
            return(0, 1)
        }
    }
}

contract MarkThenReject {
    constructor(SymbolicCreateEip3541 test) {
        test.mark();
        assembly ("memory-safe") {
            mstore8(0, 0xef)
            return(0, 1)
        }
    }
}

contract DeployCodeCaller {
    Vm constant vm = Vm(address(uint160(uint256(keccak256("hevm cheat code")))));

    function deployCode(string memory what, bytes memory args) external returns (address) {
        return vm.deployCode(what, args);
    }

    function expectRevertDeployCode(string memory what, bytes memory args) external {
        vm.expectRevert(address(vm));
        vm.deployCode(what, args);
    }

    function expectRevertCatchDeployCode(string memory what, bytes memory args) external {
        vm.expectRevert();
        try vm.deployCode(what, args) returns (address) {} catch {}
    }

    function expectRevertCatchDeployCodeThenHalt(string memory what, bytes memory args) external {
        vm.expectRevert();
        try vm.deployCode(what, args) returns (address) {} catch {}
        assembly ("memory-safe") {
            invalid()
        }
    }

    function expectOtherRevertDeployCode(string memory what, bytes memory args) external {
        vm.expectRevert(bytes("other"));
        vm.deployCode(what, args);
    }

    function assumeMissExpectRevertDeployCode(string memory what, bytes memory args) external {
        vm.assumeNoRevert(VmSafe.PotentialRevert(address(0x1234), false, ""));
        vm.expectRevert();
        vm.deployCode(what, args);
    }

    function expectOtherRevertThenRevert(string memory what, bytes memory args, uint256 x) external {
        vm.expectRevert(bytes("other"));
        try vm.deployCode(what, args) returns (address) {} catch {}
        assembly ("memory-safe") {
            mstore(0, x)
            revert(0, 32)
        }
    }

    function assumeNoRevertDeployCode(string memory what, bytes memory args) external {
        vm.assumeNoRevert(VmSafe.PotentialRevert(address(vm), false, hex"ef"));
        vm.deployCode(what, args);
    }
}
"#,
    );

    cmd.args(symbolic_test(
        "checkRejectedPrefix|checkDeployCodeRejectedPrefix|checkAdjacentPrefixStillAllowed",
    ))
    .assert_success();

    cmd.forge_fuse();
    assert_symbolic(cmd.args(symbolic_test("checkMismatchedExpectRevertOnDeployCode|checkOverlappingExpectRevertOnDeployCode|checkSymbolicMismatchInCaller|checkAssumeNoRevertMiss|checkHaltAfterRejectedDeployCodeInCaller")))
    .failure()
    .stdout_eq(str![[r#"
...
[PASS] checkAssumeNoRevertMissWithExpectRevert() ([METRICS])
[PASS] checkAssumeNoRevertMissWithExpectRevertInCaller() ([METRICS])
[PASS] checkHaltAfterRejectedDeployCodeInCaller() ([METRICS])
[FAIL: Error != expected error: EvmError: CreateContractStartingWithEF != other; counterexample: 		[SENDER] [SENDER] calldata=0xe668c5ba args=[]] checkMismatchedExpectRevertOnDeployCode() ([METRICS])
[FAIL: Error != expected error: vm.expectRevert: you must call another function prior to expecting a second revert != other; counterexample: 		[SENDER] [SENDER] calldata=0x67563089 args=[]] checkOverlappingExpectRevertOnDeployCode() ([METRICS])
[PASS] checkSymbolicMismatchInCaller(uint256) ([METRICS])
...
"#]]);

    cmd.forge_fuse();
    cmd.args([
        "test",
        "--symbolic",
        "--evm-version",
        "berlin",
        "--match-test",
        "checkAllowedPrefixBeforeLondon",
    ])
    .assert_success();
}

// CREATE and CREATE2 with symbolic constructor args, initcode offset or size, and salt are modeled.
#[forgetest_init]
fn symbolic_create_accepts_symbolic_operands(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicCreateConstructorArgs.t.sol",
        r#"
contract CreatedStore {
    uint256 public value;

    constructor(uint256 x) {
        value = x;
    }
}

contract SymbolicCreateConstructorArgs {
    function checkCreateConstructorArg(uint256 x) public {
        CreatedStore store = new CreatedStore(x);
        assert(store.value() == x);
    }
}
"#,
    );

    prj.add_test(
        "SymbolicCreateInitcodeOffset.t.sol",
        r#"
import "forge-std/Test.sol";

contract SymbolicCreateInitcodeOffset is Test {
    function checkCreateInitcodeOffset(uint16 offset) public {
        vm.assume(offset == 0x80);

        address created;
        uint256 size;
        assembly {
            mstore(0x80, 0x6001600c60003960016000f30000000000000000000000000000000000000000)
            created := create(0, offset, 13)
            size := extcodesize(created)
        }

        assert(created != address(0));
        assert(size == 1);
    }
}
"#,
    );

    prj.add_test(
        "SymbolicCreateInitcodeSize.t.sol",
        r#"
import "forge-std/Test.sol";

contract SymbolicCreateInitcodeSize is Test {
    function checkCreateInitcodeSize(uint256 size) public {
        vm.assume(size == 0 || size == 13);
        bytes memory code = hex"6001600c60003960016000f300";

        address created;
        assembly {
            created := create(0, add(code, 0x20), size)
        }

        assert(created != address(0));
        assertEq(created.code.length, size == 13 ? 1 : 0);
    }

    function checkCreateInitcodeCodesize(uint256 size, uint16 value) public {
        vm.assume(size >= 8 && size <= 12);
        vm.deal(address(this), value);
        // `codecopy(0, codesize(), callvalue())`, `sstore(0, codesize())`.
        bytes memory code = hex"34385f39385f550000000000";

        address created;
        assembly {
            created := create(value, add(code, 0x20), size)
        }

        assertEq(uint256(vm.load(created, 0)), size);
    }
}
"#,
    );

    prj.add_test(
        "SymbolicCreate2Args.t.sol",
        r#"
contract CreatedImmutable {
    uint256 immutable value;

    constructor(uint256 value_) {
        value = value_;
    }

    function get() external view returns (uint256) {
        return value;
    }
}

contract SymbolicCreate2Args {
    function checkCreate2ConstructorArg(uint256 x) public {
        CreatedImmutable created = new CreatedImmutable{salt: bytes32(uint256(7))}(x);
        assert(created.get() == x);
        assert(address(created).code.length > 0);
    }
}
"#,
    );

    prj.add_test(
        "SymbolicCreate2SelfAddress.t.sol",
        r#"
contract CreatedSelfAddress {
    address public constructorSelf;

    constructor() {
        constructorSelf = address(this);
    }

    function runtimeSelf() external view returns (address) {
        return address(this);
    }
}

contract SymbolicCreate2SelfAddress {
    function checkCreate2SelfAddress(uint256 salt) public {
        CreatedSelfAddress created = new CreatedSelfAddress{salt: bytes32(salt)}();
        assert(created.constructorSelf() == address(created));
        assert(created.runtimeSelf() == address(created));
    }
}
"#,
    );

    let stdout = assert_symbolic(cmd.args(symbolic_test("^(checkCreateConstructorArg|checkCreateInitcodeOffset|checkCreateInitcodeSize|checkCreateInitcodeCodesize|checkCreate2ConstructorArg|checkCreate2SelfAddress)\\(")))
    .success()
    .stdout_eq(str![[r#"
...
Ran 1 test for test/SymbolicCreateConstructorArgs.t.sol:SymbolicCreateConstructorArgs
[PASS] checkCreateConstructorArg(uint256) ([METRICS])
Suite result: ok. 1 passed; 0 failed; 0 skipped; [ELAPSED]

Ran 1 test for test/SymbolicCreate2SelfAddress.t.sol:SymbolicCreate2SelfAddress
[PASS] checkCreate2SelfAddress(uint256) ([METRICS])
Suite result: ok. 1 passed; 0 failed; 0 skipped; [ELAPSED]

Ran 2 tests for test/SymbolicCreateInitcodeSize.t.sol:SymbolicCreateInitcodeSize
[PASS] checkCreateInitcodeCodesize(uint256,uint16) ([METRICS])
[PASS] checkCreateInitcodeSize(uint256) ([METRICS])
Suite result: ok. 2 passed; 0 failed; 0 skipped; [ELAPSED]

Ran 1 test for test/SymbolicCreateInitcodeOffset.t.sol:SymbolicCreateInitcodeOffset
[PASS] checkCreateInitcodeOffset(uint16) ([METRICS])
Suite result: ok. 1 passed; 0 failed; 0 skipped; [ELAPSED]

Ran 1 test for test/SymbolicCreate2Args.t.sol:SymbolicCreate2Args
[PASS] checkCreate2ConstructorArg(uint256) ([METRICS])
Suite result: ok. 1 passed; 0 failed; 0 skipped; [ELAPSED]
...
"#]].unordered())
    .get_output()
    .stdout_lossy();
    for reason in [
        "symbolic CALL target",
        "symbolic CREATE initcode offset",
        "symbolic CREATE initcode size",
        "symbolic CREATE2 initcode",
        "symbolic CREATE2 salt",
        "symbolic bytecode opcode",
        "unsupported symbolic execution feature: symbolic CREATE initcode",
    ] {
        assert!(!stdout.contains(reason), "{stdout}");
    }
}

#[forgetest_init]
fn symbolic_create_size_respects_path_width(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicCreateSize.t.sol",
        r#"
import "forge-std/Test.sol";

contract SymbolicCreateSize is Test {
    function checkCreateSizeRespectsPathWidth(uint256 size) public {
        vm.assume(size <= 2);
        bytes memory code = hex"5b5b";
        address created;
        assembly {
            created := create(0, add(code, 0x20), size)
        }
        assert(created != address(0));
    }
}
"#,
    );

    let stdout = assert_symbolic_engine_witness(cmd.args([
        "test",
        "--symbolic",
        "--symbolic-width",
        "2",
        "--match-test",
        "checkCreateSizeRespectsPathWidth",
    ]))
    .failure()
    .stdout_eq(str![[r#"
...
Ran 1 test for test/SymbolicCreateSize.t.sol:SymbolicCreateSize
[FAIL: incomplete symbolic execution (Stuck): symbolic path limit exceeded (2)] checkCreateSizeRespectsPathWidth(uint256) ([METRICS])
Suite result: FAILED. 0 passed; 1 failed; 0 skipped; [ELAPSED]
...
"#]])
    .get_output()
    .stdout_lossy();
    // Nested CREATE aborts on the third initcode outcome before any top-level path completes.
    assert!(stdout.contains("(paths: 0,"), "{stdout}");

    // With room for all three outcomes, each path is counted once at the top level.
    let stdout = assert_symbolic(cmd.forge_fuse().args([
        "test",
        "--symbolic",
        "--symbolic-width",
        "3",
        "--match-test",
        "checkCreateSizeRespectsPathWidth",
    ]))
    .success()
    .stdout_eq(str![[r#"
...
Ran 1 test for test/SymbolicCreateSize.t.sol:SymbolicCreateSize
[PASS] checkCreateSizeRespectsPathWidth(uint256) ([METRICS])
Suite result: ok. 1 passed; 0 failed; 0 skipped; [ELAPSED]
...
"#]])
    .get_output()
    .stdout_lossy();
    assert!(stdout.contains("(paths: 3,"), "{stdout}");
}

// A CREATE2 address with symbolic constructor arguments or salt hashes its preimage, so equal
// addresses compare their preimages and a deploy collides with an earlier one at the same address.
#[forgetest_init]
fn symbolic_create2_addresses_compare_by_preimage(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicCreate2Preimage.t.sol",
        r#"
import "forge-std/Test.sol";

contract Child {
    uint256 public immutable x;

    constructor(uint256 _x) {
        x = _x;
    }
}

contract Tiny {
    constructor() {
        assembly {
            mstore8(0, 0xfe)
            return(0, 1)
        }
    }
}

contract Factory {
    function make(bytes32 salt) external returns (address created) {
        bytes memory code = type(Tiny).creationCode;
        assembly {
            created := create2(0, add(code, 0x20), mload(code), salt)
        }
    }
}

contract CodeReader {
    function read(address target) external view {
        uint256 size = target.code.length;
        assembly {
            mstore(0, size)
            revert(0, 32)
        }
    }
}

contract SymbolicCreate2Preimage is Test {
    function predictFrom(address deployer, bytes32 salt, bytes32 hash) internal pure returns (address) {
        return address(uint160(uint256(keccak256(abi.encodePacked(bytes1(0xff), deployer, salt, hash)))));
    }

    function predict(bytes32 salt, uint256 x) internal view returns (address) {
        bytes32 hash = keccak256(abi.encodePacked(type(Child).creationCode, abi.encode(x)));
        return address(uint160(uint256(keccak256(abi.encodePacked(bytes1(0xff), address(this), salt, hash)))));
    }

    function deploy(bytes32 salt, uint256 x) internal returns (address created) {
        bytes memory code = abi.encodePacked(type(Child).creationCode, abi.encode(x));
        assembly {
            created := create2(0, add(code, 0x20), mload(code), salt)
        }
    }

    function checkPredicted(bytes32 salt, uint256 x) public {
        assert(address(new Child{salt: salt}(x)) == predict(salt, x));
    }

    function checkDistinctArgs(uint256 x, uint256 y) public {
        if (x == y) return;
        assert(deploy(0, x) != deploy(0, y));
    }

    function checkDistinctSalts(bytes32 s1, bytes32 s2) public {
        if (s1 == s2) return;
        assert(deploy(s1, 1) != deploy(s2, 1));
    }

    function checkSameArgsCollide(uint256 x) public {
        assert(deploy(0, x) != address(0));
        assert(deploy(0, x) == address(0));
    }

    function checkOtherSalt(bytes32 salt) public {
        deploy(0, 1);
        if (salt == 0) return;
        assert(deploy(salt, 1) != address(0));
    }

    function checkArgsCollide(uint256 x, uint256 y) public {
        deploy(0, x);
        assert(deploy(0, y) != address(0));
    }

    function checkSymbolicThenConcrete(uint256 x) public {
        deploy(0, x);
        if (x == 1) return;
        assert(deploy(0, 1) != address(0));
    }

    function checkSymbolicThenConcreteCollides(uint256 x) public {
        deploy(0, x);
        assert(deploy(0, 1) != address(0));
    }

    function checkConcreteThenSymbolic(uint256 x) public {
        deploy(0, 1);
        if (x == 1) return;
        assert(deploy(0, x) != address(0));
    }

    function checkConcreteThenSymbolicCollides(uint256 x) public {
        deploy(0, 1);
        assert(deploy(0, x) != address(0));
    }

    function checkSymbolicSaltThenConcreteCollides(bytes32 salt) public {
        deploy(salt, 1);
        assert(deploy(0, 1) != address(0));
    }

    function checkSaltCollides(bytes32 salt) public {
        deploy(0, 1);
        assert(deploy(salt, 1) != address(0));
    }

    function checkPrecomputed(bytes32 salt) public {
        address precomputed = predict(0, 1);
        assert(deploy(salt, 1) != precomputed);
    }

    function checkComputed(bytes32 salt) public {
        bytes32 hash = keccak256(abi.encodePacked(type(Child).creationCode, abi.encode(uint256(1))));
        address computed = vm.computeCreate2Address(0, hash, address(this));
        assert(deploy(salt, 1) != computed);
    }

    function checkFailedDeployHasCode(bytes32 x, bytes32 y) public {
        address first = deploy(x, 1);
        if (deploy(y, 1) == address(0)) {
            assert(predict(y, 1).code.length == 0 || first == address(0));
        }
    }

    function checkFailedDeployKeepsCode(bytes32 x, bytes32 y) public {
        address first = deploy(x, 1);
        if (deploy(y, 1) == address(0)) {
            assert(predict(y, 1) == first && first.code.length > 0);
        }
    }

    function checkConcreteFailedDeployHasCode(bytes32 x) public {
        deploy(x, 1);
        if (deploy(0, 1) == address(0)) {
            assert(predict(0, 1).code.length == 0);
        }
    }

    function checkRestoredFailedDeployHasCode(bytes32 x) public {
        deploy(x, 1);
        uint256 id = vm.snapshotState();
        if (deploy(0, 1) == address(0)) {
            vm.revertToState(id);
            assert(predict(0, 1).code.length == 0);
        }
    }

    function checkReadInRevertedCallBeforeCollision(bytes32 salt) public {
        CodeReader reader = new CodeReader();
        address target = predict(0, 1);
        deploy(salt, 1);
        (, bytes memory size) = address(reader).staticcall(abi.encodeCall(CodeReader.read, (target)));
        uint256 before = abi.decode(size, (uint256));
        deploy(0, 1);
        if (salt == 0) assert(before != target.code.length);
    }

    function checkSymbolicSize(uint256 n) public {
        uint256 size = 1 + (n & 1);
        address created;
        assembly {
            created := create2(0, mload(0x40), size, 0)
        }
        assert(created != predictFrom(address(this), 0, keccak256(hex"00")));
    }

    function checkSymbolicSizeThenCollides(uint256 n) public {
        uint256 size = 1 + (n & 1);
        address second;
        assembly {
            pop(create2(0, mload(0x40), size, 0))
            second := create2(0, mload(0x40), 2, 0)
        }
        if (n == 1) assert(second != address(0));
    }

    function checkCreateThenSymbolicSize(uint256 n) public {
        new Tiny();
        uint256 size = 1 + (n & 1);
        assembly {
            pop(create2(0, mload(0x40), size, 0))
        }
        assert(size < 3);
    }

    function checkSymbolicSizeThenCreate(uint256 n) public {
        uint256 size = 1 + (n & 1);
        assembly {
            pop(create2(0, mload(0x40), size, 0))
        }
        new Tiny();
        assert(size < 3);
    }

    function checkUnderfundedKeepsCode(uint256 x) public {
        deploy(0, 0);
        bytes memory code = abi.encodePacked(type(Child).creationCode, abi.encode(x));
        assembly {
            pop(create2(not(0), add(code, 0x20), mload(code), 0))
        }
        assert(predict(0, x).code.length == 0);
    }

    function checkSymbolicSizesDiffer(uint256 n, uint256 m) public {
        uint256 first = 1 + (n & 1);
        uint256 second = 1 + (m & 1);
        address created;
        assembly {
            pop(create2(0, mload(0x40), first, 0))
            created := create2(0, mload(0x40), second, 0)
        }
        assert(created == address(0));
    }

    function checkEtchedTarget(uint256 x) public {
        vm.etch(predict(0, 0), hex"01");
        assert(deploy(0, x) != address(0));
    }

    function deployZero(bytes32 salt) internal returns (address created) {
        bytes memory code = hex"00";
        assembly {
            created := create2(0, add(code, 0x20), mload(code), salt)
        }
    }

    // The CREATE2 address of `hex"00"` with salt zero, hard-coded without its preimage.
    function checkEtchedLiteral(bytes32 salt) public {
        vm.etch(0xB6ac711727C87eFBd2a2D758EC270f92344Bf941, hex"01");
        assert(deployZero(salt) != address(0));
    }

    function checkNoncedLiteral(bytes32 salt) public {
        vm.setNonce(0xB6ac711727C87eFBd2a2D758EC270f92344Bf941, 1);
        assert(deployZero(salt) != address(0));
    }

    function checkPrankedLiteral(bytes32 salt) public {
        vm.prank(0xB6ac711727C87eFBd2a2D758EC270f92344Bf941);
        new Tiny();
        assert(deployZero(salt) != address(0));
    }

    function checkMadeAddrCreator(bytes32 salt) public {
        address alice = makeAddr("alice");
        vm.deal(alice, 1);
        vm.prank(alice);
        new Tiny();
        assert(deployZero(salt) != address(0));
    }

    function checkFundedTarget(uint256 x) public {
        vm.deal(predict(0, 0), 7);
        deploy(0, x);
        assert(predict(0, x).balance == 0);
    }

    function checkStoredTarget(uint256 x) public {
        vm.store(predict(0, 0), bytes32(uint256(1)), bytes32(uint256(7)));
        assert(vm.load(deploy(0, x), bytes32(uint256(1))) == 0);
    }

    function checkNoncedTarget(uint256 x) public {
        vm.setNonce(predict(0, 0), 1);
        assert(deploy(0, x) != address(0));
    }

    function checkBalanceReadBeforeCollision(bytes32 salt) public {
        bytes memory code = hex"00";
        address target = predictFrom(address(this), 0, keccak256(code));
        assembly {
            pop(create2(1, add(code, 0x20), mload(code), salt))
        }
        uint256 before = target.balance;
        assembly {
            pop(create2(0, add(code, 0x20), mload(code), 0))
        }
        if (salt == 0) assert(before != target.balance);
    }

    function checkFactoryChild(bytes32 salt) public {
        Factory factory = new Factory{salt: salt}();
        address child = factory.make(bytes32(uint256(1)));
        address predicted = predictFrom(address(this), bytes32(uint256(7)), keccak256(type(Factory).creationCode));
        assert(child != predictFrom(predicted, bytes32(uint256(1)), keccak256(type(Tiny).creationCode)));
    }

    function checkNestedHashes(bytes32 a, bytes32 b) public pure {
        for (uint256 i; i < 24; ++i) {
            a = keccak256(abi.encode(a, a));
            b = keccak256(abi.encode(b, b));
        }
        assert(a != b);
    }

    function wide(bytes32 word) internal pure returns (bytes32) {
        bytes memory copies = new bytes(32 * 24);
        for (uint256 i; i < 24; ++i) {
            assembly {
                mstore(add(add(copies, 0x20), mul(i, 0x20)), word)
            }
        }
        return keccak256(copies);
    }

    function checkWideHashes(bytes32 a, bytes32 b) public pure {
        for (uint256 i; i < 5; ++i) {
            a = wide(a);
            b = wide(b);
        }
        assert(a != b);
    }
}

contract SetUpCreator is Test {
    address internal creator;

    function checkCreate2(bytes32 salt) public {
        vm.prank(creator);
        new Tiny();
        bytes memory code = hex"00";
        address created;
        assembly {
            created := create2(0, add(code, 0x20), mload(code), salt)
        }
        assert(created != address(0));
    }
}

contract MadeAddrSetUpCreate2 is SetUpCreator {
    function setUp() public {
        creator = makeAddr("alice");
    }
}

contract RememberedKeysSetUpCreate2 is SetUpCreator {
    function setUp() public {
        string memory mnemonic = "test test test test test test test test test test test junk";
        creator = vm.rememberKeys(mnemonic, "m/44'/60'/0'/0/", 1)[0];
    }
}

contract Deployer {
    function create() external returns (address) {
        return address(new Tiny());
    }
}

contract SetUpDeployer {
    Deployer deployer;

    function setUp() public {
        deployer = new Deployer();
    }

    function checkOtherDeployer(bytes32 salt) public {
        Deployer other = new Deployer{salt: salt}();
        assert(address(other) != address(deployer));
        address created = other.create();
        assert(created != address(deployer));
        assert(created != address(this));
        assert(created != deployer.create());
    }
}

contract SetUpDeployCollision is Test {
    function deploy(bytes32 salt, uint256 x) internal returns (address created) {
        bytes memory code = abi.encodePacked(type(Child).creationCode, abi.encode(x));
        assembly {
            created := create2(0, add(code, 0x20), mload(code), salt)
        }
    }

    function setUp() public {
        deploy(0, 1);
    }

    function checkSaltCollides(bytes32 salt) public {
        assert(deploy(salt, 1) != address(0));
    }

    function checkOtherSalt(bytes32 salt) public {
        if (salt == 0) return;
        assert(deploy(salt, 1) != address(0));
    }

    function checkArgsCollide(uint256 x) public {
        assert(deploy(0, x) != address(0));
    }

    /// forge-config: default.symbolic.use_fuzz_corpus = true
    function testInlineSaltCollides(bytes32 salt) public {
        assert(deploy(salt, 1) != address(0));
    }
}

contract BeforeTestSetupDeploy {
    function deploy(bytes32 salt) public returns (address created) {
        bytes memory code = hex"00";
        assembly {
            created := create2(0, add(code, 0x20), mload(code), salt)
        }
    }

    function beforeTestSetup(bytes4 testSelector) public view returns (bytes[] memory calls) {
        if (testSelector == this.checkHookedCollides.selector) {
            calls = new bytes[](1);
            calls[0] = abi.encodeCall(this.deploy, (bytes32(0)));
        }
    }

    function checkHookedCollides(bytes32 salt) public {
        assert(deploy(salt) != address(0));
    }

    function checkUnhooked(bytes32 salt) public {
        assert(deploy(salt) != address(0));
    }
}
"#,
    );

    // Addresses that setUp derives from keys hash their public keys, so a CREATE2 address with a
    // symbolic salt is distinct from them.
    assert_symbolic_witness(cmd.args(symbolic_contract("SetUpCreate2"))).success().stdout_eq(str![
        [r#"
...
[PASS] checkCreate2(bytes32) ([METRICS])
...
[PASS] checkCreate2(bytes32) ([METRICS])
...
"#]
    ]);

    // A contract that setUp created with CREATE compares by its creator and nonce.
    cmd.forge_fuse();
    assert_symbolic_witness(cmd.args(symbolic_contract("SetUpDeployer"))).success().stdout_eq(
        str![[r#"
...
[PASS] checkOtherDeployer(bytes32) ([METRICS])
...
"#]],
    );

    // A CREATE2 that may land on an account `setUp` created with CREATE2 collides with it, through
    // the salt or constructor arguments.
    cmd.forge_fuse();
    assert_symbolic_witness(cmd.args(symbolic_contract("SetUpDeployCollision")))
        .failure()
        .stdout_eq(str![[r#"
...
[FAIL: panic: assertion failed (0x01); counterexample: [..]] checkArgsCollide(uint256) ([METRICS])
[PASS] checkOtherSalt(bytes32) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: [..]] checkSaltCollides(bytes32) ([METRICS])
...
"#]]);

    // So does a fuzz test that only its own inline config runs symbolically.
    cmd.forge_fuse();
    assert_symbolic_witness(cmd.args([
        "test",
        "--match-contract",
        "SetUpDeployCollision",
        "--match-test",
        "testInline",
    ]))
    .failure()
    .stdout_eq(str![[r#"
...
[FAIL: panic: assertion failed (0x01); counterexample: [..]] testInlineSaltCollides(bytes32) ([METRICS])
...
"#]]);

    // A `beforeTestSetup` deployment collides only in the test it was made for.
    cmd.forge_fuse();
    assert_symbolic_witness(cmd.args(symbolic_contract("BeforeTestSetupDeploy")))
    .failure()
    .stdout_eq(str![[r#"
...
[FAIL: panic: assertion failed (0x01); counterexample: [..]] checkHookedCollides(bytes32) ([METRICS])
[PASS] checkUnhooked(bytes32) ([METRICS])
...
"#]]);

    cmd.forge_fuse();
    assert_symbolic_witness(cmd.args(symbolic_contract("SymbolicCreate2Preimage")))
        .failure()
        .stdout_eq(str![[r#"
...
Ran 37 tests for test/SymbolicCreate2Preimage.t.sol:SymbolicCreate2Preimage
[FAIL: panic: assertion failed (0x01); counterexample: [..]] checkArgsCollide(uint256,uint256) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: [..]] checkBalanceReadBeforeCollision(bytes32) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: [..]] checkComputed(bytes32) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: [..]] checkConcreteFailedDeployHasCode(bytes32) ([METRICS])
[PASS] checkConcreteThenSymbolic(uint256) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: [..]] checkConcreteThenSymbolicCollides(uint256) ([METRICS])
[PASS] checkCreateThenSymbolicSize(uint256) ([METRICS])
[PASS] checkDistinctArgs(uint256,uint256) ([METRICS])
[PASS] checkDistinctSalts(bytes32,bytes32) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: [..]] checkEtchedLiteral(bytes32) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: [..]] checkEtchedTarget(uint256) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: [..]] checkFactoryChild(bytes32) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: [..]] checkFailedDeployHasCode(bytes32,bytes32) ([METRICS])
[PASS] checkFailedDeployKeepsCode(bytes32,bytes32) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: [..]] checkFundedTarget(uint256) ([METRICS])
[PASS] checkMadeAddrCreator(bytes32) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: [..]] checkNestedHashes(bytes32,bytes32) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: [..]] checkNoncedLiteral(bytes32) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: [..]] checkNoncedTarget(uint256) ([METRICS])
[PASS] checkOtherSalt(bytes32) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: [..]] checkPrankedLiteral(bytes32) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: [..]] checkPrecomputed(bytes32) ([METRICS])
[PASS] checkPredicted(bytes32,uint256) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: [..]] checkReadInRevertedCallBeforeCollision(bytes32) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: [..]] checkRestoredFailedDeployHasCode(bytes32) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: [..]] checkSaltCollides(bytes32) ([METRICS])
[PASS] checkSameArgsCollide(uint256) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: [..]] checkStoredTarget(uint256) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: [..]] checkSymbolicSaltThenConcreteCollides(bytes32) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: [..]] checkSymbolicSize(uint256) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: [..]] checkSymbolicSizeThenCollides(uint256) ([METRICS])
[PASS] checkSymbolicSizeThenCreate(uint256) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: [..]] checkSymbolicSizesDiffer(uint256,uint256) ([METRICS])
[PASS] checkSymbolicThenConcrete(uint256) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: [..]] checkSymbolicThenConcreteCollides(uint256) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: [..]] checkUnderfundedKeepsCode(uint256) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: [..]] checkWideHashes(bytes32,bytes32) ([METRICS])
Suite result: FAILED. 11 passed; 26 failed; 0 skipped; [ELAPSED]
...
"#]]);
}

// Forge installs a few accounts itself, such as the one of its cheatcodes. A CREATE2 address with a
// symbolic salt compares with theirs by preimage too, so its account is new. The sources must not
// name the preimages, since the run also knows the hashes of literals.
#[forgetest_init]
fn symbolic_create2_address_is_no_account_of_forge(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicForgeAccounts.t.sol",
        r#"
import "forge-std/Test.sol";

contract Account {
    address public immutable owner;

    constructor(address owner_) {
        owner = owner_;
    }
}

contract AccountFactory {
    function createAccount(address owner, uint256 salt) external returns (Account) {
        address account = getAddress(owner, salt);
        if (account.code.length > 0) return Account(account);
        return new Account{salt: bytes32(salt)}(owner);
    }

    function getAddress(address owner, uint256 salt) public view returns (address) {
        bytes32 codeHash = keccak256(abi.encodePacked(type(Account).creationCode, abi.encode(owner)));
        return address(
            uint160(uint256(keccak256(abi.encodePacked(bytes1(0xff), address(this), salt, codeHash))))
        );
    }
}

contract SymbolicForgeAccounts is Test {
    AccountFactory factory;

    function setUp() public {
        factory = new AccountFactory();
    }

    function checkOwner(address owner, uint256 salt) public {
        assert(factory.createAccount(owner, salt).owner() == owner);
    }

    function checkOwnerIsNotZero(address owner, uint256 salt) public {
        assert(factory.createAccount(owner, salt).owner() != address(0));
    }

    function checkIsNew(address owner, uint256 salt) public view {
        address account = factory.getAddress(owner, salt);
        assert(account.code.length == 0 && account.balance == 0 && vm.getNonce(account) == 0);
    }

    // Two of these accounts have an address of CREATE.
    function checkCreated(address creator) public view {
        vm.assume(creator != 0x3462413Af4609098e1E27A490f554f260213D685);
        vm.assume(creator != 0x3fAB184622Dc19b6109349B94811493BF2a45362);
        assert(vm.computeCreateAddress(creator, 0).code.length == 0);
    }
}
"#,
    );

    assert_symbolic_witness(cmd.args(symbolic_contract("SymbolicForgeAccounts")))
        .failure()
        .stdout_eq(str![[r#"
...
Ran 4 tests for test/SymbolicForgeAccounts.t.sol:SymbolicForgeAccounts
[PASS] checkCreated(address) ([METRICS])
[PASS] checkIsNew(address,uint256) ([METRICS])
[PASS] checkOwner(address,uint256) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkOwnerIsNotZero(address,uint256) ([METRICS])
Suite result: FAILED. 3 passed; 1 failed; 0 skipped; [ELAPSED]
...
"#]]);
}

// A CREATE2 in the test contract's constructor or `setUp` records its preimage, so a later CREATE2
// with symbolic inputs collides with it exactly when the salts and initcode match.
#[forgetest_init]
fn symbolic_create2_collides_with_setup_deployments(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicCreate2SetUp.t.sol",
        r#"
contract Child {
    uint256 public immutable x;

    constructor(uint256 _x) {
        x = _x;
    }
}

contract SymbolicCreate2SetUp {
    Child constructed = new Child{salt: bytes32(uint256(5))}(1);

    function deploy(bytes32 salt, uint256 x) internal returns (address created) {
        bytes memory code = abi.encodePacked(type(Child).creationCode, abi.encode(x));
        assembly {
            created := create2(0, add(code, 0x20), mload(code), salt)
        }
    }

    function deployNew(bytes32 salt) external returns (address) {
        return address(new Child{salt: salt}(1));
    }

    function setUp() public {
        deploy(0, 1);
        assembly {
            pop(create2(0, mload(0x40), 1, 0))
        }
    }

    function checkOtherSalt(bytes32 salt) public {
        if (salt == 0 || salt == bytes32(uint256(5))) return;
        assert(deploy(salt, 1) != address(0));
    }

    function checkOtherArg(uint256 x) public {
        if (x == 1) return;
        assert(deploy(0, x) != address(0));
    }

    function checkSaltCollides(bytes32 salt) public {
        assert(deploy(salt, 1) != address(0));
    }

    function checkConstructorSaltCollides(bytes32 salt) public {
        if (salt == 0) return;
        assert(deploy(salt, 1) != address(0));
    }

    function checkArgCollides(uint256 x) public {
        assert(deploy(0, x) != address(0));
    }

    function checkSymbolicSizeSpendsValue(uint256 n) public {
        uint256 size = 1 + (n & 1);
        uint256 before = address(this).balance;
        assembly {
            pop(create2(1, mload(0x40), size, 0))
        }
        assert(address(this).balance == before - 1);
    }

    function checkNewCollides(bytes32 salt) public {
        try this.deployNew(salt) {} catch {
            assert(false);
        }
    }

    function testFuzzSaltCollides(bytes32 salt) public {
        assert(deploy(salt, 1) != address(0));
    }

    /// forge-config: default.symbolic.use_fuzz_corpus = true
    function testInlineSaltCollides(bytes32 salt) public {
        assert(deploy(salt, 1) != address(0));
    }
}

contract SymbolicCreate2Hook {
    function deploy(bytes32 salt) public returns (address created) {
        bytes memory code = hex"00";
        assembly {
            created := create2(0, add(code, 0x20), mload(code), salt)
        }
    }

    function beforeTestSetup(bytes4 testSelector) public view returns (bytes[] memory calls) {
        if (testSelector == this.checkHookedCollides.selector) {
            calls = new bytes[](1);
            calls[0] = abi.encodeCall(this.deploy, (bytes32(0)));
        }
    }

    function checkHookedCollides(bytes32 salt) public {
        assert(deploy(salt) != address(0));
    }

    function checkUnhooked(bytes32 salt) public {
        assert(deploy(salt) != address(0));
    }
}
"#,
    );

    assert_symbolic_witness(cmd.args([
        "test",
        "--symbolic",
        "--match-contract",
        "SymbolicCreate2SetUp",
        "--match-test",
        "check",
    ]))
    .failure()
    .stdout_eq(str![[r#"
...
Ran 7 tests for test/SymbolicCreate2SetUp.t.sol:SymbolicCreate2SetUp
[FAIL: panic: assertion failed (0x01); counterexample: [..]] checkArgCollides(uint256) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: [..]] checkConstructorSaltCollides(bytes32) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: [..]] checkNewCollides(bytes32) ([METRICS])
[PASS] checkOtherArg(uint256) ([METRICS])
[PASS] checkOtherSalt(bytes32) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: [..]] checkSaltCollides(bytes32) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: [..]] checkSymbolicSizeSpendsValue(uint256) ([METRICS])
Suite result: FAILED. 2 passed; 5 failed; 0 skipped; [ELAPSED]
...
"#]]);

    // Fuzz tests that run symbolically see the setup deployments too.
    assert_symbolic_witness(cmd.forge_fuse().args([
        "test",
        "--symbolic-use-fuzz-corpus",
        "--match-contract",
        "SymbolicCreate2SetUp",
        "--match-test",
        "testFuzz",
    ]))
    .failure()
    .stdout_eq(str![[r#"
...
[FAIL: panic: assertion failed (0x01); counterexample: [..]] testFuzzSaltCollides(bytes32) ([METRICS])
...
"#]]);

    // So do fuzz tests that only their own inline config runs symbolically.
    assert_symbolic_witness(cmd.forge_fuse().args([
        "test",
        "--match-contract",
        "SymbolicCreate2SetUp",
        "--match-test",
        "testInline",
    ]))
    .failure()
    .stdout_eq(str![[r#"
...
[FAIL: panic: assertion failed (0x01); counterexample: [..]] testInlineSaltCollides(bytes32) ([METRICS])
...
"#]]);

    // A `beforeTestSetup` deployment collides only in the test it was made for.
    assert_symbolic_witness(cmd.forge_fuse().args(symbolic_contract("SymbolicCreate2Hook")))
    .failure()
    .stdout_eq(str![[r#"
...
Ran 2 tests for test/SymbolicCreate2SetUp.t.sol:SymbolicCreate2Hook
[FAIL: panic: assertion failed (0x01); counterexample: [..]] checkHookedCollides(bytes32) ([METRICS])
[PASS] checkUnhooked(bytes32) ([METRICS])
...
"#]]);
}

// A hash comparison inside a constructor argument can decide whether a CREATE2 collides.
#[forgetest_init]
fn symbolic_create2_setup_collision_with_hash_derived_argument(prj: _, cmd: _) {
    prj.add_test(
        "Mask.t.sol",
        r#"
contract ChildWithMask {
    constructor(uint256) {}
}

contract MaskTest {
    function setUp() public {
        new ChildWithMask{salt: 0}(type(uint256).max);
    }

    function checkMask(uint256 x, address expected) public {
        bool matchFound = address(uint160(uint256(keccak256(abi.encode(x))))) == expected;
        uint256 mask;
        assembly { mask := sub(0, matchFound) }
        try new ChildWithMask{salt: 0}(mask) {} catch { assert(false); }
    }
}
"#,
    );

    // When the addresses match, the mask is all ones and the deployment collides with setup.
    assert_symbolic_witness(cmd.args(symbolic_test("checkMask"))).failure().stdout_eq(str![[r#"
...
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkMask(uint256,address) ([METRICS])
...
"#]]);
}

// A contract created with a symbolic salt keeps its account once the path fixes the salt, so
// cheatcodes and pranks that take its address still reach it. So do those that take another address
// that may name it.
#[forgetest_init]
fn symbolic_contract_with_symbolic_salt_keeps_its_account(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicSaltedWallet.t.sol",
        r#"
import "forge-std/Test.sol";

contract Wallet {
    uint256 public limit = 7;

    constructor() payable {}

    receive() external payable {}
}

contract Bank {
    mapping(address => uint256) public balanceOf;

    function deposit() external payable {
        balanceOf[msg.sender] += msg.value;
    }

    function close(address payable to) external {
        selfdestruct(to);
    }
}

contract SymbolicSaltedWallet is Test {
    Bank bank;

    function setUp() public {
        bank = new Bank();
    }

    function deploy(uint256 salt) internal returns (address) {
        return address(new Wallet{salt: bytes32(salt), value: 5}());
    }

    function predict(uint256 salt) internal view returns (address) {
        return vm.computeCreate2Address(
            bytes32(salt), keccak256(type(Wallet).creationCode), address(this)
        );
    }

    // Each of these fails for the salt 1, which the path fixes after the creation.
    function checkDeal(uint256 salt) public {
        address wallet = deploy(salt);
        vm.assume(salt == 1);
        vm.deal(wallet, 9);
        assert(wallet.balance == 5);
    }

    function checkDealTwice(uint256 salt) public {
        address wallet = deploy(salt);
        vm.deal(wallet, 8);
        vm.assume(salt == 1);
        vm.deal(wallet, 9);
        assert(wallet.balance == 8);
    }

    function checkEtch(uint256 salt) public {
        address wallet = deploy(salt);
        vm.assume(salt == 1);
        vm.etch(wallet, hex"00");
        assert(wallet.code.length != 1);
    }

    function checkLoad(uint256 salt) public {
        address wallet = deploy(salt);
        vm.assume(salt == 1);
        assert(vm.load(wallet, 0) == 0);
    }

    function checkNonce(uint256 salt) public {
        address wallet = deploy(salt);
        vm.assume(salt == 1);
        assert(vm.getNonce(wallet) == 0);
    }

    function checkPrankedCreate(uint256 salt) public {
        address wallet = deploy(salt);
        vm.assume(salt == 1);
        vm.prank(wallet);
        new Bank();
        assert(vm.getNonce(wallet) == 1);
    }

    function checkPrankedPayment(uint256 salt) public {
        address wallet = deploy(salt);
        vm.assume(salt == 1);
        vm.prank(wallet);
        bank.deposit{value: 2}();
        assert(wallet.balance == 5);
    }

    function checkSelfdestruct(uint256 salt) public {
        address wallet = deploy(salt);
        vm.assume(salt == 1);
        bank.deposit{value: 2}();
        bank.close(payable(wallet));
        assert(wallet.balance == 5);
    }

    function checkStore(uint256 salt) public {
        address wallet = deploy(salt);
        vm.assume(salt == 1);
        vm.store(wallet, 0, bytes32(uint256(9)));
        assert(Wallet(payable(wallet)).limit() == 7);
    }

    function checkDealReadsBack(uint256 salt) public {
        address wallet = deploy(salt);
        vm.assume(salt == 1);
        vm.deal(wallet, 9);
        assert(wallet.balance == 9);
    }

    // Each of these fails if both salts are the same.
    function checkDealToPredicted(uint256 salt, uint256 other) public {
        address wallet = deploy(salt);
        vm.deal(predict(other), 9);
        assert(wallet.balance == 5);
    }

    function checkPrankOfPredicted(uint256 salt, uint256 other) public {
        address wallet = deploy(salt);
        vm.prank(predict(other));
        (bool success,) = address(bank).call{value: 1}(abi.encodeCall(Bank.deposit, ()));
        assert(!success || wallet.balance == 5);
    }

    function checkStoreToPredicted(uint256 salt, uint256 other) public {
        address wallet = deploy(salt);
        vm.store(predict(other), 0, bytes32(uint256(9)));
        assert(Wallet(payable(wallet)).limit() == 7);
    }

    function checkDealReachesOnlyPredicted(uint256 salt, uint256 other) public {
        address wallet = deploy(salt);
        vm.deal(predict(other), 9);
        assert(wallet.balance == (salt == other ? 9 : 5));
    }

    // Must not pass: the user may be the wallet.
    function checkDealToUser(address user, uint256 salt) public {
        address wallet = deploy(salt);
        vm.deal(user, 9);
        assert(wallet.balance == 5);
    }

    function checkDealToOtherUser(address user, uint256 salt) public {
        address wallet = deploy(salt);
        vm.assume(user != wallet);
        vm.deal(user, 9);
        assert(wallet.balance == 5);
    }

    // Each of these fails for every salt.
    function checkEtchFree(uint256 salt) public {
        address wallet = deploy(salt);
        vm.etch(wallet, hex"00");
        assert(wallet.code.length != 1);
    }

    function checkPrankedCreateFree(uint256 salt) public {
        address wallet = deploy(salt);
        vm.prank(wallet);
        address created = address(new Bank());
        assert(created != vm.computeCreateAddress(wallet, 1));
    }

    function checkPrankedPaymentFree(uint256 salt) public {
        address wallet = deploy(salt);
        vm.prank(wallet);
        bank.deposit{value: 2}();
        assert(wallet.balance == 5);
    }
}
"#,
    );

    assert_symbolic(cmd.args(symbolic_contract("SymbolicSaltedWallet"))).failure().stdout_eq(str![
        [r#"
...
Ran 19 tests for test/SymbolicSaltedWallet.t.sol:SymbolicSaltedWallet
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] calldata=[..] args=[1]] checkDeal(uint256) ([METRICS])
[PASS] checkDealReachesOnlyPredicted(uint256,uint256) ([METRICS])
[PASS] checkDealReadsBack(uint256) ([METRICS])
[PASS] checkDealToOtherUser(address,uint256) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] calldata=[..] args=[..]] checkDealToPredicted(uint256,uint256) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] calldata=[..] args=[..]] checkDealToUser(address,uint256) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] calldata=[..] args=[1]] checkDealTwice(uint256) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] calldata=[..] args=[1]] checkEtch(uint256) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] calldata=[..] args=[..]] checkEtchFree(uint256) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] calldata=[..] args=[1]] checkLoad(uint256) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] calldata=[..] args=[1]] checkNonce(uint256) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] calldata=[..] args=[..]] checkPrankOfPredicted(uint256,uint256) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] calldata=[..] args=[1]] checkPrankedCreate(uint256) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] calldata=[..] args=[..]] checkPrankedCreateFree(uint256) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] calldata=[..] args=[1]] checkPrankedPayment(uint256) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] calldata=[..] args=[..]] checkPrankedPaymentFree(uint256) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] calldata=[..] args=[1]] checkSelfdestruct(uint256) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] calldata=[..] args=[1]] checkStore(uint256) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] calldata=[..] args=[..]] checkStoreToPredicted(uint256,uint256) ([METRICS])
Suite result: FAILED. 3 passed; 16 failed; 0 skipped; [ELAPSED]
...
"#]
    ]);
}

// A contract created with a symbolic salt is also the account at the address that `setUp` predicted
// for one of the salts. Reads, calls, pranks, and cheatcodes that take this constant address reach
// the contract, and only for that salt.
#[forgetest_init]
fn symbolic_contract_with_symbolic_salt_is_at_predicted_address(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicPredictedWallet.t.sol",
        r#"
import "forge-std/Test.sol";

contract Wallet {
    uint256 public limit = 7;

    constructor() payable {}

    receive() external payable {}
}

contract Bank {
    constructor() payable {}

    function deposit() external payable {}

    function close(address payable to) external {
        selfdestruct(to);
    }
}

contract SymbolicPredictedWallet is Test {
    Bank bank;
    address predicted;

    function setUp() public {
        bank = new Bank{value: 3}();
        predicted = predict(2);
    }

    function deploy(uint256 salt) internal returns (address) {
        return address(new Wallet{salt: bytes32(salt), value: 5}());
    }

    function predict(uint256 salt) internal view returns (address) {
        return vm.computeCreate2Address(
            bytes32(salt), keccak256(type(Wallet).creationCode), address(this)
        );
    }

    // Each of these fails for the salt 2.
    function checkBalance(uint256 salt) public {
        deploy(salt);
        assert(predicted.balance == 0);
    }

    function checkCall(uint256 salt) public {
        deploy(salt);
        (, bytes memory data) = predicted.staticcall(abi.encodeWithSignature("limit()"));
        assert(data.length == 0);
    }

    function checkCode(uint256 salt) public {
        deploy(salt);
        assert(predicted.code.length == 0);
    }

    function checkDeal(uint256 salt) public {
        address wallet = deploy(salt);
        vm.deal(predicted, 9);
        assert(wallet.balance == 5);
    }

    function checkEtch(uint256 salt) public {
        address wallet = deploy(salt);
        vm.etch(predicted, hex"00");
        assert(wallet.code.length != 1);
    }

    function checkLoad(uint256 salt) public {
        deploy(salt);
        assert(vm.load(predicted, 0) == 0);
    }

    function checkNonce(uint256 salt) public {
        deploy(salt);
        assert(vm.getNonce(predicted) == 0);
    }

    function checkPayment(uint256 salt) public {
        address wallet = deploy(salt);
        (bool success,) = predicted.call{value: 1}("");
        assert(!success || wallet.balance == 5);
    }

    function checkPrankedCreate(uint256 salt) public {
        address wallet = deploy(salt);
        vm.prank(predicted);
        new Bank();
        assert(vm.getNonce(wallet) == 1);
    }

    function checkPrankedPayment(uint256 salt) public {
        address wallet = deploy(salt);
        vm.prank(predicted);
        (bool success,) = address(bank).call{value: 2}(abi.encodeCall(Bank.deposit, ()));
        assert(!success || wallet.balance == 5);
    }

    function checkSelfdestruct(uint256 salt) public {
        address wallet = deploy(salt);
        bank.close(payable(predicted));
        assert(wallet.balance == 5);
    }

    function checkStore(uint256 salt) public {
        address wallet = deploy(salt);
        vm.store(predicted, 0, bytes32(uint256(9)));
        assert(Wallet(payable(wallet)).limit() == 7);
    }

    function checkSaltFixedAfterDeal(uint256 salt) public {
        address wallet = deploy(salt);
        vm.deal(wallet, 9);
        vm.assume(salt == 2);
        assert(predicted.balance != 9);
    }

    function checkSaltFixedBeforeCreate(uint256 salt) public {
        vm.assume(salt == 2);
        address wallet = deploy(salt);
        vm.deal(wallet, 9);
        assert(predicted.balance != 9);
    }

    // These hold for every salt.
    function checkSameAccount(uint256 salt) public {
        address wallet = deploy(salt);
        bool same = wallet == predicted;
        assert(predicted.balance == (same ? 5 : 0));
        assert((predicted.code.length != 0) == same);
        assert(vm.getNonce(predicted) == (same ? 1 : 0));
        assert(uint256(vm.load(predicted, 0)) == (same ? 7 : 0));
        vm.deal(predicted, 9);
        assert(wallet.balance == (same ? 9 : 5));
    }

    function checkOtherSalt(uint256 salt) public {
        vm.assume(salt != 2);
        address wallet = deploy(salt);
        assert(predicted.balance == 0 && predicted.code.length == 0);
        vm.deal(predicted, 9);
        assert(wallet.balance == 5);
    }
}
"#,
    );

    assert_symbolic(cmd.args(symbolic_contract("SymbolicPredictedWallet"))).failure().stdout_eq(
        str![[r#"
...
Ran 16 tests for test/SymbolicPredictedWallet.t.sol:SymbolicPredictedWallet
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] calldata=[..] args=[2]] checkBalance(uint256) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] calldata=[..] args=[2]] checkCall(uint256) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] calldata=[..] args=[2]] checkCode(uint256) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] calldata=[..] args=[2]] checkDeal(uint256) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] calldata=[..] args=[2]] checkEtch(uint256) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] calldata=[..] args=[2]] checkLoad(uint256) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] calldata=[..] args=[2]] checkNonce(uint256) ([METRICS])
[PASS] checkOtherSalt(uint256) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] calldata=[..] args=[2]] checkPayment(uint256) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] calldata=[..] args=[2]] checkPrankedCreate(uint256) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] calldata=[..] args=[2]] checkPrankedPayment(uint256) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] calldata=[..] args=[2]] checkSaltFixedAfterDeal(uint256) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] calldata=[..] args=[2]] checkSaltFixedBeforeCreate(uint256) ([METRICS])
[PASS] checkSameAccount(uint256) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] calldata=[..] args=[2]] checkSelfdestruct(uint256) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] calldata=[..] args=[2]] checkStore(uint256) ([METRICS])
Suite result: FAILED. 2 passed; 14 failed; 0 skipped; [ELAPSED]
...
"#]],
    );
}

// The account that a creation with a symbolic salt takes over may already be in use: a symbolic
// user, or an address that `setUp` predicted and gave a balance or code. The new contract keeps the
// balance of that account, and code there makes the creation fail.
#[forgetest_init]
fn symbolic_salt_can_deploy_to_used_address(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicWalletAtUsedAddress.t.sol",
        r#"
import "forge-std/Test.sol";

contract Wallet {
    constructor() payable {}
}

contract Bank {
    function look() external view {}
}

contract SymbolicWalletAtUsedAddress is Test {
    Bank bank;
    address predicted;

    function setUp() public {
        bank = new Bank();
        predicted = predict(2);
        vm.deal(predict(3), 8);
        vm.etch(predict(4), hex"00");
    }

    function deploy(uint256 salt) public returns (address) {
        return address(new Wallet{salt: bytes32(salt), value: 5}());
    }

    function deployAndRevert(uint256 salt) external {
        deploy(salt);
        revert();
    }

    function predict(uint256 salt) internal view returns (address) {
        return vm.computeCreate2Address(
            bytes32(salt), keccak256(type(Wallet).creationCode), address(this)
        );
    }

    // Each of these fails for the user at the address of the new contract.
    function checkPrankedUser(address user, uint256 salt) public {
        vm.prank(user);
        bank.look();
        deploy(salt);
        uint256 balance = user.balance;
        vm.assume(user == predicted && salt == 2);
        assert(balance == 0);
    }

    function checkFundedUser(address user, uint256 salt) public {
        vm.deal(user, 9);
        deploy(salt);
        uint256 balance = user.balance;
        vm.assume(user == predicted && salt == 2);
        assert(balance == 9);
    }

    function checkDealToPrankedUser(address user, uint256 salt) public {
        vm.prank(user);
        bank.look();
        address wallet = deploy(salt);
        vm.deal(user, 9);
        uint256 balance = wallet.balance;
        vm.assume(user == predicted && salt == 2);
        assert(balance == 5);
    }

    // Fails for the salt 3.
    function checkFundedAddress(uint256 salt) public {
        address wallet = deploy(salt);
        assert(wallet.balance == 5);
    }

    // Fails for the salt 4.
    function checkAddressWithCode(uint256 salt) public {
        try this.deploy(salt) returns (address) {}
        catch {
            assert(false);
        }
    }

    // These hold for every salt and user.
    function checkOtherUser(address user, uint256 salt) public {
        vm.prank(user);
        bank.look();
        address wallet = deploy(salt);
        vm.deal(user, 9);
        vm.assume(user != wallet && user != address(this) && salt != 3);
        assert(wallet.balance == 5);
        assert(user.balance == 9);
    }

    function checkRevertedCreation(uint256 salt) public {
        vm.assume(salt != 4);
        try this.deployAndRevert(salt) {} catch {}
        assert(predict(salt).code.length == 0);
    }

    // Where the salt makes the contract the predicted one, `other` is not its address either.
    function checkOtherThanPredicted(address other, uint256 salt) public {
        vm.assume(other != predicted);
        deploy(salt);
        vm.deal(predicted, 1);
        vm.deal(other, 2);
        assert(predicted.balance == 1);
    }
}
"#,
    );

    assert_symbolic_witness(cmd.args(symbolic_contract("SymbolicWalletAtUsedAddress")))
        .failure()
        .stdout_eq(str![[r#"
...
Ran 8 tests for test/SymbolicWalletAtUsedAddress.t.sol:SymbolicWalletAtUsedAddress
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkAddressWithCode(uint256) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkDealToPrankedUser(address,uint256) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkFundedAddress(uint256) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkFundedUser(address,uint256) ([METRICS])
[PASS] checkOtherThanPredicted(address,uint256) ([METRICS])
[PASS] checkOtherUser(address,uint256) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkPrankedUser(address,uint256) ([METRICS])
[PASS] checkRevertedCreation(uint256) ([METRICS])
Suite result: FAILED. 3 passed; 5 failed; 0 skipped; [ELAPSED]
...
"#]]);
}

// A wallet that a symbolic salt deploys may be at a literal address of the test. The run always
// considers the salt zero. It may learn of another one only after it used that address: from a
// path, or the arms of merged branches, that fix the salt, or from a hash that the test computes.
// It then starts again with all of its paths, but keeps a counterexample that it found. An address
// that no such salt gives stays apart.
#[forgetest_init]
fn symbolic_salt_can_deploy_to_literal_address(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicLiteralWallet.t.sol",
        r#"
import "forge-std/Test.sol";

contract Other {}

contract SymbolicLiteralWallet is Test {
    // The addresses for the salts 0, 1, 11, and (7 << 128) + 9, and one that no salt is known to
    // give.
    address constant FIRST = 0x2757d818b8Ce8d4819C36d3e7AAafBf8BAbd352F;
    address constant SECOND = 0x6C27Bb8AED0E297382d4968b451275694278982D;
    address constant TWELFTH = 0x2F1BFd675482504986F7a17dD7D8C20C8b8DDFB8;
    address constant COMBINED = 0x938CA515b7777292e8A1f0dEFe8e6dAbBe8D7E3a;
    address constant UNKNOWN = 0x8ba1f109551bD432803012645Ac136ddd64DBA72;
    address constant SIGNER = 0x7E5F4552091A69125d5DfCb7b8C2659029395Bdf;
    bytes constant CODE = hex"6001600c60003960016000f300";

    uint256 count;

    function deploy(uint256 salt) internal returns (address wallet) {
        bytes memory code = CODE;
        assembly {
            wallet := create2(0, add(code, 0x20), mload(code), salt)
        }
    }

    function checkAnySalt(uint256 salt) public {
        address wallet = deploy(salt);
        vm.deal(FIRST, 5);
        assert(wallet.balance == 0);
    }

    function checkSameAddress(uint256 salt) public {
        address wallet = deploy(salt);
        vm.deal(FIRST, 5);
        if (wallet == FIRST) assert(wallet.balance == 0);
    }

    function checkFixedSalt(uint256 salt) public {
        address wallet = deploy(salt);
        vm.deal(SECOND, 5);
        if (salt == 1) assert(wallet.balance == 0);
    }

    function checkBoundedSalt(uint256 salt) public {
        address wallet = deploy(salt);
        vm.deal(SECOND, 5);
        if (salt > 0 && salt < 2) assert(wallet.balance == 0);
    }

    function checkLaterHash(uint256 salt) public {
        address wallet = deploy(salt);
        vm.deal(SECOND, 5);
        vm.computeCreate2Address(bytes32(uint256(1)), keccak256(CODE), address(this));
        assert(wallet.balance == 0);
    }

    function checkBalance(uint256 salt) public {
        address wallet = deploy(salt);
        vm.deal(SECOND, 5);
        if (salt == 1) assert(wallet.balance == 5);
        if (wallet != SECOND) assert(wallet.balance == 0);
    }

    function checkSigner(uint256 salt) public {
        address wallet = deploy(salt);
        vm.deal(SIGNER, 5);
        assert(vm.addr(1) == SIGNER && wallet.balance == 0);
    }

    // Only the first contract may be at the address that it is compared with.
    function checkOtherContract(uint256 salt, bytes32 otherSalt) public {
        address wallet = deploy(salt);
        address other = address(new Other{salt: otherSalt}());
        vm.deal(UNKNOWN, 5);
        if (wallet == UNKNOWN) count = 1;
        assert(other.balance == 0);
    }

    // No path of its own fixes the salt, as both arms of the branch only compute words.
    function checkMergedBranch(uint256 salt) public {
        deploy(salt);
        uint256 size = SECOND.code.length;
        if (salt == 1) assert(size == 0);
    }

    function checkMergedChoice(address owner, uint256 value) public {
        deploy(uint160(owner));
        uint256 choice = owner == address(1) ? value : 0;
        uint256 size = SECOND.code.length;
        assert(choice != 7 || size == 0);
    }

    function checkMergedBytes(bytes32 salt) public {
        deploy(uint256(salt));
        uint256 size = SECOND.code.length;
        if (salt == bytes32(uint256(1))) assert(size == 0);
    }

    function checkMergedBounds(uint256 salt) public {
        deploy(salt);
        uint256 size = SECOND.code.length;
        if (salt > 0 && salt < 2) assert(size == 0);
    }

    // Two of the branches fix the salt together, and the third one names another value.
    function checkMergedArms(uint256 a, uint256 b) public {
        deploy(a ^ b);
        uint256 size = SECOND.code.length;
        uint256 first = a == 3 ? 1 : 0;
        uint256 second = b == 2 ? 1 : 0;
        uint256 other = b == 4 ? 1 : 0;
        assert(size == 0 || first == 0 || second == 0 || other == 1);
    }

    // Each branch fixes one half of the salt.
    function checkMergedHalves(uint256 salt, uint256 value) public {
        vm.assume(value != 0);
        deploy(salt);
        uint256 size = COMBINED.code.length;
        uint256 high = salt >> 128 == 7 ? value : 0;
        uint256 low = uint128(salt) == 9 ? value : 0;
        assert(size == 0 || high == 0 || low == 0);
    }

    function checkSkippedSalt(uint256 salt) public {
        deploy(salt);
        uint256 size = SECOND.code.length;
        if (salt == 1) {
            vm.skip(size == 0);
            assert(false);
        }
    }

    /// forge-config: default.symbolic.max_paths = 10
    function checkManyPaths(uint256 salt, uint256 flags) public {
        address wallet = deploy(salt);
        vm.deal(SECOND, 5);
        for (uint256 i; i < 2; i++) {
            if (flags & (1 << i) != 0) count++;
        }
        if (salt == 1) assert(wallet.balance == 5);
    }

    function digits(uint256 value) internal pure returns (uint256 length) {
        while (value != 0) {
            value /= 1e10;
            ++length;
        }
    }

    // Only merged exits of the loops keep the limit.
    /// forge-config: default.symbolic.max_paths = 40
    function checkManyLoopExits(uint256 salt, uint256 a, uint256 b) public {
        address wallet = deploy(salt);
        vm.deal(SECOND, 5);
        if (digits(a) == 8 && digits(b) == 8 && salt == 1) assert(wallet.balance == 5);
    }

    // The number of iterations fixes the salt.
    /// forge-config: default.symbolic.max_paths = 10
    function checkMergedLoopExits(uint256 salt) public {
        vm.assume(salt < 20);
        deploy(salt);
        uint256 size = TWELFTH.code.length;
        uint256 last;
        for (uint256 i; i < salt; i++) {
            last = i == 10 ? size : 0;
        }
        assert(last == 0);
    }

    // The run does not model the step behind the first branch, which it only reaches in the end.
    function checkOtherSalt(uint256 salt, uint256 value) public {
        deploy(salt);
        uint256 size = SECOND.code.length;
        if (salt == 1) {
            if (size != 0) vm.lastCallGas();
            count = 1;
        } else {
            assert(value != 7);
        }
    }
}
"#,
    );

    assert_symbolic(cmd.args(symbolic_contract("SymbolicLiteralWallet"))).failure().stdout_eq(str![
        [r#"
...
Ran 19 tests for test/SymbolicLiteralWallet.t.sol:SymbolicLiteralWallet
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] calldata=[..] args=[0]] checkAnySalt(uint256) ([METRICS])
[PASS] checkBalance(uint256) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] calldata=[..] args=[1]] checkBoundedSalt(uint256) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] calldata=[..] args=[1]] checkFixedSalt(uint256) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] calldata=[..] args=[1]] checkLaterHash(uint256) ([METRICS])
[PASS] checkManyLoopExits(uint256,uint256,uint256) ([METRICS])
[PASS] checkManyPaths(uint256,uint256) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] calldata=[..] args=[3, 2]] checkMergedArms(uint256,uint256) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] calldata=[..] args=[1]] checkMergedBounds(uint256) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] calldata=[..] args=[1]] checkMergedBranch(uint256) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] calldata=[..] args=[0x0000000000000000000000000000000000000000000000000000000000000001]] checkMergedBytes(bytes32) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] calldata=[..] args=[0x0000000000000000000000000000000000000001, 7]] checkMergedChoice(address,uint256) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] calldata=[..] args=[2381976568446569244243622252022377480201 [2.381e39], 1]] checkMergedHalves(uint256,uint256) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] calldata=[..] args=[11]] checkMergedLoopExits(uint256) ([METRICS])
[PASS] checkOtherContract(uint256,bytes32) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] calldata=[..] args=[0, 7]] checkOtherSalt(uint256,uint256) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] calldata=[..] args=[0]] checkSameAddress(uint256) ([METRICS])
[PASS] checkSigner(uint256) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] calldata=[..] args=[1]] checkSkippedSalt(uint256) ([METRICS])
Suite result: FAILED. 5 passed; 14 failed; 0 skipped; [ELAPSED]
...
"#]
    ]);
}

// On a fork, the chain may have an account at the address of a wallet that a symbolic salt deploys.
// The deployment keeps its balance and fails where it has code. The run finds the account for the
// salt zero and for each one that the test leads to, maybe only after it used the address of the
// wallet or on another path. It does not claim that the chain has nothing at other addresses.
#[forgetest_init]
async fn symbolic_salt_can_deploy_to_account_of_fork(prj: _, cmd: _) {
    prj.update_config(|config| config.invariant.runs = 0);
    let (api, handle) = spawn(NodeConfig::test()).await;
    for funded in [
        address!("0x6C27Bb8AED0E297382d4968b451275694278982D"),
        address!("0x76360300116fF338eE42b1304Ba2eB368AaEe1fF"),
        address!("0xa1995e8d24A06aCFB255f6de7ab23547831fdbBA"),
    ] {
        api.anvil_set_balance(funded, U256::from(5)).await.unwrap();
    }
    for deployed in [
        address!("0x825fCa7bB99F978eB19548c17170dff18fABFFcD"),
        address!("0x8ba1f109551bD432803012645Ac136ddd64DBA72"),
    ] {
        api.anvil_set_code(deployed, bytes!("6000")).await.unwrap();
    }
    prj.add_test(
        "SymbolicForkWallet.t.sol",
        r#"
import "forge-std/Test.sol";

contract SymbolicForkWallet is Test {
    // The chain has a balance for the salt 1 and code for the salt 2.
    bytes constant CODE = hex"6001600c60003960016000f300";
    // The chain has a balance for the salt 0.
    bytes constant OTHER_CODE = hex"6001600c60003960016000f35b";
    address constant TOKEN = 0x8ba1f109551bD432803012645Ac136ddd64DBA72;

    function create(bytes memory code, uint256 salt) internal returns (address wallet) {
        assembly {
            wallet := create2(0, add(code, 0x20), mload(code), salt)
        }
    }

    function deploy(uint256 salt) internal returns (address) {
        return create(CODE, salt);
    }

    function predict(uint256 salt) internal view returns (address) {
        return vm.computeCreate2Address(bytes32(salt), keccak256(CODE), address(this));
    }

    function checkBalance(uint256 salt) public {
        predict(1);
        assert(deploy(salt).balance == 0);
    }

    function checkBalanceOfAnySalt(uint256 salt) public {
        assert(create(OTHER_CODE, salt).balance == 0);
    }

    function checkBalanceOfLaterHash(uint256 salt) public {
        address wallet = deploy(salt);
        predict(1);
        assert(wallet.balance == 0);
    }

    function checkBalanceOfFixedSalt(uint256 salt) public {
        address wallet = deploy(salt);
        if (salt == 1) assert(wallet.balance == 5);
    }

    function checkBalanceOfMergedBranch(uint256 salt) public {
        uint256 balance = deploy(salt).balance;
        if (salt == 1) assert(balance == 0);
    }

    function checkBalanceOfSkippedSalt(uint256 salt) public {
        uint256 balance = predict(salt).balance;
        if (salt == 1) {
            vm.skip(balance == 0);
            assert(false);
        }
    }

    function checkBalanceBeforeRestore(uint256 salt) public {
        uint256 state = vm.snapshotState();
        uint256 balance = deploy(salt).balance;
        vm.revertToState(state);
        if (salt == 1) assert(balance == 0);
    }

    function checkBalanceOfOtherPath(uint256 salt, bool other) public {
        address wallet = deploy(salt);
        if (other) {
            predict(1);
            return;
        }
        assert(wallet.balance == 0);
    }

    function checkBalanceBeforeHash(uint256 salt) public view {
        address wallet = predict(salt);
        uint256 balance = wallet.balance;
        if (wallet == predict(1)) assert(balance == 0);
    }

    function checkDeployed(uint256 salt) public {
        predict(2);
        assert(deploy(salt) != address(0));
    }

    function checkOtherDeployed(uint256 salt) public {
        predict(2);
        assert(salt == 2 || deploy(salt) != address(0));
    }

    function checkOtherThanToken(uint256 salt) public {
        address wallet = deploy(salt);
        vm.assume(wallet != TOKEN);
        assert(wallet.code.length == 1 || wallet == address(0));
    }

    // The code of the account has two bytes, that of a wallet one.
    function deployOnce(uint256 salt) internal returns (address wallet) {
        wallet = predict(salt);
        if (wallet.code.length == 0) wallet = deploy(salt);
    }

    function checkDeployedOnce(uint256 salt) public {
        address existing = predict(2);
        if (deployOnce(salt) == existing) assert(existing.code.length == 1);
    }

    function checkCodeOfDeployedOnce(uint256 salt) public {
        assert(deployOnce(salt).code.length == (salt == 2 ? 2 : 1));
    }

    // Nothing in this test leads to the salt 2, for which it fails.
    function checkCodeOfAnySalt(uint256 salt) public view {
        assert(predict(salt).code.length == 0);
    }
}

contract Claims is Test {
    bytes32 constant CODE_HASH = keccak256(hex"6001600c60003960016000f300");
    bool public claimed;

    function wallet(uint256 salt) public view returns (address) {
        return vm.computeCreate2Address(bytes32(salt), CODE_HASH, address(this));
    }

    function claim(uint256 salt) external {
        require(wallet(salt).balance == 5);
        claimed = true;
    }
}

// The chain also has a balance for the salt 1 of the handler, whose address only the first
// invariant computes.
contract SymbolicForkClaims is Test {
    Claims claims;

    function setUp() public {
        claims = new Claims();
        targetContract(address(claims));
    }

    /// forge-config: default.symbolic.invariant_depth = 1
    function invariant_nobodyClaims() public view {
        claims.wallet(1);
        assert(!claims.claimed());
    }

    /// forge-config: default.symbolic.invariant_depth = 1
    function invariant_hasCode() public view {
        assert(address(claims).code.length != 0);
    }
}
"#,
    );

    let endpoint = handle.http_endpoint();
    let args = ["--fork-url", &endpoint];
    assert_symbolic(cmd.args(symbolic_contract("SymbolicForkWallet")).args(args))
        .failure()
        .stdout_eq(str![[r#"
...
Ran 15 tests for test/SymbolicForkWallet.t.sol:SymbolicForkWallet
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] calldata=[..] args=[1]] checkBalance(uint256) (block: 0) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] calldata=[..] args=[1]] checkBalanceBeforeHash(uint256) (block: 0) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] calldata=[..] args=[1]] checkBalanceBeforeRestore(uint256) (block: 0) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] calldata=[..] args=[0]] checkBalanceOfAnySalt(uint256) (block: 0) ([METRICS])
[PASS] checkBalanceOfFixedSalt(uint256) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] calldata=[..] args=[1]] checkBalanceOfLaterHash(uint256) (block: 0) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] calldata=[..] args=[1]] checkBalanceOfMergedBranch(uint256) (block: 0) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] calldata=[..] args=[1, false]] checkBalanceOfOtherPath(uint256,bool) (block: 0) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] calldata=[..] args=[1]] checkBalanceOfSkippedSalt(uint256) (block: 0) ([METRICS])
[FAIL: incomplete symbolic execution (Stuck): unsupported symbolic execution feature: symbolic Keccak counterexample model did not validate] checkCodeOfAnySalt(uint256) (block: 0) ([METRICS])
[PASS] checkCodeOfDeployedOnce(uint256) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] calldata=[..] args=[2]] checkDeployed(uint256) (block: 0) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] calldata=[..] args=[2]] checkDeployedOnce(uint256) (block: 0) ([METRICS])
[PASS] checkOtherDeployed(uint256) ([METRICS])
[PASS] checkOtherThanToken(uint256) ([METRICS])
Suite result: FAILED. 4 passed; 11 failed; 0 skipped; [ELAPSED]
...
"#]]);

    cmd.forge_fuse().args(symbolic_contract_json("SymbolicForkClaims")).args(args);
    let output = cmd.assert_failure().get_output().stdout.clone();
    for (signature, status) in
        [("invariant_hasCode()", "pass"), ("invariant_nobodyClaims()", "fail_counterexample")]
    {
        let result = json_test_result(&output, signature);
        assert_eq!(result["symbolic"]["status"], status, "{result}");
    }
}

// A factory that deploys a wallet for a symbolic user with a symbolic salt. Only the wallet of the
// owner whose counterfactual address already has funds holds more than its creation sends.
#[forgetest_init]
fn symbolic_factory_deploys_wallets_of_symbolic_users(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicWalletFactory.t.sol",
        r#"
import "forge-std/Test.sol";

contract Wallet {
    address public immutable owner;

    constructor(address owner_) payable {
        owner = owner_;
    }

    function drain(address payable to) external {
        require(msg.sender == owner);
        (bool success,) = to.call{value: address(this).balance}("");
        require(success);
    }
}

contract Factory {
    function deploy(bytes32 salt) external payable returns (Wallet) {
        return new Wallet{salt: salt, value: msg.value}(msg.sender);
    }

    function walletOf(address owner, bytes32 salt) external view returns (address) {
        bytes memory code = abi.encodePacked(type(Wallet).creationCode, abi.encode(owner));
        return address(
            uint160(
                uint256(
                    keccak256(abi.encodePacked(bytes1(0xff), address(this), salt, keccak256(code)))
                )
            )
        );
    }
}

contract SymbolicWalletFactory is Test {
    address constant OWNER = address(0xA11CE);
    Factory factory;

    function setUp() public {
        factory = new Factory();
        vm.deal(factory.walletOf(OWNER, 0), 1 ether);
    }

    // Fails for `OWNER` and the salt 0.
    function checkBalance(address user, bytes32 salt, uint96 amount) public {
        vm.deal(user, amount);
        vm.prank(user);
        Wallet wallet = factory.deploy{value: amount}(salt);
        assert(address(wallet).balance == amount);
    }

    function checkBalanceOfOthers(address user, bytes32 salt, uint96 amount) public {
        vm.assume(user != OWNER);
        checkBalance(user, salt, amount);
    }

    function checkAddress(address user, bytes32 salt) public {
        vm.prank(user);
        Wallet wallet = factory.deploy(salt);
        assert(wallet.owner() == user);
        assert(address(wallet) == factory.walletOf(user, salt));
    }

    function checkOnlyOwnerDrains(address user, address other, bytes32 salt) public {
        vm.assume(user != other);
        vm.prank(user);
        Wallet wallet = factory.deploy(salt);
        vm.prank(other);
        try wallet.drain(payable(other)) {
            assert(false);
        } catch {}
    }
}
"#,
    );

    assert_symbolic_witness(cmd.args(symbolic_contract("SymbolicWalletFactory")))
        .failure()
        .stdout_eq(str![[r#"
...
Ran 4 tests for test/SymbolicWalletFactory.t.sol:SymbolicWalletFactory
[PASS] checkAddress(address,bytes32) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkBalance(address,bytes32,uint96) ([METRICS])
[PASS] checkBalanceOfOthers(address,bytes32,uint96) ([METRICS])
[PASS] checkOnlyOwnerDrains(address,address,bytes32) ([METRICS])
Suite result: FAILED. 3 passed; 1 failed; 0 skipped; [ELAPSED]
...
"#]]);
}

#[forgetest_init]
fn symbolic_vm_expect_create_matches_and_reports_missing(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicExpectCreate.t.sol",
        r#"
import "forge-std/Test.sol";

contract SymbolicExpectedCreateTarget {
    function ping() external pure returns (uint256) {
        return 1;
    }
}

contract SymbolicExpectCreate is Test {
    function checkCreateExpectation(uint256) public {
        vm.expectCreate(type(SymbolicExpectedCreateTarget).runtimeCode, address(this));
        SymbolicExpectedCreateTarget target = new SymbolicExpectedCreateTarget();
        assertEq(target.ping(), 1);
    }

    function checkCreate2Expectation(uint256) public {
        vm.expectCreate2(type(SymbolicExpectedCreateTarget).runtimeCode, address(this));
        SymbolicExpectedCreateTarget target = new SymbolicExpectedCreateTarget{salt: bytes32(uint256(99))}();
        assertEq(target.ping(), 1);
    }

    function checkSymbolicCreateExpectation(address deployer) public {
        vm.assume(deployer == address(this));
        vm.expectCreate(type(SymbolicExpectedCreateTarget).runtimeCode, deployer);
        SymbolicExpectedCreateTarget target = new SymbolicExpectedCreateTarget();
        assertEq(target.ping(), 1);
    }

    function checkMismatchedSymbolicCreateExpectation(address deployer) public {
        vm.assume(deployer != address(this));
        vm.expectCreate(type(SymbolicExpectedCreateTarget).runtimeCode, deployer);
        new SymbolicExpectedCreateTarget();
    }

    // An unpinned deployer may or may not match the create, and only the match reaches the bug.
    function checkAmbiguousCreateExpectation(address deployer, bool stop) public {
        if (stop) return;
        vm.expectCreate(type(SymbolicExpectedCreateTarget).runtimeCode, deployer);
        new SymbolicExpectedCreateTarget();
        vm.assume(deployer == address(this));
        assert(false);
    }

    function checkAmbiguousCreate2Expectation(address deployer, bool stop) public {
        if (stop) return;
        vm.expectCreate2(type(SymbolicExpectedCreateTarget).runtimeCode, deployer);
        new SymbolicExpectedCreateTarget{salt: bytes32(uint256(99))}();
        vm.assume(deployer == address(this));
        assert(false);
    }

    function checkAmbiguousDeployCodeExpectation(address deployer, bool stop) public {
        if (stop) return;
        vm.expectCreate(type(SymbolicExpectedCreateTarget).runtimeCode, deployer);
        vm.deployCode("SymbolicExpectCreate.t.sol:SymbolicExpectedCreateTarget");
        vm.assume(deployer == address(this));
        assert(false);
    }

    // Each create meets one of the two expectations, in either order.
    function checkAmbiguousCreateExpectations(address first, address second) public {
        address factory = vm.computeCreateAddress(address(this), vm.getNonce(address(this)) + 1);
        vm.expectCreate(type(SymbolicExpectedCreateTarget).runtimeCode, first);
        vm.expectCreate(type(SymbolicExpectedCreateTarget).runtimeCode, second);
        new SymbolicExpectedCreateTarget();
        new SymbolicExpectCreateFactory(true);
        vm.assume(first == address(this) || first == factory);
        vm.assume(second == (first == factory ? address(this) : factory));
    }

    function checkMissingCreateExpectation(uint256) public {
        vm.expectCreate(type(SymbolicExpectedCreateTarget).runtimeCode, address(this));
    }

    function checkHaltedCallCreateExpectation(uint256) public {
        SymbolicExpectCreateFactory factory = new SymbolicExpectCreateFactory(false);
        vm.expectCreate(type(SymbolicExpectedCreateTarget).runtimeCode, address(factory));
        (bool ok,) = address(factory).call(abi.encodeCall(factory.createThenHalt, ()));
        assertFalse(ok);
    }

    function checkConstructorCreateExpectation(uint256) public {
        address factory = vm.computeCreateAddress(address(this), vm.getNonce(address(this)));
        vm.expectCreate(type(SymbolicExpectedCreateTarget).runtimeCode, factory);
        new SymbolicExpectCreateFactory(true);
    }

    function checkUnrelatedConstructorCreateExpectation(uint256 x, address deployer) public {
        vm.assume(deployer == address(this));
        vm.expectCreate(type(SymbolicImmutableCreateFactory).runtimeCode, deployer);
        SymbolicImmutableCreateFactory factory = new SymbolicImmutableCreateFactory(x);
        assertEq(factory.target().get(), x);
    }

    function checkUnrelatedConstructorMissingCreateExpectation(uint256 x) public {
        vm.expectCreate(type(SymbolicExpectedCreateTarget).runtimeCode, address(this));
        new SymbolicImmutableCreateFactory(x);
    }
}

contract SymbolicExpectCreateFactory {
    constructor(bool create) {
        if (create) new SymbolicExpectedCreateTarget();
    }

    function createThenHalt() external {
        new SymbolicExpectedCreateTarget();
        assembly {
            invalid()
        }
    }
}

contract SymbolicImmutableCreateFactory {
    SymbolicImmutableCreateTarget public target;

    constructor(uint256 x) {
        target = new SymbolicImmutableCreateTarget(x);
    }
}

contract SymbolicImmutableCreateTarget {
    uint256 immutable value;

    constructor(uint256 x) {
        value = x;
    }

    function get() external view returns (uint256) {
        return value;
    }
}
"#,
    );

    // Like Forge, creates inside a constructor or a call that later halts still count.
    assert_symbolic_witness(cmd.args(symbolic_contract("SymbolicExpectCreate")))
        .failure()
        .stdout_eq(str![[r#"
...
Ran 13 tests for test/SymbolicExpectCreate.t.sol:SymbolicExpectCreate
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkAmbiguousCreate2Expectation(address,bool) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkAmbiguousCreateExpectation(address,bool) ([METRICS])
[PASS] checkAmbiguousCreateExpectations(address,address) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkAmbiguousDeployCodeExpectation(address,bool) ([METRICS])
[PASS] checkConstructorCreateExpectation(uint256) ([METRICS])
[PASS] checkCreate2Expectation(uint256) ([METRICS])
[PASS] checkCreateExpectation(uint256) ([METRICS])
[PASS] checkHaltedCallCreateExpectation(uint256) ([METRICS])
[FAIL: expected CREATE call by address 0xffffffffffffffffffffffffffffffffffffffff for bytecode 0x[..] but not found; counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkMismatchedSymbolicCreateExpectation(address) ([METRICS])
[FAIL: expected CREATE call by address 0x7fa9385be102ac3eac297483dd6233d62b3e1496 for bytecode 0x[..] but not found; counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkMissingCreateExpectation(uint256) ([METRICS])
[PASS] checkSymbolicCreateExpectation(address) ([METRICS])
[PASS] checkUnrelatedConstructorCreateExpectation(uint256,address) ([METRICS])
[FAIL: expected CREATE call by address 0x7fa9385be102ac3eac297483dd6233d62b3e1496 for bytecode 0x[..] but not found; counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkUnrelatedConstructorMissingCreateExpectation(uint256) ([METRICS])
Suite result: FAILED. 7 passed; 6 failed; 0 skipped; [ELAPSED]
...
"#]]);
}

// Failed creations: CREATE2 collisions, nonce bumps, revert data and invalid initcode.
#[forgetest_init]
fn symbolic_create_failure_semantics(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicCreate2Collision.t.sol",
        r#"
import "forge-std/Test.sol";

contract CreatedHelper {}

contract SymbolicCreate2Collision is Test {
    function checkCreate2Collision() public {
        uint64 beforeNonce = vm.getNonce(address(this));
        bytes memory code = type(CreatedHelper).creationCode;
        address first;
        address second;
        assembly {
            first := create2(0, add(code, 0x20), mload(code), 1)
            second := create2(0, add(code, 0x20), mload(code), 1)
        }
        assert(first != address(0));
        assert(second == address(0));
        assert(vm.getNonce(address(this)) == beforeNonce + 2);
    }
}
"#,
    );

    prj.add_test(
        "SymbolicCreateFailureNonce.t.sol",
        r#"
import "forge-std/Test.sol";

contract RevertingCreate {
    constructor() {
        revert();
    }
}

contract SymbolicCreateFailureNonce is Test {
    function checkCreateFailureNonce(uint256) public {
        uint64 beforeNonce = vm.getNonce(address(this));
        try new RevertingCreate() {
            assert(false);
        } catch {}
        assert(vm.getNonce(address(this)) == beforeNonce + 1);
    }
}
"#,
    );

    prj.add_test(
        "SymbolicCreateRevertData.t.sol",
        r#"
contract SymbolicCreateRevertData {
    function checkCreateRevertData() public {
        bytes memory initcode = hex"61123460005260206000fd";
        address created;
        uint256 size;
        uint256 payload;
        assembly {
            created := create(0, add(initcode, 0x20), mload(initcode))
            size := returndatasize()
            returndatacopy(0x80, 0, size)
            payload := mload(0x80)
        }
        assert(created == address(0));
        assert(size == 32);
        assert(payload == 0x1234);
    }
}
"#,
    );

    prj.add_test(
        "SymbolicCreateNonceLimit.t.sol",
        r#"
import "forge-std/Test.sol";

contract SymbolicCreateNonceLimit is Test {
    // EIP-2681: a creator nonce at `type(uint64).max` fails CREATE and CREATE2.
    function checkCreateNonceLimit() public {
        vm.setNonce(address(this), type(uint64).max);
        address first;
        address second;
        assembly {
            first := create(0, 0, 0)
            second := create2(0, 0, 0, 0)
        }
        assert(first == address(0));
        assert(second == address(0));
        assert(vm.getNonce(address(this)) == type(uint64).max);
    }
}
"#,
    );

    prj.add_test(
        "SymbolicInvalidInitcode.t.sol",
        r#"
contract SymbolicInvalidInitcode {
    uint256 marker;

    function checkInvalidInitcode() public {
        marker = 19;
        address created;
        uint256 returnSize;
        assembly ("memory-safe") {
            mstore8(0, 0xfe)
            created := create(0, 0, 1)
            returnSize := returndatasize()
        }
        assert(created == address(0));
        assert(returnSize == 0);
        assert(marker == 19);
    }

    // Runtime code `0x60` is a PUSH1 whose data byte is cut off: the EVM zero-pads it and stops.
    function checkTruncatedPushRuntimeStops() public {
        address created;
        assembly ("memory-safe") {
            mstore(0, hex"60605f5360015ff3")
            created := create(0, 0, 8)
        }
        assert(created != address(0));
        (bool ok,) = created.call("");
        assert(ok);
    }
}
"#,
    );

    assert_symbolic(cmd.args(symbolic_test("^(checkCreate2Collision|checkCreateFailureNonce|checkCreateRevertData|checkCreateNonceLimit|checkInvalidInitcode|checkTruncatedPushRuntimeStops)\\(")))
    .success()
    .stdout_eq(
        str![[r#"
...
Ran 1 test for test/SymbolicCreateRevertData.t.sol:SymbolicCreateRevertData
[PASS] checkCreateRevertData() ([METRICS])
Suite result: ok. 1 passed; 0 failed; 0 skipped; [ELAPSED]

Ran 1 test for test/SymbolicCreate2Collision.t.sol:SymbolicCreate2Collision
[PASS] checkCreate2Collision() ([METRICS])
Suite result: ok. 1 passed; 0 failed; 0 skipped; [ELAPSED]

Ran 1 test for test/SymbolicCreateFailureNonce.t.sol:SymbolicCreateFailureNonce
[PASS] checkCreateFailureNonce(uint256) ([METRICS])
Suite result: ok. 1 passed; 0 failed; 0 skipped; [ELAPSED]

Ran 1 test for test/SymbolicCreateNonceLimit.t.sol:SymbolicCreateNonceLimit
[PASS] checkCreateNonceLimit() ([METRICS])
Suite result: ok. 1 passed; 0 failed; 0 skipped; [ELAPSED]

Ran 2 tests for test/SymbolicInvalidInitcode.t.sol:SymbolicInvalidInitcode
[PASS] checkInvalidInitcode() ([METRICS])
[PASS] checkTruncatedPushRuntimeStops() ([METRICS])
Suite result: ok. 2 passed; 0 failed; 0 skipped; [ELAPSED]
...
"#]]
        .unordered(),
    );
}

// The create address cheatcodes take symbolic inputs. `vm.deployCode` takes symbolic constructor
// args and, like Forge, sends `value` to the constructor; a creator that cannot pay reverts the
// cheatcode with no data and no nonce bump. Like Forge, `vm.deployCode` at an address that already
// has code reverts with no data and keeps the nonce bump. A pending `vm.expectRevert` settles
// against either failure, or a `u64::MAX` nonce, with a depth error.
#[forgetest_init]
fn symbolic_create_address_and_deploy_code_cheatcodes(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicComputeCreateAddresses.t.sol",
        r#"
import "forge-std/Test.sol";

contract CreatedHelper {}

contract SymbolicComputeCreateAddresses is Test {
    address constant DEFAULT_CREATE2_DEPLOYER = 0x4e59b44847b379578588920cA78FbF26c0B4956C;

    function checkComputeCreateAddress(uint256) public {
        uint64 nonce = vm.getNonce(address(this));
        address expected = vm.computeCreateAddress(address(this), nonce);
        CreatedHelper created = new CreatedHelper();
        assert(address(created) == expected);
    }

    function checkSymbolicComputeCreateAddress(uint64 nonce) public {
        address first = vm.computeCreateAddress(address(this), nonce);
        address second = vm.computeCreateAddress(address(this), nonce);

        assert(first == second);
        assert(uint160(first) <= type(uint160).max);
    }

    function checkSymbolicComputeCreateAddressDeployer(address deployer, uint64 nonce) public {
        address first = vm.computeCreateAddress(deployer, nonce);
        address second = vm.computeCreateAddress(deployer, nonce);

        assert(first == second);
        assert(uint160(first) <= type(uint160).max);
    }

    function checkComputeCreate2Address(uint256 saltValue) public {
        bytes32 salt = bytes32(saltValue);
        bytes memory code = type(CreatedHelper).creationCode;
        address expected = vm.computeCreate2Address(salt, keccak256(code), address(this));
        address created;
        assembly {
            created := create2(0, add(code, 0x20), mload(code), salt)
        }
        assert(created == expected);
    }

    function checkSymbolicComputeCreate2Address(bytes32 salt, bytes32 initCodeHash) public {
        address first = vm.computeCreate2Address(salt, initCodeHash, address(this));
        address second = vm.computeCreate2Address(salt, initCodeHash, address(this));

        assert(first == second);
        assert(uint160(first) <= type(uint160).max);
    }

    function checkSymbolicComputeCreate2AddressDeployer(
        address deployer,
        bytes32 salt,
        bytes32 initCodeHash
    ) public {
        address first = vm.computeCreate2Address(salt, initCodeHash, deployer);
        address second = vm.computeCreate2Address(salt, initCodeHash, deployer);

        assert(first == second);
        assert(uint160(first) <= type(uint160).max);
    }

    function checkComputeCreate2DefaultDeployer() public {
        bytes memory code = type(CreatedHelper).creationCode;
        bytes32 salt = bytes32(uint256(1));
        bytes32 initCodeHash = keccak256(code);
        address expected = vm.computeCreate2Address(salt, initCodeHash);
        address manual = address(uint160(uint256(keccak256(abi.encodePacked(
            bytes1(0xff), DEFAULT_CREATE2_DEPLOYER, salt, initCodeHash
        )))));
        assert(expected == manual);
    }
}
"#,
    );
    prj.add_test(
        "SymbolicDeployCodeArgs.t.sol",
        r#"
import "forge-std/Test.sol";

contract Box {
    uint256 public x;
    uint256 public paid;

    constructor(uint256 x_) payable {
        x = x_;
        paid = msg.value;
    }
}

contract Empty {
    constructor() payable {}
}

contract SymbolicDeployCodeArgs is Test {
    string constant BOX = "SymbolicDeployCodeArgs.t.sol:Box";

    function checkSymbolicArgs(uint256 x) public {
        assert(Box(vm.deployCode(BOX, abi.encode(x))).x() == x);
    }

    function checkSymbolicArgsCounterexample(uint256 x) public {
        assert(Box(vm.deployCode(BOX, abi.encode(x))).x() != 42);
    }

    // Forge rejects an artifact length past the input, which must not be read.
    function checkHugeArtifactLength(uint256 value) public {
        bytes memory data = abi.encodeWithSignature("deployCode(string,uint256)", BOX, value);
        assembly {
            mstore(add(data, 100), shl(63, 1))
        }
        (bool ok,) = address(vm).call(data);
        assert(ok);
    }

    // Forge rejects an input that ends inside the constructor args.
    function checkTruncatedArgs(uint256 x) public {
        bytes memory data = abi.encodeWithSignature("deployCode(string,bytes)", BOX, abi.encode(x));
        assembly {
            mstore(data, sub(mload(data), 1))
        }
        (bool ok,) = address(vm).call(data);
        assert(ok);
    }

    function checkValue(uint256 value) public {
        vm.deal(address(this), 100);
        uint64 nonce = vm.getNonce(address(this));
        try vm.deployCode(BOX, abi.encode(uint256(1)), value) returns (address created) {
            assert(value <= 100);
            assert(created.balance == value && Box(created).paid() == value);
            assert(address(this).balance == 100 - value);
            assert(vm.getNonce(address(this)) == nonce + 1);
        } catch (bytes memory err) {
            assert(value > 100 && err.length == 0);
            assert(vm.getNonce(address(this)) == nonce);
        }
    }

    function checkValueNoArgs() public {
        vm.deal(address(this), 1);
        assert(vm.deployCode("SymbolicDeployCodeArgs.t.sol:Empty", 1).balance == 1);
    }

    // The pranked sender pays, and a reverting constructor gets its value back.
    function checkPrankedPayerAndRevert(uint256 value) public {
        address payer = address(0xBEEF);
        vm.deal(payer, 100);
        vm.assume(value <= 100);
        vm.prank(payer);
        address created = vm.deployCode("SymbolicDeployCodeArgs.t.sol:Empty", value);
        assert(created.balance == value && payer.balance == 100 - value);
        vm.deal(address(this), 100);
        try vm.deployCode("SymbolicDeployCodeArgs.t.sol:Reverting", value) returns (address) {
            assert(false);
        } catch (bytes memory err) {
            assert(keccak256(err) == keccak256(abi.encodeWithSignature("Error(string)", "no")));
        }
        assert(address(this).balance == 100);
    }

    // Like Forge, a `vm.expectRevert` settles against a creator that cannot pay with a depth
    // error, because nothing ran below the cheatcode.
    function checkExpectRevertValue(uint256 value) public {
        vm.deal(address(this), 100);
        uint64 nonce = vm.getNonce(address(this));
        vm.expectRevert(bytes("no"));
        try vm.deployCode("SymbolicDeployCodeArgs.t.sol:Reverting", value) returns (address created) {
            assert(value <= 100 && created == address(1));
        } catch (bytes memory err) {
            assert(value > 100 && vm.getNonce(address(this)) == nonce);
            assert(keccak256(err) == keccak256(abi.encodeWithSignature(
                "CheatcodeError(string)", "call didn't revert at a lower depth than cheatcode call depth")));
        }
        assert(address(this).balance == 100);
    }

    // Like Forge, a deployment that succeeds under `vm.expectRevert` stays, and the cheatcode
    // reverts with an error the caller can catch.
    function checkExpectRevertCaughtDeploy() public {
        vm.deal(address(this), 100);
        uint64 nonce = vm.getNonce(address(this));
        address predicted = vm.computeCreateAddress(address(this), nonce);
        vm.expectRevert();
        try vm.deployCode(BOX, abi.encode(uint256(7)), 100) returns (address) {
            assert(false);
        } catch (bytes memory err) {
            assert(keccak256(err) == keccak256(abi.encodeWithSignature(
                "CheatcodeError(string)", "next call did not revert as expected")));
        }
        assert(vm.getNonce(address(this)) == nonce + 1 && address(this).balance == 0);
        assert(Box(predicted).x() == 7 && Box(predicted).paid() == 100);
    }

    // So it does in internal expect-revert mode, where the CREATE still settles the expectation.
    /// forge-config: default.allow_internal_expect_revert = true
    function checkExpectRevertCaughtDeployInternal() public {
        vm.expectRevert();
        try vm.deployCode(BOX, abi.encode(uint256(7))) returns (address) {} catch (bytes memory err) {
            assert(keccak256(err) == keccak256(abi.encodeWithSignature(
                "CheatcodeError(string)", "next call did not revert as expected")));
        }
    }

    function alwaysRevert() external pure {
        revert();
    }

    // Once a deeper frame passed Forge's depth check, Forge matches the failure like a revert.
    function checkExpectRevertValueAfterDeeperFrame() public {
        vm.deal(address(this), 100);
        vm.expectRevert();
        vm.assumeNoRevert();
        try this.alwaysRevert() {} catch {}
        try vm.deployCode("SymbolicDeployCodeArgs.t.sol:Empty", 101) returns (address) {
            assert(false);
        } catch {}
    }

    // So does a native CREATE, which returns `address(1)`.
    function checkExpectRevertCreateValueAfterDeeperFrame() public {
        vm.deal(address(this), 100);
        bytes memory code = type(Empty).creationCode;
        vm.expectRevert();
        vm.assumeNoRevert();
        try this.alwaysRevert() {} catch {}
        address created;
        assembly {
            created := create(101, add(code, 32), mload(code))
        }
        assert(created == address(0));
    }
}

contract Reverting {
    constructor() payable {
        revert("no");
    }
}
"#,
    );
    prj.add_test(
        "SymbolicDeployCodeCollision.t.sol",
        r#"
import "forge-std/Test.sol";

contract Planted {}

contract SymbolicDeployCodeCollision is Test {
    function plant() internal returns (uint64 nonce) {
        nonce = vm.getNonce(address(this));
        vm.etch(vm.computeCreateAddress(address(this), nonce), hex"00");
    }

    function checkCaughtCollision() public {
        uint64 nonce = plant();
        try vm.deployCode("SymbolicDeployCodeCollision.t.sol:Planted") returns (address) {
            assert(false);
        } catch (bytes memory err) {
            assert(err.length == 0);
        }
        assert(vm.getNonce(address(this)) == nonce + 1);
    }

    function checkUncaughtCollision() public {
        plant();
        vm.deployCode("SymbolicDeployCodeCollision.t.sol:Planted");
    }

    // Like Forge, a `vm.expectRevert` settles against a collision with a depth error.
    function checkExpectRevertCollision() public {
        uint64 nonce = plant();
        vm.expectRevert();
        try vm.deployCode("SymbolicDeployCodeCollision.t.sol:Planted") returns (address) {
            assert(false);
        } catch (bytes memory err) {
            assert(keccak256(err) == keccak256(abi.encodeWithSignature(
                "CheatcodeError(string)", "call didn't revert at a lower depth than cheatcode call depth")));
        }
        assert(vm.getNonce(address(this)) == nonce + 1);
    }

    // So does a `u64::MAX` creator nonce, which consumes the expectation.
    function checkExpectRevertNonceMax() public {
        vm.setNonce(address(this), type(uint64).max);
        vm.expectRevert();
        try vm.deployCode("SymbolicDeployCodeCollision.t.sol:Planted") returns (address) {
            assert(false);
        } catch (bytes memory err) {
            assert(keccak256(err) == keccak256(abi.encodeWithSignature(
                "CheatcodeError(string)", "call didn't revert at a lower depth than cheatcode call depth")));
        }
    }
}
"#,
    );

    let stdout = assert_symbolic_witness(cmd.args(symbolic_contract(
        "^(SymbolicComputeCreateAddresses|SymbolicDeployCodeArgs|SymbolicDeployCodeCollision)$",
    )))
    .failure()
    .stdout_eq(str![[r#"
...
Ran 7 tests for test/SymbolicComputeCreateAddresses.t.sol:SymbolicComputeCreateAddresses
[PASS] checkComputeCreate2Address(uint256) ([METRICS])
[PASS] checkComputeCreate2DefaultDeployer() ([METRICS])
[PASS] checkComputeCreateAddress(uint256) ([METRICS])
[PASS] checkSymbolicComputeCreate2Address(bytes32,bytes32) ([METRICS])
[PASS] checkSymbolicComputeCreate2AddressDeployer(address,bytes32,bytes32) ([METRICS])
[PASS] checkSymbolicComputeCreateAddress(uint64) ([METRICS])
[PASS] checkSymbolicComputeCreateAddressDeployer(address,uint64) ([METRICS])
Suite result: ok. 7 passed; 0 failed; 0 skipped; [ELAPSED]

Ran 12 tests for test/SymbolicDeployCodeArgs.t.sol:SymbolicDeployCodeArgs
[PASS] checkExpectRevertCaughtDeploy() ([METRICS])
[PASS] checkExpectRevertCaughtDeployInternal() ([METRICS])
[PASS] checkExpectRevertValue(uint256) ([METRICS])
[FAIL: incomplete symbolic execution (Stuck): unsupported symbolic execution feature: symbolic vm.expectRevert on CREATE that fails before running] checkExpectRevertCreateValueAfterDeeperFrame() ([METRICS])
[FAIL: incomplete symbolic execution (Stuck): unsupported symbolic execution feature: symbolic vm.expectRevert on CREATE that fails before running] checkExpectRevertValueAfterDeeperFrame() ([METRICS])
[FAIL: incomplete symbolic execution (Stuck): unsupported symbolic execution feature: symbolic vm.deployCode CALL input size] checkHugeArtifactLength(uint256) ([METRICS])
[PASS] checkPrankedPayerAndRevert(uint256) ([METRICS])
[PASS] checkSymbolicArgs(uint256) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkSymbolicArgsCounterexample(uint256) ([METRICS])
[FAIL: incomplete symbolic execution (Stuck): unsupported symbolic execution feature: symbolic vm.deployCode CALL input size] checkTruncatedArgs(uint256) ([METRICS])
[PASS] checkValue(uint256) ([METRICS])
[PASS] checkValueNoArgs() ([METRICS])
Suite result: FAILED. 7 passed; 5 failed; 0 skipped; [ELAPSED]

Ran 4 tests for test/SymbolicDeployCodeCollision.t.sol:SymbolicDeployCodeCollision
[PASS] checkCaughtCollision() ([METRICS])
[PASS] checkExpectRevertCollision() ([METRICS])
[PASS] checkExpectRevertNonceMax() ([METRICS])
[FAIL: incomplete symbolic execution (RevertAll): all symbolic paths reverted] checkUncaughtCollision() ([METRICS])
Suite result: FAILED. 3 passed; 1 failed; 0 skipped; [ELAPSED]
...
"#]].unordered())
    .get_output()
    .stdout_lossy();
    for reason in [
        "symbolic vm.computeCreateAddress nonce",
        "symbolic vm.computeCreate2Address init code hash",
        "symbolic vm.computeCreateAddress deployer",
        "symbolic vm.computeCreate2Address deployer",
    ] {
        assert!(!stdout.contains(reason), "{stdout}");
    }
}

// CREATE and CREATE2 with concrete, symbolic and insufficient value.
#[forgetest_init]
fn symbolic_create_value_transfers(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicCreateValue.t.sol",
        r#"
import "forge-std/Test.sol";

contract PayableCreated {
    constructor() payable {}
}

contract SymbolicCreateValue is Test {
    function checkCreateValue() public {
        vm.deal(address(this), 1);
        bytes memory code = type(PayableCreated).creationCode;
        address first;
        address second;
        assembly {
            first := create(1, add(code, 0x20), mload(code))
            second := create(2, add(code, 0x20), mload(code))
        }
        assert(first != address(0));
        assert(first.balance == 1);
        assert(second == address(0));
    }
}
"#,
    );

    prj.add_test(
        "SymbolicCreateSymbolicValue.t.sol",
        r#"
import "forge-std/Test.sol";

contract PayableCreatedWithValue {
    uint256 public paid;

    constructor() payable {
        paid = msg.value;
    }
}

contract SymbolicCreateSymbolicValue is Test {
    function checkCreateSymbolicValue(uint256 amount) public {
        vm.assume(amount <= 5);
        vm.deal(address(this), 5);

        PayableCreatedWithValue created = new PayableCreatedWithValue{value: amount}();

        assertEq(created.paid(), amount);
        assertEq(address(created).balance, amount);
        assertEq(address(this).balance, 5 - amount);
    }
}
"#,
    );

    prj.add_test(
        "SymbolicCreateInsufficientValue.t.sol",
        r#"
import "forge-std/Test.sol";

contract PayableCreatedForInsufficient {
    constructor() payable {}
}

contract SymbolicCreateInsufficientValue is Test {
    function checkCreateInsufficientValue(uint256 amount) public {
        vm.assume(amount <= 2);
        vm.deal(address(this), 1);
        bytes memory code = type(PayableCreatedForInsufficient).creationCode;

        address created;
        assembly {
            created := create(amount, add(code, 0x20), mload(code))
        }

        bool ok = created != address(0);
        assertEq(ok, amount <= 1);
        assertEq(address(this).balance, ok ? 1 - amount : 1);
        if (ok) {
            assertEq(created.balance, amount);
        }
    }
}
"#,
    );

    prj.add_test(
        "SymbolicCreate2SymbolicValue.t.sol",
        r#"
import "forge-std/Test.sol";

contract PayableCreate2WithValue {
    uint256 public paid;

    constructor() payable {
        paid = msg.value;
    }
}

contract SymbolicCreate2SymbolicValue is Test {
    function checkCreate2SymbolicValue(uint256 amount) public {
        vm.assume(amount <= 5);
        vm.deal(address(this), 5);

        PayableCreate2WithValue created =
            new PayableCreate2WithValue{salt: bytes32(uint256(0x1234)), value: amount}();

        assertEq(created.paid(), amount);
        assertEq(address(created).balance, amount);
        assertEq(address(this).balance, 5 - amount);
    }
}
"#,
    );

    let stdout = assert_symbolic(cmd.args(symbolic_test("^(checkCreateValue|checkCreateSymbolicValue|checkCreateInsufficientValue|checkCreate2SymbolicValue)\\(")))
    .success()
    .stdout_eq(str![[r#"
...
Ran 1 test for test/SymbolicCreateValue.t.sol:SymbolicCreateValue
[PASS] checkCreateValue() ([METRICS])
Suite result: ok. 1 passed; 0 failed; 0 skipped; [ELAPSED]

Ran 1 test for test/SymbolicCreate2SymbolicValue.t.sol:SymbolicCreate2SymbolicValue
[PASS] checkCreate2SymbolicValue(uint256) ([METRICS])
Suite result: ok. 1 passed; 0 failed; 0 skipped; [ELAPSED]

Ran 1 test for test/SymbolicCreateSymbolicValue.t.sol:SymbolicCreateSymbolicValue
[PASS] checkCreateSymbolicValue(uint256) ([METRICS])
Suite result: ok. 1 passed; 0 failed; 0 skipped; [ELAPSED]

Ran 1 test for test/SymbolicCreateInsufficientValue.t.sol:SymbolicCreateInsufficientValue
[PASS] checkCreateInsufficientValue(uint256) ([METRICS])
Suite result: ok. 1 passed; 0 failed; 0 skipped; [ELAPSED]
...
"#]].unordered())
    .get_output()
    .stdout_lossy();
    for reason in ["symbolic CREATE balance", "symbolic CREATE value"] {
        assert!(!stdout.contains(reason), "{stdout}");
    }
}

// With `always_use_create_2_factory`, Forge sends a CREATE2 from the test to the CREATE2 factory,
// which the engine does not model, while a CREATE2 from another contract runs as usual.
#[forgetest_init]
fn symbolic_create2_factory_routing_reports_incomplete(prj: _, cmd: _) {
    prj.update_config(|config| config.always_use_create_2_factory = true);
    prj.add_test(
        "SymbolicCreate2Factory.t.sol",
        r#"
import "forge-std/Test.sol";

contract Tiny {}

contract Deployer is Test {
    function deploy(bytes32 salt) external returns (address) {
        return address(new Tiny{salt: salt}());
    }

    function prankDeploy(bytes32 salt) external returns (address) {
        vm.prank(address(0xBEEF));
        return address(new Tiny{salt: salt}());
    }

    function leakPrank() external {
        vm.startPrank(address(0xBEEF));
    }
}

contract SymbolicCreate2Factory is Test {
    function checkFromTest(bytes32 salt) public {
        address predicted =
            vm.computeCreate2Address(salt, keccak256(type(Tiny).creationCode), address(this));
        assertEq(address(new Tiny{salt: salt}()), predicted);
    }

    function checkFromContract(bytes32 salt) public {
        Deployer deployer = new Deployer();
        address predicted =
            vm.computeCreate2Address(salt, keccak256(type(Tiny).creationCode), address(deployer));
        assertEq(deployer.deploy(salt), predicted);
    }

    // The prank applies to the call, so the CREATE2 one level deeper is not routed.
    function checkPrankedContract(bytes32 salt) public {
        Deployer deployer = new Deployer();
        address predicted =
            vm.computeCreate2Address(salt, keccak256(type(Tiny).creationCode), address(deployer));
        vm.prank(address(0xBEEF));
        assertEq(deployer.deploy(salt), predicted);
    }

    // The test's own persistent prank does not route a CREATE2 one level deeper.
    function checkStartPrankedContract(bytes32 salt) public {
        Deployer deployer = new Deployer();
        address predicted =
            vm.computeCreate2Address(salt, keccak256(type(Tiny).creationCode), address(deployer));
        vm.startPrank(address(0xBEEF));
        assertEq(deployer.deploy(salt), predicted);
        vm.stopPrank();
    }

    // A prank set by the deployer applies to its CREATE2, which is routed.
    function checkContractPrank(bytes32 salt) public {
        Deployer deployer = new Deployer();
        address predicted =
            vm.computeCreate2Address(salt, keccak256(type(Tiny).creationCode), address(0xBEEF));
        assertEq(deployer.prankDeploy(salt), predicted);
    }

    // A prank the deployer leaves active routes its later CREATE2.
    function checkLeakedPrank(bytes32 salt) public {
        Deployer deployer = new Deployer();
        deployer.leakPrank();
        address predicted =
            vm.computeCreate2Address(salt, keccak256(type(Tiny).creationCode), address(deployer));
        assertEq(deployer.deploy(salt), predicted);
    }
}
"#,
    );

    assert_symbolic_witness(cmd.args(symbolic_contract("SymbolicCreate2Factory")))
    .failure()
    .stdout_eq(str![[r#"
...
Ran 6 tests for test/SymbolicCreate2Factory.t.sol:SymbolicCreate2Factory
[FAIL: incomplete symbolic execution (Stuck): unsupported symbolic execution feature: CREATE2 through the CREATE2 factory with `always_use_create_2_factory`] checkContractPrank(bytes32) ([METRICS])
[PASS] checkFromContract(bytes32) ([METRICS])
[FAIL: incomplete symbolic execution (Stuck): unsupported symbolic execution feature: CREATE2 through the CREATE2 factory with `always_use_create_2_factory`] checkFromTest(bytes32) ([METRICS])
[FAIL: incomplete symbolic execution (Stuck): unsupported symbolic execution feature: CREATE2 through the CREATE2 factory with `always_use_create_2_factory`] checkLeakedPrank(bytes32) ([METRICS])
[PASS] checkPrankedContract(bytes32) ([METRICS])
[PASS] checkStartPrankedContract(bytes32) ([METRICS])
Suite result: FAILED. 3 passed; 3 failed; 0 skipped; [ELAPSED]
...
"#]]);
}

#[forgetest_init]
fn symbolic_create_starts_with_empty_storage(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicCreateStorage.t.sol",
        r#"
import "forge-std/Test.sol";

contract StoredChild {
    uint256 public slot0;
    uint256 public seen;

    constructor() {
        seen = ~slot0;
    }

    function clearAndRevert() external {
        slot0 = 0;
        revert();
    }
}

contract StoredFactory is Test {
    function create() external {
        new StoredChild();
    }

    function create2() external {
        new StoredChild{salt: 0}();
    }

    function storeAndCreate2(address child, uint256 value) external {
        vm.store(child, 0, bytes32(value));
        new StoredChild{salt: 0}();
    }

    function restoreAndCreate2(uint256 snapshot) external {
        vm.revertToState(snapshot);
        new StoredChild{salt: 0}();
    }

    function storeAndRevert(address child) external {
        vm.store(child, 0, 0);
        revert();
    }

    function revertStoreAndCreate2(address stored) external {
        try this.storeAndRevert(stored) {} catch {}
        new StoredChild{salt: 0}();
    }

    function loadAndCreate2(address loaded, address child) external {
        vm.load(loaded, 0);
        if (loaded == child) new StoredChild{salt: 0}();
    }

    function create2AndRevert() external {
        new StoredChild{salt: 0}();
        revert();
    }

    function retryCreate2() external {
        try this.create2AndRevert() {} catch {}
        new StoredChild{salt: 0}();
    }

    function callAndCreate2(address child) external {
        vm.etch(child, type(StoredChild).runtimeCode);
        try StoredChild(child).clearAndRevert() {} catch {}
        vm.etch(child, "");
        new StoredChild{salt: 0}();
    }
}

contract SymbolicCreateStorage is Test {
    StoredFactory factory = new StoredFactory();
    StoredFactory arbitrary = new StoredFactory();

    function setUp() public {
        vm.setArbitraryStorage(store(create2Address(address(arbitrary)), 1));
        store(create2Address(address(this)), 1);
    }

    function create2Address(address deployer) internal pure returns (address) {
        return vm.computeCreate2Address(0, keccak256(type(StoredChild).creationCode), deployer);
    }

    function store(address child, uint256 value) internal returns (address) {
        vm.store(child, 0, bytes32(value));
        return child;
    }

    function storeAtNext(address deployer, uint256 value) internal returns (address) {
        return store(vm.computeCreateAddress(deployer, vm.getNonce(deployer)), value);
    }

    function assertStored(address child, uint256 value) internal view {
        assert(StoredChild(child).slot0() == value);
        assert(StoredChild(child).seen() == ~value);
    }

    function create2() external {
        new StoredChild{salt: 0}();
    }

    function snapshotAndRestore() external {
        vm.revertToState(vm.snapshotState());
    }

    function checkCreate(uint256 value) public {
        address child = storeAtNext(address(this), value);
        new StoredChild();
        assertStored(child, 0);
    }

    function checkDeployCode(uint256 value) public {
        address child = storeAtNext(address(this), value);
        vm.deployCode("SymbolicCreateStorage.t.sol:StoredChild");
        assertStored(child, 0);
    }

    function checkFactoryCreate(uint256 value) public {
        address child = storeAtNext(address(factory), value);
        factory.create();
        assertStored(child, 0);
    }

    // A slot that an earlier call loaded is not kept.
    function checkFactoryCreate2(uint256 value) public {
        address child = store(create2Address(address(factory)), value);
        factory.loadAndCreate2(child, address(0));
        factory.create2();
        assertStored(child, 0);
    }

    function checkFactoryCreate2KeepsValue(uint256 value) public {
        address child = store(create2Address(address(factory)), value);
        factory.create2();
        assertStored(child, value);
    }

    function checkFactoryRetryCreate2(uint256 value) public {
        address child = store(create2Address(address(factory)), value);
        factory.retryCreate2();
        assertStored(child, 0);
    }

    // Forge draws no value for a slot that vm.store wrote.
    function checkArbitraryStorage(uint256 value) public {
        address child = store(create2Address(address(arbitrary)), value);
        arbitrary.create2();
        assertStored(child, 0);
    }

    // Restoring a snapshot in a call replaces the state of the transaction that made the call.
    function checkCreate2AfterRestoreInCall(uint256 value) public {
        address child = store(create2Address(address(this)), value);
        this.snapshotAndRestore();
        new StoredChild{salt: 0}();
        assertStored(child, 0);
    }

    // The checks below create the contract in the transaction that stored the value.
    function checkCreate2(uint256 value) public {
        address child = store(create2Address(address(this)), value);
        factory.create();
        new StoredChild{salt: 0}();
        assertStored(child, value);
    }

    function checkFactoryStoreAndCreate2(uint256 value) public {
        address child = store(create2Address(address(factory)), ~value);
        factory.storeAndCreate2(child, value);
        assertStored(child, value);
    }

    function checkFactoryRestoreAndCreate2(uint256 value) public {
        address child = store(create2Address(address(factory)), value);
        factory.restoreAndCreate2(vm.snapshotState());
        assertStored(child, value);
    }

    /// forge-config: default.isolate = false
    function checkFactoryCreate2WithoutIsolation(uint256 value) public {
        address child = store(create2Address(address(factory)), value);
        factory.create2();
        assertStored(child, value);
    }

    // The test's transaction holds zero for the slot it loaded, for which vm.load draws no value.
    function checkArbitraryStorageAfterLoad() public {
        address child = create2Address(address(arbitrary));
        bytes32 value = vm.load(child, bytes32(uint256(2)));
        arbitrary.create2();
        assert(vm.load(child, bytes32(uint256(2))) == value);
    }

    // What a reverted call loaded as its own transaction does not count for its caller's.
    function checkCreate2AfterRevertedCall() public {
        address child = create2Address(address(this));
        try factory.storeAndRevert(child) {} catch {}
        new StoredChild{salt: 0}();
        assertStored(child, 0);
    }

    // Forge keeps the slot in the checks below, since the creating transaction loaded it before.
    function checkCreate2AfterLoad(bytes32 salt) public {
        vm.load(create2Address(address(this)), 0);
        assert(new StoredChild{salt: salt}().slot0() == 0);
    }

    function checkCreate2AfterLoadInCall() public {
        address child = create2Address(address(this));
        factory.loadAndCreate2(child, address(0));
        new StoredChild{salt: 0}();
        assertStored(child, 0);
    }

    function checkFactoryCreate2AfterLoad(address loaded) public {
        vm.assume(uint160(loaded) > 0xffff && loaded != address(this) && loaded != address(factory));
        address child = create2Address(address(factory));
        factory.loadAndCreate2(store(loaded, 1), child);
        if (loaded == child) assertStored(child, 0);
    }

    function checkFactoryCreate2AfterRevertedStore(address stored) public {
        vm.assume(uint160(stored) > 0xffff);
        address child = store(create2Address(address(factory)), 1);
        factory.revertStoreAndCreate2(stored);
        if (stored == child) assertStored(child, 0);
    }

    function checkFactoryCreate2AfterRevertedSstore(uint256 value) public {
        address child = store(create2Address(address(factory)), value);
        factory.callAndCreate2(child);
        assertStored(child, 0);
    }

    // The test's transaction, which created the contract first, gets its storage back.
    function checkCreate2Again(uint256 value) public {
        address child = store(create2Address(address(this)), value);
        new StoredChild{salt: 0}();
        vm.etch(child, "");
        vm.resetNonce(child);
        this.create2();
        assertStored(child, value);
    }
}
"#,
    );

    // As in Forge, only the transaction that creates the contract can store to it before.
    assert_symbolic_witness(cmd.args(symbolic_contract("SymbolicCreateStorage")))
        .failure()
        .stdout_eq(str![[r#"
...
Ran 20 tests for test/SymbolicCreateStorage.t.sol:SymbolicCreateStorage
[PASS] checkArbitraryStorage(uint256) ([METRICS])
[FAIL: incomplete symbolic execution (Stuck): unsupported symbolic execution feature: symbolic contract creation at an address whose storage was loaded before] checkArbitraryStorageAfterLoad() ([METRICS])
[PASS] checkCreate(uint256) ([METRICS])
[PASS] checkCreate2(uint256) ([METRICS])
[FAIL: incomplete symbolic execution (Stuck): unsupported symbolic execution feature: symbolic contract creation at an address whose storage was loaded before] checkCreate2AfterLoad(bytes32) ([METRICS])
[FAIL: incomplete symbolic execution (Stuck): unsupported symbolic execution feature: symbolic contract creation at an address whose storage was loaded before] checkCreate2AfterLoadInCall() ([METRICS])
[PASS] checkCreate2AfterRestoreInCall(uint256) ([METRICS])
[PASS] checkCreate2AfterRevertedCall() ([METRICS])
[FAIL: incomplete symbolic execution (Stuck): unsupported symbolic execution feature: symbolic isolated call that creates a contract again at an address with storage] checkCreate2Again(uint256) ([METRICS])
[PASS] checkDeployCode(uint256) ([METRICS])
[PASS] checkFactoryCreate(uint256) ([METRICS])
[PASS] checkFactoryCreate2(uint256) ([METRICS])
[FAIL: incomplete symbolic execution (Stuck): unsupported symbolic execution feature: symbolic contract creation at an address whose storage was loaded before] checkFactoryCreate2AfterLoad(address) ([METRICS])
[FAIL: incomplete symbolic execution (Stuck): unsupported symbolic execution feature: symbolic contract creation at an address whose storage was loaded before] checkFactoryCreate2AfterRevertedSstore(uint256) ([METRICS])
[FAIL: incomplete symbolic execution (Stuck): unsupported symbolic execution feature: symbolic contract creation at an address whose storage was loaded before] checkFactoryCreate2AfterRevertedStore(address) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkFactoryCreate2KeepsValue(uint256) ([METRICS])
[PASS] checkFactoryCreate2WithoutIsolation(uint256) ([METRICS])
[PASS] checkFactoryRestoreAndCreate2(uint256) ([METRICS])
[PASS] checkFactoryRetryCreate2(uint256) ([METRICS])
[PASS] checkFactoryStoreAndCreate2(uint256) ([METRICS])
Suite result: FAILED. 12 passed; 8 failed; 0 skipped; [ELAPSED]
...
"#]]);
}

#[forgetest_init]
fn symbolic_create_drops_storage_of_earlier_invariant_calls(prj: _, cmd: _) {
    prj.update_config(|config| config.invariant.runs = 0);
    prj.add_test(
        "SymbolicInvariantCreateStorage.t.sol",
        r#"
import "forge-std/Test.sol";

contract StoredInvariantChild {
    uint256 public slot0;
    uint256 public seen;

    constructor() {
        seen = slot0;
    }
}

contract DestroyedInvariantChild {
    constructor() {
        selfdestruct(payable(msg.sender));
    }
}

contract StoredInvariantHandler is Test {
    address public child =
        vm.computeCreate2Address(0, keccak256(type(StoredInvariantChild).creationCode), address(this));
    address public destroyed;
    bool public restored;
    uint256 snapshot;

    function store() external {
        require(child.code.length == 0);
        vm.store(child, 0, bytes32(uint256(1)));
        destroyed = address(new DestroyedInvariantChild{salt: 0}());
        snapshot = vm.snapshotState();
    }

    function create(bool restore) external {
        if (restore) require(vm.revertToState(snapshot));
        restored = restore;
        new StoredInvariantChild{salt: 0}();
    }
}

contract SymbolicInvariantCreateStorage is Test {
    StoredInvariantHandler handler;

    function setUp() public {
        handler = new StoredInvariantHandler();
        bytes4[] memory selectors = new bytes4[](2);
        selectors[0] = handler.store.selector;
        selectors[1] = handler.create.selector;
        targetSelector(FuzzSelector({addr: address(handler), selectors: selectors}));
        targetContract(address(handler));
        targetSender(address(this));
    }

    /// forge-config: default.symbolic.invariant_depth = 2
    function invariant_newContractIsEmpty() public view {
        StoredInvariantChild child = StoredInvariantChild(handler.child());
        if (address(child).code.length == 0) return;
        assert(child.slot0() == 0);
        assert(child.seen() == 0);
        // The self-destruct that was pending in the restored snapshot no longer deletes the account.
        if (handler.restored()) assert(vm.getNonce(handler.destroyed()) == 1);
    }
}
"#,
    );

    let name = "invariant_newContractIsEmpty";
    let output = cmd.args(symbolic_test_json(name)).assert_success().get_output().stdout.clone();
    let result = json_test_result(&output, &format!("{name}()"));
    assert_eq!(result["symbolic"]["status"], "pass", "{}", result["symbolic"]["incomplete"]);
}

// A free user may be at the constant address of a CREATE2. A balance there does not block the
// creation, which keeps it, while a nonce does.
#[forgetest_init]
fn symbolic_create2_at_address_of_free_user(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicCreateAtUser.t.sol",
        r#"
import {Test} from "forge-std/Test.sol";

contract UserChild {
    uint256 public x = 1;
}

contract UserFactory {
    function make() external returns (UserChild) {
        return new UserChild{salt: 0}();
    }
}

contract SymbolicCreateAtUser is Test {
    UserFactory factory;

    function setUp() public {
        factory = new UserFactory();
    }

    function checkBalance(address user) public {
        vm.deal(user, 1 ether);
        assertEq(address(factory.make()).balance, 0);
    }

    function checkCreates(address user) public {
        vm.deal(user, 1 ether);
        assertEq(factory.make().x(), 1);
    }

    function checkNonce(address user) public {
        vm.assume(user.code.length == 0);
        vm.setNonce(user, 5);
        try factory.make() returns (UserChild child) {
            assertEq(child.x(), 1);
        } catch {
            assert(false);
        }
    }

    function checkOtherUser(address user) public {
        address child =
            vm.computeCreate2Address(0, keccak256(type(UserChild).creationCode), address(factory));
        vm.assume(user != child);
        vm.deal(user, 1 ether);
        assertEq(address(factory.make()), child);
        assertEq(child.balance, 0);
    }
}
"#,
    );

    assert_symbolic_witness(cmd.args(symbolic_contract("SymbolicCreateAtUser")))
        .failure()
        .stdout_eq(str![[r#"
...
Ran 4 tests for test/SymbolicCreateAtUser.t.sol:SymbolicCreateAtUser
[FAIL: assertion failed: 1000000000000000000 != 0; counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkBalance(address) ([METRICS])
[PASS] checkCreates(address) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkNonce(address) ([METRICS])
[PASS] checkOtherUser(address) ([METRICS])
...
"#]]);
}
