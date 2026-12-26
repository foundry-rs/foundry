//! Tests for backtrace functionality

use foundry_test_utils::rpc::{next_etherscan_api_key, next_http_rpc_endpoint};

#[forgetest]
fn test_backtraces(prj: _, cmd: _) {
    prj.insert_ds_test();
    prj.insert_vm();
    prj.add_source("SimpleRevert.sol", include_str!("../fixtures/backtraces/SimpleRevert.sol"));
    prj.add_source("StaticCall.sol", include_str!("../fixtures/backtraces/StaticCall.sol"));
    prj.add_source("DelegateCall.sol", include_str!("../fixtures/backtraces/DelegateCall.sol"));
    prj.add_source("NestedCalls.sol", include_str!("../fixtures/backtraces/NestedCalls.sol"));

    prj.add_test("Backtrace.t.sol", include_str!("../fixtures/backtraces/Backtrace.t.sol"));

    let output = cmd.args(["test", "-vvvvv"]).assert_failure();

    output.stdout_eq(str![[r#"
[COMPILING_FILES] with [SOLC_VERSION]
[SOLC_VERSION] [ELAPSED]
Compiler run successful with warnings:
...
Ran 11 tests for test/Backtrace.t.sol:BacktraceTest
[FAIL: panic: assertion failed (0x01)] testAssertFail() ([GAS])
...
Backtrace:
  at SimpleRevert.doAssert
  at BacktraceTest.testAssertFail (test/Backtrace.t.sol:40:9)

[FAIL: CustomError(42, 0x7FA9385bE102ac3EAc297483Dd6233D62b3e1496)] testCustomError() ([GAS])
...
Backtrace:
  at SimpleRevert.doCustomError (src/SimpleRevert.sol:21:16)
  at BacktraceTest.testCustomError (test/Backtrace.t.sol:45:9)

[FAIL: Delegate compute failed] testDelegateCallRequire() ([GAS])
...
Backtrace:
  at DelegateTarget.compute (src/DelegateCall.sol:11:9)
  at DelegateCaller.delegateCompute (src/DelegateCall.sol:32:9)
  at BacktraceTest.testDelegateCallRequire (test/Backtrace.t.sol:82:9)

[FAIL: Delegate call failed] testDelegateCallRevert() ([GAS])
...
Backtrace:
  at DelegateTarget.fail (src/DelegateCall.sol:7:9)
  at DelegateCaller.delegateFail (src/DelegateCall.sol:26:9)
  at BacktraceTest.testDelegateCallRevert (test/Backtrace.t.sol:77:9)

[FAIL: Failed at internal level 3] testInternalCallChain() ([GAS])
...
Backtrace:
  at BacktraceTest.testInternalCallChain (test/Backtrace.t.sol:72:9)

[FAIL: Failed at chain level 3] testInternalCallsSameSource() ([GAS])
...
Backtrace:
  at NestedCalls.callChain1 (src/NestedCalls.sol:25:9)
  at BacktraceTest.testInternalCallsSameSource (test/Backtrace.t.sol:55:9)

[FAIL: Maximum depth reached] testNestedCalls() ([GAS])
...
Backtrace:
  at NestedCalls.nestedCall (src/NestedCalls.sol:11:13)
  at NestedCalls.nestedCall (src/NestedCalls.sol:13:9)
  at NestedCalls.nestedCall (src/NestedCalls.sol:13:9)
  at NestedCalls.nestedCall (src/NestedCalls.sol:13:9)
  at NestedCalls.nestedCall (src/NestedCalls.sol:13:9)
  at BacktraceTest.testNestedCalls (test/Backtrace.t.sol:50:9)

[FAIL: Value must be greater than zero] testRequireFail() ([GAS])
...
Backtrace:
  at SimpleRevert.doRequire (src/SimpleRevert.sol:11:9)
  at BacktraceTest.testRequireFail (test/Backtrace.t.sol:35:9)

[FAIL: Simple revert message] testSimpleRevert() ([GAS])
...
Backtrace:
  at SimpleRevert.doRevert (src/SimpleRevert.sol:7:9)
  at BacktraceTest.testSimpleRevert (test/Backtrace.t.sol:30:9)

[FAIL: Static compute failed] testStaticCallRequire() ([GAS])
...
Backtrace:
  at StaticTarget.compute (src/StaticCall.sol:11:9)
  at StaticCaller.staticCompute (src/StaticCall.sol:30:9)
  at BacktraceTest.testStaticCallRequire (test/Backtrace.t.sol:92:9)

[FAIL: Static call reverted] testStaticCallRevert() ([GAS])
...
Backtrace:
  at StaticTarget.viewFail (src/StaticCall.sol:7:9)
  at StaticCaller.staticCallFail (src/StaticCall.sol:25:9)
  at BacktraceTest.testStaticCallRevert (test/Backtrace.t.sol:87:9)

Suite result: FAILED. 0 passed; 11 failed; 0 skipped; [ELAPSED]
...
"#]]);
}

#[forgetest]
fn test_backtrace_with_mixed_compilation(prj: _, cmd: _) {
    prj.insert_ds_test();
    prj.insert_vm();

    prj.add_source(
        "SimpleRevert.sol",
        r#"
// SPDX-License-Identifier: MIT
pragma solidity ^0.8.0;

contract SimpleRevert {
    function doRevert(string memory reason) public pure {
        revert(reason);
    }
}
"#,
    );

    // Add another source file that won't be modified
    prj.add_source(
        "HelperContract.sol",
        r#"
// SPDX-License-Identifier: MIT
pragma solidity ^0.8.0;

contract HelperContract {
    function getValue() public pure returns (uint256) {
        return 42;
    }
    
    function doRevert() public pure {
        revert("Helper revert");
    }
}
"#,
    );

    prj.add_test(
        "BacktraceTest.t.sol",
        r#"
// SPDX-License-Identifier: MIT
pragma solidity ^0.8.0;

import "../src/test.sol";
import "../src/SimpleRevert.sol";
import "../src/HelperContract.sol";

contract BacktraceTest is DSTest {
    SimpleRevert simpleRevert;
    HelperContract helper;
    
    function setUp() public {
        simpleRevert = new SimpleRevert();
        helper = new HelperContract();
    }
    
    function testSimpleRevert() public {
        simpleRevert.doRevert("Test failure");
    }
    
    function testHelperRevert() public {
        helper.doRevert();
    }
}
"#,
    );

    let output = cmd.args(["test", "-vvvvv"]).assert_failure();

    output.stdout_eq(str![[r#"
[COMPILING_FILES] with [SOLC_VERSION]
[SOLC_VERSION] [ELAPSED]
...
Ran 2 tests for test/BacktraceTest.t.sol:BacktraceTest
[FAIL: Helper revert] testHelperRevert() ([GAS])
...
Backtrace:
  at HelperContract.doRevert (src/HelperContract.sol:11:9)
  at BacktraceTest.testHelperRevert (test/BacktraceTest.t.sol:23:9)

[FAIL: Test failure] testSimpleRevert() ([GAS])
...
Backtrace:
  at SimpleRevert.doRevert (src/SimpleRevert.sol:7:9)
  at BacktraceTest.testSimpleRevert (test/BacktraceTest.t.sol:19:9)

Suite result: FAILED. 0 passed; 2 failed; 0 skipped; [ELAPSED]
...
"#]]);

    // Modify the source file - add a comment to change line numbers
    prj.add_source(
        "SimpleRevert.sol",
        r#"
// SPDX-License-Identifier: MIT
pragma solidity ^0.8.0;

contract SimpleRevert {
    function doRevert(string memory reason) public pure {
        // Added comment to shift line numbers
        revert(reason);
    }
}
"#,
    );

    // Modify the test file as well
    prj.add_test(
        "BacktraceTest.t.sol",
        r#"
// SPDX-License-Identifier: MIT
pragma solidity ^0.8.0;

import "../src/test.sol";
import "../src/SimpleRevert.sol";
import "../src/HelperContract.sol";

contract BacktraceTest is DSTest {
    SimpleRevert simpleRevert;
    HelperContract helper;
    
    function setUp() public {
        simpleRevert = new SimpleRevert();
        helper = new HelperContract();
    }

    function testSimpleRevert() public {
        // Added some comments
        // to change line numbers
        simpleRevert.doRevert("Test failure");
    }
    
    function testHelperRevert() public {
        helper.doRevert();
    }
}
"#,
    );

    // Second run - mixed compilation (SimpleRevert fresh, BacktraceTest fresh, HelperContract
    // cached)
    let output = cmd.forge_fuse().args(["test", "-vvvvv"]).assert_failure();

    output.stdout_eq(str![[r#"
[COMPILING_FILES] with [SOLC_VERSION]
[SOLC_VERSION] [ELAPSED]
...
Ran 2 tests for test/BacktraceTest.t.sol:BacktraceTest
[FAIL: Helper revert] testHelperRevert() ([GAS])
...
Backtrace:
  at HelperContract.doRevert (src/HelperContract.sol:11:9)
  at BacktraceTest.testHelperRevert (test/BacktraceTest.t.sol:25:9)

[FAIL: Test failure] testSimpleRevert() ([GAS])
...
Backtrace:
  at SimpleRevert.doRevert (src/SimpleRevert.sol:8:9)
  at BacktraceTest.testSimpleRevert (test/BacktraceTest.t.sol:21:9)

Suite result: FAILED. 0 passed; 2 failed; 0 skipped; [ELAPSED]
...
"#]]);
}

#[forgetest]
fn test_library_backtrace(prj: _, cmd: _) {
    prj.insert_ds_test();
    prj.insert_vm();

    // Add library source files
    prj.add_source(
        "libraries/InternalMathLib.sol",
        include_str!("../fixtures/backtraces/libraries/InternalMathLib.sol"),
    );
    prj.add_source(
        "libraries/ExternalMathLib.sol",
        include_str!("../fixtures/backtraces/libraries/ExternalMathLib.sol"),
    );
    prj.add_source(
        "LibraryConsumer.sol",
        include_str!("../fixtures/backtraces/LibraryConsumer.sol"),
    );

    // Add test file
    prj.add_test(
        "LibraryBacktrace.t.sol",
        include_str!("../fixtures/backtraces/LibraryBacktrace.t.sol"),
    );

    // Configure the linked library.
    let config = foundry_config::Config {
        libraries: vec!["src/libraries/ExternalMathLib.sol:ExternalMathLib:0x1234567890123456789012345678901234567890".to_string()],
        ..Default::default()
    };
    prj.write_config(config);

    let output =
        cmd.args(["test", "-vvv", "--ast", "--mc", "LibraryBacktraceTest"]).assert_failure();

    output.stdout_eq(str![[r#"
[COMPILING_FILES] with [SOLC_VERSION]
[SOLC_VERSION] [ELAPSED]
Compiler run successful[..]
...
Ran 9 tests for test/LibraryBacktrace.t.sol:LibraryBacktraceTest
[FAIL: DivisionByZero()] testExternalDivisionByZero() ([GAS])
...
Backtrace:
  at ExternalMathLib.div
  at LibraryConsumer.externalDivide
  at LibraryBacktraceTest.testExternalDivisionByZero

[FAIL: panic: arithmetic underflow or overflow (0x11)] testExternalOverflow() ([GAS])
...
Backtrace:
  at ExternalMathLib.mul
  at LibraryConsumer.externalMultiply
  at LibraryBacktraceTest.testExternalOverflow

[FAIL: ExternalMathLib: value must be positive] testExternalRequire() ([GAS])
...
Backtrace:
  at ExternalMathLib.requirePositive
  at LibraryConsumer.externalCheckPositive
  at LibraryBacktraceTest.testExternalRequire

[FAIL: Underflow()] testExternalUnderflow() ([GAS])
...
Backtrace:
  at ExternalMathLib.sub
  at LibraryConsumer.externalSubtract
  at LibraryBacktraceTest.testExternalUnderflow

[FAIL: DivisionByZero()] testInternalDivisionByZero() ([GAS])
...
Backtrace:
  at LibraryConsumer.internalDivide
  at LibraryBacktraceTest.testInternalDivisionByZero

[FAIL: panic: arithmetic underflow or overflow (0x11)] testInternalOverflow() ([GAS])
Traces:
...
Backtrace:
  at LibraryConsumer.internalMultiply
  at LibraryBacktraceTest.testInternalOverflow

[FAIL: InternalMathLib: value must be positive] testInternalRequire() ([GAS])
Traces:
...
Backtrace:
  at LibraryConsumer.internalCheckPositive
  at LibraryBacktraceTest.testInternalRequire

[FAIL: Underflow()] testInternalUnderflow() ([GAS])
Traces:
...
Backtrace:
  at LibraryConsumer.internalSubtract
  at LibraryBacktraceTest.testInternalUnderflow

[FAIL: DivisionByZero()] testMixedLibraryFailure() ([GAS])
Traces:
...
Backtrace:
  at ExternalMathLib.div
  at LibraryConsumer.mixedCalculation
  at LibraryBacktraceTest.testMixedLibraryFailure

Suite result: FAILED. 0 passed; 9 failed; 0 skipped; [ELAPSED]
...
"#]]);
}

#[forgetest]
fn test_multiple_libraries_same_file(prj: _, cmd: _) {
    prj.insert_ds_test();

    prj.add_source(
        "libraries/MultipleLibraries.sol",
        include_str!("../fixtures/backtraces/libraries/MultipleLibraries.sol"),
    );
    prj.add_source(
        "MultipleLibraryConsumer.sol",
        include_str!("../fixtures/backtraces/MultipleLibraryConsumer.sol"),
    );

    prj.add_test(
        "MultipleLibraryBacktrace.t.sol",
        include_str!("../fixtures/backtraces/MultipleLibraryBacktrace.t.sol"),
    );

    let output = cmd
        .args(["test", "-vvvvv", "--ast", "--mc", "MultipleLibraryBacktraceTest"])
        .assert_failure();

    output.stdout_eq(str![[r#"
[COMPILING_FILES] with [SOLC_VERSION]
[SOLC_VERSION] [ELAPSED]
Compiler run successful!

Ran 4 tests for test/MultipleLibraryBacktrace.t.sol:MultipleLibraryBacktraceTest
[FAIL: FirstLibError()] testAllLibrariesFirstFails() ([GAS])
...
Backtrace:
  at MultipleLibraryConsumer.useAllLibraries (src/libraries/MultipleLibraries.sol:10:20)
  at MultipleLibraryBacktraceTest.testAllLibrariesFirstFails (test/MultipleLibraryBacktrace.t.sol:31:9)

[FAIL: FirstLibError()] testFirstLibraryError() ([GAS])
Traces:
...
Backtrace:
  at MultipleLibraryConsumer.useFirstLib (src/libraries/MultipleLibraries.sol:10:20)
  at MultipleLibraryBacktraceTest.testFirstLibraryError (test/MultipleLibraryBacktrace.t.sol:16:9)

[FAIL: SecondLibError()] testSecondLibraryError() ([GAS])
Traces:
...
Backtrace:
  at MultipleLibraryConsumer.useSecondLib (src/libraries/MultipleLibraries.sol:26:20)
  at MultipleLibraryBacktraceTest.testSecondLibraryError (test/MultipleLibraryBacktrace.t.sol:21:9)

[FAIL: ThirdLibError()] testThirdLibraryError() ([GAS])
Traces:
...
Backtrace:
  at MultipleLibraryConsumer.useThirdLib (src/libraries/MultipleLibraries.sol:42:20)
  at MultipleLibraryBacktraceTest.testThirdLibraryError (test/MultipleLibraryBacktrace.t.sol:26:9)

Suite result: FAILED. 0 passed; 4 failed; 0 skipped; [ELAPSED]

...
"#]]);
}

#[forgetest]
fn test_fork_backtrace(prj: _, cmd: _) {
    prj.insert_ds_test();
    prj.insert_vm();

    let fork_url = next_http_rpc_endpoint();

    prj.add_source(
        "ForkedERC20Wrapper.sol",
        include_str!("../fixtures/backtraces/ForkedERC20Wrapper.sol"),
    );

    prj.add_test("ForkBacktrace.t.sol", include_str!("../fixtures/backtraces/ForkBacktrace.t.sol"));

    // Naming the forked contracts needs a live lookup, which
    // `flaky_fork_backtrace_with_etherscan_names` covers.
    let output = cmd
        .args([
            "test",
            "-vvvvv",
            "--fork-url",
            &fork_url,
            "--match-contract",
            "ForkBacktraceTest",
            "--disable-external-identification",
        ])
        .assert_failure();

    output.stdout_eq(str![[r#"
[COMPILING_FILES] with [SOLC_VERSION]
[SOLC_VERSION] [ELAPSED]
...
Ran 5 tests for test/ForkBacktrace.t.sol:ForkBacktraceTest
[FAIL: USDC transfer failed] testDirectOnChainRevert() (block: [..]) ([GAS])
...
Backtrace:
  at 0x43506849D7C04F9138D1A2050bbF3A0c054402dd.transfer
  at 0xA0b86991c6218b36c1d19D4a2e9Eb0cE3606eB48.transfer
  at ForkBacktraceTest.testDirectOnChainRevert (test/ForkBacktrace.t.sol:36:9)

[FAIL: ERC20: transfer amount exceeds balance] testNestedFailure() (block: [..]) ([GAS])
...
Backtrace:
  at 0x43506849D7C04F9138D1A2050bbF3A0c054402dd.transfer
  at 0xA0b86991c6218b36c1d19D4a2e9Eb0cE3606eB48.transfer
  at ForkedERC20Wrapper.nestedFailure (src/ForkedERC20Wrapper.sol:14:9)
  at ForkBacktraceTest.testNestedFailure (test/ForkBacktrace.t.sol:30:9)

[FAIL: Account has zero USDC balance] testRequireNonZeroBalance() (block: [..]) ([GAS])
...
Backtrace:
  at ForkedERC20Wrapper.requireNonZeroBalance (src/ForkedERC20Wrapper.sol:23:9)
  at ForkBacktraceTest.testRequireNonZeroBalance (test/ForkBacktrace.t.sol:26:9)

[FAIL: ERC20: transfer amount exceeds allowance] testTransferFromWithoutApproval() (block: [..]) ([GAS])
...
Backtrace:
  at 0x43506849D7C04F9138D1A2050bbF3A0c054402dd.transferFrom
  at 0xA0b86991c6218b36c1d19D4a2e9Eb0cE3606eB48.transferFrom
  at ForkedERC20Wrapper.transferFromWithoutApproval (src/ForkedERC20Wrapper.sol:18:9)
  at ForkBacktraceTest.testTransferFromWithoutApproval (test/ForkBacktrace.t.sol:22:9)

[FAIL: ERC20: transfer amount exceeds balance] testTransferWithoutBalance() (block: [..]) ([GAS])
...
Backtrace:
  at 0x43506849D7C04F9138D1A2050bbF3A0c054402dd.transfer
  at 0xA0b86991c6218b36c1d19D4a2e9Eb0cE3606eB48.transfer
  at ForkedERC20Wrapper.transferWithoutBalance (src/ForkedERC20Wrapper.sol:14:9)
  at ForkBacktraceTest.testTransferWithoutBalance (test/ForkBacktrace.t.sol:18:9)

Suite result: FAILED. 0 passed; 5 failed; 0 skipped; [ELAPSED]
...
"#]]);
}

// Resolving the forked contracts' names depends on a live Etherscan lookup, which is slow or
// rate limited often enough to fail PR CI, so this runs in the nightly flaky workflow.
#[forgetest]
fn flaky_fork_backtrace_with_etherscan_names(prj: _, cmd: _) {
    prj.insert_ds_test();
    prj.insert_vm();

    let etherscan_api_key = next_etherscan_api_key();
    let fork_url = next_http_rpc_endpoint();

    prj.add_source(
        "ForkedERC20Wrapper.sol",
        include_str!("../fixtures/backtraces/ForkedERC20Wrapper.sol"),
    );

    prj.add_test("ForkBacktrace.t.sol", include_str!("../fixtures/backtraces/ForkBacktrace.t.sol"));

    cmd.args([
        "test",
        "--mt",
        "testTransferFromWithoutApproval",
        "-vvvvv",
        "--fork-url",
        &fork_url,
        "--etherscan-api-key",
        &etherscan_api_key,
    ])
    .assert_failure()
    .stdout_eq(str![[r#"
[COMPILING_FILES] with [SOLC_VERSION]
[SOLC_VERSION] [ELAPSED]
...
Ran 1 test for test/ForkBacktrace.t.sol:ForkBacktraceTest
[FAIL: ERC20: transfer amount exceeds allowance] testTransferFromWithoutApproval() (block: [..]) ([GAS])
...
Backtrace:
  at FiatTokenV2_2.transferFrom
  at FiatTokenProxy.fallback
  at ForkedERC20Wrapper.transferFromWithoutApproval (src/ForkedERC20Wrapper.sol:18:9)
  at ForkBacktraceTest.testTransferFromWithoutApproval (test/ForkBacktrace.t.sol:22:9)
...
"#]]);
}

#[forgetest]
fn test_backtrace_via_ir_disables_source_lines(prj: _, cmd: _) {
    prj.insert_ds_test();
    prj.insert_vm();
    prj.add_source("SimpleRevert.sol", include_str!("../fixtures/backtraces/SimpleRevert.sol"));
    prj.add_source("StaticCall.sol", include_str!("../fixtures/backtraces/StaticCall.sol"));
    prj.add_source("DelegateCall.sol", include_str!("../fixtures/backtraces/DelegateCall.sol"));
    prj.add_source("NestedCalls.sol", include_str!("../fixtures/backtraces/NestedCalls.sol"));

    prj.add_test("Backtrace.t.sol", include_str!("../fixtures/backtraces/Backtrace.t.sol"));

    prj.update_config(|c| c.via_ir = true);

    let output = cmd.args(["test", "-vvvvv"]).assert_failure();
    output.stdout_eq(str![[r#"
[COMPILING_FILES] with [SOLC_VERSION]
[SOLC_VERSION] [ELAPSED]
...
[FAIL: Static compute failed] testStaticCallRequire() ([GAS])
...
Backtrace:
  at StaticTarget.compute
  at StaticCaller.staticCompute
  at BacktraceTest.testStaticCallRequire
...
"#]]);
}

// Test that backtraces only appear at verbosity 5 (-vvvvv).
// Runs the same failing test at every verbosity level to assert correct output.
#[forgetest]
fn test_backtrace_verbosity_levels(prj: _, cmd: _) {
    prj.insert_ds_test();
    prj.insert_vm();

    prj.add_source(
        "SimpleRevert.sol",
        r#"
// SPDX-License-Identifier: MIT
pragma solidity ^0.8.0;

contract SimpleRevert {
    function doRevert() public pure {
        revert("Simple revert message");
    }
}
"#,
    );

    prj.add_test(
        "BacktraceVerbosity.t.sol",
        r#"
// SPDX-License-Identifier: MIT
pragma solidity ^0.8.0;

import "../src/test.sol";
import "../src/SimpleRevert.sol";

contract BacktraceVerbosityTest is DSTest {
    SimpleRevert simpleRevert;

    function setUp() public {
        simpleRevert = new SimpleRevert();
    }

    function testRevert() public {
        simpleRevert.doRevert();
    }
}
"#,
    );

    // -v (verbosity 1): no traces, no backtrace.
    cmd.args(["test", "--mc", "BacktraceVerbosityTest", "-v"]).assert_failure().stdout_eq(str![[
        r#"
[COMPILING_FILES] with [SOLC_VERSION]
[SOLC_VERSION] [ELAPSED]
...
Ran 1 test for test/BacktraceVerbosity.t.sol:BacktraceVerbosityTest
[FAIL: Simple revert message] testRevert() ([GAS])
Suite result: FAILED. 0 passed; 1 failed; 0 skipped; [ELAPSED]
...
"#
    ]]);

    // -vvv (verbosity 3): traces and backtrace WITHOUT source locations.
    cmd.forge_fuse()
        .args(["test", "--mc", "BacktraceVerbosityTest", "-vvv"])
        .assert_failure()
        .stdout_eq(str![[r#"
No files changed, compilation skipped

Ran 1 test for test/BacktraceVerbosity.t.sol:BacktraceVerbosityTest
[FAIL: Simple revert message] testRevert() ([GAS])
Traces:
  [..] BacktraceVerbosityTest::testRevert()
    ├─ [..] SimpleRevert::doRevert() [staticcall]
    │   └─ ← [Revert] Simple revert message
    └─ ← [Revert] Simple revert message

Backtrace:
  at SimpleRevert.doRevert
  at BacktraceVerbosityTest.testRevert

Suite result: FAILED. 0 passed; 1 failed; 0 skipped; [ELAPSED]
...
"#]]);

    // -vvvv (verbosity 4): traces with setup and backtrace WITHOUT source locations.
    cmd.forge_fuse()
        .args(["test", "--mc", "BacktraceVerbosityTest", "-vvvv"])
        .assert_failure()
        .stdout_eq(str![[r#"
No files changed, compilation skipped

Ran 1 test for test/BacktraceVerbosity.t.sol:BacktraceVerbosityTest
[FAIL: Simple revert message] testRevert() ([GAS])
Traces:
  [..] BacktraceVerbosityTest::setUp()
    ├─ [..] → new SimpleRevert@0x5615dEB798BB3E4dFa0139dFa1b3D433Cc23b72f
    │   └─ ← [Return] [..]
    └─ ← [Stop]

  [..] BacktraceVerbosityTest::testRevert()
    ├─ [..] SimpleRevert::doRevert() [staticcall]
    │   └─ ← [Revert] Simple revert message
    └─ ← [Revert] Simple revert message

Backtrace:
  at SimpleRevert.doRevert
  at BacktraceVerbosityTest.testRevert

Suite result: FAILED. 0 passed; 1 failed; 0 skipped; [ELAPSED]
...
"#]]);

    // -vvvvv (verbosity 5): traces with setup, storage changes, and backtrace WITH source
    // locations.
    cmd.forge_fuse()
        .args(["test", "--mc", "BacktraceVerbosityTest", "-vvvvv"])
        .assert_failure()
        .stdout_eq(str![[r#"
No files changed, compilation skipped

Ran 1 test for test/BacktraceVerbosity.t.sol:BacktraceVerbosityTest
[FAIL: Simple revert message] testRevert() ([GAS])
Traces:
  [..] BacktraceVerbosityTest::setUp()
    ├─ [..] → new SimpleRevert@0x5615dEB798BB3E4dFa0139dFa1b3D433Cc23b72f
    │   └─ ← [Return] [..]
    └─ ← [Stop]

  [..] BacktraceVerbosityTest::testRevert()
    ├─ [..] SimpleRevert::doRevert() [staticcall]
    │   └─ ← [Revert] Simple revert message
    └─ ← [Revert] Simple revert message

Backtrace:
  at SimpleRevert.doRevert (src/SimpleRevert.sol:[..]:[..])
  at BacktraceVerbosityTest.testRevert (test/BacktraceVerbosity.t.sol:[..]:[..])

Suite result: FAILED. 0 passed; 1 failed; 0 skipped; [ELAPSED]
...
"#]]);
}

// Dynamic test linking compiles rewritten tests, so test-file locations must be mapped back to
// the files on disk.
#[forgetest]
fn test_backtrace_dynamic_test_linking(prj: _, cmd: _) {
    prj.add_source(
        "Vault.sol",
        r#"
// SPDX-License-Identifier: MIT
pragma solidity ^0.8.20;

contract Vault {
    error Locked(uint256 until);

    uint256 public total;

    constructor(uint256 initial) {
        total = initial;
    }

    function withdraw(uint256 until) external pure {
        revert Locked(until);
    }

    function share(uint256 parts) external view returns (uint256) {
        return total / parts;
    }
}
"#,
    );

    prj.add_test(
        "Vault.t.sol",
        r#"
// SPDX-License-Identifier: MIT
pragma solidity ^0.8.20;

import {Vault} from "../src/Vault.sol";

contract VaultTest {
    Vault vault;

    function setUp() public {
        vault = new Vault(1);
    }

    function test_CustomErrorUncaught() public {
        uint256 x = 1;
        x += 1;
        vault.withdraw(x);
    }

    function test_DivByZero() public view {
        uint256 parts = 0;
        vault.share(parts);
    }
}
"#,
    );

    let backtraces = r#"Backtrace:
  at Vault.withdraw (src/Vault.sol:15:16)
  at VaultTest.test_CustomErrorUncaught (test/Vault.t.sol:17:9)
...
Backtrace:
  at Vault.share
  at VaultTest.test_DivByZero (test/Vault.t.sol:22:9)
...
"#;
    cmd.args(["test", "-vvvvv"]).assert_failure().stdout_eq(format!("...\n{backtraces}"));

    // Cached builds keep the preprocessor edits.
    cmd.forge_fuse()
        .args(["test", "-vvvvv"])
        .assert_failure()
        .stdout_eq(format!("No files changed, compilation skipped\n...\n{backtraces}"));
}

// A frame that halts on an opcode `-vvvvv` does not record shows no source line, rather than the
// line of the last storage access it recorded.
#[forgetest]
fn test_backtrace_halt_on_unrecorded_opcode(prj: _, cmd: _) {
    prj.add_source(
        "Expander.sol",
        r#"
contract Expander {
    uint256 public x = 1;

    function expand() external view {
        uint256 v = x;
        assembly {
            mstore(0xffffffffff, v)
        }
    }

    function expandAfterTstore() external {
        assembly {
            tstore(0, 1)
            mstore(0xffffffffff, 1)
        }
    }
}
"#,
    );
    prj.add_test(
        "Expander.t.sol",
        r#"
import {Expander} from "../src/Expander.sol";

contract ExpanderTest {
    function test_Expand() public {
        Expander expander = new Expander();
        expander.expand();
    }

    function test_ExpandAfterTstore() public {
        Expander expander = new Expander();
        expander.expandAfterTstore();
    }
}
"#,
    );

    cmd.args(["test", "-vvvvv"]).assert_failure().stdout_eq(str![[r#"
...
Backtrace:
  at Expander.expand
  at ExpanderTest.test_Expand (test/Expander.t.sol:9:9)
...
Backtrace:
  at Expander.expandAfterTstore
  at ExpanderTest.test_ExpandAfterTstore (test/Expander.t.sol:14:9)
...
"#]]);
}
