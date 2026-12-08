use alloy_primitives::U256;
use foundry_compilers::artifacts::{BytecodeHash, output_selection::ContractOutputSelection};
use foundry_test_utils::util::{OutputExt, SOLC_VERSION};
use itertools::Itertools;
use std::path::Path;

#[forgetest]
#[cfg(unix)]
fn debugger_selects_once_across_network_passes(prj: _) {
    use rexpect::{Encoding, process::wait::WaitStatus, reader::Options, spawn_with_options};

    const TIMEOUT_MS: u64 = 30_000;

    prj.add_test(
        "MultiNetwork.t.sol",
        r#"
contract MultiNetworkTest {
    function testDefault() public {}

    /// forge-config: default.networks.network = "tempo"
    function testTempo() public {}
}
"#,
    );

    let dump_path = prj.root().join("debug.json");
    let mut command = std::process::Command::new(env!("CARGO_BIN_EXE_forge"));
    command
        .current_dir(prj.root())
        .env_remove("CI")
        .env("NO_COLOR", "1")
        .env("TERM", "dumb")
        .args(["test", "--debug", "--dump"])
        .arg(&dump_path);

    let mut session = spawn_with_options(
        command,
        Options {
            timeout_ms: Some(TIMEOUT_MS),
            strip_ansi_escape_codes: true,
            encoding: Encoding::UTF8,
        },
    )
    .unwrap();

    session.exp_string("Select a test to debug:").unwrap();
    session.send("\x1b[B\x1b[B\r").unwrap();
    session.flush().unwrap();

    let output = session.exp_eof().unwrap();
    assert!(
        matches!(session.process.wait().unwrap(), WaitStatus::Exited(_, 0)),
        "debug command failed: {output}"
    );
    assert_eq!(
        output.matches("Select a test to debug:").count(),
        1,
        "selection picker repeated: {output}"
    );
    assert!(output.contains("[PASS] testTempo()"), "selected test did not run: {output}");
    assert!(!output.contains("[PASS] testDefault()"), "unselected test also ran: {output}");
    assert!(dump_path.exists(), "debugger dump was not created");
    serde_json::from_slice::<serde_json::Value>(
        &std::fs::read(dump_path.join("trace.json")).unwrap(),
    )
    .unwrap();
}

