use forge_lint::{
    linter::Lint,
    sol::{self, SolLint},
};
use foundry_config::{
    DenyLevel, LintSeverity, LinterConfig, SolidityErrorCode,
    lint::{ContractException, LintSpecificConfig},
};
use foundry_test_utils::TestProject;
use solar::interface::diagnostics::JsonDiagnostic;
use std::fs;

mod geiger;

const SKIPPED_LINTS_WARNING: &str = "Warning: test and script files are only checked by `unsafe-cheatcode`, `environment-read-across-mutation`, `nested-call-after-expect-revert`; all other lints are skipped for files under the configured `test` and `script` directories\n";

const CONTRACT: &str = r#"
// SPDX-License-Identifier: MIT
pragma solidity ^0.8.0;

struct _PascalCaseInfo { uint256 a; }
uint256 constant screaming_snake_case_info = 0;

contract ContractWithLints {
    uint256 VARIABLE_MIXED_CASE_INFO;

    function incorrectShiftHigh() public pure {
        uint256 result = 8;
        assembly { result := shr(result, 8) }
    }
    function divideBeforeMultiplyMedium() public {
        (1 / 2) * 3;
    }
    function unoptimizedHashGas(uint256 a, uint256 b) public view {
        keccak256(abi.encodePacked(a, b));
    }
    function FUNCTION_MIXED_CASE_INFO() public { VARIABLE_MIXED_CASE_INFO = 1; }
}
"#;

const OTHER_CONTRACT: &str = r#"
// SPDX-License-Identifier: MIT
pragma solidity ^0.8.0;

// forge-lint: disable-next-line
import { ContractWithLints } from "./ContractWithLints.sol";

contract OtherContractWithLints {
    function functionMIXEDCaseInfo() public { uint256 x = 1; }
}
"#;

const ONLY_IMPORTS: &str = r#"
// SPDX-License-Identifier: MIT
pragma solidity ^0.8.0;

// forge-lint: disable-next-line
import { ContractWithLints } from "./ContractWithLints.sol";

import { _PascalCaseInfo } from "./ContractWithLints.sol";
import "./ContractWithLints.sol";

contract Dummy {
    bool foo;
}
"#;

const DEFAULT_INFO_LINTS_IMPORT: &str = r#"
// SPDX-License-Identifier: MIT
pragma solidity ^0.8.0;

contract UnusedSymbol {}
"#;

const DEFAULT_INFO_LINTS: &str = r#"
// SPDX-License-Identifier: MIT
pragma solidity ^0.8.0;

import { UnusedSymbol } from "./DefaultInfoLintsImport.sol";

contract DefaultInfoLints {
    function BAD_CASE() public { uint256 x = 1; }
}
"#;

const COUNTER_A: &str = r#"
// SPDX-License-Identifier: MIT
pragma solidity ^0.8.0;

contract CounterA {
    uint256 public CounterA_Fail_Lint;
}
"#;

const COUNTER_B: &str = r#"
// SPDX-License-Identifier: MIT
pragma solidity ^0.8.0;

contract CounterB {
    uint256 public CounterB_Fail_Lint;
}
"#;

const COUNTER_WITH_CONST: &str = r#"
// SPDX-License-Identifier: MIT
pragma solidity ^0.8.13;

uint256 constant MAX = 1000000;

contract Counter {
    uint256 public number;

    function setNumber(uint256 newNumber) public {
        number = newNumber;
    }

    function increment() public {
        number++;
    }
}
"#;

const COUNTER_TEST_WITH_CONST: &str = r#"
// SPDX-License-Identifier: MIT
pragma solidity ^0.8.13;

import { Counter, MAX } from "../src/Counter.sol";

contract CounterTest {
  Counter public counter;

  function setUp() public {
    counter = new Counter();
  }

  function testFuzz_setNumber(uint256[MAX] calldata numbers) public {
    for (uint256 i = 0; i < numbers.length; ++i) {
      counter.setNumber(numbers[i]);
    }
  }
}
"#;

const MULTI_CONTRACT_FILE: &str = r#"
// SPDX-License-Identifier: MIT
pragma solidity ^0.8.0;

interface IToken {
    function transfer(address to, uint256 amount) external returns (bool);
}

library MathLib {
    function add(uint256 a, uint256 b) internal pure returns (uint256) {
        return a + b;
    }
}

contract FirstContract {
    uint256 public value;
    
    function setValue(uint256 _value) public {
        value = _value;
    }
}

abstract contract BaseContract {
    function baseFunction() public virtual;
}

interface IERC20 {
    function balanceOf(address account) external view returns (uint256);
}

contract SecondContract {
    address public owner;
    
    constructor() {
        owner = msg.sender;
    }
}

library StringLib {
    function toUpperCase(string memory str) internal pure returns (string memory) {
        return str;
    }
}

abstract contract AbstractStorage {
    mapping(address => uint256) internal balances;
    
    function getBalance(address account) public view virtual returns (uint256);
}

interface Token {
    function transfer(address to, uint256 amount) external returns (bool);
}
"#;

const SOLO_INTERFACES: &str = r#"
// SPDX-License-Identifier: MIT
pragma solidity ^0.8.0;

interface ERC20 {
    function balanceOf(address account) external view returns (uint256);
}

interface IToken {
    function transfer(address to, uint256 amount) external returns (bool);
}
"#;

#[forgetest]
fn lint_does_not_write_artifacts(prj: _, cmd: _) {
    prj.add_source("LintTarget", "contract LintTarget {}");
    let artifact = prj.root().join("out/LintTarget.sol/LintTarget.json");

    cmd.arg("lint").assert_success();
    assert!(!artifact.exists());

    fs::create_dir_all(artifact.parent().unwrap()).unwrap();
    fs::write(&artifact, b"sentinel").unwrap();

    cmd.forge_fuse().arg("lint").assert_success();
    assert_eq!(fs::read(artifact).unwrap(), b"sentinel");
}

