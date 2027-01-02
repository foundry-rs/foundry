use super::symbolic_helpers::{assert_symbolic, assert_symbolic_witness, json_test_result};
use alloy_dyn_abi::DynSolType;
use alloy_primitives::hex;
use foundry_test_utils::{forgetest_init, str};

// Unbounded symbolic-length `bytes` (calldata and memory): proves length-independent properties
// and catches + concretely replays bugs beyond `default_dynamic_length` without breaking bounded
// default behavior.
#[forgetest_init]
fn symbolic_unbounded_abi_bytes_and_memory(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicUnboundedBytes.t.sol",
        r#"
// SPDX-License-Identifier: UNLICENSED
pragma solidity ^0.8.20;

contract SymbolicUnboundedBytes {
    function check_bytes_calldata_property(bytes calldata data) external pure {
        if (data.length > 0) {
            bytes1 first = data[0];
            assert(first == data[0]);
        }
        if (data.length >= 10) {
            assert(data.length > 9);
        }
    }

    function check_bytes_memory_property(bytes memory data) external pure {
        if (data.length > 0) {
            bytes1 first = data[0];
            assert(first == data[0]);
            data[0] = 0x55;
            assert(data[0] == 0x55);
        }
    }

    function check_bytes_calldata_bug_at_37(bytes calldata data) external pure {
        if (data.length == 37 && data[36] == 0x42) {
            assert(false);
        }
    }

    function check_bytes_memory_bug_at_37(bytes memory data) external pure {
        if (data.length == 37 && data[36] == 0x42) {
            assert(false);
        }
    }
}
"#,
    );

    // Existing bounded default (`default_dynamic_length = 2`) still passes `bug_at_37`.
    assert_symbolic(cmd.forge_fuse().args([
        "test",
        "--symbolic",
        "--match-test",
        "check_bytes_calldata_bug_at_37",
    ]))
    .success()
    .stdout_eq(str![[r#"
[COMPILING_FILES] with [SOLC_VERSION]
[SOLC_VERSION] [ELAPSED]
Compiler run successful!

Ran 1 test for test/SymbolicUnboundedBytes.t.sol:SymbolicUnboundedBytes
[PASS] check_bytes_calldata_bug_at_37(bytes) ([METRICS])
Suite result: ok. 1 passed; 0 failed; 0 skipped; [ELAPSED]

Ran 1 test suite [ELAPSED]: 1 tests passed, 0 failed, 0 skipped (1 total tests)

"#]]);

    // With `--symbolic-unbounded-abi`, length-independent calldata and memory properties pass.
    assert_symbolic(cmd.forge_fuse().args([
        "test",
        "--symbolic",
        "--symbolic-unbounded-abi",
        "--match-test",
        "check_bytes_.*_property",
    ]))
    .success()
    .stdout_eq(str![[r#"
No files changed, compilation skipped

Ran 2 tests for test/SymbolicUnboundedBytes.t.sol:SymbolicUnboundedBytes
[PASS] check_bytes_calldata_property(bytes) ([METRICS])
[PASS] check_bytes_memory_property(bytes) ([METRICS])
Suite result: ok. 2 passed; 0 failed; 0 skipped; [ELAPSED]

Ran 1 test suite [ELAPSED]: 2 tests passed, 0 failed, 0 skipped (2 total tests)

"#]]);

    // With `--symbolic-unbounded-abi`, both calldata and memory bugs at length 37 are found and
    // concretely replayed on revm.
    let output = cmd
        .forge_fuse()
        .args([
            "test",
            "--symbolic",
            "--symbolic-unbounded-abi",
            "--json",
            "--match-test",
            "check_bytes_.*_bug_at_37",
        ])
        .assert()
        .failure();
    let stdout = output.get_output().stdout.as_slice();
    for sig in ["check_bytes_calldata_bug_at_37(bytes)", "check_bytes_memory_bug_at_37(bytes)"] {
        let result = json_test_result(stdout, sig);
        assert_eq!(result["symbolic"]["status"], "fail_counterexample", "{result}");
        assert_eq!(result["symbolic"]["replay"]["status"], "confirmed", "{result}");
        assert_eq!(result["symbolic"]["bounds"]["unbounded_dynamic_lengths"], true, "{result}");
        let calldata_hex = result["symbolic"]["counterexample"]["calldata"]
            .as_str()
            .expect("counterexample calldata");
        let raw = hex::decode(calldata_hex.trim_start_matches("0x")).expect("valid hex calldata");
        let decoded = DynSolType::Bytes.abi_decode_params(&raw[4..]).expect("valid bytes ABI");
        let bytes = decoded.as_bytes().expect("bytes value");
        assert_eq!(bytes.len(), 37, "{result}");
        assert_eq!(bytes[36], 0x42, "{result}");
    }
}

// Unbounded symbolic-length 1D dynamic primitive arrays (`uint256[]`, `address[]`, `bytes32[]`):
// proves length-independent properties, catches larger-length bugs on calldata and memory, and
// handles multi-parameter dynamic head/tail layouts.
#[forgetest_init]
fn symbolic_unbounded_abi_dynamic_arrays(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicUnboundedArrays.t.sol",
        r#"
// SPDX-License-Identifier: UNLICENSED
pragma solidity ^0.8.20;

contract SymbolicUnboundedArrays {
    function check_uint256_calldata_property(uint256[] calldata arr, uint256 idx) external pure {
        if (idx < arr.length && arr[idx] < 100) {
            assert(arr[idx] + 1 <= 100);
        }
    }

    function check_uint256_memory_property(uint256[] memory arr) external pure {
        if (arr.length > 0 && arr[0] < 100) {
            assert(arr[0] + 1 <= 100);
        }
    }

    function check_uint256_calldata_bug_at_11(uint256[] calldata arr) external pure {
        if (arr.length == 11 && arr[10] == 12345) {
            assert(false);
        }
    }

    function check_uint256_memory_bug_at_11(uint256[] memory arr) external pure {
        if (arr.length == 11 && arr[10] == 12345) {
            assert(false);
        }
    }

    function check_multi_dynamic_params_bug(
        bytes calldata prefix,
        address[] calldata addrs,
        bytes32[] calldata hashes
    ) external pure {
        if (
            prefix.length == 5
                && addrs.length == 4
                && addrs[3] == address(0x1234)
                && hashes.length == 3
                && hashes[2] == bytes32(uint256(0xdeadbeef))
        ) {
            assert(false);
        }
    }
}
"#,
    );

    assert_symbolic(cmd.forge_fuse().args([
        "test",
        "--symbolic",
        "--symbolic-unbounded-abi",
        "--match-test",
        "check_uint256_.*_property",
    ]))
    .success()
    .stdout_eq(str![[r#"
[COMPILING_FILES] with [SOLC_VERSION]
[SOLC_VERSION] [ELAPSED]
Compiler run successful!

Ran 2 tests for test/SymbolicUnboundedArrays.t.sol:SymbolicUnboundedArrays
[PASS] check_uint256_calldata_property(uint256[],uint256) ([METRICS])
[PASS] check_uint256_memory_property(uint256[]) ([METRICS])
Suite result: ok. 2 passed; 0 failed; 0 skipped; [ELAPSED]

Ran 1 test suite [ELAPSED]: 2 tests passed, 0 failed, 0 skipped (2 total tests)

"#]]);

    let output = cmd
        .forge_fuse()
        .args([
            "test",
            "--symbolic",
            "--symbolic-unbounded-abi",
            "--json",
            "--match-test",
            "check_uint256_.*_bug_at_11|check_multi_dynamic_params_bug",
        ])
        .assert()
        .failure();
    let stdout = output.get_output().stdout.as_slice();
    for sig in
        ["check_uint256_calldata_bug_at_11(uint256[])", "check_uint256_memory_bug_at_11(uint256[])"]
    {
        let result = json_test_result(stdout, sig);
        assert_eq!(result["symbolic"]["status"], "fail_counterexample", "{result}");
        assert_eq!(result["symbolic"]["replay"]["status"], "confirmed", "{result}");
        let calldata_hex = result["symbolic"]["counterexample"]["calldata"]
            .as_str()
            .expect("counterexample calldata");
        let raw = hex::decode(calldata_hex.trim_start_matches("0x")).expect("valid hex calldata");
        let arr_ty = DynSolType::Array(Box::new(DynSolType::Uint(256)));
        let decoded = arr_ty.abi_decode_params(&raw[4..]).expect("valid uint256[] ABI");
        let elems = decoded.as_array().expect("array value");
        assert_eq!(elems.len(), 11, "{result}");
        assert_eq!(elems[10].as_uint().map(|(v, _)| v), Some(alloy_primitives::U256::from(12345)));
    }

    let multi =
        json_test_result(stdout, "check_multi_dynamic_params_bug(bytes,address[],bytes32[])");
    assert_eq!(multi["symbolic"]["status"], "fail_counterexample", "{multi}");
    assert_eq!(multi["symbolic"]["replay"]["status"], "confirmed", "{multi}");
}

// Covers `string`, `MCOPY` of symbolic-length memory slices, fail-closed `Incomplete` on unbounded
// symbolic-length `KECCAK256`, inline `forge-config:`, and `FOUNDRY_SYMBOLIC_UNBOUNDED_ABI`.
#[forgetest_init]
fn symbolic_unbounded_abi_string_mcopy_config_and_fail_closed(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicUnboundedEdgeCases.t.sol",
        r#"
// SPDX-License-Identifier: UNLICENSED
pragma solidity ^0.8.25;

contract SymbolicUnboundedEdgeCases {
    function check_string_property(string calldata s) external pure {
        bytes calldata b = bytes(s);
        if (b.length > 0) {
            assert(b[0] == b[0]);
        }
    }

    /// forge-config: default.symbolic.unbounded_dynamic_lengths = true
    function check_string_bug_inline_config(string calldata s) external pure {
        bytes calldata b = bytes(s);
        if (b.length == 12 && b[11] == "!") {
            assert(false);
        }
    }

    function check_mcopy_symbolic_slice(bytes memory data) external pure {
        if (data.length > 0) {
            bytes memory copy = new bytes(data.length);
            uint256 len = data.length;
            assembly {
                mcopy(add(copy, 32), add(data, 32), len)
            }
            assert(copy[0] == data[0]);
        }
    }

    function check_unbounded_keccak_incomplete(bytes memory data) external pure {
        bytes32 h = keccak256(data);
        assert(h != bytes32(uint256(1)));
    }
}
"#,
    );

    // Inline `forge-config: default.symbolic.unbounded_dynamic_lengths = true` works without the
    // CLI flag, and produces a valid UTF-8 counterexample that concretely replays.
    let output = cmd
        .forge_fuse()
        .args(["test", "--symbolic", "--json", "--match-test", "check_string_bug_inline_config"])
        .assert()
        .failure();
    let inline = json_test_result(
        output.get_output().stdout.as_slice(),
        "check_string_bug_inline_config(string)",
    );
    assert_eq!(inline["symbolic"]["status"], "fail_counterexample", "{inline}");
    assert_eq!(inline["symbolic"]["replay"]["status"], "confirmed", "{inline}");
    assert_eq!(inline["symbolic"]["bounds"]["unbounded_dynamic_lengths"], true, "{inline}");

    // Env var `FOUNDRY_SYMBOLIC_UNBOUNDED_ABI=true` enables unbounded mode for string + MCOPY.
    cmd.forge_fuse().env("FOUNDRY_SYMBOLIC_UNBOUNDED_ABI", "true");
    assert_symbolic(cmd.args([
        "test",
        "--symbolic",
        "--evm-version",
        "cancun",
        "--match-test",
        "check_string_property|check_mcopy_symbolic_slice",
    ]))
    .success()
    .stdout_eq(str![[r#"
[COMPILING_FILES] with [SOLC_VERSION]
[SOLC_VERSION] [ELAPSED]
Compiler run successful!

Ran 2 tests for test/SymbolicUnboundedEdgeCases.t.sol:SymbolicUnboundedEdgeCases
[PASS] check_mcopy_symbolic_slice(bytes) ([METRICS])
[PASS] check_string_property(string) ([METRICS])
Suite result: ok. 2 passed; 0 failed; 0 skipped; [ELAPSED]

Ran 1 test suite [ELAPSED]: 2 tests passed, 0 failed, 0 skipped (2 total tests)

"#]]);

    // Unbounded symbolic-length `KECCAK256` fails closed as `Incomplete` instead of truncating.
    assert_symbolic_witness(cmd.forge_fuse().args([
        "test",
        "--symbolic",
        "--symbolic-unbounded-abi",
        "--match-test",
        "check_unbounded_keccak_incomplete",
    ]))
    .failure()
    .stdout_eq(str![[r#"
[COMPILING_FILES] with [SOLC_VERSION]
[SOLC_VERSION] [ELAPSED]
Compiler run successful!

Ran 1 test for test/SymbolicUnboundedEdgeCases.t.sol:SymbolicUnboundedEdgeCases
[FAIL: incomplete symbolic execution (Stuck): unsupported symbolic execution feature: unbounded symbolic-length KECCAK256] check_unbounded_keccak_incomplete(bytes) ([METRICS])
Suite result: FAILED. 0 passed; 1 failed; 0 skipped; [ELAPSED]

Ran 1 test suite [ELAPSED]: 0 tests passed, 1 failed, 0 skipped (1 total tests)

Failing tests:
Encountered 1 failing test in test/SymbolicUnboundedEdgeCases.t.sol:SymbolicUnboundedEdgeCases
[FAIL: incomplete symbolic execution (Stuck): unsupported symbolic execution feature: unbounded symbolic-length KECCAK256] check_unbounded_keccak_incomplete(bytes) ([METRICS])

Encountered a total of 1 failing tests, 0 tests succeeded

Tip: Run `forge test --symbolic --rerun` to retry only the 1 failed test

"#]]);
}

// `--symbolic-unbounded --symbolic-unbounded-abi` must not silently cap dynamic `bytes` /
// `uint256[]` lengths at `max_calldata_bytes` (default 4096).
#[forgetest_init]
fn symbolic_unbounded_abi_finds_counterexamples_beyond_max_calldata_bytes(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicUnboundedNoCalldataCap.t.sol",
        r#"
// SPDX-License-Identifier: UNLICENSED
pragma solidity ^0.8.20;

contract SymbolicUnboundedNoCalldataCap {
    function check_bytes_len_5000(bytes calldata d) external pure {
        assert(d.length != 5000);
    }

    function check_array_len_200(uint256[] calldata d) external pure {
        assert(d.length != 200);
    }
}
"#,
    );

    let out = cmd
        .forge_fuse()
        .args([
            "test",
            "--symbolic",
            "--symbolic-unbounded",
            "--symbolic-unbounded-abi",
            "--json",
            "--match-contract",
            "SymbolicUnboundedNoCalldataCap$",
        ])
        .assert_failure()
        .get_output()
        .stdout
        .clone();

    let bytes_res = json_test_result(&out, "check_bytes_len_5000(bytes)");
    assert_eq!(bytes_res["symbolic"]["status"], "fail_counterexample", "{bytes_res}");
    assert_eq!(bytes_res["symbolic"]["replay"]["status"], "confirmed", "{bytes_res}");
    let bytes_hex = bytes_res["symbolic"]["counterexample"]["calldata"]
        .as_str()
        .expect("bytes counterexample calldata");
    let raw_bytes = hex::decode(bytes_hex.trim_start_matches("0x")).expect("valid hex");
    let decoded_bytes = DynSolType::Bytes.abi_decode_params(&raw_bytes[4..]).expect("bytes ABI");
    assert_eq!(decoded_bytes.as_bytes().expect("bytes").len(), 5000, "{bytes_res}");

    let arr_res = json_test_result(&out, "check_array_len_200(uint256[])");
    assert_eq!(arr_res["symbolic"]["status"], "fail_counterexample", "{arr_res}");
    assert_eq!(arr_res["symbolic"]["replay"]["status"], "confirmed", "{arr_res}");
    let arr_hex = arr_res["symbolic"]["counterexample"]["calldata"]
        .as_str()
        .expect("array counterexample calldata");
    let raw_arr = hex::decode(arr_hex.trim_start_matches("0x")).expect("valid hex");
    let arr_ty = DynSolType::Array(Box::new(DynSolType::Uint(256)));
    let decoded_arr = arr_ty.abi_decode_params(&raw_arr[4..]).expect("array ABI");
    assert_eq!(decoded_arr.as_array().expect("array").len(), 200, "{arr_res}");
}

// In `--symbolic-unbounded --symbolic-unbounded-abi`, `bytes memory`, `string memory`, and passing
// `bytes memory` through an external echo contract must prove valid properties without hitting
// spurious `memory_limit` OOM halts, AND must still find and concretely replay real bugs (such as
// an echoed 300-byte counterexample).
#[forgetest_init]
fn symbolic_unbounded_abi_memory_and_echo_in_strict_mode(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicUnboundedMemoryStrict.t.sol",
        r#"
// SPDX-License-Identifier: UNLICENSED
pragma solidity ^0.8.25;

contract BytesEcho {
    function echo(bytes memory data) external pure returns (bytes memory) {
        return data;
    }
}

contract SymbolicUnboundedMemoryStrict {
    BytesEcho echoer;

    function setUp() public {
        echoer = new BytesEcho();
    }

    function check_bytes_memory_trivial(bytes memory b) external pure {
        if (b.length > 0) {
            assert(b[0] == b[0]);
        }
    }

    function check_string_memory_trivial(string memory s) external pure {
        bytes memory b = bytes(s);
        if (b.length > 0) {
            assert(b[0] == b[0]);
        }
    }

    function check_echo_bytes_memory_passes(bytes memory b) external view {
        bytes memory out = echoer.echo(b);
        assert(out.length == b.length);
        if (b.length > 0) {
            assert(out[0] == b[0]);
        }
    }

    function check_echo_bytes_memory_300_bug(bytes memory b) external view {
        bytes memory out = echoer.echo(b);
        if (out.length == 300 && out[299] == 0x42) {
            assert(false);
        }
    }
}
"#,
    );

    let pass_out = cmd
        .forge_fuse()
        .args([
            "test",
            "--symbolic",
            "--symbolic-unbounded",
            "--symbolic-unbounded-abi",
            "--evm-version",
            "cancun",
            "--json",
            "--match-test",
            "check_bytes_memory_trivial|check_string_memory_trivial|check_echo_bytes_memory_passes",
        ])
        .assert_success()
        .get_output()
        .stdout
        .clone();

    for sig in [
        "check_bytes_memory_trivial(bytes)",
        "check_string_memory_trivial(string)",
        "check_echo_bytes_memory_passes(bytes)",
    ] {
        let res = json_test_result(&pass_out, sig);
        assert_eq!(res["symbolic"]["status"], "pass", "sig={sig} {res}");
        assert_eq!(res["symbolic"]["unbounded"], true);
        let assumptions: Vec<&str> = res["symbolic"]["assumptions"]
            .as_array()
            .expect("assumptions")
            .iter()
            .map(|a| a["kind"].as_str().expect("kind"))
            .collect();
        assert!(assumptions.contains(&"memory_limit"), "sig={sig} {res}");
    }

    let bug_out = cmd
        .forge_fuse()
        .args([
            "test",
            "--symbolic",
            "--symbolic-unbounded",
            "--symbolic-unbounded-abi",
            "--evm-version",
            "cancun",
            "--json",
            "--match-test",
            "check_echo_bytes_memory_300_bug",
        ])
        .assert_failure()
        .get_output()
        .stdout
        .clone();

    let bug_res = json_test_result(&bug_out, "check_echo_bytes_memory_300_bug(bytes)");
    assert_eq!(bug_res["symbolic"]["status"], "fail_counterexample", "{bug_res}");
    assert_eq!(bug_res["symbolic"]["replay"]["status"], "confirmed", "{bug_res}");
    let calldata_hex = bug_res["symbolic"]["counterexample"]["calldata"]
        .as_str()
        .expect("counterexample calldata");
    let raw = hex::decode(calldata_hex.trim_start_matches("0x")).expect("valid hex");
    let decoded = DynSolType::Bytes.abi_decode_params(&raw[4..]).expect("valid bytes ABI");
    let bytes = decoded.as_bytes().expect("bytes value");
    assert_eq!(bytes.len(), 300, "{bug_res}");
    assert_eq!(bytes[299], 0x42, "{bug_res}");
}

// Strict `--symbolic-unbounded --symbolic-unbounded-abi` must NOT hide real `memory_limit` OOM bugs
// reachable while unbounded dynamic inputs stay within `L = memory_limit / 16` bytes (only OOMs
// requiring some dynamic input > L are excluded).
#[forgetest_init]
fn symbolic_unbounded_abi_catches_real_oom_bugs_in_strict_mode(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicUnboundedOomCatch.t.sol",
        r#"
// SPDX-License-Identifier: UNLICENSED
pragma solidity ^0.8.25;

contract SymbolicUnboundedOomCatch {
    function al(bytes memory, uint256 n) external pure returns (bytes memory) {
        return new bytes(n);
    }

    // Case 1: `al(bytes memory d, uint n)` in `try/catch` (d = "", n = 2**27 triggers OOM).
    function check_try_catch_oom(bytes memory d, uint256 n) external view {
        if (n > 2 ** 40) return;
        try this.al(d, n) returns (bytes memory) {} catch {
            assert(false);
        }
    }

    // Case 2: direct `new bytes(n)` after an unrelated `bytes memory d` parameter.
    function check_direct_alloc_after_bytes(bytes memory, uint256 n) external pure {
        if (n > 2 ** 40) return;
        bytes memory b = new bytes(n);
        assert(b.length == n);
    }

    // Case 3: `if (d.length == 1) { new bytes(d.length * 2**29); }` (infeasible valid branch,
    // feasible OOM within `d.length <= L`).
    function check_scaled_length_oom(bytes memory d) external pure {
        if (d.length == 1) {
            bytes memory b = new bytes(d.length * (2 ** 29));
            assert(b.length > 0);
        }
    }

    // Case 3b: `try/catch` wrapper around the scaled-length OOM.
    function allocScaled(bytes memory d) external pure returns (bytes memory) {
        return new bytes(d.length * (2 ** 29));
    }

    function check_scaled_length_try_catch_oom(bytes memory d) external view {
        if (d.length == 1) {
            try this.allocScaled(d) returns (bytes memory) {} catch {
                assert(false);
            }
        }
    }
}
"#,
    );

    let out = cmd
        .forge_fuse()
        .args([
            "test",
            "--symbolic",
            "--symbolic-unbounded",
            "--symbolic-unbounded-abi",
            "--json",
            "--match-contract",
            "SymbolicUnboundedOomCatch$",
        ])
        .assert_failure()
        .get_output()
        .stdout
        .clone();

    for sig in [
        "check_try_catch_oom(bytes,uint256)",
        "check_direct_alloc_after_bytes(bytes,uint256)",
        "check_scaled_length_oom(bytes)",
        "check_scaled_length_try_catch_oom(bytes)",
    ] {
        let res = json_test_result(&out, sig);
        assert_eq!(res["symbolic"]["status"], "fail_counterexample", "sig={sig} {res}");
        assert_eq!(res["symbolic"]["replay"]["status"], "confirmed", "sig={sig} {res}");
        assert_eq!(res["symbolic"]["unbounded"], true, "sig={sig} {res}");
    }
}

// `r = e.echo(d); assert(r.length != 70 || r[69] != 0x33)` must find the confirmed 70-byte
// counterexample quickly on Cancun (MCOPY) and respect `--symbolic-timeout` cleanly without hanging
// on Shanghai (copy loop).
#[forgetest_init]
fn symbolic_unbounded_abi_echo_70_and_timeout_enforcement(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicUnboundedEcho70.t.sol",
        r#"
// SPDX-License-Identifier: UNLICENSED
pragma solidity ^0.8.25;

contract Echo70Callee {
    function echo(bytes memory d) external pure returns (bytes memory) {
        return d;
    }
}

contract SymbolicUnboundedEcho70 {
    Echo70Callee e;

    function setUp() public {
        e = new Echo70Callee();
    }

    function check_echo_70(bytes memory d) external view {
        bytes memory r = e.echo(d);
        assert(r.length != 70 || r[69] != 0x33);
    }
}
"#,
    );

    // On Cancun (`MCOPY`), finds and confirms the 70-byte witness within timeout.
    let cancun_out = cmd
        .forge_fuse()
        .args([
            "test",
            "--symbolic",
            "--symbolic-unbounded",
            "--symbolic-unbounded-abi",
            "--evm-version",
            "cancun",
            "--symbolic-timeout",
            "60",
            "--json",
            "--match-test",
            "check_echo_70",
        ])
        .assert_failure()
        .get_output()
        .stdout
        .clone();
    let cancun_res = json_test_result(&cancun_out, "check_echo_70(bytes)");
    assert_eq!(cancun_res["symbolic"]["status"], "fail_counterexample", "{cancun_res}");
    assert_eq!(cancun_res["symbolic"]["replay"]["status"], "confirmed", "{cancun_res}");
    let calldata_hex = cancun_res["symbolic"]["counterexample"]["calldata"]
        .as_str()
        .expect("counterexample calldata");
    let raw = hex::decode(calldata_hex.trim_start_matches("0x")).expect("valid hex");
    let decoded = DynSolType::Bytes.abi_decode_params(&raw[4..]).expect("valid bytes ABI");
    let bytes = decoded.as_bytes().expect("bytes value");
    assert_eq!(bytes.len(), 70, "{cancun_res}");
    assert_eq!(bytes[69], 0x33, "{cancun_res}");

    // On Shanghai (32-byte copy loop without `MCOPY`), `--symbolic-timeout 3` must terminate
    // promptly with either a confirmed counterexample or a clean timeout — never hanging 3x-5x
    // past the configured timeout.
    let started = std::time::Instant::now();
    let shanghai_out = cmd
        .forge_fuse()
        .args([
            "test",
            "--symbolic",
            "--symbolic-unbounded",
            "--symbolic-unbounded-abi",
            "--evm-version",
            "shanghai",
            "--symbolic-timeout",
            "3",
            "--json",
            "--match-test",
            "check_echo_70",
        ])
        .assert_failure()
        .get_output()
        .stdout
        .clone();
    let elapsed = started.elapsed();
    let shanghai_res = json_test_result(&shanghai_out, "check_echo_70(bytes)");
    assert!(
        shanghai_res["symbolic"]["status"] == "fail_counterexample"
            || (shanghai_res["symbolic"]["status"] == "incomplete"
                && shanghai_res["symbolic"]["incomplete"]["kind"] == "timeout"),
        "expected counterexample or clean timeout, got: {shanghai_res}"
    );
    assert!(
        elapsed.as_secs() < 12,
        "shanghai echo with 3s timeout took too long ({elapsed:?}): {shanghai_res}"
    );
}

// The EVM reads zeros past the end of calldata, so an offset near `2^256` must not wrap around to
// the selector: a check that only holds with wrapping has a counterexample, and a check that the
// boundary reads zero is a proof.
#[forgetest_init]
fn symbolic_unbounded_abi_calldata_reads_near_max_offset_are_zero(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicUnboundedMaxOffset.t.sol",
        r#"
// SPDX-License-Identifier: UNLICENSED
pragma solidity ^0.8.20;

contract MaxOffsetCallee {
    function load(uint256 off, bytes calldata) external pure returns (uint256 word) {
        assembly {
            word := calldataload(off)
        }
    }
}

contract SymbolicUnboundedMaxOffset {
    uint256 constant MAX = type(uint256).max;
    MaxOffsetCallee callee;

    function setUp() public {
        callee = new MaxOffsetCallee();
    }

    function check_nonzero_load(bytes calldata, uint256 off) external pure {
        if (off < MAX - 27) return;
        uint256 word;
        assembly {
            word := calldataload(off)
        }
        assert(word != 0);
    }

    function check_nonzero_load_constant(bytes calldata) external pure {
        uint256 word;
        assembly {
            word := calldataload(sub(0, 4))
        }
        assert(word != 0);
    }

    function check_nonzero_copy_32(bytes calldata, uint256 off) external pure {
        if (off < MAX - 27) return;
        uint256 word;
        assembly {
            calldatacopy(0, off, 32)
            word := mload(0)
        }
        assert(word != 0);
    }

    function check_nonzero_copy_256(bytes calldata, uint256 off) external pure {
        if (off < MAX - 223 || off > MAX - 200) return;
        uint256 word;
        assembly {
            let ptr := mload(0x40)
            calldatacopy(ptr, off, 256)
            word := mload(add(ptr, 224))
        }
        assert(word != 0);
    }

    function check_nonzero_copy_symbolic_size(bytes calldata d, uint256 off) external pure {
        if (d.length < 32 || off < MAX - 27) return;
        uint256 word;
        assembly {
            let ptr := mload(0x40)
            calldatacopy(ptr, off, d.length)
            word := mload(ptr)
        }
        assert(word != 0);
    }

    function check_nonzero_child_call(bytes calldata d, uint256 off) external view {
        if (off < MAX - 27) return;
        assert(callee.load(off, d) != 0);
    }

    function check_nonzero_array(uint256[] calldata, uint256 off) external pure {
        if (off < MAX - 27) return;
        uint256 word;
        assembly {
            word := calldataload(off)
        }
        assert(word != 0);
    }

    function check_zero_load(bytes calldata, uint256 off) external pure {
        if (off < MAX - 31) return;
        uint256 word;
        assembly {
            word := calldataload(off)
        }
        assert(word == 0);
    }

    function check_zero_copy_256(bytes calldata, uint256 off) external pure {
        if (off < MAX - 255) return;
        uint256 word;
        assembly {
            let ptr := mload(0x40)
            calldatacopy(ptr, off, 256)
            word := mload(add(ptr, 224))
        }
        assert(word == 0);
    }

    function check_zero_array(uint256[] calldata, uint256 off) external pure {
        if (off < MAX - 31) return;
        uint256 word;
        assembly {
            word := calldataload(off)
        }
        assert(word == 0);
    }
}
"#,
    );

    let output = cmd
        .forge_fuse()
        .args([
            "test",
            "--symbolic",
            "--symbolic-unbounded",
            "--symbolic-unbounded-abi",
            "--json",
            "--match-contract",
            "SymbolicUnboundedMaxOffset$",
        ])
        .assert_failure()
        .get_output()
        .stdout
        .clone();

    for sig in [
        "check_nonzero_load(bytes,uint256)",
        "check_nonzero_load_constant(bytes)",
        "check_nonzero_copy_32(bytes,uint256)",
        "check_nonzero_copy_256(bytes,uint256)",
        "check_nonzero_copy_symbolic_size(bytes,uint256)",
        "check_nonzero_child_call(bytes,uint256)",
        "check_nonzero_array(uint256[],uint256)",
    ] {
        let result = json_test_result(&output, sig);
        assert_eq!(result["symbolic"]["status"], "fail_counterexample", "sig={sig} {result}");
        assert_eq!(result["symbolic"]["replay"]["status"], "confirmed", "sig={sig} {result}");
    }
    for sig in [
        "check_zero_load(bytes,uint256)",
        "check_zero_copy_256(bytes,uint256)",
        "check_zero_array(uint256[],uint256)",
    ] {
        let result = json_test_result(&output, sig);
        assert_eq!(result["symbolic"]["status"], "pass", "sig={sig} {result}");
    }
}

// Minimizing a counterexample that cannot get shorter must stay within `--symbolic-timeout`
// instead of trying every prefix, range, and slice of a 4000-byte value.
#[forgetest_init]
fn symbolic_unbounded_abi_minimizes_long_counterexamples_promptly(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicUnboundedLongCounterexample.t.sol",
        r#"
// SPDX-License-Identifier: UNLICENSED
pragma solidity ^0.8.20;

contract SymbolicUnboundedLongCounterexample {
    function check_len_not_4000(bytes calldata d) external pure {
        assert(d.length != 4000);
    }
}
"#,
    );
    cmd.forge_fuse().args(["build"]).assert_success();

    let started = std::time::Instant::now();
    let output = cmd
        .forge_fuse()
        .args([
            "test",
            "--symbolic",
            "--symbolic-unbounded-abi",
            "--symbolic-timeout",
            "5",
            "--json",
            "--match-test",
            "check_len_not_4000",
        ])
        .assert_failure()
        .get_output()
        .stdout
        .clone();
    let elapsed = started.elapsed();

    let result = json_test_result(&output, "check_len_not_4000(bytes)");
    assert_eq!(result["symbolic"]["status"], "fail_counterexample", "{result}");
    assert_eq!(result["symbolic"]["replay"]["status"], "confirmed", "{result}");
    let calldata =
        result["symbolic"]["counterexample"]["calldata"].as_str().expect("counterexample calldata");
    let raw = hex::decode(calldata.trim_start_matches("0x")).expect("valid hex");
    let decoded = DynSolType::Bytes.abi_decode_params(&raw[4..]).expect("valid bytes ABI");
    assert_eq!(decoded.as_bytes().expect("bytes value").len(), 4000, "{result}");
    assert!(elapsed.as_secs() < 15, "minimization took too long ({elapsed:?}): {result}");
}

// Forge's console decodes a valid call whatever the length of its `bytes` argument, so the call
// never reverts, while an unknown selector always does.
#[forgetest_init]
fn symbolic_unbounded_abi_console_accepts_any_length(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicUnboundedConsole.t.sol",
        r#"
// SPDX-License-Identifier: UNLICENSED
pragma solidity ^0.8.20;

contract SymbolicUnboundedConsole {
    address constant CONSOLE = 0x000000000000000000636F6e736F6c652e6c6f67;

    function check_log_reverts(bytes memory d) external view {
        (bool ok,) = CONSOLE.staticcall(abi.encodeWithSignature("log(bytes)", d));
        assert(!ok);
    }

    function check_log_succeeds(bytes memory d) external view {
        (bool ok,) = CONSOLE.staticcall(abi.encodeWithSignature("log(bytes)", d));
        assert(ok);
    }

    function check_unknown_log_reverts(bytes memory d) external view {
        (bool ok,) = CONSOLE.staticcall(abi.encodeWithSignature("unknown(bytes)", d));
        assert(!ok);
    }
}
"#,
    );

    let output = cmd
        .forge_fuse()
        .args([
            "test",
            "--symbolic",
            "--symbolic-unbounded-abi",
            "--evm-version",
            "cancun",
            "--json",
            "--match-contract",
            "SymbolicUnboundedConsole$",
        ])
        .assert_failure()
        .get_output()
        .stdout
        .clone();
    for (sig, status) in [
        ("check_log_reverts(bytes)", "fail_counterexample"),
        ("check_log_succeeds(bytes)", "pass"),
        ("check_unknown_log_reverts(bytes)", "pass"),
    ] {
        let result = json_test_result(&output, sig);
        assert_eq!(result["symbolic"]["status"], status, "sig={sig} {result}");
    }
}

// When a failing `string` counterexample requires a non-ASCII leading byte (e.g. `>= 0x80`),
// UTF-8 refinement extends the string length so Z3 can synthesize a valid multi-byte UTF-8
// witness instead of reporting `Incomplete`.
#[forgetest_init]
fn symbolic_unbounded_abi_string_synthesizes_multibyte_utf8_counterexample(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicUnboundedMultibyteUtf8.t.sol",
        r#"
// SPDX-License-Identifier: UNLICENSED
pragma solidity ^0.8.20;

contract SymbolicUnboundedMultibyteUtf8 {
    function check_non_ascii_first_byte(string memory s) external pure {
        bytes memory b = bytes(s);
        if (b.length > 0 && uint8(b[0]) >= 0x80) {
            assert(false);
        }
    }
}
"#,
    );

    let output = cmd
        .forge_fuse()
        .args([
            "test",
            "--symbolic",
            "--symbolic-unbounded",
            "--symbolic-unbounded-abi",
            "--json",
            "--match-contract",
            "SymbolicUnboundedMultibyteUtf8$",
        ])
        .assert_failure()
        .get_output()
        .stdout
        .clone();
    let result = json_test_result(&output, "check_non_ascii_first_byte(string)");
    assert_eq!(result["symbolic"]["status"], "fail_counterexample", "{result}");
    assert_eq!(result["symbolic"]["replay"]["status"], "confirmed", "{result}");
}
