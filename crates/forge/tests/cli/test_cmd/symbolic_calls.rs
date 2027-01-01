use super::symbolic_helpers::{
    assert_symbolic, assert_symbolic_witness, symbolic_contract, symbolic_test,
};
use anvil::{NodeConfig, spawn};
use foundry_compilers::artifacts::EvmVersion;
use foundry_test_utils::{forgetest_init, snapbox::IntoData, str, util::OutputExt};

/// Asserts that none of `reasons`, unsupported-feature messages, appear in `stdout`.
fn assert_absent(stdout: &str, reasons: &[&str]) {
    for reason in reasons {
        assert!(!stdout.contains(reason), "{stdout}");
    }
}

// A child frame that halts exceptionally, stops after a call of its own, or runs an undefined or
// stack-underflowing opcode fails or returns no data without stopping the symbolic run.
#[forgetest_init]
fn symbolic_call_frames_halt_without_stopping_the_run(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicInvalidChildCall.t.sol",
        r#"
contract InvalidChild {
    fallback() external {
        assembly ("memory-safe") {
            invalid()
        }
    }
}

contract SymbolicInvalidChildCall {
    uint256 marker;

    function checkInvalidChildCall() public {
        InvalidChild child = new InvalidChild();
        marker = 17;
        (bool success, bytes memory output) = address(child).call("");
        assert(!success);
        assert(output.length == 0);
        assert(marker == 17);
    }
}
"#,
    );

    // A callee that stops, by STOP or by running past the end of its code, after a call of its
    // own returns no data, not the return data of that call. Initcode that does the same deploys
    // no code, and a callee that hits INVALID after a call reverts with no data.
    prj.add_test(
        "SymbolicStoppedCallee.t.sol",
        r#"
import "forge-std/Test.sol";

contract Inner {
    function value() external pure returns (uint256) {
        return 1;
    }
}

contract Outer {
    function callInner(Inner inner) external {
        inner.value();
    }

    function callInnerThenInvalid(Inner inner) external {
        inner.value();
        assembly ("memory-safe") {
            invalid()
        }
    }
}

contract SymbolicStoppedCallee is Test {
    function checkStoppedCalleeReturnsNoData(uint256 size) public {
        Outer outer = new Outer();
        Inner inner = new Inner();
        (bool success, bytes memory output) =
            address(outer).call(abi.encodeCall(Outer.callInner, (inner)));
        assert(success);
        assert(output.length == 0);

        vm.expectRevert(bytes(""));
        outer.callInnerThenInvalid(inner);

        // Runtime code that calls the identity precompile with 32 bytes, then runs past its end.
        bytes memory initcode = hex"6012600c60003960126000f3602a600052600060006020600060045afa50";
        address endless;
        assembly ("memory-safe") {
            endless := create(0, add(initcode, 0x20), mload(initcode))
        }
        (success, output) = endless.call("");
        assert(success);
        assert(output.length == 0);

        // Initcode `staticcall(gas(), 4, 3, 2, 1, 0)` to the identity precompile, which returns
        // 2 bytes, then STOP.
        initcode = hex"58585858585afa5000";
        address created;
        assembly ("memory-safe") {
            created := create(0, add(initcode, 0x20), mload(initcode))
        }
        assert(created != address(0));
        assert(created.code.length == 0);

        // The same call with a symbolic initcode size: at size 8 the initcode runs past its end,
        // and at size 9 it reaches INVALID. Bounds, not equalities, keep the size symbolic.
        initcode = hex"58585858585afa50fe";
        vm.assume(size >= 8);
        vm.assume(size <= 9);
        assembly ("memory-safe") {
            created := create(0, add(initcode, 0x20), size)
        }
        assert(size == 9 || created != address(0));
        assert(created.code.length == 0);
    }
}
"#,
    );

    prj.add_test(
        "SymbolicAssumeNoRevertInvalidChild.t.sol",
        r#"
import "forge-std/Test.sol";

contract InvalidAssumeNoRevertChild {
    fallback() external {
        assembly ("memory-safe") {
            invalid()
        }
    }
}

contract RevertingConstructorChild {
    constructor(uint256 x) {
        require(x != 5);
    }
}

contract SymbolicAssumeNoRevertInvalidChild is Test {
    function checkAssumeNoRevertInvalidChild() public {
        InvalidAssumeNoRevertChild child = new InvalidAssumeNoRevertChild();
        vm.assumeNoRevert();
        (bool success,) = address(child).call("");
        assertTrue(success);
    }

    // A CREATE leaves the assumption pending, so the catch branch's revert rejects the input.
    function checkAssumeNoRevertSkipsRevertingCreate(uint256 x) public {
        vm.assumeNoRevert();
        try new RevertingConstructorChild(x) {} catch {
            assert(false);
        }
    }
}
"#,
    );

    prj.add_test(
        "SymbolicInvalidOpcode.t.sol",
        &r#"
import "forge-std/Test.sol";

contract SymbolicInvalidOpcode is Test {
    uint256 marker;

    function checkCallToStackOverflowFails(uint256 value) public {
        // Init code that returns a runtime of one PUSH0 more than the stack holds.
        bytes memory init = hex"61040180600a5f395ff3PUSH0S";
        address child;
        assembly ("memory-safe") {
            child := create(0, add(init, 0x20), mload(init))
        }
        assertEq(child.code.length, 1025);
        marker = value;
        (bool ok, bytes memory output) = child.call("");
        assert(!ok);
        assertEq(output.length, 0);
        assertEq(marker, value);
    }

    function checkCallToFullStackSucceeds() public {
        // Init code that returns a runtime that fills the stack and stops.
        bytes memory init = hex"61040180600a5f395ff3FULL_STACK";
        address child;
        assembly ("memory-safe") {
            child := create(0, add(init, 0x20), mload(init))
        }
        assertEq(child.code.length, 1025);
        (bool ok,) = child.call("");
        assert(ok);
    }

    function checkCallToStackUnderflowFails(uint256 value) public {
        address child = address(0xC0DE);
        // ADD with an empty stack.
        vm.etch(child, hex"01");
        marker = value;
        (bool ok, bytes memory output) = child.call("");
        assert(!ok);
        assertEq(output.length, 0);
        assertEq(marker, value);
    }

    function checkCallToUndefinedOpcodeFails(uint256 value) public {
        address child = address(0xC0DE);
        // 0xCC is not an opcode.
        vm.etch(child, hex"cc");
        marker = value;
        (bool ok, bytes memory output) = child.call("");
        assert(!ok);
        assertEq(output.length, 0);
        assertEq(marker, value);
    }

    function checkCreateWithStackUnderflowFails(uint256 value) public {
        // ADDMOD with two of its three operands.
        bytes memory initcode = hex"6001600208";
        uint64 nonce = vm.getNonce(address(this));
        marker = value;
        address created;
        assembly ("memory-safe") {
            created := create(0, add(initcode, 0x20), mload(initcode))
        }
        assertEq(created, address(0));
        assertEq(vm.getNonce(address(this)), nonce + 1);
        assertEq(marker, value);
    }
}
"#
        .replace("PUSH0S", &"5f".repeat(1025))
        .replace("FULL_STACK", &format!("{}00", "5f".repeat(1024))),
    );

    assert_symbolic_witness(cmd.args(symbolic_contract(
        "^(SymbolicInvalidChildCall|SymbolicStoppedCallee|SymbolicAssumeNoRevertInvalidChild|SymbolicInvalidOpcode)$",
    )))
    .failure()
    .stdout_eq(
        str![[r#"
...
Ran 1 test for test/SymbolicInvalidChildCall.t.sol:SymbolicInvalidChildCall
[PASS] checkInvalidChildCall() ([METRICS])
Suite result: ok. 1 passed; 0 failed; 0 skipped; [ELAPSED]

Ran 1 test for test/SymbolicStoppedCallee.t.sol:SymbolicStoppedCallee
[PASS] checkStoppedCalleeReturnsNoData(uint256) ([METRICS])
Suite result: ok. 1 passed; 0 failed; 0 skipped; [ELAPSED]

Ran 2 tests for test/SymbolicAssumeNoRevertInvalidChild.t.sol:SymbolicAssumeNoRevertInvalidChild
[FAIL: assertion failed; counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkAssumeNoRevertInvalidChild() ([METRICS])
[PASS] checkAssumeNoRevertSkipsRevertingCreate(uint256) ([METRICS])
Suite result: FAILED. 1 passed; 1 failed; 0 skipped; [ELAPSED]

Ran 5 tests for test/SymbolicInvalidOpcode.t.sol:SymbolicInvalidOpcode
[PASS] checkCallToFullStackSucceeds() ([METRICS])
[PASS] checkCallToStackOverflowFails(uint256) ([METRICS])
[PASS] checkCallToStackUnderflowFails(uint256) ([METRICS])
[PASS] checkCallToUndefinedOpcodeFails(uint256) ([METRICS])
[PASS] checkCreateWithStackUnderflowFails(uint256) ([METRICS])
Suite result: ok. 5 passed; 0 failed; 0 skipped; [ELAPSED]
...
"#]]
        .unordered(),
    );
}

// CALLDATALOAD and CALLDATACOPY with symbolic offsets, destination and size, and CALL with a
// symbolic input offset and bounded symbolic input and output sizes are modeled.
#[forgetest_init]
fn symbolic_calldata_and_call_memory_operands_accept_symbolic_values(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicCalldataLoad.t.sol",
        r#"
contract SymbolicCalldataLoad {
    function checkSymbolicCalldataLoad(uint16 offset, uint256 marker) public pure {
        uint256 loaded;
        assembly {
            loaded := calldataload(offset)
        }

        if (offset == 36) {
            assert(loaded == marker);
        }
        if (offset >= msg.data.length) {
            assert(loaded == 0);
        }
    }
}
"#,
    );

    prj.add_test(
        "SymbolicCalldataCopy.t.sol",
        r#"
contract SymbolicCalldataCopy {
    function checkSymbolicCalldataCopy(uint16 offset, uint256 marker) public pure {
        uint256 copied;
        assembly {
            calldatacopy(0, offset, 32)
            copied := mload(0)
        }

        if (offset == 36) {
            assert(copied == marker);
        }
        if (offset >= msg.data.length) {
            assert(copied == 0);
        }
    }
}
"#,
    );

    prj.add_test(
        "SymbolicCalldataCopyDest.t.sol",
        r#"
contract SymbolicCalldataCopyDest {
    function checkSymbolicCalldataCopyDest(uint16 dest, uint256 marker) public pure {
        uint256 copied;
        assembly {
            calldatacopy(dest, 36, 32)
            copied := mload(0x80)
        }

        if (dest == 0x80) {
            assert(copied == marker);
        }
    }
}
"#,
    );

    prj.add_test(
        "SymbolicCalldataCopySize.t.sol",
        r#"
contract SymbolicCalldataCopySize {
    function checkSymbolicCalldataCopySize(uint8 n) public pure {
        uint256 size = uint256(n & 3);
        bytes memory copied = hex"aaaaaaaa";
        bytes4 selector = bytes4(keccak256("checkSymbolicCalldataCopySize(uint8)"));

        assembly {
            calldatacopy(add(copied, 0x20), 0, size)
        }

        if (size == 0) assert(copied[0] == bytes1(0xaa));
        if (size > 0) assert(copied[0] == selector[0]);
        if (size <= 1) assert(copied[1] == bytes1(0xaa));
        if (size > 1) assert(copied[1] == selector[1]);
        if (size <= 2) assert(copied[2] == bytes1(0xaa));
        if (size > 2) assert(copied[2] == selector[2]);
        assert(copied[3] == bytes1(0xaa));
    }
}
"#,
    );

    prj.add_test(
        "SymbolicCalldataCopyDestAndSize.t.sol",
        r#"
contract SymbolicCalldataCopyDestAndSize {
    function checkCalldataCopyDestAndSize(uint8 rawDest, uint8 rawSize, bytes32 marker) public {
        uint256 dest = 0x80 + uint256(rawDest);
        uint256 size = uint256(rawSize);
        require(size <= 32);

        bytes32 copied;
        assembly {
            calldatacopy(dest, 68, size)
            copied := mload(0xa0)
        }

        if (dest == 0xa0 && size == 32) {
            assert(copied == marker);
        }
    }
}
"#,
    );

    prj.add_test(
        "SymbolicCallInputOffset.t.sol",
        r#"
contract SymbolicCallInputOffsetHelper {
    function echo(uint256 value) external pure returns (uint256) {
        return value;
    }
}

contract SymbolicCallInputOffset {
    SymbolicCallInputOffsetHelper helper;

    function setUp() public {
        helper = new SymbolicCallInputOffsetHelper();
    }

    function checkSymbolicCallInputOffset(uint16 offset, uint256 marker) public view {
        bytes4 selector = SymbolicCallInputOffsetHelper.echo.selector;
        bool ok;
        uint256 out;
        address target = address(helper);
        assembly {
            mstore(0x80, selector)
            mstore(0x84, marker)
            ok := staticcall(gas(), target, offset, 36, 0, 32)
            out := mload(0)
        }

        if (offset == 0x80) {
            assert(ok);
            assert(out == marker);
        }
    }
}
"#,
    );

    prj.add_test(
        "SymbolicCallOutputSize.t.sol",
        r#"
contract SymbolicCallOutputSizeHelper {
    function marker() external pure returns (uint256) {
        return 0x1234;
    }
}

contract SymbolicCallOutputSize {
    SymbolicCallOutputSizeHelper helper;

    function setUp() public {
        helper = new SymbolicCallOutputSizeHelper();
    }

    function checkSymbolicCallOutputSize(uint8 rawSize) public view {
        bytes4 selector = SymbolicCallOutputSizeHelper.marker.selector;
        uint256 size = uint256(rawSize & 32);
        bool ok;
        uint256 out;
        address target = address(helper);
        assembly {
            mstore(0x80, selector)
            ok := staticcall(gas(), target, 0x80, 4, 0xa0, size)
            out := mload(0xa0)
        }

        assert(ok);
        if (size == 32) {
            assert(out == 0x1234);
        }
    }
}
"#,
    );

    prj.add_test(
        "SymbolicCallInputSize.t.sol",
        r#"
contract SymbolicCallInputSizeHelper {
    fallback() external {
        assembly {
            mstore(0, calldatasize())
            return(0, 32)
        }
    }
}

contract SymbolicCallInputSize {
    SymbolicCallInputSizeHelper helper;

    function setUp() public {
        helper = new SymbolicCallInputSizeHelper();
    }

    function checkSymbolicCallInputSize(uint8 rawSize, uint256 marker) public view {
        uint256 size = uint256(rawSize & 32);
        bool ok;
        uint256 out;
        address target = address(helper);
        assembly {
            mstore(0x80, marker)
            ok := staticcall(gas(), target, 0x80, size, 0xa0, 32)
            out := mload(0xa0)
        }

        assert(ok);
        assert(out == size);
    }
}
"#,
    );

    let stdout = assert_symbolic(cmd.args(symbolic_contract(
        "^Symbolic(Calldata(Load|Copy|CopyDest|CopySize|CopyDestAndSize)|Call(InputOffset|OutputSize|InputSize))$",
    )))
    .success()
    .stdout_eq(
        str![[r#"
...
Ran 1 test for test/SymbolicCalldataCopySize.t.sol:SymbolicCalldataCopySize
[PASS] checkSymbolicCalldataCopySize(uint8) ([METRICS])
Suite result: ok. 1 passed; 0 failed; 0 skipped; [ELAPSED]

Ran 1 test for test/SymbolicCalldataLoad.t.sol:SymbolicCalldataLoad
[PASS] checkSymbolicCalldataLoad(uint16,uint256) ([METRICS])
Suite result: ok. 1 passed; 0 failed; 0 skipped; [ELAPSED]

Ran 1 test for test/SymbolicCalldataCopyDest.t.sol:SymbolicCalldataCopyDest
[PASS] checkSymbolicCalldataCopyDest(uint16,uint256) ([METRICS])
Suite result: ok. 1 passed; 0 failed; 0 skipped; [ELAPSED]

Ran 1 test for test/SymbolicCalldataCopy.t.sol:SymbolicCalldataCopy
[PASS] checkSymbolicCalldataCopy(uint16,uint256) ([METRICS])
Suite result: ok. 1 passed; 0 failed; 0 skipped; [ELAPSED]

Ran 1 test for test/SymbolicCalldataCopyDestAndSize.t.sol:SymbolicCalldataCopyDestAndSize
[PASS] checkCalldataCopyDestAndSize(uint8,uint8,bytes32) ([METRICS])
Suite result: ok. 1 passed; 0 failed; 0 skipped; [ELAPSED]

Ran 1 test for test/SymbolicCallInputSize.t.sol:SymbolicCallInputSize
[PASS] checkSymbolicCallInputSize(uint8,uint256) ([METRICS])
Suite result: ok. 1 passed; 0 failed; 0 skipped; [ELAPSED]

Ran 1 test for test/SymbolicCallOutputSize.t.sol:SymbolicCallOutputSize
[PASS] checkSymbolicCallOutputSize(uint8) ([METRICS])
Suite result: ok. 1 passed; 0 failed; 0 skipped; [ELAPSED]

Ran 1 test for test/SymbolicCallInputOffset.t.sol:SymbolicCallInputOffset
[PASS] checkSymbolicCallInputOffset(uint16,uint256) ([METRICS])
Suite result: ok. 1 passed; 0 failed; 0 skipped; [ELAPSED]
...
"#]]
        .unordered(),
    )
    .get_output()
    .stdout_lossy();
    assert_absent(
        &stdout,
        &[
            "symbolic CALLDATACOPY dest",
            "symbolic CALLDATACOPY offset",
            "symbolic CALLDATACOPY size",
            "symbolic CALLDATALOAD offset",
            "symbolic CALL input offset",
            "symbolic CALL input size",
            "symbolic CALL output size",
        ],
    );
}

// Typed, low-level and `svm.createCalldata` external calls to known, symbolic and unknown targets
// and selectors run their callees and find the counterexamples they hide.
#[forgetest_init]
fn symbolic_external_calls_find_counterexamples(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicExternalCall.t.sol",
        r#"
contract Helper {
    function inc(uint256 x) external returns (uint256) {
        return x + 1;
    }
}

contract SymbolicExternalCall {
    Helper helper;

    function setUp() public {
        helper = new Helper();
    }

    function checkExternal(uint256 x) public {
        assert(helper.inc(x) != 43);
    }
}
"#,
    );

    prj.add_test(
        "SymbolicLowLevelCall.t.sol",
        r#"
import {Helper} from "./SymbolicExternalCall.t.sol";

contract CalldataWord {
    fallback() external {
        assembly {
            calldatacopy(0, 0, 32)
            return(0, 32)
        }
    }
}

contract SymbolicLowLevelCall {
    Helper helper;
    CalldataWord calldataWord;

    function setUp() public {
        helper = new Helper();
        calldataWord = new CalldataWord();
    }

    function checkLowLevel(uint256 x) public {
        (bool ok, bytes memory ret) =
            address(helper).call(abi.encodeWithSelector(Helper.inc.selector, x));
        require(ok);
        uint256 value = abi.decode(ret, (uint256));
        assert(value != 7);
    }

    // The callee gets the first 4 bytes of `x` and reads zeros past them.
    function checkShortCalldata(uint256 x) public {
        (, bytes memory ret) = address(calldataWord).call(msg.data[4:8]);
        assert(abi.decode(ret, (uint256)) == (x >> 224) << 224);
    }

    function checkShortCalldataIsWholeWord(uint256 x) public {
        (, bytes memory ret) = address(calldataWord).call(msg.data[4:8]);
        assert(abi.decode(ret, (uint256)) == x);
    }
}
"#,
    );

    prj.add_test(
        "SymbolicSelectorBackdoor.t.sol",
        r#"
contract SelectorTarget {
    function innocent(uint256) external pure returns (bool) {
        return false;
    }

    function backdoor(uint256 x) external pure returns (bool) {
        return x == 7;
    }
}

contract SymbolicSelectorBackdoor {
    SelectorTarget target;

    function setUp() public {
        target = new SelectorTarget();
    }

    function checkNoBackdoor(bytes4 selector, uint256 x) public {
        (bool ok, bytes memory ret) = address(target).call(
            abi.encodeWithSelector(selector, x)
        );
        if (ok && abi.decode(ret, (bool))) {
            assert(false);
        }
    }
}
"#,
    );

    prj.add_test(
        "SymbolicTargetBackdoor.t.sol",
        r#"
import "forge-std/Test.sol";

contract GoodTarget {
    function check(uint256) external pure returns (bool) {
        return true;
    }
}

contract BadTarget {
    function check(uint256 x) external pure returns (bool) {
        return x != 7;
    }
}

contract SymbolicTargetBackdoor is Test {
    GoodTarget good;
    BadTarget bad;

    function setUp() public {
        good = new GoodTarget();
        bad = new BadTarget();
    }

    /// forge-config: default.symbolic.symbolic_call_targets = true
    function checkNoBadTarget(address target, uint256 x) public {
        vm.assume(target == address(good) || target == address(bad));
        (bool ok, bytes memory ret) = target.call(
            abi.encodeWithSignature("check(uint256)", x)
        );
        require(ok);
        assert(abi.decode(ret, (bool)));
    }
}
"#,
    );

    prj.add_test(
        "SymbolicTargetMockMismatch.t.sol",
        r#"
import "forge-std/Test.sol";

contract RealToken {
    function balanceOf(address) external pure returns (uint256) {
        return 7;
    }
}

contract FiveToken {
    function balanceOf(address) external pure returns (uint256) {
        return 5;
    }
}

contract SymbolicTargetMockMismatch is Test {
    RealToken real;
    FiveToken five;

    function setUp() public {
        real = new RealToken();
        five = new FiveToken();
    }

    // The mock only covers `balanceOf(user)`; for `user != this` the real code answers 7.
    function checkMockedSymbolicTargetMayMiss(address callee, address user) public {
        vm.assume(callee == address(real) || callee == address(five));
        vm.mockCall(
            address(real),
            abi.encodeWithSelector(RealToken.balanceOf.selector, user),
            abi.encode(uint256(5))
        );
        assert(RealToken(callee).balanceOf(address(this)) == 5);
    }

    function checkMockedSymbolicTargetAlwaysHits(address callee) public {
        vm.assume(callee == address(real) || callee == address(five));
        vm.mockCall(
            address(real),
            abi.encodeWithSelector(RealToken.balanceOf.selector, address(this)),
            abi.encode(uint256(5))
        );
        assert(RealToken(callee).balanceOf(address(this)) == 5);
    }
}
"#,
    );

    // A failure inside one symbolic-target candidate must keep that candidate's constraints, so
    // the counterexample picks the failing target and inputs and replays.
    prj.add_test(
        "SymbolicTargetFailureState.t.sol",
        r#"
import "forge-std/Test.sol";

contract Good {
    function f(uint256 x) external pure returns (bool) {
        if (x != 12345) revert();
        return true;
    }
}

contract Bad {
    function f(uint256) external pure returns (bool) {
        revert();
    }
}

contract SymbolicTargetFailureState is Test {
    Good good;
    Bad bad;

    function setUp() public {
        good = new Good();
        bad = new Bad();
    }

    function checkExpectRevertOnSymbolicTarget(address target, uint256 x) public {
        vm.assume(target == address(good) || target == address(bad));
        vm.expectRevert();
        Good(target).f(x);
    }

    function checkForbiddenCallOnSymbolicTarget(address target, uint256 x) public {
        vm.assume(target == address(good) || target == address(bad));
        vm.expectCall(address(good), abi.encodeCall(Good.f, (12345)), 0);
        (bool ok,) = target.call(abi.encodeCall(Good.f, (x)));
        ok;
    }
}
"#,
    );

    prj.add_test(
        "SymbolicTargetDefaultOff.t.sol",
        r#"
contract SymbolicTargetDefaultOff {
    function checkTarget(address target) public {
        (bool ok,) = target.call("");
        require(ok);
    }
}
"#,
    );

    prj.add_test(
        "SymbolicSvmCreateCalldata.t.sol",
        r#"
interface Svm {
    function createCalldata(string calldata name) external returns (bytes memory);
    function createCalldata(string calldata name, bool includeViewAndPureFunctions)
        external
        returns (bytes memory);
    function createCalldata(string calldata filename, string calldata name) external returns (bytes memory);
    function createCalldata(address target) external returns (bytes memory);
}

interface IEmpty {}

contract OneSelectorTarget {
    uint256 value;

    function ping(uint256 newValue, bytes calldata memo) external {
        value = newValue ^ memo.length;
    }

    function last() external view returns (uint256) {
        return value;
    }
}

contract BackdoorToken {
    address public immutable holder;
    uint256 public holderBalance = 100;

    constructor(address holder_) {
        holder = holder_;
    }

    function transfer(address to, uint256 amount) external {
        require(msg.sender == holder && to != address(0));
        holderBalance -= amount;
    }

    function backdoor(address to, uint256 amount) external {
        require(to != address(0));
        holderBalance -= amount;
    }
}

contract SymbolicSvmCreateCalldata {
    address constant SVM_ADDRESS = address(0xF3993A62377BCd56AE39D773740A5390411E8BC9);
    address constant HOLDER = address(0x1001);
    OneSelectorTarget target;
    BackdoorToken token;

    function setUp() public {
        target = new OneSelectorTarget();
        token = new BackdoorToken(HOLDER);
    }

    /// forge-config: default.symbolic.max_calldata_bytes = 132
    function checkSvmCreateCalldataDispatch() public {
        bytes memory data = Svm(SVM_ADDRESS).createCalldata("SymbolicSvmCreateCalldata.t.sol", "OneSelectorTarget");
        (bool ok,) = address(target).call(data);
        assert(ok == (selectorOf(data) == OneSelectorTarget.ping.selector));
    }

    /// forge-config: default.symbolic.max_calldata_bytes = 132
    function checkSvmCreateCalldataViewFunctions() public {
        bytes memory data = Svm(SVM_ADDRESS).createCalldata("OneSelectorTarget", true);
        (bool ok,) = address(target).call(data);
        bytes4 selector = selectorOf(data);
        assert(
            ok == (selector == OneSelectorTarget.ping.selector || selector == OneSelectorTarget.last.selector)
        );
    }

    /// forge-config: default.symbolic.max_calldata_bytes = 100
    function checkSvmCreateCalldataNoBackdoor() public {
        checkNoBackdoor(Svm(SVM_ADDRESS).createCalldata("BackdoorToken"));
    }

    /// forge-config: default.symbolic.max_calldata_bytes = 100
    function checkSvmCreateCalldataAddressNoBackdoor() public {
        checkNoBackdoor(Svm(SVM_ADDRESS).createCalldata(address(token)));
    }

    /// forge-config: default.symbolic.max_calldata_bytes = 100
    function checkSvmCreateCalldataFallbackNoBackdoor() public {
        checkNoBackdoor(Svm(SVM_ADDRESS).createCalldata("IEmpty"));
    }

    function checkSvmCreateCalldataUnknownContract() public {
        Svm(SVM_ADDRESS).createCalldata("MissingContract");
    }

    function checkNoBackdoor(bytes memory data) internal {
        uint256 balance = token.holderBalance();
        (bool ok,) = address(token).call(data);
        assert(!ok || token.holderBalance() >= balance);
    }

    function selectorOf(bytes memory data) internal pure returns (bytes4 selector) {
        if (data.length >= 4) {
            assembly {
                selector := mload(add(data, 0x20))
            }
        }
    }
}
"#,
    );

    let stdout = assert_symbolic_witness(cmd.args(symbolic_contract(
        "^Symbolic(ExternalCall|LowLevelCall|SelectorBackdoor|TargetBackdoor|TargetMockMismatch|TargetFailureState|TargetDefaultOff|SvmCreateCalldata)$",
    )))
    .failure()
    .stdout_eq(
        str![[r#"
...
Ran 1 test for test/SymbolicExternalCall.t.sol:SymbolicExternalCall
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkExternal(uint256) ([METRICS])
Suite result: FAILED. 0 passed; 1 failed; 0 skipped; [ELAPSED]

Ran 3 tests for test/SymbolicLowLevelCall.t.sol:SymbolicLowLevelCall
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkLowLevel(uint256) ([METRICS])
[PASS] checkShortCalldata(uint256) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkShortCalldataIsWholeWord(uint256) ([METRICS])
Suite result: FAILED. 1 passed; 2 failed; 0 skipped; [ELAPSED]

Ran 1 test for test/SymbolicSelectorBackdoor.t.sol:SymbolicSelectorBackdoor
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkNoBackdoor(bytes4,uint256) ([METRICS])
Suite result: FAILED. 0 passed; 1 failed; 0 skipped; [ELAPSED]

Ran 1 test for test/SymbolicTargetBackdoor.t.sol:SymbolicTargetBackdoor
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkNoBadTarget(address,uint256) ([METRICS])
Suite result: FAILED. 0 passed; 1 failed; 0 skipped; [ELAPSED]

Ran 2 tests for test/SymbolicTargetMockMismatch.t.sol:SymbolicTargetMockMismatch
[PASS] checkMockedSymbolicTargetAlwaysHits(address) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkMockedSymbolicTargetMayMiss(address,address) ([METRICS])
Suite result: FAILED. 1 passed; 1 failed; 0 skipped; [ELAPSED]

Ran 2 tests for test/SymbolicTargetFailureState.t.sol:SymbolicTargetFailureState
[FAIL: next call did not revert as expected; counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkExpectRevertOnSymbolicTarget(address,uint256) ([METRICS])
[FAIL: expected call to 0x5615dEB798BB3E4dFa0139dFa1b3D433Cc23b72f with data 0xb3de648b0000000000000000000000000000000000000000000000000000000000003039 to be called 0 times, but was called 1 time; counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkForbiddenCallOnSymbolicTarget(address,uint256) ([METRICS])
Suite result: FAILED. 0 passed; 2 failed; 0 skipped; [ELAPSED]

Ran 1 test for test/SymbolicTargetDefaultOff.t.sol:SymbolicTargetDefaultOff
[PASS] checkTarget(address) ([METRICS])
Suite result: ok. 1 passed; 0 failed; 0 skipped; [ELAPSED]

Ran 6 tests for test/SymbolicSvmCreateCalldata.t.sol:SymbolicSvmCreateCalldata
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkSvmCreateCalldataAddressNoBackdoor() ([METRICS])
[PASS] checkSvmCreateCalldataDispatch() ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkSvmCreateCalldataFallbackNoBackdoor() ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkSvmCreateCalldataNoBackdoor() ([METRICS])
[FAIL: incomplete symbolic execution (Stuck): unsupported symbolic execution feature: symbolic svm.createCalldata unknown contract] checkSvmCreateCalldataUnknownContract() ([METRICS])
[PASS] checkSvmCreateCalldataViewFunctions() ([METRICS])
Suite result: FAILED. 2 passed; 4 failed; 0 skipped; [ELAPSED]
...
"#]]
        .unordered(),
    )
    .get_output()
    .stdout_lossy();
    assert_absent(
        &stdout,
        &[
            "unsupported symbolic execution feature: external CALL",
            "symbolic external CALL selector",
            "symbolic CALL target outside known contracts",
        ],
    );
}

// Call targets: known and symbolic targets, unknown selectors and failing callees.
#[forgetest_init]
fn symbolic_call_targets_and_dispatch(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicTargetDefaultAuto.t.sol",
        r#"
import "forge-std/Test.sol";

contract OnlyTarget {
    function check(uint256) external pure returns (bool) {
        return true;
    }
}

contract SymbolicTargetDefaultAuto is Test {
    OnlyTarget onlyTarget;

    function setUp() public {
        onlyTarget = new OnlyTarget();
    }

    function checkTarget(address target, uint256 x) public {
        vm.assume(target == address(onlyTarget));
        (bool ok, bytes memory ret) = target.call(
            abi.encodeWithSignature("check(uint256)", x)
        );
        require(ok);
        assert(abi.decode(ret, (bool)));
    }
}
"#,
    );

    prj.add_test(
        "SymbolicDelegateTarget.t.sol",
        r#"
import "forge-std/Test.sol";

contract SafeDelegateTarget {
    function ok(uint256) external pure returns (bool) {
        return true;
    }
}

contract OtherDelegateTarget {
    function ok(uint256) external pure returns (bool) {
        return true;
    }
}

contract SymbolicDelegateTarget is Test {
    SafeDelegateTarget safe;
    OtherDelegateTarget other;

    function setUp() public {
        safe = new SafeDelegateTarget();
        other = new OtherDelegateTarget();
    }

    /// forge-config: default.symbolic.symbolic_call_targets = true
    function checkDelegateTarget(address target, uint256 x) public {
        vm.assume(target == address(safe) || target == address(other));
        (bool ok, bytes memory ret) = target.delegatecall(
            abi.encodeWithSignature("ok(uint256)", x)
        );
        require(ok);
        assert(abi.decode(ret, (bool)));
    }
}
"#,
    );

    prj.add_test(
        "SymbolicUnknownSelector.t.sol",
        r#"
contract OneSelectorTarget {
    function ping() external pure returns (uint256) {
        return 1;
    }
}

contract SymbolicUnknownSelector {
    OneSelectorTarget target;

    function setUp() public {
        target = new OneSelectorTarget();
    }

    function checkUnknownSelector(bytes4 selector) public {
        (bool ok,) = address(target).call(abi.encodeWithSelector(selector));
        if (selector == OneSelectorTarget.ping.selector) {
            assert(ok);
        } else {
            assert(!ok);
        }
    }
}
"#,
    );

    prj.add_test(
        "SymbolicExternalRequire.t.sol",
        r#"
contract Helper {
    function rejectFortyTwo(uint256 x) external pure returns (bool) {
        require(x != 42, "hit");
        return true;
    }
}

contract SymbolicExternalRequire {
    Helper helper;

    function setUp() public {
        helper = new Helper();
    }

    function checkRequireCall(uint256 x) public {
        (bool ok,) = address(helper).call(
            abi.encodeWithSelector(Helper.rejectFortyTwo.selector, x)
        );
        if (x == 42) {
            assert(!ok);
        } else {
            assert(ok);
        }
    }
}
"#,
    );

    prj.add_test(
        "SymbolicUnboundedTarget.t.sol",
        r#"
import "forge-std/Test.sol";

contract SymbolicUnboundedTarget is Test {
    /// forge-config: default.symbolic.symbolic_call_targets = true
    function checkUnbounded(address target) public {
        if (uint160(target) <= 9 || target == address(this)) {
            return;
        }
        bool ok;
        assembly {
            ok := call(gas(), target, 0, 0, 0, 0, 0)
        }
        require(ok);
    }

    /// forge-config: default.symbolic.symbolic_call_targets = true
    function checkUnboundedInsufficientValue(address target) public {
        vm.assume(uint160(target) > 9 && target != address(this));
        vm.deal(address(this), 0);
        bool ok;
        assembly {
            ok := call(gas(), target, 1, 0, 0, 0, 0)
        }
        assert(!ok);
    }
}
"#,
    );

    prj.add_test(
        "SymbolicSvmBytes4Selector.t.sol",
        r#"
import {OneSelectorTarget} from "./SymbolicUnknownSelector.t.sol";

interface Svm {
    function createBytes4(string calldata name) external returns (bytes4);
}

contract SymbolicSvmBytes4Selector {
    address constant SVM_ADDRESS = address(0xF3993A62377BCd56AE39D773740A5390411E8BC9);
    OneSelectorTarget target;

    function setUp() public {
        target = new OneSelectorTarget();
    }

    function checkSvmBytes4Selector() public {
        bytes4 selector = Svm(SVM_ADDRESS).createBytes4("selector");
        (bool ok,) = address(target).call(abi.encodeWithSelector(selector));
        if (selector == OneSelectorTarget.ping.selector) {
            assert(ok);
        } else {
            assert(!ok);
        }
    }
}
"#,
    );

    let stdout = assert_symbolic(cmd.args(symbolic_contract(
        "^Symbolic(TargetDefaultAuto|DelegateTarget|UnknownSelector|ExternalRequire|UnboundedTarget|SvmBytes4Selector)$",
    )))
    .success()
    .stdout_eq(
        str![[r#"
...
Ran 1 test for test/SymbolicTargetDefaultAuto.t.sol:SymbolicTargetDefaultAuto
[PASS] checkTarget(address,uint256) ([METRICS])
Suite result: ok. 1 passed; 0 failed; 0 skipped; [ELAPSED]

Ran 1 test for test/SymbolicExternalRequire.t.sol:SymbolicExternalRequire
[PASS] checkRequireCall(uint256) ([METRICS])
Suite result: ok. 1 passed; 0 failed; 0 skipped; [ELAPSED]

Ran 1 test for test/SymbolicDelegateTarget.t.sol:SymbolicDelegateTarget
[PASS] checkDelegateTarget(address,uint256) ([METRICS])
Suite result: ok. 1 passed; 0 failed; 0 skipped; [ELAPSED]

Ran 1 test for test/SymbolicUnknownSelector.t.sol:SymbolicUnknownSelector
[PASS] checkUnknownSelector(bytes4) ([METRICS])
Suite result: ok. 1 passed; 0 failed; 0 skipped; [ELAPSED]

Ran 2 tests for test/SymbolicUnboundedTarget.t.sol:SymbolicUnboundedTarget
[PASS] checkUnbounded(address) ([METRICS])
[PASS] checkUnboundedInsufficientValue(address) ([METRICS])
Suite result: ok. 2 passed; 0 failed; 0 skipped; [ELAPSED]

Ran 1 test for test/SymbolicSvmBytes4Selector.t.sol:SymbolicSvmBytes4Selector
[PASS] checkSvmBytes4Selector() ([METRICS])
Suite result: ok. 1 passed; 0 failed; 0 skipped; [ELAPSED]
...
"#]]
        .unordered(),
    )
    .get_output()
    .stdout_lossy();
    assert_absent(
        &stdout,
        &[
            "symbolic CALL target",
            "symbolic external CALL selector",
            "unsupported symbolic execution feature: external CALL",
        ],
    );
}

// STATICCALL and DELEGATECALL context rules, and CALL and CALLCODE with concrete, symbolic and
// insufficient value.
#[forgetest_init]
fn symbolic_call_context_and_value_semantics(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicStaticCall.t.sol",
        r#"
contract Writer {
    uint256 value;

    function set(uint256 x) external {
        value = x;
    }
}

contract SymbolicStaticCall {
    Writer writer;

    function setUp() public {
        writer = new Writer();
    }

    function checkStatic(uint256 x) public view {
        (bool ok,) = address(writer).staticcall(
            abi.encodeWithSelector(Writer.set.selector, x)
        );
        assert(!ok);
    }
}
"#,
    );

    prj.add_test(
        "SymbolicStaticCallValue.t.sol",
        r#"
import "forge-std/Test.sol";

contract StaticValueSink {
    receive() external payable {}
}

contract StaticValueHelper {
    function callWithValue(address target, uint256 amount) external returns (bool ok) {
        assembly {
            ok := call(gas(), target, amount, 0, 0, 0, 0)
        }
    }
}

contract SymbolicStaticCallValue is Test {
    StaticValueSink sink;
    StaticValueHelper helper;

    function setUp() public {
        sink = new StaticValueSink();
        helper = new StaticValueHelper();
    }

    function checkStaticCallValue(uint256 amount) public {
        vm.assume(amount <= 1);
        (bool ok,) = address(helper).staticcall(
            abi.encodeCall(StaticValueHelper.callWithValue, (address(sink), amount))
        );
        assertEq(ok, amount == 0);
    }
}
"#,
    );

    prj.add_test(
        "SymbolicDelegateCall.t.sol",
        r#"
contract DelegateTarget {
    uint256 public value;

    function set(uint256 x) external {
        value = x;
    }
}

contract SymbolicDelegateCall {
    uint256 public value;
    DelegateTarget target;

    function setUp() public {
        target = new DelegateTarget();
    }

    function checkDelegate(uint256 x) public {
        (bool ok,) = address(target).delegatecall(
            abi.encodeWithSelector(DelegateTarget.set.selector, x)
        );
        require(ok);
        assert(value == x);
    }
}
"#,
    );

    prj.add_test(
        "SymbolicCheatcodeDelegateCall.t.sol",
        r#"
interface Vm {
    function assume(bool condition) external pure;
    function warp(uint256 timestamp) external;
}

contract SymbolicCheatcodeDelegateCall {
    Vm constant vm = Vm(0x7109709ECfa91a80626fF3989D68f67F5b1DD12D);

    // Like Forge, only CALL and STATICCALL reach a cheatcode. A DELEGATECALL or CALLCODE to the
    // cheatcode address runs its one-byte code and has no effect.
    function checkCheatcodeDelegateCall(uint256 x) public {
        (bool ok,) = address(vm).delegatecall(abi.encodeCall(Vm.assume, (x > 10)));
        assert(ok);
        (ok,) = address(vm).delegatecall(abi.encodeCall(Vm.warp, (12345)));
        assert(ok && block.timestamp != 12345);
        bytes memory data = abi.encodeCall(Vm.assume, (false));
        address target = address(vm);
        assembly {
            ok := callcode(gas(), target, 0, add(data, 32), mload(data), 0, 0)
        }
        assert(ok);
    }
}
"#,
    );

    prj.add_test(
        "SymbolicDirtyCallTarget.t.sol",
        r#"
contract DirtyTargetProbe {
    fallback() external {
        assembly {
            mstore(0, address())
            return(0, 32)
        }
    }
}

contract SymbolicDirtyCallTarget {
    DirtyTargetProbe probe;

    function setUp() public {
        probe = new DirtyTargetProbe();
    }

    // The callee's ADDRESS is the low 160 bits of a dirty CALL target word.
    function checkDirtyCallTarget() public view {
        uint256 clean = uint256(uint160(address(probe)));
        uint256 dirty = clean | (uint256(0xdead) << 160);
        uint256 seen;
        assembly {
            if iszero(staticcall(gas(), dirty, 0, 0, 0, 32)) { revert(0, 0) }
            seen := mload(0)
        }
        assert(seen == clean);
    }
}
"#,
    );

    // CALL with concrete and insufficient symbolic value.
    prj.add_test(
        "SymbolicValueCall.t.sol",
        r#"
import "forge-std/Test.sol";

contract Sink {
    receive() external payable {}
}

contract SymbolicValueCall is Test {
    Sink sink;

    function setUp() public {
        sink = new Sink();
    }

    function checkValueTransfer() public {
        vm.deal(address(this), 1);
        (bool ok,) = address(sink).call{value: 1}("");
        assert(ok);
        assert(address(this).balance == 0);
        assert(address(sink).balance == 1);

        (bool second,) = address(sink).call{value: 2}("");
        assert(!second);
        assert(address(sink).balance == 1);
    }
}
"#,
    );

    prj.add_test(
        "SymbolicInsufficientValueCall.t.sol",
        r#"
import "forge-std/Test.sol";

contract SymbolicValueSink {
    receive() external payable {}
}

contract SymbolicInsufficientValueCall is Test {
    SymbolicValueSink sink;

    function setUp() public {
        sink = new SymbolicValueSink();
    }

    function checkSymbolicInsufficientValue(uint256 amount) public {
        vm.assume(amount <= 2);
        vm.deal(address(this), 1);

        (bool ok,) = address(sink).call{value: amount}("");

        assert(ok == (amount <= 1));
        assertEq(address(sink).balance, ok ? amount : 0);
        assertEq(address(this).balance, ok ? 1 - amount : 1);
    }
}
"#,
    );

    prj.add_test(
        "SymbolicValueReceiverCall.t.sol",
        r#"
import "forge-std/Test.sol";

contract SymbolicValueReceiver {
    uint256 public last;

    function receiveValue() external payable returns (uint256) {
        last = msg.value;
        return msg.value;
    }
}

contract SymbolicValueReceiverCall is Test {
    SymbolicValueReceiver receiver;

    function setUp() public {
        receiver = new SymbolicValueReceiver();
    }

    function checkSymbolicValueTransfer(uint256 amount) public {
        vm.assume(amount <= 5);
        vm.deal(address(this), 5);

        (bool ok, bytes memory ret) = address(receiver).call{value: amount}(
            abi.encodeWithSelector(SymbolicValueReceiver.receiveValue.selector)
        );

        assert(ok);
        assertEq(abi.decode(ret, (uint256)), amount);
        assertEq(receiver.last(), amount);
        assertEq(address(receiver).balance, amount);
        assertEq(address(this).balance, 5 - amount);
    }
}
"#,
    );

    prj.add_test(
        "SymbolicCallcodeValue.t.sol",
        r#"
import "forge-std/Test.sol";

contract SymbolicCallcodeValueTarget {
    function echoValue() external payable returns (uint256) {
        return msg.value;
    }
}

contract SymbolicCallcodeValue is Test {
    SymbolicCallcodeValueTarget target;

    function setUp() public {
        target = new SymbolicCallcodeValueTarget();
    }

    function checkSymbolicCallcodeValue(uint256 amount) public {
        vm.assume(amount <= 8);
        vm.deal(address(this), 7);

        bytes memory input = abi.encodeWithSelector(SymbolicCallcodeValueTarget.echoValue.selector);
        uint256 echoed;
        bool ok;
        address callTarget = address(target);
        assembly {
            ok := callcode(gas(), callTarget, amount, add(input, 0x20), mload(input), 0x80, 0x20)
            echoed := mload(0x80)
        }

        assertEq(ok, amount <= 7);
        if (ok) {
            assertEq(echoed, amount);
        }
    }

    function checkPrankedCallcodeValue(uint256 amount) public {
        vm.assume(amount <= 1);
        address caller = address(0xBEEF);
        vm.deal(address(this), 0);
        vm.deal(caller, 1);
        vm.prank(caller);

        bytes memory input = abi.encodeWithSelector(SymbolicCallcodeValueTarget.echoValue.selector);
        uint256 echoed;
        bool ok;
        address callTarget = address(target);
        assembly {
            ok := callcode(gas(), callTarget, amount, add(input, 0x20), mload(input), 0x80, 0x20)
            echoed := mload(0x80)
        }

        assert(ok);
        assertEq(echoed, amount);
        assertEq(caller.balance, 1 - amount);
        assertEq(address(this).balance, amount);
    }

    function checkPrankedCallcodeOverflow() public {
        address caller = address(0xBEEF);
        vm.deal(address(this), type(uint256).max);
        vm.deal(caller, 1);
        vm.prank(caller);

        bytes memory input = abi.encodeWithSelector(SymbolicCallcodeValueTarget.echoValue.selector);
        bool ok;
        address callTarget = address(target);
        assembly {
            ok := callcode(gas(), callTarget, 1, add(input, 0x20), mload(input), 0, 0)
        }

        assert(ok);
        assertEq(caller.balance, 0);
        assertEq(address(this).balance, type(uint256).max);
    }

    function checkMockedPrankedCallcodeValue() public {
        address caller = address(0xBEEF);
        bytes memory input = abi.encodeWithSelector(SymbolicCallcodeValueTarget.echoValue.selector);
        vm.mockCall(address(target), 1, input, abi.encode(uint256(99)));
        vm.deal(address(this), 0);
        vm.deal(caller, 1);
        vm.prank(caller);

        uint256 echoed;
        bool ok;
        address callTarget = address(target);
        assembly {
            ok := callcode(gas(), callTarget, 1, add(input, 0x20), mload(input), 0x80, 0x20)
            echoed := mload(0x80)
        }

        assert(ok);
        assertEq(echoed, 99);
        assertEq(caller.balance, 0);
        assertEq(address(this).balance, 1);

        vm.deal(caller, 0);
        vm.prank(caller);
        assembly {
            ok := callcode(gas(), callTarget, 1, add(input, 0x20), mload(input), 0, 0)
        }
        assert(!ok);
        assertEq(caller.balance, 0);
        assertEq(address(this).balance, 1);
    }
}
"#,
    );

    let stdout = assert_symbolic(cmd.args(symbolic_contract(
        "^Symbolic(StaticCall|StaticCallValue|DelegateCall|CheatcodeDelegateCall|DirtyCallTarget|ValueCall|InsufficientValueCall|ValueReceiverCall|CallcodeValue)$",
    )))
    .success()
    .stdout_eq(
        str![[r#"
...
Ran 1 test for test/SymbolicDelegateCall.t.sol:SymbolicDelegateCall
[PASS] checkDelegate(uint256) ([METRICS])
Suite result: ok. 1 passed; 0 failed; 0 skipped; [ELAPSED]

Ran 1 test for test/SymbolicStaticCall.t.sol:SymbolicStaticCall
[PASS] checkStatic(uint256) ([METRICS])
Suite result: ok. 1 passed; 0 failed; 0 skipped; [ELAPSED]

Ran 1 test for test/SymbolicStaticCallValue.t.sol:SymbolicStaticCallValue
[PASS] checkStaticCallValue(uint256) ([METRICS])
Suite result: ok. 1 passed; 0 failed; 0 skipped; [ELAPSED]

Ran 1 test for test/SymbolicCheatcodeDelegateCall.t.sol:SymbolicCheatcodeDelegateCall
[PASS] checkCheatcodeDelegateCall(uint256) ([METRICS])
Suite result: ok. 1 passed; 0 failed; 0 skipped; [ELAPSED]

Ran 1 test for test/SymbolicDirtyCallTarget.t.sol:SymbolicDirtyCallTarget
[PASS] checkDirtyCallTarget() ([METRICS])
Suite result: ok. 1 passed; 0 failed; 0 skipped; [ELAPSED]

Ran 1 test for test/SymbolicValueCall.t.sol:SymbolicValueCall
[PASS] checkValueTransfer() ([METRICS])
Suite result: ok. 1 passed; 0 failed; 0 skipped; [ELAPSED]

Ran 1 test for test/SymbolicInsufficientValueCall.t.sol:SymbolicInsufficientValueCall
[PASS] checkSymbolicInsufficientValue(uint256) ([METRICS])
Suite result: ok. 1 passed; 0 failed; 0 skipped; [ELAPSED]

Ran 1 test for test/SymbolicValueReceiverCall.t.sol:SymbolicValueReceiverCall
[PASS] checkSymbolicValueTransfer(uint256) ([METRICS])
Suite result: ok. 1 passed; 0 failed; 0 skipped; [ELAPSED]

Ran 4 tests for test/SymbolicCallcodeValue.t.sol:SymbolicCallcodeValue
[PASS] checkMockedPrankedCallcodeValue() ([METRICS])
[PASS] checkPrankedCallcodeOverflow() ([METRICS])
[PASS] checkPrankedCallcodeValue(uint256) ([METRICS])
[PASS] checkSymbolicCallcodeValue(uint256) ([METRICS])
Suite result: ok. 4 passed; 0 failed; 0 skipped; [ELAPSED]
...
"#]]
        .unordered(),
    )
    .get_output()
    .stdout_lossy();
    assert_absent(&stdout, &["symbolic external CALL value", "symbolic CALLCODE value"]);
}

// A call or create beyond the EVM call depth limit fails, so self-call recursion unwinds after
// 1024 nested frames, as on a node, instead of exhausting the native stack. As in concrete Forge,
// the depth counts from the first frame of the transaction or `vm.deployCode` constructor.
#[forgetest_init]
fn symbolic_call_depth_limit_stops_recursion(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicCallDepth.t.sol",
        r#"
import "forge-std/Test.sol";

contract SelfCaller {
    uint256 public frames;

    fallback() external {
        frames += 1;
        (bool ok,) = address(this).call("");
        ok;
    }
}

// Returns how many frames its self-STATICCALL recursion nests.
contract StaticDepth {
    function depth() external view returns (uint256) {
        try this.depth() returns (uint256 inner) {
            return inner + 1;
        } catch {
            return 1;
        }
    }
}

// Its constructor starts self-call recursion.
contract Launcher {
    constructor(SelfCaller target) {
        (bool ok,) = address(target).call("");
        require(ok);
    }
}

// Deploys a Launcher with `vm.deployCode` from below the test frame.
contract NestedDeployer {
    Vm constant vm = Vm(address(uint160(uint256(keccak256("hevm cheat code")))));

    function deploy(SelfCaller target) external {
        vm.deployCode("SymbolicCallDepth.t.sol:Launcher", abi.encode(target));
    }
}

// The deepest frame's self-call fails, so it tries a CREATE at the depth limit.
contract DeepCreator {
    address public created = address(1);

    function descend() external {
        (bool ok,) = address(this).call(abi.encodeCall(this.descend, ()));
        if (!ok) {
            address child;
            assembly {
                child := create(0, 0, 0)
            }
            created = child;
        }
    }
}

// The deepest frame calls an address outside the known contracts.
contract DeepSymbolicCaller {
    address public to;
    bool public reached;

    function aim(address target) external {
        to = target;
    }

    function descend() external {
        (bool ok,) = address(this).call(abi.encodeCall(this.descend, ()));
        if (!ok) {
            (bool sent,) = to.call("");
            reached = sent;
        }
    }
}

// The deepest frame expects its repeated self-call to fail at the depth limit.
contract DeepExpectRevert {
    Vm constant vm = Vm(address(uint160(uint256(keccak256("hevm cheat code")))));
    bool public caughtExpected;
    uint256 public outputLength;

    function descend() external {
        (bool ok,) = address(this).call(abi.encodeCall(this.descend, ()));
        if (!ok) {
            vm.expectRevert();
            bytes memory output;
            (caughtExpected, output) = address(this).call(abi.encodeCall(this.descend, ()));
            outputLength = output.length;
        }
    }
}

// The deepest frame expects its CREATE to fail at the depth limit.
contract DeepExpectRevertCreator {
    Vm constant vm = Vm(address(uint160(uint256(keccak256("hevm cheat code")))));
    address public created = address(1);

    function descend() external {
        (bool ok,) = address(this).call(abi.encodeCall(this.descend, ()));
        if (!ok) {
            vm.expectRevert();
            address child;
            assembly {
                child := create(0, 0, 0)
            }
            created = child;
        }
    }
}

// Isolation runs a CALL or CREATE, but not a STATICCALL or CREATE2, from the test as its own
// transaction, whose first frame is at depth 0. A `vm.deployCode` constructor always starts at
// depth 0.
abstract contract CallDepthFrames is Test {
    function checkSelfCallsStopAtTheCallDepthLimit(uint256) public {
        SelfCaller target = new SelfCaller();
        (bool ok,) = address(target).call("");
        assertTrue(ok);
        assertEq(target.frames(), vm.isIsolateMode() ? 1025 : 1024);
    }

    function checkStaticCallsStopAtTheCallDepthLimit(uint256) public {
        assertEq(new StaticDepth().depth(), 1024);
    }

    function checkConstructorSelfCallsStopAtTheCallDepthLimit(uint256) public {
        SelfCaller target = new SelfCaller();
        new Launcher(target);
        assertEq(target.frames(), vm.isIsolateMode() ? 1024 : 1023);
    }

    function checkCreate2ConstructorSelfCallsStopAtTheCallDepthLimit(uint256) public {
        SelfCaller target = new SelfCaller();
        new Launcher{salt: bytes32(0)}(target);
        assertEq(target.frames(), 1023);
    }

    function checkDeployCodeSelfCallsStopAtTheCallDepthLimit(uint256) public {
        SelfCaller target = new SelfCaller();
        vm.deployCode("SymbolicCallDepth.t.sol:Launcher", abi.encode(target));
        assertEq(target.frames(), 1024);
    }

    function checkNestedDeployCodeSelfCallsStopAtTheCallDepthLimit(uint256) public {
        SelfCaller target = new SelfCaller();
        new NestedDeployer().deploy(target);
        assertEq(target.frames(), 1024);
    }
}

contract SymbolicCallDepth is CallDepthFrames {
    function checkExpectedRevertOnCreateBeyondDepthLimit(uint256) public {
        DeepExpectRevertCreator target = new DeepExpectRevertCreator();
        target.descend();
        assertTrue(target.created() != address(0));
    }

    function checkExpectedRevertAtTheCallDepthLimitSucceeds(uint256) public {
        DeepExpectRevert target = new DeepExpectRevert();
        target.descend();
        assertTrue(target.caughtExpected());
        // Forge answers a call that met its expected revert with 8192 zero bytes.
        assertEq(target.outputLength(), 8192);
    }

    function checkSymbolicTargetAtTheCallDepthLimitFails(address to) public {
        DeepSymbolicCaller target = new DeepSymbolicCaller();
        vm.assume(to != address(target) && to != address(this) && uint160(to) > 0xffff);
        target.aim(to);
        target.descend();
        assertFalse(target.reached());
    }

    function checkCreateAtTheCallDepthLimitFails(uint256) public {
        DeepCreator target = new DeepCreator();
        target.descend();
        assertEq(target.created(), address(0));
        assertEq(vm.getNonce(address(target)), 1);
    }
}

/// forge-config: default.isolate = false
contract SymbolicCallDepthNoIsolation is CallDepthFrames {}
"#,
    );

    assert_symbolic(cmd.args([
        "test",
        "--symbolic",
        "--match-contract",
        "^SymbolicCallDepth$",
        "--match-test",
        "check.*AtTheCallDepthLimit",
        "--symbolic-call-targets",
        // The depth budget spans all 1024 frames.
        "--symbolic-max-depth",
        "1000000",
    ]))
    .success()
    .stdout_eq(str![[r#"
...
Ran 9 tests for test/SymbolicCallDepth.t.sol:SymbolicCallDepth
[PASS] checkConstructorSelfCallsStopAtTheCallDepthLimit(uint256) ([METRICS])
[PASS] checkCreate2ConstructorSelfCallsStopAtTheCallDepthLimit(uint256) ([METRICS])
[PASS] checkCreateAtTheCallDepthLimitFails(uint256) ([METRICS])
[PASS] checkDeployCodeSelfCallsStopAtTheCallDepthLimit(uint256) ([METRICS])
[PASS] checkExpectedRevertAtTheCallDepthLimitSucceeds(uint256) ([METRICS])
[PASS] checkNestedDeployCodeSelfCallsStopAtTheCallDepthLimit(uint256) ([METRICS])
[PASS] checkSelfCallsStopAtTheCallDepthLimit(uint256) ([METRICS])
[PASS] checkStaticCallsStopAtTheCallDepthLimit(uint256) ([METRICS])
[PASS] checkSymbolicTargetAtTheCallDepthLimitFails(address) ([METRICS])
Suite result: ok. 9 passed; 0 failed; 0 skipped; [ELAPSED]
...
"#]]);

    assert_symbolic(cmd.forge_fuse().args([
        "test",
        "--symbolic",
        "--match-contract",
        "SymbolicCallDepthNoIsolation",
        "--symbolic-max-depth",
        "1000000",
    ]))
    .success()
    .stdout_eq(str![[r#"
...
Ran 6 tests for test/SymbolicCallDepth.t.sol:SymbolicCallDepthNoIsolation
[PASS] checkConstructorSelfCallsStopAtTheCallDepthLimit(uint256) ([METRICS])
[PASS] checkCreate2ConstructorSelfCallsStopAtTheCallDepthLimit(uint256) ([METRICS])
[PASS] checkDeployCodeSelfCallsStopAtTheCallDepthLimit(uint256) ([METRICS])
[PASS] checkNestedDeployCodeSelfCallsStopAtTheCallDepthLimit(uint256) ([METRICS])
[PASS] checkSelfCallsStopAtTheCallDepthLimit(uint256) ([METRICS])
[PASS] checkStaticCallsStopAtTheCallDepthLimit(uint256) ([METRICS])
Suite result: ok. 6 passed; 0 failed; 0 skipped; [ELAPSED]
...
"#]]);

    // Concrete Forge fails a default `vm.expectRevert` on a CREATE rejected at the depth limit,
    // which the symbolic engine does not model, so the result is incomplete instead of a proof.
    assert_symbolic(cmd.forge_fuse().args([
        "test",
        "--symbolic",
        "--match-test",
        "checkExpectedRevertOnCreateBeyondDepthLimit",
        "--symbolic-max-depth",
        "1000000",
    ]))
    .failure()
    .stdout_eq(str![[r#"
...
[FAIL: incomplete symbolic execution (Stuck): unsupported symbolic execution feature: revert cheatcode on a CREATE beyond the call depth limit] checkExpectedRevertOnCreateBeyondDepthLimit(uint256) ([METRICS])
...
"#]]);
}

// A call to an account holding an EIP-7702 delegation designator runs the delegate's code in the
// account's context, one hop only, as in the concrete EVM.
#[forgetest_init]
fn symbolic_call_runs_eip7702_delegate_code(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicEip7702Delegation.t.sol",
        r#"
import "forge-std/Test.sol";

contract DelegateImpl {
    uint256 constant SLOT = 0x7702;

    function foo() external pure returns (uint256) {
        return 42;
    }

    function bump() external payable {
        assembly ("memory-safe") {
            sstore(SLOT, add(sload(SLOT), 1))
        }
    }

    function self() external view returns (address) {
        return address(this);
    }

    function size() external pure returns (uint256 s) {
        assembly ("memory-safe") {
            s := codesize()
        }
    }

    fallback() external {}
}

contract DelegateMock {
    function foo() external pure returns (uint256) {
        return 7;
    }
}

contract SymbolicEip7702Delegation is Test {
    bytes32 constant SLOT = bytes32(uint256(0x7702));
    uint256 constant PK = 0xa11ce;

    DelegateImpl impl;
    address alice;
    address bob = address(0xb0b);
    address eve = address(0xe7e);

    function setUp() public {
        impl = new DelegateImpl();
        alice = vm.addr(PK);
        vm.signAndAttachDelegation(address(impl), PK);
        vm.etch(bob, abi.encodePacked(hex"ef0100", address(impl)));
        vm.etch(eve, abi.encodePacked(hex"ef0100", address(impl)));
        // `vm.etch` rejects precompiles, but `vm.cloneAccount` copies a delegation onto one.
        vm.cloneAccount(bob, address(2));
    }

    function checkCallsRunDelegateCode() public view {
        assertEq(DelegateImpl(alice).foo(), 42);
        assertEq(DelegateImpl(bob).foo(), 42);
        assertEq(DelegateImpl(bob).self(), bob);
        assertEq(bob.code.length, 23);
        assertEq(DelegateImpl(bob).size(), address(impl).code.length);
    }

    function checkDelegatedCallWritesDelegatingAccountStorage() public {
        DelegateImpl(bob).bump();
        DelegateImpl(bob).bump{value: 3}();
        assertEq(uint256(vm.load(bob, SLOT)), 2);
        assertEq(uint256(vm.load(address(impl), SLOT)), 0);
        assertEq(bob.balance, 3);
        assertEq(address(impl).balance, 0);
    }

    function checkDelegatecallAndCallcodeRunDelegateCode() public {
        bytes memory data = abi.encodeCall(DelegateImpl.bump, ());
        (bool ok,) = bob.delegatecall(data);
        assertTrue(ok);
        address target = bob;
        assembly ("memory-safe") {
            ok := callcode(gas(), target, 0, add(data, 0x20), mload(data), 0, 0)
        }
        assertTrue(ok);
        assertEq(uint256(vm.load(address(this), SLOT)), 2);
        assertEq(uint256(vm.load(bob, SLOT)), 0);
    }

    function checkChainedDelegationRunsOneHop() public {
        address carol = address(0xca401);
        vm.etch(carol, abi.encodePacked(hex"ef0100", bob));
        (bool ok,) = carol.call(abi.encodeCall(DelegateImpl.foo, ()));
        assertFalse(ok);
    }

    function checkDelegationToPrecompileRunsEmptyCode() public {
        address dave = address(0xda7e);
        vm.etch(dave, abi.encodePacked(hex"ef0100", address(4)));
        (bool ok, bytes memory ret) = dave.call("echo");
        assertTrue(ok);
        assertEq(ret.length, 0);
    }

    function checkMockFunctionIsKeyedByDelegate() public {
        DelegateMock mock = new DelegateMock();
        bytes memory data = abi.encodeCall(DelegateImpl.foo, ());
        vm.mockFunction(bob, address(mock), data);
        assertEq(DelegateImpl(bob).foo(), 42);
        // Like Forge, only the address bits of the callee word count.
        uint256 callee = uint256(uint160(address(impl))) | (1 << 200);
        (bool ok,) = address(vm).call(
            abi.encodeWithSelector(vm.mockFunction.selector, callee, address(mock), data)
        );
        assertTrue(ok);
        assertEq(DelegateImpl(bob).foo(), 7);
    }

    function checkMockFunctionOnDelegateWithSymbolicSelector(bytes4 selector) public {
        bytes memory data = abi.encodePacked(DelegateImpl.foo.selector);
        vm.mockFunction(address(impl), address(new DelegateMock()), data);
        (bool ok, bytes memory ret) = bob.call(abi.encodePacked(selector));
        assertTrue(ok);
        assertEq(ret.length, 32, "unmocked selector");
    }

    function checkSymbolicTargetIgnoresAuthorityFunctionMocks(address target, bytes1 suffix)
        public
    {
        vm.assume(target == bob || target == eve);
        // Function mocks on a delegated account never apply, as they are keyed by the delegate.
        address mock = address(new DelegateMock());
        bytes memory selector = abi.encodePacked(DelegateImpl.foo.selector);
        vm.mockFunction(bob, mock, selector);
        vm.mockFunction(eve, mock, selector);
        bytes memory exact = abi.encodePacked(DelegateImpl.foo.selector, bytes1(0x00));
        vm.mockCall(bob, exact, abi.encode(9));
        vm.mockCall(eve, exact, abi.encode(9));
        (bool ok, bytes memory ret) =
            target.call(abi.encodePacked(DelegateImpl.foo.selector, suffix));
        assertTrue(ok);
        assertEq(abi.decode(ret, (uint256)), 9, "unmocked suffix");
    }

    function checkSymbolicTargetMockFunctionOnDelegate(address target, bytes4 selector) public {
        vm.assume(target == bob || target == eve);
        bytes memory data = abi.encodePacked(DelegateImpl.foo.selector);
        vm.mockFunction(address(impl), address(new DelegateMock()), data);
        (bool ok, bytes memory ret) = target.call(abi.encodePacked(selector));
        assertTrue(ok);
        assertEq(ret.length, 32, "unmocked selector");
    }

    function checkMockFunctionOnDelegatedPrecompile() public {
        bytes memory data = abi.encodeCall(DelegateImpl.foo, ());
        vm.mockFunction(address(impl), address(new DelegateMock()), data);
        assertEq(DelegateImpl(address(2)).foo(), 7);
        (, bytes memory ret) = address(2).call("abc");
        assertEq(ret, abi.encode(sha256("abc")));
    }

    function checkMockCallOnSymbolicDelegation(address delegate) public {
        address carol = address(0xca401);
        vm.etch(carol, abi.encodePacked(hex"ef0100", delegate));
        bytes memory data = abi.encodeCall(DelegateImpl.foo, ());
        vm.mockCall(carol, data, abi.encode(9));
        assertEq(DelegateImpl(carol).foo(), 9);
        // A function mock that cannot match the calldata does not need the delegate either.
        vm.mockFunction(address(impl), address(new DelegateMock()), data);
        bytes memory short = hex"abcd";
        vm.mockCall(carol, short, abi.encode(8));
        (bool ok, bytes memory ret) = carol.call(short);
        assertTrue(ok);
        assertEq(abi.decode(ret, (uint256)), 8);
    }

    function checkMockCallOnSymbolicDelegationWithRuledOutMocks(
        address delegate,
        address mockCallee,
        bytes4 selector
    ) public {
        // The path rules out one function mock by its selector and the other by its callee.
        vm.assume(selector != DelegateImpl.foo.selector);
        vm.assume(mockCallee != delegate);
        address carol = address(0xca401);
        vm.etch(carol, abi.encodePacked(hex"ef0100", delegate));
        address mock = address(new DelegateMock());
        vm.mockFunction(address(impl), mock, abi.encodeCall(DelegateImpl.foo, ()));
        vm.mockFunction(mockCallee, mock, abi.encodePacked(selector));
        bytes memory any;
        vm.mockCall(carol, any, abi.encode(9));
        (bool ok, bytes memory ret) = carol.call(abi.encodePacked(selector));
        assertTrue(ok);
        assertEq(abi.decode(ret, (uint256)), 9);
    }

    function checkExpectRevertOnDelegatedCall() public {
        vm.expectRevert();
        DelegateImpl(bob).bump();
    }
}

/// forge-config: default.evm_version = "cancun"
contract SymbolicEip7702DelegationCancun is Test {
    address bob = address(0xb0b);

    function setUp() public {
        vm.etch(bob, abi.encodePacked(hex"ef0100", address(new DelegateImpl())));
    }

    function checkCallRunsDelegateCode() public view {
        assertEq(DelegateImpl(bob).foo(), 42);
    }
}
"#,
    );

    assert_symbolic_witness(cmd.args(symbolic_contract("^SymbolicEip7702Delegation$")))
    .failure()
    .stdout_eq(str![[r#"
...
Ran 13 tests for test/SymbolicEip7702Delegation.t.sol:SymbolicEip7702Delegation
[PASS] checkCallsRunDelegateCode() ([METRICS])
[PASS] checkChainedDelegationRunsOneHop() ([METRICS])
[PASS] checkDelegatecallAndCallcodeRunDelegateCode() ([METRICS])
[PASS] checkDelegatedCallWritesDelegatingAccountStorage() ([METRICS])
[PASS] checkDelegationToPrecompileRunsEmptyCode() ([METRICS])
[FAIL: next call did not revert as expected; counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkExpectRevertOnDelegatedCall() ([METRICS])
[PASS] checkMockCallOnSymbolicDelegation(address) ([METRICS])
[PASS] checkMockCallOnSymbolicDelegationWithRuledOutMocks(address,address,bytes4) ([METRICS])
[PASS] checkMockFunctionIsKeyedByDelegate() ([METRICS])
[FAIL: unmocked selector: 0 != 32; counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkMockFunctionOnDelegateWithSymbolicSelector(bytes4) ([METRICS])
[PASS] checkMockFunctionOnDelegatedPrecompile() ([METRICS])
[FAIL: unmocked suffix: 42 != 9; counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkSymbolicTargetIgnoresAuthorityFunctionMocks(address,bytes1) ([METRICS])
[FAIL: unmocked selector: 0 != 32; counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkSymbolicTargetMockFunctionOnDelegate(address,bytes4) ([METRICS])
Suite result: FAILED. 9 passed; 4 failed; 0 skipped; [ELAPSED]
...
"#]]);

    // Delegations are resolved before Prague too, since the concrete EVM enables EIP-7702 on
    // every spec.
    assert_symbolic(cmd.forge_fuse().args(symbolic_contract("SymbolicEip7702DelegationCancun")))
        .success()
        .stdout_eq(str![[r#"
...
[PASS] checkCallRunsDelegateCode() ([METRICS])
...
"#]]);
}

// Nested external calls enforce the path budget without inflating completed top-level path counts.
#[forgetest_init]
fn symbolic_nested_calls_count_paths_only_at_top_level(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicNestedPathCount.t.sol",
        r#"
contract BranchingImpl {
    function classify(uint256 x) external pure returns (uint256) {
        if (x == 0) return 1;
        if (x == 1) return 2;
        return 3;
    }

    function id(uint256 x) external pure returns (uint256) {
        return x;
    }
}

contract MinimalProxy {
    address immutable impl;

    constructor(address impl_) {
        impl = impl_;
    }

    fallback() external payable {
        address target = impl;
        assembly ("memory-safe") {
            calldatacopy(0, 0, calldatasize())
            let ok := delegatecall(gas(), target, 0, calldatasize(), 0, 0)
            returndatacopy(0, 0, returndatasize())
            if iszero(ok) {
                revert(0, returndatasize())
            }
            return(0, returndatasize())
        }
    }
}

contract SymbolicNestedPathCount {
    BranchingImpl proxy;

    function setUp() public {
        proxy = BranchingImpl(address(new MinimalProxy(address(new BranchingImpl()))));
    }

    function checkProxiedBranches(uint256 x) public view {
        uint256 res = proxy.classify(x);
        assert(res >= 1 && res <= 3);
    }

    function checkSequentialProxiedCalls(uint256 x) public view {
        uint256 y = proxy.id(x);
        y = proxy.id(y);
        y = proxy.id(y);
        y = proxy.id(y);
        assert(y == x);
    }
}
"#,
    );

    // Three branches through a proxy must complete within `--symbolic-width 3` and report 3 paths.
    let stdout = assert_symbolic(cmd.args([
        "test",
        "--symbolic",
        "--symbolic-width",
        "3",
        "--match-test",
        "checkProxiedBranches",
    ]))
    .success()
    .stdout_eq(str![[r#"
...
Ran 1 test for test/SymbolicNestedPathCount.t.sol:SymbolicNestedPathCount
[PASS] checkProxiedBranches(uint256) ([METRICS])
Suite result: ok. 1 passed; 0 failed; 0 skipped; [ELAPSED]
...
"#]])
    .get_output()
    .stdout_lossy();
    assert!(stdout.contains("(paths: 3,"), "{stdout}");

    // The same call must still respect a tighter path limit inside the nested callee.
    let stdout = assert_symbolic(cmd.forge_fuse().args([
        "test",
        "--symbolic",
        "--symbolic-width",
        "2",
        "--match-test",
        "checkProxiedBranches",
    ]))
    .failure()
    .stdout_eq(str![[r#"
...
Ran 1 test for test/SymbolicNestedPathCount.t.sol:SymbolicNestedPathCount
[FAIL: incomplete symbolic execution (Stuck): symbolic path limit exceeded (2)] checkProxiedBranches(uint256) ([METRICS])
Suite result: FAILED. 0 passed; 1 failed; 0 skipped; [ELAPSED]
...
"#]])
    .get_output()
    .stdout_lossy();
    assert!(stdout.contains("(paths: 0,"), "{stdout}");

    // Sequential non-branching proxied calls only complete one top-level path.
    let stdout = assert_symbolic(cmd.forge_fuse().args([
        "test",
        "--symbolic",
        "--symbolic-width",
        "1",
        "--match-test",
        "checkSequentialProxiedCalls",
    ]))
    .success()
    .stdout_eq(str![[r#"
...
Ran 1 test for test/SymbolicNestedPathCount.t.sol:SymbolicNestedPathCount
[PASS] checkSequentialProxiedCalls(uint256) ([METRICS])
Suite result: ok. 1 passed; 0 failed; 0 skipped; [ELAPSED]
...
"#]])
    .get_output()
    .stdout_lossy();
    assert!(stdout.contains("(paths: 1,"), "{stdout}");
}

// With `symbolic_call_targets`, a symbolic CALL target may name a known account without code, such
// as one `vm.deal` funded: a call that sends value credits that account, and a call that sends none
// leaves its balance visible through the target. With more such accounts than the cap, a target
// that can only be a contract, that names none or few of them, or that the solver fixes, still
// runs, with or without symbolic targets.
#[forgetest_init]
fn symbolic_call_target_keeps_known_accounts(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicCallKnownAccounts.t.sol",
        r#"
import "forge-std/Test.sol";

contract SymbolicCallKnownAccounts is Test {
    address constant ALICE = address(0xA11CE);

    function setUp() public {
        vm.deal(address(this), 100);
        vm.deal(ALICE, 2 ** 95);
    }

    /// forge-config: default.symbolic.symbolic_call_targets = true
    function checkValueCallToDealtAccount(address to) public {
        assumeEmptyAccount(to);
        (bool ok,) = to.call{value: 1}("");
        assert(ok);
        assert(to.balance < 2 ** 90);
    }

    /// forge-config: default.symbolic.symbolic_call_targets = true
    function checkZeroValueCallToDealtAccount(address to) public {
        assumeEmptyAccount(to);
        (bool ok,) = to.call("");
        assert(ok);
        assert(to.balance < 2 ** 90);
    }

    /// forge-config: default.symbolic.symbolic_call_targets = true
    function checkValueCallCreditsTarget(address to, uint256 value) public {
        assumeEmptyAccount(to);
        value %= 50;
        uint256 before = to.balance;
        (bool ok,) = to.call{value: value}("");
        assert(ok);
        assert(to.balance == before + value);
    }

    function assumeEmptyAccount(address to) internal view {
        vm.assume(to != address(this) && to != address(vm) && to != CONSOLE);
        vm.assume(uint160(to) > 0x1000 && to.code.length == 0);
    }
}

contract KnownAccountsReceiver {
    receive() external payable {}
}

contract SymbolicCallManyKnownAccounts is Test {
    KnownAccountsReceiver first;
    KnownAccountsReceiver second;

    function setUp() public {
        vm.deal(address(this), 100);
        for (uint160 i = 0; i < 40; i++) {
            vm.deal(address(0x10000 + i), 1);
        }
        first = new KnownAccountsReceiver();
        second = new KnownAccountsReceiver();
    }

    /// forge-config: default.symbolic.symbolic_call_targets = true
    function checkContractTarget(bool useFirst) public {
        address to = useFirst ? address(first) : address(second);
        (bool ok,) = to.call{value: 1}("");
        assert(ok);
        assert(to.balance == 1);
    }

    function checkCodeTarget(address to) public {
        callCodeTarget(to);
    }

    /// forge-config: default.symbolic.symbolic_call_targets = true
    function checkCodeTargetWithSymbolicTargets(address to) public {
        callCodeTarget(to);
    }

    /// forge-config: default.symbolic.symbolic_call_targets = true
    function checkTargetAwayFromKnownAccounts(address to) public {
        vm.assume(uint160(to) >= 0x20000 && uint160(to) <= type(uint64).max);
        (bool ok,) = to.call{value: 1}("");
        assert(ok && address(this).balance == 99);
    }

    /// forge-config: default.symbolic.symbolic_call_targets = true
    function checkTargetAboveDealtAccounts(address to) public {
        vm.assume(uint160(to) > 0x200000 && to != address(this) && to != CONSOLE);
        vm.assume(to.code.length == 0);
        (bool ok,) = to.call{value: 1}("");
        assert(ok);
    }

    /// forge-config: default.symbolic.symbolic_call_targets = true
    function checkSolverFixedTarget(address to) public {
        vm.assume(uint160(to) >= 0x10005 && uint160(to) <= 0x10005);
        (bool ok,) = to.call{value: 1}("");
        assert(ok);
        assert(to.balance == 2);
    }

    function callCodeTarget(address to) internal {
        vm.assume(to.code.length > 0 && to != address(this) && to != address(vm));
        (bool ok,) = to.call{value: 1}("");
        assert(address(this).balance == (ok ? 99 : 100));
    }
}
"#,
    );

    assert_symbolic_witness(cmd.args(symbolic_contract("^SymbolicCall(Known|ManyKnown)Accounts$")))
        .failure()
        .stdout_eq(
            str![[r#"
...
[PASS] checkValueCallCreditsTarget(address,uint256) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkValueCallToDealtAccount(address) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkZeroValueCallToDealtAccount(address) ([METRICS])
...
[PASS] checkCodeTarget(address) ([METRICS])
[PASS] checkCodeTargetWithSymbolicTargets(address) ([METRICS])
[PASS] checkContractTarget(bool) ([METRICS])
[PASS] checkSolverFixedTarget(address) ([METRICS])
[PASS] checkTargetAboveDealtAccounts(address) ([METRICS])
[PASS] checkTargetAwayFromKnownAccounts(address) ([METRICS])
...
"#]]
            .unordered(),
        );
}

// A symbolic CALL or STATICCALL target may name Forge's console, which reverts a call it cannot
// decode whatever code its address has, and is then the call's reverter. DELEGATECALL runs the
// console's empty code. The selector alone, or the size of the input, can decide that the console
// cannot decode a call with symbolic arguments.
#[forgetest_init]
fn symbolic_call_target_may_be_the_console(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicConsoleTarget.t.sol",
        r#"
import "forge-std/Test.sol";
import {VmSafe} from "forge-std/Vm.sol";

contract Caller {
    function callBack() external returns (bool ok) {
        (ok,) = msg.sender.call("");
    }

    function callThenRevert(address to) external {
        (bool ok,) = to.call("");
        assert(!ok);
        revert("late");
    }
}

contract SymbolicConsoleTarget is Test {
    Caller caller;

    function setUp() public {
        caller = new Caller();
    }

    function checkPrankedSender(address sender) public {
        assumeEmptyAccount(sender);
        vm.prank(sender);
        assert(caller.callBack());
    }

    /// forge-config: default.isolate = false
    function checkLazyPrankedSender(address sender) public {
        assumeEmptyAccount(sender);
        vm.prank(sender);
        assert(caller.callBack());
    }

    function checkOtherPrankedSender(address sender) public {
        assumeEmptyAccount(sender);
        assumeNotForgeAddress(sender);
        vm.prank(sender);
        assert(caller.callBack());
    }

    function checkEtchedTarget(address target) public {
        assumeEmptyAccount(target);
        vm.etch(target, hex"00");
        (bool ok,) = target.call("");
        assert(ok);
    }

    /// forge-config: default.symbolic.symbolic_call_targets = true
    function checkStaticTarget(address target) public view {
        assumeEmptyAccount(target);
        (bool ok,) = target.staticcall("");
        assert(ok);
    }

    /// forge-config: default.symbolic.symbolic_call_targets = true
    function checkDelegateTarget(address target) public {
        assumeEmptyAccount(target);
        (bool ok,) = target.delegatecall("");
        assert(ok);
    }

    // No hash is assumed to name the console.
    /// forge-config: default.symbolic.symbolic_call_targets = true
    function checkHashTarget(bytes32 input) public {
        address target = address(uint160(uint256(keccak256(abi.encode(input)))));
        assumeEmptyAccount(target);
        (bool ok,) = target.call("");
        assert(ok);
    }

    // The filter names the caller, but the console reverted first.
    function checkReverter() public {
        vm.assumeNoRevert(
            VmSafe.PotentialRevert({
                reverter: address(caller),
                partialMatch: false,
                revertData: abi.encodeWithSignature("Error(string)", "late")
            })
        );
        (, bytes memory err) = address(caller).call(abi.encodeCall(Caller.callThenRevert, (CONSOLE)));
        assert(keccak256(err) == keccak256("FOUNDRY::ASSUME"));
    }

    function checkUnknownSelector(uint256 argument) public {
        (bool ok,) = CONSOLE.call(abi.encodeWithSelector(0x12345678, argument));
        assert(ok);
    }

    function checkShortArgument(uint8 argument) public {
        (bool ok,) = CONSOLE.call(abi.encodePacked(bytes4(keccak256("log(uint256)")), argument));
        assert(ok);
    }

    function checkSymbolicSelector(bytes4 selector) public {
        (bool ok,) = CONSOLE.call(abi.encodeWithSelector(selector, 1));
        assert(ok);
    }

    // `log(uint256)` succeeds.
    function checkSymbolicSelectorReverts(bytes4 selector) public {
        (bool ok,) = CONSOLE.call(abi.encodeWithSelector(selector, 1));
        assert(!ok);
    }

    // `log(uint256)` needs all 36 bytes.
    function checkSymbolicSize(uint8 size) public {
        vm.assume(size >= 4 && size <= 36);
        bytes memory data = abi.encodeWithSignature("log(uint256)", 1);
        assembly {
            mstore(data, size)
        }
        (bool ok,) = CONSOLE.call(data);
        assert(ok);
    }

    // `log(string)` needs all 100 bytes of a short string.
    function checkSymbolicSizeOfString(uint8 size, bytes3 text) public {
        vm.assume(size >= 36 && size < 100);
        bytes memory data = abi.encodeWithSignature("log(string)", string(abi.encodePacked(text)));
        assembly {
            mstore(data, size)
        }
        (bool ok,) = CONSOLE.call(data);
        assert(ok);
    }

    function assumeEmptyAccount(address account) internal view {
        vm.assume(uint160(account) > 0x1000 && account.code.length == 0);
    }
}
"#,
    );

    assert_symbolic(cmd.args(symbolic_contract("^SymbolicConsoleTarget$"))).failure().stdout_eq(
        str![[r#"
...
Ran 14 tests for test/SymbolicConsoleTarget.t.sol:SymbolicConsoleTarget
[PASS] checkDelegateTarget(address) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] calldata=[..] args=[0x000000000000000000636F6e736F6c652e6c6f67]] checkEtchedTarget(address) ([METRICS])
[PASS] checkHashTarget(bytes32) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] calldata=[..] args=[0x000000000000000000636F6e736F6c652e6c6f67]] checkLazyPrankedSender(address) ([METRICS])
[PASS] checkOtherPrankedSender(address) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] calldata=[..] args=[0x000000000000000000636F6e736F6c652e6c6f67]] checkPrankedSender(address) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] calldata=[..] args=[]] checkReverter() ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] calldata=[..] args=[[..]]] checkShortArgument(uint8) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] calldata=[..] args=[0x000000000000000000636F6e736F6c652e6c6f67]] checkStaticTarget(address) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] calldata=[..] args=[[..]]] checkSymbolicSelector(bytes4) ([METRICS])
[FAIL: incomplete symbolic execution (Stuck): unsupported symbolic execution feature: symbolic console selector] checkSymbolicSelectorReverts(bytes4) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] calldata=[..] args=[[..]]] checkSymbolicSize(uint8) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] calldata=[..] args=[[..]]] checkSymbolicSizeOfString(uint8,bytes3) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] calldata=[..] args=[[..]]] checkUnknownSelector(uint256) ([METRICS])
Suite result: FAILED. 3 passed; 11 failed; 0 skipped; [ELAPSED]
...
"#]]
        .unordered(),
    );
}

// Without a fork, a symbolic CALL target that is no account the run knows is an empty account,
// unless it may be ArbSys on an Arbitrum chain. The run stays incomplete where the call sends it
// value, which a balance read at a concrete address would miss, and where an expected call or a
// mock may apply to it.
#[forgetest_init]
async fn symbolic_call_target_may_be_an_unknown_account(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicUnknownTarget.t.sol",
        r#"
import "forge-std/Test.sol";

contract Registry {
    mapping(address => bool) public pinged;

    function ping(address account) external returns (bool ok) {
        (ok,) = account.call("");
        pinged[account] = ok;
    }
}

contract Answer {
    fallback() external {
        assembly {
            return(0, 32)
        }
    }
}

contract SymbolicUnknownTarget is Test {
    Registry registry = new Registry();
    Answer answer = new Answer();

    function checkRegistry(address target) public {
        bool ok = registry.ping(target);
        assert(registry.pinged(target) == ok);
    }

    // Some precompiles fail on empty input.
    function checkCodelessTargetAccepts(address target) public {
        vm.assume(target.code.length == 0 && target != CONSOLE);
        assert(registry.ping(target));
    }

    function checkUnknownAccountAccepts(address target) public {
        assumeUnknownAccount(target);
        assert(registry.ping(target));
    }

    // `ArbSys.arbBlockNumber()` at 0x64.
    function checkArbitrum(address target) public {
        vm.chainId(42161);
        vm.assume(target == address(0x64) || target == address(0xBEEF));
        (, bytes memory ret) = target.call(hex"a3b1b31d");
        assert(ret.length == 0);
    }

    // The target may be 0xBEEF.
    function checkValue(address target) public {
        assumeUnknownAccount(target);
        (bool ok,) = target.call{value: 1}("");
        assert(!ok || address(0xBEEF).balance == 0);
    }

    // A call to a known account, such as the sender, would count.
    function checkExpectedCall(address target) public {
        vm.assume(target == address(0xBEEF) || target == address(0xCAFE));
        vm.expectCall(target, "", 0);
        registry.ping(target);
    }

    /// forge-config: default.symbolic.symbolic_call_targets = true
    function checkMockedFunction(address target) public {
        assumeUnknownAccount(target);
        vm.mockFunction(address(0xBEEF), address(answer), hex"01020304");
        (, bytes memory ret) = target.call(hex"01020304");
        assert(ret.length == 0);
    }

    function assumeUnknownAccount(address account) internal view {
        vm.assume(uint160(account) > 0x1000 && account.code.length == 0 && account != CONSOLE);
    }
}
"#,
    );

    assert_symbolic(cmd.args(symbolic_contract("^SymbolicUnknownTarget$"))).failure().stdout_eq(
        str![[r#"
...
Ran 7 tests for test/SymbolicUnknownTarget.t.sol:SymbolicUnknownTarget
[FAIL: incomplete symbolic execution (Stuck): unsupported symbolic execution feature: symbolic CALL target without `symbolic.symbolic_call_targets`] checkArbitrum(address) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] calldata=[..] args=[0x0000000000000000000000000000000000000009]] checkCodelessTargetAccepts(address) ([METRICS])
[FAIL: incomplete symbolic execution (Stuck): unsupported symbolic execution feature: mocked or expected symbolic CALL target] checkExpectedCall(address) ([METRICS])
[FAIL: incomplete symbolic execution (Stuck): unsupported symbolic execution feature: mocked or expected symbolic CALL target] checkMockedFunction(address) ([METRICS])
[PASS] checkRegistry(address) ([METRICS])
[PASS] checkUnknownAccountAccepts(address) ([METRICS])
[FAIL: incomplete symbolic execution (Stuck): unsupported symbolic execution feature: symbolic CALL target without `symbolic.symbolic_call_targets`] checkValue(address) ([METRICS])
Suite result: FAILED. 2 passed; 5 failed; 0 skipped; [ELAPSED]
...
"#]],
    );

    let (_api, handle) = spawn(NodeConfig::test()).await;
    let endpoint = handle.http_endpoint();
    let args = ["--fork-url", &endpoint];
    assert_symbolic(cmd.forge_fuse().args(symbolic_test("checkRegistry")).args(args))
        .failure()
        .stdout_eq(str![[r#"
...
[FAIL: incomplete symbolic execution (Stuck): unsupported symbolic execution feature: symbolic CALL target without `symbolic.symbolic_call_targets`] checkRegistry(address) [..]([METRICS])
...
"#]]);
}

// Before EIP-150 a call that asks for more gas than is left halts its caller, as one that passes
// `gas()` always does.
#[forgetest_init]
fn symbolic_call_with_all_gas_before_eip150_is_incomplete(prj: _, cmd: _) {
    prj.update_config(|config| config.evm_version = EvmVersion::Homestead);
    prj.add_test(
        "SymbolicOldCallGas.t.sol",
        r#"
contract Callee {
    function f() external pure {}
}

contract SymbolicOldCallGas {
    Callee callee = new Callee();

    function call(address target) internal returns (bool ok) {
        assembly {
            mstore(0, 0x26121ff000000000000000000000000000000000000000000000000000000000)
            ok := call(gas(), target, 0, 0, 4, 0, 0)
        }
    }

    function checkAccount(uint256) public {
        assert(call(address(0xBEEF)));
    }

    function checkContract(uint256) public {
        assert(call(address(callee)));
    }

    function testAccount() public {
        checkAccount(1);
    }

    function testContract() public {
        checkContract(1);
    }
}
"#,
    );

    assert_symbolic(cmd.args(symbolic_contract("SymbolicOldCallGas"))).failure().stdout_eq(str![[
        r#"
...
Ran 4 tests for test/SymbolicOldCallGas.t.sol:SymbolicOldCallGas
[FAIL: incomplete symbolic execution (Stuck): unsupported symbolic execution feature: call with all of the gas left before EIP-150] checkAccount(uint256) ([METRICS])
[FAIL: incomplete symbolic execution (Stuck): unsupported symbolic execution feature: call with all of the gas left before EIP-150] checkContract(uint256) ([METRICS])
[FAIL: EvmError: OutOfGas] testAccount() ([GAS])
[FAIL: EvmError: OutOfGas] testContract() ([GAS])
Suite result: FAILED. 0 passed; 4 failed; 0 skipped; [ELAPSED]
...
"#
    ]]);
}

// Only code and precompiles use the gas that a call forwards, so a limit such as the one of
// `transfer` does not matter for an account without code or a mocked call.
#[forgetest_init]
fn symbolic_gas_limit_of_call_without_code(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicCodelessGasLimit.t.sol",
        r#"
import "forge-std/Test.sol";

contract Vault {
    mapping(address => uint256) public balanceOf;

    function deposit() external payable {
        balanceOf[msg.sender] += msg.value;
    }

    function withdraw(uint256 amount) external {
        balanceOf[msg.sender] -= amount;
        payable(msg.sender).transfer(amount);
    }
}

contract SymbolicCodelessGasLimit is Test {
    address payable constant USER = payable(address(0xA11CE));
    Vault vault;

    function setUp() public {
        vault = new Vault();
    }

    function checkTransfer(uint96 amount) public {
        USER.transfer(amount);
        assert(USER.balance == amount);
    }

    function checkSend(uint96 amount) public {
        assert(USER.send(amount));
        assert(USER.balance == amount);
    }

    function checkSendWithoutFunds(uint256 amount) public {
        assert(USER.send(amount) == (amount <= type(uint96).max));
    }

    function checkGasOption(uint96 amount, uint256 limit) public {
        (bool ok,) = USER.call{value: amount, gas: limit}("");
        assert(ok && USER.balance == amount);
    }

    /// forge-config: default.symbolic.symbolic_call_targets = true
    function checkTransferToFreeUser(address payable user, uint96 amount) public {
        vm.assume(user.code.length == 0 && uint160(address(user)) > 0x1000 && user != CONSOLE);
        uint256 before = user.balance;
        user.transfer(amount);
        assert(user.balance == before + amount);
    }

    function checkWithdraw(uint96 amount) public {
        hoax(USER, amount);
        vault.deposit{value: amount}();
        vm.prank(USER);
        vault.withdraw(amount);
        assert(USER.balance == amount);
    }

    function checkWrongTransfer(uint96 amount) public {
        USER.transfer(amount == 77 ? 76 : amount);
        assert(USER.balance == amount);
    }

    function checkMockedCall(uint256 limit) public {
        vm.mockCall(address(vault), abi.encodeCall(vault.balanceOf, (USER)), abi.encode(7));
        assert(vault.balanceOf{gas: limit}(USER) == 7);
    }

    // The code may need more gas.
    function checkCall(uint256 limit) public view {
        assert(vault.balanceOf{gas: limit}(USER) == 0);
    }

    // As does the constructor.
    function checkDeployCode() public {
        vm.deployCode{gas: 40_000}("SymbolicCodelessGasLimit.t.sol:Vault");
    }

    // As does `ecrecover`.
    function checkPrecompile() public {
        payable(address(1)).transfer(0);
    }

    // The expected call names the limit.
    function checkExpectedLimit() public {
        vm.expectCall(USER, 1, 10_000, "");
        USER.call{value: 1, gas: 10_000}("");
    }
}
"#,
    );

    assert_symbolic_witness(cmd.args(symbolic_contract("SymbolicCodelessGasLimit")))
        .failure()
        .stdout_eq(str![[r#"
...
Ran 12 tests for test/SymbolicCodelessGasLimit.t.sol:SymbolicCodelessGasLimit
[FAIL: incomplete symbolic execution (Stuck): unsupported symbolic execution feature: explicit CALL gas limit not modeled] checkCall(uint256) ([METRICS])
[FAIL: incomplete symbolic execution (Stuck): unsupported symbolic execution feature: explicit CALL gas limit not modeled] checkDeployCode() ([METRICS])
[FAIL: incomplete symbolic execution (Stuck): unsupported symbolic execution feature: explicit CALL gas limit not modeled] checkExpectedLimit() ([METRICS])
[PASS] checkGasOption(uint96,uint256) ([METRICS])
[PASS] checkMockedCall(uint256) ([METRICS])
[FAIL: incomplete symbolic execution (Stuck): unsupported symbolic execution feature: explicit CALL gas limit not modeled] checkPrecompile() ([METRICS])
[PASS] checkSend(uint96) ([METRICS])
[PASS] checkSendWithoutFunds(uint256) ([METRICS])
[PASS] checkTransfer(uint96) ([METRICS])
[PASS] checkTransferToFreeUser(address,uint96) ([METRICS])
[PASS] checkWithdraw(uint96) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkWrongTransfer(uint96) ([METRICS])
Suite result: FAILED. 7 passed; 5 failed; 0 skipped; [ELAPSED]
...
"#]]);
}

// Before EIP-150, a call halts its caller if the limit is above the gas that is left.
#[forgetest_init]
fn symbolic_gas_limit_before_eip150_is_incomplete(prj: _, cmd: _) {
    prj.update_config(|config| config.evm_version = EvmVersion::Homestead);
    prj.add_test(
        "SymbolicOldGasLimit.t.sol",
        r#"
contract SymbolicOldGasLimit {
    function checkGasOption(uint256 limit) public {
        (bool ok,) = address(0xA11CE).call{gas: limit}("");
        assert(ok);
    }

    function testGasOption() public {
        checkGasOption(type(uint256).max);
    }
}
"#,
    );

    assert_symbolic(cmd.args(symbolic_contract("SymbolicOldGasLimit"))).failure().stdout_eq(str![
        [r#"
...
Ran 2 tests for test/SymbolicOldGasLimit.t.sol:SymbolicOldGasLimit
[FAIL: incomplete symbolic execution (Stuck): unsupported symbolic execution feature: explicit CALL gas limit not modeled] checkGasOption(uint256) ([METRICS])
[FAIL: EvmError: OutOfGas] testGasOption() ([GAS])
Suite result: FAILED. 0 passed; 2 failed; 0 skipped; [ELAPSED]
...
"#]
    ]);
}
