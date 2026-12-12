use super::*;

#[cfg(not(windows))]
use foundry_common::selectors::SelectorKind;
#[cfg(not(windows))]
use foundry_evm::traces::identifier::SignaturesCache;

#[casttest]
fn flaky_error_decode_with_openchain(prj: _, cmd: _) {
    prj.clear_cache();
    cmd.args(["decode-error", "0x7a0e198500000000000000000000000000000000000000000000000000000000000000650000000000000000000000000000000000000000000000000000000000000064"]).assert_success().stdout_eq(str![[r#"
ValueTooHigh(uint256,uint256)
101
100

"#]]);
}

#[casttest]
fn flaky_fourbyte(cmd: _) {
    cmd.args(["4byte", "0xa9059cbb"]).assert_success().stdout_eq(str![[r#"
transfer(address,uint256)

"#]]);
}

#[casttest]
fn fourbyte_invalid(cmd: _) {
    cmd.args(["4byte", "0xa9059c"]).assert_failure().stderr_eq(str![[r#"
error: invalid value '0xa9059c' for '[SELECTOR]': invalid string length

For more information, try '--help'.

"#]]);
}

#[casttest]
fn flaky_fourbyte_calldata(cmd: _) {
    cmd.args(["4byte-calldata", "0xa9059cbb0000000000000000000000000a2ac0c368dc8ec680a0c98c907656bd970675950000000000000000000000000000000000000000000000000000000767954a79"]).assert_success().stdout_eq(str![[r#"
1) "transfer(address,uint256)"
0x0A2AC0c368Dc8eC680a0c98C907656BD97067595
31802608249 [3.18e10]

"#]]);
}

#[casttest]
fn flaky_fourbyte_calldata_only_selector(cmd: _) {
    cmd.args(["4byte-calldata", "0xa9059cbb"]).assert_success().stdout_eq(str![[r#"
transfer(address,uint256)

"#]]);
}

#[casttest]
fn flaky_fourbyte_calldata_alias(cmd: _) {
    cmd.args(["4byte-decode", "0xa9059cbb0000000000000000000000000a2ac0c368dc8ec680a0c98c907656bd970675950000000000000000000000000000000000000000000000000000000767954a79"]).assert_success().stdout_eq(str![[r#"
1) "transfer(address,uint256)"
0x0A2AC0c368Dc8eC680a0c98C907656BD97067595
31802608249 [3.18e10]

"#]]);
}

#[casttest]
fn flaky_fourbyte_event(cmd: _) {
    cmd.args(["4byte-event", "0x7e1db2a1cd12f0506ecd806dba508035b290666b84b096a87af2fd2a1516ede6"])
        .assert_success()
        .stdout_eq(str![[r#"
updateAuthority(address,uint8)

"#]]);
}

#[casttest]
fn flaky_fourbyte_event_2(cmd: _) {
    cmd.args(["4byte-event", "0xb7009613e63fb13fd59a2fa4c206a992c1f090a44e5d530be255aa17fed0b3dd"])
        .assert_success()
        .stdout_eq(str![[r#"
canCall(address,address,bytes4)

"#]]);
}

#[casttest]
fn flaky_upload_signatures(cmd: _) {
    // test no prefix is accepted as function
    let output = cmd
        .args(["upload-signature", "transfer(address,uint256)"])
        .assert_success()
        .get_output()
        .stdout_lossy();
    assert!(output.contains("Function transfer(address,uint256): 0xa9059cbb"), "{}", output);

    // test event prefix
    cmd.args(["upload-signature", "event Transfer(address,uint256)"]);
    let output = cmd.assert_success().get_output().stdout_lossy();
    assert!(output.contains("Event Transfer(address,uint256): 0x69ca02dd4edd7bf0a4abb9ed3b7af3f14778db5d61921c7dc7cd545266326de2"), "{}", output);

    // test error prefix
    cmd.args(["upload-signature", "error ERC20InsufficientBalance(address,uint256,uint256)"]);
    let output = cmd.assert_success().get_output().stdout_lossy();
    assert!(
        output.contains("Function ERC20InsufficientBalance(address,uint256,uint256): 0xe450d38c"),
        "{}",
        output
    ); // Custom error is interpreted as function

    // test multiple sigs
    cmd.args([
        "upload-signature",
        "event Transfer(address,uint256)",
        "transfer(address,uint256)",
        "approve(address,uint256)",
    ]);
    let output = cmd.assert_success().get_output().stdout_lossy();
    assert!(output.contains("Event Transfer(address,uint256): 0x69ca02dd4edd7bf0a4abb9ed3b7af3f14778db5d61921c7dc7cd545266326de2"), "{}", output);
    assert!(output.contains("Function transfer(address,uint256): 0xa9059cbb"), "{}", output);
    assert!(output.contains("Function approve(address,uint256): 0x095ea7b3"), "{}", output);

    // test abi
    cmd.args([
        "upload-signature",
        "event Transfer(address,uint256)",
        "transfer(address,uint256)",
        "error ERC20InsufficientBalance(address,uint256,uint256)",
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/ERC20Artifact.json")
            .as_os_str()
            .to_str()
            .unwrap(),
    ]);
    let output = cmd.assert_success().get_output().stdout_lossy();
    assert!(output.contains("Event Transfer(address,uint256): 0x69ca02dd4edd7bf0a4abb9ed3b7af3f14778db5d61921c7dc7cd545266326de2"), "{}", output);
    assert!(output.contains("Function transfer(address,uint256): 0xa9059cbb"), "{}", output);
    assert!(output.contains("Function approve(address,uint256): 0x095ea7b3"), "{}", output);
    assert!(output.contains("Function decimals(): 0x313ce567"), "{}", output);
    assert!(output.contains("Function allowance(address,address): 0xdd62ed3e"), "{}", output);
    assert!(
        output.contains("Function ERC20InsufficientBalance(address,uint256,uint256): 0xe450d38c"),
        "{}",
        output
    );
}

#[casttest]
fn selectors_json_envelope(cmd: _) {
    // bytecode with one function: 0x2125b65b / uint32,address,uint224 / pure
    let bytecode = "6080604052348015600e575f80fd5b50600436106026575f3560e01c80632125b65b14602a575b5f80fd5b603a6035366004603c565b505050565b005b5f805f60608486031215604d575f80fd5b833563ffffffff81168114605f575f80fd5b925060208401356001600160a01b03811681146079575f80fd5b915060408401356001600160e01b03811681146093575f80fd5b80915050925092509256";

    cmd.args(["selectors", bytecode]).assert_success().stdout_eq(str![[r#"
0x2125b65b	uint32,address,uint224	pure

"#]]);

    cmd.args(["--json"]).assert_success().stdout_eq(str![[r#"
{"schema_version":1,"success":true,"data":[{"selector":"0x2125b65b","arguments":"uint32,address,uint224","state_mutability":"pure"}],"errors":[],"warnings":[]}

"#]]);
}

#[casttest]
fn selectors_exclude_fallback_dispatch(cmd: _) {
    // Bytecode with ABI-dispatched selector 0x11111111 and fallback-dispatched selector 0x22222222.
    let bytecode = "5f3560e01c806322222222146025576004361060215780631111111114602357005b005b005b00";

    cmd.args(["selectors", bytecode]).assert_success().stdout_eq(str![[r#"
0x11111111		payable

"#]]);
}

#[casttest]
fn abi_encode_event_json_envelope(cmd: _) {
    cmd.args([
        "abi-encode-event",
        "Transfer(address indexed,address indexed,uint256)",
        "0x0000000000000000000000000000000000000001",
        "0x0000000000000000000000000000000000000002",
        "1000",
    ])
    .assert_success()
    .stdout_eq(str![[r#"
[topic0]: 0xddf252ad1be2c89b69c2b068fc378daa952ba7f163c4a11628f55a4df523b3ef
[topic1]: 0x0000000000000000000000000000000000000000000000000000000000000001
[topic2]: 0x0000000000000000000000000000000000000000000000000000000000000002
[data]: 0x00000000000000000000000000000000000000000000000000000000000003e8

"#]]);

    // --json must precede the subcommand because `args` uses allow_hyphen_values
    cmd.cast_fuse()
        .args(["--json", "abi-encode-event", "Transfer(address indexed,address indexed,uint256)", "0x0000000000000000000000000000000000000001", "0x0000000000000000000000000000000000000002", "1000"])
        .assert_success()
        .stdout_eq(str![[r#"
{"schema_version":1,"success":true,"data":{"topics":["0xddf252ad1be2c89b69c2b068fc378daa952ba7f163c4a11628f55a4df523b3ef","0x0000000000000000000000000000000000000000000000000000000000000001","0x0000000000000000000000000000000000000000000000000000000000000002"],"data":"0x00000000000000000000000000000000000000000000000000000000000003e8"},"errors":[],"warnings":[]}

"#]]);
}

// tests cast can decode event with provided signature
#[casttest]
fn event_decode_with_sig(cmd: _) {
    cmd.args(["decode-event", "--sig", "MyEvent(uint256,address)", "0x000000000000000000000000000000000000000000000000000000000000004e0000000000000000000000000000000000000000000000000000000000d0004f"]).assert_success().stdout_eq(str![[r#"
78
0x0000000000000000000000000000000000D0004F

"#]]);

    cmd.args(["--json"]).assert_success().stdout_eq(str![[r#"
{"schema_version":1,"success":true,"data":["78","0x0000000000000000000000000000000000D0004F"],"errors":[],"warnings":[]}

"#]]);
}

#[casttest]
fn function_pointer_in_event_tuple(cmd: _) {
    let signature = "ActionLogged((uint256,function))";
    let function = "0x29088eeb3082c897bebd16bbafc162322cbb1bf47cfdab90";
    let action = format!("(1337,{function})");
    let data = "0x000000000000000000000000000000000000000000000000000000000000053929088eeb3082c897bebd16bbafc162322cbb1bf47cfdab900000000000000000";

    cmd.args(["abi-encode-event", signature, &action])
        .assert_success()
        .stdout_eq(str![[r#"
[topic0]: 0x413ec73c547fcf364943e3f9182965c6662c9bb75c94568d39ebb9f66d2cff4b
[data]: 0x000000000000000000000000000000000000000000000000000000000000053929088eeb3082c897bebd16bbafc162322cbb1bf47cfdab900000000000000000

"#]]);

    cmd.cast_fuse().args(["decode-event", "--sig", signature, data]).assert_success().stdout_eq(
        str![[r#"
(1337, 0x29088eeb3082c897bebd16bbafc162322cbb1bf47cfdab90)

"#]],
    );
}

// tests cast can decode event with Openchain API
#[casttest]
fn flaky_event_decode_with_openchain(prj: _, cmd: _) {
    prj.clear_cache();
    cmd.args(["decode-event", "0xe27c4c1372396a3d15a9922f74f9dfc7c72b1ad6d63868470787249c356454c1000000000000000000000000000000000000000000000000000000000000004e00000000000000000000000000000000000000000000000000000dd00000004e"]).assert_success().stdout_eq(str![[r#"
BaseCurrencySet(address,uint256)
0x000000000000000000000000000000000000004e
15187004358734 [1.518e13]

"#]]);
}

// tests cast can decode error with provided signature
#[casttest]
fn error_decode_with_sig(cmd: _) {
    cmd.args(["decode-error", "--sig", "AnotherValueTooHigh(uint256,address)", "0x7191bc6200000000000000000000000000000000000000000000000000000000000000650000000000000000000000000000000000000000000000000000000000D0004F"]).assert_success().stdout_eq(str![[r#"
101
0x0000000000000000000000000000000000D0004F

"#]]);

    cmd.args(["--json"]).assert_success().stdout_eq(str![[r#"
{"schema_version":1,"success":true,"data":["101","0x0000000000000000000000000000000000D0004F"],"errors":[],"warnings":[]}

"#]]);
}

// tests cast can decode error and event when using local sig identifiers cache
#[forgetest_init]
fn flaky_error_event_decode_with_cache(prj: _, cmd: _) {
    prj.add_source(
        "LocalProjectContract",
        r#"
contract ContractWithCustomError {
    error AnotherValueTooHigh(uint256, address);
    event MyUniqueEventWithinLocalProject(uint256 a, address b);
    struct Order { address who; uint256 amount; }
    event MyUniqueStructEventWithinLocalProject(Order order);
}
   "#,
    );
    // Build and cache project selectors.
    cmd.forge_fuse().args(["build"]).assert_success();

    // Assert struct events decode from the cache populated by build alone.
    cmd.cast_fuse()
        .args(["decode-event", "0x8230d1a1e87386c5af1fb9804c3d8fd63c22ba426ff297e2d2d1ccb59d63f48d0000000000000000000000000000000000000000000000000000000000d0004f000000000000000000000000000000000000000000000000000000000000004e"])
        .assert_success()
        .stdout_eq(str![[r#"
MyUniqueStructEventWithinLocalProject((address,uint256))
(0x0000000000000000000000000000000000D0004F, 78)

"#]]);

    cmd.forge_fuse().args(["selectors", "cache"]).assert_success();

    // Assert cast can decode custom error with local cache.
    cmd.cast_fuse()
        .args(["decode-error", "0x7191bc6200000000000000000000000000000000000000000000000000000000000000650000000000000000000000000000000000000000000000000000000000D0004F"])
        .assert_success()
        .stdout_eq(str![[r#"
AnotherValueTooHigh(uint256,address)
101
0x0000000000000000000000000000000000D0004F

"#]]);

    // --json must not print the looked-up signature before the JSON payload (Fixes #17914).
    cmd.cast_fuse()
        .args([
            "decode-error",
            "0x7191bc6200000000000000000000000000000000000000000000000000000000000000650000000000000000000000000000000000000000000000000000000000D0004F",
            "--json",
        ])
        .assert_success()
        .stdout_eq(str![[r#"
{"schema_version":1,"success":true,"data":["101","0x0000000000000000000000000000000000D0004F"],"errors":[],"warnings":[]}

"#]]);

    // Assert cast can decode event with local cache.
    cmd.cast_fuse()
        .args(["decode-event", "0xbd3699995dcc867b64dbb607be2c33be38df9134bef1178df13bfb9446e73104000000000000000000000000000000000000000000000000000000000000004e00000000000000000000000000000000000000000000000000000dd00000004e"])
        .assert_success()
        .stdout_eq(str![[r#"
MyUniqueEventWithinLocalProject(uint256,address)
78
0x00000000000000000000000000000DD00000004e

"#]]);

    // --json must not print the looked-up signature before the JSON payload (Fixes #17914).
    cmd.cast_fuse()
        .args([
            "decode-event",
            "0xbd3699995dcc867b64dbb607be2c33be38df9134bef1178df13bfb9446e73104000000000000000000000000000000000000000000000000000000000000004e00000000000000000000000000000000000000000000000000000dd00000004e",
            "--json",
        ])
        .assert_success()
        .stdout_eq(str![[r#"
{"schema_version":1,"success":true,"data":["78","0x00000000000000000000000000000DD00000004e"],"errors":[],"warnings":[]}

"#]]);
}

// `cast decode-event` without `--sig` keeps the indexed flags of a cached signature, so only the
// non-indexed parameters are read from the data.
#[forgetest_init]
fn flaky_indexed_event_decode_with_cache(prj: _, cmd: _) {
    prj.add_source(
        "LocalIndexedEventContract",
        r#"
contract LocalIndexedEventContract {
    event MyUniqueIndexedEventWithinLocalProject(address indexed by, uint256 amount);
}
   "#,
    );
    cmd.forge_fuse().args(["build"]).assert_success();

    cmd.cast_fuse()
        .args(["decode-event", "0xd96257df3e19ef03c9bfc10b0c1315c940b233ac2fa591bed28ece982b29a75e000000000000000000000000000000000000000000000000000000000000004e"])
        .assert_success()
        .stdout_eq(str![[r#"
MyUniqueIndexedEventWithinLocalProject(address,uint256)
78

"#]]);
}

// `cast 4byte`, `4byte-calldata` and `4byte-event` find signatures in the local cache that
// `forge build` populates, like `decode-error` and `decode-event`. Cached library signatures such
// as `f(LocalFourByteLib.E)` are printed as stored, not as their parsed `f(uint8)` form.
#[forgetest_init]
fn flaky_fourbyte_with_cache(prj: _, cmd: _) {
    prj.add_source(
        "LocalFourByteContract",
        r#"
contract LocalFourByteContract {
    event MyUniqueFourByteEventWithinLocalProject(uint256 a);

    function myUniqueFunctionWithinLocalProject(uint256 a) external {
        emit MyUniqueFourByteEventWithinLocalProject(a);
    }
}

library LocalFourByteLib {
    enum E { A }

    struct S { uint256 a; uint256 b; }

    function myUniqueLibFunctionWithinLocalProject(E) external pure {}

    function myUniqueLibStructWithinLocalProject(S calldata) external pure {}
}
   "#,
    );
    cmd.forge_fuse().args(["build"]).assert_success();

    cmd.cast_fuse().args(["4byte", "0x27e1683f"]).assert_success().stdout_eq(str![[r#"
myUniqueFunctionWithinLocalProject(uint256)

"#]]);
    cmd.cast_fuse()
        .args([
            "4byte-calldata",
            "0x27e1683f0000000000000000000000000000000000000000000000000000000000000065",
        ])
        .assert_success()
        .stdout_eq(str![[r#"
1) "myUniqueFunctionWithinLocalProject(uint256)"
101

"#]]);
    cmd.cast_fuse()
        .args([
            "4byte-calldata",
            "0x27e1683f0000000000000000000000000000000000000000000000000000000000000065dead",
        ])
        .assert_success()
        .stdout_eq(str![[r#"
1) "myUniqueFunctionWithinLocalProject(uint256)"
101

"#]])
        .stderr_eq(str![[r#"
Warning: ignoring 2 trailing bytes after the ABI-encoded arguments

"#]]);
    // The signature list precedes the JSON values on stdout, so the warning stays on stderr.
    cmd.cast_fuse()
        .args([
            "--json",
            "4byte-calldata",
            "0x27e1683f0000000000000000000000000000000000000000000000000000000000000065dead",
        ])
        .assert_success()
        .stdout_eq(str![[r#"
1) "myUniqueFunctionWithinLocalProject(uint256)"
{"schema_version":1,"success":true,"data":["101"],"errors":[],"warnings":[]}

"#]])
        .stderr_eq(str![[r#"
Warning: ignoring 2 trailing bytes after the ABI-encoded arguments

"#]]);
    cmd.cast_fuse()
        .args(["4byte-event", "0xeaf21cfaa6a9673327f6acfc4816bd0e1be30cfbb4bcf3bd6ac5a786aeba96a5"])
        .assert_success()
        .stdout_eq(str![[r#"
MyUniqueFourByteEventWithinLocalProject(uint256)

"#]]);
    cmd.cast_fuse().args(["4byte", "0x36e32338"]).assert_success().stdout_eq(str![[r#"
myUniqueLibFunctionWithinLocalProject(LocalFourByteLib.E)

"#]]);
    cmd.cast_fuse()
        .args([
            "4byte-calldata",
            "0x36e323380000000000000000000000000000000000000000000000000000000000000000",
        ])
        .assert_success()
        .stdout_eq(str![[r#"
1) "myUniqueLibFunctionWithinLocalProject(LocalFourByteLib.E)"
0

"#]]);
    // `LocalFourByteLib.S` parses as `uint8`, which would decode only the first struct field.
    cmd.cast_fuse()
        .args([
            "4byte-calldata",
            "0x1c422ee300000000000000000000000000000000000000000000000000000000000003e80000000000000000000000000000000000000000000000000000000000000007",
        ])
        .assert_failure()
        .stderr_eq(str![[r#"
Error: No signatures found

"#]]);
}

#[forgetest]
fn flaky_cache_selectors_from_extra_abis(prj: _, cmd: _) {
    // Create folder with ABI JSON files containing a unique error
    let abis_dir = prj.root().join("external_abis");
    std::fs::create_dir(&abis_dir).unwrap();
    std::fs::write(
        abis_dir.join("test.json"),
        r#"[{
          "type": "error",
          "name": "MyUniqueExtraAbiError",
          "inputs": [
              {"name": "value", "type": "uint256"},
              {"name": "flag", "type": "bool"}
          ]
      }]"#,
    )
    .unwrap();

    cmd.forge_fuse()
        .args(["selectors", "cache", "--extra-abis-path", abis_dir.to_str().unwrap()])
        .assert_success();

    // Verify with cast decode-error (uses local cache via SignaturesIdentifier)
    // Selector for MyUniqueExtraAbiError(uint256,bool) is 0x7819b107
    // Encoded: selector + uint256(42) + bool(true)
    cmd.cast_fuse()
        .args(["decode-error", "0x7819b107000000000000000000000000000000000000000000000000000000000000002a0000000000000000000000000000000000000000000000000000000000000001"])
        .assert_success()
        .stdout_eq(str![[r#"
MyUniqueExtraAbiError(uint256,bool)
42
true

"#]]);
}

#[casttest]
fn signature_selector(cmd: _) {
    cmd.cast_fuse().args(["sig", "foo()"]).assert_success().stdout_eq("0xc2985578\n");
    cmd.cast_fuse()
        .args(["sig", "foo(address,uint256)"])
        .assert_success()
        .stdout_eq("0xbd0d639f\n");
}

// `dirs::home_dir()` ignores `HOME` on Windows, so the signature cache cannot be isolated there.
#[cfg(not(windows))]
#[casttest]
fn event_decode_rejects_mismatched_cached_signature(prj: _, cmd: _) {
    let selector = keccak256("Expected(uint256)");
    let mut cache = SignaturesCache::default();
    cache.insert(SelectorKind::Event(selector), "Other(uint256)".into());
    cache.save(&prj.root().join(".foundry/cache/signatures"));

    let data = format!("{selector}{}", hex::encode((U256::from(78),).abi_encode()));
    cmd.env("HOME", prj.root());
    cmd.args(["decode-event", &data])
        .assert_failure()
        .stdout_eq(str![[r#"
Other(uint256)

"#]])
        .stderr_eq(str![[r#"
Error: invalid event signature: expected 0x42d43c8775dfae639a33729abbd197262a51e5f0a31afc5914fbf109e1fd527f, got 0x080982c6f2efa9fb20abd1695f8727b5006db2695f6434c387b493cc04f8038d

"#]]);
}

// Logs sharing a topic0 can index different parameters, like ERC-721, legacy and ERC-20
// `Transfer`, so the cached indexed flags are only kept if the non-indexed parameters fill DATA.
#[cfg(not(windows))]
#[casttest]
fn event_decode_checks_cached_indexed_flags_against_data(prj: _, cmd: _) {
    let selector = keccak256("Transfer(address,address,uint256)");
    let mut cache = SignaturesCache::default();
    cache.insert(
        SelectorKind::Event(selector),
        "event Transfer(address indexed from, address indexed to, uint256 indexed tokenId)".into(),
    );
    cache.save(&prj.root().join(".foundry/cache/signatures"));

    // ERC-721 logs index every parameter, so DATA is empty.
    cmd.env("HOME", prj.root());
    cmd.args(["decode-event", &selector.to_string()]).assert_success().stdout_eq(str![[r#"
Transfer(address,address,uint256)

"#]]);

    // Legacy tokens index nothing, so every parameter is in DATA.
    let data = (Address::with_last_byte(1), Address::with_last_byte(2), U256::from(5)).abi_encode();
    cmd.cast_fuse().env("HOME", prj.root());
    cmd.args(["decode-event", &format!("{selector}{}", hex::encode(data))])
        .assert_success()
        .stdout_eq(str![[r#"
Transfer(address,address,uint256)
0x0000000000000000000000000000000000000001
0x0000000000000000000000000000000000000002
5

"#]]);

    // ERC-20 DATA has one word, which matches neither layout.
    let data = format!("{selector}{}", hex::encode((U256::from(5),).abi_encode()));
    cmd.cast_fuse().env("HOME", prj.root());
    cmd.args(["decode-event", &data])
        .assert_failure()
        .stdout_eq(str![[r#"
Transfer(address,address,uint256)

"#]])
        .stderr_eq(str![[r#"
Error: ABI decoding failed: buffer overrun while deserializing

"#]]);
}
