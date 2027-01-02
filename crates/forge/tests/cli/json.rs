// tests enhanced `vm.parseJson` and `vm.serializeJson` cheatcodes, which are not constrained to
// alphabetical ordering of struct keys, but rather respect the Solidity struct definition.
#[forgetest_init]
fn test_parse_json(prj: _, cmd: _) {
    prj.add_test(
        "JsonCheats",
        r#"
import {Test} from "forge-std/Test.sol";

// Definition order: color, sweetness, sourness
// Alphabetical order: color, sourness, sweetness
struct Apple {
    string color;
    uint8 sweetness;
    uint8 sourness;
}

// Definition order: name, apples
// Alphabetical order: apples, name
struct FruitStall {
    string name;
    Apple[] apples;
}

contract SimpleJsonCheatsTest is Test {
    function testJsonParseAndSerialize() public {
        // Initial JSON has keys in a custom order, different from definition and alphabetical.
        string memory originalJson =
            '{"name":"Fresh Fruit","apples":[{"sweetness":7,"sourness":3,"color":"Red"},{"sweetness":5,"sourness":5,"color":"Green"}]}';

        // Parse the original JSON. The parser should correctly handle the unordered keys.
        bytes memory decoded = vm.parseJson(originalJson);
        FruitStall memory originalType = abi.decode(decoded, (FruitStall));

        // Assert initial parsing is correct
        assertEq(originalType.name, "Fresh Fruit");
        assertEq(originalType.apples[0].color, "Red");
        assertEq(originalType.apples[0].sweetness, 7);
        assertEq(originalType.apples[1].sourness, 5);

        // Serialize the struct back to JSON. `vm.serializeJson` should respect the order for all keys.
        string memory serializedJson = vm.serializeJsonType(
            "FruitStall(Apple[] apples,string name)Apple(string color,uint8 sourness,uint8 sweetness)",
            abi.encode(originalType)
        );

        // The expected JSON should have keys ordered according to the struct definitions.
        string memory expectedJson =
            '{"name":"Fresh Fruit","apples":[{"color":"Red","sweetness":7,"sourness":3},{"color":"Green","sweetness":5,"sourness":5}]}';
        assertEq(serializedJson, expectedJson);

        // Parse the newly serialized JSON to complete the cycle.
        bytes memory redecoded = vm.parseJson(serializedJson);
        FruitStall memory finalType = abi.decode(redecoded, (FruitStall));

        // Assert that the struct from the full cycle is identical to the original parsed struct.
        assertEq(keccak256(abi.encode(finalType)), keccak256(abi.encode(originalType)));
    }
}
"#,
    );

    // Directly run the test. No `bind-json` or type schemas are needed.
    cmd.forge_fuse().args(["test"]).assert_success();
    // Should still work when the project is not compiled.
    cmd.forge_fuse().args(["test"]).assert_success();
}

