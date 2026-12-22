//! CLI tests for post-quantum Tempo keys (T15): ML-DSA-65 and SLH-DSA-SHAKE-128s.

use super::configurable_account::{json_data, last_tx_gas};
use alloy_primitives::{Address, B256, U256, keccak256};
use anvil::NodeConfig;
use foundry_common::tempo::{
    configurable_account::single_owner_account,
    pq::{PqKeyType, PqSigningKey},
};
use foundry_evm::core::tempo::PATH_USD_ADDRESS;
use foundry_test_utils::{TestCommand, util::OutputExt};
use tempo_hardfork::TempoHardfork;

const KEY_TYPES: [PqKeyType; 2] = [PqKeyType::MlDsa65, PqKeyType::SlhDsa128s];

/// Runs `cast wallet new --key-type` with `args` and returns its JSON record.
fn new_key(cmd: &mut TestCommand, key_type: PqKeyType, args: &[&str]) -> serde_json::Value {
    let stdout = cmd
        .cast_fuse()
        .args(["wallet", "new", "--json", "--key-type", &key_type.to_string()])
        .args(args)
        .assert_success()
        .get_output()
        .stdout_lossy();
    let record = json_data(&stdout)[0].clone();
    assert_eq!(record["key_type"], key_type.to_string());
    record
}

fn field(record: &serde_json::Value, name: &str) -> String {
    record[name].as_str().unwrap_or_else(|| panic!("no {name} in {record}")).to_string()
}

/// A generated key's address is the one `wallet address` derives, and its signature of a hash
/// verifies for that address and that hash only.
#[casttest]
fn wallet_post_quantum_key_signs_and_verifies(cmd: _) {
    let digest = keccak256("post-quantum").to_string();
    for key_type in KEY_TYPES {
        let record = new_key(&mut cmd, key_type, &[]);
        let (address, private_key) = (field(&record, "address"), field(&record, "private_key"));
        let key = PqSigningKey::from_hex(key_type, &private_key).unwrap();
        assert_eq!(address, key.address().to_checksum(None));
        assert_eq!(field(&record, "public_key"), key.public_key().to_string());

        let key_type = key_type.to_string();
        cmd.cast_fuse()
            .args(["wallet", "address", "--key-type", &key_type, &private_key])
            .assert_success()
            .stdout_eq(format!("{address}\n"));

        // `--from` may name the key's address.
        let signature = cmd
            .cast_fuse()
            .args(["wallet", "sign", "--no-hash", "--key-type", &key_type, &digest])
            .args(["--private-key", &private_key, "--from", &address])
            .assert_success()
            .get_output()
            .stdout_lossy();
        assert_eq!(
            signature.trim(),
            key.sign_hash(&digest.parse().unwrap()).to_bytes().to_string()
        );

        cmd.cast_fuse()
            .args(["wallet", "verify", "--no-hash", &digest, signature.trim()])
            .args(["--address", &address])
            .assert_success()
            .stdout_eq(format!("Validation succeeded. Address {address} signed this message.\n"));
        for (hash, address) in [
            (digest.clone(), Address::repeat_byte(1).to_checksum(None)),
            (B256::ZERO.to_string(), address),
        ] {
            cmd.cast_fuse()
                .args(["wallet", "verify", "--no-hash", &hash, signature.trim()])
                .args(["--address", &address])
                .assert_failure()
                .stderr_eq(format!(
                    "Error: Validation failed. Address {address} did not sign this message.\n"
                ));
        }
    }
}

