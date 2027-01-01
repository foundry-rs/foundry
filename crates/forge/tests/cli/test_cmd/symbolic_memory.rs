use super::symbolic_helpers::{
    assert_symbolic, assert_symbolic_witness, json_test_result, symbolic_contract,
    symbolic_contract_json, symbolic_test,
};
use foundry_test_utils::{forgetest_init, snapbox::IntoData, str, util::OutputExt};

// MLOAD, MSTORE, MSIZE, SHA3 and LOG with symbolic offsets or constrained or bounded symbolic sizes
// are modeled instead of reported as Stuck.
#[forgetest_init]
fn symbolic_memory_word_sha3_log_accept_symbolic_operands(prj: _, cmd: _) {
    // MLOAD, MSTORE and MSIZE with symbolic offsets are modeled instead of reported as Stuck.
    prj.add_test(
        "SymbolicMload.t.sol",
        r#"
contract SymbolicMload {
    function checkSymbolicMload(uint16 offset, uint256 marker) public pure {
        uint256 loaded;
        assembly {
            mstore(0x80, marker)
            loaded := mload(offset)
        }

        if (offset == 0x80) {
            assert(loaded == marker);
        }
        if (offset >= 0xa0) {
            assert(loaded == 0);
        }
    }
}
"#,
    );

    prj.add_test(
        "SymbolicMstoreConstrained.t.sol",
        r#"
import "forge-std/Test.sol";

contract SymbolicMstoreConstrained is Test {
    function checkConstrainedMstore(uint16 offset, uint256 marker) public {
        vm.assume(offset == 0x80);

        uint256 loaded;
        assembly {
            mstore(offset, marker)
            loaded := mload(0x80)
        }

        assertEq(loaded, marker);
    }
}
"#,
    );

    prj.add_test(
        "SymbolicMsizeAfterWrite.t.sol",
        r#"
contract SymbolicMsizeAfterWrite {
    function checkSymbolicMsize(uint16 offset, uint256 marker) public pure {
        uint256 size;
        assembly {
            mstore(offset, marker)
            size := msize()
        }

        assert(size != 0);
    }
}
"#,
    );

    // Dynamic-offset memory read must respect write-epoch ordering: if a later
    // concrete MSTORE has written to an offset, a subsequent symbolic-offset MLOAD
    // that aliases that offset must see the later value, not the stale earlier
    // symbolic write. If epoch ordering regressed, Z3 could pick `symKey == 0x80`
    // and the symbolic MLOAD would surface `0xdeadbeef` instead of `0x1234`,
    // flipping the assertion below into a counterexample.
    prj.add_test(
        "SymbolicMemoryEpochOrdering.t.sol",
        r#"
contract SymbolicMemoryEpochOrdering {
    function checkLaterConcreteWriteWins(uint256 symKey, uint256 readKey) public pure {
        if (symKey > 0xffff || readKey > 0xffff) return;
        uint256 v;
        assembly {
            // Earlier symbolic-offset write.
            mstore(symKey, 0xdeadbeef)
            // Later concrete-offset write — must be visible at slot 0x80
            // regardless of what `symKey` was.
            mstore(0x80, 0x1234)
            // Dynamic-offset read.
            v := mload(readKey)
        }
        if (readKey == 0x80) {
            assert(v == 0x1234);
        }
    }
}
"#,
    );

    // SHA3 over a symbolic offset or a constrained or bounded symbolic size is modeled.
    prj.add_test(
        "SymbolicSha3.t.sol",
        r#"
contract SymbolicSha3 {
    function checkSymbolicSha3(uint16 offset, uint256 marker) public pure {
        bytes32 digest;
        bytes32 expected;
        assembly {
            mstore(0x80, marker)
            digest := keccak256(offset, 32)
            expected := keccak256(0x80, 32)
        }

        if (offset == 0x80) {
            assert(digest == expected);
        }
    }
}
"#,
    );

    prj.add_test(
        "SymbolicSha3ConstrainedSize.t.sol",
        r#"
import "forge-std/Test.sol";

contract SymbolicSha3ConstrainedSize is Test {
    function checkConstrainedSha3Size(uint16 size, uint256 marker) public {
        vm.assume(size == 32);

        bytes32 digest;
        bytes32 expected;
        assembly {
            mstore(0x80, marker)
            digest := keccak256(0x80, size)
            expected := keccak256(0x80, 32)
        }

        assertEq(digest, expected);
    }
}
"#,
    );

    prj.add_test(
        "SymbolicSha3BoundedSize.t.sol",
        r#"
import "forge-std/Test.sol";

contract SymbolicSha3BoundedSize is Test {
    function checkBoundedSha3Size(uint8 rawSize, uint256 marker) public {
        uint256 size = uint256(rawSize & 32);

        bytes32 digest;
        bytes32 sameDigest;
        assembly {
            mstore(0x80, marker)
            digest := keccak256(0x80, size)
            sameDigest := keccak256(0x80, size)
        }

        assertEq(digest, sameDigest);
    }
}
"#,
    );

    // LOG with a symbolic offset or a bounded symbolic size is modeled.
    prj.add_test(
        "SymbolicLogOffset.t.sol",
        r#"
import "forge-std/Test.sol";

contract SymbolicLogOffset is Test {
    function checkSymbolicLogOffset(uint16 offset, uint256 marker) public {
        vm.recordLogs();
        assembly {
            mstore(0x80, marker)
            log1(offset, 32, 0x1234)
        }

        Vm.Log[] memory logs = vm.getRecordedLogs();
        assertEq(logs.length, 1);
        if (offset == 0x80) {
            assertEq(abi.decode(logs[0].data, (uint256)), marker);
        }
    }
}
"#,
    );

    prj.add_test(
        "SymbolicLogSize.t.sol",
        r#"
import "forge-std/Test.sol";

contract SymbolicLogSize is Test {
    function checkSymbolicLogSize(uint8 rawSize) public {
        uint256 size = uint256(rawSize & 3);

        assembly {
            mstore(0x80, shl(232, 0x010203))
            log1(0x80, size, 0x1234)
        }
    }
}
"#,
    );

    let stdout = assert_symbolic(cmd.args(symbolic_test(
        "^(checkSymbolicMload|checkConstrainedMstore|checkSymbolicMsize|checkLaterConcreteWriteWins|checkSymbolicSha3|checkConstrainedSha3Size|checkBoundedSha3Size|checkSymbolicLogOffset|checkSymbolicLogSize)\\(",
    )))
    .success()
    .stdout_eq(
        str![[r#"
...
Ran 1 test for test/SymbolicMsizeAfterWrite.t.sol:SymbolicMsizeAfterWrite
[PASS] checkSymbolicMsize(uint16,uint256) ([METRICS])
Suite result: ok. 1 passed; 0 failed; 0 skipped; [ELAPSED]

Ran 1 test for test/SymbolicMemoryEpochOrdering.t.sol:SymbolicMemoryEpochOrdering
[PASS] checkLaterConcreteWriteWins(uint256,uint256) ([METRICS])
Suite result: ok. 1 passed; 0 failed; 0 skipped; [ELAPSED]

Ran 1 test for test/SymbolicMstoreConstrained.t.sol:SymbolicMstoreConstrained
[PASS] checkConstrainedMstore(uint16,uint256) ([METRICS])
Suite result: ok. 1 passed; 0 failed; 0 skipped; [ELAPSED]

Ran 1 test for test/SymbolicMload.t.sol:SymbolicMload
[PASS] checkSymbolicMload(uint16,uint256) ([METRICS])
Suite result: ok. 1 passed; 0 failed; 0 skipped; [ELAPSED]

Ran 1 test for test/SymbolicSha3BoundedSize.t.sol:SymbolicSha3BoundedSize
[PASS] checkBoundedSha3Size(uint8,uint256) ([METRICS])
Suite result: ok. 1 passed; 0 failed; 0 skipped; [ELAPSED]

Ran 1 test for test/SymbolicSha3ConstrainedSize.t.sol:SymbolicSha3ConstrainedSize
[PASS] checkConstrainedSha3Size(uint16,uint256) ([METRICS])
Suite result: ok. 1 passed; 0 failed; 0 skipped; [ELAPSED]

Ran 1 test for test/SymbolicSha3.t.sol:SymbolicSha3
[PASS] checkSymbolicSha3(uint16,uint256) ([METRICS])
Suite result: ok. 1 passed; 0 failed; 0 skipped; [ELAPSED]

Ran 1 test for test/SymbolicLogSize.t.sol:SymbolicLogSize
[PASS] checkSymbolicLogSize(uint8) ([METRICS])
Suite result: ok. 1 passed; 0 failed; 0 skipped; [ELAPSED]

Ran 1 test for test/SymbolicLogOffset.t.sol:SymbolicLogOffset
[PASS] checkSymbolicLogOffset(uint16,uint256) ([METRICS])
Suite result: ok. 1 passed; 0 failed; 0 skipped; [ELAPSED]
...
"#]]
        .unordered(),
    )
    .get_output()
    .stdout_lossy();
    for reason in [
        "symbolic MLOAD offset",
        "symbolic MSIZE after symbolic memory write",
        "symbolic MSTORE offset",
        "symbolic SHA3 offset",
        "symbolic SHA3 size",
        "symbolic LOG offset",
        "symbolic LOG size",
    ] {
        assert!(!stdout.contains(reason), "{stdout}");
    }
}

// Oversized memory offsets and ranges fail as in concrete execution, a zero symbolic copy size
// leaves MSIZE unchanged, and RETURNDATACOPY with symbolic offsets, destination or bounded size,
// MCOPY with a symbolic source and RETURN / REVERT with a bounded symbolic size are modeled.
#[forgetest_init]
fn symbolic_memory_oversized_ranges_and_symbolic_copies(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicOversizedMemoryOffset.t.sol",
        r#"
import "forge-std/Test.sol";

contract SymbolicOversizedMemoryOffset is Test {
    function load(uint256 offset) external pure {
        assembly {
            pop(mload(offset))
        }
    }

    function store(uint256 offset) external pure {
        assembly {
            mstore(offset, 1)
        }
    }

    function store8(uint256 offset) external pure {
        assembly {
            mstore8(offset, 1)
        }
    }

    function checkOversizedFixedMemoryAccesses() public {
        uint256 offset = type(uint256).max;
        (bool loadOk,) = address(this).call(abi.encodeCall(this.load, (offset)));
        (bool storeOk,) = address(this).call(abi.encodeCall(this.store, (offset)));
        (bool store8Ok,) = address(this).call(abi.encodeCall(this.store8, (offset)));
        assertFalse(loadOk);
        assertFalse(storeOk);
        assertFalse(store8Ok);
    }

    function checkConstrainedOversizedMemoryAccess(uint256 offset) public {
        vm.assume(offset == type(uint256).max);
        (bool ok,) = address(this).call(abi.encodeCall(this.store, (offset)));
        assertFalse(ok);
    }

    function checkMixedMemoryOffsetExploresValidSibling(uint256 offset) public {
        bool endpoint;
        assembly {
            endpoint := or(iszero(offset), eq(offset, not(0)))
        }
        vm.assume(endpoint);
        (bool ok,) = address(this).call(abi.encodeCall(this.store, (offset)));
        assertFalse(ok);
    }

    function createWithOversizedSize() external {
        assembly {
            pop(create(0, 0, not(0)))
        }
    }

    function create2WithOversizedSize() external {
        assembly {
            pop(create2(0, 0, not(0), 0))
        }
    }

    function checkOversizedCreateRanges() public {
        (bool createOk,) = address(this).call(abi.encodeCall(this.createWithOversizedSize, ()));
        (bool create2Ok,) = address(this).call(abi.encodeCall(this.create2WithOversizedSize, ()));
        assertFalse(createOk);
        assertFalse(create2Ok);
    }
}
"#,
    );

    prj.add_test(
        "SymbolicOversizedMemoryRange.t.sol",
        r#"
contract SymbolicOversizedMemoryRange {
    function calldataCopy() external pure {
        assembly {
            calldatacopy(not(0), 0, 1)
        }
    }

    function codeCopy() external pure {
        assembly {
            codecopy(not(0), 0, 1)
        }
    }

    function extcodeCopy() external view {
        assembly {
            extcodecopy(address(), not(0), 0, 1)
        }
    }

    function returndataCopy() external view {
        assembly {
            pop(staticcall(gas(), 4, 0, 1, 0, 1))
            returndatacopy(not(0), 0, 1)
        }
    }

    function memoryCopyDest() external pure {
        assembly {
            mcopy(not(0), 0, 1)
        }
    }

    function memoryCopySource() external pure {
        assembly {
            mcopy(0, not(0), 1)
        }
    }

    function hash() external pure {
        assembly {
            pop(keccak256(not(0), 1))
        }
    }

    function log() external {
        assembly {
            log0(not(0), 1)
        }
    }

    function ret() external pure {
        assembly {
            return(not(0), 1)
        }
    }

    function rev() external pure {
        assembly {
            revert(not(0), 1)
        }
    }

    function testOversizedVariableMemoryRanges() public {
        verifyOversizedVariableMemoryRanges(true);
    }

    function checkOversizedVariableMemoryRanges() public {
        verifyOversizedVariableMemoryRanges(false);
    }

    function verifyOversizedVariableMemoryRanges(bool capGas) internal {
        assertFails(this.calldataCopy.selector, capGas);
        assertFails(this.codeCopy.selector, capGas);
        assertFails(this.extcodeCopy.selector, capGas);
        assertFails(this.returndataCopy.selector, capGas);
        assertFails(this.memoryCopyDest.selector, capGas);
        assertFails(this.memoryCopySource.selector, capGas);
        assertFails(this.hash.selector, capGas);
        assertFails(this.log.selector, capGas);
        assertFails(this.ret.selector, capGas);
        assertFails(this.rev.selector, capGas);
    }

    function assertFails(bytes4 selector, bool capGas) internal {
        bytes memory input = abi.encodeWithSelector(selector);
        (bool ok, bytes memory data) = capGas
            ? address(this).call{gas: 100_000}(input)
            : address(this).call(input);
        assert(!ok);
        assert(data.length == 0);
    }
}
"#,
    );

    prj.add_test(
        "SymbolicMsizeAfterCopy.t.sol",
        r#"
contract SymbolicMsizeAfterCopy {
    function checkZeroLengthCopy(uint8 n) public pure {
        uint256 size = uint256(n & 3);
        uint256 beforeSize;
        uint256 afterSize;
        assembly {
            beforeSize := msize()
            calldatacopy(0x100, 0, size)
            afterSize := msize()
        }

        assert(size != 0 || afterSize != beforeSize);
    }
}
"#,
    );

    // RETURNDATACOPY with symbolic offsets, destination or bounded size is modeled.
    prj.add_test(
        "SymbolicReturndataCopyConstrained.t.sol",
        r#"
import "forge-std/Test.sol";

contract SymbolicReturndataCopyHelper {
    function pair(uint256 marker) external pure returns (uint256, uint256) {
        return (11, marker);
    }
}

contract SymbolicReturndataCopyConstrained is Test {
    SymbolicReturndataCopyHelper helper;

    function setUp() public {
        helper = new SymbolicReturndataCopyHelper();
    }

    function checkConstrainedReturndataCopy(uint16 offset, uint256 marker) public {
        vm.assume(offset == 32);

        bytes4 selector = SymbolicReturndataCopyHelper.pair.selector;
        address target = address(helper);
        bool ok;
        uint256 copied;
        assembly {
            mstore(0x80, selector)
            mstore(0x84, marker)
            ok := staticcall(gas(), target, 0x80, 36, 0, 0)
            returndatacopy(0xa0, offset, 32)
            copied := mload(0xa0)
        }

        assertTrue(ok);
        assertEq(copied, marker);
    }
}
"#,
    );

    prj.add_test(
        "SymbolicReturndataCopyOffset.t.sol",
        r#"
import "forge-std/Test.sol";

contract SymbolicReturndataCopyOffsetHelper {
    function pair(uint256 marker) external pure returns (uint256, uint256) {
        return (11, marker);
    }
}

contract SymbolicReturndataCopyOffset is Test {
    SymbolicReturndataCopyOffsetHelper helper;

    function setUp() public {
        helper = new SymbolicReturndataCopyOffsetHelper();
    }

    function checkSymbolicReturndataCopyOffset(uint8 rawOffset, uint256 marker) public {
        uint256 offset = uint256(rawOffset);
        vm.assume(offset <= 32);

        bytes4 selector = SymbolicReturndataCopyOffsetHelper.pair.selector;
        address target = address(helper);
        bool ok;
        uint256 copied;
        assembly {
            mstore(0x80, selector)
            mstore(0x84, marker)
            ok := staticcall(gas(), target, 0x80, 36, 0, 0)
            returndatacopy(0xa0, offset, 32)
            copied := mload(0xa0)
        }

        assertTrue(ok);
        if (offset == 32) {
            assertEq(copied, marker);
        }
    }
}
"#,
    );

    prj.add_test(
        "SymbolicReturndataCopyDest.t.sol",
        r#"
contract SymbolicReturndataCopyDestHelper {
    function echo(uint256 marker) external pure returns (uint256) {
        return marker;
    }
}

contract SymbolicReturndataCopyDest {
    SymbolicReturndataCopyDestHelper helper = new SymbolicReturndataCopyDestHelper();

    function checkSymbolicReturndataCopyDest(uint16 dest, uint256 marker) public {
        (bool ok,) = address(helper).call(
            abi.encodeWithSelector(SymbolicReturndataCopyDestHelper.echo.selector, marker)
        );
        require(ok);

        uint256 copied;
        assembly {
            returndatacopy(dest, 0, 32)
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
        "SymbolicReturndataCopySize.t.sol",
        r#"
import "forge-std/Test.sol";

contract SymbolicReturndataCopySizeHelper {
    function pair(uint256 marker) external pure returns (uint256, uint256) {
        return (11, marker);
    }
}

contract SymbolicReturndataCopySize is Test {
    SymbolicReturndataCopySizeHelper helper;

    function setUp() public {
        helper = new SymbolicReturndataCopySizeHelper();
    }

    function checkSymbolicReturndataCopySize(uint8 rawSize, uint256 marker) public {
        uint256 size = uint256(rawSize);
        vm.assume(size <= 32);

        bytes4 selector = SymbolicReturndataCopySizeHelper.pair.selector;
        address target = address(helper);
        bool ok;
        uint256 copied;
        assembly {
            mstore(0x80, selector)
            mstore(0x84, marker)
            ok := staticcall(gas(), target, 0x80, 36, 0, 0)
            returndatacopy(0xa0, 32, size)
            copied := mload(0xa0)
        }

        assertTrue(ok);
        if (size == 32) {
            assertEq(copied, marker);
        }
    }
}
"#,
    );

    // MCOPY with a symbolic source and RETURN / REVERT with a bounded symbolic size are modeled.
    prj.add_test(
        "SymbolicMcopy.t.sol",
        r#"
contract SymbolicMcopy {
    function checkSymbolicMcopy(uint16 src, uint256 marker) public pure {
        uint256 copied;
        assembly {
            mstore(0x80, marker)
            mcopy(0, src, 32)
            copied := mload(0)
        }

        if (src == 0x80) {
            assert(copied == marker);
        }
    }
}
"#,
    );

    prj.add_test(
        "SymbolicReturnSize.t.sol",
        r#"
contract SymbolicReturnSizeHelper {
    fallback() external {
        assembly {
            calldatacopy(0x00, 0x00, calldatasize())
            return(0x00, calldatasize())
        }
    }
}

contract SymbolicReturnSize {
    SymbolicReturnSizeHelper helper;

    function setUp() public {
        helper = new SymbolicReturnSizeHelper();
    }

    function checkSymbolicReturnSize(uint8 rawSize, uint256 marker) public view {
        uint256 size = uint256(rawSize & 32);
        bool ok;
        uint256 returnedSize;
        address target = address(helper);
        assembly {
            mstore(0x80, marker)
            ok := staticcall(gas(), target, 0x80, size, 0x00, 0x00)
            returnedSize := returndatasize()
        }

        assert(ok);
        assert(returnedSize == size);
    }
}
"#,
    );

    prj.add_test(
        "SymbolicRevertSize.t.sol",
        r#"
contract SymbolicRevertSizeHelper {
    fallback() external {
        assembly {
            calldatacopy(0x00, 0x00, calldatasize())
            revert(0x00, calldatasize())
        }
    }
}

contract SymbolicRevertSize {
    SymbolicRevertSizeHelper helper;

    function setUp() public {
        helper = new SymbolicRevertSizeHelper();
    }

    function checkSymbolicRevertSize(uint8 rawSize, uint256 marker) public view {
        uint256 size = uint256(rawSize & 32);
        bool ok;
        uint256 returnedSize;
        address target = address(helper);
        assembly {
            mstore(0x80, marker)
            ok := staticcall(gas(), target, 0x80, size, 0x00, 0x00)
            returnedSize := returndatasize()
        }

        assert(!ok);
        assert(returnedSize == size);
    }
}
"#,
    );

    assert_symbolic_witness(cmd.args([
        "test",
        "--match-test",
        "testOversizedVariableMemoryRanges",
    ]))
    .success()
    .stdout_eq(str![[r#"
...
Ran 1 test for test/SymbolicOversizedMemoryRange.t.sol:SymbolicOversizedMemoryRange
[PASS] testOversizedVariableMemoryRanges() ([GAS])
Suite result: ok. 1 passed; 0 failed; 0 skipped; [ELAPSED]
...
"#]]);

    cmd.forge_fuse();
    let stdout = assert_symbolic(cmd.args(symbolic_test(
        "^(check.*Oversized.*|checkMixedMemoryOffsetExploresValidSibling|checkZeroLengthCopy|checkConstrainedReturndataCopy|checkSymbolicReturndataCopyOffset|checkSymbolicReturndataCopyDest|checkSymbolicReturndataCopySize|checkSymbolicMcopy|checkSymbolicReturnSize|checkSymbolicRevertSize)\\(",
    )))
    .failure()
    .stdout_eq(
        str![[r#"
...
Ran 4 tests for test/SymbolicOversizedMemoryOffset.t.sol:SymbolicOversizedMemoryOffset
[PASS] checkConstrainedOversizedMemoryAccess(uint256) ([METRICS])
[FAIL: assertion failed; counterexample: 		[SENDER] [SENDER] calldata=0x8ba9bb5b0000000000000000000000000000000000000000000000000000000000000000 args=[0]] checkMixedMemoryOffsetExploresValidSibling(uint256) ([METRICS])
[PASS] checkOversizedCreateRanges() ([METRICS])
[PASS] checkOversizedFixedMemoryAccesses() ([METRICS])
Suite result: FAILED. 3 passed; 1 failed; 0 skipped; [ELAPSED]

Ran 1 test for test/SymbolicOversizedMemoryRange.t.sol:SymbolicOversizedMemoryRange
[PASS] checkOversizedVariableMemoryRanges() ([METRICS])
Suite result: ok. 1 passed; 0 failed; 0 skipped; [ELAPSED]

Ran 1 test for test/SymbolicMsizeAfterCopy.t.sol:SymbolicMsizeAfterCopy
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] calldata=0xac831bba0000000000000000000000000000000000000000000000000000000000000000 args=[0]] checkZeroLengthCopy(uint8) ([METRICS])
Suite result: FAILED. 0 passed; 1 failed; 0 skipped; [ELAPSED]

Ran 1 test for test/SymbolicReturndataCopySize.t.sol:SymbolicReturndataCopySize
[PASS] checkSymbolicReturndataCopySize(uint8,uint256) ([METRICS])
Suite result: ok. 1 passed; 0 failed; 0 skipped; [ELAPSED]

Ran 1 test for test/SymbolicReturndataCopyOffset.t.sol:SymbolicReturndataCopyOffset
[PASS] checkSymbolicReturndataCopyOffset(uint8,uint256) ([METRICS])
Suite result: ok. 1 passed; 0 failed; 0 skipped; [ELAPSED]

Ran 1 test for test/SymbolicReturndataCopyDest.t.sol:SymbolicReturndataCopyDest
[PASS] checkSymbolicReturndataCopyDest(uint16,uint256) ([METRICS])
Suite result: ok. 1 passed; 0 failed; 0 skipped; [ELAPSED]

Ran 1 test for test/SymbolicReturndataCopyConstrained.t.sol:SymbolicReturndataCopyConstrained
[PASS] checkConstrainedReturndataCopy(uint16,uint256) ([METRICS])
Suite result: ok. 1 passed; 0 failed; 0 skipped; [ELAPSED]

Ran 1 test for test/SymbolicRevertSize.t.sol:SymbolicRevertSize
[PASS] checkSymbolicRevertSize(uint8,uint256) ([METRICS])
Suite result: ok. 1 passed; 0 failed; 0 skipped; [ELAPSED]

Ran 1 test for test/SymbolicReturnSize.t.sol:SymbolicReturnSize
[PASS] checkSymbolicReturnSize(uint8,uint256) ([METRICS])
Suite result: ok. 1 passed; 0 failed; 0 skipped; [ELAPSED]

Ran 1 test for test/SymbolicMcopy.t.sol:SymbolicMcopy
[PASS] checkSymbolicMcopy(uint16,uint256) ([METRICS])
Suite result: ok. 1 passed; 0 failed; 0 skipped; [ELAPSED]
...
"#]]
        .unordered(),
    )
    .get_output()
    .stdout_lossy();
    for reason in [
        "counterexample did not replay",
        "symbolic RETURNDATACOPY dest",
        "symbolic RETURNDATACOPY offset",
        "symbolic RETURNDATACOPY size",
        "symbolic MCOPY src",
        "symbolic RETURN size",
        "symbolic REVERT size",
    ] {
        assert!(!stdout.contains(reason), "{stdout}");
    }
}

#[forgetest_init]
fn symbolic_fixed_memory_access_respects_memory_limit(prj: _, cmd: _) {
    prj.wipe_contracts();
    prj.update_config(|config| config.memory_limit = 4096);
    prj.add_test(
        "SymbolicMemoryLimit.t.sol",
        r#"
contract SymbolicMemoryLimit {
    fallback() external payable {
        assembly {
            switch callvalue()
            case 0 { mstore(4065, 1) }
            case 1 { mstore8(4096, 1) }
            case 2 { mstore(2048, 1) }
            default { mstore8(0, 1) }
        }
    }

    function checkMemoryLimitExactBoundaries() public pure {
        assembly {
            mstore(4064, 1)
            mstore8(4095, 1)
        }
    }

    function checkMemoryLimitFirstInvalidBoundaries() public {
        bool wordOk;
        bool byteOk;
        assembly {
            wordOk := call(gas(), address(), 0, 0, 0, 0, 0)
            byteOk := call(gas(), address(), 1, 0, 0, 0, 0)
        }
        assert(!wordOk && !byteOk);
    }

    function checkMemoryLimitNestedCall() public {
        bool ok;
        assembly {
            mstore(2048, 1)
            ok := call(gas(), address(), 2, 0, 0, 0, 0)
        }
        assert(ok);
    }

    function checkMemoryLimitCallInputExpansion() public {
        bool ok;
        assembly {
            ok := call(gas(), address(), 3, 2048, 2048, 0, 0)
        }
        assert(ok);
    }

    function checkMemoryLimitSymbolicCallSize(bool expand) public {
        bool ok;
        assembly {
            let size := mul(expand, 2048)
            ok := call(gas(), address(), 3, 2048, size, 0, 0)
        }
        assert(ok);
    }

    function wrappingCallRange() external {
        assembly {
            pop(call(gas(), address(), 0, not(0), 1, 0, 0))
        }
    }

    function nestedWrappingCallRange() external {
        this.wrappingCallRange();
    }

    function checkMemoryLimitRejectsWrappingCallRanges() public {
        (bool directOk,) = address(this).call(abi.encodeCall(this.wrappingCallRange, ()));
        (bool nestedOk,) = address(this).call(abi.encodeCall(this.nestedWrappingCallRange, ()));
        assert(!directOk && !nestedOk);
    }

    function checkTopLevelMemoryLimitAtInput(uint256 x) public pure {
        if (x == 42) {
            assembly {
                mstore(4065, 1)
            }
        }
    }

    function checkTopLevelMemoryLimitAtOffset(uint16 offset) public pure {
        assembly {
            mstore(offset, 1)
        }
    }
}
"#,
    );

    cmd.args(["test", "--match-test", "checkMemoryLimitNestedCall"]).assert_success();

    cmd.forge_fuse();
    // Going past the memory limit halts, as in concrete execution, so the top-level checks fail
    // instead of pruning the path.
    assert_symbolic_witness(cmd.args(symbolic_test("MemoryLimit"))).failure().stdout_eq(str![[r#"
...
Ran 8 tests for test/SymbolicMemoryLimit.t.sol:SymbolicMemoryLimit
[PASS] checkMemoryLimitCallInputExpansion() ([METRICS])
[PASS] checkMemoryLimitExactBoundaries() ([METRICS])
[PASS] checkMemoryLimitFirstInvalidBoundaries() ([METRICS])
[PASS] checkMemoryLimitNestedCall() ([METRICS])
[PASS] checkMemoryLimitRejectsWrappingCallRanges() ([METRICS])
[PASS] checkMemoryLimitSymbolicCallSize(bool) ([METRICS])
[FAIL: EvmError: MemoryLimitOOG; counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkTopLevelMemoryLimitAtInput(uint256) ([METRICS])
[FAIL: EvmError: MemoryLimitOOG; counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkTopLevelMemoryLimitAtOffset(uint16) ([METRICS])
Suite result: FAILED. 6 passed; 2 failed; 0 skipped; [ELAPSED]
...
"#]]);
}

// MSTORE, MSTORE8, RETURN and REVERT accept unconstrained symbolic offsets, read-only accesses
// expand MSIZE, MSTORE8 keeps only the low byte of a full word, as Solady `LibString` does with hex
// tables, reads past the end of code or calldata are zero even at offsets near `u64::MAX`, and
// RETURNDATACOPY past the return data reverts or halts as in concrete execution.
#[forgetest_init]
fn symbolic_memory_unconstrained_offsets_and_read_limits(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicMstoreUnconstrained.t.sol",
        r#"
contract SymbolicMstoreUnconstrained {
    function checkSymbolicMstore(uint16 offset, uint256 marker) public pure {
        uint256 loaded;
        assembly {
            mstore(offset, marker)
            loaded := mload(0x80)
        }

        assert(loaded != 0x42);
    }
}
"#,
    );

    prj.add_test(
        "SymbolicMstore8Unconstrained.t.sol",
        r#"
contract SymbolicMstore8Unconstrained {
    function checkSymbolicMstore8(uint16 offset, uint256 marker) public pure {
        uint256 loaded;
        assembly {
            mstore8(offset, marker)
            loaded := byte(0, mload(0x80))
        }

        assert(loaded != 0xab);
    }
}
"#,
    );

    prj.add_test(
        "SymbolicMsizeAfterRead.t.sol",
        r#"
contract SymbolicMsizeAfterRead {
    function checkReadOnlyExpansion() public {
        uint256 afterHash;
        uint256 afterLog;
        uint256 afterCopy;
        assembly {
            pop(keccak256(0x200, 1))
            afterHash := msize()
            log0(0x400, 1)
            afterLog := msize()
            mcopy(0, 0x600, 1)
            afterCopy := msize()
        }

        assert(afterHash == 0x220);
        assert(afterLog == 0x420);
        assert(afterCopy == 0x620);
    }

    function checkSymbolicReadOnlyExpansion(uint16 offset) public pure {
        uint256 afterHash;
        assembly {
            pop(keccak256(offset, 1))
            afterHash := msize()
        }

        assert(afterHash > offset);
    }
}
"#,
    );

    prj.add_test(
        "SymbolicReturndataCopyOobOffset.t.sol",
        r#"
import "forge-std/Test.sol";

contract SymbolicReturndataCopyOobOffsetHelper {
    function pair(uint256 marker) external pure returns (uint256, uint256) {
        return (11, marker);
    }
}

contract SymbolicReturndataCopyOobOffsetTrigger {
    SymbolicReturndataCopyOobOffsetHelper public helper;

    constructor(SymbolicReturndataCopyOobOffsetHelper _helper) {
        helper = _helper;
    }

    function copy(uint256 offset, uint256 size) external {
        bytes4 selector = SymbolicReturndataCopyOobOffsetHelper.pair.selector;
        address target = address(helper);
        assembly {
            mstore(0x80, selector)
            mstore(0x84, 0)
            pop(staticcall(gas(), target, 0x80, 36, 0, 0))
            returndatacopy(0, offset, size)
        }
    }
}

contract SymbolicReturndataCopyOobOffset is Test {
    SymbolicReturndataCopyOobOffsetHelper helper;
    SymbolicReturndataCopyOobOffsetTrigger trigger;

    function setUp() public {
        helper = new SymbolicReturndataCopyOobOffsetHelper();
        trigger = new SymbolicReturndataCopyOobOffsetTrigger(helper);
    }

    function checkOutOfBoundsOffsetForcedZeroSizeReverts(uint256 size) public {
        vm.assume(size <= 0);
        vm.expectRevert();
        trigger.copy(65, size);
    }

    function checkOutOfBoundsClearsReturnData(uint256 size) public {
        vm.assume(size <= 0);
        (bool ok, bytes memory data) = address(trigger).call(
            abi.encodeCall(SymbolicReturndataCopyOobOffsetTrigger.copy, (65, size))
        );
        assertFalse(ok);
        assertEq(data.length, 0);
    }

    function checkTopLevelOutOfBoundsOffset(uint8 offset) public view {
        assembly {
            pop(staticcall(gas(), 4, 0, 32, 0, 0))
            returndatacopy(0, offset, 32)
        }
    }
}
"#,
    );

    prj.add_test(
        "SymbolicReturnRevertOffset.t.sol",
        r#"
contract SymbolicReturnRevertHelper {
    function ret(uint16 offset, uint256 marker) external pure returns (uint256) {
        assembly {
            mstore(0x80, marker)
            return(offset, 32)
        }
    }

    function rev(uint16 offset, uint256 marker) external pure {
        assembly {
            mstore(0x80, marker)
            revert(offset, 32)
        }
    }
}

contract SymbolicReturnRevertOffset {
    SymbolicReturnRevertHelper helper;

    function setUp() public {
        helper = new SymbolicReturnRevertHelper();
    }

    function checkSymbolicReturnOffset(uint16 offset, uint256 marker) public view {
        uint256 value = helper.ret(offset, marker);
        if (offset == 0x80) {
            assert(value == marker);
        }
    }

    function checkSymbolicRevertOffset(uint16 offset, uint256 marker) public view {
        (bool ok, bytes memory data) =
            address(helper).staticcall(abi.encodeCall(SymbolicReturnRevertHelper.rev, (offset, marker)));
        assert(!ok);
        if (offset == 0x80) {
            assert(abi.decode(data, (uint256)) == marker);
        }
    }
}
"#,
    );

    // MSTORE8 keeps only the low byte of a full word, as Solady `LibString` does with hex tables,
    // and reads past the end of code or calldata are zero even at offsets near `u64::MAX`.
    prj.add_test(
        "SymbolicByteLimits.t.sol",
        r#"
contract CalldataReader {
    function readFarPastEnd() external pure returns (uint256 word) {
        assembly {
            word := calldataload(0xffffffffffffffff)
        }
    }
}

contract SymbolicByteLimits {
    CalldataReader reader;

    function setUp() public {
        reader = new CalldataReader();
    }

    function checkMstore8StoresLowByte() public pure {
        uint256 stored;
        assembly {
            mstore(0x0f, 0x30313233343536373839616263646566)
            mstore8(0x80, mload(11))
            stored := byte(0, mload(0x80))
        }
        assert(stored == 0x62);
    }

    function checkCodecopyFarPastEndIsZero() public pure {
        uint256 word;
        assembly {
            codecopy(0, 0xffffffffffffffff, 32)
            word := mload(0)
        }
        assert(word == 0);
    }

    function checkCalldataloadFarPastEndIsZero(uint256 x) public {
        address target = address(reader);
        bytes4 selector = CalldataReader.readFarPastEnd.selector;
        bool ok;
        uint256 word;
        assembly {
            mstore(0, selector)
            ok := call(gas(), target, 0, 0, add(4, and(x, 3)), 0, 32)
            word := mload(0)
        }
        assert(ok && word == 0);
    }
}
"#,
    );

    cmd.args(["test", "--match-test", "check.*ReadOnlyExpansion"]).assert_success();

    cmd.forge_fuse();
    let stdout = assert_symbolic_witness(cmd.args(symbolic_test(
        "^(checkSymbolicMstore|checkSymbolicMstore8|check.*ReadOnlyExpansion|checkOutOfBoundsOffsetForcedZeroSizeReverts|checkOutOfBoundsClearsReturnData|checkTopLevelOutOfBoundsOffset|checkSymbolicReturnOffset|checkSymbolicRevertOffset|checkCalldataloadFarPastEndIsZero|checkCodecopyFarPastEndIsZero|checkMstore8StoresLowByte)\\(",
    )))
    .failure()
    .stdout_eq(
        str![[r#"
...
Ran 1 test for test/SymbolicMstoreUnconstrained.t.sol:SymbolicMstoreUnconstrained
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkSymbolicMstore(uint16,uint256) ([METRICS])
Suite result: FAILED. 0 passed; 1 failed; 0 skipped; [ELAPSED]

Ran 1 test for test/SymbolicMstore8Unconstrained.t.sol:SymbolicMstore8Unconstrained
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkSymbolicMstore8(uint16,uint256) ([METRICS])
Suite result: FAILED. 0 passed; 1 failed; 0 skipped; [ELAPSED]

Ran 2 tests for test/SymbolicMsizeAfterRead.t.sol:SymbolicMsizeAfterRead
[PASS] checkReadOnlyExpansion() ([METRICS])
[PASS] checkSymbolicReadOnlyExpansion(uint16) ([METRICS])
Suite result: ok. 2 passed; 0 failed; 0 skipped; [ELAPSED]

Ran 3 tests for test/SymbolicReturndataCopyOobOffset.t.sol:SymbolicReturndataCopyOobOffset
[PASS] checkOutOfBoundsClearsReturnData(uint256) ([METRICS])
[PASS] checkOutOfBoundsOffsetForcedZeroSizeReverts(uint256) ([METRICS])
[FAIL: EvmError: OutOfOffset; counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkTopLevelOutOfBoundsOffset(uint8) ([METRICS])
Suite result: FAILED. 2 passed; 1 failed; 0 skipped; [ELAPSED]

Ran 2 tests for test/SymbolicReturnRevertOffset.t.sol:SymbolicReturnRevertOffset
[PASS] checkSymbolicReturnOffset(uint16,uint256) ([METRICS])
[PASS] checkSymbolicRevertOffset(uint16,uint256) ([METRICS])
Suite result: ok. 2 passed; 0 failed; 0 skipped; [ELAPSED]

Ran 3 tests for test/SymbolicByteLimits.t.sol:SymbolicByteLimits
[PASS] checkCalldataloadFarPastEndIsZero(uint256) ([METRICS])
[PASS] checkCodecopyFarPastEndIsZero() ([METRICS])
[PASS] checkMstore8StoresLowByte() ([METRICS])
Suite result: ok. 3 passed; 0 failed; 0 skipped; [ELAPSED]
...
"#]]
        .unordered(),
    )
    .get_output()
    .stdout_lossy();
    for reason in [
        "symbolic MSTORE offset",
        "symbolic MSTORE8 offset",
        "symbolic RETURN offset",
        "symbolic REVERT offset",
    ] {
        assert!(!stdout.contains(reason), "{stdout}");
    }
}

// A chain of hashes over the previous hash shares every earlier preimage. Naming and searching such
// expressions must stay linear in the chain length; before the fix, six rounds ran out of memory.
// Each link's overflow check stays solvable without SMT because hash congruence does not couple
// links through the shared seed.
#[forgetest_init]
fn symbolic_chained_keccak_stays_linear(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicKeccakChain.t.sol",
        r#"
contract SymbolicKeccakChain {
    uint256 public sink;

    function checkKeccakChain(uint256 seed) external {
        uint256 s = seed;
        for (uint256 i; i < 16; ++i) {
            s = uint256(keccak256(abi.encode(s))) + 1;
        }
        sink = s;
    }
}
"#,
    );

    cmd.args(symbolic_test("checkKeccakChain")).assert_success().stdout_eq(str![[r#"
...
[PASS] checkKeccakChain(uint256) (paths: 17, queries: [..], smt: 0, [..])
...
"#]]);
}

// Repeated squaring shares each round's word twice, so the word's tree doubles every round while
// its DAG stays linear. Collecting the solver variables of a constraint over it must visit each
// shared node once; walking it as a tree hung before the solver was ever asked. The verdict depends
// on the solver, so only finishing is asserted.
#[forgetest_init]
fn symbolic_squaring_chain_constraint_stays_linear(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicSquaringChain.t.sol",
        r#"
contract SymbolicSquaringChain {
    /// forge-config: default.symbolic.timeout = 1
    function checkSquaringChain(uint256 x, uint256 y) external pure {
        uint256 acc = x;
        unchecked {
            for (uint256 i; i < 40; ++i) {
                acc = (acc * acc) ^ y;
            }
        }
        uint256 h = uint256(keccak256(abi.encode(y)));
        if (((acc ^ h) & 1) == 0) {
            if ((h & 2) == 0) {
                assert(acc != 12345);
            }
        }
    }
}
"#,
    );

    cmd.args(symbolic_test("checkSquaringChain")).assert().stdout_eq(str![[r#"
...
[..] checkSquaringChain(uint256,uint256) [..]
...
"#]]);
}

// Each round uses the previous word twice, so the word gains a few nodes but doubles in size as a
// tree. Building, masking, shifting and comparing it must visit each node once; walking the tree
// took hours, mostly outside the solver, where no timeout applies.
#[forgetest_init]
fn symbolic_shared_operands_stay_linear(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicSharedOperands.t.sol",
        r#"
contract SymbolicSharedOperands {
    mapping(uint256 => uint256) values;

    function smear(uint256 a, uint256 b) internal pure returns (uint256 h) {
        for (uint256 i; i < 40; ++i) {
            h = (h | (a >> i)) | (h | (b << i));
        }
    }

    // Solady's branch-free `LibBit.or`.
    function or(bool x, bool y) internal pure returns (bool z) {
        assembly {
            z := or(iszero(iszero(x)), iszero(iszero(y)))
        }
    }

    function checkFlags(uint256[40] calldata values, uint256 cap) external pure {
        bool exceeded;
        for (uint256 i; i < 40; ++i) {
            exceeded = or(exceeded, values[i] > cap);
        }
        if (!exceeded) assert(values[39] <= cap);
    }

    function checkMappingKey(uint256 x, uint256 y, uint256 z) external {
        uint256 key = x;
        for (uint256 i; i < 40; ++i) {
            key |= key ^ y;
        }
        values[key] = 1;
        values[z] = 2;
        assert(values[key] != 0);
    }

    function checkMaskedOr(uint256 a, uint256 b) external pure {
        assert(smear(a, b) & 0xff <= 0xff);
    }

    function checkMax(uint256 x, uint256 y) external pure {
        uint256 max = x;
        for (uint256 i; i < 40; ++i) {
            assembly {
                max := xor(max, mul(xor(max, y), lt(max, y)))
            }
        }
        assert(max >= y);
    }

    function checkShiftedOr(uint256 a, uint256 b) external pure {
        assert(smear(a, b) >> 200 < 1 << 56);
    }

    function checkSlices(uint256 a) external pure {
        uint256 h;
        for (uint256 i; i < 40; ++i) {
            h = (h | (a & (1 << i))) | (h | (a & (1 << (i + 41))));
        }
        assert(h <= a);
    }

    function checkZeroOr(uint256 a, uint256 b) external pure {
        if (smear(a, b) == 0) assert(a == 0);
    }
}
"#,
    );

    assert_symbolic(cmd.args(symbolic_contract("SymbolicSharedOperands"))).success().stdout_eq(
        str![[r#"
...
Ran 7 tests for test/SymbolicSharedOperands.t.sol:SymbolicSharedOperands
[PASS] checkFlags(uint256[40],uint256) ([METRICS])
[PASS] checkMappingKey(uint256,uint256,uint256) ([METRICS])
[PASS] checkMaskedOr(uint256,uint256) ([METRICS])
[PASS] checkMax(uint256,uint256) ([METRICS])
[PASS] checkShiftedOr(uint256,uint256) ([METRICS])
[PASS] checkSlices(uint256) ([METRICS])
[PASS] checkZeroOr(uint256,uint256) ([METRICS])
Suite result: ok. 7 passed; 0 failed; 0 skipped; [ELAPSED]
...
"#]],
    );
}

// Decoding a returned `bytes` of symbolic length loads its memory pointer byte by byte. Once the
// solver normalizer applies `n <= 1`, those bytes collapse to `((p >> 8) << 8) | p`, which is `p`.
// Folding it lets reads resolve against writes at `p`; without the fold this check issues 35 SMT
// queries and spends minutes in the solver.
#[forgetest_init]
fn symbolic_memory_returned_bytes_decode_resolves_locally(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicReturnedBytes.t.sol",
        r#"
contract Returner {
    function ret(uint256 n) external pure returns (bytes memory b) {
        b = new bytes(n);
    }
}

contract SymbolicReturnedBytes {
    Returner r;

    function setUp() public {
        r = new Returner();
    }

    function checkReturnedBytes(uint8 n) public view {
        require(n <= 1);
        bytes memory b = r.ret(n);
        assert(b.length == n);
    }
}
"#,
    );

    let output = cmd
        .args(symbolic_contract_json("SymbolicReturnedBytes"))
        .assert_success()
        .get_output()
        .stdout
        .clone();
    let result = json_test_result(&output, "checkReturnedBytes(uint8)");
    assert_eq!(result["symbolic"]["status"], "pass");
    let smt_queries = result["symbolic"]["solver"]["stats"]["smt_queries"].as_u64().unwrap();
    assert!(smt_queries <= 26, "expected at most 26 SMT queries, got {smt_queries}");
}

// An array whose length depends on the input moves the free memory pointer, so copying it reads
// memory at a symbolic offset, whose byte expressions share subexpressions heavily. Each node
// computes its known bytes and bit width once, so the run finishes instead of walking the shared
// expressions exponentially.
#[forgetest_init]
fn symbolic_memory_symbolic_length_array_copy_finishes(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicLengthArrayCopy.t.sol",
        r#"
import "forge-std/Test.sol";

contract SymbolicLengthArrayCopy is Test {
    function checkArrayEq(uint8 n) public pure {
        vm.assume(n < 2);
        uint256[] memory actual = new uint256[](n);
        uint256[] memory expected = new uint256[](1);
        assertEq(actual, expected);
    }
}
"#,
    );

    assert_symbolic_witness(cmd.args(symbolic_contract("SymbolicLengthArrayCopy")))
    .failure()
    .stdout_eq(str![[r#"
...
[FAIL: assertion failed: [] != [0]; counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkArrayEq(uint8) ([METRICS])
...
"#]]);
}

// A read at a symbolic offset selects only among the positions that the offset can equal, such as
// every 32nd byte between the bounds of an array index. Selecting among all bytes overflows the
// stack for the large arrays, and the lookups and the structs take minutes or time out.
#[forgetest_init]
fn symbolic_memory_reads_select_matching_positions(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicMemoryRead.t.sol",
        r#"
contract SymbolicMemoryRead {
    struct Order {
        uint256 id;
        uint256 price;
        uint256 amount;
    }

    function checkLargeArray(uint256 i) public pure {
        uint256[] memory a = new uint256[](8192);
        a[4096] = 1;
        if (i < 8192) assert(a[i] != 2);
    }

    function checkLargeArrayElement(uint256 i) public pure {
        uint256[] memory a = new uint256[](8192);
        a[4096] = 1;
        if (i < 8192) assert(a[i] != 1);
    }

    function checkMemoryLookups(uint8[4][6] calldata indices, uint8[4] calldata start) public pure {
        uint256[4] memory values;
        for (uint256 i; i < 4; ++i) values[i] = start[i];
        for (uint256 round; round < 6; ++round) {
            uint256[4] memory next;
            for (uint256 i; i < 4; ++i) next[i] = values[indices[round][i] & 3];
            values = next;
        }
        assert(values[0] < 256);
    }

    function checkCalldataLookups(uint8[3][8] calldata next, uint256 row) public pure {
        uint256 first = next[row & 7][1];
        if (row & 7 == 5) assert(first == next[5][1]);
        for (uint256 i; i < 6; ++i) row = next[row & 7][1];
        assert(row < 256);
    }

    function checkStructs(uint256 i, uint256 price) public pure {
        Order[] memory orders = new Order[](4);
        for (uint256 n; n < 4; ++n) orders[n] = Order(n, n + 1, n + 2);
        if (i < 4) {
            assert(orders[i].id == i && orders[i].price == i + 1);
            orders[i].price = price;
            assert(orders[i].price == price && orders[i].amount == i + 2);
        }
    }

    // The last write stores a zero, which hides the words that earlier writes stored there.
    function checkSymbolicWrites(uint8[4] calldata order) public pure {
        uint256[4] memory ranks;
        for (uint256 i; i < 4; ++i) ranks[order[i] & 3] = 3 - i;
        for (uint256 i; i < 4; ++i) assert(ranks[order[i] & 3] <= 3 - i);
        if (order[2] & 3 == 1 && order[3] & 3 == 2) assert(ranks[1] == 1 && ranks[2] == 0);
        if (order[3] & 3 == order[0] & 3) assert(ranks[order[0] & 3] == 0);
    }

    // Both branches load at the same offset, each between its own bounds and next to nonzero words.
    function checkBounds(uint256 i, uint256 word) public pure {
        uint256[4] memory a = [1, word, ~word, 4];
        uint256 value;
        if (i < 2) value = a[i];
        else if (i < 4) value = a[i];
        else return;
        assert(value == (i == 0 ? 1 : i == 1 ? word : i == 2 ? ~word : 4));
    }

    // The last load reaches past all writes and expands memory.
    function checkUnaligned(uint256 i, uint256 word) public pure {
        if (i < 1 || i > 2) return;
        uint256 aligned;
        uint256 unaligned;
        uint256 size;
        assembly {
            mstore(0x80, not(0))
            mstore(0xa0, word)
            mstore(0xc0, not(word))
            mstore(0xe0, not(0))
            let offset := add(0x80, shl(5, i))
            aligned := mload(and(add(offset, 31), not(31)))
            unaligned := mload(add(offset, 4))
            pop(mload(add(offset, 0x44)))
            size := msize()
        }
        uint256 expected = i == 1 ? word : ~word;
        assert(aligned == expected);
        assert(unaligned == (expected << 32 | (i == 1 ? ~word : type(uint256).max) >> 224));
        assert(size == 0x100 + 32 * i);
    }
}
"#,
    );

    cmd.args(symbolic_contract("SymbolicMemoryRead")).assert_failure().stdout_eq(str![[r#"
...
[PASS] checkBounds(uint256,uint256) ([..])
[PASS] checkCalldataLookups(uint8[3][8],uint256) ([..] smt: 0, [..])
[PASS] checkLargeArray(uint256) ([..])
[FAIL: panic: assertion failed (0x01); counterexample: [..] args=[4096]] checkLargeArrayElement(uint256) ([..])
[PASS] checkMemoryLookups(uint8[4][6],uint8[4]) ([..] smt: 0, [..])
[PASS] checkStructs(uint256,uint256) ([..])
[PASS] checkSymbolicWrites(uint8[4]) ([..] smt: 0, [..])
[PASS] checkUnaligned(uint256,uint256) ([..])
...
"#]]);
}

// Each copy from a symbolic offset selects among bytes that the copy before it selected, so the
// selections share their arms. Checking which of them an outer selection decides must visit each
// once; walking them as a tree took hours, outside the solver, where no timeout applies.
#[forgetest_init]
fn symbolic_nested_copies_stay_linear(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicNestedCopies.t.sol",
        r#"
contract SymbolicNestedCopies {
    // Copies a word `count` times, each time from up to 7 bytes behind the previous copy.
    function firstByte(uint8[12] memory offsets, uint256 count) internal pure returns (uint256 value) {
        for (uint256 i; i < count; ++i) {
            require(offsets[i] < 8);
        }
        assembly {
            let from := mload(0x40)
            mstore(0x40, add(from, 0x400))
            mstore(from, 0x000102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f)
            mstore(add(from, 32), 0x202122232425262728292a2b2c2d2e2f303132333435363738393a3b3c3d3e3f)
            for { let i := 0 } lt(i, count) { i := add(i, 1) } {
                let to := add(from, 64)
                mcopy(to, add(from, mload(add(offsets, mul(32, i)))), 32)
                from := to
            }
            value := byte(0, mload(from))
        }
    }

    function checkFirstByte(uint8[12] memory offsets) public pure {
        assert(firstByte(offsets, 12) < 64);
    }

    function checkFirstByteIsNotNine(uint8[12] memory offsets) public pure {
        assert(firstByte(offsets, 3) != 9);
    }
}
"#,
    );

    assert_symbolic_witness(cmd.args(symbolic_contract("SymbolicNestedCopies")))
        .failure()
        .stdout_eq(str![[r#"
...
Ran 2 tests for test/SymbolicNestedCopies.t.sol:SymbolicNestedCopies
[PASS] checkFirstByte(uint8[12]) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkFirstByteIsNotNine(uint8[12]) ([METRICS])
Suite result: FAILED. 1 passed; 1 failed; 0 skipped; [ELAPSED]
...
"#]]);
}

// An element of a memory array is one word. Put together from 32 selected bytes, symbolic elements
// are too large for the integer encoding, without which the solver does not decide an index such as
// `i % 3`.
#[forgetest_init]
fn symbolic_memory_array_elements_are_selected_as_words(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicMemoryArray.t.sol",
        r#"
import {Test} from "forge-std/Test.sol";

contract SymbolicMemoryArray is Test {
    function checkActor(uint256 i) public pure {
        address[3] memory actors = [address(0x1001), address(0x1002), address(0x1003)];
        assert(actors[i % 3] != address(0));
    }

    function checkBoundIndex(uint256 i) public pure {
        address[3] memory actors = [address(0x1001), address(0x1002), address(0x1003)];
        assert(actors[bound(i, 0, 2)] != address(0));
    }

    function checkSymbolicElements(uint256 i, address x, address y, address z) public pure {
        address[] memory actors = new address[](3);
        (actors[0], actors[1], actors[2]) = (x, y, z);
        address actor = actors[i % actors.length];
        assert(actor == x || actor == y || actor == z);
    }

    // `i % 3 == 1`.
    function checkSecondActorIsUnused(uint256 i) public pure {
        address[3] memory actors = [address(0x1001), address(0x1002), address(0x1003)];
        assert(actors[i % 3] != address(0x1002));
    }
}
"#,
    );

    assert_symbolic_witness(cmd.args(symbolic_contract("SymbolicMemoryArray")))
        .failure()
        .stdout_eq(str![[r#"
...
Ran 4 tests for test/SymbolicMemoryArray.t.sol:SymbolicMemoryArray
[PASS] checkActor(uint256) ([METRICS])
[PASS] checkBoundIndex(uint256) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkSecondActorIsUnused(uint256) ([METRICS])
[PASS] checkSymbolicElements(uint256,address,address,address) ([METRICS])
Suite result: FAILED. 3 passed; 1 failed; 0 skipped; [ELAPSED]
...
"#]]);
}

// The path conditions bound a size or an offset without queries, also where the bound is that of a
// difference, or is only one of several checks that assembly joins with `or`. The query limits are
// far below the 13 queries that the search for one bound takes.
#[forgetest_init]
fn symbolic_bounds_sizes_from_path_conditions(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicPathBounds.t.sol",
        r#"
contract SymbolicPathBounds {
    /// forge-config: default.symbolic.max_solver_queries = 2
    function checkDifference(uint256 y) public pure {
        if (y > 3) return;
        assembly { mstore(sub(0x4c8, y), 0) }
        assert(new bytes(1).length == 1);
    }

    /// forge-config: default.symbolic.max_solver_queries = 2
    function checkOrderedDifference(uint256 a, uint256 b) public pure {
        if (a > b || b > 63) return;
        assembly { mstore(add(0x4c0, sub(b, a)), 0) }
        assert(new bytes(1).length == 1);
    }

    /// forge-config: default.symbolic.max_solver_queries = 5
    function checkJoinedUpperBound(uint256 a, uint256 b, uint256 size) public pure {
        assembly {
            if iszero(or(xor(a, b), gt(size, 20))) { pop(keccak256(0, size)) }
        }
    }

    /// forge-config: default.symbolic.max_solver_queries = 5
    function checkJoinedDifference(uint256 a, uint256 b, uint256 word) public pure {
        assembly {
            let size := shr(240, word)
            if iszero(or(xor(a, b), or(iszero(size), gt(size, 20)))) {
                pop(keccak256(0, sub(size, 1)))
            }
        }
    }

    /// forge-config: default.symbolic.max_solver_queries = 5
    function checkSumBound(uint256 word) public pure {
        assembly {
            let size := shr(240, word)
            if iszero(gt(add(size, 0x42), 67)) { pop(keccak256(0, size)) }
        }
    }

    /// forge-config: default.symbolic.default_bytes_lengths = [2]
    /// forge-config: default.symbolic.max_solver_queries = 8
    function checkSlice(bytes calldata data, uint256 from, uint256 to, uint256 value) public view {
        if (from > to || to > data.length) return;
        (bool ok, bytes memory part) = address(4).staticcall(data[from:to]);
        uint256[] memory next = new uint256[](2);
        next[0] = value;
        next[1] = part.length;
        assert(ok && next[0] == value && next[1] == to - from);
    }

    /// forge-config: default.symbolic.default_bytes_lengths = [2]
    function checkSliceIsShort(bytes calldata data, uint256 from, uint256 to) public view {
        if (from > to || to > data.length) return;
        (, bytes memory part) = address(4).staticcall(data[from:to]);
        assert(part.length != 2);
    }

    // `size - 2` wraps where the size is one.
    function checkWrappedDifference(uint256 a, uint256 b, uint256 word) public pure {
        assembly {
            let size := shr(240, word)
            if iszero(or(xor(a, b), or(iszero(size), gt(size, 20)))) {
                pop(keccak256(0, sub(size, 2)))
            }
        }
        assert(a != b || word >> 240 != 1);
    }

    // The sum wraps, so it does not bound the size.
    function checkWrappedSum(uint256 size) public pure {
        assembly {
            if iszero(gt(add(size, 0x42), 67)) { pop(keccak256(0, size)) }
        }
    }
}
"#,
    );

    assert_symbolic_witness(cmd.args(symbolic_contract("SymbolicPathBounds")))
        .failure()
        .stdout_eq(str![[r#"
...
Ran 9 tests for test/SymbolicPathBounds.t.sol:SymbolicPathBounds
[PASS] checkDifference(uint256) ([METRICS])
[PASS] checkJoinedDifference(uint256,uint256,uint256) ([METRICS])
[PASS] checkJoinedUpperBound(uint256,uint256,uint256) ([METRICS])
[PASS] checkOrderedDifference(uint256,uint256) ([METRICS])
[PASS] checkSlice(bytes,uint256,uint256,uint256) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkSliceIsShort(bytes,uint256,uint256) ([METRICS])
[PASS] checkSumBound(uint256) ([METRICS])
[FAIL: EvmError: InvalidOperandOOG; counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkWrappedDifference(uint256,uint256,uint256) ([METRICS])
[FAIL: EvmError: InvalidOperandOOG; counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkWrappedSum(uint256) ([METRICS])
Suite result: FAILED. 6 passed; 3 failed; 0 skipped; [ELAPSED]
...
"#]]);
}

// Copies to and from a symbolic offset consider only the positions that the path allows. After an
// allocation of symbolic size every new object is at a symbolic offset. When such a copy may have
// changed the free memory pointer or a length before it, `checkConcat` takes minutes.
#[forgetest_init]
fn symbolic_memory_copies_select_matching_positions(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicMemoryCopy.t.sol",
        r#"
contract SymbolicMemoryCopy {
    function checkEncode(uint256 n, uint256 x) public pure {
        if (n > 64) return;
        bytes memory filler = new bytes(n);
        assert(keccak256(abi.encode(x, n)) == keccak256(abi.encode(x, filler.length)));
        (uint256 a, uint256 b) = abi.decode(abi.encode(x, ~x), (uint256, uint256));
        assert(a == x && b == ~x);
    }

    function checkReturnData(bytes calldata data, uint256 n) public view {
        if (n > data.length) return;
        for (uint256 i; i < 3; ++i) {
            (bool ok, bytes memory output) = address(4).staticcall(data[:n]);
            assert(ok && output.length == n);
        }
    }

    function checkConcat(uint256 n, uint256 x) public pure {
        if (n > 64) return;
        for (uint256 i; i < 4; ++i) {
            bytes memory joined = bytes.concat(new bytes(n), bytes32(x));
            assert(joined.length == n + 32);
        }
    }

    // Each kind of copy may or may not reach the byte at 0xa0.
    function checkOverlap(uint256 at, uint256 size, uint256 kind) public view {
        if (at > 33 || size > 33) return;
        bytes memory source = new bytes(33);
        uint256 actual;
        assembly {
            switch kind
            case 0 { calldatacopy(add(source, 0x20), 4, 33) }
            case 1 { codecopy(add(source, 0x20), 0, 33) }
            default { mcopy(add(source, 0x20), 0x40, 33) }
            mstore(0xe0, not(0))
            mstore(0x100, not(0))
            let to := add(0xe0, at)
            switch kind
            case 0 { calldatacopy(to, 4, size) }
            case 1 { codecopy(to, 0, size) }
            case 2 { mcopy(to, 0x40, size) }
            default { pop(staticcall(gas(), 4, 0x40, size, to, size)) }
            actual := byte(0, mload(0x100))
        }
        bool copied = at <= 32 && 32 - at < size;
        assert(actual == (copied ? uint8(source[32 - at]) : 0xff));
    }

    // An empty copy to the end of the address space does not bring back the word at zero.
    function checkEmptyCopy(uint256 to, uint256 size, uint256 cleared, uint256 at) public pure {
        if (size > 33 || cleared > 32 || at > 0x100) return;
        uint256 word;
        assembly {
            mstore(0, not(0))
            if or(iszero(size), lt(to, 0x100)) { calldatacopy(or(to, 0x80), 4, size) }
            calldatacopy(0, calldatasize(), cleared)
            word := mload(at)
        }
        if (size == 0 && cleared == 32 && at == 0) assert(word == 0);
    }

    function checkOverlapFails(uint256 at, uint256 size) public pure {
        if (at > 32 || size > 1) return;
        uint256 word;
        assembly {
            mstore(0xa0, not(0))
            calldatacopy(add(0x80, at), 4, size)
            word := mload(0xa0)
        }
        assert(word == type(uint256).max);
    }
}
"#,
    );

    cmd.args(symbolic_contract("SymbolicMemoryCopy")).assert_failure().stdout_eq(str![[r#"
...
[PASS] checkConcat(uint256,uint256) ([..])
[PASS] checkEmptyCopy(uint256,uint256,uint256,uint256) ([..])
[PASS] checkEncode(uint256,uint256) ([..] smt: 0, [..])
[PASS] checkOverlap(uint256,uint256,uint256) ([..])
[FAIL: panic: assertion failed (0x01); counterexample: [..] args=[32, 1]] checkOverlapFails(uint256,uint256) ([..])
[PASS] checkReturnData(bytes,uint256) ([..] smt: 0, [..])
...
"#]]);
}

// Past-end `CALLDATACOPY(dest, offset, symbolic_size)` where `offset >= calldatasize()` only
// writes zeros, as `solc --via-ir` emits to zero-initialize `new T[](count)`, so `symbolic_size`
// is not capped by `max_calldata_bytes`, dirty memory in `[dest, dest + size)` is cleared, bytes
// outside `[dest, dest + size)` are preserved, and `memory_limit` is still enforced.
#[forgetest_init]
fn symbolic_past_end_calldatacopy_zero_fills_beyond_calldata_limit(prj: _, cmd: _) {
    prj.update_config(|config| {
        config.via_ir = true;
        config.memory_limit = 65_536;
    });
    prj.add_test(
        "SymbolicPastEndCalldataCopy.t.sol",
        r#"
contract SymbolicPastEndCalldataCopy {
    /// forge-config: default.symbolic.max_calldata_bytes = 128
    function checkCleanAllocationZeroInit(uint256 count, uint256 probe) public pure {
        require(count <= 1024);
        uint256[] memory page = new uint256[](count);
        assert(page.length == count);
        if (probe < count) {
            uint256 value;
            assembly {
                value := mload(add(add(page, 0x20), shl(5, probe)))
            }
            assert(value == 0);
        }
    }

    /// forge-config: default.symbolic.max_calldata_bytes = 256
    function checkDirtyMemoryZeroedAndNeighborsPreserved(
        uint256 words,
        uint8 extraOffset,
        uint16 symWriteOffset,
        uint16 symReadOffset
    ) public pure {
        require(words >= 1 && words <= 1024);
        require(symWriteOffset >= 0x80 && symWriteOffset <= 0x200);
        require(symReadOffset <= 0x400);

        uint256 beforeWord;
        uint256 firstWord;
        uint256 secondWord;
        uint256 dynamicWord;
        uint256 srcOffset = msg.data.length + uint256(extraOffset);
        assembly {
            mstore(symWriteOffset, 0xcccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc)
            mstore(0x80, 0x1111111111111111111111111111111111111111111111111111111111111111)
            mstore(0xa0, 0x2222222222222222222222222222222222222222222222222222222222222222)
            mstore(0xc0, 0x3333333333333333333333333333333333333333333333333333333333333333)

            calldatacopy(0xa0, srcOffset, shl(5, words))

            beforeWord := mload(0x80)
            firstWord := mload(0xa0)
            secondWord := mload(0xc0)
            dynamicWord := mload(symReadOffset)
        }

        assert(beforeWord == 0x1111111111111111111111111111111111111111111111111111111111111111);
        assert(firstWord == 0);
        if (words == 1) {
            assert(secondWord == 0x3333333333333333333333333333333333333333333333333333333333333333);
        } else {
            assert(secondWord == 0);
        }
        if (symReadOffset >= 0xa0 && uint256(symReadOffset) + 32 <= 0xa0 + words * 32) {
            assert(dynamicWord == 0);
        }
    }

    /// forge-config: default.symbolic.max_calldata_bytes = 128
    function checkBranchedPastEndOffsetZeroFills(uint16 offset, uint256 words) public pure {
        require(words >= 1 && words <= 1024);
        if (offset >= msg.data.length) {
            uint256 word;
            assembly {
                mstore(0xa0, 0xdeadbeef)
                calldatacopy(0xa0, offset, shl(5, words))
                word := mload(0xa0)
            }
            assert(word == 0);
        }
    }

    /// forge-config: default.symbolic.max_calldata_bytes = 256
    function checkSolverProvedPastEndCalldataCopy(
        uint16 a,
        uint16 b,
        uint256 words
    ) public pure {
        require(words >= 1 && words <= 1024);
        require(a >= 60 && b >= 60);
        uint256 srcOffset = uint256(a) + uint256(b);
        uint256 beforeWord;
        uint256 firstWord;
        uint256 secondWord;
        assembly {
            mstore(0x80, 0xaaaa)
            mstore(0xa0, 0xbbbb)
            mstore(0xc0, 0xcccc)
            calldatacopy(0xa0, srcOffset, shl(5, words))
            beforeWord := mload(0x80)
            firstWord := mload(0xa0)
            secondWord := mload(0xc0)
        }
        assert(beforeWord == 0xaaaa);
        assert(firstWord == 0);
        assert(secondWord == (words == 1 ? 0xcccc : 0));
    }

    /// forge-config: default.symbolic.max_calldata_bytes = 128
    function checkInBoundsCalldataCopyStillCapsSymbolicSize(uint256 words) public pure {
        require(words <= 1024);
        assembly {
            calldatacopy(0xa0, 0, shl(5, words))
        }
    }

    /// forge-config: default.symbolic.max_calldata_bytes = 128
    function checkPastEndCalldataCopyEnforcesMemoryLimit(uint256 words) public pure {
        require(words <= 4096);
        assembly {
            calldatacopy(0xa0, calldatasize(), shl(5, words))
        }
    }
}
"#,
    );

    assert_symbolic_witness(cmd.args(symbolic_test("checkCleanAllocationZeroInit|checkDirtyMemoryZeroedAndNeighborsPreserved|checkBranchedPastEndOffsetZeroFills|checkSolverProvedPastEndCalldataCopy")))
    .success()
    .stdout_eq(str![[r#"
...
Ran 4 tests for test/SymbolicPastEndCalldataCopy.t.sol:SymbolicPastEndCalldataCopy
[PASS] checkBranchedPastEndOffsetZeroFills(uint16,uint256) ([METRICS])
[PASS] checkCleanAllocationZeroInit(uint256,uint256) ([METRICS])
[PASS] checkDirtyMemoryZeroedAndNeighborsPreserved(uint256,uint8,uint16,uint16) ([METRICS])
[PASS] checkSolverProvedPastEndCalldataCopy(uint16,uint16,uint256) ([METRICS])
Suite result: ok. 4 passed; 0 failed; 0 skipped; [ELAPSED]
...
"#]]);

    cmd.forge_fuse();
    assert_symbolic_witness(cmd.args(symbolic_test("checkInBoundsCalldataCopyStillCapsSymbolicSize")))
    .failure()
    .stdout_eq(str![[r#"
...
Ran 1 test for test/SymbolicPastEndCalldataCopy.t.sol:SymbolicPastEndCalldataCopy
[FAIL: incomplete symbolic execution (Stuck): unsupported symbolic execution feature: symbolic CALLDATACOPY size] checkInBoundsCalldataCopyStillCapsSymbolicSize(uint256) ([METRICS])
Suite result: FAILED. 0 passed; 1 failed; 0 skipped; [ELAPSED]
...
"#]]);

    cmd.forge_fuse();
    assert_symbolic_witness(cmd.args(symbolic_test("checkPastEndCalldataCopyEnforcesMemoryLimit")))
    .failure()
    .stdout_eq(str![[r#"
...
Ran 1 test for test/SymbolicPastEndCalldataCopy.t.sol:SymbolicPastEndCalldataCopy
[FAIL: EvmError: MemoryLimitOOG; counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkPastEndCalldataCopyEnforcesMemoryLimit(uint256) ([METRICS])
Suite result: FAILED. 0 passed; 1 failed; 0 skipped; [ELAPSED]
...
"#]]);
}

// Legacy `solc` (without `--via-ir`) zero-initializes `new T[](count)` via
// `CODECOPY(dest, codesize(), count * 32)`. Verify past-end `CODECOPY` zero-fills clean and dirty
// memory beyond `max_calldata_bytes` (including solver-proved past-end offsets), keeps in-bounds
// symbolic-size `CODECOPY` bounded, and still enforces `memory_limit`.
#[forgetest_init]
fn symbolic_past_end_codecopy_zero_fills_beyond_calldata_limit(prj: _, cmd: _) {
    prj.update_config(|config| {
        config.via_ir = false;
        config.memory_limit = 65_536;
    });
    prj.add_test(
        "SymbolicPastEndCodeCopy.t.sol",
        r#"
contract SymbolicPastEndCodeCopy {
    /// forge-config: default.symbolic.max_calldata_bytes = 128
    function checkLegacyAllocationZeroInit(uint256 count, uint256 probe) public pure {
        require(count <= 1024);
        uint256[] memory page = new uint256[](count);
        assert(page.length == count);
        if (probe < count) {
            uint256 value;
            assembly {
                value := mload(add(add(page, 0x20), shl(5, probe)))
            }
            assert(value == 0);
        }
    }

    /// forge-config: default.symbolic.max_calldata_bytes = 256
    function checkSolverProvedPastEndCodeCopy(
        uint16 a,
        uint16 b,
        uint256 words
    ) public pure {
        require(words >= 1 && words <= 1024);
        uint256 cs;
        assembly {
            cs := codesize()
        }
        require(uint256(a) + 1 >= cs && b >= 1);
        uint256 srcOffset = uint256(a) + uint256(b);
        uint256 beforeWord;
        uint256 firstWord;
        uint256 secondWord;
        assembly {
            mstore(0x80, 0x1111)
            mstore(0xa0, 0x2222)
            mstore(0xc0, 0x3333)
            codecopy(0xa0, srcOffset, shl(5, words))
            beforeWord := mload(0x80)
            firstWord := mload(0xa0)
            secondWord := mload(0xc0)
        }
        assert(beforeWord == 0x1111);
        assert(firstWord == 0);
        assert(secondWord == (words == 1 ? 0x3333 : 0));
    }

    /// forge-config: default.symbolic.max_calldata_bytes = 128
    function checkInBoundsCodeCopyStillCapsSymbolicSize(uint256 words) public pure {
        require(words <= 1024);
        assembly {
            codecopy(0xa0, 0, shl(5, words))
        }
    }

    /// forge-config: default.symbolic.max_calldata_bytes = 128
    function checkPastEndCodeCopyEnforcesMemoryLimit(uint256 words) public pure {
        require(words <= 4096);
        assembly {
            codecopy(0xa0, codesize(), shl(5, words))
        }
    }
}
"#,
    );

    assert_symbolic_witness(cmd.args(symbolic_contract("SymbolicPastEndCodeCopy")))
        .failure()
        .stdout_eq(str![[r#"
...
Ran 4 tests for test/SymbolicPastEndCodeCopy.t.sol:SymbolicPastEndCodeCopy
[FAIL: incomplete symbolic execution (Stuck): unsupported symbolic execution feature: symbolic CODECOPY size] checkInBoundsCodeCopyStillCapsSymbolicSize(uint256) ([METRICS])
[PASS] checkLegacyAllocationZeroInit(uint256,uint256) ([METRICS])
[FAIL: EvmError: MemoryLimitOOG; counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkPastEndCodeCopyEnforcesMemoryLimit(uint256) ([METRICS])
[PASS] checkSolverProvedPastEndCodeCopy(uint16,uint16,uint256) ([METRICS])
Suite result: FAILED. 2 passed; 2 failed; 0 skipped; [ELAPSED]
...
"#]]);
}

// The offset of the outer read is a byte of `table`, which can only be zero or one once the first
// entry is ruled out. Each path fixes that offset and goes on.
#[forgetest_init]
fn symbolic_memory_reads_at_loaded_offset(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicLoadedOffset.t.sol",
        r#"
contract SymbolicLoadedOffset {
    function lookup(uint256 index) internal pure returns (uint256 value) {
        bytes memory table = hex"03010100";
        bytes memory values = hex"0a0b0c0d";
        assembly {
            let offset := byte(0, mload(add(add(table, 0x20), index)))
            value := byte(0, mload(add(add(values, 0x20), offset)))
        }
    }

    function checkNeverReadsUnlisted(uint256 index) public pure {
        if (index < 4) assert(lookup(index) != 0x0c);
    }

    function checkReadsListed(uint256 index) public pure {
        if (index < 4) assert(lookup(index) != 0x0b);
    }
}
"#,
    );

    assert_symbolic_witness(cmd.args(symbolic_contract("SymbolicLoadedOffset")))
        .failure()
        .stdout_eq(str![[r#"
...
[PASS] checkNeverReadsUnlisted(uint256) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkReadsListed(uint256) ([METRICS])
...
"#]]);
}
