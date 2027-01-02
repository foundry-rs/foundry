use super::symbolic_helpers::{
    assert_symbolic, assert_symbolic_engine_witness, assert_symbolic_witness, json_test_result,
    read_artifact_ref, symbolic_contract, symbolic_contract_json, symbolic_test,
    symbolic_test_json,
};
use alloy_primitives::{U256, address};
use anvil::{NodeConfig, spawn};
use foundry_test_utils::{forgetest_init, rpc, snapbox::IntoData, str, util::OutputExt};

#[cfg(unix)]
use std::{ffi::OsStr, os::unix::ffi::OsStrExt};

// A value transfer reverts when the sender is short, which matches `vm.assumeNoRevert`, and
// saturates the recipient balance, as does a `SELFDESTRUCT` beneficiary.
// Cheatcodes that shape external calls: prank, expectRevert, mockFunction and assumeNoRevert.
// BLOCKHASH with symbolic block numbers and `vm.setBlockhash` with concrete and symbolic hashes.
#[forgetest_init]
fn symbolic_cheatcodes_accept_symbolic_arguments(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicAddressCheatcodes.t.sol",
        r#"
import "forge-std/Test.sol";

contract SymbolicAddressCheatcodes is Test {
    function checkSymbolicDealStoreLoadAndNonce(address who, bytes32 value) public {
        // Not address(0) or a precompile, where `vm.etch` and `vm.store` revert.
        vm.assume(uint160(who) > 0x100);
        vm.assume(who != address(this));
        vm.assume(who != address(vm));
        // `who` may be a known account, such as the sender or a system contract.
        vm.assume(vm.getNonce(who) == 0 && who.code.length == 0);

        vm.deal(who, 11);
        assertEq(who.balance, 11);

        bytes32 slot = bytes32(uint256(1));
        vm.store(who, slot, value);
        assertEq(vm.load(who, slot), value);

        assertEq(vm.getNonce(who), 0);
        vm.setNonceUnsafe(who, 5);
        assertEq(vm.getNonce(who), 5);
        vm.resetNonce(who);
        assertEq(vm.getNonce(who), 0);
    }

    function checkSymbolicEtch(address who) public {
        // Not address(0) or a precompile, where `vm.etch` and `vm.store` revert.
        vm.assume(uint160(who) > 0x100);
        vm.assume(who != address(this));
        vm.assume(who != address(vm));

        vm.etch(who, hex"00");
        assertEq(who.code.length, 1);
    }

    function checkSymbolicResetDelegatedNonce(address who, address delegate) public {
        // Not address(0) or a precompile, where `vm.etch` and `vm.store` revert.
        vm.assume(uint160(who) > 0x100);
        vm.assume(who != address(this));
        vm.assume(who != address(vm));

        vm.etch(who, abi.encodePacked(hex"ef0100", delegate));
        vm.setNonceUnsafe(who, 5);
        vm.resetNonce(who);
        assertEq(vm.getNonce(who), 0);

        vm.etch(who, abi.encodePacked(hex"600000", delegate));
        vm.setNonceUnsafe(who, 5);
        vm.resetNonce(who);
        assertEq(vm.getNonce(who), 1);
    }

    function checkSymbolicResetNonceCodePrefix(address who, address delegate, bytes3 prefix)
        public
    {
        // Not address(0) or a precompile, where `vm.etch` and `vm.store` revert.
        vm.assume(uint160(who) > 0x100);
        vm.assume(who != address(this));
        vm.assume(who != address(vm));

        vm.assume(bytes2(prefix) != hex"ef01");
        vm.etch(who, abi.encodePacked(prefix, delegate));
        vm.setNonceUnsafe(who, 5);
        vm.resetNonce(who);
        assertEq(vm.getNonce(who), 1);
    }

    function checkSymbolicResetNonceDelegationPrefix(address who, address delegate, bytes3 prefix)
        public
    {
        // Not address(0) or a precompile, where `vm.etch` and `vm.store` revert.
        vm.assume(uint160(who) > 0x100);
        vm.assume(who != address(this));
        vm.assume(who != address(vm));

        vm.assume(prefix == hex"ef0100");
        vm.etch(who, abi.encodePacked(prefix, delegate));
        vm.setNonceUnsafe(who, 5);
        vm.resetNonce(who);
        assertEq(vm.getNonce(who), 0);
    }
}
"#,
    );

    prj.add_test(
        "SymbolicBalance.t.sol",
        r#"
import "forge-std/Test.sol";

contract SymbolicBalance is Test {
    function checkSymbolicBalance(address who) public {
        address funded = address(0xBEEF);
        vm.assume(who == funded || who == address(0xDEAD));
        vm.deal(funded, 123);

        uint256 expected = who == funded ? 123 : 0;
        assertEq(who.balance, expected);
    }

    function checkHighBitsBalance(uint256 w) public {
        address funded = address(0xBEEF);
        vm.deal(funded, 123);
        vm.assume(w >> 160 != 0);
        vm.assume(address(uint160(w)) == funded);

        uint256 found;
        assembly {
            found := balance(w)
        }
        assertEq(found, 123);
    }
}
"#,
    );

    prj.add_test(
        "SymbolicExtcodeSize.t.sol",
        r#"
import "forge-std/Test.sol";

contract SymbolicExtcodeSize is Test {
    function checkSymbolicCodeLength(address who) public {
        address coded = address(0xC0DE);
        // Forge gives the cheatcode address the one-byte code 0x00, but leaves the symbolic-VM
        // compatibility address empty, also once it holds ETH.
        address compat = 0xF3993A62377BCd56AE39D773740A5390411E8BC9;
        vm.assume(who == coded || who == address(0xDEAD) || who == address(vm) || who == compat);
        vm.etch(coded, hex"60006000");
        vm.deal(compat, 1);

        uint256 expected = who == coded ? 4 : who == address(vm) ? 1 : 0;
        assertEq(who.code.length, expected);
    }

    // The EVM reads only the low 160 bits of an address operand.
    function checkHighBitsCodeLength(uint256 w) public {
        address coded = address(0xC0DE);
        vm.etch(coded, hex"60006000");
        vm.assume(w >> 160 != 0);
        vm.assume(address(uint160(w)) == coded);

        uint256 size;
        assembly {
            size := extcodesize(w)
        }
        assertEq(size, 4);
    }
}
"#,
    );

    prj.add_test(
        "SymbolicExtcodeHash.t.sol",
        r#"
import "forge-std/Test.sol";

contract SymbolicExtcodeHash is Test {
    function checkSymbolicCodeHash(address who) public {
        address coded = address(0xC0DE);
        address compat = 0xF3993A62377BCd56AE39D773740A5390411E8BC9;
        vm.assume(who == coded || who == address(0xDEAD) || who == address(vm) || who == compat);
        vm.etch(coded, hex"60006000");
        vm.deal(compat, 1);

        bytes32 expected = who == coded
            ? keccak256(hex"60006000")
            : who == address(vm)
                ? keccak256(abi.encodePacked(address(vm)))
                : who == compat ? keccak256("") : bytes32(0);
        assertEq(who.codehash, expected);
    }

    // EIP-161: an account that is empty again has no code hash.
    function checkEmptiedCodeHash() public {
        address who = address(0xA11CE);
        vm.deal(who, 1);
        vm.deal(who, 0);
        assertEq(who.codehash, bytes32(0));
        vm.etch(who, hex"00");
        vm.etch(who, "");
        assertEq(who.codehash, bytes32(0));
    }

    function checkSymbolicBalanceCodeHash(uint256 amount) public {
        address who = address(0xA11CE);
        vm.deal(who, amount);
        assertEq(who.codehash, amount == 0 ? bytes32(0) : keccak256(""));
    }
}
"#,
    );

    prj.add_test(
        "SymbolicExtcodeCopy.t.sol",
        r#"
import "forge-std/Test.sol";

contract SymbolicExtcodeCopy is Test {
    function checkSymbolicExtcodeCopy(address who) public {
        address coded = address(0xC0DE);
        vm.assume(who == coded || who == address(0xDEAD));
        vm.etch(coded, hex"60016002");

        bytes32 copied;
        assembly {
            extcodecopy(who, 0x80, 0, 4)
            copied := mload(0x80)
        }

        bytes32 expected = who == coded ? bytes32(hex"6001600200000000000000000000000000000000000000000000000000000000") : bytes32(0);
        assertEq(copied, expected);
    }
}
"#,
    );

    prj.add_test(
        "SymbolicConstrainedCheatcodes.t.sol",
        r#"
import "forge-std/Test.sol";

contract SymbolicConstrainedCheatcodes is Test {
    function checkConstrainedDeal(address target, uint256 amount) public {
        vm.assume(target == address(0xbeef));
        vm.assume(amount == 7);

        vm.deal(target, amount);

        assertEq(address(0xbeef).balance, 7);
    }

    function checkSymbolicDealValueFundsCall(uint256 amount) public {
        address recipient = address(0xbeef);

        vm.deal(address(this), amount);
        assertEq(address(this).balance, amount);

        (bool ok,) = recipient.call{value: amount}("");

        assertTrue(ok);
        assertEq(recipient.balance, amount);
        assertEq(address(this).balance, 0);
    }

    function checkSymbolicDealInsufficientFunds(uint256 amount) public {
        vm.assume(amount < type(uint256).max);
        address recipient = address(0xbeef);

        vm.deal(address(this), amount);

        (bool ok,) = recipient.call{value: amount + 1}("");

        assertFalse(ok);
        assertEq(address(this).balance, amount);
        assertEq(recipient.balance, 0);
    }

    function checkConstrainedRandomBytes(uint16 len) public {
        vm.assume(len == 3);

        bytes memory data = vm.randomBytes(len);

        assertEq(data.length, 3);
    }
}
"#,
    );

    prj.add_test(
        "SymbolicCheatcodeInputSize.t.sol",
        r#"
import "forge-std/Test.sol";

contract SymbolicCheatcodeInputSize is Test {
    function checkLowLevelAssumeSize(uint256 size, bool condition) public {
        vm.assume(size >= 36);
        vm.assume(size <= 68);

        bytes memory data = abi.encodeWithSelector(bytes4(keccak256("assume(bool)")), condition);
        address cheatcode = address(vm);
        bool ok;
        assembly {
            ok := call(gas(), cheatcode, 0, add(data, 32), size, 0, 0)
        }

        // A rejected assumption reverts the cheatcode call, as in Forge.
        assertEq(ok, condition);
    }

    // Forge fails to decode calldata shorter than the ABI arguments or with an unknown selector,
    // so the call returns false with the decoder's error.
    function checkShortCheatcodeCallFails() public {
        (bool ok, bytes memory data) = address(vm).call(abi.encodePacked(vm.deal.selector, uint256(uint160(address(0xB0B)))));
        assertFalse(ok);
        assertEq(
            data,
            abi.encodeWithSignature(
                "CheatcodeError(string)", "ABI decoding failed: buffer overrun while deserializing"
            )
        );
        (ok,) = address(vm).call(abi.encodePacked(vm.assume.selector, uint8(1)));
        assertFalse(ok);
        (ok, data) = address(vm).call(hex"deadbeef");
        assertFalse(ok);
        assertEq(
            data,
            abi.encodeWithSignature(
                "CheatcodeError(string)",
                "unknown cheatcode with selector 0xdeadbeef; you may have a mismatch between the `Vm` interface (likely in `forge-std`) and the `forge` version"
            )
        );
    }
}
"#,
    );

    prj.add_test(
        "SymbolicRecordedLogs.t.sol",
        r#"
import "forge-std/Test.sol";

contract SymbolicLogEmitter {
    event Helper(uint256 indexed topic, bytes data);

    function ok(uint256 topic, bytes memory data) external {
        emit Helper(topic, data);
    }

    function fail(uint256 topic, bytes memory data) external {
        emit Helper(topic, data);
        revert();
    }

    function drainAndFail(uint256 topic, bytes memory data) external {
        Vm(address(uint160(uint256(keccak256("hevm cheat code"))))).getRecordedLogs();
        emit Helper(topic, data);
        revert();
    }

    function drainJsonAndFail(uint256 topic, bytes memory data) external {
        Vm(address(uint160(uint256(keccak256("hevm cheat code"))))).getRecordedLogsJson();
        emit Helper(topic, data);
        revert();
    }

    function resetAndFail(uint256 topic, bytes memory data) external {
        Vm(address(uint160(uint256(keccak256("hevm cheat code"))))).recordLogs();
        emit Helper(topic, data);
        revert();
    }
}

contract SymbolicRevertingLogConstructor {
    event ConstructorLog();

    constructor() {
        emit ConstructorLog();
        revert();
    }
}

contract SymbolicRecordedLogs is Test {
    event Local(uint256 indexed topic, bytes data);

    SymbolicLogEmitter emitter;

    function setUp() public {
        emitter = new SymbolicLogEmitter();
    }

    /// forge-config: default.symbolic.array_lengths = [2]
    function checkRecordedLogs(uint256 topic, bytes memory data) public {
        vm.recordLogs();

        emit Local(topic, data);
        emitter.ok(topic + 1, data);
        try emitter.fail(topic + 2, data) {} catch {}

        Vm.Log[] memory logs = vm.getRecordedLogs();
        assertEq(logs.length, 2);

        assertEq(logs[0].topics.length, 2);
        assertEq(logs[0].topics[0], keccak256("Local(uint256,bytes)"));
        assertEq(logs[0].topics[1], bytes32(topic));
        assertEq(logs[0].emitter, address(this));

        bytes memory localData = abi.decode(logs[0].data, (bytes));
        assert(keccak256(localData) == keccak256(data));

        assertEq(logs[1].topics.length, 2);
        assertEq(logs[1].topics[0], keccak256("Helper(uint256,bytes)"));
        assertEq(logs[1].topics[1], bytes32(topic + 1));
        assertEq(logs[1].emitter, address(emitter));

        Vm.Log[] memory drained = vm.getRecordedLogs();
        assertEq(drained.length, 0);
    }

    /// forge-config: default.symbolic.array_lengths = [2]
    function checkRecordedLogsJson(uint256 topic, bytes memory data) public {
        vm.recordLogs();
        emit Local(topic, data);

        string memory json = vm.getRecordedLogsJson();
        assert(bytes(json).length > 0);

        Vm.Log[] memory drained = vm.getRecordedLogs();
        assertEq(drained.length, 0);
    }

    function checkRecordedRevertedCreate() public {
        vm.recordLogs();
        try new SymbolicRevertingLogConstructor() {} catch {}

        Vm.Log[] memory logs = vm.getRecordedLogs();
        assertEq(logs.length, 0);
    }

    function checkRecordedLogsDrainInRevertedCall(uint256 topic, bytes memory data) public {
        vm.recordLogs();
        emit Local(topic, data);
        try emitter.drainAndFail(topic + 1, data) {} catch {}
        assertEq(vm.getRecordedLogs().length, 0);

        emit Local(topic, data);
        try emitter.drainJsonAndFail(topic + 1, data) {} catch {}
        assertEq(vm.getRecordedLogs().length, 0);

        emit Local(topic, data);
        try emitter.resetAndFail(topic + 1, data) {} catch {}
        assertEq(vm.getRecordedLogs().length, 0);
    }
}
"#,
    );

    prj.add_test(
        "SymbolicUnpinnedCallValue.t.sol",
        r#"
import "forge-std/Test.sol";

interface IValueTarget {
    function ping(uint256 input) external payable returns (uint256);
}

contract ValueTarget {
    function ping(uint256 input) external payable returns (uint256) {
        return input + msg.value;
    }
}

contract SymbolicUnpinnedCallValue is Test {
    ValueTarget target;

    function setUp() public {
        target = new ValueTarget();
    }

    function checkExpectCallAllowsSymbolicValue(uint8 amount) public {
        vm.assume(amount <= 1);
        vm.deal(address(this), 1);

        vm.expectCall(
            address(target),
            abi.encodeWithSelector(ValueTarget.ping.selector, uint256(7))
        );

        assertEq(target.ping{value: amount}(7), 7 + amount);
    }

    function checkMockCallAllowsSymbolicValue(uint8 amount) public {
        vm.assume(amount <= 1);
        address mocked = address(0xBEEF);

        vm.mockCall(
            mocked,
            abi.encodeWithSelector(IValueTarget.ping.selector, uint256(3)),
            abi.encode(uint256(44))
        );

        assertEq(IValueTarget(mocked).ping{value: amount}(3), 44);
    }
}
"#,
    );

    prj.add_test(
        "SymbolicBoundSkip.t.sol",
        r#"
import "forge-std/Test.sol";

interface SymbolicVmCompat {
    enum CallerMode {
        None,
        Broadcast,
        RecurrentBroadcast,
        Prank,
        RecurrentPrank
    }

    enum ForgeContext {
        TestGroup,
        Test,
        Coverage,
        Snapshot,
        ScriptGroup,
        ScriptDryRun,
        ScriptBroadcast,
        ScriptResume,
        Unknown
    }

    function readCallers() external view returns (CallerMode callerMode, address msgSender, address txOrigin);
    function isContext(ForgeContext context) external view returns (bool result);
}

contract CallerReader {
    SymbolicVmCompat constant COMPAT = SymbolicVmCompat(address(uint160(uint256(keccak256("hevm cheat code")))));
    SymbolicVmCompat.CallerMode public constructedMode;

    constructor() {
        (constructedMode,,) = COMPAT.readCallers();
    }

    function read() external returns (SymbolicVmCompat.CallerMode, address, address) {
        return COMPAT.readCallers();
    }

    // Like Forge, `vm.stopPrank` in a callee ends only the callee's prank.
    function readAfterStopPrank() external returns (SymbolicVmCompat.CallerMode, address, address) {
        Vm(address(COMPAT)).stopPrank();
        return COMPAT.readCallers();
    }
}

contract SymbolicBoundSkip is Test {
    CallerReader reader = new CallerReader();

    function externalNoop() external {}

    function checkBoundSkipAndGasNoops(uint256 x, int256 y) public {
        vm.pauseGasMetering();
        vm.resumeGasMetering();
        vm.resetGasMetering();
        vm.assume(x >= 10 && x <= 12);
        uint256 bounded = vm.bound(x, 10, 12);
        assertGe(bounded, 10);
        assertLe(bounded, 12);

        vm.assume(y >= -3 && y <= 3);
        int256 signedBounded = vm.bound(y, -3, 3);
        assertGe(signedBounded, -3);
        assertLe(signedBounded, 3);

        vm.skip(x == 42);
        assertTrue(x != 42);
    }

    function checkVmCompatibilityTail() public {
        SymbolicVmCompat compat = SymbolicVmCompat(address(vm));
        SymbolicVmCompat.CallerMode mode;
        address sender;
        address origin;
        (mode, sender, origin) = compat.readCallers();
        assertEq(uint256(mode), uint256(SymbolicVmCompat.CallerMode.None));
        assertEq(sender, tx.origin);
        assertEq(origin, tx.origin);
        (mode, sender,) = reader.read();
        assertEq(uint256(mode), uint256(SymbolicVmCompat.CallerMode.None));
        assertEq(sender, tx.origin);

        vm.prank(address(0xB0B));
        (mode, sender,) = compat.readCallers();
        assertEq(uint256(mode), uint256(SymbolicVmCompat.CallerMode.Prank));
        assertEq(sender, address(0xB0B));
        vm.stopPrank();
        vm.prank(address(0xB0B), address(0xA11CE));
        (mode, sender, origin) = reader.read();
        assertEq(uint256(mode), uint256(SymbolicVmCompat.CallerMode.Prank));
        assertEq(sender, address(0xB0B));
        assertEq(origin, address(0xA11CE));
        vm.prank(address(0xB0B));
        (mode,,) = reader.readAfterStopPrank();
        assertEq(uint256(mode), uint256(SymbolicVmCompat.CallerMode.Prank));
        vm.prank(address(0xB0B));
        assertEq(uint256(new CallerReader().constructedMode()), uint256(SymbolicVmCompat.CallerMode.Prank));

        vm.startPrank(address(0xCAFE));
        (mode, sender,) = compat.readCallers();
        assertEq(uint256(mode), uint256(SymbolicVmCompat.CallerMode.RecurrentPrank));
        assertEq(sender, address(0xCAFE));
        (mode, sender,) = reader.read();
        assertEq(uint256(mode), uint256(SymbolicVmCompat.CallerMode.RecurrentPrank));
        assertEq(sender, address(0xCAFE));
        vm.stopPrank();

        assertTrue(vm.isPersistent(address(this)));
        assertTrue(vm.isPersistent(msg.sender));
        assertTrue(vm.isPersistent(address(vm)));
        assertFalse(vm.isPersistent(address(reader)));
        vm.allowCheatcodes(address(this));
        vm.makePersistent(address(this));
        assertTrue(vm.isPersistent(address(this)));
        address[] memory accounts = new address[](1);
        accounts[0] = address(0xBEEF);
        vm.makePersistent(accounts);
        assertTrue(vm.isPersistent(address(0xBEEF)));
        vm.revokePersistent(address(this));
        vm.revokePersistent(accounts);
        assertFalse(vm.isPersistent(address(this)));
        assertFalse(vm.isPersistent(address(0xBEEF)));

        vm.label(address(this), "self");
        assertEq(vm.getLabel(address(this)), "self");
        vm.snapshotValue("value", 1);
        vm.snapshotValue("group", "value", 1);
        vm.cool(address(this));
        vm.warmSlot(address(this), bytes32(uint256(1)));
        vm.coolSlot(address(this), bytes32(uint256(1)));
        vm.noAccessList();
        assertEq(vm.getChainId(), block.chainid);
        assertTrue(bytes(vm.projectRoot()).length != 0);
        assertTrue(vm.unixTime() != 0);
        assertTrue(compat.isContext(SymbolicVmCompat.ForgeContext.TestGroup));
        assertTrue(compat.isContext(SymbolicVmCompat.ForgeContext.Test));
        assertFalse(compat.isContext(SymbolicVmCompat.ForgeContext.ScriptGroup));
        assertTrue(vm.isIsolateMode());
    }

    function checkRuntimeNoopsAndArrayAssertions() public {
        vm.breakpoint("symbolic");
        vm.breakpoint("symbolic", true);
        assertTrue(bytes(vm.getFoundryVersion()).length != 0);
        vm.sleep(0);
        Vm.AccessListItem[] memory access = new Vm.AccessListItem[](0);
        vm.accessList(access);

        uint256[] memory left = new uint256[](1);
        uint256[] memory right = new uint256[](1);
        left[0] = 1;
        right[0] = 1;
        assertEq(left, right);
        right[0] = 2;
        assertNotEq(left, right);

        string[] memory words = new string[](1);
        string[] memory sameWords = new string[](1);
        words[0] = "foundry";
        sameWords[0] = "foundry";
        assertEq(words, sameWords);

        assertEqDecimal(uint256(1e18), uint256(1e18), 18);
        assertEqDecimal(int256(-1e18), int256(-1e18), 18);
    }
}
"#,
    );

    prj.add_test(
        "SymbolicDeployCodeCheatcode.t.sol",
        r#"
import "forge-std/Test.sol";

/// forge-config: default.evm_version = "cancun"

interface SymbolicDeployCodeVm {
    function randomBool() external view returns (bool);
}

contract OkDeployCodeCtor {
    uint256 public value = 1;
}

contract RevertingDeployCodeCtor {
    event ConstructorLog();

    constructor() {
        emit ConstructorLog();
        require(false, "ctor");
    }
}

contract EnvBranchingDeployCodeCtor {
    SymbolicDeployCodeVm constant VM =
        SymbolicDeployCodeVm(address(uint160(uint256(keccak256("hevm cheat code")))));

    constructor() {
        if (VM.randomBool()) {
            revert("branch");
        }
    }
}

contract SelfDestructDeployCodeCtor {
    constructor() payable {
        selfdestruct(payable(msg.sender));
    }
}

contract SymbolicDeployCodeCheatcode is Test {
    string constant TARGET = "test/SymbolicDeployCodeCheatcode.t.sol";

    function checkDeployCodeExpectedRevert() public {
        vm.recordLogs();
        vm.expectRevert();
        vm.deployCode(string.concat(TARGET, ":RevertingDeployCodeCtor"));

        Vm.Log[] memory logs = vm.getRecordedLogs();
        assertEq(logs.length, 0);
    }

    function checkDeployCodeBranchingConstructor() public {
        vm.deployCode(string.concat(TARGET, ":EnvBranchingDeployCodeCtor"));
    }

    function checkDeployCodeStaticContext() public {
        (bool ok,) = address(this).staticcall(abi.encodeCall(this.helperDeployCode, ()));
        assertFalse(ok);
    }

    function helperDeployCode() external {
        vm.deployCode(string.concat(TARGET, ":OkDeployCodeCtor"));
    }

    function checkDeployCodeSelfDestructConstructor() public {
        address deployed = vm.deployCode(string.concat(TARGET, ":SelfDestructDeployCodeCtor"));
        assertEq(deployed.code.length, 0);
    }
}
"#,
    );

    prj.add_test(
        "SymbolicTransferOverflow.t.sol",
        r#"
import "forge-std/Test.sol";

contract SymbolicSelfDestructTo {
    constructor(address to) payable {
        selfdestruct(payable(to));
    }
}

contract SymbolicTransferOverflow is Test {
    address constant DST = address(0x1234);

    function checkOverflow() public {
        vm.deal(address(this), 2);
        vm.deal(DST, type(uint256).max);
        vm.assumeNoRevert();
        (bool ok, bytes memory data) = DST.call{value: 1}("");
        assertTrue(ok);
        assertEq(data.length, 0);
        assertEq(address(this).balance, 1);
        assertEq(DST.balance, type(uint256).max);

        new SymbolicSelfDestructTo{value: 1}(DST);
        assertEq(address(this).balance, 0);
        assertEq(DST.balance, type(uint256).max);
    }

    function checkSymbolicValue(uint256 value) public {
        vm.deal(address(this), 2);
        vm.deal(DST, type(uint256).max - 1);
        vm.assumeNoRevert();
        (bool ok, bytes memory data) = DST.call{value: value}("");
        assertEq(ok, value <= 2);
        assertEq(data.length == 0, value <= 2);
        assertEq(address(this).balance, ok ? 2 - value : 2);
        assertEq(DST.balance, ok && value != 0 ? type(uint256).max : type(uint256).max - 1);
    }
}
"#,
    );

    prj.add_test(
        "SymbolicPrank.t.sol",
        r#"
import "forge-std/Test.sol";

contract CallerProbe {
    function callers() external view returns (address, address) {
        return (msg.sender, tx.origin);
    }
}

contract SymbolicPrank is Test {
    CallerProbe probe;

    function setUp() public {
        probe = new CallerProbe();
    }

    function checkPrank(uint256) public {
        address alice = address(0xA11CE);
        address bob = address(0xB0B);

        vm.prank(alice);
        (address sender,) = probe.callers();
        assertEq(sender, alice);

        (sender,) = probe.callers();
        assertEq(sender, address(this));

        vm.startPrank(alice, bob);
        address origin;
        (sender, origin) = probe.callers();
        assertEq(sender, alice);
        assertEq(origin, bob);

        vm.stopPrank();
        (sender,) = probe.callers();
        assertEq(sender, address(this));
    }
}
"#,
    );

    prj.add_test(
        "SymbolicExpectRevert.t.sol",
        r#"
import "forge-std/Test.sol";

contract SymbolicExpectedReverter {
    error Custom(uint256 value);

    function failWithCustom(uint256 value) external pure {
        revert Custom(value);
    }

    function failPanic() external pure {
        assert(false);
    }
}

contract SymbolicExpectRevert is Test {
    SymbolicExpectedReverter helper;

    function setUp() public {
        helper = new SymbolicExpectedReverter();
    }

    function checkExpectRevert(uint256) public {
        vm.expectPartialRevert(SymbolicExpectedReverter.Custom.selector);
        helper.failWithCustom(7);

        vm.expectRevert(abi.encodeWithSelector(SymbolicExpectedReverter.Custom.selector, uint256(9)));
        helper.failWithCustom(9);

        vm.expectPartialRevert(bytes4(0x4e487b71));
        helper.failPanic();
    }
}
"#,
    );

    prj.add_test(
        "SymbolicMockFunction.t.sol",
        r#"
import "forge-std/Test.sol";

interface IFunctionMock {
    function value(uint256 input) external returns (uint256);
    function who(uint256 input) external returns (address);
}

contract FunctionCallee {
    function value(uint256 input) external pure returns (uint256) {
        return input + 1;
    }

    function who(uint256) external view returns (address) {
        return address(this);
    }
}

contract FunctionTarget {
    function value(uint256 input) external pure returns (uint256) {
        return input ^ 0x55;
    }

    function who(uint256) external view returns (address) {
        return address(this);
    }
}

contract SymbolicMockFunction is Test {
    FunctionCallee callee;
    FunctionTarget target;

    function setUp() public {
        callee = new FunctionCallee();
        target = new FunctionTarget();
    }

    function checkMockFunction(uint256 input) public {
        vm.mockFunction(
            address(callee),
            address(target),
            abi.encodePacked(IFunctionMock.value.selector)
        );
        assertEq(IFunctionMock(address(callee)).value(input), input ^ 0x55);

        vm.mockFunction(
            address(callee),
            address(target),
            abi.encodePacked(IFunctionMock.who.selector)
        );
        assertEq(IFunctionMock(address(callee)).who(input), address(callee));
    }
}
"#,
    );

    prj.add_test(
        "SymbolicAssumeNoRevert.t.sol",
        r#"
import "forge-std/Test.sol";

contract SymbolicAssumeNoRevertTarget {
    function maybeRevert(uint256 x) external pure {
        require(x != 7, "seven");
    }
}

contract SymbolicAssumeNoRevert is Test {
    SymbolicAssumeNoRevertTarget target;

    function setUp() public {
        target = new SymbolicAssumeNoRevertTarget();
    }

    function checkAssumeNoRevertPrunes(uint256 x) public {
        vm.assumeNoRevert();
        target.maybeRevert(x);
        assertTrue(x != 7);
    }
}
"#,
    );

    prj.add_test(
        "SymbolicBlockhash.t.sol",
        r#"
import "forge-std/Test.sol";

contract SymbolicBlockhash is Test {
    function checkSetBlockhash(uint256) public {
        bytes32 previousHash = bytes32(uint256(0x1234));
        vm.roll(300);
        vm.setBlockhash(299, previousHash);
        vm.setBlockhash(300, bytes32(uint256(0xdead)));
        vm.setBlockhash(43, bytes32(uint256(0xbeef)));

        assertEq(blockhash(299), previousHash);
        assertEq(blockhash(300), bytes32(0));
        assertEq(blockhash(43), bytes32(0));

        // Like Forge, the BLOCKHASH window applies when reading, not when setting.
        vm.roll(301);
        assertEq(blockhash(300), bytes32(uint256(0xdead)));
        vm.roll(299);
        assertEq(blockhash(43), bytes32(uint256(0xbeef)));

        (bool ok, bytes memory data) = address(vm).call(
            abi.encodeWithSignature("setBlockhash(uint256,bytes32)", 300, previousHash)
        );
        assertFalse(ok);
        assertEq(
            data,
            abi.encodeWithSignature(
                "CheatcodeError(string)",
                "vm.setBlockhash: block number must be less than or equal to the current block number"
            )
        );
    }
}
"#,
    );

    prj.add_test(
        "SymbolicBlockhashNumber.t.sol",
        r#"
import "forge-std/Test.sol";

contract SymbolicBlockhashNumber is Test {
    function checkSymbolicBlockhashNumber(uint256 blockNumber) public {
        bytes32 previousHash = bytes32(uint256(0x1234));
        vm.roll(300);
        vm.setBlockhash(299, previousHash);

        bytes32 hash = blockhash(blockNumber);
        if (hash == previousHash) {
            assertEq(blockNumber, 299);
        }
    }
}
"#,
    );

    prj.add_test(
        "SymbolicBlockhashValue.t.sol",
        r#"
import "forge-std/Test.sol";

contract SymbolicBlockhashValue is Test {
    function checkSymbolicBlockhashValue(bytes32 blockHash) public {
        vm.roll(300);
        vm.setBlockhash(299, blockHash);

        assertEq(blockhash(299), blockHash);
    }
}
"#,
    );

    assert_symbolic_witness(cmd.args(symbolic_contract("^(SymbolicPrank|SymbolicExpectRevert|SymbolicMockFunction|SymbolicAssumeNoRevert|SymbolicBlockhash|SymbolicBlockhashNumber|SymbolicBlockhashValue|SymbolicAddressCheatcodes|SymbolicBalance|SymbolicExtcodeSize|SymbolicExtcodeHash|SymbolicExtcodeCopy|SymbolicConstrainedCheatcodes|SymbolicCheatcodeInputSize|SymbolicRecordedLogs|SymbolicUnpinnedCallValue|SymbolicBoundSkip|SymbolicDeployCodeCheatcode|SymbolicTransferOverflow)$")))
        .success()
        .stdout_eq(str![[r#"
...
Ran 5 tests for test/SymbolicAddressCheatcodes.t.sol:SymbolicAddressCheatcodes
[PASS] checkSymbolicDealStoreLoadAndNonce(address,bytes32) ([METRICS])
[PASS] checkSymbolicEtch(address) ([METRICS])
[PASS] checkSymbolicResetDelegatedNonce(address,address) ([METRICS])
[PASS] checkSymbolicResetNonceCodePrefix(address,address,bytes3) ([METRICS])
[PASS] checkSymbolicResetNonceDelegationPrefix(address,address,bytes3) ([METRICS])
Suite result: ok. 5 passed; 0 failed; 0 skipped; [ELAPSED]

Ran 2 tests for test/SymbolicBalance.t.sol:SymbolicBalance
[PASS] checkHighBitsBalance(uint256) ([METRICS])
[PASS] checkSymbolicBalance(address) ([METRICS])
Suite result: ok. 2 passed; 0 failed; 0 skipped; [ELAPSED]

Ran 2 tests for test/SymbolicExtcodeSize.t.sol:SymbolicExtcodeSize
[PASS] checkHighBitsCodeLength(uint256) ([METRICS])
[PASS] checkSymbolicCodeLength(address) ([METRICS])
Suite result: ok. 2 passed; 0 failed; 0 skipped; [ELAPSED]

Ran 3 tests for test/SymbolicExtcodeHash.t.sol:SymbolicExtcodeHash
[PASS] checkEmptiedCodeHash() ([METRICS])
[PASS] checkSymbolicBalanceCodeHash(uint256) ([METRICS])
[PASS] checkSymbolicCodeHash(address) ([METRICS])
Suite result: ok. 3 passed; 0 failed; 0 skipped; [ELAPSED]

Ran 1 test for test/SymbolicExtcodeCopy.t.sol:SymbolicExtcodeCopy
[PASS] checkSymbolicExtcodeCopy(address) ([METRICS])
Suite result: ok. 1 passed; 0 failed; 0 skipped; [ELAPSED]

Ran 4 tests for test/SymbolicConstrainedCheatcodes.t.sol:SymbolicConstrainedCheatcodes
[PASS] checkConstrainedDeal(address,uint256) ([METRICS])
[PASS] checkConstrainedRandomBytes(uint16) ([METRICS])
[PASS] checkSymbolicDealInsufficientFunds(uint256) ([METRICS])
[PASS] checkSymbolicDealValueFundsCall(uint256) ([METRICS])
Suite result: ok. 4 passed; 0 failed; 0 skipped; [ELAPSED]

Ran 2 tests for test/SymbolicCheatcodeInputSize.t.sol:SymbolicCheatcodeInputSize
[PASS] checkLowLevelAssumeSize(uint256,bool) ([METRICS])
[PASS] checkShortCheatcodeCallFails() ([METRICS])
Suite result: ok. 2 passed; 0 failed; 0 skipped; [ELAPSED]

Ran 4 tests for test/SymbolicRecordedLogs.t.sol:SymbolicRecordedLogs
[PASS] checkRecordedLogs(uint256,bytes) ([METRICS])
[PASS] checkRecordedLogsDrainInRevertedCall(uint256,bytes) ([METRICS])
[PASS] checkRecordedLogsJson(uint256,bytes) ([METRICS])
[PASS] checkRecordedRevertedCreate() ([METRICS])
Suite result: ok. 4 passed; 0 failed; 0 skipped; [ELAPSED]

Ran 2 tests for test/SymbolicUnpinnedCallValue.t.sol:SymbolicUnpinnedCallValue
[PASS] checkExpectCallAllowsSymbolicValue(uint8) ([METRICS])
[PASS] checkMockCallAllowsSymbolicValue(uint8) ([METRICS])
Suite result: ok. 2 passed; 0 failed; 0 skipped; [ELAPSED]

Ran 3 tests for test/SymbolicBoundSkip.t.sol:SymbolicBoundSkip
[PASS] checkBoundSkipAndGasNoops(uint256,int256) ([METRICS])
[PASS] checkRuntimeNoopsAndArrayAssertions() ([METRICS])
[PASS] checkVmCompatibilityTail() ([METRICS])
Suite result: ok. 3 passed; 0 failed; 0 skipped; [ELAPSED]

Ran 4 tests for test/SymbolicDeployCodeCheatcode.t.sol:SymbolicDeployCodeCheatcode
[PASS] checkDeployCodeBranchingConstructor() ([METRICS])
[PASS] checkDeployCodeExpectedRevert() ([METRICS])
[PASS] checkDeployCodeSelfDestructConstructor() ([METRICS])
[PASS] checkDeployCodeStaticContext() ([METRICS])
Suite result: ok. 4 passed; 0 failed; 0 skipped; [ELAPSED]

Ran 2 tests for test/SymbolicTransferOverflow.t.sol:SymbolicTransferOverflow
[PASS] checkOverflow() ([METRICS])
[PASS] checkSymbolicValue(uint256) ([METRICS])
Suite result: ok. 2 passed; 0 failed; 0 skipped; [ELAPSED]

Ran 1 test for test/SymbolicMockFunction.t.sol:SymbolicMockFunction
[PASS] checkMockFunction(uint256) ([METRICS])
Suite result: ok. 1 passed; 0 failed; 0 skipped; [ELAPSED]

Ran 1 test for test/SymbolicPrank.t.sol:SymbolicPrank
[PASS] checkPrank(uint256) ([METRICS])
Suite result: ok. 1 passed; 0 failed; 0 skipped; [ELAPSED]

Ran 1 test for test/SymbolicExpectRevert.t.sol:SymbolicExpectRevert
[PASS] checkExpectRevert(uint256) ([METRICS])
Suite result: ok. 1 passed; 0 failed; 0 skipped; [ELAPSED]

Ran 1 test for test/SymbolicAssumeNoRevert.t.sol:SymbolicAssumeNoRevert
[PASS] checkAssumeNoRevertPrunes(uint256) ([METRICS])
Suite result: ok. 1 passed; 0 failed; 0 skipped; [ELAPSED]

Ran 1 test for test/SymbolicBlockhashValue.t.sol:SymbolicBlockhashValue
[PASS] checkSymbolicBlockhashValue(bytes32) ([METRICS])
Suite result: ok. 1 passed; 0 failed; 0 skipped; [ELAPSED]

Ran 1 test for test/SymbolicBlockhash.t.sol:SymbolicBlockhash
[PASS] checkSetBlockhash(uint256) ([METRICS])
Suite result: ok. 1 passed; 0 failed; 0 skipped; [ELAPSED]

Ran 1 test for test/SymbolicBlockhashNumber.t.sol:SymbolicBlockhashNumber
[PASS] checkSymbolicBlockhashNumber(uint256) ([METRICS])
Suite result: ok. 1 passed; 0 failed; 0 skipped; [ELAPSED]
...
"#]].unordered());
}

// Symbolic-address account queries must see accounts that exist only in the backend, such as
// contracts deployed and funded in `setUp`, not just accounts the path already touched. They must
// also keep cheatcode accounts, whose balances `vm.deal` can set.
// Labeling a symbolic address changes nothing the test can observe, so it keeps running; a later
// `vm.getLabel` that may read that label fails closed.
// A complemented address keeps its complement within each byte: a callee whose low byte is
// always `0xff` never matches the target, while `~x` can match it.
#[forgetest_init]
fn symbolic_cheatcodes_symbolic_senders_and_accounts(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicPrankSender.t.sol",
        r#"
import "forge-std/Test.sol";

contract SenderTarget {
    function sender() external view returns (address) {
        return msg.sender;
    }

    function origin() external view returns (address) {
        return tx.origin;
    }

    function context() external view returns (address, address) {
        return (msg.sender, tx.origin);
    }

    function rawSender() external view returns (uint256 word) {
        assembly {
            word := caller()
        }
    }
}

contract CreatedBySender {
    address public creator;
    address public origin;

    constructor() payable {
        creator = msg.sender;
        origin = tx.origin;
    }
}

library SenderLibrary {
    function sender() external view returns (address) {
        return msg.sender;
    }

    function context(SenderTarget target) external view returns (address, address) {
        return target.context();
    }
}

// Sets pranks that it does not end.
contract PrankingHelper {
    Vm constant VM = Vm(address(uint160(uint256(keccak256("hevm cheat code")))));
    SenderTarget target;

    constructor(SenderTarget target_) {
        target = target_;
    }

    function prank(address who) external {
        VM.prank(who);
    }

    function startPrank(address who, address origin, bool fails) external {
        VM.startPrank(who, origin);
        require(!fails);
    }

    function context() external view returns (address, address) {
        return target.context();
    }

    function prankLibrary(address who) external returns (address) {
        VM.prank(who);
        return SenderLibrary.sender();
    }

    // `vm.startPrank` can only replace a prank that a call used.
    function replacePrank(address delegate, bytes calldata data) external {
        VM.startPrank(address(0xA));
        delegate.delegatecall(data);
        VM.startPrank(address(0xB));
    }
}

contract PrankingConstructor is PrankingHelper {
    constructor(SenderTarget target_) PrankingHelper(target_) {
        VM.startPrank(address(0xA));
    }
}

contract SymbolicPrankSender is Test {
    SenderTarget target;
    PrankingHelper helper;

    function setUp() public {
        target = new SenderTarget();
        helper = new PrankingHelper(target);
    }

    // A prank also sets the creator of a CREATE, and a one-shot prank ends with it.
    function checkPrankCreate() public {
        address who = address(0xBEEF);
        vm.deal(who, 5);
        vm.prank(who);
        CreatedBySender created = new CreatedBySender{value: 5}();
        assertEq(created.creator(), who);
        assertEq(address(created), vm.computeCreateAddress(who, 0));
        assertEq(vm.getNonce(who), 1);
        assertEq(who.balance, 0);
        assertEq(address(created).balance, 5);
        assertEq(target.sender(), address(this));
    }

    function checkStartPrankCreate2(address origin) public {
        address who = address(0xBEEF);
        vm.startPrank(who, origin);
        CreatedBySender created = new CreatedBySender{salt: bytes32(uint256(7))}();
        assertEq(created.creator(), who);
        assertEq(created.origin(), origin);
        assertEq(target.sender(), who);
        vm.stopPrank();
    }

    // A symbolic creator may name this funded contract, where the CREATE succeeds. A creator
    // that names no known account still reports incomplete.
    function checkSymbolicPrankCreate(address who) public {
        vm.prank(who);
        try new CreatedBySender{value: 1}() {
            assert(false);
        } catch {}
    }

    function checkSymbolicPrank(address who) public {
        vm.assume(who != address(0));
        vm.assume(who != address(this));
        vm.assume(who != address(vm));

        vm.prank(who);
        assertEq(target.sender(), who);
    }

    function checkSymbolicStartPrank(address who) public {
        vm.assume(who != address(0));
        vm.assume(who != address(this));
        vm.assume(who != address(vm));

        vm.startPrank(who);
        assertEq(target.sender(), who);
        assertEq(target.sender(), who);
        vm.stopPrank();
    }

    function checkSymbolicPrankOrigin(address who, address origin) public {
        vm.assume(who != address(0));
        vm.assume(who != address(this));
        vm.assume(who != address(vm));

        vm.prank(who, origin);
        (address actualSender, address actualOrigin) = target.context();
        assertEq(actualSender, who);
        assertEq(actualOrigin, origin);
    }

    function checkSymbolicStartPrankOrigin(address who, address origin) public {
        vm.assume(who != address(0));
        vm.assume(who != address(this));
        vm.assume(who != address(vm));

        vm.startPrank(who, origin);
        assertEq(target.sender(), who);
        assertEq(target.origin(), origin);
        assertEq(target.sender(), who);
        assertEq(target.origin(), origin);
        vm.stopPrank();
    }

    function checkPrankRejectsUnusedPrankOverwrite() public {
        vm.prank(address(0xA));
        vm.prank(address(0xB));
    }

    function checkPrankRejectsOngoingStartPrankOverride() public {
        vm.startPrank(address(0xA));
        target.sender();
        vm.prank(address(0xB));
    }

    function checkDeployCodeConsumesPrank() public {
        vm.prank(address(0xA), address(0xB));
        CreatedBySender created =
            CreatedBySender(vm.deployCode("SymbolicPrankSender.t.sol:CreatedBySender"));
        vm.prank(address(0xC));
        assertEq(created.creator(), address(0xA));
        assertEq(created.origin(), address(0xB));
    }

    // EIP-2681: the pranked creator's nonce is at its limit, so the create fails.
    function checkDeployCodeAtMaxNonce() public {
        vm.setNonceUnsafe(address(0xA), type(uint64).max);
        vm.prank(address(0xA));
        try vm.deployCode("SymbolicPrankSender.t.sol:CreatedBySender") returns (address) {
            assert(false);
        } catch (bytes memory err) {
            assertEq(err.length, 0);
        }
    }

    function checkCreateConsumesPrank() public {
        vm.prank(address(0xA));
        new SenderTarget();
        vm.prank(address(0xB));
        assertEq(target.sender(), address(0xB));
    }

    function checkCreateConsumesStartPrank() public {
        vm.startPrank(address(this));
        new SenderTarget();
        try vm.startPrank(address(0xB)) {
            assert(false);
        } catch {}
    }

    // The callee sees the low 160 bits of a dirty `vm.prank` address word.
    function checkDirtyPrankWord() public {
        uint256 dirty = uint256(uint160(0xBEEF)) | (uint256(0xdead) << 160);
        (bool ok,) = address(vm).call(abi.encodeWithSignature("prank(address)", dirty));
        assertTrue(ok);
        assertEq(target.rawSender(), uint256(uint160(0xBEEF)));
    }

    // A prank of a calling frame rejects one of the other kind.
    function checkNestedPrankRejectsOuterStartPrank() public {
        vm.startPrank(address(0xA));
        helper.prank(address(0xB));
    }

    function checkNestedStartPrankRejectsOuterPrank() public {
        vm.prank(address(0xA));
        helper.startPrank(address(0xB), address(0xB), false);
    }

    // A prank outlives the frame that set it, even one that reverts, and still applies to the
    // calls of that contract. The prank of a calling frame stays apart.
    function checkLeftStartPrankApplies(address who, address origin, bool fails) public {
        vm.startPrank(address(0xA));
        try helper.startPrank(who, origin, fails) {} catch {}
        (address actualSender, address actualOrigin) = helper.context();
        assertEq(actualSender, who);
        assertEq(actualOrigin, origin);
        assertEq(target.sender(), address(0xA));
    }

    // Fails, since the prank that the helper left still sets its caller.
    function checkLeftStartPrankIsLost() public {
        helper.startPrank(address(0xA), address(0xB), false);
        (address actualSender,) = helper.context();
        assert(actualSender == address(helper));
    }

    function checkLeftPrankRejectsUnusedOverwrite() public {
        helper.prank(address(0xA));
        helper.startPrank(address(0xB), address(0xB), false);
    }

    // A prank restores the origin it was set under. An isolated call keeps that to itself.
    function checkIsolatedCallKeepsLeftOrigin() public {
        address origin = tx.origin;
        vm.startPrank(address(0xA), address(0xB));
        helper.startPrank(address(0xC), address(0xC), false);
        vm.stopPrank();
        (bool ok,) = address(helper).call(abi.encodeCall(PrankingHelper.context, ()));
        assertTrue(ok);
        assertEq(tx.origin, origin);
    }

    // `vm.deployCode` creates one depth below its own call, and both apply and end a prank.
    function checkDeployCodeUsesLeftPrank() public {
        helper.prank(address(0xA));
        vm.prank(address(helper));
        CreatedBySender created =
            CreatedBySender(vm.deployCode("SymbolicPrankSender.t.sol:CreatedBySender"));
        assertEq(created.creator(), address(0xA));
        (address actualSender,) = helper.context();
        assertEq(actualSender, address(helper));
    }

    // A constructor leaves its prank too. One that `vm.deployCode` runs leaves it a depth deeper,
    // where the calls of its contract do not reach it.
    function checkConstructorLeavesPrank() public {
        PrankingHelper created = new PrankingConstructor(target);
        (address actualSender,) = created.context();
        assertEq(actualSender, address(0xA));

        created = PrankingHelper(
            vm.deployCode("SymbolicPrankSender.t.sol:PrankingConstructor", abi.encode(target))
        );
        (actualSender,) = created.context();
        assertEq(actualSender, address(created));
    }

    // A pranked call may target the pranked account, also at a symbolic address.
    function checkPrankedSelfCall(bytes32 salt) public {
        PrankingHelper self = new PrankingHelper{salt: salt}(target);
        vm.prank(address(self));
        self.prank(address(0xA));
    }

    // A library keeps the caller of the test, while its own calls get the pranked origin.
    function checkPrankedLibrary(address who, address origin) public {
        vm.prank(who);
        assertEq(SenderLibrary.sender(), msg.sender);
        assertEq(target.sender(), address(this));

        vm.startPrank(who, origin);
        assertEq(SenderLibrary.sender(), msg.sender);
        (address actualSender, address actualOrigin) = SenderLibrary.context(target);
        assertEq(actualSender, address(this));
        assertEq(actualOrigin, origin);
        assertEq(target.sender(), who);
    }

    // Fails, since Forge also keeps the prank at the depth where the library's call used it first,
    // which `vm.stopPrank` does not end.
    function checkStopPrankEndsLibraryOrigin() public {
        vm.startPrank(address(0xA), address(0xB));
        SenderLibrary.context(target);
        vm.stopPrank();
        (, address origin) = SenderLibrary.context(target);
        assert(origin != address(0xB));
    }

    // Fails, since the library call ends the prank.
    function checkLibraryKeepsPrank() public {
        vm.prank(address(0xA));
        SenderLibrary.sender();
        assert(target.sender() == address(0xA));
    }

    // The caller of a library is pranked only where it set the prank itself.
    function checkLibraryCaller(address who) public {
        vm.prank(who);
        address actual = helper.prankLibrary(address(0xA));
        assertEq(actual, who == address(helper) ? address(0xA) : who);
    }

    // A STATICCALL leaves `who` open, so the library call decides whether it is the helper.
    function checkLibraryCallerIsNeverPranked(address who) public {
        vm.prank(who);
        (, bytes memory data) =
            address(helper).staticcall(abi.encodeCall(helper.prankLibrary, (address(0xA))));
        assert(abi.decode(data, (address)) == who);
    }

    // These fail, since a DELEGATECALL uses the prank even if no code runs.
    function checkMockedDelegatecallKeepsPrank() public {
        bytes memory data = abi.encodeCall(SenderTarget.origin, ());
        vm.mockCall(address(target), data, "");
        vm.prank(address(0xA));
        address(target).delegatecall(data);
        assert(target.sender() == address(0xA));
    }

    function checkConsoleDelegatecallKeepsPrank() public {
        vm.prank(address(0xA));
        CONSOLE.delegatecall("");
        assert(target.sender() == address(0xA));
    }

    function checkMockedDelegatecallLeavesPrankUnused() public {
        bytes memory data = abi.encodeCall(SenderTarget.origin, ());
        vm.mockCall(address(target), data, "");
        vm.startPrank(address(helper));
        try helper.replacePrank(address(target), data) {
            assert(false);
        } catch {}
    }
}

contract SymbolicSetupCalleePrank is Test {
    PrankingHelper helper;

    // Also leaves the origin that the prank of the helper was set under.
    function setUp() public {
        helper = new PrankingHelper(new SenderTarget());
        vm.startPrank(address(this), address(0xC));
        helper.startPrank(address(0xA), address(0xB), false);
        vm.stopPrank();
        helper.context();
    }

    function checkSetupCalleePrank() public view {
        (,, address leftOrigin) = vm.readCallers();
        assertEq(leftOrigin, address(0xC));
        (address actualSender, address actualOrigin) = helper.context();
        assertEq(actualSender, address(0xA));
        assertEq(actualOrigin, address(0xB));
    }
}
"#,
    );

    prj.add_test(
        "SymbolicSetupAccounts.t.sol",
        r#"
import "forge-std/Test.sol";

contract Pinger {
    event Pinged();

    uint256 public pings;

    function ping() external {
        pings++;
        emit Pinged();
    }

    function price() external pure returns (uint256) {
        return 1;
    }

    function value(uint256) external pure returns (uint256) {
        return 42;
    }

    function sender() external view returns (address) {
        return msg.sender;
    }
}

contract RevertingPinger {
    function ping() external pure {
        revert("ping");
    }
}

contract SymbolicSetupAccounts is Test {
    Pinger a;
    Pinger b;
    RevertingPinger reverter;

    function setUp() public {
        a = new Pinger();
        b = new Pinger();
        reverter = new RevertingPinger();
        vm.deal(address(a), 1 ether);
        vm.deal(address(b), 1 ether);
        vm.mockCall(address(a), abi.encodeWithSelector(Pinger.price.selector), abi.encode(uint256(5)));
        vm.mockCall(address(b), abi.encodeWithSelector(Pinger.value.selector), abi.encode(uint256(5)));
        vm.mockCalls(address(b), abi.encodeWithSelector(Pinger.value.selector, uint256(7)), new bytes[](0));
        vm.label(address(a), "a");
        vm.rememberKey(1);
        vm.makePersistent(address(a));
        vm.record();
        vm.recordLogs();
        a.ping();
        vm.expectCall(address(b), abi.encodeCall(Pinger.price, ()), 0);
        vm.startPrank(address(0xABC));
        a.ping();
    }

    function checkSetupExpectCall(bool call) public view {
        if (call) b.price();
    }

    function checkSetupMock() public view {
        assert(a.price() != 5);
    }

    function checkSetupPrank() public view {
        assert(a.sender() != address(0xABC));
    }

    // The most specific mock wins, and its empty return queue runs the real callee.
    function checkSetupEmptyMock() public view {
        assert(b.value(7) == 5);
    }

    function checkSetupRecordedLogs() public {
        assert(vm.getRecordedLogs().length == 0);
    }

    /// forge-config: default.symbolic.symbolic_call_targets = true
    function checkCompatibilityAlias(address target) public {
        vm.assume(target == 0xF3993A62377BCd56AE39D773740A5390411E8BC9 || target == address(reverter));
        (bool ok,) = target.call(abi.encodeWithSignature("ping()"));
        assertFalse(ok);
    }

    // Forge runs the compatibility account's code, so a symbolic target must not reach a
    // symbolic-VM operation there.
    function checkCompatibilityAliasSymbolicVmCall(address target) public {
        vm.assume(target == 0xF3993A62377BCd56AE39D773740A5390411E8BC9 || target == address(reverter));
        (bool ok, bytes memory data) =
            target.call(abi.encodeWithSignature("createUint256(string)", "x"));
        assert(!ok || data.length != 0);
    }

    // Labels, remembered keys, persistent accounts and the access record outlive setUp too.
    function checkSetupCheatcodeState() public {
        (bytes32[] memory reads,) = vm.accesses(address(a));
        assert(
            keccak256(bytes(vm.getLabel(address(a)))) != keccak256("a") || vm.getWallets().length != 1
                || !vm.isPersistent(address(a)) || reads.length == 0
        );
    }

    // `setUp` applied its `startPrank`, so the test may replace it.
    function checkSetupUsedPrankCanBeReplaced() public {
        try vm.startPrank(address(0xDEF)) {
            assert(false);
        } catch {}
    }

    function checkBalance(address target) public view {
        vm.assume(target == address(a) || target == address(b));
        assert(target.balance == 0);
    }

    function checkCheatcodeBalance(address target) public {
        vm.assume(target == address(vm) || target == address(0xdead));
        vm.deal(address(vm), 123);
        assert(target.balance == 0);
    }

    function checkCodeLength(address target) public view {
        vm.assume(target == address(a) || target == address(b));
        assert(target.code.length == 0);
    }

    function checkCodeHash(address target) public view {
        vm.assume(target == address(a) || target == address(b));
        assert(target.codehash != keccak256(type(Pinger).runtimeCode));
    }

    function checkCodeCopy(address target) public view {
        vm.assume(target == address(a) || target == address(b));
        bytes1 first;
        assembly {
            extcodecopy(target, 0x80, 0, 1)
            first := mload(0x80)
        }
        assert(first == 0x00);
    }

    function checkHighLevelCall(address target, bool skip) public {
        vm.assume(target == address(a) || target == address(b));
        if (skip) return;
        Pinger(target).ping();
        assert(false);
    }

    // The first counterexample is the cheatcode address: its unknown-selector error bubbles up.
    function checkUnconstrainedHighLevelCall(address target) public {
        Pinger(target).ping();
        assert(false);
    }

    // Forge fails an unknown-selector call to the cheatcode address with its decoder error.
    function checkCheatcodeCallRevertData(address target) public {
        vm.assume(target == address(vm) || target == address(a));
        (, bytes memory data) = target.call(abi.encodeWithSignature("ping()"));
        assert(data.length == 0);
    }

    // The decoder fails an input shorter than a selector with a different error.
    function checkCheatcodeCallInputSize(address target, uint256 size) public {
        vm.assume(target == address(vm) || target == address(a));
        vm.assume(size <= 4);
        bytes memory input = new bytes(4);
        assembly {
            mstore(input, size)
        }
        (, bytes memory data) = target.call(input);
        (, bytes memory unknown) = address(vm).call(new bytes(4));
        assert(target != address(vm) || data.length == unknown.length);
    }

    // A cheatcode call leaves `vm.expectRevert` pending, so the later successful call fails.
    function checkCheatcodeCallKeepsExpectRevert(address target) public {
        vm.assume(target == address(vm) || target == address(reverter));
        vm.expectRevert();
        target.call(abi.encodeWithSignature("ping()"));
        a.ping();
    }

    function checkCompatibilityEtchedCode() public {
        address compat = address(0xF3993A62377BCd56AE39D773740A5390411E8BC9);
        vm.etch(compat, hex"60006000fd");
        (bool ok,) = compat.call(hex"5c36b186");
        assert(ok);
    }

    function checkCheatcodeDelegateCall(address target) public {
        vm.stopPrank();
        vm.assume(target == address(vm) || target == address(reverter));
        (bool ok,) = target.delegatecall(abi.encodeWithSignature("ping()"));
        assert(!ok);
    }

    function checkCheatcodeCallcode(address target) public {
        vm.assume(target == address(vm) || target == address(reverter));
        bool ok;
        assembly {
            ok := callcode(gas(), target, 0, 0, 0, 0, 0)
        }
        assert(!ok);
    }
}
"#,
    );

    prj.add_test(
        "SymbolicCheatWritesSurviveRevert.t.sol",
        r#"
import "forge-std/Test.sol";

address constant TARGET = address(0x1234);
address constant SET = address(0x1001);
address constant UNSAFE = address(0x1002);
address constant RESET = address(0x1003);
Vm constant VM = Vm(address(uint160(uint256(keccak256("hevm cheat code")))));

interface StorageHookVm {
    function registerSstoreHook(address target, bytes4 callback) external;
}

contract Probe {}

contract HookedStore {
    uint256 value;

    function store() external {
        value = 1;
    }
}

contract DealingStoreHook {
    constructor(address target) {
        StorageHookVm(address(VM)).registerSstoreHook(target, DealingStoreHook.onStore.selector);
    }

    function onStore(address, bytes32, bytes32, bytes32) external {
        VM.deal(address(0x2004), 1);
        revert();
    }
}

contract Killable {
    function kill() external {
        selfdestruct(payable(msg.sender));
    }
}

contract RevertingConstructor {
    constructor() {
        VM.deal(address(0x2003), 1);
        VM.setNonce(address(this), 10);
        revert();
    }
}

contract CheatHelper {
    function writeAndRevert(uint256 amount) external {
        VM.deal(TARGET, amount);
        VM.setNonce(SET, 7);
        VM.setNonceUnsafe(UNSAFE, 3);
        VM.resetNonce(RESET);
        VM.store(TARGET, 0, bytes32(uint256(1)));
        revert();
    }

    function dealAndHalt(address who) external {
        VM.deal(who, 1);
        assembly {
            invalid()
        }
    }

    function dealAndRevert(address who) external {
        VM.deal(who, 1);
        revert();
    }

    function writeZerosAndRevert(address who) external {
        VM.deal(who, 0);
        VM.setNonceUnsafe(who, 0);
        revert();
    }

    function deployAndRevert() external {
        address deployed = VM.deployCode("SymbolicCheatWritesSurviveRevert.t.sol:Probe");
        VM.setNonce(deployed, 10);
        revert();
    }

    function restoreAndRevert() external {
        uint256 snapshot = VM.snapshotState();
        VM.deal(address(0x2005), 10);
        VM.setNonce(address(0x2005), 7);
        VM.deal(address(0x2009), 10);
        VM.revertToState(snapshot);
        VM.deal(address(0x2005), 20);
        VM.setNonce(address(0x2005), 11);
        revert();
    }

    function restoreDeal(uint256 snapshot, address who, uint256 amount) public {
        require(VM.revertToState(snapshot));
        VM.deal(who, amount);
    }

    function restoreDealAndRevert(uint256 snapshot, address who, uint256 amount) external {
        restoreDeal(snapshot, who, amount);
        revert();
    }

    function restoreTwiceAndRevert(uint256 first, address a, uint256 second, address b) external {
        this.restoreDeal(first, a, 50);
        this.restoreDeal(second, b, 100);
        revert();
    }

    function restoreAroundZerosAndRevert(uint256 snapshot, address who) external {
        require(VM.revertToState(snapshot));
        try this.writeZerosAndRevert(who) {} catch {}
        revert();
    }

    function restoreDealFixAndRevert(uint256 snapshot, address who) external {
        require(VM.revertToState(snapshot));
        try this.restoreDealAndRevert(snapshot, who, 0) {} catch {}
        require(who == address(0x2017));
        address(4).staticcall("");
        revert();
    }

    function sendAroundRestoreAndRevert(uint256 snapshot, address payable to) external {
        send(to, 10);
        try this.restoreDealAndRevert(snapshot, to, 10) {} catch {}
        revert();
    }

    function sendDealZeroRestoreDealAndRevert(uint256 snapshot, address payable to) external {
        send(to, 10);
        VM.deal(to, 0);
        restoreDeal(snapshot, to, 20);
        revert();
    }

    function createAroundRestoreAndRevert(uint256 snapshot) external {
        new Probe();
        try this.restoreSetNonceAndRevert(snapshot, address(this)) {} catch {}
        revert();
    }

    function restoreSetNonceAndRevert(uint256 snapshot, address who) public {
        require(VM.revertToState(snapshot));
        VM.setNonceUnsafe(who, 20);
        revert();
    }

    function createThenRestoreAndRevert(bool keepCreated) external {
        uint256 snapshot = VM.snapshotState();
        address created = address(new Probe());
        if (keepCreated) snapshot = VM.snapshotState();
        restoreSetNonceAndRevert(snapshot, created);
    }

    function dealSelfAndRevert() external payable {
        VM.deal(address(this), 123);
        revert();
    }

    function setNonceCreateAndRevert() external {
        VM.setNonce(address(this), 123);
        new Probe();
        revert();
    }

    function nestedNonceAndRevert() external {
        new Probe();
        try this.lowerNonceAndRevert() {} catch {}
        VM.setNonce(address(this), 5);
        revert();
    }

    function lowerNonceAndRevert() external {
        new Probe();
        VM.setNonceUnsafe(address(this), 0);
        revert();
    }

    function destroyedNonceAndRevert() external {
        Killable killable = new Killable();
        killable.kill();
        VM.setNonce(address(killable), 10);
        revert();
    }

    function sendDealZeroAndRevert(address payable to, uint256 amount) public {
        send(to, amount);
        VM.deal(to, 0);
        revert();
    }

    function sendDealZeroDealAndRevert(address payable to) external {
        send(to, 10);
        VM.deal(to, 0);
        VM.deal(to, 100);
        revert();
    }

    function dealAfterSaturatedChildAndRevert(address payable to) external {
        try this.sendDealZeroAndRevert(to, 10) {} catch {}
        VM.deal(to, 5);
        revert();
    }

    function sendDealSelfMaxAndRevert(address payable to) external {
        send(to, 10);
        VM.deal(address(this), type(uint256).max);
        revert();
    }

    function send(address to, uint256 amount) internal {
        (bool ok,) = to.call{value: amount}("");
        require(ok);
    }
}

contract Forwarder {
    function forward(CheatHelper helper, uint256 amount) external {
        helper.writeAndRevert(amount);
    }
}

// Like Forge, balance and nonce cheatcode writes survive the revert of the frame that made them,
// while storage writes roll back.
contract SymbolicCheatWritesSurviveRevert is Test {
    CheatHelper helper;
    Forwarder forwarder;

    function setUp() public {
        helper = new CheatHelper();
        forwarder = new Forwarder();
    }

    function checkWritesSurviveNestedRevert(uint256 amount) public {
        vm.setNonce(UNSAFE, 9);
        vm.setNonce(RESET, 4);
        (bool ok,) = address(forwarder).call(abi.encodeCall(Forwarder.forward, (helper, amount)));
        assertFalse(ok);
        assertEq(TARGET.balance, amount);
        assertEq(vm.getNonce(SET), 7);
        assertEq(vm.getNonce(UNSAFE), 3);
        assertEq(vm.getNonce(RESET), 0);
        assertEq(vm.load(TARGET, 0), bytes32(0));
    }

    function checkWritesSurviveFailedFrames() public {
        (bool ok,) = address(helper).call(abi.encodeCall(CheatHelper.dealAndHalt, (address(0x2001))));
        assertFalse(ok);
        vm.expectRevert();
        helper.dealAndRevert(address(0x2002));
        address created = vm.computeCreateAddress(address(this), vm.getNonce(address(this)));
        try new RevertingConstructor() {} catch {}
        address deployed = vm.computeCreateAddress(address(helper), vm.getNonce(address(helper)));
        (ok,) = address(helper).call(abi.encodeCall(CheatHelper.deployAndRevert, ()));
        assertFalse(ok);
        HookedStore hooked = new HookedStore();
        new DealingStoreHook(address(hooked));
        (ok,) = address(hooked).call(abi.encodeCall(HookedStore.store, ()));
        assertFalse(ok);
        assertEq(address(0x2001).balance, 1);
        assertEq(address(0x2002).balance, 1);
        assertEq(address(0x2003).balance, 1);
        assertEq(address(0x2004).balance, 1);
        // Undoing the creation resets the nonce.
        assertEq(vm.getNonce(created), 0);
        assertEq(vm.getNonce(deployed), 0);
    }

    function checkSymbolicTargetWriteSurvivesRevert(address who) public {
        (bool ok,) = address(helper).call(abi.encodeCall(CheatHelper.dealAndRevert, (who)));
        assertFalse(ok);
        assertEq(who.balance, 1);
    }

    function checkWritesSurviveAsDeltas() public {
        // The revert still undoes the call value and CREATE nonce bump made after the write.
        vm.deal(address(this), 5);
        CheatHelper funded = new CheatHelper();
        (bool ok,) = address(funded).call{value: 5}(abi.encodeCall(CheatHelper.dealSelfAndRevert, ()));
        assertFalse(ok);
        assertEq(address(funded).balance, 118);

        CheatHelper creator = new CheatHelper();
        (ok,) = address(creator).call(abi.encodeCall(CheatHelper.setNonceCreateAndRevert, ()));
        assertFalse(ok);
        assertEq(vm.getNonce(address(creator)), 123);

        // The inner revert saturates the nonce at 0; the outer one undoes only its own bump.
        CheatHelper nested = new CheatHelper();
        (ok,) = address(nested).call(abi.encodeCall(CheatHelper.nestedNonceAndRevert, ()));
        assertFalse(ok);
        assertEq(vm.getNonce(address(nested)), 4);

        CheatHelper destroyer = new CheatHelper();
        address killable = vm.computeCreateAddress(address(destroyer), vm.getNonce(address(destroyer)));
        (ok,) = address(destroyer).call(abi.encodeCall(CheatHelper.destroyedNonceAndRevert, ()));
        assertFalse(ok);
        assertEq(vm.getNonce(killable), 0);
    }

    function callAndFail(bytes memory data) internal {
        (bool ok,) = address(helper).call(data);
        assertFalse(ok);
    }

    function checkWritesAroundSnapshotRestoreSurvive() public {
        callAndFail(abi.encodeCall(CheatHelper.restoreAndRevert, ()));
        assertEq(address(0x2005).balance, 20);
        assertEq(vm.getNonce(address(0x2005)), 11);
        // The failed frame also returns to the state from just before the restore.
        assertEq(address(0x2009).balance, 10);
    }

    // Fails: the revert does not bring back the values from before the restore.
    function checkWritesAfterSnapshotRestoreDropped() public {
        callAndFail(abi.encodeCall(CheatHelper.restoreAndRevert, ()));
        assertTrue(address(0x2005).balance == 10 || vm.getNonce(address(0x2005)) == 7);
    }

    // The revert undoes every restore, but keeps the writes that a later one dropped.
    function checkWritesBetweenSnapshotRestoresSurvive() public {
        vm.deal(TARGET, 1);
        uint256 older = vm.snapshotState();
        vm.deal(TARGET, 2);
        uint256 newer = vm.snapshotState();
        vm.deal(TARGET, 3);
        callAndFail(
            abi.encodeCall(CheatHelper.restoreTwiceAndRevert, (newer, address(0x2010), older, address(0x2011)))
        );
        callAndFail(
            abi.encodeCall(CheatHelper.restoreTwiceAndRevert, (older, address(0x2012), newer, address(0x2013)))
        );
        callAndFail(
            abi.encodeCall(CheatHelper.restoreTwiceAndRevert, (newer, address(0x2014), newer, address(0x2014)))
        );
        assertEq(TARGET.balance, 3);
        assertEq(address(0x2010).balance, 50);
        assertEq(address(0x2011).balance, 100);
        assertEq(address(0x2012).balance, 50);
        assertEq(address(0x2013).balance, 100);
        assertEq(address(0x2014).balance, 100);
    }

    // A write after a restore keeps the value it left when an enclosing call reverts too, instead
    // of the change it made, which may be none.
    function checkWritesAfterSnapshotRestoreSetValues() public {
        vm.deal(address(helper), 1000);
        uint256 snapshot = vm.snapshotState();
        vm.deal(TARGET, 5);
        vm.setNonce(TARGET, 5);
        callAndFail(abi.encodeCall(CheatHelper.restoreAroundZerosAndRevert, (snapshot, TARGET)));
        assertEq(TARGET.balance, 0);
        assertEq(vm.getNonce(TARGET), 0);
        address payable to = payable(address(0x2015));
        callAndFail(abi.encodeCall(CheatHelper.sendAroundRestoreAndRevert, (snapshot, to)));
        assertEq(to.balance, 10);
        // The change made before the restore would take the balance below zero.
        to = payable(address(0x2016));
        callAndFail(abi.encodeCall(CheatHelper.sendDealZeroRestoreDealAndRevert, (snapshot, to)));
        assertEq(to.balance, 20);
        vm.setNonce(address(helper), 19);
        callAndFail(abi.encodeCall(CheatHelper.createAroundRestoreAndRevert, (snapshot)));
        assertEq(vm.getNonce(address(helper)), 20);
    }

    // Undoing a creation undoes a nonce write only if the restored state still held the account.
    function checkNonceAfterSnapshotRestoreOfCreation() public {
        address created = vm.computeCreateAddress(address(helper), vm.getNonce(address(helper)));
        callAndFail(abi.encodeCall(CheatHelper.createThenRestoreAndRevert, (true)));
        assertEq(vm.getNonce(created), 0);
        callAndFail(abi.encodeCall(CheatHelper.createThenRestoreAndRevert, (false)));
        assertEq(vm.getNonce(created), 20);
    }

    function checkSymbolicTargetWriteSurvivesRestore(address who, uint256 amount) public {
        vm.deal(TARGET, 5);
        uint256 snapshot = vm.snapshotState();
        vm.deal(TARGET, 3);
        callAndFail(abi.encodeCall(CheatHelper.restoreAroundZerosAndRevert, (snapshot, who)));
        assertEq(who.balance, 0);
        callAndFail(abi.encodeCall(CheatHelper.restoreDealAndRevert, (snapshot, who, amount)));
        assertEq(who.balance, amount);
        // An account that `who` does not name keeps its balance from before the restore.
        if (who != TARGET) assertEq(TARGET.balance, 3);
    }

    // Fails: the deal of zero changes nothing in the restored state, but sets the balance again
    // once the failed call returns to the state that holds 5.
    function checkUnchangedWriteAfterSnapshotRestoreDropped(address who) public {
        uint256 snapshot = vm.snapshotState();
        vm.deal(who, 5);
        callAndFail(abi.encodeCall(CheatHelper.restoreDealFixAndRevert, (snapshot, who)));
        if (who == address(0x2017)) assertEq(who.balance, 5);
    }

    // Writes that change nothing leave no state on `who`, so it may name an account learned later.
    function checkUnchangedWritesSurviveRevert(address who) public {
        callAndFail(abi.encodeCall(CheatHelper.writeZerosAndRevert, (who)));
        vm.deal(TARGET, 3);
        if (who == TARGET) assertEq(who.balance, 3);
    }

    // No failed call undoes a restore in the test itself.
    function checkUnchangedWritesAfterRestoreSurviveRevert(address who) public {
        vm.revertToState(vm.snapshotState());
        checkUnchangedWritesSurviveRevert(who);
    }

    // Must not pass: the restored state does not know `TARGET`, so the deal of 7 misses it.
    function checkWriteAfterSnapshotRestoreMissesTarget(address who) public {
        uint256 snapshot = vm.snapshotState();
        vm.deal(TARGET, 3);
        vm.deal(who, 5);
        callAndFail(abi.encodeCall(CheatHelper.restoreDealAndRevert, (snapshot, who, 7)));
        if (who == TARGET) assertEq(who.balance, 5);
    }

    // Must not pass: only the restored state knows `TARGET`, so the store misses it.
    function checkWriteBeforeSnapshotRestoreMissesTarget(address who) public {
        vm.assume(uint160(who) > 0x1000);
        uint256 older = vm.snapshotState();
        vm.deal(TARGET, 3);
        uint256 newer = vm.snapshotState();
        vm.revertToState(older);
        vm.store(who, 0, bytes32(uint256(1)));
        callAndFail(abi.encodeCall(CheatHelper.restoreDealAndRevert, (newer, who, 7)));
        if (who == TARGET) assertEq(vm.load(who, 0), 0);
    }

    function checkReplayedBalanceSaturates() public {
        address payable to = payable(address(0x2006));
        vm.deal(address(helper), 1000);
        // The revert takes back the 10 wei the write already removed, leaving no balance.
        (bool ok,) = address(helper).call(abi.encodeCall(CheatHelper.sendDealZeroAndRevert, (to, 10)));
        assertFalse(ok);
        assertEq(to.balance, 0);
        // The changes add up before saturating.
        vm.deal(to, 50);
        (ok,) = address(helper).call(abi.encodeCall(CheatHelper.sendDealZeroDealAndRevert, (to)));
        assertFalse(ok);
        assertEq(to.balance, 90);
        // An enclosing revert keeps the saturated balance.
        vm.deal(to, 50);
        (ok,) = address(helper).call(abi.encodeCall(CheatHelper.dealAfterSaturatedChildAndRevert, (to)));
        assertFalse(ok);
        assertEq(to.balance, 5);
        // A change above the maximum balance saturates there.
        CheatHelper funded = new CheatHelper();
        vm.deal(address(funded), 10);
        (ok,) = address(funded).call(abi.encodeCall(CheatHelper.sendDealSelfMaxAndRevert, (to)));
        assertFalse(ok);
        assertEq(address(funded).balance, type(uint256).max);
    }

    function checkReplayedSymbolicBalanceSaturates(uint256 amount) public {
        address payable to = payable(address(0x2007));
        vm.deal(address(helper), amount);
        (bool ok,) = address(helper).call(abi.encodeCall(CheatHelper.sendDealZeroAndRevert, (to, amount)));
        assertFalse(ok);
        assertEq(to.balance, 0);
    }

    // Like Forge, the replay saturates at zero instead of wrapping below it.
    function checkReplayedBalanceDoesNotWrap() public {
        address payable to = payable(address(0x2008));
        vm.deal(address(helper), 10);
        (bool ok,) = address(helper).call(abi.encodeCall(CheatHelper.sendDealZeroAndRevert, (to, 10)));
        assertFalse(ok);
        assertEq(to.balance, type(uint256).max - 9);
    }

    function checkRolledBackDealFails(uint256 amount) public {
        vm.assume(amount != 0);
        (bool ok,) = address(helper).call(abi.encodeCall(CheatHelper.writeAndRevert, (amount)));
        assertFalse(ok);
        assertEq(TARGET.balance, 0);
    }
}
"#,
    );

    prj.add_test(
        "SymbolicLabel.t.sol",
        r#"
import "forge-std/Test.sol";

contract SymbolicLabel is Test {
    function checkLabelSymbolicAddress(address account, uint256 x) public {
        vm.label(account, "account");
        vm.label(address(0xBEEF), "beef");
        vm.assume(account != address(0xBEEF));
        assertEq(vm.getLabel(address(0xBEEF)), "beef");
        assertTrue(x != 7);
    }

    function labelCall(address account, uint256 size) internal returns (bool ok) {
        bytes4 selector = bytes4(keccak256("label(address,string)"));
        assembly {
            let p := mload(0x40)
            mstore(p, selector)
            mstore(add(p, 0x04), account)
            mstore(add(p, 0x24), 0x40)
            mstore(add(p, 0x44), 1)
            mstore(add(p, 0x64), shl(248, 0x61))
            ok := call(gas(), 0x7109709ECfa91a80626fF3989D68f67F5b1DD12D, 0, p, size, 0, 0)
        }
    }

    function checkLabelTruncatedCall(address account, uint256 x) public {
        assertTrue(labelCall(account, 100 + (x & 32)));
    }

    function checkLabelSelectorOnlyCall(address account, uint256 x) public {
        assertTrue(labelCall(account, 4 + (x & 128)));
    }

    function checkLabelSymbolicSizeCall(address account, uint256 x) public {
        assertTrue(labelCall(account, 101 + (x & 32)));
    }

    function checkGetLabelMayAlias(address account) public {
        vm.label(account, "account");
        assertEq(vm.getLabel(address(0xBEEF)), "unlabeled:0x000000000000000000000000000000000000bEEF");
    }
}
"#,
    );

    prj.add_test(
        "SymbolicExpectCallComplement.t.sol",
        r#"
interface Vm {
    function expectCall(address callee, bytes calldata data) external;
    function expectCall(address callee, bytes calldata data, uint64 count) external;
}

contract Target {
    function ping() external {}
}

contract SymbolicExpectCallComplement {
    Vm constant vm = Vm(0x7109709ECfa91a80626fF3989D68f67F5b1DD12D);
    Target target;

    function setUp() public {
        target = new Target();
    }

    function checkMaskedComplementCallee(uint256 x) public {
        address callee = address(uint160(~(x & ~uint256(0xff))));
        vm.expectCall(callee, abi.encodeWithSelector(Target.ping.selector), 0);
        target.ping();
    }

    function checkComplementCalleeNeverCalled(uint256 x) public {
        address callee = address(uint160(~x));
        vm.expectCall(callee, abi.encodeWithSelector(Target.ping.selector), 0);
        target.ping();
    }
}
"#,
    );

    assert_symbolic_witness(cmd.args(symbolic_contract("^(SymbolicPrankSender|SymbolicSetupCalleePrank|SymbolicSetupAccounts|SymbolicCheatWritesSurviveRevert|SymbolicLabel|SymbolicExpectCallComplement)$")))
        .failure()
        .stdout_eq(str![[r#"
...
Ran 31 tests for test/SymbolicPrankSender.t.sol:SymbolicPrankSender
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkConsoleDelegatecallKeepsPrank() ([METRICS])
[PASS] checkConstructorLeavesPrank() ([METRICS])
[PASS] checkCreateConsumesPrank() ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkCreateConsumesStartPrank() ([METRICS])
[PASS] checkDeployCodeAtMaxNonce() ([METRICS])
[PASS] checkDeployCodeConsumesPrank() ([METRICS])
[PASS] checkDeployCodeUsesLeftPrank() ([METRICS])
[PASS] checkDirtyPrankWord() ([METRICS])
[PASS] checkIsolatedCallKeepsLeftOrigin() ([METRICS])
[FAIL: vm.startPrank: cannot overwrite a prank until it is applied at least once; counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkLeftPrankRejectsUnusedOverwrite() ([METRICS])
[PASS] checkLeftStartPrankApplies(address,address,bool) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkLeftStartPrankIsLost() ([METRICS])
[PASS] checkLibraryCaller(address) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkLibraryCallerIsNeverPranked(address) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkLibraryKeepsPrank() ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkMockedDelegatecallKeepsPrank() ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkMockedDelegatecallLeavesPrankUnused() ([METRICS])
[FAIL: vm.prank: cannot override an ongoing prank with a single vm.prank; use vm.startPrank to override the current prank; counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkNestedPrankRejectsOuterStartPrank() ([METRICS])
[FAIL: vm.startPrank: cannot override an ongoing prank with a single vm.prank; use vm.startPrank to override the current prank; counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkNestedStartPrankRejectsOuterPrank() ([METRICS])
[PASS] checkPrankCreate() ([METRICS])
[FAIL: vm.prank: cannot override an ongoing prank with a single vm.prank; use vm.startPrank to override the current prank; counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkPrankRejectsOngoingStartPrankOverride() ([METRICS])
[FAIL: vm.prank: cannot overwrite a prank until it is applied at least once; counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkPrankRejectsUnusedPrankOverwrite() ([METRICS])
[PASS] checkPrankedLibrary(address,address) ([METRICS])
[PASS] checkPrankedSelfCall(bytes32) ([METRICS])
[PASS] checkStartPrankCreate2(address) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkStopPrankEndsLibraryOrigin() ([METRICS])
[PASS] checkSymbolicPrank(address) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkSymbolicPrankCreate(address) ([METRICS])
[PASS] checkSymbolicPrankOrigin(address,address) ([METRICS])
[PASS] checkSymbolicStartPrank(address) ([METRICS])
[PASS] checkSymbolicStartPrankOrigin(address,address) ([METRICS])
Suite result: FAILED. 17 passed; 14 failed; 0 skipped; [ELAPSED]

Ran 1 test for test/SymbolicPrankSender.t.sol:SymbolicSetupCalleePrank
[PASS] checkSetupCalleePrank() ([METRICS])
Suite result: ok. 1 passed; 0 failed; 0 skipped; [ELAPSED]

Ran 22 tests for test/SymbolicSetupAccounts.t.sol:SymbolicSetupAccounts
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkBalance(address) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkCheatcodeBalance(address) ([METRICS])
[FAIL: incomplete symbolic execution (Stuck): unsupported symbolic execution feature: symbolic cheatcode CALL input size] checkCheatcodeCallInputSize(address,uint256) ([METRICS])
[FAIL: next call did not revert as expected; counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkCheatcodeCallKeepsExpectRevert(address) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkCheatcodeCallRevertData(address) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkCheatcodeCallcode(address) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkCheatcodeDelegateCall(address) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkCodeCopy(address) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkCodeHash(address) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkCodeLength(address) ([METRICS])
[FAIL: assertion failed; counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkCompatibilityAlias(address) ([METRICS])
[FAIL: incomplete symbolic execution (Stuck): unsupported symbolic execution feature: symbolic cheatcode CALL target] checkCompatibilityAliasSymbolicVmCall(address) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkCompatibilityEtchedCode() ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkHighLevelCall(address,bool) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkSetupCheatcodeState() ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkSetupEmptyMock() ([METRICS])
[FAIL: expected call to [..] with data 0xa035b1fe to be called 0 times, but was called 1 time; counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkSetupExpectCall(bool) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkSetupMock() ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkSetupPrank() ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkSetupRecordedLogs() ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkSetupUsedPrankCanBeReplaced() ([METRICS])
[FAIL: unknown cheatcode with selector 0x5c36b186; you may have a mismatch between the `Vm` interface (likely in `forge-std`) and the `forge` version; counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkUnconstrainedHighLevelCall(address) ([METRICS])
Suite result: FAILED. 0 passed; 22 failed; 0 skipped; [ELAPSED]

Ran 19 tests for test/SymbolicCheatWritesSurviveRevert.t.sol:SymbolicCheatWritesSurviveRevert
[PASS] checkNonceAfterSnapshotRestoreOfCreation() ([METRICS])
[FAIL: assertion failed: 0 != [..]; counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkReplayedBalanceDoesNotWrap() ([METRICS])
[PASS] checkReplayedBalanceSaturates() ([METRICS])
[PASS] checkReplayedSymbolicBalanceSaturates(uint256) ([METRICS])
[FAIL: assertion failed: [..] != 0; counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkRolledBackDealFails(uint256) ([METRICS])
[PASS] checkSymbolicTargetWriteSurvivesRestore(address,uint256) ([METRICS])
[PASS] checkSymbolicTargetWriteSurvivesRevert(address) ([METRICS])
[FAIL: assertion failed: 0 != 5; counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkUnchangedWriteAfterSnapshotRestoreDropped(address) ([METRICS])
[PASS] checkUnchangedWritesAfterRestoreSurviveRevert(address) ([METRICS])
[PASS] checkUnchangedWritesSurviveRevert(address) ([METRICS])
[FAIL: incomplete symbolic execution (Stuck): unsupported symbolic execution feature: failed call with vm.deal through a symbolic address that may name an account it reached later] checkWriteAfterSnapshotRestoreMissesTarget(address) ([METRICS])
[FAIL: incomplete symbolic execution (Stuck): unsupported symbolic execution feature: failed call with vm.deal through a symbolic address that may name an account it reached later] checkWriteBeforeSnapshotRestoreMissesTarget(address) ([METRICS])
[FAIL: assertion failed; counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkWritesAfterSnapshotRestoreDropped() ([METRICS])
[PASS] checkWritesAfterSnapshotRestoreSetValues() ([METRICS])
[PASS] checkWritesAroundSnapshotRestoreSurvive() ([METRICS])
[PASS] checkWritesBetweenSnapshotRestoresSurvive() ([METRICS])
[PASS] checkWritesSurviveAsDeltas() ([METRICS])
[PASS] checkWritesSurviveFailedFrames() ([METRICS])
[PASS] checkWritesSurviveNestedRevert(uint256) ([METRICS])
Suite result: FAILED. 13 passed; 6 failed; 0 skipped; [ELAPSED]

Ran 5 tests for test/SymbolicLabel.t.sol:SymbolicLabel
[FAIL: incomplete symbolic execution (Stuck): unsupported symbolic execution feature: symbolic vm.getLabel alias] checkGetLabelMayAlias(address) ([METRICS])
[FAIL: incomplete symbolic execution (Stuck): unsupported symbolic execution feature: symbolic vm.label CALL input size] checkLabelSelectorOnlyCall(address,uint256) ([METRICS])
[FAIL: assertion failed; counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkLabelSymbolicAddress(address,uint256) ([METRICS])
[PASS] checkLabelSymbolicSizeCall(address,uint256) ([METRICS])
[FAIL: incomplete symbolic execution (Stuck): unsupported symbolic execution feature: symbolic vm.label CALL input size] checkLabelTruncatedCall(address,uint256) ([METRICS])
Suite result: FAILED. 1 passed; 4 failed; 0 skipped; [ELAPSED]

Ran 2 tests for test/SymbolicExpectCallComplement.t.sol:SymbolicExpectCallComplement
[FAIL: expected call to [..] with data 0x5c36b186 to be called 0 times, but was called 1 time; counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkComplementCalleeNeverCalled(uint256) ([METRICS])
[PASS] checkMaskedComplementCallee(uint256) ([METRICS])
Suite result: FAILED. 1 passed; 1 failed; 0 skipped; [ELAPSED]
...
"#]].unordered());
}

// A balance the fork backend fails to read makes the run incomplete instead of reading zero.
#[forgetest_init]
async fn symbolic_fork_balance_read_error_is_incomplete(prj: _, cmd: _) {
    let (api, handle) = spawn(NodeConfig::test()).await;
    let account = address!("0x000000000000000000000000000000000000bEEF");
    api.anvil_set_balance(account, U256::from(10).pow(U256::from(18))).await.unwrap();
    let endpoint = rpc::spawn_rpc_proxy_failing_account(handle.http_endpoint(), account).await;

    prj.add_test(
        "SymbolicForkBalance.t.sol",
        r#"
import "forge-std/Test.sol";

contract SymbolicForkBalance is Test {
    function checkForkBalance() public view {
        assertEq(address(0xBEEF).balance, 0);
    }
}
"#,
    );

    assert_symbolic(cmd.args([
        "test",
        "--symbolic",
        "--fork-url",
        &endpoint,
        "--match-contract",
        "SymbolicForkBalance",
    ]))
    .failure()
    .stdout_eq(str![[r#"
...
[FAIL: incomplete symbolic execution (Error): backend error: failed to get account for 0x000000000000000000000000000000000000bEEF: server returned an error response: error code -32000: account unavailable] checkForkBalance() (block: 0) ([METRICS])
...
"#]]);
}
// A payment through a free address adds to what the account it names already holds on the fork.
#[forgetest_init]
async fn symbolic_fork_payment_adds_to_late_balance(prj: _, cmd: _) {
    let (api, handle) = spawn(NodeConfig::test()).await;
    let account = address!("0x000000000000000000000000000000000000bEEF");
    api.anvil_set_balance(account, U256::from(100)).await.unwrap();

    prj.add_test(
        "SymbolicForkPayment.t.sol",
        r#"
import "forge-std/Test.sol";

contract SymbolicForkPayment is Test {
    address constant LATE = address(0xBEEF);

    function ping() external {}

    function pay(address who) internal returns (bool ok) {
        vm.prank(who);
        this.ping();
        (ok,) = who.call{value: 1}("");
    }

    // Fails: `LATE` held 100 wei before the payment.
    function checkForkPayment(address who) public {
        bool ok = pay(who);
        assert(!ok || LATE.balance != 101);
    }

    function checkForkBalance(address who) public {
        bool ok = pay(who);
        assert(LATE.balance == (ok && who == LATE ? 101 : 100));
    }

    // Fails: `vm.deal` replaces what `LATE` held.
    function checkForkDeal(address who) public {
        vm.deal(who, 5);
        assert(LATE.balance != 5);
    }
}
"#,
    );

    assert_symbolic(cmd.args([
        "test",
        "--symbolic",
        "--fork-url",
        &handle.http_endpoint(),
        "--match-contract",
        "SymbolicForkPayment",
    ]))
    .failure()
    .stdout_eq(str![[r#"
...
Ran 3 tests for test/SymbolicForkPayment.t.sol:SymbolicForkPayment
[PASS] checkForkBalance(address) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] calldata=[..] args=[0x000000000000000000000000000000000000bEEF]] checkForkDeal(address) (block: 0) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] calldata=[..] args=[0x000000000000000000000000000000000000bEEF]] checkForkPayment(address) (block: 0) ([METRICS])
Suite result: FAILED. 1 passed; 2 failed; 0 skipped; [ELAPSED]
...
"#]]);
}

#[forgetest_init]
fn symbolic_vm_assert_cheatcodes_find_counterexample(prj: _, cmd: _) {
    prj.update_config(|config| config.invariant.runs = 0);

    prj.add_test(
        "SymbolicVmAssert.t.sol",
        r#"
import "forge-std/Test.sol";

contract SymbolicVmAssertInner is Test {
    function requireNotBeef(uint256 x) external pure {
        vm.assertTrue(x != 0xBEEF);
    }
}

contract SymbolicVmAssert is Test {
    SymbolicVmAssertInner inner = new SymbolicVmAssertInner();

    function checkVmAssert(uint256 x) public {
        vm.assertNotEq(x, uint256(42));
    }

    // The allocation makes the free memory pointer, and so the cheatcode input offset, symbolic.
    function checkVmAssertAfterSymbolicAlloc(uint8 n) public pure {
        new bytes(n);
        vm.assertTrue(n != 37);
    }

    // A failed assertion reverts the callee, and the caller catches that revert.
    function checkCaughtVmAssert(uint256 x) public {
        try inner.requireNotBeef(x) {} catch {}
    }

    function storeFailed(uint256 x) external {
        if (x == 0xF00D) {
            vm.store(address(vm), bytes32("failed"), bytes32(uint256(1)));
        }
        revert();
    }

    // A fail slot write inside a reverted frame is rolled back.
    function checkCaughtFailSlotStore(uint256 x) public {
        try this.storeFailed(x) {} catch {}
    }

    function checkPassingBranchSurvives(uint256 x) public {
        try vm.assertTrue(x == 0) { assert(false); } catch {}
    }

    function checkCustomPayload() public {
        try vm.assertTrue(false, "custom") {} catch (bytes memory data) {
            bytes memory expected = abi.encodeWithSignature("CheatcodeError(string)", "custom");
            assert(keccak256(data) != keccak256(expected));
        }
    }

    // A failed assertion fails the test even when the test then reverts.
    function checkCaughtAssertThenRevert(uint256 x) public {
        try vm.assertTrue(x != 7) {} catch {}
        require(x != 7);
    }

    /// forge-config: default.assertions_revert = false
    function checkSoftAssertThenRevert(uint256 x) public {
        vm.assertTrue(x != 7);
        require(x != 7);
    }

    // Forge's argument checks still apply to an input at a symbolic offset.
    function checkChainIdAfterSymbolicAlloc(uint8 n) public {
        new bytes(n);
        vm.chainId(uint256(1) << 64);
    }

    // Forge cannot decode an input this short, so its missing argument must not read as zero.
    function checkShortCallAfterSymbolicAlloc(uint8 n, address who) public {
        new bytes(n);
        bytes memory data = abi.encodePacked(vm.deal.selector, uint256(uint160(who)));
        address target = address(vm);
        bool ok;
        assembly {
            ok := call(gas(), target, 0, add(data, 32), 36, 0, 0)
        }
        assertTrue(ok);
    }
}

contract SymbolicCaughtAssertionHandler is Test {
    function caught() external {
        try vm.assertTrue(false) {} catch {}
    }

    function caughtThenRevert() external {
        try vm.assertTrue(false) {} catch {}
        revert("later revert");
    }
}

contract SymbolicCaughtAssertionInvariant is Test {
    SymbolicCaughtAssertionHandler handler = new SymbolicCaughtAssertionHandler();

    function setUp() public { targetContract(address(handler)); }

    /// forge-config: default.symbolic.invariant_depth = 1
    function invariant_caughtAssertionFailsHandler() public {}
}
"#,
    );

    assert_symbolic(cmd.args(symbolic_contract("SymbolicVmAssert$")))
        .failure()
        .stdout_eq(str![[r#"
...
Ran 10 tests for test/SymbolicVmAssert.t.sol:SymbolicVmAssert
[FAIL: EvmError: Revert; counterexample: 		[SENDER] [SENDER] calldata=0x91c2e0250000000000000000000000000000000000000000000000000000000000000007 args=[7]] checkCaughtAssertThenRevert(uint256) ([METRICS])
[PASS] checkCaughtFailSlotStore(uint256) ([METRICS])
[PASS] checkCaughtVmAssert(uint256) ([METRICS])
[FAIL: vm.chainId: chain ID must be less than 2^64; counterexample: 		[SENDER] [SENDER] calldata=0x304d83d50000000000000000000000000000000000000000000000000000000000000000 args=[0]] checkChainIdAfterSymbolicAlloc(uint8) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] calldata=0x[..] args=[]] checkCustomPayload() ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] calldata=0x[..] args=[[..]]] checkPassingBranchSurvives(uint256) ([METRICS])
[FAIL: incomplete symbolic execution (Stuck): unsupported symbolic execution feature: short cheatcode CALL] checkShortCallAfterSymbolicAlloc(uint8,address) ([METRICS])
[FAIL: EvmError: Revert; counterexample: 		[SENDER] [SENDER] calldata=0xc20c2adc0000000000000000000000000000000000000000000000000000000000000007 args=[7]] checkSoftAssertThenRevert(uint256) ([METRICS])
[FAIL: assertion failed: 42 == 42; counterexample: 		[SENDER] [SENDER] calldata=0xdaaeb166000000000000000000000000000000000000000000000000000000000000002a args=[42]] checkVmAssert(uint256) ([METRICS])
[FAIL: assertion failed; counterexample: 		[SENDER] [SENDER] calldata=0x8dbe55f80000000000000000000000000000000000000000000000000000000000000025 args=[37]] checkVmAssertAfterSymbolicAlloc(uint8) ([METRICS])
Suite result: FAILED. 2 passed; 8 failed; 0 skipped; [ELAPSED]
...
"#]]);

    assert_symbolic_witness(
        cmd.forge_fuse().args(symbolic_contract("SymbolicCaughtAssertionInvariant$")),
    )
    .failure()
    .stdout_eq(str![[r#"
...
Ran 1 test for test/SymbolicVmAssert.t.sol:SymbolicCaughtAssertionInvariant
...
"#]]);
}

// `assertApproxEq*` and the decimal comparisons follow Forge's semantics, including a relative
// delta that is undefined for a zero `right` or does not fit in a word.
// `vm.randomBytes` with concrete and bounded symbolic lengths, and the `vm.randomUint` edge
// cases Forge rejects or fixes.
#[forgetest_init]
fn symbolic_cheatcodes_assertions_code_and_environment(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicApproxAssert.t.sol",
        r#"
import "forge-std/Test.sol";

contract SymbolicApproxAssert is Test {
    function checkConcreteApprox() public pure {
        vm.assertApproxEqAbs(uint256(100), uint256(101), 1);
        vm.assertApproxEqAbs(int256(-1), int256(1), 2);
        vm.assertApproxEqAbs(type(int256).min, type(int256).max, type(uint256).max);
        vm.assertApproxEqRel(uint256(0), uint256(0), 0);
        vm.assertApproxEqRel(uint256(99), uint256(100), 0.01e18);
        vm.assertApproxEqRel(int256(-99), int256(-100), 0.01e18, "rel");
        vm.assertApproxEqAbsDecimal(uint256(100), uint256(101), 1, 18);
        vm.assertApproxEqRelDecimal(int256(-99), int256(-100), 0.01e18, 18);
        vm.assertApproxEqRel(type(int256).min, type(int256).min, 0);
        vm.assertApproxEqAbsDecimal(int256(-1), int256(1), 2, 18, "abs");
        vm.assertApproxEqRelDecimal(uint256(99), uint256(100), 0.01e18, 18, "rel");
        assertApproxEqAbs(uint256(7), uint256(9), 2);
        assertApproxEqRel(uint256(1000), uint256(1010), 0.01e18);
    }

    function checkConcreteDecimalOrder() public pure {
        vm.assertGtDecimal(uint256(2), uint256(1), 18);
        vm.assertGeDecimal(int256(-1), int256(-1), 18);
        vm.assertLtDecimal(uint256(1), uint256(2), 18, "lt");
        vm.assertLeDecimal(int256(-2), int256(-1), 18);
        vm.assertNotEqDecimal(uint256(1), uint256(2), 18);
        vm.assertNotEqDecimal(int256(-1), int256(1), 18);
        vm.assertLeDecimal(int256(-1), int256(1), 18);
        vm.assertGtDecimal(int256(1), int256(-1), 18);
    }

    function checkAbsFullDelta() public pure {
        vm.assertApproxEqAbs(type(int256).min, type(int256).max, type(uint256).max - 1);
    }

    function checkRelNegativeRight() public pure {
        vm.assertApproxEqRel(int256(-50), int256(-100), 0.1e18);
    }

    function checkRelZeroRight(uint256 x) public pure {
        vm.assertApproxEqRel(x, uint256(0), type(uint256).max);
    }

    function checkRelOverflow() public pure {
        vm.assertApproxEqRel(type(uint256).max, uint256(1), type(uint256).max);
    }

    function checkAbs(uint128 x) public pure {
        vm.assertApproxEqAbs(uint256(x), uint256(x) + 1, 1);
    }

    function checkRelSafe(uint64 x) public pure {
        vm.assume(x > 0);
        vm.assertApproxEqRel(uint256(x) * 100, uint256(x) * 101, 0.01e18);
    }

    function checkAbsFails(uint256 x) public pure {
        vm.assertApproxEqAbs(x, uint256(1000), 5);
    }

    function checkRelFails(uint256 x) public pure {
        vm.assertApproxEqRel(x, uint256(1000), 0.1e18);
    }

    function checkSignedAbsFails(int256 x) public pure {
        vm.assertApproxEqAbs(x, int256(-3), 1);
    }

    function checkGtDecimalFails(uint256 x) public pure {
        vm.assertGtDecimal(x, uint256(7), 18, "too small");
    }

    // Forge rejects a message whose length word is past the input.
    function checkMessageOutsideInput(uint256 x) public view {
        bytes4 selector = bytes4(keccak256("assertApproxEqAbs(uint256,uint256,uint256,string)"));
        bool ok;
        assembly {
            let p := mload(0x40)
            mstore(p, selector)
            mstore(add(p, 0x04), x)
            mstore(add(p, 0x24), x)
            mstore(add(p, 0x44), 0)
            mstore(add(p, 0x64), 0x80)
            ok := staticcall(gas(), 0x7109709ECfa91a80626fF3989D68f67F5b1DD12D, p, 0x84, 0, 0)
        }
        assert(ok);
    }

    // Every message length the input allows fits it.
    function checkSymbolicMessageLength(uint256 x) public view {
        bytes4 selector = bytes4(keccak256("assertGe(uint256,uint256,string)"));
        bool ok;
        assembly {
            let p := mload(0x40)
            mstore(p, selector)
            mstore(add(p, 0x04), x)
            mstore(add(p, 0x24), x)
            mstore(add(p, 0x44), 0x60)
            mstore(add(p, 0x64), and(x, 31))
            mstore(add(p, 0x84), 0)
            ok := staticcall(gas(), 0x7109709ECfa91a80626fF3989D68f67F5b1DD12D, p, 0xa4, 0, 0)
        }
        assert(ok);
    }

    // Forge rejects every odd `x`, whose message length wraps the end past the input.
    function checkWrappingMessageLength(uint256 x) public view {
        bytes4 selector = bytes4(keccak256("assertGe(uint256,uint256,string)"));
        bool ok;
        assembly {
            let p := mload(0x40)
            mstore(p, selector)
            mstore(add(p, 0x04), x)
            mstore(add(p, 0x24), x)
            mstore(add(p, 0x44), 0x60)
            mstore(add(p, 0x64), sub(0, mul(and(x, 1), 0x84)))
            mstore(add(p, 0x84), 0)
            ok := staticcall(gas(), 0x7109709ECfa91a80626fF3989D68f67F5b1DD12D, p, 0xa4, 0, 0)
        }
        assert(ok);
    }

    // Forge rejects the 132-byte input, which misses the message byte.
    function checkMessageBytesOutsideInput(uint256 x) public view {
        bytes4 selector = bytes4(keccak256("assertGe(uint256,uint256,string)"));
        bool ok;
        assembly {
            let p := mload(0x40)
            mstore(p, selector)
            mstore(add(p, 0x04), x)
            mstore(add(p, 0x24), x)
            mstore(add(p, 0x44), 0x60)
            mstore(add(p, 0x64), 1)
            mstore(add(p, 0x84), 0)
            ok := staticcall(gas(), 0x7109709ECfa91a80626fF3989D68f67F5b1DD12D, p, add(0x84, and(x, 0x20)), 0, 0)
        }
        assert(ok);
    }

    // Forge rejects the 68-byte input, which misses the message offset word.
    function checkMessageHeadOutsideInput(uint256 x) public view {
        bytes4 selector = bytes4(keccak256("assertGe(uint256,uint256,string)"));
        bool ok;
        assembly {
            let p := mload(0x40)
            mstore(p, selector)
            mstore(add(p, 0x04), 0)
            mstore(add(p, 0x24), x)
            mstore(add(p, 0x44), 0)
            ok := staticcall(gas(), 0x7109709ECfa91a80626fF3989D68f67F5b1DD12D, p, 0x44, 0, 0)
        }
        if (x == 0) assert(ok);
    }

    // Forge rejects the 68-byte input, which misses `maxDelta`.
    function checkShortSymbolicInput(uint256 x) public view {
        bytes4 selector = bytes4(keccak256("assertApproxEqAbs(uint256,uint256,uint256)"));
        bool ok;
        assembly {
            let p := mload(0x40)
            mstore(p, selector)
            mstore(add(p, 0x04), x)
            mstore(add(p, 0x24), x)
            mstore(add(p, 0x44), 0)
            ok := staticcall(gas(), 0x7109709ECfa91a80626fF3989D68f67F5b1DD12D, p, add(68, and(x, 32)), 0, 0)
        }
        assert(ok);
    }
}
"#,
    );

    prj.add_test(
        "SymbolicEtch.t.sol",
        r#"
import "forge-std/Test.sol";

interface IEtchedHelper {
    function value() external pure returns (uint256);
}

contract EtchedHelper {
    function value() external pure returns (uint256) {
        return 99;
    }
}

contract EtchedImmutable {
    uint256 public immutable stored;

    constructor(uint256 value) {
        stored = value;
    }

    // Makes the code longer than `max_dynamic_length`.
    function text() external pure returns (string memory) {
        return "The code that a constructor with a symbolic argument returns contains that argument as an immutable";
    }
}

contract SymbolicEtch is Test {
    function checkEtch(uint256) public {
        address target = address(0xBEEF);
        bytes memory code = vm.getDeployedCode("SymbolicEtch.t.sol:EtchedHelper");
        vm.etch(target, code);

        assertGt(target.code.length, 0);
        assertEq(IEtchedHelper(target).value(), 99);

        vm.etch(address(0xC0DE), new bytes(300));
        assertEq(address(0xC0DE).code.length, 300);
    }

    function checkEtchSymbolicBytes(uint8 value) public {
        address target = address(0xCAFE);
        bytes memory code = abi.encodePacked(bytes1(0x60), bytes1(value), bytes1(0x00));
        vm.etch(target, code);

        assertEq(target.code.length, 3);

        bytes memory copied = new bytes(3);
        assembly {
            extcodecopy(target, add(copied, 0x20), 0, 3)
        }

        assertEq(copied[0], bytes1(0x60));
        assertEq(copied[1], bytes1(value));
        assertEq(copied[2], bytes1(0x00));
    }

    // Runs a constructor at a chosen address, as forge-std's `deployCodeTo` does.
    function checkEtchSymbolicImmutable(uint256 value) public {
        address target = address(0xF00D);
        vm.etch(target, abi.encodePacked(type(EtchedImmutable).creationCode, abi.encode(value)));
        (bool ok, bytes memory runtime) = target.call("");
        assert(ok && runtime.length > 256);
        vm.etch(target, runtime);
        assertEq(EtchedImmutable(target).stored(), value);
    }

    // PUSH1 4; JUMP; op; JUMPDEST; STOP. A PUSH1 `op` turns the JUMPDEST into push data, so the
    // jump table depends on the symbolic byte.
    function checkEtchSymbolicJumpTable(bytes1 op) public {
        address target = address(0xC0DE);
        vm.etch(target, abi.encodePacked(hex"600456", op, hex"5b00"));

        (bool ok,) = target.call("");
        assert(ok);
    }
}
"#,
    );

    prj.add_test(
        "SymbolicEtchEip7702.t.sol",
        r#"
import "forge-std/Test.sol";

contract SymbolicEtchEip7702 is Test {
    function checkEtchRejectsConcreteMalformedDelegation() public {
        vm.etch(address(0xD00D), hex"ef01010000000000000000000000000000000000000000");
    }

    function checkEtchRejectsMalformedDelegation(bytes2 version) public {
        vm.assume(bytes1(version) == hex"01");
        vm.assume(version != hex"0100");
        vm.etch(address(0xD00D), abi.encodePacked(hex"ef", version, address(0)));
    }

    function checkEtchAllowsLegacyPrefix() public {
        address target = address(0xD00D);
        vm.etch(target, hex"ef02000000000000000000000000000000000000000000");
        assertEq(target.code.length, 23);
    }
}
"#,
    );

    prj.add_test(
        "SymbolicBlockEnvironment.t.sol",
        r#"
import "forge-std/Test.sol";

contract SymbolicBlockEnvironment is Test {
    function checkBlockEnvironment(uint256) public {
        bytes32 randomness = bytes32(uint256(0xabc));

        vm.warp(123);
        assertEq(vm.getBlockTimestamp(), 123);
        assertEq(block.timestamp, 123);

        vm.txGasPrice(7);
        assertEq(tx.gasprice, 7);

        vm.prevrandao(randomness);
        assertEq(block.prevrandao, uint256(randomness));

        vm.blobBaseFee(11);
        assertEq(block.blobbasefee, 11);
        assertEq(vm.getBlobBaseFee(), 11);

        bytes32[] memory hashes = new bytes32[](2);
        hashes[0] = bytes32(uint256(0x1111));
        hashes[1] = bytes32(uint256(0x2222));
        vm.blobhashes(hashes);

        assertEq(blobhash(0), hashes[0]);
        assertEq(blobhash(1), hashes[1]);
        assertEq(blobhash(2), bytes32(0));

        bytes32[] memory got = vm.getBlobhashes();
        assertEq(got.length, 2);
        assertEq(got[0], hashes[0]);
        assertEq(got[1], hashes[1]);
    }

    function activeFork() external view returns (uint256) {
        return vm.activeFork();
    }

    function rollFork(uint256 blockNumber) external {
        vm.rollFork(blockNumber);
    }

    // The concrete twin pins the messages.
    function checkNoActiveFork() public {
        assertFalse(isFork());
        vm.expectRevert("vm.activeFork: no active fork");
        this.activeFork();
        vm.expectRevert("vm.rollFork: No fork active");
        this.rollFork(block.number);
    }

    function testNoActiveFork() public {
        checkNoActiveFork();
    }

    // Concretely `revertToState` restores the block environment and gas price with the state.
    function checkSnapshotRestoresEnvironment(uint256) public {
        vm.chainId(5);
        vm.roll(100);
        vm.warp(1000);
        vm.txGasPrice(7);
        uint256 snapshotId = vm.snapshotState();
        vm.chainId(6);
        vm.roll(200);
        vm.warp(2000);
        vm.txGasPrice(8);

        assertTrue(vm.revertToState(snapshotId));
        assertEq(block.chainid, 5);
        assertEq(block.number, 100);
        assertEq(block.timestamp, 1000);
        assertEq(tx.gasprice, 7);
    }
}
"#,
    );

    prj.add_test(
        "SymbolicPreparedEnvironment.t.sol",
        r#"
import "forge-std/Test.sol";

contract SymbolicPreparedEnvironment is Test {
    function setUp() public {
        vm.chainId(424242);
        vm.roll(12345);
        vm.warp(67890);
        vm.fee(77);
        vm.prevrandao(bytes32(uint256(99)));
        vm.coinbase(address(0xBEEF));
        vm.txGasPrice(66);
    }

    function checkPreparedEnvironment(uint256 x) public {
        if (x > 1) return;

        assertEq(block.chainid, 424242);
        assertEq(block.number, 12345);
        assertEq(block.timestamp, 67890);
        assertEq(block.basefee, 77);
        assertEq(block.prevrandao, 99);
        assertEq(block.coinbase, address(0xBEEF));
        assertEq(tx.gasprice, 66);
    }
}
"#,
    );

    prj.add_test(
        "SymbolicEnvironmentArgumentChecks.t.sol",
        r#"
import "forge-std/Test.sol";

// Arguments Forge's cheatcodes reject, with a symbolic and with constant values.
contract SymbolicEnvironmentArgumentChecks is Test {
    function checkChainIdRejectsLargeValue(uint256 chainId) public {
        vm.chainId(chainId);
    }

    function checkFeeRejectsLargeValue() public {
        vm.fee(uint256(1) << 64);
    }

    function checkTxGasPriceRejectsLargeValue() public {
        vm.txGasPrice(uint256(1) << 64);
    }

    function checkBlobBaseFeeRejectsLargeValue() public {
        vm.blobBaseFee(uint256(1) << 128);
    }

    function checkSetBlockhashRejectsLargeBlockNumber() public {
        vm.setBlockhash(uint256(1) << 64, bytes32(uint256(1)));
    }

    function checkDifficultyRejectedAfterParis() public {
        vm.difficulty(1);
    }

    function checkComputeCreateAddressRejectsLargeNonce(uint256 nonce) public view {
        try vm.computeCreateAddress(address(this), nonce) returns (address) {} catch { assert(false); }
    }

    function checkStoreRejectsPrecompile() public {
        vm.store(address(1), bytes32(0), bytes32(uint256(1)));
    }

    function checkEtchRejectsPrecompile() public {
        vm.etch(address(4), hex"00");
    }
}
"#,
    );

    prj.add_test(
        "SymbolicRandomBytes.t.sol",
        r#"
import "forge-std/Test.sol";

contract SymbolicRandomBytes is Test {
    function checkRandomBytes(uint256) public {
        bytes memory data = vm.randomBytes(3);

        assertEq(data.length, 3);
        vm.assume(data[0] == bytes1(0x11));
        vm.assume(data[1] == bytes1(0x22));
        vm.assume(data[2] == bytes1(0x33));

        assertTrue(data[0] == bytes1(0x11));
        assertTrue(data[1] == bytes1(0x22));
        assertTrue(data[2] == bytes1(0x33));
    }

    function checkRandomUintRangeRejectsMinAboveMax(uint256 min, uint256 max) public {
        vm.randomUint(min, max);
    }

    function checkRandomUintZeroBitsIsZero(uint256 x) public {
        if (x == 7) assertEq(vm.randomUint(0), 0);
    }
}
"#,
    );

    prj.add_test(
        "SymbolicRandomBytesLength.t.sol",
        r#"
import "forge-std/Test.sol";

contract SymbolicRandomBytesLength is Test {
    function checkRandomBytesSymbolicLength(uint8 n) public {
        uint256 len = uint256(n);
        vm.assume(len <= 3);

        bytes memory data = vm.randomBytes(len);

        assertEq(data.length, len);
    }
}
"#,
    );

    prj.add_test(
        "SymbolicFfiDisabled.t.sol",
        r#"
import "forge-std/Test.sol";

contract SymbolicFfiDisabled is Test {
    function checkFfiDisabled(uint256) public {
        string[] memory input = new string[](1);
        input[0] = "true";
        vm.ffi(input);
    }
}
"#,
    );

    prj.add_test(
        "SymbolicDealGasValue.t.sol",
        r#"
import "forge-std/Test.sol";

contract SymbolicDealGasValue is Test {
    function checkGasDealValue() public {
        vm.deal(address(this), gasleft());
    }
}
"#,
    );

    prj.add_test(
        "SymbolicDerivedDealGasValue.t.sol",
        r#"
import "forge-std/Test.sol";

contract SymbolicDerivedDealGasValue is Test {
    function checkDerivedGasDealValue() public {
        vm.deal(address(this), gasleft() + 1);
    }
}
"#,
    );

    assert_symbolic_witness(cmd.args(symbolic_contract("^(SymbolicApproxAssert|SymbolicEtch|SymbolicEtchEip7702|SymbolicBlockEnvironment|SymbolicPreparedEnvironment|SymbolicEnvironmentArgumentChecks|SymbolicRandomBytes|SymbolicRandomBytesLength|SymbolicFfiDisabled|SymbolicDealGasValue|SymbolicDerivedDealGasValue)$")))
        .failure()
        .stdout_eq(str![[r#"
...
Ran 18 tests for test/SymbolicApproxAssert.t.sol:SymbolicApproxAssert
[PASS] checkAbs(uint128) ([METRICS])
[FAIL: assertion failed: 0 !~= 1000 (max delta: 5, real delta: 1000); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkAbsFails(uint256) ([METRICS])
[FAIL: assertion failed: -57896044618658097711785492504343953926634992332820282019728792003956564819968 !~= 57896044618658097711785492504343953926634992332820282019728792003956564819967 (max delta: 115792089237316195423570985008687907853269984665640564039457584007913129639934, real delta: 115792089237316195423570985008687907853269984665640564039457584007913129639935); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkAbsFullDelta() ([METRICS])
[PASS] checkConcreteApprox() ([METRICS])
[PASS] checkConcreteDecimalOrder() ([METRICS])
[FAIL: too small: 0.000000000000000000 <= 0.000000000000000007; counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkGtDecimalFails(uint256) ([METRICS])
[FAIL: incomplete symbolic execution (Stuck): unsupported symbolic execution feature: symbolic assertion message] checkMessageBytesOutsideInput(uint256) ([METRICS])
[FAIL: incomplete symbolic execution (Stuck): unsupported symbolic execution feature: symbolic assertion message] checkMessageHeadOutsideInput(uint256) ([METRICS])
[FAIL: incomplete symbolic execution (Stuck): unsupported symbolic execution feature: symbolic assertion message] checkMessageOutsideInput(uint256) ([METRICS])
[FAIL: assertion failed: 0 !~= 1000 (max delta: 10.0000000000000000%, real delta: 100.0000000000000000%); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkRelFails(uint256) ([METRICS])
[FAIL: assertion failed: -50 !~= -100 (max delta: 10.0000000000000000%, real delta: 50.0000000000000000%); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkRelNegativeRight() ([METRICS])
[FAIL: assertion failed: overflow in delta calculation; counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkRelOverflow() ([METRICS])
[PASS] checkRelSafe(uint64) ([METRICS])
[FAIL: assertion failed: 1 !~= 0 (max delta: 11579208923731619542357098500868790785326998466564056403945758.4007913129639935%, real delta: undefined); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkRelZeroRight(uint256) ([METRICS])
[FAIL: incomplete symbolic execution (Stuck): unsupported symbolic execution feature: symbolic cheatcode CALL input size] checkShortSymbolicInput(uint256) ([METRICS])
[FAIL: assertion failed: 0 !~= -3 (max delta: 1, real delta: 3); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkSignedAbsFails(int256) ([METRICS])
[PASS] checkSymbolicMessageLength(uint256) ([METRICS])
[FAIL: incomplete symbolic execution (Stuck): unsupported symbolic execution feature: symbolic assertion message] checkWrappingMessageLength(uint256) ([METRICS])
Suite result: FAILED. 5 passed; 13 failed; 0 skipped; [ELAPSED]

Ran 4 tests for test/SymbolicEtch.t.sol:SymbolicEtch
[PASS] checkEtch(uint256) ([METRICS])
[PASS] checkEtchSymbolicBytes(uint8) ([METRICS])
[PASS] checkEtchSymbolicImmutable(uint256) ([METRICS])
[FAIL: incomplete symbolic execution (Stuck): unsupported symbolic execution feature: symbolic bytecode jump table] checkEtchSymbolicJumpTable(bytes1) ([METRICS])
Suite result: FAILED. 3 passed; 1 failed; 0 skipped; [ELAPSED]

Ran 3 tests for test/SymbolicEtchEip7702.t.sol:SymbolicEtchEip7702
[PASS] checkEtchAllowsLegacyPrefix() ([METRICS])
[FAIL: incomplete symbolic execution (Stuck): unsupported symbolic execution feature: symbolic vm.etch EIP-7702 code] checkEtchRejectsConcreteMalformedDelegation() ([METRICS])
[FAIL: incomplete symbolic execution (Stuck): unsupported symbolic execution feature: symbolic vm.etch EIP-7702 code] checkEtchRejectsMalformedDelegation(bytes2) ([METRICS])
Suite result: FAILED. 1 passed; 2 failed; 0 skipped; [ELAPSED]

Ran 4 tests for test/SymbolicBlockEnvironment.t.sol:SymbolicBlockEnvironment
[PASS] checkBlockEnvironment(uint256) ([METRICS])
[PASS] checkNoActiveFork() ([METRICS])
[PASS] checkSnapshotRestoresEnvironment(uint256) ([METRICS])
[PASS] testNoActiveFork() ([GAS])
Suite result: ok. 4 passed; 0 failed; 0 skipped; [ELAPSED]

Ran 9 tests for test/SymbolicEnvironmentArgumentChecks.t.sol:SymbolicEnvironmentArgumentChecks
[FAIL: vm.blobBaseFee: blob base fee must be less than 2^128; counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkBlobBaseFeeRejectsLargeValue() ([METRICS])
[FAIL: vm.chainId: chain ID must be less than 2^64; counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkChainIdRejectsLargeValue(uint256) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkComputeCreateAddressRejectsLargeNonce(uint256) ([METRICS])
[FAIL: vm.difficulty: `difficulty` is not supported after the Paris hard fork, use `prevrandao` instead; see EIP-4399: https://eips.ethereum.org/EIPS/eip-4399; counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkDifficultyRejectedAfterParis() ([METRICS])
[FAIL: vm.etch: cannot use precompile 0x0000000000000000000000000000000000000004 as an argument; counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkEtchRejectsPrecompile() ([METRICS])
[FAIL: vm.fee: base fee must be less than 2^64; counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkFeeRejectsLargeValue() ([METRICS])
[FAIL: vm.setBlockhash: blockNumber must be less than 2^64; counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkSetBlockhashRejectsLargeBlockNumber() ([METRICS])
[FAIL: vm.store: cannot use precompile 0x0000000000000000000000000000000000000001 as an argument; counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkStoreRejectsPrecompile() ([METRICS])
[FAIL: vm.txGasPrice: gas price must be less than 2^64; counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkTxGasPriceRejectsLargeValue() ([METRICS])
Suite result: FAILED. 0 passed; 9 failed; 0 skipped; [ELAPSED]

Ran 1 test for test/SymbolicPreparedEnvironment.t.sol:SymbolicPreparedEnvironment
[PASS] checkPreparedEnvironment(uint256) ([METRICS])
Suite result: ok. 1 passed; 0 failed; 0 skipped; [ELAPSED]

Ran 3 tests for test/SymbolicRandomBytes.t.sol:SymbolicRandomBytes
[PASS] checkRandomBytes(uint256) ([METRICS])
[FAIL: vm.randomUint: min must be less than or equal to max; counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkRandomUintRangeRejectsMinAboveMax(uint256,uint256) ([METRICS])
[PASS] checkRandomUintZeroBitsIsZero(uint256) ([METRICS])
Suite result: FAILED. 2 passed; 1 failed; 0 skipped; [ELAPSED]

Ran 1 test for test/SymbolicRandomBytesLength.t.sol:SymbolicRandomBytesLength
[PASS] checkRandomBytesSymbolicLength(uint8) ([METRICS])
Suite result: ok. 1 passed; 0 failed; 0 skipped; [ELAPSED]

Ran 1 test for test/SymbolicFfiDisabled.t.sol:SymbolicFfiDisabled
[FAIL: incomplete symbolic execution (Stuck): unsupported symbolic execution feature: symbolic ffi disabled] checkFfiDisabled(uint256) ([METRICS])
Suite result: FAILED. 0 passed; 1 failed; 0 skipped; [ELAPSED]

Ran 1 test for test/SymbolicDealGasValue.t.sol:SymbolicDealGasValue
[FAIL: incomplete symbolic execution (Stuck): unsupported symbolic execution feature: GAS/gasleft() not modeled] checkGasDealValue() ([METRICS])
Suite result: FAILED. 0 passed; 1 failed; 0 skipped; [ELAPSED]

Ran 1 test for test/SymbolicDerivedDealGasValue.t.sol:SymbolicDerivedDealGasValue
[FAIL: incomplete symbolic execution (Stuck): unsupported symbolic execution feature: GAS/gasleft() not modeled] checkDerivedGasDealValue() ([METRICS])
Suite result: FAILED. 0 passed; 1 failed; 0 skipped; [ELAPSED]
...
"#]].unordered());
}

#[forgetest_init]
fn symbolic_vm_env_crypto_and_console_helpers(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicEnvCryptoConsole.t.sol",
        r#"
import "forge-std/Test.sol";
import "forge-std/console2.sol";

contract SymbolicEnvCryptoConsole is Test {
    bytes32 foundryVersionHash;

    function setUp() public {
        foundryVersionHash = keccak256(bytes(vm.getFoundryVersion()));
    }

    // Like Forge, the version includes its build metadata.
    function checkFoundryVersion() public view {
        assertEq(keccak256(bytes(vm.getFoundryVersion())), foundryVersionHash);
    }

    function checkEnvCryptoConsole(uint256 x) public {
        assertTrue(vm.envExists("FOUNDRY_SYMBOLIC_ENV_PRESENT"));
        assertEq(vm.envUint("FOUNDRY_SYMBOLIC_ENV_UINT"), 42);
        assertEq(vm.envOr("FOUNDRY_SYMBOLIC_ENV_MISSING", uint256(7)), 7);
        assertEq(vm.envOr("FOUNDRY_SYMBOLIC_ENV_EMPTY", uint256(7)), 7);
        assertTrue(vm.envOr("FOUNDRY_SYMBOLIC_ENV_EMPTY", true));
        assertEq(vm.envOr("FOUNDRY_SYMBOLIC_ENV_EMPTY", string("empty")), "");
        assertEq(vm.envString("FOUNDRY_SYMBOLIC_ENV_STRING"), "hello");

        uint256[] memory values = vm.envUint("FOUNDRY_SYMBOLIC_ENV_UINTS", ",");
        assertEq(values.length, 3);
        assertEq(values[0], 1);
        assertEq(values[2], 3);

        string[] memory words = vm.envString("FOUNDRY_SYMBOLIC_ENV_STRINGS", ",");
        assertEq(words.length, 2);
        assertEq(words[1], "beta");

        bytes[] memory blobs = vm.envBytes("FOUNDRY_SYMBOLIC_ENV_BYTES_ARRAY", ",");
        assertEq(blobs.length, 2);
        assertEq(blobs[1], hex"cafe");

        uint256[] memory defaultValues = new uint256[](2);
        defaultValues[0] = 5;
        defaultValues[1] = 6;
        uint256[] memory missing = vm.envOr("FOUNDRY_SYMBOLIC_ENV_MISSING_ARRAY", ",", defaultValues);
        assertEq(missing.length, 2);
        assertEq(missing[1], 6);

        address keyAddress = vm.addr(1);
        (uint8 v, bytes32 r, bytes32 s) = vm.sign(1, keccak256("foundry-symbolic"));
        assertTrue(keyAddress != address(0));
        assertTrue(v == 27 || v == 28);
        assertTrue(r != bytes32(0));
        assertTrue(s != bytes32(0));

        console2.log("symbolic", x);
        // Forge's console inspector rejects a call it cannot decode, but only sees calls whose
        // destination is the console address.
        address consoleAddress = 0x000000000000000000636F6e736F6c652e6c6f67;
        (bool ok,) = consoleAddress.call("");
        assertFalse(ok);
        (ok,) = consoleAddress.delegatecall("");
        assertTrue(ok);
        assembly {
            ok := callcode(gas(), consoleAddress, 0, 0, 0, 0, 0)
        }
        assertTrue(ok);
    }

    // Like Forge, array elements are trimmed, only an empty variable gives an empty array, and
    // values go through its lenient parser.
    function checkEnvParsing() public view {
        string[] memory spaced = vm.envString("FOUNDRY_SYMBOLIC_ENV_SPACED_STRINGS", ",");
        assertEq(spaced.length, 2);
        assertEq(spaced[1], "beta");
        assertEq(vm.envUint("FOUNDRY_SYMBOLIC_ENV_SPACED_UINTS", ",")[1], 2);
        assertEq(vm.envString("FOUNDRY_SYMBOLIC_ENV_EMPTY", ",").length, 0);
        string[] memory leading = vm.envString("FOUNDRY_SYMBOLIC_ENV_LEADING_EMPTY", ",");
        assertEq(leading.length, 2);
        assertEq(leading[0], "");
        assertEq(leading[1], "alpha");
        assertEq(vm.envOr("FOUNDRY_SYMBOLIC_ENV_EMPTY", ",", new uint256[](2)).length, 0);
        assertTrue(vm.envBool("FOUNDRY_SYMBOLIC_ENV_MIXED_BOOL"));
        assertTrue(vm.envOr("FOUNDRY_SYMBOLIC_ENV_MIXED_BOOL", false));
        assertEq(vm.envString("FOUNDRY_SYMBOLIC_ENV_QUOTED"), "hello");
        assertEq(vm.envOr("FOUNDRY_SYMBOLIC_ENV_QUOTED", string("default")), "hello");
    }

    function checkKeyUtilities() public {
        address keyAddress = vm.addr(1);
        (uint8 v, bytes32 r, bytes32 s) = vm.sign(1, keccak256("foundry-symbolic"));
        assertTrue(keyAddress != address(0));
        assertTrue(v == 27 || v == 28);
        assertTrue(r != bytes32(0));
        assertTrue(s != bytes32(0));
        (bytes32 compactR, bytes32 vs) = vm.signCompact(1, keccak256("foundry-symbolic"));
        assertEq(compactR, r);
        uint8 compactV = uint8(27 + (uint256(vs) >> 255));
        bytes32 compactS = bytes32(uint256(vs) & (type(uint256).max >> 1));
        assertEq(ecrecover(keccak256("foundry-symbolic"), compactV, compactR, compactS), keyAddress);
        address remembered = vm.rememberKey(2);
        assertEq(remembered, vm.addr(2));
        address[] memory wallets = vm.getWallets();
        assertEq(wallets.length, 1);
        assertEq(wallets[0], remembered);
        uint256 derived = vm.deriveKey("test test test test test test test test test test test junk", uint32(0));
        assertEq(vm.addr(derived), 0xf39Fd6e51aad88F6F4ce6aB8827279cffFb92266);
        address[] memory derivedWallets = vm.rememberKeys(
            "test test test test test test test test test test test junk",
            "m/44'/60'/0'/0/",
            uint32(3)
        );
        assertEq(derivedWallets.length, 3);
        assertEq(derivedWallets[0], vm.addr(derived));
    }

    function checkBase64Utilities() public {
        assertEq(vm.toBase64(bytes("hello")), "aGVsbG8=");
        assertEq(vm.toBase64URL(hex"ffff"), "__8=");
    }

    function checkParseToStringUtilities() public {
        assertEq(vm.parseBytes("0x1234"), hex"1234");
        assertEq(vm.parseAddress(vm.toString(address(0xBEEF))), address(0xBEEF));
        assertEq(vm.parseUint(vm.toString(uint256(123))), 123);
        assertEq(vm.parseInt(vm.toString(int256(-5))), -5);
        assertEq(vm.parseBytes32(vm.toString(bytes32(uint256(0x12)))), bytes32(uint256(0x12)));
        assertTrue(vm.parseBool(vm.toString(true)));
        assertEq(vm.toString(address(0xa0Ee7A142d267C1f36714E4a8F75612F20a79720)), "0xa0Ee7A142d267C1f36714E4a8F75612F20a79720");
        assertTrue(vm.parseBool("tRuE"));
        (bool ok,) = address(vm).call(abi.encodeCall(vm.parseUint, ("1_000")));
        assertFalse(ok);
        (ok,) = address(vm).call(abi.encodeCall(vm.parseInt, ("0x")));
        assertFalse(ok);
        bytes memory data;
        (ok, data) = address(vm).call(abi.encodeCall(vm.parseUint, ("ff")));
        assertFalse(ok);
        assertEq(
            data,
            abi.encodeWithSignature(
                "CheatcodeError(string)",
                "vm.parseUint: failed parsing \"ff\" as type `uint256`: missing hex prefix (\"0x\") for hex string"
            )
        );
    }

    function checkStringUtilities() public {
        assertEq(vm.toLowercase("AbC"), "abc");
        assertEq(vm.toUppercase("AbC"), "ABC");
        assertEq(vm.trim("  foundry  "), "foundry");
        assertEq(vm.replace("hello forge", "forge", "symbolic"), "hello symbolic");
        string[] memory parts = vm.split("a,b,c", ",");
        assertEq(parts.length, 3);
        assertEq(parts[1], "b");
        assertEq(vm.split("abc", "").length, 5);
        assertEq(vm.indexOf("foundry", "dry"), 4);
        assertTrue(vm.contains("foundry", "ound"));
    }
}
"#,
    );

    cmd.env("FOUNDRY_SYMBOLIC_ENV_PRESENT", "1");
    cmd.env("FOUNDRY_SYMBOLIC_ENV_UINT", "42");
    cmd.env("FOUNDRY_SYMBOLIC_ENV_EMPTY", "");
    cmd.env("FOUNDRY_SYMBOLIC_ENV_STRING", "hello");
    cmd.env("FOUNDRY_SYMBOLIC_ENV_UINTS", "1,2,3");
    cmd.env("FOUNDRY_SYMBOLIC_ENV_STRINGS", "alpha,beta");
    cmd.env("FOUNDRY_SYMBOLIC_ENV_BYTES_ARRAY", "12,cafe");
    cmd.env("FOUNDRY_SYMBOLIC_ENV_SPACED_STRINGS", "alpha, beta");
    cmd.env("FOUNDRY_SYMBOLIC_ENV_SPACED_UINTS", "1, 2");
    cmd.env("FOUNDRY_SYMBOLIC_ENV_LEADING_EMPTY", " ,alpha");
    cmd.env("FOUNDRY_SYMBOLIC_ENV_MIXED_BOOL", "tRuE");
    cmd.env("FOUNDRY_SYMBOLIC_ENV_QUOTED", "\"hello\"");

    assert_symbolic_witness(cmd.args(symbolic_contract("SymbolicEnvCryptoConsole")))
        .success()
        .stdout_eq(str![[r#"
...
Ran 7 tests for test/SymbolicEnvCryptoConsole.t.sol:SymbolicEnvCryptoConsole
[PASS] checkBase64Utilities() ([METRICS])
[PASS] checkEnvCryptoConsole(uint256) ([METRICS])
[PASS] checkEnvParsing() ([METRICS])
[PASS] checkFoundryVersion() ([METRICS])
[PASS] checkKeyUtilities() ([METRICS])
[PASS] checkParseToStringUtilities() ([METRICS])
[PASS] checkStringUtilities() ([METRICS])
Suite result: ok. 7 passed; 0 failed; 0 skipped; [ELAPSED]
...
"#]]);
}

#[forgetest_init]
fn symbolic_vm_sign_symbolic_digest(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicSign.t.sol",
        r#"
import "forge-std/Test.sol";

contract PermitToken {
    uint256 constant HALF_ORDER = 0x7FFFFFFFFFFFFFFFFFFFFFFFFFFFFFFF5D576E7357A4501DDFE92F46681B20A0;

    mapping(address => mapping(address => uint256)) public allowance;
    mapping(address => uint256) public nonces;

    function permitDigest(address owner, address spender, uint256 value) public view returns (bytes32) {
        bytes32 domain = keccak256(abi.encode("PermitToken", block.chainid, address(this)));
        bytes32 message = keccak256(abi.encode(owner, spender, value, nonces[owner]));
        return keccak256(abi.encodePacked("\x19\x01", domain, message));
    }

    function permit(address owner, address spender, uint256 value, uint8 v, bytes32 r, bytes32 s) external {
        require(uint256(s) <= HALF_ORDER, "malleable");
        address signer = ecrecover(permitDigest(owner, spender, value), v, r, s);
        require(signer != address(0) && signer == owner, "bad signature");
        nonces[owner]++;
        allowance[owner][spender] = value;
    }
}

contract SymbolicSign is Test {
    uint256 constant KEY = 0xA11CE;
    uint256 constant ORDER = 0xFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFEBAAEDCE6AF48A03BBFD25E8CD0364141;

    PermitToken token;
    address owner;

    function setUp() public {
        token = new PermitToken();
        owner = vm.addr(KEY);
    }

    function permit(address spender, uint256 value) internal {
        (uint8 v, bytes32 r, bytes32 s) = vm.sign(KEY, token.permitDigest(owner, spender, value));
        token.permit(owner, spender, value, v, r, s);
    }

    function checkPermit(address spender, uint256 value) public {
        permit(spender, value);
        assertEq(token.allowance(owner, spender), value);
    }

    function checkPermitFindsAllowance(address spender, uint256 value) public {
        permit(spender, value);
        assertTrue(token.allowance(owner, spender) != 12345);
    }

    function checkCompactSignature(bytes32 digest) public view {
        (bytes32 r, bytes32 vs) = vm.signCompact(KEY, digest);
        bytes32 s = vs & bytes32(uint256(type(int256).max));
        assertEq(ecrecover(digest, uint8(uint256(vs) >> 255) + 27, r, s), owner);
    }

    function checkEqualDigests(bytes32 a, bytes32 b) public view {
        vm.assume(a | b == a & b);
        (uint8 v, bytes32 r, bytes32 s) = vm.sign(KEY, a);
        (uint8 v2, bytes32 r2, bytes32 s2) = vm.sign(KEY, b);
        assertTrue(v == v2 && r == r2 && s == s2);
        assertEq(ecrecover(b, v, r, s), owner);
    }

    // The digests `a` and `a + ORDER` recover to the same address.
    function checkOtherDigestIsIncomplete(bytes32 a, bytes32 b) public view {
        vm.assume(a != b);
        (uint8 v, bytes32 r, bytes32 s) = vm.sign(KEY, a);
        assertTrue(ecrecover(b, v, r, s) != owner);
    }

    // The mirrored signature recovers to the signer as well.
    function checkMirroredSignature(bytes32 digest) public view {
        (uint8 v, bytes32 r, bytes32 s) = vm.sign(KEY, digest);
        assertTrue(ecrecover(digest, 55 - v, r, bytes32(ORDER - uint256(s))) != owner);
    }
}
"#,
    );

    cmd.args(symbolic_contract("SymbolicSign")).assert_failure().stdout_eq(str![[r#"
...
Ran 6 tests for test/SymbolicSign.t.sol:SymbolicSign
[PASS] checkCompactSignature(bytes32) ([..])
[PASS] checkEqualDigests(bytes32,bytes32) ([..])
[FAIL: assertion failed; counterexample: [..]] checkMirroredSignature(bytes32) ([..])
[FAIL: incomplete symbolic execution (Error): symbolic counterexample did not replay] checkOtherDigestIsIncomplete(bytes32,bytes32) ([..])
[PASS] checkPermit(address,uint256) ([..])
[FAIL: assertion failed; counterexample: [..], 12345 [1.234e4]]] checkPermitFindsAllowance(address,uint256) ([..])
Suite result: FAILED. 3 passed; 3 failed; 0 skipped; [ELAPSED]
...
"#]]);
}

#[forgetest_init]
fn symbolic_names_unsupported_cheatcode(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicUnsupportedCheatcode.t.sol",
        r#"
import "forge-std/Test.sol";

contract SymbolicUnsupportedCheatcode is Test {
    function checkCopyStorage(address to) public {
        vm.copyStorage(address(this), to);
    }
}
"#,
    );

    cmd.args(symbolic_contract("SymbolicUnsupportedCheatcode")).assert_failure().stdout_eq(str![[
        r#"
...
[FAIL: incomplete symbolic execution (Stuck): unsupported symbolic execution feature: cheatcode vm.copyStorage] checkCopyStorage(address) ([..])
...
"#
    ]]);
}

// Like Forge, `envOr` only falls back to its default when the variable is not set, so a value
// that is not valid unicode is not replaced by the default.
#[cfg(unix)]
#[forgetest_init]
fn symbolic_vm_env_or_rejects_non_unicode(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicEnvNonUnicode.t.sol",
        r#"
import "forge-std/Test.sol";

contract SymbolicEnvNonUnicode is Test {
    string constant KEY = "FOUNDRY_SYMBOLIC_ENV_NON_UNICODE";

    function checkEnvExists() public view {
        assertFalse(vm.envExists(KEY));
    }

    function checkEnvOrBool() public view {
        vm.envOr(KEY, true);
    }

    function checkEnvOrUint() public view {
        vm.envOr(KEY, uint256(7));
    }

    function checkEnvOrString() public view {
        vm.envOr(KEY, string("default"));
    }

    function checkEnvOrBytes() public view {
        vm.envOr(KEY, bytes("default"));
    }

    function checkEnvOrArray() public view {
        vm.envOr(KEY, ",", new uint256[](0));
    }
}
"#,
    );

    cmd.env("FOUNDRY_SYMBOLIC_ENV_NON_UNICODE", OsStr::from_bytes(b"\xff"));

    assert_symbolic(cmd.args(symbolic_contract("SymbolicEnvNonUnicode")))
        .failure()
        .stdout_eq(str![[r#"
...
Ran 6 tests for test/SymbolicEnvNonUnicode.t.sol:SymbolicEnvNonUnicode
[PASS] checkEnvExists() ([METRICS])
[FAIL: incomplete symbolic execution (Stuck): unsupported symbolic execution feature: symbolic env var not unicode] checkEnvOrArray() ([METRICS])
[FAIL: incomplete symbolic execution (Stuck): unsupported symbolic execution feature: symbolic env var not unicode] checkEnvOrBool() ([METRICS])
[FAIL: incomplete symbolic execution (Stuck): unsupported symbolic execution feature: symbolic env var not unicode] checkEnvOrBytes() ([METRICS])
[FAIL: incomplete symbolic execution (Stuck): unsupported symbolic execution feature: symbolic env var not unicode] checkEnvOrString() ([METRICS])
[FAIL: incomplete symbolic execution (Stuck): unsupported symbolic execution feature: symbolic env var not unicode] checkEnvOrUint() ([METRICS])
Suite result: FAILED. 1 passed; 5 failed; 0 skipped; [ELAPSED]
...
"#]]);
}

// Cheatcodes whose result depends on nothing but their arguments run Forge's own implementation.
#[forgetest_init]
fn symbolic_vm_pure_helpers(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicPureHelpers.t.sol",
        r#"
import "forge-std/Test.sol";

contract SymbolicPureHelpers is Test {
    string constant JSON = '{"a": 7, "b": ["0x0000000000000000000000000000000000000001"], "s": "hi"}';
    string constant TOML = 'a = 7\nb = [true, false]';

    function checkJson(uint256 value) public view {
        assert(vm.parseJsonUint(JSON, ".a") == 7);
        assert(vm.parseJsonUint(JSON, ".missing", 9) == 9);
        assert(vm.parseJsonAddressArray(JSON, ".b")[0] == address(1));
        assert(keccak256(bytes(vm.parseJsonString(JSON, ".s"))) == keccak256("hi"));
        assert(vm.parseJsonKeys(JSON, "$").length == 3);
        assert(vm.parseJsonArrayLength(JSON, ".b") == 1);
        assert(vm.keyExistsJson(JSON, ".a") && !vm.keyExistsJson(JSON, ".missing"));
        assert(value != vm.parseJsonUint(JSON, ".a"));
    }

    function checkToml() public view {
        assert(vm.parseTomlUint(TOML, ".a") == 7);
        assert(!vm.parseTomlBoolArray(TOML, ".b")[1]);
        assert(vm.parseTomlKeys(TOML, "$").length == 2);
        assert(vm.keyExistsToml(TOML, ".a"));
    }

    function checkSort() public {
        uint256[] memory values = new uint256[](3);
        (values[0], values[1], values[2]) = (3, 1, 2);
        values = vm.sort(values);
        assert(values[0] == 1 && values[1] == 2 && values[2] == 3);
    }

    function checkP256() public view {
        bytes32 digest = keccak256("digest");
        (uint256 x, uint256 y) = vm.publicKeyP256(5);
        (bytes32 r, bytes32 s) = vm.signP256(5, digest);
        (, bytes memory valid) = address(0x100).staticcall(abi.encode(digest, r, s, x, y));
        assert(abi.decode(valid, (uint256)) == 1);
    }

    function checkCaughtError() public pure {
        try vm.publicKeyP256(0) returns (uint256, uint256) {
            assert(false);
        } catch (bytes memory reason) {
            assert(
                keccak256(reason)
                    == keccak256(
                        abi.encodeWithSignature(
                            "CheatcodeError(string)", "vm.publicKeyP256: private key cannot be 0"
                        )
                    )
            );
        }
    }

    function checkUncaughtError() public pure {
        vm.parseJsonUint(JSON, ".missing");
    }

    function checkSymbolicKey(uint256 key) public pure {
        vm.publicKeyP256(key);
    }

    // The type of the result depends on the project's structs.
    function checkUntypedJson() public pure {
        vm.parseJson(JSON);
    }
}
"#,
    );

    assert_symbolic_witness(cmd.args(symbolic_contract("SymbolicPureHelpers"))).failure().stdout_eq(
        str![[r#"
...
Ran 8 tests for test/SymbolicPureHelpers.t.sol:SymbolicPureHelpers
[PASS] checkCaughtError() ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkJson(uint256) ([METRICS])
[PASS] checkP256() ([METRICS])
[PASS] checkSort() ([METRICS])
[FAIL: incomplete symbolic execution (Stuck): unsupported symbolic execution feature: cheatcode vm.publicKeyP256] checkSymbolicKey(uint256) ([METRICS])
[PASS] checkToml() ([METRICS])
[FAIL: vm.parseJsonUint: path ".missing" must return exactly one JSON value; counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkUncaughtError() ([METRICS])
[FAIL: incomplete symbolic execution (Stuck): unsupported symbolic execution feature: cheatcode vm.parseJson] checkUntypedJson() ([METRICS])
Suite result: FAILED. 4 passed; 4 failed; 0 skipped; [ELAPSED]
...
"#]]
        .unordered(),
    );
}

#[forgetest_init]
fn symbolic_vm_ffi_success_when_enabled(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicFfiEnabled.t.sol",
        r#"
import "forge-std/Test.sol";

contract SymbolicFfiEnabled is Test {
    function checkFfiEnabled(uint256) public {
        string[] memory input = new string[](3);
        input[0] = "sh";
        input[1] = "-c";
        input[2] = "printf 0x1234";

        bytes memory output = vm.ffi(input);
        assertEq(output.length, 2);
        assertEq(uint8(output[0]), 0x12);
        assertEq(uint8(output[1]), 0x34);
    }
}
"#,
    );

    assert_symbolic_witness(cmd.args([
        "test",
        "--symbolic",
        "--ffi",
        "--match-test",
        "checkFfiEnabled",
    ]))
    .success()
    .stdout_eq(str![[r#"
...
Ran 1 test for test/SymbolicFfiEnabled.t.sol:SymbolicFfiEnabled
[PASS] checkFfiEnabled(uint256) ([METRICS])
Suite result: ok. 1 passed; 0 failed; 0 skipped; [ELAPSED]
...
"#]]);
}

// EXTCODEHASH, CODECOPY and EXTCODECOPY with symbolic offsets and bounded sizes are modeled.
#[forgetest_init]
fn symbolic_code_ops_accept_symbolic_operands(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicCodeHash.t.sol",
        r#"
import "forge-std/Test.sol";

contract SymbolicCodeHash is Test {
    function checkCodeHash(uint256) public {
        address target = address(0xBEEF);
        vm.etch(target, hex"");

        assert(target.code.length == 0);
        assert(target.codehash == bytes32(0));
        assert(address(0xCAFE).codehash == bytes32(0));
        assert(address(vm).codehash == keccak256(abi.encodePacked(address(vm))));

        // `vm.etch` replaces the code hash of the cheatcode account too.
        vm.etch(address(vm), hex"6000");
        assert(address(vm).codehash == keccak256(hex"6000"));
    }
}
"#,
    );

    prj.add_test(
        "SymbolicExtcodeCopy.t.sol",
        r#"
import "forge-std/Test.sol";

contract SymbolicExtcodeCopy is Test {
    function checkExtcodeCopy(uint256) public {
        address target = address(0xBEEF);
        vm.etch(target, hex"010203");

        bytes memory copied = new bytes(5);
        assembly {
            extcodecopy(target, add(copied, 0x20), 1, 5)
        }

        assert(uint8(copied[0]) == 2);
        assert(uint8(copied[1]) == 3);
        assert(uint8(copied[2]) == 0);
        assert(uint8(copied[3]) == 0);
        assert(uint8(copied[4]) == 0);
    }
}
"#,
    );

    prj.add_test(
        "SymbolicCodeCopy.t.sol",
        r#"
contract SymbolicCodeCopy {
    function checkCodeCopy(uint16 offset) public pure {
        uint256 copied;
        uint256 size;
        assembly {
            size := codesize()
            codecopy(0, offset, 1)
            copied := mload(0)
        }

        if (offset >= size) {
            assert(copied == 0);
        }
    }
}
"#,
    );

    prj.add_test(
        "SymbolicExtcodeCopyOffset.t.sol",
        r#"
import "forge-std/Test.sol";

contract SymbolicExtcodeCopyOffset is Test {
    function checkExtcodeCopyOffset(uint16 offset) public {
        address target = address(0xBEEF);
        vm.etch(target, hex"010203");

        bytes memory copied = new bytes(1);
        assembly {
            extcodecopy(target, add(copied, 0x20), offset, 1)
        }

        if (offset == 1) {
            assert(uint8(copied[0]) == 2);
        }
        if (offset >= 3) {
            assert(uint8(copied[0]) == 0);
        }
    }
}
"#,
    );

    prj.add_test(
        "SymbolicCodeCopySize.t.sol",
        r#"
contract SymbolicCodeCopySize {
    function checkCodeCopySize(uint8 rawSize) public pure {
        uint256 size = uint256(rawSize & 1);
        uint256 first;
        uint256 copied;
        assembly {
            codecopy(0x80, 0, 1)
            first := byte(0, mload(0x80))
            codecopy(0xa0, 0, size)
            copied := byte(0, mload(0xa0))
        }

        if (size == 1) {
            assert(copied == first);
        }
    }
}
"#,
    );

    prj.add_test(
        "SymbolicExtcodeCopySize.t.sol",
        r#"
import "forge-std/Test.sol";

contract SymbolicExtcodeCopySize is Test {
    function checkExtcodeCopySize(uint8 rawSize) public {
        address target = address(0xBEEF);
        vm.etch(target, hex"010203");
        uint256 size = uint256(rawSize & 3);

        bytes memory copied = new bytes(3);
        assembly {
            extcodecopy(target, add(copied, 0x20), 0, size)
        }

        if (size == 3) {
            assertEq(uint8(copied[0]), 1);
            assertEq(uint8(copied[1]), 2);
            assertEq(uint8(copied[2]), 3);
        }
    }
}
"#,
    );

    assert_symbolic(cmd.args(symbolic_test("^(checkCodeHash|checkExtcodeCopy|checkCodeCopy|checkExtcodeCopyOffset|checkCodeCopySize|checkExtcodeCopySize)\\(")))
    .success()
    .stdout_eq(str![[r#"
...
Ran 1 test for test/SymbolicExtcodeCopy.t.sol:SymbolicExtcodeCopy
[PASS] checkExtcodeCopy(uint256) ([METRICS])
Suite result: ok. 1 passed; 0 failed; 0 skipped; [ELAPSED]

Ran 1 test for test/SymbolicExtcodeCopySize.t.sol:SymbolicExtcodeCopySize
[PASS] checkExtcodeCopySize(uint8) ([METRICS])
Suite result: ok. 1 passed; 0 failed; 0 skipped; [ELAPSED]

Ran 1 test for test/SymbolicCodeHash.t.sol:SymbolicCodeHash
[PASS] checkCodeHash(uint256) ([METRICS])
Suite result: ok. 1 passed; 0 failed; 0 skipped; [ELAPSED]

Ran 1 test for test/SymbolicCodeCopySize.t.sol:SymbolicCodeCopySize
[PASS] checkCodeCopySize(uint8) ([METRICS])
Suite result: ok. 1 passed; 0 failed; 0 skipped; [ELAPSED]

Ran 1 test for test/SymbolicExtcodeCopyOffset.t.sol:SymbolicExtcodeCopyOffset
[PASS] checkExtcodeCopyOffset(uint16) ([METRICS])
Suite result: ok. 1 passed; 0 failed; 0 skipped; [ELAPSED]

Ran 1 test for test/SymbolicCodeCopy.t.sol:SymbolicCodeCopy
[PASS] checkCodeCopy(uint16) ([METRICS])
Suite result: ok. 1 passed; 0 failed; 0 skipped; [ELAPSED]
...
"#]].unordered());
}

// Pre-Cancun, Forge rejects `blobBaseFee` before it checks the value's range, and it rejects the
// blob hash cheatcodes. Pre-Paris, it rejects `prevrandao`. The concrete twins pin the messages.
#[forgetest_init]
fn symbolic_shanghai_selfdestruct_and_blob_base_fee(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicSelfdestruct.t.sol",
        r#"
import "forge-std/Test.sol";

/// forge-config: default.evm_version = "shanghai"

contract Killable {
    uint256 value = 42;

    receive() external payable {}

    function set(uint256 newValue) external {
        value = newValue;
    }

    function die(address payable beneficiary) external {
        selfdestruct(beneficiary);
    }
}

// The balance moves at once; the code and storage stay until the transaction ends.
contract SymbolicSelfdestruct is Test {
    Killable killable;
    address payable beneficiary = payable(address(0xB0B));

    function setUp() public {
        killable = new Killable();
    }

    function checkSelfdestruct(uint256 value) public {
        vm.deal(address(killable), 7);
        killable.set(value);

        killable.die(beneficiary);

        assert(address(killable).balance == 0);
        assert(beneficiary.balance == 7);
        assert(address(killable).code.length > 0);
        assert(vm.getNonce(address(killable)) == 1);
        assert(uint256(vm.load(address(killable), 0)) == value);
    }
}
"#,
    );

    prj.add_test(
        "SymbolicPreCancunBlobBaseFee.t.sol",
        r#"
import "forge-std/Test.sol";

contract SymbolicPreCancunBlobBaseFee is Test {
    function checkPreCancunBlobBaseFee() public {
        (bool ok, bytes memory data) =
            address(vm).call(abi.encodeCall(vm.blobBaseFee, (type(uint256).max)));
        assertFalse(ok);
        assertEq(
            data,
            abi.encodeWithSignature(
                "CheatcodeError(string)",
                "vm.blobBaseFee: `blobBaseFee` is not supported before the Cancun hard fork; see EIP-4844: https://eips.ethereum.org/EIPS/eip-4844"
            )
        );
    }

    function setBlobhashes() external {
        vm.blobhashes(new bytes32[](1));
    }

    function getBlobhashes() external view {
        vm.getBlobhashes();
    }

    function checkPreCancunBlobhashes() public {
        vm.expectRevert(
            "vm.blobhashes: `blobhashes` is not supported before the Cancun hard fork; see EIP-4844: https://eips.ethereum.org/EIPS/eip-4844"
        );
        this.setBlobhashes();
        vm.expectRevert(
            "vm.getBlobhashes: `getBlobhashes` is not supported before the Cancun hard fork; see EIP-4844: https://eips.ethereum.org/EIPS/eip-4844"
        );
        this.getBlobhashes();
    }

    function testPreCancunBlobhashes() public {
        checkPreCancunBlobhashes();
    }
}
"#,
    );

    prj.add_test(
        "SymbolicPreParisPrevrandao.t.sol",
        r#"
import "forge-std/Test.sol";

contract SymbolicPreParisPrevrandao is Test {
    bytes constant REASON =
        "vm.prevrandao: `prevrandao` is not supported before the Paris hard fork, use `difficulty` instead; see EIP-4399: https://eips.ethereum.org/EIPS/eip-4399";

    function setPrevrandao(bytes32 value) external {
        vm.prevrandao(value);
    }

    function setPrevrandao(uint256 value) external {
        vm.prevrandao(value);
    }

    function checkPreParisPrevrandao(uint256 value) public {
        vm.expectRevert(REASON);
        this.setPrevrandao(bytes32(value));
        vm.expectRevert(REASON);
        this.setPrevrandao(value);
    }

    function testPreParisPrevrandao() public {
        checkPreParisPrevrandao(1);
    }
}
"#,
    );

    assert_symbolic_witness(cmd.args([
        "test",
        "--symbolic",
        "--evm-version",
        "shanghai",
        "--match-test",
        "^(checkSelfdestruct|checkPreCancunBlobBaseFee|(check|test)PreCancunBlobhashes)\\(",
    ]))
    .success()
    .stdout_eq(
        str![[r#"
...
Ran 1 test for test/SymbolicSelfdestruct.t.sol:SymbolicSelfdestruct
[PASS] checkSelfdestruct(uint256) ([METRICS])
Suite result: ok. 1 passed; 0 failed; 0 skipped; [ELAPSED]

Ran 3 tests for test/SymbolicPreCancunBlobBaseFee.t.sol:SymbolicPreCancunBlobBaseFee
[PASS] checkPreCancunBlobBaseFee() ([METRICS])
[PASS] checkPreCancunBlobhashes() ([METRICS])
[PASS] testPreCancunBlobhashes() ([GAS])
Suite result: ok. 3 passed; 0 failed; 0 skipped; [ELAPSED]
...
"#]]
        .unordered(),
    );

    assert_symbolic_witness(cmd.forge_fuse().args([
        "test",
        "--symbolic",
        "--evm-version",
        "london",
        "--match-test",
        "^(check|test)PreParisPrevrandao\\(",
    ]))
    .success()
    .stdout_eq(str![[r#"
...
Ran 2 tests for test/SymbolicPreParisPrevrandao.t.sol:SymbolicPreParisPrevrandao
[PASS] checkPreParisPrevrandao(uint256) ([METRICS])
[PASS] testPreParisPrevrandao() ([GAS])
Suite result: ok. 2 passed; 0 failed; 0 skipped; [ELAPSED]
...
"#]]);
}

// SELFDESTRUCT under Cancun keeps existing accounts and deletes same-transaction ones at the
// end of the transaction.
#[forgetest_init]
fn symbolic_selfdestruct_cancun_semantics(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicSelfdestructCancunExisting.t.sol",
        r#"
import "forge-std/Test.sol";

/// forge-config: default.evm_version = "cancun"

contract KillableCancun {
    uint256 value = 42;

    receive() external payable {}

    function die(address payable beneficiary) external {
        selfdestruct(beneficiary);
    }

    function get() external view returns (uint256) {
        return value;
    }
}

contract SymbolicSelfdestructCancunExisting is Test {
    KillableCancun killable;
    address payable beneficiary = payable(address(0xB0B));

    function setUp() public {
        killable = new KillableCancun();
    }

    function checkCancunSelfdestructExisting(uint256) public {
        vm.deal(address(killable), 7);

        killable.die(beneficiary);

        assertEq(address(killable).balance, 0);
        assertEq(beneficiary.balance, 7);
        assertGt(address(killable).code.length, 0);
        assertEq(killable.get(), 42);
    }
}
"#,
    );

    prj.add_test(
        "SymbolicSelfdestructCancunSameTx.t.sol",
        r#"
import "forge-std/Test.sol";

/// forge-config: default.evm_version = "cancun"

contract KillableCancunSameTx {
    receive() external payable {}

    function die(address payable beneficiary) external {
        selfdestruct(beneficiary);
    }
}

contract SymbolicSelfdestructCancunSameTx is Test {
    address payable beneficiary = payable(address(0xB0B));

    function checkCancunSelfdestructSameTransaction(uint256) public {
        KillableCancunSameTx killable = new KillableCancunSameTx();
        vm.deal(address(killable), 7);

        killable.die(beneficiary);

        assertEq(address(killable).balance, 0);
        assertEq(beneficiary.balance, 7);
        assertGt(address(killable).code.length, 0);
    }
}
"#,
    );

    prj.add_test(
        "SymbolicSelfdestructBeneficiary.t.sol",
        r#"
import "forge-std/Test.sol";

/// forge-config: default.evm_version = "cancun"

contract Killable {
    receive() external payable {}

    function die(address payable beneficiary) external {
        selfdestruct(beneficiary);
    }
}

contract SymbolicSelfdestructBeneficiary is Test {
    Killable killable;

    function setUp() public {
        killable = new Killable();
    }

    function checkSelfdestructBeneficiary(address payable beneficiary) public {
        vm.assume(beneficiary != address(killable));
        vm.deal(address(killable), 7);

        killable.die(beneficiary);

        assert(address(killable).balance == 0);
        assert(beneficiary.balance == 7);
    }
}
"#,
    );

    prj.add_test(
        "SymbolicSelfdestructCancunWrongDelete.t.sol",
        r#"
import "forge-std/Test.sol";

/// forge-config: default.evm_version = "cancun"

contract KillableCancunWrongDelete {
    receive() external payable {}

    function die(address payable beneficiary) external {
        selfdestruct(beneficiary);
    }
}

contract SymbolicSelfdestructCancunWrongDelete is Test {
    KillableCancunWrongDelete killable;
    address payable beneficiary = payable(address(0xB0B));

    function setUp() public {
        killable = new KillableCancunWrongDelete();
    }

    function checkCancunSelfdestructDoesNotDeleteExisting(uint256) public {
        killable.die(beneficiary);

        assertEq(address(killable).code.length, 0);
    }
}
"#,
    );

    assert_symbolic_witness(cmd.args(symbolic_test(
        "^(checkCancunSelfdestructExisting|checkCancunSelfdestructSameTransaction|checkCancunSelfdestructDoesNotDeleteExisting|checkSelfdestructBeneficiary)\\(",
    )))
        .failure()
        .stdout_eq(str![[r#"
...
Ran 1 test for test/SymbolicSelfdestructCancunExisting.t.sol:SymbolicSelfdestructCancunExisting
[PASS] checkCancunSelfdestructExisting(uint256) ([METRICS])
Suite result: ok. 1 passed; 0 failed; 0 skipped; [ELAPSED]

Ran 1 test for test/SymbolicSelfdestructCancunSameTx.t.sol:SymbolicSelfdestructCancunSameTx
[PASS] checkCancunSelfdestructSameTransaction(uint256) ([METRICS])
Suite result: ok. 1 passed; 0 failed; 0 skipped; [ELAPSED]

Ran 1 test for test/SymbolicSelfdestructBeneficiary.t.sol:SymbolicSelfdestructBeneficiary
[FAIL: incomplete symbolic execution (Stuck): unsupported symbolic execution feature: symbolic SELFDESTRUCT beneficiary] checkSelfdestructBeneficiary(address) ([METRICS])
Suite result: FAILED. 0 passed; 1 failed; 0 skipped; [ELAPSED]

Ran 1 test for test/SymbolicSelfdestructCancunWrongDelete.t.sol:SymbolicSelfdestructCancunWrongDelete
[FAIL: assertion failed: [..] != 0; counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkCancunSelfdestructDoesNotDeleteExisting(uint256) ([METRICS])
Suite result: FAILED. 0 passed; 1 failed; 0 skipped; [ELAPSED]
...
"#]].unordered());
}

// From Amsterdam onward each ether transfer emits a log (EIP-7708), and a contract that
// self-destructs to itself keeps its ether (EIP-8246).
#[forgetest_init]
fn symbolic_amsterdam_ether_transfers(prj: _, cmd: _) {
    prj.update_config(|config| config.invariant.runs = 0);
    prj.add_test(
        "SymbolicAmsterdamEther.t.sol",
        r#"
import "forge-std/Test.sol";
import {IERC20} from "forge-std/interfaces/IERC20.sol";
import {IERC721} from "forge-std/interfaces/IERC721.sol";

interface FilterVm {
    function recordLogs(address[] calldata emitters, bytes32[] calldata selectors) external;
}

contract Killable {
    constructor() payable {}

    function die(address payable beneficiary) external {
        selfdestruct(beneficiary);
    }
}

contract Shop {
    function buy() external payable {
        emit IERC721.Transfer(address(0), msg.sender, 1);
        emit IERC20.Approval(msg.sender, address(this), msg.value);
        emit IERC20.Transfer(msg.sender, address(this), msg.value);
    }
}

contract SymbolicAmsterdamEther is Test {
    address constant LOGGER = 0xffffFFFfFFffffffffffffffFfFFFfffFFFfFFfE;
    address payable constant BOB = payable(address(0xB0B));

    event Transfer(address indexed from, address indexed to, uint256 value);

    function assertTransfer(Vm.Log memory log, address from, address to, uint256 value)
        internal
        pure
    {
        assertEq(log.emitter, LOGGER);
        assertEq(log.topics.length, 3);
        assertEq(log.topics[0], Transfer.selector);
        assertEq(log.topics[1], bytes32(uint256(uint160(from))));
        assertEq(log.topics[2], bytes32(uint256(uint160(to))));
        assertEq(log.data, abi.encode(value));
    }

    function checkTransferLogs(uint256 value) public {
        vm.assume(value <= 1 ether);
        vm.recordLogs();
        (bool ok,) = BOB.call{value: value}("");
        assertTrue(ok);
        Killable created = new Killable{value: 2}();
        created.die(BOB);
        address deployed = vm.deployCode("SymbolicAmsterdamEther.t.sol:Killable", "", 3);

        Vm.Log[] memory logs = vm.getRecordedLogs();
        // A transfer of no ether emits no log.
        uint256 next = value == 0 ? 0 : 1;
        assertEq(logs.length, next + 3);
        if (value != 0) assertTransfer(logs[0], address(this), BOB, value);
        assertTransfer(logs[next], address(this), address(created), 2);
        assertTransfer(logs[next + 1], address(created), BOB, 2);
        assertTransfer(logs[next + 2], address(this), deployed, 3);
    }

    // The filter leaves out the log of the transfer. So the value is not split.
    /// forge-config: default.symbolic.max_paths = 1
    function checkFilteredTransferLog(uint256 value) public {
        vm.assume(value <= 1 ether);
        recordOnly(IERC20.Approval.selector);
        (bool ok,) = BOB.call{value: value}("");
        assertTrue(ok);
        new Killable{value: value}();
        assertEq(vm.getRecordedLogs().length, 0);
    }

    function checkSelectedTransferLog(uint256 value) public {
        vm.assume(value <= 1 ether);
        recordOnly(Transfer.selector);
        (bool ok,) = BOB.call{value: value}("");
        assertTrue(ok);
        assertEq(vm.getRecordedLogs().length, value == 0 ? 0 : 1);
    }

    function recordOnly(bytes32 selector) internal {
        bytes32[] memory selectors = new bytes32[](1);
        selectors[0] = selector;
        FilterVm(address(vm)).recordLogs(new address[](0), selectors);
    }

    function checkNoTransferLog(uint256 value) public {
        vm.assume(value <= 1 ether);
        vm.recordLogs();
        (bool ok,) = BOB.call{value: value}("");
        assertTrue(ok);
        assertEq(vm.getRecordedLogs().length, 0);
    }

    // The contract may be created with no ether, and may have none left when it dies.
    function checkCreatedLogs(uint256 value, uint256 left) public {
        vm.assume(value <= 1 ether && left <= 1 ether);
        vm.recordLogs();
        Killable created = new Killable{value: value}();
        vm.deal(address(created), left);
        created.die(BOB);
        assertEq(vm.getRecordedLogs().length, (value == 0 ? 0 : 1) + (left == 0 ? 0 : 1));
    }

    /// forge-config: default.symbolic.symbolic_call_targets = true
    function checkUnknownTargetLogs(address to) public {
        vm.assume(to.code.length == 0 && uint160(to) > 0xffff && to != CONSOLE);
        vm.recordLogs();
        (bool ok,) = to.call{value: 5}("");
        assertTrue(ok);
        Vm.Log[] memory logs = vm.getRecordedLogs();
        assertEq(logs.length, 1);
        assertTransfer(logs[0], address(this), to, 5);
    }

    // Unlike the EVM, Forge moves the ether of a mocked call without a log.
    function checkMockedCallLogsNothing() public {
        vm.mockCall(BOB, bytes(""), "");
        vm.recordLogs();
        (bool ok,) = BOB.call{value: 5}("");
        assertTrue(ok);
        assertEq(BOB.balance, 5);
        assertEq(vm.getRecordedLogs().length, 0);
    }

    function checkExpectTransferLog() public {
        vm.expectEmit(LOGGER);
        emit Transfer(address(this), BOB, 5);
        (bool ok,) = BOB.call{value: 5}("");
        assertTrue(ok);

        // Forge also matches the log of a transfer that a failing precompile undoes.
        vm.expectEmit(LOGGER);
        emit Transfer(address(this), address(9), 5);
        (ok,) = address(9).call{value: 5}("");
        assertFalse(ok);
    }

    // The log of the transfer matches none of these, by its number of topics, its signature and its
    // emitter. So the value is not split.
    /// forge-config: default.symbolic.max_paths = 1
    function checkExpectOtherLogs(uint256 value) public {
        vm.assume(value <= 1 ether);
        Shop shop = new Shop();
        vm.expectEmit();
        emit IERC721.Transfer(address(0), address(this), 1);
        vm.expectEmit();
        emit IERC20.Approval(address(this), address(shop), value);
        vm.expectEmit(address(shop));
        emit IERC20.Transfer(address(this), address(shop), value);
        shop.buy{value: value}();
    }

    function checkForbidTransferLog() public {
        vm.expectEmit(LOGGER, 0);
        emit Transfer(address(this), BOB, 5);
        (bool ok,) = BOB.call{value: 5}("");
        assertTrue(ok);
    }

    // `who` may be BOB, whose transfer to himself emits no log.
    function checkUnknownSenderLogs(address who) public {
        vm.deal(who, 5);
        vm.recordLogs();
        vm.prank(who);
        (bool ok,) = BOB.call{value: 5}("");
        assertTrue(ok);
        assertEq(vm.getRecordedLogs().length, 1);
    }

    function selfdestructToSelf(uint256 value) internal returns (uint256) {
        vm.assume(value <= 1 ether);
        Killable killable = new Killable{value: value}();
        killable.die(payable(address(killable)));
        return address(killable).balance;
    }

    function checkSelfdestructKeepsEther(uint256 value) public {
        assertEq(selfdestructToSelf(value), value);
    }

    function checkSelfdestructBurnsEther(uint256 value) public {
        assertEq(selfdestructToSelf(value), 0);
    }
}

contract Killer {
    Killable public killed;

    constructor() payable {}

    function kill() external {
        killed = new Killable{value: 2}();
        killed.die(payable(address(killed)));
        new Killable{value: 3}().die(payable(address(killed)));
    }
}

contract SymbolicAmsterdamEtherInvariant is Test {
    Killer killer;

    function setUp() public {
        killer = new Killer{value: 5}();
        targetContract(address(killer));
        targetSender(address(this));
    }

    /// forge-config: default.symbolic.invariant_depth = 1
    function invariant_selfdestructBurnsEther() public view {
        assertEq(address(killer.killed()).balance, 0);
    }
}
"#,
    );

    assert_symbolic_witness(cmd.args([
        "test",
        "--symbolic",
        "--hardfork",
        "osaka",
        "--match-test",
        "checkNoTransferLog|checkForbidTransferLog|BurnsEther",
    ]))
    .success()
    .stdout_eq(
        str![[r#"
...
Ran 1 test for test/SymbolicAmsterdamEther.t.sol:SymbolicAmsterdamEtherInvariant
[PASS] invariant_selfdestructBurnsEther() ([METRICS])
Suite result: ok. 1 passed; 0 failed; 0 skipped; [ELAPSED]

Ran 3 tests for test/SymbolicAmsterdamEther.t.sol:SymbolicAmsterdamEther
[PASS] checkForbidTransferLog() ([METRICS])
[PASS] checkNoTransferLog(uint256) ([METRICS])
[PASS] checkSelfdestructBurnsEther(uint256) ([METRICS])
Suite result: ok. 3 passed; 0 failed; 0 skipped; [ELAPSED]
...
"#]]
        .unordered(),
    );

    assert_symbolic_witness(cmd.forge_fuse().args([
        "test",
        "--symbolic",
        "--hardfork",
        "amsterdam",
        "--match-contract",
        "SymbolicAmsterdamEther",
    ]))
    .failure()
    .stdout_eq(
        str![[r#"
...
Ran 1 test for test/SymbolicAmsterdamEther.t.sol:SymbolicAmsterdamEtherInvariant
[FAIL: assertion failed: 5 != 0]
	[Sequence] (original: 1, shrunk: 1)
		[SENDER] [SENDER] calldata=kill() [ARGS]
 invariant_selfdestructBurnsEther() ([METRICS])
Suite result: FAILED. 0 passed; 1 failed; 0 skipped; [ELAPSED]

Ran 13 tests for test/SymbolicAmsterdamEther.t.sol:SymbolicAmsterdamEther
[PASS] checkCreatedLogs(uint256,uint256) ([METRICS])
[PASS] checkExpectOtherLogs(uint256) ([METRICS])
[PASS] checkExpectTransferLog() ([METRICS])
[FAIL: incomplete symbolic execution (Stuck): unsupported symbolic execution feature: vm.expectEmit that may match the log of an ether transfer] checkForbidTransferLog() ([METRICS])
[PASS] checkFilteredTransferLog(uint256) ([METRICS])
[PASS] checkMockedCallLogsNothing() ([METRICS])
[FAIL: assertion failed: 1 != 0; counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkNoTransferLog(uint256) ([METRICS])
[PASS] checkSelectedTransferLog(uint256) ([METRICS])
[FAIL: assertion failed: [..] != 0; counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkSelfdestructBurnsEther(uint256) ([METRICS])
[PASS] checkSelfdestructKeepsEther(uint256) ([METRICS])
[PASS] checkTransferLogs(uint256) ([METRICS])
[FAIL: incomplete symbolic execution (Stuck): unsupported symbolic execution feature: log of an ether transfer that may be zero or to its sender] checkUnknownSenderLogs(address) ([METRICS])
[PASS] checkUnknownTargetLogs(address) ([METRICS])
Suite result: FAILED. 9 passed; 4 failed; 0 skipped; [ELAPSED]
...
"#]]
        .unordered(),
    );
}

// Like Forge on Prague and later, `vm.roll` and `vm.setBlockhash` write EIP-2935 history storage,
// and a revert undoes the writes.
#[forgetest_init]
fn symbolic_eip2935_history_cheatcodes(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicEip2935.t.sol",
        r#"
import "forge-std/Test.sol";

contract SymbolicEip2935 is Test {
    address constant HIST = 0x0000F90827F1C53a10cb7A02335B175320002935;

    function hist(uint256 n) internal view returns (bool ok, bytes32 value) {
        bytes memory data;
        (ok, data) = HIST.staticcall(abi.encode(n));
        if (ok) value = abi.decode(data, (bytes32));
    }

    function rollAndRevert() external {
        vm.roll(10);
        revert();
    }

    function checkRollFillsHistory() public {
        vm.roll(10);
        (bool ok, bytes32 value) = hist(5);
        assertTrue(ok);
        assertEq(value, blockhash(5));
        assertTrue(value != bytes32(0));
    }

    function checkRollFillUsesSetBlockhash() public {
        vm.roll(1000);
        vm.setBlockhash(1000, bytes32(uint256(0xbeef)));
        vm.roll(1001);
        (, bytes32 value) = hist(1000);
        assertEq(value, bytes32(uint256(0xbeef)));
    }

    function checkLargeRollWindow() public {
        vm.roll(20000);
        (bool ok, bytes32 value) = hist(11809);
        assertTrue(ok && value != bytes32(0));
        // Block 19999 shares its ring slot with 11808, before the window.
        assertEq(vm.load(HIST, bytes32(uint256(3617))), blockhash(19999));
    }

    function checkSetBlockhashHistory(bytes32 hash) public {
        vm.roll(10);
        vm.setBlockhash(9, hash);
        assertEq(vm.load(HIST, bytes32(uint256(9))), hash);
        (, bytes32 value) = hist(9);
        assertEq(value, hash);
    }

    function checkRollRevertRollsBackHistory() public {
        try this.rollAndRevert() {} catch {}
        assertEq(block.number, 10);
        assertEq(vm.load(HIST, bytes32(uint256(5))), bytes32(0));
    }

    function checkEtchedHistoryRead() public {
        vm.roll(10);
        vm.etch(HIST, hex"00");
        assertEq(vm.load(HIST, bytes32(uint256(5))), bytes32(0));
    }

    function checkSymbolicEtchedHistoryRead(bytes1 op) public {
        vm.roll(10);
        vm.etch(HIST, abi.encodePacked(op));
        assertEq(vm.load(HIST, bytes32(uint256(5))), bytes32(0));
    }

    function checkEtchedHistoryKeepsNewWrites() public {
        // Stores 7 at slot 0.
        vm.etch(HIST, hex"6007600055");
        (bool ok,) = HIST.call("");
        assertTrue(ok);
        assertEq(vm.load(HIST, bytes32(0)), bytes32(uint256(7)));
    }

    function checkSymbolicRoll(uint256 n) public {
        vm.roll(n);
        assertEq(block.number, n);
    }

    function checkSymbolicRollHistoryRead(uint256 n) public {
        vm.assume(n > 10 && n < 1000);
        vm.roll(n);
        (bool ok, bytes32 value) = hist(n - 1);
        assertTrue(ok && value != bytes32(0));
    }
}
"#,
    );

    assert_symbolic(cmd.args([
        "test",
        "--symbolic",
        "--evm-version",
        "prague",
        "--match-contract",
        "SymbolicEip2935",
    ]))
    .failure()
    .stdout_eq(
        str![[r#"
...
[PASS] checkEtchedHistoryKeepsNewWrites() ([METRICS])
[PASS] checkEtchedHistoryRead() ([METRICS])
[PASS] checkLargeRollWindow() ([METRICS])
[PASS] checkRollFillUsesSetBlockhash() ([METRICS])
[PASS] checkRollFillsHistory() ([METRICS])
[PASS] checkRollRevertRollsBackHistory() ([METRICS])
[PASS] checkSetBlockhashHistory(bytes32) ([METRICS])
[FAIL: incomplete symbolic execution (Stuck): unsupported symbolic execution feature: unmodeled EIP-2935 history storage] checkSymbolicEtchedHistoryRead(bytes1) ([METRICS])
[PASS] checkSymbolicRoll(uint256) ([METRICS])
[FAIL: incomplete symbolic execution (Stuck): unsupported symbolic execution feature: unmodeled EIP-2935 history storage] checkSymbolicRollHistoryRead(uint256) ([METRICS])
...
"#]]
        .unordered(),
    );
}

// Like in Forge, a hash that `vm.setBlockhash` set outlives reverts and handler calls, but not the
// isolated call that set it.
#[forgetest_init]
fn symbolic_set_blockhash_lifetime(prj: _, cmd: _) {
    prj.update_config(|config| {
        config.invariant.runs = 0;
        config.symbolic.invariant_depth = 3;
    });

    prj.add_test(
        "SymbolicSetBlockhash.t.sol",
        r#"
import "forge-std/Test.sol";

contract SymbolicSetBlockhash is Test {
    bytes32 constant HASH = bytes32(uint256(7));
    uint256 snapshot;

    function setHash() external {
        vm.setBlockhash(99, HASH);
    }

    function setHashAndRestore() external {
        vm.setBlockhash(99, HASH);
        vm.revertToState(vm.snapshotState());
    }

    function restoreAndRevert() external {
        vm.revertToState(snapshot);
        revert();
    }

    function checkIsolatedCall(uint256) public {
        vm.roll(100);
        this.setHash();
        assertEq(blockhash(99), HASH);
    }

    function checkDelegatecall(uint256) public {
        vm.roll(100);
        (bool success,) = address(this).delegatecall(abi.encodeCall(this.setHash, ()));
        assertTrue(success);
        assertEq(blockhash(99), HASH);
    }

    function checkIsolatedRestore(uint256) public {
        vm.roll(100);
        this.setHashAndRestore();
        assertEq(blockhash(99), HASH);
    }

    function checkRevertedRestore(uint256) public {
        vm.roll(100);
        snapshot = vm.snapshotState();
        vm.setBlockhash(99, HASH);
        try this.restoreAndRevert() {} catch {}
        assertEq(blockhash(99), HASH);
        (bool success,) = address(this).delegatecall(abi.encodeCall(this.restoreAndRevert, ()));
        assertFalse(success);
        assertEq(blockhash(99), HASH);
    }
}

contract BlockhashHandler is Test {
    bytes32 constant HASH = bytes32(uint256(7));
    uint256 snapshot;
    bool public seen;
    bool public seenAfterRestore;

    function setHash() external {
        vm.setBlockhash(99, HASH);
    }

    function look() external {
        seen = blockhash(99) == HASH;
    }

    // Takes one step per block, since a revert undoes the storage but not `vm.roll`.
    function step() external {
        if (block.number == 100) {
            snapshot = vm.snapshotState();
            vm.setBlockhash(99, HASH);
            vm.roll(101);
        } else if (block.number == 101) {
            vm.revertToState(snapshot);
            vm.roll(102);
            revert();
        } else {
            seenAfterRestore = blockhash(99) == HASH;
        }
    }
}

contract SymbolicSetBlockhashInvariant is Test {
    BlockhashHandler handler;

    function setUp() public {
        vm.roll(100);
        handler = new BlockhashHandler();
        targetContract(address(handler));
        targetSender(address(this));
    }

    function invariant_unseen() public view {
        assertFalse(handler.seen());
    }

    function invariant_unseenAfterRestore() public view {
        assertFalse(handler.seenAfterRestore());
    }

    function invariant_unset() public view {
        assertTrue(blockhash(99) != bytes32(uint256(7)));
    }
}
"#,
    );

    assert_symbolic(cmd.args(symbolic_contract("SymbolicSetBlockhash$"))).failure().stdout_eq(str![[
        r#"
...
Ran 4 tests for test/SymbolicSetBlockhash.t.sol:SymbolicSetBlockhash
[PASS] checkDelegatecall(uint256) ([METRICS])
[FAIL: assertion failed: [..]; counterexample: 		[SENDER] [SENDER] [..]] checkIsolatedCall(uint256) ([METRICS])
[PASS] checkIsolatedRestore(uint256) ([METRICS])
[PASS] checkRevertedRestore(uint256) ([METRICS])
Suite result: FAILED. 3 passed; 1 failed; 0 skipped; [ELAPSED]
...
"#
    ]]);

    cmd.forge_fuse();
    assert_symbolic(cmd.args(symbolic_contract("SymbolicSetBlockhashInvariant")))
        .failure()
        .stdout_eq(str![[r#"
...
Ran 3 tests for test/SymbolicSetBlockhash.t.sol:SymbolicSetBlockhashInvariant
[FAIL: assertion failed]
	[Sequence] (original: 2, shrunk: 2)
		[SENDER] [SENDER] calldata=setHash() args=[]
		[SENDER] [SENDER] calldata=look() args=[]
 invariant_unseen() ([METRICS])
[FAIL: assertion failed]
	[Sequence] (original: 3, shrunk: 3)
		[SENDER] [SENDER] calldata=step() args=[]
		[SENDER] [SENDER] calldata=step() args=[]
		[SENDER] [SENDER] calldata=step() args=[]
 invariant_unseenAfterRestore() ([METRICS])
[FAIL: assertion failed]
	[Sequence] (original: 1, shrunk: 1)
		[SENDER] [SENDER] calldata=setHash() args=[]
 invariant_unset() ([METRICS])
Suite result: FAILED. 0 passed; 3 failed; 0 skipped; [ELAPSED]
...
"#]]);
}

// Block environment cheatcodes and the prepared executor environment.

#[forgetest_init]
fn symbolic_vm_state_snapshots(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicStateSnapshots.t.sol",
        r#"
import "forge-std/Test.sol";

contract SymbolicStateSnapshots is Test {
    uint256 value;

    function checkStateSnapshots(uint256) public {
        value = 1;
        vm.deal(address(this), 5 ether);

        uint256 snapshotId = vm.snapshotState();
        value = 2;
        vm.deal(address(this), 8 ether);

        assertTrue(vm.revertToState(snapshotId));
        assertEq(value, 1);
        assertEq(address(this).balance, 5 ether);

        assertTrue(vm.deleteStateSnapshot(snapshotId));
        assertFalse(vm.revertToState(snapshotId));

        uint256 legacySnapshot = vm.snapshot();
        value = 3;

        assertTrue(vm.revertToAndDelete(legacySnapshot));
        assertEq(value, 1);
        assertFalse(vm.revertTo(legacySnapshot));

        uint256 deletedSnapshot = vm.snapshotState();
        assertTrue(vm.deleteSnapshot(deletedSnapshot));
        assertFalse(vm.revertToState(deletedSnapshot));

        uint256 clearedSnapshot = vm.snapshotState();
        vm.deleteStateSnapshots();
        assertFalse(vm.revertToState(clearedSnapshot));
    }

    function snapshotThenRevert() external {
        vm.snapshotState();
        revert("boom");
    }

    function deleteThenRevert(uint256 snapshotId) external {
        vm.deleteStateSnapshot(snapshotId);
        revert("boom");
    }

    // Concretely snapshots taken or deleted in a reverted call stay taken or deleted.
    function checkSnapshotsSurviveRevertingCall(uint256) public {
        try this.snapshotThenRevert() {} catch {}
        value = 7;
        assertTrue(vm.revertToState(0));
        assertEq(value, 0);

        uint256 snapshotId = vm.snapshotState();
        value = 8;
        try this.deleteThenRevert(snapshotId) {} catch {}
        assertFalse(vm.revertToState(snapshotId));
        assertEq(value, 8);
    }

    receive() external payable {}
}

// Like Forge, a failure recorded before `vm.revertToState` fails the test.
contract SymbolicSnapshotFailures is Test {
    function checkFailBeforeRevert(uint256 x) public {
        uint256 snapshotId = vm.snapshotState();
        if (x == 5) fail();
        vm.revertToState(snapshotId);
    }

    function failThenRevert() external {
        uint256 snapshotId = vm.snapshotState();
        fail();
        vm.revertToState(snapshotId);
        revert("boom");
    }

    function checkFailBeforeRevertInRevertedCall() public {
        try this.failThenRevert() {} catch {}
    }

    // A test that reverts after restoring a failure fails instead of pruning the path.
    function checkFailBeforeRevertThenTestReverts() public {
        this.failThenRevert();
    }

    // The restore still clears the slot itself.
    function checkFailSlotClearedByRevert() public {
        uint256 snapshotId = vm.snapshotState();
        fail();
        vm.revertToState(snapshotId);
        assertEq(vm.load(address(vm), bytes32("failed")), bytes32(0));
    }
}

contract SnapshotFailureHandler is Test {
    function restoreFailure(uint256 x) external {
        uint256 snapshotId = vm.snapshotState();
        if (x == 5) fail();
        vm.revertToState(snapshotId);
    }

    function restoreFailureThenRevert(uint256 x) external {
        uint256 snapshotId = vm.snapshotState();
        if (x == 5) fail();
        vm.revertToState(snapshotId);
        revert("boom");
    }
}

contract SnapshotFailureTargets is Test {
    function targetHandler(bytes4 selector) internal {
        SnapshotFailureHandler handler = new SnapshotFailureHandler();
        bytes4[] memory selectors = new bytes4[](1);
        selectors[0] = selector;
        targetSelector(FuzzSelector({addr: address(handler), selectors: selectors}));
    }
}

contract SymbolicSnapshotInvariant is SnapshotFailureTargets {
    function setUp() public {
        targetHandler(SnapshotFailureHandler.restoreFailure.selector);
    }

    /// forge-config: default.symbolic.invariant_depth = 1
    /// forge-config: default.invariant.runs = 1
    /// forge-config: default.invariant.depth = 1
    function invariant_holds() public pure {}
}

// Like Forge, a handler call that reverts after restoring a failure still fails.
contract SymbolicSnapshotRevertingInvariant is SnapshotFailureTargets {
    function setUp() public {
        targetHandler(SnapshotFailureHandler.restoreFailureThenRevert.selector);
    }

    /// forge-config: default.symbolic.invariant_depth = 1
    /// forge-config: default.invariant.runs = 1
    /// forge-config: default.invariant.depth = 1
    function invariant_holds() public pure {}
}

/// forge-config: default.assertions_revert = false
contract SymbolicSnapshotSoftAssertions is Test {
    function checkSoftAssertBeforeRevert(uint256 x) public {
        uint256 snapshotId = vm.snapshotState();
        vm.assertTrue(x != 5);
        vm.revertToState(snapshotId);
    }
}
"#,
    );

    assert_symbolic_engine_witness(cmd.args([
        "test",
        "--symbolic",
        "-j1",
        "--match-contract",
        "SymbolicSnapshot",
    ]))
    .failure()
    .stdout_eq(str![[r#"
[COMPILING_FILES] with [SOLC_VERSION]
[SOLC_VERSION] [ELAPSED]
Compiler run successful!

Ran 4 tests for test/SymbolicStateSnapshots.t.sol:SymbolicSnapshotFailures
[FAIL; counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkFailBeforeRevert(uint256) ([METRICS])
[FAIL; counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkFailBeforeRevertInRevertedCall() ([METRICS])
[FAIL: boom; counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkFailBeforeRevertThenTestReverts() ([METRICS])
[FAIL; counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkFailSlotClearedByRevert() ([METRICS])
Suite result: FAILED. 0 passed; 4 failed; 0 skipped; [ELAPSED]

Ran 1 test for test/SymbolicStateSnapshots.t.sol:SymbolicSnapshotInvariant
Assertion Tests: 1 assertion bug(s) found
[FAIL: <empty revert data>] test/SymbolicStateSnapshots.t.sol:SnapshotFailureHandler::restoreFailure
	[Sequence] (original: 1, shrunk: 1)
		[SENDER] [SENDER] calldata=restoreFailure(uint256) [ARGS]
 invariant_holds() (runs: 1, calls: 1, reverts: 0)

╭------------------------+----------------+-------+---------+----------╮
| Contract               | Selector       | Calls | Reverts | Discards |
+======================================================================+
| SnapshotFailureHandler | restoreFailure | 1     | 0       | 0        |
╰------------------------+----------------+-------+---------+----------╯

Suite result: FAILED. 0 passed; 1 failed; 0 skipped; [ELAPSED]

Ran 1 test for test/SymbolicStateSnapshots.t.sol:SymbolicSnapshotRevertingInvariant
Assertion Tests: 1 assertion bug(s) found
[FAIL: boom] test/SymbolicStateSnapshots.t.sol:SnapshotFailureHandler::restoreFailureThenRevert
	[Sequence] (original: 1, shrunk: 1)
		[SENDER] [SENDER] calldata=restoreFailureThenRevert(uint256) [ARGS]
 invariant_holds() (runs: 1, calls: 1, reverts: 1)

╭------------------------+--------------------------+-------+---------+----------╮
| Contract               | Selector                 | Calls | Reverts | Discards |
+================================================================================+
| SnapshotFailureHandler | restoreFailureThenRevert | 1     | 1       | 0        |
╰------------------------+--------------------------+-------+---------+----------╯

Suite result: FAILED. 0 passed; 1 failed; 0 skipped; [ELAPSED]

Ran 1 test for test/SymbolicStateSnapshots.t.sol:SymbolicSnapshotSoftAssertions
[FAIL; counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkSoftAssertBeforeRevert(uint256) ([METRICS])
Suite result: FAILED. 0 passed; 1 failed; 0 skipped; [ELAPSED]

Ran 4 test suites [ELAPSED]: 0 tests passed, 7 failed, 0 skipped (7 total tests)
...
"#]]);

    assert_symbolic_witness(
        cmd.forge_fuse()
            .args(symbolic_test("^(checkStateSnapshots|checkSnapshotsSurviveRevertingCall)\\(")),
    )
    .success()
    .stdout_eq(str![[r#"
...
Ran 2 tests for test/SymbolicStateSnapshots.t.sol:SymbolicStateSnapshots
[PASS] checkSnapshotsSurviveRevertingCall(uint256) ([METRICS])
[PASS] checkStateSnapshots(uint256) ([METRICS])
Suite result: ok. 2 passed; 0 failed; 0 skipped; [ELAPSED]
...
"#]]);
}

// Snapshots `setUp` took keep their ids: the test cannot revert to one symbolically, but it can
// delete one, and its own snapshots continue after them.
#[forgetest_init]
fn symbolic_vm_state_snapshots_from_setup(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicSetupSnapshots.t.sol",
        r#"
import "forge-std/Test.sol";

contract SnapshotCounter {
    uint256 public n;

    function inc() external {
        n++;
    }
}

contract SymbolicSetupSnapshots is Test {
    SnapshotCounter counter;
    uint256 snapshotId;
    uint256 deletedId;

    function setUp() public {
        counter = new SnapshotCounter();
        snapshotId = vm.snapshotState();
        deletedId = vm.snapshotState();
        vm.deleteStateSnapshot(deletedId);
    }

    function checkRevertToSetupSnapshot(uint256 x) public {
        counter.inc();
        vm.revertToState(snapshotId);
        if (x == 42) assertEq(counter.n(), 1);
    }

    function checkOwnSnapshotIds() public {
        uint256 own = vm.snapshotState();
        assertEq(own, 2);
        counter.inc();
        assertTrue(vm.revertToState(own));
        assertEq(counter.n(), 0);
        assertFalse(vm.revertToState(deletedId));
    }

    function checkDeleteSetupSnapshot() public {
        assertTrue(vm.deleteStateSnapshot(snapshotId));
        assertFalse(vm.revertToState(snapshotId));
    }

    function checkDeleteAllSnapshots() public {
        vm.deleteStateSnapshots();
        assertFalse(vm.revertToState(snapshotId));
    }
}
"#,
    );

    assert_symbolic_witness(cmd.args(symbolic_contract("SymbolicSetupSnapshots")))
    .failure()
    .stdout_eq(str![[r#"
[COMPILING_FILES] with [SOLC_VERSION]
[SOLC_VERSION] [ELAPSED]
Compiler run successful!

Ran 4 tests for test/SymbolicSetupSnapshots.t.sol:SymbolicSetupSnapshots
[PASS] checkDeleteAllSnapshots() ([METRICS])
[PASS] checkDeleteSetupSnapshot() ([METRICS])
[PASS] checkOwnSnapshotIds() ([METRICS])
[FAIL: incomplete symbolic execution (Stuck): unsupported symbolic execution feature: symbolic vm.revertToState to a snapshot taken before the test] checkRevertToSetupSnapshot(uint256) ([METRICS])
Suite result: FAILED. 3 passed; 1 failed; 0 skipped; [ELAPSED]

...
"#]]);
}

// A free pranked sender or origin may name a known account, so calls and code reads through it
// must not run against an empty account.
// A free address may name a precompile nothing touched yet, or an account the run learns after
// `vm.prank` takes the address but before the pranked call.
// The `vm.prank(address, bool delegateCall)` overload diverges from concrete
// Forge semantics when `delegateCall == true`: the engine does not model
// pranking through a delegatecall frame, so this branch must fail closed as
// Unsupported rather than silently behaving like the address-only overload.
#[forgetest_init]
fn symbolic_free_addresses_may_alias_known_accounts(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicAddressAlias.t.sol",
        r#"
import "forge-std/Test.sol";

contract SymbolicAddressAlias is Test {
    // Fails concretely for any a == b: the second deal overwrites the first.
    function checkDealsMayTargetOneAccount(address a, address b) public {
        vm.deal(a, 10 ether);
        vm.deal(b, 0);
        assert(a.balance + b.balance == 10 ether);
    }

    // A write through a free address may land on an account the run already knows.
    function checkDealMayTargetKnownAccount(address a) public {
        vm.deal(address(0xBEEF), 1);
        vm.deal(a, 5);
        assert(address(0xBEEF).balance != 5);
    }

    function checkDistinctDealsAreIndependent(address a, address b) public {
        vm.assume(a != b);
        vm.deal(a, 10 ether);
        vm.deal(b, 0);
        assert(a.balance + b.balance == 10 ether);
    }

    // Two expressions of one address alias even when they are written differently.
    function checkComputedAddressDealIsVisible(uint256 x) public {
        vm.deal(address(uint160(x % 8 + 0x2000)), 5);
        assert(address(uint160((x + 8) % 8 + 0x2000)).balance != 5);
    }

    function checkComputedAddressStoreIsVisible(uint256 x, uint256 y) public {
        vm.store(address(uint160(x % 8 + 0x2000)), 0, bytes32(uint256(5)));
        assert(uint256(vm.load(address(uint160(y % 8 + 0x2000)), 0)) != 5);
    }

    // An alias without state of its own must not shadow the real account it may denote.
    function checkPrankPreservesBalance(uint256 x) public {
        vm.deal(address(0x2000), 5);
        vm.prank(address(uint160(x % 8 + 0x2000)));
        vm.stopPrank();
        assert(address(uint160((x + 8) % 8 + 0x2000)).balance != 5);
    }

    function checkDealPreservesCode(uint256 x) public {
        vm.etch(address(0x2000), hex"00");
        vm.deal(address(uint160(x % 8 + 0x2000)), 1);
        assert(address(uint160((x + 8) % 8 + 0x2000)).code.length != 1);
    }

    // A code read through the alias caches its empty code but does not write it.
    function checkCodeReadPreservesCode(uint256 x) public {
        vm.etch(address(0x2000), hex"00");
        address a = address(uint160(x % 8 + 0x2000));
        vm.prank(a);
        vm.stopPrank();
        vm.assume(a.code.length < 2);
        assert(address(uint160((x + 8) % 8 + 0x2000)).code.length != 1);
    }
}
"#,
    );

    prj.add_test(
        "SymbolicPrankedAddress.t.sol",
        r#"
import "forge-std/Test.sol";

contract WETH {
    mapping(address => uint256) public balanceOf;

    function deposit() public payable {
        balanceOf[msg.sender] += msg.value;
    }

    function transfer(address to, uint256 amount) external {
        balanceOf[msg.sender] -= amount;
        balanceOf[to] += amount;
    }

    function withdraw(uint256 amount) external {
        balanceOf[msg.sender] -= amount;
        (bool ok,) = msg.sender.call{value: amount}("");
        require(ok);
    }

    function senderCodeSize() external view returns (uint256) {
        return msg.sender.code.length;
    }

    function originCodeSize() external view returns (uint256) {
        return tx.origin.code.length;
    }

    receive() external payable {
        deposit();
    }
}

contract SymbolicPrankedAddress is Test {
    WETH weth;

    function setUp() public {
        weth = new WETH();
    }

    // Fails for `who == address(weth)`, whose `receive` deposits the withdrawn ether again.
    function checkWithdrawToPrankedSender(address who) public {
        weth.deposit{value: 1}();
        weth.transfer(who, 1);
        uint256 balanceBefore = weth.balanceOf(who);
        vm.prank(who);
        weth.withdraw(1);
        assert(weth.balanceOf(who) == balanceBefore - 1);
    }

    function checkWithdrawToOtherSender(address who) public {
        vm.assume(who != address(weth));
        checkWithdrawToPrankedSender(who);
    }

    function checkPrankedSenderCode(address who) public {
        vm.prank(who);
        assert(weth.senderCodeSize() == 0);
    }

    function checkPrankedOriginCode(address who) public {
        vm.startPrank(address(this), who);
        assert(weth.originCodeSize() == 0);
        vm.stopPrank();
    }

    // A cheatcode that took the address before the prank does not decide it.
    function checkWithdrawAfterMakePersistent(address who) public {
        vm.makePersistent(who);
        checkWithdrawToPrankedSender(who);
    }

    // The persistence `vm.makePersistent` wrote through the address stays once the prank forks it.
    function checkPersistentOncePranked(address who) public {
        vm.makePersistent(who);
        vm.prank(who);
        assert(!vm.isPersistent(who) || who != address(weth));
    }

    // The address may name the contract deployed after `vm.makePersistent`, which the earlier
    // fork did not cover. The prank is never applied, so it decides nothing, and the persistence
    // written through the address shows on that contract.
    function checkPersistentBeforeDeployment(address who) public {
        vm.makePersistent(who);
        WETH later = new WETH();
        vm.prank(who);
        assert(!vm.isPersistent(who) || who != address(later));
    }

    function checkDealtBalanceBeforeDeployment(address who) public {
        vm.deal(who, 5);
        WETH later = new WETH();
        vm.prank(who);
        later.deposit();
        assert(who.balance != 5 || who != address(later));
    }

    // An alias a read-only cheatcode gave the address does not hide the account it is fixed to.
    function checkPrankedSenderCodeAfterIsPersistent(address who) public {
        vm.isPersistent(who);
        vm.assume(who == address(weth));
        vm.prank(who);
        assert(weth.senderCodeSize() == 0);
    }

    function checkPrankedSenderCodeAfterResetNonce(address who) public {
        vm.resetNonce(who);
        vm.prank(who);
        assert(weth.senderCodeSize() == 0);
    }

    // The balance `vm.deal` wrote through the address stays once the path fixes it.
    function checkDealtBalanceOnceFixed(address who) public {
        vm.deal(who, 5);
        vm.assume(who == address(0xB0B));
        assert(who.balance != 5);
    }

    // A call to the fixed address runs the code `vm.etch` wrote through it, not the empty account.
    function checkPrankedCallRunsEtchedCode(address who) public {
        // `vm.etch` reverts on a precompile.
        vm.assume(who > address(0x100));
        vm.etch(who, hex"602a60005260206000f3"); // Returns 42.
        vm.deal(who, 5);
        if (who != address(0xB0B)) return;

        vm.prank(who);
        (bool ok, bytes memory data) = who.staticcall("");
        assert(!ok || data.length == 0);
    }

    // A read through a word the path fixes still sees the balance `vm.deal` wrote through another
    // word that may name the same account.
    function checkDealtBalanceThroughOtherWord(address writer, uint256 raw) public {
        vm.deal(writer, 5);
        if (raw != 0xB0B) return;
        assert(address(uint160(raw)).balance != 5);
    }

    // `BALANCE` ignores the high bits of the word.
    function checkDealtBalanceThroughOtherDirtyWord(address writer, uint256 raw) public {
        vm.deal(writer, 5);
        if (raw != ((1 << 200) | 0xB0B)) return;
        uint256 dealt;
        assembly {
            dealt := balance(raw)
        }
        assert(dealt != 5);
    }

    function checkEtchedCodeThroughOtherWord(address writer, uint256 raw) public {
        // `vm.etch` reverts on a precompile.
        vm.assume(uint160(writer) > 0x100);
        vm.etch(writer, hex"00");
        if (raw != 0xB0B) return;
        assert(address(uint160(raw)).code.length == 0);
    }

    // `vm.isPersistent` gives `raw` no alias, so the read still sees the balance `writer` may
    // hold for the account the path fixes `raw` to.
    function checkDealtBalanceThroughOtherWordAfterIsPersistent(address writer, uint256 raw)
        public
    {
        vm.isPersistent(address(uint160(raw)));
        vm.deal(writer, 5);
        if (raw != 0xB0B) return;
        assert(address(uint160(raw)).balance != 5);
    }
}

contract SymbolicPrankedMany is Test {
    WETH weth;

    function setUp() public {
        for (uint256 i = 0; i < 36; i++) {
            weth = new WETH();
        }
    }

    // A prank the cheatcode rejects does not fork the sender, even over more than 32 accounts.
    function checkRejectedPrankDoesNotFork(address who) public {
        vm.prank(address(weth));
        (bool ok,) = address(vm).call(abi.encodeWithSignature("prank(address)", who));
        assert(!ok);
    }

    // Only the low 160 bits of the sender count.
    function checkDirtySenderDoesNotFork(uint96 tag) public {
        (bool ok,) = address(vm).call(
            abi.encodeWithSignature("prank(address)", (uint256(tag) << 160) | uint160(address(weth)))
        );
        assert(ok);
        assert(weth.senderCodeSize() > 0);
    }

    // A prank whose input stops at the selector fails to decode, so its sender does not fork.
    function checkShortPrankInputDoesNotFork(address who) public {
        bytes memory payload = abi.encodeWithSignature("prank(address)", who);
        address target = address(vm);
        bool ok;
        assembly {
            ok := call(gas(), target, 0, add(payload, 32), 4, 0, 0)
        }
        assert(!ok);
    }

    function sender() public view returns (address) {
        return msg.sender;
    }

    // A sender the path fixes only through two bounds does not fork over the known accounts.
    function checkBoundedSenderDoesNotFork(address who) public {
        address bob = address(0xB0B);
        vm.assume(who >= bob);
        vm.assume(who <= bob);
        vm.prank(who);
        assert(this.sender() == bob);
    }
}
"#,
    );

    prj.add_test(
        "SymbolicLaterCandidates.t.sol",
        r#"
import "forge-std/Test.sol";

contract Callee {
    uint256 calls;

    function callSender() external view returns (bytes memory out) {
        (, out) = msg.sender.staticcall(hex"0102");
    }

    function callSenderAndCount() external returns (bytes memory out) {
        calls++;
        (, out) = msg.sender.call(hex"0102");
    }

    function senderCodeSize() external view returns (uint256) {
        return msg.sender.code.length;
    }
}

contract SymbolicLaterCandidates is Test {
    Callee callee;

    function setUp() public {
        callee = new Callee();
    }

    // Fails for `who == address(4)`, where the identity precompile echoes the input.
    function checkPrankedPrecompileSender(address who) public {
        vm.prank(who);
        assert(keccak256(callee.callSender()) != keccak256(hex"0102"));
    }

    // The isolated pranked call bumps the sender's nonce before the callee calls the sender.
    function checkPrankedPrecompileSenderCall(address who) public {
        vm.prank(who);
        assert(keccak256(callee.callSenderAndCount()) != keccak256(hex"0102"));
    }

    // Fails for `who == address(4)`: the balance dealt through the address settles onto the
    // identity precompile, which echoes the input.
    function checkDealtAddressCallsPrecompile(address who) public {
        vm.deal(who, 1);
        (, bytes memory out) = who.staticcall(hex"0102");
        assert(keccak256(out) != keccak256(hex"0102"));
    }

    // Fails for `who == raw == 4`: the balance dealt through `who` stays visible through `raw`
    // after a pranked call takes `who`.
    function checkDealtPrankedBalanceThroughOtherWord(address who, uint256 raw) public {
        vm.deal(who, 5);
        vm.prank(who);
        callee.senderCodeSize();
        if (raw != 4) return;
        assert(address(uint160(raw)).balance != 5);
    }

    // Fails for `who == address(0xB0B)`, which has code once the pranked call runs.
    function checkPrankedSenderEtchedAfterPrank(address who) public {
        vm.prank(who);
        vm.etch(address(0xB0B), hex"00000000000000");
        assert(callee.senderCodeSize() != 7);
    }

    function checkEtchFreeAddress(address who) public {
        vm.etch(who, hex"00");
    }

    function checkStoreFreeAddress(address who) public {
        vm.store(who, 0, bytes32(uint256(1)));
    }
}
"#,
    );

    prj.add_test(
        "SymbolicPrankDelegateCall.t.sol",
        r#"
import "forge-std/Test.sol";

contract Probe {
    function sender() external view returns (address) {
        return msg.sender;
    }
}

contract SymbolicPrankDelegateCall is Test {
    Probe probe;

    function setUp() public {
        probe = new Probe();
    }

    function checkPrankDelegateCall(address who) public {
        vm.prank(who, true);
        probe.sender();
    }
}
"#,
    );

    assert_symbolic(cmd.args(symbolic_contract("^(SymbolicAddressAlias|SymbolicPrankedAddress|SymbolicPrankedMany|SymbolicLaterCandidates|SymbolicPrankDelegateCall)$")))
        .failure()
        .stdout_eq(str![[r#"
...
Ran 8 tests for test/SymbolicAddressAlias.t.sol:SymbolicAddressAlias
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] calldata=[..] args=[..]] checkCodeReadPreservesCode(uint256) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] calldata=[..] args=[..]] checkComputedAddressDealIsVisible(uint256) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] calldata=[..] args=[..]] checkComputedAddressStoreIsVisible(uint256,uint256) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] calldata=[..] args=[..]] checkDealMayTargetKnownAccount(address) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] calldata=[..] args=[..]] checkDealPreservesCode(uint256) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] calldata=0x5b3b1d1100000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000 args=[0x0000000000000000000000000000000000000000, 0x0000000000000000000000000000000000000000]] checkDealsMayTargetOneAccount(address,address) ([METRICS])
[PASS] checkDistinctDealsAreIndependent(address,address) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] calldata=[..] args=[..]] checkPrankPreservesBalance(uint256) ([METRICS])
Suite result: FAILED. 1 passed; 7 failed; 0 skipped; [ELAPSED]

Ran 16 tests for test/SymbolicPrankedAddress.t.sol:SymbolicPrankedAddress
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] calldata=[..] args=[..]] checkDealtBalanceBeforeDeployment(address) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] calldata=[..] args=[..]] checkDealtBalanceOnceFixed(address) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] calldata=[..] args=[..]] checkDealtBalanceThroughOtherDirtyWord(address,uint256) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] calldata=[..] args=[..]] checkDealtBalanceThroughOtherWord(address,uint256) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] calldata=[..] args=[..]] checkDealtBalanceThroughOtherWordAfterIsPersistent(address,uint256) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] calldata=[..] args=[..]] checkEtchedCodeThroughOtherWord(address,uint256) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] calldata=[..] args=[..]] checkPersistentBeforeDeployment(address) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] calldata=[..] args=[..]] checkPersistentOncePranked(address) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] calldata=[..] args=[..]] checkPrankedCallRunsEtchedCode(address) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] calldata=[..] args=[..]] checkPrankedOriginCode(address) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] calldata=[..] args=[..]] checkPrankedSenderCode(address) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] calldata=[..] args=[..]] checkPrankedSenderCodeAfterIsPersistent(address) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] calldata=[..] args=[..]] checkPrankedSenderCodeAfterResetNonce(address) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] calldata=[..] args=[..]] checkWithdrawAfterMakePersistent(address) ([METRICS])
[PASS] checkWithdrawToOtherSender(address) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] calldata=[..] args=[..]] checkWithdrawToPrankedSender(address) ([METRICS])
Suite result: FAILED. 1 passed; 15 failed; 0 skipped; [ELAPSED]

Ran 4 tests for test/SymbolicPrankedAddress.t.sol:SymbolicPrankedMany
[PASS] checkBoundedSenderDoesNotFork(address) ([METRICS])
[PASS] checkDirtySenderDoesNotFork(uint96) ([METRICS])
[PASS] checkRejectedPrankDoesNotFork(address) ([METRICS])
[PASS] checkShortPrankInputDoesNotFork(address) ([METRICS])
Suite result: ok. 4 passed; 0 failed; 0 skipped; [ELAPSED]

Ran 7 tests for test/SymbolicLaterCandidates.t.sol:SymbolicLaterCandidates
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] calldata=[..] args=[..]] checkDealtAddressCallsPrecompile(address) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] calldata=[..] args=[..]] checkDealtPrankedBalanceThroughOtherWord(address,uint256) ([METRICS])
[FAIL: vm.etch: cannot use precompile [..] as an argument; counterexample: 		[SENDER] [SENDER] calldata=[..] args=[..]] checkEtchFreeAddress(address) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] calldata=[..] args=[..]] checkPrankedPrecompileSender(address) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] calldata=[..] args=[..]] checkPrankedPrecompileSenderCall(address) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] calldata=[..] args=[..]] checkPrankedSenderEtchedAfterPrank(address) ([METRICS])
[FAIL: vm.store: cannot use precompile [..] as an argument; counterexample: 		[SENDER] [SENDER] calldata=[..] args=[..]] checkStoreFreeAddress(address) ([METRICS])
Suite result: FAILED. 0 passed; 7 failed; 0 skipped; [ELAPSED]

Ran 1 test for test/SymbolicPrankDelegateCall.t.sol:SymbolicPrankDelegateCall
[FAIL: incomplete symbolic execution (Stuck): unsupported symbolic execution feature: symbolic vm.prank delegatecall] checkPrankDelegateCall(address) ([METRICS])
Suite result: FAILED. 0 passed; 1 failed; 0 skipped; [ELAPSED]
...
"#]].unordered());
}

// `vm.deal` and `vm.store` through a free address write every known account under a guard
// instead of forking once per account, and later uses of the address still see the account it
// may name.
#[forgetest_init]
fn symbolic_free_address_writes_do_not_fork(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicFreeAddressWrites.t.sol",
        r#"
import "forge-std/Test.sol";

contract Vault {
    uint256 public total;
    mapping(address => uint256) public bal;

    function set(uint256 x) external {
        total = x;
    }

    function add(uint256 x) external {
        total += x;
        bal[msg.sender] += x;
    }

    receive() external payable {}
}

contract SymbolicFreeAddressWrites is Test {
    Vault vault;

    function setUp() public {
        vault = new Vault();
    }

    function checkWritesStayOnOnePath(address a, address b, uint256 x) public {
        // `vm.store` reverts on a precompile.
        vm.assume(uint160(b) > 0x100);
        vm.deal(a, x);
        vm.store(b, bytes32(uint256(1000)), bytes32(x));
        // A slot hashed from a guarded address needs no decision.
        vm.store(b, keccak256(abi.encode(a)), bytes32(x));
        assert(a.balance == x);
        assert(uint256(vm.load(b, bytes32(uint256(1000)))) == x);
    }

    // State written through a free address still reads back after `vm.isPersistent` takes it.
    function checkNonceReadsBackAfterIsPersistent(address a) public {
        vm.setNonceUnsafe(a, 5);
        vm.isPersistent(a);
        assert(vm.getNonce(a) == 5);
    }

    function checkStorageReadsBackAfterIsPersistent(address a) public {
        // `vm.etch` reverts on a precompile, and the call on the console.
        vm.assume(uint160(a) > 0x100 && a != address(this) && a != address(vm) && a != CONSOLE);
        // Stores 7 at slot 0.
        vm.etch(a, hex"6007600055");
        vm.isPersistent(a);
        (bool ok,) = a.call("");
        assert(ok && uint256(vm.load(a, 0)) == 7);
    }

    // Each test below fails concretely for `a == address(vault)`. The ones that store through
    // `a` rule out the precompiles, where `vm.store` reverts.
    function checkStoreMayTargetSetUpContract(address a) public {
        vm.assume(uint160(a) > 0x100);
        vm.store(a, 0, bytes32(uint256(7)));
        assert(vault.total() != 7);
    }

    function checkLaterDealShowsThrough(address a) public {
        vm.deal(a, 5);
        vm.deal(address(vault), 7);
        assert(a.balance == 5);
    }

    function checkLaterStoreShowsThrough(address a) public {
        vm.assume(uint160(a) > 0x100);
        vm.store(a, 0, bytes32(uint256(1)));
        vault.set(2);
        assert(uint256(vm.load(a, 0)) == 1);
    }

    function checkDealKeepsCode(address a) public {
        vm.deal(a, 1);
        assert(a.code.length == 0);
    }

    function checkStoreKeepsNonce(address a) public {
        vm.assume(uint160(a) > 0x100);
        vm.store(a, bytes32(uint256(9)), bytes32(uint256(1)));
        assert(vm.getNonce(a) == 0);
    }

    // A cheatcode that takes the address as an integer with high bits set still decides it
    // by its low 160 bits.
    function checkDirtyWordKeepsGuard(uint256 x) public {
        vm.assume(x >> 160 != 0);
        address a = address(uint160(x));
        vm.deal(a, 5);
        vm.warp(x);
        vm.deal(address(vault), 7);
        assert(a.balance == 5);
    }

    // A cheatcode call whose input size the path fixes but does not spell out still forks.
    function checkSymbolicSizeSetNonce(address a, uint256 size) public {
        vm.assume(size == 68);
        bytes memory data = abi.encodeWithSelector(vm.setNonceUnsafe.selector, a, uint64(7));
        bool ok;
        assembly {
            ok := call(gas(), 0x7109709ECfa91a80626fF3989D68f67F5b1DD12D, 0, add(data, 0x20), size, 0, 0)
        }
        assert(vm.getNonce(address(vault)) != 7);
    }

    // A cheatcode argument cast from the address decides it, as the address itself does.
    function checkDerivedArgumentDecidesAddress(address a) public {
        vm.deal(a, 1);
        vm.setNonceUnsafe(address(vault), uint64(uint160(a)));
        assert(vm.getNonce(address(vault)) != uint64(uint160(address(vault))));
    }

    function checkPrankAfterDeal(address a) public {
        vm.deal(a, 1);
        vm.prank(a);
        vault.add(1);
        assert(vault.bal(address(vault)) == 0);
    }

    // A prank set before the write decides the address at the call it applies to. For
    // `a == address(vault)` the call sends the value to itself.
    function checkPrankBeforeDeal(address a) public {
        vm.startPrank(a);
        vm.deal(a, 5);
        (bool ok,) = address(vault).call{value: 5}("");
        vm.stopPrank();
        assert(!ok || a != address(vault) || address(vault).balance == 10);
    }

    // A cheatcode call at a symbolic input offset still decides the address.
    function checkSymbolicOffsetPrank(address a, uint8 n) public {
        vm.deal(a, 5);
        assembly {
            mstore(0x40, add(mload(0x40), mul(n, 32)))
        }
        vm.prank(a);
        (bool ok,) = address(vault).call{value: 5}("");
        assert(!ok || a != address(vault) || address(vault).balance == 10);
    }

    // Like Forge, persistence survives a state revert.
    function checkIsPersistentAfterRevertToState(address a) public {
        uint256 id = vm.snapshotState();
        vm.makePersistent(a);
        vm.revertToState(id);
        assert(vm.isPersistent(a));
    }

    // After the revert, another address is persistent only where it was before or names `a`.
    function checkOtherWordIsPersistentAfterRevertToState(address a, address b) public {
        bool persistent = vm.isPersistent(b);
        uint256 id = vm.snapshotState();
        vm.makePersistent(a);
        vm.revertToState(id);
        assert(!vm.isPersistent(b) || persistent || b == a);
    }

    // The address may name a persistent account, such as the sender.
    function checkIsPersistentSeesKnownAccounts(address a) public {
        assert(!vm.isPersistent(a));
    }

    // `vm.isPersistent` only reads the address, so later reads through it still see the
    // account it may name.
    function checkLoadAfterIsPersistent(address a) public {
        vault.set(7);
        vm.isPersistent(a);
        uint256 value = uint256(vm.load(a, 0));
        assert(a != address(vault) || value != 7);
    }

    function checkNonceAfterIsPersistent(address a) public {
        vm.isPersistent(a);
        uint256 nonce = vm.getNonce(a);
        assert(a != address(vault) || nonce != 1);
    }

    function checkCodeAfterIsPersistent(address a) public {
        vm.isPersistent(a);
        bytes1 first;
        assembly {
            extcodecopy(a, 0, 0, 1)
            first := mload(0)
        }
        assert(a != address(vault) || first != 0x60);
    }
}
"#,
    );

    // Forking over the known accounts made the path count grow with each write; only
    // `vm.store` still forks, off a known precompile where it reverts.
    assert_symbolic(cmd.args([
        "test",
        "--symbolic",
        "--symbolic-max-paths",
        "2",
        "--match-test",
        "checkWritesStayOnOnePath",
    ]))
    .success()
    .stdout_eq(str![[r#"
...
Ran 1 test for test/SymbolicFreeAddressWrites.t.sol:SymbolicFreeAddressWrites
[PASS] checkWritesStayOnOnePath(address,address,uint256) ([METRICS])
Suite result: ok. 1 passed; 0 failed; 0 skipped; [ELAPSED]
...
"#]]);

    assert_symbolic(cmd.forge_fuse().args([
        "test",
        "--symbolic",
        "--match-contract",
        "SymbolicFreeAddressWrites",
        "--no-match-test",
        "checkWritesStayOnOnePath",
    ]))
    .failure()
    .stdout_eq(str![[r#"
...
Ran 19 tests for test/SymbolicFreeAddressWrites.t.sol:SymbolicFreeAddressWrites
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] calldata=[..] args=[..]] checkCodeAfterIsPersistent(address) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] calldata=[..] args=[..]] checkDealKeepsCode(address) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] calldata=[..] args=[..]] checkDerivedArgumentDecidesAddress(address) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] calldata=[..] args=[..]] checkDirtyWordKeepsGuard(uint256) ([METRICS])
[PASS] checkIsPersistentAfterRevertToState(address) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] calldata=[..] args=[..]] checkIsPersistentSeesKnownAccounts(address) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] calldata=[..] args=[..]] checkLaterDealShowsThrough(address) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] calldata=[..] args=[..]] checkLaterStoreShowsThrough(address) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] calldata=[..] args=[..]] checkLoadAfterIsPersistent(address) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] calldata=[..] args=[..]] checkNonceAfterIsPersistent(address) ([METRICS])
[PASS] checkNonceReadsBackAfterIsPersistent(address) ([METRICS])
[PASS] checkOtherWordIsPersistentAfterRevertToState(address,address) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] calldata=[..] args=[..]] checkPrankAfterDeal(address) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] calldata=[..] args=[..]] checkPrankBeforeDeal(address) ([METRICS])
[PASS] checkStorageReadsBackAfterIsPersistent(address) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] calldata=[..] args=[..]] checkStoreKeepsNonce(address) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] calldata=[..] args=[..]] checkStoreMayTargetSetUpContract(address) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] calldata=[..] args=[..]] checkSymbolicOffsetPrank(address,uint8) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] calldata=[..] args=[..]] checkSymbolicSizeSetNonce(address,uint256) ([METRICS])
Suite result: FAILED. 4 passed; 15 failed; 0 skipped; [ELAPSED]
...
"#]]);
}

// State that cheatcodes wrote through a free address lands on the account the path later fixes
// the address to.
// A read of an account's empty code or balance does not keep state written through a free address
// from settling onto it, and a read of other state that the written state would change forks on
// whether the address names the account.
#[forgetest_init]
fn symbolic_fixed_address_and_reverted_cheatcode_state(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicFixedAddress.t.sol",
        r#"
import "forge-std/Test.sol";

contract Target {
    function ping() external payable {}

    function peek() external view {}
}

contract Salted {
    constructor(Target target) {
        target.ping();
    }

    function boom() external pure {
        revert();
    }
}

contract Fixer {
    function callFixed(address who) external returns (bool ok) {
        require(who == address(0xB0B));
        (ok,) = address(0xB0B).call("");
    }
}

contract SymbolicFixedAddress is Test {
    Target target;
    Fixer fixer;

    function setUp() public {
        target = new Target();
        fixer = new Fixer();
    }

    // Fails: the pranked sender holds the 5 wei `vm.deal` gave it, so the call succeeds.
    function checkDealtSenderPays(address who) public {
        vm.deal(who, 5);
        vm.prank(who);
        vm.assume(who == address(0xB0B));
        (bool ok,) = address(target).call{value: 3}(abi.encodeCall(Target.ping, ()));
        assert(!ok);
    }

    function checkDealtSenderCannotOverpay(address who) public {
        vm.deal(who, 5);
        vm.prank(who);
        vm.assume(who == address(0xB0B));
        (bool ok,) = address(target).call{value: 6}(abi.encodeCall(Target.ping, ()));
        assert(!ok);
    }

    function checkNonceOnceFixed(address who) public {
        vm.setNonce(who, 5);
        vm.assume(who == address(0xB0B));
        assert(vm.getNonce(address(0xB0B)) != 5);
    }

    function checkPersistentOnceFixed(address who) public {
        vm.makePersistent(who);
        vm.assume(who == address(0xB0B));
        assert(!vm.isPersistent(address(0xB0B)));
    }

    // Fails: a contract created at a symbolic CREATE2 address keeps its code when the salt is
    // fixed, so `boom` reverts.
    function checkSaltedCreate(uint8 salt) public {
        vm.assume(salt == 1);
        Salted salted = new Salted{salt: bytes32(uint256(salt))}(target);
        (bool ok,) = address(salted).call(abi.encodeCall(Salted.boom, ()));
        assert(ok);
    }

    // Code written through the address may run in a caller frame of the call that fixes it.
    function checkEtchedFixedInCall(address who) public {
        vm.assume(uint160(who) > 0x200);
        vm.etch(who, hex"fe");
        assert(fixer.callFixed(who));
    }

    function dealThenFail(address who) external {
        vm.deal(who, 5);
        require(who == address(0xB0B));
        address(0xB0B).call("");
        revert();
    }

    // Fails: the balance survives the revert on the account a call in the failed frame fixed
    // the address to.
    function checkDealtInFailedCall(address who) public {
        try this.dealThenFail(who) {} catch {}
        if (who == address(0xB0B)) assert(who.balance != 5);
    }

    function dealSelfThenFail(address who) external {
        vm.deal(address(this), 7);
        require(who == address(target));
        address(target).call("");
        revert();
    }

    // Fails: settling `who` inside the failed call drops the representative's earlier balance
    // write, which must not hide the `vm.deal` that survives the revert.
    function checkDealSurvivesDroppedWrite(address who) public {
        vm.deal(who, 5);
        try this.dealSelfThenFail(who) {} catch {}
        if (who == address(target)) assert(address(this).balance != 7);
    }

    function restoreThenRevert(address who) external {
        uint256 id = vm.snapshotState();
        vm.deal(who, 5);
        require(vm.revertToState(id));
        require(who == address(0xB0B));
        vm.getNonce(address(0xB0B));
        revert();
    }

    // Fails: the failed call replays the balance dealt before the restore onto the account a
    // later settle fixed the address to.
    function checkDealBeforeRestore(address who) public {
        vm.revokePersistent(who);
        try this.restoreThenRevert(who) {} catch {}
        if (who == address(0xB0B)) assert(who.balance != 5);
    }

    // `vm.deal` reaches 0xB0B, but the earlier `vm.store` through the address did not.
    function checkStoreBeforeAccountKnown(address who) public {
        vm.assume(uint160(who) > 0x200);
        vm.store(who, 0, bytes32(uint256(42)));
        vm.deal(address(0xB0B), 1);
        vm.deal(who, 5);
        vm.assume(who == address(0xB0B));
        assert(uint256(vm.load(address(0xB0B), 0)) != 42);
    }

    // The pranked static call guards the untouched precompiles, which `vm.deal` does not reach.
    function checkPrankThenDeal(address who) public {
        vm.prank(who);
        target.peek();
        vm.deal(who, 5);
        if (who == address(4)) assert(who.balance != 5);
    }
}
"#,
    );

    prj.add_test(
        "SymbolicSettleAfterRead.t.sol",
        r#"
import "forge-std/Test.sol";

contract Child {
    constructor() payable {}
}

contract SymbolicSettleAfterRead is Test {
    // Fails for `who == 0xB0B`: the code read saw no code, which the balance does not change.
    function checkCachedRead(address who) public {
        address recipient = address(0xB0B);
        vm.deal(who, 5);
        require(recipient.code.length == 0);
        if (who == recipient) assert(who.balance != 5);
    }

    // Fails: the balance read saw the 5 wei that 0xB0B holds where `who` names it.
    function checkBalanceRead(address who) public {
        address recipient = address(0xB0B);
        vm.deal(who, 5);
        require(recipient.code.length == 0);
        uint256 seen = recipient.balance;
        if (who == recipient) {
            address(4).staticcall("");
            assert(seen != 5);
        }
    }

    // Fails: so did a reverted read.
    function checkBalanceReadReverted(address who) public {
        address recipient = address(0xB0B);
        vm.deal(who, 5);
        uint256 snapshot = vm.snapshotState();
        uint256 seen = recipient.balance;
        vm.revertToState(snapshot);
        if (who == recipient) {
            address(4).staticcall("");
            assert(seen != 5);
        }
    }

    function readBalanceThenFail() external view {
        uint256 seen = address(0xB0B).balance;
        assembly {
            mstore(0, seen)
            revert(0, 32)
        }
    }

    // Fails: so did a read in a failed frame.
    function checkBalanceReadInFailedCall(address who) public {
        vm.deal(who, 5);
        uint256 seen;
        try this.readBalanceThenFail() {}
        catch (bytes memory err) {
            seen = abi.decode(err, (uint256));
        }
        if (who == address(0xB0B)) {
            address(4).staticcall("");
            assert(seen != 5);
        }
    }

    // The create saw no nonce where `who` names its address, which `vm.setNonce` gave a nonce,
    // so the real create collides without running the reverting initcode and returns no data.
    function checkNonceThenCreate(address who) public {
        vm.setNonce(who, 5);
        address predicted = vm.computeCreateAddress(address(this), vm.getNonce(address(this)));
        uint256 returned;
        assembly {
            // Initcode `revert(0, 32)`.
            mstore(0, shl(216, 0x60206000fd))
            pop(create(0, 0, 5))
            returned := returndatasize()
        }
        if (who == predicted) {
            address(4).staticcall("");
            assert(returned == 32);
        }
    }

    function attempt() external returns (bool ok) {
        vm.prank(address(0xB0B));
        (ok,) = address(0xabc).call{value: 1}("");
    }

    function attemptCreate() external returns (bool ok) {
        vm.prank(address(0xB0B));
        try new Child{value: 1}() {
            ok = true;
        } catch {}
    }

    // Fails: 0xB0B can pay the nested create where `who` names it.
    function checkNestedCreatePay(address who) public {
        vm.deal(who, 5);
        require(address(0xB0B).code.length == 0);
        bool ok = this.attemptCreate();
        if (who == address(0xB0B)) {
            address(4).staticcall("");
            assert(!ok);
        }
    }

    // Fails: 0xB0B can pay the nested call where `who` names it.
    function checkNestedPay(address who) public {
        vm.deal(who, 5);
        require(address(0xB0B).code.length == 0);
        bool ok = this.attempt();
        if (who == address(0xB0B)) {
            address(4).staticcall("");
            assert(!ok);
        }
    }

    // The storage read saw 0 where `who == 0xB0B` holds 42.
    function checkStorageRead(address who) public {
        vm.assume(uint160(who) > 0x200);
        vm.store(who, 0, bytes32(uint256(42)));
        uint256 seen = uint256(vm.load(address(0xB0B), 0));
        if (who == address(0xB0B)) {
            address(4).staticcall("");
            assert(seen != 42);
        }
    }

    // The nonce read saw 0 where `who == 0xB0B` has nonce 5.
    function checkNonceRead(address who) public {
        vm.setNonce(who, 5);
        uint256 seen = vm.getNonce(address(0xB0B));
        if (who == address(0xB0B)) {
            address(4).staticcall("");
            assert(seen != 5);
        }
    }

    // Fails: 0xB0B exists, with 5 wei, where `who` names it.
    function checkCodehashRead(address who) public {
        vm.deal(who, 5);
        bytes32 seen = address(0xB0B).codehash;
        if (who == address(0xB0B)) {
            address(4).staticcall("");
            assert(seen != keccak256(""));
        }
    }

    // A code read made while an etch was in place survives the restore that undid it.
    function checkTemporaryCode(address who) public {
        vm.assume(uint160(who) > 0x200);
        uint256 snap = vm.snapshotState();
        vm.etch(who, hex"00");
        uint256 observed = address(0xB0B).code.length;
        vm.revertToState(snap);
        vm.setNonce(who, 5);
        require(address(0xB0B).code.length == 0);
        if (who == address(0xB0B)) {
            address(4).staticcall("");
            assert(observed == 0);
        }
    }

    // The failed `vm.setNonce` saw nonce 0 where `who == 0xB0B` has nonce 5.
    function checkNonceGuard(address who) public {
        address b = address(0xB0B);
        vm.setNonce(who, 5);
        require(b.code.length == 0);
        uint256 snap = vm.snapshotState();
        (bool ok,) = address(vm).call(abi.encodeCall(vm.setNonce, (b, 1)));
        require(vm.revertToState(snap));
        if (who == b) {
            address(4).staticcall("");
            assert(ok);
        }
    }

    // The create derived its address from nonce 0 where `who == 0xB0B` has nonce 5.
    function checkCreateNonce(address who) public {
        address b = address(0xB0B);
        vm.setNonce(who, 5);
        require(b.code.length == 0);
        uint256 snap = vm.snapshotState();
        vm.prank(b);
        address created = address(new Child());
        require(vm.revertToState(snap));
        if (who == b) {
            address(4).staticcall("");
            assert(created != vm.computeCreateAddress(b, 5));
        }
    }

    // `vm.isPersistent` saw 0xB0B not persistent where `who == 0xB0B` is.
    function checkPersistentRead(address who) public {
        vm.makePersistent(who);
        require(address(0xB0B).code.length == 0);
        bool seen = vm.isPersistent(address(0xB0B));
        if (who == address(0xB0B)) {
            address(4).staticcall("");
            assert(!seen);
        }
    }

    // Fails: temporary code at 0xB0B returned a `SELFBALANCE` of 5 where `who` names it.
    function checkSelfBalanceRead(address who) public {
        vm.deal(who, 5);
        require(address(0xB0B).code.length == 0);
        uint256 snap = vm.snapshotState();
        vm.etch(address(0xB0B), hex"475f5260205ff3");
        (bool ok, bytes memory data) = address(0xB0B).staticcall("");
        require(ok && vm.revertToState(snap));
        if (who == address(0xB0B)) {
            address(4).staticcall("");
            assert(abi.decode(data, (uint256)) != 5);
        }
    }

    // The code read saw no code where `who == 0xB0B` holds the etched code.
    function checkCodeReadAfterEtch(address who) public {
        vm.assume(uint160(who) > 0x200);
        vm.etch(who, hex"00");
        uint256 seen = address(0xB0B).code.length;
        vm.assume(who == address(0xB0B));
        assert(seen == who.code.length);
    }
}
"#,
    );

    prj.add_test(
        "SymbolicRevertKeepsCheatcodes.t.sol",
        r#"
import "forge-std/Test.sol";

contract Token {
    function balanceOf(address) external pure returns (uint256) {
        return 7;
    }
}

contract Boomer {
    function boom() external pure {
        revert("boom");
    }
}

contract ExpectRevertInConstructor is Test {
    constructor() {
        vm.expectRevert();
    }
}

contract SymbolicRevertKeepsCheatcodes is Test {
    event Emitted(uint256 value);

    uint256 constant DEADLINE = 1000;
    Token token;
    Boomer a;
    Boomer b;

    function setUp() public {
        token = new Token();
        a = new Boomer();
        b = new Boomer();
    }

    function warpThenRevert(uint256 t) external {
        vm.warp(t);
        revert("boom");
    }

    function expectEmitThenRevert() external {
        vm.expectEmit();
        emit Emitted(1);
        revert("boom");
    }

    function expectEmitThenSilentCall() external {
        vm.expectEmit();
        emit Emitted(1);
        token.balanceOf(address(this));
    }

    function expectRevertThenReturn() external {
        vm.expectRevert();
    }

    function boom() external pure {
        revert("boom");
    }

    function expectTwoRevertsThenReturn() external {
        vm.expectRevert(uint64(2));
        this.boom();
    }

    function expectReverterThenReturn(address reverter) external {
        vm.expectRevert(reverter);
    }

    function mockThenRevert(address user) external {
        vm.mockCall(
            address(token),
            abi.encodeWithSelector(Token.balanceOf.selector, user),
            abi.encode(uint256(5))
        );
        revert("boom");
    }

    function gasPriceThenRevert(uint256 p) external {
        vm.txGasPrice(p);
        revert("boom");
    }

    function setGasPrice(uint256 p) external {
        vm.txGasPrice(p);
    }

    // Concretely the warp outlives the revert, so any t >= DEADLINE breaks this.
    function checkWarpSurvivesRevertingCall(uint256 t) public {
        try this.warpThenRevert(t) {} catch {}
        assert(block.timestamp < DEADLINE);
    }

    // Concretely the mock outlives the revert, so the mocked value is observed.
    function checkMockSurvivesRevertingCall(address user) public {
        try this.mockThenRevert(user) {} catch {}
        assert(token.balanceOf(user) == 7);
    }

    // Concretely the gas price outlives the revert, so any p >= DEADLINE breaks this.
    function checkGasPriceSurvivesRevertingCall(uint256 p) public {
        try this.gasPriceThenRevert(p) {} catch {}
        assert(tx.gasprice < DEADLINE);
    }

    // Concretely `vm.txGasPrice` rejects a price above uint64.max, so the helper reverts before
    // it changes the price.
    function checkRejectedGasPriceDoesNotSurvive(uint256 p) public {
        vm.assume(p == uint256(type(uint64).max) + 1);
        try this.setGasPrice(p) {} catch {}
        assert(tx.gasprice == p);
    }

    // Forge rejects calldata that holds only the selector as an ABI decoding error, so the range
    // check must not read the argument from memory past the input.
    function checkTruncatedTxGasPriceIsNotRangeChecked() public {
        bytes memory data = abi.encodeCall(vm.txGasPrice, (type(uint256).max));
        address cheatcode = address(vm);
        bool ok;
        assembly {
            ok := call(gas(), cheatcode, 0, add(data, 32), 4, 0, 0)
        }
        assertFalse(ok);
    }

    // Concretely the pending emit expectation outlives the revert and fails the test.
    function checkExpectEmitSurvivesRevertingCall() public {
        try this.expectEmitThenRevert() {} catch {}
    }

    // The nested frame's failed expectation survives its caught revert.
    function checkNestedExpectEmitFailureSurvives() public {
        try this.expectEmitThenSilentCall() {} catch {}
    }

    // Concretely a callee that returns with its own pending expectRevert reverts.
    function checkExpectRevertPendingInCalleeReverts() public {
        this.expectRevertThenReturn();
    }

    // In internal expect-revert mode the callee returns and its expectation stays pending, so
    // the next revert is swallowed and the final assertion fails.
    /// forge-config: default.allow_internal_expect_revert = true
    function checkInternalModeKeepsPendingExpectRevert() public {
        (bool ok,) = address(this).call(abi.encodeCall(this.expectRevertThenReturn, ()));
        if (ok) {
            (bool swallowed,) = address(this).call(abi.encodeCall(this.boom, ()));
            assert(swallowed);
            assert(false);
        }
    }

    // The inherited expectation carries the callee's reverter history, so the earlier revert of
    // `a` does not match an expectation for `a` that `b`'s revert must satisfy.
    /// forge-config: default.allow_internal_expect_revert = true
    function checkInternalModeInheritsReverterTracking() public {
        (bool aOk,) = address(a).call(abi.encodeCall(Boomer.boom, ()));
        assert(!aOk);
        this.expectReverterThenReturn(address(a));
        (bool bOk,) = address(b).call(abi.encodeCall(Boomer.boom, ()));
        if (!bOk) assert(false);
    }

    /// forge-config: default.allow_internal_expect_revert = true
    function checkInternalModeCreateSettlesExpectRevert() public {
        try new ExpectRevertInConstructor() {
            assert(false);
        } catch {}
    }

    // A deeper revert matched one of two expected reverts, so the callee fails with the unmet
    // reason, not the depth one.
    function checkPartiallyMetExpectRevertReason() public {
        (bool ok, bytes memory data) =
            address(this).call(abi.encodeCall(this.expectTwoRevertsThenReturn, ()));
        bytes memory unmet =
            abi.encodeWithSignature("CheatcodeError(string)", "next call did not revert as expected");
        if (ok || keccak256(data) == keccak256(unmet)) {
            assert(false);
        }
    }
}
"#,
    );

    assert_symbolic(cmd.args(symbolic_contract("^(SymbolicFixedAddress|SymbolicSettleAfterRead|SymbolicRevertKeepsCheatcodes)$")))
        .failure()
        .stdout_eq(str![[r#"
...
Ran 11 tests for test/SymbolicFixedAddress.t.sol:SymbolicFixedAddress
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] calldata=[..] args=[..]] checkDealBeforeRestore(address) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] calldata=[..] args=[..]] checkDealSurvivesDroppedWrite(address) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] calldata=[..] args=[..]] checkDealtInFailedCall(address) ([METRICS])
[PASS] checkDealtSenderCannotOverpay(address) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] calldata=[..] args=[..]] checkDealtSenderPays(address) ([METRICS])
[FAIL: incomplete symbolic execution (Stuck): unsupported symbolic execution feature: symbolic address with code fixed below the root frame] checkEtchedFixedInCall(address) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] calldata=[..] args=[..]] checkNonceOnceFixed(address) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] calldata=[..] args=[..]] checkPersistentOnceFixed(address) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] calldata=[..] args=[..]] checkPrankThenDeal(address) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] calldata=[..] args=[..]] checkSaltedCreate(uint8) ([METRICS])
[FAIL: incomplete symbolic execution (Stuck): unsupported symbolic execution feature: symbolic address fixed to an account the run knew only after state was written through the address] checkStoreBeforeAccountKnown(address) ([METRICS])
Suite result: FAILED. 1 passed; 10 failed; 0 skipped; [ELAPSED]

Ran 16 tests for test/SymbolicSettleAfterRead.t.sol:SymbolicSettleAfterRead
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] calldata=[..] args=[..]] checkBalanceRead(address) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] calldata=[..] args=[..]] checkBalanceReadInFailedCall(address) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] calldata=[..] args=[..]] checkBalanceReadReverted(address) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] calldata=[..] args=[..]] checkCachedRead(address) ([METRICS])
[PASS] checkCodeReadAfterEtch(address) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] calldata=[..] args=[..]] checkCodehashRead(address) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] calldata=[..] args=[..]] checkCreateNonce(address) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] calldata=[..] args=[..]] checkNestedCreatePay(address) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] calldata=[..] args=[..]] checkNestedPay(address) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] calldata=[..] args=[..]] checkNonceGuard(address) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] calldata=[..] args=[..]] checkNonceRead(address) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] calldata=[..] args=[..]] checkNonceThenCreate(address) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] calldata=[..] args=[..]] checkPersistentRead(address) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] calldata=[..] args=[..]] checkSelfBalanceRead(address) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] calldata=[..] args=[..]] checkStorageRead(address) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] calldata=[..] args=[..]] checkTemporaryCode(address) ([METRICS])
Suite result: FAILED. 1 passed; 15 failed; 0 skipped; [ELAPSED]

Ran 12 tests for test/SymbolicRevertKeepsCheatcodes.t.sol:SymbolicRevertKeepsCheatcodes
[FAIL: expected an emit, but no logs were emitted afterwards. you might have mismatched events or not enough events were emitted; counterexample: 		[SENDER] [SENDER] calldata=0x3e65ad21 args=[]] checkExpectEmitSurvivesRevertingCall() ([METRICS])
[FAIL: call didn't revert at a lower depth than cheatcode call depth; counterexample: 		[SENDER] [SENDER] calldata=0xea358207 args=[]] checkExpectRevertPendingInCalleeReverts() ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] calldata=0xcd02017c00000000000000000000000000000000000000000000000000000000000003e8 args=[1000]] checkGasPriceSurvivesRevertingCall(uint256) ([METRICS])
[PASS] checkInternalModeCreateSettlesExpectRevert() ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] calldata=0xd07dbb64 args=[]] checkInternalModeInheritsReverterTracking() ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] calldata=0x6807c02f args=[]] checkInternalModeKeepsPendingExpectRevert() ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] calldata=0x9389e44d0000000000000000000000000000000000000000000000000000000000000000 args=[0x0000000000000000000000000000000000000000]] checkMockSurvivesRevertingCall(address) ([METRICS])
[FAIL: expected an emit, but no logs were emitted afterwards. you might have mismatched events or not enough events were emitted; counterexample: 		[SENDER] [SENDER] calldata=0x9a8c6248 args=[]] checkNestedExpectEmitFailureSurvives() ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] calldata=0x507454da args=[]] checkPartiallyMetExpectRevertReason() ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] calldata=0x5a97aeab0000000000000000000000000000000000000000000000010000000000000000 args=[18446744073709551616 [1.844e19]]] checkRejectedGasPriceDoesNotSurvive(uint256) ([METRICS])
[PASS] checkTruncatedTxGasPriceIsNotRangeChecked() ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] calldata=0xe9b7d25400000000000000000000000000000000000000000000000000000000000003e8 args=[1000]] checkWarpSurvivesRevertingCall(uint256) ([METRICS])
Suite result: FAILED. 2 passed; 10 failed; 0 skipped; [ELAPSED]
...
"#]].unordered());
}

// An account the run comes to know after `vm.deal` or a payment through a free address starts from
// the balance written through the address where the address names it.
#[forgetest_init]
fn symbolic_late_accounts_keep_the_balance_of_a_free_address(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicLateBalance.t.sol",
        r#"
import "forge-std/Test.sol";

contract Sink {
    constructor() payable {}

    receive() external payable {}
}

contract Reverter {
    fallback() external payable {
        revert();
    }
}

contract SymbolicLateBalance is Test {
    address constant LATE = address(0xBEEF);

    // Fails: the first read of an account sees the balance dealt through the address.
    function checkFirstRead(address who) public {
        vm.deal(who, 5);
        assert(LATE.balance != 5);
    }

    // Fails: a new contract keeps the balance its address already had.
    function checkDeployment(address who) public {
        vm.deal(who, 5);
        Sink sink = new Sink{value: 1}();
        assert(address(sink).balance != 6);
    }

    // Fails: the payment reaches the account that got a balance of its own since.
    function checkPaymentThroughAddress(address who) public {
        vm.deal(who, 5);
        vm.deal(LATE, 2);
        (bool ok,) = who.call{value: 1}("");
        assert(!ok || LATE.balance != 3);
    }

    // Fails: the call runs the contract deployed since.
    function checkCallThroughAddress(address who) public {
        vm.deal(who, 5);
        Reverter reverter = new Reverter();
        (bool ok,) = who.call("");
        assert(ok || who != address(reverter));
    }

    // Fails: an account that pays itself keeps its balance.
    function checkSelfPayment(address who) public {
        vm.deal(who, 5);
        vm.prank(who);
        (bool ok,) = LATE.call{value: 3}("");
        assert(!ok || LATE.balance != 5);
    }

    // Fails: `other` exists where `who` names the same account.
    function checkCodehashThroughOtherAddress(address who, address other) public {
        vm.deal(who, 5);
        bytes32 hash = other.codehash;
        assert(who != LATE || other != LATE || hash == 0);
    }

    function checkBalances(address who) public {
        vm.deal(who, 5);
        Sink sink = new Sink{value: 1}();
        assert(address(sink).balance == (who == address(sink) ? 6 : 1));
        assert(who != address(sink) || who.balance == 6);
        vm.prank(who);
        (bool ok,) = address(sink).call{value: 3}("");
        assert(ok);
        assert(address(sink).balance == (who == address(sink) ? 6 : 4));
    }

    function dealAndRevert(address who) external {
        vm.deal(who, 7);
        revert();
    }

    // Fails: the balance survives the failed call that dealt it.
    function checkDealInFailedCall(address who) public {
        try this.dealAndRevert(who) {} catch {}
        assert(LATE.balance != 7);
    }

    // Fails: the failed call also sets the balance that `LATE` got of its own since.
    function checkDealInFailedCallAfterOwnBalance(address who) public {
        vm.deal(who, 5);
        vm.deal(LATE, 1);
        try this.dealAndRevert(who) {} catch {}
        if (who == LATE) assert(LATE.balance != 7);
    }

    function checkDealInFailedCallAfterDeployment(address who) public {
        vm.deal(who, 1);
        new Sink();
        try this.dealAndRevert(who) {} catch {}
        assert(who.balance == 7);
    }

    function dealTwiceAndRevert(address who) external {
        vm.deal(who, 7);
        vm.deal(LATE, 1);
        revert();
    }

    // Must not pass: the failed call dealt through the address before it reached `LATE`.
    function checkOwnBalanceInFailedCall(address who) public {
        try this.dealTwiceAndRevert(who) {} catch {}
        if (who == LATE) assert(LATE.balance != 1);
    }

    function checkPaymentFromAddress(address who) public {
        vm.deal(who, 5);
        vm.prank(who);
        (bool ok,) = LATE.call{value: 2}("");
        assert(ok);
        if (who == LATE) assert(who.balance == 5);
    }

    function dealRestoreAndRevert(address who, uint256 snapshot) external {
        vm.deal(who, 7);
        vm.revertToState(snapshot);
        revert();
    }

    // Must not pass: the balance survives, but the snapshot does not know the address.
    function checkDealBeforeRestoreInFailedCall(address who) public {
        uint256 snapshot = vm.snapshotState();
        try this.dealRestoreAndRevert(who, snapshot) {} catch {}
        assert(LATE.balance != 7);
    }

    function restoreDealAndRevert(address who, uint256 snapshot) external {
        vm.revertToState(snapshot);
        vm.deal(who, 7);
        revert();
    }

    // Must not pass: the restored snapshot does not know `other`, which may name the same account.
    function checkDealAfterRestoreInFailedCall(address who, address other) public {
        uint256 snapshot = vm.snapshotState();
        vm.deal(other, 5);
        try this.restoreDealAndRevert(who, snapshot) {} catch {}
        if (who == LATE && other == LATE) assert(other.balance != 7);
    }
}
"#,
    );

    assert_symbolic(cmd.args(symbolic_contract("SymbolicLateBalance"))).failure().stdout_eq(str![[r#"
...
Ran 14 tests for test/SymbolicLateBalance.t.sol:SymbolicLateBalance
[PASS] checkBalances(address) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] calldata=[..] args=[0x5615dEB798BB3E4dFa0139dFa1b3D433Cc23b72f]] checkCallThroughAddress(address) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] calldata=[..] args=[0x000000000000000000000000000000000000bEEF, 0x000000000000000000000000000000000000bEEF]] checkCodehashThroughOtherAddress(address,address) ([METRICS])
[FAIL: incomplete symbolic execution (Stuck): unsupported symbolic execution feature: failed call that restored a snapshot from before a symbolic address was used] checkDealAfterRestoreInFailedCall(address,address) ([METRICS])
[FAIL: incomplete symbolic execution (Stuck): unsupported symbolic execution feature: failed call that restored a snapshot from before a symbolic address was used] checkDealBeforeRestoreInFailedCall(address) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] calldata=[..] args=[0x000000000000000000000000000000000000bEEF]] checkDealInFailedCall(address) ([METRICS])
[PASS] checkDealInFailedCallAfterDeployment(address) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] calldata=[..] args=[0x000000000000000000000000000000000000bEEF]] checkDealInFailedCallAfterOwnBalance(address) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] calldata=[..] args=[0x5615dEB798BB3E4dFa0139dFa1b3D433Cc23b72f]] checkDeployment(address) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] calldata=[..] args=[0x000000000000000000000000000000000000bEEF]] checkFirstRead(address) ([METRICS])
[FAIL: incomplete symbolic execution (Stuck): unsupported symbolic execution feature: failed call with vm.deal through a symbolic address that may name an account it reached later] checkOwnBalanceInFailedCall(address) ([METRICS])
[PASS] checkPaymentFromAddress(address) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] calldata=[..] args=[0x000000000000000000000000000000000000bEEF]] checkPaymentThroughAddress(address) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] calldata=[..] args=[0x000000000000000000000000000000000000bEEF]] checkSelfPayment(address) ([METRICS])
Suite result: FAILED. 3 passed; 11 failed; 0 skipped; [ELAPSED]
...
"#]]);
}

// An account the run comes to know only after a nonce was written through a symbolic address has
// that nonce where the address names it.
#[forgetest_init]
fn symbolic_late_accounts_keep_the_nonce_of_a_free_address(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicLateNonce.t.sol",
        r#"
import "forge-std/Test.sol";

contract Empty {
    function ping() external {}
}

contract SymbolicLateNonce is Test {
    address constant LATE = address(0xBEEF);

    // Fails: an account with a nonce exists.
    function checkCodehash(address who) public {
        vm.setNonce(who, 4);
        assert(LATE.codehash == 0);
    }

    // Fails: `other` exists where `who` names the same account.
    function checkCodehashThroughOtherAddress(address who, address other) public {
        vm.setNonce(who, 4);
        bytes32 hash = other.codehash;
        assert(who != LATE || other != LATE || hash == 0);
    }

    // Fails: a creation at an account with a nonce collides.
    function checkCollision(address who) public {
        vm.setNonce(who, 4);
        try new Empty() {} catch {
            assert(false);
        }
    }

    // Fails: the creator's nonce derives the address.
    function checkCreator(address who) public {
        vm.setNonce(who, 4);
        vm.prank(LATE);
        address created = address(new Empty());
        assert(created != vm.computeCreateAddress(LATE, 4));
    }

    function deploy() external {
        deployCode("SymbolicLateNonce.t.sol:Empty");
    }

    // Fails: like `checkCollision`.
    function checkDeployCodeCollision(address who) public {
        vm.setNonce(who, 4);
        try this.deploy() {} catch {
            assert(false);
        }
    }

    // Fails: like `checkCreator`.
    function checkDeployCodeCreator(address who) public {
        vm.setNonce(who, 4);
        vm.prank(LATE);
        address created = deployCode("SymbolicLateNonce.t.sol:Empty");
        assert(created != vm.computeCreateAddress(LATE, 4));
    }

    // Fails: the first read of an account sees the nonce written through the address.
    function checkGetNonce(address who) public {
        vm.setNonce(who, 4);
        uint64 nonce = vm.getNonce(LATE);
        assert(nonce != 4);
    }

    // Fails: a nonce written to the account shows through the address.
    function checkResetNonce(address who) public {
        vm.setNonce(who, 4);
        vm.resetNonce(LATE);
        assert(vm.getNonce(who) == 4);
    }

    // Fails: `vm.setNonce` cannot lower a nonce.
    function checkSetLowerNonce(address who) public {
        vm.setNonce(who, 4);
        (bool ok,) = address(vm).call(abi.encodeCall(vm.setNonce, (LATE, 1)));
        assert(ok);
    }

    // Each isolated call bumps the nonce of its caller.
    function checkCalls(address who) public {
        Empty target = new Empty();
        vm.prank(who);
        target.ping();
        vm.deal(LATE, 1);
        vm.prank(LATE);
        target.ping();
        assert(vm.getNonce(LATE) == (who == LATE ? 2 : 1));
        assert(who != LATE || LATE.balance == 1);
    }

    // Reading the code of `other` does not make it an account that `who` may name.
    function checkOtherAddress(address who, address other) public {
        vm.assume(other.code.length == 0 && other != who);
        vm.setNonce(who, 4);
        assert(vm.getNonce(other) != 4);
    }

    function setRestoreAndRevert(address who, uint256 snapshot) external {
        vm.setNonce(who, 4);
        vm.revertToState(snapshot);
        revert();
    }

    // Must not pass: the nonce survives, but the snapshot does not know the address.
    function checkRestoreInFailedCall(address who) public {
        uint256 snapshot = vm.snapshotState();
        try this.setRestoreAndRevert(who, snapshot) {} catch {}
        assert(vm.getNonce(LATE) != 4);
    }
}
"#,
    );

    assert_symbolic(cmd.args(symbolic_contract("SymbolicLateNonce"))).failure().stdout_eq(str![[r#"
...
Ran 12 tests for test/SymbolicLateNonce.t.sol:SymbolicLateNonce
[PASS] checkCalls(address) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] calldata=[..] args=[0x000000000000000000000000000000000000bEEF]] checkCodehash(address) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] calldata=[..] args=[0x000000000000000000000000000000000000bEEF, 0x000000000000000000000000000000000000bEEF]] checkCodehashThroughOtherAddress(address,address) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] calldata=[..] args=[0x5615dEB798BB3E4dFa0139dFa1b3D433Cc23b72f]] checkCollision(address) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] calldata=[..] args=[0x000000000000000000000000000000000000bEEF]] checkCreator(address) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] calldata=[..] args=[0x2e234DAe75C793f67A35089C9d99245E1C58470b]] checkDeployCodeCollision(address) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] calldata=[..] args=[0x000000000000000000000000000000000000bEEF]] checkDeployCodeCreator(address) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] calldata=[..] args=[0x000000000000000000000000000000000000bEEF]] checkGetNonce(address) ([METRICS])
[PASS] checkOtherAddress(address,address) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] calldata=[..] args=[0x000000000000000000000000000000000000bEEF]] checkResetNonce(address) ([METRICS])
[FAIL: incomplete symbolic execution (Stuck): unsupported symbolic execution feature: failed call that restored a snapshot from before a symbolic address was used] checkRestoreInFailedCall(address) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] calldata=[..] args=[0x000000000000000000000000000000000000bEEF]] checkSetLowerNonce(address) ([METRICS])
Suite result: FAILED. 2 passed; 10 failed; 0 skipped; [ELAPSED]
...
"#]]);
}

// Code and storage written through a symbolic address show on an account the run comes to know
// only later where the address names it.
#[forgetest_init]
fn symbolic_late_accounts_keep_the_code_and_storage_of_a_free_address(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicLateCode.t.sol",
        r#"
import "forge-std/Test.sol";

contract Slot {
    uint256 public value;
}

contract SymbolicLateCode is Test {
    address constant LATE = address(0xBEEF);

    // Fails: `LATE` has the code.
    function checkCodeSize(address who) public {
        vm.assume(uint160(who) > 0x100);
        vm.etch(who, hex"00");
        assert(LATE.code.length == 0);
    }

    // Fails: `LATE` has the code.
    function checkCodeCopy(address who) public {
        vm.assume(uint160(who) > 0x100);
        vm.etch(who, hex"11");
        bytes32 code;
        address late = LATE;
        assembly {
            extcodecopy(late, 0, 0, 32)
            code := mload(0)
        }
        assert(code == 0);
    }

    // Fails: the call runs the code, which returns a word.
    function checkCall(address who) public {
        vm.assume(uint160(who) > 0x100);
        vm.etch(who, hex"60206000f3");
        (, bytes memory data) = LATE.call("");
        assert(data.length == 0);
    }

    // Fails: a creation at an account with code collides.
    function checkCollision(address who) public {
        vm.assume(uint160(who) > 0x100);
        vm.etch(who, hex"00");
        try new Slot() {} catch {
            assert(false);
        }
    }

    // Fails: a creation in the transaction that wrote the slot keeps it.
    /// forge-config: default.isolate = false
    function checkCreationKeepsSlot(address who) public {
        vm.assume(uint160(who) > 0x100);
        vm.store(who, 0, bytes32(uint256(7)));
        Slot slot = new Slot();
        assert(slot.value() == 0);
    }

    // An isolated creation starts a transaction of its own, which clears the slot.
    function checkIsolatedCreation(address who) public {
        vm.assume(uint160(who) > 0x100);
        vm.store(who, 0, bytes32(uint256(7)));
        Slot slot = new Slot();
        assert(slot.value() == 0);
    }

    function checkLoad(address who) public {
        vm.assume(uint160(who) > 0x100);
        vm.store(who, 0, bytes32(uint256(7)));
        assert((vm.load(LATE, 0) == 0) == (who != LATE));
    }

    // Fails: `LATE` is persistent where `who` names it.
    function checkPersistent(address who) public {
        vm.makePersistent(who);
        assert(!vm.isPersistent(LATE));
    }
}
"#,
    );

    assert_symbolic(cmd.args(symbolic_contract("SymbolicLateCode"))).failure().stdout_eq(str![[r#"
...
Ran 8 tests for test/SymbolicLateCode.t.sol:SymbolicLateCode
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] calldata=[..] args=[0x000000000000000000000000000000000000bEEF]] checkCall(address) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] calldata=[..] args=[0x000000000000000000000000000000000000bEEF]] checkCodeCopy(address) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] calldata=[..] args=[0x000000000000000000000000000000000000bEEF]] checkCodeSize(address) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] calldata=[..] args=[0x5615dEB798BB3E4dFa0139dFa1b3D433Cc23b72f]] checkCollision(address) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] calldata=[..] args=[0x5615dEB798BB3E4dFa0139dFa1b3D433Cc23b72f]] checkCreationKeepsSlot(address) ([METRICS])
[PASS] checkIsolatedCreation(address) ([METRICS])
[PASS] checkLoad(address) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] calldata=[..] args=[0x000000000000000000000000000000000000bEEF]] checkPersistent(address) ([METRICS])
Suite result: FAILED. 2 passed; 6 failed; 0 skipped; [ELAPSED]
...
"#]]);
}

// A symbolic address that already has state of its own still shows the code and storage of an
// account that the run comes to know only later where it names that account.
#[forgetest_init]
fn symbolic_free_address_with_state_reads_late_accounts(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicLateRead.t.sol",
        r#"
import "forge-std/Test.sol";

contract Bank {
    mapping(address => uint256) public balanceOf;
}

contract Runner {
    uint256 public value = 7;
}

contract SymbolicLateRead is Test {
    address constant LATE = address(0xBEEF);
    Bank bank = new Bank();

    // Fails: the user may be the contract deployed after the call.
    function checkCodeOfUser(address user) public {
        vm.deal(user, 5);
        vm.prank(user);
        bank.balanceOf(user);
        address runner = address(new Runner());
        uint256 size = user.code.length;
        assert(user != runner || size == 0);
    }

    // Fails: `who` may be `LATE`.
    function checkCodeSize(address who) public {
        vm.setNonceUnsafe(who, 4);
        vm.etch(LATE, hex"00");
        uint256 size = who.code.length;
        assert(who != LATE || size == 0);
    }

    // Fails: `who` may be `LATE`.
    function checkCodeCopy(address who) public {
        vm.setNonceUnsafe(who, 4);
        vm.etch(LATE, hex"11");
        bytes32 code;
        assembly {
            extcodecopy(who, 0, 0, 32)
            code := mload(0)
        }
        assert(who != LATE || code == 0);
    }

    // Must not pass: both addresses may be `LATE`.
    function checkCodeThroughOtherAddress(address who, address other) public {
        vm.assume(uint160(who) > 0x100);
        vm.etch(who, hex"00");
        vm.deal(LATE, 1);
        uint256 size = other.code.length;
        assert(who != LATE || other != LATE || size == 0);
    }

    // Fails: `who` may be `LATE`.
    function checkLoad(address who) public {
        vm.setNonceUnsafe(who, 4);
        vm.store(LATE, 0, bytes32(uint256(7)));
        bytes32 value = vm.load(who, 0);
        assert(who != LATE || value == 0);
    }

    function checkLoadShowsOnlyTheNamedAccount(address who) public {
        vm.assume(who.code.length == 0);
        vm.setNonceUnsafe(who, 4);
        vm.store(LATE, 0, bytes32(uint256(7)));
        assert((vm.load(who, 0) == 0) == (who != LATE));
    }

    // Must not pass: both addresses may be `LATE`.
    function checkLoadThroughOtherAddress(address who, address other) public {
        vm.assume(uint160(who) > 0x100);
        vm.store(who, 0, bytes32(uint256(7)));
        vm.deal(LATE, 1);
        bytes32 value = vm.load(other, 0);
        assert(who != LATE || other != LATE || value == 0);
    }
}
"#,
    );

    assert_symbolic(cmd.args(symbolic_contract("SymbolicLateRead"))).failure().stdout_eq(str![[r#"
...
Ran 7 tests for test/SymbolicLateRead.t.sol:SymbolicLateRead
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] calldata=[..] args=[0x000000000000000000000000000000000000bEEF]] checkCodeCopy(address) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] calldata=[..] args=[0x2e234DAe75C793f67A35089C9d99245E1C58470b]] checkCodeOfUser(address) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] calldata=[..] args=[0x000000000000000000000000000000000000bEEF]] checkCodeSize(address) ([METRICS])
[FAIL: incomplete symbolic execution (Stuck): unsupported symbolic execution feature: symbolic address fixed to an account the run knew only after state was written through the address] checkCodeThroughOtherAddress(address,address) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] calldata=[..] args=[0x000000000000000000000000000000000000bEEF]] checkLoad(address) ([METRICS])
[PASS] checkLoadShowsOnlyTheNamedAccount(address) ([METRICS])
[FAIL: incomplete symbolic execution (Stuck): unsupported symbolic execution feature: symbolic address fixed to an account the run knew only after state was written through the address] checkLoadThroughOtherAddress(address,address) ([METRICS])
...
"#]]);
}

// A symbolic address reads storage that became arbitrary after it got state of its own.
#[forgetest_init]
fn symbolic_free_address_reads_arbitrary_storage(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicArbitraryLateStorage.t.sol",
        r#"
import "forge-std/Test.sol";

interface Svm {
    function enableSymbolicStorage(address) external;
}

contract SymbolicArbitraryLateStorage is Test {
    Svm constant svm = Svm(0xF3993A62377BCd56AE39D773740A5390411E8BC9);
    address constant LATE = address(0xBEEF);

    // Fails: `who` may be `LATE`, whose storage is arbitrary.
    function checkArbitraryStorage(address who) public {
        vm.setNonceUnsafe(who, 4);
        vm.setArbitraryStorage(LATE);
        bytes32 value = vm.load(who, 0);
        assert(who != LATE || value == 0);
    }

    // Fails: both addresses may be the same.
    function checkArbitraryStorageThroughOtherAddress(address who, address other) public {
        vm.assume(uint160(who) > 0xffff);
        svm.enableSymbolicStorage(who);
        bytes32 value = vm.load(other, 0);
        assert(who != other || value == 0);
    }
}
"#,
    );

    assert_symbolic(cmd.args(symbolic_contract("SymbolicArbitraryLateStorage"))).failure().stdout_eq(str![[r#"
...
Ran 2 tests for test/SymbolicArbitraryLateStorage.t.sol:SymbolicArbitraryLateStorage
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] calldata=[..] args=[0x000000000000000000000000000000000000bEEF]] checkArbitraryStorage(address) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] calldata=[..] args=[0x0000F90827F1C53a10cb7A02335B175320002935, 0x0000F90827F1C53a10cb7A02335B175320002935]] checkArbitraryStorageThroughOtherAddress(address,address) ([METRICS])
...
"#]]);
}

// The `svm` helper for symbolic storage takes a symbolic address for each account that it may name,
// so what the account already has stays visible through it.
#[forgetest_init]
fn symbolic_storage_helper_keeps_known_accounts(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicStorageOfKnownAccount.t.sol",
        r#"
import "forge-std/Test.sol";

interface Svm {
    function enableSymbolicStorage(address) external;
}

contract Item {}

contract SymbolicStorageOfKnownAccount is Test {
    Svm constant svm = Svm(0xF3993A62377BCd56AE39D773740A5390411E8BC9);
    address constant USER = address(0xBEEF01);

    function setUp() public {
        vm.deal(USER, 5);
    }

    // Both fail for `USER`: symbolic storage says nothing about the rest of the account.
    function checkBalanceWithSymbolicStorage(address who) public {
        vm.assume(uint160(who) > 0xffff);
        svm.enableSymbolicStorage(who);
        assert(who.balance != 5);
    }

    function checkCodeHashWithSymbolicStorage(address who) public {
        vm.assume(uint160(who) > 0xffff);
        svm.enableSymbolicStorage(who);
        bytes32 hash = who.codehash;
        assert(who != USER || hash == 0);
    }

    // Holds: no call changes the code, also where an address names the `svm` helper.
    function checkCodeAfterCalls(address who, address other) public {
        vm.assume(uint160(who) > 0xffff && uint160(other) > 0xffff);
        vm.assume(other != address(vm) && other != address(this));
        vm.etch(other, hex"00");
        (bool success,) = who.call("");
        (success,) = other.call("");
        assert(other.code.length == 1);
    }

    // Fails for the label whose hash is the address of the helper.
    function checkCallAfterCodeAtHash(bytes14 label) public {
        vm.etch(address(uint160(uint256(keccak256(abi.encodePacked(label))))), hex"fe");
        (bool success,) = address(uint160(uint256(keccak256("svm cheat code")))).call("");
        assert(success);
    }

    // Holds: a contract is only at the address of its own salt.
    function checkCreationBesideCode(bytes32 salt, bytes32 other) public {
        vm.assume(salt != other);
        bytes memory code = type(Item).creationCode;
        vm.etch(vm.computeCreate2Address(other, keccak256(code), address(this)), hex"00");
        address item;
        assembly {
            item := create2(0, add(code, 32), mload(code), salt)
        }
        assert(item != address(0));
    }
}
"#,
    );

    assert_symbolic(cmd.args(symbolic_contract("SymbolicStorageOfKnownAccount")))
        .failure()
        .stdout_eq(str![[r#"
...
Ran 5 tests for test/SymbolicStorageOfKnownAccount.t.sol:SymbolicStorageOfKnownAccount
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] calldata=[..] args=[0x0000000000000000000000000000000000Beef01]] checkBalanceWithSymbolicStorage(address) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] calldata=[..] args=[0x73766d20636865617420636f6465]] checkCallAfterCodeAtHash(bytes14) ([METRICS])
[PASS] checkCodeAfterCalls(address,address) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] calldata=[..] args=[0x0000000000000000000000000000000000Beef01]] checkCodeHashWithSymbolicStorage(address) ([METRICS])
[PASS] checkCreationBesideCode(bytes32,bytes32) ([METRICS])
Suite result: FAILED. 2 passed; 3 failed; 0 skipped; [ELAPSED]
...
"#]]);
}

// A delegation or a mock runs the code of another account, which a symbolic address may hold.
#[forgetest_init]
fn symbolic_code_of_late_account_for_other_target_is_incomplete(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicLateDelegate.t.sol",
        r#"
import "forge-std/Test.sol";

contract Bank {
    mapping(address => uint256) public balanceOf;
}

contract SymbolicLateDelegate is Test {
    address constant LATE = address(0xBEEF);
    address constant OTHER = address(0xCAFE);
    Bank bank = new Bank();

    // Must not pass: `OTHER` delegates to `LATE`, which has the code where `who` is `LATE`.
    function checkDelegatedCode(address who) public {
        vm.assume(uint160(who) > 0x100);
        vm.etch(who, hex"60206000f3");
        vm.etch(OTHER, abi.encodePacked(hex"ef0100", LATE));
        (, bytes memory data) = OTHER.call("");
        assert(data.length == 0);
    }

    // Must not pass: the mock runs the code of `LATE`, which `who` may name.
    function checkMockedCode(address who) public {
        vm.assume(uint160(who) > 0x100);
        vm.etch(who, hex"60206000f3");
        vm.mockFunction(address(bank), LATE, abi.encodeCall(bank.balanceOf, (who)));
        (, bytes memory data) = address(bank).call(abi.encodeCall(bank.balanceOf, (who)));
        assert(data.length == 0 || who != LATE);
    }
}
"#,
    );

    assert_symbolic(cmd.args(symbolic_contract("SymbolicLateDelegate"))).failure().stdout_eq(str![[r#"
...
Ran 2 tests for test/SymbolicLateDelegate.t.sol:SymbolicLateDelegate
[FAIL: incomplete symbolic execution (Stuck): unsupported symbolic execution feature: EIP-7702 delegation to an account whose code a symbolic address may hold] checkDelegatedCode(address) ([METRICS])
[FAIL: incomplete symbolic execution (Stuck): unsupported symbolic execution feature: vm.mockFunction target whose code a symbolic address may hold] checkMockedCode(address) ([METRICS])
...
"#]]);
}

// `vm.deal` for a contract created with a symbolic salt does not hide its code from an account that
// the run read before.
#[forgetest_init]
fn symbolic_salted_contract_keeps_its_code_after_deal(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicSaltedDeal.t.sol",
        r#"
import "forge-std/Test.sol";

contract Runner {
    uint256 public value = 7;
}

contract SymbolicSaltedDeal is Test {
    address salted;

    function setUp() public {
        salted = vm.computeCreate2Address(
            bytes32(uint256(2)), keccak256(type(Runner).creationCode), address(this)
        );
        require(salted.balance == 0);
    }

    // Fails for `salt == 2`: the contract is at `salted`, an account that `setUp` read.
    function checkSaltedCodeAfterDeal(uint8 salt) public {
        address created = address(new Runner{salt: bytes32(uint256(salt))}());
        vm.deal(created, 5);
        if (salt == 2) assert(created.code.length == 0);
    }
}
"#,
    );

    assert_symbolic(cmd.args(symbolic_contract("SymbolicSaltedDeal"))).failure().stdout_eq(str![[r#"
...
Ran 1 test for test/SymbolicSaltedDeal.t.sol:SymbolicSaltedDeal
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] calldata=[..] args=[2]] checkSaltedCodeAfterDeal(uint8) ([METRICS])
...
"#]]);
}

// A symbolic address may name the beneficiary of its own `SELFDESTRUCT`.
#[forgetest_init]
fn symbolic_selfdestruct_to_itself_keeps_balance(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicSelfdestructToItself.t.sol",
        r#"
import "forge-std/Test.sol";

contract Killable {
    function die(address payable to) external {
        selfdestruct(to);
    }
}

contract SymbolicSelfdestructToItself is Test {
    address constant LATE = address(0xBEEF);

    // Fails: a contract that names itself as beneficiary keeps its balance.
    function checkSelfdestructToItself(address who) public {
        vm.assume(uint160(who) > 0x100 && who.code.length == 0);
        vm.etch(who, type(Killable).runtimeCode);
        vm.deal(who, 5);
        Killable(who).die(payable(LATE));
        uint256 balance = LATE.balance;
        assert(who != LATE || balance != 5);
    }
}

contract SymbolicSelfdestructToItselfLogs is Test {
    address constant LATE = address(0xBEEF);

    // Must not pass: a contract that names itself as beneficiary logs no transfer.
    function checkSelfdestructToItselfLogs(address who) public {
        vm.assume(uint160(who) > 0x100 && who.code.length == 0);
        vm.etch(who, type(Killable).runtimeCode);
        vm.deal(who, 5);
        vm.recordLogs();
        Killable(who).die(payable(LATE));
        assert(vm.getRecordedLogs().length == 1);
    }
}
"#,
    );

    assert_symbolic(cmd.args(symbolic_contract("^SymbolicSelfdestructToItself$"))).failure().stdout_eq(str![[r#"
...
Ran 1 test for test/SymbolicSelfdestructToItself.t.sol:SymbolicSelfdestructToItself
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] calldata=[..] args=[0x000000000000000000000000000000000000bEEF]] checkSelfdestructToItself(address) ([METRICS])
...
"#]]);
    // Transfers are logged from Amsterdam on.
    assert_symbolic(
        cmd.forge_fuse()
            .args(symbolic_contract("SymbolicSelfdestructToItselfLogs"))
            .args(["--hardfork", "amsterdam"]),
    )
    .failure()
    .stdout_eq(str![[r#"
...
Ran 1 test for test/SymbolicSelfdestructToItself.t.sol:SymbolicSelfdestructToItselfLogs
[FAIL: incomplete symbolic execution (Stuck): unsupported symbolic execution feature: symbolic address with code fixed below the root frame] checkSelfdestructToItselfLogs(address) ([METRICS])
...
"#]]);
}

// A balance and a nonce that a failed call sets through a symbolic address survive the revert.
#[forgetest_init]
fn symbolic_failed_call_keeps_writes_through_free_address(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicWritesInFailedCall.t.sol",
        r#"
import "forge-std/Test.sol";

contract SymbolicWritesInFailedCall is Test {
    address constant LATE = address(0xBEEF);

    function lowerNonceAndRevert(address who) external {
        LATE.call("");
        vm.setNonceUnsafe(who, 5);
        revert();
    }

    // Fails: the nonce that the failed call sets once it fixed the address survives the revert.
    function checkNonceInFixingCall(address who) public {
        vm.setNonceUnsafe(who, 10);
        try this.lowerNonceAndRevert(who) {} catch {}
        assert(who != LATE || vm.getNonce(who) == 10);
    }

    function writeAndFail(address who) external {
        vm.deal(who, 7);
        vm.setNonceUnsafe(who, 4);
        require(who != LATE);
    }

    // Fails: what the failed call wrote through the address survives the revert, also where only
    // its last comparison fixes the address.
    function checkWritesInFailedCall(address who) public {
        try this.writeAndFail(who) {} catch {}
        assert(vm.getNonce(LATE) != 4 || LATE.balance != 7);
    }

    function requireOther(address who) external pure {
        require(who != LATE);
    }

    function catchLate(address who) external {
        try this.requireOther(who) {} catch {}
    }

    // Holds: a failed call that only compares the address writes nothing.
    function checkComparedInFailedCall(address who) public {
        vm.deal(who, 5);
        vm.deal(LATE, 9);
        this.catchLate(who);
        assert(LATE.balance == 9);
    }
}
"#,
    );

    assert_symbolic(cmd.args(symbolic_contract("SymbolicWritesInFailedCall"))).failure().stdout_eq(str![[r#"
...
Ran 3 tests for test/SymbolicWritesInFailedCall.t.sol:SymbolicWritesInFailedCall
[PASS] checkComparedInFailedCall(address) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] calldata=[..] args=[0x000000000000000000000000000000000000bEEF]] checkNonceInFixingCall(address) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] calldata=[..] args=[0x000000000000000000000000000000000000bEEF]] checkWritesInFailedCall(address) ([METRICS])
...
"#]]);
}

// Like Forge, stacked `vm.expectEmit` calls queue: the logs must come in the declared order.
#[forgetest_init]
fn symbolic_vm_call_and_emit_expectations(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicExpectCallRedirect.t.sol",
        r#"
import "forge-std/Test.sol";

contract Target {
    function ping() external pure returns (uint256) {
        return 1;
    }
}

contract Redirect {
    function ping() external pure returns (uint256) {
        return 2;
    }
}

contract SymbolicExpectCallRedirect is Test {
    Target target;
    Redirect redirect;

    function setUp() public {
        target = new Target();
        redirect = new Redirect();
    }

    // The redirected call runs `redirect`'s code, so an expectation on `target` is never met.
    function checkExpectCallOnRedirectedSource() public {
        vm.mockFunction(address(target), address(redirect), abi.encodeWithSelector(Target.ping.selector));
        vm.expectCall(address(target), abi.encodeWithSelector(Target.ping.selector));
        target.ping();
    }

    function checkExpectCallOnRedirectTarget() public {
        vm.mockFunction(address(target), address(redirect), abi.encodeWithSelector(Target.ping.selector));
        vm.expectCall(address(redirect), abi.encodeWithSelector(Target.ping.selector));
        assertEq(target.ping(), 2);
    }
}
"#,
    );

    prj.add_test(
        "SymbolicCallDataCheatcodes.t.sol",
        r#"
import "forge-std/Test.sol";

interface ISymbolicDataTarget {
    function value(uint256 input) external returns (uint256);
}

contract SymbolicDataTarget {
    function value(uint256 input) external pure returns (uint256) {
        return input;
    }
}

contract SymbolicFunctionMockTarget {
    function value(uint256 input) external pure returns (uint256) {
        return input + 10;
    }
}

contract SymbolicCallDataCheatcodes is Test {
    SymbolicDataTarget target;
    SymbolicFunctionMockTarget functionTarget;

    function setUp() public {
        target = new SymbolicDataTarget();
        functionTarget = new SymbolicFunctionMockTarget();
    }

    function checkExpectCallAcceptsSymbolicData(uint256 input) public {
        vm.expectCall(
            address(target),
            abi.encodeWithSelector(SymbolicDataTarget.value.selector, input)
        );

        assertEq(target.value(input), input);
    }

    function checkMockCallAcceptsSymbolicDataAndReturn(uint256 input) public {
        address mocked = address(0xDADA);

        vm.mockCall(
            mocked,
            abi.encodeWithSelector(ISymbolicDataTarget.value.selector, input),
            abi.encode(input + 1)
        );

        assertEq(ISymbolicDataTarget(mocked).value(input), input + 1);
    }

    function checkMockCallsEmptyQueueRunsRealCode(uint256 input) public {
        vm.mockCalls(
            address(target),
            abi.encodeWithSelector(SymbolicDataTarget.value.selector, input),
            new bytes[](0)
        );

        assertEq(target.value(input), input);
    }

    function checkMockCallsEmptyQueueBeatsBroaderMock() public {
        vm.mockCall(
            address(target),
            abi.encodeWithSelector(SymbolicDataTarget.value.selector),
            abi.encode(uint256(5))
        );
        vm.mockCalls(
            address(target),
            abi.encodeWithSelector(SymbolicDataTarget.value.selector, uint256(7)),
            new bytes[](0)
        );

        // The specific mock wins and its empty queue runs the real code, not the broader mock.
        assertEq(target.value(7), 5);
    }

    function checkMockCallAcceptsSymbolicBytes4Selector(bytes4 selector) public {
        vm.assume(selector == ISymbolicDataTarget.value.selector);
        address mocked = address(0xFACE);

        vm.mockCall(mocked, selector, abi.encode(uint256(99)));

        assertEq(ISymbolicDataTarget(mocked).value(1), 99);
    }

    function checkMockFunctionAcceptsSymbolicData(uint256 input) public {
        address mocked = address(0xF00D);

        vm.mockFunction(
            mocked,
            address(functionTarget),
            abi.encodeWithSelector(ISymbolicDataTarget.value.selector, input)
        );

        assertEq(ISymbolicDataTarget(mocked).value(input), input + 10);
    }

    function checkMockFunctionAcceptsSymbolicCallee(address mocked, uint256 input) public {
        address actual = address(0xF00D);
        vm.assume(mocked == actual);

        vm.mockFunction(
            mocked,
            address(functionTarget),
            abi.encodeWithSelector(ISymbolicDataTarget.value.selector, input)
        );

        assertEq(ISymbolicDataTarget(actual).value(input), input + 10);
    }

    // Registering a function mock again makes it the latest, as in Forge.
    function checkMockFunctionRegisteredAgain(uint256 input) public {
        address mocked = address(0xF00D);
        bytes memory data = abi.encodeWithSelector(ISymbolicDataTarget.value.selector, input);
        bytes memory five = abi.encodeWithSelector(ISymbolicDataTarget.value.selector, uint256(5));

        vm.mockFunction(mocked, address(target), data);
        vm.mockFunction(mocked, address(functionTarget), five);
        vm.mockFunction(mocked, address(target), data);

        assertEq(ISymbolicDataTarget(mocked).value(5), input == 5 ? 5 : 15);
    }
}
"#,
    );

    prj.add_test(
        "SymbolicCallDataMismatch.t.sol",
        r#"
import "forge-std/Test.sol";

interface ISymbolicCallDataMismatchTarget {
    function value(uint256 input) external returns (uint256);
}

contract SymbolicCallDataMismatchTarget {
    function value(uint256 input) external pure returns (uint256) {
        return input;
    }
}

contract SymbolicFunctionMockMismatchTarget {
    function value(uint256 input) external pure returns (uint256) {
        return input + 10;
    }
}

contract SymbolicCallDataMismatch is Test {
    SymbolicCallDataMismatchTarget target;
    SymbolicFunctionMockMismatchTarget functionTarget;

    function setUp() public {
        target = new SymbolicCallDataMismatchTarget();
        functionTarget = new SymbolicFunctionMockMismatchTarget();
    }

    function checkExpectCallSymbolicDataFindsMismatch(uint256 expected, uint256 actual) public {
        vm.expectCall(
            address(target),
            abi.encodeWithSelector(SymbolicCallDataMismatchTarget.value.selector, expected)
        );

        target.value(actual);
    }

    function checkMockCallSymbolicDataFindsMismatch(uint256 expected, uint256 actual) public {
        address mocked = address(0xDADA);

        vm.mockCall(
            mocked,
            abi.encodeWithSelector(ISymbolicCallDataMismatchTarget.value.selector, expected),
            abi.encode(uint256(99))
        );

        (bool ok, bytes memory data) =
            mocked.call(abi.encodeWithSelector(ISymbolicCallDataMismatchTarget.value.selector, actual));
        assertTrue(ok);
        assertEq(data.length, 32);
        assertEq(abi.decode(data, (uint256)), 99);
    }

    function checkMockFunctionSymbolicDataFindsMismatch(uint256 expected, uint256 actual) public {
        address mocked = address(0xF00D);

        vm.mockFunction(
            mocked,
            address(functionTarget),
            abi.encodeWithSelector(ISymbolicCallDataMismatchTarget.value.selector, expected)
        );

        (bool ok, bytes memory data) =
            mocked.call(abi.encodeWithSelector(ISymbolicCallDataMismatchTarget.value.selector, actual));
        assertTrue(ok);
        assertEq(data.length, 32);
        assertEq(abi.decode(data, (uint256)), actual + 10);
    }

    function checkMockFunctionSymbolicCalleeFindsMismatch(address mocked) public {
        address actual = address(0xF00D);

        vm.mockFunction(
            mocked,
            address(functionTarget),
            abi.encodeWithSelector(ISymbolicCallDataMismatchTarget.value.selector, uint256(1))
        );

        (bool ok, bytes memory data) =
            actual.call(abi.encodeWithSelector(ISymbolicCallDataMismatchTarget.value.selector, uint256(1)));
        assertTrue(ok);
        assertEq(data.length, 32);
        assertEq(abi.decode(data, (uint256)), uint256(11));
    }
}
"#,
    );

    prj.add_test(
        "SymbolicCallInputSize.t.sol",
        r#"
import "forge-std/Test.sol";

contract InputSizeAnswer {
    uint256 immutable answer;

    constructor(uint256 answer_) {
        answer = answer_;
    }

    fallback(bytes calldata) external returns (bytes memory) {
        return abi.encode(answer);
    }
}

// The inputs and the registered data are all zeros, so only their sizes decide a match.
contract SymbolicCallInputSize is Test {
    address target;
    address other;

    function setUp() public {
        target = address(new InputSizeAnswer(1));
        other = address(new InputSizeAnswer(1));
    }

    function callZeros(address callee, uint256 size) internal returns (uint256) {
        vm.assume(size <= 40);
        bytes memory input = new bytes(40);
        assembly {
            mstore(input, size)
        }
        (, bytes memory answer) = callee.call(input);
        return abi.decode(answer, (uint256));
    }

    function checkExpectCallComparesInputSize(uint256 size) public {
        vm.expectCall(target, new bytes(36));
        callZeros(target, size);
    }

    function checkMockCallComparesInputSize(address callee, uint256 size) public {
        vm.assume(callee == target || callee == other);
        vm.mockCall(target, new bytes(36), abi.encode(2));
        assertEq(callZeros(callee, size), callee == target && size >= 36 ? 2 : 1);
    }

    function checkMockFunctionComparesInputSize(uint256 size) public {
        vm.mockFunction(target, address(new InputSizeAnswer(2)), new bytes(36));
        vm.mockFunction(target, address(new InputSizeAnswer(3)), new bytes(4));
        assertEq(callZeros(target, size), size == 36 ? 2 : size >= 4 ? 3 : 1);
    }
}
"#,
    );

    prj.add_test(
        "SymbolicExpectEmit.t.sol",
        r#"
import "forge-std/Test.sol";

contract SymbolicEmitter {
    event Seen(address indexed who, uint256 indexed id, uint256 value);
    event Other(uint256 value);

    function fire(address who, uint256 id, uint256 value) external {
        emit Seen(who, id, value);
    }

    function fireTwice(address who, uint256 id, uint256 value) external {
        emit Seen(who, id, value);
        emit Seen(who, id, value);
    }

    // Emits `Seen(0xB0B, 7, 9)` with a data size of `size` bytes, then a mismatching log.
    function fireSizedThenOther(uint8 size) external {
        bytes memory data = abi.encode(uint256(9));
        bytes32 topic = Seen.selector;
        assembly {
            log3(add(data, 32), size, topic, 0xB0B, 7)
        }
        emit Other(1);
    }

    function fireAfterOther(address who, uint256 id, uint256 value) external {
        emit Other(1);
        emit Seen(who, id, value);
    }

    function fireOther() external {
        emit Other(1);
    }
}

contract SymbolicExpectEmit is Test {
    event Seen(address indexed who, uint256 indexed id, uint256 value);

    SymbolicEmitter emitter;

    function setUp() public {
        emitter = new SymbolicEmitter();
    }

    function checkExpectEmit(uint256) public {
        vm.expectEmit(true, true, false, true, address(emitter));
        emit Seen(address(0xB0B), 7, 9);
        emitter.fire(address(0xB0B), 7, 9);
    }

    function checkExpectEmitSymbolicEmitter(address expectedEmitter) public {
        vm.assume(expectedEmitter == address(emitter));
        vm.expectEmit(true, true, false, true, expectedEmitter);
        emit Seen(address(0xB0B), 7, 9);
        emitter.fire(address(0xB0B), 7, 9);
    }

    function checkExpectEmitSkipsEarlierLogs(uint256) public {
        vm.expectEmit(true, true, false, true, address(emitter));
        emit Seen(address(0xB0B), 7, 9);
        emitter.fireAfterOther(address(0xB0B), 7, 9);
    }

    function checkExpectEmitFailsAtEndOfMismatchedCall(uint256) public {
        vm.expectEmit(true, true, false, true, address(emitter));
        emit Seen(address(0xB0B), 7, 9);
        emitter.fireOther();
        emitter.fire(address(0xB0B), 7, 9);
    }

    // A log of symbolic size may meet the expectation, so a caught failure cannot prove the test.
    // The caught failure also defers incomplete, so the reported reason pins the log size check.
    function checkExpectEmitSymbolicLogSize(uint8 size) public {
        vm.expectEmit(true, true, false, true, address(emitter));
        emit Seen(address(0xB0B), 7, 9);
        try emitter.fireSizedThenOther(size) {
            assert(false);
        } catch {}
        emitter.fire(address(0xB0B), 7, 9);
    }

    function checkExpectEmitCountOverloads(uint256) public {
        vm.expectEmit(uint64(2));
        emit Seen(address(0xB0B), 7, 9);
        emitter.fireTwice(address(0xB0B), 7, 9);

        vm.expectEmit(address(emitter), uint64(2));
        emit Seen(address(0xB0B), 7, 9);
        emitter.fireTwice(address(0xB0B), 7, 9);

        vm.expectEmit(true, true, false, true, uint64(2));
        emit Seen(address(0xB0B), 7, 9);
        emitter.fireTwice(address(0xB0B), 7, 9);

        vm.expectEmit(true, true, false, true, address(emitter), uint64(2));
        emit Seen(address(0xB0B), 7, 9);
        emitter.fireTwice(address(0xB0B), 7, 9);
    }
}
"#,
    );

    prj.add_test(
        "SymbolicExpectEmitMismatch.t.sol",
        r#"
import "forge-std/Test.sol";

contract SymbolicMismatchEmitter {
    event Seen(address indexed who, uint256 indexed id, uint256 value);

    function fire(address who, uint256 id, uint256 value) external {
        emit Seen(who, id, value);
    }
}

contract SymbolicExpectEmitMismatch is Test {
    event Seen(address indexed who, uint256 indexed id, uint256 value);

    SymbolicMismatchEmitter emitter;

    function setUp() public {
        emitter = new SymbolicMismatchEmitter();
    }

    function checkMismatchedExpectEmit(uint256) public {
        vm.expectEmit(true, true, false, true, address(emitter));
        emit Seen(address(0xB0B), 7, 9);
        emitter.fire(address(0xB0B), 8, 9);
    }

    function checkMismatchedExpectEmitSymbolicEmitter(address expectedEmitter) public {
        vm.expectEmit(true, true, false, true, expectedEmitter);
        emit Seen(address(0xB0B), 7, 9);
        emitter.fire(address(0xB0B), 7, 9);
    }
}
"#,
    );

    prj.add_test(
        "SymbolicExpectEmitQueue.t.sol",
        r#"
import "forge-std/Test.sol";

contract Emitter {
    event A(uint256 indexed x);
    event B(uint256 indexed x);
    event Extra(uint256 x);

    function noop() external {}

    function emitA(uint256 x) external {
        emit A(x);
    }

    function emitB(uint256 x) external {
        emit B(x);
    }

    function emitAB(uint256 x) external {
        emit A(x);
        emit B(x);
    }

    function emitBA(uint256 x) external {
        emit B(x);
        emit A(x);
    }

    function emitAThenTwoExtras(uint256 x) external {
        emit A(x);
        emit Extra(x);
        emit Extra(x);
    }

    function emitAZeroThenTwoOnes() external {
        emit A(0);
        emit A(1);
        emit A(1);
    }
}

contract EmitHelper is Test {
    event A(uint256 indexed x);
    event B(uint256 indexed x);

    function emitAAndArmUnmetB(uint256 x) external {
        emit A(x);
        vm.expectEmit();
        emit B(x);
    }
}

contract SymbolicExpectEmitQueue is Test {
    event A(uint256 indexed x);
    event B(uint256 indexed x);

    Emitter emitter = new Emitter();
    EmitHelper helper = new EmitHelper();

    function checkQueuedInOrder(uint256 x) public {
        vm.expectEmit(address(emitter));
        emit A(x);
        vm.expectEmit(address(emitter));
        emit B(x);
        emitter.emitAB(x);
    }

    function checkMixedCountRevert(uint256 x) public {
        vm.expectEmit(address(emitter));
        emit A(x);
        vm.expectEmit(address(emitter), 0);
        emit B(x);
        emitter.emitAB(x);
    }

    function checkQueuedOutOfOrder(uint256 x) public {
        vm.expectEmit(address(emitter));
        emit A(x);
        vm.expectEmit(address(emitter));
        emit B(x);
        if (x == 3) {
            emitter.emitBA(x);
        } else {
            emitter.emitAB(x);
        }
    }

    function checkQueuedMissingSecond(uint256 x) public {
        vm.expectEmit(address(emitter));
        emit A(x);
        vm.expectEmit(address(emitter));
        emit B(x);
        emitter.emitA(x);
    }

    function checkBackToBackMoveMismatchToFront(uint256 x) public {
        vm.expectEmit();
        vm.expectEmit();
        emit A(x);
        emit B(x);
        emitter.emitAThenTwoExtras(x);
    }

    function checkBackToBackMoveSymbolicMismatchToFront(uint256 x) public {
        vm.expectEmit();
        vm.expectEmit();
        emit A(0);
        emit A(x);
        vm.assume(x != 0);
        emitter.emitAZeroThenTwoOnes();
    }

    function checkHelperArmedUnmetBeforeLaterLog(uint256 x) public {
        vm.expectEmit(address(helper));
        emit A(x);
        helper.emitAAndArmUnmetB(x);
        emitter.emitB(x);
    }

    function checkSatisfiedAfterCaughtUnmetCallDoesNotFailUserRevert(uint256 x) public {
        vm.expectEmit();
        emit A(1);
        try emitter.noop() {} catch {}
        emit A(1);
        require(x != 7);
    }
}
"#,
    );

    prj.add_test(
        "SymbolicExpectCall.t.sol",
        r#"
import "forge-std/Test.sol";

contract SymbolicExpectedCallTarget {
    function ping(uint256 value) external pure returns (uint256) {
        return value + 1;
    }
}

contract SymbolicExpectCall is Test {
    SymbolicExpectedCallTarget target;

    function setUp() public {
        target = new SymbolicExpectedCallTarget();
    }

    function checkExpectCallMatches(uint256) public {
        vm.expectCall(
            address(target),
            abi.encodeWithSelector(SymbolicExpectedCallTarget.ping.selector, uint256(7))
        );
        assertEq(target.ping(7), 8);

        vm.expectCall(address(target), 0, abi.encodeWithSelector(SymbolicExpectedCallTarget.ping.selector, uint256(9)), 1);
        assertEq(target.ping(9), 10);
    }

    function checkExpectCallGasUnsupported(uint256) public {
        vm.expectCall(
            address(target),
            0,
            uint64(50000),
            abi.encodeWithSelector(SymbolicExpectedCallTarget.ping.selector, uint256(13))
        );
        assertEq(target.ping(13), 14);

        vm.expectCallMinGas(
            address(target),
            0,
            uint64(25000),
            abi.encodeWithSelector(SymbolicExpectedCallTarget.ping.selector, uint256(14))
        );
        assertEq(target.ping(14), 15);
    }

    function checkExpectCallSymbolicCallee(address expectedCallee) public {
        vm.assume(expectedCallee == address(target));
        vm.expectCall(
            expectedCallee,
            abi.encodeWithSelector(SymbolicExpectedCallTarget.ping.selector, uint256(7))
        );
        assertEq(target.ping(7), 8);
    }

    function checkExpectCallMissing(uint256) public {
        vm.expectCall(
            address(target),
            abi.encodeWithSelector(SymbolicExpectedCallTarget.ping.selector, uint256(11))
        );
    }

    // Like Forge, one call counts for the full-calldata expectation and the forbidden
    // selector-prefix one.
    function checkExpectCallCountsEveryMatch(uint256) public {
        vm.expectCall(
            address(target),
            abi.encodeWithSelector(SymbolicExpectedCallTarget.ping.selector, uint256(5))
        );
        vm.expectCall(
            address(target), abi.encodeWithSelector(SymbolicExpectedCallTarget.ping.selector), 0
        );
        assertEq(target.ping(5), 6);
    }

    function checkSymbolicCalleeExpectedCallMismatch(address expectedCallee) public {
        vm.expectCall(
            expectedCallee,
            abi.encodeWithSelector(SymbolicExpectedCallTarget.ping.selector, uint256(7))
        );
        assertEq(target.ping(7), 8);
    }

    function checkExpectCallMinGasMissing(uint256) public {
        vm.expectCallMinGas(
            address(target),
            0,
            uint64(60000),
            abi.encodeWithSelector(SymbolicExpectedCallTarget.ping.selector, uint256(15))
        );
        assertEq(target.ping{gas: 50000}(15), 16);
    }

    function checkExpectCallAdditive(uint256) public {
        bytes memory data =
            abi.encodeWithSelector(SymbolicExpectedCallTarget.ping.selector, uint256(2));
        vm.expectCall(address(target), data);
        vm.expectCall(address(target), data);
        assertEq(target.ping(2), 3);
        assertEq(target.ping(2), 3);
    }

    function checkExpectCallCountedDuplicateReverts(uint256) public {
        bytes memory data =
            abi.encodeWithSelector(SymbolicExpectedCallTarget.ping.selector, uint256(3));
        vm.expectCall(address(target), data, 1);
        (bool ok, bytes memory ret) = address(vm).call(
            abi.encodeWithSignature("expectCall(address,bytes,uint64)", address(target), data, uint64(1))
        );
        assertFalse(ok);
        assertEq(
            keccak256(ret),
            keccak256(
                abi.encodeWithSelector(
                    bytes4(keccak256("CheatcodeError(string)")),
                    "counted expected calls can only bet set once"
                )
            )
        );
        assertEq(target.ping(3), 4);
    }

    function checkExpectCallNonCountedOverCountedReverts(uint256) public {
        bytes memory data =
            abi.encodeWithSelector(SymbolicExpectedCallTarget.ping.selector, uint256(4));
        vm.expectCall(address(target), data, 1);
        (bool ok, bytes memory ret) = address(vm).call(
            abi.encodeWithSignature("expectCall(address,bytes)", address(target), data)
        );
        assertFalse(ok);
        assertEq(
            keccak256(ret),
            keccak256(
                abi.encodeWithSelector(
                    bytes4(keccak256("CheatcodeError(string)")),
                    "cannot overwrite a counted expectCall with a non-counted expectCall"
                )
            )
        );
        assertEq(target.ping(4), 5);
    }
}
"#,
    );

    prj.add_test(
        "SymbolicPinnedCallValue.t.sol",
        r#"
import "forge-std/Test.sol";

interface IPinnedValueTarget {
    function ping(uint256 input) external payable returns (uint256);
}

contract PinnedValueTarget {
    function ping(uint256 input) external payable returns (uint256) {
        return input + msg.value;
    }
}

contract SymbolicPinnedCallValue is Test {
    PinnedValueTarget target;

    function setUp() public {
        target = new PinnedValueTarget();
    }

    function checkExpectCallPinnedValueFindsMismatch(uint8 amount) public {
        vm.assume(amount <= 1);
        vm.deal(address(this), 1);

        vm.expectCall(
            address(target),
            uint256(1),
            abi.encodeWithSelector(PinnedValueTarget.ping.selector, uint256(7)),
            1
        );

        assertEq(target.ping{value: amount}(7), 7 + amount);
    }

    function checkExpectCallMissingSecondValue() public {
        bytes memory data = abi.encodeCall(PinnedValueTarget.ping, (7));
        vm.expectCall(address(target), 1, data);
        vm.expectCall(address(target), 2, data);
        target.ping{value: 1}(7);
        target.ping{value: 1}(7);
    }

    function checkMockCallPinnedValueMatches(uint8 amount) public {
        vm.assume(amount == 1);
        vm.deal(address(this), 1);
        address mocked = address(0xCAFE);

        vm.mockCall(
            mocked,
            uint256(1),
            abi.encodeWithSelector(IPinnedValueTarget.ping.selector, uint256(3)),
            abi.encode(uint256(44))
        );

        assertEq(IPinnedValueTarget(mocked).ping{value: amount}(3), 44);
    }

    function checkMockCallPinnedValueFindsMismatch(uint8 amount) public {
        vm.assume(amount <= 1);
        vm.deal(address(this), 1);
        address mocked = address(0xBEEF);

        vm.mockCall(
            mocked,
            uint256(1),
            abi.encodeWithSelector(IPinnedValueTarget.ping.selector, uint256(3)),
            abi.encode(uint256(44))
        );

        (bool ok, bytes memory data) = mocked.call{value: amount}(
            abi.encodeWithSelector(IPinnedValueTarget.ping.selector, uint256(3))
        );
        assertTrue(ok);
        assertEq(data.length, 32);
        assertEq(abi.decode(data, (uint256)), 44);
    }

    // Like Forge, a DELEGATECALL has no value, so value-filtered mocks and expectations skip it.
    function checkDelegateCallHasNoValue() public {
        bytes memory data = abi.encodeWithSelector(PinnedValueTarget.ping.selector, uint256(3));
        vm.mockCall(address(target), uint256(0), data, abi.encode(uint256(44)));
        vm.expectCall(address(target), uint256(0), data, 0);

        (bool ok, bytes memory ret) = address(target).delegatecall(data);
        assertTrue(ok);
        assertEq(abi.decode(ret, (uint256)), 3);
    }
}
"#,
    );

    assert_symbolic_witness(cmd.args(symbolic_contract("^(SymbolicExpectCallRedirect|SymbolicCallDataCheatcodes|SymbolicCallDataMismatch|SymbolicCallInputSize|SymbolicExpectEmit|SymbolicExpectEmitMismatch|SymbolicExpectEmitQueue|SymbolicExpectCall|SymbolicPinnedCallValue)$")))
        .failure()
        .stdout_eq(str![[r#"
...
Ran 2 tests for test/SymbolicExpectCallRedirect.t.sol:SymbolicExpectCallRedirect
[PASS] checkExpectCallOnRedirectTarget() ([METRICS])
[FAIL: expected call to 0x5615dEB798BB3E4dFa0139dFa1b3D433Cc23b72f with data 0x5c36b186 to be called 1 time, but was called 0 times; counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkExpectCallOnRedirectedSource() ([METRICS])
Suite result: FAILED. 1 passed; 1 failed; 0 skipped; [ELAPSED]

Ran 8 tests for test/SymbolicCallDataCheatcodes.t.sol:SymbolicCallDataCheatcodes
[PASS] checkExpectCallAcceptsSymbolicData(uint256) ([METRICS])
[PASS] checkMockCallAcceptsSymbolicBytes4Selector(bytes4) ([METRICS])
[PASS] checkMockCallAcceptsSymbolicDataAndReturn(uint256) ([METRICS])
[FAIL: assertion failed: 7 != 5; counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkMockCallsEmptyQueueBeatsBroaderMock() ([METRICS])
[PASS] checkMockCallsEmptyQueueRunsRealCode(uint256) ([METRICS])
[PASS] checkMockFunctionAcceptsSymbolicCallee(address,uint256) ([METRICS])
[PASS] checkMockFunctionAcceptsSymbolicData(uint256) ([METRICS])
[PASS] checkMockFunctionRegisteredAgain(uint256) ([METRICS])
Suite result: FAILED. 7 passed; 1 failed; 0 skipped; [ELAPSED]

Ran 4 tests for test/SymbolicCallDataMismatch.t.sol:SymbolicCallDataMismatch
[FAIL: expected call to 0x5615dEB798BB3E4dFa0139dFa1b3D433Cc23b72f with data 0xc5a46ee60000000000000000000000000000000000000000000000000000000000000001 to be called 1 time, but was called 0 times; counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkExpectCallSymbolicDataFindsMismatch(uint256,uint256) ([METRICS])
[FAIL: assertion failed: 0 != 32; counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkMockCallSymbolicDataFindsMismatch(uint256,uint256) ([METRICS])
[FAIL: assertion failed: 0 != 32; counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkMockFunctionSymbolicCalleeFindsMismatch(address) ([METRICS])
[FAIL: assertion failed: 0 != 32; counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkMockFunctionSymbolicDataFindsMismatch(uint256,uint256) ([METRICS])
Suite result: FAILED. 0 passed; 4 failed; 0 skipped; [ELAPSED]

Ran 3 tests for test/SymbolicCallInputSize.t.sol:SymbolicCallInputSize
[FAIL: expected call to 0x5615dEB798BB3E4dFa0139dFa1b3D433Cc23b72f with data 0x000000000000000000000000000000000000000000000000000000000000000000000000 to be called 1 time, but was called 0 times; counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkExpectCallComparesInputSize(uint256) ([METRICS])
[PASS] checkMockCallComparesInputSize(address,uint256) ([METRICS])
[PASS] checkMockFunctionComparesInputSize(uint256) ([METRICS])
Suite result: FAILED. 2 passed; 1 failed; 0 skipped; [ELAPSED]

Ran 6 tests for test/SymbolicExpectEmit.t.sol:SymbolicExpectEmit
[PASS] checkExpectEmit(uint256) ([METRICS])
[PASS] checkExpectEmitCountOverloads(uint256) ([METRICS])
[FAIL: Other != expected Seen; counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkExpectEmitFailsAtEndOfMismatchedCall(uint256) ([METRICS])
[PASS] checkExpectEmitSkipsEarlierLogs(uint256) ([METRICS])
[PASS] checkExpectEmitSymbolicEmitter(address) ([METRICS])
[FAIL: incomplete symbolic execution (Stuck): unsupported symbolic execution feature: symbolic vm.expectEmit with symbolic log size] checkExpectEmitSymbolicLogSize(uint8) ([METRICS])
Suite result: FAILED. 4 passed; 2 failed; 0 skipped; [ELAPSED]

Ran 2 tests for test/SymbolicExpectEmitMismatch.t.sol:SymbolicExpectEmitMismatch
[FAIL: Seen param mismatch at id: expected=7, got=8; counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkMismatchedExpectEmit(uint256) ([METRICS])
[FAIL: log emitter mismatch: expected=0xffffffffffffffffffffffffffffffffffffffff, got=0x5615deb798bb3e4dfa0139dfa1b3d433cc23b72f; counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkMismatchedExpectEmitSymbolicEmitter(address) ([METRICS])
Suite result: FAILED. 0 passed; 2 failed; 0 skipped; [ELAPSED]

Ran 8 tests for test/SymbolicExpectEmitQueue.t.sol:SymbolicExpectEmitQueue
[FAIL: Extra != expected A; counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkBackToBackMoveMismatchToFront(uint256) ([METRICS])
[FAIL: A param mismatch at x: expected=0, got=1; counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkBackToBackMoveSymbolicMismatchToFront(uint256) ([METRICS])
[FAIL: log != expected log; counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkHelperArmedUnmetBeforeLaterLog(uint256) ([METRICS])
[FAIL: log emitted but expected 0 times; counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkMixedCountRevert(uint256) ([METRICS])
[PASS] checkQueuedInOrder(uint256) ([METRICS])
[FAIL: log != expected log; counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkQueuedMissingSecond(uint256) ([METRICS])
[FAIL: log != expected log; counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkQueuedOutOfOrder(uint256) ([METRICS])
[FAIL: incomplete symbolic execution (Stuck): unsupported symbolic execution feature: symbolic vm.expectEmit failure message] checkSatisfiedAfterCaughtUnmetCallDoesNotFailUserRevert(uint256) ([METRICS])
Suite result: FAILED. 1 passed; 7 failed; 0 skipped; [ELAPSED]

Ran 10 tests for test/SymbolicExpectCall.t.sol:SymbolicExpectCall
[PASS] checkExpectCallAdditive(uint256) ([METRICS])
[PASS] checkExpectCallCountedDuplicateReverts(uint256) ([METRICS])
[FAIL: expected call to 0x5615dEB798BB3E4dFa0139dFa1b3D433Cc23b72f with data 0x773acdef to be called 0 times, but was called 1 time; counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkExpectCallCountsEveryMatch(uint256) ([METRICS])
[FAIL: incomplete symbolic execution (Stuck): unsupported symbolic execution feature: symbolic expected call gas] checkExpectCallGasUnsupported(uint256) ([METRICS])
[PASS] checkExpectCallMatches(uint256) ([METRICS])
[FAIL: incomplete symbolic execution (Stuck): unsupported symbolic execution feature: explicit CALL gas limit not modeled] checkExpectCallMinGasMissing(uint256) ([METRICS])
[FAIL: expected call to 0x5615dEB798BB3E4dFa0139dFa1b3D433Cc23b72f with data 0x773acdef000000000000000000000000000000000000000000000000000000000000000b to be called 1 time, but was called 0 times; counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkExpectCallMissing(uint256) ([METRICS])
[PASS] checkExpectCallNonCountedOverCountedReverts(uint256) ([METRICS])
[PASS] checkExpectCallSymbolicCallee(address) ([METRICS])
[FAIL: expected call to 0xFFfFfFffFFfffFFfFFfFFFFFffFFFffffFfFFFfF with data 0x773acdef0000000000000000000000000000000000000000000000000000000000000007 to be called 1 time, but was called 0 times; counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkSymbolicCalleeExpectedCallMismatch(address) ([METRICS])
Suite result: FAILED. 5 passed; 5 failed; 0 skipped; [ELAPSED]

Ran 5 tests for test/SymbolicPinnedCallValue.t.sol:SymbolicPinnedCallValue
[PASS] checkDelegateCallHasNoValue() ([METRICS])
[FAIL: expected call to 0x5615dEB798BB3E4dFa0139dFa1b3D433Cc23b72f with data 0x773acdef0000000000000000000000000000000000000000000000000000000000000007, value 2 to be called 1 time, but was called 0 times; counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkExpectCallMissingSecondValue() ([METRICS])
[FAIL: expected call to 0x5615dEB798BB3E4dFa0139dFa1b3D433Cc23b72f with data 0x773acdef0000000000000000000000000000000000000000000000000000000000000007, value 1 to be called 1 time, but was called 0 times; counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkExpectCallPinnedValueFindsMismatch(uint8) ([METRICS])
[FAIL: assertion failed: 0 != 32; counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkMockCallPinnedValueFindsMismatch(uint8) ([METRICS])
[PASS] checkMockCallPinnedValueMatches(uint8) ([METRICS])
Suite result: FAILED. 2 passed; 3 failed; 0 skipped; [ELAPSED]
...
"#]].unordered());
}

#[forgetest_init]
fn symbolic_svm_creator_breadth(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicSvmCreators.t.sol",
        r#"
import "forge-std/Test.sol";

interface Svm {
    function createUint8(string calldata name) external returns (uint8);
    function createInt16(string calldata name) external returns (int16);
    function createBytes2(string calldata name) external returns (bytes2);
    function createBytes(string calldata name) external returns (bytes memory);
    function createBytes(uint256 len, string calldata name) external returns (bytes memory);
    function createString(string calldata name) external returns (string memory);
    function createString(uint256 len, string calldata name) external returns (string memory);
    function createUint256(string calldata name) external returns (uint256);
    function createBytes32(string calldata name) external returns (bytes32);
}

contract SymbolicSvmCreators {
    address constant SVM_ADDRESS = address(0xF3993A62377BCd56AE39D773740A5390411E8BC9);

    function checkSvmCreators(uint256) public {
        uint8 small = Svm(SVM_ADDRESS).createUint8("small");
        int16 signed = Svm(SVM_ADDRESS).createInt16("signed");
        bytes2 fixedBytes = Svm(SVM_ADDRESS).createBytes2("fixedBytes");
        bytes memory data = Svm(SVM_ADDRESS).createBytes("data");
        bytes memory sizedData = Svm(SVM_ADDRESS).createBytes(5, "sizedData");
        string memory text = Svm(SVM_ADDRESS).createString("text");
        string memory sizedText = Svm(SVM_ADDRESS).createString(3, "sizedText");

        assert(uint256(small) < 256);
        assert(signed == signed);
        assert(data.length == 2);
        assert(sizedData.length == 5);
        assert(bytes(text).length == 2);
        assert(bytes(sizedText).length == 3);
        assert(fixedBytes == fixedBytes);
    }

    function checkSvmReplayFindsValues() public {
        uint256 value = Svm(SVM_ADDRESS).createUint256("value");
        bytes memory data = Svm(SVM_ADDRESS).createBytes(2, "data");
        assert(!(value == 0x1234 && data[0] == 0x41 && data[1] == 0x42));
    }

    function checkSvmReplayRejectsHashCandidate() public {
        bytes32 preimage = Svm(SVM_ADDRESS).createBytes32("preimage");
        assert(sha256(abi.encode(preimage)) != bytes32(uint256(0xbeef)));
    }

    function checkSvmReplayRejectsDivergentHelperCall(bytes32 preimage) public {
        assert(sha256(abi.encode(preimage)) != bytes32(uint256(0xbeef)));
        Svm(SVM_ADDRESS).createUint256("value");
    }

    function checkSvmReplayRejectsDivergentSnapshot(bytes32 preimage) public {
        assert(sha256(abi.encode(preimage)) != bytes32(uint256(0xbeef)));
        Vm(SVM_ADDRESS).snapshotState();
    }

    function checkSvmReplayKeepsRevertedCalls() public {
        try this.createThenRevert() {} catch {}
        assert(Svm(SVM_ADDRESS).createUint256("value") != 7);
    }

    function checkSvmReplayClearedMocks(uint256 x) public {
        Vm(address(uint160(uint256(keccak256("hevm cheat code"))))).clearMockedCalls();
        assert(x != 5);
    }

    function createThenRevert() external {
        Svm(SVM_ADDRESS).createUint256("reverted");
        revert();
    }
}

contract SymbolicSvmHandler {
    uint256 public value;

    function setValue() external {
        value = Svm(0xF3993A62377BCd56AE39D773740A5390411E8BC9).createUint256("value");
    }
}

contract SymbolicSvmInvariant is Test {
    SymbolicSvmHandler handler;

    function setUp() public {
        handler = new SymbolicSvmHandler();
        targetContract(address(handler));
    }

    /// forge-config: default.symbolic.invariant_depth = 1
    /// forge-config: default.invariant.runs = 0
    /// forge-config: default.invariant.fail-on-revert = true
    function invariant_svmValue() public view {
        assert(handler.value() != 0x1234);
    }
}
"#,
    );

    assert_symbolic_witness(cmd.args(symbolic_test("checkSvmCreators"))).success().stdout_eq(str![
        [r#"
...
Ran 1 test for test/SymbolicSvmCreators.t.sol:SymbolicSvmCreators
[PASS] checkSvmCreators(uint256) ([METRICS])
Suite result: ok. 1 passed; 0 failed; 0 skipped; [ELAPSED]
...
"#]
    ]);

    // Replay answers the `svm` calls with the solver model, so only a real failure confirms.
    assert_symbolic_witness(cmd.forge_fuse().args(symbolic_test("checkSvmReplay")))
    .failure()
    .stdout_eq(str![[r#"
...
Ran 6 tests for test/SymbolicSvmCreators.t.sol:SymbolicSvmCreators
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkSvmReplayClearedMocks(uint256) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkSvmReplayFindsValues() ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkSvmReplayKeepsRevertedCalls() ([METRICS])
[FAIL: incomplete symbolic execution (Error): symbolic counterexample did not replay: diverged from the recorded values] checkSvmReplayRejectsDivergentHelperCall(bytes32) ([METRICS])
[FAIL: incomplete symbolic execution (Error): symbolic counterexample did not replay: diverged from the recorded values] checkSvmReplayRejectsDivergentSnapshot(bytes32) ([METRICS])
[FAIL: incomplete symbolic execution (Error): symbolic counterexample did not replay] checkSvmReplayRejectsHashCandidate() ([METRICS])
Suite result: FAILED. 0 passed; 6 failed; 0 skipped; [ELAPSED]
...
"#]].unordered());

    let output = cmd
        .forge_fuse()
        .args([
            "test",
            "--symbolic",
            "--emit-regression",
            "--json",
            "--match-test",
            "checkSvmReplayFindsValues",
        ])
        .assert_failure()
        .stderr_eq(str![[r#"
...
Warning: Skipping regression test for checkSvmReplayFindsValues(): a Solidity test cannot give `svm.*` and `vm.random*` calls their recorded values; use `--replay-symbolic-artifact [..]`
...
"#]])
        .get_output()
        .stdout
        .clone();
    let symbolic = &json_test_result(&output, "checkSvmReplayFindsValues()")["symbolic"];
    let svm_returns = serde_json::json!([
        "0x0000000000000000000000000000000000000000000000000000000000001234",
        "0x000000000000000000000000000000000000000000000000000000000000002000000000000000000000000000000000000000000000000000000000000000024142000000000000000000000000000000000000000000000000000000000000",
    ]);
    assert_eq!(symbolic["counterexample"]["svm_returns"], svm_returns);
    assert_eq!(read_artifact_ref(&symbolic["artifact"])["calls"][0]["svm_returns"], svm_returns);

    let artifact = symbolic["artifact"]["path"].as_str().unwrap();
    cmd.forge_fuse()
        .args(["test", "--replay-symbolic-artifact", artifact])
        .assert_failure()
        .stdout_eq(str![[r#"
...
[FAIL: panic: assertion failed (0x01); counterexample: 		sender=0x1804c8AB1F12E6bbf3894d4083f33e07309d1f38 addr=0x7FA9385bE102ac3EAc297483Dd6233D62b3e1496 calldata=0x9bdeff27 args=[]] checkSvmReplayFindsValues() ([GAS])
...
"#]]);

    // Invariant replay does not answer `svm` calls, so the handler revert must not confirm.
    let output = cmd
        .forge_fuse()
        .args(symbolic_test_json("invariant_svmValue"))
        .assert_success()
        .get_output()
        .stdout
        .clone();
    let result = json_test_result(&output, "invariant_svmValue()");
    assert_eq!(result["counterexample"], serde_json::Value::Null);
    assert_eq!(result["symbolic"]["status"], "incomplete");
    assert_eq!(
        result["symbolic"]["incomplete"]["reason"],
        "unsupported symbolic execution feature: symbolic invariant replay of svm values"
    );
}

// Replay answers `vm.random*` and `svm.*` calls from the counterexample, and neither ends a pending
// prank or expectation.
#[forgetest_init]
fn symbolic_replays_random_values(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicRandomReplay.t.sol",
        r#"
import "forge-std/Test.sol";

interface Svm {
    function createUint256(string calldata name) external returns (uint256);
}

contract Recorder {
    address public last;

    function record(uint256) external {
        last = msg.sender;
    }
}

contract SymbolicRandomReplay is Test {
    Svm constant svm = Svm(0xF3993A62377BCd56AE39D773740A5390411E8BC9);
    Recorder recorder;

    function setUp() public {
        recorder = new Recorder();
    }

    function checkRandomWords() public {
        uint256 a = vm.randomUint();
        uint256 b = vm.randomUint(10, 20);
        uint256 c = vm.randomUint(8);
        int256 d = vm.randomInt();
        int256 e = vm.randomInt(16);
        assert(!(a == 7 && b == 13 && c == 0xfe && d == -5 && e == -300));
    }

    function checkRandomTypes() public {
        address a = vm.randomAddress();
        bool b = vm.randomBool();
        bytes4 c = vm.randomBytes4();
        bytes8 d = vm.randomBytes8();
        bytes memory e = vm.randomBytes(3);
        assert(!(a == address(0xBEEF) && b && c == 0x12345678 && d == bytes8("12345678") && e[2] == 0x42));
    }

    function checkRandomAndHelper() public {
        uint256 a = vm.randomUint();
        uint256 b = svm.createUint256("b");
        uint256 c = vm.randomUint();
        assert(!(a == 3 && b == 4 && c == 5));
    }

    function checkRandomInRevertedCall() public {
        try this.drawThenRevert() {} catch {}
        assert(vm.randomUint() != 7);
    }

    function checkPrankOverHelper() public {
        vm.prank(address(0xBEEF));
        recorder.record(svm.createUint256("value"));
        assert(recorder.last() != address(0xBEEF));
    }

    function checkExpectRevertOverHelper() public {
        vm.expectRevert();
        uint256 value = svm.createUint256("value");
        this.alwaysRevert();
        assert(value != 7);
    }

    // The model takes a hash below 0xbeef, so the value is one that the real call cannot draw.
    function checkRandomOutOfRange(bytes32 preimage) public {
        uint256 min = uint256(sha256(abi.encode(preimage)));
        assert(vm.randomUint(min, type(uint256).max) != 0xbeef);
    }

    function checkRandomRangeHolds() public {
        uint256 value = vm.randomUint(10, 20);
        assert(value >= 10 && value <= 20);
    }

    function drawThenRevert() external {
        vm.randomUint();
        revert();
    }

    function alwaysRevert() external pure {
        revert();
    }
}
"#,
    );

    assert_symbolic_witness(cmd.args(["test", "--symbolic", "--mc", "SymbolicRandomReplay"]))
        .failure()
        .stdout_eq(
            str![[r#"
...
Ran 8 tests for test/SymbolicRandomReplay.t.sol:SymbolicRandomReplay
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkExpectRevertOverHelper() ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkPrankOverHelper() ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkRandomAndHelper() ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkRandomInRevertedCall() ([METRICS])
[FAIL: incomplete symbolic execution (Error): symbolic counterexample did not replay: diverged from the recorded values] checkRandomOutOfRange(bytes32) ([METRICS])
[PASS] checkRandomRangeHolds() ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkRandomTypes() ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkRandomWords() ([METRICS])
Suite result: FAILED. 1 passed; 7 failed; 0 skipped; [ELAPSED]
...
"#]]
            .unordered(),
        );

    let output = cmd
        .forge_fuse()
        .args([
            "test",
            "--symbolic",
            "--emit-regression",
            "--json",
            "--match-test",
            "checkRandomAndHelper",
        ])
        .assert_failure()
        .stderr_eq(str![[r#"
...
Warning: Skipping regression test for checkRandomAndHelper(): a Solidity test cannot give `svm.*` and `vm.random*` calls their recorded values; use `--replay-symbolic-artifact [..]`
...
"#]])
        .get_output()
        .stdout
        .clone();
    let symbolic = &json_test_result(&output, "checkRandomAndHelper()")["symbolic"];
    let random_returns = serde_json::json!([
        "0x0000000000000000000000000000000000000000000000000000000000000003",
        "0x0000000000000000000000000000000000000000000000000000000000000005",
    ]);
    assert_eq!(symbolic["counterexample"]["random_returns"], random_returns);
    assert_eq!(
        read_artifact_ref(&symbolic["artifact"])["calls"][0]["random_returns"],
        random_returns
    );

    let artifact = symbolic["artifact"]["path"].as_str().unwrap();
    cmd.forge_fuse()
        .args(["test", "--replay-symbolic-artifact", artifact])
        .assert_failure()
        .stdout_eq(str![[r#"
...
[FAIL: panic: assertion failed (0x01); counterexample: 		sender=0x1804c8AB1F12E6bbf3894d4083f33e07309d1f38 addr=0x7FA9385bE102ac3EAc297483Dd6233D62b3e1496 calldata=[..] args=[]] checkRandomAndHelper() ([GAS])
...
"#]]);
}

// Two ids of `svm.snapshotStorage` are equal exactly when the storage of the account is.
#[forgetest_init]
fn symbolic_storage_snapshot_ids(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicStorageSnapshots.t.sol",
        r#"
import "forge-std/Test.sol";

interface Svm {
    function createUint256(string calldata name) external returns (uint256);
    function enableSymbolicStorage(address target) external;
    function snapshotStorage(address target) external returns (uint256);
}

contract Vault {
    uint256 public total;
    mapping(address => uint256) public balances;

    function poke() external {}

    function set(uint256 value) external {
        total = value;
    }

    function setThenRevert(uint256 value) external {
        total = value;
        revert();
    }

    function setBalance(address user, uint256 value) external {
        balances[user] = value;
    }

    function addBalance(address user, uint256 value) external {
        unchecked {
            balances[user] += value;
        }
    }
}

contract SymbolicStorageSnapshots is Test {
    Svm constant svm = Svm(0xF3993A62377BCd56AE39D773740A5390411E8BC9);
    Vault vault;
    Vault arbitrary;
    Vault overwritten;

    function setUp() public {
        vault = new Vault();
        arbitrary = new Vault();
        vm.setArbitraryStorage(address(arbitrary));
        overwritten = new Vault();
        overwritten.set(4);
        vm.setArbitraryStorage(address(overwritten), true);
    }

    function id() internal returns (uint256) {
        return svm.snapshotStorage(address(vault));
    }

    function idInCall() external returns (uint256) {
        return id();
    }

    function revertWithId(address, bytes32, bytes32, bytes32) external {
        uint256 idInHook = id();
        assembly {
            mstore(0, idInHook)
            revert(0, 32)
        }
    }

    function checkUnchangedStorageKeepsId(uint256 value) public {
        uint256 before = id();
        vault.poke();
        assert(id() == before);
        try vault.setThenRevert(value) {} catch {}
        assert(id() == before);
    }

    function checkRestoredStorageKeepsId() public {
        uint256 first = id();
        vault.set(5);
        uint256 second = id();
        assert(second != first);
        vault.set(0);
        assert(id() == first);
        vault.set(5);
        assert(id() == second);
    }

    function checkIdFollowsValue(address user, uint256 value) public {
        uint256 before = id();
        vault.addBalance(user, value);
        assert((id() == before) == (value == 0));
    }

    function checkOtherAccountHasOwnIds(uint256 value) public {
        uint256 before = svm.snapshotStorage(address(this));
        vault.set(value);
        assert(svm.snapshotStorage(address(this)) == before);
        assert(id() != before);
    }

    function checkPokeChangesStorage() public {
        uint256 before = id();
        vault.poke();
        assert(id() != before);
    }

    function checkSetKeepsStorage(uint256 value) public {
        uint256 before = id();
        vault.set(value);
        assert(id() == before);
    }

    function checkSetKeepsStorageInCall(uint256 value) public {
        uint256 before = this.idInCall();
        vault.set(value);
        assert(this.idInCall() == before);
    }

    function checkIdOfFailedHook() public {
        vm.registerSstoreHook(address(arbitrary), this.revertWithId.selector);
        try arbitrary.set(1) {
            vm.assume(false);
        } catch (bytes memory data) {
            vault.set(4);
            assert(id() == abi.decode(data, (uint256)));
        }
    }

    // The ids of two accounts differ, so only the created values can be equal.
    function checkOnlyCreatedValuesAreEqual(bool create) public {
        uint256 first = create ? svm.createUint256("first") : id();
        uint256 second = create ? svm.createUint256("second") : svm.snapshotStorage(address(this));
        assert(first != second);
    }

    function checkStoreToSnapshotAccount(address target) public {
        // `vm.store` rejects precompiles.
        vm.assume(uint160(target) > 0xfff);
        uint256 before = svm.snapshotStorage(address(0xBEEF));
        vm.store(target, 0, bytes32(uint256(7)));
        assert(svm.snapshotStorage(address(0xBEEF)) == before);
    }

    function checkStoreToCreatedAccount(bytes32 salt, address target) public {
        vm.assume(uint160(target) > 0xfff);
        Vault created = new Vault{salt: salt}();
        uint256 before = svm.snapshotStorage(address(created));
        vm.store(target, 0, bytes32(uint256(7)));
        assert(svm.snapshotStorage(address(created)) == before);
    }

    // Only a balance that Forge does not hold would keep the id.
    function checkUnwrittenBalance(address user) public {
        uint256 before = id();
        vault.setBalance(user, 5);
        assert(id() != before);
    }

    function checkReadOfArbitraryStorage() public {
        uint256 before = svm.snapshotStorage(address(arbitrary));
        uint256 total = arbitrary.total();
        assert(svm.snapshotStorage(address(arbitrary)) == before);
        assert(total != 5);
    }

    function checkArbitraryStorage() public {
        svm.enableSymbolicStorage(address(vault));
        uint256 before = id();
        vault.set(5);
        assert(id() != before);
    }

    function checkReadOverwritesStorage() public {
        uint256 before = svm.snapshotStorage(address(overwritten));
        overwritten.total();
        assert(svm.snapshotStorage(address(overwritten)) == before);
    }

    function checkSymbolicTarget(address target) public {
        svm.snapshotStorage(target);
    }
}
"#,
    );

    assert_symbolic_witness(cmd.args(["test", "--symbolic", "--mc", "SymbolicStorageSnapshots"]))
        .failure()
        .stdout_eq(
            str![[r#"
...
Ran 16 tests for test/SymbolicStorageSnapshots.t.sol:SymbolicStorageSnapshots
[FAIL: incomplete symbolic execution (Stuck): unsupported symbolic execution feature: svm.snapshotStorage after a change of arbitrary storage or a deployment] checkArbitraryStorage() ([METRICS])
[PASS] checkIdFollowsValue(address,uint256) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkIdOfFailedHook() ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkOnlyCreatedValuesAreEqual(bool) ([METRICS])
[PASS] checkOtherAccountHasOwnIds(uint256) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkPokeChangesStorage() ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkReadOfArbitraryStorage() ([METRICS])
[FAIL: incomplete symbolic execution (Stuck): unsupported symbolic execution feature: svm.snapshotStorage after a change of arbitrary storage or a deployment] checkReadOverwritesStorage() ([METRICS])
[PASS] checkRestoredStorageKeepsId() ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkSetKeepsStorage(uint256) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkSetKeepsStorageInCall(uint256) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkStoreToCreatedAccount(bytes32,address) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkStoreToSnapshotAccount(address) ([METRICS])
[FAIL: incomplete symbolic execution (Stuck): unsupported symbolic execution feature: svm.snapshotStorage of a symbolic address] checkSymbolicTarget(address) ([METRICS])
[PASS] checkUnchangedStorageKeepsId(uint256) ([METRICS])
[FAIL: incomplete symbolic execution (Error): symbolic counterexample did not replay: diverged from the recorded values] checkUnwrittenBalance(address) ([METRICS])
Suite result: FAILED. 4 passed; 12 failed; 0 skipped; [ELAPSED]
...
"#]]
            .unordered(),
        );

    // Replay checks the ids, so it does not confirm simpler arguments that keep the storage or
    // compare the ids of two accounts.
    let output = cmd
        .forge_fuse()
        .args(symbolic_test_json("check(Set|Only)"))
        .assert_failure()
        .get_output()
        .stdout
        .clone();
    for (test, args) in [
        ("checkSetKeepsStorage(uint256)", "1"),
        ("checkSetKeepsStorageInCall(uint256)", "1"),
        ("checkOnlyCreatedValuesAreEqual(bool)", "true"),
    ] {
        let symbolic = &json_test_result(&output, test)["symbolic"];
        assert_eq!(symbolic["counterexample"]["args"], args, "{test}");
    }
}

// Two ids of `svm.snapshotState` are equal exactly when the balance, code, and storage of every
// account are. The calls of the test raise its nonce.
#[forgetest_init]
fn symbolic_state_snapshot_ids(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicStateSnapshots.t.sol",
        r#"
import "forge-std/Test.sol";

interface Svm {
    function snapshotStorage(address target) external returns (uint256);
    function snapshotState() external returns (uint256);
}

contract Bank {
    uint256 public total;

    function deposit(uint256 amount) external payable {
        // A deposit of whole tokens is not recorded.
        if (amount % 1e18 == 0) return;
        total += amount;
    }

    function setTotal(uint256 value) external {
        total = value;
    }

    function preview(uint256 amount) external pure returns (uint256) {
        return amount / 2;
    }
}

contract SymbolicStateSnapshots is Test {
    Svm constant svm = Svm(0xF3993A62377BCd56AE39D773740A5390411E8BC9);
    Bank bank;

    function setUp() public {
        bank = new Bank();
    }

    function checkDepositChangesState() public {
        uint256 before = svm.snapshotState();
        bank.deposit(5e18);
        assert(svm.snapshotState() != before);
    }

    function checkPreviewKeepsState(uint256 amount) public {
        uint256 before = svm.snapshotState();
        bank.preview(amount);
        assert(svm.snapshotState() == before);
    }

    function checkRestoredStateKeepsId() public {
        uint256 first = svm.snapshotState();
        bank.setTotal(5);
        uint256 second = svm.snapshotState();
        assert(second != first);
        assert(svm.snapshotStorage(address(bank)) != second);
        bank.setTotal(0);
        assert(svm.snapshotState() == first);
        bank.setTotal(5);
        assert(svm.snapshotState() == second);
    }

    function checkPaymentChangesState() public {
        uint256 before = svm.snapshotState();
        bank.deposit{value: 1}(5e18);
        assert(svm.snapshotState() != before);
    }

    function checkNewCodeChangesState() public {
        uint256 before = svm.snapshotState();
        vm.etch(address(0xBEEF), hex"00");
        uint256 etched = svm.snapshotState();
        assert(etched != before);
        new Bank();
        assert(svm.snapshotState() != etched);
    }

    // Holds for all values but the one that the bank already had.
    function checkSetChangesState(uint256 value) public {
        uint256 before = svm.snapshotState();
        bank.setTotal(value);
        assert(svm.snapshotState() != before);
    }

    function checkLargeTotalChangesState(uint256 value) public {
        vm.assume(value > 5);
        uint256 before = svm.snapshotState();
        bank.setTotal(value);
        assert(svm.snapshotState() != before);
    }

    function checkSameCodeKeepsState() public {
        uint256 before = svm.snapshotState();
        vm.etch(address(bank), address(bank).code);
        assert(svm.snapshotState() == before);
    }

    function checkDealChangesState(address user) public {
        uint256 before = svm.snapshotState();
        vm.deal(user, 1);
        assert(svm.snapshotState() != before);
    }
}
"#,
    );

    assert_symbolic_witness(cmd.args(["test", "--symbolic", "--mc", "SymbolicStateSnapshots"]))
        .failure()
        .stdout_eq(str![[r#"
...
Ran 9 tests for test/SymbolicStateSnapshots.t.sol:SymbolicStateSnapshots
[FAIL: incomplete symbolic execution (Stuck): unsupported symbolic execution feature: svm.snapshotState after a change that may keep the state] checkDealChangesState(address) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkDepositChangesState() ([METRICS])
[PASS] checkLargeTotalChangesState(uint256) ([METRICS])
[PASS] checkNewCodeChangesState() ([METRICS])
[PASS] checkPaymentChangesState() ([METRICS])
[PASS] checkPreviewKeepsState(uint256) ([METRICS])
[PASS] checkRestoredStateKeepsId() ([METRICS])
[PASS] checkSameCodeKeepsState() ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkSetChangesState(uint256) ([METRICS])
Suite result: FAILED. 6 passed; 3 failed; 0 skipped; [ELAPSED]
...
"#]]);
}

// A call that names the helper address but no known helper must not silently do nothing.
#[forgetest_init]
fn symbolic_unknown_svm_helper_is_incomplete(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicUnknownSvmHelper.t.sol",
        r#"
import "forge-std/Test.sol";

interface Svm {
    // The arguments are swapped.
    function createUint(string calldata name, uint256 bits) external returns (uint256);
    // The name is misspelled.
    function enableSymbolicStorages(address target) external;
}

contract SymbolicUnknownSvmHelper is Test {
    Svm constant svm = Svm(0xF3993A62377BCd56AE39D773740A5390411E8BC9);
    uint256 total;

    function checkSwappedArguments() public {
        uint256 value = svm.createUint("value", 8);
        assert(value != 5);
    }

    function checkMisspelledName() public {
        svm.enableSymbolicStorages(address(this));
        assert(total == 0);
    }

    // Without a selector, or with code there, the address is an ordinary account as in Forge.
    function checkPayment() public {
        (bool ok,) = address(svm).call{value: 1}("");
        assert(ok && address(svm).balance == 1);
    }

    function checkEtchedCode() public {
        vm.etch(address(svm), hex"60075f5260205ff3");
        assert(svm.createUint("value", 8) == 7);
    }
}
"#,
    );

    assert_symbolic(cmd.args(["test", "--symbolic", "--mc", "SymbolicUnknownSvmHelper"]))
        .failure()
        .stdout_eq(str![[r#"
...
Ran 4 tests for test/SymbolicUnknownSvmHelper.t.sol:SymbolicUnknownSvmHelper
[PASS] checkEtchedCode() ([METRICS])
[FAIL: incomplete symbolic execution (Stuck): unsupported symbolic execution feature: unknown svm.* helper] checkMisspelledName() ([METRICS])
[PASS] checkPayment() ([METRICS])
[FAIL: incomplete symbolic execution (Stuck): unsupported symbolic execution feature: unknown svm.* helper] checkSwappedArguments() ([METRICS])
Suite result: FAILED. 2 passed; 2 failed; 0 skipped; [ELAPSED]
...
"#]]);
}

// Like Forge, a pending `vm.expectRevert` stays pending during the next call, so frames below it
// cannot set another, while storage hook callbacks run with it set aside.
#[forgetest_init]
fn symbolic_vm_expect_revert_registration_and_symbolic_data(prj: _, cmd: _) {
    prj.add_test(
        "DoubleExpectRevert.t.sol",
        r#"
import "forge-std/Test.sol";

contract SymbolicExpectedReverter {
    error Custom(uint256 value);

    function failPanic() external pure {
        assert(false);
    }
}

contract DoubleExpectRevert is Test {
    SymbolicExpectedReverter helper;

    function setUp() public {
        helper = new SymbolicExpectedReverter();
    }

    function checkDoubleExpectRevert(uint256) public {
        vm.expectRevert(SymbolicExpectedReverter.Custom.selector);
        vm.expectRevert(bytes4(0x4e487b71));
        helper.failPanic();
    }
}
"#,
    );

    prj.add_test(
        "NestedExpectRevert.t.sol",
        r#"
import "forge-std/Test.sol";

interface StorageHookVm {
    function registerSstoreHook(address target, bytes4 callback) external;
}

contract NestedReverter {
    function fail() external pure {
        revert("x");
    }
}

contract NestedCreated {}

contract NestedHookedStore {
    uint256 value;

    function store() external {
        value = 1;
        revert("zzz");
    }
}

contract NestedExpectRevert is Test {
    NestedReverter reverter;
    NestedHookedStore hooked;

    function setUp() public {
        reverter = new NestedReverter();
        hooked = new NestedHookedStore();
    }

    function expectThenRevert() external {
        vm.expectRevert(bytes("x"));
        reverter.fail();
        revert("zzz");
    }

    function expectThenReturn() external {
        vm.expectRevert(bytes("x"));
        reverter.fail();
    }

    function expectPartialThenReturn() external {
        vm.expectPartialRevert(bytes4(0x08c379a0));
        reverter.fail();
    }

    function callExpectThenReturn() external {
        this.expectThenReturn();
    }

    function catchExpectRevert() external {
        try vm.expectRevert(bytes("x")) {} catch {}
    }

    function onStore(address, bytes32, bytes32, bytes32) external {
        vm.expectRevert(bytes("x"));
    }

    function checkNestedExpectRevertMismatch() public {
        vm.expectRevert(bytes("zzz"));
        this.expectThenRevert();
    }

    function checkNestedExpectRevertTwoLevels() public {
        vm.expectRevert(
            bytes("vm.expectRevert: you must call another function prior to expecting a second revert")
        );
        this.callExpectThenReturn();
    }

    function checkNestedExpectPartialRevert() public {
        vm.expectRevert(
            bytes(
                "vm.expectPartialRevert: you must call another function prior to expecting a second revert"
            )
        );
        this.expectPartialThenReturn();
    }

    /// forge-config: default.allow_internal_expect_revert = true
    function checkNestedExpectRevertCaughtInternal() public {
        vm.expectRevert(bytes("x"));
        this.catchExpectRevert();
        reverter.fail();
    }

    /// forge-config: default.allow_internal_expect_revert = true
    function checkNestedExpectRevertCreateInternal() public {
        vm.expectRevert(bytes("x"));
        new NestedCreated();
        reverter.fail();
    }

    function checkNestedExpectRevertInStorageHook() public {
        StorageHookVm(address(vm)).registerSstoreHook(address(hooked), this.onStore.selector);
        vm.expectRevert(bytes("zzz"));
        hooked.store();
    }
}
"#,
    );

    prj.add_test(
        "SymbolicExpectRevertMissing.t.sol",
        r#"
import "forge-std/Test.sol";

contract SymbolicExpectedNoop {
    function noFail() external pure {}
}

contract SymbolicExpectRevertMissing is Test {
    SymbolicExpectedNoop helper;

    function setUp() public {
        helper = new SymbolicExpectedNoop();
    }

    function checkMissingExpectedRevert(uint256) public {
        vm.expectRevert();
        helper.noFail();
    }
}
"#,
    );

    prj.add_test(
        "SymbolicExpectRevertMismatch.t.sol",
        r#"
import "forge-std/Test.sol";

contract SymbolicExpectedMismatchReverter {
    error Custom(uint256 value);

    function failWithCustom(uint256 value) external pure {
        revert Custom(value);
    }
}

contract SymbolicExpectRevertMismatch is Test {
    SymbolicExpectedMismatchReverter helper;

    function setUp() public {
        helper = new SymbolicExpectedMismatchReverter();
    }

    function checkMismatchedExpectedRevert(uint256) public {
        vm.expectRevert(abi.encodeWithSelector(SymbolicExpectedMismatchReverter.Custom.selector, uint256(1)));
        helper.failWithCustom(2);
    }
}
"#,
    );

    prj.add_test(
        "SymbolicExpectRevertSymbolicData.t.sol",
        r#"
import "forge-std/Test.sol";

contract SymbolicExpectedSymbolicReverter {
    error Custom(uint256 value);

    function failWithCustom(uint256 value) external pure {
        revert Custom(value);
    }

    function failWithSelector(bytes4 selector) external pure {
        assembly {
            mstore(0, selector)
            revert(0, 4)
        }
    }
}

contract SymbolicExpectRevertSymbolicData is Test {
    SymbolicExpectedSymbolicReverter helper;

    function setUp() public {
        helper = new SymbolicExpectedSymbolicReverter();
    }

    function checkSymbolicExpectedRevertPayload(uint256 value) public {
        vm.expectRevert(abi.encodeWithSelector(SymbolicExpectedSymbolicReverter.Custom.selector, value));
        helper.failWithCustom(value);
    }

    function checkSymbolicExpectedRevertSelector(bytes4 selector) public {
        vm.expectRevert(selector);
        helper.failWithSelector(selector);
    }

    function checkSymbolicExpectedReverter(address reverter) public {
        vm.assume(reverter == address(helper));
        vm.expectRevert(reverter);
        helper.failWithCustom(9);
    }
}
"#,
    );

    prj.add_test(
        "SymbolicExpectRevertSymbolicMismatch.t.sol",
        r#"
import "forge-std/Test.sol";

contract SymbolicExpectedSymbolicMismatchReverter {
    error Custom(uint256 value);

    function failWithCustom(uint256 value) external pure {
        revert Custom(value);
    }
}

contract SymbolicExpectRevertSymbolicMismatch is Test {
    SymbolicExpectedSymbolicMismatchReverter helper;

    function setUp() public {
        helper = new SymbolicExpectedSymbolicMismatchReverter();
    }

    function checkSymbolicExpectedRevertMismatch(uint256 value) public {
        vm.expectRevert(abi.encodeWithSelector(SymbolicExpectedSymbolicMismatchReverter.Custom.selector, uint256(7)));
        helper.failWithCustom(value);
    }

    function checkSymbolicExpectedReverterMismatch(address reverter) public {
        vm.expectRevert(reverter);
        helper.failWithCustom(7);
    }
}
"#,
    );

    assert_symbolic_witness(cmd.args(symbolic_contract("^(DoubleExpectRevert|NestedExpectRevert|SymbolicExpectRevertMissing|SymbolicExpectRevertMismatch|SymbolicExpectRevertSymbolicData|SymbolicExpectRevertSymbolicMismatch)$")))
        .failure()
        .stdout_eq(str![[r#"
...
Ran 1 test for test/DoubleExpectRevert.t.sol:DoubleExpectRevert
[FAIL: call didn't revert at a lower depth than cheatcode call depth; counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkDoubleExpectRevert(uint256) ([METRICS])
Suite result: FAILED. 0 passed; 1 failed; 0 skipped; [ELAPSED]

Ran 6 tests for test/NestedExpectRevert.t.sol:NestedExpectRevert
[PASS] checkNestedExpectPartialRevert() ([METRICS])
[PASS] checkNestedExpectRevertCaughtInternal() ([METRICS])
[FAIL: next call did not revert as expected; counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkNestedExpectRevertCreateInternal() ([METRICS])
[PASS] checkNestedExpectRevertInStorageHook() ([METRICS])
[FAIL: Error != expected error: vm.expectRevert: you must call another function prior to expecting a second revert != zzz; counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkNestedExpectRevertMismatch() ([METRICS])
[PASS] checkNestedExpectRevertTwoLevels() ([METRICS])
Suite result: FAILED. 4 passed; 2 failed; 0 skipped; [ELAPSED]

Ran 1 test for test/SymbolicExpectRevertMissing.t.sol:SymbolicExpectRevertMissing
[FAIL: next call did not revert as expected; counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkMissingExpectedRevert(uint256) ([METRICS])
Suite result: FAILED. 0 passed; 1 failed; 0 skipped; [ELAPSED]

Ran 1 test for test/SymbolicExpectRevertMismatch.t.sol:SymbolicExpectRevertMismatch
[FAIL: Error != expected error: Custom(2) != Custom(1); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkMismatchedExpectedRevert(uint256) ([METRICS])
Suite result: FAILED. 0 passed; 1 failed; 0 skipped; [ELAPSED]

Ran 3 tests for test/SymbolicExpectRevertSymbolicData.t.sol:SymbolicExpectRevertSymbolicData
[PASS] checkSymbolicExpectedRevertPayload(uint256) ([METRICS])
[PASS] checkSymbolicExpectedRevertSelector(bytes4) ([METRICS])
[PASS] checkSymbolicExpectedReverter(address) ([METRICS])
Suite result: ok. 3 passed; 0 failed; 0 skipped; [ELAPSED]

Ran 2 tests for test/SymbolicExpectRevertSymbolicMismatch.t.sol:SymbolicExpectRevertSymbolicMismatch
[FAIL: Error != expected error: Custom(0) != Custom(7); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkSymbolicExpectedRevertMismatch(uint256) ([METRICS])
[FAIL: Reverter != expected reverter: 0x5615dEB798BB3E4dFa0139dFa1b3D433Cc23b72f != 0xFFfFfFffFFfffFFfFFfFFFFFffFFFffffFfFFFfF; counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkSymbolicExpectedReverterMismatch(address) ([METRICS])
Suite result: FAILED. 0 passed; 2 failed; 0 skipped; [ELAPSED]
...
"#]].unordered());
}

// Like Forge, an unmet `vm.expectRevert` makes the next call revert with a cheatcode error that
// the caller may catch, and a call that succeeded keeps its state changes.
// Like Forge, a matched `vm.expectRevert` compares reasons by raw bytes or by the message of
// `Error(string)`, whatever follows it, matches `bytes4` exactly, and returns Forge's dummy call
// output and CREATE address.
// Like Forge, the reverter of a `vm.expectRevert` is the first call or reverting CREATE that failed
// below it, even when that failure was caught, or the call itself when a count is expected. A
// DELEGATECALL reverts as the caller, a halting CREATE leaves no reverter to check, and a halting
// `vm.deployCode` reverts as the cheatcode.
// Like Forge, the next call consumes `vm.expectRevert` and `vm.assumeNoRevert` even when it runs no
// callee code: a mock, a precompile, an account without code or a failed value transfer.
// Like Forge, a CREATE that fails before its frame runs consumes a pending `vm.expectRevert` with
// a depth error, so a later revert cannot match it.
// Like Forge, a pending `vm.expectRevert` settles on a revert of the test frame itself, including
// a `vm.assume` rejection: it passes in internal expect-revert mode or after a deeper revert
// matched, and fails otherwise.
// Like Forge, the revert of a nested frame can meet the `vm.expectRevert` the frame itself set, in
// internal expect-revert mode or after a deeper revert matched, and the call then succeeds.
// An expectation that a nested frame leaves pending when it halts, when the caller's
// `vm.assumeNoRevert` handles its revert, or when its revert leaves some of the count never passes.
// It ends incomplete unless a counterexample replays.
#[forgetest_init]
fn symbolic_vm_expect_revert_like_forge(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicExpectRevertUnmet.t.sol",
        r#"
import "forge-std/Test.sol";

contract UnmetTarget {
    uint256 public value;

    function f(uint256 x) external pure {
        if (x != 12345) revert("nope");
    }

    function set(uint256 x) external {
        value = x;
    }
}

contract SymbolicExpectRevertUnmet is Test {
    UnmetTarget target;

    function setUp() public {
        target = new UnmetTarget();
    }

    function checkTryCatch(uint256 x) public {
        vm.expectRevert();
        try target.f(x) {} catch {}
    }

    function checkUnmetKeepsState(uint256 x) public {
        vm.expectRevert();
        (bool ok,) = address(target).call(abi.encodeCall(UnmetTarget.set, (x)));
        assert(!ok);
        assert(target.value() == x);
    }

    function checkExactReason(uint256 x) public {
        vm.expectRevert(abi.encodeWithSignature("Error(string)", "nope"));
        (bool ok,) = address(target).call(abi.encodeCall(UnmetTarget.f, (x)));
        assert(ok == (x != 12345));
    }

    function checkWrongReasonPayload() public {
        vm.expectRevert(bytes("other"));
        (bool ok, bytes memory data) = address(target).call(abi.encodeCall(UnmetTarget.f, (0)));
        assert(!ok);
        assert(data.length == 100);
    }

    function checkUnmetCreate() public {
        vm.expectRevert();
        try new UnmetTarget() returns (UnmetTarget) {
            assert(false);
        } catch {}
    }

    function checkCountZero(uint256 x) public {
        vm.expectRevert(uint64(0));
        target.set(x);
    }

    function checkUnmetSymbolicOffset(uint256 x) public {
        if (x == 0) return;
        vm.expectRevert();
        (bool ok,) = address(target).call(abi.encodeCall(UnmetTarget.set, (x)));
        assembly {
            let p := add(0x100, and(x, 31))
            returndatacopy(p, 0, returndatasize())
            revert(p, returndatasize())
        }
    }

    function checkUnmetSymbolicSuffix(uint256 x) public {
        if (x == 0) return;
        vm.expectRevert();
        (bool ok,) = address(target).call(abi.encodeCall(UnmetTarget.set, (x)));
        assembly {
            let n := returndatasize()
            returndatacopy(0x100, 0, n)
            mstore(add(0x100, n), x)
            revert(0x100, add(n, 32))
        }
    }

    function checkUnmetSymbolicSize(uint256 x) public {
        if (x == 0) return;
        vm.expectRevert();
        (bool ok,) = address(target).call(abi.encodeCall(UnmetTarget.set, (x)));
        assembly {
            let n := returndatasize()
            returndatacopy(0x100, 0, n)
            revert(0x100, add(n, and(x, 31)))
        }
    }

    function checkUnmetSymbolicSelector(bytes4 selector) public {
        if (selector == bytes4(0)) return;
        vm.expectRevert();
        (bool ok,) = address(target).call(abi.encodeCall(UnmetTarget.set, (1)));
        assembly {
            returndatacopy(0x100, 0, returndatasize())
            mstore(0x100, selector)
            revert(0x100, returndatasize())
        }
    }

    function checkUnmetNonCheatcodeSelector(bytes4 selector) public {
        vm.assume(selector != bytes4(keccak256("CheatcodeError(string)")));
        if (selector == bytes4(0)) return;
        vm.expectRevert();
        (bool ok,) = address(target).call(abi.encodeCall(UnmetTarget.set, (1)));
        assembly {
            mstore(0x100, selector)
            revert(0x100, 4)
        }
    }
}
"#,
    );

    prj.add_test(
        "SymbolicExpectRevertMatch.t.sol",
        r#"
import "forge-std/Test.sol";

contract MatchToken {
    error Unauthorized(address caller);

    mapping(address => uint256) public balanceOf;

    function burn(uint256 amount) external returns (bool) {
        require(balanceOf[msg.sender] >= amount, "insufficient balance");
        balanceOf[msg.sender] -= amount;
        return true;
    }

    function deny() external view {
        revert Unauthorized(msg.sender);
    }

    function failEmpty() external pure {
        revert("");
    }

    function failWith(bytes memory data) external pure {
        assembly {
            revert(add(data, 32), mload(data))
        }
    }
}

contract MatchBadCtor {
    constructor() {
        revert("nope");
    }
}

contract MatchRejectedRuntime {
    constructor() {
        assembly {
            mstore8(0, 0xef)
            return(0, 1)
        }
    }
}

contract SymbolicExpectRevertMatch is Test {
    function checkStringReason(uint256 amount) public {
        vm.assume(amount > 0);
        MatchToken token = new MatchToken();
        vm.expectRevert("insufficient balance");
        bool ok = token.burn(amount);
        assertFalse(ok);
    }

    function checkEmptyReason() public {
        MatchToken token = new MatchToken();
        vm.expectRevert(bytes(""));
        token.failEmpty();
    }

    function checkSelectorWithArgs() public {
        MatchToken token = new MatchToken();
        vm.expectRevert(MatchToken.Unauthorized.selector);
        token.deny();
    }

    function checkPartialSelector() public {
        MatchToken token = new MatchToken();
        vm.expectPartialRevert(MatchToken.Unauthorized.selector);
        token.deny();
    }

    function checkTrailingData(uint256 data) public {
        MatchToken token = new MatchToken();
        vm.expectRevert(bytes("boom"));
        token.failWith(abi.encodePacked(abi.encodeWithSignature("Error(string)", "boom"), data));
    }

    function checkTrailingDataWrongReason(uint256 data) public {
        MatchToken token = new MatchToken();
        vm.expectRevert(bytes("boom"));
        token.failWith(abi.encodePacked(abi.encodeWithSignature("Error(string)", "bang"), data));
    }

    function checkReasonAtOtherOffset() public {
        MatchToken token = new MatchToken();
        vm.expectRevert(bytes("boom"));
        token.failWith(abi.encodePacked(bytes4(0x08c379a0), uint256(64), uint256(0), uint256(4), bytes32("boom")));
    }

    function checkUnpaddedReason(bytes4 reason) public {
        MatchToken token = new MatchToken();
        vm.expectRevert(abi.encodePacked(reason));
        token.failWith(abi.encodePacked(bytes4(0x08c379a0), uint256(32), uint256(4), reason));
    }

    function checkMatchedCallOutput() public {
        MatchToken token = new MatchToken();
        vm.expectRevert();
        (bool ok, bytes memory data) = address(token).call(abi.encodeCall(MatchToken.burn, (1)));
        assertTrue(ok);
        assertEq(data.length, 8192);
    }

    // Forge reverts the call that does not match with an error that its caller can catch.
    function checkCaughtMismatch() public {
        MatchToken token = new MatchToken();
        vm.expectRevert("expected");
        try token.burn(1) {
            fail();
        } catch (bytes memory data) {
            assertEq(data, mismatch("insufficient balance"));
        }
        vm.expectRevert("expected");
        try new MatchBadCtor() {
            fail();
        } catch (bytes memory data) {
            assertEq(data, mismatch("nope"));
        }
    }

    // A caught mismatch fails the test when it reverts later.
    function checkRevertAfterMismatch() public {
        MatchToken token = new MatchToken();
        vm.expectRevert("expected");
        try token.burn(1) {} catch {}
        revert("later");
    }

    function checkRevertAfterDeployCodeMismatch() public {
        vm.expectRevert("expected");
        try vm.deployCode("SymbolicExpectRevertMatch.t.sol:MatchRejectedRuntime") {} catch {}
        revert("later");
    }

    function revertWithPendingCount(MatchToken token) external {
        vm.expectRevert(bytes("expected"), 2);
        token.failWith(abi.encodeWithSignature("Error(string)", "expected"));
        revert("actual");
    }

    function checkRevertAfterNestedMismatch() public {
        try this.revertWithPendingCount(new MatchToken()) {} catch {}
        revert("later");
    }

    function mismatch(string memory actual) internal pure returns (bytes memory) {
        return abi.encodeWithSignature(
            "CheatcodeError(string)", string.concat("Error != expected error: ", actual, " != expected")
        );
    }

    function checkMatchedCreateAddress() public {
        bytes memory code = type(MatchBadCtor).creationCode;
        vm.expectRevert();
        address created;
        uint256 size;
        assembly {
            created := create(0, add(code, 32), mload(code))
            size := returndatasize()
        }
        assertEq(created, address(1));
        assertEq(size, 0);
    }
}
"#,
    );

    prj.add_test(
        "SymbolicExpectRevertReverter.t.sol",
        r#"
import "forge-std/Test.sol";

contract Inner {
    function boom() external pure {
        revert("boom");
    }

    function ping() external {}
}

contract Outer {
    Inner public inner;

    constructor(Inner inner_) {
        inner = inner_;
    }

    function bubble() external view {
        inner.boom();
    }

    function catchThenRevert() external view {
        try inner.boom() {} catch {}
        revert("own");
    }

    function callPing() external {
        inner.ping();
    }

    function payInner() external {
        (bool ok,) = address(inner).call{value: 1}("");
        require(ok, "unpaid");
    }
}

contract RevertingConstructor {
    constructor(Inner inner) {
        inner.boom();
    }
}

contract HaltingConstructor {
    constructor() {
        assembly {
            invalid()
        }
    }
}

library RevertingLibrary {
    function boom() external pure {
        revert("boom");
    }
}

contract SymbolicExpectRevertReverter is Test {
    Inner inner;
    Outer outer;

    function setUp() public {
        inner = new Inner();
        outer = new Outer(inner);
    }

    function checkNestedInner() public {
        vm.expectRevert(address(inner));
        outer.bubble();
    }

    function checkNestedOuter() public {
        vm.expectRevert(address(outer));
        outer.bubble();
    }

    function checkCaughtInner() public {
        vm.expectRevert(address(inner));
        outer.catchThenRevert();
    }

    function checkCaughtOuter() public {
        vm.expectRevert(address(outer));
        outer.catchThenRevert();
    }

    function checkMockedInner() public {
        vm.mockCallRevert(address(inner), abi.encodeCall(Inner.ping, ()), bytes("mocked"));
        vm.expectRevert(address(inner));
        outer.callPing();
    }

    function checkMockedOuter() public {
        vm.mockCallRevert(address(inner), abi.encodeCall(Inner.ping, ()), bytes("mocked"));
        vm.expectRevert(address(outer));
        outer.callPing();
    }

    function checkCountOuter() public {
        vm.expectRevert(bytes("boom"), address(outer), 2);
        outer.bubble();
        outer.bubble();
    }

    function checkCountInner() public {
        vm.expectRevert(bytes("boom"), address(inner), 2);
        outer.bubble();
        outer.bubble();
    }

    function checkCreateInner() public {
        vm.expectRevert(address(inner));
        new RevertingConstructor(inner);
    }

    function checkCreateOuter() public {
        vm.expectRevert(vm.computeCreateAddress(address(this), vm.getNonce(address(this))));
        new RevertingConstructor(inner);
    }

    function checkCreateHaltAnyReverter() public {
        vm.expectRevert(address(0xdead));
        new HaltingConstructor();
    }

    function checkDeployCodeHaltCheatcode() public {
        vm.expectRevert(address(vm));
        vm.deployCode("SymbolicExpectRevertReverter.t.sol:HaltingConstructor");
    }

    function checkDeployCodeHaltOther() public {
        vm.expectRevert(address(0xdead));
        vm.deployCode("SymbolicExpectRevertReverter.t.sol:HaltingConstructor");
    }

    function checkValueTransferInner() public {
        vm.expectRevert(address(inner));
        outer.payInner();
    }

    function checkValueTransferOuter() public {
        vm.expectRevert(address(outer));
        outer.payInner();
    }

    function checkDelegateCaller() public {
        vm.expectRevert(address(this));
        (bool ok,) = address(RevertingLibrary).delegatecall(abi.encodeWithSignature("boom()"));
        assertTrue(ok);
    }

    function checkDelegateLibrary() public {
        vm.expectRevert(address(RevertingLibrary));
        (bool ok,) = address(RevertingLibrary).delegatecall(abi.encodeWithSignature("boom()"));
        assertTrue(ok);
    }
}
"#,
    );

    prj.add_test(
        "SymbolicExpectRevertCodeless.t.sol",
        r#"
import "forge-std/Test.sol";

contract CodelessTarget {
    function ping() external {}

    function f(uint256) external pure returns (uint256) {
        return 1;
    }

    function deny() external pure {
        revert("denied");
    }
}

contract SymbolicExpectRevertCodeless is Test {
    CodelessTarget target;

    function setUp() public {
        target = new CodelessTarget();
    }

    function checkNoCode() public {
        vm.expectRevert();
        (bool ok,) = address(0x1234).call("");
        assertFalse(ok);
        (bool denied,) = address(target).call(abi.encodeCall(CodelessTarget.deny, ()));
        assertFalse(denied);
    }

    function checkAssumeNoRevertNoCode() public {
        vm.assumeNoRevert();
        (bool ok,) = address(0x1234).call("");
        assertTrue(ok);
        (bool denied,) = address(target).call(abi.encodeCall(CodelessTarget.deny, ()));
        assertFalse(denied);
    }

    function checkMockedSuccess() public {
        vm.mockCall(address(target), abi.encodeCall(CodelessTarget.ping, ()), "");
        vm.expectRevert();
        (bool ok,) = address(target).call(abi.encodeCall(CodelessTarget.ping, ()));
        assertFalse(ok);
    }

    function checkMockedRevert() public {
        vm.mockCallRevert(address(target), abi.encodeCall(CodelessTarget.ping, ()), bytes("mocked"));
        vm.expectRevert(bytes("mocked"));
        target.ping();
    }

    function checkMockedRevertWrongReverter() public {
        vm.mockCallRevert(address(target), abi.encodeCall(CodelessTarget.ping, ()), bytes("mocked"));
        vm.expectRevert(bytes("mocked"), address(0xdead));
        target.ping();
    }

    function checkMockedRevertCaughtMismatch() public {
        vm.mockCallRevert(address(target), abi.encodeCall(CodelessTarget.ping, ()), bytes("actual"));
        vm.expectRevert(bytes("expected"));
        try target.ping() {
            fail();
        } catch (bytes memory data) {
            string memory message = "Error != expected error: actual != expected";
            assertEq(data, abi.encodeWithSignature("CheatcodeError(string)", message));
        }
    }

    function checkMockedRevertMismatch() public {
        vm.mockCallRevert(address(target), abi.encodeCall(CodelessTarget.ping, ()), bytes("actual"));
        vm.expectRevert(bytes("expected"));
        target.ping();
    }

    function checkPrecompileSuccess() public {
        vm.expectRevert();
        (bool ok,) = address(4).call("x");
        assertFalse(ok);
    }

    function checkPrecompileFailure() public {
        vm.expectRevert();
        (bool ok,) = address(6).call(abi.encode(1, 3, 0, 0));
        assertTrue(ok);
    }

    function checkKzgFailure() public {
        vm.expectRevert();
        (bool ok,) = address(0x0a).call("");
        assertTrue(ok);
    }

    function checkValueTransfer(uint256 value) public {
        vm.deal(address(this), 1 ether);
        vm.expectRevert();
        (bool ok,) = address(0x1234).call{value: value}("");
        assertEq(ok, value > 1 ether);
    }

    function checkAssumeNoRevertKeepsExpectRevert() public {
        vm.mockCallRevert(address(target), abi.encodeCall(CodelessTarget.ping, ()), bytes("m"));
        vm.assumeNoRevert();
        vm.expectRevert(bytes("m"));
        (bool ok,) = address(target).call(abi.encodeCall(CodelessTarget.ping, ()));
        assertTrue(ok);
    }

    function checkAssumeNoRevertMockData(uint256 x) public {
        vm.mockCallRevert(address(target), abi.encodeCall(CodelessTarget.f, (1)), bytes("mocked"));
        vm.assumeNoRevert();
        (, bytes memory data) = address(target).call(abi.encodeCall(CodelessTarget.f, (x)));
        assertNotEq(data, bytes("FOUNDRY::ASSUME"));
    }
}
"#,
    );

    prj.add_test(
        "SymbolicExpectRevertCreateFailure.t.sol",
        r#"
import "forge-std/Test.sol";

contract PayableChild {
    constructor() payable {}
}

contract Boom {
    function boom() external pure {
        revert("boom");
    }
}

contract SymbolicExpectRevertCreateFailure is Test {
    Boom target;

    function setUp() public {
        target = new Boom();
        vm.deal(address(this), 0);
    }

    function checkBalanceFailurePayload() public {
        vm.expectRevert();
        try new PayableChild{value: 1}() {
            fail();
        } catch (bytes memory err) {
            assertEq(
                err,
                abi.encodeWithSignature(
                    "CheatcodeError(string)",
                    "call didn't revert at a lower depth than cheatcode call depth"
                )
            );
        }
    }

    function checkBalanceFailureConsumesCount() public {
        vm.expectRevert(2);
        try new PayableChild{value: 1}() {} catch {}
        (bool ok,) = address(target).call(abi.encodeCall(Boom.boom, ()));
        assertTrue(ok);
    }

    function checkSymbolicValueCaught(uint256 value) public {
        vm.expectRevert();
        try new PayableChild{value: value}() {} catch {}
    }

    function checkSymbolicValueUncaught(uint256 value) public {
        vm.assume(value > 0);
        vm.expectRevert();
        new PayableChild{value: value}();
    }

    function checkCollisionConsumesExpectation() public {
        new PayableChild{salt: bytes32(uint256(1))}();
        vm.expectRevert();
        try new PayableChild{salt: bytes32(uint256(1))}() {} catch {}
        (bool ok,) = address(target).call(abi.encodeCall(Boom.boom, ()));
        assertTrue(ok);
    }

    function checkPartlyMatchedCount() public {
        vm.expectRevert(2);
        (bool ok,) = address(target).call(abi.encodeCall(Boom.boom, ()));
        assertTrue(ok);
        try new PayableChild{value: 1}() {} catch {}
    }
}
"#,
    );

    prj.add_test(
        "TestFrameExpectRevert.t.sol",
        r#"
import "forge-std/Test.sol";

library MulDiv {
    function mulDivDown(uint256 x, uint256 y, uint256 d) internal pure returns (uint256) {
        return (x * y) / d;
    }
}

contract TestFrameBoomer {
    function boom() external pure {
        revert("boom");
    }
}

interface TestFrameVm {
    function assumeNoRevert() external pure;
}

contract TestFrameExpectRevert is Test {
    TestFrameBoomer boomer;

    function setUp() public {
        boomer = new TestFrameBoomer();
    }

    /// forge-config: default.allow_internal_expect_revert = true
    function checkInternalRevert(uint256 x, uint256 y) public {
        vm.expectRevert();
        MulDiv.mulDivDown(x, y, 0);
    }

    function checkInternalRevertWithoutFlag(uint256 x, uint256 y) public {
        vm.expectRevert();
        MulDiv.mulDivDown(x, y, 0);
    }

    /// forge-config: default.allow_internal_expect_revert = true
    function checkInternalRevertWrongReverter(uint256 x, uint256 y) public {
        vm.expectRevert(address(0xBEEF));
        MulDiv.mulDivDown(x, y, 0);
    }

    function checkCountedRevertEndsInTestFrame(uint256 x) public {
        vm.expectRevert(uint64(2));
        try boomer.boom() {} catch {}
        MulDiv.mulDivDown(x, 1, 0);
    }

    /// forge-config: default.allow_internal_expect_revert = true
    function checkInternalAssumeRejection(uint256 x) public {
        vm.expectRevert();
        vm.assume(x != x);
    }

    function checkAssumeRejectionWithoutFlag(uint256 x) public {
        vm.expectRevert();
        vm.assume(x != x);
    }

    /// forge-config: default.allow_internal_expect_revert = true
    function checkInternalAssertion(uint256) public {
        vm.expectRevert();
        vm.assertTrue(false);
    }

    function checkAssumeNoRevertThenTestFrameRevert(uint256) public {
        vm.expectRevert();
        TestFrameVm(address(vm)).assumeNoRevert();
        boomer.boom();
    }

    function checkAssumeNoRevertOnMockedRevert(uint256) public {
        vm.mockCallRevert(address(0xdead), bytes(""), bytes("mocked"));
        vm.expectRevert();
        TestFrameVm(address(vm)).assumeNoRevert();
        (bool ok,) = address(0xdead).call("");
        require(ok);
    }

    function checkLeftoverCountEndsWithTest(uint256 x) public {
        vm.expectRevert(uint64(3));
        try boomer.boom() {} catch {}
        MulDiv.mulDivDown(x, 1, 0);
    }

    function expectOwnRevert() external {
        vm.expectRevert();
        revert("own");
    }

    function expectCountedRevert(uint64 count) external {
        vm.expectRevert(count);
        try boomer.boom() {} catch {}
        revert("own");
    }

    function expectRevertThenHalt() external {
        vm.expectRevert();
        assembly {
            invalid()
        }
    }

    function boomFails() external view returns (bool failed) {
        try boomer.boom() {} catch {
            failed = true;
        }
    }

    function checkAssumeNoRevertLeavesExpectation(bool stop) public {
        if (stop) return;
        TestFrameVm(address(vm)).assumeNoRevert();
        this.expectOwnRevert();
    }

    function checkAssumeNoRevertLeavesCountedExpectation(bool stop) public {
        if (stop) return;
        TestFrameVm(address(vm)).assumeNoRevert();
        try this.expectCountedRevert(3) {} catch {}
    }

    function checkAssumeNoRevertLeavesExpectationThenFails(bool stop) public {
        if (stop) return;
        TestFrameVm(address(vm)).assumeNoRevert();
        try this.expectOwnRevert() {} catch {}
        assert(false);
    }

    function checkCountedRevertEndsInNestedFrame(bool stop) public {
        if (stop) return;
        this.expectCountedRevert(2);
        assert(false);
    }

    /// forge-config: default.allow_internal_expect_revert = true
    function checkInternalRevertEndsInNestedFrame(bool stop) public {
        if (stop) return;
        this.expectOwnRevert();
        assert(false);
    }

    function checkLeftoverCountMetByNestedCall(bool stop) public {
        if (stop) return;
        this.expectCountedRevert(3);
        try this.boomFails() returns (bool failed) {
            assert(failed);
        } catch {}
    }

    function checkExpectationSettledAtNestedHalt(bool stop) public {
        if (stop) return;
        try this.expectRevertThenHalt() {} catch (bytes memory err) {
            assert(err.length == 0);
        }
    }

    /// forge-config: default.allow_internal_expect_revert = true
    function checkUnmetExpectCallEndsWithTest(uint256 x, uint256 y) public {
        vm.expectCall(address(boomer), abi.encodeCall(TestFrameBoomer.boom, ()));
        vm.expectRevert();
        MulDiv.mulDivDown(x, y, 0);
    }
}
"#,
    );

    assert_symbolic_witness(cmd.args(symbolic_contract("^(SymbolicExpectRevertUnmet|SymbolicExpectRevertMatch|SymbolicExpectRevertReverter|SymbolicExpectRevertCodeless|SymbolicExpectRevertCreateFailure|TestFrameExpectRevert)$")))
        .failure()
        .stdout_eq(str![[r#"
...
Ran 11 tests for test/SymbolicExpectRevertUnmet.t.sol:SymbolicExpectRevertUnmet
[FAIL: incomplete symbolic execution (Stuck): unsupported symbolic execution feature: symbolic vm.expectRevert count 0] checkCountZero(uint256) ([METRICS])
[PASS] checkExactReason(uint256) ([METRICS])
[PASS] checkTryCatch(uint256) ([METRICS])
[PASS] checkUnmetCreate() ([METRICS])
[PASS] checkUnmetKeepsState(uint256) ([METRICS])
[PASS] checkUnmetNonCheatcodeSelector(bytes4) ([METRICS])
[FAIL: next call did not revert as expected; counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkUnmetSymbolicOffset(uint256) ([METRICS])
[FAIL: next call did not revert as expected; counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkUnmetSymbolicSelector(bytes4) ([METRICS])
[FAIL: next call did not revert as expected; counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkUnmetSymbolicSize(uint256) ([METRICS])
[FAIL: next call did not revert as expected; counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkUnmetSymbolicSuffix(uint256) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkWrongReasonPayload() ([METRICS])
Suite result: FAILED. 5 passed; 6 failed; 0 skipped; [ELAPSED]

Ran 14 tests for test/SymbolicExpectRevertMatch.t.sol:SymbolicExpectRevertMatch
[PASS] checkCaughtMismatch() ([METRICS])
[PASS] checkEmptyReason() ([METRICS])
[PASS] checkMatchedCallOutput() ([METRICS])
[PASS] checkMatchedCreateAddress() ([METRICS])
[PASS] checkPartialSelector() ([METRICS])
[PASS] checkReasonAtOtherOffset() ([METRICS])
[FAIL: later; counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkRevertAfterDeployCodeMismatch() ([METRICS])
[FAIL: later; counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkRevertAfterMismatch() ([METRICS])
[FAIL: later; counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkRevertAfterNestedMismatch() ([METRICS])
[FAIL: Error != expected error: Unauthorized(0x7FA9385bE102ac3EAc297483Dd6233D62b3e1496) != custom error 0x8e4a23d6; counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkSelectorWithArgs() ([METRICS])
[PASS] checkStringReason(uint256) ([METRICS])
[PASS] checkTrailingData(uint256) ([METRICS])
[FAIL: Error != expected error: bang != boom; counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkTrailingDataWrongReason(uint256) ([METRICS])
[PASS] checkUnpaddedReason(bytes4) ([METRICS])
Suite result: FAILED. 9 passed; 5 failed; 0 skipped; [ELAPSED]

Ran 17 tests for test/SymbolicExpectRevertReverter.t.sol:SymbolicExpectRevertReverter
[PASS] checkCaughtInner() ([METRICS])
[FAIL: Reverter != expected reverter: 0x5615dEB798BB3E4dFa0139dFa1b3D433Cc23b72f != 0x2e234DAe75C793f67A35089C9d99245E1C58470b; counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkCaughtOuter() ([METRICS])
[FAIL: Reverter != expected reverter: 0x2e234DAe75C793f67A35089C9d99245E1C58470b != 0x5615dEB798BB3E4dFa0139dFa1b3D433Cc23b72f; counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkCountInner() ([METRICS])
[PASS] checkCountOuter() ([METRICS])
[PASS] checkCreateHaltAnyReverter() ([METRICS])
[PASS] checkCreateInner() ([METRICS])
[FAIL: Reverter != expected reverter: 0x5615dEB798BB3E4dFa0139dFa1b3D433Cc23b72f != 0xF62849F9A0B5Bf2913b396098F7c7019b51A820a; counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkCreateOuter() ([METRICS])
[PASS] checkDelegateCaller() ([METRICS])
[FAIL: assertion failed; counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkDelegateLibrary() ([METRICS])
[PASS] checkDeployCodeHaltCheatcode() ([METRICS])
[PASS] checkDeployCodeHaltOther() ([METRICS])
[PASS] checkMockedInner() ([METRICS])
[FAIL: Reverter != expected reverter: 0x5615dEB798BB3E4dFa0139dFa1b3D433Cc23b72f != 0x2e234DAe75C793f67A35089C9d99245E1C58470b; counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkMockedOuter() ([METRICS])
[PASS] checkNestedInner() ([METRICS])
[FAIL: Reverter != expected reverter: 0x5615dEB798BB3E4dFa0139dFa1b3D433Cc23b72f != 0x2e234DAe75C793f67A35089C9d99245E1C58470b; counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkNestedOuter() ([METRICS])
[PASS] checkValueTransferInner() ([METRICS])
[FAIL: Reverter != expected reverter: 0x5615dEB798BB3E4dFa0139dFa1b3D433Cc23b72f != 0x2e234DAe75C793f67A35089C9d99245E1C58470b; counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkValueTransferOuter() ([METRICS])
Suite result: FAILED. 10 passed; 7 failed; 0 skipped; [ELAPSED]

Ran 13 tests for test/SymbolicExpectRevertCodeless.t.sol:SymbolicExpectRevertCodeless
[FAIL: Error != expected error: assertion failed != m; counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkAssumeNoRevertKeepsExpectRevert() ([METRICS])
[FAIL: assertion failed: 0x464f554e4452593a3a415353554d45 == 0x464f554e4452593a3a415353554d45; counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkAssumeNoRevertMockData(uint256) ([METRICS])
[PASS] checkAssumeNoRevertNoCode() ([METRICS])
[PASS] checkKzgFailure() ([METRICS])
[PASS] checkMockedRevert() ([METRICS])
[PASS] checkMockedRevertCaughtMismatch() ([METRICS])
[FAIL: Error != expected error: actual != expected; counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkMockedRevertMismatch() ([METRICS])
[FAIL: Reverter != expected reverter: 0x5615dEB798BB3E4dFa0139dFa1b3D433Cc23b72f != 0x000000000000000000000000000000000000dEaD; counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkMockedRevertWrongReverter() ([METRICS])
[PASS] checkMockedSuccess() ([METRICS])
[PASS] checkNoCode() ([METRICS])
[PASS] checkPrecompileFailure() ([METRICS])
[PASS] checkPrecompileSuccess() ([METRICS])
[PASS] checkValueTransfer(uint256) ([METRICS])
Suite result: FAILED. 9 passed; 4 failed; 0 skipped; [ELAPSED]

Ran 6 tests for test/SymbolicExpectRevertCreateFailure.t.sol:SymbolicExpectRevertCreateFailure
[FAIL: assertion failed; counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkBalanceFailureConsumesCount() ([METRICS])
[PASS] checkBalanceFailurePayload() ([METRICS])
[FAIL: assertion failed; counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkCollisionConsumesExpectation() ([METRICS])
[FAIL: incomplete symbolic execution (Stuck): unsupported symbolic execution feature: symbolic vm.expectRevert on CREATE that fails before running] checkPartlyMatchedCount() ([METRICS])
[PASS] checkSymbolicValueCaught(uint256) ([METRICS])
[FAIL: call didn't revert at a lower depth than cheatcode call depth; counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkSymbolicValueUncaught(uint256) ([METRICS])
Suite result: FAILED. 2 passed; 4 failed; 0 skipped; [ELAPSED]

Ran 18 tests for test/TestFrameExpectRevert.t.sol:TestFrameExpectRevert
[FAIL: next call did not revert as expected; counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkAssumeNoRevertLeavesCountedExpectation(bool) ([METRICS])
[FAIL: incomplete symbolic execution (Stuck): unsupported symbolic execution feature: symbolic vm.expectRevert pending after vm.assumeNoRevert] checkAssumeNoRevertLeavesExpectation(bool) ([METRICS])
[FAIL: call didn't revert at a lower depth than cheatcode call depth; counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkAssumeNoRevertLeavesExpectationThenFails(bool) ([METRICS])
[PASS] checkAssumeNoRevertOnMockedRevert(uint256) ([METRICS])
[PASS] checkAssumeNoRevertThenTestFrameRevert(uint256) ([METRICS])
[FAIL: call didn't revert at a lower depth than cheatcode call depth; counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkAssumeRejectionWithoutFlag(uint256) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkCountedRevertEndsInNestedFrame(bool) ([METRICS])
[PASS] checkCountedRevertEndsInTestFrame(uint256) ([METRICS])
[FAIL: incomplete symbolic execution (Stuck): unsupported symbolic execution feature: symbolic vm.expectRevert pending at an exceptional halt] checkExpectationSettledAtNestedHalt(bool) ([METRICS])
[PASS] checkInternalAssertion(uint256) ([METRICS])
[PASS] checkInternalAssumeRejection(uint256) ([METRICS])
[PASS] checkInternalRevert(uint256,uint256) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkInternalRevertEndsInNestedFrame(bool) ([METRICS])
[FAIL: call didn't revert at a lower depth than cheatcode call depth; counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkInternalRevertWithoutFlag(uint256,uint256) ([METRICS])
[FAIL: Reverter != expected reverter: 0x7FA9385bE102ac3EAc297483Dd6233D62b3e1496 != 0x000000000000000000000000000000000000bEEF; counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkInternalRevertWrongReverter(uint256,uint256) ([METRICS])
[PASS] checkLeftoverCountEndsWithTest(uint256) ([METRICS])
[FAIL: incomplete symbolic execution (Stuck): unsupported symbolic execution feature: symbolic vm.expectRevert pending after a nested revert] checkLeftoverCountMetByNestedCall(bool) ([METRICS])
[PASS] checkUnmetExpectCallEndsWithTest(uint256,uint256) ([METRICS])
Suite result: FAILED. 8 passed; 10 failed; 0 skipped; [ELAPSED]
...
"#]].unordered());
}

#[forgetest_init]
fn symbolic_vm_mock_call_returns_and_reverts(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicMockCall.t.sol",
        r#"
import "forge-std/Test.sol";

interface IMockedTarget {
    function value(uint256 input) external returns (uint256);
}

interface IMockedVoid {
    function doit() external;
}

contract SymbolicMockCall is Test {
    function checkMockCallGivesCodelessCalleeCode(uint256) public {
        address target = address(0xE0A);

        vm.mockCall(target, abi.encodeWithSelector(IMockedVoid.doit.selector), bytes(""));
        assertEq(target.code.length, 1);
        IMockedVoid(target).doit();
    }

    function checkMockCall(uint256) public {
        address target = address(0x1234);

        vm.mockCall(
            target,
            abi.encodeWithSelector(IMockedTarget.value.selector, uint256(1)),
            abi.encode(uint256(99))
        );
        assertEq(IMockedTarget(target).value(1), 99);

        vm.mockCallRevert(
            target,
            abi.encodeWithSelector(IMockedTarget.value.selector, uint256(2)),
            abi.encodeWithSignature("Error(string)", "mocked")
        );
        (bool ok, bytes memory data) =
            target.call(abi.encodeWithSelector(IMockedTarget.value.selector, uint256(2)));
        assertFalse(ok);
        assertGt(data.length, 0);
    }

    function checkMockCallSymbolicCallee(address mocked) public {
        address target = address(0x1234);
        vm.assume(mocked == target);

        vm.mockCall(
            mocked,
            abi.encodeWithSelector(IMockedTarget.value.selector, uint256(1)),
            abi.encode(uint256(99))
        );
        assertEq(IMockedTarget(target).value(1), 99);
    }

    function checkSymbolicCalleeMockMismatch(address mocked) public {
        address target = address(0x1234);

        vm.mockCall(
            mocked,
            abi.encodeWithSelector(IMockedTarget.value.selector, uint256(1)),
            abi.encode(uint256(99))
        );
        (bool ok, bytes memory data) =
            target.call(abi.encodeWithSelector(IMockedTarget.value.selector, uint256(1)));
        uint256 value = data.length == 32 ? abi.decode(data, (uint256)) : 0;
        assertTrue(ok);
        assertEq(value, 99);
    }

    function checkSelectorMockCallsAndClear(uint256 input) public {
        address target = address(0x4567);
        bytes[] memory returnValues = new bytes[](2);
        returnValues[0] = abi.encode(uint256(100));
        returnValues[1] = abi.encode(uint256(200));

        vm.mockCalls(target, abi.encodePacked(IMockedTarget.value.selector), returnValues);
        assertEq(IMockedTarget(target).value(input), 100);
        assertEq(IMockedTarget(target).value(1), 200);
        assertEq(IMockedTarget(target).value(2), 200);

        vm.clearMockedCalls();
        (bool ok, bytes memory data) =
            target.call(abi.encodeWithSelector(IMockedTarget.value.selector, input));
        assertTrue(ok);
        assertEq(data.length, 0);
    }

    function checkMockCallsAcceptsSymbolicData(address mocked, uint256 input) public {
        address target = address(0x4567);
        vm.assume(mocked == target);
        vm.assume(input < type(uint256).max - 2);

        bytes[] memory returnValues = new bytes[](2);
        returnValues[0] = abi.encode(input + 1);
        returnValues[1] = abi.encode(input + 2);

        vm.mockCalls(
            mocked,
            abi.encodeWithSelector(IMockedTarget.value.selector, input),
            returnValues
        );
        assertEq(IMockedTarget(target).value(input), input + 1);
        assertEq(IMockedTarget(target).value(input), input + 2);
        assertEq(IMockedTarget(target).value(input), input + 2);
    }

    function checkMockCallRemockReplacesStaleValue(uint256) public {
        address target = address(0x1234);

        vm.mockCall(
            target,
            abi.encodeWithSelector(IMockedTarget.value.selector, uint256(1)),
            abi.encode(uint256(10))
        );
        assertEq(IMockedTarget(target).value(1), 10);

        // Re-registering the same mock replaces its return value.
        vm.mockCall(
            target,
            abi.encodeWithSelector(IMockedTarget.value.selector, uint256(1)),
            abi.encode(uint256(20))
        );
        assertEq(IMockedTarget(target).value(1), 20);
    }

    // Like Forge, the latest of two mocks with the same calldata answers, even when the
    // calldata is only equal for some inputs.
    function checkAliasedMockLatestWins(uint256 id) public {
        address target = address(0x1234);
        vm.mockCall(target, abi.encodeCall(IMockedTarget.value, (id)), abi.encode(uint256(1)));
        vm.mockCall(target, abi.encodeCall(IMockedTarget.value, (5)), abi.encode(uint256(2)));
        assertEq(IMockedTarget(target).value(id), id == 5 ? 2 : 1);
    }

    function checkAliasedMockEarlierFails(uint256 id) public {
        address target = address(0x1234);
        vm.mockCall(target, abi.encodeCall(IMockedTarget.value, (id)), abi.encode(uint256(1)));
        vm.mockCall(target, abi.encodeCall(IMockedTarget.value, (5)), abi.encode(uint256(2)));
        assertEq(IMockedTarget(target).value(id), 1);
    }

    // Registering a mock again makes it the latest.
    function checkAliasedMockRegisteredAgain(uint256 id) public {
        address target = address(0x1234);
        vm.mockCall(target, abi.encodeCall(IMockedTarget.value, (id)), abi.encode(uint256(1)));
        vm.mockCall(target, abi.encodeCall(IMockedTarget.value, (5)), abi.encode(uint256(2)));
        vm.mockCall(target, abi.encodeCall(IMockedTarget.value, (id)), abi.encode(uint256(7)));
        assertEq(IMockedTarget(target).value(5), id == 5 ? 7 : 2);
    }

    function checkAliasedSelectorMock(bytes4 selector) public {
        address target = address(0x1234);
        vm.mockCall(target, abi.encodePacked(selector), abi.encode(uint256(1)));
        vm.mockCall(target, abi.encodePacked(IMockedTarget.value.selector), abi.encode(uint256(2)));
        assertEq(IMockedTarget(target).value(3), 2);
    }

    // A later mock replaces the queue of an earlier `vm.mockCalls` with the same calldata.
    function checkAliasedMockCallsQueue(uint256 id) public {
        address target = address(0x1234);
        bytes[] memory data = new bytes[](2);
        data[0] = abi.encode(uint256(1));
        data[1] = abi.encode(uint256(2));
        vm.mockCalls(target, abi.encodeCall(IMockedTarget.value, (id)), data);
        vm.mockCall(target, abi.encodeCall(IMockedTarget.value, (5)), abi.encode(uint256(3)));
        assertEq(IMockedTarget(target).value(id), id == 5 ? 3 : 1);
        assertEq(IMockedTarget(target).value(id), id == 5 ? 3 : 2);
    }
}
"#,
    );

    assert_symbolic_witness(cmd.args(symbolic_test("checkAliased")))
        .failure()
        .stdout_eq(str![[r#"
[COMPILING_FILES] with [SOLC_VERSION]
[SOLC_VERSION] [ELAPSED]
Compiler run successful!

Ran 5 tests for test/SymbolicMockCall.t.sol:SymbolicMockCall
[PASS] checkAliasedMockCallsQueue(uint256) ([METRICS])
[FAIL: assertion failed: 2 != 1; counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkAliasedMockEarlierFails(uint256) ([METRICS])
[PASS] checkAliasedMockLatestWins(uint256) ([METRICS])
[PASS] checkAliasedMockRegisteredAgain(uint256) ([METRICS])
[PASS] checkAliasedSelectorMock(bytes4) ([METRICS])
Suite result: FAILED. 4 passed; 1 failed; 0 skipped; [ELAPSED]

Ran 1 test suite [ELAPSED]: 4 tests passed, 1 failed, 0 skipped (5 total tests)
...
"#]]);

    assert_symbolic_witness(cmd.forge_fuse().args(symbolic_test("checkMockCall")))
        .success()
        .stdout_eq(str![[r#"
...
Ran 5 tests for test/SymbolicMockCall.t.sol:SymbolicMockCall
[PASS] checkMockCall(uint256) ([METRICS])
[PASS] checkMockCallGivesCodelessCalleeCode(uint256) ([METRICS])
[PASS] checkMockCallRemockReplacesStaleValue(uint256) ([METRICS])
[PASS] checkMockCallSymbolicCallee(address) ([METRICS])
[PASS] checkMockCallsAcceptsSymbolicData(address,uint256) ([METRICS])
Suite result: ok. 5 passed; 0 failed; 0 skipped; [ELAPSED]
...
"#]]);

    assert_symbolic_witness(
        prj.forge_command().args(symbolic_test("checkSelectorMockCallsAndClear")),
    )
    .success()
    .stdout_eq(str![[r#"
...
Ran 1 test for test/SymbolicMockCall.t.sol:SymbolicMockCall
[PASS] checkSelectorMockCallsAndClear(uint256) ([METRICS])
Suite result: ok. 1 passed; 0 failed; 0 skipped; [ELAPSED]
...
"#]]);

    assert_symbolic_witness(
        prj.forge_command().args(symbolic_test("checkMockCallsAcceptsSymbolicData")),
    )
    .success()
    .stdout_eq(str![[r#"
...
Ran 1 test for test/SymbolicMockCall.t.sol:SymbolicMockCall
[PASS] checkMockCallsAcceptsSymbolicData(address,uint256) ([METRICS])
Suite result: ok. 1 passed; 0 failed; 0 skipped; [ELAPSED]
...
"#]]);

    assert_symbolic_witness(prj.forge_command().args(symbolic_test("checkSymbolicCalleeMockMismatch")))
    .failure()
    .stdout_eq(str![[r#"
...
Ran 1 test for test/SymbolicMockCall.t.sol:SymbolicMockCall
[FAIL: assertion failed: 0 != 99; counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkSymbolicCalleeMockMismatch(address) ([METRICS])
Suite result: FAILED. 0 passed; 1 failed; 0 skipped; [ELAPSED]
...
"#]]);

    assert_symbolic_witness(
        prj.forge_command().args(symbolic_test("checkMockCallRemockReplacesStaleValue")),
    )
    .success()
    .stdout_eq(str![[r#"
...
Ran 1 test for test/SymbolicMockCall.t.sol:SymbolicMockCall
[PASS] checkMockCallRemockReplacesStaleValue(uint256) ([METRICS])
Suite result: ok. 1 passed; 0 failed; 0 skipped; [ELAPSED]
...
"#]]);
}

// Like Forge's ABI decoding, cheatcodes that compare an address take the low 160 bits of its word.
#[forgetest_init]
fn symbolic_vm_compared_addresses_ignore_higher_bits(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicAddressWord.t.sol",
        r#"
import "forge-std/Test.sol";

contract Child {}

contract Target {
    event Hit();

    uint256 public value = 1;

    function hit() external {
        emit Hit();
    }

    function fail() external pure {
        revert();
    }

    function create() external {
        new Child();
    }
}

contract SymbolicAddressWord is Test {
    event Hit();

    uint256 constant HIGH_BIT = 1 << 200;

    Target target = new Target();
    uint256 word = HIGH_BIT + uint160(address(target));
    bytes data = abi.encodeWithSignature("value()");

    function cheat(bytes memory input) internal returns (bytes memory output) {
        bool ok;
        (ok, output) = address(vm).call(input);
        assertTrue(ok);
    }

    function checkExpectations() public {
        cheat(abi.encodeWithSignature("expectCall(address,bytes)", word, data));
        target.value();
        cheat(abi.encodeWithSignature("expectEmit(address)", word));
        emit Hit();
        target.hit();
        cheat(abi.encodeWithSignature("expectRevert(address)", word));
        target.fail();
        cheat(abi.encodeWithSignature("expectCreate(bytes,address)", type(Child).runtimeCode, word));
        target.create();
    }

    function checkForbiddenCall() public {
        cheat(abi.encodeWithSignature("expectCall(address,bytes,uint64)", word, data, 0));
        target.value();
    }

    function checkMocks() public {
        cheat(abi.encodeWithSignature("mockCall(address,bytes,bytes)", word, data, abi.encode(2)));
        assertEq(target.value(), 2);
        bytes[] memory values = new bytes[](1);
        values[0] = abi.encode(3);
        cheat(abi.encodeWithSignature("mockCalls(address,bytes,bytes[])", word, data, values));
        assertEq(target.value(), 3);
    }

    function checkAccesses(address account) public {
        vm.assume(account == address(target));
        vm.record();
        target.value();
        bytes memory slots = cheat(abi.encodeWithSignature("accesses(address)", HIGH_BIT + uint160(account)));
        (bytes32[] memory reads,) = abi.decode(slots, (bytes32[], bytes32[]));
        assertEq(reads.length, 1);
    }
}
"#,
    );

    assert_symbolic_witness(cmd.args(symbolic_contract("^SymbolicAddressWord$")))
        .failure()
        .stdout_eq(str![[r#"
...
Ran 4 tests for test/SymbolicAddressWord.t.sol:SymbolicAddressWord
[PASS] checkAccesses(address) ([METRICS])
[PASS] checkExpectations() ([METRICS])
[FAIL: expected call to 0x5615dEB798BB3E4dFa0139dFa1b3D433Cc23b72f with data 0x3fa4f245 to be called 0 times, but was called 1 time; counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkForbiddenCall() ([METRICS])
[PASS] checkMocks() ([METRICS])
Suite result: FAILED. 3 passed; 1 failed; 0 skipped; [ELAPSED]
...
"#]]);
}

#[forgetest_init]
fn symbolic_vm_record_accesses_tracks_symbolic_slots(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicRecordAccesses.t.sol",
        r#"
import "forge-std/Test.sol";

contract SymbolicRevertingStorageTarget {
    function storeThenRevert(bytes32 slot, bytes32 stored) external {
        assembly {
            sstore(slot, stored)
        }
        revert();
    }

    function loadTwiceThenStore(bytes32 slot) external {
        assembly {
            sstore(slot, add(sload(slot), sload(slot)))
        }
    }
}

contract SymbolicRecordAccesses is Test {
    function checkRecordAccesses(bytes32 slot, bytes32 stored) public {
        vm.record();

        bytes32 loadedSlot;
        assembly {
            sstore(slot, stored)
            loadedSlot := sload(slot)
        }

        (bytes32[] memory reads, bytes32[] memory writes) = vm.accesses(address(this));
        assertEq(loadedSlot, stored);
        assertEq(reads.length, 2);
        assertEq(writes.length, 1);
        assertEq(reads[0], slot);
        assertEq(reads[1], slot);
        assertEq(writes[0], slot);

        vm.stopRecord();
    }

    function checkRecordAccessesSymbolicTarget(address target, bytes32 slot, bytes32 stored) public {
        vm.assume(target == address(this));
        vm.record();

        bytes32 loadedSlot;
        assembly {
            sstore(slot, stored)
            loadedSlot := sload(slot)
        }

        (bytes32[] memory reads, bytes32[] memory writes) = vm.accesses(target);
        assertEq(loadedSlot, stored);
        assertEq(reads.length, 2);
        assertEq(writes.length, 1);
        assertEq(reads[0], slot);
        assertEq(reads[1], slot);
        assertEq(writes[0], slot);

        vm.stopRecord();
    }

    function checkRecordAccessesSymbolicTargetBranches(address target, bytes32 slot, bytes32 stored) public {
        address other = address(0xBEEF);
        vm.assume(target == address(this) || target == other);
        vm.record();

        bytes32 loadedSlot;
        assembly {
            sstore(slot, stored)
            loadedSlot := sload(slot)
        }

        (bytes32[] memory reads, bytes32[] memory writes) = vm.accesses(target);
        assertEq(loadedSlot, stored);
        if (target == address(this)) {
            assertEq(reads.length, 2);
            assertEq(writes.length, 1);
            assertEq(reads[0], slot);
            assertEq(reads[1], slot);
            assertEq(writes[0], slot);
        } else {
            assertEq(reads.length, 0);
            assertEq(writes.length, 0);
        }

        vm.stopRecord();
    }

    function testRecordRevertedChildAccesses() public {
        recordRevertedChildAccesses();
    }

    function checkRecordAccessesRevertedChild() public {
        recordRevertedChildAccesses();
    }

    function recordRevertedChildAccesses() internal {
        SymbolicRevertingStorageTarget target = new SymbolicRevertingStorageTarget();
        bytes32 slot = bytes32(uint256(7));

        vm.record();
        (bool ok,) = address(target).call(
            abi.encodeCall(target.storeThenRevert, (slot, bytes32(uint256(1))))
        );
        assertFalse(ok);

        (bytes32[] memory reads, bytes32[] memory writes) = vm.accesses(address(target));
        assertEq(reads.length, 1);
        assertEq(writes.length, 1);
        assertEq(reads[0], slot);
        assertEq(writes[0], slot);
    }

    function testRecordRepeatedAndStaticAccesses() public {
        recordRepeatedAndStaticAccesses();
    }

    function checkRecordAccessesRepeatedAndStatic() public {
        recordRepeatedAndStaticAccesses();
    }

    // Like Forge, every access is recorded, including the write of an `SSTORE` that halts in a
    // static call.
    function recordRepeatedAndStaticAccesses() internal {
        SymbolicRevertingStorageTarget target = new SymbolicRevertingStorageTarget();
        bytes32 slot = bytes32(uint256(7));

        vm.record();
        (bool ok,) = address(target).staticcall(abi.encodeCall(target.loadTwiceThenStore, (slot)));
        assertFalse(ok);

        (bytes32[] memory reads, bytes32[] memory writes) = vm.accesses(address(target));
        assertEq(reads.length, 3);
        assertEq(writes.length, 1);
        assertEq(reads[0], slot);
        assertEq(reads[1], slot);
        assertEq(reads[2], slot);
        assertEq(writes[0], slot);
    }
}
"#,
    );

    cmd.args(["test", "--match-test", "testRecord"]).assert_success();
    cmd.forge_fuse();

    assert_symbolic_witness(cmd.args(symbolic_test("checkRecordAccesses"))).success().stdout_eq(
        str![[r#"
...
Ran 5 tests for test/SymbolicRecordAccesses.t.sol:SymbolicRecordAccesses
[PASS] checkRecordAccesses(bytes32,bytes32) ([METRICS])
[PASS] checkRecordAccessesRepeatedAndStatic() ([METRICS])
[PASS] checkRecordAccessesRevertedChild() ([METRICS])
[PASS] checkRecordAccessesSymbolicTarget(address,bytes32,bytes32) ([METRICS])
[PASS] checkRecordAccessesSymbolicTargetBranches(address,bytes32,bytes32) ([METRICS])
Suite result: ok. 5 passed; 0 failed; 0 skipped; [ELAPSED]
...
"#]],
    );
}

#[forgetest_init]
fn symbolic_vm_bound_invalid_range_fails_without_stuck(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicBoundInvalid.t.sol",
        r#"
import "forge-std/Test.sol";

contract SymbolicBoundInvalid is Test {
    function checkInvalidUnsignedBound(uint256 x) public {
        vm.bound(x, 12, 10);
    }

    function checkInvalidSignedBound(int256 x) public {
        vm.bound(x, 3, -3);
    }

    function checkConstantBoundReachesInnerValues() public {
        uint256 bounded = vm.bound(uint256(5), uint256(0), uint256(10));
        assertTrue(bounded == 0 || bounded == 10);
    }

    function checkConstantSignedBoundReachesInnerValues() public {
        int256 bounded = vm.bound(int256(5), int256(-10), int256(10));
        assertTrue(bounded == -10 || bounded == 10);
    }

    function checkCaughtBoundPayload() public {
        try vm.bound(uint256(11), 0, 10) returns (uint256) {
            assert(false);
        } catch (bytes memory data) {
            assertEq(
                data,
                abi.encodeWithSignature(
                    "CheatcodeError(string)", "vm.bound: cannot bound 11 in [0, 10] range"
                )
            );
        }
    }

    // An out-of-range value reverts the cheatcode call; an in-range value continues.
    function checkCaughtOutOfRangeBound(uint256 x) public view {
        try vm.bound(x, 0, 10) returns (uint256 bounded) {
            assert(x <= 10 && bounded <= 10 && bounded != x);
        } catch {
            assert(x > 10);
        }
    }
}
"#,
    );

    // The concrete replay draws the bounded value from Forge's RNG, so pin the seed.
    assert_symbolic_witness(cmd.args([
        "test",
        "--symbolic",
        "--match-contract",
        "SymbolicBoundInvalid",
        "--fuzz-seed",
        "1",
    ]))
    .failure()
    .stdout_eq(str![[r#"
...
Ran 6 tests for test/SymbolicBoundInvalid.t.sol:SymbolicBoundInvalid
[PASS] checkCaughtBoundPayload() ([METRICS])
[FAIL: incomplete symbolic execution (Stuck): unsupported symbolic execution feature: symbolic vm.bound revert payload] checkCaughtOutOfRangeBound(uint256) ([METRICS])
[FAIL: assertion failed; counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkConstantBoundReachesInnerValues() ([METRICS])
[FAIL: assertion failed; counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkConstantSignedBoundReachesInnerValues() ([METRICS])
[FAIL: vm.bound: cannot bound 0 in [3, -3] range; counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkInvalidSignedBound(int256) ([METRICS])
[FAIL: vm.bound: cannot bound 0 in [12, 10] range; counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkInvalidUnsignedBound(uint256) ([METRICS])
Suite result: FAILED. 1 passed; 5 failed; 0 skipped; [ELAPSED]
...
"#]]);
}

#[forgetest_init]
fn symbolic_vm_assume_no_revert_filters_revert_matches(prj: _, cmd: _) {
    prj.update_config(|config| config.invariant.runs = 0);

    prj.add_test(
        "SymbolicAssumeNoRevertFilters.t.sol",
        r#"
import "forge-std/Test.sol";

interface SymbolicVm {
    struct PotentialRevert {
        address reverter;
        bool partialMatch;
        bytes revertData;
    }

    function assume(bool condition) external pure;
    function assumeNoRevert() external pure;
    function assumeNoRevert(PotentialRevert calldata potentialRevert) external pure;
    function assumeNoRevert(PotentialRevert[] calldata potentialReverts) external pure;
}

error Expected(uint256 value);
error Other(uint256 value);

contract SymbolicAssumeNoRevertFilterTarget {
    function onlyExpected(uint256 x) external pure {
        if (x == 7) revert Expected(7);
    }

    function twoReverts(uint256 x) external pure {
        if (x == 7) revert Expected(x);
        if (x == 9) revert Other(x);
    }

    function anyExpected(uint256 x) external pure {
        revert Expected(x);
    }

    function message() external pure {
        revert("message");
    }
}

contract SymbolicAssumeNoRevertRevertingCreate {
    constructor(uint256 x) {
        if (x == 7) revert Expected(7);
    }
}

contract SymbolicAssumeNoRevertOtherTarget {
    function onlyExpected(uint256 x) external pure {
        if (x == 7) revert Expected(7);
    }

    function callOther(SymbolicAssumeNoRevertFilterTarget target) external view {
        target.anyExpected(7);
    }
}

contract SymbolicAssumeNoRevertCatchingCreate {
    constructor(SymbolicAssumeNoRevertFilterTarget target) {
        try target.onlyExpected(7) {} catch {}
    }
}

contract SymbolicAssumeNoRevertPendingCreate {
    constructor() {
        SymbolicVm(address(0x7109709ECfa91a80626fF3989D68f67F5b1DD12D)).assumeNoRevert();
        revert Expected(7);
    }
}

contract SymbolicAssumeNoRevertInCall {
    function set() external {
        SymbolicVm(address(0x7109709ECfa91a80626fF3989D68f67F5b1DD12D)).assumeNoRevert();
    }
}

contract SymbolicAssumeNoRevertFilters is Test {
    SymbolicAssumeNoRevertFilterTarget target;
    SymbolicAssumeNoRevertOtherTarget other;
    SymbolicVm symbolicVm = SymbolicVm(VM_ADDRESS);

    function setUp() public {
        target = new SymbolicAssumeNoRevertFilterTarget();
        other = new SymbolicAssumeNoRevertOtherTarget();
    }

    function checkAssumeNoRevertExactFilterPrunes(uint256 x) public {
        symbolicVm.assumeNoRevert(SymbolicVm.PotentialRevert({
            reverter: address(target),
            partialMatch: false,
            revertData: abi.encodeWithSelector(Expected.selector, uint256(7))
        }));

        target.onlyExpected(x);
        assertTrue(x != 7);
    }

    function checkAssumeNoRevertArrayFilterPrunes(uint256 x) public {
        SymbolicVm.PotentialRevert[] memory filters = new SymbolicVm.PotentialRevert[](2);
        filters[0] = SymbolicVm.PotentialRevert({
            reverter: address(target),
            partialMatch: true,
            revertData: abi.encodeWithSelector(Expected.selector)
        });
        filters[1] = SymbolicVm.PotentialRevert({
            reverter: address(target),
            partialMatch: false,
            revertData: abi.encodeWithSelector(Other.selector, uint256(9))
        });
        symbolicVm.assumeNoRevert(filters);

        target.twoReverts(x);
        assertTrue(x != 7 && x != 9);
    }

    function checkAssumeNoRevertCaughtFails(uint256 x) public {
        vm.assumeNoRevert();
        (bool ok,) = address(target).call(abi.encodeWithSelector(target.onlyExpected.selector, x));
        assertTrue(ok);
    }

    function checkAssumeNoRevertFilteredCaughtFails(uint256 x) public {
        symbolicVm.assumeNoRevert(SymbolicVm.PotentialRevert({
            reverter: address(target),
            partialMatch: false,
            revertData: abi.encodeWithSelector(Expected.selector, uint256(7))
        }));

        (bool ok,) = address(target).call(abi.encodeWithSelector(target.onlyExpected.selector, x));
        assertTrue(ok);
    }

    function checkAssumeNoRevertCaughtReturnsMagic(uint256 x) public {
        vm.assumeNoRevert();
        (bool ok, bytes memory data) =
            address(target).call(abi.encodeWithSelector(target.onlyExpected.selector, x));
        assertTrue(ok || keccak256(data) == keccak256("FOUNDRY::ASSUME"));
    }

    function checkAssumeNoRevertSkipsCreate(uint256 x) public {
        vm.assumeNoRevert();
        try new SymbolicAssumeNoRevertRevertingCreate(x) {} catch (bytes memory data) {
            assertTrue(keccak256(data) == keccak256(abi.encodeWithSelector(Expected.selector, uint256(7))));
        }
        (bool ok, bytes memory callData) =
            address(target).call(abi.encodeWithSelector(target.onlyExpected.selector, x));
        assertTrue(ok || keccak256(callData) == keccak256("FOUNDRY::ASSUME"));
    }

    function checkAssumeNoRevertAmbiguousMatchIncomplete(uint256 x) public {
        symbolicVm.assumeNoRevert(SymbolicVm.PotentialRevert({
            reverter: address(target),
            partialMatch: false,
            revertData: abi.encodeWithSelector(Expected.selector, uint256(7))
        }));

        target.anyExpected(x);
    }

    function checkAssumeNoRevertWrongDataFails(uint256 x) public {
        symbolicVm.assume(x == 9);
        symbolicVm.assumeNoRevert(SymbolicVm.PotentialRevert({
            reverter: address(target),
            partialMatch: false,
            revertData: abi.encodeWithSelector(Other.selector, uint256(8))
        }));

        (bool ok, bytes memory data) =
            address(target).call(abi.encodeWithSelector(target.twoReverts.selector, x));
        assertTrue(ok || keccak256(data) == keccak256("FOUNDRY::ASSUME"));
    }

    function checkAssumeNoRevertWrongReverterFails(uint256 x) public {
        symbolicVm.assume(x == 7);
        symbolicVm.assumeNoRevert(SymbolicVm.PotentialRevert({
            reverter: address(other),
            partialMatch: true,
            revertData: abi.encodeWithSelector(Expected.selector)
        }));

        (bool ok,) = address(target).call(abi.encodeWithSelector(target.onlyExpected.selector, x));
        assertTrue(ok);
    }

    // Like Forge, a partial match compares only the selector.
    function checkAssumeNoRevertPartialDataCaughtFails(uint256 x) public {
        symbolicVm.assume(x != 8);
        symbolicVm.assumeNoRevert(SymbolicVm.PotentialRevert({
            reverter: address(target),
            partialMatch: true,
            revertData: abi.encodeWithSelector(Expected.selector, uint256(8))
        }));

        (, bytes memory data) =
            address(target).call(abi.encodeWithSelector(target.anyExpected.selector, x));
        assertTrue(keccak256(data) != keccak256("FOUNDRY::ASSUME"));
    }

    // Like Forge, a partial match also accepts the whole message of a string reason.
    function checkAssumeNoRevertPartialMessageCaughtFails(uint256) public {
        symbolicVm.assumeNoRevert(SymbolicVm.PotentialRevert({
            reverter: address(target),
            partialMatch: true,
            revertData: bytes("message")
        }));

        (, bytes memory data) = address(target).call(abi.encodeCall(target.message, ()));
        assertTrue(keccak256(data) != keccak256("FOUNDRY::ASSUME"));
    }

    // Like Forge, the filter names the first contract that reverted inside the call, not the callee.
    function filterNestedRevert(address reverter) internal {
        bytes memory reason = abi.encodeWithSelector(Expected.selector, uint256(7));
        symbolicVm.assumeNoRevert(SymbolicVm.PotentialRevert(reverter, false, reason));
        try other.callOther(target) {} catch (bytes memory data) {
            assertEq(data, reason);
        }
    }

    function checkAssumeNoRevertNestedReverterFilterCaughtFails(uint256) public {
        filterNestedRevert(address(target));
    }

    function checkAssumeNoRevertCalleeFilterSkipsNestedRevert(uint256) public {
        filterNestedRevert(address(other));
    }

    function checkFirstReverterSurvivesCreate(uint256 x) public {
        symbolicVm.assumeNoRevert(SymbolicVm.PotentialRevert({
            reverter: address(this),
            partialMatch: true,
            revertData: abi.encodeWithSignature("Panic(uint256)", uint256(1))
        }));
        new SymbolicAssumeNoRevertCatchingCreate(target);
        if (x == 7) assert(false);
    }

    function checkConstructorAssumptionRemainsPending() public {
        try new SymbolicAssumeNoRevertPendingCreate() {} catch (bytes memory data) {
            target.onlyExpected(0);
            assertTrue(keccak256(data) == keccak256(abi.encodeWithSelector(Expected.selector, uint256(7))));
        }
    }

    function checkChildAssumptionClears(uint256 x) public {
        new SymbolicAssumeNoRevertInCall().set();
        if (x == 7) assert(false);
    }
}

contract SymbolicAssumeNoRevertHandler {
    uint256 public value;

    function set(uint256 x) external {
        value = x;
    }
}

contract SymbolicAssumeNoRevertPredicate is Test {
    SymbolicAssumeNoRevertFilterTarget target;
    SymbolicAssumeNoRevertHandler handler;

    function setUp() public {
        target = new SymbolicAssumeNoRevertFilterTarget();
        handler = new SymbolicAssumeNoRevertHandler();
        targetContract(address(handler));
    }

    /// forge-config: default.symbolic.invariant_depth = 1
    function invariant_assumeNoRevertInPredicateBreaks() public view {
        uint256 value = handler.value();
        vm.assumeNoRevert();
        target.onlyExpected(value);
    }
}
"#,
    );

    assert_symbolic_witness(cmd.args(symbolic_test("^checkAssumeNoRevert(.*Prunes|CaughtReturnsMagic|SkipsCreate|CalleeFilterSkipsNestedRevert)\\(")))
    .success()
    .stdout_eq(str![[r#"
...
Ran 5 tests for test/SymbolicAssumeNoRevertFilters.t.sol:SymbolicAssumeNoRevertFilters
[PASS] checkAssumeNoRevertArrayFilterPrunes(uint256) ([METRICS])
[PASS] checkAssumeNoRevertCalleeFilterSkipsNestedRevert(uint256) ([METRICS])
[PASS] checkAssumeNoRevertCaughtReturnsMagic(uint256) ([METRICS])
[PASS] checkAssumeNoRevertExactFilterPrunes(uint256) ([METRICS])
[PASS] checkAssumeNoRevertSkipsCreate(uint256) ([METRICS])
Suite result: ok. 5 passed; 0 failed; 0 skipped; [ELAPSED]
...
"#]]);

    assert_symbolic_witness(cmd.forge_fuse().args(symbolic_test("^checkAssumeNoRevert(Caught|FilteredCaught|NestedReverterFilterCaught|PartialDataCaught|PartialMessageCaught|WrongData|WrongReverter)Fails\\(")))
    .failure()
    .stdout_eq(
        str![[r#"
...
Ran 7 tests for test/SymbolicAssumeNoRevertFilters.t.sol:SymbolicAssumeNoRevertFilters
[FAIL: assertion failed; counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkAssumeNoRevertCaughtFails(uint256) ([METRICS])
[FAIL: assertion failed; counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkAssumeNoRevertFilteredCaughtFails(uint256) ([METRICS])
[FAIL: assertion failed: 0x464f554e4452593a3a415353554d45 != 0x080982c60000000000000000000000000000000000000000000000000000000000000007; counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkAssumeNoRevertNestedReverterFilterCaughtFails(uint256) ([METRICS])
[FAIL: assertion failed; counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkAssumeNoRevertPartialDataCaughtFails(uint256) ([METRICS])
[FAIL: assertion failed; counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkAssumeNoRevertPartialMessageCaughtFails(uint256) ([METRICS])
[FAIL: assertion failed; counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkAssumeNoRevertWrongDataFails(uint256) ([METRICS])
[FAIL: assertion failed; counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkAssumeNoRevertWrongReverterFails(uint256) ([METRICS])
Suite result: FAILED. 0 passed; 7 failed; 0 skipped; [ELAPSED]
...
"#]]
        .unordered(),
    );

    assert_symbolic_witness(cmd.forge_fuse().args(symbolic_test("^check(FirstReverterSurvivesCreate|ConstructorAssumptionRemainsPending|ChildAssumptionClears)\\(")))
    .failure()
    .stdout_eq(str![[r#"
...
Ran 3 tests for test/SymbolicAssumeNoRevertFilters.t.sol:SymbolicAssumeNoRevertFilters
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkChildAssumptionClears(uint256) ([METRICS])
[PASS] checkConstructorAssumptionRemainsPending() ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkFirstReverterSurvivesCreate(uint256) ([METRICS])
Suite result: FAILED. 1 passed; 2 failed; 0 skipped; [ELAPSED]
...
"#]]);

    // Like Forge, an invariant predicate that reverts with `FOUNDRY::ASSUME` is broken, and an
    // ambiguous symbolic match is reported as incomplete instead of being narrowed.
    assert_symbolic_witness(cmd.forge_fuse().args(symbolic_test("^(invariant_assumeNoRevertInPredicateBreaks|checkAssumeNoRevertAmbiguousMatchIncomplete)\\(")))
    .failure()
    .stdout_eq(
        str![[r#"
...
Ran 1 test for test/SymbolicAssumeNoRevertFilters.t.sol:SymbolicAssumeNoRevertFilters
[FAIL: incomplete symbolic execution (Stuck): unsupported symbolic execution feature: ambiguous symbolic vm.assumeNoRevert match] checkAssumeNoRevertAmbiguousMatchIncomplete(uint256) ([METRICS])
Suite result: FAILED. 0 passed; 1 failed; 0 skipped; [ELAPSED]

Ran 1 test for test/SymbolicAssumeNoRevertFilters.t.sol:SymbolicAssumeNoRevertPredicate
[FAIL: FOUNDRY::ASSUME]
	[Sequence] (original: 1, shrunk: 1)
		[SENDER] [SENDER] calldata=set(uint256) [ARGS]
 invariant_assumeNoRevertInPredicateBreaks() ([METRICS])
Suite result: FAILED. 0 passed; 1 failed; 0 skipped; [ELAPSED]
...
"#]]
        .unordered(),
    );
}

#[forgetest_init]
fn storage_hook_cheatcodes_concrete_and_symbolic(prj: _, cmd: _) {
    prj.add_test(
        "StorageHooks.t.sol",
        r#"
import "forge-std/Test.sol";

interface StorageHookVm {
    function registerSloadHook(address target, bytes4 callback) external;
    function registerSstoreHook(address target, bytes4 callback) external;
}

contract StorageHookTarget {
    event Stored(uint256 value);

    uint256 public value;
    mapping(address => uint256) public balances;

    function store(uint256 newValue) external {
        value = newValue;
    }

    function storeTwice(uint256 first, uint256 second) external {
        value = first;
        value = second;
    }

    function storeAndRevert(uint256 newValue) external {
        value = newValue;
        revert("target revert");
    }

    function setBalance(address account, uint256 newValue) external {
        balances[account] = newValue;
    }

    function storeAndEmit(uint256 newValue) external {
        value = newValue;
        emit Stored(newValue);
    }

    function storeAfterReturningCall(address returner, uint256 newValue)
        external
        returns (uint256 returnDataSize)
    {
        (bool ok,) = returner.staticcall(abi.encodeWithSignature("answer()"));
        require(ok);
        assembly {
            sstore(0, newValue)
            returnDataSize := returndatasize()
        }
    }
}

contract StorageHookReturner {
    function answer() external pure returns (uint256) {
        return 42;
    }
}

contract StorageHookGasProbe {
    function readCost(StorageHookTarget target) external view returns (uint256) {
        uint256 gasBefore = gasleft();
        target.value();
        return gasBefore - gasleft();
    }
}

contract StorageHookDepthTarget {
    uint256 public value;

    function recurse(uint256 remaining) external returns (bool) {
        if (remaining == 0) {
            return value == 0;
        }
        (bool ok, bytes memory data) =
            address(this).call(abi.encodeCall(this.recurse, (remaining - 1)));
        return ok && abi.decode(data, (bool));
    }
}

contract StorageHookCaller {
    function store(StorageHookTarget target, uint256 newValue) external {
        target.store(newValue);
    }
}

contract StorageHookImplementation {
    function store(uint256 newValue) external {
        assembly {
            sstore(0, newValue)
        }
    }
}

contract StorageHookProxy {
    address immutable implementation;

    constructor(address implementation_) {
        implementation = implementation_;
    }

    function store(uint256 newValue) external {
        (bool ok, bytes memory data) =
            implementation.delegatecall(abi.encodeCall(StorageHookImplementation.store, (newValue)));
        if (!ok) {
            assembly {
                revert(add(data, 32), mload(data))
            }
        }
    }
}

contract ConstructorStorageHook {
    StorageHookVm constant hookVm =
        StorageHookVm(address(uint160(uint256(keccak256("hevm cheat code")))));

    uint256 public ghostValue;

    constructor(address target) {
        hookVm.registerSstoreHook(target, ConstructorStorageHook.onStore.selector);
    }

    function onStore(address, bytes32, bytes32, bytes32 newValue) external {
        require(msg.sender == address(hookVm), "only storage hook");
        ghostValue = uint256(newValue);
    }

    function registerThenRevert(address target) external {
        hookVm.registerSstoreHook(target, ConstructorStorageHook.onStore.selector);
        revert("after registration");
    }
}

contract ConstructorStoreTarget {
    uint256 public value;

    constructor(uint256 newValue) {
        value = newValue;
    }
}

contract StorageHooksTest is Test {
    event Stored(uint256 value);
    event CallbackObserved(uint256 value);

    StorageHookVm constant hookVm =
        StorageHookVm(address(uint160(uint256(keccak256("hevm cheat code")))));

    address constant FINAL_OPCODE_TARGET = address(0xBEEF);
    address constant TRACE_SUCCESS_TARGET = address(0xA11CE);
    address constant TRACE_REVERT_TARGET = address(0xB0B);
    address constant EXISTING_ACCOUNT = address(0xCAFE);

    StorageHookTarget target;
    StorageHookTarget mappingTarget;
    StorageHookTarget baseStateTarget;
    StorageHookTarget unregisteredTarget;
    StorageHookCaller caller;
    StorageHookProxy proxy;
    StorageHookReturner returner;
    StorageHookTarget coldReadTarget;

    uint256 ghostValue;
    bytes32 lastSlot;
    address lastAccount;
    uint256 loadCount;
    uint256 recursiveHookCalls;
    uint256 mappingGhost;
    uint256 baseStateGhost;

    modifier onlyStorageHook() {
        require(msg.sender == address(hookVm), "only storage hook");
        _;
    }

    function setUp() public {
        target = new StorageHookTarget();
        mappingTarget = new StorageHookTarget();
        baseStateTarget = new StorageHookTarget();
        unregisteredTarget = new StorageHookTarget();
        caller = new StorageHookCaller();
        proxy = new StorageHookProxy(address(new StorageHookImplementation()));
        returner = new StorageHookReturner();
        hookVm.registerSloadHook(address(target), this.onLoad.selector);
        hookVm.registerSstoreHook(address(target), this.onStore.selector);
        hookVm.registerSstoreHook(address(mappingTarget), this.onMappingStore.selector);
        hookVm.registerSstoreHook(address(baseStateTarget), this.onBaseStateStore.selector);
        baseStateTarget.setBalance(EXISTING_ACCOUNT, 5);
        hookVm.registerSstoreHook(address(proxy), this.onStore.selector);
        vm.etch(FINAL_OPCODE_TARGET, hex"600035600055");
        hookVm.registerSstoreHook(FINAL_OPCODE_TARGET, this.branchingStoreHook.selector);
        vm.etch(TRACE_SUCCESS_TARGET, hex"6001600055600260015500");
        vm.etch(TRACE_REVERT_TARGET, hex"6001600055600260015500");
        hookVm.registerSstoreHook(TRACE_SUCCESS_TARGET, this.noopStoreHook.selector);
        hookVm.registerSstoreHook(TRACE_REVERT_TARGET, this.revertingStoreHook.selector);
    }

    function onLoad(address account, bytes32 slot, bytes32 value) external onlyStorageHook {
        lastAccount = account;
        lastSlot = slot;
        ghostValue = uint256(value);
        loadCount++;
    }

    function onLoadReadingColdSlot(address, bytes32, bytes32) external view onlyStorageHook {
        coldReadTarget.value();
    }

    function onStore(address account, bytes32 slot, bytes32, bytes32 newValue)
        external
        onlyStorageHook
    {
        lastAccount = account;
        lastSlot = slot;
        ghostValue = uint256(newValue);
    }

    function onStoreWithInstrumentation(address, bytes32, bytes32, bytes32 newValue)
        external
        onlyStorageHook
    {
        emit CallbackObserved(uint256(newValue));
        ghostValue = returner.answer();
    }

    function onStoreWithRecording(address, bytes32, bytes32, bytes32 newValue)
        external
        onlyStorageHook
    {
        emit CallbackObserved(uint256(newValue));
        // The expectation ends with the callback, so exceeding its count fails nothing.
        vm.expectCall(address(returner), "", 0);
        ghostValue = returner.answer();
    }

    function onMappingStore(address, bytes32, bytes32 oldValue, bytes32 newValue)
        external
        onlyStorageHook
    {
        unchecked {
            mappingGhost = mappingGhost - uint256(oldValue) + uint256(newValue);
        }
    }

    function onBaseStateStore(address, bytes32, bytes32 oldValue, bytes32 newValue)
        external
        onlyStorageHook
    {
        unchecked {
            baseStateGhost = baseStateGhost - uint256(oldValue) + uint256(newValue);
        }
    }

    function testConcreteArgumentsAndRollback() public {
        target.store(7);
        assertEq(ghostValue, 7);
        assertEq(lastAccount, address(target));
        assertEq(lastSlot, bytes32(0));

        assertEq(target.value(), 7);
        assertEq(loadCount, 1);
        assertEq(ghostValue, 7);

        (bool ok,) = address(target).call(abi.encodeCall(target.storeAndRevert, (11)));
        assertFalse(ok);
        assertEq(ghostValue, 7);
        assertEq(target.value(), 7);

        target.storeTwice(9, 12);
        assertEq(ghostValue, 12);

        caller.store(target, 15);
        assertEq(ghostValue, 15);

        unregisteredTarget.store(99);
        assertEq(ghostValue, 15);

        ghostValue = 0;
        proxy.store(21);
        assertEq(lastAccount, address(proxy));
        assertEq(ghostValue, 21);
    }

    function testConcreteReplacementAndRevertPropagation() public {
        hookVm.registerSstoreHook(address(target), this.revertingStoreHook.selector);
        vm.expectRevert("replacement hook");
        target.store(1);
        assertEq(target.value(), 0);
    }

    function testConcreteFinalOpcodeSstoreCallbacks() public {
        (bool ok,) = FINAL_OPCODE_TARGET.call(abi.encode(uint256(6)));
        assertTrue(ok);
        assertEq(uint256(vm.load(FINAL_OPCODE_TARGET, bytes32(0))), 6);

        (ok,) = FINAL_OPCODE_TARGET.call(abi.encode(uint256(7)));
        assertFalse(ok);
        assertEq(uint256(vm.load(FINAL_OPCODE_TARGET, bytes32(0))), 6);
    }

    function testConcreteConstructorSstoreCallbacks() public {
        uint256 nonce = vm.getNonce(address(this));
        address constructorTarget = vm.computeCreateAddress(address(this), nonce);
        hookVm.registerSstoreHook(constructorTarget, this.onStore.selector);

        ConstructorStoreTarget deployed = new ConstructorStoreTarget(23);
        assertEq(address(deployed), constructorTarget);
        assertEq(deployed.value(), 23);
        assertEq(ghostValue, 23);

        nonce = vm.getNonce(address(this));
        constructorTarget = vm.computeCreateAddress(address(this), nonce);
        hookVm.registerSstoreHook(constructorTarget, this.revertingStoreHook.selector);
        try new ConstructorStoreTarget(24) {
            fail();
        } catch Error(string memory reason) {
            assertEq(reason, "replacement hook");
        }
        assertEq(constructorTarget.code.length, 0);
        assertEq(ghostValue, 23);
    }

    function testConcreteRegistrationSurvivesRevert() public {
        ConstructorStorageHook hook = new ConstructorStorageHook(address(unregisteredTarget));
        (bool ok,) = address(hook).call(
            abi.encodeCall(ConstructorStorageHook.registerThenRevert, (address(unregisteredTarget)))
        );
        assertFalse(ok);

        unregisteredTarget.store(31);
        assertEq(hook.ghostValue(), 31);
    }

    function testIsolateEnclosingRevertRollsBackTargetAndGhost() public {
        (bool ok,) = address(this).call(abi.encodeCall(this.storeAndRevert, (37)));
        assertFalse(ok);
        assertEq(ghostValue, 0);
        assertEq(target.value(), 0);
    }

    function storeAndRevert(uint256 newValue) external {
        target.store(newValue);
        revert("enclosing revert");
    }

    function testConcreteCallbackBypassesCallMocks() public {
        bytes memory callback = abi.encodeWithSelector(
            this.onStore.selector, address(target), bytes32(0), bytes32(0), bytes32(uint256(17))
        );
        vm.mockCall(address(this), callback, bytes(""));

        target.store(17);

        assertEq(ghostValue, 17);
    }

    function testConcreteCallbackPanicRevertsTargetCall() public {
        hookVm.registerSstoreHook(address(target), this.panickingStoreHook.selector);

        (bool ok,) = address(target).call(abi.encodeCall(target.store, (1)));

        assertFalse(ok);
        assertEq(ghostValue, 0);
        assertEq(target.value(), 0);
    }

    function testConcreteCallbackPreservesReturnData() public {
        assertEq(target.storeAfterReturningCall(address(returner), 1), 32);
    }

    function testConcreteCallbackDoesNotWarmAccesses() public {
        StorageHookTarget baselineReadTarget = new StorageHookTarget();
        StorageHookGasProbe probe = new StorageHookGasProbe();
        coldReadTarget = new StorageHookTarget();
        hookVm.registerSloadHook(address(target), this.onLoadReadingColdSlot.selector);
        vm.cool(address(coldReadTarget));
        vm.coolSlot(address(coldReadTarget), bytes32(0));
        vm.cool(address(baselineReadTarget));
        vm.coolSlot(address(baselineReadTarget), bytes32(0));

        target.value();

        assertEq(probe.readCost(coldReadTarget), probe.readCost(baselineReadTarget));
    }

    function testConcreteCallbackInspectorStateIsIsolated() public {
        hookVm.registerSstoreHook(address(target), this.onStoreWithInstrumentation.selector);
        bytes memory helperCall = abi.encodeCall(returner.answer, ());
        vm.mockCall(address(returner), helperCall, abi.encode(uint256(99)));
        vm.expectCall(address(returner), helperCall, 1);
        vm.record();
        vm.recordLogs();

        target.store(1);

        Vm.Log[] memory logs = vm.getRecordedLogs();
        (, bytes32[] memory callbackWrites) = vm.accesses(address(this));
        assertEq(logs.length, 0);
        assertEq(callbackWrites.length, 0);
        assertEq(ghostValue, 42);
        assertEq(returner.answer(), 99);
    }

    function testConcreteCallbackCanWriteUnderStaticcall() public {
        uint256 initialLoadCount = loadCount;

        assertEq(target.value(), 0);
        assertEq(loadCount, initialLoadCount + 1);

        (bool ok,) = address(target).staticcall(abi.encodeCall(target.store, (1)));
        assertFalse(ok);

        (ok,) = address(this).call(abi.encodeCall(this.loadAndRevert, ()));
        assertFalse(ok);
        assertEq(loadCount, initialLoadCount + 1);
    }

    function loadAndRevert() external view {
        target.value();
        revert("after load");
    }

    function testConcreteCallbackCannotBeSpoofed() public {
        vm.expectRevert("only storage hook");
        this.onStore(address(target), bytes32(0), bytes32(0), bytes32(uint256(99)));
        assertEq(ghostValue, 0);
    }

    function testConcreteFullStackSloadPreservesResult() public {
        address fullStackTarget = address(0xF011);
        bytes memory code = new bytes(1028);
        for (uint256 i; i < 1024; i++) {
            code[i] = bytes1(uint8(0x5f));
        }
        code[1024] = bytes1(uint8(0x54));
        code[1025] = bytes1(uint8(0x56));
        code[1026] = bytes1(uint8(0x5b));
        code[1027] = bytes1(uint8(0x00));
        vm.etch(fullStackTarget, code);
        vm.store(fullStackTarget, bytes32(0), bytes32(uint256(1026)));
        hookVm.registerSloadHook(fullStackTarget, this.noopLoadHook.selector);

        (bool ok,) = fullStackTarget.call("");

        assertTrue(ok);
    }

    function testConcreteStorageHookConsumesCallDepth() public {
        StorageHookDepthTarget baseline = new StorageHookDepthTarget();
        StorageHookDepthTarget hooked = new StorageHookDepthTarget();
        hookVm.registerSloadHook(address(hooked), this.noopLoadHook.selector);

        // Without isolation the test contract's frame takes one more call-depth slot.
        uint256 depth = vm.isIsolateMode() ? 1024 : 1023;
        assertTrue(baseline.recurse(depth));
        assertFalse(hooked.recurse(depth));
    }

    function testConcreteTraceSuccess() public {
        (bool ok,) = TRACE_SUCCESS_TARGET.call("");
        assertTrue(ok);
    }

    function testConcreteTraceRevert() public {
        (bool ok,) = TRACE_REVERT_TARGET.call("");
        assertFalse(ok);
    }

    function noopLoadHook(address, bytes32, bytes32) external view onlyStorageHook {}

    function noopStoreHook(address, bytes32, bytes32, bytes32) external view onlyStorageHook {}

    function revertingStoreHook(address, bytes32, bytes32, bytes32)
        external
        onlyStorageHook
    {
        ghostValue = 99;
        revert("replacement hook");
    }

    function panickingStoreHook(address, bytes32, bytes32, bytes32)
        external
        onlyStorageHook
    {
        ghostValue = 99;
        assert(false);
    }

    function recursiveStoreHook(address, bytes32, bytes32, bytes32) external onlyStorageHook {
        recursiveHookCalls++;
    }

    function branchingStoreHook(address, bytes32, bytes32, bytes32 newValue)
        external
        view
        onlyStorageHook
    {
        if (uint256(newValue) == 7) {
            revert("seven");
        }
    }

    function prankingStoreHook(address, bytes32, bytes32, bytes32 newValue)
        external
        onlyStorageHook
    {
        vm.startPrank(address(uint160(uint256(newValue))));
    }

    function prankedSender() external view returns (address sender) {
        (, sender,) = vm.readCallers();
    }

    function checkSymbolicMapping(address account, uint256 newValue) public {
        target.setBalance(account, newValue);
        bytes32 expectedSlot = keccak256(abi.encode(account, uint256(1)));
        assertEq(lastAccount, address(target));
        assertEq(lastSlot, expectedSlot);
        assertEq(ghostValue, newValue);
    }

    /// forge-config: default.symbolic.storage_layout = "zero_init"
    function checkSymbolicAliasedMappingWrites(
        address first,
        address second,
        uint256 firstValue,
        uint256 secondValue
    ) public {
        vm.assume(first == second);
        mappingTarget.setBalance(first, firstValue);
        mappingTarget.setBalance(second, secondValue);

        assertEq(mappingGhost, mappingTarget.balances(first));
    }

    function checkSymbolicPreexistingMappingWrites(uint256 firstValue, uint256 secondValue) public {
        baseStateTarget.setBalance(EXISTING_ACCOUNT, firstValue);
        baseStateTarget.setBalance(EXISTING_ACCOUNT, secondValue);

        assertEq(baseStateGhost, secondValue);
    }

    function checkSymbolicLoad(uint256 newValue) public {
        target.store(newValue);
        assertEq(target.value(), newValue);
        assertEq(lastAccount, address(target));
        assertEq(lastSlot, bytes32(0));
        assertEq(loadCount, 1);
        assertEq(ghostValue, newValue);
    }

    function checkSymbolicMultipleWritesAndNestedCall(uint256 first, uint256 second) public {
        target.storeTwice(first, second);
        assertEq(ghostValue, second);
        caller.store(target, first);
        assertEq(ghostValue, first);
        unregisteredTarget.store(second);
        assertEq(ghostValue, first);
    }

    function checkSymbolicDelegatecall(uint256 newValue) public {
        proxy.store(newValue);
        assertEq(lastAccount, address(proxy));
        assertEq(lastSlot, bytes32(0));
        assertEq(ghostValue, newValue);
    }

    function checkSymbolicRollback(uint256 newValue) public {
        (bool ok,) = address(target).call(abi.encodeCall(target.storeAndRevert, (newValue)));
        assertFalse(ok);
        assertEq(ghostValue, 0);
        assertEq(target.value(), 0);
    }

    function checkSymbolicCallbackRevert(uint256 newValue) public {
        hookVm.registerSstoreHook(address(target), this.revertingStoreHook.selector);
        (bool ok,) = address(target).call(abi.encodeCall(target.store, (newValue)));
        assertFalse(ok);
        assertEq(ghostValue, 0);
        assertEq(target.value(), 0);
    }

    function checkSymbolicCallbackPanic(uint256 newValue) public {
        hookVm.registerSstoreHook(address(target), this.panickingStoreHook.selector);
        (bool ok,) = address(target).call(abi.encodeCall(target.store, (newValue)));
        assertFalse(ok);
        assertEq(ghostValue, 0);
        assertEq(target.value(), 0);
    }

    function checkSymbolicCallbackSuppressesRecursiveHooks(uint256 newValue) public {
        hookVm.registerSstoreHook(address(this), this.recursiveStoreHook.selector);

        target.store(newValue);

        assertEq(ghostValue, newValue);
        assertEq(recursiveHookCalls, 0);
    }

    function checkSymbolicCallbackPreservesPendingExpectations(uint256 newValue) public {
        vm.expectEmit(address(target));
        emit Stored(newValue);

        target.storeAndEmit(newValue);

        assertEq(ghostValue, newValue);
    }

    function checkSymbolicCallbackPreservesReturnData(uint256 newValue) public {
        assertEq(target.storeAfterReturningCall(address(returner), newValue), 32);
    }

    function checkSymbolicCallbackInspectorStateIsIsolated(uint256 newValue) public {
        hookVm.registerSstoreHook(address(target), this.onStoreWithRecording.selector);
        vm.record();
        vm.recordLogs();

        target.store(newValue);

        Vm.Log[] memory logs = vm.getRecordedLogs();
        (, bytes32[] memory callbackWrites) = vm.accesses(address(this));
        assertEq(logs.length, 0);
        assertEq(callbackWrites.length, 0);
        assertEq(ghostValue, 42);
    }

    // Like a call, a callback leaves its prank to later calls at its depth.
    function checkSymbolicCallbackLeavesPrank(address who) public {
        hookVm.registerSstoreHook(address(this), this.prankingStoreHook.selector);

        ghostValue = uint160(who);

        assertEq(this.prankedSender(), who);
    }

    function checkSymbolicCallbackCanWriteUnderStaticcall(uint256 newValue) public {
        target.store(newValue);
        uint256 initialLoadCount = loadCount;

        assertEq(target.value(), newValue);
        assertEq(loadCount, initialLoadCount + 1);

        (bool ok,) = address(target).staticcall(abi.encodeCall(target.store, (newValue)));
        assertFalse(ok);

        (ok,) = address(this).call(abi.encodeCall(this.loadAndRevert, ()));
        assertFalse(ok);
        assertEq(loadCount, initialLoadCount + 1);
    }

    function checkSymbolicConstructorRegistration(uint256 newValue) public {
        StorageHookTarget constructorTarget = new StorageHookTarget();
        ConstructorStorageHook hook = new ConstructorStorageHook(address(constructorTarget));

        constructorTarget.store(newValue);

        assertEq(hook.ghostValue(), newValue);
    }

    function checkSymbolicFinalOpcodeCallbackBranch(uint256 newValue) public {
        (bool ok,) = FINAL_OPCODE_TARGET.call(abi.encode(newValue));
        assertEq(ok, newValue != 7);
    }

    /// forge-config: default.symbolic.max_depth = 1000000
    function checkSymbolicStorageHookConsumesCallDepth(uint256) public {
        StorageHookDepthTarget baseline = new StorageHookDepthTarget();
        StorageHookDepthTarget hooked = new StorageHookDepthTarget();
        hookVm.registerSloadHook(address(hooked), this.noopLoadHook.selector);

        uint256 depth = vm.isIsolateMode() ? 1024 : 1023;
        assertTrue(baseline.recurse(depth));
        assertFalse(hooked.recurse(depth));
    }
}

contract StorageHookReverter {
    error Failed(uint256 value);

    function fail() external pure {
        revert("actual");
    }

    function fail(uint256 value) external pure {
        revert Failed(value);
    }
}

// A failing callback reverts the frame that made the access with its revert data.
contract FailingStorageHooksTest is Test {
    uint256 slot;
    mapping(uint256 => uint256) values;
    StorageHookTarget target;
    StorageHookProxy proxy;
    StorageHookReverter reverter;

    function setUp() public {
        target = new StorageHookTarget();
        proxy = new StorageHookProxy(address(new StorageHookImplementation()));
        reverter = new StorageHookReverter();
    }

    function onStoreAssert(address, bytes32, bytes32, bytes32 newValue) external pure {
        assert(uint256(newValue) != 5);
    }

    function onLoadAssert(address, bytes32, bytes32 value) external pure {
        vm.assertTrue(uint256(value) != 5);
    }

    function onMappingStoreAssert(
        address,
        bytes32,
        bytes32,
        bytes32[] calldata keys,
        bytes32,
        bytes32 newValue
    ) external pure {
        assert(uint256(keys[0]) != 7 || uint256(newValue) != 5);
    }

    function onStoreExpectRevert(address, bytes32, bytes32, bytes32 newValue) external {
        if (uint256(newValue) == 5) {
            vm.expectRevert("expected");
            reverter.fail();
        }
    }

    function onStoreAssumeNoRevert(address, bytes32, bytes32, bytes32 newValue) external {
        vm.assumeNoRevert();
        assert(uint256(newValue) != 5);
    }

    function onStoreChangeEnvironment(address, bytes32, bytes32, bytes32 newValue) external {
        vm.snapshotState();
        vm.warp(1234);
        vm.txGasPrice(4321);
        vm.label(address(0xABCD), "labelled");
        require(uint256(newValue) != 5, "callback revert");
    }

    function checkRootStore(uint256 newValue) public {
        vm.registerSstoreHook(address(this), this.onStoreAssert.selector);
        slot = newValue;
    }

    function checkRootLoad(uint256 value) public {
        slot = value;
        vm.registerSloadHook(address(this), this.onLoadAssert.selector);
        assertEq(slot, value);
    }

    function checkRootMappingStore(uint256 key, uint256 newValue) public {
        bytes32 root;
        assembly {
            root := values.slot
        }
        vm.registerMappingSstoreHook(address(this), root, this.onMappingStoreAssert.selector);
        values[key] = newValue;
    }

    function checkCallbackExpectRevertMismatch(uint256 newValue) public {
        vm.registerSstoreHook(address(proxy), this.onStoreExpectRevert.selector);
        proxy.store(newValue);
    }

    // The access reverts with the error of the mismatch, not with empty data.
    function checkCallbackErrorData(uint256 newValue) public {
        vm.registerSstoreHook(address(target), this.onStoreExpectRevert.selector);
        if (newValue == 5) {
            vm.expectRevert(bytes(""));
        }
        target.store(newValue);
    }

    function checkCaughtCallbackError(uint256 newValue) public {
        vm.registerSstoreHook(address(target), this.onStoreExpectRevert.selector);
        try target.store(newValue) {
            assertNotEq(newValue, 5);
        } catch (bytes memory data) {
            assertEq(newValue, 5);
            string memory message = "Error != expected error: actual != expected";
            assertEq(data, abi.encodeWithSignature("CheatcodeError(string)", message));
        }
    }

    function onStoreExpectSymbolicRevert(address, bytes32, bytes32, bytes32 newValue) external {
        if (uint256(newValue) > 5) {
            vm.expectRevert("expected");
            reverter.fail(uint256(newValue));
        }
    }

    function checkCallbackSymbolicError(uint256 newValue) public {
        vm.assume(newValue <= 6);
        vm.registerSstoreHook(address(target), this.onStoreExpectSymbolicRevert.selector);
        target.store(newValue);
    }

    function checkCaughtCallbackSymbolicError(uint256 newValue) public {
        vm.registerSstoreHook(address(target), this.onStoreExpectSymbolicRevert.selector);
        try target.store(newValue) {} catch {}
    }

    // The error of the mismatch depends on the value and is not modeled, but the test still fails
    // for the values with which the callback succeeds.
    function checkExpectedCallbackError(uint256 newValue) public {
        vm.registerSstoreHook(address(target), this.onStoreExpectSymbolicRevert.selector);
        vm.expectRevert();
        target.store(newValue);
    }

    function onStoreCallExpectSymbolicRevert(address, bytes32, bytes32, bytes32 newValue) external {
        this.onStoreExpectSymbolicRevert(address(0), 0, 0, newValue);
    }

    function checkExpectedNestedCallbackError(uint256 newValue) public {
        vm.registerSstoreHook(address(target), this.onStoreCallExpectSymbolicRevert.selector);
        vm.expectRevert();
        target.store(newValue);
    }

    // The callback's own assumption ends with it and does not discard the run.
    function checkCallbackAssumeNoRevert(uint256 newValue) public {
        vm.registerSstoreHook(address(target), this.onStoreAssumeNoRevert.selector);
        target.store(newValue);
    }

    function checkCheatcodeStateSurvivesCallbackRevert(uint256 newValue) public {
        vm.registerSstoreHook(address(target), this.onStoreChangeEnvironment.selector);
        try target.store(newValue) {}
        catch {
            bool survives = block.timestamp == 1234 && tx.gasprice == 4321
                && keccak256(bytes(vm.getLabel(address(0xABCD)))) == keccak256("labelled")
                && vm.revertToState(0);
            assertFalse(survives);
        }
    }

    function checkPendingExpectRevert(uint256 newValue) public {
        vm.registerSstoreHook(address(this), this.onStoreChangeEnvironment.selector);
        if (newValue == 5) {
            vm.expectRevert("callback revert");
        }
        slot = newValue;
    }

    function assumeThenStore(uint256 newValue) external {
        vm.assumeNoRevert();
        slot = newValue;
    }

    function checkPendingAssumeNoRevert(uint256 newValue) public {
        vm.registerSstoreHook(address(this), this.onStoreAssert.selector);
        try this.assumeThenStore(newValue) {}
        catch (bytes memory data) {
            assertNotEq(data, bytes("FOUNDRY::ASSUME"));
        }
    }
}
"#,
    );

    let args = [
        "test",
        "--match-contract",
        "StorageHooksTest",
        "--match-test",
        "test(Concrete|Isolate)",
        "--gas-limit",
        "10000000000000",
        "--disable-block-gas-limit",
    ];
    cmd.forge_fuse().args(args).arg("--isolate").assert_success();
    cmd.forge_fuse().args(args).arg("--no-isolate").assert_success();

    for isolate in ["--isolate", "--no-isolate"] {
        let output = cmd
            .forge_fuse()
            .args([
                "test",
                "--match-contract",
                "StorageHooksTest",
                "--match-test",
                "testConcreteTrace",
                "-vvvvv",
                "--json",
            ])
            .arg(isolate)
            .assert_success()
            .get_output()
            .stdout
            .clone();
        let output: serde_json::Value = serde_json::from_slice(&output).unwrap();
        let suite = output.as_object().unwrap().values().next().unwrap();

        let success = &suite["test_results"]["testConcreteTraceSuccess()"];
        let success_target = success["traces"]
            .as_array()
            .unwrap()
            .iter()
            .flat_map(|trace| trace[1]["arena"].as_array().unwrap())
            .find(|node| {
                node["trace"]["address"].as_str().is_some_and(|address| {
                    address.ends_with("00000000000000000000000000000000000a11ce")
                })
            })
            .unwrap();
        let resumed_step = success_target["trace"]["steps"]
            .as_array()
            .unwrap()
            .iter()
            .find(|step| step["pc"] == 5)
            .unwrap();
        let sstore_step = success_target["trace"]["steps"]
            .as_array()
            .unwrap()
            .iter()
            .find(|step| step["pc"] == 4)
            .unwrap();
        assert_eq!(
            resumed_step["gas_remaining"].as_u64().unwrap(),
            sstore_step["gas_remaining"].as_u64().unwrap()
                - sstore_step["gas_cost"].as_u64().unwrap()
        );
        assert_eq!(resumed_step["gas_cost"], 3);

        let reverted = &suite["test_results"]["testConcreteTraceRevert()"];
        let reverted_target = reverted["traces"]
            .as_array()
            .unwrap()
            .iter()
            .flat_map(|trace| trace[1]["arena"].as_array().unwrap())
            .find(|node| {
                node["trace"]["address"].as_str().is_some_and(|address| {
                    address.ends_with("0000000000000000000000000000000000000b0b")
                })
            })
            .unwrap();
        assert!(
            reverted_target["trace"]["steps"]
                .as_array()
                .unwrap()
                .iter()
                .all(|step| step["pc"] != 5)
        );
    }

    assert_symbolic_witness(cmd.forge_fuse().args([
        "test",
        "--symbolic",
        "--match-contract",
        "StorageHooksTest",
        "--match-test",
        "checkSymbolic",
    ]))
    .success()
    .stdout_eq(str![[r#"
...
Ran 18 tests for test/StorageHooks.t.sol:StorageHooksTest
[PASS] checkSymbolicAliasedMappingWrites(address,address,uint256,uint256) ([METRICS])
[PASS] checkSymbolicCallbackCanWriteUnderStaticcall(uint256) ([METRICS])
[PASS] checkSymbolicCallbackInspectorStateIsIsolated(uint256) ([METRICS])
[PASS] checkSymbolicCallbackLeavesPrank(address) ([METRICS])
[PASS] checkSymbolicCallbackPanic(uint256) ([METRICS])
[PASS] checkSymbolicCallbackPreservesPendingExpectations(uint256) ([METRICS])
[PASS] checkSymbolicCallbackPreservesReturnData(uint256) ([METRICS])
[PASS] checkSymbolicCallbackRevert(uint256) ([METRICS])
[PASS] checkSymbolicCallbackSuppressesRecursiveHooks(uint256) ([METRICS])
[PASS] checkSymbolicConstructorRegistration(uint256) ([METRICS])
[PASS] checkSymbolicDelegatecall(uint256) ([METRICS])
[PASS] checkSymbolicFinalOpcodeCallbackBranch(uint256) ([METRICS])
[PASS] checkSymbolicLoad(uint256) ([METRICS])
[PASS] checkSymbolicMapping(address,uint256) ([METRICS])
[PASS] checkSymbolicMultipleWritesAndNestedCall(uint256,uint256) ([METRICS])
[PASS] checkSymbolicPreexistingMappingWrites(uint256,uint256) ([METRICS])
[PASS] checkSymbolicRollback(uint256) ([METRICS])
[PASS] checkSymbolicStorageHookConsumesCallDepth(uint256) ([METRICS])
Suite result: ok. 18 passed; 0 failed; 0 skipped; [ELAPSED]
...
"#]]);

    assert_symbolic(cmd.forge_fuse().args(symbolic_contract("^FailingStorageHooksTest$")))
        .failure()
        .stdout_eq(str![[r#"
...
Ran 14 tests for test/StorageHooks.t.sol:FailingStorageHooksTest
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] calldata=0x[..] args=[5]] checkCallbackAssumeNoRevert(uint256) ([METRICS])
[FAIL: Error != expected error: Error != expected error: actual != expected != EvmError: Revert; counterexample: 		[SENDER] [SENDER] calldata=0x[..] args=[5]] checkCallbackErrorData(uint256) ([METRICS])
[FAIL: Error != expected error: actual != expected; counterexample: 		[SENDER] [SENDER] calldata=0x[..] args=[5]] checkCallbackExpectRevertMismatch(uint256) ([METRICS])
[FAIL: Error != expected error: Failed(6) != expected; counterexample: 		[SENDER] [SENDER] calldata=0x[..] args=[6]] checkCallbackSymbolicError(uint256) ([METRICS])
[PASS] checkCaughtCallbackError(uint256) ([METRICS])
[FAIL: incomplete symbolic execution (Stuck): unsupported symbolic execution feature: symbolic cheatcode error in a storage hook] checkCaughtCallbackSymbolicError(uint256) ([METRICS])
[FAIL: assertion failed; counterexample: 		[SENDER] [SENDER] calldata=0x[..] args=[5]] checkCheatcodeStateSurvivesCallbackRevert(uint256) ([METRICS])
[FAIL: next call did not revert as expected; counterexample: 		[SENDER] [SENDER] calldata=0x[..] args=[0]] checkExpectedCallbackError(uint256) ([METRICS])
[FAIL: incomplete symbolic execution (Stuck): unsupported symbolic execution feature: symbolic cheatcode error in a storage hook] checkExpectedNestedCallbackError(uint256) ([METRICS])
[FAIL: assertion failed: 0x464f554e4452593a3a415353554d45 == 0x464f554e4452593a3a415353554d45; counterexample: 		[SENDER] [SENDER] calldata=0x[..] args=[5]] checkPendingAssumeNoRevert(uint256) ([METRICS])
[FAIL: call didn't revert at a lower depth than cheatcode call depth; counterexample: 		[SENDER] [SENDER] calldata=0x[..] args=[5]] checkPendingExpectRevert(uint256) ([METRICS])
[FAIL: assertion failed; counterexample: 		[SENDER] [SENDER] calldata=0x[..] args=[5]] checkRootLoad(uint256) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] calldata=0x[..] args=[7, 5]] checkRootMappingStore(uint256,uint256) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] calldata=0x[..] args=[5]] checkRootStore(uint256) ([METRICS])
Suite result: FAILED. 1 passed; 13 failed; 0 skipped; [ELAPSED]
...
"#]]);
}

#[forgetest_init]
fn symbolic_mapping_storage_hooks(prj: _, cmd: _) {
    prj.update_config(|config| config.invariant.runs = 0);
    prj.add_test(
        "SymbolicMappingStorageHooks.t.sol",
        r#"
import "forge-std/Test.sol";

interface IHookVm {
    function registerSstoreHook(address, bytes4) external;
    function registerMappingSstoreHook(address, bytes32, bytes4) external;
}

contract MappingTarget {
    bytes32 public constant SLOT_42 =
        0x64d962e4eec2a0d2e4053fc69d3b480f61c5923c09e4bad52cdeec343ff95073;

    mapping(uint256 => uint256) values;
    mapping(uint256 => mapping(uint256 => uint256)) nested;
    function set(uint256 key, uint256 value) external { values[key] = value; }
    function setNested(uint256 outer, uint256 inner, uint256 value) external {
        nested[outer][inner] = value;
    }
    function get(uint256 key) external view returns (uint256) { return values[key]; }
    function computedSlot(uint256 key) external pure returns (bytes32) {
        return keccak256(abi.encode(key, uint256(0)));
    }
    function computedSlot(uint256 key, uint256 root) external pure returns (bytes32) {
        return keccak256(abi.encode(key, root));
    }
    function directStore(bytes32 slot, uint256 value) external {
        assembly { sstore(slot, value) }
    }
    function equivalentStore(uint256 key, uint256 value, uint256 delta) external {
        bytes32 slot = keccak256(abi.encode(key, uint256(0)));
        assembly {
            slot := sub(add(slot, delta), delta)
            sstore(slot, value)
        }
    }
    function conditionalStore(uint256 key, uint256 value, uint256 control) external {
        bytes32 slot = keccak256(abi.encode(key, uint256(0)));
        assembly { sstore(add(slot, and(control, 1)), value) }
    }
    function constrainedConstantStore(uint256 key, uint256 value) external {
        bytes32 observed = keccak256(abi.encode(key, uint256(0)));
        require(key == 1);
        bytes32 slot = keccak256(abi.encode(uint256(1), uint256(0)));
        assembly { sstore(slot, value) }
        require(observed == slot);
    }
    function foldedConstantStore(uint256 key, uint256 value) external {
        bytes32 observed = keccak256(abi.encode(key, uint256(0)));
        require(observed == SLOT_42);
        bytes32 slot = SLOT_42;
        assembly { sstore(slot, value) }
    }
    function constrainedRootStore(uint256 key, uint256 root, uint256 value) external {
        require(root == 0);
        bytes32 slot = keccak256(abi.encode(key, root));
        assembly { sstore(slot, value) }
    }
    function constrainedNestedRootStore(
        uint256 outer,
        uint256 inner,
        uint256 root,
        uint256 value
    ) external {
        require(root == 1);
        bytes32 parent = keccak256(abi.encode(outer, root));
        bytes32 slot = keccak256(abi.encode(inner, parent));
        assembly { sstore(slot, value) }
    }
    function symbolicSizeStore(uint256 key, uint256 value, uint256 size) external {
        require(size <= 64);
        assembly {
            mstore(0, key)
            mstore(32, 0)
            sstore(keccak256(0, size), value)
        }
    }
    function offsetStore(uint256 key, uint256 value) external {
        bytes32 slot = bytes32(uint256(keccak256(abi.encode(key, uint256(0)))) + 1);
        assembly { sstore(slot, value) }
    }
    function incompleteStore(uint256 key, uint256 value) external {
        bytes32 slot = keccak256(abi.encodePacked(key));
        assembly { sstore(slot, value) }
    }
    function setThenRevert(uint256 key, uint256 value) external {
        values[key] = value;
        revert("target rollback");
    }
}

contract MappingHashHelper {
    function computedSlot(uint256 key) external pure returns (bytes32) {
        return keccak256(abi.encode(key, uint256(0)));
    }
}

contract DelegateImplementation {
    function set(uint256 key, uint256 value) external {
        bytes32 slot = keccak256(abi.encode(key, uint256(41)));
        assembly { sstore(slot, value) }
    }
}

contract DelegateProxy {
    function run(address implementation, uint256 key, uint256 value) external {
        (bool ok,) = implementation.delegatecall(abi.encodeCall(DelegateImplementation.set, (key, value)));
        require(ok);
    }
}

contract RevertingDelegateHelper {
    function computeThenRevert(uint256 key) external pure {
        bytes32 slot = keccak256(abi.encode(key, uint256(51)));
        assembly { mstore(0, slot) revert(0, 32) }
    }
}

contract RevertCatcher {
    function run(address helper, uint256 key, uint256 value) external {
        (bool ok, bytes memory data) = helper.delegatecall(abi.encodeCall(RevertingDelegateHelper.computeThenRevert, (key)));
        require(!ok);
        bytes32 slot = abi.decode(data, (bytes32));
        assembly { sstore(slot, value) }
    }
}

contract ConstructorTarget {
    constructor() {
        bytes32 slot = keccak256(abi.encode(uint256(62), uint256(61)));
        assembly { sstore(slot, 63) }
    }
}

contract StaleHandler {
    MappingTarget target;
    bytes32 slot;

    constructor(MappingTarget target_) { target = target_; }
    function produce(uint256 key) external { slot = target.computedSlot(key); }
    function consume(uint256 value) external { target.directStore(slot, value); }
}

contract MappingRegistrationHandler {
    IHookVm constant hookVm = IHookVm(address(uint160(uint256(keccak256("hevm cheat code")))));
    uint256 public calls;

    modifier onlyStorageHook() {
        require(msg.sender == address(hookVm), "only storage hook");
        _;
    }

    function registerThenRevert(address target) external {
        hookVm.registerMappingSstoreHook(target, bytes32(0), this.onStore.selector);
        revert("after registration");
    }

    function onStore(address, bytes32, bytes32, bytes32[] calldata, bytes32, bytes32)
        external
        onlyStorageHook
    {
        calls++;
    }
}

contract AccountingToken {
    mapping(address => uint256) public balances;
    mapping(address => mapping(address => uint256)) public allowances;
    uint256 public totalSupply;

    function mint(address to, uint256 amount) external {
        balances[to] += amount;
        totalSupply += amount;
    }

    function transfer(address from, address to, uint256 amount) external {
        require(balances[from] >= amount, "balance");
        balances[from] -= amount;
        balances[to] += amount;
    }

    function burn(address from, uint256 amount) external {
        require(balances[from] >= amount, "balance");
        balances[from] -= amount;
        totalSupply -= amount;
    }

    function approve(address owner, address spender, uint256 amount) external {
        allowances[owner][spender] = amount;
    }

    function mintThenRevert(address to, uint256 amount) external {
        balances[to] += amount;
        totalSupply += amount;
        revert("token rollback");
    }
}

contract SymbolicMappingStorageHooks is Test {
    IHookVm constant hookVm = IHookVm(address(uint160(uint256(keccak256("hevm cheat code")))));
    MappingTarget target;
    MappingTarget rawTarget;
    AccountingToken token;
    uint256 seenKey;
    uint256 seenOuterKey;
    uint256 seenInnerKey;
    uint256 seenOld;
    uint256 seenNew;
    bytes32 seenSlot;
    bytes32 callbackSlot;
    uint256 calls;
    uint256 nestedCalls;
    uint256 unexpectedCalls;
    uint256 implementationCalls;
    uint256 ghostSum;
    address expectedAccount;
    address seenBalanceHolder;

    modifier onlyStorageHook() {
        require(msg.sender == address(hookVm), "only storage hook");
        _;
    }

    function setUp() public {
        target = new MappingTarget();
        rawTarget = new MappingTarget();
        token = new AccountingToken();
        hookVm.registerMappingSstoreHook(address(target), bytes32(0), this.onStore.selector);
        hookVm.registerMappingSstoreHook(address(target), bytes32(uint256(1)), this.onNestedStore.selector);
        hookVm.registerMappingSstoreHook(address(token), bytes32(0), this.onBalanceStore.selector);
        hookVm.registerSstoreHook(address(rawTarget), this.onRawStore.selector);
    }

    /// forge-config: default.symbolic.storage_layout = "zero_init"
    function checkMappingDispatch(uint256 key, uint256 first, uint256 second) public {
        target.set(key, first);
        assertEq(seenSlot, keccak256(abi.encode(key, uint256(0))));
        assertEq(seenKey, key);
        assertEq(seenOld, 0);
        assertEq(seenNew, first);
        target.set(key, second);
        assertEq(seenOld, first);
        assertEq(seenNew, second);
        assertEq(target.get(key), second);
        assertEq(seenKey, key);
    }

    function checkNestedMappingRootAndKeys(uint256 inner, uint256 value) public {
        uint256 outer = 11;
        bytes32 intermediateRoot = keccak256(abi.encode(outer, uint256(1)));
        hookVm.registerMappingSstoreHook(
            address(target), intermediateRoot, this.onUnexpectedStore.selector
        );
        target.setNested(outer, inner, value);

        assertEq(seenOuterKey, outer);
        assertEq(seenInnerKey, inner);
        assertEq(seenSlot, keccak256(abi.encode(inner, intermediateRoot)));
        assertEq(nestedCalls, 1);
        assertEq(unexpectedCalls, 0);
    }

    /// forge-config: default.symbolic.storage_layout = "zero_init"
    function checkErc20BalanceAccounting(
        address from,
        address to,
        address third,
        uint128 minted,
        uint128 moved,
        uint128 burned,
        uint128 allowance
    ) public {
        vm.assume(from != to);
        vm.assume(third != from && third != to);
        vm.assume(moved <= minted);
        vm.assume(burned <= moved);

        token.mint(from, minted);
        assertEq(seenBalanceHolder, from);
        assertAccounting(from, to);

        token.transfer(from, to, moved);
        assertEq(seenBalanceHolder, to);
        assertAccounting(from, to);

        uint256 ghostBeforeApproval = ghostSum;
        token.approve(from, to, allowance);
        assertEq(ghostSum, ghostBeforeApproval);
        assertAccounting(from, to);

        token.burn(to, burned);
        assertEq(seenBalanceHolder, to);
        assertAccounting(from, to);

        assertRevertsDoNotChangeAccounting(from, to);

        token.mint(third, 1);
        assertEq(seenBalanceHolder, third);
        assertEq(ghostSum, token.totalSupply());
        assertNotEq(ghostSum, token.balances(from) + token.balances(to));
    }

    function assertRevertsDoNotChangeAccounting(address from, address to) internal {
        uint256 fromBeforeRollback = token.balances(from);
        uint256 supplyBeforeRollback = token.totalSupply();
        uint256 ghostBeforeRollback = ghostSum;
        (bool rollbackOk,) = address(token).call(
            abi.encodeCall(token.mintThenRevert, (from, uint256(1)))
        );
        assertFalse(rollbackOk);
        assertEq(token.balances(from), fromBeforeRollback);
        assertEq(token.totalSupply(), supplyBeforeRollback);
        assertEq(ghostSum, ghostBeforeRollback);

        uint256 fromBefore = token.balances(from);
        uint256 toBefore = token.balances(to);
        uint256 supplyBefore = token.totalSupply();
        uint256 ghostBeforeRevert = ghostSum;
        (bool ok,) = address(token).call(
            abi.encodeCall(token.transfer, (from, to, fromBefore + 1))
        );
        assertFalse(ok);
        assertEq(token.balances(from), fromBefore);
        assertEq(token.balances(to), toBefore);
        assertEq(token.totalSupply(), supplyBefore);
        assertEq(ghostSum, ghostBeforeRevert);
    }

    function assertAccounting(address first, address second) internal view {
        assertEq(ghostSum, token.totalSupply());
        assertEq(ghostSum, token.balances(first) + token.balances(second));
    }

    function checkOrdinaryCallProvenance(uint256 key, uint256 value) public {
        bytes32 slot = target.computedSlot(key);
        target.directStore(slot, value);
        assertEq(calls, 1);
        assertEq(seenKey, key);
        assertEq(seenSlot, slot);
    }

    function checkConstraintEquivalentProvenance(uint256 key, uint256 value, uint256 delta) public {
        target.equivalentStore(key, value, delta);
        assertEq(calls, 1);
        assertEq(seenKey, key);
        assertEq(seenSlot, keccak256(abi.encode(key, uint256(0))));
    }

    function checkConditionalProvenance(uint256 key, uint256 value, uint256 control) public {
        target.conditionalStore(key, value, control);
        if (control & 1 == 0) {
            assertEq(calls, 1);
            assertEq(seenKey, key);
        } else {
            assertEq(calls, 0);
        }
    }

    function checkConstraintEquivalentConstantSlot(uint256 key, uint256 value) public {
        target.constrainedConstantStore(key, value);
        assertEq(calls, 1);
        assertEq(seenKey, 1);
    }

    function checkConstraintEquivalentFoldedSlot(uint256 key, uint256 value) public {
        target.foldedConstantStore(key, value);
        assertEq(calls, 1);
        assertEq(seenKey, key);
        assertEq(seenSlot, target.SLOT_42());
    }

    function checkConstraintEquivalentKeccakShape(
        uint256 key,
        uint256 equivalentKey,
        uint256 value
    ) public {
        MappingHashHelper helper = new MappingHashHelper();
        bytes32 slot = target.computedSlot(key);
        bytes32 equivalentSlot = helper.computedSlot(equivalentKey);
        vm.assume(key == equivalentKey);
        target.directStore(equivalentSlot, value);
        assertEq(slot, equivalentSlot);
        assertEq(calls, 1);
        assertEq(seenKey, key);
    }

    function checkConstraintEquivalentRoot(uint256 key, uint256 root, uint256 value) public {
        target.constrainedRootStore(key, root, value);
        assertEq(calls, 1);
        assertEq(seenKey, key);
    }

    function checkConstraintEquivalentNestedRoot(
        uint256 outer,
        uint256 inner,
        uint256 root,
        uint256 value
    ) public {
        target.constrainedNestedRootStore(outer, inner, root, value);
        assertEq(nestedCalls, 1);
        assertEq(seenOuterKey, outer);
        assertEq(seenInnerKey, inner);
    }

    function checkCallbackSubtreeSuppression(uint256 key, uint256 value) public {
        hookVm.registerMappingSstoreHook(address(target), bytes32(uint256(71)), this.onUnexpectedStore.selector);
        target.set(key, value);
        assertEq(calls, 1);
        assertEq(callbackSlot, keccak256(abi.encode(key, uint256(71))));
        assertEq(target.get(key), value);
        assertEq(calls, 1);
        assertEq(unexpectedCalls, 0);
    }

    function checkLateRootRegistrationClearsProvenance(uint256 key, uint256 value) public {
        bytes32 root = bytes32(uint256(72));
        bytes32 slot = target.computedSlot(key, uint256(root));
        hookVm.registerMappingSstoreHook(address(target), root, this.onUnexpectedStore.selector);

        target.directStore(slot, value);

        assertEq(unexpectedCalls, 0);
    }

    function checkCallbackRegistrationClearsParentProvenance(
        uint256 key,
        uint256 triggerKey,
        uint256 value
    ) public {
        hookVm.registerMappingSstoreHook(address(target), bytes32(0), this.onRegisterRoot.selector);
        bytes32 staleSlot = target.computedSlot(key, 73);

        target.set(triggerKey, value);
        target.directStore(staleSlot, value);

        assertEq(unexpectedCalls, 0);
    }

    function checkOffsetsAndIncompleteHashesDoNotDispatch(uint256 key, uint256 value) public {
        target.offsetStore(key, value);
        target.incompleteStore(key, value);
        assertEq(calls, 0);
    }

    function checkDelegatecallUsesProxyAccount(uint256 key, uint256 value) public {
        DelegateImplementation implementation = new DelegateImplementation();
        DelegateProxy proxy = new DelegateProxy();
        expectedAccount = address(proxy);
        hookVm.registerMappingSstoreHook(address(proxy), bytes32(uint256(41)), this.onProxyStore.selector);
        hookVm.registerMappingSstoreHook(address(implementation), bytes32(uint256(41)), this.onImplementationStore.selector);

        proxy.run(address(implementation), key, value);
        assertEq(calls, 1);
        assertEq(implementationCalls, 0);
    }

    function checkCaughtRevertingDelegatecallKeepsProvenance(uint256 key) public {
        RevertingDelegateHelper helper = new RevertingDelegateHelper();
        RevertCatcher catcher = new RevertCatcher();
        expectedAccount = address(catcher);
        hookVm.registerMappingSstoreHook(address(catcher), bytes32(uint256(51)), this.onProxyStore.selector);
        catcher.run(address(helper), key, 1);
        assertEq(calls, 1);
    }

    function checkConstructorProvenance() public {
        bytes32 salt = bytes32(uint256(0xC0DE));
        address predicted = vm.computeCreate2Address(salt, keccak256(type(ConstructorTarget).creationCode), address(this));
        expectedAccount = predicted;
        hookVm.registerMappingSstoreHook(predicted, bytes32(uint256(61)), this.onProxyStore.selector);
        ConstructorTarget created = new ConstructorTarget{salt: salt}();
        assertEq(address(created), predicted);
        assertEq(calls, 1);
    }

    function checkConflictsAreCatchable() public {
        (bool storeOk,) = address(hookVm).call(abi.encodeCall(hookVm.registerSstoreHook, (address(target), this.onRawStore.selector)));
        assertFalse(storeOk);
        (storeOk,) = address(hookVm).call(abi.encodeCall(hookVm.registerMappingSstoreHook, (address(rawTarget), bytes32(0), this.onStore.selector)));
        assertFalse(storeOk);
    }

    /// forge-config: default.symbolic.storage_layout = "zero_init"
    function checkRegistrationAndRollbackLifecycle(uint256 key, uint256 value) public {
        MappingTarget registeredTarget = new MappingTarget();
        MappingRegistrationHandler handler = new MappingRegistrationHandler();
        (bool registrationOk,) = address(handler).call(
            abi.encodeCall(handler.registerThenRevert, (address(registeredTarget)))
        );
        assertFalse(registrationOk);
        registeredTarget.set(key, value);
        assertEq(handler.calls(), 1);

        (bool targetOk,) = address(target).call(
            abi.encodeCall(target.setThenRevert, (key, value))
        );
        assertFalse(targetOk);
        assertEq(calls, 0);
        assertEq(target.get(key), 0);

        hookVm.registerMappingSstoreHook(address(target), bytes32(0), this.onRevertingStore.selector);
        (bool callbackOk,) = address(target).call(abi.encodeCall(target.set, (key, value)));
        assertFalse(callbackOk);
        assertEq(target.get(key), 0);
    }

    function onStore(address account, bytes32 slot, bytes32 root, bytes32[] calldata keys, bytes32 oldValue, bytes32 newValue)
        external
        onlyStorageHook
    {
        assertEq(account, address(target));
        assertEq(root, bytes32(0));
        assertEq(keys.length, 1);
        seenKey = uint256(keys[0]);
        seenSlot = slot;
        seenOld = uint256(oldValue);
        seenNew = uint256(newValue);
        calls++;
        callbackSlot = target.computedSlot(uint256(keys[0]), uint256(71));
        target.directStore(callbackSlot, 1);
    }
    function onNestedStore(address account, bytes32 slot, bytes32 root, bytes32[] calldata keys, bytes32, bytes32)
        external
        onlyStorageHook
    {
        assertEq(account, address(target));
        assertEq(root, bytes32(uint256(1)));
        assertEq(keys.length, 2);
        seenOuterKey = uint256(keys[0]);
        seenInnerKey = uint256(keys[1]);
        seenSlot = slot;
        nestedCalls++;
    }
    function onBalanceStore(address account, bytes32, bytes32 root, bytes32[] calldata keys, bytes32 oldValue, bytes32 newValue)
        external
        onlyStorageHook
    {
        assertEq(account, address(token));
        assertEq(root, bytes32(0));
        assertEq(keys.length, 1);
        seenBalanceHolder = address(uint160(uint256(keys[0])));
        ghostSum = ghostSum - uint256(oldValue) + uint256(newValue);
    }
    function onRawStore(address, bytes32, bytes32, bytes32) external onlyStorageHook {}
    function onUnexpectedStore(address, bytes32, bytes32, bytes32[] calldata, bytes32, bytes32)
        external
        onlyStorageHook
    {
        unexpectedCalls++;
    }
    function onRegisterRoot(address, bytes32, bytes32, bytes32[] calldata, bytes32, bytes32)
        external
        onlyStorageHook
    {
        hookVm.registerMappingSstoreHook(
            address(target), bytes32(uint256(73)), this.onUnexpectedStore.selector
        );
    }
    function onRevertingStore(address, bytes32, bytes32, bytes32[] calldata, bytes32, bytes32)
        external
        onlyStorageHook
    {
        revert("hook rollback");
    }
    function onProxyStore(address account, bytes32, bytes32, bytes32[] calldata, bytes32, bytes32)
        external
        onlyStorageHook
    {
        assertEq(account, expectedAccount);
        calls++;
    }
    function onImplementationStore(address, bytes32, bytes32, bytes32[] calldata, bytes32, bytes32)
        external
        onlyStorageHook
    {
        implementationCalls++;
    }
}

contract SymbolicMappingStorageHooksStale is Test {
    IHookVm constant hookVm = IHookVm(address(uint160(uint256(keccak256("hevm cheat code")))));
    MappingTarget target;
    uint256 calls;

    modifier onlyStorageHook() {
        require(msg.sender == address(hookVm), "only storage hook");
        _;
    }

    function setUp() public {
        target = new MappingTarget();
        hookVm.registerMappingSstoreHook(address(target), bytes32(0), this.onStore.selector);
        StaleHandler handler = new StaleHandler(target);
        targetContract(address(handler));
        targetSender(address(this));
    }

    /// forge-config: default.symbolic.invariant_depth = 2
    function invariant_staleProvenanceNeverDispatches() public view { assertEq(calls, 0); }
    function onStore(address, bytes32, bytes32, bytes32[] calldata, bytes32, bytes32)
        external
        onlyStorageHook
    {
        calls++;
    }
}

contract SymbolicMappingStorageHooksSymbolicSize is Test {
    IHookVm constant hookVm = IHookVm(address(uint160(uint256(keccak256("hevm cheat code")))));
    MappingTarget target;
    uint256 calls;

    function setUp() public {
        target = new MappingTarget();
        hookVm.registerMappingSstoreHook(address(target), bytes32(0), this.onStore.selector);
    }

    function checkSymbolicKeccakSize(uint256 key, uint256 value, uint256 size) public {
        target.symbolicSizeStore(key, value, size);
        assertEq(calls, 0);
    }

    function testConcreteKeccakSize() public {
        target.symbolicSizeStore(1, 2, 64);
        assertEq(calls, 1);
    }

    function onStore(address, bytes32, bytes32, bytes32[] calldata, bytes32, bytes32) external {
        require(msg.sender == address(hookVm), "only storage hook");
        calls++;
    }
}
"#,
    );
    cmd.args(symbolic_contract("^SymbolicMappingStorageHooks$")).assert_success();

    cmd.forge_fuse();
    let output = cmd
        .args(symbolic_contract_json("^SymbolicMappingStorageHooksStale$"))
        .assert_success()
        .get_output()
        .stdout
        .clone();
    let result = json_test_result(&output, "invariant_staleProvenanceNeverDispatches()");
    assert_eq!(result["symbolic"]["status"], "pass", "{}", result["symbolic"]);

    cmd.forge_fuse();
    cmd.args([
        "test",
        "--match-contract",
        "^SymbolicMappingStorageHooksSymbolicSize$",
        "--match-test",
        "testConcreteKeccakSize",
    ])
    .assert_success();

    cmd.forge_fuse();
    let output = cmd
        .args(symbolic_contract_json("^SymbolicMappingStorageHooksSymbolicSize$"))
        .assert_failure()
        .get_output()
        .stdout
        .clone();
    let result = json_test_result(&output, "checkSymbolicKeccakSize(uint256,uint256,uint256)");
    assert_eq!(result["symbolic"]["status"], "incomplete", "{}", result["symbolic"]);
    assert_eq!(
        result["symbolic"]["incomplete"]["reason"],
        "unsupported symbolic execution feature: symbolic KECCAK256 size may conceal mapping provenance",
        "{}",
        result["symbolic"]
    );
}

// The optimizer folds the slots of `balances[FEE]` and the root `allowance[FEE]`. A mapping hook
// runs for them once the call hashed the same entry for a symbolic key.
#[forgetest_init]
fn symbolic_mapping_storage_hook_runs_for_folded_entries(prj: _, cmd: _) {
    prj.update_config(|config| config.optimizer = Some(true));
    prj.add_test(
        "SymbolicFoldedMappingHook.t.sol",
        r#"
import "forge-std/Test.sol";

contract FeeToken {
    address constant FEE = address(0xFEE);
    mapping(address => uint256) balances;
    mapping(address => mapping(address => uint256)) allowance;

    function pay(address to, uint128 amount) external {
        balances[to] += amount;
        balances[FEE] += 1;
    }

    function approve(address owner, address spender, uint256 amount) external {
        allowance[owner][spender] = amount;
        allowance[FEE][spender] = amount;
    }
}

contract SymbolicFoldedMappingHook is Test {
    FeeToken token;
    uint256 writes;
    bytes32 firstKey;

    function setUp() public {
        token = new FeeToken();
    }

    function onWrite(address, bytes32, bytes32, bytes32[] calldata keys, bytes32, bytes32) external {
        require(msg.sender == address(vm));
        writes++;
        firstKey = keys[0];
    }

    function checkPay(address to, uint128 amount) public {
        vm.registerMappingSstoreHook(address(token), 0, this.onWrite.selector);
        token.pay(to, amount);
        assert(writes == 1);
    }

    function checkApprove(address owner, address spender, uint256 amount) public {
        vm.registerMappingSstoreHook(address(token), bytes32(uint256(1)), this.onWrite.selector);
        token.approve(owner, spender, amount);
        assert(writes == 1);
    }

    function checkWrites(address owner, address spender, uint128 amount) public {
        vm.registerMappingSstoreHook(address(token), 0, this.onWrite.selector);
        vm.registerMappingSstoreHook(address(token), bytes32(uint256(1)), this.onWrite.selector);
        token.pay(owner, amount);
        token.approve(owner, spender, amount);
        assert(writes == (owner == address(0xFEE) ? 4 : 2));
        assert(firstKey == bytes32(uint256(uint160(owner))));
    }

    // The hook is registered at the root of `allowance[FEE]`.
    function checkApproveAtFoldedRoot(address owner, address spender, uint256 amount) public {
        vm.registerMappingSstoreHook(
            address(token), keccak256(abi.encode(address(0xFEE), uint256(1))), this.onWrite.selector
        );
        token.approve(owner, spender, amount);
        assert(writes == 1);
    }

    function testPay() public {
        checkPay(address(0xFEE), 5);
    }

    function testApprove() public {
        checkApprove(address(0xFEE), address(1), 5);
    }

    function testApproveAtFoldedRoot() public {
        checkApproveAtFoldedRoot(address(0xFEE), address(1), 5);
    }

    function testWrites() public {
        checkWrites(address(0xFEE), address(1), 5);
    }
}
"#,
    );

    assert_symbolic_witness(cmd.args(symbolic_contract("SymbolicFoldedMappingHook")))
        .failure()
        .stdout_eq(str![[r#"
...
Ran 8 tests for test/SymbolicFoldedMappingHook.t.sol:SymbolicFoldedMappingHook
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkApprove(address,address,uint256) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkApproveAtFoldedRoot(address,address,uint256) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkPay(address,uint128) ([METRICS])
[PASS] checkWrites(address,address,uint128) ([METRICS])
[FAIL: panic: assertion failed (0x01)] testApprove() ([GAS])
[FAIL: panic: assertion failed (0x01)] testApproveAtFoldedRoot() ([GAS])
[FAIL: panic: assertion failed (0x01)] testPay() ([GAS])
[PASS] testWrites() ([GAS])
Suite result: FAILED. 2 passed; 6 failed; 0 skipped; [ELAPSED]
...
"#]]);
}

// A mapping hook compares the written slot with every entry as storage does. An unchecked index
// that starts at another entry can reach a hooked one, while the elements of a list in the hooked
// mapping are no entries.
#[forgetest_init]
fn symbolic_mapping_storage_hook_compares_slots_as_storage(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicMappingHookSlots.t.sol",
        r#"
import "forge-std/Test.sol";

contract Vault {
    mapping(address => uint256) balances;
    mapping(address => uint256[4]) marks;
    mapping(address => uint256[]) lists;

    function deposit(uint256 amount) external {
        balances[msg.sender] = amount;
    }

    function mark(uint256 index, uint256 value) external {
        uint256[4] storage own = marks[msg.sender];
        assembly {
            sstore(add(own.slot, index), value)
        }
    }

    function push(uint256 value) external {
        lists[msg.sender].push(value);
    }
}

contract SymbolicMappingHookSlots is Test {
    Vault vault;
    uint256 writes;

    function setUp() public {
        vault = new Vault();
    }

    function onWrite(address, bytes32, bytes32, bytes32[] calldata, bytes32, bytes32) external {
        require(msg.sender == address(vm));
        writes++;
    }

    function countWrites(uint256 index) internal returns (uint256) {
        vm.registerMappingSstoreHook(address(vault), 0, this.onWrite.selector);
        vault.deposit(5);
        vm.prank(address(0xB0B));
        vault.mark(index, 1000);
        return writes;
    }

    function checkMark(uint256 index) public {
        assert(countWrites(index) == 1);
    }

    function checkMarkInBounds(uint256 index) public {
        vm.assume(index < 4);
        assert(countWrites(index) == 1);
    }

    function checkPush(uint256 first, uint256 second) public {
        vm.registerMappingSstoreHook(address(vault), bytes32(uint256(2)), this.onWrite.selector);
        vault.push(first);
        vault.push(second);
        assert(writes == 2);
    }

    function testMark() public {
        uint256 balance = uint256(keccak256(abi.encode(address(this), 0)));
        uint256 marks = uint256(keccak256(abi.encode(address(0xB0B), 1)));
        unchecked {
            checkMark(balance - marks);
        }
    }

    function testPush() public {
        checkPush(1, 2);
    }
}
"#,
    );

    assert_symbolic_witness(cmd.args(symbolic_contract("SymbolicMappingHookSlots")))
        .failure()
        .stdout_eq(str![[r#"
...
Ran 5 tests for test/SymbolicMappingHookSlots.t.sol:SymbolicMappingHookSlots
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkMark(uint256) ([METRICS])
[PASS] checkMarkInBounds(uint256) ([METRICS])
[PASS] checkPush(uint256,uint256) ([METRICS])
[FAIL: panic: assertion failed (0x01)] testMark() ([GAS])
[PASS] testPush() ([GAS])
Suite result: FAILED. 3 passed; 2 failed; 0 skipped; [ELAPSED]
...
"#]]);
}

// A mapping hook follows a slot from hash to hash, also through a parent slot that the caller
// passes. The members of an entry, such as a list or another mapping, are entries of their own.
#[forgetest_init]
fn symbolic_mapping_storage_hook_follows_observed_hashes(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicMappingHookChains.t.sol",
        r#"
import "forge-std/Test.sol";

contract Ledger {
    struct Account {
        uint256 balance;
        uint256[] ids;
        mapping(address => uint256) allowance;
    }

    mapping(address => Account) accounts;
    mapping(uint256 => mapping(uint256 => uint256)) table;

    function deposit(address owner, uint256 id, uint128 amount) external {
        Account storage account = accounts[owner];
        account.balance += amount;
        account.ids.push(id);
    }

    function approve(address owner, address spender, uint256 amount) external {
        accounts[owner].allowance[spender] = amount;
    }

    function set(uint256 row, uint256 column, uint256 value) external {
        table[row][column] = value;
    }

    function setAt(bytes32 row, uint256 column, uint256 value) external {
        assembly {
            mstore(0, column)
            mstore(32, row)
            sstore(keccak256(0, 64), value)
        }
    }
}

/// forge-config: default.symbolic.storage_layout = "zero_init"
contract SymbolicMappingHookChains is Test {
    Ledger ledger;
    uint256 total;
    uint256 writes;

    function setUp() public {
        ledger = new Ledger();
    }

    function onWrite(
        address,
        bytes32,
        bytes32,
        bytes32[] calldata,
        bytes32 oldValue,
        bytes32 newValue
    ) external {
        require(msg.sender == address(vm));
        writes++;
        total = total + uint256(newValue) - uint256(oldValue);
    }

    function checkDeposits(address owner, uint256 id, uint128 a, uint128 b) public {
        vm.registerMappingSstoreHook(address(ledger), 0, this.onWrite.selector);
        ledger.deposit(owner, id, a);
        ledger.deposit(owner, id, b);
        assert(writes == 2);
        assert(total == uint256(a) + b);
    }

    function checkApprove(address owner, address spender, uint256 amount) public {
        vm.registerMappingSstoreHook(address(ledger), 0, this.onWrite.selector);
        ledger.approve(owner, spender, amount);
        assert(writes == 0);
    }

    function checkParent(bytes32 row, uint256 value) public {
        vm.registerMappingSstoreHook(
            address(ledger), bytes32(uint256(1)), this.onWrite.selector
        );
        ledger.set(1, 2, value);
        ledger.setAt(row, 3, value);
        assert(writes == 1);
    }

    function testDeposits() public {
        checkDeposits(address(1), 2, 3, 4);
    }

    function testApprove() public {
        checkApprove(address(1), address(2), 3);
    }

    function testParent() public {
        checkParent(keccak256(abi.encode(1, 1)), 5);
    }
}
"#,
    );

    assert_symbolic_witness(cmd.args(symbolic_contract("SymbolicMappingHookChains")))
        .failure()
        .stdout_eq(str![[r#"
...
Ran 6 tests for test/SymbolicMappingHookChains.t.sol:SymbolicMappingHookChains
[PASS] checkApprove(address,address,uint256) ([METRICS])
[PASS] checkDeposits(address,uint256,uint128,uint128) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkParent(bytes32,uint256) ([METRICS])
[PASS] testApprove() ([GAS])
[PASS] testDeposits() ([GAS])
[FAIL: panic: assertion failed (0x01)] testParent() ([GAS])
Suite result: FAILED. 4 passed; 2 failed; 0 skipped; [ELAPSED]
...
"#]]);
}

// Like Forge, `vm.stopRecord` pauses recording but keeps the accesses for `vm.accesses`,
// `vm.expectEmit(emitter, 0)` reverts the frame that emits a matching log, a log without
// topics cannot fill the template of a non-anonymous `vm.expectEmit`, and the next non-static
// call must emit a pending `vm.expectEmit` or fail with `log != expected log`.
#[forgetest_init]
fn symbolic_stop_record_and_expect_emit_count_zero_match_forge(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicRecordAndEmitCount.t.sol",
        r#"
interface Vm {
    function record() external;
    function stopRecord() external;
    function accesses(address target) external returns (bytes32[] memory, bytes32[] memory);
    function expectEmit() external;
    function expectEmit(address emitter, uint64 count) external;
    function expectEmit(bool checkTopic1, bool checkTopic2, bool checkTopic3, bool checkData)
        external;
    function expectEmitAnonymous() external;
    function expectRevert() external;
    function mockCall(address callee, bytes calldata data, bytes calldata returnData) external;
}

contract Store {
    uint256 public a;
    uint256 public b;
    event Set(uint256 value);
    event Other(uint256 value);
    event Anon(uint256 value) anonymous;

    function setA(uint256 value) external {
        a = value;
        emit Set(value);
    }

    function setB(uint256 value) external {
        b = value;
        emit Other(value);
    }

    function noop() external {}

    function revertWithoutEmit() external pure {
        revert();
    }

    function setAThenRevert(uint256 value) external {
        emit Set(value);
        revert();
    }

    function emitAnon(uint256 value) external {
        emit Anon(value);
    }

    function halt() external {
        assembly {
            invalid()
        }
    }
}

contract SymbolicRecordAndEmitCount {
    Vm constant vm = Vm(0x7109709ECfa91a80626fF3989D68f67F5b1DD12D);
    event Set(uint256 value);
    event Other(uint256 value);
    event Anon(uint256 value) anonymous;
    Store store;

    function setUp() public {
        store = new Store();
    }

    function checkStopRecordKeepsAndPausesAccesses(uint256 value) public {
        vm.record();
        store.setA(value);
        vm.stopRecord();
        store.setB(value);
        (, bytes32[] memory writes) = vm.accesses(address(store));
        assert(writes.length == 1);
    }

    function checkExpectNoEmitFailsWhenEmitted(uint256 value) public {
        vm.expectEmit(address(store), 0);
        emit Set(value);
        store.setA(value);
    }

    function checkExpectNoEmitAllowsOtherEvent(uint256 value) public {
        vm.expectEmit(address(store), 0);
        emit Set(value);
        store.setB(value);
    }

    // Like Forge, only the matching log reverts, so the path where `value != 1` continues.
    function checkExpectNoEmitKeepsNonMatchingPath(uint256 value) public {
        vm.expectEmit(address(store), 0);
        emit Set(1);
        try store.setA(value) {} catch {}
        assert(value != 2);
    }

    // Like Forge, the revert of the emitting frame can be caught.
    function checkExpectNoEmitCaught(uint256 value) public {
        vm.expectEmit(address(store), 0);
        emit Set(value);
        try store.setA(value) {} catch {}
    }

    // Like Forge, `vm.expectRevert` sees the revert of the emitting frame.
    function checkExpectNoEmitUnderExpectRevert(uint256 value) public {
        vm.expectEmit(address(store), 0);
        emit Set(value);
        vm.expectRevert();
        store.setA(value);
    }

    function checkExpectNoEmitEndsAfterNextCall(uint256 value) public {
        vm.expectEmit(address(store), 0);
        emit Set(value);
        store.noop();
        store.setA(value);
    }

    function checkExpectNoEmitEndsAfterCodelessCall(uint256 value) public {
        vm.expectEmit(address(store), 0);
        emit Set(value);
        (bool success,) = address(0xdead).call("");
        assert(success);
        store.setA(value);
    }

    function checkExpectNoEmitEndsAfterMockedCall(uint256 value) public {
        vm.mockCall(address(store), abi.encodeCall(Store.noop, ()), "");
        vm.expectEmit(address(store), 0);
        emit Set(value);
        store.noop();
        store.setA(value);
    }

    function checkExpectNoEmitEndsAfterHaltedCall(uint256 value) public {
        vm.expectEmit(address(store), 0);
        emit Set(value);
        (bool success,) = address(store).call(abi.encodeCall(Store.halt, ()));
        assert(!success);
        store.setA(value);
    }

    // Like Forge, a reverted call does not end the expectation.
    function checkExpectNoEmitKeptAcrossRevertedCall(uint256 value) public {
        vm.expectEmit(address(store), 0);
        emit Set(value);
        try store.revertWithoutEmit() {} catch {}
        store.setA(value);
    }

    // Like Forge, logs with different topic counts never match, even on unchecked topics.
    function checkExpectEmitRequiresSameTopicCount(uint256 value) public {
        vm.expectEmit(false, false, false, true);
        bytes32 topic = Set.selector;
        assembly {
            mstore(0, value)
            log2(0, 32, topic, value)
        }
        store.setA(value);
    }

    // Like Forge, a static call does not end the expectation.
    function checkExpectNoEmitKeptAcrossStaticCall(uint256 value) public {
        vm.expectEmit(address(store), 0);
        emit Set(value);
        store.a();
        store.setA(value);
    }

    // Like Forge, a second expectation queues behind the first, and the call that meets the
    // queued one ends the count 0 one too.
    function checkQueuedExpectEmitAfterExpectNoEmit(uint256 value) public {
        vm.expectEmit(address(store), 0);
        emit Set(value);
        vm.expectEmit();
        emit Other(value);
        store.setB(value);
        store.setA(value);
    }

    // Like Forge, a log without topics cannot be the template of a count 0 expectation.
    function checkExpectNoEmitAnonymousTemplate(uint256 value) public {
        vm.expectEmit(address(store), 0);
        emit Anon(value);
        store.setA(value);
    }

    // Forge keeps a template set inside a reverted call, so this is reported as unsupported.
    function checkExpectNoEmitTemplateFromRevertedCall(uint256 value) public {
        vm.expectEmit(address(store), 0);
        try store.setAThenRevert(value) {} catch {}
        store.setA(value);
    }

    // Forge drops the expectation inside a reverted call, so this is reported as unsupported.
    function checkExpectNoEmitAnonymousInRevertedCall(uint256 value) public {
        vm.expectEmit(address(store), 0);
        try store.emitAnon(value) {} catch {}
        store.setA(value);
    }

    // Like Forge, a log without topics cannot be the template of a non-anonymous expectation.
    function checkExpectEmitAnonymousTemplate(uint256 value) public {
        vm.expectEmit();
        emit Anon(value);
        store.emitAnon(value);
    }

    function checkExpectEmitAnonymousMatches(uint256 value) public {
        vm.expectEmitAnonymous();
        emit Anon(value);
        store.emitAnon(value);
    }

    function checkExpectEmitInLaterCall(uint256 value) public {
        vm.expectEmit();
        emit Set(value);
        store.noop();
        store.setA(value);
    }

    // Like Forge, the failed call keeps the expectation, so a later call can meet it. The caught
    // failure message is a placeholder, so the symbolic run is incomplete; the `test` run passes.
    function checkExpectEmitCaughtFailureKeepsExpectation(uint256 value) public {
        vm.expectEmit();
        emit Set(value);
        (bool success,) = address(store).call(abi.encodeCall(Store.noop, ()));
        assert(!success);
        store.setA(value);
    }

    // Like Forge, the failure is an ABI-encoded string without an error selector.
    function checkExpectEmitFailureHasNoErrorSelector(uint256 value) public {
        vm.expectEmit();
        emit Set(value);
        (bool success, bytes memory data) = address(store).call(abi.encodeCall(Store.noop, ()));
        assert(!success);
        store.setA(value);
        assert(bytes4(data) == bytes4(keccak256("CheatcodeError(string)")));
    }

    function testStopRecordKeepsAndPausesAccesses() public {
        checkStopRecordKeepsAndPausesAccesses(1);
    }

    function testExpectNoEmitAllowsOtherEvent() public {
        checkExpectNoEmitAllowsOtherEvent(1);
    }

    function testExpectNoEmitCaught() public {
        checkExpectNoEmitCaught(1);
    }

    function testExpectNoEmitUnderExpectRevert() public {
        checkExpectNoEmitUnderExpectRevert(1);
    }

    function testExpectNoEmitEndsAfterNextCall() public {
        checkExpectNoEmitEndsAfterNextCall(1);
    }

    function testExpectNoEmitEndsAfterCodelessCall() public {
        checkExpectNoEmitEndsAfterCodelessCall(1);
    }

    function testExpectNoEmitEndsAfterMockedCall() public {
        checkExpectNoEmitEndsAfterMockedCall(1);
    }

    function testExpectNoEmitEndsAfterHaltedCall() public {
        checkExpectNoEmitEndsAfterHaltedCall(1);
    }

    function testExpectEmitAnonymousMatches() public {
        checkExpectEmitAnonymousMatches(1);
    }

    function testExpectEmitCaughtFailureKeepsExpectation() public {
        checkExpectEmitCaughtFailureKeepsExpectation(1);
    }
}
"#,
    );

    cmd.args(["test", "--match-contract", "SymbolicRecordAndEmitCount", "--match-test", "^test"])
        .assert_success();
    cmd.forge_fuse();

    assert_symbolic_witness(cmd.args([
        "test",
        "--symbolic",
        "--match-contract",
        "SymbolicRecordAndEmitCount",
        "--match-test",
        "^check",
    ]))
    .failure()
    .stdout_eq(str![[r#"
...
Ran 22 tests for test/SymbolicRecordAndEmitCount.t.sol:SymbolicRecordAndEmitCount
[PASS] checkExpectEmitAnonymousMatches(uint256) ([METRICS])
[FAIL: use vm.expectEmitAnonymous to match anonymous events; counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkExpectEmitAnonymousTemplate(uint256) ([METRICS])
[FAIL: incomplete symbolic execution (Stuck): unsupported symbolic execution feature: symbolic vm.expectEmit failure message] checkExpectEmitCaughtFailureKeepsExpectation(uint256) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkExpectEmitFailureHasNoErrorSelector(uint256) ([METRICS])
[FAIL: log != expected log; counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkExpectEmitInLaterCall(uint256) ([METRICS])
[FAIL: Set indexed topic count mismatch: expected 1, got 0; counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkExpectEmitRequiresSameTopicCount(uint256) ([METRICS])
[PASS] checkExpectNoEmitAllowsOtherEvent(uint256) ([METRICS])
[FAIL: incomplete symbolic execution (Stuck): unsupported symbolic execution feature: symbolic vm.expectEmit count 0 across a failed call] checkExpectNoEmitAnonymousInRevertedCall(uint256) ([METRICS])
[FAIL: use vm.expectEmitAnonymous to match anonymous events; counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkExpectNoEmitAnonymousTemplate(uint256) ([METRICS])
[PASS] checkExpectNoEmitCaught(uint256) ([METRICS])
[PASS] checkExpectNoEmitEndsAfterCodelessCall(uint256) ([METRICS])
[PASS] checkExpectNoEmitEndsAfterHaltedCall(uint256) ([METRICS])
[PASS] checkExpectNoEmitEndsAfterMockedCall(uint256) ([METRICS])
[PASS] checkExpectNoEmitEndsAfterNextCall(uint256) ([METRICS])
[FAIL: log emitted but expected 0 times; counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkExpectNoEmitFailsWhenEmitted(uint256) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkExpectNoEmitKeepsNonMatchingPath(uint256) ([METRICS])
[FAIL: log emitted but expected 0 times; counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkExpectNoEmitKeptAcrossRevertedCall(uint256) ([METRICS])
[FAIL: log emitted but expected 0 times; counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkExpectNoEmitKeptAcrossStaticCall(uint256) ([METRICS])
[FAIL: incomplete symbolic execution (Stuck): unsupported symbolic execution feature: symbolic vm.expectEmit count 0 across a failed call] checkExpectNoEmitTemplateFromRevertedCall(uint256) ([METRICS])
[PASS] checkExpectNoEmitUnderExpectRevert(uint256) ([METRICS])
[PASS] checkQueuedExpectEmitAfterExpectNoEmit(uint256) ([METRICS])
[PASS] checkStopRecordKeepsAndPausesAccesses(uint256) ([METRICS])
Suite result: FAILED. 10 passed; 12 failed; 0 skipped; [ELAPSED]
...
"#]]);
}

// An account at a symbolic address emits logs, reverts, creates contracts, and accesses storage as
// that address, so an expectation, a query, or a storage hook for a concrete address must not miss
// that where the two addresses are equal.
#[forgetest_init]
fn symbolic_accounts_act_as_their_symbolic_address(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicActor.t.sol",
        r#"
import "forge-std/Test.sol";
import {VmSafe} from "forge-std/Vm.sol";

contract Child {}

contract Actor {
    event Acted();

    uint256 public value;
    mapping(uint256 => uint256) values;

    function act() external {
        emit Acted();
    }

    function create() external returns (address) {
        return address(new Child());
    }

    function create2() external returns (address) {
        return address(new Child{salt: 0}());
    }

    function deployCode() external returns (address) {
        return Vm(address(uint160(uint256(keccak256("hevm cheat code"))))).deployCode("SymbolicActor.t.sol:Child");
    }

    function fail() external pure {
        revert("failed");
    }

    function set() external {
        values[0] = 1;
    }
}

contract Failing {
    constructor(Actor actor) {
        actor.fail();
    }
}

// The storage hooks that it registers call its fallback.
contract Observer is TestBase {
    uint256 public calls;
    address public self;

    fallback() external {
        calls++;
        self = address(this);
    }

    function observeLoads(address account) external {
        vm.registerSloadHook(account, 0);
    }

    function observeStores(address account) external {
        vm.registerSstoreHook(account, 0);
    }

    function observeValues(address account) external {
        vm.registerMappingSstoreHook(account, bytes32(uint256(1)), 0);
    }
}

contract SymbolicActor is Test {
    event Acted();

    address constant KNOWN = address(0x12345678);

    bytes code = type(Actor).runtimeCode;
    // Computed before the run, which does not know that the address is a hash.
    address predicted =
        vm.computeCreate2Address(bytes32(uint256(5)), keccak256(type(Actor).creationCode), address(this));

    function etched(address account) internal returns (Actor) {
        // Not a precompile or an account that the run knows.
        vm.assume(uint160(account) > type(uint16).max && uint160(account) < type(uint64).max);
        vm.etch(account, code);
        return Actor(account);
    }

    function checkExpectedEmitter(address account) public {
        Actor actor = etched(account);
        vm.expectEmit(account);
        emit Acted();
        actor.act();
    }

    function checkForbiddenEmitter(address account) public {
        Actor actor = etched(account);
        vm.expectEmit(KNOWN, 0);
        emit Acted();
        actor.act();
    }

    function checkRecordedEmitter(address account) public {
        Actor actor = etched(account);
        vm.recordLogs();
        actor.act();
        assert(vm.getRecordedLogs()[0].emitter != KNOWN);
    }

    function knownLogsJson() internal pure returns (string memory) {
        return string.concat(
            '[{"topics":["',
            vm.toString(Acted.selector),
            '"],"data":"0x","emitter":"',
            vm.toString(KNOWN),
            '"}]'
        );
    }

    function checkRecordedEmitterJson(address account) public {
        Actor actor = etched(account);
        vm.recordLogs();
        actor.act();
        assert(keccak256(bytes(vm.getRecordedLogsJson())) != keccak256(bytes(knownLogsJson())));
    }

    function checkRecordedEmitterJsonFixedLater(address account) public {
        Actor actor = etched(account);
        vm.recordLogs();
        actor.act();
        vm.assume(account == KNOWN);
        assert(keccak256(bytes(vm.getRecordedLogsJson())) == keccak256(bytes(knownLogsJson())));
    }

    // No hash is as small as KNOWN.
    function checkCreatedEmitter(bytes32 salt) public {
        Actor actor = new Actor{salt: salt}();
        vm.expectEmit(address(actor));
        emit Acted();
        actor.act();
        vm.expectEmit(KNOWN, 0);
        emit Acted();
        actor.act();
    }

    function checkForbiddenCreatedEmitter(bytes32 salt) public {
        bytes32 codeHash = keccak256(type(Actor).creationCode);
        address known = vm.computeCreate2Address(bytes32(uint256(5)), codeHash, address(this));
        Actor actor = new Actor{salt: salt}();
        vm.expectEmit(known, 0);
        emit Acted();
        actor.act();
    }

    function checkForbiddenPredictedEmitter(bytes32 salt) public {
        Actor actor = new Actor{salt: salt}();
        vm.expectEmit(predicted, 0);
        emit Acted();
        actor.act();
    }

    function checkCreate(address account) public {
        Actor actor = etched(account);
        assert(actor.create() == vm.computeCreateAddress(account, 0));
        assert(actor.create() == address(uint160(uint256(keccak256(abi.encodePacked(hex"d694", account, hex"01"))))));
        vm.setNonce(account, 0x80);
        assert(actor.create() == address(uint160(uint256(keccak256(abi.encodePacked(hex"d794", account, hex"8180"))))));
    }

    function checkCreateKnown(address account) public {
        assert(etched(account).create() != vm.computeCreateAddress(KNOWN, 0));
    }

    function checkCreate2Known(address account) public {
        etched(account).create2();
        address known = vm.computeCreate2Address(0, keccak256(type(Child).creationCode), KNOWN);
        assert(known.code.length == 0);
    }

    function checkDeployCodeKnown(address account) public {
        assert(etched(account).deployCode() != vm.computeCreateAddress(KNOWN, 0));
    }

    function checkExpectedReverter(address account) public {
        Actor actor = etched(account);
        vm.expectRevert(account);
        actor.fail();
        vm.expectRevert(account);
        new Failing(actor);
    }

    function checkExpectedCreatedReverter(bytes32 salt) public {
        bytes32 codeHash = keccak256(abi.encodePacked(type(Failing).creationCode, uint256(0)));
        vm.expectRevert(vm.computeCreate2Address(salt, codeHash, address(this)));
        new Failing{salt: salt}(Actor(address(0)));
    }

    // A run that `vm.assumeNoRevert` rejects sees other revert data.
    function checkAssumedReverter(address account) public {
        Actor actor = etched(account);
        vm.assumeNoRevert(VmSafe.PotentialRevert(KNOWN, false, "failed"));
        (, bytes memory data) = address(actor).call(abi.encodeCall(Actor.fail, ()));
        assert(keccak256(data) == keccak256(abi.encodeWithSignature("Error(string)", "failed")));
    }

    function checkAssumedReverterFixedLater(address account) public {
        Actor other = new Actor();
        Actor actor = etched(account);
        vm.assumeNoRevert(VmSafe.PotentialRevert(KNOWN, false, "failed"));
        try new Failing(actor) {} catch {}
        vm.assume(account == KNOWN);
        (, bytes memory data) = address(other).call(abi.encodeCall(Actor.fail, ()));
        assert(keccak256(data) == keccak256(abi.encodeWithSignature("Error(string)", "failed")));
    }

    function deployFailing(Actor actor) external {
        vm.expectRevert(KNOWN);
        vm.deployCode("SymbolicActor.t.sol:Failing", abi.encode(actor));
    }

    function checkReverterMessage(address account) public {
        Actor actor = etched(account);
        try this.deployFailing(actor) {} catch (bytes memory data) {
            string memory message = string.concat(
                "Reverter != expected reverter: ", vm.toString(address(1 << 20)), " != ", vm.toString(KNOWN)
            );
            assert(keccak256(data) != keccak256(abi.encodeWithSignature("CheatcodeError(string)", message)));
        }
    }

    function checkExpectedDeployer(address account) public {
        Actor actor = etched(account);
        vm.expectCreate(type(Child).runtimeCode, account);
        actor.create();
    }

    function checkExpectedCreatedDeployer(bytes32 salt) public {
        Actor actor = new Actor{salt: salt}();
        vm.expectCreate2(type(Child).runtimeCode, address(actor));
        actor.create2();
    }

    // Each creation meets the expectation at one of the two addresses.
    function checkExpectedEitherDeployer(address deployer) public {
        Actor first = new Actor();
        Actor second = new Actor();
        vm.assume((deployer == address(first)) != (deployer == address(second)));
        vm.expectCreate(type(Child).runtimeCode, deployer);
        first.create();
        second.create();
        assert(deployer != address(first));
    }

    function checkAccesses(address account) public {
        Actor actor = etched(account);
        vm.record();
        actor.value();
        (bytes32[] memory reads,) = vm.accesses(account);
        assert(reads.length == 1);
        vm.assume(account == KNOWN);
        (reads,) = vm.accesses(KNOWN);
        assert(reads.length == 1);
    }

    function checkAccessesKnown(address account) public {
        Actor actor = etched(account);
        vm.record();
        actor.value();
        (bytes32[] memory reads,) = vm.accesses(KNOWN);
        assert(reads.length == 0);
    }

    function checkLoadHookKnown(address account) public {
        Observer observer = new Observer();
        observer.observeLoads(KNOWN);
        etched(account).value();
        assert(observer.calls() == 0);
    }

    function checkStoreHookKnown(address account) public {
        Observer observer = new Observer();
        observer.observeStores(KNOWN);
        etched(account).set();
        assert(observer.calls() == 0);
    }

    function checkMappingStoreHookKnown(address account) public {
        Observer observer = new Observer();
        observer.observeValues(KNOWN);
        etched(account).set();
        assert(observer.calls() == 0);
    }

    // Neither a hook for stores nor one of another contract observes the load.
    function checkUnobservedLoad(bytes32 salt) public {
        Observer observer = new Observer();
        observer.observeStores(predicted);
        observer.observeLoads(address(new Actor()));
        new Actor{salt: salt}().value();
        assert(observer.calls() == 0);
    }

    function checkHookCallback(address account) public {
        Actor actor = new Actor();
        Actor other = new Actor();
        etched(account);
        vm.etch(account, type(Observer).runtimeCode);
        Observer observer = Observer(account);
        observer.observeLoads(address(actor));
        observer.observeStores(address(actor));
        observer.observeValues(address(other));
        actor.value();
        assert(observer.self() == account);
        vm.assume(account == KNOWN);
        actor.value();
        actor.set();
        other.set();
        assert(observer.calls() == 4);
    }
}
"#,
    );

    assert_symbolic(cmd.args(symbolic_contract("^SymbolicActor$"))).failure().stdout_eq(str![[r#"
...
Ran 27 tests for test/SymbolicActor.t.sol:SymbolicActor
[PASS] checkAccesses(address) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] calldata=0x58f9aead0000000000000000000000000000000000000000000000000000000012345678 args=[0x0000000000000000000000000000000012345678]] checkAccessesKnown(address) ([METRICS])
[FAIL: incomplete symbolic execution (Stuck): unsupported symbolic execution feature: ambiguous symbolic vm.assumeNoRevert match] checkAssumedReverter(address) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] calldata=0xb8a9ccdc0000000000000000000000000000000000000000000000000000000012345678 args=[0x0000000000000000000000000000000012345678]] checkAssumedReverterFixedLater(address) ([METRICS])
[PASS] checkCreate(address) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] calldata=0xc23404990000000000000000000000000000000000000000000000000000000012345678 args=[0x0000000000000000000000000000000012345678]] checkCreate2Known(address) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] calldata=0x59c31a080000000000000000000000000000000000000000000000000000000012345678 args=[0x0000000000000000000000000000000012345678]] checkCreateKnown(address) ([METRICS])
[PASS] checkCreatedEmitter(bytes32) ([METRICS])
[FAIL: incomplete symbolic execution (Stuck): unsupported symbolic execution feature: symbolic vm.deployCode creator] checkDeployCodeKnown(address) ([METRICS])
[PASS] checkExpectedCreatedDeployer(bytes32) ([METRICS])
[PASS] checkExpectedCreatedReverter(bytes32) ([METRICS])
[PASS] checkExpectedDeployer(address) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] calldata=0xd19b12aa0000000000000000000000005615deb798bb3e4dfa0139dfa1b3d433cc23b72f args=[0x5615dEB798BB3E4dFa0139dFa1b3D433Cc23b72f]] checkExpectedEitherDeployer(address) ([METRICS])
[PASS] checkExpectedEmitter(address) ([METRICS])
[PASS] checkExpectedReverter(address) ([METRICS])
[FAIL: log emitted but expected 0 times; counterexample: 		[SENDER] [SENDER] calldata=0x9dd115c90000000000000000000000000000000000000000000000000000000000000005 args=[0x0000000000000000000000000000000000000000000000000000000000000005]] checkForbiddenCreatedEmitter(bytes32) ([METRICS])
[FAIL: log emitted but expected 0 times; counterexample: 		[SENDER] [SENDER] calldata=0xd91f9d7e0000000000000000000000000000000000000000000000000000000012345678 args=[0x0000000000000000000000000000000012345678]] checkForbiddenEmitter(address) ([METRICS])
[FAIL: log emitted but expected 0 times; counterexample: 		[SENDER] [SENDER] calldata=0xfc1969490000000000000000000000000000000000000000000000000000000000000005 args=[0x0000000000000000000000000000000000000000000000000000000000000005]] checkForbiddenPredictedEmitter(bytes32) ([METRICS])
[PASS] checkHookCallback(address) ([METRICS])
[FAIL: incomplete symbolic execution (Stuck): unsupported symbolic execution feature: storage hook at a symbolic address] checkLoadHookKnown(address) ([METRICS])
[FAIL: incomplete symbolic execution (Stuck): unsupported symbolic execution feature: storage hook at a symbolic address] checkMappingStoreHookKnown(address) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] calldata=0x51f616ae0000000000000000000000000000000000000000000000000000000012345678 args=[0x0000000000000000000000000000000012345678]] checkRecordedEmitter(address) ([METRICS])
[FAIL: incomplete symbolic execution (Stuck): unsupported symbolic execution feature: symbolic vm.getRecordedLogsJson emitter] checkRecordedEmitterJson(address) ([METRICS])
[PASS] checkRecordedEmitterJsonFixedLater(address) ([METRICS])
[FAIL: incomplete symbolic execution (Stuck): unsupported symbolic execution feature: symbolic vm.expectRevert mismatch data] checkReverterMessage(address) ([METRICS])
[FAIL: incomplete symbolic execution (Stuck): unsupported symbolic execution feature: storage hook at a symbolic address] checkStoreHookKnown(address) ([METRICS])
[PASS] checkUnobservedLoad(bytes32) ([METRICS])
Suite result: FAILED. 11 passed; 16 failed; 0 skipped; [ELAPSED]
...
"#]]);
}

// The run keeps the state of a symbolic address at an address of its own. A cheatcode that takes
// that address means another account, so it must not read or change this state.
#[forgetest_init]
fn symbolic_cheatcodes_reject_addresses_of_symbolic_accounts(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicReservedAddress.t.sol",
        r#"
import "forge-std/Test.sol";

contract SymbolicReservedAddress is Test {
    // The address of the state of `user`.
    address constant RESERVED = 0xfe8d3Ac56db7C0Fa6A7A9AD0290Cee096CB3CcB2;

    function checkLoad(address user) public {
        vm.assume(user.code.length == 0 && uint160(user) > type(uint16).max);
        vm.store(user, 0, bytes32(uint256(1)));
        assert(vm.load(RESERVED, 0) == bytes32(uint256(1)));
    }

    function checkDeal(address user) public {
        vm.deal(user, 1);
        vm.deal(RESERVED, 2);
        assert(user.balance == 2);
    }

    function checkMakePersistent(address user) public {
        vm.deal(user, 1);
        address[] memory accounts = new address[](1);
        accounts[0] = RESERVED;
        vm.makePersistent(accounts);
        assert(vm.isPersistent(user));
    }
}
"#,
    );

    assert_symbolic(cmd.args(symbolic_contract("SymbolicReservedAddress"))).failure().stdout_eq(
        str![[r#"
...
Ran 3 tests for test/SymbolicReservedAddress.t.sol:SymbolicReservedAddress
[FAIL: incomplete symbolic execution (Stuck): unsupported symbolic execution feature: address reserved for symbolic accounts] checkDeal(address) ([METRICS])
[FAIL: incomplete symbolic execution (Stuck): unsupported symbolic execution feature: address reserved for symbolic accounts] checkLoad(address) ([METRICS])
[FAIL: incomplete symbolic execution (Stuck): unsupported symbolic execution feature: address reserved for symbolic accounts] checkMakePersistent(address) ([METRICS])
Suite result: FAILED. 0 passed; 3 failed; 0 skipped; [ELAPSED]
...
"#]],
    );
}

// `setUp` runs concretely, where the `svm.*` helpers have no code, so a `setUp` that calls one
// fails with a reason that says so, while a `setUp` that fails without calling one keeps its
// reason.
#[forgetest_init]
fn symbolic_svm_helper_in_setup_explains_failure(prj: _, cmd: _) {
    prj.add_test(
        "SvmSetUp.t.sol",
        r#"
interface SVM {
    function createUint256(string memory name) external returns (uint256);
    function enableSymbolicStorage(address target) external;
    function snapshotState() external returns (uint256);
}

interface Vm {
    function etch(address target, bytes calldata code) external;
    function mockCall(address callee, bytes calldata data, bytes calldata returnData) external;
}

contract SvmSetUpCreate {
    SVM constant svm = SVM(0xF3993A62377BCd56AE39D773740A5390411E8BC9);
    uint256 supply;

    function setUp() public {
        supply = svm.createUint256("supply");
    }

    function checkSupply(uint256 x) public view {
        assert(supply + x >= x);
    }
}

contract SvmSetUpStorage {
    SVM constant svm = SVM(0xF3993A62377BCd56AE39D773740A5390411E8BC9);

    function setUp() public {
        svm.enableSymbolicStorage(address(this));
    }

    function checkNothing(uint256 x) public pure {
        assert(x == x);
    }
}

contract SvmSetUpUserMock {
    Vm constant vm = Vm(0x7109709ECfa91a80626fF3989D68f67F5b1DD12D);
    SVM constant svm = SVM(0xF3993A62377BCd56AE39D773740A5390411E8BC9);

    function setUp() public {
        vm.mockCall(address(svm), "", abi.encode(uint256(5)));
    }

    function testUserMockSurvivesSetUp() public {
        require(svm.createUint256("x") == 5, "mock removed");
    }
}

contract SvmSetUpEtch {
    Vm constant vm = Vm(0x7109709ECfa91a80626fF3989D68f67F5b1DD12D);
    SVM constant svm = SVM(0xF3993A62377BCd56AE39D773740A5390411E8BC9);
    uint256 value;

    function setUp() public {
        // Returns 5 for every call.
        vm.etch(address(svm), hex"600560005260206000f3");
        value = svm.createUint256("x");
    }

    function testEtchedHelperAnswersSetUp() public view {
        require(value == 5, "shim not called");
    }
}

contract SvmSetUpPlainCall {
    SVM constant svm = SVM(0xF3993A62377BCd56AE39D773740A5390411E8BC9);

    function setUp() public {
        (bool ok,) = address(svm).call("");
        require(ok, "plain call failed");
    }

    function testPlainCallInSetUp() public pure {}
}

contract SvmSetUpSnapshot {
    SVM constant svm = SVM(0xF3993A62377BCd56AE39D773740A5390411E8BC9);
    uint256 snapshot;

    function setUp() public {
        snapshot = svm.snapshotState();
    }

    function checkNothing(uint256 x) public pure {
        assert(x == x);
    }
}

contract SvmSetUpDelegateCall {
    SVM constant svm = SVM(0xF3993A62377BCd56AE39D773740A5390411E8BC9);

    function setUp() public {
        (bool ok,) =
            address(svm).delegatecall(abi.encodeWithSelector(SVM.createUint256.selector, "x"));
        require(ok, "delegatecall failed");
    }

    function testDelegateCallInSetUp() public pure {}
}

contract SvmSetUpRevert {
    SVM constant svm = SVM(0xF3993A62377BCd56AE39D773740A5390411E8BC9);

    function setUp() public {
        if (address(svm).code.length > 0) svm.createUint256("unused");
        revert();
    }

    function checkNothing(uint256 x) public pure {
        assert(x == x);
    }
}
"#,
    );

    let svm_reason = "svm.* symbolic helpers do not work in setUp, which runs concretely; call them \
                      in a check* or prove* test instead";
    // Solidity checks for code before calling a helper without a return value, so the call never
    // reaches the helper address.
    for (contract, reason) in [
        ("SvmSetUpCreate", svm_reason),
        ("SvmSetUpSnapshot", svm_reason),
        ("SvmSetUpStorage", "EvmError: Revert"),
        ("SvmSetUpRevert", "EvmError: Revert"),
    ] {
        cmd.forge_fuse()
            .args(["test", "--symbolic", "--match-contract", contract])
            .assert_failure()
            .stdout_eq(format!(
                "...\nRan 1 test for test/SvmSetUp.t.sol:{contract}\n[FAIL: {reason}] setUp() ([GAS])\n..."
            ));
    }

    // A user's mock of the helper, or code etched at it, answers the calls made in `setUp`, and
    // calls that cannot reach a helper, without its selector or by delegatecall, behave as before.
    for contract in
        ["SvmSetUpUserMock", "SvmSetUpEtch", "SvmSetUpPlainCall", "SvmSetUpDelegateCall"]
    {
        cmd.forge_fuse()
            .args(["test", "--symbolic", "--match-contract", contract])
            .assert_success();
    }
}

#[forgetest_init]
fn symbolic_lazy_address_aliasing_handles_prank_calls_chains_and_persistence(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicLazyAddressAliasing.t.sol",
        r#"
import "forge-std/Test.sol";

contract Sink {
    address public lastSender;
    address public lastOrigin;

    receive() external payable {
        lastSender = msg.sender;
        lastOrigin = tx.origin;
    }
}

contract SymbolicLazyAddressAliasingPass is Test {
    Sink sink;
    mapping(address => uint256) scores;

    function setUp() public {
        sink = new Sink();
        vm.deal(address(this), 100 ether);
    }

    function checkPrankAliasesDealtSender(address a, address b) public {
        vm.assume(a != address(sink) && b != address(sink));
        vm.deal(a, 10);
        vm.prank(b);
        (bool ok,) = address(sink).call{value: 4}("");
        if (a == b) {
            assertTrue(ok);
            assertEq(sink.lastSender(), a);
            assertEq(a.balance, 6);
            assertEq(b.balance, 6);
        }
    }

    function checkStartPrankAliasesWithOrigin(address a, address b, address c) public {
        vm.assume(a != address(sink) && b != address(sink));
        vm.deal(a, 5);
        vm.startPrank(b, c);
        (bool ok,) = address(sink).call{value: 5}("");
        vm.stopPrank();
        if (a == b) {
            assertTrue(ok);
            assertEq(sink.lastSender(), a);
            assertEq(sink.lastOrigin(), c);
            assertEq(a.balance, 0);
        }
    }

    /// forge-config: default.symbolic.symbolic_call_targets = true
    function checkSymbolicCallTargetAliasesDealtAccount(address a, address b) public {
        vm.assume(a != address(this) && b != address(this));
        vm.assume(a != address(sink) && b != address(sink));
        vm.deal(a, 10);
        (bool ok,) = b.call{value: 3}("");
        if (ok && a == b) {
            assertEq(a.balance, 13);
            assertEq(b.balance, 13);
        }
    }

    function checkAssumedEqualCallTargetResolves(address a, address b) public {
        vm.assume(a == b);
        vm.assume(a != address(this) && a != address(sink) && a > address(0x200));
        vm.assume(a.code.length == 0 && a != CONSOLE);
        vm.deal(a, 10);
        (bool ok,) = b.call{value: 3}("");
        assertTrue(ok);
        assertEq(a.balance, 13);
        assertEq(b.balance, 13);
    }

    function checkThreeAddressDealChain(address a, address b, address c) public {
        vm.deal(a, 1);
        vm.deal(b, 2);
        vm.deal(c, 4);
        assertEq(c.balance, 4);
        assertEq(b.balance, b == c ? 4 : 2);
        assertEq(a.balance, a == c ? 4 : (a == b ? 2 : 1));
    }

    function checkTransitiveAssumedAddressChain(address a, address b, address c) public {
        vm.deal(a, 7);
        vm.assume(a == b && b == c);
        assertEq(c.balance, 7);
        vm.deal(c, 9);
        assertEq(a.balance, 9);
        assertEq(b.balance, 9);
    }

    /// forge-config: default.symbolic.path_width = 2
    function checkManyReadOnlyAddressesSinglePath(
        address a0,
        address,
        address,
        address,
        address,
        address,
        address,
        address a7
    ) public {
        scores[a0] = 1;
        scores[a7] = 2;
        assert(scores[a7] == 2);
    }

    function checkMakeAndRevokePersistentAliases(address a, address b, address c) public {
        vm.assume(a > address(0x200) && b > address(0x200) && c > address(0x200));
        vm.makePersistent(a, b);
        vm.revokePersistent(c);
        assertEq(vm.isPersistent(a), a != c);
        assertEq(vm.isPersistent(b), b != c);
    }

    function checkMakePersistentSurvivesRevertToStateAcrossAliases(address a, address b) public {
        uint256 snap = vm.snapshotState();
        vm.makePersistent(a);
        assertTrue(vm.revertToState(snap));
        vm.revokePersistent(b);
        assertEq(vm.isPersistent(a), a != b);
    }
}

contract SymbolicLazyAddressAliasingCounterexamples is Test {
    Sink sink;

    function setUp() public {
        sink = new Sink();
        vm.deal(address(this), 100 ether);
    }

    function checkPrankAliasFindsEqualSenderCounterexample(address a, address b) public {
        vm.assume(a != address(this) && b != address(this));
        vm.assume(a != address(sink) && b != address(sink));
        vm.deal(a, 10);
        vm.prank(b);
        (bool ok,) = address(sink).call{value: 10}("");
        if (ok) {
            assert(a != b);
        }
    }

    /// forge-config: default.symbolic.symbolic_call_targets = true
    function checkSymbolicCallTargetFindsAliasCounterexample(address a, address b) public {
        vm.assume(a != address(this) && b != address(this));
        vm.assume(a != address(sink) && b != address(sink));
        vm.assume(a > address(0x200) && b > address(0x200));
        vm.deal(a, 10);
        (bool ok,) = b.call{value: 3}("");
        if (ok) {
            assert(a.balance == 10);
        }
    }

    function checkThreeAddressChainFindsAllEqualCounterexample(
        address a,
        address b,
        address c
    ) public {
        vm.assume(a > address(0x200) && b > address(0x200) && c > address(0x200));
        vm.assume(a != address(this) && a != address(sink) && a != address(vm));
        vm.deal(a, 1);
        vm.deal(b, 2);
        vm.deal(c, 4);
        vm.store(a, bytes32(0), bytes32(uint256(11)));
        vm.store(b, bytes32(uint256(1)), bytes32(uint256(22)));
        assert(
            !(
                a.balance == 4
                    && vm.load(c, bytes32(0)) == bytes32(uint256(11))
                    && vm.load(c, bytes32(uint256(1))) == bytes32(uint256(22))
            )
        );
    }

    function checkMakePersistentAliasFindsRevokeCounterexample(address a, address b) public {
        vm.makePersistent(a);
        vm.revokePersistent(b);
        assertTrue(vm.isPersistent(a));
    }

    function checkSecondaryFixedByAddSettlesPrimaryAlias(address a, address b) public {
        vm.deal(a, 10);
        vm.deal(b, 5);
        vm.assume(uint256(uint160(b)) + 1 == 0x1235);
        vm.deal(b, 7);
        assert(a.balance != 7);
    }

    function checkSecondaryFixedBySubSettlesPrimaryAlias(address a, address b) public {
        vm.deal(a, 10);
        vm.deal(b, 5);
        vm.assume(uint256(uint160(b)) - 1 == 0x1233);
        vm.deal(b, 7);
        assert(a.balance != 7);
    }

    function checkPrimaryFixedByAddSettlesSecondaryAlias(address a, address b) public {
        vm.deal(a, 10);
        vm.deal(b, 5);
        vm.assume(uint256(uint160(a)) + 1 == 0x1235);
        vm.deal(b, 7);
        assert(a.balance != 7);
    }

    function checkSecondaryFixedByBoundsSettlesPrimaryAlias(address a, address b) public {
        vm.deal(a, 10);
        vm.deal(b, 5);
        vm.assume(uint160(b) <= 0x1234 && uint160(b) >= 0x1234);
        vm.deal(b, 7);
        assert(a.balance != 7);
    }
}

contract SymbolicFourAddressDealBenchmark is Test {
    function checkFourAddressDealChain(address a, address b, address c, address d) public {
        vm.deal(a, 1);
        vm.deal(b, 2);
        vm.deal(c, 4);
        vm.deal(d, 8);
        assertEq(d.balance, 8);
        assertEq(c.balance, c == d ? 8 : 4);
        assertEq(b.balance, b == d ? 8 : (b == c ? 4 : 2));
        assertEq(a.balance, a == d ? 8 : (a == c ? 4 : (a == b ? 2 : 1)));
    }
}
"#,
    );

    let stdout = assert_symbolic_witness(cmd.forge_fuse().args(symbolic_contract("SymbolicLazyAddressAliasingPass")))
    .success()
    .stdout_eq(str![[r#"
...
Ran 9 tests for test/SymbolicLazyAddressAliasing.t.sol:SymbolicLazyAddressAliasingPass
[PASS] checkAssumedEqualCallTargetResolves(address,address) ([METRICS])
[PASS] checkMakeAndRevokePersistentAliases(address,address,address) ([METRICS])
[PASS] checkMakePersistentSurvivesRevertToStateAcrossAliases(address,address) ([METRICS])
[PASS] checkManyReadOnlyAddressesSinglePath(address,address,address,address,address,address,address,address) ([METRICS])
[PASS] checkPrankAliasesDealtSender(address,address) ([METRICS])
[PASS] checkStartPrankAliasesWithOrigin(address,address,address) ([METRICS])
[PASS] checkSymbolicCallTargetAliasesDealtAccount(address,address) ([METRICS])
[PASS] checkThreeAddressDealChain(address,address,address) ([METRICS])
[PASS] checkTransitiveAssumedAddressChain(address,address,address) ([METRICS])
Suite result: ok. 9 passed; 0 failed; 0 skipped; [ELAPSED]
...
"#]])
    .get_output()
    .stdout_lossy();
    assert!(
        stdout.contains(
            "checkManyReadOnlyAddressesSinglePath(address,address,address,address,address,address,address,address) (paths: 1,"
        ),
        "{stdout}"
    );

    assert_symbolic_witness(cmd.forge_fuse().args(symbolic_contract("SymbolicLazyAddressAliasingCounterexamples")))
    .failure()
    .stdout_eq(str![[r#"
...
Ran 8 tests for test/SymbolicLazyAddressAliasing.t.sol:SymbolicLazyAddressAliasingCounterexamples
[FAIL: assertion failed; counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkMakePersistentAliasFindsRevokeCounterexample(address,address) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkPrankAliasFindsEqualSenderCounterexample(address,address) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkPrimaryFixedByAddSettlesSecondaryAlias(address,address) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkSecondaryFixedByAddSettlesPrimaryAlias(address,address) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkSecondaryFixedByBoundsSettlesPrimaryAlias(address,address) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkSecondaryFixedBySubSettlesPrimaryAlias(address,address) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkSymbolicCallTargetFindsAliasCounterexample(address,address) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkThreeAddressChainFindsAllEqualCounterexample(address,address,address) ([METRICS])
Suite result: FAILED. 0 passed; 8 failed; 0 skipped; [ELAPSED]
...
"#]]);

    let bench_output = cmd
        .forge_fuse()
        .args(symbolic_contract_json("SymbolicFourAddressDealBenchmark"))
        .assert_success()
        .get_output()
        .stdout
        .clone();
    let bench = json_test_result(
        &bench_output,
        "checkFourAddressDealChain(address,address,address,address)",
    );
    assert_eq!(bench["symbolic"]["status"], "pass", "{bench}");
    let stats = &bench["symbolic"]["solver"]["stats"];
    assert_eq!(stats["paths"], 15, "{bench}");
    assert!(
        stats["solver_queries"].as_u64().is_some_and(|queries| queries <= 10),
        "expected <= 10 solver queries on four-address vm.deal chain, got {stats}"
    );
    assert_eq!(
        stats["smt_queries"], 0,
        "expected 0 SMT queries on four-address vm.deal chain, got {stats}"
    );
}

// Zero-value non-isolated pranked calls keep the symbolic caller and origin lazy without forking
// over concrete accounts, while stateful follow-up calls or CREATEs under `vm.startPrank` still
// fork and update the aliased concrete account. Expected calls and mocks apply to a symbolic
// sender, origin, or `vm.deal` target, and a call that none of them can match keeps its one path.
#[forgetest_init]
fn symbolic_lazy_prank_skips_stateless_caller_fork_and_resolves_stateful_followups(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicLazyPrank.t.sol",
        r#"
import "forge-std/Test.sol";

contract Peer {}

contract CreatedChild {
    address public creator;
    address public origin;

    constructor() payable {
        creator = msg.sender;
        origin = tx.origin;
    }
}

contract LazyPrankTarget {
    address public lastCaller;
    address public lastOrigin;
    uint256 public paid;

    function recordCaller() external returns (address) {
        lastCaller = msg.sender;
        lastOrigin = tx.origin;
        return msg.sender;
    }

    function inspectCaller() external view returns (address, address, uint256, uint256) {
        return (msg.sender, tx.origin, msg.sender.code.length, tx.origin.code.length);
    }

    function pay() external payable {
        lastCaller = msg.sender;
        paid += msg.value;
    }

    function pingEmpty() external returns (bool ok) {
        (ok,) = msg.sender.call("");
    }

    function pingSelector() external returns (uint256 result) {
        (bool ok, bytes memory data) = msg.sender.call(abi.encodeWithSelector(bytes4(0x12345678)));
        require(ok);
        result = abi.decode(data, (uint256));
    }

    function pingAfterExpectingNoCall(address callee) external {
        Vm(address(uint160(uint256(keccak256("hevm cheat code"))))).expectCall(callee, "", 0);
        (bool ok,) = msg.sender.call("");
        require(ok);
    }

    function refundOrigin() external {
        (bool ok,) = tx.origin.call{value: 1}("");
        require(ok);
    }

    function refundCallerWithHighBit() external payable {
        bool ok;
        assembly {
            ok := call(gas(), add(caller(), shl(160, 1)), 1, 0, 0, 0, 0)
        }
        require(ok);
    }

    function refundCallerIte(bool flag) external payable {
        address to = flag ? msg.sender : address(0xdead);
        (bool ok,) = to.call{value: 1}("");
        require(ok);
    }
}

contract MockCallbackTarget {
    fallback(bytes calldata) external returns (bytes memory) {
        return abi.encode(uint256(77));
    }
}

interface Svm {
    function createCalldata(address target) external returns (bytes memory);
}

contract Bomb {
    address public owner;

    function setOwner() external {
        owner = msg.sender;
    }

    function boom() external {
        selfdestruct(payable(msg.sender));
    }

    function boomOrigin() external {
        selfdestruct(payable(tx.origin));
    }

    function boomOwner() external {
        selfdestruct(payable(owner));
    }
}

contract ConcreteSenderConsumer {
    address constant VM_ADDRESS = address(uint160(uint256(keccak256("hevm cheat code"))));
    address constant SVM_ADDRESS = address(0xF3993A62377BCd56AE39D773740A5390411E8BC9);

    function setCoinbaseToSender() external {
        (bool ok,) = VM_ADDRESS.call(abi.encodeWithSignature("coinbase(address)", msg.sender));
        require(ok);
    }

    function calldataForSenderPair(address a, address b) external returns (bytes memory data) {
        if (msg.sender == a || msg.sender == b) {
            data = Svm(SVM_ADDRESS).createCalldata(msg.sender);
        }
    }
}

contract SimplePingTarget {
    uint256 public hits;

    function ping(uint256 x) external {
        if (x == 42) {
            hits += 1;
        }
    }
}

// An address that is neither a precompile nor an account of these tests.
function isUnknown(address who) pure returns (bool) {
    return uint160(who) > 0x100ff && uint160(who) < 2 ** 64;
}

contract SymbolicLazyPrankSinglePath is Test {
    LazyPrankTarget target;
    Peer fundedPeer;

    function setUp() public {
        target = new LazyPrankTarget();
        fundedPeer = new Peer();
        vm.deal(address(fundedPeer), 5);
        for (uint256 i = 0; i < 36; i++) {
            new Peer();
        }
    }

    /// forge-config: default.isolate = false
    function checkZeroValuePrankCallExploresOnePath(address who) public {
        vm.prank(who);
        address seen = target.recordCaller();
        assert(seen == who);
        assert(target.lastCaller() == who);
    }

    /// forge-config: default.isolate = false
    function checkZeroValuePrankWithOriginExploresOnePath(address who, uint160 originBits) public {
        address origin = address(originBits);
        vm.prank(who, origin);
        address seen = target.recordCaller();
        assert(seen == who);
        assert(target.lastCaller() == who);
        assert(target.lastOrigin() == origin);
    }

    /// forge-config: default.isolate = false
    function checkPrankStaticCallExploresOnePath(address who, uint160 originBits) public {
        address origin = address(originBits);
        vm.prank(who, origin);
        (address callerSeen, address originSeen, uint256 callerCode, uint256 originCode) =
            target.inspectCaller();
        assert(callerSeen == who);
        assert(originSeen == origin);
        assert(callerCode <= address(this).code.length);
        assert(originCode <= address(this).code.length);
    }
}

contract SymbolicHooksSinglePath is Test {
    LazyPrankTarget target = new LazyPrankTarget();

    function checkPrankedAddressesMeetExpectedCalls(address who, address origin) public {
        vm.assume(isUnknown(who) && isUnknown(origin) && who != origin);
        vm.deal(address(target), 1);
        vm.expectCall(who, "", 2);
        vm.expectCall(origin, 1, "");
        vm.startPrank(who, origin);
        target.pingEmpty();
        target.pingEmpty();
        target.refundOrigin();
    }

    function checkWrittenTargetMeetsExpectedCalls(address to) public {
        vm.assume(isUnknown(to));
        vm.deal(to, 1);
        vm.expectCall(to, hex"01", 1);
        vm.expectCall(to, "", 1);
        (bool ok,) = to.call(hex"01");
        assert(ok);
    }

    // The sender is not the callee of the first hook, and the call lacks the data of the second.
    function checkPrankCallbackMissesOtherHooks(address who) public {
        vm.assume(isUnknown(who) && who != address(0xA11CE));
        vm.expectCall(address(0xA11CE), "", 0);
        vm.mockFunction(who, address(this), abi.encodeWithSelector(bytes4(0x12345678)));
        vm.prank(who);
        assert(target.pingEmpty());
    }

    // The created contract is assumed not to be at the target, which another hash placed.
    function checkCreatedContractMeetsOwnHookOnly(bytes32 salt) public {
        MockCallbackTarget mockImpl = new MockCallbackTarget();
        address created = address(new Peer{salt: salt}());
        vm.expectCall(address(target), "", 0);
        (bool ok,) = created.call("");
        assert(!ok);
        vm.mockFunction(created, address(mockImpl), "");
        (ok,) = created.call("");
        assert(ok);
    }
}

contract SymbolicStartPrankStatefulFollowup is Test {
    LazyPrankTarget target;
    Peer fundedPeer;
    address saltedPeer;

    function setUp() public {
        saltedPeer = vm.computeCreate2Address(
            bytes32(uint256(5)), keccak256(type(Peer).creationCode), address(this)
        );
        target = new LazyPrankTarget();
        fundedPeer = new Peer();
        vm.deal(address(fundedPeer), 5);
        new Peer();
        new Peer();
    }

    /// forge-config: default.isolate = false
    function checkStartPrankStatelessThenValueCallAliasesFundedContract(address who) public {
        vm.startPrank(who);
        target.recordCaller();
        (bool ok,) = address(target).call{value: 3}(abi.encodeCall(LazyPrankTarget.pay, ()));
        vm.stopPrank();
        if (ok && who == address(fundedPeer)) {
            assert(address(fundedPeer).balance != 2 || address(target).balance != 3);
        }
    }

    /// forge-config: default.isolate = false
    function checkStartPrankStatelessThenValueCallPreservesBalances(address who) public {
        vm.startPrank(who);
        target.recordCaller();
        (bool ok,) = address(target).call{value: 3}(abi.encodeCall(LazyPrankTarget.pay, ()));
        vm.stopPrank();
        if (who == address(fundedPeer)) {
            assert(ok && address(fundedPeer).balance == 2 && address(target).balance == 3);
        }
    }

    /// forge-config: default.isolate = false
    function checkStartPrankStatelessThenCreateAliasesFundedCreator(address who, address origin)
        public
    {
        uint64 nonceBefore = vm.getNonce(address(fundedPeer));
        address predicted = vm.computeCreateAddress(address(fundedPeer), nonceBefore);
        vm.startPrank(who, origin);
        target.recordCaller();
        try new CreatedChild{value: 2}() returns (CreatedChild child) {
            if (who == address(fundedPeer)) {
                assert(
                    address(child) != predicted
                        || child.creator() != address(fundedPeer)
                        || child.origin() != origin
                        || vm.getNonce(address(fundedPeer)) != nonceBefore + 1
                        || address(fundedPeer).balance != 3
                );
            }
        } catch {}
        vm.stopPrank();
    }

    /// forge-config: default.isolate = true
    function checkStartPrankStaticThenIsolatedCallBumpsConcreteNonce(address who) public {
        uint64 nonceBefore = vm.getNonce(address(fundedPeer));
        vm.startPrank(who);
        target.inspectCaller();
        target.recordCaller();
        vm.stopPrank();
        if (who == address(fundedPeer)) {
            assert(vm.getNonce(address(fundedPeer)) != nonceBefore + 1);
        }
    }

    function checkDealDeployThenExpectCallFindsCounterexample(address x) public {
        vm.deal(x, 10);
        new Peer();
        vm.expectCall(x, "");
    }

    /// forge-config: default.symbolic.symbolic_call_targets = true
    function checkDealDeployThenExpectCallFindsVmCounterexample(address x) public {
        vm.deal(x, 10);
        new Peer();
        vm.expectCall(x, "");
        (bool ok,) = x.call("");
        assertTrue(ok);
    }

    /// forge-config: default.symbolic.symbolic_call_targets = true
    function checkPrankValueRefundWithHighBitUpdatesCodelessBalance(address who) public {
        address alice = address(0xA11CE);
        vm.deal(alice, 5);
        vm.deal(address(target), 1);
        vm.prank(who);
        target.refundCallerWithHighBit();
        assert(alice.balance != 6);
    }

    /// forge-config: default.symbolic.symbolic_call_targets = true
    function checkPrankValueRefundIteUpdatesCodelessBalance(address who, bool flag) public {
        address alice = address(0xA11CE);
        vm.deal(alice, 5);
        vm.deal(address(target), 1);
        vm.prank(who);
        target.refundCallerIte(flag);
        assert(alice.balance != 6);
    }

    function checkPrankCallbackReachesExpectCallOnCodelessAccount(address who) public {
        address alice = address(0xA11CE);
        vm.deal(alice, 5);
        vm.expectCall(alice, "", 0);
        vm.prank(who);
        target.pingEmpty();
    }

    function checkPrankCallbackReachesMockFunctionOnCodelessAccount(address who) public {
        address alice = address(0xA11CE);
        MockCallbackTarget mockImpl = new MockCallbackTarget();
        vm.deal(alice, 5);
        vm.mockFunction(alice, address(mockImpl), abi.encodeWithSelector(bytes4(0x12345678)));
        vm.prank(who);
        try target.pingSelector() returns (uint256 result) {
            assert(result != 77);
        } catch {}
    }

    function checkPrankCallbackReachesExpectCallOnUnknownAccount(address who) public {
        vm.expectCall(address(0xA11CE), "", 0);
        vm.prank(who);
        target.pingEmpty();
    }

    function checkPrankCallbackReachesMockFunctionOnUnknownAccount(address who) public {
        vm.assume(isUnknown(who));
        MockCallbackTarget mockImpl = new MockCallbackTarget();
        vm.mockFunction(
            address(0xA11CE), address(mockImpl), abi.encodeWithSelector(bytes4(0x12345678))
        );
        vm.prank(who);
        try target.pingSelector() returns (uint256 result) {
            assert(result != 77);
        } catch {}
    }

    function checkPrankCallbackReachesMockCallOfSender(address who) public {
        vm.assume(isUnknown(who));
        vm.mockCall(who, abi.encodeWithSelector(bytes4(0x12345678)), abi.encode(uint256(77)));
        vm.prank(who);
        assert(target.pingSelector() != 77);
    }

    // The mocked function would run at an address that the path does not fix.
    function checkPrankCallbackReachesMockFunctionOfSender(address who) public {
        vm.assume(isUnknown(who));
        MockCallbackTarget mockImpl = new MockCallbackTarget();
        vm.mockFunction(who, address(mockImpl), abi.encodeWithSelector(bytes4(0x12345678)));
        vm.prank(who);
        assert(target.pingSelector() == 77);
    }

    // The pranked call is under way when its callee registers the expected call.
    /// forge-config: default.isolate = false
    function checkPrankCallbackReachesLaterExpectCall(address who) public {
        vm.prank(who);
        target.pingAfterExpectingNoCall(address(0xA11CE));
    }

    function checkWrittenTargetReachesExpectCallOnUnknownAccount(address to) public {
        vm.assume(isUnknown(to));
        vm.deal(to, 1);
        vm.expectCall(address(0xA11CE), "", 0);
        (bool ok,) = to.call("");
        assert(ok);
    }

    /// forge-config: default.symbolic.symbolic_call_targets = true
    function checkUnknownTargetReachesMockFunction(address to) public {
        vm.assume(isUnknown(to));
        MockCallbackTarget mockImpl = new MockCallbackTarget();
        vm.mockFunction(address(0xA11CE), address(mockImpl), "");
        (, bytes memory data) = to.call("");
        assert(data.length == 0);
    }

    /// forge-config: default.symbolic.symbolic_call_targets = true
    function checkUnknownTargetBesideExpectCallFindsCounterexample(address to) public {
        vm.assume(isUnknown(to));
        vm.expectCall(address(0xA11CE), "", 0);
        (bool ok,) = to.call("");
        assert(!ok);
    }

    function checkExpectCallsOnOneAccountAdd(address who) public {
        vm.assume(who == address(target));
        vm.expectCall(address(target), "");
        vm.expectCall(who, "");
        vm.expectCall(who, "");
        (bool ok,) = who.call("");
        (ok,) = who.call("");
        assert(!ok);
    }

    // Salt 5 puts the contract there, but the run does not know the input of a hash from `setUp`.
    function checkCreatedContractReachesExpectCallOnComputedAddress(bytes32 salt) public {
        address created = address(new Peer{salt: salt}());
        vm.expectCall(saltedPeer, "", 0);
        (bool ok,) = created.call("");
        assert(!ok);
    }

    function checkCountedExpectCallsOnOneAccountConflict(address first, address second) public {
        vm.expectCall(first, "", 0);
        vm.expectCall(second, "", 0);
    }

    function checkPrankSelfdestructBeneficiaryFindsContractCaller(address who) public {
        Bomb bomb = new Bomb();
        vm.deal(address(bomb), 1);
        uint256 b = address(this).balance;
        vm.prank(who);
        bomb.boom();
        assert(address(this).balance == b);
    }

    function checkPrankSelfdestructOriginFindsContractOrigin(address caller, address origin)
        public
    {
        Bomb bomb = new Bomb();
        vm.deal(address(bomb), 1);
        uint256 b = address(this).balance;
        vm.prank(caller, origin);
        bomb.boomOrigin();
        assert(address(this).balance == b);
    }

    function checkPrankSelfdestructStoredOwnerFindsContractOwner(address who) public {
        Bomb bomb = new Bomb();
        vm.deal(address(bomb), 1);
        uint256 b = address(this).balance;
        vm.prank(who);
        bomb.setOwner();
        bomb.boomOwner();
        assert(address(this).balance == b);
    }

    function checkPrankSelfdestructCreditsBeneficiary(address who) public {
        Bomb bomb = new Bomb();
        vm.assume(who != address(bomb));
        vm.deal(address(bomb), 1);
        uint256 before = who.balance;
        vm.prank(who);
        bomb.boom();
        assert(address(bomb).balance == 0);
        assert(who.balance == before + 1);
    }

    /// forge-config: default.isolate = false
    function checkPrankSelfdestructAliasesExistingSymbolicNonceAccount(address a, address b)
        public
    {
        Bomb bomb = new Bomb();
        vm.deal(address(bomb), 1);
        vm.assume(a != address(bomb) && a != address(this) && a != address(target) && a != address(fundedPeer));
        vm.assume(b != address(bomb) && b != address(this) && b != address(target) && b != address(fundedPeer));
        vm.assume(a.balance == 0);
        vm.setNonce(a, 3);
        vm.prank(b);
        bomb.boom();
        assert(a.balance == 0);
    }

    function checkPrankCoinbaseForksContractCaller(address who) public {
        ConcreteSenderConsumer consumer = new ConcreteSenderConsumer();
        vm.prank(who);
        consumer.setCoinbaseToSender();
        assert(block.coinbase != address(consumer));
    }

    function checkPrankCoinbaseTracksSymbolicAndConcreteUpdates(address who) public {
        ConcreteSenderConsumer consumer = new ConcreteSenderConsumer();
        vm.prank(who);
        consumer.setCoinbaseToSender();
        assert(block.coinbase == who);
        vm.coinbase(address(fundedPeer));
        assert(block.coinbase == address(fundedPeer));
    }

    /// forge-config: default.symbolic.max_calldata_bytes = 68
    function checkPrankCreateCalldataForksContractCaller(address who) public {
        ConcreteSenderConsumer consumer = new ConcreteSenderConsumer();
        SimplePingTarget pingA = new SimplePingTarget();
        SimplePingTarget pingB = new SimplePingTarget();
        vm.prank(who);
        bytes memory data = consumer.calldataForSenderPair(address(pingA), address(pingB));
        if (who == address(pingA)) {
            (bool ok,) = address(pingA).call(data);
            assert(!ok || pingA.hits() == 0);
        }
    }
}
"#,
    );

    let output = cmd
        .args(["test", "--symbolic", "--json", "--match-contract", "SinglePath$"])
        .assert_success()
        .get_output()
        .stdout
        .clone();

    for signature in [
        "checkZeroValuePrankCallExploresOnePath(address)",
        "checkZeroValuePrankWithOriginExploresOnePath(address,uint160)",
        "checkPrankStaticCallExploresOnePath(address,uint160)",
        "checkPrankedAddressesMeetExpectedCalls(address,address)",
        "checkWrittenTargetMeetsExpectedCalls(address)",
        "checkPrankCallbackMissesOtherHooks(address)",
        "checkCreatedContractMeetsOwnHookOnly(bytes32)",
    ] {
        let result = json_test_result(&output, signature);
        assert_eq!(result["symbolic"]["status"], "pass", "{signature}: {result}");
        assert_eq!(
            result["symbolic"]["solver"]["stats"]["paths"], 1,
            "{signature}: expected 1 explored path, got {result}"
        );
    }

    assert_symbolic_witness(cmd.forge_fuse().args([
        "test",
        "--symbolic",
        "--match-contract",
        "SymbolicStartPrankStatefulFollowup",
    ]))
    .failure()
    .stdout_eq(str![[r#"
...
Ran 29 tests for test/SymbolicLazyPrank.t.sol:SymbolicStartPrankStatefulFollowup
[FAIL: vm.expectCall: counted expected calls can only bet set once; counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkCountedExpectCallsOnOneAccountConflict(address,address) ([METRICS])
[FAIL: expected call to 0x194bBc8a6C8AbB6E12BcecA3F844dEB325307bC2 with data 0x to be called 0 times, but was called 1 time; counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkCreatedContractReachesExpectCallOnComputedAddress(bytes32) ([METRICS])
[FAIL: expected call to [..] with data 0x to be called 1 time, but was called 0 times; counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkDealDeployThenExpectCallFindsCounterexample(address) ([METRICS])
[FAIL: [..]; counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkDealDeployThenExpectCallFindsVmCounterexample(address) ([METRICS])
[FAIL: expected call to [..] with data 0x to be called 3 times, but was called 2 times; counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkExpectCallsOnOneAccountAdd(address) ([METRICS])
[FAIL: expected call to [..] with data 0x to be called 0 times, but was called 1 time; counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkPrankCallbackReachesExpectCallOnCodelessAccount(address) ([METRICS])
[FAIL: expected call to 0x00000000000000000000000000000000000A11cE with data 0x to be called 0 times, but was called 1 time; counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkPrankCallbackReachesExpectCallOnUnknownAccount(address) ([METRICS])
[FAIL: incomplete symbolic execution (Stuck): unsupported symbolic execution feature: mocked or expected symbolic CALL target] checkPrankCallbackReachesLaterExpectCall(address) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkPrankCallbackReachesMockCallOfSender(address) ([METRICS])
[FAIL: incomplete symbolic execution (Stuck): unsupported symbolic execution feature: symbolic vm.mockFunction callee] checkPrankCallbackReachesMockFunctionOfSender(address) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkPrankCallbackReachesMockFunctionOnCodelessAccount(address) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkPrankCallbackReachesMockFunctionOnUnknownAccount(address) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkPrankCoinbaseForksContractCaller(address) ([METRICS])
[PASS] checkPrankCoinbaseTracksSymbolicAndConcreteUpdates(address) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkPrankCreateCalldataForksContractCaller(address) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkPrankSelfdestructAliasesExistingSymbolicNonceAccount(address,address) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkPrankSelfdestructBeneficiaryFindsContractCaller(address) ([METRICS])
[PASS] checkPrankSelfdestructCreditsBeneficiary(address) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkPrankSelfdestructOriginFindsContractOrigin(address,address) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkPrankSelfdestructStoredOwnerFindsContractOwner(address) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkPrankValueRefundIteUpdatesCodelessBalance(address,bool) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkPrankValueRefundWithHighBitUpdatesCodelessBalance(address) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkStartPrankStatelessThenCreateAliasesFundedCreator(address,address) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkStartPrankStatelessThenValueCallAliasesFundedContract(address) ([METRICS])
[PASS] checkStartPrankStatelessThenValueCallPreservesBalances(address) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkStartPrankStaticThenIsolatedCallBumpsConcreteNonce(address) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkUnknownTargetBesideExpectCallFindsCounterexample(address) ([METRICS])
[FAIL: incomplete symbolic execution (Stuck): unsupported symbolic execution feature: mocked or expected symbolic CALL target] checkUnknownTargetReachesMockFunction(address) ([METRICS])
[FAIL: expected call to 0x00000000000000000000000000000000000A11cE with data 0x to be called 0 times, but was called 1 time; counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkWrittenTargetReachesExpectCallOnUnknownAccount(address) ([METRICS])
Suite result: FAILED. 3 passed; 26 failed; 0 skipped; [ELAPSED]
...
"#]]);
}

#[forgetest_init]
fn symbolic_artifact_lookup_uses_project_artifacts(prj: _, cmd: _) {
    let source = r#"
import "forge-std/Test.sol";

contract SymbolicStaleBox {
    uint256 public value = 7;
}

contract SymbolicNamedBox {
    uint256 public value = 3;
}

contract SymbolicArtifactLookup is Test {
    function checkStaleArtifact(uint256 x) public {
        SymbolicStaleBox box =
            SymbolicStaleBox(vm.deployCode("SymbolicArtifactLookup.t.sol:SymbolicStaleBox"));
        assert(box.value() == 7 || x == 1);
    }

    function checkNameOnlyArtifact() public {
        SymbolicNamedBox box = SymbolicNamedBox(vm.deployCode("SymbolicNamedBox"));
        assert(box.value() == 3);
        assert(keccak256(vm.getDeployedCode("SymbolicNamedBox")) == keccak256(address(box).code));
    }
}
"#;
    // Leave artifacts of an older source in the default `out` directory.
    prj.add_test("SymbolicArtifactLookup.t.sol", source);
    cmd.arg("build").assert_success();
    prj.update_config(|config| config.out = "build".into());
    prj.add_test("SymbolicArtifactLookup.t.sol", &source.replace("value = 7", "value = 8"));

    let output = cmd
        .forge_fuse()
        .args(symbolic_contract_json("SymbolicArtifactLookup"))
        .assert_failure()
        .get_output()
        .stdout
        .clone();
    let result = json_test_result(&output, "checkStaleArtifact(uint256)");
    assert_eq!(result["symbolic"]["status"], "fail_counterexample", "{result}");
    assert_eq!(result["symbolic"]["replay"]["status"], "confirmed", "{result}");
    let result = json_test_result(&output, "checkNameOnlyArtifact()");
    assert_eq!(result["symbolic"]["status"], "pass", "{}", result["symbolic"]["incomplete"]);
}

// Like Forge, a failed artifact lookup reverts the cheatcode instead of stopping execution.
#[forgetest_init]
fn symbolic_missing_artifact_reverts_cheatcode(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicMissingArtifact.t.sol",
        r#"
import "forge-std/Test.sol";

interface VmStaticDeploy {
    function deployCode(string calldata) external view returns (address);
}

contract StaticDeployer {
    function tryDeploy(string memory what) external view returns (bool ok, uint256 len) {
        try VmStaticDeploy(address(uint160(uint256(keccak256("hevm cheat code"))))).deployCode(
            what
        ) returns (address) {
            ok = true;
        } catch (bytes memory err) {
            len = err.length;
        }
    }
}

contract Small {}

contract SymbolicMissingArtifact is Test {
    function checkMissingArtifactReverts() public {
        try vm.getCode("Missing.sol:Missing") returns (bytes memory) {
            assert(false);
        } catch (bytes memory err) {
            assert(keccak256(err) == keccak256(abi.encodeWithSignature(
                "CheatcodeError(string)", "vm.getCode: no matching artifact found")));
        }
        try vm.getDeployedCode("Missing.sol:Missing") returns (bytes memory) {
            assert(false);
        } catch (bytes memory err) {
            assert(keccak256(err) == keccak256(abi.encodeWithSignature(
                "CheatcodeError(string)", "vm.getDeployedCode: no matching artifact found")));
        }
        try vm.deployCode("Missing.sol:Missing") returns (address) {
            assert(false);
        } catch (bytes memory err) {
            assert(keccak256(err) == keccak256(abi.encodeWithSignature(
                "CheatcodeError(string)", "vm.deployCode: no matching artifact found")));
        }
    }

    function checkMissingArtifactFails() public {
        vm.deployCode("Missing.sol:Missing");
    }

    // Like Forge, a static `vm.deployCode` reverts with no data before the artifact lookup, also
    // when the STATICCALL comes from a non-static frame.
    function checkStaticDeployCodeRevertsEmpty() public {
        VmStaticDeploy svm = VmStaticDeploy(address(vm));
        uint64 nonce = vm.getNonce(address(this));
        try svm.deployCode("Missing.sol:Missing") returns (address) {
            assert(false);
        } catch (bytes memory err) {
            assert(err.length == 0);
        }
        try svm.deployCode("SymbolicMissingArtifact.t.sol:Small") returns (address) {
            assert(false);
        } catch (bytes memory err) {
            assert(err.length == 0);
        }
        assert(vm.getNonce(address(this)) == nonce);

        StaticDeployer deployer = new StaticDeployer();
        (bool ok, uint256 len) = deployer.tryDeploy("SymbolicMissingArtifact.t.sol:Small");
        assert(!ok && len == 0);
    }
}
"#,
    );

    assert_symbolic_witness(cmd.args(symbolic_contract("SymbolicMissingArtifact")))
        .failure()
        .stdout_eq(str![[r#"
...
Ran 3 tests for test/SymbolicMissingArtifact.t.sol:SymbolicMissingArtifact
[FAIL: vm.deployCode: no matching artifact found; counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkMissingArtifactFails() ([METRICS])
[PASS] checkMissingArtifactReverts() ([METRICS])
[PASS] checkStaticDeployCodeRevertsEmpty() ([METRICS])
...
"#]]);
}

#[forgetest_init]
fn symbolic_record_logs_filter(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicRecordLogsFilter.t.sol",
        r#"
import "forge-std/Test.sol";

interface FilterVm {
    function recordLogs(address[] calldata emitters, bytes32[] calldata selectors) external;
}

contract FilteredEmitter {
    event First(uint256 indexed value);
    event Second(uint256 indexed value);
    event Anonymous(bytes32 indexed topic) anonymous;

    function emitBoth(uint256 value) external {
        emit First(value);
        emit Second(value);
    }

    function emitAnonymous(bytes32 topic) external {
        emit Anonymous(topic);
    }

    function emitBothAndRevert(uint256 value) external {
        emit First(value);
        emit Second(value);
        revert();
    }
}

contract SymbolicRecordLogsFilter is Test {
    bytes32 constant FIRST = keccak256("First(uint256)");
    bytes32 constant SECOND = keccak256("Second(uint256)");

    FilteredEmitter emitter;
    FilteredEmitter other;
    uint256 stored;

    function setUp() public {
        emitter = new FilteredEmitter();
        other = new FilteredEmitter();
        record(address(emitter), FIRST);
    }

    /// Zero arguments leave their array empty.
    function record(address from, bytes32 selector) public {
        address[] memory emitters = new address[](from == address(0) ? 0 : 1);
        if (from != address(0)) emitters[0] = from;
        bytes32[] memory selectors = new bytes32[](selector == 0 ? 0 : 1);
        if (selector != 0) selectors[0] = selector;
        FilterVm(address(vm)).recordLogs(emitters, selectors);
    }

    function checkFilterFromSetUp(uint256 value) public {
        emitter.emitBoth(value);
        other.emitBoth(value);
        try emitter.emitBothAndRevert(value) {} catch {}

        Vm.Log[] memory logs = vm.getRecordedLogs();
        assertEq(logs.length, 1);
        assertEq(logs[0].emitter, address(emitter));
        assertEq(logs[0].topics[0], FIRST);
        assertEq(logs[0].topics[1], bytes32(value));
    }

    function checkFilterReplaced(uint256 value) public {
        record(address(0), SECOND);
        emitter.emitBoth(value);
        other.emitBoth(value);
        assertEq(vm.getRecordedLogs().length, 2);

        // The filter outlives the read.
        emitter.emitBoth(value);
        other.emitBoth(value);
        assertEq(vm.getRecordedLogs().length, 2);

        // A filter set in a call applies to its caller.
        this.record(address(other), FIRST);
        emitter.emitBoth(value);
        other.emitBoth(value);
        assertEq(vm.getRecordedLogs().length, 1);

        vm.recordLogs();
        emitter.emitBoth(value);
        other.emitBoth(value);
        assertEq(vm.getRecordedLogs().length, 4);
    }

    function onStore(address, bytes32, bytes32, bytes32) external {
        vm.recordLogs();
    }

    // The callback's `recordLogs` leaves the filter of the interrupted frame alone.
    function checkFilterAfterStorageHook(uint256 value) public {
        vm.registerSstoreHook(address(this), this.onStore.selector);
        stored = value;
        emitter.emitBoth(value);
        assertEq(vm.getRecordedLogs().length, 1);
    }

    function checkAnonymousKnownTopic(bytes32 topic, bytes32 unrelated) public {
        vm.assume(topic == FIRST && unrelated != FIRST);
        emitter.emitAnonymous(topic);
        emitter.emitAnonymous(unrelated);
        assertEq(vm.getRecordedLogs().length, 1);
    }

    function checkAnonymousUnknownTopic(bytes32 topic) public {
        emitter.emitAnonymous(topic);
        assertEq(vm.getRecordedLogs().length, topic == FIRST ? 1 : 0);
    }

    function checkAnonymousUnknownTopics(bytes32 topic, bytes32 unrelated) public {
        bytes32[] memory selectors = new bytes32[](2);
        (selectors[0], selectors[1]) = (FIRST, SECOND);
        FilterVm(address(vm)).recordLogs(new address[](0), selectors);
        emitter.emitAnonymous(topic);
        emitter.emitAnonymous(unrelated);
        uint256 expected = topic == FIRST || topic == SECOND ? 1 : 0;
        if (unrelated == FIRST || unrelated == SECOND) expected++;
        assertEq(vm.getRecordedLogs().length, expected);
    }

    // No address equals the selector, which only the solver can tell.
    function checkAnonymousAddressTopic(address who) public {
        emitter.emitAnonymous(bytes32(uint256(uint160(who))));
        assertEq(vm.getRecordedLogs().length, 0);
    }

    function checkAnonymousCounterexample(bytes32 topic) public {
        emitter.emitAnonymous(topic);
        assertEq(vm.getRecordedLogs().length, 0);
    }

    /// forge-config: default.symbolic.symbolic_call_targets = true
    function checkUnknownEmitter(bool first) public {
        FilteredEmitter target = first ? emitter : other;
        target.emitBoth(1);
        assertEq(vm.getRecordedLogs().length, first ? 1 : 0);
    }

    function checkCreatedEmitter(bytes32 salt) public {
        FilteredEmitter created = new FilteredEmitter{salt: salt}();
        vm.assume(address(created) != address(emitter));
        created.emitBoth(1);
        assertEq(vm.getRecordedLogs().length, 0);
    }

    event Second(uint256 indexed value);

    // `expectEmit` also sees the logs that the filter leaves out.
    function checkFilterKeepsExpectEmit(uint256 value) public {
        vm.expectEmit(address(emitter));
        emit Second(value);
        emitter.emitBoth(value);
        assertEq(vm.getRecordedLogs().length, 1);
    }

    uint256 hookLogs;

    // Never calls `recordLogs`, so a filter of the interrupted frame would show here.
    function onStoreReadLogs(address, bytes32, bytes32, bytes32) external {
        vm.getRecordedLogs();
        other.emitBoth(1);
        hookLogs = vm.getRecordedLogs().length;
    }

    function checkFilterSkipsStorageHook(uint256 value) public {
        vm.registerSstoreHook(address(this), this.onStoreReadLogs.selector);
        stored = value;
        assertEq(hookLogs, 2);
    }

    function checkCounterexample(uint256 value) public {
        emitter.emitBoth(value);
        assertEq(vm.getRecordedLogs().length, 2);
    }
}
"#,
    );

    assert_symbolic_witness(cmd.args(symbolic_contract("SymbolicRecordLogsFilter")))
        .failure()
        .stdout_eq(str![[r#"
...
Ran 13 tests for test/SymbolicRecordLogsFilter.t.sol:SymbolicRecordLogsFilter
[PASS] checkAnonymousAddressTopic(address) ([METRICS])
[FAIL: assertion failed: 1 != 0; counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkAnonymousCounterexample(bytes32) ([METRICS])
[PASS] checkAnonymousKnownTopic(bytes32,bytes32) ([METRICS])
[PASS] checkAnonymousUnknownTopic(bytes32) ([METRICS])
[PASS] checkAnonymousUnknownTopics(bytes32,bytes32) ([METRICS])
[FAIL: assertion failed: 1 != 2; counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkCounterexample(uint256) ([METRICS])
[PASS] checkCreatedEmitter(bytes32) ([METRICS])
[PASS] checkFilterAfterStorageHook(uint256) ([METRICS])
[PASS] checkFilterFromSetUp(uint256) ([METRICS])
[PASS] checkFilterKeepsExpectEmit(uint256) ([METRICS])
[PASS] checkFilterReplaced(uint256) ([METRICS])
[PASS] checkFilterSkipsStorageHook(uint256) ([METRICS])
[PASS] checkUnknownEmitter(bool) ([METRICS])
...
"#]]);
}

// An operand that the path fixes to one value counts as that value.
#[forgetest_init]
fn symbolic_cheatcodes_take_operands_fixed_by_the_path(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicFixedOperands.t.sol",
        r#"
import {Test} from "forge-std/Test.sol";

contract ValueSink {
    uint256 public total;

    function put(uint256 amount) external payable {
        total += amount;
    }
}

contract SymbolicFixedOperands is Test {
    address constant USER = address(0xBEEF0001);
    ValueSink sink;

    function setUp() public {
        sink = new ValueSink();
        vm.deal(address(this), 1 ether);
    }

    function checkExpectedValue(uint96 value, uint64 count) public {
        vm.assume(value == 5 && count == 2);
        vm.expectCall(address(sink), value, abi.encodeCall(ValueSink.put, (1)), count);
        sink.put{value: value}(1);
        sink.put{value: value}(1);
    }

    function checkLabel(address who) public {
        vm.assume(who == USER);
        vm.label(who, "user");
        assertEq(vm.getLabel(who), "user");
    }

    function checkString(uint256 number, address who, bool flag) public pure {
        vm.assume(number == 12 && who == USER && flag);
        assertEq(vm.toString(number), "12");
        assertEq(vm.toString(who), vm.toString(USER));
        assertEq(vm.toString(flag), "true");
    }

    function checkWrongString(uint256 number) public pure {
        if (number == 12) assertEq(vm.toString(number), "13");
    }
}
"#,
    );

    assert_symbolic_witness(cmd.args(symbolic_contract("SymbolicFixedOperands")))
        .failure()
        .stdout_eq(str![[r#"
...
Ran 4 tests for test/SymbolicFixedOperands.t.sol:SymbolicFixedOperands
[PASS] checkExpectedValue(uint96,uint64) ([METRICS])
[PASS] checkLabel(address) ([METRICS])
[PASS] checkString(uint256,address,bool) ([METRICS])
[FAIL: assertion failed: 12 != 13; counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkWrongString(uint256) ([METRICS])
...
"#]]);
}

// `vm.sign`, `vm.signCompact`, and `vm.getNonce` take the key or the address from a `Wallet`.
#[forgetest_init]
fn symbolic_wallet_cheatcodes(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicWallets.t.sol",
        r#"
import {Test, Vm} from "forge-std/Test.sol";

contract SymbolicWallets is Test {
    Vm.Wallet wallet;

    function setUp() public {
        wallet = vm.createWallet("signer");
    }

    function checkNonce(uint64 nonce) public {
        vm.setNonce(wallet.addr, 5);
        assertEq(vm.getNonce(wallet), 5);
        assertTrue(vm.getNonce(wallet) != nonce || nonce == 5);
    }

    function checkSign(bytes32 digest) public {
        (uint8 v, bytes32 r, bytes32 s) = vm.sign(wallet, digest);
        (uint8 keyV, bytes32 keyR, bytes32 keyS) = vm.sign(wallet.privateKey, digest);
        assertTrue(v == keyV && r == keyR && s == keyS);
        assertEq(ecrecover(digest, v, r, s), wallet.addr);
    }

    function checkSignCompact(bytes32 digest) public {
        (bytes32 r, bytes32 vs) = vm.signCompact(wallet, digest);
        (bytes32 keyR, bytes32 keyVs) = vm.signCompact(wallet.privateKey, digest);
        assertTrue(r == keyR && vs == keyVs);
    }

    function checkWrongNonce(uint64 nonce) public {
        vm.setNonce(wallet.addr, 5);
        assertTrue(vm.getNonce(wallet) != nonce);
    }
}
"#,
    );

    assert_symbolic_witness(cmd.args(symbolic_contract("SymbolicWallets"))).failure().stdout_eq(
        str![[r#"
...
Ran 4 tests for test/SymbolicWallets.t.sol:SymbolicWallets
[PASS] checkNonce(uint64) ([METRICS])
[PASS] checkSign(bytes32) ([METRICS])
[PASS] checkSignCompact(bytes32) ([METRICS])
[FAIL: assertion failed; counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkWrongNonce(uint64) ([METRICS])
...
"#]],
    );
}
