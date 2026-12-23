//! CLI tests for wallet signing commands.

use super::*;
use alloy_rlp::Decodable;

// tests that `cast wallet sign --json` wraps signature in envelope
#[casttest]
fn wallet_sign_json(cmd: _) {
    cmd.args([
        "wallet",
        "sign",
        "--json",
        "--private-key",
        "0x0000000000000000000000000000000000000000000000000000000000000001",
        "test",
    ])
    .assert_success()
    .stdout_eq(str![[r#"
{"schema_version":1,"success":true,"data":"0xfe28833983d6faa0715c7e8c3873c725ddab6fa5bf84d40e780676e463e6bea20fc6aea97dc273a98eb26b0914e224c8dd5c615ceaab69ddddcf9b0ae3de0e371c","errors":[],"warnings":[]}

"#]]);
}

// tests that `cast wallet sign` signs for `--from` or `ETH_FROM` only when it is the signer's
// address
#[casttest]
fn wallet_sign_from_must_match_key(cmd: _) {
    let pk = "0x0000000000000000000000000000000000000000000000000000000000000001";
    let sign = ["wallet", "sign", "--private-key", pk, "test", "--from"];
    cmd.args(sign).arg("0x7E5F4552091A69125d5DfCb7b8C2659029395Bdf").assert_success().stdout_eq(
        str![[r#"
0xfe28833983d6faa0715c7e8c3873c725ddab6fa5bf84d40e780676e463e6bea20fc6aea97dc273a98eb26b0914e224c8dd5c615ceaab69ddddcf9b0ae3de0e371c

"#]],
    );
    cmd.cast_fuse().env("ETH_FROM", "0x0000000000000000000000000000000000000001");
    cmd.args(&sign[..5])
        .assert_failure()
        .stderr_eq(str![[r#"
Error: sender 0x0000000000000000000000000000000000000001 (--from or ETH_FROM) is not the signer 0x7E5F4552091A69125d5DfCb7b8C2659029395Bdf; unset ETH_FROM or pass --from 0x7E5F4552091A69125d5DfCb7b8C2659029395Bdf to sign as the signer, or --tempo.configurable-account 0x0000000000000000000000000000000000000001 to sign as that Tempo configurable account

"#]]);
    // `--p256` rejects `--tempo.configurable-account`, so only the signer is suggested.
    cmd.cast_fuse().env("ETH_FROM", "0x0000000000000000000000000000000000000001");
    cmd.args([
        "wallet",
        "sign",
        "--no-hash",
        "--p256",
        &B256::ZERO.to_string(),
        "--private-key",
        pk,
    ])
    .assert_failure()
    .stderr_eq(str![[r#"
Error: sender 0x0000000000000000000000000000000000000001 (--from or ETH_FROM) is not the signer 0xD3A9F047ad43D7E2e4e7e491f1fE2E657A2651b6; unset ETH_FROM or pass --from 0xD3A9F047ad43D7E2e4e7e491f1fE2E657A2651b6 to sign as the signer

"#]]);
}

// tests that `cast wallet sign --no-hash` with a local key rejects a message that is not a
// 32-byte hash with the same error as the other signers
#[casttest]
fn wallet_sign_no_hash_rejects_short_hash(cmd: _) {
    cmd.args([
        "wallet",
        "sign",
        "--no-hash",
        "--private-key",
        "0x0000000000000000000000000000000000000000000000000000000000000001",
        "0x1234",
    ])
    .assert_failure()
    .stderr_eq(str![[r#"
Error: invalid 32-byte hash

Context:
- invalid string length

"#]]);
}

// tests that `cast wallet sign -v --json` wraps verbose output in envelope
#[casttest]
fn wallet_sign_json_verbose(cmd: _) {
    cmd.args([
        "wallet",
        "sign",
        "--json",
        "-v",
        "--private-key",
        "0x0000000000000000000000000000000000000000000000000000000000000001",
        "test",
    ])
    .assert_success()
    .stdout_eq(str![[r#"
{"schema_version":1,"success":true,"data":{"message":"test","address":"0x7e5f4552091a69125d5dfcb7b8c2659029395bdf","signature":"fe28833983d6faa0715c7e8c3873c725ddab6fa5bf84d40e780676e463e6bea20fc6aea97dc273a98eb26b0914e224c8dd5c615ceaab69ddddcf9b0ae3de0e371c"},"errors":[],"warnings":[]}

"#]]);
}

// tests that `cast wallet sign message` outputs the expected signature
#[casttest]
fn wallet_sign_message_utf8_data(cmd: _) {
    let pk = "0x0000000000000000000000000000000000000000000000000000000000000001";
    let address = "0x7E5F4552091A69125d5DfCb7b8C2659029395Bdf";
    let msg = "test";
    let expected = "0xfe28833983d6faa0715c7e8c3873c725ddab6fa5bf84d40e780676e463e6bea20fc6aea97dc273a98eb26b0914e224c8dd5c615ceaab69ddddcf9b0ae3de0e371c";

    cmd.args(["wallet", "sign", "--private-key", pk, msg]).assert_success().stdout_eq(str![[r#"
0xfe28833983d6faa0715c7e8c3873c725ddab6fa5bf84d40e780676e463e6bea20fc6aea97dc273a98eb26b0914e224c8dd5c615ceaab69ddddcf9b0ae3de0e371c

"#]]);

    // Success.
    cmd.cast_fuse()
        .args(["wallet", "verify", "-a", address, msg, expected])
        .assert_success()
        .stdout_eq(str![[r#"
Validation succeeded. Address 0x7E5F4552091A69125d5DfCb7b8C2659029395Bdf signed this message.

"#]]);

    // Fail.
    cmd.cast_fuse()
        .args(["wallet", "verify", "-a", address, "other msg", expected])
        .assert_failure()
        .stderr_eq(str![[r#"
Error: Validation failed. Address 0x7E5F4552091A69125d5DfCb7b8C2659029395Bdf did not sign this message.

"#]]);
}

// tests that `cast wallet sign --json` outputs JSON on stdout regardless of verbosity
#[casttest]
fn wallet_sign_message_json(cmd: _) {
    cmd.args([
        "wallet",
        "sign",
        "--json",
        "--private-key",
        "0x0000000000000000000000000000000000000000000000000000000000000001",
        "test",
    ])
.assert_success()
.stdout_eq(str![[r#"
{"schema_version":1,"success":true,"data":"0xfe28833983d6faa0715c7e8c3873c725ddab6fa5bf84d40e780676e463e6bea20fc6aea97dc273a98eb26b0914e224c8dd5c615ceaab69ddddcf9b0ae3de0e371c","errors":[],"warnings":[]}

"#]]);
}

// tests that `cast wallet sign message` outputs the expected signature, given a 0x-prefixed data
#[casttest]
fn wallet_sign_message_hex_data(cmd: _) {
    cmd.args([
        "wallet",
        "sign",
        "--private-key",
        "0x0000000000000000000000000000000000000000000000000000000000000001",
        "0x0000000000000000000000000000000000000000000000000000000000000000",
    ]).assert_success().stdout_eq(str![[r#"
0x23a42ca5616ee730ff3735890c32fc7b9491a9f633faca9434797f2c845f5abf4d9ba23bd7edb8577acebaa3644dc5a4995296db420522bb40060f1693c33c9b1c

"#]]);
}

// <https://github.com/foundry-rs/foundry/issues/10613>
// tests that `cast wallet sign` and `cast wallet verify` work with the same message as input
#[casttest]
fn wallet_sign_and_verify_message_hex_data(cmd: _) {
    //     message="$1"
    //     mnemonic="test test test test test test test test test test test junk"
    //     key=$(cast wallet private-key --mnemonic "$mnemonic")
    //     address=$(cast wallet address --mnemonic "$mnemonic")
    //     signature=$(cast wallet sign --private-key "$key" "$message")
    //     cast wallet verify --address "$address" "$message" "$signature"
    let mnemonic = "test test test test test test test test test test test junk";
    let key = "0xac0974bec39a17e36ba4a6b4d238ff944bacb478cbed5efcae784d7bf4f2ff80";
    let address = "0xf39Fd6e51aad88F6F4ce6aB8827279cffFb92266";
    cmd.args(["wallet", "private-key", "--mnemonic", mnemonic]).assert_success().stdout_eq(str![[
        r#"
0xac0974bec39a17e36ba4a6b4d238ff944bacb478cbed5efcae784d7bf4f2ff80

"#
    ]]);
    cmd.cast_fuse().args(["wallet", "address", "--mnemonic", mnemonic]).assert_success().stdout_eq(
        str![[r#"
0xf39Fd6e51aad88F6F4ce6aB8827279cffFb92266

"#]],
    );

    let msg_hex = "0x0000000000000000000000000000000000000000000000000000000000000001";
    let signature_hex = "0xed769da87f78d0166b30aebf2767ceed5a3867da21b2fba8c6527af256bbcebe24a1e758ec8ad1ffc29cfefa540ea7ba7966c0edf6907af82348f894ba4f40fa1b";
    cmd.cast_fuse().args([
        "wallet", "sign", "--private-key",key, msg_hex
    ]).assert_success().stdout_eq(str![[r#"
0xed769da87f78d0166b30aebf2767ceed5a3867da21b2fba8c6527af256bbcebe24a1e758ec8ad1ffc29cfefa540ea7ba7966c0edf6907af82348f894ba4f40fa1b

"#]]);

    cmd.cast_fuse()
        .args(["wallet", "verify", "--address", address, msg_hex, signature_hex])
        .assert_success()
        .stdout_eq(str![[r#"
Validation succeeded. Address 0xf39Fd6e51aad88F6F4ce6aB8827279cffFb92266 signed this message.

"#]]);

    let msg_raw = "0000000000000000000000000000000000000000000000000000000000000001";
    let signature_raw = "0x27a97b378477d9d004bd19cbd838d59bbb9847074ae4cc5b5975cc5566065eea76ee5b752fcdd483073e1baba548d82d9accc8603b3781bcc9abf195614cd3411c";
    cmd.cast_fuse().args([
        "wallet", "sign", "--private-key",key, msg_raw
    ]).assert_success().stdout_eq(str![[r#"
0x27a97b378477d9d004bd19cbd838d59bbb9847074ae4cc5b5975cc5566065eea76ee5b752fcdd483073e1baba548d82d9accc8603b3781bcc9abf195614cd3411c

"#]]);

    cmd.cast_fuse()
        .args(["wallet", "verify", "--address", address, msg_raw, signature_raw])
        .assert_success()
        .stdout_eq(str![[r#"
Validation succeeded. Address 0xf39Fd6e51aad88F6F4ce6aB8827279cffFb92266 signed this message.

"#]]);
}

// tests that `cast wallet sign typed-data` outputs the expected signature, given a JSON string
#[casttest]
fn wallet_sign_typed_data_string(cmd: _) {
    cmd.args([
        "wallet",
        "sign",
        "--private-key",
        "0x0000000000000000000000000000000000000000000000000000000000000001",
        "--data",
        "{\"types\": {\"EIP712Domain\": [{\"name\": \"name\",\"type\": \"string\"},{\"name\": \"version\",\"type\": \"string\"},{\"name\": \"chainId\",\"type\": \"uint256\"},{\"name\": \"verifyingContract\",\"type\": \"address\"}],\"Message\": [{\"name\": \"data\",\"type\": \"string\"}]},\"primaryType\": \"Message\",\"domain\": {\"name\": \"example.metamask.io\",\"version\": \"1\",\"chainId\": \"1\",\"verifyingContract\": \"0x0000000000000000000000000000000000000000\"},\"message\": {\"data\": \"Hello!\"}}",
    ]).assert_success().stdout_eq(str![[r#"
0x06c18bdc8163219fddc9afaf5a0550e381326474bb757c86dc32317040cf384e07a2c72ce66c1a0626b6750ca9b6c035bf6f03e7ed67ae2d1134171e9085c0b51b

"#]]);
}

// tests that `cast wallet sign typed-data` outputs the expected signature, given a JSON file
#[casttest]
fn wallet_sign_typed_data_file(cmd: _) {
    cmd.args([
        "wallet",
        "sign",
        "--private-key",
        "0x0000000000000000000000000000000000000000000000000000000000000001",
        "--data",
        "--from-file",
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/sign_typed_data.json")
            .into_os_string()
            .into_string()
            .unwrap()
            .as_str(),
    ]).assert_success().stdout_eq(str![[r#"
0x06c18bdc8163219fddc9afaf5a0550e381326474bb757c86dc32317040cf384e07a2c72ce66c1a0626b6750ca9b6c035bf6f03e7ed67ae2d1134171e9085c0b51b

"#]]);
}

// tests that `cast wallet sign typed-data` passes with type names containing colons
//  <https://github.com/foundry-rs/foundry/issues/10765>
#[casttest]
fn wallet_sign_typed_data_with_colon_succeeds(cmd: _) {
    let typed_data_with_colon = r#"{
        "types": {
            "EIP712Domain": [
                {"name": "name", "type": "string"},
                {"name": "version", "type": "string"},
                {"name": "chainId", "type": "uint256"},
                {"name": "verifyingContract", "type": "address"}
            ],
            "Test:Message": [
                {"name": "content", "type": "string"}
            ]
        },
        "primaryType": "Test:Message",
        "domain": {
            "name": "TestDomain",
            "version": "1",
            "chainId": 1,
            "verifyingContract": "0x0000000000000000000000000000000000000000"
        },
        "message": {
            "content": "Hello"
        }
    }"#;

    cmd.args([
        "wallet",
        "sign",
        "--private-key",
        "0x0000000000000000000000000000000000000000000000000000000000000001",
        "--data",
        typed_data_with_colon,
    ]).assert_success().stdout_eq(str![[r#"
0xf91c67e845a4d468d1f876f457ffa01e65468641fc121453705242d21de39b266c278592b085814ab1e9adc938cc26b1d64bb61f80b437df077777c4283612291b

"#]]);
}

// tests that the same data without colon works correctly
// <https://github.com/foundry-rs/foundry/issues/10765>
#[casttest]
fn wallet_sign_typed_data_without_colon_works(cmd: _) {
    let typed_data_without_colon = r#"{
        "types": {
            "EIP712Domain": [
                {"name": "name", "type": "string"},
                {"name": "version", "type": "string"},
                {"name": "chainId", "type": "uint256"},
                {"name": "verifyingContract", "type": "address"}
            ],
            "TestMessage": [
                {"name": "content", "type": "string"}
            ]
        },
        "primaryType": "TestMessage",
        "domain": {
            "name": "TestDomain",
            "version": "1",
            "chainId": 1,
            "verifyingContract": "0x0000000000000000000000000000000000000000"
        },
        "message": {
            "content": "Hello"
        }
    }"#;

    cmd.args([
        "wallet",
        "sign",
        "--private-key",
        "0x0000000000000000000000000000000000000000000000000000000000000001",
        "--data",
        typed_data_without_colon,
    ])
    .assert_success();
}

// tests that `cast wallet sign-auth message` outputs the expected signature
#[casttest]
fn wallet_sign_auth(cmd: _) {
    cmd.args([
        "wallet",
        "sign-auth",
        "--private-key",
        "0x0000000000000000000000000000000000000000000000000000000000000001",
        "--nonce",
        "100",
        "--chain",
        "1",
        "0x7E5F4552091A69125d5DfCb7b8C2659029395Bdf"]).assert_success().stdout_eq(str![[r#"
0xf85a01947e5f4552091a69125d5dfcb7b8c2659029395bdf6401a0ad489ee0314497c3f06567f3080a46a63908edc1c7cdf2ac2d609ca911212086a065a6ba951c8748dd8634740fe498efb61770097d99ff5fdcb9a863b62ea899f6

"#]]);
}

#[casttest]
fn wallet_sign_auth_zero_chain_requires_confirmation(cmd: _) {
    let delegate = "0x7E5F4552091A69125d5DfCb7b8C2659029395Bdf";
    let private_key = "0x0000000000000000000000000000000000000000000000000000000000000001";

    cmd.args(["wallet", "sign-auth", "--nonce", "100", "--chain", "0", delegate])
        .stdin("n\n")
        .assert_success()
        .stdout_eq(str![""])
        .stderr_eq(str![[r#"
Warning: Chain ID 0 creates an EIP-7702 authorization that is valid on every chain.

Continue anyway? [y/N] Aborted.

"#]]);

    let confirmed = cmd
        .cast_fuse()
        .args([
            "wallet",
            "sign-auth",
            "--private-key",
            private_key,
            "--nonce",
            "100",
            "--chain",
            "0",
            delegate,
        ])
        .stdin("y\n")
        .assert_success()
        .stderr_eq(str![[r#"
Warning: Chain ID 0 creates an EIP-7702 authorization that is valid on every chain.

Continue anyway? [y/N] "#]])
        .get_output()
        .stdout_lossy()
        .trim()
        .to_string();

    let bytes = hex::decode(confirmed.strip_prefix("0x").unwrap()).unwrap();
    let auth = alloy_eips::eip7702::SignedAuthorization::decode(&mut bytes.as_slice()).unwrap();
    assert_eq!(*auth.chain_id(), U256::ZERO);
    assert_eq!(auth.nonce(), 100);

    cmd.cast_fuse()
        .args([
            "wallet",
            "sign-auth",
            "--private-key",
            private_key,
            "--nonce",
            "100",
            "--chain",
            "0",
            "--force",
            delegate,
        ])
        .assert_success()
        .stdout_eq(format!("{confirmed}\n"))
        .stderr_eq(str![""]);
}

#[casttest]
async fn wallet_sign_auth_rpc_zero_chain_requires_confirmation(cmd: _) {
    let (_, handle) = anvil::spawn(NodeConfig::test().with_chain_id(Some(0u64))).await;

    cmd.args([
        "wallet",
        "sign-auth",
        "--rpc-url",
        &handle.http_endpoint(),
        "0x7E5F4552091A69125d5DfCb7b8C2659029395Bdf",
    ])
    .stdin("n\n")
    .assert_success()
    .stdout_eq(str![""])
    .stderr_eq(str![[r#"
Warning: Chain ID 0 creates an EIP-7702 authorization that is valid on every chain.

Continue anyway? [y/N] Aborted.

"#]]);
}

// tests that `cast wallet sign-auth` uses the configured chain over the RPC's, and `--chain` over
// both.
#[casttest]
async fn wallet_sign_auth_configured_chain(prj: _, cmd: _) {
    let (_, handle) = anvil::spawn(NodeConfig::test()).await;
    let endpoint = handle.http_endpoint();
    prj.update_config(|config| config.chain = Some(1.into()));
    let args = [
        "wallet",
        "sign-auth",
        "--private-key",
        "0x0000000000000000000000000000000000000000000000000000000000000001",
        "--nonce",
        "100",
        "--rpc-url",
        &endpoint,
        "0x7E5F4552091A69125d5DfCb7b8C2659029395Bdf",
    ];

    // Same authorization as `wallet_sign_auth` signs with `--chain 1`.
    cmd.args(args).assert_success().stdout_eq(str![[r#"
0xf85a01947e5f4552091a69125d5dfcb7b8c2659029395bdf6401a0ad489ee0314497c3f06567f3080a46a63908edc1c7cdf2ac2d609ca911212086a065a6ba951c8748dd8634740fe498efb61770097d99ff5fdcb9a863b62ea899f6

"#]]);

    let output = cmd
        .cast_fuse()
        .args(args)
        .args(["--chain", "10"])
        .assert_success()
        .get_output()
        .stdout_lossy()
        .trim()
        .to_string();
    let bytes = hex::decode(output.strip_prefix("0x").unwrap()).unwrap();
    let auth = alloy_eips::eip7702::SignedAuthorization::decode(&mut bytes.as_slice()).unwrap();
    assert_eq!(*auth.chain_id(), U256::from(10));
}

// tests that `cast wallet sign-auth --self-broadcast` uses nonce + 1
#[casttest]
async fn wallet_sign_auth_self_broadcast(cmd: _) {
    let (_, handle) =
        anvil::spawn(NodeConfig::test().with_hardfork(Some(EthereumHardfork::Prague.into()))).await;
    let endpoint = handle.http_endpoint();

    let private_key = "0xac0974bec39a17e36ba4a6b4d238ff944bacb478cbed5efcae784d7bf4f2ff80";
    let signer: PrivateKeySigner = private_key.parse().unwrap();
    let signer_address = signer.address();
    let delegate_address = address!("0x70997970C51812dc3A010C7d01b50e0d17dc79C8");

    // Get the current nonce from the RPC
    let provider = ProviderBuilder::new().connect_http(endpoint.parse().unwrap());
    let current_nonce = provider.get_transaction_count(signer_address).await.unwrap();

    // First, get the auth without --self-broadcast (should use current nonce)
    let output_normal = cmd
        .args([
            "wallet",
            "sign-auth",
            "--private-key",
            private_key,
            "--rpc-url",
            &endpoint,
            &delegate_address.to_string(),
        ])
        .assert_success()
        .get_output()
        .stdout_lossy()
        .trim()
        .to_string();

    // Then, get the auth with --self-broadcast (should use current nonce + 1)
    let output_self_broadcast = cmd
        .cast_fuse()
        .args([
            "wallet",
            "sign-auth",
            "--private-key",
            private_key,
            "--rpc-url",
            &endpoint,
            "--self-broadcast",
            &delegate_address.to_string(),
        ])
        .assert_success()
        .get_output()
        .stdout_lossy()
        .trim()
        .to_string();

    // The outputs should be different due to different nonces
    assert_ne!(
        output_normal, output_self_broadcast,
        "self-broadcast should produce different signature due to nonce + 1"
    );

    // Decode the RLP to verify the nonces
    let normal_bytes = hex::decode(output_normal.strip_prefix("0x").unwrap()).unwrap();
    let self_broadcast_bytes =
        hex::decode(output_self_broadcast.strip_prefix("0x").unwrap()).unwrap();

    let normal_auth =
        alloy_eips::eip7702::SignedAuthorization::decode(&mut normal_bytes.as_slice()).unwrap();
    let self_broadcast_auth =
        alloy_eips::eip7702::SignedAuthorization::decode(&mut self_broadcast_bytes.as_slice())
            .unwrap();

    assert_eq!(normal_auth.nonce(), current_nonce, "normal auth should have current nonce");
    assert_eq!(
        self_broadcast_auth.nonce(),
        current_nonce + 1,
        "self-broadcast auth should have current nonce + 1"
    );
}