/// `wallet new --key-type` prints the key, also when `CAST_PASSWORD` is set for keystores, and
/// cannot write it to one.
#[casttest]
fn wallet_new_post_quantum_key_is_not_a_keystore(cmd: _) {
    cmd.cast_fuse().args(["wallet", "new", "--key-type", "ml-dsa-65"]);
    cmd.env("CAST_PASSWORD", "test");
    cmd.assert_success()
        .stdout_eq(str![[r#"
0x[..]	0x[..]

"#]])
        .stderr_eq(str![[r#"
Successfully created new keypair.
[ADDRESS]
Key type:    ml-dsa-65
[PRIVATE_KEY]

"#]]);

    cmd.cast_fuse()
        .args(["wallet", "new", "my-wallet", "--key-type", "ml-dsa-65"])
        .assert_failure()
        .stderr_eq(str![[r#"
error: the argument '[PATH]' cannot be used with '--key-type <TYPE>'

Usage: cast[..] wallet new <PATH> [ACCOUNT_NAME]

For more information, try '--help'.

"#]]);

    cmd.cast_fuse()
        .args(["wallet", "new", "--key-type", "ml-dsa-65", "--unsafe-password", "secret"])
        .assert_failure()
        .stderr_eq(str![[r#"
Error: --key-type cannot be used with --unsafe-password: the key cannot be saved to a keystore

"#]]);
}

/// `wallet sign --key-type` needs `--no-hash` and a raw key of that type, and never prints it.
#[casttest]
fn wallet_sign_post_quantum_key_errors(cmd: _) {
    let digest = B256::ZERO.to_string();
    let key = B256::repeat_byte(0x65).to_string();
    let errors = [
        (
            vec!["--key-type", "ml-dsa-65", &digest, "--private-key", &key],
            str![[r#"
error: the following required arguments were not provided:
  --no-hash
...
"#]],
        ),
        (
            vec!["--no-hash", "--key-type", "ml-dsa-65", &digest, "--ledger"],
            str![[r#"
error: the argument '--key-type <TYPE>' cannot be used with '--ledger'
...
"#]],
        ),
        (
            vec!["--no-hash", "--key-type", "ml-dsa-65", &digest],
            str![[r#"
Error: --key-type signs with a raw ml-dsa-65 private key; pass it with --private-key or --interactive

"#]],
        ),
        (
            vec!["--no-hash", "--key-type", "slh-dsa-128s", &digest, "--private-key", &key],
            str![[r#"
Error: invalid slh-dsa-128s private key: expected 64 bytes

"#]],
        ),
    ];
    for (args, stderr) in errors {
        cmd.cast_fuse().args(["wallet", "sign"]).args(args).assert_failure().stderr_eq(stderr);
    }
}

/// A configurable account that `wallet new` creates for a post-quantum key sends with
/// `--tempo.owner`. Once it has a second post-quantum owner, both approve elsewhere with
/// `wallet sign --key-type`, and the estimate covers their signatures.
#[casttest]
async fn tempo_t15_post_quantum_owners_send(cmd: _) {
    let (api, handle) =
        anvil::spawn(NodeConfig::test_tempo().with_hardfork(Some(TempoHardfork::T15.into()))).await;
    let rpc = handle.http_endpoint();
    let provider = handle.http_provider();
    let fee_token = PATH_USD_ADDRESS.to_string();
    let target = Address::repeat_byte(0x73).to_string();

    let mut first = None;
    for key_type in KEY_TYPES {
        let record =
            new_key(&mut cmd, key_type, &["--configurable-account", "--rpc-url", rpc.as_str()]);
        let owner = field(&record, "owner").parse::<Address>().unwrap();
        let account = field(&record, "address").parse::<Address>().unwrap();
        assert_eq!(account, single_owner_account(owner).unwrap());
        api.anvil_deal_tip20(account, PATH_USD_ADDRESS, U256::from(1_000_000_000_000u64))
            .await
            .unwrap();

        // The key can stay off the command line.
        cmd.cast_fuse()
            .args(["send", &target, "--from", &account.to_string(), "--rpc-url", &rpc])
            .args(["--tempo.owner", &format!("{key_type}+env://PQ_OWNER_KEY")])
            .args(["--tempo.fee-token", &fee_token]);
        cmd.env("PQ_OWNER_KEY", field(&record, "private_key"));
        cmd.assert_success();
        // The estimate models the owner's approval, with every signature byte nonzero.
        let (gas_limit, gas_used) = last_tx_gas(&provider).await;
        assert!((gas_used..gas_used + 1_000).contains(&gas_limit), "{gas_used} {gas_limit}");

        first.get_or_insert((account, field(&record, "private_key")));
    }

    let (account, first_key) = first.unwrap();
    let (account, first_owner) = (account.to_string(), format!("ml-dsa-65://{first_key}"));
    let second = new_key(&mut cmd, PqKeyType::SlhDsa128s, &["--eoa"]);
    cmd.cast_fuse()
        .args(["wallet", "owners", "add", &account, &field(&second, "address")])
        .args(["--threshold", "2", "--tempo.owner", &first_owner, "--rpc-url", &rpc])
        .args(["--tempo.fee-token", &fee_token])
        .assert_success();

    let stdout = cmd
        .cast_fuse()
        .args(["mktx", &target, "--from", &account, "--raw-unsigned", "--tempo.digest"])
        .args(["--rpc-url", &rpc, "--tempo.fee-token", &fee_token])
        .assert_success()
        .get_output()
        .stdout_lossy();
    let [unsigned, digest] = stdout.trim().split('\t').collect::<Vec<_>>()[..] else {
        panic!("expected the unsigned transaction and the digest, got {stdout}");
    };
    let mut approve = |key_type: &str, key: &str| {
        cmd.cast_fuse()
            .args(["wallet", "sign", "--no-hash", "--key-type", key_type, digest])
            .args(["--private-key", key])
            .assert_success()
            .get_output()
            .stdout_lossy()
            .trim()
            .to_string()
    };
    let approvals =
        [approve("ml-dsa-65", &first_key), approve("slh-dsa-128s", &field(&second, "private_key"))];
    let raw = cmd
        .cast_fuse()
        .args(["wallet", "assemble", unsigned, &approvals[0], &approvals[1]])
        .args(["--from", &account, "--rpc-url", &rpc])
        .assert_success()
        .get_output()
        .stdout_lossy();
    cmd.cast_fuse().args(["publish", raw.trim(), "--rpc-url", &rpc]).assert_success();
    let (gas_limit, gas_used) = last_tx_gas(&provider).await;
    assert!(gas_used < gas_limit, "{gas_used} >= {gas_limit}");
}

/// `keychain authorize` accepts post-quantum access keys from T15.
#[casttest]
async fn tempo_keychain_authorizes_post_quantum_keys(cmd: _) {
    let private_key = "0x59c6995e998f97a5a0044966f0945389dc9e86dae88c7a8412f4603b6b78690d";
    let root = "0x70997970C51812dc3A010C7d01b50e0d17dc79C8";
    let key = Address::repeat_byte(0x65).to_string();

    let (_t14_api, t14) =
        anvil::spawn(NodeConfig::test_tempo().with_hardfork(Some(TempoHardfork::T14.into()))).await;
    cmd.cast_fuse()
        .args(["keychain", "authorize", &key, "ml-dsa-65", "--private-key", private_key])
        .args(["--rpc-url", &t14.http_endpoint()])
        .assert_failure()
        .stderr_eq(str![[r#"
Error: a post-quantum access key requires the Tempo T15 hardfork

"#]]);

    let (_t15_api, t15) =
        anvil::spawn(NodeConfig::test_tempo().with_hardfork(Some(TempoHardfork::T15.into()))).await;
    let rpc = t15.http_endpoint();
    for (index, (key_type, name)) in
        [("ml-dsa-65", "mldsa65"), ("slh-dsa-128s", "slhdsa128")].into_iter().enumerate()
    {
        let key = Address::repeat_byte(0x65 + index as u8).to_string();
        cmd.cast_fuse()
            .args(["keychain", "authorize", &key, key_type, "--private-key", private_key])
            .args(["--rpc-url", &rpc])
            .assert_success();
        let stdout = cmd
            .cast_fuse()
            .args(["keychain", "check", root, &key, "--rpc-url", &rpc, "--json"])
            .assert_success()
            .get_output()
            .stdout_lossy();
        let data = json_data(&stdout);
        assert_eq!(data["provisioned"], true, "{data}");
        assert_eq!(data["signatureType"], name, "{data}");
    }
}
