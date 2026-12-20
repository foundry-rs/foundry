#[cfg(unix)]
use rexpect::{
    Encoding,
    process::{signal, wait::WaitStatus},
    reader::Options,
    session::PtySession,
    spawn_with_options,
};

#[forgetest]
#[cfg(unix)]
fn watch_yields_stdin_to_tests(prj: _) {
    prj.add_test(
        "Prompt.t.sol",
        r#"
interface Vm {
    function prompt(string calldata promptText) external returns (string memory input);
}

contract PromptTest {
    Vm private constant vm = Vm(address(uint160(uint256(keccak256("hevm cheat code")))));

    function testPrompt() public {
        string memory input = vm.prompt("Enter ok");
        require(keccak256(bytes(input)) == keccak256("ok"), "unexpected input");
    }
}
"#,
    );

    let mut session = watch(prj.root(), &["--match-test", "testPrompt"]);
    session.exp_string("Enter ok:").unwrap();
    session.send_line("ok").unwrap();
    session.exp_string("[PASS] testPrompt()").unwrap();
    session.exp_string("[Command was successful").unwrap();

    stop(session);
}

#[forgetest]
#[cfg(unix)]
fn watch_deps_reruns_direct_and_transitive_suites(prj: _) {
    prj.update_config(|config| {
        config.path_pattern_inverse = Some("test/Excluded.t.sol".parse().unwrap());
    });
    prj.add_test(
        "Excluded.t.sol",
        r#"import "../src/B.sol"; contract Excluded is B { function testExcluded() public {} }"#,
    );
    let a = r#"contract A { function testA() public {} }"#;
    prj.add_test("A.t.sol", a);
    prj.add_source("B.sol", "contract B {}");
    prj.add_source("Mid.sol", r#"import "./B.sol"; contract Mid is B {}"#);
    prj.add_test(
        "B.t.sol",
        r#"import "../src/B.sol"; contract Direct is B { function testB() public {} }"#,
    );
    prj.add_test(
        "Mid.t.sol",
        r#"import "../src/Mid.sol"; contract Indirect is Mid { function testMid() public {} }"#,
    );

    let mut session = watch(prj.root(), &["--watch-deps", "--offline", "--rerun-failed"]);
    session.exp_string("Ran 3 test suites").unwrap();
    session.exp_string("[Command was successful").unwrap();
    prj.add_test("A.t.sol", &format!("{a} // Edited."));
    session.exp_string("[PASS] testA()").unwrap();
    session.exp_string("Ran 1 test suite").unwrap();
    session.exp_string("[Command was successful").unwrap();
    prj.add_source("B.sol", "contract B { uint x; }");
    let output = session.exp_string("Ran 2 test suites").unwrap();
    let mut passed = output
        .lines()
        .filter_map(|line| line.strip_prefix("[PASS] "))
        .filter_map(|line| line.split_whitespace().next())
        .collect::<Vec<_>>();
    passed.sort_unstable();
    assert_eq!(passed, ["testB()", "testMid()"]);
    session.exp_string("[Command was successful").unwrap();
    session.send("a").unwrap();
    session.flush().unwrap();
    session.exp_string("Ran 3 test suites").unwrap();
    session.exp_string("[Command was successful").unwrap();

    // A recorded failure takes precedence over the next change to B.
    prj.add_test("A.t.sol", "contract A { function testA() public { revert(); } }");
    session.exp_string("[Command exited with 1").unwrap();
    prj.add_source("B.sol", "contract B { uint y; }");
    session.exp_string("test/A.t.sol:A").unwrap();
    session.exp_string("Ran 1 test suite").unwrap();
    session.exp_string("[Command exited with 1").unwrap();
    stop(session);
}

#[forgetest]
#[cfg(unix)]
fn watch_deps_preserves_explicit_filters(prj: _) {
    prj.add_test("A.t.sol", "contract A { function testA() public {} }");
    prj.add_test("B.t.sol", "contract B { function testB() public {} }");
    let mut session = watch(prj.root(), &["--watch-deps", "--no-match-test", "testA"]);
    session.exp_string("[Command was successful").unwrap();
    prj.add_test("A.t.sol", "contract A { function testA() public { revert(); } }");
    session.exp_string("[PASS] testB()").unwrap();
    session.exp_string("[Command was successful").unwrap();
    stop(session);
}

#[cfg(unix)]
fn watch(root: &std::path::Path, args: &[&str]) -> PtySession {
    const TIMEOUT_MS: u64 = 30_000;

    let mut command = std::process::Command::new(env!("CARGO_BIN_EXE_forge"));
    command
        .current_dir(root)
        .env_remove("CI")
        .env("NO_COLOR", "1")
        .env("TERM", "dumb")
        .args(["test", "--watch"])
        .args(args);

    spawn_with_options(
        command,
        Options {
            timeout_ms: Some(TIMEOUT_MS),
            strip_ansi_escape_codes: true,
            encoding: Encoding::UTF8,
        },
    )
    .unwrap()
}

#[cfg(unix)]
fn stop(mut session: PtySession) {
    session.process.signal(signal::SIGINT).unwrap();
    let output = session.exp_eof().unwrap();
    assert!(
        matches!(session.process.wait().unwrap(), WaitStatus::Exited(_, 0)),
        "watch command failed: {output}"
    );
}