// Sets up a debuggable test case.
// Run with `cargo test-debugger`.
#[forgetest]
#[ignore = "ran manually"]
#[expect(clippy::disallowed_macros, reason = "prints the setup for a manual debug session")]
fn manual_debug_setup(prj: _, cmd: _) {
    cmd.args(["init", "--force"]).arg(prj.root()).assert_success().stdout_eq(str![""]).stderr_eq(
        str![[r#"
Warning: Target directory is not empty, but `--force` was specified
Initializing [..]...
Installing forge-std in [..] (url: https://github.com/foundry-rs/forge-std, tag: None)
...
    Installed forge-std[..]
    Initialized forge project

"#]],
    );

    prj.add_source("Counter2.sol", r#"
contract A {
    address public a;
    uint public b;
    int public c;
    bytes32 public d;
    bool public e;
    bytes public f;
    string public g;

    constructor(address _a, uint _b, int _c, bytes32 _d, bool _e, bytes memory _f, string memory _g) {
        a = _a;
        b = _b;
        c = _c;
        d = _d;
        e = _e;
        f = _f;
        g = _g;
    }

    function getA() public view returns (address) {
        return a;
    }

    function setA(address _a) public {
        a = _a;
    }
}"#,
    );

    let script = prj.add_script("Counter.s.sol", r#"
import "../src/Counter2.sol";
import "forge-std/Script.sol";
import "forge-std/Test.sol";

contract B is A {
    A public other;
    address public self = address(this);

    constructor(address _a, uint _b, int _c, bytes32 _d, bool _e, bytes memory _f, string memory _g)
        A(_a, _b, _c, _d, _e, _f, _g)
    {
        other = new A(_a, _b, _c, _d, _e, _f, _g);
    }
}

contract Script0 is Script, Test {
    function run() external {
        assertEq(uint256(1), uint256(1));

        vm.startBroadcast();
        B b = new B(msg.sender, 2 ** 32, -1 * (2 ** 32), keccak256(abi.encode(1)), true, "abcdef", "hello");
        assertEq(b.getA(), msg.sender);
        b.setA(tx.origin);
        assertEq(b.getA(), tx.origin);
        address _b = b.self();
        bytes32 _d = b.d();
        bytes32 _d2 = b.other().d();
    }
}"#,
    );

    cmd.forge_fuse().args(["build"]).assert_success();

    cmd.args([
        "script",
        script.to_str().unwrap(),
        "--root",
        prj.root().to_str().unwrap(),
        "--tc=Script0",
        "--debug",
    ]);
    eprintln!("root: {}", prj.root().display());
    let cmd_path = Path::new(cmd.cmd().get_program()).canonicalize().unwrap();
    let args = cmd.cmd().get_args().map(|s| s.to_str().unwrap()).format(" ");
    eprintln!(" cmd: {} {args}", cmd_path.display());
    std::mem::forget(prj);
}

// Drives a soldb session over stdin and checks a `vm.breakpoint` stop, a source stop, variables,
// frames, and the `--dump` bundle. Dynamic test linking rewrites `new Counter()` in the test, so
// the test file's lines come from the source the compiler saw.
#[forgetest]
fn debugger_soldb_session(prj: _, cmd: _) {
    prj.add_source(
        "Counter.sol",
        r#"
contract Counter {
    uint256 public number;

    function setNumber(uint256 newNumber) public {
        number = newNumber;
    }

    function increment() public {
        uint256 next = number + 1;
        number = next;
    }
}
"#,
    );
    prj.add_test(
        "Counter.t.sol",
        r#"
import {Counter} from "../src/Counter.sol";

interface Vm {
    function breakpoint(string calldata char) external;
}

contract CounterTest {
    Vm constant vm = Vm(address(uint160(uint256(keccak256("hevm cheat code")))));
    Counter counter;

    function setUp() public {
        counter = new Counter();
    }

    function test_increment() public {
        counter.setNumber(41);
        vm.breakpoint("a");
        counter.increment();
        require(counter.number() == 42, "wrong number");
    }
}
"#,
    );

    cmd.args(["test", "--debug", "--mt", "test_increment"])
        .stdin("break src/Counter.sol:13\ncontinue\ncontinue\nvars\nbacktrace\nquit\n")
        .assert_success()
        .stdout_eq(str![[r#"
[COMPILING_FILES] with [SOLC_VERSION]
[SOLC_VERSION] [ELAPSED]
Compiler run successful!

Ran 1 test for test/Counter.t.sol:CounterTest
[PASS] test_increment() ([GAS])
Suite result: ok. 1 passed; 0 failed; 0 skipped; [ELAPSED]

Ran 1 test suite [ELAPSED]: 1 tests passed, 0 failed, 0 skipped (1 total tests)
Loaded trace with 1125 steps.
Sources loaded for: CounterTest (0x7fa9385be102ac3eac297483dd6233d62b3e1496), Counter (0x5615deb798bb3e4dfa0139dfa1b3d433cc23b72f)
test/Counter.t.sol:10  (step 0/1124, pc 0, PUSH1, gas 1073664226)
   10 | contract CounterTest {
Breakpoint #2 set at src/Counter.sol:13
Breakpoint #1 hit at step 710, PC 529 if step >= 304 && step < 1125 && depth == 1
test/Counter.t.sol:20 in test_increment  (step 710/1124, pc 529, CALL, gas 1073668730)
   20 |         vm.breakpoint("a");
Breakpoint #2 hit at step 868, src/Counter.sol:13
src/Counter.sol:13 in increment  (step 868/1124, pc 167, DUP1, gas 1056889650)
   13 |         number = next;
warning: local variables are inferred from the legacy source map and the stack layout of solc's legacy code generator, not from compiler-reported variable locations
uint256 next = 42 [stack+2]
State:
uint256 number = 41 [slot 0x0]
#0  increment at src/Counter.sol:13  step 868, PC 167
#1  Counter at src/Counter.sol:4  step 799, PC 62
#2  test_increment at test/Counter.t.sol:21  step 765, PC 652
#3  CounterTest at test/Counter.t.sol:10  step 332, PC 51
Exiting debugger.

"#]]);

    // `--dump` writes a bundle that soldb's own tools read instead.
    let dump_dir = prj.root().join("soldb");
    cmd.forge_fuse()
        .args(["test", "--debug", "--mt", "test_increment", "--dump"])
        .arg(&dump_dir)
        .assert_success();
    let read_json = |path: &str| {
        serde_json::from_slice::<serde_json::Value>(&std::fs::read(dump_dir.join(path)).unwrap())
            .unwrap()
    };
    // Every program names the hash of its code, which depends on the compiled bytecode.
    let mut mapping = read_json("contracts.json");
    for entry in mapping["contracts"].as_array_mut().unwrap() {
        assert!(entry.as_object_mut().unwrap().remove("code_hash").unwrap().is_string());
    }
    assert_eq!(
        mapping,
        serde_json::json!({ "contracts": [
            {
                "address": "0x5615deb798bb3e4dfa0139dfa1b3d433cc23b72f",
                "name": "Counter",
                "debug_dir": "0x5615deb798bb3e4dfa0139dfa1b3d433cc23b72f",
            },
            {
                "address": "0x7fa9385be102ac3eac297483dd6233d62b3e1496",
                "name": "CounterTest",
                "debug_dir": "0x7fa9385be102ac3eac297483dd6233d62b3e1496",
            },
        ]})
    );
    assert!(dump_dir.join("0x5615deb798bb3e4dfa0139dfa1b3d433cc23b72f/combined.json").exists());
    assert!(dump_dir.join("src/Counter.sol").exists());
    let trace = read_json("trace.json");
    let calls = trace["artifacts"]["calls"]
        .as_array()
        .unwrap()
        .iter()
        .map(|call| (call["call_type"].as_str().unwrap(), call["entry_step"].as_u64()))
        .collect::<Vec<_>>();
    assert_eq!(trace["backend"], "foundry");
    assert_eq!(trace["steps"].as_array().unwrap().len(), 1125);
    assert_eq!(
        calls,
        [
            ("CALL", Some(17)),
            // `vm.deployCode` runs no step of its own, so the creation it makes owns its steps.
            ("CALL", None),
            ("CALL", Some(304)),
            ("CALL", Some(469)),
            ("CALL", Some(711)),
            ("CALL", Some(766)),
            ("STATICCALL", Some(924))
        ]
    );
}

// Transient storage resets after setup, and the return buffer survives the following local steps.
#[forgetest]
fn debugger_soldb_transient_storage_and_return_data(prj: _, cmd: _) {
    prj.add_test(
        "TraceData.t.sol",
        r#"
contract TraceDataTest {
    function setUp() public {
        assembly { tstore(7, 99) }
    }

    function value() external pure returns (uint256) {
        return 42;
    }

    function test_data() public {
        uint256 result;
        assembly { result := tload(7) }
        require(result == 0);
        result = this.value();
        assembly { tstore(7, result) }
        assembly { result := tload(7) }
        require(result == 42);
    }
}
"#,
    );
    cmd.args(["test", "--debug", "--mt", "test_data"])
        .stdin("break test/TraceData.t.sol:16\nbreak test/TraceData.t.sol:20\ncontinue\ntransient\ncontinue\ntransient\nreturndata\nquit\n")
        .assert_success()
        .stdout_eq(str![[r#"
[COMPILING_FILES] with [SOLC_VERSION]
[SOLC_VERSION] [ELAPSED]
Compiler run successful!

Ran 1 test for test/TraceData.t.sol:TraceDataTest
[PASS] test_data() ([GAS])
Suite result: ok. 1 passed; 0 failed; 0 skipped; [ELAPSED]

Ran 1 test suite [ELAPSED]: 1 tests passed, 0 failed, 0 skipped (1 total tests)
Loaded trace with 342 steps.
Sources loaded for: TraceDataTest (0x7fa9385be102ac3eac297483dd6233d62b3e1496)
test/TraceData.t.sol:4  (step 0/341, pc 0, PUSH1, gas 1073680956)
    4 | contract TraceDataTest {
Breakpoint #1 set at test/TraceData.t.sol:16
Breakpoint #2 set at test/TraceData.t.sol:20
Breakpoint #1 hit at step 96, test/TraceData.t.sol:16
test/TraceData.t.sol:16 in test_data  (step 96/341, pc 139, PUSH0, gas 1073720494)
   16 |         require(result == 0);
Transient storage: of 0x7fa9385be102ac3eac297483dd6233d62b3e1496
  0x7 = 0x0
Breakpoint #2 hit at step 332, test/TraceData.t.sol:20
test/TraceData.t.sol:20 in test_data  (step 332/341, pc 270, PUSH1, gas 1073719426)
   20 |         require(result == 42);
Transient storage: of 0x7fa9385be102ac3eac297483dd6233d62b3e1496
  0x7 = 0x2a
Return data: 32 bytes
0x000000000000000000000000000000000000000000000000000000000000002a
Exiting debugger.

"#]]);
}

// Opens a script in soldb and checks a stop inside a contract the script creates.
#[forgetest]
fn script_debugger_soldb_session(prj: _, cmd: _) {
    prj.add_source(
        "Counter.sol",
        r#"
contract Counter {
    uint256 public number;

    function increment() public {
        number = number + 1;
    }
}
"#,
    );
    prj.add_script(
        "Counter.s.sol",
        r#"
import {Counter} from "../src/Counter.sol";

contract CounterScript {
    function run() public {
        Counter counter = new Counter();
        counter.increment();
        counter.increment();
    }
}
"#,
    );

    cmd.args(["script", "script/Counter.s.sol", "--debug"])
        .stdin("break src/Counter.sol:8\ncontinue\ncontinue\nvars\nbacktrace\nquit\n")
        .assert_success()
        .stdout_eq(str![[r#"
[COMPILING_FILES] with [SOLC_VERSION]
[SOLC_VERSION] [ELAPSED]
Compiler run successful!
Loaded trace with 396 steps.
Sources loaded for: CounterScript (0x9f7cf1d1f558e57ef88a59ac3d47214ef25b6a06), Counter (0x5aadfb43ef8daf45dd80f4676345b7676f1d70e3)
script/Counter.s.sol:6  (step 0/395, pc 0, PUSH1, gas 1073678100)
    6 | contract CounterScript {
Breakpoint #1 set at src/Counter.sol:8
Breakpoint #1 hit at step 167, src/Counter.sol:8
src/Counter.sol:8 in increment  (step 167/395, pc 92, PUSH1, gas 1056795911)
    8 |         number = number + 1;
Breakpoint #1 hit at step 314, src/Counter.sol:8
src/Counter.sol:8 in increment  (step 314/395, pc 92, PUSH1, gas 1056752761)
    8 |         number = number + 1;
warning: local variables are inferred from the legacy source map and the stack layout of solc's legacy code generator, not from compiler-reported variable locations
Variables: no variables in scope at PC 92
State:
uint256 number = 1 [slot 0x0]
#0  increment at src/Counter.sol:8  step 314, PC 92
#1  Counter at src/Counter.sol:4  step 308, PC 47
#2  run at script/Counter.s.sol:10  step 279, PC 259
#3  CounterScript at script/Counter.s.sol:6  step 40, PC 40
Exiting debugger.

"#]]);
}

// A Tempo fee token runs the script's calls one level below the transaction. The arena lifts
// `run()` into the root, and a `vm.breakpoint` stop matches the recorded steps.
#[forgetest]
fn tempo_fee_token_script_debugger_breakpoint(prj: _, cmd: _) {
    prj.add_script(
        "Break.s.sol",
        r#"
interface Vm {
    function breakpoint(string calldata char) external;
}

contract BreakScript {
    Vm constant vm = Vm(address(uint160(uint256(keccak256("hevm cheat code")))));
    uint256 number;

    function run() public {
        number = 1;
        vm.breakpoint("a");
        number = 2;
    }
}
"#,
    );

    cmd.args(["script", "script/Break.s.sol", "--network", "tempo", "--debug"])
        .args(["--tempo.fee-token", "0x20C0000000000000000000000000000000000000"])
        .stdin("continue\nbacktrace\nquit\n")
        .assert_success()
        .stdout_eq(str![[r#"
[COMPILING_FILES] with [SOLC_VERSION]
[SOLC_VERSION] [ELAPSED]
Compiler run successful!
Loaded trace with 185 steps.
Sources loaded for: BreakScript (0x9f7cf1d1f558e57ef88a59ac3d47214ef25b6a06)
script/Break.s.sol:8  (step 0/184, pc 0, PUSH1, gas 1073214826)
    8 | contract BreakScript {
Breakpoint #1 hit at step 165, PC 177 if step >= 17 && step < 185 && depth == 1
script/Break.s.sol:14 in run  (step 165/184, pc 177, CALL, gas 1073463375)
   14 |         vm.breakpoint("a");
#0  run at script/Break.s.sol:14  step 165, PC 177
#1  BreakScript at script/Break.s.sol:8  step 40, PC 40
Exiting debugger.

"#]]);
}

// Code replaced with `vm.etch` maps through its own program, not the one that ran at the address
// first.
#[forgetest]
fn debugger_soldb_etched_code(prj: _, cmd: _) {
    prj.add_test(
        "Etch.t.sol",
        r#"
interface Vm {
    function etch(address target, bytes calldata newRuntimeBytecode) external;
}

contract Trusted {
    function trustedOnly() external pure returns (uint256) {
        return trustedInternal();
    }

    function trustedInternal() internal pure returns (uint256) {
        return 1;
    }
}

contract Payload {
    function attackerEntry() external pure returns (uint256) {
        return payloadInternal();
    }

    function payloadInternal() internal pure returns (uint256) {
        return 42;
    }
}

contract EtchTest {
    Vm constant vm = Vm(address(uint160(uint256(keccak256("hevm cheat code")))));

    function test_etch() public {
        Trusted trusted = new Trusted();
        require(trusted.trustedOnly() == 1);
        vm.etch(address(trusted), type(Payload).runtimeCode);
        require(Payload(address(trusted)).attackerEntry() == 42);
    }
}
"#,
    );

    cmd.args(["test", "--debug", "--mt", "test_etch"])
        .stdin("break test/Etch.t.sol:14\nbreak test/Etch.t.sol:24\ncontinue\nbacktrace\ncontinue\nbacktrace\nquit\n")
        .assert_success()
        .stdout_eq(str![[r#"
[COMPILING_FILES] with [SOLC_VERSION]
[SOLC_VERSION] [ELAPSED]
Compiler run successful!

Ran 1 test for test/Etch.t.sol:EtchTest
[PASS] test_etch() ([GAS])
Suite result: ok. 1 passed; 0 failed; 0 skipped; [ELAPSED]

Ran 1 test suite [ELAPSED]: 1 tests passed, 0 failed, 0 skipped (1 total tests)
Loaded trace with 817 steps.
Sources loaded for: EtchTest (0x7fa9385be102ac3eac297483dd6233d62b3e1496), Trusted (0x5615deb798bb3e4dfa0139dfa1b3d433cc23b72f), Payload (0x5615deb798bb3e4dfa0139dfa1b3d433cc23b72f)
test/Etch.t.sol:28  (step 0/816, pc 0, PUSH1, gas 1073667580)
   28 | contract EtchTest {
Breakpoint #1 set at test/Etch.t.sol:14
Breakpoint #2 set at test/Etch.t.sol:24
Breakpoint #1 hit at step 159, test/Etch.t.sol:14
test/Etch.t.sol:14 in trustedInternal  (step 159/816, pc 82, PUSH1, gas 1056819391)
   14 |         return 1;
#0  trustedInternal at test/Etch.t.sol:14  step 159, PC 82
#1  trustedOnly at test/Etch.t.sol:10  step 156, PC 74
#2  Trusted at test/Etch.t.sol:8  step 147, PC 37
#3  test_etch at test/Etch.t.sol:33  step 123, PC 155
#4  EtchTest at test/Etch.t.sol:28  step 40, PC 39
Breakpoint #2 hit at step 643, test/Etch.t.sol:24
test/Etch.t.sol:24 in payloadInternal  (step 643/816, pc 82, PUSH1, gas 1056815059)
   24 |         return 42;
#0  payloadInternal at test/Etch.t.sol:24  step 643, PC 82
#1  attackerEntry at test/Etch.t.sol:20  step 640, PC 74
#2  Payload at test/Etch.t.sol:18  step 631, PC 37
#3  test_etch at test/Etch.t.sol:35  step 607, PC 448
#4  EtchTest at test/Etch.t.sol:28  step 40, PC 39
Exiting debugger.

"#]]);

    // The bundle keeps both programs run at the address, each with its own directory.
    let dump_dir = prj.root().join("soldb");
    cmd.forge_fuse()
        .args(["test", "--debug", "--mt", "test_etch", "--dump"])
        .arg(&dump_dir)
        .assert_success();
    let mapping = serde_json::from_slice::<serde_json::Value>(
        &std::fs::read(dump_dir.join("contracts.json")).unwrap(),
    )
    .unwrap();
    let mut names = bundle_programs(&mapping, "0x5615deb798bb3e4dfa0139dfa1b3d433cc23b72f");
    names.sort_unstable();
    assert_eq!(names, ["Payload", "Trusted"]);
}

/// The names of the programs a bundle's `contracts.json` maps at `address`, after checking that
/// each has its own directory and code hash.
fn bundle_programs(mapping: &serde_json::Value, address: &str) -> Vec<String> {
    let entries = mapping["contracts"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|entry| entry["address"] == address)
        .collect::<Vec<_>>();
    let dirs = entries
        .iter()
        .map(|entry| entry["debug_dir"].as_str().unwrap())
        .collect::<std::collections::BTreeSet<_>>();
    let hashes =
        entries.iter().map(|entry| entry["code_hash"].as_str().unwrap()).collect::<Vec<_>>();
    assert_eq!(dirs.len(), entries.len());
    assert_eq!(hashes.iter().collect::<std::collections::BTreeSet<_>>().len(), entries.len());
    entries.iter().map(|entry| entry["name"].as_str().unwrap().to_string()).collect()
}

// Runtimes of one contract that differ only in immutables keep separate bundle entries when one
// replaces the other at an address. A runtime that another contract's constructor returns keeps
// its entry without the creation, which belongs to another artifact.
#[forgetest]
fn debugger_soldb_dump_keeps_etched_runtimes(prj: _, cmd: _) {
    prj.add_test(
        "Variant.t.sol",
        r#"
interface Vm {
    function etch(address target, bytes calldata newRuntimeBytecode) external;
}

contract Variant {
    uint256 private immutable value;

    constructor(uint256 value_) {
        value = value_;
    }

    function get() external view returns (uint256) {
        return value;
    }
}

contract Plain {
    function get() external pure returns (uint256) {
        return 3;
    }
}

contract Mimic {
    constructor() {
        bytes memory code = type(Plain).runtimeCode;
        assembly {
            return(add(code, 32), mload(code))
        }
    }
}

contract VariantTest {
    Vm constant vm = Vm(address(uint160(uint256(keccak256("hevm cheat code")))));

    function test_etch_variant() public {
        Variant first = new Variant(1);
        Variant second = new Variant(2);
        require(first.get() == 1);
        vm.etch(address(first), address(second).code);
        require(first.get() == 2);
        require(Plain(address(new Mimic())).get() == 3);
    }
}
"#,
    );

    let dump_dir = prj.root().join("soldb");
    cmd.args(["test", "--debug", "--mt", "test_etch_variant", "--dump"])
        .arg(&dump_dir)
        .assert_success();
    let mapping = serde_json::from_slice::<serde_json::Value>(
        &std::fs::read(dump_dir.join("contracts.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(
        bundle_programs(&mapping, "0x5615deb798bb3e4dfa0139dfa1b3d433cc23b72f"),
        ["Variant", "Variant"]
    );
    let mimic = "0xf62849f9a0b5bf2913b396098f7c7019b51a820a";
    assert_eq!(bundle_programs(&mapping, mimic), ["Plain"]);
    let combined = serde_json::from_slice::<serde_json::Value>(
        &std::fs::read(dump_dir.join(mimic).join("combined.json")).unwrap(),
    )
    .unwrap();
    let fields = combined["contracts"]["test/Variant.t.sol:Plain"].as_object().unwrap();
    assert_eq!(
        fields.keys().collect::<Vec<_>>(),
        ["srcmap-runtime", "bin-runtime", "storage-layout"]
    );
}

// A contract named `Token`. Its state variable tells it apart from the others of that name.
fn same_name_token(variable: &str) -> String {
    format!(
        r#"
contract Token {{
    uint256 public {variable};

    constructor(uint256 value) {{
        require(value != 0, "zero");
        {variable} = value;
    }}

    function set(uint256 value) external {{
        {variable} = value;
    }}
}}
"#
    )
}

// Contracts that share a name keep their own sources and storage layouts, in creation and runtime
// frames, whichever of them is first among the artifacts of that name.
#[forgetest]
fn debugger_soldb_same_contract_name(prj: _, cmd: _) {
    prj.add_source("a/Token.sol", &same_name_token("alpha"));
    prj.add_source("b/Token.sol", &same_name_token("beta"));
    // The path of this contract also ends with the path of the next one.
    prj.add_lib("x/src/Token.sol", &same_name_token("longPath"));
    prj.add_source("Token.sol", &same_name_token("shortPath"));
    prj.add_test(
        "SameName.t.sol",
        r#"
import {Token as TokenA} from "../src/a/Token.sol";
import {Token as TokenB} from "../src/b/Token.sol";
import {Token as TokenLong} from "../lib/x/src/Token.sol";
import {Token as TokenShort} from "../src/Token.sol";

contract SameNameTest {
    function test_all() public {
        new TokenA(1).set(2);
        new TokenB(1).set(2);
        new TokenLong(1).set(2);
        new TokenShort(1).set(2);
    }
}
"#,
    );

    let tokens = [
        ("src/a/Token.sol", "alpha"),
        ("src/b/Token.sol", "beta"),
        ("lib/x/src/Token.sol", "longPath"),
        ("src/Token.sol", "shortPath"),
    ];
    // soldb matches breakpoint files by file name, so these break in every `Token.sol`.
    let mut stdin = "break src/a/Token.sol:9\nbreak src/a/Token.sol:13\n".to_string();
    let mut stdout = "...\n".to_string();
    for (file, variable) in tokens {
        stdin += &format!("continue\ncontinue\nprint {variable}\n");
        stdout += &format!(
            "Breakpoint #1 hit at step [..]
{file}:9 in constructor  (step [..])
    9 |         {variable} = value;
Breakpoint #2 hit at step [..]
{file}:13 in set  (step [..])
   13 |         {variable} = value;
...
uint256 {variable} = 1 [slot 0x0]
"
        );
    }
    stdin += "quit\n";
    stdout += "Exiting debugger.\n";
    cmd.args(["test", "--debug", "--mt", "^test_all\\("])
        .stdin(stdin)
        .assert_success()
        .stdout_eq(stdout);

    // The bundle pairs each contract's code with its own source map.
    let dump_dir = prj.root().join("soldb");
    cmd.forge_fuse()
        .args(["test", "--debug", "--mt", "^test_all\\(", "--dump"])
        .arg(&dump_dir)
        .assert_success();
    let mapping = serde_json::from_slice::<serde_json::Value>(
        &std::fs::read(dump_dir.join("contracts.json")).unwrap(),
    )
    .unwrap();
    let mut identifiers = mapping["contracts"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|entry| entry["name"] == "Token")
        .flat_map(|entry| {
            let combined = serde_json::from_slice::<serde_json::Value>(
                &std::fs::read(
                    dump_dir.join(entry["debug_dir"].as_str().unwrap()).join("combined.json"),
                )
                .unwrap(),
            )
            .unwrap();
            combined["contracts"].as_object().unwrap().keys().cloned().collect::<Vec<_>>()
        })
        .collect::<Vec<_>>();
    identifiers.sort();
    assert_eq!(
        identifiers,
        [
            "lib/x/src/Token.sol:Token",
            "src/Token.sol:Token",
            "src/a/Token.sol:Token",
            "src/b/Token.sol:Token"
        ]
    );
}

// Scripts keep absolute source paths. In a project at `<dir>/lib/x`, the path of `src/Token.sol`
// also ends with `lib/x/src/Token.sol`, so its source map must come from the exact path.
#[forgetest]
fn script_debugger_soldb_same_name_in_nested_lib(prj: _, cmd: _) {
    let root = prj.root().join("lib/x");
    let write = |path: &str, contents: &str| {
        let path = root.join(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(
            path,
            format!(
                "// SPDX-License-Identifier: MIT\npragma solidity ={SOLC_VERSION};\n{contents}"
            ),
        )
        .unwrap();
    };
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(root.join("foundry.toml"), "[profile.default]\n").unwrap();
    write(
        "src/Token.sol",
        r#"
contract Token {
    uint256 public stored;

    function set(uint256 value) external {
        stored = value;
    }
}
"#,
    );
    // Line 8 holds no code here.
    write(
        "lib/x/src/Token.sol",
        r#"
contract Token {
    uint256 public doubled;



    function set(uint256 value) external {
        doubled = value * 2;
    }
}
"#,
    );
    write(
        "script/Deploy.s.sol",
        r#"
import {Token} from "../src/Token.sol";
import {Token as LibToken} from "../lib/x/src/Token.sol";

contract Deploy {
    function run() public {
        new LibToken().set(1);
        new Token().set(7);
    }
}
"#,
    );

    cmd.current_dir(&root)
        .args(["script", "script/Deploy.s.sol", "--debug"])
        .stdin("break src/Token.sol:8\ncontinue\nquit\n")
        .assert_success()
        .stdout_eq(str![[r#"
...
Breakpoint #1 set at src/Token.sol:8
Breakpoint #1 hit at step [..], src/Token.sol:8
src/Token.sol:8 in set  (step [..])
    8 |         stored = value;
Exiting debugger.

"#]]);
}

// A creation that reverts has no deployed code to compare, so only its init code tells apart
// contracts that share a name.
#[forgetest]
fn debugger_soldb_same_contract_name_failed_creation(prj: _, cmd: _) {
    prj.add_source("a/Token.sol", &same_name_token("alpha"));
    prj.add_source("b/Token.sol", &same_name_token("beta"));
    prj.add_test(
        "SameName.t.sol",
        r#"
import {Token as TokenB} from "../src/b/Token.sol";

contract SameNameTest {
    function test_failed_b() public {
        try new TokenB(0) returns (TokenB) {
            revert("unreachable");
        } catch {}
    }
}
"#,
    );

    cmd.args(["test", "--debug", "--mt", "^test_failed_b\\("])
        .stdin("break src/b/Token.sol:8\ncontinue\nquit\n")
        .assert_success()
        .stdout_eq(str![[r#"
...
Breakpoint #1 set at src/b/Token.sol:8
Breakpoint #1 hit at step [..], src/b/Token.sol:8
src/b/Token.sol:8 in constructor  (step [..])
    8 |         require(value != 0, "zero");
Exiting debugger.

"#]]);
}

// Without a metadata hash, contracts that differ only in their constructors share a runtime, so
// each runtime frame shows the contract that created its address.
#[forgetest]
fn debugger_soldb_identical_runtimes(prj: _, cmd: _) {
    prj.update_config(|config| config.bytecode_hash = BytecodeHash::None);
    let contract = |name: &str, value: u32| {
        format!(
            r#"
contract {name} {{
    uint256 public stored;

    constructor() {{
        stored = {value};
    }}

    function set(uint256 value) external {{
        stored = value;
    }}
}}
"#
        )
    };
    prj.add_source("A.sol", &contract("A", 1));
    prj.add_source("B.sol", &contract("B", 2));
    // Shares the name of `src/A.sol:A` too.
    prj.add_source("b/A.sol", &contract("A", 3));
    prj.add_test(
        "IdenticalRuntimes.t.sol",
        r#"
import {A} from "../src/A.sol";
import {B} from "../src/B.sol";
import {A as OtherA} from "../src/b/A.sol";

interface Vm {
    function snapshotState() external returns (uint256);
    function revertToState(uint256 snapshotId) external returns (bool);
}

contract IdenticalRuntimesTest {
    Vm constant vm = Vm(address(uint160(uint256(keccak256("hevm cheat code")))));

    function test_runtimes() public {
        new A().set(4);
        new B().set(5);
        new OtherA().set(6);
    }

    // `A` and `B` are created at one address, so their runtime frames can't be told apart.
    function test_reverted_creations() public {
        uint256 snapshot = vm.snapshotState();
        new A().set(4);
        vm.revertToState(snapshot);
        new B().set(5);
    }
}
"#,
    );

    cmd.args(["test", "--debug", "--mt", "^test_runtimes\\("])
        .stdin("break src/A.sol:12\nbreak src/B.sol:12\ncontinue\ncontinue\ncontinue\nquit\n")
        .assert_success()
        .stdout_eq(str![[r#"
...
Breakpoint #1 hit at step [..]
src/A.sol:12 in set  (step [..])
   12 |         stored = value;
Breakpoint #2 hit at step [..]
src/B.sol:12 in set  (step [..])
   12 |         stored = value;
Breakpoint #1 hit at step [..]
src/b/A.sol:12 in set  (step [..])
   12 |         stored = value;
Exiting debugger.

"#]]);

    // Only the creations, which run different init code, show their sources.
    cmd.forge_fuse()
        .args(["test", "--debug", "--mt", "^test_reverted_creations\\("])
        .stdin("break src/A.sol:8\nbreak src/B.sol:8\nbreak src/A.sol:12\nbreak src/B.sol:12\ncontinue\ncontinue\nquit\n")
        .assert_success()
        .stdout_eq(str![[r#"
...
Breakpoint #1 hit at step [..]
src/A.sol:8 in constructor  (step [..])
    8 |         stored = 1;
Breakpoint #2 hit at step [..]
src/B.sol:8 in constructor  (step [..])
    8 |         stored = 2;
Exiting debugger.

"#]]);
}

// With dynamic test linking, `new Child()` runs as a `vm.deployCode` call around the creation, and
// the constructor's steps and storage writes still belong to the creation.
#[forgetest]
fn debugger_soldb_constructor_under_deploy_code(prj: _, cmd: _) {
    prj.add_source(
        "Child.sol",
        r#"
contract Child {
    uint256 public number;

    constructor() {
        number = 41;
    }

    function bump() external {
        number += 1;
    }
}
"#,
    );
    prj.add_test(
        "Child.t.sol",
        r#"
import {Child} from "../src/Child.sol";

contract ChildTest {
    function test_child() public {
        Child child = new Child();
        child.bump();
    }
}
"#,
    );

    cmd.args(["test", "--debug", "--mt", "test_child"])
        .stdin("break src/Child.sol:8\nbreak src/Child.sol:12\ncontinue\nbacktrace\ncontinue\nprint number\nquit\n")
        .assert_success()
        .stdout_eq(str![[r#"
[COMPILING_FILES] with [SOLC_VERSION]
[SOLC_VERSION] [ELAPSED]
Compiler run successful!

Ran 1 test for test/Child.t.sol:ChildTest
[PASS] test_child() ([GAS])
Suite result: ok. 1 passed; 0 failed; 0 skipped; [ELAPSED]

Ran 1 test suite [ELAPSED]: 1 tests passed, 0 failed, 0 skipped (1 total tests)
Loaded trace with 441 steps.
Sources loaded for: ChildTest (0x7fa9385be102ac3eac297483dd6233d62b3e1496), Child (0x5615deb798bb3e4dfa0139dfa1b3d433cc23b72f)
test/Child.t.sol:6  (step 0/440, pc 0, PUSH1, gas 1073679004)
    6 | contract ChildTest {
Breakpoint #1 set at src/Child.sol:8
Breakpoint #2 set at src/Child.sol:12
Breakpoint #1 hit at step 160, src/Child.sol:8
src/Child.sol:8 in constructor  (step 160/440, pc 16, PUSH1, gas 1056908815)
    8 |         number = 41;
#0  constructor at src/Child.sol:8  step 160, PC 16
#1  Child at src/Child.sol:4  step 152, PC 4
#2  Child at src/Child.sol:4  step 150, PC 0
#3  test_child at test/Child.t.sol:8  step 149, PC 144
#4  ChildTest at test/Child.t.sol:6  step 40, PC 40
Breakpoint #2 hit at step 354, src/Child.sol:12
src/Child.sol:12 in bump  (step 354/440, pc 87, PUSH1, gas 1056769917)
   12 |         number += 1;
warning: local variables are inferred from the legacy source map and the stack layout of solc's legacy code generator, not from compiler-reported variable locations
uint256 number = 41 [slot 0x0]
Exiting debugger.

"#]]);
}

// A plain build writes build infos without the compiler input and the cache does not track them,
// so a debug run recompiles to read the test as dynamic test linking rewrote it. The line after
// the rewritten `new Child()` would otherwise map to the wrong text.
#[forgetest]
fn debugger_recompiles_cached_build_without_sources(prj: _, cmd: _) {
    prj.update_config(|config| config.extra_output = vec![ContractOutputSelection::StorageLayout]);
    prj.add_source(
        "Child.sol",
        r#"
contract Child {
    uint256 public number;

    function bump() external {
        number += 1;
    }
}
"#,
    );
    prj.add_test(
        "Child.t.sol",
        r#"
import {Child} from "../src/Child.sol";

contract ChildTest {
    function test_child() public {
        Child child = new Child();
        child.bump();
    }
}
"#,
    );
    cmd.arg("build").assert_success();
    // The rebuild keeps the persisted fuzz failures.
    let persisted = prj.root().join("cache/fuzz/failures");
    std::fs::create_dir_all(persisted.parent().unwrap()).unwrap();
    std::fs::write(&persisted, "").unwrap();

    cmd.forge_fuse()
        .args(["test", "--debug", "--mt", "test_child"])
        .stdin("break test/Child.t.sol:9\ncontinue\nquit\n")
        .assert_success()
        .stdout_eq(str![[r#"
[COMPILING_FILES] with [SOLC_VERSION]
[SOLC_VERSION] [ELAPSED]
Compiler run successful!

Ran 1 test for test/Child.t.sol:ChildTest
[PASS] test_child() ([GAS])
Suite result: ok. 1 passed; 0 failed; 0 skipped; [ELAPSED]

Ran 1 test suite [ELAPSED]: 1 tests passed, 0 failed, 0 skipped (1 total tests)
Loaded trace with 435 steps.
Sources loaded for: ChildTest (0x7fa9385be102ac3eac297483dd6233d62b3e1496), Child (0x5615deb798bb3e4dfa0139dfa1b3d433cc23b72f)
test/Child.t.sol:6  (step 0/434, pc 0, PUSH1, gas 1073679004)
    6 | contract ChildTest {
Breakpoint #1 set at test/Child.t.sol:9
Breakpoint #1 hit at step 284, test/Child.t.sol:9
test/Child.t.sol:9 in test_child  (step 284/434, pc 198, DUP1, gas 1073566681)
    9 |         child.bump();
Exiting debugger.

"#]]);
    assert!(persisted.exists());
}

// The fuzz campaign runs without the debug recorder, and the counterexample runs again with it.
#[forgetest]
fn debugger_records_fuzz_counterexample(prj: _, cmd: _) {
    prj.update_config(|config| {
        config.fuzz.runs = 1024;
        config.fuzz.seed = Some(U256::from(1));
    });
    prj.add_test(
        "Fuzz.t.sol",
        r#"
contract FuzzTest {
    function testFuzz_small(uint256 x) public pure {
        require(x < 1000, "too big");
    }
}
"#,
    );

    let dump_dir = prj.root().join("soldb");
    let output = cmd
        .args(["test", "--debug", "--mt", "testFuzz_small", "--dump"])
        .arg(&dump_dir)
        .assert_success()
        .get_output()
        .stdout_lossy();
    let calldata = output.split("calldata=").nth(1).unwrap().split(' ').next().unwrap();
    let trace = serde_json::from_slice::<serde_json::Value>(
        &std::fs::read(dump_dir.join("trace.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(trace["input_data"], calldata);
    assert_eq!(trace["success"], false);
}

// Requests the compiler's ETHDebug programs for an unoptimized via-IR build, and writes them into
// the soldb bundle, where soldb prefers them over source maps.
#[forgetest]
fn debugger_soldb_ethdebug(prj: _, cmd: _) {
    prj.update_config(|config| {
        config.via_ir = true;
        config.optimizer = Some(false);
    });
    prj.add_source(
        "Counter.sol",
        r#"
contract Counter {
    uint256 public number;

    function increment() public {
        number = number + 1;
    }
}
"#,
    );
    prj.add_test(
        "Counter.t.sol",
        r#"
import {Counter} from "../src/Counter.sol";

contract CounterTest {
    function test_increment() public {
        Counter counter = new Counter();
        counter.increment();
    }
}
"#,
    );

    let dump_dir = prj.root().join("soldb");
    cmd.args(["test", "--debug", "--mt", "test_increment", "--dump"])
        .arg(&dump_dir)
        .assert_success();
    let program =
        dump_dir.join("0x5615deb798bb3e4dfa0139dfa1b3d433cc23b72f/Counter_ethdebug-runtime.json");
    let program =
        serde_json::from_slice::<serde_json::Value>(&std::fs::read(program).unwrap()).unwrap();
    assert_eq!(program["environment"], "call");
    assert_eq!(program["contract"]["name"], "Counter");
    assert!(!program["instructions"].as_array().unwrap().is_empty());
}
