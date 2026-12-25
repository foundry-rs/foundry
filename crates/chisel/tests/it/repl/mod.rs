mod session;
use chisel::session::ChiselSession as CachedChiselSession;
use foundry_evm::core::evm::EthEvmNetwork;
use foundry_test_utils::util::{OTHER_SOLC_VERSION, SOLC_VERSION};
use session::ChiselSession;
use std::{
    fs,
    path::PathBuf,
    time::{SystemTime, UNIX_EPOCH},
};

struct CacheCleanup(Vec<String>);

impl Drop for CacheCleanup {
    fn drop(&mut self) {
        for id in &self.0 {
            let _ = CachedChiselSession::<EthEvmNetwork>::remove_cached_session(id);
        }
    }
}

fn unique_cache_id(prefix: &str) -> String {
    let timestamp = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
    format!("{prefix}-{}-{timestamp}", std::process::id())
}

fn cache_file(id: &str) -> PathBuf {
    PathBuf::from(format!(
        "{}chisel-{id}.json",
        CachedChiselSession::<EthEvmNetwork>::cache_dir().unwrap()
    ))
}

macro_rules! repl_test {
    ($name:ident, | $cmd:ident | $test:expr) => {
        repl_test!($name, "", |$cmd| $test);
    };
    ($name:ident, $flags:expr, | $cmd:ident | $test:expr) => {
        repl_test!($name, $flags, init = false, |$cmd| $test);
    };
    ($name:ident, $flags:expr,init = $init:expr, | $cmd:ident | $test:expr) => {
        #[test]
        #[allow(unused_mut)]
        fn $name() {
            let mut $cmd = ChiselSession::new(stringify!($name), $flags, $init);
            $test;
            return (); // Fix "go to definition" due to `tokio::test`.
        }
    };
}

repl_test!(repl_help, |repl| {
    repl.sendln_raw("!h");
    repl.expect("Chisel help");
    repl.expect_prompt();
});

repl_test!(command_output_after_raw_input, |repl| {
    repl.sendln_raw("!help");
    repl.expect("Chisel help");
    repl.expect_prompt();

    // A synchronous command must retain its output even after an explicit prompt wait.
    repl.sendln("uint256(7)");
    repl.expect("Hex: 0x7");
    repl.expect("Decimal: 7");
    repl.sendln("uint256(8)");
    repl.expect("Decimal: 8");
});

repl_test!(sendln_waits_for_save, |repl| {
    let id = unique_cache_id("wait-for-save");
    let _cleanup = CacheCleanup(vec![id.clone()]);

    // The first command must finish before the caller observes its filesystem effects.
    repl.sendln(&format!("!save {id}"));
    assert!(cache_file(&id).is_file());
    repl.expect(&format!("Saved session to cache with ID = {id}"));
});

repl_test!(save_renamed_session_removes_stale_cache, |repl| {
    let old_id = unique_cache_id("rename-old");
    let new_id = unique_cache_id("rename-new");
    let _cleanup = CacheCleanup(vec![old_id.clone(), new_id.clone()]);

    repl.sendln(&format!("!save {old_id}"));
    repl.sendln(&format!("!save {new_id}"));
    repl.sendln_raw("!list");
    repl.expect(&format!("chisel-{new_id}.json"));
    repl.expect_prompt();

    // A renamed session must not leave the previous cache entry loadable.
    repl.sendln_raw(&format!("!load {old_id}"));
    repl.expect("failed to load session");
    repl.expect_prompt();

    repl.sendln_raw(&format!("!load {new_id}"));
    repl.expect(&format!("Loaded Chisel session! (ID = {new_id})"));
    repl.expect_prompt();
});

