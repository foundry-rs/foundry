//! CLI tests for address commands.

use super::*;

// tests that `cast create2` writes `address\tsalt` to stdout and prose to stderr
#[casttest]
fn create2_output_channels(cmd: _) {
    cmd.args([
        "create2",
        "--starts-with",
        "cc",
        "--init-code-hash",
        "0x0000000000000000000000000000000000000000000000000000000000000000",
    ])
    .assert_success()
    .stdout_eq(str![[r#"
0x[..]	0x[..]

"#]]);
}

// tests that the machine-readable stdout record is omitted on an interactive terminal, where it
// would duplicate the stderr prose
#[test]
#[cfg(unix)]
fn create2_tty_omits_stdout_record() {
    let mut command = Command::new(env!("CARGO_BIN_EXE_cast"));
    command.env("NO_COLOR", "1").env("TERM", "dumb").args([
        "create2",
        "--starts-with",
        "cc",
        "--init-code-hash",
        "0x0000000000000000000000000000000000000000000000000000000000000000",
    ]);

    let mut session = spawn_with_options(
        command,
        Options {
            timeout_ms: Some(30_000),
            strip_ansi_escape_codes: true,
            encoding: Encoding::UTF8,
        },
    )
    .unwrap();

    session.exp_string("Successfully found contract address").unwrap();
    session.exp_string("Address: 0x").unwrap();
    session.exp_string("Salt: 0x").unwrap();
    // Only the salt value and its decimal representation may follow; the `address\tsalt`
    // record must not be printed to a tty.
    let rest = session.exp_eof().unwrap();
    assert!(
        !rest.contains("0x") && !rest.contains('\t'),
        "unexpected stdout record on tty: {rest:?}"
    );
}

// tests that `cast create2` rejects a prefix and suffix that no address can match instead of
// mining forever
#[casttest]
fn create2_rejects_unsatisfiable_patterns(cmd: _) {
    cmd.args([
        "create2",
        "--starts-with",
        "000000000000000000000",
        "--ends-with",
        "ffffffffffffffffffff",
        "--init-code-hash",
        "0x0000000000000000000000000000000000000000000000000000000000000000",
    ])
    .assert_failure()
    .stderr_eq(str![[r#"
Error: no address can match the vanity patterns ["^000000000000000000000", "ffffffffffffffffffff$"]

"#]]);
}

// tests that `cast create2 --salt` writes `address\tsalt` to stdout
#[casttest]
fn create2_fixed_salt_output_channels(cmd: _) {
    cmd.args([
        "create2",
        "--salt",
        "0x0000000000000000000000000000000000000000000000000000000000000001",
        "--init-code-hash",
        "0x0000000000000000000000000000000000000000000000000000000000000000",
    ])
    .assert_success()
    .stdout_eq(str![[r#"
0x[..]	0x0000000000000000000000000000000000000000000000000000000000000001

"#]]);
}

// tests that `--json` wraps both the fixed-salt and the mined record in the JSON envelope
#[casttest]
fn create2_json_output(cmd: _) {
    let hash = "0x0000000000000000000000000000000000000000000000000000000000000000";
    cmd.args([
        "create2",
        "--salt",
        "0x0000000000000000000000000000000000000000000000000000000000000001",
        "--init-code-hash",
        hash,
        "--json",
    ])
    .assert_success()
    .stdout_eq(str![[r#"
{"schema_version":1,"success":true,"data":{"address":"0xdf2BDB707f6397595aaBF31c7BfC178C52547542","salt":"0x0000000000000000000000000000000000000000000000000000000000000001"},"errors":[],"warnings":[]}

"#]]);

    cmd.cast_fuse()
        .args(["create2", "--starts-with", "cc", "--init-code-hash", hash, "--json"])
        .assert_success()
        .stdout_eq(str![[r#"
{"schema_version":1,"success":true,"data":{"address":"0x[..]","salt":"0x[..]"},"errors":[],"warnings":[]}

"#]]);
}

#[casttest]
fn create2_init_code_hash(prj: _, cmd: _) {
    prj.add_source(
        "InitCodeHash",
        r#"
contract InitCodeHash {
    int256 public immutable value;
    address public immutable owner;

    constructor(int256 value_, address owner_) {
        value = value_;
        owner = owner_;
    }
}
"#,
    );
    // Dynamic test linking rewrites test contracts, so the hash must still use native bytecode.
    prj.add_test(
        "InitCodeHashFactory.t.sol",
        r#"
import {InitCodeHash} from "../src/InitCodeHash.sol";

contract InitCodeHashFactory {
    function make() external returns (InitCodeHash) {
        return new InitCodeHash(1, address(this));
    }
}
"#,
    );
    cmd.forge_fuse().arg("build").assert_success();

    let owner = Address::with_last_byte(1);
    let bytecode = cmd
        .forge_fuse()
        .args(["inspect", "InitCodeHash", "bytecode"])
        .assert_success()
        .get_output()
        .stdout_lossy();
    let mut expected_init_code = hex::decode(bytecode.trim()).unwrap();
    expected_init_code.extend((I256::unchecked_from(42), owner).abi_encode());
    let expected = keccak256(expected_init_code);

    cmd.cast_fuse()
        .current_dir(prj.root())
        .args([
            "create2",
            "init-code-hash",
            "src/InitCodeHash.sol:InitCodeHash",
            "42",
            &owner.to_string(),
        ])
        .assert_success()
        .stdout_eq(format!("{expected}\n"));

    let mut expected_init_code = hex::decode(bytecode.trim()).unwrap();
    expected_init_code.extend((I256::unchecked_from(-5), owner).abi_encode());
    let expected = keccak256(expected_init_code);
    let root = prj.root().to_str().unwrap();

    cmd.cast_fuse()
        .current_dir(prj.root())
        .args([
            "create2",
            "init-code-hash",
            "src/InitCodeHash.sol:InitCodeHash",
            "-5",
            &owner.to_string(),
            "--root",
            root,
        ])
        .assert_success()
        .stdout_eq(format!("{expected}\n"));

    cmd.cast_fuse()
        .current_dir(prj.root())
        .args([
            "--json",
            "create2",
            "init-code-hash",
            "src/InitCodeHash.sol:InitCodeHash",
            "-5",
            &owner.to_string(),
        ])
        .assert_json_stdout(format!(
            r#"{{"schema_version":1,"success":true,"data":"{expected}","errors":[],"warnings":[]}}"#
        ));

    // The hash reuses the build cache.
    cmd.forge_fuse().arg("build").assert_success().stdout_eq(str![[r#"
No files changed, compilation skipped

"#]]);

    let factory = cmd
        .forge_fuse()
        .args(["inspect", "InitCodeHashFactory", "bytecode", "--no-dynamic-test-linking"])
        .assert_success()
        .get_output()
        .stdout_lossy();
    let expected = keccak256(hex::decode(factory.trim()).unwrap());
    cmd.cast_fuse()
        .current_dir(prj.root())
        .args(["create2", "init-code-hash", "InitCodeHashFactory"])
        .assert_success()
        .stdout_eq(format!("{expected}\n"));

    // Dynamic test linking keeps a cached script when an import changes only its implementation,
    // which leaves the script's metadata hash stale, so the hash must use a native compile.
    prj.add_script(
        "InitCodeHashAdapter.s.sol",
        r#"
import {InitCodeHash} from "../src/InitCodeHash.sol";

contract InitCodeHashAdapter {
    function owner(InitCodeHash target) external view returns (address) {
        return target.owner();
    }
}
"#,
    );
    cmd.forge_fuse().arg("build").assert_success();
    prj.add_source(
        "InitCodeHash",
        r#"
contract InitCodeHash {
    int256 public immutable value;
    address public immutable owner;

    constructor(int256 value_, address owner_) {
        value = value_ + 1;
        owner = owner_;
    }
}
"#,
    );
    cmd.forge_fuse().arg("build").assert_success();
    let hash = cmd
        .cast_fuse()
        .current_dir(prj.root())
        .args(["create2", "init-code-hash", "InitCodeHashAdapter"])
        .assert_success()
        .get_output()
        .stdout_lossy();
    let adapter = cmd
        .forge_fuse()
        .args(["inspect", "InitCodeHashAdapter", "bytecode", "--no-dynamic-test-linking"])
        .assert_success()
        .get_output()
        .stdout_lossy();
    assert_eq!(hash.trim(), keccak256(hex::decode(adapter.trim()).unwrap()).to_string());
}

#[casttest]
fn create2_init_code_hash_rejects_abstract_contract(prj: _, cmd: _) {
    prj.add_source(
        "AbstractInitCodeHash",
        r#"
abstract contract AbstractInitCodeHash {
    function value() public pure virtual returns (uint256);
}
"#,
    );

    cmd.cast_fuse()
        .current_dir(prj.root())
        .args(["create2", "init-code-hash", "src/AbstractInitCodeHash.sol:AbstractInitCodeHash"])
        .assert_failure()
        .stderr_eq(str![[r#"
Error: no bytecode found in bin object for AbstractInitCodeHash

"#]]);
}

#[casttest]
async fn compute_address(cmd: _) {
    let (_, handle) = anvil::spawn(NodeConfig::test()).await;
    cmd.args([
        "compute-address",
        "0x0000000000000000000000000000000000000000",
        "--nonce",
        "0",
        "--rpc-url",
        &handle.http_endpoint(),
    ])
    .assert_success()
    .stdout_eq(format!("{}\n", Address::ZERO.create(0).to_checksum(None)));
}

// An unconstrained pattern returns the initial salt without relying on native-endian iteration.
#[casttest]
fn create2_wildcard_pattern(cmd: _) {
    cmd.args([
        "create2",
        "--matching=XXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXX",
        "--no-random",
        "--init-code-hash=0x0000000000000000000000000000000000000000000000000000000000000000",
        "-j1",
    ])
    .assert_success()
    .stdout_eq(str![[r#"
0x778a4590f20dB0c23cB7c1beFC8dA04549f2aa95	0x0000000000000000000000000000000000000000000000000000000000000000

"#]]);
}
