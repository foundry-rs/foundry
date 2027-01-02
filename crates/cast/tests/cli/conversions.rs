//! CLI tests for conversions commands.

use super::*;

// tests that the `cast to-rlp` and `cast from-rlp` commands work correctly
#[casttest]
fn rlp(cmd: _) {
    cmd.args(["--to-rlp", "[\"0xaa\", [[\"bb\"]], \"0xcc\"]"]).assert_success().stdout_eq(str![[
        r#"
0xc881aac3c281bb81cc

"#
    ]]);

    cmd.cast_fuse();
    cmd.args(["--from-rlp", "0xcbc58455556666c0c0c2c1c0"]).assert_success().stdout_eq(str![[r#"
[["0x55556666"],[],[],[[[]]]]

"#]]);

    // Build the RLP encoding of 10,000 nested single-item lists without recursively encoding it.
    const NESTING_DEPTH: usize = 10_000;
    let mut encoded_len = 1;
    let mut headers = Vec::with_capacity(NESTING_DEPTH);
    for _ in 0..NESTING_DEPTH {
        let mut header = Vec::new();
        Header { list: true, payload_length: encoded_len }.encode(&mut header);
        encoded_len += header.len();
        headers.push(header);
    }
    let mut deeply_nested = Vec::with_capacity(encoded_len);
    for header in headers.iter().rev() {
        deeply_nested.extend_from_slice(header);
    }
    deeply_nested.push(0x80);

    cmd.cast_fuse().arg("--from-rlp").stdin(hex::encode_prefixed(deeply_nested)).assert_success();
    cmd.cast_fuse().args(["from-rlp", "0xc0"]).assert_success().stdout_eq("[]\n");
    cmd.cast_fuse().args(["from-rlp", "0x0f"]).assert_success().stdout_eq("\"0x0f\"\n");
    cmd.cast_fuse().args(["from-rlp", "0x33"]).assert_success().stdout_eq("\"0x33\"\n");
    cmd.cast_fuse().args(["from-rlp", "0xc161"]).assert_success().stdout_eq("[\"0x61\"]\n");
    cmd.cast_fuse().args(["from-rlp", "820002"]).assert_success().stdout_eq("\"0x0002\"\n");
    cmd.cast_fuse().args(["from-rlp", "00"]).assert_success().stdout_eq("\"0x00\"\n");
    cmd.cast_fuse().args(["from-rlp", "0xc0c0"]).assert_failure().stderr_eq(str![[r#"
Error: Could not decode rlp

Context:
- unexpected length

"#]]);
    cmd.cast_fuse().args(["from-rlp", "--as-int", "0x0102"]).assert_failure().stderr_eq(str![[
        r#"
Error: unexpected length

"#
    ]]);
    cmd.cast_fuse().args(["to-rlp", "[]"]).assert_success().stdout_eq("0xc0\n");
    cmd.cast_fuse().args(["to-rlp", "0x22"]).assert_success().stdout_eq("0x22\n");
    cmd.cast_fuse().args(["to-rlp", "[\"0x61\"]"]).assert_success().stdout_eq("0xc161\n");
    cmd.cast_fuse()
        .args(["to-rlp", "[\"0xf1\", \"f2\"]"])
        .assert_success()
        .stdout_eq("0xc481f181f2\n");
}

#[casttest]
fn rlp_bare_hex_with_exponent(cmd: _) {
    cmd.args(["to-rlp", "1e10"]).assert_success().stdout_eq("0x821e10\n");
    cmd.cast_fuse().args(["to-rlp", "1E10"]).assert_success().stdout_eq("0x821e10\n");
    cmd.cast_fuse().args(["to-rlp", "10"]).assert_success().stdout_eq("0x0a\n");
    cmd.cast_fuse().args(["to-rlp", r#"[10,"1e10"]"#]).assert_success().stdout_eq("0xc40a821e10\n");
    cmd.cast_fuse().args(["to-rlp", "[1e10]"]).assert_failure();
    cmd.cast_fuse().args(["to-rlp", "1e2"]).assert_failure();
}

#[casttest]
fn to_bytes_memory(cmd: _) {
    cmd.args(["to-bytes-memory", "0x1234"]).assert_success().stdout_eq(str![[r#"
0x00000000000000000000000000000000000000000000000000000000000000021234000000000000000000000000000000000000000000000000000000000000

"#]]);
}

#[casttest]
fn to_bytes_memory_alias_from_stdin(cmd: _) {
    cmd.arg("tbm").stdin("0x1234\n").assert_success().stdout_eq(str![[r#"
0x00000000000000000000000000000000000000000000000000000000000000021234000000000000000000000000000000000000000000000000000000000000

"#]]);
}

// tests that `cast --to-base` commands are working correctly.
#[casttest]
fn to_base(cmd: _) {
    // One value per distinct code path (small positive, u256 max in decimal and
    // hex form, small negative, i256 min) to keep the number of spawned `cast`
    // processes low and avoid timing out on slow Windows/macOS/ARM CI runners.
    let values = [
        "1",
        "115792089237316195423570985008687907853269984665640564039457584007913129639935",
        "0xffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff",
        "-1",
        "-57896044618658097711785492504343953926634992332820282019728792003956564819968",
    ];
    for value in values {
        for subcmd in ["--to-base", "--to-hex", "--to-dec"] {
            if subcmd == "--to-base" {
                for base in ["bin", "oct", "dec", "hex"] {
                    cmd.cast_fuse().args([subcmd, value, base]);
                    assert!(!cmd.assert_success().get_output().stdout_lossy().trim().is_empty());
                }
            } else {
                cmd.cast_fuse().args([subcmd, value]);
                assert!(!cmd.assert_success().get_output().stdout_lossy().trim().is_empty());
            }
        }
    }
    cmd.cast_fuse()
        .args(["to-base", "100", "16", "--base-in", "10"])
        .assert_success()
        .stdout_eq("0x64\n");
    cmd.cast_fuse()
        .args(["to-base", "100", "oct", "--base-in", "10"])
        .assert_success()
        .stdout_eq("0o144\n");
    cmd.cast_fuse()
        .args(["to-base", "100", "binary", "--base-in", "10"])
        .assert_success()
        .stdout_eq("0b1100100\n");
    cmd.cast_fuse()
        .args(["to-base", "0xffffffffffffffff", "10"])
        .assert_success()
        .stdout_eq("18446744073709551615\n");
    cmd.cast_fuse()
        .args(["to-base", "0xffffffffffffffffffffffffffffffff", "dec"])
        .assert_success()
        .stdout_eq("340282366920938463463374607431768211455\n");
    cmd.cast_fuse()
        .args([
            "to-base",
            "0x7fffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff",
            "decimal",
        ])
        .assert_success()
        .stdout_eq(
            "57896044618658097711785492504343953926634992332820282019728792003956564819967\n",
        );
    cmd.cast_fuse()
        .args(["to-dec", "--base-in", "10", "garbage"])
        .assert_failure()
        .stderr_eq("Error: invalid digit: g\n");
    cmd.cast_fuse()
        .args(["to-hex", "0x10000000000000000000000000000000000000000000000000000000000000000"])
        .assert_failure()
        .stderr_eq("Error: the value is too large to fit the target type\n");
}

// tests that `cast --parse-bytes32-address` command is working correctly.
#[casttest]
fn parse_bytes32_address(cmd: _) {
    cmd.args([
        "--parse-bytes32-address",
        "0x000000000000000000000000d8da6bf26964af9d7eed9e03e53415d37aa96045",
    ])
    .assert_success()
    .stdout_eq(str![[r#"
0xd8dA6BF26964aF9D7eEd9e03E53415D37aA96045

"#]]);
}

#[casttest]
fn index7201(cmd: _) {
    cmd.args(["index-erc7201", "example.main"]).assert_success().stdout_eq(str![[r#"
0x183a6125c38840424c4a85fa12bab2ab606c4b6d0e7cc73c0c06ba5300eab500

"#]]);
}

#[casttest]
fn index7201_unknown_formula_id(cmd: _) {
    cmd.args(["index-erc7201", "test", "--formula-id", "unknown"]).assert_failure().stderr_eq(
        str![[r#"
Error: unsupported formula ID: unknown

"#]],
    );
}

#[casttest]
fn hash_message(cmd: _) {
    cmd.args(["hash-message", "hello"]).assert_success().stdout_eq(str![[r#"
0x50b2c43fd39106bafbba0da34fc430e1f91e3c96ea2acee2bc34119f92b37750

"#]]);

    cmd.cast_fuse().args(["hash-message", "0x68656c6c6f"]).assert_success().stdout_eq(str![[r#"
0x83a0870b6c63a71efdd3b2749ef700653d97454152c4b53fa9b102dc430c7c32

"#]]);
}

#[casttest]
fn parse_units(cmd: _) {
    cmd.args(["parse-units", "1.5", "6"]).assert_success().stdout_eq(str![[r#"
1500000

"#]]);

    cmd.cast_fuse().args(["pun", "1.23", "18"]).assert_success().stdout_eq(str![[r#"
1230000000000000000

"#]]);

    cmd.cast_fuse().args(["--parse-units", "1.23", "3"]).assert_success().stdout_eq(str![[r#"
1230

"#]]);
    cmd.cast_fuse().args(["parse-units", "1.0", "6"]).assert_success().stdout_eq("1000000\n");
    cmd.cast_fuse().args(["parse-units", "2.5", "6"]).assert_success().stdout_eq("2500000\n");
    cmd.cast_fuse()
        .args(["parse-units", "1.0", "12"])
        .assert_success()
        .stdout_eq("1000000000000\n");
}

#[casttest]
fn format_units(cmd: _) {
    cmd.args(["format-units", "1000000", "6"]).assert_success().stdout_eq(str![[r#"
1

"#]]);

    cmd.cast_fuse().args(["--format-units", "2500000", "6"]).assert_success().stdout_eq(str![[
        r#"
2.500000

"#
    ]]);

    cmd.cast_fuse().args(["fun", "1230", "3"]).assert_success().stdout_eq(str![[r#"
1.230

"#]]);

    // Negative values must round-trip correctly instead of wrapping to a huge unsigned garbage
    // value (regression test).
    cmd.cast_fuse().args(["format-units", "--", "-1000000", "6"]).assert_success().stdout_eq(str![
        [r#"
-1

"#]
    ]);
    cmd.cast_fuse().args(["format-units", "1000000000000", "12"]).assert_success().stdout_eq("1\n");
}

#[casttest]
fn format_negative_at_max_unit(cmd: _) {
    let expected = format!("-0.{}1\n", "0".repeat(76));
    for command in ["format-units", "from-wei"] {
        cmd.cast_fuse().args([command, "--", "-1", "77"]).assert_success().stdout_eq(&expected);
    }
}

// <https://github.com/foundry-rs/foundry/issues> negative wei/unit values must round-trip
// through from-wei/format-units instead of silently wrapping to U256::MAX-derived garbage.
#[casttest]
fn from_wei_negative(cmd: _) {
    cmd.args(["from-wei", "--", "-1000000000000000000"]).assert_success().stdout_eq(str![[r#"
-1.000000000000000000

"#]]);

    // Round-trip against the documented inverse command.
    cmd.cast_fuse().args(["to-wei", "-1", "ether"]).assert_success().stdout_eq(str![[r#"
-1000000000000000000

"#]]);

    cmd.cast_fuse().args(["from-wei", "--", "-1000000000000000000"]).assert_success().stdout_eq(
        str![[r#"
-1.000000000000000000

"#]],
    );

    // In-binary oracle: to-fixed-point performs the same underlying arithmetic and must agree.
    cmd.cast_fuse()
        .args(["to-fixed-point", "18", "--", "-1000000000000000000"])
        .assert_success()
        .stdout_eq(str![[r#"
-1.000000000000000000

"#]]);
    cmd.cast_fuse().args(["from-wei", "1", "gwei"]).assert_success().stdout_eq("0.000000001\n");
    cmd.cast_fuse()
        .args(["from-wei", "12340000005", "gwei"])
        .assert_success()
        .stdout_eq("12.340000005\n");
    cmd.cast_fuse()
        .args(["from-wei", "10", "ether"])
        .assert_success()
        .stdout_eq("0.000000000000000010\n");
    cmd.cast_fuse()
        .args(["from-wei", "100", "eth"])
        .assert_success()
        .stdout_eq("0.000000000000000100\n");
    cmd.cast_fuse()
        .args(["from-wei", "17", "ether"])
        .assert_success()
        .stdout_eq("0.000000000000000017\n");
}

// A negative magnitude whose absolute value exceeds I256::MIN (2^255) cannot be represented as a
// signed 256-bit integer -- must error cleanly, not silently reinterpret as a small positive
// value (regression test for a review finding on the negative-value fix above).
#[casttest]
fn from_wei_rejects_magnitude_beyond_i256_range(cmd: _) {
    cmd.args([
        "from-wei",
        "--",
        "-57896044618658097711785492504343953926634992332820282019728792003956564819969",
        "wei",
    ])
    .assert_failure()
    .stderr_eq(str![[r#"
Error: value out of range for a signed 256-bit integer

"#]]);
}

// Zero has no sign, so "-0" must print zero instead of failing the signed 256-bit range check.
#[casttest]
fn from_wei_negative_zero(cmd: _) {
    cmd.args(["from-wei", "--", "-0", "ether"]).assert_success().stdout_eq(str![[r#"
0.000000000000000000

"#]]);

    cmd.cast_fuse().args(["format-units", "--", "-0", "18"]).assert_success().stdout_eq(str![[
        r#"
0

"#
    ]]);
}

#[casttest]
fn keccak_stdin_bytes(cmd: _) {
    cmd.args(["keccak"]).stdin("0x12").assert_success().stdout_eq(str![[r#"
0x5fa2358263196dbbf23d1ca7a509451f7a2f64c15837bfbb81298b1e3e24e4fa

"#]]);
}

#[casttest]
fn keccak_stdin_bytes_with_newline(cmd: _) {
    cmd.args(["keccak"]).stdin("0x12\n").assert_success().stdout_eq(str![[r#"
0x5fa2358263196dbbf23d1ca7a509451f7a2f64c15837bfbb81298b1e3e24e4fa

"#]]);
}

#[casttest]
fn max_int(cmd: _) {
    cmd.cast_fuse().args(["max-int", "int32"]).assert_success().stdout_eq("2147483647\n");
    cmd.cast_fuse().args(["max-uint", "uint256"]).assert_success().stdout_eq(
        "115792089237316195423570985008687907853269984665640564039457584007913129639935\n",
    );
    cmd.cast_fuse().args(["max-int", "int256"]).assert_success().stdout_eq(
        "57896044618658097711785492504343953926634992332820282019728792003956564819967\n",
    );
}

#[casttest]
fn min_int(cmd: _) {
    cmd.cast_fuse().args(["min-int", "int32"]).assert_success().stdout_eq("-2147483648\n");
    cmd.cast_fuse().args(["min-int", "uint256"]).assert_success().stdout_eq("0\n");
    cmd.cast_fuse().args(["min-int", "int256"]).assert_success().stdout_eq(
        "-57896044618658097711785492504343953926634992332820282019728792003956564819968\n",
    );
}

#[casttest]
fn from_utf8(cmd: _) {
    cmd.cast_fuse().args(["from-utf8", "你好"]).assert_success().stdout_eq("0xe4bda0e5a5bd\n");
    cmd.cast_fuse().args(["from-utf8", "yo"]).assert_success().stdout_eq("0x796f\n");
    cmd.cast_fuse()
        .args(["from-utf8", "Hello, World!"])
        .assert_success()
        .stdout_eq("0x48656c6c6f2c20576f726c6421\n");
    cmd.cast_fuse()
        .args(["from-utf8", "TurboDappTools"])
        .assert_success()
        .stdout_eq("0x547572626f44617070546f6f6c73\n");
}

#[casttest]
fn to_utf8(cmd: _) {
    cmd.cast_fuse().args(["to-utf8", "0xe4bda0e5a5bd"]).assert_success().stdout_eq("你好\n");
    cmd.cast_fuse().args(["to-utf8", "0xff"]).assert_success().stdout_eq("�\n");
    cmd.cast_fuse().args(["to-utf8", "0x796f"]).assert_success().stdout_eq("yo\n");
    cmd.cast_fuse()
        .args(["to-utf8", "0x48656c6c6f2c20576f726c6421"])
        .assert_success()
        .stdout_eq("Hello, World!\n");
    cmd.cast_fuse()
        .args(["to-utf8", "0x547572626f44617070546f6f6c73"])
        .assert_success()
        .stdout_eq("TurboDappTools\n");
    cmd.cast_fuse().args(["to-utf8"]).stdin("0x68656c6c6f\n").assert_success().stdout_eq("hello\n");
    cmd.cast_fuse()
        .args(["to-utf8"])
        .stdin(" \t0x2068656c6c6f20\r\n")
        .assert_success()
        .stdout_eq(" hello \n");
    cmd.cast_fuse()
        .args(["to-utf8"])
        .stdin("0xzz\n")
        .assert_failure()
        .stderr_eq("Error: invalid character 'z' at position 0\n");
}

#[casttest]
fn to_ascii(cmd: _) {
    cmd.cast_fuse().args(["to-ascii", "0x796f"]).assert_success().stdout_eq("yo\n");
    cmd.cast_fuse()
        .args(["to-ascii", "48656c6c6f2c20576f726c6421"])
        .assert_success()
        .stdout_eq("Hello, World!\n");
    cmd.cast_fuse()
        .args(["to-ascii", "0x547572626f44617070546f6f6c73"])
        .assert_success()
        .stdout_eq("TurboDappTools\n");
}

#[casttest]
fn from_fixed_point(cmd: _) {
    cmd.cast_fuse().args(["from-fixed-point", "3", "0.010"]).assert_success().stdout_eq("10\n");
    cmd.cast_fuse().args(["from-fixed-point", "0", "10"]).assert_success().stdout_eq("10\n");
    cmd.cast_fuse().args(["from-fixed-point", "1", "1.0"]).assert_success().stdout_eq("10\n");
    cmd.cast_fuse().args(["from-fixed-point", "2", "0.10"]).assert_success().stdout_eq("10\n");
}

#[casttest]
fn to_hexdata(cmd: _) {
    cmd.cast_fuse().args(["to-hexdata", "0xAB:cd:01"]).assert_success().stdout_eq("0xabcd01\n");
    cmd.cast_fuse().args(["to-hexdata", "0x01:zz"]).assert_failure().stderr_eq(str![[r#"
Error: invalid hex data: 01zz

"#]]);
    cmd.cast_fuse().args(["to-hexdata", "0x0x12"]).assert_failure().stderr_eq(str![[r#"
Error: invalid hex data: 0x12

"#]]);
    cmd.cast_fuse().args(["to-hexdata", "0x12:0x0x34"]).assert_failure().stderr_eq(str![[r#"
Error: invalid hex data: 120x34

"#]]);
    // A joined result with an odd number of digits is not valid hex data.
    cmd.cast_fuse().args(["to-hexdata", "0x1:0x23"]).assert_failure().stderr_eq(str![[r#"
Error: odd number of digits: 123

"#]]);
    cmd.cast_fuse().args(["to-hexdata", "0x1"]).assert_failure().stderr_eq(str![[r#"
Error: odd number of digits: 1

"#]]);
}

#[casttest]
fn concat_hex(cmd: _) {
    cmd.cast_fuse().args(["concat-hex", "0x01", "zz"]).assert_failure().stderr_eq(str![[r#"
Error: invalid hex data: 01zz

"#]]);
    cmd.cast_fuse().args(["concat-hex", "0x00", "0x01"]).assert_success().stdout_eq("0x0001\n");
    cmd.cast_fuse().args(["concat-hex", "1", "2"]).assert_success().stdout_eq("0x12\n");
    // A joined result with an odd number of digits is not valid hex data.
    cmd.cast_fuse().args(["concat-hex", "0x123", "0x45"]).assert_failure().stderr_eq(str![[r#"
Error: odd number of digits: 12345

"#]]);
    cmd.cast_fuse().args(["concat-hex", "0x1"]).assert_failure().stderr_eq(str![[r#"
Error: odd number of digits: 1

"#]]);
}

#[casttest]
fn to_uint256(cmd: _) {
    cmd.cast_fuse()
        .args(["to-uint256", "100"])
        .assert_success()
        .stdout_eq("0x0000000000000000000000000000000000000000000000000000000000000064\n");
    cmd.cast_fuse()
        .args(["to-uint256", "192038293923"])
        .assert_success()
        .stdout_eq("0x0000000000000000000000000000000000000000000000000000002cb65fd1a3\n");
    cmd.cast_fuse()
        .args([
            "to-uint256",
            "115792089237316195423570985008687907853269984665640564039457584007913129639935",
        ])
        .assert_success()
        .stdout_eq("0xffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff\n");
}

#[casttest]
fn to_int256(cmd: _) {
    cmd.cast_fuse()
        .args(["to-int256", "100"])
        .assert_success()
        .stdout_eq("0x0000000000000000000000000000000000000000000000000000000000000064\n");
    cmd.cast_fuse()
        .args(["to-int256", "0"])
        .assert_success()
        .stdout_eq("0x0000000000000000000000000000000000000000000000000000000000000000\n");
    cmd.cast_fuse()
        .args(["to-int256", "--", "-100"])
        .assert_success()
        .stdout_eq("0xffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff9c\n");
    cmd.cast_fuse()
        .args(["to-int256", "192038293923"])
        .assert_success()
        .stdout_eq("0x0000000000000000000000000000000000000000000000000000002cb65fd1a3\n");
    cmd.cast_fuse()
        .args(["to-int256", "--", "-192038293923"])
        .assert_success()
        .stdout_eq("0xffffffffffffffffffffffffffffffffffffffffffffffffffffffd349a02e5d\n");
    cmd.cast_fuse()
        .args([
            "to-int256",
            "57896044618658097711785492504343953926634992332820282019728792003956564819967",
        ])
        .assert_success()
        .stdout_eq("0x7fffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff\n");
    cmd.cast_fuse()
        .args([
            "to-int256",
            "--",
            "-57896044618658097711785492504343953926634992332820282019728792003956564819968",
        ])
        .assert_success()
        .stdout_eq("0x8000000000000000000000000000000000000000000000000000000000000000\n");
}

#[casttest]
fn to_int256_rejects_values_above_max(cmd: _) {
    for value in [
        "57896044618658097711785492504343953926634992332820282019728792003956564819968",
        "0xffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff",
    ] {
        cmd.cast_fuse().args(["to-int256", value]).assert_failure().stderr_eq(str![[r#"
Error: value out of range for a signed 256-bit integer

"#]]);
    }
}

#[casttest]
fn to_fixed_point(cmd: _) {
    cmd.cast_fuse().args(["to-fixed-point", "2", "10"]).assert_success().stdout_eq("0.10\n");
    cmd.cast_fuse().args(["to-fixed-point", "3", "-10"]).assert_success().stdout_eq("-0.010\n");
    cmd.cast_fuse().args(["to-fixed-point", "0", "10"]).assert_success().stdout_eq("10.\n");
    cmd.cast_fuse().args(["to-fixed-point", "1", "10"]).assert_success().stdout_eq("1.0\n");
    cmd.cast_fuse().args(["to-fixed-point", "3", "10"]).assert_success().stdout_eq("0.010\n");
    cmd.cast_fuse().args(["to-fixed-point", "0", "-10"]).assert_success().stdout_eq("-10.\n");
    cmd.cast_fuse().args(["to-fixed-point", "1", "-10"]).assert_success().stdout_eq("-1.0\n");
    cmd.cast_fuse().args(["to-fixed-point", "2", "-10"]).assert_success().stdout_eq("-0.10\n");
}

#[casttest]
fn to_fixed_point_overflow_18446744073709551616(cmd: _) {
    cmd.args(["to-fixed-point", "18446744073709551616", "10"])
        .assert_failure()
        .stderr_eq("Error: decimals out of range: 18446744073709551616\n");
}

#[casttest]
fn to_fixed_point_overflow_70000(cmd: _) {
    cmd.args(["to-fixed-point", "70000", "10"])
        .assert_failure()
        .stderr_eq("Error: decimals out of range: 70000\n");
}

#[casttest]
fn to_fixed_point_overflow_65536(cmd: _) {
    cmd.args(["to-fixed-point", "65536", "10"])
        .assert_failure()
        .stderr_eq("Error: decimals out of range: 65536\n");
}

#[casttest]
fn to_unit(cmd: _) {
    cmd.cast_fuse()
        .args(["to-unit", "1ether", "wei"])
        .assert_success()
        .stdout_eq("1000000000000000000\n");
    cmd.cast_fuse().args(["to-unit", "1 wei", "wei"]).assert_success().stdout_eq("1\n");
    cmd.cast_fuse().args(["to-unit", "1", "wei"]).assert_success().stdout_eq("1\n");
}

// tests that a unit without digits is rejected instead of meaning 0 decimals.
#[casttest]
fn rejects_empty_unit(cmd: _) {
    cmd.cast_fuse().args(["to-wei", "1", ""]).assert_failure().stderr_eq(str![[r#"
Error: could not parse units

Context:
- "" is not a valid unit

"#]]);
    cmd.cast_fuse().args(["from-fixed-point", "0x", "5"]).assert_failure().stderr_eq(str![[r#"
Error: "0x" is not a valid unit

"#]]);
}

// tests that integer arguments without digits are rejected instead of read as zero.
#[casttest]
fn rejects_empty_integer_args(cmd: _) {
    let addr = "0x0000000000000000000000000000000000000001";
    for args in [
        &["mktx", addr, "--nonce", ""][..],
        &["mktx", addr, "--gas-limit", "0x"],
        &["mktx", addr, "--value", "0x"],
        &["erc4626", "convert-to-shares", addr, "_"],
        &["storage", addr, "0x"],
        &["erc20", "approve", addr, addr, "", "--rpc-url", "http://127.0.0.1:1"],
    ] {
        cmd.cast_fuse().args(args).assert_failure().stderr_eq(str![[r#"
[..]cannot parse integer from empty string
...
"#]]);
    }
    cmd.cast_fuse().env("ETH_GAS_LIMIT", "");
    cmd.args(["mktx", addr]).assert_failure().stderr_eq(str![[r#"
[..]cannot parse integer from empty string
...
"#]]);
}

#[casttest]
fn to_wei(cmd: _) {
    cmd.cast_fuse().args(["to-wei", "100", "gwei"]).assert_success().stdout_eq("100000000000\n");
    cmd.cast_fuse()
        .args(["to-wei", "100", "eth"])
        .assert_success()
        .stdout_eq("100000000000000000000\n");
    cmd.cast_fuse()
        .args(["to-wei", "1000", "ether"])
        .assert_success()
        .stdout_eq("1000000000000000000000\n");
}

#[casttest]
fn from_rlp_long(cmd: _) {
    cmd.cast_fuse().args(["from-rlp", "0xf8b1a02b5df5f0757397573e8ff34a8b987b21680357de1f6c8d10273aa528a851eaca8080a02838ac1d2d2721ba883169179b48480b2ba4f43d70fcf806956746bd9e83f90380a0e46fff283b0ab96a32a7cc375cecc3ed7b6303a43d64e0a12eceb0bc6bd8754980a01d818c1c414c665a9c9a0e0c0ef1ef87cacb380b8c1f6223cb2a68a4b2d023f5808080a0236e8f61ecde6abfebc6c529441f782f62469d8a2cc47b7aace2c136bd3b1ff08080808080"]).assert_success().stdout_eq("[\"0x2b5df5f0757397573e8ff34a8b987b21680357de1f6c8d10273aa528a851eaca\",\"0x\",\"0x\",\"0x2838ac1d2d2721ba883169179b48480b2ba4f43d70fcf806956746bd9e83f903\",\"0x\",\"0xe46fff283b0ab96a32a7cc375cecc3ed7b6303a43d64e0a12eceb0bc6bd87549\",\"0x\",\"0x1d818c1c414c665a9c9a0e0c0ef1ef87cacb380b8c1f6223cb2a68a4b2d023f5\",\"0x\",\"0x\",\"0x\",\"0x236e8f61ecde6abfebc6c529441f782f62469d8a2cc47b7aace2c136bd3b1ff0\",\"0x\",\"0x\",\"0x\",\"0x\",\"0x\"]\n");
}

#[casttest]
fn to_base_uppercase(cmd: _) {
    cmd.cast_fuse().args(["to-dec", "0B10"]).assert_success().stdout_eq("2\n");
    cmd.cast_fuse().args(["to-dec", "0O10"]).assert_success().stdout_eq("8\n");
    cmd.cast_fuse().args(["to-dec", "0X10"]).assert_success().stdout_eq("16\n");
    cmd.cast_fuse().args(["to-dec", "-0X10"]).assert_success().stdout_eq("-16\n");
}

#[casttest]
fn to_bytes32(cmd: _) {
    cmd.cast_fuse()
        .args(["to-bytes32", "0x1234"])
        .assert_success()
        .stdout_eq("0x1234000000000000000000000000000000000000000000000000000000000000\n");
    cmd.cast_fuse()
        .args(["to-bytes32", "1234"])
        .assert_success()
        .stdout_eq("0x1234000000000000000000000000000000000000000000000000000000000000\n");
}

#[casttest]
fn to_bytes32_rejects_odd_length_hex(cmd: _) {
    for value in ["0x123", "123"] {
        cmd.cast_fuse()
            .args(["to-bytes32", value])
            .assert_failure()
            .stderr_eq("Error: odd number of digits\n");
    }
}

#[casttest]
fn to_bytes32_too_long(cmd: _) {
    cmd.args(["to-bytes32", "000000000000000000000000000000000000000000000000000000000000000000"])
        .assert_failure()
        .stderr_eq("Error: string >32 bytes\n");
}

#[casttest]
fn to_bytes_memory_boundaries(cmd: _) {
    cmd.cast_fuse()
        .args(["to-bytes-memory", "0x"])
        .assert_success()
        .stdout_eq("0x0000000000000000000000000000000000000000000000000000000000000000\n");
    cmd.cast_fuse().args(["to-bytes-memory", "0xababababababababababababababababababababababababababababababab"]).assert_success().stdout_eq("0x000000000000000000000000000000000000000000000000000000000000001fababababababababababababababababababababababababababababababab00\n");
    cmd.cast_fuse().args(["to-bytes-memory", "0xabababababababababababababababababababababababababababababababab"]).assert_success().stdout_eq("0x0000000000000000000000000000000000000000000000000000000000000020abababababababababababababababababababababababababababababababab\n");
    cmd.cast_fuse().args(["to-bytes-memory", "0xababababababababababababababababababababababababababababababababab"]).assert_success().stdout_eq("0x0000000000000000000000000000000000000000000000000000000000000021ababababababababababababababababababababababababababababababababab00000000000000000000000000000000000000000000000000000000000000\n");
}

#[casttest]
fn format_bytes32_string(cmd: _) {
    cmd.cast_fuse()
        .args(["format-bytes32-string", "hello"])
        .assert_success()
        .stdout_eq("0x68656c6c6f000000000000000000000000000000000000000000000000000000\n");
}

#[casttest]
fn pad(cmd: _) {
    cmd.cast_fuse()
        .args(["pad", "abcd", "--len", "20"])
        .assert_success()
        .stdout_eq("0x000000000000000000000000000000000000abcd\n");
    cmd.cast_fuse()
        .args(["pad", "abcd", "--len", "20", "--right"])
        .assert_success()
        .stdout_eq("0xabcd000000000000000000000000000000000000\n");
    cmd.cast_fuse()
        .args(["pad", "0xC02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2", "--len", "32"])
        .assert_success()
        .stdout_eq("0x000000000000000000000000C02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2\n");
    cmd.cast_fuse()
        .args(["pad", "0xC02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2", "--len", "32", "--right"])
        .assert_success()
        .stdout_eq("0xC02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2000000000000000000000000\n");
    for (input, len, expected) in [
        ("0x123", "20", "0x0000000000000000000000000000000000000123\n"),
        ("123", "2", "0x0123\n"),
        ("0x1", "1", "0x01\n"),
        ("f", "1", "0x0f\n"),
        ("0x100", "2", "0x0100\n"),
    ] {
        cmd.cast_fuse()
            .args(["pad", input, "--len", len])
            .assert_success()
            .stdout_eq(expected);
    }
    cmd.cast_fuse()
        .args(["pad", "--len", "20"])
        .stdin("0x100\n")
        .assert_success()
        .stdout_eq("0x0000000000000000000000000000000000000100\n");
    for (input, len, expected) in [
        ("0x", "0", "0x\n"),
        ("0x", "1", "0x00\n"),
        ("0x12", "1", "0x12\n"),
    ] {
        cmd.cast_fuse()
            .args(["pad", input, "--len", len, "--right"])
            .assert_success()
            .stdout_eq(expected);
    }
}

#[casttest]
fn pad_overflow(cmd: _) {
    cmd.args(["pad", "abcd", "--len", "32768"])
        .assert_failure()
        .stderr_eq("Error: len out of range: 32768\n");
}

#[casttest]
fn parse_bytes32_string(cmd: _) {
    cmd.cast_fuse()
        .args([
            "parse-bytes32-string",
            "0x68656c6c6f000000000000000000000000000000000000000000000000000000",
        ])
        .assert_success()
        .stdout_eq("hello\n");
}

#[casttest]
fn left_shift(cmd: _) {
    cmd.cast_fuse().args(["shl", "16", "1"]).assert_success().stdout_eq("0x20\n");
    cmd.cast_fuse()
        .args(["shl", "16", "10", "--base-in", "10", "--base-out", "hex"])
        .assert_success()
        .stdout_eq("0x4000\n");
    cmd.cast_fuse()
        .args(["shl", "255", "16", "--base-in", "dec", "--base-out", "hex"])
        .assert_success()
        .stdout_eq("0xff0000\n");
    cmd.cast_fuse()
        .args(["shl", "0xff", "16", "--base-out", "hex"])
        .assert_success()
        .stdout_eq("0xff0000\n");
}

#[casttest]
fn right_shift(cmd: _) {
    cmd.cast_fuse().args(["shr", "16", "1"]).assert_success().stdout_eq("0x8\n");
    cmd.cast_fuse()
        .args(["shr", "0x4000", "10", "--base-out", "dec"])
        .assert_success()
        .stdout_eq("16\n");
    cmd.cast_fuse()
        .args(["shr", "16711680", "16", "--base-in", "10", "--base-out", "hex"])
        .assert_success()
        .stdout_eq("0xff\n");
    cmd.cast_fuse()
        .args(["shr", "0xff0000", "16", "--base-out", "hex"])
        .assert_success()
        .stdout_eq("0xff\n");
}

#[casttest]
fn pad_rejects_length_overflow(cmd: _) {
    let len = usize::MAX.to_string();
    cmd.args(["pad", "abcd", "--len", &len])
        .assert_failure()
        .stderr_eq(format!("Error: len out of range: {len}\n"));
}

#[casttest]
fn to_bytes_memory_rejects_odd_hex(cmd: _) {
    cmd.args(["to-bytes-memory", "0x1"])
        .assert_failure()
        .stderr_eq("Error: Could not decode hex\n\nContext:\n- odd number of digits\n");
}

#[casttest]
fn from_rlp_rejects_noncanonical_integers(cmd: _) {
    for value in ["820002", "00"] {
        cmd.cast_fuse()
            .args(["from-rlp", value, "--as-int"])
            .assert_failure()
            .stderr_eq("Error: leading zero\n");
    }
}

#[casttest]
fn pad_rejects_invalid_input(cmd: _) {
    cmd.cast_fuse()
        .args(["pad", "1234", "--len", "1"])
        .assert_failure()
        .stderr_eq("Error: input length exceeds target length\n");
    cmd.cast_fuse()
        .args(["pad", "foobar", "--len", "32"])
        .assert_failure()
        .stderr_eq("Error: input is not a valid hex\n");
    for input in ["0x123", "123", "0xf", "f"] {
        let digits = input.trim_start_matches("0x");
        cmd.cast_fuse()
            .args(["pad", input, "--len", "2", "--right"])
            .assert_failure()
            .stderr_eq(format!("Error: odd number of digits: {digits}\n"));
    }
    cmd.cast_fuse()
        .args(["pad", "--len", "20", "--right"])
        .stdin("0x100\n")
        .assert_failure()
        .stderr_eq("Error: odd number of digits: 100\n");
}

#[casttest]
fn keccak_text(cmd: _) {
    cmd.cast_fuse()
        .args(["keccak", "foo"])
        .assert_success()
        .stdout_eq("0x41b1a0649752af1b28b3dc29a1556eee781e4a4c3a1f7f53f90fa834de098c4d\n");
    cmd.cast_fuse()
        .args(["keccak", "123abc"])
        .assert_success()
        .stdout_eq("0xb1f1c74a1ba56f07a892ea1110a39349d40f66ca01d245e704621033cb7046a4\n");
    cmd.cast_fuse()
        .args(["keccak", "12"])
        .assert_success()
        .stdout_eq("0x7f8b6b088b6d74c2852fc86c796dca07b44eed6fb3daf5e6b59f7c364db14528\n");
}

// tests that `cast` rejects empty integer input instead of converting it to zero.
#[casttest]
fn rejects_empty_integer(cmd: _) {
    for subcmd in ["--to-dec", "--to-hex"] {
        cmd.cast_fuse().args([subcmd, ""]).assert_failure().stderr_eq(str![[r#"
Error: cannot parse integer from empty string

"#]]);
    }
}

// tests that unit conversions reject input without digits instead of converting it to zero.
#[casttest]
fn rejects_empty_amount(cmd: _) {
    for args in [&["to-wei", ""][..], &["parse-units", ".", "6"], &["from-fixed-point", "2", "-"]] {
        cmd.cast_fuse().args(args).assert_failure().stderr_eq(str![[r#"
Error: cannot parse integer from empty string

"#]]);
    }
    cmd.cast_fuse().args(["parse-units", "1.x", "0"]).assert_failure().stderr_eq(str![[r#"
Error: invalid digit: x

"#]]);
}