repl_test!(save_case_only_rename_preserves_destination, |repl| {
    let old_id = unique_cache_id("rename-case").to_ascii_lowercase();
    let new_id = old_id.to_ascii_uppercase();
    let _cleanup = CacheCleanup(vec![old_id.clone(), new_id.clone()]);

    repl.sendln(&format!("!save {old_id}"));
    let old_cache_file = cache_file(&old_id);
    let new_cache_file = cache_file(&new_id);
    let paths_alias =
        std::fs::canonicalize(&old_cache_file).ok() == std::fs::canonicalize(&new_cache_file).ok();

    repl.sendln(&format!("!save {new_id}"));

    // On case-insensitive filesystems, both IDs resolve to the same cache path.
    repl.sendln_raw(&format!("!load {new_id}"));
    repl.expect(&format!("Loaded Chisel session! (ID = {new_id})"));
    repl.expect_prompt();

    if !paths_alias {
        repl.sendln_raw(&format!("!load {old_id}"));
        repl.expect("failed to load session");
        repl.expect_prompt();
    }
});

repl_test!(failed_save_restores_previous_session_id, |repl| {
    let first_id = unique_cache_id("failed-save-first");
    let second_id = unique_cache_id("failed-save-second");
    let _cleanup = CacheCleanup(vec![first_id.clone(), second_id.clone()]);

    repl.sendln(&format!("!save {first_id}"));
    // A directory at the destination makes a valid ID fail when writing the cache file.
    let blocked_cache = tempfile::Builder::new()
        .prefix("chisel-failed-save-")
        .suffix(".json")
        .tempdir_in(CachedChiselSession::<EthEvmNetwork>::cache_dir().unwrap())
        .unwrap();
    let blocked_name = blocked_cache.path().file_name().unwrap().to_str().unwrap();
    let blocked_id = blocked_name.strip_prefix("chisel-").unwrap().strip_suffix(".json").unwrap();
    repl.sendln_raw(&format!("!save {blocked_id}"));
    repl.expect("Is a directory");
    repl.expect_prompt();

    // A failed rename must not lose the ID of the last successfully saved file.
    repl.sendln(&format!("!save {second_id}"));
    repl.sendln_raw("!list");
    repl.expect(&format!("chisel-{second_id}.json"));
    repl.expect_prompt();

    repl.sendln_raw(&format!("!load {first_id}"));
    repl.expect("failed to load session");
    repl.expect_prompt();
});

repl_test!(load_session_preserves_active_force, "--force", |repl| {
    let id = unique_cache_id("active-force");
    let _cleanup = CacheCleanup(vec![id.clone()]);

    repl.sendln(&format!("!save {id}"));

    let out_dir = repl.project().root().join("out");
    fs::create_dir_all(&out_dir).unwrap();
    fs::write(out_dir.join("sentinel"), []).unwrap();

    repl.sendln(&format!("!load {id}"));

    assert!(!out_dir.exists());
});

// Test abi encode/decode.
repl_test!(abi_encode_decode, |repl| {
    repl.sendln("bytes memory encoded = abi.encode(42, \"hello\")");
    repl.sendln("(uint num, string memory str) = abi.decode(encoded, (uint, string))");
    repl.sendln("num");
    repl.expect("42");
    repl.sendln("str");
    repl.expect("hello");
});