// Struct definitions of sources that weren't recompiled still order the fields of parsed JSON.
#[forgetest]
fn parse_json_struct_order_after_partial_recompile(prj: _, cmd: _) {
    prj.add_test(
        "Json.t.sol",
        r#"
interface Vm {
    function parseJson(string calldata json) external pure returns (bytes memory);
}

// Definition order: second, first
// Alphabetical order: first, second
struct Pair {
    uint256 second;
    uint256 first;
}

contract JsonTest {
    Vm constant vm = Vm(address(uint160(uint256(keccak256("hevm cheat code")))));

    function testDefinitionOrder() public pure {
        Pair memory pair = abi.decode(vm.parseJson('{"first": 1, "second": 2}'), (Pair));
        require(pair.second == 2, "fields decoded in alphabetical order");
    }
}
"#,
    );
    prj.add_source("Unrelated.sol", "contract Unrelated { function one() external {} }");

    let expected_output = str![[r#"
[COMPILING_FILES] with [SOLC_VERSION]
[SOLC_VERSION] [ELAPSED]
Compiler run successful!

Ran 1 test for test/Json.t.sol:JsonTest
[PASS] testDefinitionOrder() ([GAS])
Suite result: ok. 1 passed; 0 failed; 0 skipped; [ELAPSED]

Ran 1 test suite [ELAPSED]: 1 tests passed, 0 failed, 0 skipped (1 total tests)

"#]];
    cmd.arg("test").assert_success().stdout_eq(expected_output.clone());

    // Only `Unrelated.sol` is recompiled.
    prj.add_source("Unrelated.sol", "contract Unrelated { function two() external {} }");
    cmd.forge_fuse().arg("test").assert_success().stdout_eq(expected_output);
}

// `forge script` orders the fields of parsed objects by the structs of the script and its imports,
// as `forge test` does, whether or not sources were recompiled. One import is a test helper that
// dynamic test linking rewrites, with a deploy helper that is in the compiler input alone.
#[forgetest]
fn parse_json_struct_order_in_script(prj: _, cmd: _) {
    prj.add_source("Config.sol", "struct Config { uint256 swapFee; uint256 adminFee; }");
    prj.add_source("Unrelated.sol", "contract Unrelated { function one() external {} }");
    prj.add_source(
        "Vault.sol",
        "contract Vault { uint256 public cap; constructor(uint256 c) { cap = c; } }",
    );
    prj.add_test(
        "Deployer.sol",
        r#"
import {Vault} from "../src/Vault.sol";

contract Deployer {
    function deploy() public returns (Vault) {
        return new Vault(1);
    }
}
"#,
    );
    prj.add_script(
        "Read.s.sol",
        r#"
import {Config} from "../src/Config.sol";
import {Deployer} from "../test/Deployer.sol";

interface Vm {
    function parseJson(string calldata json) external pure returns (bytes memory);
    function parseToml(string calldata toml) external pure returns (bytes memory);
}

contract Read is Deployer {
    Vm constant vm = Vm(address(uint160(uint256(keccak256("hevm cheat code")))));

    function run() public pure returns (Config memory json, Config memory toml) {
        json = abi.decode(vm.parseJson('{"adminFee": 5, "swapFee": 30}'), (Config));
        toml = abi.decode(vm.parseToml("adminFee = 5\nswapFee = 30"), (Config));
    }
}
"#,
    );
    prj.add_test(
        "Read.t.sol",
        r#"
import {Config, Read} from "../script/Read.s.sol";

contract ReadTest is Read {
    function testRead() public pure {
        (Config memory json, Config memory toml) = run();
        require(json.swapFee == 30 && json.adminFee == 5);
        require(toml.swapFee == 30 && toml.adminFee == 5);
    }
}
"#,
    );

    cmd.arg("test").assert_success();
    cmd.forge_fuse().args(["script", "Read"]).assert_success().stdout_eq(str![[r#"
No files changed, compilation skipped
Script ran successfully.
[GAS]

== Return ==
json: struct Config Config({ swapFee: 30, adminFee: 5 })
toml: struct Config Config({ swapFee: 30, adminFee: 5 })

"#]]);

    // Only `Unrelated.sol` is recompiled.
    prj.add_source("Unrelated.sol", "contract Unrelated { function two() external {} }");
    cmd.assert_success().stdout_eq(str![[r#"
[COMPILING_FILES] with [SOLC_VERSION]
[SOLC_VERSION] [ELAPSED]
Compiler run successful!
Script ran successfully.
[GAS]

== Return ==
json: struct Config Config({ swapFee: 30, adminFee: 5 })
toml: struct Config Config({ swapFee: 30, adminFee: 5 })

"#]]);
}

// A script got the fields in alphabetical order before it took their order from the structs. So if
// several structs have the keys of a parsed object, one in alphabetical order wins, and a script
// that declares its struct as documented keeps its values. Every struct counts, also one with the
// qualified name of another struct, and so does every field, also one of a type that JSON cannot
// hold, such as an external function.
#[forgetest]
fn parse_json_prefers_alphabetical_struct_in_script(prj: _, cmd: _) {
    prj.add_source(
        "Pool.sol",
        r#"
struct Limits { uint256 perTx; uint256 perDay; }

struct Hooks { uint256 gasLimit; bytes32 hook; uint256 fee; }

contract Pool {
    struct Fees { uint256 swapFee; uint256 adminFee; }
}
"#,
    );
    prj.add_script(
        "Zap.s.sol",
        r#"
import {Pool} from "../src/Pool.sol";

interface Vm {
    function parseJson(string calldata json) external pure returns (bytes memory);
}

struct Limits { uint256 perDay; uint256 perTx; }

contract Zap {
    Vm constant vm = Vm(address(uint160(uint256(keccak256("hevm cheat code")))));

    struct FeesJson { uint256 adminFee; uint256 swapFee; }
    struct HooksJson { uint256 fee; uint256 gasLimit; function() external hook; }

    function run() public pure returns (FeesJson memory fees, Limits memory limits, uint256 hookFee) {
        fees = abi.decode(vm.parseJson('{"adminFee": 5, "swapFee": 30}'), (FeesJson));
        limits = abi.decode(vm.parseJson('{"perDay": 100, "perTx": 7}'), (Limits));
        // An address and a selector in one word, as an external function is encoded.
        string memory hook = "0x0000000000000000000000000000000000000001123456780000000000000000";
        string memory hooks = string.concat('{"fee": 9, "gasLimit": 50000, "hook": "', hook, '"}');
        hookFee = abi.decode(vm.parseJson(hooks), (HooksJson)).fee;
    }
}
"#,
    );

    cmd.args(["script", "Zap"]).assert_success().stdout_eq(str![[r#"
[COMPILING_FILES] with [SOLC_VERSION]
[SOLC_VERSION] [ELAPSED]
Compiler run successful!
Script ran successfully.
[GAS]

== Return ==
fees: struct Zap.FeesJson FeesJson({ adminFee: 5, swapFee: 30 })
limits: struct Limits Limits({ perDay: 100, perTx: 7 })
hookFee: uint256 9

"#]]);
}

// A test keeps the first struct that has the keys of a parsed object, in the order of the qualified
// names, also if another one is in alphabetical order. Here that one is `Vm.Rpc`: forge-std has
// `VmSafe.Rpc` with these fields, so most tests import one.
#[forgetest]
fn parse_json_keeps_first_matching_struct_in_test(prj: _, cmd: _) {
    prj.add_test(
        "Endpoint.t.sol",
        r#"
interface Vm {
    struct Rpc { string key; string url; }

    function parseJson(string calldata json) external pure returns (bytes memory);
}

contract EndpointTest {
    Vm constant vm = Vm(address(uint160(uint256(keccak256("hevm cheat code")))));

    struct Endpoint { string url; string key; }

    function testEndpoint() public pure {
        bytes memory json = vm.parseJson('{"url": "U", "key": "K"}');
        Endpoint memory endpoint = abi.decode(json, (Endpoint));
        require(bytes(endpoint.url)[0] == "U" && bytes(endpoint.key)[0] == "K", "fields swapped");
    }
}
"#,
    );

    cmd.arg("test").assert_success();
}

// The type description alone decides how a script parses typed JSON, so it can name a struct that
// several contracts declare.
#[forgetest]
fn parse_json_type_in_script_with_ambiguous_struct(prj: _, cmd: _) {
    prj.add_source(
        "Configs.sol",
        r#"
contract Pool { struct Config { uint256 cap; } }
contract Vault { struct Config { uint256 swapFee; uint256 adminFee; } }
"#,
    );
    prj.add_script(
        "Typed.s.sol",
        r#"
import {Pool, Vault} from "../src/Configs.sol";

interface Vm {
    function parseJsonType(string calldata json, string calldata typeDescription) external pure returns (bytes memory);
}

contract Typed {
    Vm constant vm = Vm(address(uint160(uint256(keccak256("hevm cheat code")))));

    function run() public pure returns (Vault.Config memory) {
        bytes memory config =
            vm.parseJsonType('{"adminFee": 5, "swapFee": 30}', "Config(uint256 swapFee,uint256 adminFee)");
        return abi.decode(config, (Vault.Config));
    }
}
"#,
    );

    cmd.args(["script", "Typed"]).assert_success().stdout_eq(str![[r#"
[COMPILING_FILES] with [SOLC_VERSION]
[SOLC_VERSION] [ELAPSED]
Compiler run successful!
Script ran successfully.
[GAS]

== Return ==
0: struct Vault.Config Config({ swapFee: 30, adminFee: 5 })

"#]]);
}

// A script takes the order from the structs only if solar read the sources that solc compiled for
// it, all of them and without an error. Otherwise a struct could be missing, or come from another
// file: the fields are in alphabetical order, as without definitions, and nothing is reported.
#[forgetest]
fn parse_json_struct_order_in_script_needs_compiled_sources(prj: _, cmd: _) {
    prj.add_source(
        "Pool.sol",
        "contract Pool { struct Fees { uint256 swapFee; uint256 adminFee; } }",
    );
    // Solar limits nested operators to 256.
    prj.add_source(
        "Unparsed.sol",
        &format!(
            r#"
struct FeesJson {{ uint256 adminFee; uint256 swapFee; }}
function identity(bool b) pure returns (bool) {{ return {}b; }}
"#,
            "!".repeat(300)
        ),
    );
    let vm = r#"
interface Vm {
    function parseJson(string calldata json) external pure returns (bytes memory);
}
Vm constant vm = Vm(address(uint160(uint256(keccak256("hevm cheat code")))));
"#;
    prj.add_script(
        "Imported.s.sol",
        &format!(
            r#"
import {{Pool}} from "../src/Pool.sol";
import {{FeesJson}} from "../src/Unparsed.sol";
{vm}
contract Imported {{
    function run() public pure returns (FeesJson memory) {{
        return abi.decode(vm.parseJson('{{"adminFee": 5, "swapFee": 30}}'), (FeesJson));
    }}
}}
"#
        ),
    );

    // Solc names `Foo.sol` as `Bridge.sol` imports it, `src/Foo.sol`, and applies the remapping
    // with that context. Solar names the file by its path and applies the other remapping.
    prj.create_file("remappings.txt", "src/:dep/=lib/compiled/\ndep/=lib/other/\n");
    prj.add_lib("compiled/Types.sol", "struct Mirror { uint256 x; uint256 y; }");
    prj.add_lib("other/Types.sol", "struct Mirror { uint256 y; uint256 x; }");
    prj.add_lib("pkg/src/Foo.sol", r#"import {Mirror} from "dep/Types.sol";"#);
    prj.add_lib("pkg/src/Bridge.sol", r#"import {Mirror} from "src/Foo.sol";"#);
    prj.add_script(
        "Remapped.s.sol",
        &format!(
            r#"
import {{Mirror}} from "../lib/pkg/src/Bridge.sol";
{vm}
contract Remapped {{
    function run() public pure returns (Mirror memory) {{
        return abi.decode(vm.parseJson('{{"x": 5, "y": 30}}'), (Mirror));
    }}
}}
"#
        ),
    );

    // Dynamic test linking and the linter report sources that they cannot parse.
    cmd.args(["build", "--no-dynamic-test-linking", "--no-lint"]).assert_success();
    cmd.forge_fuse()
        .args(["script", "--no-dynamic-test-linking", "Imported"])
        .assert_success()
        .stderr_eq(str![[""]])
        .stdout_eq(str![[r#"
No files changed, compilation skipped
Script ran successfully.
[GAS]

== Return ==
0: struct FeesJson FeesJson({ adminFee: 5, swapFee: 30 })

"#]]);
    cmd.forge_fuse()
        .args(["script", "--no-dynamic-test-linking", "Remapped"])
        .assert_success()
        .stderr_eq(str![[""]])
        .stdout_eq(str![[r#"
No files changed, compilation skipped
Script ran successfully.
[GAS]

== Return ==
0: struct Mirror Mirror({ x: 5, y: 30 })

"#]]);
}

// A script mostly decodes into a struct of its own, so the structs of the project are tried before
// those of its libraries, whatever the order of their fields. Here the library has `Rpc` with the
// keys of `Endpoint` in alphabetical order, as forge-std has `VmSafe.Rpc`. A struct that only the
// library has still gives the order of its fields.
#[forgetest]
fn parse_json_prefers_project_struct_in_script(prj: _, cmd: _) {
    prj.add_lib(
        "vm/Vm.sol",
        r#"
interface Vm {
    struct Rpc { string key; string url; }
    struct Limits { uint256 perTx; uint256 perDay; }

    function parseJson(string calldata json) external pure returns (bytes memory);
}
"#,
    );
    prj.add_script(
        "Endpoint.s.sol",
        r#"
import {Vm} from "../lib/vm/Vm.sol";

contract EndpointScript {
    Vm constant vm = Vm(address(uint160(uint256(keccak256("hevm cheat code")))));

    struct Endpoint { string url; string key; }

    function run() public pure returns (Endpoint memory endpoint, Vm.Limits memory limits) {
        endpoint = abi.decode(vm.parseJson('{"url": "U", "key": "K"}'), (Endpoint));
        limits = abi.decode(vm.parseJson('{"perDay": 100, "perTx": 7}'), (Vm.Limits));
    }
}
"#,
    );

    cmd.args(["script", "EndpointScript"]).assert_success().stdout_eq(str![[r#"
[COMPILING_FILES] with [SOLC_VERSION]
[SOLC_VERSION] [ELAPSED]
Compiler run successful!
Script ran successfully.
[GAS]

== Return ==
endpoint: struct EndpointScript.Endpoint Endpoint({ url: "U", key: "K" })
limits: struct Vm.Limits Limits({ perTx: 7, perDay: 100 })

"#]]);
}
