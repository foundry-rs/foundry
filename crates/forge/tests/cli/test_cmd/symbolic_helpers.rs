use foundry_test_utils::{
    TestCommand,
    snapbox::{Data, IntoData, assert_data_eq, cmd::OutputAssert},
};
use serde_json::Value;
use std::path::PathBuf;

pub const fn symbolic_test(pattern: &str) -> [&str; 4] {
    ["test", "--symbolic", "--match-test", pattern]
}

pub const fn symbolic_contract(pattern: &str) -> [&str; 4] {
    ["test", "--symbolic", "--match-contract", pattern]
}

pub const fn symbolic_test_json(pattern: &str) -> [&str; 5] {
    ["test", "--symbolic", "--json", "--match-test", pattern]
}

pub const fn symbolic_contract_json(pattern: &str) -> [&str; 5] {
    ["test", "--symbolic", "--json", "--match-contract", pattern]
}

/// Run a symbolic test with redactions that mask solver-dependent / wall-clock
/// noise so the snapshot is stable across solver versions and runs.
///
/// - `[METRICS]` — symbolic metrics line suffix (engine internal metrics change with solver
///   heuristic / engine path-pruning changes).
/// - `[SENDER]` — rendered symbolic senders / target addresses, which the solver picks freely from
///   an unconstrained address pool.
pub fn assert_symbolic(cmd: &mut TestCommand) -> OutputAssert {
    cmd.assert_with(&[
        ("[METRICS]", r"(?:paths: \d+, queries: \d+(?:, smt: \d+, sat: \d+ \(\d+ cached\), models: \d+ \(\d+ cached\), hard-arith: \d+, solver: \d+ms)?|runs: \d+, calls: \d+, reverts: \d+)"),
        ("[SENDER]", r"(?:sender=|addr=(?:\[[^\]]+\])?)0x[0-9a-fA-F]{40}"),
    ])
}

/// Run a symbolic test while requiring symbolic engine metrics rather than invariant fuzz metrics.
pub fn assert_symbolic_engine(cmd: &mut TestCommand) -> OutputAssert {
    cmd.assert_with(&[
        ("[METRICS]", r"paths: \d+, queries: \d+(?:, smt: \d+, sat: \d+ \(\d+ cached\), models: \d+ \(\d+ cached\), hard-arith: \d+, solver: \d+ms)?"),
        ("[SENDER]", r"(?:sender=|addr=(?:\[[^\]]+\])?)0x[0-9a-fA-F]{40}"),
    ])
}

/// Same as [`assert_symbolic`], plus redactions for counterexample witnesses
/// whose exact values Z3 chooses freely (calldata bytes, args list, raw
/// addresses inside args). Use for tests whose property only asserts that
/// *some* counterexample exists, not what it is.
pub fn assert_symbolic_witness(cmd: &mut TestCommand) -> OutputAssert {
    cmd.assert_with(&[
        ("[METRICS]", r"(?:paths: \d+, queries: \d+(?:, smt: \d+, sat: \d+ \(\d+ cached\), models: \d+ \(\d+ cached\), hard-arith: \d+, solver: \d+ms)?|runs: \d+, calls: \d+, reverts: \d+)"),
        ("[SENDER]", r"(?:sender=|addr=(?:\[[^\]]+\])?)0x[0-9a-fA-F]{40}"),
        ("[CALLDATA]", r"calldata=0x[0-9a-fA-F]+"),
        // `args=[...]` may contain nested scientific-notation brackets like
        // `args=[1234 [1.2e3], 5678 [5.6e3]]`, so allow one level of nesting.
        ("[ARGS]", r"args=\[(?:[^\[\]]|\[[^\]]*\])*\]"),
    ])
}

/// Same as [`assert_symbolic_witness`], but requires symbolic engine metrics rather than
/// accepting ordinary invariant fuzz campaign metrics.
pub fn assert_symbolic_engine_witness(cmd: &mut TestCommand) -> OutputAssert {
    cmd.assert_with(&[
        ("[METRICS]", r"paths: \d+, queries: \d+(?:, smt: \d+, sat: \d+ \(\d+ cached\), models: \d+ \(\d+ cached\), hard-arith: \d+, solver: \d+ms)?"),
        ("[SENDER]", r"(?:sender=|addr=(?:\[[^\]]+\])?)0x[0-9a-fA-F]{40}"),
        ("[CALLDATA]", r"calldata=0x[0-9a-fA-F]+"),
        ("[ARGS]", r"args=\[(?:[^\[\]]|\[[^\]]*\])*\]"),
    ])
}

pub fn json_test_result(stdout: &[u8], signature: &str) -> Value {
    let json: Value = serde_json::from_slice(stdout).expect("forge test --json output");
    let suites = json.as_object().expect("top-level suites object");
    for suite in suites.values() {
        if let Some(result) = suite["test_results"].get(signature) {
            return result.clone();
        }
    }
    panic!("missing JSON test result for {signature}: {json}");
}

pub fn read_artifact_ref(artifact_ref: &Value) -> Value {
    let artifact_path = artifact_ref["path"].as_str().expect("symbolic artifact path");
    let artifact_path = PathBuf::from(artifact_path);
    let artifact = std::fs::read_to_string(&artifact_path)
        .unwrap_or_else(|err| panic!("failed to read artifact {}: {err}", artifact_path.display()));
    serde_json::from_str(&artifact).expect("symbolic counterexample artifact")
}

pub fn assert_relevant_lines(stdout: &str, expected: impl IntoData) {
    let expected = expected.into_data();
    let expected_lines = expected.to_string();
    let mut actual = String::new();

    for expected_line in expected_lines.lines().filter(|line| !line.is_empty()) {
        stdout
            .lines()
            .find(|line| line.contains(expected_line))
            .unwrap_or_else(|| panic!("missing line `{expected_line}` in stdout:\n{stdout}"));
        actual.push_str(expected_line);
        actual.push('\n');
    }

    assert_data_eq!(Data::from(actual.trim_end_matches('\n')), expected);
}

/// Asserts that the output contains each suite block in any order.
pub fn assert_suites(mut output: OutputAssert, suites: &[&str]) -> OutputAssert {
    for suite in suites {
        output = output.stdout_eq(format!("...\n{suite}...\n"));
    }
    output
}
