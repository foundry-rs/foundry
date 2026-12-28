use super::*;
use foundry_test_utils::util::OTHER_SOLC_VERSION;

#[forgetest]
fn filters(prj: _, cmd: _) {
    prj.insert_vm();
    prj.insert_ds_test();
    prj.update_config(|config| {
        config.invariant.runs = 50;
        config.invariant.depth = 10;
    });

    prj.add_test(
        "ExcludeContracts.t.sol",
        r#"
import { DSTest as Test } from "src/test.sol";

contract Hello {
    bool public world = true;

    function change() public {
        world = false;
    }
}

contract ExcludeContracts is Test {
    Hello hello;

    function setUp() public {
        hello = new Hello();
        new Hello();
    }

    function excludeContracts() public view returns (address[] memory) {
        address[] memory addrs = new address[](1);
        addrs[0] = address(hello);
        return addrs;
    }

    function invariantTrueWorld() public {
        require(hello.world() == true, "false world");
    }
}
"#,
    );

    prj.add_test(
        "ExcludeSelectors.t.sol",
        r#"
import { DSTest as Test } from "src/test.sol";

struct FuzzSelector {
    address addr;
    bytes4[] selectors;
}

contract Hello {
    bool public world = false;

    function change() public {
        world = true;
    }

    function real_change() public {
        world = false;
    }
}

contract ExcludeSelectors is Test {
    Hello hello;

    function setUp() public {
        hello = new Hello();
    }

    function excludeSelectors() public view returns (FuzzSelector[] memory) {
        FuzzSelector[] memory targets = new FuzzSelector[](1);
        bytes4[] memory selectors = new bytes4[](1);
        selectors[0] = Hello.change.selector;
        targets[0] = FuzzSelector(address(hello), selectors);
        return targets;
    }

    function invariantFalseWorld() public {
        require(hello.world() == false, "true world");
    }
}
"#,
    );

    prj.add_test(
        "ExcludeSenders.t.sol",
        r#"
import { DSTest as Test } from "src/test.sol";

contract Hello {
    address seed_address = address(0xdeadbeef);
    bool public world = true;

    function changeBeef() public {
        require(msg.sender == address(0xdeadbeef));
        world = false;
    }

    // address(0) should be automatically excluded
    function change0() public {
        require(msg.sender == address(0));
        world = false;
    }
}

contract ExcludeSenders is Test {
    Hello hello;

    function setUp() public {
        hello = new Hello();
    }

    function excludeSenders() public view returns (address[] memory) {
        address[] memory addrs = new address[](1);
        addrs[0] = address(0xdeadbeef);
        return addrs;
    }

    // Tests clashing. Exclusion takes priority.
    function targetSenders() public view returns (address[] memory) {
        address[] memory addrs = new address[](1);
        addrs[0] = address(0xdeadbeef);
        return addrs;
    }

    function invariantTrueWorld() public {
        require(hello.world() == true, "false world");
    }
}
"#,
    );

    prj.add_test(
        "TargetContracts.t.sol",
        r#"
import { DSTest as Test } from "src/test.sol";

contract Hello {
    bool public world = true;

    function change() public {
        world = false;
    }
}

contract TargetContracts is Test {
    Hello hello1;
    Hello hello2;

    function setUp() public {
        hello1 = new Hello();
        hello2 = new Hello();
    }

    function targetContracts() public view returns (address[] memory) {
        address[] memory addrs = new address[](1);
        addrs[0] = address(hello1);
        return addrs;
    }

    function invariantTrueWorld() public {
        require(hello2.world() == true, "false world");
    }
}
"#,
    );

    prj.add_test(
        "TargetInterfacesAbi.t.sol",
        "interface IChangeWorld { function changeWorld() external; }",
    );
    prj.add_test(
        "TargetInterfaces.t.sol",
        r#"
import { DSTest as Test } from "src/test.sol";

struct FuzzInterface {
    address target;
    string[] artifacts;
}

contract Hello {
    bool public world;

    function changeWorld() external {
        world = true;
    }
}

interface IHello {
    function world() external view returns (bool);
}

contract HelloProxy {
    address internal immutable _implementation;

    constructor(address implementation_) {
        _implementation = implementation_;
    }

    function _delegate(address implementation) internal {
        assembly {
            calldatacopy(0, 0, calldatasize())

            let result := delegatecall(gas(), implementation, 0, calldatasize(), 0, 0)

            returndatacopy(0, 0, returndatasize())

            switch result
            case 0 { revert(0, returndatasize()) }
            default { return(0, returndatasize()) }
        }
    }

    fallback() external payable {
        _delegate(_implementation);
    }
}

contract TargetWorldInterfaces is Test {
    IHello proxy;

    function setUp() public {
        Hello hello = new Hello();
        proxy = IHello(address(new HelloProxy(address(hello))));
    }

    function targetInterfaces() public view returns (FuzzInterface[] memory) {
        FuzzInterface[] memory targets = new FuzzInterface[](1);

        string[] memory artifacts = new string[](2);
        artifacts[0] = "IHello";
        artifacts[1] = "test/TargetInterfacesAbi.t.sol:IChangeWorld";

        targets[0] = FuzzInterface(address(proxy), artifacts);

        return targets;
    }

    function invariantTrueWorld() public {
        require(proxy.world() == false, "false world");
    }
}
"#,
    );

    prj.add_test(
        "TargetSelectors.t.sol",
        r#"
import { DSTest as Test } from "src/test.sol";

struct FuzzSelector {
    address addr;
    bytes4[] selectors;
}

contract Hello {
    bool public world = true;

    function change() public {
        world = true;
    }

    function real_change() public {
        world = false;
    }
}

contract TargetSelectors is Test {
    Hello hello;

    function setUp() public {
        hello = new Hello();
    }

    function targetSelectors() public view returns (FuzzSelector[] memory) {
        FuzzSelector[] memory targets = new FuzzSelector[](1);
        bytes4[] memory selectors = new bytes4[](1);
        selectors[0] = Hello.change.selector;
        targets[0] = FuzzSelector(address(hello), selectors);
        return targets;
    }

    function invariantTrueWorld() public {
        require(hello.world() == true, "false world");
    }
}
"#,
    );

    prj.add_test(
        "TargetSenders.t.sol",
        r#"
import { DSTest as Test } from "src/test.sol";

contract Hello {
    bool public world = true;

    function change() public {
        require(msg.sender == address(0xdeadbeef));
        world = false;
    }
}

contract TargetSenders is Test {
    Hello hello;

    function setUp() public {
        hello = new Hello();
    }

    function targetSenders() public view returns (address[] memory) {
        address[] memory addrs = new address[](1);
        addrs[0] = address(0xdeadbeef);
        return addrs;
    }

    function invariantTrueWorld() public {
        require(hello.world() == true, "false world");
    }
}
"#,
    );

    prj.add_test(
        "ExcludeArtifacts.t.sol",
        r#"
import { DSTest as Test } from "src/test.sol";

// Will get automatically excluded. Otherwise it would throw error.
contract NoMutFunctions {
    function no_change() public pure {}
}

contract Excluded {
    bool public world = true;

    function change() public {
        world = false;
    }
}

contract Hello {
    bool public world = true;

    function change() public {
        world = false;
    }
}

contract ExcludeArtifacts is Test {
    Excluded excluded;

    function setUp() public {
        excluded = new Excluded();
        new Hello();
        new NoMutFunctions();
    }

    function excludeArtifacts() public returns (string[] memory) {
        string[] memory abis = new string[](1);
        abis[0] = "test/ExcludeArtifacts.t.sol:Excluded";
        return abis;
    }

    function invariantShouldPass() public {
        require(excluded.world() == true, "false world");
    }
}

contract TargetExcludedArtifact is ExcludeArtifacts {
    function targetArtifacts() public returns (string[] memory) {
        return excludeArtifacts();
    }
}

contract TargetReadOnlyArtifact is ExcludeArtifacts {
    function targetArtifacts() public pure returns (string[] memory targets) {
        targets = new string[](1);
        targets[0] = "NoMutFunctions";
    }
}
"#,
    );

    prj.add_test(
        "TargetArtifactSelectors2.t.sol",
        r#"
import { DSTest as Test } from "src/test.sol";

struct FuzzArtifactSelector {
    string artifact;
    bytes4[] selectors;
}

contract Parent {
    bool public should_be_true = true;
    address public child;

    function change() public {
        child = msg.sender;
        should_be_true = false;
    }

    function create() public {
        new Child();
    }
}

contract Child {
    Parent parent;
    bool public changed = false;

    constructor() {
        parent = Parent(msg.sender);
    }

    function change_parent() public {
        parent.change();
    }

    function tracked_change_parent() public {
        parent.change();
    }
}

contract TargetArtifactSelectors2 is Test {
    Parent parent;

    function setUp() public {
        parent = new Parent();
    }

    function targetArtifactSelectors() public returns (FuzzArtifactSelector[] memory) {
        FuzzArtifactSelector[] memory targets = new FuzzArtifactSelector[](2);
        bytes4[] memory selectors_child = new bytes4[](1);

        selectors_child[0] = Child.change_parent.selector;
        targets[0] = FuzzArtifactSelector(
            "test/TargetArtifactSelectors2.t.sol:Child", selectors_child
        );

        bytes4[] memory selectors_parent = new bytes4[](1);
        selectors_parent[0] = Parent.create.selector;
        targets[1] = FuzzArtifactSelector(
            "test/TargetArtifactSelectors2.t.sol:Parent", selectors_parent
        );
        return targets;
    }

    function invariantShouldFail() public {
        if (!parent.should_be_true()) {
            require(!Child(address(parent.child())).changed(), "should have not happened");
        }
        require(parent.should_be_true() == true, "it's false");
    }
}
"#,
    );

    prj.add_test(
        "TargetArtifactSelectors.t.sol",
        r#"
import { DSTest as Test } from "src/test.sol";

struct FuzzArtifactSelector {
    string artifact;
    bytes4[] selectors;
}

contract Hi {
    bool public world = true;

    function no_change() public {
        world = true;
    }

    function change() public {
        world = false;
    }
}

contract TargetArtifactSelectors is Test {
    Hi hello;

    function setUp() public {
        hello = new Hi();
    }

    // The explicit selector must still win when Hi is both targeted and excluded.
    function targetArtifacts() public pure returns (string[] memory targets) {
        targets = new string[](1);
        targets[0] = "Hi";
    }

    function excludeArtifacts() public pure returns (string[] memory) {
        return targetArtifacts();
    }

    function targetArtifactSelectors() public returns (FuzzArtifactSelector[] memory) {
        FuzzArtifactSelector[] memory targets = new FuzzArtifactSelector[](1);
        bytes4[] memory selectors = new bytes4[](1);
        selectors[0] = Hi.no_change.selector;
        targets[0] =
            FuzzArtifactSelector("test/TargetArtifactSelectors.t.sol:Hi", selectors);
        return targets;
    }

    function invariantShouldPass() public {
        require(hello.world() == true, "false world");
    }
}
"#,
    );

    prj.add_test(
        "TargetArtifacts.t.sol",
        r#"
import { DSTest as Test } from "src/test.sol";

contract Targeted {
    bool public world = true;

    function change() public {
        world = false;
    }
}

contract Hello {
    bool public world = true;

    function no_change() public {}
}

contract TargetArtifacts is Test {
    Targeted target1;
    Targeted target2;
    Hello hello;

    function setUp() public {
        target1 = new Targeted();
        target2 = new Targeted();
        hello = new Hello();
    }

    function targetArtifacts() public returns (string[] memory) {
        string[] memory abis = new string[](1);
        abis[0] = "test/TargetArtifacts.t.sol:Targeted";
        return abis;
    }

    function invariantShouldPass() public {
        require(target2.world() == true || target1.world() == true || hello.world() == true, "false world");
    }

    function invariantShouldFail() public {
        require(target2.world() == true || target1.world() == true, "false world");
    }
}
"#,
    );

    // Test ExcludeContracts
    assert_invariant(cmd.forge_fuse().args(["test", "--mc", "ExcludeContracts"]))
        .success()
        .stdout_eq(str![[r#"
...
Ran 1 test for test/ExcludeContracts.t.sol:ExcludeContracts
[PASS] invariantTrueWorld() ([RUNS])

[STATS]

Suite result: ok. 1 passed; 0 failed; 0 skipped; [ELAPSED]

Ran 1 test suite [ELAPSED]: 1 tests passed, 0 failed, 0 skipped (1 total tests)

"#]]);

    // Test ExcludeSelectors
    assert_invariant(cmd.forge_fuse().args(["test", "--mc", "ExcludeSelectors"]))
        .success()
        .stdout_eq(str![[r#"
...
Ran 1 test for test/ExcludeSelectors.t.sol:ExcludeSelectors
[PASS] invariantFalseWorld() ([RUNS])

[STATS]

Suite result: ok. 1 passed; 0 failed; 0 skipped; [ELAPSED]

Ran 1 test suite [ELAPSED]: 1 tests passed, 0 failed, 0 skipped (1 total tests)

"#]]);

    // Test ExcludeSenders
    assert_invariant(cmd.forge_fuse().args(["test", "--mc", "ExcludeSenders"]))
        .success()
        .stdout_eq(str![[r#"
...
Ran 1 test for test/ExcludeSenders.t.sol:ExcludeSenders
[PASS] invariantTrueWorld() ([RUNS])

[STATS]

Suite result: ok. 1 passed; 0 failed; 0 skipped; [ELAPSED]

Ran 1 test suite [ELAPSED]: 1 tests passed, 0 failed, 0 skipped (1 total tests)

"#]]);

    // Test TargetContracts
    assert_invariant(cmd.forge_fuse().args(["test", "--mc", "TargetContracts"]))
        .success()
        .stdout_eq(str![[r#"
...
Ran 1 test for test/TargetContracts.t.sol:TargetContracts
[PASS] invariantTrueWorld() ([RUNS])

[STATS]

Suite result: ok. 1 passed; 0 failed; 0 skipped; [ELAPSED]

Ran 1 test suite [ELAPSED]: 1 tests passed, 0 failed, 0 skipped (1 total tests)

"#]]);

    // The narrow filter and --rerun omit IChangeWorld even though IHello still resolves.
    let missing = str![[r#"
...
[FAIL: failed to set up invariant testing environment: Target interface `test/TargetInterfacesAbi.t.sol:IChangeWorld` for 0x[..] not found in the compiled artifacts. Import the interface directly in the invariant test.] invariantTrueWorld() (runs: 0, calls: 0, reverts: 0)
...
"#]];
    cmd.forge_fuse()
        .args(["test", "--match-path", "test/TargetInterfaces.t.sol"])
        .assert_failure()
        .stdout_eq(missing.clone());

    assert_invariant(cmd.forge_fuse().args(["test", "--match-path", "test/TargetInterfaces*"]))
        .failure()
        .stdout_eq(str![[r#"
...
Ran 1 test for test/TargetInterfaces.t.sol:TargetWorldInterfaces
[FAIL: false world]
	[SEQUENCE]
 invariantTrueWorld() ([RUNS])

[STATS]

Suite result: FAILED. 0 passed; 1 failed; 0 skipped; [ELAPSED]

Ran 1 test suite [ELAPSED]: 0 tests passed, 1 failed, 0 skipped (1 total tests)

Failing tests:
Encountered 1 failing test in test/TargetInterfaces.t.sol:TargetWorldInterfaces
[FAIL: false world]
	[SEQUENCE]
 invariantTrueWorld() ([RUNS])

Encountered a total of 1 failing tests, 0 tests succeeded

Tip: Run `forge test --rerun` to retry only the 1 failed test

[SEED] (use `--fuzz-seed` to reproduce)

"#]]);

    cmd.forge_fuse().args(["test", "--rerun"]).assert_failure().stdout_eq(missing);

    // Test TargetSelectors
    assert_invariant(cmd.forge_fuse().args(["test", "--mc", "TargetSelectors"]))
        .success()
        .stdout_eq(str![[r#"
...
Ran 1 test for test/TargetSelectors.t.sol:TargetSelectors
[PASS] invariantTrueWorld() ([RUNS])

[STATS]

Suite result: ok. 1 passed; 0 failed; 0 skipped; [ELAPSED]

Ran 1 test suite [ELAPSED]: 1 tests passed, 0 failed, 0 skipped (1 total tests)

"#]]);

    // Test TargetSenders (should fail)
    assert_invariant(cmd.forge_fuse().args(["test", "--mc", "TargetSenders"])).failure().stdout_eq(
        str![[r#"
...
Ran 1 test for test/TargetSenders.t.sol:TargetSenders
[FAIL: false world]
	[SEQUENCE]
 invariantTrueWorld() ([RUNS])

[STATS]

Suite result: FAILED. 0 passed; 1 failed; 0 skipped; [ELAPSED]

Ran 1 test suite [ELAPSED]: 0 tests passed, 1 failed, 0 skipped (1 total tests)

Failing tests:
Encountered 1 failing test in test/TargetSenders.t.sol:TargetSenders
[FAIL: false world]
	[SEQUENCE]
 invariantTrueWorld() ([RUNS])

Encountered a total of 1 failing tests, 0 tests succeeded

Tip: Run `forge test --rerun` to retry only the 1 failed test

[SEED] (use `--fuzz-seed` to reproduce)

"#]],
    );

    // Test ExcludeArtifacts
    assert_invariant(cmd.forge_fuse().args(["test", "--mc", "ExcludeArtifacts"]))
        .success()
        .stdout_eq(str![[r#"
...
Ran 1 test for test/ExcludeArtifacts.t.sol:ExcludeArtifacts
[PASS] invariantShouldPass() ([RUNS])

[STATS]

Suite result: ok. 1 passed; 0 failed; 0 skipped; [ELAPSED]

Ran 1 test suite [ELAPSED]: 1 tests passed, 0 failed, 0 skipped (1 total tests)

"#]]);

    // Filtering out the only targeted artifact must not cause Forge to fuzz Hello.
    for name in ["TargetExcludedArtifact", "TargetReadOnlyArtifact"] {
        cmd.forge_fuse().args(["test", "--mc", name]).assert_failure().stdout_eq(str![[r#"
...
[FAIL: failed to set up invariant testing environment: No contracts to fuzz.] invariantShouldPass() (runs: 0, calls: 0, reverts: 0)
...
"#]]);
    }

    // Test TargetArtifactSelectors2 (should fail)
    assert_invariant(cmd.forge_fuse().args(["test", "--mc", "TargetArtifactSelectors2"]))
        .failure()
        .stdout_eq(str![[r#"
...
Ran 1 test for test/TargetArtifactSelectors2.t.sol:TargetArtifactSelectors2
[FAIL: it's false]
	[SEQUENCE]
 invariantShouldFail() ([RUNS])

[STATS]

Suite result: FAILED. 0 passed; 1 failed; 0 skipped; [ELAPSED]

Ran 1 test suite [ELAPSED]: 0 tests passed, 1 failed, 0 skipped (1 total tests)

Failing tests:
Encountered 1 failing test in test/TargetArtifactSelectors2.t.sol:TargetArtifactSelectors2
[FAIL: it's false]
	[SEQUENCE]
 invariantShouldFail() ([RUNS])

Encountered a total of 1 failing tests, 0 tests succeeded

Tip: Run `forge test --rerun` to retry only the 1 failed test

[SEED] (use `--fuzz-seed` to reproduce)

"#]]);

    // Test TargetArtifactSelectors
    assert_invariant(cmd.forge_fuse().args(["test", "--mc", "^TargetArtifactSelectors$"]))
        .success()
        .stdout_eq(str![[r#"
...
Ran 1 test for test/TargetArtifactSelectors.t.sol:TargetArtifactSelectors
[PASS] invariantShouldPass() ([RUNS])

[STATS]

Suite result: ok. 1 passed; 0 failed; 0 skipped; [ELAPSED]

Ran 1 test suite [ELAPSED]: 1 tests passed, 0 failed, 0 skipped (1 total tests)

"#]]);

    // Test TargetArtifacts
    assert_invariant(cmd.forge_fuse().args(["test", "--mc", "^TargetArtifacts$"]))
        .failure()
        .stdout_eq(str![[r#"
...
Ran 1 test for test/TargetArtifacts.t.sol:TargetArtifacts
[FAIL: false world] invariantShouldFail
	[SEQUENCE]

TargetArtifacts invariants: 1/2 invariants broken
[FAIL: false world] invariantShouldFail
[PASS] invariantShouldPass
 TargetArtifacts invariants ([RUNS])

[STATS]

Suite result: FAILED. 0 passed; 1 failed; 0 skipped; [ELAPSED]

Ran 1 test suite [ELAPSED]: 0 tests passed, 1 failed, 0 skipped (1 total tests)

Failing tests:
Encountered 1 failing test in test/TargetArtifacts.t.sol:TargetArtifacts
[FAIL: false world] invariantShouldFail
	[SEQUENCE]

TargetArtifacts invariants: 1/2 invariants broken
[FAIL: false world] invariantShouldFail
[PASS] invariantShouldPass
 TargetArtifacts invariants ([RUNS])

Encountered a total of 1 failing tests, 0 tests succeeded

Tip: Run `forge test --rerun` to retry only the 1 failed test

[SEED] (use `--fuzz-seed` to reproduce)

"#]]);
}

// https://github.com/foundry-rs/foundry/issues/5625
// https://github.com/foundry-rs/foundry/issues/6166
// `Target.wrongSelector` is not called when handler added as `targetContract`
// `Target.wrongSelector` is called (and test fails) when no `targetContract` set
#[forgetest]
fn fuzzed_selected_targets(prj: _, cmd: _) {
    prj.insert_vm();
    prj.insert_ds_test();
    prj.update_config(|config| {
        config.invariant.depth = 10;
        config.invariant.fail_on_revert = true;
    });

    prj.add_test(
        "FuzzedTargetContracts.t.sol",
        r#"
import { DSTest as Test } from "src/test.sol";
import "src/Vm.sol";

contract Target {
    uint256 count;

    function wrongSelector() external {
        revert("wrong target selector called");
    }

    function goodSelector() external {
        count++;
    }
}

contract Handler is Test {
    function increment() public {
        Target(0x6B175474E89094C44Da98b954EedeAC495271d0F).goodSelector();
    }
}

contract ExplicitTargetContract is Test {
    Vm constant vm = Vm(HEVM_ADDRESS);
    Handler handler;

    function setUp() public {
        Target target = new Target();
        bytes memory targetCode = address(target).code;
        vm.etch(address(0x6B175474E89094C44Da98b954EedeAC495271d0F), targetCode);

        handler = new Handler();
    }

    function targetContracts() public view returns (address[] memory) {
        address[] memory addrs = new address[](1);
        addrs[0] = address(handler);
        return addrs;
    }

    function invariant_explicit_target() public {}
}

contract DynamicTargetContract is Test {
    Vm constant vm = Vm(HEVM_ADDRESS);
    Handler handler;

    function setUp() public {
        // Deployed here, `Target` would be a target without the call of the handler.
        vm.etch(address(0x6B175474E89094C44Da98b954EedeAC495271d0F), type(Target).runtimeCode);

        handler = new Handler();
    }

    function excludeContracts() public view returns (address[] memory addrs) {
        if (vm.envOr("EXCLUDE_TARGET", false)) {
            addrs = new address[](1);
            addrs[0] = address(0x6B175474E89094C44Da98b954EedeAC495271d0F);
        }
    }

    function invariant_dynamic_targets() public {}
}

contract ExcludedTargetContract is Test {
    Vm constant vm = Vm(HEVM_ADDRESS);
    Handler handler;

    function setUp() public {
        vm.etch(address(0x6B175474E89094C44Da98b954EedeAC495271d0F), type(Target).runtimeCode);

        handler = new Handler();
    }

    function excludeContracts() public pure returns (address[] memory) {
        address[] memory addrs = new address[](1);
        addrs[0] = address(0x6B175474E89094C44Da98b954EedeAC495271d0F);
        return addrs;
    }

    function invariant_excluded_target() public {}
}
"#,
    );

    assert_invariant(cmd.args(["test", "-j1"])).failure().stdout_eq(str![[r#"
...
[FAIL: wrong target selector called]
	[SEQUENCE]
 invariant_dynamic_targets() ([RUNS])
...
[PASS] invariant_excluded_target() ([RUNS])
...
[PASS] invariant_explicit_target() ([RUNS])
...

"#]]);

    // The persisted failure calls `Target`. It is not replayed when the contract is excluded.
    cmd.forge_fuse().args(["test", "--mt", "invariant_dynamic_targets"]);
    cmd.env("EXCLUDE_TARGET", "true");
    cmd.assert_with(&[
        ("[RUNS]", r"runs: \d+, calls: \d+, reverts: \d+"),
        (
            "[FAILURE_PATH]",
            r#""[^"]*/cache/invariant/failures/DynamicTargetContract/invariants/invariant_dynamic_targets""#,
        ),
    ])
    .success()
    .stderr_eq(str![[r#"
Warning: Failure from [FAILURE_PATH] file was ignored because invariant test settings have changed: excluded contracts changed

"#]])
    .stdout_eq(str![[r#"
...
[PASS] invariant_dynamic_targets() ([RUNS])
...
"#]]);
}

#[forgetest]
fn target_interfaces_multi_solc(prj: _, cmd: _) {
    // With AST output, this file also produces an artifact, but IWrite.errors isn't IWrite.
    prj.update_config(|config| config.ast = true);
    prj.add_source("IWrite.errors.sol", "error Oops();");

    // Two pinned importers give both interfaces versioned artifact names.
    prj.add_source(
        "Interfaces.sol",
        r#"
pragma solidity ^0.8.0;
interface IRead { function called() external view returns (bool); }
interface IWrite { function ping() external; }
"#,
    );
    prj.add_test(
        "Other.t.sol",
        &format!("pragma solidity ={OTHER_SOLC_VERSION}; import \"src/Interfaces.sol\";"),
    );
    prj.add_test(
        "Target.t.sol",
        r#"
import "src/Interfaces.sol";

contract Target is IRead, IWrite {
    struct FuzzInterface { address target; string[] artifacts; }
    bool public called;

    function ping() external { called = true; }

    function targetInterfaces() public view returns (FuzzInterface[] memory targets) {
        string[] memory artifacts = new string[](2);
        artifacts[0] = "src/Interfaces.sol:IRead";
        artifacts[1] = "IWrite";
        targets = new FuzzInterface[](1);
        targets[0] = FuzzInterface(address(this), artifacts);
    }

    function invariant_notCalled() public view {
        require(!called, "ping called");
    }
}
"#,
    );

    assert_invariant(cmd.arg("test")).failure().stdout_eq(str![[r#"
...
[FAIL: ping called]
	[SEQUENCE]
 invariant_notCalled() ([RUNS])
...
"#]]);
}

#[forgetest_init]
fn replay_respects_dynamic_target_filters(prj: _, cmd: _) {
    prj.add_test(
        "DynamicTargets.t.sol",
        r#"
import {Test} from "forge-std/Test.sol";

contract Child {
    function failCall() external { revert("unexpected child call"); }
}

contract Factory {
    function create() external { new Child(); }
}

contract DynamicTargets is Test {
    function setUp() public {
        Factory factory = new Factory();
        if (vm.envOr("TARGET_FACTORY", false)) targetContract(address(factory));
        if (vm.envOr("TARGET_ARTIFACT", false)) targetArtifact("Factory");
        if (vm.envOr("EXCLUDE_CHILD", false)) excludeArtifact("Child");
    }

    /// forge-config: default.invariant.runs = 8
    /// forge-config: default.invariant.depth = 20
    /// forge-config: default.invariant.fail_on_revert = true
    function invariant_dynamic_targets() public {}
}
"#,
    );

    let args = ["test", "-j1", "--fuzz-seed", "1"];
    cmd.args(args).assert_failure().stdout_eq(str![[r#"
...
[FAIL: unexpected child call]
...
"#]]);

    cmd.assert_failure().stderr_eq(str![[r#"
Warning: Replayed invariant failure from persisted file.[..]
...
"#]]);

    // Only the factory exists at setup. Each filter rules out the persisted call to the child.
    for filter in ["TARGET_FACTORY", "TARGET_ARTIFACT", "EXCLUDE_CHILD"] {
        cmd.forge_fuse().args(args).env(filter, "true");
        cmd.assert_success().stderr_eq(str![[r#"
Warning: Failure from [..] file was ignored because invariant test settings have changed: dynamic targets changed

"#]]).stdout_eq(str![[r#"
...
[PASS] invariant_dynamic_targets() (runs: 8, calls: 160, reverts: 0)
...
"#]]);
    }
}