#[forgetest]
fn can_use_config(prj: _, cmd: _) {
    prj.add_source("ContractWithLints", CONTRACT);
    prj.add_source("OtherContractWithLints", OTHER_CONTRACT);

    // Check config for `severity` and `exclude`
    prj.update_config(|config| {
        config.lint = LinterConfig {
            severity: vec![LintSeverity::High, LintSeverity::Med],
            exclude_lints: vec!["incorrect-shift".into()],
            ignore: vec![],
            lint_on_build: true,
            ..Default::default()
        };
    });
    cmd.arg("lint").assert_success().stderr_eq(str![[r#"
warning[divide-before-multiply]: division before multiplication may lose precision
   [FILE]:16:9
   │
16 │         (1 / 2) * 3;
   │         ━━━━━━━━━━━
   │
   ╰ help: https://getfoundry.sh/forge/linting/divide-before-multiply


"#]]);
}

#[forgetest]
fn can_use_config_ignore(prj: _, cmd: _) {
    prj.add_source("ContractWithLints", CONTRACT);
    prj.add_source("OtherContract", OTHER_CONTRACT);

    // Check config for `ignore`
    prj.update_config(|config| {
        config.lint = LinterConfig {
            severity: vec![],
            exclude_lints: vec![],
            ignore: vec!["src/ContractWithLints.sol".into()],
            lint_on_build: true,
            ..Default::default()
        };
    });
    cmd.arg("lint").assert_success().stderr_eq(str![[r#"
note[mixed-case-function]: function name is not `mixedCase`
  [FILE]:9:14
  │
9 │     function functionMIXEDCaseInfo() public { uint256 x = 1; }
  │              ━━━━━━━━━━━━━━━━━━━━━ help: consider using: `functionMixedCaseInfo`
  │
  ╰ help: https://getfoundry.sh/forge/linting/mixed-case-function


"#]]);

    // Check config again, ignoring all files
    prj.update_config(|config| {
        config.lint = LinterConfig {
            severity: vec![],
            exclude_lints: vec![],
            ignore: vec!["src/ContractWithLints.sol".into(), "src/OtherContract.sol".into()],
            lint_on_build: true,
            ..Default::default()
        };
    });
    cmd.forge_fuse().arg("lint").assert_success().stderr_eq(str![[r#"
nothing to lint

"#]]);

    // Check config again, ignoring a directory via the documented `dir/**` glob form
    prj.update_config(|config| {
        config.lint = LinterConfig {
            severity: vec![],
            exclude_lints: vec![],
            ignore: vec!["src/**".into()],
            lint_on_build: true,
            ..Default::default()
        };
    });
    cmd.forge_fuse().arg("lint").assert_success().stderr_eq(str![[r#"
nothing to lint

"#]]);

    // Check config again, ignoring a bare directory path
    prj.update_config(|config| {
        config.lint = LinterConfig {
            severity: vec![],
            exclude_lints: vec![],
            ignore: vec!["src".into()],
            lint_on_build: true,
            ..Default::default()
        };
    });
    cmd.forge_fuse().arg("lint").assert_success().stderr_eq(str![[r#"
nothing to lint

"#]]);
}

#[forgetest]
fn inline_config_suppresses_lint_in_inherited_source(prj: _, cmd: _) {
    prj.add_source(
        "Base",
        r#"
abstract contract Base {
    uint256 public value;
}
"#,
    );
    prj.add_source(
        "Concrete",
        r#"
import {Base} from "./Base.sol";

contract Concrete is Base {
    function readValue() external view returns (uint256) {
        return value;
    }
}
"#,
    );

    cmd.args(["lint", "--only-lint", "uninitialized-state", "-D", "warnings"]).assert_failure();

    prj.add_source(
        "Base",
        r#"
abstract contract Base {
    // forge-lint: disable-next-line(uninitialized-state)
    uint256 public value;
}
"#,
    );
    cmd.forge_fuse()
        .args(["lint", "--only-lint", "uninitialized-state", "-D", "warnings"])
        .assert_success()
        .stderr_eq("");
}

#[forgetest]
fn ignored_inherited_source_does_not_receive_lints(prj: _, cmd: _) {
    prj.add_source(
        "Base",
        r#"
abstract contract Base {
    uint256 public value;
}
"#,
    );
    prj.add_source(
        "Concrete",
        r#"
import {Base} from "./Base.sol";

contract Concrete is Base {
    function readValue() external view returns (uint256) {
        return value;
    }
}
"#,
    );
    prj.update_config(|config| config.lint.ignore = vec!["src/Base.sol".into()]);

    cmd.args(["lint", "--only-lint", "uninitialized-state"]).assert_success().stderr_eq("");
}

#[forgetest]
fn span_owner_activates_lint_for_inherited_source(prj: _, cmd: _) {
    prj.add_source(
        "Base",
        r#"
contract Base {
    uint256 public value = 1;
}
"#,
    );
    prj.add_test(
        "Concrete",
        r#"
import {Base} from "../src/Base.sol";

contract ConcreteTest is Base {}
"#,
    );

    cmd.args(["lint", "--only-lint", "could-be-constant", "-D", "notes"]).assert_failure();
}

#[forgetest]
fn default_lint_severity_excludes_info(prj: _, cmd: _) {
    prj.add_source("DefaultInfoLintsImport", DEFAULT_INFO_LINTS_IMPORT);
    prj.add_source("DefaultInfoLints", DEFAULT_INFO_LINTS);

    cmd.arg("lint").assert_success().stderr_eq("");
    cmd.forge_fuse().args(["lint", "--severity", "info"]).assert_success().stderr_eq(str![[r#"
note[mixed-case-function]: function name is not `mixedCase`
  [FILE]:8:14
  │
8 │     function BAD_CASE() public { uint256 x = 1; }
  │              ━━━━━━━━ help: consider using: `badCase`
  │
  ╰ help: https://getfoundry.sh/forge/linting/mixed-case-function

note[unused-import]: unused import
  [FILE]:5:10
  │
5 │ import { UnusedSymbol } from "./DefaultInfoLintsImport.sol";
  │          ━━━━━━━━━━━━
  │
  ╰ help: https://getfoundry.sh/forge/linting/unused-import


"#]]);
}

#[forgetest]
fn skip_test_and_script_lints(prj: _, cmd: _) {
    let fixture = r#"
contract Initializer {
    address bob = makeAddr("bob");

    function makeAddr(string memory name) internal returns (address) {
        return address(uint160(uint256(keccak256(bytes(name)))));
    }

    function incorrectShift(uint256 value) public pure {
        assembly { pop(shr(value, 1)) }
    }
}
"#;
    prj.add_test("Initializer", fixture);
    prj.add_script("Initializer", fixture);

    cmd.args(["build"]).assert_success().stderr_eq("");
    cmd.forge_fuse().arg("lint").assert_success().stderr_eq("");
    cmd.forge_fuse()
        .args(["lint", "--severity", "high", "med", "low", "info", "gas", "code-size"])
        .assert_success()
        .stderr_eq("");
    cmd.forge_fuse()
        .args(["lint", "--only-lint", "function-init-state", "incorrect-shift"])
        .assert_success()
        .stderr_eq("");

    std::fs::rename(prj.root().join("test"), prj.root().join("checks")).unwrap();
    std::fs::rename(prj.root().join("script"), prj.root().join("deploy")).unwrap();
    prj.update_config(|config| {
        config.test = "checks".into();
        config.script = "deploy".into();
    });
    cmd.forge_fuse()
        .args(["lint", "--only-lint", "function-init-state", "incorrect-shift"])
        .assert_success()
        .stderr_eq("");

    prj.add_source("Initializer", fixture);
    cmd.forge_fuse()
        .args(["lint", "--only-lint", "function-init-state"])
        .assert_success()
        .stderr_eq(str![[r#"
note[function-init-state]: state variable initializer depends on a non-pure function or another state variable
  [FILE]:5:5
  │
5 │     address bob = makeAddr("bob");
  │     ━━━━━━━━━━━━━━━━━━━━━━━━━━━━━
  │
  ╰ help: https://getfoundry.sh/forge/linting/function-init-state


"#]]);
}

#[forgetest]
fn unsafe_cheatcode_lints_tests_and_scripts(prj: _, cmd: _) {
    let fixture = r#"
interface Vm {
    function readFile(string calldata path) external returns (string memory);
}

contract Unsafe {
    function read(Vm vm) external {
        vm.readFile("input.txt");
    }
}
"#;
    let test = prj.add_test("Unsafe", fixture);
    let script = prj.add_script("Unsafe", fixture);

    cmd.arg("lint").assert_success().stderr_eq("");
    for path in [test, script] {
        cmd.forge_fuse()
            .arg("lint")
            .arg(path)
            .args(["--only-lint", "unsafe-cheatcode"])
            .assert_success()
            .stderr_eq(str![[r#"
note[unsafe-cheatcode]: usage of unsafe cheatcodes that can perform dangerous operations
   [FILE]:10:12
   │
10 │         vm.readFile("input.txt");
   │            ━━━━━━━━
   │
   ╰ help: https://getfoundry.sh/forge/linting/unsafe-cheatcode


"#]]);
    }

    prj.update_config(|config| {
        config.lint.severity = vec![LintSeverity::Info];
        config.lint.exclude_lints = vec!["unsafe-cheatcode".into()];
    });
    cmd.forge_fuse().arg("lint").assert_success().stderr_eq("");
}

const BLOCK_ENVIRONMENT_CAPTURE: &str = r#"
interface Vm {
    function roll(uint256 height) external;
    function warp(uint256 time) external;
}
contract EnvironmentCapture {
    Vm constant vm = Vm(0x7109709ECfa91a80626fF3989D68f67F5b1DD12D);
    function capture() public returns (uint256, uint256) {
        uint256 height = block.number;
        uint256 time = block.timestamp;
        vm.roll(200);
        vm.warp(200);
        return (height, time);
    }
}
"#;

#[forgetest]
fn block_environment_lints_tests_and_scripts(prj: _, cmd: _) {
    prj.add_test("EnvironmentCapture.t.sol", BLOCK_ENVIRONMENT_CAPTURE);
    let expected = r#"warning[environment-read-across-mutation]: `block.number` may be reused across `vm.roll`
   [FILE]:11:26
   │
11 │         uint256 height = block.number;
   │                          ━━━━━━━━━━━━
12 │         uint256 time = block.timestamp;
13 │         vm.roll(200);
   │         ──────────── `vm.roll` changes this environment here
   │
   ├ help: capture it with `vm.getBlockNumber()` instead
   ╰ help: https://getfoundry.sh/forge/linting/environment-read-across-mutation

warning[environment-read-across-mutation]: `block.timestamp` may be reused across `vm.warp`
   [FILE]:12:24
   │
12 │         uint256 time = block.timestamp;
   │                        ━━━━━━━━━━━━━━━
13 │         vm.roll(200);
14 │         vm.warp(200);
   │         ──────────── `vm.warp` changes this environment here
   │
   ├ help: capture it with `vm.getBlockTimestamp()` instead
   ╰ help: https://getfoundry.sh/forge/linting/environment-read-across-mutation

"#;
    cmd.arg("lint").assert_success().stderr_eq(expected);
    cmd.forge_fuse().args(["lint", "--deny", "warnings"]).assert_failure();

    let script = prj.add_script("EnvironmentCapture.s.sol", BLOCK_ENVIRONMENT_CAPTURE);
    cmd.forge_fuse()
        .arg("lint")
        .arg(script)
        .assert_success()
        .stderr_eq(format!("{SKIPPED_LINTS_WARNING}{expected}"));

    prj.update_config(|config| {
        config.lint.exclude_lints = vec!["environment-read-across-mutation".into()];
    });
    cmd.forge_fuse().arg("lint").assert_success().stderr_eq("");
    prj.update_config(|config| {
        config.lint.exclude_lints.clear();
        config.lint.severity = vec![LintSeverity::Info];
    });
    cmd.forge_fuse().arg("lint").assert_success().stderr_eq("");
}

#[forgetest]
fn block_environment_build_is_bytecode_neutral(prj: _, cmd: _) {
    prj.add_test("EnvironmentCapture.t.sol", BLOCK_ENVIRONMENT_CAPTURE);
    prj.update_config(|config| {
        config.optimizer = Some(true);
        config.via_ir = true;
    });
    cmd.args(["build", "--no-lint"]).assert_success().stderr_eq("");
    let artifact = prj.artifacts().join("EnvironmentCapture.t.sol/EnvironmentCapture.json");
    let without_lints = std::fs::read(&artifact).unwrap();

    cmd.forge_fuse().args(["build", "--force"]).assert_success().stderr_eq(str![[r#"
warning[environment-read-across-mutation]: `block.number` may be reused across `vm.roll`
   [FILE]:11:26
   │
11 │         uint256 height = block.number;
   │                          ━━━━━━━━━━━━
12 │         uint256 time = block.timestamp;
13 │         vm.roll(200);
   │         ──────────── `vm.roll` changes this environment here
   │
   ├ help: capture it with `vm.getBlockNumber()` instead
   ╰ help: https://getfoundry.sh/forge/linting/environment-read-across-mutation

warning[environment-read-across-mutation]: `block.timestamp` may be reused across `vm.warp`
   [FILE]:12:24
   │
12 │         uint256 time = block.timestamp;
   │                        ━━━━━━━━━━━━━━━
13 │         vm.roll(200);
14 │         vm.warp(200);
   │         ──────────── `vm.warp` changes this environment here
   │
   ├ help: capture it with `vm.getBlockTimestamp()` instead
   ╰ help: https://getfoundry.sh/forge/linting/environment-read-across-mutation


"#]]);
    assert_eq!(
        without_lints,
        std::fs::read(artifact).unwrap(),
        "linting changed the build artifact"
    );
}

#[forgetest]
fn block_environment_mutation_secondary_span(prj: _, cmd: _) {
    let capture = r#"
abstract contract Capture {
    function readTime() internal view returns (uint256) {
        return block.timestamp;
    }
}
"#;
    let clock = r#"
interface ClockVm { function warp(uint256 time) external; }
abstract contract Clock {
    ClockVm constant clock = ClockVm(0x7109709ECfa91a80626fF3989D68f67F5b1DD12D);
    function advance() internal {
        // Suppressions belong on the original read, not this secondary span.
        // forge-lint: disable-next-line(environment-read-across-mutation)
        clock.warp(200);
    }
}
"#;
    prj.add_source("Capture", capture);
    prj.add_source("Clock", clock);
    prj.add_test(
        "SecondarySpan.t.sol",
        r#"
import {Capture} from "../src/Capture.sol";
import {Clock} from "../src/Clock.sol";
contract SecondarySpan is Capture, Clock {
    function capture() public returns (uint256) {
        uint256 saved = readTime();
        advance();
        return saved;
    }
}
"#,
    );
    let output = cmd
        .args(["lint", "--only-lint", "environment-read-across-mutation", "--json"])
        .assert_success();
    let diagnostics = serde_json::Deserializer::from_slice(&output.get_output().stdout)
        .into_iter::<serde_json::Value>()
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    assert_eq!(diagnostics.len(), 1);
    let diagnostic = &diagnostics[0];
    assert_eq!(diagnostic["message"], "`block.timestamp` may be reused across `vm.warp`");
    assert_eq!(diagnostic["children"][0]["level"], "help");
    assert_eq!(
        diagnostic["children"][0]["message"],
        "capture it with `vm.getBlockTimestamp()` instead"
    );
    let spans = diagnostic["spans"].as_array().unwrap();
    assert_eq!(spans.len(), 2);
    for (primary, file, snippet) in
        [(true, "Capture.sol", "block.timestamp"), (false, "Clock.sol", "clock.warp(200)")]
    {
        let span = spans.iter().find(|span| span["is_primary"] == primary).unwrap();
        assert!(span["file_name"].as_str().unwrap().ends_with(file));
        let start = span["byte_start"].as_u64().unwrap() as usize;
        let end = span["byte_end"].as_u64().unwrap() as usize;
        let source = std::fs::read_to_string(prj.root().join("src").join(file)).unwrap();
        assert_eq!(&source[start..end], snippet);
        if !primary {
            assert_eq!(span["label"], "`vm.warp` changes this environment here");
        }
    }

    prj.add_source("Capture", &capture.replace("return block.timestamp;",
        "// forge-lint: disable-next-line(environment-read-across-mutation)\n        return block.timestamp;"));
    cmd.forge_fuse()
        .args(["lint", "--only-lint", "environment-read-across-mutation"])
        .assert_success()
        .stderr_eq("");
    prj.add_source("Capture", capture);
    prj.update_config(|config| config.lint.ignore = vec!["src/Capture.sol".into()]);
    cmd.forge_fuse()
        .args(["lint", "--only-lint", "environment-read-across-mutation"])
        .assert_success()
        .stderr_eq("");
}

#[forgetest]
fn block_environment_getters_materialize_captures(prj: _, cmd: _) {
    prj.add_test(
        "EnvironmentGetters.t.sol",
        r#"
interface Vm {
    function roll(uint256 height) external;
    function warp(uint256 time) external;
    function getBlockNumber() external view returns (uint256);
    function getBlockTimestamp() external view returns (uint256);
}
contract EnvironmentGetters {
    Vm constant vm = Vm(0x7109709ECfa91a80626fF3989D68f67F5b1DD12D);
    function testCapture() public {
        vm.roll(100);
        vm.warp(100);
        uint256 height = vm.getBlockNumber();
        uint256 time = vm.getBlockTimestamp();
        vm.roll(200);
        vm.warp(200);
        vm.roll(height);
        vm.warp(time);
        require(vm.getBlockNumber() == 100, "height was not captured");
        require(vm.getBlockTimestamp() == 100, "time was not captured");
    }
}
"#,
    );
    for via_ir in [false, true] {
        for optimizer in [false, true] {
            prj.update_config(|config| {
                config.via_ir = via_ir;
                config.optimizer = Some(optimizer);
            });
            cmd.forge_fuse().args(["test", "--force"]).assert_success().stderr_eq("");
        }
    }
}

#[forgetest]
fn skip_test_and_script_project_lints(prj: _, cmd: _) {
    prj.add_test("Test", "pragma solidity ^0.8.0; contract Test {}");
    prj.add_script("Script", "pragma solidity >=0.8.0; contract Script {}");

    cmd.args(["lint", "--only-lint", "pragma-inconsistent"]).assert_success().stderr_eq("");
}

// <https://github.com/foundry-rs/foundry/issues/17992>
#[forgetest]
fn warns_when_named_path_is_test_or_script(prj: _, cmd: _) {
    let test = prj.add_test("ContractWithLints", CONTRACT);
    let script = prj.add_script("ContractWithLints", CONTRACT);
    let source = prj.add_source("ContractWithLints", CONTRACT);

    cmd.arg("lint").arg(&test).assert_success().stderr_eq(SKIPPED_LINTS_WARNING);
    cmd.forge_fuse().arg("lint").arg(&script).assert_success().stderr_eq(SKIPPED_LINTS_WARNING);
    cmd.forge_fuse()
        .arg("lint")
        .arg(prj.root().join("script"))
        .args(["--only-lint", "incorrect-shift"])
        .assert_success()
        .stderr_eq(SKIPPED_LINTS_WARNING);

    // Nothing is skipped when only lints that apply to tests and scripts are selected.
    cmd.forge_fuse()
        .arg("lint")
        .arg(&script)
        .args(["--only-lint", "unsafe-cheatcode"])
        .assert_success()
        .stderr_eq("");

    // Named sources are linted as usual, without the warning.
    cmd.forge_fuse()
        .arg("lint")
        .arg(&source)
        .args(["--only-lint", "incorrect-shift"])
        .assert_success()
        .stderr_eq(str![[r#"
warning[incorrect-shift]: the order of args in a shift operation is incorrect
   [FILE]:13:30
   │
13 │         assembly { result := shr(result, 8) }
   │                              ━━━━━━━━━━━━━━
   │
   ╰ help: https://getfoundry.sh/forge/linting/incorrect-shift


"#]]);
}

// <https://github.com/foundry-rs/foundry/issues/16662>
#[forgetest]
fn skip_reentrancy_events_for_expect_emit(prj: _, cmd: _) {
    let fixture = r#"
interface Vm {
    function expectEmit(bool, bool, bool, bool, address) external;
    function prank(address) external;
}

interface Governance {
    event Rejected(uint256 taskId, address owner);
    function removeOwner(address owner) external;
    function vetoRemoveOwner(address owner) external;
}

contract EventExpectation {
    function checkEvent(Vm vm, Governance harness, address alice, address bob) external {
        vm.prank(bob);
        harness.removeOwner(bob);
        vm.expectEmit(true, true, false, false, address(harness));
        emit Governance.Rejected(1, alice);
        vm.prank(alice);
        harness.vetoRemoveOwner(bob);
    }
}
"#;
    prj.add_test("EventExpectation", fixture);
    prj.add_script("EventExpectation", fixture);

    cmd.arg("lint").assert_success().stderr_eq("");
    cmd.forge_fuse()
        .args(["lint", "--only-lint", "reentrancy-events"])
        .assert_success()
        .stderr_eq("");

    prj.add_source("EventExpectation", fixture);
    cmd.forge_fuse()
        .args(["lint", "--only-lint", "reentrancy-events"])
        .assert_success()
        .stderr_eq(str![[r#"
warning[reentrancy-events]: event emitted after an external call; reentrancy can reorder or fabricate logs that off-chain consumers rely on
   [FILE]:20:9
   │
20 │         emit Governance.Rejected(1, alice);
   │         ━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━
   │
   ╰ help: https://getfoundry.sh/forge/linting/reentrancy-events


"#]]);
}

#[forgetest]
fn can_use_config_mixed_case_exception(prj: _, cmd: _) {
    prj.add_source("ContractWithLints", CONTRACT);
    prj.add_source("OtherContract", OTHER_CONTRACT);

    // Check config for `ignore`
    prj.update_config(|config| {
        config.lint = LinterConfig {
            severity: vec![],
            exclude_lints: vec![],
            ignore: vec!["src/ContractWithLints.sol".into()],
            lint_on_build: true,
            lint_specific: LintSpecificConfig {
                mixed_case_exceptions: vec!["MIXED".to_string()],
                ..Default::default()
            },
        };
    });
    cmd.arg("lint").assert_success().stderr_eq(str![[""]]);
}

#[forgetest]
fn multi_contract_file_no_exceptions(prj: _, cmd: _) {
    prj.add_source("MixedFile", MULTI_CONTRACT_FILE);

    // Without exceptions, should flag all 8 contract-like items
    prj.update_config(|config| {
        config.lint = LinterConfig {
            lint_on_build: true,
            severity: vec![
                LintSeverity::High,
                LintSeverity::Med,
                LintSeverity::Low,
                LintSeverity::Info,
            ],
            ..Default::default()
        };
    });

    let output = cmd.arg("lint").assert_success();
    let stderr = String::from_utf8_lossy(&output.get_output().stderr);

    // Should see 9 instances of multi-contract-file lint
    assert_eq!(stderr.matches("note[multi-contract-file]").count(), 9);
    assert!(stderr.contains("IToken"));
    assert!(stderr.contains("IERC20"));
    assert!(stderr.contains("Token"));
    assert!(stderr.contains("MathLib"));
    assert!(stderr.contains("StringLib"));
    assert!(stderr.contains("BaseContract"));
    assert!(stderr.contains("AbstractStorage"));
    assert!(stderr.contains("FirstContract"));
    assert!(stderr.contains("SecondContract"));
}

#[forgetest]
fn multi_contract_file_interface_exception(prj: _, cmd: _) {
    prj.add_source("MixedFile", MULTI_CONTRACT_FILE);

    // With interface exception, should flag 6 items
    prj.update_config(|config| {
        config.lint = LinterConfig {
            lint_on_build: true,
            severity: vec![
                LintSeverity::High,
                LintSeverity::Med,
                LintSeverity::Low,
                LintSeverity::Info,
            ],
            exclude_lints: vec!["interface-naming".into()],
            lint_specific: LintSpecificConfig {
                multi_contract_file_exceptions: vec![ContractException::Interface],
                ..Default::default()
            },
            ..Default::default()
        };
    });

    let output = cmd.arg("lint").assert_success();
    let stderr = String::from_utf8_lossy(&output.get_output().stderr);

    // Should see 6 instances (3 interfaces excluded: IToken, IERC20, Token)
    assert_eq!(stderr.matches("note[multi-contract-file]").count(), 6);
    assert!(!stderr.contains("IToken"));
    assert!(!stderr.contains("IERC20"));
    assert!(!stderr.contains("Token"));
    assert!(stderr.contains("MathLib"));
    assert!(stderr.contains("FirstContract"));
}

#[forgetest]
fn multi_contract_file_library_exception(prj: _, cmd: _) {
    prj.add_source("MixedFile", MULTI_CONTRACT_FILE);

    // With library exception, should flag 7 items
    prj.update_config(|config| {
        config.lint = LinterConfig {
            lint_on_build: true,
            severity: vec![
                LintSeverity::High,
                LintSeverity::Med,
                LintSeverity::Low,
                LintSeverity::Info,
            ],
            lint_specific: LintSpecificConfig {
                multi_contract_file_exceptions: vec![ContractException::Library],
                ..Default::default()
            },
            ..Default::default()
        };
    });

    let output = cmd.arg("lint").assert_success();
    let stderr = String::from_utf8_lossy(&output.get_output().stderr);

    // Should see 7 instances (2 libraries excluded)
    assert_eq!(stderr.matches("note[multi-contract-file]").count(), 7);
    assert!(stderr.contains("IToken"));
    assert!(!stderr.contains("MathLib"));
    assert!(!stderr.contains("StringLib"));
    assert!(stderr.contains("FirstContract"));
}

#[forgetest]
fn multi_contract_file_abstract_exception(prj: _, cmd: _) {
    prj.add_source("MixedFile", MULTI_CONTRACT_FILE);

    // With abstract contract exception, should flag 7 items
    prj.update_config(|config| {
        config.lint = LinterConfig {
            lint_on_build: true,
            severity: vec![
                LintSeverity::High,
                LintSeverity::Med,
                LintSeverity::Low,
                LintSeverity::Info,
            ],
            lint_specific: LintSpecificConfig {
                multi_contract_file_exceptions: vec![ContractException::AbstractContract],
                ..Default::default()
            },
            ..Default::default()
        };
    });

    let output = cmd.arg("lint").assert_success();
    let stderr = String::from_utf8_lossy(&output.get_output().stderr);

    // Should see 7 instances (2 abstract contracts excluded)
    assert_eq!(stderr.matches("note[multi-contract-file]").count(), 7);
    assert!(stderr.contains("IToken"));
    assert!(stderr.contains("MathLib"));
    assert!(stderr.contains("FirstContract"));
    assert!(!stderr.contains("BaseContract"));
    assert!(!stderr.contains("AbstractStorage"));
}

#[forgetest]
fn multi_contract_file_multiple_exceptions(prj: _, cmd: _) {
    prj.add_source("MixedFile", MULTI_CONTRACT_FILE);

    // With interface + library exceptions, should flag 4 items
    prj.update_config(|config| {
        config.lint = LinterConfig {
            lint_on_build: true,
            severity: vec![
                LintSeverity::High,
                LintSeverity::Med,
                LintSeverity::Low,
                LintSeverity::Info,
            ],
            exclude_lints: vec!["interface-naming".into()],
            lint_specific: LintSpecificConfig {
                multi_contract_file_exceptions: vec![
                    ContractException::Interface,
                    ContractException::Library,
                ],
                ..Default::default()
            },
            ..Default::default()
        };
    });

    let output = cmd.arg("lint").assert_success();
    let stderr = String::from_utf8_lossy(&output.get_output().stderr);

    // Should see 4 instances (3 interfaces + 2 libraries excluded)
    assert_eq!(stderr.matches("note[multi-contract-file]").count(), 4);
    assert!(!stderr.contains("IToken"));
    assert!(!stderr.contains("IERC20"));
    assert!(!stderr.contains("Token"));
    assert!(!stderr.contains("MathLib"));
    assert!(stderr.contains("BaseContract"));
    assert!(stderr.contains("FirstContract"));
}

#[forgetest]
fn multi_contract_file_all_exceptions(prj: _, cmd: _) {
    prj.add_source("MixedFile", MULTI_CONTRACT_FILE);

    // With all exceptions, should still flag 2 regular contracts
    prj.update_config(|config| {
        config.lint = LinterConfig {
            lint_on_build: true,
            severity: vec![
                LintSeverity::High,
                LintSeverity::Med,
                LintSeverity::Low,
                LintSeverity::Info,
            ],
            lint_specific: LintSpecificConfig {
                multi_contract_file_exceptions: vec![
                    ContractException::Interface,
                    ContractException::Library,
                    ContractException::AbstractContract,
                ],
                ..Default::default()
            },
            ..Default::default()
        };
    });

    let output = cmd.arg("lint").assert_success();
    let stderr = String::from_utf8_lossy(&output.get_output().stderr);

    // Should see 2 instances (only the 2 regular contracts)
    assert_eq!(stderr.matches("note[multi-contract-file]").count(), 2);
    assert!(!stderr.contains("IToken"));
    assert!(!stderr.contains("MathLib"));
    assert!(!stderr.contains("BaseContract"));
    assert!(stderr.contains("FirstContract"));
    assert!(stderr.contains("SecondContract"));
}

#[forgetest]
fn multi_contract_file_invalid_toml_value(prj: _, cmd: _) {
    prj.add_source("Simple", "contract Simple {}");

    // Write invalid TOML config with invalid enum value
    let config_path = prj.root().join("foundry.toml");
    let invalid_config = r#"
[profile.default]
src = "src"
out = "out"
libs = ["lib"]

[profile.default.lint.lint_specific]
multi_contract_file_exceptions = ["interface", "bad_contract_type", "library"]
"#;

    fs::write(&config_path, invalid_config).unwrap();

    // Should fail with deserialization error
    let output = cmd.arg("lint").assert_failure();
    let stderr = String::from_utf8_lossy(&output.get_output().stderr);

    // Assert specific error message for invalid enum variant
    assert!(stderr.contains("unknown variant"));
    assert!(stderr.contains("expected `one of `interface`, `library`, `abstract_contract`"));
}

#[forgetest]
fn multi_contract_file_valid_toml_values(prj: _, cmd: _) {
    prj.add_source("MixedFile", MULTI_CONTRACT_FILE);

    // Write valid TOML config with all valid enum values
    let config_path = prj.root().join("foundry.toml");
    let valid_config = r#"
[profile.default]
src = "src"
out = "out"
libs = ["lib"]

[profile.default.lint]
lint_on_build = true
severity = ["high", "medium", "low", "info"]

[profile.default.lint.lint_specific]
multi_contract_file_exceptions = ["interface", "library", "abstract_contract"]
"#;

    fs::write(&config_path, valid_config).unwrap();

    // Should succeed and only flag the 2 regular contracts
    let output = cmd.arg("lint").assert_success();
    let stderr = String::from_utf8_lossy(&output.get_output().stderr);

    assert_eq!(stderr.matches("note[multi-contract-file]").count(), 2);
    assert!(stderr.contains("FirstContract"));
    assert!(stderr.contains("SecondContract"));
}

#[forgetest]
fn interface_naming_fails_for_non_prefixed(prj: _, cmd: _) {
    prj.add_source("MixedFile", MULTI_CONTRACT_FILE);

    prj.update_config(|config| {
        config.lint = LinterConfig {
            severity: vec![],
            exclude_lints: vec!["multi-contract-file".into()],
            ignore: vec![],
            lint_on_build: true,
            ..Default::default()
        };
    });

    let output = cmd.arg("lint").assert_success();
    let stderr = String::from_utf8_lossy(&output.get_output().stderr);

    // Should flag only the interface that doesn't start with 'I': Token
    assert_eq!(stderr.matches("note[interface-naming]").count(), 1);
    assert!(stderr.contains("Token"));
}

#[forgetest]
fn interface_file_naming_fails_for_non_prefixed_file(prj: _, cmd: _) {
    prj.add_source("SoloInterfaces", SOLO_INTERFACES);

    prj.update_config(|config| {
        config.lint = LinterConfig {
            severity: vec![],
            exclude_lints: vec!["multi-contract-file".into()],
            ignore: vec![],
            lint_on_build: true,
            ..Default::default()
        };
    });

    let output = cmd.arg("lint").assert_success();
    let stderr = String::from_utf8_lossy(&output.get_output().stderr);

    // File name "SoloInterfaces" doesn't start with 'I', so interface-file-naming should trigger
    assert_eq!(stderr.matches("note[interface-file-naming]").count(), 1);
    // ERC20 is not prefixed with 'I', so interface-naming should trigger
    assert_eq!(stderr.matches("note[interface-naming]").count(), 1);
    assert!(stderr.contains("ERC20"));
}

#[forgetest]
fn can_override_config_severity(prj: _, cmd: _) {
    prj.add_source("ContractWithLints", CONTRACT);
    prj.add_source("OtherContractWithLints", OTHER_CONTRACT);

    // Override severity
    prj.update_config(|config| {
        config.lint = LinterConfig {
            severity: vec![LintSeverity::High, LintSeverity::Med],
            exclude_lints: vec![],
            ignore: vec!["src/ContractWithLints.sol".into()],
            lint_on_build: true,
            ..Default::default()
        };
    });
    cmd.arg("lint").args(["--severity", "info"]).assert_success().stderr_eq(str![[r#"
note[mixed-case-function]: function name is not `mixedCase`
  [FILE]:9:14
  │
9 │     function functionMIXEDCaseInfo() public { uint256 x = 1; }
  │              ━━━━━━━━━━━━━━━━━━━━━ help: consider using: `functionMixedCaseInfo`
  │
  ╰ help: https://getfoundry.sh/forge/linting/mixed-case-function


"#]]);
}

#[forgetest]
fn can_override_config_path(prj: _, cmd: _) {
    prj.add_source("ContractWithLints", CONTRACT);
    prj.add_source("OtherContractWithLints", OTHER_CONTRACT);

    // Override excluded files
    prj.update_config(|config| {
        config.lint = LinterConfig {
            severity: vec![LintSeverity::High, LintSeverity::Med],
            exclude_lints: vec!["incorrect-shift".into()],
            ignore: vec!["src/ContractWithLints.sol".into()],
            lint_on_build: true,
            ..Default::default()
        };
    });
    cmd.arg("lint").arg("src/ContractWithLints.sol").assert_success().stderr_eq(str![[r#"
warning[divide-before-multiply]: division before multiplication may lose precision
   [FILE]:16:9
   │
16 │         (1 / 2) * 3;
   │         ━━━━━━━━━━━
   │
   ╰ help: https://getfoundry.sh/forge/linting/divide-before-multiply


"#]]);
}

#[forgetest]
fn can_override_config_lint(prj: _, cmd: _) {
    prj.add_source("ContractWithLints", CONTRACT);
    prj.add_source("OtherContractWithLints", OTHER_CONTRACT);

    // Override excluded lints
    prj.update_config(|config| {
        config.lint = LinterConfig {
            severity: vec![LintSeverity::High, LintSeverity::Med],
            exclude_lints: vec!["incorrect-shift".into()],
            ignore: vec![],
            lint_on_build: true,
            ..Default::default()
        };
    });
    cmd.arg("lint").args(["--only-lint", "incorrect-shift"]).assert_success().stderr_eq(str![[
        r#"
warning[incorrect-shift]: the order of args in a shift operation is incorrect
   [FILE]:13:30
   │
13 │         assembly { result := shr(result, 8) }
   │                              ━━━━━━━━━━━━━━
   │
   ╰ help: https://getfoundry.sh/forge/linting/incorrect-shift


"#
    ]]);
}

#[forgetest]
fn build_runs_linter_by_default(prj: _, cmd: _) {
    prj.add_source("ContractWithLints", CONTRACT);

    // Configure linter to show only medium severity lints
    prj.update_config(|config| {
        config.lint = LinterConfig {
            severity: vec![LintSeverity::Med],
            exclude_lints: vec!["incorrect-shift".into()],
            ignore: vec![],
            lint_on_build: true,
            ..Default::default()
        };
    });

    // Run forge build and expect linting output before compilation
    cmd.arg("build")
        .assert_success()
        .stderr_eq(str![[r#"
warning[divide-before-multiply]: division before multiplication may lose precision
   [FILE]:16:9
   │
16 │         (1 / 2) * 3;
   │         ━━━━━━━━━━━
   │
   ╰ help: https://getfoundry.sh/forge/linting/divide-before-multiply


"#]])
        .stdout_eq(str![[r#"
[COMPILING_FILES] with [SOLC_VERSION]
[SOLC_VERSION] [ELAPSED]
Compiler run successful with warnings:
Warning (6133): Statement has no effect.
  [FILE]:16:9:
   |
16 |         (1 / 2) * 3;
   |         ^^^^^^^^^^^

Warning (2018): Function state mutability can be restricted to pure
  [FILE]:15:5:
   |
15 |     function divideBeforeMultiplyMedium() public {
   |     ^ (Relevant source part starts here and spans across multiple lines).

Warning (2018): Function state mutability can be restricted to pure
  [FILE]:18:5:
   |
18 |     function unoptimizedHashGas(uint256 a, uint256 b) public view {
   |     ^ (Relevant source part starts here and spans across multiple lines).


"#]]);
}

#[forgetest]
fn build_respects_quiet_flag_for_linting(prj: _, cmd: _) {
    prj.add_source("ContractWithLints", CONTRACT);

    // Configure linter to show medium severity lints
    prj.update_config(|config| {
        config.lint = LinterConfig {
            severity: vec![LintSeverity::Med],
            exclude_lints: vec!["incorrect-shift".into()],
            ignore: vec![],
            lint_on_build: true,
            ..Default::default()
        };
    });

    // Run forge build with --quiet flag - should not show linting output
    cmd.arg("build").arg("--quiet").assert_success().stderr_eq(str![[""]]).stdout_eq(str![[""]]);
}

#[forgetest]
fn build_with_json_uses_json_linter_output(prj: _, cmd: _) {
    prj.add_source("ContractWithLints", CONTRACT);

    // Configure linter to show medium severity lints
    prj.update_config(|config| {
        config.lint = LinterConfig {
            severity: vec![LintSeverity::Med],
            exclude_lints: vec!["incorrect-shift".into()],
            ignore: vec![],
            lint_on_build: true,
            ..Default::default()
        };
    });

    // Run forge build with --json flag - should use JSON formatter for linting
    let output = cmd.arg("build").arg("--json").assert_success();

    // Should contain JSON linting output
    let stderr = String::from_utf8_lossy(&output.get_output().stderr);
    assert!(stderr.contains("\"code\""));
    assert!(stderr.contains("divide-before-multiply"));

    // Should also contain JSON compilation output
    let stdout = String::from_utf8_lossy(&output.get_output().stdout);
    assert!(stdout.contains("\"errors\""));
    assert!(stdout.contains("\"sources\""));
}

#[forgetest]
fn build_respects_lint_on_build_false(prj: _, cmd: _) {
    prj.add_source("ContractWithLints", CONTRACT);

    // Configure linter with medium severity lints but disable lint_on_build
    prj.update_config(|config| {
        config.lint = LinterConfig {
            severity: vec![LintSeverity::Med],
            exclude_lints: vec!["incorrect-shift".into()],
            ignore: vec![],
            lint_on_build: false,
            ..Default::default()
        };
    });

    // Run forge build - should NOT show linting output because lint_on_build is false
    cmd.arg("build").assert_success().stderr_eq(str![[""]]).stdout_eq(str![[r#"
[COMPILING_FILES] with [SOLC_VERSION]
[SOLC_VERSION] [ELAPSED]
Compiler run successful with warnings:
Warning (6133): Statement has no effect.
  [FILE]:16:9:
   |
16 |         (1 / 2) * 3;
   |         ^^^^^^^^^^^

Warning (2018): Function state mutability can be restricted to pure
  [FILE]:15:5:
   |
15 |     function divideBeforeMultiplyMedium() public {
   |     ^ (Relevant source part starts here and spans across multiple lines).

Warning (2018): Function state mutability can be restricted to pure
  [FILE]:18:5:
   |
18 |     function unoptimizedHashGas(uint256 a, uint256 b) public view {
   |     ^ (Relevant source part starts here and spans across multiple lines).


"#]]);
}

// Lint diagnostics produced during `forge build` must stream to stderr through the emitter
// installed inside `SolidityLinter::lint`.
#[forgetest]
fn build_emits_lint_diagnostics(prj: _, cmd: _) {
    prj.add_source("CounterAWithLints", COUNTER_A);

    prj.update_config(|config| {
        config.lint.severity = vec![LintSeverity::Info];
    });

    cmd.arg("build").assert_success().stderr_eq(str![[r#"
note[mixed-case-variable]: mutable variable name is not `mixedCase`
  [FILE]:6:20
  │
6 │     uint256 public CounterA_Fail_Lint;
  │                    ━━━━━━━━━━━━━━━━━━ help: consider using: `counterAFailLint`
  │
  ╰ help: https://getfoundry.sh/forge/linting/mixed-case-variable


"#]]);
}

#[forgetest]
fn build_lint_resolves_imports_with_explicit_root(prj: _, cmd: _) {
    prj.add_source("Imported", "contract Imported {}");
    prj.add_source(
        "RelativeImporter",
        r#"
import {Imported} from "./Imported.sol";

contract RelativeImporter is Imported {}
"#,
    );
    prj.add_source(
        "Importer",
        r#"
import {RelativeImporter} from "src/RelativeImporter.sol";

contract Importer is RelativeImporter {}
"#,
    );

    let root = prj.root();
    cmd.current_dir(root.parent().unwrap())
        .args(["build", "--force", "--no-cache", "--root"])
        .arg(root.file_name().unwrap())
        .assert_success();
}

#[forgetest]
fn build_no_lint_flag_skips_lint(prj: _, cmd: _) {
    prj.add_source("ContractWithLints", CONTRACT);

    // Configure linter with medium severity lints and ensure lint_on_build is enabled
    // so the only thing skipping the lint step is the `--no-lint` flag.
    prj.update_config(|config| {
        config.lint = LinterConfig {
            severity: vec![LintSeverity::Med],
            exclude_lints: vec!["incorrect-shift".into()],
            ignore: vec![],
            lint_on_build: true,
            ..Default::default()
        };
    });

    cmd.args(["build", "--no-lint"]).assert_success().stderr_eq(str![[r#""#]]).stdout_eq(str![[
        r#"
[COMPILING_FILES] with [SOLC_VERSION]
[SOLC_VERSION] [ELAPSED]
Compiler run successful with warnings:
Warning (6133): Statement has no effect.
  [FILE]:16:9:
   |
16 |         (1 / 2) * 3;
   |         ^^^^^^^^^^^

Warning (2018): Function state mutability can be restricted to pure
  [FILE]:15:5:
   |
15 |     function divideBeforeMultiplyMedium() public {
   |     ^ (Relevant source part starts here and spans across multiple lines).

Warning (2018): Function state mutability can be restricted to pure
  [FILE]:18:5:
   |
18 |     function unoptimizedHashGas(uint256 a, uint256 b) public view {
   |     ^ (Relevant source part starts here and spans across multiple lines).


"#
    ]]);
}

// Denied lint diagnostics are expected failures and must not be presented as internal errors.
#[forgetest]
fn build_denied_lints_do_not_emit_internal_failure_notice(prj: _, cmd: _) {
    prj.add_source("CounterAWithLints", COUNTER_A);

    prj.update_config(|config| {
        config.lint.severity = vec![LintSeverity::Info];
        config.deny = DenyLevel::Notes;
    });

    cmd.arg("build").assert_failure().stderr_eq(str![[r#"
note[mixed-case-variable]: mutable variable name is not `mixedCase`
  [FILE]:6:20
  │
6 │     uint256 public CounterA_Fail_Lint;
  │                    ━━━━━━━━━━━━━━━━━━ help: consider using: `counterAFailLint`
  │
  ╰ help: https://getfoundry.sh/forge/linting/mixed-case-variable

Error: post-build lint step failed

Context:
- aborting due to 1 linter note(s)

"#]]);
}

// An unchanged build replays the stored lint result, including a denied exit, and a configuration
// change invalidates it.
#[forgetest]
fn build_replays_lint_result_until_inputs_change(prj: _, cmd: _) {
    // Denying notes disables the compiler cache, so the lint cache creates the cache directory.
    prj.clear_cache_dir();
    prj.add_source("CounterAWithLints", COUNTER_A);
    prj.update_config(|config| {
        config.lint.severity = vec![LintSeverity::Info];
        config.deny = DenyLevel::Notes;
    });

    let denied = str![[r#"
note[mixed-case-variable]: mutable variable name is not `mixedCase`
  [FILE]:6:20
  │
6 │     uint256 public CounterA_Fail_Lint;
  │                    ━━━━━━━━━━━━━━━━━━ help: consider using: `counterAFailLint`
  │
  ╰ help: https://getfoundry.sh/forge/linting/mixed-case-variable

Error: post-build lint step failed

Context:
- aborting due to 1 linter note(s)

"#]];
    cmd.arg("build").assert_failure().stderr_eq(denied);

    // Mark the stored output to prove that the next run replays it with the stored denial.
    mark_lint_cache(&prj);
    cmd.forge_fuse().arg("build").assert_failure().stderr_eq(str![[r#"
replayed lint output
Error: post-build lint step failed

Context:
- aborting due to 1 linter note(s)

"#]]);

    // A configuration change lints again: files under the script directory only get the test
    // and script lints.
    prj.update_config(|config| config.script = "src".into());
    cmd.forge_fuse().arg("build").assert_success().stderr_eq(str![[""]]);

    // `forge clean` removes the stored result.
    let cache = prj.root().join("cache/lint-cache.json");
    assert!(cache.exists());
    cmd.forge_fuse().arg("clean").assert_success();
    assert!(!cache.exists());
}

// Changing a linted source, one of its imports, or passing `--force` lints again instead of
// replaying the stored result.
#[forgetest]
fn build_relints_after_source_or_import_change(prj: _, cmd: _) {
    let dep = r#"// SPDX-License-Identifier: MIT
pragma solidity ^0.8.0;

contract Dep {}
"#;
    prj.add_lib("Dep", dep);
    let counter = r#"// SPDX-License-Identifier: MIT
pragma solidity ^0.8.0;

import "../lib/Dep.sol";

contract CounterA is Dep {
    uint256 public CounterA_Fail_Lint;
}
"#;
    prj.add_source("CounterA", counter);
    prj.update_config(|config| config.lint.severity = vec![LintSeverity::Info]);

    let linted = || {
        str![[r#"
note[unaliased-plain-import]: plain import has no alias; use named imports `{A, B}` or alias `import ".." as X`
  [FILE]:4:8
  │
4 │ import "../lib/Dep.sol";
  │        ━━━━━━━━━━━━━━━━
  │
  ╰ help: https://getfoundry.sh/forge/linting/unaliased-plain-import

note[mixed-case-variable]: mutable variable name is not `mixedCase`
  [FILE]:7:20
  │
7 │     uint256 public CounterA_Fail_Lint;
  │                    ━━━━━━━━━━━━━━━━━━ help: consider using: `counterAFailLint`
  │
  ╰ help: https://getfoundry.sh/forge/linting/mixed-case-variable


"#]]
    };
    cmd.arg("build").assert_success().stderr_eq(linted());

    mark_lint_cache(&prj);
    cmd.forge_fuse().arg("build").assert_success().stderr_eq(str![[r#"
replayed lint output

"#]]);

    mark_lint_cache(&prj);
    prj.add_lib("Dep", &format!("{dep}// edited\n"));
    cmd.forge_fuse().arg("build").assert_success().stderr_eq(linted());

    mark_lint_cache(&prj);
    prj.add_source("CounterA", &format!("{counter}// edited\n"));
    cmd.forge_fuse().arg("build").assert_success().stderr_eq(linted());

    mark_lint_cache(&prj);
    cmd.forge_fuse().args(["build", "--force"]).assert_success().stderr_eq(linted());
}

// Solar loads an import from disk when the compiled sources omit it, here a file without artifacts
// whose pragma excludes the newest compiler version. That file is not part of the cache key, so
// the run is not stored.
#[forgetest]
fn build_does_not_store_lint_result_with_unhashed_imports(prj: _, cmd: _) {
    prj.add_lib(
        "Old",
        r#"// SPDX-License-Identifier: MIT
pragma solidity =0.8.20;

struct S {
    uint256 x;
}
"#,
    );
    prj.add_source(
        "A",
        r#"// SPDX-License-Identifier: MIT
pragma solidity =0.8.20;

import "../lib/Old.sol";

contract A {
    S s;
}
"#,
    );
    prj.add_source(
        "B",
        r#"// SPDX-License-Identifier: MIT
pragma solidity =0.8.30;

contract B {}
"#,
    );
    prj.update_config(|config| config.lint.severity = vec![LintSeverity::Info]);

    cmd.arg("build").assert_success().stderr_eq(str![[r#"
note[unaliased-plain-import]: plain import has no alias; use named imports `{A, B}` or alias `import ".." as X`
  [FILE]:4:8
  │
4 │ import "../lib/Old.sol";
  │        ━━━━━━━━━━━━━━━━
  │
  ╰ help: https://getfoundry.sh/forge/linting/unaliased-plain-import

note[pragma-inconsistent]: 2 different Solidity pragma version requirements are used: `=0.8.20`, `=0.8.30`
  [FILE]:2:1
  │
2 │ pragma solidity =0.8.20;
  │ ━━━━━━━━━━━━━━━━━━━━━━━━
  │
  ╰ help: https://getfoundry.sh/forge/linting/pragma-inconsistent


"#]]);
    assert!(!prj.root().join("cache/lint-cache.json").exists());
}

// Solar currently rejects enum `@param` tags while solc accepts them. This recoverable frontend
// diagnostic must not prevent type-dependent late lints from running.
#[forgetest]
fn build_lints_after_recoverable_solar_diagnostic(prj: _, cmd: _) {
    prj.add_source(
        "RecoverableSolarDiagnostic",
        r#"
/// @param First The first choice.
enum Choice { First }

contract RecoverableSolarDiagnostic {
    function chainId() public view returns (uint64) {
        return uint64(block.chainid);
    }
}
"#,
    );

    prj.update_config(|config| {
        config.lint.severity = vec![LintSeverity::Med];
        config.deny = DenyLevel::Warnings;
    });

    cmd.arg("build").assert_failure().stderr_eq(str![[r#"
warning[unsafe-typecast]: typecast can truncate values
  [FILE]:9:16
  │
9 │         return uint64(block.chainid);
  │                ━━━━━━━━━━━━━━━━━━━━━
  │
  ├ note: consider disabling this lint if you're certain the cast is safe
  │ [..]
  │       // casting to 'uint64' is safe because [explain why]
  │       // forge-lint: disable-next-line(unsafe-typecast)
  │ [..]
  │ [..]
  ╰ help: https://getfoundry.sh/forge/linting/unsafe-typecast

Error: post-build lint step failed

Context:
- aborting due to 1 linter warning(s)

"#]]);
}

// Same setup as above, but `--no-lint` skips the lint step so the failure notice never fires.
#[forgetest]
fn build_no_lint_flag_does_not_emit_lint_failure_notice(prj: _, cmd: _) {
    prj.add_source("CounterAWithLints", COUNTER_A);

    prj.update_config(|config| {
        config.lint.severity = vec![LintSeverity::Info];
        config.deny = DenyLevel::Notes;
    });

    cmd.args(["build", "--no-lint"]).assert_success().stderr_eq(str![[r#""#]]);
}

#[forgetest]
fn can_process_inline_config_regardless_of_input_order(prj: _, cmd: _) {
    prj.add_source("ContractWithLints", CONTRACT);
    prj.add_source("OtherContractWithLints", OTHER_CONTRACT);
    cmd.arg("lint").assert_success();

    prj.add_source("OtherContractWithLints", OTHER_CONTRACT);
    prj.add_source("ContractWithLints", CONTRACT);
    cmd.arg("lint").assert_success();
}

// <https://github.com/foundry-rs/foundry/issues/11080>
#[forgetest]
fn can_use_only_lint_with_multilint_passes(prj: _, cmd: _) {
    prj.add_source("ContractWithLints", CONTRACT);
    prj.add_source("OnlyImports", ONLY_IMPORTS);
    cmd.arg("lint").args(["--only-lint", "unused-import"]).assert_success().stderr_eq(str![[r#"
note[unused-import]: unused import
  [FILE]:8:10
  │
8 │ import { _PascalCaseInfo } from "./ContractWithLints.sol";
  │          ━━━━━━━━━━━━━━━
  │
  ╰ help: https://getfoundry.sh/forge/linting/unused-import


"#]]);
}

// <https://github.com/foundry-rs/foundry/issues/11234>
#[forgetest]
fn can_lint_only_built_files(prj: _, cmd: _) {
    prj.add_source("CounterAWithLints", COUNTER_A);
    prj.add_source("counters/CounterBWithLints", COUNTER_B);

    prj.update_config(|config| {
        config.lint.severity = vec![LintSeverity::Info];
    });

    // Both contracts should be linted on build. Redact contract as order is not guaranteed.
    cmd.forge_fuse().args(["build"]).assert_success().stderr_eq(str![[r#"
note[mixed-case-variable]: mutable variable name is not `mixedCase`
...
note[mixed-case-variable]: mutable variable name is not `mixedCase`
...
"#]]);

    // Selecting the file or its parent directory reports only CounterB.
    let expected = str![[r#"
note[mixed-case-variable]: mutable variable name is not `mixedCase`
  [FILE]:6:20
  │
6 │     uint256 public CounterB_Fail_Lint;
  │                    ━━━━━━━━━━━━━━━━━━ help: consider using: `counterBFailLint`
  │
  ╰ help: https://getfoundry.sh/forge/linting/mixed-case-variable

Error: post-build lint step failed

Context:
- aborting due to 1 linter note(s)

"#]];
    prj.update_config(|config| config.lint.ignore = vec!["src/**".into()]);
    cmd.forge_fuse().args(["build", "-D", "notes"]).assert_success().stderr_eq("");
    cmd.forge_fuse().args(["build", "src", "-D", "notes"]).assert_success().stderr_eq("");
    cmd.forge_fuse()
        .args(["build", "src", "src/counters/CounterBWithLints.sol", "-D", "notes"])
        .assert_failure()
        .stderr_eq(expected.clone());

    prj.update_config(|config| config.lint.ignore.clear());
    let yul = prj.create_file("src/counters/Y.yul", r#"object "Y" { code { sstore(0, 1) } }"#);
    let outside = prj.root().parent().unwrap();
    for (cwd, target) in [
        (outside, "src/counters"),
        (outside, "src/counters/CounterBWithLints.sol"),
        (&prj.paths().tests, "../src/counters"),
    ] {
        cmd.forge_fuse()
            .current_dir(cwd)
            .args(["build", "--root"])
            .arg(prj.root())
            .args(["-D", "notes", target])
            .assert_failure()
            .stderr_eq(expected.clone());
    }
    cmd.forge_fuse()
        .args(["build", "src", "-D", "notes", "--skip", "CounterAWithLints"])
        .assert_failure()
        .stderr_eq(expected);
    cmd.forge_fuse()
        .current_dir(&prj.paths().sources)
        .args(["build", "--root", "..", "counters", "-D", "notes", "--skip", "counters/**"])
        .assert_success()
        .stderr_eq("");
    cmd.forge_fuse().arg("build").arg(yul).assert_success().stderr_eq("");
}

// Solc compiles `.yul` sources, but Solar cannot parse them.
#[forgetest]
fn commands_do_not_parse_yul_sources_with_solar(prj: _, cmd: _) {
    prj.add_source("A", "\ncontract A {}\n");
    prj.create_file("src/Y.yul", r#"object "Y" { code { sstore(0, 1) } }"#);

    cmd.forge_fuse().args(["build", "--force"]).assert_success().stderr_eq("");
    cmd.forge_fuse().arg("lint").assert_success().stderr_eq("");
    cmd.forge_fuse().args(["fmt", "--check"]).assert_success().stderr_eq("");
    cmd.forge_fuse().arg("test").assert_success().stderr_eq(str![[r#"
Warning: No tests found in project! Forge looks for functions that start with `test`

"#]]);
    cmd.forge_fuse().arg("coverage").assert_success().stderr_eq(str![[r#"
Warning: optimizer settings and `viaIR` have been disabled for accurate coverage reports.
If you encounter "stack too deep" errors, consider using `--ir-minimum` which enables `viaIR` with minimum optimization resolving most of the errors.
See more: https://book.getfoundry.sh/guides/best-practices/stack-too-deep
Warning: No tests found in project! Forge looks for functions that start with `test`

"#]]);

    // Dynamic test linking analyzes tests and scripts. Solc accepts only one Yul file per
    // compilation, so add them one at a time.
    fs::remove_file(prj.root().join("src/Y.yul")).unwrap();
    for path in ["test/Y.yul", "script/Y.yul"] {
        let yul = prj.create_file(path, r#"object "Y" { code { sstore(0, 1) } }"#);
        cmd.forge_fuse().args(["build", "--force"]).assert_success().stderr_eq("");
        fs::remove_file(yul).unwrap();
    }
}

// <https://github.com/foundry-rs/foundry/issues/11392>
#[forgetest]
fn can_lint_param_constants(prj: _, cmd: _) {
    prj.add_source("Counter", COUNTER_WITH_CONST);
    prj.add_test("CounterTest", COUNTER_TEST_WITH_CONST);

    cmd.forge_fuse().args(["build"]).assert_success().stdout_eq(str![[r#"
[COMPILING_FILES] with [SOLC_VERSION]
[SOLC_VERSION] [ELAPSED]
Compiler run successful!

"#]]);
}

// <https://github.com/foundry-rs/foundry/issues/11460>
#[forgetest]
fn lint_json_output_no_ansi_escape_codes(prj: _, cmd: _) {
    prj.add_source(
        "UnwrappedModifierTest",
        r#"
        // SPDX-License-Identifier: MIT
        pragma solidity ^0.8.0;

        contract UnwrappedModifierTest {
            mapping(address => bool) isOwner;

            modifier onlyOwner() {
                require(isOwner[msg.sender], "Not owner");
                require(msg.sender != address(0), "Zero address");
                _;
            }

            function doSomething() public onlyOwner {}
        }
            "#,
    );

    prj.update_config(|config| {
        config.lint = LinterConfig {
            severity: vec![LintSeverity::CodeSize],
            exclude_lints: vec![],
            ignore: vec![],
            lint_on_build: true,
            ..Default::default()
        };
    });

    // should produce clean JSON without ANSI escape sequences (for the url nor the snippets)
    cmd.arg("lint")
        .arg("--json")
        .assert_json_stdout_with_status(
            true,
            str![[r#"
{
  "$message_type": "diagnostic",
  "message": "modifier logic can be wrapped to reduce code size",
  "code": {
    "code": "unwrapped-modifier-logic",
    "explanation": null
  },
  "level": "note",
  "spans": [
    {
      "file_name": "src/UnwrappedModifierTest.sol",
      "byte_start": 174,
      "byte_end": 355,
      "line_start": 8,
      "line_end": 12,
      "column_start": 13,
      "column_end": 14,
      "is_primary": true,
      "text": [
        {
          "text": "            modifier onlyOwner() {",
          "highlight_start": 13,
          "highlight_end": 35
        },
        {
          "text": "                require(isOwner[msg.sender], \"Not owner\");",
          "highlight_start": 1,
          "highlight_end": 59
        },
        {
          "text": "                require(msg.sender != address(0), \"Zero address\");",
          "highlight_start": 1,
          "highlight_end": 67
        },
        {
          "text": "                _;",
          "highlight_start": 1,
          "highlight_end": 19
        },
        {
          "text": "            }",
          "highlight_start": 1,
          "highlight_end": 14
        }
      ],
      "label": null,
      "suggested_replacement": null,
      "suggestion_applicability": null,
      "expansion": null
    }
  ],
  "children": [
    {
      "message": "https://getfoundry.sh/forge/linting/unwrapped-modifier-logic",
      "code": null,
      "level": "help",
      "spans": [],
      "children": [],
      "rendered": null
    },
    {
      "message": "wrap modifier logic to reduce code size",
      "code": null,
      "level": "help",
      "spans": [
        {
          "file_name": "src/UnwrappedModifierTest.sol",
          "byte_start": 195,
          "byte_end": 355,
          "line_start": 8,
          "line_end": 12,
          "column_start": 34,
          "column_end": 14,
          "is_primary": true,
          "text": [
            {
              "text": "            modifier onlyOwner() {",
              "highlight_start": 34,
              "highlight_end": 35
            },
            {
              "text": "                require(isOwner[msg.sender], \"Not owner\");",
              "highlight_start": 1,
              "highlight_end": 59
            },
            {
              "text": "                require(msg.sender != address(0), \"Zero address\");",
              "highlight_start": 1,
              "highlight_end": 67
            },
            {
              "text": "                _;",
              "highlight_start": 1,
              "highlight_end": 19
            },
            {
              "text": "            }",
              "highlight_start": 1,
              "highlight_end": 14
            }
          ],
          "label": null,
          "suggested_replacement": "{\n                _onlyOwner();\n                _;\n            }\n\n            function _onlyOwner() internal view {\n                require(isOwner[msg.sender], \"Not owner\");\n                require(msg.sender != address(0), \"Zero address\");\n            }",
          "suggestion_applicability": "MaybeIncorrect",
          "expansion": null
        }
      ],
      "children": [],
      "rendered": null
    }
  ],
  "rendered": "note[unwrapped-modifier-logic]: modifier logic can be wrapped to reduce code size\n\nhelp: wrap modifier logic to reduce code size\n 9 +                 _onlyOwner();\n10 +                 _;\n11 +             }\n12 + \n13 +             function _onlyOwner() internal view {\n14 +                 require(isOwner[msg.sender], \"Not owner\");\n15 +                 require(msg.sender != address(0), \"Zero address\");\n16 +             }\n   ╭▸ src/UnwrappedModifierTest.sol:8:13\n   │\n 8 │ ┏             modifier onlyOwner() {\n 9 │ ┃                 require(isOwner[msg.sender], \"Not owner\");\n10 │ ┃                 require(msg.sender != address(0), \"Zero address\");\n11 │ ┃                 _;\n12 │ ┃             }\n   │ ┗━━━━━━━━━━━━━┛\n   │\n   ╰ help: https://getfoundry.sh/forge/linting/unwrapped-modifier-logic\n   ╭╴\n 8 ±             modifier onlyOwner() {\n   ╰╴\n"
}
"#]],
        )
        .stderr_eq("");
}

#[forgetest]
fn unwrapped_modifier_suggestions_compile(prj: _, cmd: _) {
    let guards = r"
        contract Base {
            address owner;
            modifier onlyOwner() { require(msg.sender == owner); _; }
            modifier nonempty(uint, bytes calldata data) virtual { require(data.length > 0); _; }
        }
        contract Guards is Base {
            modifier nonempty(uint, bytes calldata data) override { require(data.length != 0); _; }
            function check(bytes calldata data) external pure nonempty(0, data) {}
            function read() external view onlyOwner {}
            function _guard() internal {}
            modifier guard() { require(block.number > 0); _; }
            modifier shadow() {
                uint _shadow = 1;
                assembly { pop(_shadow) }
                _;
                require(block.number > 0);
            }
            modifier audit() { require(block.number > 0); _; require(block.timestamp > 0); }
            modifier auditBefore() { require(msg.sender != address(0)); _; }
            modifier costs(uint price) { require(msg.value >= price); _; }
            function quote() internal view costs(1) {}
            mapping(address => uint) paid;
            modifier record() { paid[msg.sender] += msg.value; _; }
        }
    ";
    let path = prj.add_source("Guards", guards);
    let output =
        cmd.args(["lint", "--json", "--only-lint", "unwrapped-modifier-logic"]).assert_success();
    let mut diagnostics = 0;
    let mut edits = serde_json::Deserializer::from_slice(&output.get_output().stdout)
        .into_iter::<JsonDiagnostic<'_>>()
        .inspect(|_| diagnostics += 1)
        .flat_map(|d| d.unwrap().children)
        .flat_map(|c| c.spans)
        .filter_map(|s| Some((s.byte_start, s.byte_end, s.suggested_replacement?)))
        .collect::<Vec<_>>();
    // Skip the virtual modifier, conflicts with _guard, _shadow and _auditBefore, and `msg.value`
    // reads: `quote` rules out a non-payable helper, and the write in `record` a `view` one.
    assert_eq!((diagnostics, edits.len()), (9, 3));
    edits.sort_unstable_by_key(|edit| edit.0);
    let mut source = fs::read_to_string(&path).unwrap();
    for (start, end, text) in edits.into_iter().rev() {
        source.replace_range(start as usize..end as usize, &text);
    }
    fs::write(path, source).unwrap();
    cmd.forge_fuse().args(["build", "--no-lint"]).assert_success();
}

#[forgetest]
fn lint_json_compiler_error(prj: _, cmd: _) {
    prj.add_source(
        "Broken",
        r#"pragma solidity ^0.8.30;

contract Broken {
    function f() public {
        uint256 value = missing;
    }
}
"#,
    );

    cmd.args(["lint", "--json"])
        .assert_json_stdout_with_status(false, str![[r#"
{
  "$message_type": "diagnostic",
  "message": "unresolved symbol `missing`",
  "code": {
    "code": "7576",
    "explanation": null
  },
  "level": "error",
  "spans": [
    {
      "file_name": "src/Broken.sol",
      "byte_start": 140,
      "byte_end": 147,
      "line_start": 6,
      "line_end": 6,
      "column_start": 25,
      "column_end": 32,
      "is_primary": true,
      "text": [
        {
          "text": "        uint256 value = missing;",
          "highlight_start": 25,
          "highlight_end": 32
        }
      ],
      "label": null,
      "suggested_replacement": null,
      "suggestion_applicability": null,
      "expansion": null
    }
  ],
  "children": [],
  "rendered": "error[7576]: unresolved symbol `missing`\n  ╭▸ src/Broken.sol:6:25\n  │\n6 │         uint256 value = missing;\n  ╰╴                        ━━━━━━━\n\n"
}
"#]])
        .stderr_eq("");
}

#[forgetest]
fn can_fail_on_lints(prj: _, cmd: _) {
    prj.add_source("ContractWithLints", CONTRACT);

    // -- LINT ALL SEVERITIES [OUTPUT: WARN + NOTE] ----------------------------

    cmd.forge_fuse().arg("lint").assert_success(); // DenyLevel::Never (default)

    prj.update_config(|config| {
        config.deny = DenyLevel::Warnings;
    });
    cmd.forge_fuse().arg("lint").assert_failure();

    prj.update_config(|config| {
        config.deny = DenyLevel::Notes;
    });
    cmd.forge_fuse().arg("lint").assert_failure();

    // cmd flags can override config
    prj.update_config(|config| {
        config.deny = DenyLevel::Never;
    });
    cmd.forge_fuse().args(["lint", "--deny warnings"]).assert_failure();
    cmd.forge_fuse().args(["lint", "--deny notes"]).assert_failure();

    // usage of `--deny-warnings` flag works, but emits a warning
    cmd.forge_fuse().args(["lint", "--deny-warnings"]).assert_failure().stderr_eq(str![[r#"
Warning: `--deny-warnings` is being deprecated in favor of `--deny warnings`.
...

"#]]);

    // usage of `deny_warnings` config works, but emits a warning
    prj.create_file(
        "foundry.toml",
        r#"
[profile.default]
deny_warnings = true
"#,
    );
    cmd.forge_fuse().arg("lint").assert_failure().stderr_eq(str![[r#"
Warning: Key `deny_warnings` is being deprecated in favor of `deny = "warnings"`. It will be removed in future versions.
...

"#]]);

    // -- ONLY LINT LOW SEVERITIES [OUTPUT: NOTE] ------------------------------

    prj.update_config(|config| {
        config.deny_warnings = false;
        config.deny = DenyLevel::Never;
        config.lint.severity = vec![LintSeverity::Info, LintSeverity::Gas, LintSeverity::CodeSize];
    });
    cmd.forge_fuse().arg("lint").assert_success();

    prj.update_config(|config| {
        config.deny = DenyLevel::Warnings;
    });
    cmd.forge_fuse().arg("lint").assert_success();

    prj.update_config(|config| {
        config.deny = DenyLevel::Notes;
    });
    cmd.forge_fuse().arg("lint").assert_failure();

    // cmd flags can override config
    prj.update_config(|config| {
        config.deny = DenyLevel::Never;
    });
    cmd.forge_fuse().args(["lint", "--deny notes"]).assert_failure();
}

// ------------------------------------------------------------------------------------------------

#[test]
fn ensure_no_privileged_lint_id() {
    for lint in registered_lints() {
        assert_ne!(lint.id(), "all", "lint-id 'all' is reserved. Please use a different id");
    }
}

fn registered_lints() -> impl Iterator<Item = &'static SolLint> {
    sol::high::REGISTERED_LINTS
        .iter()
        .chain(sol::med::REGISTERED_LINTS)
        .chain(sol::low::REGISTERED_LINTS)
        .chain(sol::info::REGISTERED_LINTS)
        .chain(sol::gas::REGISTERED_LINTS)
        .chain(sol::codesize::REGISTERED_LINTS)
}

// <https://github.com/foundry-rs/foundry/issues/13107>
#[forgetest]
fn dependency_warnings_do_not_affect_lint_exit_code(prj: _, cmd: _) {
    // Library with code that triggers a solc warning (unused local variable)
    const LIB_WITH_WARNING: &str = r#"
// SPDX-License-Identifier: MIT
pragma solidity ^0.8.0;

library LibWithWarning {
    function foo() internal pure returns (uint256) {
        uint256 unusedVar = 42;
        return 1;
    }
}
"#;

    // Clean contract that imports the library but has no lint issues
    const CLEAN_CONTRACT: &str = r#"
// SPDX-License-Identifier: MIT
pragma solidity ^0.8.0;

import { LibWithWarning } from "../lib/LibWithWarning.sol";

contract CleanContract {
    function bar() public pure returns (uint256) {
        return LibWithWarning.foo();
    }
}
"#;

    prj.add_lib("LibWithWarning", LIB_WITH_WARNING);
    prj.add_source("CleanContract", CLEAN_CONTRACT);

    // Ignore the solc warning so compilation succeeds, but it still gets counted in diagnostics
    prj.update_config(|config| {
        config.ignored_error_codes = vec![SolidityErrorCode::UnusedLocalVariable];
    });

    // Clear cache to force recompilation during lint
    prj.clear_cache();

    // Lint with deny = notes via CLI flag.
    // Should succeed because the linter only counts lint diagnostics, not build-phase warnings.
    cmd.args(["lint", "-D", "notes"]).assert_success();
}

#[forgetest]
fn skips_linting_for_old_solidity_versions(prj: _, cmd: _) {
    const OLD_CONTRACT: &str = r#"
// SPDX-License-Identifier: MIT
pragma solidity ^0.7.0;

contract OldContract {
    uint256 VARIABLE_MIXED_CASE_INFO;

    function FUNCTION_MIXED_CASE_INFO() public {}
}
"#;

    // Add a contract with Solidity 0.7.x which has lint issues
    prj.add_source("OldContract", OLD_CONTRACT);
    prj.update_config(|config| {
        config.lint = LinterConfig {
            severity: vec![],
            exclude_lints: vec![],
            ignore: vec![],
            lint_on_build: true,
            ..Default::default()
        };
    });

    // Run forge build - should SUCCEED without linting
    cmd.arg("build").assert_success().stderr_eq(str![[
        r#"Warning: unable to lint. Solar only supports Solidity versions >=0.8.0

"#
    ]]);

    // Run forge lint - should FAIL
    cmd.forge_fuse().arg("lint").assert_failure().stderr_eq(str![[
        r#"Error: unable to lint. Solar only supports Solidity versions >=0.8.0

"#
    ]]);
}

const PRAGMA_INCONSISTENT_ALPHA: &str = r#"
// SPDX-License-Identifier: MIT
pragma solidity ^0.8.20;

contract Alpha {}
"#;

const PRAGMA_INCONSISTENT_BETA: &str = r#"
// SPDX-License-Identifier: MIT
pragma solidity 0.8.20;

contract Beta {}
"#;

#[forgetest]
fn pragma_inconsistent_cross_file(prj: _, cmd: _) {
    prj.add_source("Alpha", PRAGMA_INCONSISTENT_ALPHA);
    prj.add_source("Beta", PRAGMA_INCONSISTENT_BETA);

    cmd.arg("lint").args(["--only-lint", "pragma-inconsistent"]).assert_success().stderr_eq(str![
        [r#"
note[pragma-inconsistent]: 2 different Solidity pragma version requirements are used: `0.8.20`, `^0.8.20`
  [FILE]:3:1
  │
3 │ pragma solidity ^0.8.20;
  │ ━━━━━━━━━━━━━━━━━━━━━━━━
  │
  ╰ help: https://getfoundry.sh/forge/linting/pragma-inconsistent


"#]
    ]);
}

const PRAGMA_EXACT_A: &str = r#"
// SPDX-License-Identifier: MIT
pragma solidity 0.8.20;

contract A {}
"#;

const PRAGMA_EXACT_B: &str = r#"
// SPDX-License-Identifier: MIT
pragma solidity 0.8.20;

contract B {}
"#;

const PRAGMA_EXACT_C: &str = r#"
// SPDX-License-Identifier: MIT
pragma solidity 0.8.20;

contract C {}
"#;

const PRAGMA_CARET_A: &str = r#"
// SPDX-License-Identifier: MIT
pragma solidity ^0.8.20;

contract A {}
"#;

const PRAGMA_CARET_B: &str = r#"
// SPDX-License-Identifier: MIT
pragma solidity ^0.8.20;

contract B {}
"#;

const PRAGMA_CARET_C: &str = r#"
// SPDX-License-Identifier: MIT
pragma solidity ^0.8.20;

contract C {}
"#;

const NO_PRAGMA_C: &str = r#"
// SPDX-License-Identifier: MIT

contract C {}
"#;

// Multiple files all using the exact same pragma must NOT warn.
#[forgetest]
fn pragma_inconsistent_consistent_exact_no_warning(prj: _, cmd: _) {
    prj.add_source("A", PRAGMA_EXACT_A);
    prj.add_source("B", PRAGMA_EXACT_B);
    prj.add_source("C", PRAGMA_EXACT_C);

    cmd.arg("lint")
        .args(["--only-lint", "pragma-inconsistent"])
        .assert_success()
        .stderr_eq(str![[r#""#]]);
}

// Multiple files all using the exact same caret pragma must NOT warn.
#[forgetest]
fn pragma_inconsistent_consistent_caret_no_warning(prj: _, cmd: _) {
    prj.add_source("A", PRAGMA_CARET_A);
    prj.add_source("B", PRAGMA_CARET_B);

    cmd.arg("lint")
        .args(["--only-lint", "pragma-inconsistent"])
        .assert_success()
        .stderr_eq(str![[r#""#]]);
}

// A single file in the project cannot conflict with itself.
#[forgetest]
fn pragma_inconsistent_single_file_no_warning(prj: _, cmd: _) {
    prj.add_source("A", PRAGMA_CARET_A);

    cmd.arg("lint")
        .args(["--only-lint", "pragma-inconsistent"])
        .assert_success()
        .stderr_eq(str![[r#""#]]);
}

// Even files that share a requirement still emit when ANY other variant exists.
// Two files with `0.8.20` plus one file with `^0.8.20` => 3 emits total.
#[forgetest]
fn pragma_inconsistent_duplicates_among_conflict(prj: _, cmd: _) {
    prj.add_source("A", PRAGMA_EXACT_A);
    prj.add_source("B", PRAGMA_EXACT_B);
    prj.add_source("C", PRAGMA_CARET_C);

    cmd.arg("lint").args(["--only-lint", "pragma-inconsistent"]).assert_success().stderr_eq(str![
        [r#"
note[pragma-inconsistent]: 2 different Solidity pragma version requirements are used: `0.8.20`, `^0.8.20`
  [FILE]:3:1
  │
3 │ pragma solidity 0.8.20;
  │ ━━━━━━━━━━━━━━━━━━━━━━━
  │
  ╰ help: https://getfoundry.sh/forge/linting/pragma-inconsistent


"#]
    ]);
}

// Files without a `pragma solidity` directive must not affect the conflict computation.
// Note: `add_raw_source` is used here to bypass the helper that would otherwise inject a default
// `pragma solidity =<SOLC_VERSION>;` for files that omit one.
#[forgetest]
fn pragma_inconsistent_files_without_pragma(prj: _, cmd: _) {
    prj.add_raw_source("A", PRAGMA_EXACT_A);
    prj.add_raw_source("B", PRAGMA_CARET_B);
    // C has no pragma at all; should be ignored by the cross-file check.
    prj.add_raw_source("C", NO_PRAGMA_C);

    cmd.arg("lint").args(["--only-lint", "pragma-inconsistent"]).assert_success().stderr_eq(str![
        [r#"
note[pragma-inconsistent]: 2 different Solidity pragma version requirements are used: `0.8.20`, `^0.8.20`
  [FILE]:3:1
  │
3 │ pragma solidity 0.8.20;
  │ ━━━━━━━━━━━━━━━━━━━━━━━
  │
  ╰ help: https://getfoundry.sh/forge/linting/pragma-inconsistent


"#]
    ]);
}

// A suppression that does not suppress any diagnostic is only reported with the opt-in flag, at the
// directive's own location.
#[forgetest]
fn report_unused_suppressions_reports_unused(prj: _, cmd: _) {
    prj.add_source(
        "Unused",
        r#"
contract Unused {
    function f() public pure returns (uint256) {
        // forge-lint: disable-next-line(divide-before-multiply)
        return 42;
    }
}
"#,
    );

    // Without the flag nothing is reported.
    cmd.args(["lint", "--only-lint", "divide-before-multiply"]).assert_success().stderr_eq("");

    cmd.forge_fuse()
        .args(["lint", "--only-lint", "divide-before-multiply", "--report-unused-suppressions"])
        .assert_success()
        .stderr_eq(str![[r#"
warning: unused lint suppression for 'divide-before-multiply'
  [FILE]:6:9
  │
6 │         // forge-lint: disable-next-line(divide-before-multiply)
  ╰╴        ━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━


"#]]);
}

// A suppression that actually silences a diagnostic is not reported as unused.
#[forgetest]
fn report_unused_suppressions_ignores_used(prj: _, cmd: _) {
    prj.add_source(
        "Used",
        r#"
contract Used {
    function f() public pure returns (uint256) {
        // forge-lint: disable-next-line(divide-before-multiply)
        return (1 / 2) * 3;
    }
}
"#,
    );

    cmd.args(["lint", "--only-lint", "divide-before-multiply", "--report-unused-suppressions"])
        .assert_success()
        .stderr_eq("");
}

// For a directive listing several ids, only the ids that suppressed nothing are reported.
#[forgetest]
fn report_unused_suppressions_reports_individual_ids(prj: _, cmd: _) {
    prj.add_source(
        "Partial",
        r#"
contract Partial {
    function f() public pure returns (uint256) {
        // forge-lint: disable-next-line(divide-before-multiply, incorrect-shift)
        return (1 / 2) * 3;
    }
}
"#,
    );

    cmd.args([
        "lint",
        "--only-lint",
        "divide-before-multiply",
        "incorrect-shift",
        "--report-unused-suppressions",
    ])
    .assert_success()
    .stderr_eq(str![[r#"
warning: unused lint suppression for 'incorrect-shift'
  [FILE]:6:9
  │
6 │         // forge-lint: disable-next-line(divide-before-multiply, incorrect-shift)
  ╰╴        ━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━


"#]]);
}

// Every supported directive kind receives credit when it suppresses a diagnostic, including all
// overlapping ranges.
#[forgetest]
fn report_unused_suppressions_supports_all_directive_kinds(prj: _, cmd: _) {
    prj.add_source(
        "DirectiveKinds",
        r#"
contract DirectiveKinds {
    function line() public pure returns (uint256) {
        return (1 / 2) * 3; // forge-lint: disable-line(divide-before-multiply)
    }

    function nextLine() public pure returns (uint256) {
        // forge-lint: disable-next-line(all, divide-before-multiply)
        return (1 / 2) * 3;
    }

    // forge-lint: disable-next-item(divide-before-multiply)
    function nextItem() public pure returns (uint256) {
        return (1 / 2) * 3;
    }

    // forge-lint: disable-start(all)
    // forge-lint: disable-start(divide-before-multiply)
    function blockRange() public pure returns (uint256) {
        return (1 / 2) * 3;
    }
    // forge-lint: disable-end(divide-before-multiply)
    // forge-lint: disable-end(all)
}
"#,
    );

    cmd.args(["lint", "--only-lint", "divide-before-multiply", "--report-unused-suppressions"])
        .assert_success()
        .stderr_eq("");
}

// Nested blocks retain separate directive identities, so an unused inner block is reported even
// when the outer block suppresses a diagnostic.
#[forgetest]
fn report_unused_suppressions_reports_unused_nested_block(prj: _, cmd: _) {
    prj.add_source(
        "Nested",
        r#"
contract Nested {
    // forge-lint: disable-start(divide-before-multiply)
    function usedOuter() public pure returns (uint256) {
        return (1 / 2) * 3;
    }
    // forge-lint: disable-start(divide-before-multiply)
    function unusedInner() public pure returns (uint256) {
        return 42;
    }
    // forge-lint: disable-end(divide-before-multiply)
    // forge-lint: disable-end(divide-before-multiply)
}
"#,
    );

    cmd.args(["lint", "--only-lint", "divide-before-multiply", "--report-unused-suppressions"])
        .assert_success()
        .stderr_eq(str![[r#"
warning: unused lint suppression for 'divide-before-multiply'
  [FILE]:9:5
  │
9 │     // forge-lint: disable-start(divide-before-multiply)
  ╰╴    ━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━


"#]]);
}

// Directives without a target are still tracked and reported as unused.
#[forgetest]
fn report_unused_suppressions_reports_missing_targets(prj: _, cmd: _) {
    prj.add_source(
        "MissingTargets",
        concat!(
            "contract MissingTargets {}\n",
            "// forge-lint: disable-next-item(divide-before-multiply)\n",
            "// forge-lint: disable-next-line(divide-before-multiply)",
        ),
    );

    cmd.args(["lint", "--only-lint", "divide-before-multiply", "--report-unused-suppressions"])
        .assert_success()
        .stderr_eq(str![[r#"
warning: unused lint suppression for 'divide-before-multiply'
  [FILE]:4:1
  │
4 │ // forge-lint: disable-next-item(divide-before-multiply)
  ╰╴━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━

warning: unused lint suppression for 'divide-before-multiply'
  [FILE]:5:1
  │
5 │ // forge-lint: disable-next-line(divide-before-multiply)
  ╰╴━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━


"#]]);
}

// Catch-all suppressions are not assessed in a source where the selected lint is ineligible.
#[forgetest]
fn report_unused_suppressions_ignores_sources_without_active_lints(prj: _, cmd: _) {
    let script = prj.add_script(
        "NoActiveLints",
        r#"
contract NoActiveLints {
    function f() public pure returns (uint256) {
        // forge-lint: disable-next-line(all)
        return 42;
    }
}
"#,
    );

    cmd.args([
        "lint",
        script.to_str().unwrap(),
        "--only-lint",
        "divide-before-multiply",
        "--report-unused-suppressions",
    ])
    .assert_success()
    .stderr_eq(SKIPPED_LINTS_WARNING);
}

// Only suppressions for rules active in the current run are assessed, while import diagnostics
// still credit the importing file's directive.
#[forgetest]
fn report_unused_suppressions_respects_active_lints_and_import_spans(prj: _, cmd: _) {
    prj.add_source("Imported", "contract Imported {}\n");
    prj.add_source(
        "Importer",
        r#"
// forge-lint: disable-next-line(unused-import)
import { Imported } from "./Imported.sol";

contract Importer {
    // forge-lint: disable-next-line(unsafe-typecast)
    function f() public pure returns (uint256) { return 42; }
}
"#,
    );

    cmd.args(["lint", "--only-lint", "unused-import", "--report-unused-suppressions"])
        .assert_success()
        .stderr_eq("");
}

// Repeated paths share one suppression state and cannot create a false unused warning.
#[forgetest]
fn report_unused_suppressions_deduplicates_input_paths(prj: _, cmd: _) {
    let source = prj.add_source(
        "Duplicate",
        r#"
contract Duplicate {
    function f() public pure returns (uint256) {
        // forge-lint: disable-next-line(divide-before-multiply)
        return (1 / 2) * 3;
    }
}
"#,
    );
    let source = source.to_str().unwrap();

    cmd.args([
        "lint",
        source,
        source,
        "--only-lint",
        "divide-before-multiply",
        "--report-unused-suppressions",
    ])
    .assert_success()
    .stderr_eq("");
}

// Unused suppression warnings use the regular diagnostic emitter and participate in deny handling.
#[forgetest]
fn report_unused_suppressions_supports_json_and_deny(prj: _, cmd: _) {
    prj.add_source(
        "Json",
        r#"
contract Json {
    // forge-lint: disable-next-item(divide-before-multiply)
    function f() public pure returns (uint256) { return 42; }
}
"#,
    );

    cmd.args([
        "lint",
        "--only-lint",
        "divide-before-multiply",
        "--report-unused-suppressions",
        "--deny",
        "warnings",
    ])
    .assert_failure()
    .stderr_eq(str![[r#"
warning: unused lint suppression for 'divide-before-multiply'
  [FILE]:5:5
  │
5 │     // forge-lint: disable-next-item(divide-before-multiply)
  ╰╴    ━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━

Error: aborting due to 1 linter warning(s)

"#]]);

    cmd.forge_fuse()
        .args([
            "lint",
            "--only-lint",
            "divide-before-multiply",
            "--report-unused-suppressions",
            "--json",
            "--deny",
            "warnings",
        ])
        .assert_json_stdout_with_status(
            false,
            str![[r#"
{
  "$message_type": "diagnostic",
  "message": "unused lint suppression for 'divide-before-multiply'",
  "code": null,
  "level": "warning",
  "spans": [
    {
      "file_name": "src/Json.sol",
      "byte_start": 92,
      "byte_end": 148,
      "line_start": 5,
      "line_end": 5,
      "column_start": 5,
      "column_end": 61,
      "is_primary": true,
      "text": [
        {
          "text": "    // forge-lint: disable-next-item(divide-before-multiply)",
          "highlight_start": 5,
          "highlight_end": 61
        }
      ],
      "label": null,
      "suggested_replacement": null,
      "suggestion_applicability": null,
      "expansion": null
    }
  ],
  "children": [],
  "rendered": "warning: unused lint suppression for 'divide-before-multiply'\n  ╭▸ src/Json.sol:5:5\n  │\n5 │     // forge-lint: disable-next-item(divide-before-multiply)\n  ╰╴    ━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━\n\n"
}
"#]],
        )
        .stderr_eq(str![[r#"
Error: aborting due to 1 linter warning(s)

"#]]);
}

#[forgetest]
fn inline_config_preserves_doc_suppression_after_unmatched_fmt_end(prj: _, cmd: _) {
    for directives in [
        "",
        "// forgefmt: disable-end",
        "// forgefmt: disable-end\n// forgefmt: disable-end",
        r#"// forgefmt: disable-end
// forgefmt: disable-start
// forgefmt: disable-start
// forgefmt: disable-end
// forgefmt: disable-end
// forgefmt: disable-end"#,
    ] {
        prj.add_source(
            "Suppression",
            &format!(
                r#"
contract Suppression {{
    uint256 public reported;
{directives}
    /** forge-lint: disable-next-line(uninitialized-state) */
    uint256 public suppressed;
}}
"#
            ),
        );

        cmd.forge_fuse()
            .args(["lint", "--only-lint", "uninitialized-state"])
            .assert_success()
            .stdout_eq("")
            .stderr_eq(str![[r#"
warning[uninitialized-state]: state variable is read but never written
  [FILE]:5:5
  │
5 │     uint256 public reported;
  │     ━━━━━━━━━━━━━━━━━━━━━━━
  │
  ╰ help: https://getfoundry.sh/forge/linting/uninitialized-state


"#]]);
    }
}

// A library reached through an absolute `src/` import becomes an include path, so lint must not
// load a file from disk where it could match the library's own copy of a shared package.
#[forgetest]
fn lint_resolves_nested_library_absolute_imports(prj: _, cmd: _) {
    for shared in ["lib/shared/src", "lib/dep/lib/shared/src"] {
        prj.create_file(format!("{shared}/Value.sol"), "pragma solidity ^0.8.0; contract Value {}");
        // Only imports, so the build writes no artifact for it.
        prj.create_file(
            format!("{shared}/Alias.sol"),
            r#"pragma solidity ^0.8.0; import {Value as Alias} from "./Value.sol";"#,
        );
    }
    prj.create_file("lib/dep/src/Base.sol", "pragma solidity ^0.8.0; contract Base {}");
    prj.create_file(
        "lib/dep/src/Dep.sol",
        r#"pragma solidity ^0.8.0; import "src/Base.sol"; contract Dep is Base {}"#,
    );
    prj.add_source(
        "UsesDep.sol",
        r#"pragma solidity ^0.8.0; import {Alias} from "shared/Alias.sol"; import {Dep} from "dep/Dep.sol"; contract UsesDep is Dep {}"#,
    );
    prj.add_test(
        "UsesDep.t.sol",
        r#"pragma solidity ^0.8.0; import "../src/UsesDep.sol"; contract UsesDepTest { function test_dep() public {} }"#,
    );

    cmd.arg("build").assert_success();
    cmd.forge_fuse().arg("lint").assert_success();
    // Lint diagnostics during `forge test` don't fail the run, so check none were printed.
    cmd.forge_fuse().arg("test").assert_success().stderr_eq(str![[""]]);
}

#[cfg(unix)]
#[forgetest]
fn build_lints_symlink_with_relative_import(prj: _, cmd: _) {
    let entry = prj.create_file(
        "hidden/Entry.sol",
        r#"pragma solidity ^0.8.0;
import {Dep} from "./Dep.sol";
contract Entry is Dep {
    uint256 public Bad_Name;
}"#,
    );
    prj.create_file("examples/Dep.sol", "pragma solidity ^0.8.0; contract Dep {}");
    std::os::unix::fs::symlink(entry, prj.root().join("examples/Entry.sol")).unwrap();
    prj.update_config(|config| config.lint.severity = vec![LintSeverity::Info]);

    cmd.args(["build", "examples"]).assert_success().stderr_eq(str![[r#"
note[mixed-case-variable]: mutable variable name is not `mixedCase`
  [FILE]:4:20
  │
4 │     uint256 public Bad_Name;
  │                    ━━━━━━━━ help: consider using: `badName`
  │
  ╰ help: https://getfoundry.sh/forge/linting/mixed-case-variable


"#]]);

    for ignored in ["examples/**", "hidden/**"] {
        prj.update_config(|config| config.lint.ignore = vec![ignored.into()]);
        cmd.forge_fuse().args(["build", "examples", "-D", "notes"]).assert_success().stderr_eq("");
    }

    prj.create_file(
        "shared/Nested.sol",
        "pragma solidity ^0.8.0; contract Nested { uint256 public Bad_Name; }",
    );
    std::os::unix::fs::symlink("../shared", prj.root().join("examples/nested")).unwrap();
    std::os::unix::fs::symlink("examples", prj.root().join("suite")).unwrap();
    for ignored in ["suite/**", "examples/**"] {
        prj.update_config(|config| config.lint.ignore = vec![ignored.into()]);
        for dir in ["suite", "examples"] {
            cmd.forge_fuse().args(["build", dir, "-D", "notes"]).assert_success().stderr_eq("");
        }
    }
}

// Symlinked sources are loaded under their canonical path and must still be linted.
#[cfg(unix)]
#[forgetest]
fn lint_symlinked_source(prj: _, cmd: _) {
    prj.create_file(
        "hidden/Entry.sol",
        "pragma solidity ^0.8.0; contract Entry { function f() public { uint256 BAD_CASE = 1; } }",
    );
    std::os::unix::fs::symlink(
        prj.root().join("hidden/Entry.sol"),
        prj.root().join("src/Entry.sol"),
    )
    .unwrap();

    cmd.args(["lint", "--only-lint", "mixed-case-variable"])
        .assert_success()
        .stderr_eq(str![[r#"
note[mixed-case-variable]: mutable variable name is not `mixedCase`
  [FILE]:1:72
  │
1 │ pragma solidity ^0.8.0; contract Entry { function f() public { uint256 BAD_CASE = 1; } }
  │                                                                        ━━━━━━━━ help: consider using: `badCase`
  │
  ╰ help: https://getfoundry.sh/forge/linting/mixed-case-variable


"#]]);

    // A test alias listed first must not hide the source's lints.
    std::os::unix::fs::symlink(prj.root().join("src/Entry.sol"), prj.root().join("test/Alias.sol"))
        .unwrap();
    cmd.forge_fuse()
        .args(["lint", "test/Alias.sol", "src/Entry.sol", "--only-lint", "mixed-case-variable"])
        .assert_success()
        .stderr_eq(str![[r#"
note[mixed-case-variable]: mutable variable name is not `mixedCase`
  [FILE]:1:72
  │
1 │ pragma solidity ^0.8.0; contract Entry { function f() public { uint256 BAD_CASE = 1; } }
  │                                                                        ━━━━━━━━ help: consider using: `badCase`
  │
  ╰ help: https://getfoundry.sh/forge/linting/mixed-case-variable


"#]]);

    prj.update_config(|config| config.lint.severity = vec![LintSeverity::Info]);
    let shared_tests = prj.root().join("vendor/suite");
    fs::create_dir_all(prj.root().join("vendor")).unwrap();
    fs::rename(&prj.paths().tests, &shared_tests).unwrap();
    std::os::unix::fs::symlink(&shared_tests, &prj.paths().tests).unwrap();
    let outside = tempfile::tempdir().unwrap();
    std::os::unix::fs::symlink(prj.root(), outside.path().join("workspace")).unwrap();
    let mut targets = vec!["vendor/suite", "test", "workspace/test"];
    if prj.root().join("TEST").is_dir() {
        targets.push("TEST");
    }
    for target in targets {
        cmd.forge_fuse()
            .current_dir(outside.path())
            .args(["build", "--root", "workspace", target])
            .assert_success()
            .stderr_eq("");
    }

    // Relative imports resolve through the `test` link, not its target in `vendor/suite`.
    fs::write(
        shared_tests.join("Import.t.sol"),
        r#"pragma solidity ^0.8.0;
import {Entry} from "../src/Entry.sol";
contract ImportTest is Entry { uint256 public Bad_Name; }"#,
    )
    .unwrap();
    for target in ["test", "test/Import.t.sol"] {
        cmd.forge_fuse().args(["build", target]).assert_success().stderr_eq("");
    }

    // A linked directory inside `test` keeps the test policy.
    fs::remove_file(shared_tests.join("Import.t.sol")).unwrap();
    fs::create_dir_all(prj.root().join("shared")).unwrap();
    fs::write(
        prj.root().join("shared/Helper.sol"),
        "pragma solidity ^0.8.0; contract Helper { uint256 public Bad_Name; }",
    )
    .unwrap();
    std::os::unix::fs::symlink(prj.root().join("shared"), shared_tests.join("shared")).unwrap();
    cmd.forge_fuse().args(["build", "test"]).assert_success().stderr_eq("");
    cmd.forge_fuse().args(["lint", "test"]).assert_success().stderr_eq("");
}

#[cfg(unix)]
#[forgetest]
fn build_lints_symlinked_test_dir_with_relative_import(prj: _, cmd: _) {
    prj.add_source("Vm", "interface Vm { function readFile(string calldata path) external; }");
    prj.create_file(
        "vendor/suite/Entry.t.sol",
        r#"pragma solidity ^0.8.0;
import {Vm} from "../src/Vm.sol";
contract Entry {
    function Read_File(Vm vm) external {
        vm.readFile("input.txt");
    }
}"#,
    );
    fs::remove_dir(&prj.paths().tests).unwrap();
    std::os::unix::fs::symlink("vendor/suite", &prj.paths().tests).unwrap();
    prj.update_config(|config| config.lint.severity = vec![LintSeverity::Info]);

    cmd.args(["build", "test"]).assert_success().stderr_eq(str![[r#"
note[unsafe-cheatcode]: usage of unsafe cheatcodes that can perform dangerous operations
  [FILE]:5:12
  │
5 │         vm.readFile("input.txt");
  │            ━━━━━━━━
  │
  ╰ help: https://getfoundry.sh/forge/linting/unsafe-cheatcode


"#]]);
}

// Retargeting a directory symlink changes which rules apply, so it must not replay the old result.
#[cfg(unix)]
#[forgetest]
fn build_lint_cache_follows_retargeted_directory_symlink(prj: _, cmd: _) {
    let source = "// SPDX-License-Identifier: MIT\npragma solidity ^0.8.0;\n\ncontract A {\n    uint256 public value;\n}\n";
    fs::write(prj.paths().tests.join("A.sol"), source).unwrap();
    fs::write(prj.paths().sources.join("A.sol"), source).unwrap();
    std::os::unix::fs::symlink("test", prj.root().join("suite")).unwrap();
    cmd.args(["build", "suite/A.sol", "-D", "warnings"]).assert_success();

    fs::remove_file(prj.root().join("suite")).unwrap();
    std::os::unix::fs::symlink("src", prj.root().join("suite")).unwrap();
    cmd.assert_failure().stderr_eq(str![[r#"
warning[uninitialized-state]: state variable is read but never written
  [FILE]:5:5
  │
5 │     uint256 public value;
  │     ━━━━━━━━━━━━━━━━━━━━
  │
  ╰ help: https://getfoundry.sh/forge/linting/uninitialized-state

Error: post-build lint step failed

Context:
- aborting due to 1 linter warning(s)

"#]]);
}

// `forge clean` removes the cache directory along with the stored lint result.
#[forgetest]
fn clean_removes_cache_dir_with_lint_result(prj: _, cmd: _) {
    prj.add_source("CounterAWithLints", COUNTER_A);
    cmd.arg("build").assert_success();
    assert!(prj.root().join("cache/lint-cache.json").exists());

    cmd.forge_fuse().arg("clean").assert_success();
    assert!(!prj.root().join("cache").exists());

    // A denied build stores only the lint result.
    cmd.forge_fuse().args(["build", "-D", "warnings"]).assert_failure();
    assert_eq!(fs::read_dir(prj.root().join("cache")).unwrap().count(), 1);

    cmd.forge_fuse().arg("clean").assert_success();
    assert!(!prj.root().join("cache").exists());
}

// `--force` lints again even when cleaning cannot remove the stored result.
#[cfg(unix)]
#[forgetest]
fn build_force_relints_when_cache_dir_is_readonly(prj: _, cmd: _) {
    use std::os::unix::fs::PermissionsExt;

    prj.add_source(
        "A",
        "// SPDX-License-Identifier: MIT\npragma solidity ^0.8.0;\n\ncontract A {\n    uint256 public value;\n}\n",
    );
    cmd.args(["build", "-D", "warnings"]).assert_failure();

    mark_lint_cache(&prj);
    let cache_dir = prj.root().join("cache");
    fs::set_permissions(&cache_dir, fs::Permissions::from_mode(0o555)).unwrap();
    let output = cmd.forge_fuse().args(["build", "-D", "warnings", "--force"]).assert_failure();
    fs::set_permissions(&cache_dir, fs::Permissions::from_mode(0o755)).unwrap();
    output.stderr_eq(str![[r#"
warning[uninitialized-state]: state variable is read but never written
  [FILE]:5:5
  │
5 │     uint256 public value;
  │     ━━━━━━━━━━━━━━━━━━━━
  │
  ╰ help: https://getfoundry.sh/forge/linting/uninitialized-state

Error: post-build lint step failed

Context:
- aborting due to 1 linter warning(s)

"#]]);
}

/// Replaces the stored lint output with a marker, so a test can tell a replay from a new lint run.
fn mark_lint_cache(prj: &TestProject) {
    let cache = prj.root().join("cache/lint-cache.json");
    let mut entry: serde_json::Value = serde_json::from_slice(&fs::read(&cache).unwrap()).unwrap();
    entry["output"] = "replayed lint output\n".into();
    fs::write(&cache, serde_json::to_vec(&entry).unwrap()).unwrap();
}

#[forgetest]
fn lint_missing_file_names_path(cmd: _) {
    cmd.args(["lint", "src/Missing.sol"]).assert_failure().stderr_eq(str![[r#"
Error: could not resolve `src/Missing.sol`

Context:
- [..] (os error 2)

"#]]);
}
