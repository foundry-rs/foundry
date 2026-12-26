use super::*;
use anvil::{NodeConfig, spawn};
use foundry_compilers::artifacts::EvmVersion;

#[forgetest]
fn invariant_after_invariant(prj: _, cmd: _) {
    prj.insert_vm();
    prj.insert_ds_test();

    prj.add_test(
        "InvariantAfterInvariant.t.sol",
        r#"
import { DSTest as Test } from "src/test.sol";

struct FuzzSelector {
    address addr;
    bytes4[] selectors;
}

contract AfterInvariantHandler {
    uint256 public count;

    function inc() external {
        count += 1;
    }
}

contract InvariantAfterInvariantTest is Test {
    AfterInvariantHandler handler;

    function setUp() public {
        handler = new AfterInvariantHandler();
    }

    function targetSelectors() public returns (FuzzSelector[] memory) {
        FuzzSelector[] memory targets = new FuzzSelector[](1);
        bytes4[] memory selectors = new bytes4[](1);
        selectors[0] = handler.inc.selector;
        targets[0] = FuzzSelector(address(handler), selectors);
        return targets;
    }

    function afterInvariant() public {
        require(handler.count() < 10, "afterInvariant failure");
    }

    /// forge-config: default.invariant.runs = 1
    /// forge-config: default.invariant.depth = 11
    function invariant_after_invariant_failure() public view {
        require(handler.count() < 20, "invariant after invariant failure");
    }

    /// forge-config: default.invariant.runs = 1
    /// forge-config: default.invariant.depth = 11
    function invariant_failure() public view {
        require(handler.count() < 9, "invariant failure");
    }

    /// forge-config: default.invariant.runs = 1
    /// forge-config: default.invariant.depth = 5
    function invariant_success() public view {
        require(handler.count() < 11, "invariant should not fail");
    }
}
"#,
    );

    assert_invariant(cmd.args(["test"])).failure().stdout_eq(str![[r#"
...
Ran 3 tests for test/InvariantAfterInvariant.t.sol:InvariantAfterInvariantTest
[FAIL: afterInvariant failure]
	[SEQUENCE]
 invariant_after_invariant_failure() ([RUNS])

[STATS]

[FAIL: invariant failure]
	[SEQUENCE]
 invariant_failure() ([RUNS])

[STATS]

[PASS] invariant_success() ([RUNS])

[STATS]

Suite result: FAILED. 1 passed; 2 failed; 0 skipped; [ELAPSED]

Ran 1 test suite [ELAPSED]: 1 tests passed, 2 failed, 0 skipped (3 total tests)

Failing tests:
Encountered 2 failing tests in test/InvariantAfterInvariant.t.sol:InvariantAfterInvariantTest
[FAIL: afterInvariant failure]
	[SEQUENCE]
 invariant_after_invariant_failure() ([RUNS])
[FAIL: invariant failure]
	[SEQUENCE]
 invariant_failure() ([RUNS])

Encountered a total of 2 failing tests, 1 tests succeeded

Tip: Run `forge test --rerun` to retry only the 2 failed tests

[SEED] (use `--fuzz-seed` to reproduce)

"#]]);
}

// Tests that an `afterInvariant` counterexample holds only the calls the run executed, and that an
// empty one is still persisted for replay.
#[forgetest]
fn invariant_after_invariant_excludes_unexecuted_call(prj: _, cmd: _) {
    prj.update_config(|config| {
        config.invariant.runs = 1;
        config.invariant.depth = 3;
        config.invariant.shrink_run_limit = 0;
    });
    prj.add_test(
        "InvariantAfterInvariantCalls.t.sol",
        r#"
contract Counter {
    uint256 public count;

    function inc() external {
        count++;
    }
}

contract InvariantAfterInvariantCallsTest {
    Counter counter;

    function setUp() public {
        counter = new Counter();
    }

    function afterInvariant() public view {
        require(counter.count() % 3 != 0, "bad count");
    }

    function invariant_ok() public view {}
}
"#,
    );

    cmd.args(["test"]).assert_failure().stdout_eq(str![[r#"
...
[FAIL: bad count]
	[Sequence] (original: 3, shrunk: 3)
		sender=[..] addr=[test/InvariantAfterInvariantCalls.t.sol:Counter][..] calldata=inc() args=[]
		sender=[..] addr=[test/InvariantAfterInvariantCalls.t.sol:Counter][..] calldata=inc() args=[]
		sender=[..] addr=[test/InvariantAfterInvariantCalls.t.sol:Counter][..] calldata=inc() args=[]
 invariant_ok() (runs: 1, calls: 3, reverts: 0)
...
"#]]);

    std::fs::remove_dir_all(prj.root().join("cache/invariant")).unwrap();
    prj.update_config(|config| {
        config.invariant.runs = 2;
        config.invariant.depth = 0;
    });
    let empty_sequence = str![[r#"
...
[FAIL: bad count]
	[Sequence] (original: 0, shrunk: 0)
...
"#]];
    cmd.forge_fuse().args(["test"]).assert_failure().stdout_eq(empty_sequence.clone());
    cmd.forge_fuse()
        .args(["fuzz", "replay", "--mt", "invariant_ok"])
        .assert_failure()
        .stdout_eq(empty_sequence);
}

// Tests that an empty `afterInvariant` counterexample is persisted after the anchor already broke,
// including when the hook reverts with an error the campaign cannot decode.
#[forgetest]
fn invariant_after_invariant_empty_sequence_after_anchor_failure(prj: _, cmd: _) {
    prj.update_config(|config| {
        config.invariant.runs = 2;
        config.invariant.depth = 4;
    });
    prj.add_test(
        "InvariantAnchorThenHook.t.sol",
        r#"
contract Counter {
    uint256 public count;

    function inc() external {
        count++;
    }
}

contract Helper {
    error BadCount(uint256);

    function check() external pure {
        revert BadCount(7);
    }
}

contract InvariantAnchorThenHookTest {
    Counter counter;
    Helper helper;

    function setUp() public {
        counter = new Counter();
        helper = new Helper();
    }

    function targetContracts() public view returns (address[] memory targets) {
        targets = new address[](1);
        targets[0] = address(counter);
    }

    // Breaks in run 1, so the hook only runs in run 2.
    function invariant_a() public view {
        require(counter.count() == 0, "a broken");
    }

    function invariant_b() public view {}

    function afterInvariant() public view {
        helper.check();
    }
}
"#,
    );

    cmd.args(["test"]).assert_failure();
    cmd.forge_fuse().args(["fuzz", "replay", "--mt", "invariant_a"]).assert_failure().stdout_eq(
        str![[r#"
...
[FAIL: BadCount(7)]
	[Sequence] (original: 0, shrunk: 0)
...
"#]],
    );
}

#[forgetest_init]
fn invariant_assume(prj: _, cmd: _) {
    prj.update_config(|config| {
        config.invariant.runs = 1;
        config.invariant.depth = 10;
        // Should not treat vm.assume as revert.
        config.invariant.fail_on_revert = true;
    });

    prj.add_test(
        "InvariantAssume.t.sol",
        r#"
import "forge-std/Test.sol";

contract Handler is Test {
    uint256 public count;
    function doSomething(uint256 param) public {
        vm.assume(param == 0);
        count++;
    }
}

contract InvariantAssume is Test {
    Handler handler;

    function setUp() public {
        handler = new Handler();
    }

    function invariant_dummy() public {}
}
"#,
    );

    assert_invariant(cmd.args(["test"])).success().stdout_eq(str![[r#"
[COMPILING_FILES] with [SOLC_VERSION]
[SOLC_VERSION] [ELAPSED]
Compiler run successful!

Ran 1 test for test/InvariantAssume.t.sol:InvariantAssume
[PASS] invariant_dummy() ([RUNS])

[STATS]

Suite result: ok. 1 passed; 0 failed; 0 skipped; [ELAPSED]

Ran 1 test suite [ELAPSED]: 1 tests passed, 0 failed, 0 skipped (1 total tests)

"#]]);

    // Test that max_assume_rejects is respected.
    prj.update_config(|config| {
        config.invariant.max_assume_rejects = 1;
        // Zero is so common that ten calls can be accepted before a second one is rejected.
        config.invariant.depth = 1000;
    });

    assert_invariant(&mut cmd).failure().stdout_eq(str![[r#"
No files changed, compilation skipped

Ran 1 test for test/InvariantAssume.t.sol:InvariantAssume
[FAIL: `vm.assume` rejected too many inputs (1 allowed)] invariant_dummy() ([RUNS])

[STATS]

Suite result: FAILED. 0 passed; 1 failed; 0 skipped; [ELAPSED]

Ran 1 test suite [ELAPSED]: 0 tests passed, 1 failed, 0 skipped (1 total tests)

Failing tests:
Encountered 1 failing test in test/InvariantAssume.t.sol:InvariantAssume
[FAIL: `vm.assume` rejected too many inputs (1 allowed)] invariant_dummy() ([RUNS])

Encountered a total of 1 failing tests, 0 tests succeeded

Tip: Run `forge test --rerun` to retry only the 1 failed test

[SEED] (use `--fuzz-seed` to reproduce)

"#]]);
}

// https://github.com/foundry-rs/foundry/issues/5868
#[forgetest]
fn invariant_calldata_dictionary(prj: _, cmd: _) {
    prj.insert_utils();
    prj.update_config(|config| {
        config.fuzz.seed = Some(U256::ONE);
        config.invariant.runs = 1000;
        config.invariant.depth = 20;
    });

    prj.add_test(
        "InvariantCalldataDictionary.t.sol",
        r#"
import "./utils/Test.sol";

struct FuzzSelector {
    address addr;
    bytes4[] selectors;
}

contract Owned {
    address public owner;
    address private ownerCandidate;

    constructor() {
        owner = msg.sender;
    }

    modifier onlyOwner() {
        require(msg.sender == owner);
        _;
    }

    modifier onlyOwnerCandidate() {
        require(msg.sender == ownerCandidate);
        _;
    }

    function transferOwnership(address candidate) external onlyOwner {
        ownerCandidate = candidate;
    }

    function acceptOwnership() external onlyOwnerCandidate {
        owner = ownerCandidate;
    }
}

contract Handler is Test {
    Owned owned;

    constructor(Owned _owned) {
        owned = _owned;
    }

    function transferOwnership(address sender, address candidate) external {
        vm.assume(sender != address(0));
        vm.prank(sender);
        owned.transferOwnership(candidate);
    }

    function acceptOwnership(address sender) external {
        vm.assume(sender != address(0));
        vm.prank(sender);
        owned.acceptOwnership();
    }
}

contract InvariantCalldataDictionary is Test {
    address owner;
    Owned owned;
    Handler handler;
    address[] actors;

    function setUp() public {
        owner = address(this);
        owned = new Owned();
        handler = new Handler(owned);
        actors.push(owner);
        actors.push(address(777));
    }

    function targetSelectors() public returns (FuzzSelector[] memory) {
        FuzzSelector[] memory targets = new FuzzSelector[](1);
        bytes4[] memory selectors = new bytes4[](2);
        selectors[0] = handler.transferOwnership.selector;
        selectors[1] = handler.acceptOwnership.selector;
        targets[0] = FuzzSelector(address(handler), selectors);
        return targets;
    }

    function fixtureSender() external returns (address[] memory) {
        return actors;
    }

    function fixtureCandidate() external returns (address[] memory) {
        return actors;
    }

    function invariant_owner_never_changes() public {
        assertEq(owned.owner(), owner);
    }
}
"#,
    );

    assert_invariant(cmd.args(["test"])).failure().stdout_eq(str![[r#"
...
Ran 1 test for test/InvariantCalldataDictionary.t.sol:InvariantCalldataDictionary
[FAIL: assertion failed]
	[SEQUENCE]
 invariant_owner_never_changes() ([RUNS])

...

Suite result: FAILED. 0 passed; 1 failed; 0 skipped; [ELAPSED]

Ran 1 test suite [ELAPSED]: 0 tests passed, 1 failed, 0 skipped (1 total tests)

Failing tests:
Encountered 1 failing test in test/InvariantCalldataDictionary.t.sol:InvariantCalldataDictionary
[FAIL: assertion failed]
	[SEQUENCE]
 invariant_owner_never_changes() ([RUNS])

Encountered a total of 1 failing tests, 0 tests succeeded

Tip: Run `forge test --rerun` to retry only the 1 failed test

[SEED] (use `--fuzz-seed` to reproduce)

"#]]);
}

#[forgetest_init]
fn invariant_custom_error(prj: _, cmd: _) {
    prj.update_config(|config| {
        config.invariant.depth = 10;
        config.invariant.fail_on_revert = true;
    });

    prj.add_test(
        "InvariantCustomError.t.sol",
        r#"
import "forge-std/Test.sol";

contract ContractWithCustomError {
    error InvariantCustomError(uint256, string);

    function revertWithInvariantCustomError() external {
        revert InvariantCustomError(111, "custom");
    }
}

contract Handler is Test {
    ContractWithCustomError target;

    constructor() {
        target = new ContractWithCustomError();
    }

    function revertTarget() external {
        target.revertWithInvariantCustomError();
    }
}

contract InvariantCustomError is Test {
    Handler handler;

    function setUp() external {
        handler = new Handler();
    }

    function invariant_decode_error() public {}
}
"#,
    );

    assert_invariant(cmd.args(["test"])).failure().stdout_eq(str![[r#"
...
Ran 1 test for test/InvariantCustomError.t.sol:InvariantCustomError
[FAIL: InvariantCustomError(111, "custom")]
	[SEQUENCE]
 invariant_decode_error() ([RUNS])

[STATS]

Suite result: FAILED. 0 passed; 1 failed; 0 skipped; [ELAPSED]

Ran 1 test suite [ELAPSED]: 0 tests passed, 1 failed, 0 skipped (1 total tests)

Failing tests:
Encountered 1 failing test in test/InvariantCustomError.t.sol:InvariantCustomError
[FAIL: InvariantCustomError(111, "custom")]
	[SEQUENCE]
 invariant_decode_error() ([RUNS])

Encountered a total of 1 failing tests, 0 tests succeeded

Tip: Run `forge test --rerun` to retry only the 1 failed test

[SEED] (use `--fuzz-seed` to reproduce)

"#]]);
}

#[forgetest_init]
fn invariant_excluded_senders(prj: _, cmd: _) {
    prj.update_config(|config| {
        config.invariant.depth = 10;
        config.invariant.fail_on_revert = true;
    });

    prj.add_test(
        "InvariantExcludedSenders.t.sol",
        r#"
import "forge-std/Test.sol";

contract InvariantSenders {
    uint256 public count;
    function checkSender() external {
        require(msg.sender != 0x7109709ECfa91a80626fF3989D68f67F5b1DD12D, "sender cannot be cheatcode address");
        require(msg.sender != 0x000000000000000000636F6e736F6c652e6c6f67, "sender cannot be console address");
        require(msg.sender != 0x4e59b44847b379578588920cA78FbF26c0B4956C, "sender cannot be CREATE2 deployer");
        count++;
    }
}

contract InvariantExcludedSendersTest is Test {
    InvariantSenders target;

    function setUp() public {
        target = new InvariantSenders();
    }

    function invariant_check_sender() public view {}
}
"#,
    );

    assert_invariant(cmd.args(["test"])).success().stdout_eq(str![[r#"
[COMPILING_FILES] with [SOLC_VERSION]
[SOLC_VERSION] [ELAPSED]
Compiler run successful!

Ran 1 test for test/InvariantExcludedSenders.t.sol:InvariantExcludedSendersTest
[PASS] invariant_check_sender() ([RUNS])

[STATS]

Suite result: ok. 1 passed; 0 failed; 0 skipped; [ELAPSED]

Ran 1 test suite [ELAPSED]: 1 tests passed, 0 failed, 0 skipped (1 total tests)

"#]]);
}

#[forgetest_init]
fn invariant_fixtures(prj: _, cmd: _) {
    prj.update_config(|config| {
        config.invariant.runs = 1;
        config.invariant.depth = 100;
        config.fuzz.seed = Some(U256::ONE);
        // disable literals to test fixtures
        config.invariant.dictionary.max_fuzz_dictionary_literals = 0;
        config.fuzz.dictionary.max_fuzz_dictionary_literals = 0;
    });

    prj.add_test(
        "InvariantFixtures.t.sol",
        r#"
import "forge-std/Test.sol";

contract Target {
    bool ownerFound;
    bool amountFound;
    bool magicFound;
    bool keyFound;
    bool backupFound;
    bool extraStringFound;

    function fuzzWithFixtures(
        address owner_,
        uint256 _amount,
        int32 magic,
        bytes32 key,
        bytes memory backup,
        string memory extra
    ) external {
        if (owner_ == address(0x6B175474E89094C44Da98b954EedeAC495271d0F)) {
            ownerFound = true;
        }
        if (_amount == 1122334455) amountFound = true;
        if (magic == -777) magicFound = true;
        if (key == "abcd1234") keyFound = true;
        if (keccak256(backup) == keccak256("qwerty1234")) backupFound = true;
        if (keccak256(abi.encodePacked(extra)) == keccak256(abi.encodePacked("112233aabbccdd"))) {
            extraStringFound = true;
        }
    }

    function isCompromised() public view returns (bool) {
        return ownerFound && amountFound && magicFound && keyFound && backupFound && extraStringFound;
    }
}

/// Try to compromise target contract by finding all accepted values using fixtures.
contract InvariantFixtures is Test {
    Target target;
    address[] public fixture_owner_ = [address(0x6B175474E89094C44Da98b954EedeAC495271d0F)];
    uint256[] public fixture_amount = [1, 2, 1122334455];

    function setUp() public {
        target = new Target();
    }

    function fixtureMagic() external returns (int32[2] memory) {
        int32[2] memory magic;
        magic[0] = -777;
        magic[1] = 777;
        return magic;
    }

    function fixtureKey() external pure returns (bytes32[] memory) {
        bytes32[] memory keyFixture = new bytes32[](1);
        keyFixture[0] = "abcd1234";
        return keyFixture;
    }

    function fixtureBackup() external pure returns (bytes[] memory) {
        bytes[] memory backupFixture = new bytes[](1);
        backupFixture[0] = "qwerty1234";
        return backupFixture;
    }

    function fixtureExtra() external pure returns (string[] memory) {
        string[] memory extraFixture = new string[](1);
        extraFixture[0] = "112233aabbccdd";
        return extraFixture;
    }

    function invariant_target_not_compromised() public {
        assertEq(target.isCompromised(), false);
    }
}
"#,
    );

    assert_invariant(cmd.args(["test"])).failure().stdout_eq(str![[r#"
...
Ran 1 test for test/InvariantFixtures.t.sol:InvariantFixtures
[FAIL: assertion failed: true != false]
	[SEQUENCE]
 invariant_target_not_compromised() ([RUNS])

[STATS]

Suite result: FAILED. 0 passed; 1 failed; 0 skipped; [ELAPSED]

Ran 1 test suite [ELAPSED]: 0 tests passed, 1 failed, 0 skipped (1 total tests)

Failing tests:
Encountered 1 failing test in test/InvariantFixtures.t.sol:InvariantFixtures
[FAIL: assertion failed: true != false]
	[SEQUENCE]
 invariant_target_not_compromised() ([RUNS])

Encountered a total of 1 failing tests, 0 tests succeeded

Tip: Run `forge test --rerun` to retry only the 1 failed test

[SEED] (use `--fuzz-seed` to reproduce)

"#]]);
}

#[forgetest_init]
fn invariant_breaks_without_fixtures(prj: _, cmd: _) {
    prj.update_config(|config| {
        config.fuzz.seed = Some(U256::ONE);
        config.invariant.runs = 1;
        config.invariant.depth = 100;
    });

    prj.add_test(
        "InvariantLiterals.t.sol",
        r#"
import "forge-std/Test.sol";

contract Target {
    bool ownerFound;
    bool amountFound;
    bool magicFound;
    bool keyFound;
    bool backupFound;
    bool extraStringFound;

    function fuzzWithoutFixtures(
        address owner_,
        uint256 _amount,
        int32 magic,
        bytes32 key,
        bytes memory backup,
        string memory extra
    ) external {
        if (owner_ == address(0x6B175474E89094C44Da98b954EedeAC495271d0F)) {
            ownerFound = true;
        }
        if (_amount == 1122334455) amountFound = true;
        if (magic == -777) magicFound = true;
        if (key == "abcd1234") keyFound = true;
        if (keccak256(backup) == keccak256("qwerty1234")) backupFound = true;
        if (keccak256(abi.encodePacked(extra)) == keccak256(abi.encodePacked("112233aabbccdd"))) {
            extraStringFound = true;
        }
    }

    function isCompromised() public view returns (bool) {
        return ownerFound && amountFound && magicFound && keyFound && backupFound && extraStringFound;
    }
}

/// Try to compromise target contract by finding all accepted values without using fixtures.
contract InvariantLiterals is Test {
    Target target;

    function setUp() public {
        target = new Target();
    }

    function invariant_target_not_compromised() public {
        assertEq(target.isCompromised(), false);
    }
}
"#,
    );

    assert_invariant(cmd.args(["test"])).failure().stdout_eq(str![[r#"
...
Ran 1 test for test/InvariantLiterals.t.sol:InvariantLiterals
[FAIL: assertion failed: true != false]
	[SEQUENCE]
 invariant_target_not_compromised() ([RUNS])

[STATS]

Suite result: FAILED. 0 passed; 1 failed; 0 skipped; [ELAPSED]

Ran 1 test suite [ELAPSED]: 0 tests passed, 1 failed, 0 skipped (1 total tests)

Failing tests:
Encountered 1 failing test in test/InvariantLiterals.t.sol:InvariantLiterals
[FAIL: assertion failed: true != false]
	[SEQUENCE]
 invariant_target_not_compromised() ([RUNS])

Encountered a total of 1 failing tests, 0 tests succeeded

Tip: Run `forge test --rerun` to retry only the 1 failed test

[SEED] (use `--fuzz-seed` to reproduce)

"#]]);
}

#[forgetest]
fn invariant_handler_failure(prj: _, cmd: _) {
    prj.insert_utils();
    prj.update_config(|config| {
        config.invariant.fail_on_revert = true;
        config.invariant.runs = 1;
        config.invariant.depth = 10;
    });

    prj.add_test(
        "InvariantHandlerFailure.t.sol",
        r#"
import "./utils/Test.sol";

struct FuzzSelector {
    address addr;
    bytes4[] selectors;
}

contract Handler is Test {
    function doSomething() public {
        require(false, "failed on revert");
    }
}

contract InvariantHandlerFailure is Test {
    bytes4[] internal selectors;

    Handler handler;

    function targetSelectors() public returns (FuzzSelector[] memory) {
        FuzzSelector[] memory targets = new FuzzSelector[](1);
        bytes4[] memory selectors = new bytes4[](1);
        selectors[0] = handler.doSomething.selector;
        targets[0] = FuzzSelector(address(handler), selectors);
        return targets;
    }

    function setUp() public {
        handler = new Handler();
    }

    function statefulFuzz_BrokenInvariant() public {}
}
"#,
    );

    assert_invariant(cmd.args(["test"])).failure().stdout_eq(str![[r#"
...
Ran 1 test for test/InvariantHandlerFailure.t.sol:InvariantHandlerFailure
[FAIL: failed on revert]
	[SEQUENCE]
 statefulFuzz_BrokenInvariant() ([RUNS])

[STATS]

Suite result: FAILED. 0 passed; 1 failed; 0 skipped; [ELAPSED]

Ran 1 test suite [ELAPSED]: 0 tests passed, 1 failed, 0 skipped (1 total tests)

Failing tests:
Encountered 1 failing test in test/InvariantHandlerFailure.t.sol:InvariantHandlerFailure
[FAIL: failed on revert]
	[SEQUENCE]
 statefulFuzz_BrokenInvariant() ([RUNS])

Encountered a total of 1 failing tests, 0 tests succeeded

Tip: Run `forge test --rerun` to retry only the 1 failed test

[SEED] (use `--fuzz-seed` to reproduce)

"#]]);
}

// Here we test that the fuzz engine can include a contract created during the fuzz
// in its fuzz dictionary and eventually break the invariant.
// Specifically, can Judas, a created contract from Jesus, break Jesus contract
// by revealing his identity.
#[forgetest_init]
#[cfg_attr(windows, ignore = "for some reason there's different rng")]
fn invariant_inner_contract(prj: _, cmd: _) {
    prj.update_config(|config| {
        config.invariant.depth = 10;
    });

    prj.add_test(
        "InvariantInnerContract.t.sol",
        r#"
import "forge-std/Test.sol";

contract Jesus {
    address fren;
    bool public identity_revealed;

    function create_fren() public {
        fren = address(new Judas());
    }

    function kiss() public {
        require(msg.sender == fren);
        identity_revealed = true;
    }
}

contract Judas {
    Jesus jesus;

    constructor() {
        jesus = Jesus(msg.sender);
    }

    function betray() public {
        jesus.kiss();
    }
}

contract InvariantInnerContract is Test {
    Jesus jesus;

    function setUp() public {
        jesus = new Jesus();
    }

    function invariantHideJesus() public {
        require(jesus.identity_revealed() == false, "jesus betrayed");
    }
}
"#,
    );

    assert_invariant(cmd.args(["test"])).failure().stdout_eq(str![[r#"
...
Ran 1 test for test/InvariantInnerContract.t.sol:InvariantInnerContract
[FAIL: jesus betrayed]
	[SEQUENCE]
 invariantHideJesus() ([RUNS])

[STATS]

Suite result: FAILED. 0 passed; 1 failed; 0 skipped; [ELAPSED]

Ran 1 test suite [ELAPSED]: 0 tests passed, 1 failed, 0 skipped (1 total tests)

Failing tests:
Encountered 1 failing test in test/InvariantInnerContract.t.sol:InvariantInnerContract
[FAIL: jesus betrayed]
	[SEQUENCE]
 invariantHideJesus() ([RUNS])

Encountered a total of 1 failing tests, 0 tests succeeded

Tip: Run `forge test --rerun` to retry only the 1 failed test

[SEED] (use `--fuzz-seed` to reproduce)

"#]]);

    // `fuzz_seed` at 119 makes this sequence shrinkable from 4 to 2.
    prj.update_config(|config| {
        config.fuzz.seed = Some(U256::from(119u32));
        // Disable persisted failures for rerunning the test.
        config.invariant.failure_persist_dir = Some(
            config
                .invariant
                .failure_persist_dir
                .as_ref()
                .unwrap()
                .parent()
                .unwrap()
                .join("persistence2"),
        );
    });
    assert_invariant(&mut cmd).failure().stdout_eq(str![[r#"
No files changed, compilation skipped

Ran 1 test for test/InvariantInnerContract.t.sol:InvariantInnerContract
[FAIL: jesus betrayed]
	[SEQUENCE]
 invariantHideJesus() ([RUNS])
...
"#]]);
}

// https://github.com/foundry-rs/foundry/issues/7219
#[forgetest]
fn invariant_preserve_state(prj: _, cmd: _) {
    prj.insert_utils();
    prj.update_config(|config| {
        config.invariant.depth = 10;
        config.invariant.fail_on_revert = true;
    });

    prj.add_test(
        "InvariantPreserveState.t.sol",
        r#"
import "./utils/Test.sol";

struct FuzzSelector {
    address addr;
    bytes4[] selectors;
}

contract Handler is Test {
    function thisFunctionReverts() external {
        if (block.number < 10) {} else {
            revert();
        }
    }

    function advanceTime(uint256 blocks) external {
        blocks = blocks % 10;
        vm.roll(block.number + blocks);
        vm.warp(block.timestamp + blocks * 12);
    }
}

contract InvariantPreserveState is Test {
    Handler handler;

    function setUp() public {
        handler = new Handler();
    }

    function targetSelectors() public returns (FuzzSelector[] memory) {
        FuzzSelector[] memory targets = new FuzzSelector[](1);
        bytes4[] memory selectors = new bytes4[](2);
        selectors[0] = handler.thisFunctionReverts.selector;
        selectors[1] = handler.advanceTime.selector;
        targets[0] = FuzzSelector(address(handler), selectors);
        return targets;
    }

    function invariant_preserve_state() public {
        assertTrue(true);
    }
}
"#,
    );

    assert_invariant(cmd.args(["test"])).failure().stdout_eq(str![[r#"
...
Ran 1 test for test/InvariantPreserveState.t.sol:InvariantPreserveState
[FAIL: EvmError: Revert]
	[SEQUENCE]
 invariant_preserve_state() ([RUNS])

[STATS]

Suite result: FAILED. 0 passed; 1 failed; 0 skipped; [ELAPSED]

Ran 1 test suite [ELAPSED]: 0 tests passed, 1 failed, 0 skipped (1 total tests)

Failing tests:
Encountered 1 failing test in test/InvariantPreserveState.t.sol:InvariantPreserveState
[FAIL: EvmError: Revert]
	[SEQUENCE]
 invariant_preserve_state() ([RUNS])

Encountered a total of 1 failing tests, 0 tests succeeded

Tip: Run `forge test --rerun` to retry only the 1 failed test

[SEED] (use `--fuzz-seed` to reproduce)

"#]]);
}

// add code so contract is accounted as valid sender
// see https://github.com/foundry-rs/foundry/issues/4245
#[forgetest]
fn invariant_reentrancy(prj: _, cmd: _) {
    prj.insert_utils();
    prj.update_config(|config| {
        config.invariant.depth = 10;
        config.invariant.fail_on_revert = false;
        config.invariant.call_override = true;
    });

    prj.add_test(
        "InvariantReentrancy.t.sol",
        r#"
import "./utils/Test.sol";

contract Malicious {
    function world() public {
        payable(msg.sender).call("");
    }
}

contract Vulnerable {
    bool public open_door = false;
    bool public stolen = false;
    Malicious mal;

    constructor(address _mal) {
        mal = Malicious(_mal);
    }

    function hello() public {
        open_door = true;
        mal.world();
        open_door = false;
    }

    function backdoor() public {
        require(open_door, "");
        stolen = true;
    }
}

contract InvariantReentrancy is Test {
    Vulnerable vuln;
    Malicious mal;

    function setUp() public {
        mal = new Malicious();
        vuln = new Vulnerable(address(mal));
    }

    // do not include `mal` in identified contracts
    // see https://github.com/foundry-rs/foundry/issues/4245
    function targetContracts() public view returns (address[] memory) {
        address[] memory targets = new address[](1);
        targets[0] = address(vuln);
        return targets;
    }

    function invariantNotStolen() public {
        require(vuln.stolen() == false, "stolen");
    }
}
"#,
    );

    assert_invariant(cmd.args(["test"])).failure().stdout_eq(str![[r#"
...
Ran 1 test for test/InvariantReentrancy.t.sol:InvariantReentrancy
[FAIL: stolen]
	[SEQUENCE]
 invariantNotStolen() ([RUNS])

[STATS]

Suite result: FAILED. 0 passed; 1 failed; 0 skipped; [ELAPSED]

Ran 1 test suite [ELAPSED]: 0 tests passed, 1 failed, 0 skipped (1 total tests)

Failing tests:
Encountered 1 failing test in test/InvariantReentrancy.t.sol:InvariantReentrancy
[FAIL: stolen]
	[SEQUENCE]
 invariantNotStolen() ([RUNS])

Encountered a total of 1 failing tests, 0 tests succeeded

Tip: Run `forge test --rerun` to retry only the 1 failed test

[SEED] (use `--fuzz-seed` to reproduce)

"#]]);
}

// Tests that call_override detects the classic DAO-style reentrancy vulnerability
// in EtherStore where balances are updated AFTER the external call.
#[forgetest]
fn invariant_reentrancy_ether_store(prj: _, cmd: _) {
    prj.insert_utils();
    prj.update_config(|config| {
        config.invariant.depth = 15;
        config.invariant.fail_on_revert = false;
        config.invariant.call_override = true;
    });

    prj.add_test(
        "InvariantReentrancyEtherStore.t.sol",
        r#"
import "./utils/Test.sol";

struct FuzzSelector {
    address addr;
    bytes4[] selectors;
}

// Classic reentrancy-vulnerable contract
contract EtherStore {
    mapping(address => uint256) public balances;

    function deposit() public payable {
        balances[msg.sender] += msg.value;
    }

    function withdraw() public {
        uint256 bal = balances[msg.sender];
        require(bal > 0);
        // BUG: External call before state update
        (bool sent,) = msg.sender.call{value: bal}("");
        require(sent, "Failed to send Ether");
        balances[msg.sender] = 0;
    }
}

contract InvariantReentrancyEtherStore is Test {
    EtherStore store;
    address attacker;

    function setUp() public {
        store = new EtherStore();
        attacker = address(0x1337);

        vm.deal(address(this), 10 ether);
        store.deposit{value: 5 ether}();

        // Attacker gets 2 ether, deposits 1 ether, keeps 1 ether in wallet.
        // After withdrawing their deposit, attacker wallet balance cannot exceed 2 ether.
        vm.deal(attacker, 2 ether);
        vm.prank(attacker);
        store.deposit{value: 1 ether}();
    }

    function targetContracts() public view returns (address[] memory) {
        address[] memory targets = new address[](1);
        targets[0] = address(store);
        return targets;
    }

    function targetSenders() public view returns (address[] memory) {
        address[] memory senders = new address[](1);
        senders[0] = attacker;
        return senders;
    }

    function targetSelectors() public view returns (FuzzSelector[] memory) {
        bytes4[] memory selectors = new bytes4[](1);
        selectors[0] = EtherStore.withdraw.selector;
        FuzzSelector[] memory targets = new FuzzSelector[](1);
        targets[0] = FuzzSelector(address(store), selectors);
        return targets;
    }

    // Attacker should never have more than 2 ether (1 kept + 1 withdrawn)
    function invariantSolvency() public view {
        require(attacker.balance <= 2 ether, "reentrancy: attacker wallet > 2 ether");
    }
}
"#,
    );

    assert_invariant(cmd.args(["test"])).failure().stdout_eq(str![[r#"
[COMPILING_FILES] with [SOLC_VERSION]
[SOLC_VERSION] [ELAPSED]
...
Ran 1 test for test/InvariantReentrancyEtherStore.t.sol:InvariantReentrancyEtherStore
[FAIL: reentrancy: attacker wallet > 2 ether]
	[SEQUENCE]
 invariantSolvency() ([RUNS])

[STATS]

Suite result: FAILED. 0 passed; 1 failed; 0 skipped; [ELAPSED]

Ran 1 test suite [ELAPSED]: 0 tests passed, 1 failed, 0 skipped (1 total tests)

Failing tests:
Encountered 1 failing test in test/InvariantReentrancyEtherStore.t.sol:InvariantReentrancyEtherStore
[FAIL: reentrancy: attacker wallet > 2 ether]
	[SEQUENCE]
 invariantSolvency() ([RUNS])

Encountered a total of 1 failing tests, 0 tests succeeded

Tip: Run `forge test --rerun` to retry only the 1 failed test

[SEED] (use `--fuzz-seed` to reproduce)

"#]]);
}

#[forgetest_init]
fn invariant_roll_fork(prj: _, cmd: _) {
    prj.add_rpc_endpoints();
    prj.update_config(|config| {
        config.fuzz.seed = Some(U256::from(119u32));
        config.invariant.shrink_run_limit = 0;
    });

    prj.add_test(
        "InvariantRollFork.t.sol",
        r#"
import "forge-std/Test.sol";

interface IERC20 {
    function totalSupply() external view returns (uint256 supply);
}

contract RollForkHandler is Test {
    uint256 public totalSupply;

    function work() external {
        vm.rollFork(block.number + 1);
        totalSupply = IERC20(0x6B175474E89094C44Da98b954EedeAC495271d0F).totalSupply();
    }
}

contract InvariantRollForkBlockTest is Test {
    RollForkHandler forkHandler;

    function setUp() public {
        vm.createSelectFork("mainnet", 19812632);
        forkHandler = new RollForkHandler();
    }

    /// forge-config: default.invariant.runs = 2
    /// forge-config: default.invariant.depth = 4
    function invariant_fork_handler_block() public view {
        require(block.number < 19812634, "too many blocks mined");
    }
}

contract InvariantRollForkStateTest is Test {
    RollForkHandler forkHandler;

    function setUp() public {
        vm.createSelectFork("mainnet", 19812632);
        forkHandler = new RollForkHandler();
    }

    /// forge-config: default.invariant.runs = 1
    function invariant_fork_handler_state() public view {
        require(forkHandler.totalSupply() < 3254378807384273078310283461, "wrong supply");
    }
}
"#,
    );

    assert_invariant(cmd.args(["test", "-j1"])).failure().stdout_eq(str![[r#"
[COMPILING_FILES] with [SOLC_VERSION]
[SOLC_VERSION] [ELAPSED]
Compiler run successful!

Ran 1 test for test/InvariantRollFork.t.sol:InvariantRollForkBlockTest
[FAIL: too many blocks mined]
	[SEQUENCE]
 invariant_fork_handler_block() (block: 19812634) ([RUNS])

[STATS]

Suite result: FAILED. 0 passed; 1 failed; 0 skipped; [ELAPSED]

Ran 1 test for test/InvariantRollFork.t.sol:InvariantRollForkStateTest
[FAIL: wrong supply]
	[SEQUENCE]
 invariant_fork_handler_state() (block: 19812633) ([RUNS])

[STATS]

Suite result: FAILED. 0 passed; 1 failed; 0 skipped; [ELAPSED]

Ran 2 test suites [ELAPSED]: 0 tests passed, 2 failed, 0 skipped (2 total tests)

Failing tests:
Encountered 1 failing test in test/InvariantRollFork.t.sol:InvariantRollForkBlockTest
[FAIL: too many blocks mined]
	[SEQUENCE]
 invariant_fork_handler_block() (block: 19812634) ([RUNS])

Encountered 1 failing test in test/InvariantRollFork.t.sol:InvariantRollForkStateTest
[FAIL: wrong supply]
	[SEQUENCE]
 invariant_fork_handler_state() (block: 19812633) ([RUNS])

Encountered a total of 2 failing tests, 0 tests succeeded

Tip: Run `forge test --rerun` to retry only the 2 failed tests

[SEED] (use `--fuzz-seed` to reproduce)

"#]]);
}

#[forgetest_init]
fn invariant_roll_inactive_fork_preserves_active_block(prj: _, cmd: _) {
    prj.add_rpc_endpoints();
    prj.update_config(|config| {
        config.fuzz.seed = Some(U256::from(119u32));
        config.invariant.shrink_run_limit = 0;
    });

    prj.add_test(
        "InvariantInactiveRollFork.t.sol",
        r#"
import "forge-std/Test.sol";

contract InactiveRollForkHandler is Test {
    uint256 immutable inactiveFork;
    uint256 public calls;

    constructor(uint256 inactiveFork_) {
        inactiveFork = inactiveFork_;
    }

    function work() external {
        calls++;
        if (calls == 1) {
            vm.rollFork(block.number + 1);
        } else {
            vm.rollFork(inactiveFork, block.number + 1);
        }
    }
}

contract InvariantInactiveRollForkTest is Test {
    InactiveRollForkHandler forkHandler;

    function setUp() public {
        vm.createSelectFork("mainnet", 19812632);
        uint256 inactiveFork = vm.createFork("mainnet", 19812632);
        forkHandler = new InactiveRollForkHandler(inactiveFork);
        targetContract(address(forkHandler));
    }

    /// forge-config: default.invariant.runs = 1
    /// forge-config: default.invariant.depth = 2
    function invariant_inactive_roll_preserves_active_block() public view {
        require(forkHandler.calls() < 2, "inactive fork rolled");
    }
}
"#,
    );

    assert_invariant(cmd.args(["test", "-j1"])).failure().stdout_eq(str![[r#"
[COMPILING_FILES] with [SOLC_VERSION]
[SOLC_VERSION] [ELAPSED]
Compiler run successful!

Ran 1 test for test/InvariantInactiveRollFork.t.sol:InvariantInactiveRollForkTest
[FAIL: inactive fork rolled]
	[SEQUENCE]
 invariant_inactive_roll_preserves_active_block() (block: 19812633) ([RUNS])

[STATS]

Suite result: FAILED. 0 passed; 1 failed; 0 skipped; [ELAPSED]

Ran 1 test suite [ELAPSED]: 0 tests passed, 1 failed, 0 skipped (1 total tests)

Failing tests:
Encountered 1 failing test in test/InvariantInactiveRollFork.t.sol:InvariantInactiveRollForkTest
[FAIL: inactive fork rolled]
	[SEQUENCE]
 invariant_inactive_roll_preserves_active_block() (block: 19812633) ([RUNS])

Encountered a total of 1 failing tests, 0 tests succeeded

Tip: Run `forge test --rerun` to retry only the 1 failed test

[SEED] (use `--fuzz-seed` to reproduce)

"#]]);
}

#[forgetest_init]
fn invariant_scrape_values(prj: _, cmd: _) {
    prj.update_config(|config| {
        config.invariant.depth = 10;
        config.fuzz.seed = Some(U256::from(100u32));
    });

    prj.add_test(
        "InvariantScrapeValues.t.sol",
        r#"
import "forge-std/Test.sol";

contract FindFromReturnValue {
    bool public found = false;

    function seed() public returns (int256) {
        int256 mystery = 13337;
        return (1337 + mystery);
    }

    function find(int256 i) public {
        int256 mystery = 13337;
        if (i == 1337 + mystery) {
            found = true;
        }
    }
}

contract FindFromReturnValueTest is Test {
    FindFromReturnValue target;

    function setUp() public {
        target = new FindFromReturnValue();
    }

    /// forge-config: default.invariant.runs = 50
    /// forge-config: default.invariant.depth = 300
    /// forge-config: default.invariant.fail-on-revert = true
    function invariant_value_not_found() public view {
        require(!target.found(), "value from return found");
    }
}

contract FindFromLogValue {
    event FindFromLog(int256 indexed mystery, bytes32 rand);

    bool public found = false;

    function seed() public {
        int256 mystery = 13337;
        emit FindFromLog(1337 + mystery, keccak256(abi.encodePacked("mystery")));
    }

    function find(int256 i) public {
        int256 mystery = 13337;
        if (i == 1337 + mystery) {
            found = true;
        }
    }
}

contract FindFromLogValueTest is Test {
    FindFromLogValue target;

    function setUp() public {
        target = new FindFromLogValue();
    }

    /// forge-config: default.invariant.runs = 50
    /// forge-config: default.invariant.depth = 300
    /// forge-config: default.invariant.fail-on-revert = true
    function invariant_value_not_found() public view {
        require(!target.found(), "value from logs found");
    }
}
"#,
    );

    assert_invariant(cmd.args(["test", "-j1"])).failure().stdout_eq(str![[r#"
...
Ran 2 test suites [ELAPSED]: 0 tests passed, 2 failed, 0 skipped (2 total tests)

Failing tests:
Encountered 1 failing test in test/InvariantScrapeValues.t.sol:FindFromLogValueTest
[FAIL: value from logs found]
	[SEQUENCE]
 invariant_value_not_found() ([RUNS])

Encountered 1 failing test in test/InvariantScrapeValues.t.sol:FindFromReturnValueTest
[FAIL: value from return found]
	[SEQUENCE]
 invariant_value_not_found() ([RUNS])

Encountered a total of 2 failing tests, 0 tests succeeded

Tip: Run `forge test --rerun` to retry only the 2 failed tests

[SEED] (use `--fuzz-seed` to reproduce)

"#]]);
}

#[forgetest_init]
fn invariant_sequence_no_reverts(prj: _, cmd: _) {
    prj.update_config(|config| {
        config.invariant.depth = 15;
        config.invariant.fail_on_revert = false;
        config.invariant.corpus.corpus_random_sequence_weight = 10;
        // Use original counterexample to test sequence len.
        config.invariant.shrink_run_limit = 0;
    });

    prj.add_test(
        "InvariantSequenceNoReverts.t.sol",
        r#"
import "forge-std/Test.sol";

contract SequenceNoReverts {
    uint256 public count;

    function work(uint256 x) public {
        x;
        count++;
    }
}

contract SequenceNoRevertsTest is Test {
    SequenceNoReverts target;

    function setUp() public {
        target = new SequenceNoReverts();
    }

    function invariant_no_reverts() public view {
        require(target.count() < 10, "condition met");
    }
}
"#,
    );

    // ensure original counterexample len is 10 (even without shrinking)
    cmd.args(["test"]).assert_failure().stdout_eq(str![[r#"
...
Ran 1 test for test/InvariantSequenceNoReverts.t.sol:SequenceNoRevertsTest
[FAIL: condition met]
	[Sequence] (original: 10, shrunk: 10)
...
 invariant_no_reverts() ([..])
...
Suite result: FAILED. 0 passed; 1 failed; 0 skipped; [ELAPSED]

Ran 1 test suite [ELAPSED]: 0 tests passed, 1 failed, 0 skipped (1 total tests)
...
"#]]);
}

#[forgetest_init]
#[cfg_attr(windows, ignore = "for some reason there's different rng")]
fn invariant_shrink_big_sequence(prj: _, cmd: _) {
    prj.update_config(|config| {
        config.fuzz.seed = Some(U256::from(119u32));
        config.invariant.runs = 1;
        config.invariant.depth = 1000;
        config.invariant.shrink_run_limit = 425;
    });

    prj.add_test(
        "InvariantShrinkBigSequence.t.sol",
        r#"
import "forge-std/Test.sol";

contract ShrinkBigSequence {
    uint256 cond;

    function work(uint256 x) public {
        if (x % 2 != 0 && x < 9000) {
            cond++;
        }
    }

    function checkCond() public view {
        require(cond < 77, "condition met");
    }
}

contract ShrinkBigSequenceTest is Test {
    ShrinkBigSequence target;

    function setUp() public {
        target = new ShrinkBigSequence();
    }

    function invariant_shrink_big_sequence() public view {
        target.checkCond();
    }
}
"#,
    );

    // ensure shrinks to same sequence of 77
    cmd.args(["test"]).assert_failure().stdout_eq(str![[r#"
...
Ran 1 test for test/InvariantShrinkBigSequence.t.sol:ShrinkBigSequenceTest
[FAIL: condition met]
	[Sequence] (original: [..], shrunk: 77)
...
"#]]);
    cmd.assert_failure().stdout_eq(str![[r#"
...
Ran 1 test for test/InvariantShrinkBigSequence.t.sol:ShrinkBigSequenceTest
[FAIL: condition met]
	[Sequence] (original: [..], shrunk: 77)
...
"#]]);
}

#[forgetest_init]
fn invariant_shrink_fail_on_revert(prj: _, cmd: _) {
    prj.update_config(|config| {
        config.fuzz.seed = Some(U256::from(119u32));
        config.invariant.fail_on_revert = true;
        config.invariant.runs = 1;
        config.invariant.depth = 200;
    });

    prj.add_test(
        "InvariantShrinkFailOnRevert.t.sol",
        r#"
import "forge-std/Test.sol";

contract ShrinkFailOnRevert {
    uint256 cond;

    function work(uint256 x) public {
        if (x % 2 != 0 && x < 9000) {
            cond++;
        }
        require(cond < 10, "condition met");
    }
}

contract ShrinkFailOnRevertTest is Test {
    ShrinkFailOnRevert target;

    function setUp() public {
        target = new ShrinkFailOnRevert();
    }

    function invariant_shrink_fail_on_revert() public view {}
}
"#,
    );

    cmd.args(["test"]).assert_failure().stdout_eq(str![[r#"
...
Ran 1 test for test/InvariantShrinkFailOnRevert.t.sol:ShrinkFailOnRevertTest
[FAIL: condition met]
	[Sequence] (original: [..], shrunk: 10)
...
"#]]);
}

#[forgetest_init]
fn invariant_fail_on_assert_panic(prj: _, cmd: _) {
    prj.update_config(|config| {
        config.invariant.runs = 1;
        config.invariant.depth = 10;
        config.invariant.fail_on_revert = false;
    });

    prj.add_test(
        "InvariantFailOnAssertPanic.t.sol",
        r#"
import "forge-std/Test.sol";

contract AssertHandler {
    uint256 public calls;

    function alwaysAssert() external {
        calls++;
        assert(false);
    }
}

contract InvariantFailOnAssertPanic is Test {
    AssertHandler handler;

    function setUp() public {
        handler = new AssertHandler();
        targetContract(address(handler));
    }

    function invariant_fail_on_assert_panic() public view {}
}
"#,
    );

    assert_invariant(cmd.args(["test"])).failure().stdout_eq(str![[r#"
...
Ran 1 test for test/InvariantFailOnAssertPanic.t.sol:InvariantFailOnAssertPanic
Assertion Tests: 1 assertion bug(s) found
[FAIL: panic: assertion failed (0x01)][..]
...
 invariant_fail_on_assert_panic() ([RUNS])
...
"#]]);
}

#[forgetest_init]
fn invariant_ignore_assert_panic_when_flag_off(prj: _, cmd: _) {
    prj.update_config(|config| {
        config.invariant.runs = 1;
        config.invariant.depth = 10;
        config.invariant.fail_on_revert = false;
    });

    prj.add_test(
        "InvariantIgnoreAssertWhenFlagOff.t.sol",
        r#"
import "forge-std/Test.sol";

contract AssertHandler {
    uint256 public calls;

    function alwaysAssert() external {
        calls++;
        assert(false);
    }
}

contract InvariantIgnoreAssertWhenFlagOff is Test {
    AssertHandler handler;

    function setUp() public {
        handler = new AssertHandler();
        targetContract(address(handler));
    }

    function invariant_assert_discarded() public view {}
}
"#,
    );

    assert_invariant(cmd.args(["test"])).failure().stdout_eq(str![[r#"
...
Ran 1 test for test/InvariantIgnoreAssertWhenFlagOff.t.sol:InvariantIgnoreAssertWhenFlagOff
Assertion Tests: 1 assertion bug(s) found
[FAIL: panic: assertion failed (0x01)][..]
...
 invariant_assert_discarded() ([RUNS])
...
"#]]);
}

#[forgetest_init]
fn invariant_fail_on_assert_ignores_non_assert_panic(prj: _, cmd: _) {
    prj.update_config(|config| {
        config.invariant.runs = 1;
        config.invariant.depth = 10;
        config.invariant.fail_on_revert = false;
    });

    prj.add_test(
        "InvariantIgnoreNonAssertPanic.t.sol",
        r#"
import "forge-std/Test.sol";

contract OverflowHandler {
    uint256 public calls;

    function alwaysOverflow() external {
        calls++;
        uint256 x = type(uint256).max;
        x = x + 1;
    }
}

contract InvariantIgnoreNonAssertPanic is Test {
    OverflowHandler handler;

    function setUp() public {
        handler = new OverflowHandler();
        targetContract(address(handler));
    }

    function invariant_non_assert_panic_discarded() public view {}
}
"#,
    );

    assert_invariant(cmd.args(["test"])).success().stdout_eq(str![[r#"
...
[PASS] invariant_non_assert_panic_discarded() ([RUNS])
...
"#]]);
}

#[forgetest_init]
fn invariant_fail_on_assert_ignores_require_revert(prj: _, cmd: _) {
    prj.update_config(|config| {
        config.invariant.runs = 1;
        config.invariant.depth = 10;
        config.invariant.fail_on_revert = false;
    });

    prj.add_test(
        "InvariantIgnoreRequireRevert.t.sol",
        r#"
import "forge-std/Test.sol";

contract RequireHandler {
    uint256 public calls;

    function alwaysRequire() external {
        calls++;
        require(false, "require failed");
    }
}

contract InvariantIgnoreRequireRevert is Test {
    RequireHandler handler;

    function setUp() public {
        handler = new RequireHandler();
        targetContract(address(handler));
    }

    function invariant_require_revert_discarded() public view {}
}
"#,
    );

    assert_invariant(cmd.args(["test"])).success().stdout_eq(str![[r#"
...
[PASS] invariant_require_revert_discarded() ([RUNS])
...
"#]]);
}

#[forgetest_init]
fn invariant_replay_fail_on_assert(prj: _, cmd: _) {
    prj.update_config(|config| {
        config.fuzz.seed = Some(U256::from(119u32));
        config.invariant.fail_on_revert = false;
        config.invariant.runs = 1;
        config.invariant.depth = 200;
    });

    prj.add_test(
        "InvariantReplayFailOnAssert.t.sol",
        r#"
import "forge-std/Test.sol";

contract ReplayAssertHandler {
    uint256 public calls;

    function alwaysAssert() external {
        calls++;
        assert(false);
    }
}

contract ReplayFailOnAssertTest is Test {
    ReplayAssertHandler handler;

    function setUp() public {
        handler = new ReplayAssertHandler();
        targetContract(address(handler));
    }

    function invariant_replay_fail_on_assert() public view {}
}
"#,
    );

    cmd.args(["test"]).assert_failure().stdout_eq(str![[r#"
...
Ran 1 test for test/InvariantReplayFailOnAssert.t.sol:ReplayFailOnAssertTest
Assertion Tests: 1 assertion bug(s) found
[FAIL: panic: assertion failed (0x01)][..]
...
"#]]);

    cmd.assert_failure().stdout_eq(str![[r#"
...
Ran 1 test for test/InvariantReplayFailOnAssert.t.sol:ReplayFailOnAssertTest
Assertion Tests: 1 assertion bug(s) found
[FAIL: panic: assertion failed (0x01)][..]
...
"#]]);
}

#[forgetest_init]
fn invariant_fail_on_vm_assert_revert(prj: _, cmd: _) {
    prj.update_config(|config| {
        config.invariant.runs = 1;
        config.invariant.depth = 10;
        config.invariant.fail_on_revert = false;
    });

    prj.add_test(
        "InvariantFailOnVmAssertRevert.t.sol",
        r#"
import "forge-std/Test.sol";

contract VmAssertHandler {
    Vm constant vm = Vm(address(uint160(uint256(keccak256("hevm cheat code")))));
    uint256 public calls;

    function alwaysVmAssert() external {
        calls++;
        vm.assertEq(uint256(1), uint256(2));
    }
}

contract InvariantFailOnVmAssertRevert is Test {
    VmAssertHandler handler;

    function setUp() public {
        handler = new VmAssertHandler();
        targetContract(address(handler));
    }

    function invariant_fail_on_vm_assert_revert() public view {}
}
"#,
    );

    assert_invariant(cmd.args(["test"])).failure().stdout_eq(str![[r#"
...
Ran 1 test for test/InvariantFailOnVmAssertRevert.t.sol:InvariantFailOnVmAssertRevert
Assertion Tests: 1 assertion bug(s) found
[FAIL: assertion failed: 1 != 2][..]
...
 invariant_fail_on_vm_assert_revert() ([RUNS])
...
"#]]);
}

#[forgetest_init]
fn invariant_ignore_vm_assert_when_flag_off(prj: _, cmd: _) {
    prj.update_config(|config| {
        config.invariant.runs = 1;
        config.invariant.depth = 10;
        config.invariant.fail_on_revert = false;
    });

    prj.add_test(
        "InvariantIgnoreVmAssertWhenFlagOff.t.sol",
        r#"
import "forge-std/Test.sol";

contract VmAssertHandler {
    Vm constant vm = Vm(address(uint160(uint256(keccak256("hevm cheat code")))));
    uint256 public calls;

    function alwaysVmAssert() external {
        calls++;
        vm.assertEq(uint256(1), uint256(2));
    }
}

contract InvariantIgnoreVmAssertWhenFlagOff is Test {
    VmAssertHandler handler;

    function setUp() public {
        handler = new VmAssertHandler();
        targetContract(address(handler));
    }

    function invariant_vm_assert_discarded() public view {}
}
"#,
    );

    assert_invariant(cmd.args(["test"])).failure().stdout_eq(str![[r#"
...
Ran 1 test for test/InvariantIgnoreVmAssertWhenFlagOff.t.sol:InvariantIgnoreVmAssertWhenFlagOff
Assertion Tests: 1 assertion bug(s) found
[FAIL: assertion failed: 1 != 2][..]
...
 invariant_vm_assert_discarded() ([RUNS])
...
"#]]);
}

#[forgetest_init]
fn invariant_fail_on_vm_assert_global_flag(prj: _, cmd: _) {
    prj.update_config(|config| {
        config.invariant.runs = 1;
        config.invariant.depth = 10;
        config.invariant.fail_on_revert = false;
        config.assertions_revert = false;
    });

    prj.add_test(
        "InvariantFailOnVmAssertGlobalFlag.t.sol",
        r#"
import "forge-std/Test.sol";

contract VmAssertHandler {
    Vm constant vm = Vm(address(uint160(uint256(keccak256("hevm cheat code")))));
    uint256 public calls;

    function alwaysVmAssert() external {
        calls++;
        vm.assertEq(uint256(1), uint256(2));
    }
}

contract InvariantFailOnVmAssertGlobalFlag is Test {
    VmAssertHandler handler;

    function setUp() public {
        handler = new VmAssertHandler();
        targetContract(address(handler));
    }

    function invariant_fail_on_vm_assert_global_flag() public view {}
}
"#,
    );

    assert_invariant(cmd.args(["test"])).failure().stdout_eq(str![[r#"
...
Ran 1 test for test/InvariantFailOnVmAssertGlobalFlag.t.sol:InvariantFailOnVmAssertGlobalFlag
Assertion Tests: 1 assertion bug(s) found
[FAIL: assertion failed: 1 != 2] test/InvariantFailOnVmAssertGlobalFlag.t.sol:VmAssertHandler::alwaysVmAssert
...
 invariant_fail_on_vm_assert_global_flag() ([RUNS])
...
"#]]);
}

#[forgetest_init]
fn invariant_ignore_vm_assert_global_flag_when_flag_off(prj: _, cmd: _) {
    prj.update_config(|config| {
        config.invariant.runs = 1;
        config.invariant.depth = 10;
        config.invariant.fail_on_revert = false;
        config.assertions_revert = false;
    });

    prj.add_test(
        "InvariantIgnoreVmAssertGlobalFlagWhenFlagOff.t.sol",
        r#"
import "forge-std/Test.sol";

contract VmAssertHandler {
    Vm constant vm = Vm(address(uint160(uint256(keccak256("hevm cheat code")))));
    uint256 public calls;

    function alwaysVmAssert() external {
        calls++;
        vm.assertEq(uint256(1), uint256(2));
    }
}

contract InvariantIgnoreVmAssertGlobalFlagWhenFlagOff is Test {
    VmAssertHandler handler;

    function setUp() public {
        handler = new VmAssertHandler();
        targetContract(address(handler));
    }

    function invariant_vm_assert_global_flag_discarded() public view {}
}
"#,
    );

    assert_invariant(cmd.args(["test"])).failure().stdout_eq(str![[r#"
...
Ran 1 test for test/InvariantIgnoreVmAssertGlobalFlagWhenFlagOff.t.sol:InvariantIgnoreVmAssertGlobalFlagWhenFlagOff
Assertion Tests: 1 assertion bug(s) found
[FAIL: assertion failed: 1 != 2] test/InvariantIgnoreVmAssertGlobalFlagWhenFlagOff.t.sol:VmAssertHandler::alwaysVmAssert
...
 invariant_vm_assert_global_flag_discarded() ([RUNS])
...
"#]]);
}

#[forgetest_init]
fn invariant_fail_on_vm_assert_custom_message(prj: _, cmd: _) {
    prj.update_config(|config| {
        config.invariant.runs = 1;
        config.invariant.depth = 10;
        config.invariant.fail_on_revert = false;
    });

    prj.add_test(
        "InvariantFailOnVmAssertCustomMessage.t.sol",
        r#"
import "forge-std/Test.sol";

contract VmAssertHandler {
    Vm constant vm = Vm(address(uint160(uint256(keccak256("hevm cheat code")))));

    function alwaysVmAssert() external {
        vm.assertTrue(false, "custom message");
    }
}

contract InvariantFailOnVmAssertCustomMessage is Test {
    VmAssertHandler handler;

    function setUp() public {
        handler = new VmAssertHandler();
        targetContract(address(handler));
    }

    function invariant_vm_assert_custom_message() public view {}
}
"#,
    );

    assert_invariant(cmd.args(["test"])).failure().stdout_eq(str![[r#"
...
Ran 1 test for test/InvariantFailOnVmAssertCustomMessage.t.sol:InvariantFailOnVmAssertCustomMessage
Assertion Tests: 1 assertion bug(s) found
[FAIL: custom message][..]
...
 invariant_vm_assert_custom_message() ([RUNS])
...
"#]]);
}

#[forgetest_init]
fn invariant_fail_on_vm_assert_before_revert(prj: _, cmd: _) {
    prj.update_config(|config| {
        config.invariant.runs = 1;
        config.invariant.depth = 10;
        config.invariant.fail_on_revert = false;
        config.assertions_revert = false;
    });

    prj.add_test(
        "InvariantFailOnVmAssertBeforeRevert.t.sol",
        r#"
import "forge-std/Test.sol";

contract VmAssertHandler {
    Vm constant vm = Vm(address(uint160(uint256(keccak256("hevm cheat code")))));

    function vmAssertThenRevert() external {
        vm.assertEq(uint256(1), uint256(2), "custom message");
        revert();
    }
}

contract InvariantFailOnVmAssertBeforeRevert is Test {
    VmAssertHandler handler;

    function setUp() public {
        handler = new VmAssertHandler();
        targetContract(address(handler));
    }

    function invariant_vm_assert_before_revert() public view {}
}
"#,
    );

    // The second run replays the persisted failure, so both report paths are covered.
    for _ in 0..2 {
        assert_invariant(cmd.forge_fuse().args(["test"])).failure().stdout_eq(str![[r#"
...
Ran 1 test for test/InvariantFailOnVmAssertBeforeRevert.t.sol:InvariantFailOnVmAssertBeforeRevert
Assertion Tests: 1 assertion bug(s) found
[FAIL: custom message: 1 != 2] test/InvariantFailOnVmAssertBeforeRevert.t.sol:VmAssertHandler::vmAssertThenRevert
...
 invariant_vm_assert_before_revert() ([RUNS])
...
"#]]);
    }
}

// A failed `vm.assert*` in an invariant reports its message, not the invariant's return data,
// unless the invariant then reverts for another reason.
#[forgetest_init]
fn invariant_vm_assert_message_is_reason(prj: _, cmd: _) {
    prj.update_config(|config| {
        config.invariant.runs = 1;
        config.invariant.depth = 1;
        config.assertions_revert = false;
    });

    prj.add_test(
        "InvariantVmAssertMessage.t.sol",
        r#"
import "forge-std/Test.sol";

contract Handler {
    function noop() external {}
}

contract InvariantVmAssertMessage is Test {
    function setUp() public {
        targetContract(address(new Handler()));
    }

    function invariant_vm_assert_message() public returns (bool) {
        assertTrue(false, "invariant message");
        return true;
    }

    function invariant_vm_assert_then_revert() public {
        assertTrue(false, "assert message");
        require(false, "revert message");
    }
}
"#,
    );

    assert_invariant(cmd.args(["test"])).failure().stdout_eq(str![[r#"
...
InvariantVmAssertMessage invariants: 2/2 invariants broken
[FAIL: invariant message] invariant_vm_assert_message
[FAIL: revert message] invariant_vm_assert_then_revert
...
"#]]);
}

// A caught `vm.assert*` is a handler assertion failure whether or not the invariant is checked
// after the call.
#[forgetest_init]
fn invariant_fail_on_caught_vm_assert(prj: _, cmd: _) {
    prj.update_config(|config| {
        config.invariant.runs = 1;
        config.invariant.depth = 10;
        config.invariant.fail_on_revert = false;
    });

    prj.add_test(
        "InvariantFailOnCaughtVmAssert.t.sol",
        r#"
import "forge-std/Test.sol";

contract VmAssertHandler {
    Vm constant vm = Vm(address(uint160(uint256(keccak256("hevm cheat code")))));

    function caughtVmAssert() external {
        try vm.assertTrue(false, "custom message") {} catch {}
    }
}

contract InvariantCaughtVmAssertInterval1 is Test {
    function setUp() public {
        targetContract(address(new VmAssertHandler()));
    }

    /// forge-config: default.invariant.check_interval = 1
    function invariant_caught_vm_assert() public view {}
}

contract InvariantCaughtVmAssertInterval2 is Test {
    function setUp() public {
        targetContract(address(new VmAssertHandler()));
    }

    /// forge-config: default.invariant.check_interval = 2
    function invariant_caught_vm_assert() public view {}
}
"#,
    );

    for interval in [1, 2] {
        assert_invariant(cmd.forge_fuse().args([
            "test",
            "--mc",
            &format!("InvariantCaughtVmAssertInterval{interval}"),
        ]))
        .failure()
        .stdout_eq(str![[r#"
...
Assertion Tests: 1 assertion bug(s) found
[FAIL: custom message] test/InvariantFailOnCaughtVmAssert.t.sol:VmAssertHandler::caughtVmAssert
...
"#]]);
    }
}

#[forgetest_init]
fn invariant_shrink_with_assert(prj: _, cmd: _) {
    prj.update_config(|config| {
        config.fuzz.seed = Some(U256::from(100u32));
        config.invariant.runs = 1;
        config.invariant.depth = 15;
    });

    prj.add_test(
        "InvariantShrinkWithAssert.t.sol",
        r#"
import "forge-std/Test.sol";

contract Counter {
    uint256 public number;

    function increment() public {
        number++;
    }

    function decrement() public {
        number--;
    }
}

contract InvariantShrinkWithAssert is Test {
    Counter public counter;

    function setUp() public {
        counter = new Counter();
    }

    function invariant_with_assert() public {
        assertTrue(counter.number() < 2, "wrong counter assert");
    }

    function invariant_with_require() public {
        require(counter.number() < 2, "wrong counter require");
    }
}
"#,
    );

    assert_invariant(cmd.args(["test"])).failure().stdout_eq(str![[r#"
...
Ran 1 test for test/InvariantShrinkWithAssert.t.sol:InvariantShrinkWithAssert
[FAIL: wrong counter assert] invariant_with_assert
	[SEQUENCE]
...
[FAIL: wrong counter require] invariant_with_require
	[SEQUENCE]

InvariantShrinkWithAssert invariants: 2/2 invariants broken
...
[FAIL: wrong counter assert] invariant_with_assert
[FAIL: wrong counter require] invariant_with_require
...
 InvariantShrinkWithAssert invariants ([RUNS])
...
"#]]);
}

#[forgetest_init]
fn invariant_replay_keeps_assertion_failure_from_invariant_function(prj: _, cmd: _) {
    prj.update_config(|config| {
        config.fuzz.seed = Some(U256::from(100u32));
        config.invariant.runs = 1;
        config.invariant.depth = 15;
    });

    prj.add_test(
        "InvariantReplayKeepsInvariantAssertion.t.sol",
        r#"
import "forge-std/Test.sol";

contract Counter {
    uint256 public number;

    function increment() public {
        number++;
    }

    function decrement() public {
        number--;
    }
}

contract InvariantReplayKeepsInvariantAssertion is Test {
    Counter public counter;

    function setUp() public {
        counter = new Counter();
    }

    function invariant_with_assert() public view {
        assertTrue(counter.number() < 2, "wrong counter assert");
    }
}
"#,
    );

    cmd.args(["test"]).assert_failure().stdout_eq(str![[r#"
[COMPILING_FILES] with [SOLC_VERSION]
[SOLC_VERSION] [ELAPSED]
Compiler run successful!

Ran 1 test for test/InvariantReplayKeepsInvariantAssertion.t.sol:InvariantReplayKeepsInvariantAssertion
[FAIL: wrong counter assert]
...
 invariant_with_assert() ([..])
...
"#]]);

    cmd.assert_failure().stdout_eq(str![[r#"
...
Ran 1 test for test/InvariantReplayKeepsInvariantAssertion.t.sol:InvariantReplayKeepsInvariantAssertion
[FAIL: wrong counter assert]
	[Sequence] (original: 2, shrunk: 2)
...
 invariant_with_assert() ([..])
...
"#]]);
}

#[forgetest_init]
fn invariant_replay_keeps_assertion_failure_from_after_invariant(prj: _, cmd: _) {
    prj.update_config(|config| {
        config.fuzz.seed = Some(U256::from(119u32));
        config.invariant.runs = 1;
        config.invariant.depth = 2;
    });

    prj.add_test(
        "InvariantReplayKeepsAfterInvariantAssertion.t.sol",
        r#"
import "forge-std/Test.sol";

contract AfterInvariantAssertHandler {
    uint256 public count;

    function inc() external {
        count += 1;
    }
}

contract InvariantReplayKeepsAfterInvariantAssertion is Test {
    AfterInvariantAssertHandler handler;

    function setUp() public {
        handler = new AfterInvariantAssertHandler();
        targetContract(address(handler));
    }

    function afterInvariant() public view {
        assertTrue(handler.count() < 2, "afterInvariant assertion");
    }

    function invariant_success() public view {
        require(handler.count() < 10, "invariant should not fail");
    }
}
"#,
    );

    assert_invariant(cmd.args(["test"])).failure().stdout_eq(str![[r#"
[COMPILING_FILES] with [SOLC_VERSION]
[SOLC_VERSION] [ELAPSED]
Compiler run successful!

Ran 1 test for test/InvariantReplayKeepsAfterInvariantAssertion.t.sol:InvariantReplayKeepsAfterInvariantAssertion
[FAIL: afterInvariant assertion]
	[SEQUENCE]
 invariant_success() ([RUNS])
...
"#]]);

    assert_invariant(&mut cmd).failure().stdout_eq(str![[r#"
No files changed, compilation skipped

Ran 1 test for test/InvariantReplayKeepsAfterInvariantAssertion.t.sol:InvariantReplayKeepsAfterInvariantAssertion
[FAIL: afterInvariant assertion]
	[SEQUENCE]
 invariant_success() ([RUNS])
...
"#]]);
}

#[forgetest_init]
fn invariant_replay_persists_initial_after_invariant_failure(prj: _, cmd: _) {
    prj.update_config(|config| {
        config.invariant.runs = 1;
        config.invariant.depth = 2;
    });

    prj.add_test(
        "InvariantReplayInitialAfterInvariantFailure.t.sol",
        r#"
import "forge-std/Test.sol";

contract InitialAfterInvariantHandler {
    uint256 public count;

    function inc() external {
        count += 1;
    }
}

contract InvariantReplayInitialAfterInvariantFailure is Test {
    InitialAfterInvariantHandler handler;

    function setUp() public {
        handler = new InitialAfterInvariantHandler();
        handler.inc();
        handler.inc();
        targetContract(address(handler));
    }

    function afterInvariant() public view {
        assertTrue(handler.count() < 2, "afterInvariant initial assertion");
    }

    function invariant_success() public view {
        require(handler.count() < 10, "invariant should not fail");
    }
}
"#,
    );

    assert_invariant(cmd.args(["test"])).failure().stdout_eq(str![[r#"
[COMPILING_FILES] with [SOLC_VERSION]
[SOLC_VERSION] [ELAPSED]
Compiler run successful!

Ran 1 test for test/InvariantReplayInitialAfterInvariantFailure.t.sol:InvariantReplayInitialAfterInvariantFailure
[FAIL: afterInvariant initial assertion]
	[SEQUENCE]
 invariant_success() ([RUNS])
...
"#]]);

    cmd.forge_fuse().args(["test", "--rerun"]).assert_failure().stdout_eq(str![[r#"
No files changed, compilation skipped

Ran 1 test for test/InvariantReplayInitialAfterInvariantFailure.t.sol:InvariantReplayInitialAfterInvariantFailure
[FAIL: afterInvariant initial assertion]
	[Sequence] (original: 1, shrunk: 1)
		sender=[..] addr=[..] calldata=inc() args=[]
 invariant_success() (runs: 1, calls: 1, reverts: 0)
Suite result: FAILED. 0 passed; 1 failed; 0 skipped; [ELAPSED]

Ran 1 test suite [ELAPSED]: 0 tests passed, 1 failed, 0 skipped (1 total tests)

Failing tests:
Encountered 1 failing test in test/InvariantReplayInitialAfterInvariantFailure.t.sol:InvariantReplayInitialAfterInvariantFailure
[FAIL: afterInvariant initial assertion]
	[Sequence] (original: 1, shrunk: 1)
		sender=[..] addr=[..] calldata=inc() args=[]
 invariant_success() (runs: 1, calls: 1, reverts: 0)
...
"#]]);
}

#[forgetest_init]
fn invariant_replay_uses_full_persisted_sequence_after_depth_decrease(prj: _, cmd: _) {
    prj.update_config(|config| {
        config.invariant.runs = 20;
        config.invariant.depth = 20;
    });

    prj.add_test(
        "InvariantReplayFullSequence.t.sol",
        r#"
import "forge-std/Test.sol";

contract FullSequenceHandler {
    uint256 public count;

    function inc() external {
        count += 1;
    }
}

contract InvariantReplayFullSequence is Test {
    FullSequenceHandler handler;

    function setUp() public {
        handler = new FullSequenceHandler();
        targetContract(address(handler));
    }

    function invariant_count_below_five() public view {
        require(handler.count() < 5, "count reached five");
    }
}
"#,
    );

    // Five calls are needed to break the invariant; record that sequence.
    assert_invariant(cmd.args(["test"])).failure().stdout_eq(str![[r#"
...
[FAIL: count reached five]
	[SEQUENCE]
 invariant_count_below_five() ([RUNS])
...
"#]]);

    // A depth of 3 can never reach five calls on its own, so only the persisted sequence can
    // still fail the test. It must be replayed in full rather than cut to the new depth.
    prj.update_config(|config| {
        config.invariant.runs = 20;
        config.invariant.depth = 3;
    });
    cmd.forge_fuse().args(["test"]).assert_failure().stdout_eq(str![[r#"
...
[FAIL: count reached five]
	[Sequence] (original: 5, shrunk: 5)
		sender=[..] addr=[..] calldata=inc() args=[]
		sender=[..] addr=[..] calldata=inc() args=[]
		sender=[..] addr=[..] calldata=inc() args=[]
		sender=[..] addr=[..] calldata=inc() args=[]
		sender=[..] addr=[..] calldata=inc() args=[]
 invariant_count_below_five() (runs: 1, calls: 5, reverts: 0)
...
"#]]);
}

#[forgetest_init]
fn invariant_test1(prj: _, cmd: _) {
    prj.update_config(|config| {
        config.invariant.depth = 10;
    });

    prj.add_test(
        "InvariantTest1.t.sol",
        r#"
import "forge-std/Test.sol";

contract InvariantBreaker {
    bool public flag0 = true;
    bool public flag1 = true;

    function set0(int256 val) public returns (bool) {
        if (val % 100 == 0) {
            flag0 = false;
        }
        return flag0;
    }

    function set1(int256 val) public returns (bool) {
        if (val % 10 == 0 && !flag0) {
            flag1 = false;
        }
        return flag1;
    }
}

contract InvariantTest is Test {
    InvariantBreaker inv;

    function setUp() public {
        inv = new InvariantBreaker();
    }

    function invariant_neverFalse() public {
        require(inv.flag1(), "false");
    }

    function statefulFuzz_neverFalseWithInvariantAlias() public {
        require(inv.flag1(), "false");
    }
}
"#,
    );

    assert_invariant(cmd.args(["test"])).failure().stdout_eq(str![[r#"
...
Ran 1 test for test/InvariantTest1.t.sol:InvariantTest
[FAIL: false] invariant_neverFalse
	[SEQUENCE]

[FAIL: false] statefulFuzz_neverFalseWithInvariantAlias
	[SEQUENCE]

InvariantTest invariants: 2/2 invariants broken
[FAIL: false] invariant_neverFalse
[FAIL: false] statefulFuzz_neverFalseWithInvariantAlias
2 invariant failure(s) persisted to cache/invariant/failures/InvariantTest — rerun to shrink
 InvariantTest invariants ([RUNS])

[STATS]

Suite result: FAILED. 0 passed; 1 failed; 0 skipped; [ELAPSED]

Ran 1 test suite [ELAPSED]: 0 tests passed, 1 failed, 0 skipped (1 total tests)

Failing tests:
Encountered 1 failing test in test/InvariantTest1.t.sol:InvariantTest
[FAIL: false] invariant_neverFalse
	[SEQUENCE]

[FAIL: false] statefulFuzz_neverFalseWithInvariantAlias
	[SEQUENCE]

InvariantTest invariants: 2/2 invariants broken
[FAIL: false] invariant_neverFalse
[FAIL: false] statefulFuzz_neverFalseWithInvariantAlias
2 invariant failure(s) persisted to cache/invariant/failures/InvariantTest — rerun to shrink
 InvariantTest invariants ([RUNS])

Encountered a total of 1 failing tests, 0 tests succeeded

Tip: Run `forge test --rerun` to retry only the 1 failed test

[SEED] (use `--fuzz-seed` to reproduce)

"#]]);
}

#[forgetest_init]
fn invariant_warp_and_roll(prj: _, cmd: _) {
    prj.update_config(|config| {
        config.fuzz.seed = Some(U256::from(119u32));
        config.invariant.max_time_delay = Some(604800);
        config.invariant.max_block_delay = Some(60480);
        config.invariant.shrink_run_limit = 0;
    });

    prj.add_test(
        "InvariantWarpAndRoll.t.sol",
        r#"
import "forge-std/Test.sol";

contract Counter {
    uint256 public number;

    function setNumber(uint256 newNumber) public {
        number = newNumber;
    }

    function increment() public {
        number++;
    }
}

contract InvariantWarpAndRoll {
    Counter public counter;

    function setUp() public {
        counter = new Counter();
    }

    function invariant_warp() public view {
        require(block.timestamp < 500000, "max timestamp");
    }

    /// forge-config: default.invariant.show_solidity = true
    function invariant_roll() public view {
        require(block.number < 200000, "max block");
    }
}
"#,
    );

    assert_invariant(cmd.args(["test", "--mt", "invariant_warp"])).failure().stdout_eq(str![[r#"
...
[FAIL: max timestamp]
	[SEQUENCE]
 invariant_warp() ([RUNS])
...

"#]]);

    assert_invariant(cmd.forge_fuse().args(["test", "--mt", "invariant_roll"]))
        .failure()
        .stdout_eq(str![[r#"
...
[FAIL: max block]
	[SEQUENCE]
 invariant_roll() ([RUNS])
...

"#]]);

    // Test that time and block advance in target contract as well.
    prj.update_config(|config| {
        config.invariant.fail_on_revert = true;
    });
    prj.add_test(
        "HandlerWarpAndRoll.t.sol",
        r#"
import "forge-std/Test.sol";

contract Counter {
    uint256 public number;
    function setNumber(uint256 newNumber) public {
        require(block.number < 200000, "max block");
        number = newNumber;
    }

    function increment() public {
        require(block.timestamp < 500000, "max timestamp");
        number++;
    }
}

contract HandlerWarpAndRoll {
    Counter public counter;

    function setUp() public {
        counter = new Counter();
    }

    function invariant_handler() public view {
    }
}
"#,
    );

    assert_invariant(cmd.forge_fuse().args(["test", "--mt", "invariant_handler"]))
        .failure()
        .stdout_eq(str![[r#"
[COMPILING_FILES] with [SOLC_VERSION]
[SOLC_VERSION] [ELAPSED]
Compiler run successful!

Ran 1 test for test/HandlerWarpAndRoll.t.sol:HandlerWarpAndRoll
[FAIL: max timestamp]
	[SEQUENCE]
 invariant_handler() ([RUNS])

...

"#]]);
}

// Test that state is preserved across calls during invariant replay.
// Regression test for commit 0584a581b which changed replay_run to use execute_tx
// (which uses call_raw) instead of transact_raw, but forgot to add the commit() call.
#[forgetest_init]
fn invariant_replay_state_preserved(prj: _, cmd: _) {
    prj.update_config(|config| {
        config.invariant.runs = 1;
        config.invariant.depth = 5;
    });

    prj.add_test(
        "InvariantReplayState.t.sol",
        r#"
import "forge-std/Test.sol";

contract Handler is Test {
    uint256 public counter;

    function increment(uint256 amount) public {
        uint256 before = counter;
        counter += 1;
        console.log("before:", before, "after:", counter);
    }
}

contract InvariantReplayStateTest is Test {
    Handler handler;

    function setUp() public {
        handler = new Handler();
        targetContract(address(handler));
    }

    function invariant_counter_increases() public view {
        assertTrue(true);
    }
}
"#,
    );

    // With -vvv we see logs from replay. The "before" value of each call should
    // match the "after" value from the previous call, proving state persists.
    cmd.args(["test", "-vvv"]).assert_success().stdout_eq(str![[r#"
...
[PASS] invariant_counter_increases() (runs: 1, calls: 5, reverts: 0)
...
Logs:
  before: 0 after: 1
  before: 1 after: 2
  before: 2 after: 3
  before: 3 after: 4
  before: 4 after: 5
...
"#]]);
}

// Test optimization mode for invariant testing.
// When an invariant function returns int256, it becomes an optimization target.
// The fuzzer maximizes the return value instead of checking for failures.
#[forgetest]
fn invariant_optimization_mode(prj: _, cmd: _) {
    prj.insert_vm();
    prj.insert_ds_test();

    prj.add_test(
        "InvariantOptimize.t.sol",
        r#"
import { DSTest as Test } from "src/test.sol";

struct FuzzSelector {
    address addr;
    bytes4[] selectors;
}

contract OptimizationHandler {
    int256 public value;

    // Each call adds exactly 10 to value
    function increment() external {
        value += 10;
    }
}

contract InvariantOptimizeTest is Test {
    OptimizationHandler handler;

    function setUp() public {
        handler = new OptimizationHandler();
    }

    function targetSelectors() public returns (FuzzSelector[] memory) {
        FuzzSelector[] memory targets = new FuzzSelector[](1);
        bytes4[] memory selectors = new bytes4[](1);
        selectors[0] = handler.increment.selector;
        targets[0] = FuzzSelector(address(handler), selectors);
        return targets;
    }

    /// forge-config: default.invariant.runs = 1
    /// forge-config: default.invariant.depth = 5
    /// @notice Optimization mode: returns int256 to maximize.
    /// With depth=5 and only increment(), max value should be 50.
    function invariant_optimize_value() public view returns (int256) {
        return handler.value();
    }
}
"#,
    );

    // Optimization mode: best value shown first, should reach 50 (5 calls * 10 each)
    // Shows [Best sequence] with calls in output
    cmd.args(["test", "-vvv"]).assert_success().stdout_eq(str![[r#"
...
[PASS]
	[Best sequence] [..]
[..]calldata=increment()[..]
[..]calldata=increment()[..]
[..]calldata=increment()[..]
[..]calldata=increment()[..]
[..]calldata=increment()[..]
 invariant_optimize_value() (best: 50, runs: 1, calls: 5)
...
"#]]);
}

#[forgetest]
fn invariant_optimization_reports_raised_shrink_value(prj: _, cmd: _) {
    prj.update_config(|config| {
        config.invariant.runs = 1;
        config.invariant.depth = 2;
        config.invariant.corpus.corpus_dir = Some("opt_corpus".into());
    });
    prj.add_test("Optimization.t.sol", r#"
pragma solidity ^0.8.20;
contract Handler {
    bool penalty;
    bool reward;
    function penalize() external { penalty = true; }
    function earn() external { reward = true; }
    function score() external view returns (int256) { return reward ? (penalty ? int256(12) : int256(22)) : int256(0); }
}
contract OptimizationTest {
    Handler handler;
    function setUp() public { handler = new Handler(); }
    function targetContracts() public view returns (address[] memory targets) { targets = new address[](1); targets[0] = address(handler); }
    function invariant_optimize() public view returns (int256) { return handler.score(); }
}
"#);
    // Seed 7 calls penalize then earn: the campaign reaches 12, but earn alone reaches 22.
    cmd.args(["test", "--fuzz-seed", "7", "-vv"]).assert_success().stdout_eq(str![[r#"
...
[PASS]
	[Best sequence] (original: 2, shrunk: 1)
[..]calldata=earn() args=[]
 invariant_optimize() (best: 22, runs: 1, calls: 2)
...
"#]]);
    // The rerun replays the persisted shrunk witness and its raised value.
    prj.update_config(|config| config.invariant.runs = 0);
    cmd.forge_fuse().args(["test", "--fuzz-seed", "7", "-vv"]).assert_success().stdout_eq(str![[
        r#"
...
[PASS]
	[Best sequence] (original: 1, shrunk: 1)
[..]calldata=earn() args=[]
 invariant_optimize() (best: 22, runs: 0, calls: 0)
...
"#
    ]]);
}

#[forgetest]
fn invariant_optimization_shrink_keeps_raising_calls(prj: _, cmd: _) {
    prj.update_config(|config| {
        config.invariant.runs = 1;
        config.invariant.depth = 12;
    });
    prj.add_test("Optimization.t.sol", r#"
pragma solidity ^0.8.20;
contract Queue {
    uint256 length;
    int256 score;
    function push() external { length++; }
    function pop() external { if (length > 0) length--; }
    function sum() external { score = int256(length); }
    function value() external view returns (int256) { return score; }
}
contract OptimizationTest {
    Queue queue;
    function setUp() public { queue = new Queue(); }
    function targetContracts() public view returns (address[] memory targets) { targets = new address[](1); targets[0] = address(queue); }
    function invariant_optimize() public view returns (int256) { return queue.value(); }
}
"#);
    // Seed 57 reaches 2 with two pops among four pushes. Dropping the pops reaches 4; dropping them
    // in blocks with pushes would keep 2.
    cmd.args(["test", "--fuzz-seed", "57", "-vv"]).assert_success().stdout_eq(str![[r#"
...
[PASS]
	[Best sequence] (original: 9, shrunk: 5)
[..]calldata=push() args=[]
[..]calldata=push() args=[]
[..]calldata=push() args=[]
[..]calldata=push() args=[]
[..]calldata=sum() args=[]
 invariant_optimize() (best: 4, runs: 1, calls: 12)
...
"#]]);
}

#[forgetest]
fn invariant_optimization_shrunk_witness_reproduces_value(prj: _, cmd: _) {
    prj.update_config(|config| {
        config.invariant.runs = 1;
        config.invariant.depth = 10;
        config.invariant.max_block_delay = Some(1000);
        config.invariant.corpus.corpus_dir = Some("opt_corpus".into());
        // The seeded witness depends on the bytecode, so pin solc instead of the newest installed.
        config.solc = Some(foundry_config::SolcReq::Version(semver::Version::new(0, 8, 38)));
    });
    prj.add_test("Optimization.t.sol", r#"
pragma solidity ^0.8.20;
contract Handler {
    bool started;
    function start() external { started = true; }
    function noop() external {}
    function score() external view returns (int256) { return started ? int256(block.number) : int256(0); }
}
contract OptimizationTest {
    Handler handler;
    function setUp() public { handler = new Handler(); }
    function targetContracts() public view returns (address[] memory targets) { targets = new address[](1); targets[0] = address(handler); }
    function invariant_optimize() public view returns (int256) { return handler.score(); }
}
"#);
    // Seed 2 ends with a noop after start: dropping that noop also drops its roll from the
    // witness, so the shrunk witness must keep it to reproduce the value.
    cmd.args(["test", "--fuzz-seed", "2", "-vv"]).assert_success().stdout_eq(str![[r#"
...
[PASS]
	[Best sequence] (original: 9, shrunk: 2)
		sender=0x845BD612A22462D6a0F85d970a0369d4e1d20183 addr=[test/Optimization.t.sol:Handler]0x5615dEB798BB3E4dFa0139dFa1b3D433Cc23b72f roll=1116 calldata=start() args=[]
		sender=0xDE4a1Fd7fd9535fC953eD2bE602DaAa41767312A addr=[test/Optimization.t.sol:Handler]0x5615dEB798BB3E4dFa0139dFa1b3D433Cc23b72f roll=98 calldata=noop() args=[]
 invariant_optimize() (best: 1215, runs: 1, calls: 10)
...
"#]]);
    // The rerun replays the persisted witness, which must still reach the reported value.
    prj.update_config(|config| config.invariant.runs = 0);
    cmd.forge_fuse().args(["test", "--fuzz-seed", "2", "-vv"]).assert_success().stdout_eq(str![[r#"
...
[PASS]
	[Best sequence] (original: 2, shrunk: 2)
		sender=0x845BD612A22462D6a0F85d970a0369d4e1d20183 addr=[test/Optimization.t.sol:Handler]0x5615dEB798BB3E4dFa0139dFa1b3D433Cc23b72f roll=1116 calldata=start() args=[]
		sender=0xDE4a1Fd7fd9535fC953eD2bE602DaAa41767312A addr=[test/Optimization.t.sol:Handler]0x5615dEB798BB3E4dFa0139dFa1b3D433Cc23b72f roll=98 calldata=noop() args=[]
 invariant_optimize() (best: 1215, runs: 0, calls: 0)
...
"#]]);
}

#[forgetest]
fn invariant_optimization_shrink_rejects_handler_assertions(prj: _, cmd: _) {
    prj.update_config(|config| {
        config.invariant.runs = 1;
        config.invariant.depth = 3;
        config.invariant.fail_on_revert = true;
    });
    prj.add_test("Optimization.t.sol", r#"
pragma solidity ^0.8.20;
interface Vm { function warp(uint256) external; }
contract Handler {
    Vm constant vm = Vm(address(uint160(uint256(keccak256("hevm cheat code")))));
    bool penalty;
    bool reward;
    bool done;
    function penalize() external { penalty = true; }
    function earn() external { vm.warp(1000); assert(penalty); reward = true; }
    function finish() external { done = true; }
    function score() external view returns (int256) { return done ? (reward ? int256(12) : int256(block.timestamp)) : int256(0); }
}
contract OptimizationTest {
    Handler handler;
    function setUp() public { handler = new Handler(); }
    function targetContracts() public view returns (address[] memory targets) { targets = new address[](1); targets[0] = address(handler); }
    function invariant_optimize() public view returns (int256) { return handler.score(); }
}
"#);
    // Seed 2 calls penalize, earn, finish. Dropping penalize makes earn assert but keeps its warp,
    // which scores 1000; the campaign would fail on that assertion, so the witness must keep it.
    cmd.args(["test", "--fuzz-seed", "2", "-vv"]).assert_success().stdout_eq(str![[r#"
...
[PASS]
	[Best sequence] (original: 3, shrunk: 3)
[..]calldata=penalize() args=[]
[..]calldata=earn() args=[]
[..]calldata=finish() args=[]
 invariant_optimize() (best: 12, runs: 1, calls: 3)
...
"#]]);
}

#[forgetest]
fn invariant_optimization_legacy_gate_checks_only_targets(prj: _, cmd: _) {
    prj.update_config(|config| {
        config.legacy_assertions = true;
        config.invariant.runs = 1;
        config.invariant.depth = 2;
        config.invariant.fail_on_revert = true;
        config.invariant.corpus.corpus_dir = Some("opt_corpus".into());
    });
    prj.add_test("Optimization.t.sol", r#"
pragma solidity ^0.8.20;
contract Dependency {
    uint256 touches;
    function touch() external { touches++; }
    function failed() external pure returns (bool) { return true; }
}
contract Handler {
    Dependency dependency = new Dependency();
    bool penalty;
    bool reward;
    function penalize() external { penalty = true; }
    function earn() external { dependency.touch(); reward = true; }
    function score() external view returns (int256) { return reward ? (penalty ? int256(12) : int256(22)) : int256(0); }
}
contract OptimizationTest {
    Handler handler;
    function setUp() public { handler = new Handler(); }
    function targetContracts() public view returns (address[] memory targets) { targets = new address[](1); targets[0] = address(handler); }
    function invariant_optimize() public view returns (int256) { return handler.score(); }
}
"#);
    // The campaign checks `failed()` only on targets, so the dependency's flag must not block
    // shrinking from 12 to 22 or the rerun of the persisted witness.
    cmd.args(["test", "--fuzz-seed", "7", "-vv"]).assert_success().stdout_eq(str![[r#"
...
[PASS]
	[Best sequence] (original: 2, shrunk: 1)
[..]calldata=earn() args=[]
 invariant_optimize() (best: 22, runs: 1, calls: 2)
...
"#]]);
    prj.update_config(|config| config.invariant.runs = 0);
    cmd.forge_fuse().args(["test", "--fuzz-seed", "7", "-vv"]).assert_success().stdout_eq(str![[
        r#"
...
[PASS]
	[Best sequence] (original: 1, shrunk: 1)
[..]calldata=earn() args=[]
 invariant_optimize() (best: 22, runs: 0, calls: 0)
...
"#
    ]]);
}

// Test that optimization mode works with negative values (finding max of negative range).
#[forgetest]
fn invariant_optimization_negative_values(prj: _, cmd: _) {
    prj.insert_vm();
    prj.insert_ds_test();

    prj.add_test(
        "InvariantOptimizeNegative.t.sol",
        r#"
import { DSTest as Test } from "src/test.sol";

struct FuzzSelector {
    address addr;
    bytes4[] selectors;
}

contract NegativeHandler {
    int256 public value = -100;

    // Each call adds exactly 25 to value
    function increase() external {
        value += 25;
    }
}

contract InvariantOptimizeNegativeTest is Test {
    NegativeHandler handler;

    function setUp() public {
        handler = new NegativeHandler();
    }

    function targetSelectors() public returns (FuzzSelector[] memory) {
        FuzzSelector[] memory targets = new FuzzSelector[](1);
        bytes4[] memory selectors = new bytes4[](1);
        selectors[0] = handler.increase.selector;
        targets[0] = FuzzSelector(address(handler), selectors);
        return targets;
    }

    /// forge-config: default.invariant.runs = 1
    /// forge-config: default.invariant.depth = 4
    /// Starting at -100, 4 calls of +25 each = -100 + 100 = 0
    function invariant_optimize_negative() public view returns (int256) {
        return handler.value();
    }
}
"#,
    );

    // Optimization should reach 0: starting at -100, 4 calls * +25 = 0
    // Shows [Best sequence] with calls in output
    cmd.args(["test", "-vvv"]).assert_success().stdout_eq(str![[r#"
...
[PASS]
	[Best sequence] [..]
[..]calldata=increase()[..]
[..]calldata=increase()[..]
[..]calldata=increase()[..]
[..]calldata=increase()[..]
 invariant_optimize_negative() (best: 0, runs: 1, calls: 4)
...
"#]]);
}

// An optimization campaign must still fail when `afterInvariant` reverts.
#[forgetest_init]
fn invariant_optimization_after_invariant_failure(prj: _, cmd: _) {
    prj.add_test(
        "InvariantOptimizeAfterInvariant.t.sol",
        r#"
import {Test} from "forge-std/Test.sol";

contract OptimizeHandler {
    int256 public value;

    function increase() external {
        value += 1;
    }
}

contract InvariantOptimizeAfterInvariantTest is Test {
    OptimizeHandler handler;

    function setUp() public {
        handler = new OptimizeHandler();
        targetContract(address(handler));
    }

    function afterInvariant() public pure {
        require(false, "afterInvariant failure");
    }

    /// forge-config: default.invariant.runs = 1
    /// forge-config: default.invariant.depth = 3
    function invariant_optimize_value() public view returns (int256) {
        return handler.value();
    }
}
"#,
    );

    cmd.args(["test"]).assert_failure().stdout_eq(str![[r#"
...
[FAIL: afterInvariant failure]
	[Sequence] (original: [..], shrunk: [..])
...
 invariant_optimize_value() (best: [..], runs: 1, calls: 3)
...
Encountered a total of 1 failing tests, 0 tests succeeded
...
"#]]);
}

// An optimization invariant that reverts in its initial state passes once a later evaluation
// yields a value, and fails when no evaluation ever does.
#[forgetest_init]
fn invariant_optimization_preflight_revert(prj: _, cmd: _) {
    prj.add_test(
        "InvariantOptimizePreflightRevert.t.sol",
        r#"
import {Test} from "forge-std/Test.sol";

contract OptimizeHandler {
    int256 public value;

    function increase() external {
        value += 1;
    }
}

contract InitialRevertTest is Test {
    OptimizeHandler handler;

    function setUp() public {
        handler = new OptimizeHandler();
        targetContract(address(handler));
    }

    /// forge-config: default.invariant.runs = 1
    /// forge-config: default.invariant.depth = 3
    function invariant_optimize_value() public view returns (int256) {
        require(handler.value() > 0, "not started");
        return handler.value();
    }
}

contract AlwaysRevertTest is Test {
    OptimizeHandler handler;

    function setUp() public {
        handler = new OptimizeHandler();
        targetContract(address(handler));
    }

    /// forge-config: default.invariant.runs = 1
    /// forge-config: default.invariant.depth = 3
    function invariant_optimize_value() public view returns (int256) {
        require(handler.value() < 0, "no score");
        return handler.value();
    }
}
"#,
    );

    cmd.args(["test", "--mc", "InitialRevertTest"]).assert_success().stdout_eq(str![[r#"
...
[PASS]
	[Best sequence] (original: 3, shrunk: 3)
...
 invariant_optimize_value() (best: 3, runs: 1, calls: 3)
...
"#]]);

    cmd.forge_fuse().args(["test", "--mc", "AlwaysRevertTest"]).assert_failure().stdout_eq(str![[
        r#"
...
[FAIL: no score][..]
...
Encountered a total of 1 failing tests, 0 tests succeeded
...
"#
    ]]);
}

// Test that optimization mode:
// 1. Evaluates at every prefix regardless of check_interval (finds true max, not just last-call
//    value)
// 2. Persists the best value across runs via corpus directory
#[forgetest_init]
fn invariant_optimization_check_interval_and_persistence(prj: _, cmd: _) {
    prj.update_config(|config| {
        config.invariant.runs = 1;
        config.invariant.depth = 5;
        config.invariant.check_interval = 0;
        config.invariant.corpus.corpus_dir = Some("opt_corpus".into());
    });
    prj.add_test(
        "InvariantOptimize.t.sol",
        r#"
import {Test} from "forge-std/Test.sol";

contract PeakHandler {
    int256 public value;

    // Value peaks at call 3, then drops.
    function step() external {
        value++;
        if (value > 3) {
            value = -100;
        }
    }
}

contract InvariantOptimizeTest is Test {
    PeakHandler handler;

    function setUp() public {
        handler = new PeakHandler();
        targetContract(address(handler));
    }

    /// forge-config: default.invariant.runs = 1
    /// forge-config: default.invariant.depth = 5
    /// forge-config: default.invariant.check_interval = 0
    function invariant_optimize_peak() public view returns (int256) {
        return handler.value();
    }
}
"#,
    );

    // Run 1: best should be 3 (prefix len 3), NOT -100 (depth 5).
    // Validates check_interval=0 doesn't skip optimization sampling.
    cmd.args(["test", "-vvv"]).assert_success().stdout_eq(str![[r#"
...
[PASS]
	[Best sequence] [..]
[..]calldata=step()[..]
[..]calldata=step()[..]
[..]calldata=step()[..]
 invariant_optimize_peak() (best: 3, runs: 1, calls: 5)
...
"#]]);

    // Run 2: persisted best should survive across runs.
    cmd.forge_fuse().args(["test", "-vvv"]).assert_success().stdout_eq(str![[r#"
...
 invariant_optimize_peak() (best: 3, runs: 1, calls: 5)
...
"#]]);
}

#[forgetest_init]
fn invariant_optimization_discards_stale_persisted_best(prj: _, cmd: _) {
    prj.update_config(|config| {
        config.invariant.runs = 1;
        config.invariant.depth = 3;
        config.invariant.corpus.corpus_dir = Some("opt_corpus".into());
    });
    let source = r#"
import {Test} from "forge-std/Test.sol";

contract OptimizationHandler {
    int256 public value;

    function step() external {
        value += 1;
    }
}

contract OptimizationTest is Test {
    OptimizationHandler handler;

    function setUp() public {
        handler = new OptimizationHandler();
        targetContract(address(handler));
    }

    function invariant_optimize_value() public view returns (int256) {
        return handler.value();
    }
}
"#;
    prj.add_test("OptimizationTest.t.sol", source);
    cmd.args(["test"]).assert_success().stdout_eq(str![[r#"
...
[PASS]
...
 invariant_optimize_value() (best: 3, runs: 1, calls: 3)
...
"#]]);

    prj.add_test("OptimizationTest.t.sol", &source.replace("value += 1;", "value -= 1;"));
    cmd.forge_fuse().args(["test"]).assert_success().stdout_eq(str![[r#"
...
[PASS]
...
 invariant_optimize_value() (best: -1, runs: 1, calls: 3)
...
"#]]);
}

#[forgetest_init]
fn invariant_zero_delays_are_disabled(prj: _, cmd: _) {
    prj.add_test(
        "InvariantZeroDelay.t.sol",
        r#"
contract InvariantZeroDelay {
    Target target;

    function setUp() public {
        target = new Target();
    }

    /// forge-config: default.invariant.runs = 1
    /// forge-config: default.invariant.depth = 1
    /// forge-config: default.invariant.max_time_delay = 0
    function invariant_zeroTimeDelay() public pure {}

    /// forge-config: default.invariant.runs = 1
    /// forge-config: default.invariant.depth = 1
    /// forge-config: default.invariant.max_block_delay = 0
    function invariant_zeroBlockDelay() public pure {}
}

contract Target {
    function touch() public {}
}
"#,
    );

    cmd.args(["test", "--mt", "invariant_zeroTimeDelay"]).assert_success().stdout_eq(str![[r#"
...
Ran 1 test for test/InvariantZeroDelay.t.sol:InvariantZeroDelay
[PASS] invariant_zeroTimeDelay() (runs: 1, calls: 1, reverts: 0)

╭----------+----------+-------+---------+----------╮
| Contract | Selector | Calls | Reverts | Discards |
+==================================================+
| Target   | touch    | 1     | 0       | 0        |
╰----------+----------+-------+---------+----------╯

Suite result: ok. 1 passed; 0 failed; 0 skipped; [ELAPSED]
...
"#]]);
    cmd.forge_fuse().args(["test", "--mt", "invariant_zeroBlockDelay"]).assert_success().stdout_eq(
        str![[r#"
...
Ran 1 test for test/InvariantZeroDelay.t.sol:InvariantZeroDelay
[PASS] invariant_zeroBlockDelay() (runs: 1, calls: 1, reverts: 0)

╭----------+----------+-------+---------+----------╮
| Contract | Selector | Calls | Reverts | Discards |
+==================================================+
| Target   | touch    | 1     | 0       | 0        |
╰----------+----------+-------+---------+----------╯

Suite result: ok. 1 passed; 0 failed; 0 skipped; [ELAPSED]
...
"#]],
    );
}

// Delays are drawn from dictionary constants, so windows of exactly `1 days` or `7200` blocks after
// an earlier call are reached.
#[forgetest_init]
fn invariant_delays_reach_constant_windows(prj: _, cmd: _) {
    prj.update_config(|config| {
        config.invariant.runs = 500;
        config.invariant.depth = 50;
        config.invariant.max_time_delay = Some(604800);
        config.invariant.max_block_delay = Some(60480);
        config.invariant.workers =
            foundry_config::InvariantWorkers::Fixed(std::num::NonZeroUsize::new(1).unwrap());
    });
    prj.add_test(
        "InvariantDelayWindow.t.sol",
        r#"
import "forge-std/Test.sol";

contract Cooldown {
    uint256 public armedAt;
    uint256 public armedBlock;
    bool public timeHit;
    bool public blockHit;

    function arm() external {
        armedAt = block.timestamp;
        armedBlock = block.number;
    }

    function poke() external {
        if (armedAt != 0 && block.timestamp == armedAt + 1 days) timeHit = true;
        if (armedBlock != 0 && block.number == armedBlock + 7200) blockHit = true;
    }
}

contract InvariantDelayWindow is Test {
    Cooldown cooldown;

    function setUp() public {
        cooldown = new Cooldown();
    }

    function invariant_block_window() public view {
        assertFalse(cooldown.blockHit(), "block window");
    }

    function invariant_time_window() public view {
        assertFalse(cooldown.timeHit(), "time window");
    }
}
"#,
    );

    cmd.args(["test", "--fuzz-seed", "1"]).assert_failure().stdout_eq(str![[r#"
...
[FAIL: block window] invariant_block_window
	[Sequence] (original: [..], shrunk: 2)
		sender=[..] calldata=arm() args=[]
		sender=[..] roll=7200 calldata=poke() args=[]

[FAIL: time window] invariant_time_window
	[Sequence] (original: [..], shrunk: 2)
		sender=[..] calldata=arm() args=[]
		sender=[..] warp=86400 roll=[..] calldata=poke() args=[]
...
"#]]);
}

// Test optimization mode with time-dependent logic using warp and fixed seed for reproducibility.
// This test ensures warp values are correctly accumulated during shrinking.
#[forgetest_init]
fn invariant_optimization_with_warp(prj: _, cmd: _) {
    prj.add_test(
        "InvariantOptimizeWarp.t.sol",
        r#"
import {Test} from "forge-std/Test.sol";

contract InvariantOptimizeWarpTest is Test {
    int256 public maxValue;

    function setUp() public {
        targetContract(address(this));
    }

    // Simulates time-dependent pricing with warp. Higher timestamp = higher value.
    function updateValue(uint256 multiplier) public {
        if (multiplier == 0 || multiplier > 100) revert();
        // Value depends on block.timestamp which can be warped
        int256 newValue = int256(block.timestamp * multiplier / 1000);
        if (newValue > maxValue) {
            maxValue = newValue;
        }
    }

    /// forge-config: default.invariant.runs = 10
    /// forge-config: default.invariant.depth = 15
    /// forge-config: default.invariant.max_time_delay = 604800
    function invariant_optimize_max_value() public view returns (int256) {
        return maxValue;
    }
}
"#,
    );

    // Use fixed seed for deterministic output. The optimizer finds sequences that
    // maximize value through time manipulation (warp). Shrinking reduces to 1 call.
    cmd.args(["test", "-vvv", "--fuzz-seed", "12345"]).assert_success().stdout_eq(str![[r#"
...
[PASS]
	[Best sequence] [..]
[..]calldata=updateValue(uint256) args=[100]
 invariant_optimize_max_value() (best: [..], runs: 10, calls: 150)
...
"#]]);
}

// Regression test for delay-aware shrinking in check mode.
// Removed calls may still contribute warp/roll, so the final shrunk sequence must preserve those
// values in the remaining call. The thresholds exceed the maximum delays, so no single call passes
// them without the folded delays.
#[forgetest_init]
fn invariant_shrink_preserves_warp_roll(prj: _, cmd: _) {
    prj.add_test(
        "InvariantRollWarpShrink.t.sol",
        r#"
import "forge-std/Test.sol";

contract Roll {
    uint256 public number;

    function increment() public {
        require(block.number > 70000, "wrong block");
        number++;
    }
}

contract Warp {
    uint256 public number;

    function increment() public {
        require(block.timestamp > 700000, "wrong timestamp");
        number++;
    }
}

contract InvariantRoll is Test {
    Roll public roll;

    function setUp() public {
        roll = new Roll();
    }

    /// forge-config: default.fuzz.seed = "119"
    /// forge-config: default.invariant.max_block_delay = 60480
    /// forge-config: default.invariant.show_solidity = true
    function invariant_roll() public view {
        require(roll.number() == 0, "number is not zero");
    }
}

contract InvariantWarp is Test {
    Warp public warp;

    function setUp() public {
        warp = new Warp();
    }

    /// forge-config: default.fuzz.seed = "119"
    /// forge-config: default.invariant.max_time_delay = 604800
    /// forge-config: default.invariant.show_solidity = true
    function invariant_warp() public view {
        require(warp.number() == 0, "max time");
    }
}
"#,
    );

    cmd.args(["test", "--mt", "invariant_roll"]).assert_failure().stdout_eq(str![[r#"
...
[FAIL: number is not zero]
	[Sequence] (original: 7, shrunk: 1)
		vm.roll(block.number + [..]);
		vm.prank([..]);
		Roll(0x5615dEB798BB3E4dFa0139dFa1b3D433Cc23b72f).increment();
 invariant_roll() (runs: 1, calls: 7, reverts: 6)
...

"#]]);

    cmd.forge_fuse().args(["test", "--mt", "invariant_warp"]).assert_failure().stdout_eq(str![[
        r#"
...
[FAIL: max time]
	[Sequence] (original: [..], shrunk: 1)
		vm.warp(block.timestamp + [..]);
		vm.prank([..]);
		Warp(0x5615dEB798BB3E4dFa0139dFa1b3D433Cc23b72f).increment();
 invariant_warp() (runs: 1, calls: [..], reverts: [..])
...

"#
    ]]);
}

// Test that invariant fuzzer generates random msg.value for payable functions.
// Based on the example from https://github.com/foundry-rs/foundry/pull/8644
#[forgetest_init]
fn invariant_msg_value(prj: _, cmd: _) {
    prj.update_config(|config| {
        config.fuzz.seed = Some(U256::from(42u32));
        config.invariant.runs = 200;
        config.invariant.depth = 20;
    });

    prj.add_test(
        "InvariantMsgValue.t.sol",
        r#"
import "forge-std/Test.sol";

contract ValueTarget {
    bool public valueReceived;

    // Payable function that tracks if any value was received
    function deposit() external payable {
        if (msg.value > 0) {
            valueReceived = true;
        }
    }
}

contract InvariantMsgValue is Test {
    ValueTarget target;
    address sender1;
    address sender2;

    function setUp() public {
        target = new ValueTarget();
        // Create and fund specific senders
        sender1 = makeAddr("sender1");
        sender2 = makeAddr("sender2");
        vm.deal(sender1, 1000 ether);
        vm.deal(sender2, 1000 ether);
        // Target only these funded senders
        targetSender(sender1);
        targetSender(sender2);
        // Target only the ValueTarget contract
        targetContract(address(target));
    }

    function invariant_value_never_received() public view {
        require(!target.valueReceived(), "Value was received");
    }
}
"#,
    );

    // The knob should be able to disable payable value generation completely.
    cmd.forge_fuse()
        .args([
            "test",
            "--mt",
            "invariant_value_never_received",
            "--invariant-payable-value-weight",
            "0",
        ])
        .assert_success();
    cmd.forge_fuse().arg("clean").assert_success();

    // The default invariant weight should fail because the fuzzer generates msg.value > 0 for
    // payable functions.
    // First check regular output format shows value=X
    cmd.forge_fuse()
        .args(["test", "--mt", "invariant_value_never_received"])
        .assert_failure()
        .stdout_eq(str![[r#"
...
[FAIL: Value was received]
	[Sequence] (original: [..], shrunk: 1)
		sender=[..] addr=[test/InvariantMsgValue.t.sol:ValueTarget][..] value=[..] calldata=deposit() args=[]
...
"#]]);

    // Now check solidity output format shows proper {value: X} syntax
    cmd.forge_fuse().arg("clean").assert_success();
    prj.update_config(|config| {
        config.invariant.show_solidity = true;
    });
    cmd.forge_fuse()
        .args(["test", "--mt", "invariant_value_never_received"])
        .assert_failure()
        .stdout_eq(str![[r#"
...
[FAIL: Value was received]
	[Sequence] (original: [..], shrunk: 1)
		vm.prank([..]);
		ValueTarget([..]).deposit{value: [..]}();
...
"#]]);
}

#[forgetest_init]
fn invariant_call_override_skips_storage_hook_callbacks(prj: _, cmd: _) {
    prj.update_config(|config| {
        config.invariant.runs = 16;
        config.invariant.depth = 8;
        config.invariant.call_override = true;
        config.invariant.fail_on_revert = true;
    });

    prj.add_test(
        "InvariantStorageHooks.t.sol",
        r#"
import "forge-std/Test.sol";

interface StorageHookVm {
    function registerSstoreHook(address target, bytes4 callback) external;
}

contract StorageHookTarget {
    uint256 public value;

    function store(uint256 newValue) external {
        value = newValue;
    }
}

contract StorageHookHelper {
    function copy(uint256 value) external pure returns (uint256) {
        if (value == 7) {
            return 7;
        }
        return value;
    }
}

contract StorageHookHandler {
    StorageHookVm constant hookVm =
        StorageHookVm(address(uint160(uint256(keccak256("hevm cheat code")))));

    StorageHookTarget public immutable target;
    StorageHookHelper public immutable helper;
    uint256 public ghostValue;

    constructor(StorageHookTarget target_) {
        target = target_;
        helper = new StorageHookHelper();
        hookVm.registerSstoreHook(address(target_), StorageHookHandler.onStore.selector);
    }

    function mutate(uint256 newValue) external {
        target.store(newValue);
    }

    function onStore(address, bytes32, bytes32, bytes32 newValue) external {
        require(msg.sender == address(hookVm), "only storage hook");
        ghostValue = helper.copy(uint256(newValue));
    }
}

contract InvariantStorageHooks is Test {
    StorageHookTarget target;
    StorageHookHandler handler;

    function setUp() public {
        target = new StorageHookTarget();
        handler = new StorageHookHandler(target);
    }

    function invariant_hook_tracks_target() public view {
        assertEq(handler.ghostValue(), target.value());
    }
}
"#,
    );

    assert_invariant(cmd.args(["test"])).success();
}

#[forgetest_init]
fn invariant_test_trace_seed_preserves_time_advances(prj: _, cmd: _) {
    prj.update_config(|config| {
        config.evm_version = EvmVersion::Prague;
        config.isolate = true;
        config.invariant.runs = 1;
        config.invariant.depth = 2;
        config.invariant.shrink_run_limit = 0;
        config.invariant.workers =
            foundry_config::InvariantWorkers::Fixed(std::num::NonZeroUsize::new(1).unwrap());
        config.invariant.corpus.corpus_dir = Some("invariant_corpus".into());
        config.invariant.corpus.mutation_weights = foundry_config::FuzzCorpusMutationWeights {
            mutation_weight_splice: 0,
            mutation_weight_repeat: 0,
            mutation_weight_interleave: 0,
            mutation_weight_prefix: 0,
            mutation_weight_suffix: 0,
            mutation_weight_abi: 1,
            mutation_weight_cmp: 0,
        };
    });

    prj.add_test(
        "TimedTraceSeed.t.sol",
        r#"
import "forge-std/Test.sol";

contract TimedHandler {
    uint256 immutable expectedOpenTime;
    uint256 immutable expectedOpenBlock;
    bool opened;
    bool public finished;

    constructor(uint256 expectedOpenTime_, uint256 expectedOpenBlock_) {
        expectedOpenTime = expectedOpenTime_;
        expectedOpenBlock = expectedOpenBlock_;
    }

    function open() external {
        opened = block.timestamp == expectedOpenTime && block.number == expectedOpenBlock;
    }

    function finish() external {
        if (
            opened && block.timestamp == expectedOpenTime + 1 days
                && block.number == expectedOpenBlock + 5
        ) finished = true;
    }
}

contract TimedTraceSeedTest is Test {
    TimedHandler handler;

    function setUp() public {
        vm.setEvmVersion("cancun");
        vm.warp(block.timestamp + 30 days);
        vm.roll(block.number + 100);
        handler = new TimedHandler(block.timestamp, block.number);
        targetContract(address(handler));
    }

    function test_seedTimedLifecycle() public {
        handler.open();
        vm.warp(block.timestamp + 1 days);
        vm.roll(block.number + 5);
        handler.finish();
    }

    function invariant_notFinished() public view {
        assertFalse(handler.finished());
    }
}
"#,
    );

    assert_invariant(cmd.args([
        "test",
        "--match-test",
        "invariant_notFinished",
        "--fuzz-seed",
        "0x1",
    ]))
    .failure()
    .stdout_eq(str![[r#"
...
Ran 1 test for test/TimedTraceSeed.t.sol:TimedTraceSeedTest
[FAIL: assertion failed]
	[SEQUENCE]
 invariant_notFinished() ([RUNS])

[STATS]

Suite result: FAILED. 0 passed; 1 failed; 0 skipped; [ELAPSED]

Ran 1 test suite [ELAPSED]: 0 tests passed, 1 failed, 0 skipped (1 total tests)

Failing tests:
Encountered 1 failing test in test/TimedTraceSeed.t.sol:TimedTraceSeedTest
[FAIL: assertion failed]
	[SEQUENCE]
 invariant_notFinished() ([RUNS])

Encountered a total of 1 failing tests, 0 tests succeeded

Tip: Run `forge test --rerun` to retry only the 1 failed test

[SEED] (use `--fuzz-seed` to reproduce)

"#]]);
}

#[forgetest_init]
fn invariant_test_trace_seed_skips_prague_rolls(prj: _, cmd: _) {
    prj.update_config(|config| {
        config.evm_version = EvmVersion::Prague;
        config.isolate = true;
        config.invariant.runs = 1;
        config.invariant.depth = 1;
        config.invariant.fail_on_revert = true;
        config.invariant.workers =
            foundry_config::InvariantWorkers::Fixed(std::num::NonZeroUsize::new(1).unwrap());
        config.invariant.corpus.corpus_dir = Some("invariant_corpus".into());
        config.invariant.corpus.mutation_weights = foundry_config::FuzzCorpusMutationWeights {
            mutation_weight_splice: 0,
            mutation_weight_repeat: 0,
            mutation_weight_interleave: 0,
            mutation_weight_prefix: 0,
            mutation_weight_suffix: 0,
            mutation_weight_abi: 1,
            mutation_weight_cmp: 0,
        };
    });

    prj.add_test(
        "HistoryTraceSeed.t.sol",
        r#"
import "forge-std/Test.sol";

contract HistoryHandler {
    uint256 public checks;

    function checkHistory() external {
        checks++;
        if (block.number != 1001) return;
        (bool ok, bytes memory result) =
            address(0x0000F90827F1C53a10cb7A02335B175320002935).staticcall(abi.encode(uint256(1000)));
        require(ok && abi.decode(result, (bytes32)) == bytes32(uint256(42)), "missing history");
    }
}

contract HistoryTraceSeedTest is Test {
    HistoryHandler handler;

    function setUp() public {
        vm.roll(1000);
        vm.setBlockhash(1000, bytes32(uint256(42)));
        handler = new HistoryHandler();
        targetContract(address(handler));
    }

    function test_seedHistory() public {
        vm.roll(1001);
        handler.checkHistory();
    }

    function invariant_history() public pure {}
}
"#,
    );

    assert_invariant(cmd.args(["test", "--fuzz-seed", "0x1"])).success().stdout_eq(str![[r#"
...
Ran 2 tests for test/HistoryTraceSeed.t.sol:HistoryTraceSeedTest
[PASS] invariant_history() ([RUNS])

[STATS]

[PASS] test_seedHistory() ([GAS])
Suite result: ok. 2 passed; 0 failed; 0 skipped; [ELAPSED]

Ran 1 test suite [ELAPSED]: 2 tests passed, 0 failed, 0 skipped (2 total tests)

"#]]);
}

// Handler calls are committed within a run, while invariant predicate writes are discarded.
#[forgetest]
fn invariant_checks_do_not_commit_state(prj: _, cmd: _) {
    prj.update_config(|config| {
        config.invariant.runs = 4;
        config.invariant.depth = 4;
        config.invariant.fail_on_revert = true;
    });

    prj.add_test(
        "InvariantCheckState.t.sol",
        r#"
struct FuzzSelector {
    address addr;
    bytes4[] selectors;
}

contract Handler {
    uint256 public count;
    bool public poisoned;

    function step() external {
        require(!poisoned, "predicate write leaked");
        count++;
    }

    function poison() external {
        poisoned = true;
    }
}

contract InvariantCheckStateTest {
    Handler handler;

    function setUp() public {
        handler = new Handler();
    }

    function targetSelectors() public view returns (FuzzSelector[] memory targets) {
        bytes4[] memory selectors = new bytes4[](1);
        selectors[0] = handler.step.selector;
        targets = new FuzzSelector[](1);
        targets[0] = FuzzSelector(address(handler), selectors);
    }

    function invariant_poison() public {
        handler.poison();
    }

    function afterInvariant() public view {
        // Runs may resume from snapshots of earlier runs, so the count is at least the depth.
        require(handler.count() >= 4, "handler state not retained");
        require(!handler.poisoned(), "predicate write leaked at end");
    }
}
"#,
    );

    cmd.args(["test"]).assert_success().stdout_eq(str![[r#"
...
Ran 1 test for test/InvariantCheckState.t.sol:InvariantCheckStateTest
[PASS] invariant_poison() (runs: 4, calls: 16, reverts: 0)

╭----------+----------+-------+---------+----------╮
| Contract | Selector | Calls | Reverts | Discards |
+==================================================+
| Handler  | step     | 16    | 0       | 0        |
╰----------+----------+-------+---------+----------╯

Suite result: ok. 1 passed; 0 failed; 0 skipped; [ELAPSED]

Ran 1 test suite [ELAPSED]: 1 tests passed, 0 failed, 0 skipped (1 total tests)

"#]]);
}

#[forgetest_init]
fn invariant_recorded_failures_do_not_poison_later_checks(prj: _, cmd: _) {
    prj.update_config(|config| {
        config.invariant.runs = 1;
        config.invariant.depth = 5;
        config.invariant.shrink_run_limit = 0;
        config.invariant.fail_on_revert = false;
        config.assertions_revert = false;
        config.legacy_assertions = true;
        config.fuzz.seed = Some(U256::from(119u32));
    });
    prj.add_test(
        "RecordedFailure.t.sol",
        r#"
import "forge-std/Test.sol";

contract OncePoisonHandler {
    Vm constant vm = Vm(address(uint160(uint256(keccak256("hevm cheat code")))));
    bool immutable snapshotFailure;
    uint256 public counter;
    bool private _failed;

    constructor(bool snapshotFailure_) { snapshotFailure = snapshotFailure_; }

    function failed() external view returns (bool) { return _failed; }

    function step() external {
        counter++;
        if (counter == 1) {
            if (snapshotFailure) {
                uint256 snapshot = vm.snapshotState();
                vm.assertEq(uint256(1), uint256(2));
                require(vm.revertToState(snapshot), "snapshot missing");
                // Reassert after restoring the global failure slot.
                vm.assertEq(uint256(1), uint256(2));
            } else {
                _failed = true;
                vm.assertEq(uint256(1), uint256(2));
            }
        }
    }
}

abstract contract RecordedFailureTest is Test {
    OncePoisonHandler handler;

    function invariant_counter_below_three() public view {
        require(handler.counter() < 3, "counter reached 3");
    }
}

contract SnapshotPoisonTest is RecordedFailureTest {
    function setUp() public {
        handler = new OncePoisonHandler(true);
        targetContract(address(handler));
    }
}

contract LegacyPoisonTest is RecordedFailureTest {
    function setUp() public {
        handler = new OncePoisonHandler(false);
        targetContract(address(handler));
    }
}
"#,
    );

    for contract in ["SnapshotPoisonTest", "LegacyPoisonTest"] {
        cmd.forge_fuse()
            .args(["test", "--match-contract", contract])
            .assert_with(&[("[SEQUENCE]", r"\[Sequence\].*(\n\t\t.*)*")])
            .failure()
            .stdout_eq(str![[r#"
...
[FAIL: counter reached 3]
	[SEQUENCE]

Assertion Tests: 1 assertion bug(s) found
[FAIL: assertion failed: 1 != 2] test/RecordedFailure.t.sol:OncePoisonHandler::step
	[SEQUENCE]
 invariant_counter_below_three() (runs: 1, calls: 3, reverts: 0)
...
"#]]);
    }
}

// A handler call that reverts at its root frame commits none of its `deal` or nonce writes.
#[forgetest_init]
fn invariant_reverted_call_drops_persistent_writes(prj: _, cmd: _) {
    prj.update_config(|config| {
        config.fuzz.seed = Some(U256::ONE);
        config.invariant.runs = 2;
        config.invariant.depth = 20;
        config.invariant.fail_on_revert = false;
    });
    prj.add_test(
        "RevertedCallWrites.t.sol",
        r#"
import "forge-std/Test.sol";

address constant TARGET = 0x6Fd0A0CFF9A87aDF51695b40b4fA267855a8F4c6;
address constant SENDER = 0x5316812db67073C4d4af8BB3000C5B86c2877e94;

contract RevertingHandler is Test {
    function dealThenRevert() external {
        vm.deal(TARGET, 123);
        revert();
    }

    function setNonceThenRevert() external {
        vm.setNonce(TARGET, 5);
        revert();
    }

    function nestedDealThenRevert() external {
        try this.dealThenRevert() {} catch {}
        revert();
    }

    function executeThenRevert() external {
        // Transfers 17 wei from SENDER to TARGET at nonce 0 on chain 1.
        vm.executeTransaction(hex"f860806483030d40946fd0a0cff9a87adf51695b40b4fa267855a8f4c6118025a03ebeabbcfe43c2c982e99b376b5fb6e765059d7f215533c8751218cac99bbd80a00a56cf5c382442466770a756e81272d06005c9e90fb8dbc5b53af499d5aca856");
        revert();
    }

    // Succeeds, so the campaign asserts the invariants after it.
    function noop() external {}
}

contract RevertedCallWritesTest is Test {
    function setUp() public {
        vm.chainId(1);
        vm.deal(SENDER, 1 ether);
        new RevertingHandler();
        // Sending from TARGET would bump its nonce itself.
        targetSender(address(0x1000));
    }

    function invariant_reverted_writes_dropped() public view {
        require(TARGET.balance == 0, "reverted balance committed");
        require(vm.getNonce(TARGET) == 0, "reverted setNonce committed");
        require(SENDER.balance == 1 ether, "reverted transaction balance committed");
        require(vm.getNonce(SENDER) == 0, "reverted transaction nonce committed");
    }
}
"#,
    );

    for isolate in [false, true] {
        prj.update_config(|config| config.isolate = isolate);
        cmd.forge_fuse()
            .args(["test", "--mc", "RevertedCallWritesTest"])
            .assert_success()
            .stdout_eq(str![[r#"
...
Ran 1 test for test/RevertedCallWrites.t.sol:RevertedCallWritesTest
[PASS] invariant_reverted_writes_dropped() ([..])
...
Suite result: ok. 1 passed; 0 failed; 0 skipped; [ELAPSED]
...
"#]]);
    }
}

// Reverted handler calls are committed, so they must not roll back deals that earlier committed
// transactions made. Isolation restores the pre-call state, which would mask this.
#[forgetest_init]
fn invariant_reverted_calls_keep_committed_deals(prj: _, cmd: _) {
    prj.update_config(|config| {
        config.isolate = false;
        config.invariant.runs = 4;
        config.invariant.depth = 16;
        config.invariant.fail_on_revert = false;
    });

    prj.add_test(
        "InvariantDealRevertedCalls.t.sol",
        r#"
import "forge-std/Test.sol";

contract DealHandler {
    function succeed() external {}

    function fail() external {
        revert();
    }
}

contract InvariantDealRevertedCallsTest is Test {
    address constant SENDER = address(0xA11CE);

    function setUp() public {
        targetContract(address(new DealHandler()));
        targetSender(SENDER);
        vm.deal(SENDER, 100 ether);
    }

    function invariant_deal_survives_reverted_calls() public view {
        assertEq(SENDER.balance, 100 ether);
    }
}
"#,
    );

    assert_invariant(cmd.args(["test", "--fuzz-seed", "1"])).success().stdout_eq(str![[r#"
...
Ran 1 test for test/InvariantDealRevertedCalls.t.sol:InvariantDealRevertedCallsTest
[PASS] invariant_deal_survives_reverted_calls() ([RUNS])

[STATS]

Suite result: ok. 1 passed; 0 failed; 0 skipped; [ELAPSED]

Ran 1 test suite [ELAPSED]: 1 tests passed, 0 failed, 0 skipped (1 total tests)

"#]]);
}

// Failing invariant sequences report the smallest argument values that still break the invariant
// the same way, with the failure reason of the minimized sequence. Smaller values that fail another
// assertion through the same wrapper, which the optimizer compiles to one call, are rejected.
#[forgetest_init]
fn invariant_minimizes_counterexample_values(prj: _, cmd: _) {
    prj.update_config(|config| {
        config.optimizer = Some(true);
        config.invariant.runs = 64;
        config.invariant.depth = 32;
    });
    prj.add_test(
        "InvariantMinimize.t.sol",
        r#"
import "forge-std/Test.sol";

contract Gate {
    uint256 public a;
    uint256 public b;

    function setA(uint256 x) external {
        a = x;
    }

    function setB(uint256 x) external {
        b = x;
    }
}

contract InvariantMinimizeTest is Test {
    Gate gate;

    function setUp() public {
        gate = new Gate();
    }

    function invariant_gate() public view {
        if (gate.a() > 1000) {
            if (gate.b() > 5000) assertEq(gate.b(), 0);
            else assertEq(gate.a(), 7);
        }
    }
}
"#,
    );

    cmd.args(["test", "--fuzz-seed", "1"])
        .assert_failure()
        .stdout_eq(str![[r#"
...
Ran 1 test for test/InvariantMinimize.t.sol:InvariantMinimizeTest
[FAIL: assertion failed: 5001 != 0]
	[Sequence] (original: 10, shrunk: 2)
		sender=0x1804c8AB1F12E6bbf3894d4083f33e07309d1f38 addr=[test/InvariantMinimize.t.sol:Gate]0x5615dEB798BB3E4dFa0139dFa1b3D433Cc23b72f calldata=setB(uint256) args=[5001]
		sender=0x1804c8AB1F12E6bbf3894d4083f33e07309d1f38 addr=[test/InvariantMinimize.t.sol:Gate]0x5615dEB798BB3E4dFa0139dFa1b3D433Cc23b72f calldata=setA(uint256) args=[1001]
...
"#]]);
}

// Minimization tells failures apart by which isolated calls reverted after their assertions, keeps
// the counterexample unshrunk when its replay differs from the campaign, and only removes calls,
// which leaves a single call, when a replay skips effects outside the EVM.
#[forgetest_init]
fn invariant_minimization_preserves_failure_identity(prj: _, cmd: _) {
    prj.update_config(|config| {
        config.assertions_revert = false;
        config.invariant.runs = 1;
        config.invariant.depth = 1;
        config.invariant.dictionary.dictionary_weight = 0;
    });
    prj.add_test(
        "FailureIdentity.t.sol",
        r#"
import "forge-std/Test.sol";

contract Gate {
    uint256 public x;
    bool public touched;
    function set(uint256 value) external { x = value; touched = true; }
}

abstract contract GateTest is Test {
    Gate gate;
    function setUp() public {
        gate = new Gate();
        targetContract(address(gate));
    }
}

contract Probe is Test {
    function check(uint256 x, bool a) public {
        assertEq(uint256(1), uint256(0), a ? "A" : "B");
        if ((x == 0) == a) revert();
    }
}

// Both assertions fail for every input, but zero would revert the frame of B instead of A.
contract LiveCallTest is GateTest {
    Probe probe = new Probe();
    function invariant_live() public {
        if (!gate.touched()) return;
        try probe.check(gate.x(), true) {} catch {}
        try probe.check(gate.x(), false) {} catch {}
    }
}

// The campaign only fails for nonzero inputs, while replays fail the same way from another site.
contract ReplayDriftTest is GateTest {
    function invariant_drift() public {
        if (!gate.touched()) return;
        if (!vm.envOr("FOUNDRY_TEST_INVARIANT_REPLAY_DRIFT", false)) {
            vm.setEnv("FOUNDRY_TEST_INVARIANT_REPLAY_DRIFT", "true");
            if (gate.x() != 0) vm.assertEq(uint256(1), uint256(0), "same");
        } else {
            vm.assertEq(uint256(1), uint256(0), "same");
        }
    }
}

contract ExpectProbe is Test {
    function check(uint256 x, uint256 expected) public { vm.assertTrue(x == expected, "probe"); }
}

contract ExpectWrapper {
    ExpectProbe probe;
    uint256 expected;
    constructor(ExpectProbe target, uint256 value) { probe = target; expected = value; }
    function check(uint256 x) external { probe.check(x, expected); }
}

// Replays fail the same assertion of the probe through another wrapper with the same outcome.
contract ProbeDriftTest is GateTest {
    ExpectProbe probe = new ExpectProbe();
    ExpectWrapper[2] wrappers = [new ExpectWrapper(probe, 0), new ExpectWrapper(probe, 1)];
    function invariant_probe_drift() public {
        if (!gate.touched()) return;
        uint256 i = vm.envOr("FOUNDRY_TEST_INVARIANT_PROBE_DRIFT", uint256(0));
        vm.setEnv("FOUNDRY_TEST_INVARIANT_PROBE_DRIFT", "1");
        wrappers[i].check(gate.x());
    }
}

// Replays fail another way, and once they did, so does the empty sequence.
contract PhaseProbeTest is GateTest {
    function invariant_phase() public {
        uint256 phase = vm.envOr("FOUNDRY_TEST_INVARIANT_PHASE", uint256(0));
        if (phase >= 2) revert("phase");
        if (!gate.touched()) return;
        vm.setEnv("FOUNDRY_TEST_INVARIANT_PHASE", phase == 0 ? "1" : "2");
        revert(phase == 0 ? "first" : "second");
    }
}

// Only the first replay fails like the campaign, and once later ones did not, the empty sequence
// fails as well.
contract FinalCheckTest is GateTest {
    function invariant_final_check() public {
        uint256 phase = vm.envOr("FOUNDRY_TEST_INVARIANT_FINAL_CHECK", uint256(0));
        if (!gate.touched()) {
            if (phase >= 3) revert("phase");
            return;
        }
        vm.setEnv("FOUNDRY_TEST_INVARIANT_FINAL_CHECK", vm.toString(phase + 1));
        if (phase >= 2) revert("later");
        revert("first");
    }
}

contract EnvGate is Test {
    uint256 public x;
    function set(uint256 value) external {
        x = value;
        vm.setEnv("FOUNDRY_TEST_INVARIANT_HOST_HANDOFF", value >= 1000 ? "true" : "false");
    }
}

// Replays skip the handler's `vm.setEnv`, so the invariant reads the campaign's value, which a
// small input would not have set.
contract HostHandoffTest is Test {
    EnvGate gate;
    function setUp() public {
        gate = new EnvGate();
        targetContract(address(gate));
    }
    function invariant_handoff() public {
        bool big = vm.envOr("FOUNDRY_TEST_INVARIANT_HOST_HANDOFF", false);
        vm.assertFalse(big && gate.x() > 0, "big input");
    }
}

// The invariant's skipped `vm.setEnv` runs on a discarded copy of the inspector, and must still
// leave `afterInvariant` unidentified.
contract HostAfterInvariantTest is GateTest {
    function invariant_handoff() public {
        vm.setEnv("FOUNDRY_TEST_INVARIANT_AFTER_HANDOFF", gate.x() >= 1000 ? "true" : "false");
    }
    function afterInvariant() public {
        bool big = vm.envOr("FOUNDRY_TEST_INVARIANT_AFTER_HANDOFF", false);
        vm.assertFalse(big && gate.x() > 0, "big input");
    }
}

contract StepHandler {
    uint256 public count;
    uint256 public first;
    function step(uint256 x) external {
        if (count == 0) first = x;
        count++;
    }
}

abstract contract StepTest is Test {
    StepHandler handler;
    function setUp() public {
        handler = new StepHandler();
        targetContract(address(handler));
    }
}

// The check between the calls sets the variable for the campaign's large first input, and the
// final check reads it, so smaller inputs would pass.
contract IntermediateHostTest is StepTest {
    function invariant_intermediate() public {
        if (handler.count() == 1) {
            vm.setEnv("FOUNDRY_TEST_INVARIANT_INTERMEDIATE", handler.first() >= 1000 ? "true" : "false");
        }
        if (handler.count() >= 2) {
            require(!vm.envOr("FOUNDRY_TEST_INVARIANT_INTERMEDIATE", false), "intermediate host state");
        }
    }
}

// The check between the calls sets the variable only for a small first input, which then fails
// another way.
contract IntermediateSmallHostTest is StepTest {
    function invariant_intermediate_small() public {
        if (handler.count() == 1 && handler.first() < 1000) {
            vm.setEnv("FOUNDRY_TEST_INVARIANT_INTERMEDIATE_SMALL", "true");
        }
        if (handler.count() >= 2) {
            require(!vm.envOr("FOUNDRY_TEST_INVARIANT_INTERMEDIATE_SMALL", false), "small");
            revert("two calls");
        }
    }
}

// With `check_interval = 0` the campaign checks only after the last call, so only the effect of
// the other invariant's last check limits minimization.
contract IntervalHostTest is StepTest {
    function invariant_a_other() public {
        if (handler.count() == 1 && handler.first() < 1000) {
            vm.setEnv("FOUNDRY_TEST_INVARIANT_INTERVAL_BETWEEN", "true");
        }
        if (handler.count() == 2 && handler.first() < 10) {
            vm.setEnv("FOUNDRY_TEST_INVARIANT_INTERVAL_LAST", "true");
        }
    }
    function invariant_b_target() public view {
        require(handler.count() < 2, "two calls");
    }
}

// The campaign stops checking an invariant once it breaks, here in the initial state, so its later
// `vm.setEnv` must not leave the target to call removal, which would report the target's reason
// for the second call alone, which fails another way.
contract BrokenHostTest is StepTest {
    function invariant_a_broken() public {
        if (handler.count() == 0) revert("initially broken");
        vm.setEnv("FOUNDRY_TEST_INVARIANT_BROKEN_HOST", "true");
    }
    function invariant_b_target() public view {
        if (handler.count() >= 2) revert("target failure");
        if (handler.count() == 1 && handler.first() % 2 == 0 && handler.first() != 0) {
            revert("different failure");
        }
    }
}
"#,
    );

    prj.update_config(|config| config.isolate = true);
    cmd.forge_fuse()
        .args(["test", "--fuzz-seed", "1", "--mc", "LiveCallTest"])
        .assert_failure()
        .stdout_eq(str![[r#"
...
	[Sequence] (original: 1, shrunk: 1)
		sender=[..] calldata=set(uint256) args=[1]
...
"#]]);

    // The replays drifted from the campaign, or skipped effects outside the EVM so that only call
    // removal applies, so the original call stays.
    prj.update_config(|config| config.isolate = false);
    for contract in ["ReplayDriftTest", "ProbeDriftTest", "HostHandoffTest"] {
        cmd.forge_fuse()
            .args(["test", "--fuzz-seed", "1", "--mc", contract])
            .assert_failure()
            .stdout_eq(str![[r#"
...
	[Sequence] (original: 1, shrunk: 1)
		sender=[..] calldata=set(uint256) args=[580941973555059668566857299413718168208629078518665098370115901368133 [5.809e68]]
...
"#]]);
    }
    cmd.forge_fuse()
        .args(["test", "--fuzz-seed", "1", "--mc", "HostAfterInvariantTest"])
        .assert_failure()
        .stdout_eq(str![[r#"
...
[FAIL: big input]
	[Sequence] (original: 1, shrunk: 1)
		sender=[..] calldata=set(uint256) args=[580941973555059668566857299413718168208629078518665098370115901368133 [5.809e68]]
...
"#]]);
    cmd.forge_fuse()
        .args(["test", "--fuzz-seed", "1", "--mc", "PhaseProbeTest"])
        .assert_failure()
        .stdout_eq(str![[r#"
...
[FAIL: first]
	[Sequence] (original: 1, shrunk: 1)
		sender=[..] calldata=set(uint256) args=[580941973555059668566857299413718168208629078518665098370115901368133 [5.809e68]]
...
"#]]);

    // Replays run the invariant checks between calls too. The original stays when the campaign's
    // checks had effects outside the EVM, and minimized inputs must not give them such effects.
    prj.update_config(|config| config.invariant.depth = 2);
    cmd.forge_fuse()
        .args(["test", "--fuzz-seed", "1", "--mc", "IntermediateHostTest"])
        .assert_failure()
        .stdout_eq(str![[r#"
...
[FAIL: intermediate host state]
	[Sequence] (original: 2, shrunk: 2)
		sender=[..] calldata=step(uint256) args=[580941973555059668566857299413718168208629078518665098370115901368133 [5.809e68]]
		sender=[..] calldata=step(uint256) args=[183512565837085403808314893199340347154721310622419012939817433120674 [1.835e68]]
...
"#]]);
    cmd.forge_fuse()
        .args(["test", "--fuzz-seed", "1", "--mc", "IntermediateSmallHostTest"])
        .assert_failure()
        .stdout_eq(str![[r#"
...
[FAIL: two calls]
	[Sequence] (original: 2, shrunk: 2)
		sender=[..] calldata=step(uint256) args=[1000]
		sender=[..] calldata=step(uint256) args=[0]
...
"#]]);
    prj.update_config(|config| config.invariant.check_interval = 0);
    cmd.forge_fuse()
        .args(["test", "--fuzz-seed", "1", "--mc", "IntervalHostTest"])
        .assert_failure()
        .stdout_eq(str![[r#"
...
[FAIL: two calls] invariant_b_target
	[Sequence] (original: 2, shrunk: 2)
		sender=[..] calldata=step(uint256) args=[10]
		sender=[..] calldata=step(uint256) args=[0]
...
"#]]);
    prj.update_config(|config| config.invariant.check_interval = 1);
    cmd.forge_fuse()
        .args(["test", "--fuzz-seed", "1", "--mc", "BrokenHostTest"])
        .assert_failure()
        .stdout_eq(str![[r#"
...
[FAIL: target failure] invariant_b_target
	[Sequence] (original: 2, shrunk: 2)
		sender=[..] calldata=step(uint256) args=[0]
		sender=[..] calldata=step(uint256) args=[0]
...
"#]]);
    prj.update_config(|config| config.invariant.depth = 1);

    // The final check of the minimized sequence fails another way, so the original stays.
    prj.update_config(|config| config.invariant.shrink_run_limit = 1);
    cmd.forge_fuse()
        .args(["test", "--fuzz-seed", "1", "--mc", "FinalCheckTest"])
        .assert_failure()
        .stdout_eq(str![[r#"
...
[FAIL: first]
	[Sequence] (original: 1, shrunk: 1)
		sender=[..] calldata=set(uint256) args=[580941973555059668566857299413718168208629078518665098370115901368133 [5.809e68]]
...
"#]]);
}

// A failure that cannot be identified, here because of a snapshot restore or a replay that skips
// `vm.unixTime`, even where that makes it fail elsewhere or pass, is still shrunk by removing
// calls.
#[forgetest_init]
fn invariant_unidentified_failure_still_shrinks(prj: _, cmd: _) {
    prj.update_config(|config| {
        config.invariant.runs = 1;
        config.invariant.depth = 50;
    });
    prj.add_test(
        "Unidentified.t.sol",
        r#"
import "forge-std/Test.sol";

contract Handler {
    bool public a;
    bool public b;
    function setA() external { a = true; }
    function setB() external { b = true; }
    function noise1() external {}
    function noise2() external {}
    function noise3() external {}
    function noise4() external {}
}

contract UnidentifiedTest is Test {
    Handler handler;
    function setUp() public {
        handler = new Handler();
        targetContract(address(handler));
    }
    function invariant_unidentified() public {
        vm.revertToState(vm.snapshotState());
        require(!(handler.a() && handler.b()), "both set");
    }
}

contract ClockTest is Test {
    Handler handler;
    function setUp() public {
        handler = new Handler();
        targetContract(address(handler));
    }
    function invariant_clock() public {
        require(vm.unixTime() > 0);
        require(!(handler.a() && handler.b()), "both set");
    }
}

contract ClockHandler is Handler, Test {
    function setClockA() external {
        require(vm.unixTime() > 0);
        this.setA();
    }
}

// Replays revert in the handler that reads the clock, before the invariant fails.
contract ClockHandlerTest is Test {
    ClockHandler handler;
    function setUp() public {
        handler = new ClockHandler();
        targetContract(address(handler));
        bytes4[] memory selectors = new bytes4[](6);
        selectors[0] = ClockHandler.setClockA.selector;
        selectors[1] = Handler.setB.selector;
        selectors[2] = Handler.noise1.selector;
        selectors[3] = Handler.noise2.selector;
        selectors[4] = Handler.noise3.selector;
        selectors[5] = Handler.noise4.selector;
        targetSelector(FuzzSelector(address(handler), selectors));
    }
    /// forge-config: default.invariant.fail-on-revert = true
    function invariant_clock_handler() public view {
        require(!(handler.a() && handler.b()), "both set");
    }
}

// Replays ignore the handler's revert, so the invariant passes.
/// forge-config: default.invariant.fail-on-revert = false
contract ClockHandlerRevertsIgnoredTest is ClockHandlerTest {}
"#,
    );
    for contract in
        ["UnidentifiedTest", "ClockTest", "ClockHandlerTest", "ClockHandlerRevertsIgnoredTest"]
    {
        cmd.forge_fuse()
            .args(["test", "--fuzz-seed", "1", "--mc", contract])
            .assert_failure()
            .stdout_eq(str![[r#"
...
[FAIL: both set]
	[Sequence] (original: [..], shrunk: 2)
...
"#]]);
    }
}

#[forgetest_init]
fn invariant_minimizes_handler_revert_with_hash_coverage(prj: _, cmd: _) {
    prj.update_config(|config| {
        config.invariant.runs = 1;
        config.invariant.depth = 1;
        config.invariant.fail_on_revert = true;
        config.invariant.dictionary.dictionary_weight = 0;
        config.invariant.corpus.show_edge_coverage = true;
        config.invariant.corpus.evm_edge_coverage_collision_free = false;
    });
    prj.add_test(
        "HandlerRevert.t.sol",
        r#"
import "forge-std/Test.sol";

contract Handler {
    function step(uint256 x) external { require(x == 0, "nonzero"); }
}
contract HandlerRevertTest is Test {
    function setUp() public { targetContract(address(new Handler())); }
    function invariant_noop() public pure {}
}
contract ValueHandler {
    uint256 public x;
    function step(uint256 value) external { x = value; }
}
contract PredicateRevertTest is Test {
    ValueHandler handler;
    function setUp() public {
        handler = new ValueHandler();
        targetContract(address(handler));
    }
    function invariant_value() public view { require(handler.x() == 0, "nonzero"); }
}
"#,
    );
    for contract in ["HandlerRevertTest", "PredicateRevertTest"] {
        cmd.forge_fuse()
            .args(["test", "--fuzz-seed", "1", "--mc", contract])
            .assert_failure()
            .stdout_eq(str![[r#"
...
[FAIL: nonzero]
	[Sequence] (original: 1, shrunk: 1)
		sender=[..] calldata=step(uint256) args=[1]
...
"#]]);
    }
}

// Without a shrink budget, the failing sequence is only replayed once to report it.
#[forgetest_init]
fn invariant_minimization_respects_shrink_budget(prj: _, cmd: _) {
    prj.update_config(|config| {
        config.fs_permissions.add(PathPermission::read_write("./"));
        config.invariant.runs = 1;
        config.invariant.depth = 1;
        config.invariant.shrink_run_limit = 0;
    });
    prj.add_test(
        "ShrinkBudget.t.sol",
        r#"
import "forge-std/Test.sol";

contract Gate {
    bool public touched;
    function set(uint256) external { touched = true; }
}

contract ShrinkBudgetTest is Test {
    Gate gate;
    function setUp() public { gate = new Gate(); }
    function invariant_write() public {
        if (!gate.touched()) return;
        vm.writeLine("runs.txt", "run");
        assertTrue(false);
    }
}
"#,
    );

    // The campaign and the reported replay.
    cmd.args(["test", "--fuzz-seed", "1"]).assert_failure();
    assert_eq!(std::fs::read_to_string(prj.root().join("runs.txt")).unwrap(), "run\nrun\n");
}

// A minimized sender sends at most its balance, and the counterexample reports what was sent.
#[forgetest]
fn invariant_minimization_reports_sent_value(prj: _, cmd: _) {
    prj.update_config(|config| {
        config.optimizer = Some(true);
        config.invariant.runs = 1;
        config.invariant.depth = 1;
        config.invariant.shrink_run_limit = 2;
        config.invariant.dictionary.dictionary_weight = 100;
        config.invariant.corpus.payable_value_weight = 100;
    });
    prj.add_test(
        "SentValue.t.sol",
        r#"
interface Vm {
    function deal(address, uint256) external;
    function assertFalse(bool) external;
}

contract Gate {
    bool public touched;
    function touch() external payable { touched = true; }
}

contract SentValueTest {
    Vm constant vm = Vm(address(uint160(uint256(keccak256("hevm cheat code")))));
    Gate gate;
    function setUp() public {
        gate = new Gate();
        vm.deal(0x1804c8AB1F12E6bbf3894d4083f33e07309d1f38, 1000);
        vm.deal(address(gate), 1000);
        vm.deal(address(this), 1000);
    }
    function targetContracts() public view returns (address[] memory targets) {
        targets = new address[](1);
        targets[0] = address(gate);
    }
    function invariant_touch() public { vm.assertFalse(gate.touched()); }
}
"#,
    );

    cmd.args(["test", "--fuzz-seed", "9", "-vvvv"]).assert_failure().stdout_eq(str![[r#"
...
		sender=0x1804c8AB1F12E6bbf3894d4083f33e07309d1f38 addr=[..] value=1000 calldata=touch() args=[]
...
  [..] Gate::touch{value: 1000}()
...
"#]]);
}

// A single call that the failure does not need is removed.
#[forgetest_init]
fn invariant_minimization_removes_single_call(prj: _, cmd: _) {
    prj.update_config(|config| {
        config.invariant.runs = 1;
        config.invariant.depth = 1;
    });
    prj.add_test(
        "AfterInvariantRevert.t.sol",
        r#"
import "forge-std/Test.sol";

contract Noop {
    function touch(uint256) external {}
}

contract AfterInvariantRevertTest is Test {
    function setUp() public { targetContract(address(new Noop())); }
    function invariant_ok() public {}
    function afterInvariant() public { revert("always"); }
}
"#,
    );

    cmd.args(["test", "--fuzz-seed", "1"]).assert_failure().stdout_eq(str![[r#"
...
[FAIL: always]
	[Sequence] (original: 1, shrunk: 0)
...
"#]]);
}

// Checks whose result cannot have changed are skipped. A change that is not a write to storage the
// invariant loaded still has to run it again.
#[forgetest_init]
fn invariant_checked_after_change_outside_storage(prj: _, cmd: _) {
    prj.update_config(|config| {
        config.invariant.runs = 1;
        config.invariant.depth = 10;
        config.invariant.shrink_run_limit = 0;
    });
    prj.add_test(
        "Changes.t.sol",
        r#"
import "forge-std/Test.sol";

contract Value {
    function get() external pure returns (uint256) { return 1; }
}

contract OtherValue {
    function get() external pure returns (uint256) { return 2; }
}

abstract contract ChangeTest is Test {
    address constant ACCOUNT = address(0x1234);
    uint256 steps;
    Value value = new Value();

    function setUp() public {
        targetContract(address(this));
        bytes4[] memory selectors = new bytes4[](1);
        selectors[0] = this.step.selector;
        targetSelector(FuzzSelector(address(this), selectors));
    }

    // The invariant held, and nothing changed, for a few calls before the one that breaks it.
    function step() external {
        if (++steps == 5) change();
    }

    function change() internal virtual;
}

contract BalanceTest is ChangeTest {
    function change() internal override { vm.deal(ACCOUNT, 1); }
    function invariant_balance() public view { require(ACCOUNT.balance == 0, "changed"); }
}

contract ChainIdTest is ChangeTest {
    function change() internal override { vm.chainId(1); }
    function invariant_chainId() public view { require(block.chainid != 1, "changed"); }
}

contract CodeTest is ChangeTest {
    function change() internal override { vm.etch(address(value), type(OtherValue).runtimeCode); }
    function invariant_code() public view { require(value.get() == 1, "changed"); }
}

contract IsolatedCallTest is ChangeTest {
    uint256 slot;
    function change() internal override { slot = 1; }
    function load() external view {
        uint256 value = slot;
        assembly {
            mstore(0, value)
            revert(0, 32)
        }
    }
    // Only a reverted call within the isolated one loads the slot, also while the invariant holds.
    function tryLoad() external returns (uint256) {
        (, bytes memory value) = address(this).call(abi.encodeCall(this.load, ()));
        return abi.decode(value, (uint256));
    }
    function invariant_isolatedCall() public { require(this.tryLoad() == 0, "changed"); }
}

contract MockTest is ChangeTest {
    function change() internal override {
        vm.mockCall(address(value), abi.encodeCall(Value.get, ()), abi.encode(2));
    }
    function invariant_mock() public view { require(value.get() == 1, "changed"); }
}

contract NonceTest is ChangeTest {
    function change() internal override { new Value(); }
    function invariant_nonce() public {
        require(address(new Value()) == vm.computeCreateAddress(address(this), 2), "changed");
    }
}

contract TimeTest is ChangeTest {
    function change() internal override { vm.warp(block.timestamp + 1 days); }
    function invariant_time() public view { require(block.timestamp < 1 days, "changed"); }
}
"#,
    );

    cmd.args(["test", "--fuzz-seed", "1", "-j1"]).assert_failure().stdout_eq(str![[r#"
...
Encountered 1 failing test in test/Changes.t.sol:BalanceTest
[FAIL: changed]
...
 invariant_balance() (runs: 1, calls: 5, reverts: 0)

Encountered 1 failing test in test/Changes.t.sol:ChainIdTest
[FAIL: changed]
...
 invariant_chainId() (runs: 1, calls: 5, reverts: 0)

Encountered 1 failing test in test/Changes.t.sol:CodeTest
[FAIL: changed]
...
 invariant_code() (runs: 1, calls: 5, reverts: 0)

Encountered 1 failing test in test/Changes.t.sol:IsolatedCallTest
[FAIL: changed]
...
 invariant_isolatedCall() (runs: 1, calls: 5, reverts: 0)

Encountered 1 failing test in test/Changes.t.sol:MockTest
[FAIL: changed]
...
 invariant_mock() (runs: 1, calls: 5, reverts: 0)

Encountered 1 failing test in test/Changes.t.sol:NonceTest
[FAIL: changed]
...
 invariant_nonce() (runs: 1, calls: 5, reverts: 0)

Encountered 1 failing test in test/Changes.t.sol:TimeTest
[FAIL: changed]
...
 invariant_time() (runs: 1, calls: 5, reverts: 0)

Encountered a total of 7 failing tests, 0 tests succeeded
...
"#]]);
}

// Two blocks of the same chain are two forks with their own state.
#[forgetest_init]
async fn invariant_checked_after_fork_switch(prj: _, cmd: _) {
    let (api, handle) = spawn(NodeConfig::test()).await;
    api.mine_one().await.unwrap();
    api.anvil_set_balance(address!("0x0000000000000000000000000000000000001234"), U256::from(1))
        .await
        .unwrap();

    prj.update_config(|config| {
        config.invariant.runs = 1;
        config.invariant.depth = 10;
        config.invariant.shrink_run_limit = 0;
    });
    prj.add_test(
        "ForkSwitch.t.sol",
        r#"
import "forge-std/Test.sol";

contract ForkSwitchTest is Test {
    uint256 steps;
    uint256 changed;

    function setUp() public {
        string memory url = vm.envString("INVARIANT_RPC_URL");
        changed = vm.createFork(url, 1);
        vm.createSelectFork(url, uint256(0));
        targetContract(address(this));
        bytes4[] memory selectors = new bytes4[](1);
        selectors[0] = this.step.selector;
        targetSelector(FuzzSelector(address(this), selectors));
    }

    function step() external {
        if (++steps == 5) vm.selectFork(changed);
    }

    function invariant_balance() public view {
        require(address(0x1234).balance == 0, "changed");
    }
}
"#,
    );

    cmd.env("INVARIANT_RPC_URL", handle.http_endpoint());
    cmd.args(["test", "--fuzz-seed", "1"]).assert_failure().stdout_eq(str![[r#"
...
[FAIL: changed]
...
 invariant_balance() (block: 1) (runs: 1, calls: 5, reverts: 0)
...
"#]]);
}

// Only the code of a contract on the fork holds the value that breaks the invariant.
#[forgetest_init]
async fn invariant_collects_constants_of_forked_code(prj: _, cmd: _) {
    let (api, handle) = spawn(NodeConfig::test()).await;
    // Stores 1 in slot 0 if the calldata is 0xc0ffee254729296a.
    api.anvil_set_code(
        address!("0x0000000000000000000000000000000000001234"),
        bytes!("60003567c0ffee254729296a14601157005b600160005500"),
    )
    .await
    .unwrap();

    prj.update_config(|config| {
        config.invariant.runs = 1;
        config.invariant.depth = 1000;
        config.invariant.shrink_run_limit = 0;
    });
    prj.add_test(
        "ForkConstants.t.sol",
        r#"
import "forge-std/Test.sol";

contract Handler {
    function open(uint256[32] calldata keys) external {
        for (uint256 i; i < keys.length; i++) {
            (bool success,) = address(0x1234).call(abi.encode(keys[i]));
            require(success);
        }
    }
}

contract ForkConstantsTest is Test {
    function setUp() public {
        vm.createSelectFork(vm.envString("INVARIANT_RPC_URL"));
        targetContract(address(new Handler()));
    }

    function invariant_closed() public view {
        require(vm.load(address(0x1234), 0) == 0, "opened");
    }
}
"#,
    );

    cmd.env("INVARIANT_RPC_URL", handle.http_endpoint());
    cmd.args(["test", "--fuzz-seed", "1"]).assert_failure().stdout_eq(str![[r#"
...
[FAIL: opened]
...
"#]]);
}