// Issue #5253: Dynamic bytes should be displayed as their raw value.
repl_test!(dynamic_bytes_display, |repl| {
    repl.sendln(r#"bytes memory encoded = abi.encode("Not initialized")"#);
    repl.sendln("bytes memory decoded = abi.decode(encoded, (bytes))");
    repl.sendln(r#"bytes memory raw = bytes("Not initialized")"#);

    repl.sendln("encoded");
    repl.expect(
        "Data: 0x0000000000000000000000000000000000000000000000000000000000000020000000000000000000000000000000000000000000000000000000000000000f4e6f7420696e697469616c697a65640000000000000000000000000000000000",
    );

    repl.sendln("decoded");
    repl.expect("Data: 0x4e6f7420696e697469616c697a6564");

    repl.sendln("raw");
    repl.expect("Data: 0x4e6f7420696e697469616c697a6564");
});

// Test 0x prefixed strings.
repl_test!(hex_string_interpretation, |repl| {
    repl.sendln("string memory s = \"0x1234\"");
    repl.sendln("s");
    // Should be treated as string, not hex literal.
    repl.expect("0x1234");
});

// Hex literals in the generated inspector `abi.encode(...)` call are ABI-encoded as dynamic bytes.
repl_test!(hex_literal_inspection_type, |repl| {
    repl.sendln("hex\"6869\"");
    repl.expect("Type: dynamic bytes");
    repl.sendln("(hex\"6869\")");
    repl.expect("Type: dynamic bytes");
});

// Test cheatcodes availability.
repl_test!(cheatcodes_available, "", init = true, |repl| {
    repl.sendln("address alice = address(0x1)");

    repl.sendln("alice.balance");
    repl.expect("Decimal: 0");

    repl.sendln("vm.deal();");
    repl.expect("Wrong argument count for function call");

    repl.sendln("vm.deal(alice, 1 ether);");

    repl.sendln("alice.balance");
    repl.expect("Decimal: 1000000000000000000");
});

// Test empty inputs.
repl_test!(empty_input, |repl| {
    for line in "   \n \n\n    \t \t \n \n\t\t\t\t \n \n".split('\n') {
        repl.sendln(line);
    }
});

// Issue #4130: Test type(intN).min correctness.
repl_test!(int_min_values, |repl| {
    repl.sendln("type(int8).min");
    repl.expect("-128");
    repl.sendln("type(int256).min");
    repl.expect("-57896044618658097711785492504343953926634992332820282019728792003956564819968");
});

// Issue #5370: The last evaluated result can be reused in subsequent input.
repl_test!(last_result, |repl| {
    repl.sendln("type(uint256).max");
    repl.sendln("uint256 MAX = $_");
    repl.sendln("MAX");
    repl.expect(
        "Decimal: 115792089237316195423570985008687907853269984665640564039457584007913129639935",
    );

    repl.sendln("uint256 value = 1");
    repl.sendln("value = 2");
    repl.sendln("uint256 assigned = $_");
    repl.sendln("assigned");
    repl.expect("Decimal: 2");

    repl.sendln(r#""hello""#);
    repl.sendln("string memory greeting = $_");
    repl.sendln("greeting");
    repl.expect("UTF-8: hello");
});

repl_test!(last_result_resets_with_session, |repl| {
    let saved_id = unique_cache_id("last-result-saved");
    let loaded_id = unique_cache_id("last-result-loaded");
    let _cleanup = CacheCleanup(vec![saved_id.clone(), loaded_id.clone()]);

    repl.sendln("uint256 persisted = 7");
    repl.sendln(&format!("!save {saved_id}"));
    std::fs::copy(cache_file(&saved_id), cache_file(&loaded_id)).unwrap();

    repl.sendln(r#""stale""#);
    repl.sendln_raw(&format!("!load {loaded_id}"));
    repl.expect(&format!("Loaded Chisel session! (ID = {loaded_id})"));
    repl.expect_prompt();
    repl.sendln_raw("$_");
    repl.expect("no previous result");
    repl.expect_prompt();

    repl.sendln("persisted");
    repl.sendln("!clear");
    repl.sendln_raw("$_");
    repl.expect("no previous result");
    repl.expect_prompt();
});

// Issue #4393: Test edit command with traces.
repl_test!(edit_with_traces, |repl| {
    repl.sendln("!traces");
    repl.expect("Enabled traces!");
    repl.sendln("uint x = 42");
    repl.sendln("!edit");
    repl.expect("Traces:");
    repl.expect("Successfully edited `run()` function's body!");
    repl.sendln("x");
    repl.expect("Decimal: 42");
});

// Test tuple support.
repl_test!(tuples, |repl| {
    repl.sendln("(uint a, uint b) = (1, 2)");
    repl.sendln("a");
    repl.expect("Decimal: 1");
    repl.sendln("b");
    repl.expect("Decimal: 2");
});

// Issue #4467: Test import.
repl_test!(import, "", init = true, |repl| {
    repl.sendln("import {Counter} from \"src/Counter.sol\"");
    repl.sendln("Counter c = new Counter()");
    repl.sendln("c.number()");
    repl.expect("Decimal: 0");
    repl.sendln("c.increment();");
    repl.sendln("c.number()");
    repl.expect("Decimal: 1");
});

// Issue #19635: Without a pinned solc, imports choose the compiler version.
repl_test!(import_selects_solc_version, |repl| {
    let source = repl.project().root().join("src/Counter.sol");
    fs::create_dir_all(source.parent().unwrap()).unwrap();
    fs::write(
        source,
        "pragma solidity ^0.8.0;\ncontract Counter { uint256 public number; \
         function increment() public { number++; } }",
    )
    .unwrap();
    repl.sendln("import {Counter} from \"src/Counter.sol\"");
    repl.sendln("Counter c = new Counter()");
    repl.sendln("c.increment();");
    repl.sendln("c.number()");
    repl.expect("Decimal: 1");
});

// With a pinned version, project files can import the built-in `Vm` without forge-std.
repl_test!(import_builtin_vm_transitively, &format!("--use {SOLC_VERSION}"), |repl| {
    let source = repl.project().root().join("src/UsesVm.sol");
    fs::create_dir_all(source.parent().unwrap()).unwrap();
    fs::write(
        source,
        "pragma solidity ^0.8.0;\nimport {Vm} from \"forge-std/Vm.sol\";\n\
         contract UsesVm { function f() external pure returns (uint256) { return 5; } }",
    )
    .unwrap();
    repl.sendln("import {UsesVm} from \"src/UsesVm.sol\"");
    repl.sendln("new UsesVm().f()");
    repl.expect("Decimal: 5");
});

// Issue #4617: Test code after assembly return.
repl_test!(assembly_return, |repl| {
    repl.sendln("uint x = 1;");
    repl.sendln("assembly { mstore(0x0, 0x1337) return(0x0, 0x20) }");
    repl.sendln("x = 2;");
    repl.sendln("!md");
    // Should work without errors.
    repl.expect("[0x00:0x20]: 0x0000000000000000000000000000000000000000000000000000000000001337");
});

// Issue #4652: Test commands with trailing whitespace.
repl_test!(trailing_whitespace, |repl| {
    repl.sendln("uint x = 42   ");
    repl.sendln("x");
    repl.expect("Decimal: 42");
});

// Issue #4652: Test that solc flags are respected.
repl_test!(solc_flags, &format!("--use {OTHER_SOLC_VERSION}"), |repl| {
    repl.sendln(&format!("pragma solidity ={SOLC_VERSION};"));
    repl.expect("invalid compiler version");
});

// Issue #4915: `chisel eval`
repl_test!(eval_subcommand, "eval type(uint8).max", |repl| {
    repl.expect("Decimal: 255");
});

// A call that returns nothing runs without a trailing semicolon, as it does with one, instead of
// being dropped.
repl_test!(eval_call_without_return_value, r#"eval require(false,"boom")"#, |repl| {
    repl.expect("[Revert] boom");
});

repl_test!(call_without_return_value_runs, |repl| {
    repl.sendln(r#"revert("boom")"#);
    repl.expect("[Revert] boom");
});

// Issue #17125: external function references display their address and selector.
repl_test!(external_function_references, |repl| {
    repl.sendln_raw(
        "interface IProbe { function value() external view returns (uint256); function pair() external view returns (uint256, bool); function ping() external; }",
    );
    repl.expect_prompt();

    repl.sendln("IProbe(address(0x1234)).value");
    repl.expect("Type: function");
    repl.expect("Address: 0x0000000000000000000000000000000000001234");
    repl.expect("Selector: 0x3fa4f245");

    repl.sendln("IProbe(address(0x1234)).pair");
    repl.expect("Type: function");
    repl.expect("Address: 0x0000000000000000000000000000000000001234");
    repl.expect("Selector: 0xa8aa1b31");

    repl.sendln("IProbe(address(0x1234)).ping");
    repl.expect("Type: function");
    repl.expect("Address: 0x0000000000000000000000000000000000001234");
    repl.expect("Selector: 0x5c36b186");

    repl.sendln("uint256(1)");
    repl.sendln("[IProbe(address(0x1234)).ping]");
    repl.expect("Type: function");
    repl.expect("Selector: 0x5c36b186");
    repl.sendln("$_");
    repl.expect("no previous result");
});

// Issue #4963: inspect the value of the final inline assembly expression.
repl_test!(inline_assembly_expression, |repl| {
    repl.sendln("uint256 value = 1");
    repl.sendln("assembly { value := 2 add(value, 0) } // trailing comment");
    repl.expect("Decimal: 2");
    repl.sendln("value");
    repl.expect("Decimal: 2");

    repl.sendln("assembly { let __chisel_yul_result := 3 add(__chisel_yul_result, 0) }");
    repl.expect("Decimal: 3");

    repl.sendln("uint256 __chisel_yul_result_1 = 0");
    repl.sendln("assembly { add(3, 4) }");
    repl.expect("Decimal: 7");
});

repl_test!(inspection_rejects_early_return, |repl| {
    for input in ["return;", "assembly { mstore(0, 42) return(0, 32) }"] {
        repl.sendln("!clear");
        repl.sendln(input);
        repl.sendln("uint256(1)");
        repl.expect("Failed to inspect expression");
    }
});

repl_test!(
    eval_tempo_network_uses_tempo_executor,
    "--network tempo eval address(0xfeEC000000000000000000000000000000000000).code.length",
    |repl| {
        repl.expect("Decimal: 1");
    }
);

repl_test!(
    eval_tempo_chain_id_uses_tempo_executor,
    "--chain 4217 eval address(0xfeEC000000000000000000000000000000000000).code.length",
    |repl| {
        repl.expect("Decimal: 1");
    }
);

#[cfg(feature = "base")]
repl_test!(
    eval_base_network_uses_base_executor,
    "--network base --hardfork base:Beryl --chain 8453",
    |repl| {
        repl.sendln_raw(
            "interface IActivationRegistry { function admin() external view returns (address); }",
        );
        repl.expect_prompt();
        repl.sendln("IActivationRegistry(0x8453000000000000000000000000000000000001).admin()");
        repl.expect("Data: 0xcE3a3bEE7E72E2A24079f3c0Cb3b97740ED425A9");
    }
);

repl_test!(
    eval_tempo_named_chain_uses_tempo_executor,
    "--chain tempo eval address(0xfeEC000000000000000000000000000000000000).code.length",
    |repl| {
        repl.expect("Decimal: 1");
    }
);

#[cfg(feature = "monad")]
repl_test!(eval_monad_network_option_runs, "--network monad eval uint256(block.chainid)", |repl| {
    repl.expect("Decimal: 31337");
});

#[cfg(feature = "monad")]
repl_test!(eval_monad_chain_id_option_runs, "--chain 143 eval uint256(block.chainid)", |repl| {
    repl.expect("Decimal: 143");
});

// Issue #4938: Test memory/stack dumps with assembly.
repl_test!(assembly_memory_dump, |repl| {
    let input = r#"
uint256 value = 12345;
string memory str;
assembly {
    str := add(mload(0x40), 0x80)
    mstore(0x40, add(str, 0x20))
    mstore(str, 0)
    let end := str
}
"#;
    repl.sendln_raw(input.trim());
    repl.expect_prompts(3);
    repl.sendln("value");
    repl.expect("Decimal: 12345");
    repl.sendln("!md");
    repl.expect("[0x00:0x20]");
});

// Assembly as the final statement with a return — exercises the path where both
// `first_yul_return_span` and `trailing_assembly_last_stmt_span` resolve to the same `return(...)`
// span (no subsequent Solidity statement after the assembly block).
repl_test!(assembly_return_final, |repl| {
    repl.sendln("uint x = 0xbeef;");
    repl.sendln("assembly { mstore(0x0, sload(0)) return(0x0, 0x20) }");
    repl.sendln("!md");
    repl.expect("[0x00:0x20]");
});

// Assembly block without a `return(...)` call as an intermediate statement, exercises
// `first_yul_return_span` returning `None` while a subsequent Solidity statement is still evaluated
// correctly.
repl_test!(assembly_no_return_intermediate, |repl| {
    repl.sendln("uint x = 1;");
    repl.sendln("assembly { x := add(x, 1) }");
    repl.sendln("x");
    repl.expect("Decimal: 2");
});

// Issue #5051, #8978: Test EVM version normalization.
repl_test!(flaky_evm_version_normalization, "--use 0.7.6 --evm-version london", |repl| {
    repl.sendln("uint x;");
    repl.sendln("x");
    repl.expect("Decimal: 0");
});

// Issue #5481: Test function return values are displayed.
repl_test!(function_return_display, |repl| {
    repl.sendln("function add(uint a, uint b) public pure returns (uint) { return a + b; }");
    repl.sendln("add(2, 3)");
    repl.expect("Decimal: 5");
});

// Issue #5737: Test bytesN return types.
repl_test!(bytes_length_type, |repl| {
    repl.sendln("bytes10 b = bytes10(0)");
    repl.sendln("b.length");
    repl.expect("Decimal: 10");
});

// Issue #5737: Test bytesN indexing return type.
repl_test!(bytes_index_type, |repl| {
    repl.sendln("bytes32 b = bytes32(uint256(0x0102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f20))");
    repl.sendln("b[3]");
    repl.expect("Data: 0x0400000000000000000000000000000000000000000000000000000000000000");
});

// Issue #6618: Test fetching interface with structs.
repl_test!(fetch_interface_with_structs, |repl| {
    repl.sendln_raw("!fe 0x5ff137d4b0fdcd49dca30c7cf57e578a026d2789 IEntryPoint");
    repl.expect(
        "Added 0x5FF137D4b0FDCD49DcA30c7CF57E578a026d2789's interface to source as `IEntryPoint`",
    );
    repl.expect_prompt();
    repl.sendln("uint256 x = 1;");
    repl.sendln("x");
    repl.expect("Decimal: 1");
});

// Issue #7035: Test that hex strings aren't checksummed as addresses.
repl_test!(hex_string_no_checksum, |repl| {
    repl.sendln("function test(string memory s) public pure returns (string memory) { return s; }");
    repl.sendln("test(\"0xe5f3af50fe5d0bf402a3c6f55ccc47d4307922d4\")");
    // Should return the exact string, not checksummed.
    repl.expect("0xe5f3af50fe5d0bf402a3c6f55ccc47d4307922d4");
});

// Issue #7050: Test enum min/max operations.
repl_test!(enum_min_max, |repl| {
    repl.sendln("enum Color { Red, Green, Blue }");
    repl.sendln("type(Color).min");
    repl.expect("Decimal: 0");
    repl.sendln("type(Color).max");
    repl.expect("Decimal: 2");
});

// Issue #7193: Test that inspected delete expressions persist in the session.
repl_test!(delete_expression_persistence, |repl| {
    repl.sendln("uint256 value = 42");
    repl.sendln("delete value");
    repl.sendln("value");
    repl.expect("Decimal: 0");
});

// Issue #9377: Test correct hex formatting for uint256.
repl_test!(uint256_hex_formatting, |repl| {
    repl.sendln("uint256 x = 42");
    // Full word hex should be 64 chars (256 bits).
    repl.sendln("x");
    repl.expect("0x000000000000000000000000000000000000000000000000000000000000002a");
});

// Issue #9377: Test that full words are printed correctly.
repl_test!(full_word_hex_formatting, |repl| {
    repl.sendln(r#"uint256(keccak256(abi.encode(uint256(keccak256("AgoraStableSwapStorage.OracleStorage")) - 1))) & ~uint256(0xff)"#);
    repl.expect(
        "Hex (full word): 0x0a6b316b47a0cd26c1b582ae3dcffbd175283c221c3cb3d1c614e3e47f62a700",
    );
});

// Test that uint is printed properly with any size.
repl_test!(uint_formatting, |repl| {
    for size in (8..=256).step_by(8) {
        repl.sendln(&format!("type(uint{size}).max"));
        repl.expect(&format!("Hex: 0x{}", "f".repeat(size / 4)));

        repl.sendln(&format!("uint{size}(2)"));
        repl.expect("Hex: 0x2");
    }
});

// Test that int is printed properly with any size.
repl_test!(int_formatting, |repl| {
    for size in (8..=256).step_by(8) {
        let size_minus_1: usize = size / 4 - 1;
        repl.sendln(&format!("type(int{size}).max"));
        repl.expect(&format!("Hex: 0x7{}", "f".repeat(size_minus_1)));

        repl.sendln(&format!("int{size}(2)"));
        repl.expect("Hex: 0x2");

        repl.sendln(&format!("type(int{size}).min"));
        repl.expect(&format!("Hex: 0x8{}", "0".repeat(size_minus_1)));

        repl.sendln(&format!("int{size}(-2)"));
        repl.expect(&format!("Hex: 0x{}e", "f".repeat(size_minus_1)));
    }
});

repl_test!(uninitialized_variables, |repl| {
    repl.sendln("uint256 x;");
    repl.sendln("address y;");
    repl.sendln("assembly { y := not(x) }");

    repl.sendln("x");
    repl.expect("Hex: 0x0");

    repl.sendln("y");
    repl.expect("Data: 0xFFfFfFffFFfffFFfFFfFFFFFffFFFffffFfFFFfF");
});

repl_test!(chisel_can_run_with_live_logs_flag, "--live-logs", init = true, |repl| {
    repl.sendln("import {console} from 'forge-std/Script.sol';");
    repl.sendln("console.log('Hello, World!');");
    repl.expect("Hello, World!");

    repl.sendln("console.log('Goodbye, World!');");
    repl.expect("Hello, World!"); // old log is also printed
    repl.expect("Goodbye, World!");
});

// A user-defined `run` overload must not shadow the generated `run()` entrypoint.
repl_test!(run_overload_does_not_shadow_entrypoint, |repl| {
    repl.sendln("function run(uint256 x) public pure returns (uint256) { return x; }");
    repl.sendln("uint256 y = 7");

    repl.sendln("y");
    repl.expect("Decimal: 7");

    repl.sendln("run(3)");
    repl.expect("Decimal: 3");
});

// Assembly in a user-defined `run` overload must not affect the generated `run()` entrypoint.
repl_test!(run_overload_assembly_does_not_shadow_entrypoint, |repl| {
    repl.sendln("function run(uint256) public pure { assembly { return(0, 0) } }");

    repl.sendln("uint256(7)");
    repl.expect("Decimal: 7");
});

// Interactive block comments must keep their contents together until they are closed.
repl_test!(multiline_block_comment_continues, |repl| {
    repl.sendln("uint256 value = 1;");
    repl.sendln_raw("/*\nvalue = 2;\n*/");
    repl.expect_prompt();

    repl.sendln("value");
    repl.expect("Decimal: 1");

    // Code preceding an open comment must also wait for the closing delimiter.
    repl.sendln_raw("value = 3; /*\nvalue = 4;\n*/");
    repl.expect_prompt();

    repl.sendln("value");
    repl.expect("Decimal: 3");
});

#[test]
fn imported_repl_does_not_shadow_wrapper() {
    // Cover both sides of artifact path ordering, with and without matching file names.
    for (file_index, file) in
        ["A.sol", "Z.sol", "A/ReplContract.sol", "Z/ReplContract.sol"].into_iter().enumerate()
    {
        // Missing run() exposes incorrect HIR selection; an existing run() exposes wrong execution.
        for (body_index, body) in ["", "function run() public pure {}"].into_iter().enumerate() {
            let name = format!("imported_repl_{file_index}_{body_index}");
            let mut repl = ChiselSession::new(&name, "", false);
            let source = repl.project().root().join(file);
            fs::create_dir_all(source.parent().unwrap()).unwrap();
            fs::write(source, format!("contract REPL {{ {body} }}")).unwrap();
            repl.sendln(&format!("import {{REPL as ImportedREPL}} from \"./{file}\";"));

            repl.sendln("uint256 value = 7;");
            repl.sendln("value");
            repl.expect("Decimal: 7");
            repl.sendln("value += 1;");
            repl.sendln("value");
            repl.expect("Decimal: 8");
        }
    }
}

// Issue #18203: Solar does not leave the inspected value's pointer on the stack.
repl_test!(solar_inspection, "--use solar:0.3.0", |repl| {
    repl.sendln("uint256 val = 1;");
    repl.sendln("val");
    repl.expect("Decimal: 1");
    repl.sendln("string memory s = \"hello\";");
    repl.sendln("s");
    repl.expect("UTF-8: hello");
});
