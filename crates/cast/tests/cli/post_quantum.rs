//! CLI tests for post-quantum Tempo keys (T15): ML-DSA-65 and SLH-DSA-SHAKE-128s.

use super::configurable_account::{json_data, last_tx_gas};
use alloy_eips::Decodable2718;
use alloy_network::ReceiptResponse;
use alloy_primitives::{Address, B256, U256, hex, keccak256};
use alloy_provider::Provider;
use alloy_signer_local::PrivateKeySigner;
use anvil::NodeConfig;
use foundry_common::tempo::{
    configurable_account::single_owner_account,
    pq::{PqKeyType, PqSigningKey},
};
use foundry_evm::core::tempo::PATH_USD_ADDRESS;
use foundry_test_utils::{TestCommand, rpc::spawn_rpc_proxy_method_error, util::OutputExt};
use tempo_hardfork::TempoHardfork;
use tempo_primitives::{TempoTxEnvelope, transaction::TempoSignature};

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

/// Before T15 a post-quantum owner cannot sign, so commands that can leave an account to one warn.
/// From T15 they do not.
#[casttest]
async fn tempo_post_quantum_owner_warnings_end_at_t15(cmd: _) {
    let (_t14_api, t14) =
        anvil::spawn(NodeConfig::test_tempo().with_hardfork(Some(TempoHardfork::T14.into()))).await;
    let (_t15_api, t15) =
        anvil::spawn(NodeConfig::test_tempo().with_hardfork(Some(TempoHardfork::T15.into()))).await;
    let fee_token = PATH_USD_ADDRESS.to_string();
    let owner = PqSigningKey::from_ml_dsa_65_seed(&B256::repeat_byte(0x65));
    let owner_address = owner.address().to_string();
    let owner_arg = format!("ml-dsa-65://{}", owner.private_key());
    let wallets = t14.dev_wallets().collect::<Vec<_>>();
    let keys = [&wallets[3], &wallets[4]].map(|wallet| hex::encode_prefixed(wallet.to_bytes()));
    let accounts = [&wallets[3], &wallets[4]].map(|wallet| wallet.address().to_string());
    let target = Address::repeat_byte(0x73).to_string();

    for (rpc, active) in [(t14.http_endpoint(), false), (t15.http_endpoint(), true)] {
        let options = ["--rpc-url", &rpc, "--tempo.fee-token", &fee_token];
        let warning =
            |text: String| if active { String::new() } else { format!("Warning: {text}\n") };
        let owner_warning = |account: &str| {
            warning(format!(
                "Tempo T15 is not active on this chain, and post-quantum owners cannot sign before \
                 it. If {account} needs one to reach its threshold, neither its old nor its new \
                 owners can send from it until T15 is active."
            ))
        };

        let sent = "Paying gas in PathUSD ([..])\n...\n";

        // The new account belongs to the post-quantum key alone.
        cmd.cast_fuse()
            .args(["wallet", "new", "--key-type", "ml-dsa-65", "--rpc-url", &rpc])
            .assert_success()
            .stderr_eq(format!(
                "{}Successfully created new Tempo configurable account.\n[ADDRESS]\nOwner \
                 key:   [..]\nKey type:    ml-dsa-65\n[PRIVATE_KEY]\n",
                warning(
                    "Tempo T15 is not active on the RPC chain, and a post-quantum key cannot sign \
                     before it: funds sent to the new address cannot move until T15 is active."
                        .to_string()
                )
            ));

        // An upgrade hands the account to its new owner.
        let [key, rotated_key] = &keys;
        let [account, rotated] = &accounts;
        cmd.cast_fuse()
            .args(["wallet", "upgrade", "--force", "--owner", &owner_address])
            .args(["--private-key", key])
            .args(options)
            .assert_success()
            .stderr_eq(format!(
                "Upgrading {account} to a configurable account:\n  Threshold: 1\n  Owner:     \
                 {owner_address} (weight 1)\nWarning: The upgrade is irreversible: [..]\n{}{sent}",
                owner_warning(account)
            ));

        // Adding the owner next to the old one, which still reaches the threshold, is safe.
        cmd.cast_fuse()
            .args(["wallet", "upgrade", "--force", "--private-key", rotated_key])
            .args(options)
            .assert_success()
            .stderr_eq(format!(
                "Upgrading {rotated} to a configurable account:\n  Threshold: 1\n  Owner:     \
                 {rotated} (weight 1)\nWarning: The upgrade is irreversible: [..]\n{sent}"
            ));
        let mut change = |args: &[&str], stdin: &str| {
            cmd.cast_fuse()
                .args(["wallet", "owners"])
                .args(args)
                .args(["--private-key", rotated_key])
                .args(options)
                .stdin(stdin)
                .assert()
        };
        let question = format!("{}\nContinue anyway? [y/N] ", owner_warning(rotated));
        if !active {
            // The given key of the new owner does not help, as it cannot sign yet.
            change(
                &["add", rotated, &owner_address, "--threshold", "2", "--tempo.owner", &owner_arg],
                "n\n",
            )
            .success()
            .stderr_eq(format!("{question}Aborted.\n"));
        }
        change(&["add", rotated, &owner_address], "").success().stderr_eq(sent);

        // Removing the old one is not, so it asks first. Declining keeps the old owner, or the last
        // attempt would fail.
        let remove = ["remove", rotated, rotated];
        if active {
            change(&remove, "").success().stderr_eq(sent);
        } else {
            change(&["remove", rotated, rotated, "--quiet"], "").failure().stderr_eq(format!(
                "Error: the owner change may lock {rotated} until T15 and requires confirmation; \
                 pass `--force` with `--quiet`\n"
            ));
            change(&remove, "n\n").success().stderr_eq(format!("{question}Aborted.\n"));
            change(&remove, "y\n").success().stderr_eq(format!("{question}{sent}"));
        }

        // The owner of both accounts can send only from T15.
        for account in [account, rotated] {
            let send = cmd
                .cast_fuse()
                .args(["send", &target, "--from", account, "--tempo.owner", &owner_arg])
                .args(options)
                .assert();
            if active {
                send.success();
            } else {
                send.failure().stderr_eq(str![[r#"
Sending as Tempo configurable account [..]
Error: Failed to estimate gas: server returned an error response: error code -32603: tempo transaction error: signature type is not active at this hardfork

"#]]);
            }
        }
    }
}

/// When the RPC does not tell whether T15 is active, `wallet upgrade` still warns.
#[casttest]
async fn tempo_post_quantum_owner_warning_without_fork_schedule(cmd: _) {
    let (_api, handle) =
        anvil::spawn(NodeConfig::test_tempo().with_hardfork(Some(TempoHardfork::T15.into()))).await;
    let rpc = spawn_rpc_proxy_method_error(
        handle.http_endpoint(),
        "tempo_forkSchedule",
        -32000,
        "schedule unavailable",
    )
    .await;
    let key = hex::encode_prefixed(handle.dev_wallets().nth(3).unwrap().to_bytes());
    cmd.args(["wallet", "upgrade", "--private-key", &key, "--rpc-url", &rpc])
        .args(["--owner", &Address::repeat_byte(0x65).to_string()])
        .stdin("n\n")
        .assert_success()
        .stderr_eq(str![[r#"
Upgrading 0x90F79bf6EB2c4f870365E785982E1f101E93b906 to a configurable account:
  Threshold: 1
  Owner:     0x6565656565656565656565656565656565656565 (weight 1)
Warning: The upgrade is irreversible: [..]
Warning: The RPC does not tell whether Tempo T15 is active, and post-quantum owners cannot sign before it. If 0x90F79bf6EB2c4f870365E785982E1f101E93b906 needs one to reach its threshold, neither its old nor its new owners can send from it until T15 is active.

Continue anyway? [y/N] Aborted.

"#]]);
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

/// Runs `cast` with `args` and the post-quantum key `key` in the environment, and returns stdout.
fn with_key(cmd: &mut TestCommand, key: &PqSigningKey, args: &[&str]) -> String {
    cmd.cast_fuse()
        .args(args)
        .args(["--tempo.pq-key", &format!("{}+env://PQ_KEY", key.key_type())]);
    cmd.env("PQ_KEY", key.private_key().to_string());
    cmd.assert_success().get_output().stdout_lossy()
}

fn decode_signature(raw: &str) -> (TempoSignature, B256) {
    let raw = hex::decode(raw.trim()).unwrap();
    let TempoTxEnvelope::AA(signed) = TempoTxEnvelope::decode_2718_exact(&raw).unwrap() else {
        panic!("expected a Tempo transaction");
    };
    (signed.signature().clone(), signed.signature_hash())
}

/// `--tempo.pq-key` sends from the key's own address, or as an access key of `--from`, and the
/// estimate models its signature in both cases.
async fn check_post_quantum_key_sends(cmd: &mut TestCommand, key_type: PqKeyType) {
    let (api, handle) =
        anvil::spawn(NodeConfig::test_tempo().with_hardfork(Some(TempoHardfork::T15.into()))).await;
    let rpc = handle.http_endpoint();
    let provider = handle.http_provider();
    let root = handle.dev_wallets().next().unwrap();
    let root_address = root.address().to_string();
    let fee_token = PATH_USD_ADDRESS.to_string();
    let options = ["--rpc-url", &rpc, "--tempo.fee-token", &fee_token];

    let key = PqSigningKey::random(key_type);
    let address = key.address();
    api.anvil_deal_tip20(address, PATH_USD_ADDRESS, U256::from(1_000_000_000_000u64))
        .await
        .unwrap();
    cmd.cast_fuse()
        .args(["keychain", "authorize", &address.to_string(), &key_type.to_string()])
        .args(["--private-key", &hex::encode_prefixed(root.to_bytes())])
        .args(options)
        .assert_success();

    let own_address = address.to_string();
    let senders = [
        (address, vec![]),
        (address, vec!["--from", own_address.as_str()]),
        (root.address(), vec!["--from", root_address.as_str()]),
    ];
    for (index, (sender, from)) in senders.into_iter().enumerate() {
        // Each send approves a new amount, so that no send costs less than its estimate.
        let amount = (index + 1).to_string();
        let spender = Address::repeat_byte(0x44).to_string();
        let call = [fee_token.as_str(), "approve(address,uint256)", &spender, &amount];
        let args = [&call[..], &options, &from].concat();
        let run =
            |cmd: &mut TestCommand, command| with_key(cmd, &key, &[&[command], &args[..]].concat());

        let (signature, hash) = decode_signature(&run(cmd, "mktx"));
        assert_eq!(signature.recover_signer(&hash).unwrap(), sender);
        let keychain = signature.as_keychain();
        assert_eq!(keychain.is_some(), sender != address);
        if let Some(keychain) = keychain {
            assert!(!keychain.is_legacy());
            assert_eq!(keychain.key_id(&hash).unwrap(), address);
        }

        let estimate = run(cmd, "estimate").trim().parse::<u64>().unwrap();
        run(cmd, "send");
        let (gas_limit, gas_used) = last_tx_gas(&provider).await;
        assert_eq!(gas_limit, estimate);
        assert!((gas_used..gas_used + 1_000).contains(&gas_limit), "{gas_used} {gas_limit}");
        let allowance = cmd
            .cast_fuse()
            .args(["call", &fee_token, "allowance(address,address)(uint256)"])
            .args([&sender.to_string(), &spender, "--rpc-url", &rpc])
            .assert_success()
            .get_output()
            .stdout_lossy();
        assert_eq!(allowance.trim(), amount);
    }

    // `cast call` and `cast access-list` run from the key's address, which holds tokens.
    for command in ["call", "access-list"] {
        let transfer = [command, &fee_token, "transfer(address,uint256)", &root_address, "1"];
        with_key(cmd, &key, &[&transfer[..], &["--rpc-url", &rpc]].concat());
    }

    // The key batches calls and manages its own access keys.
    let batch = ["batch-send", "--call", &format!("{root_address}::0x")];
    with_key(cmd, &key, &[&batch[..], &options].concat());
    let batch = ["batch-mktx", "--call", &format!("{root_address}::0x")];
    let raw = with_key(cmd, &key, &[&batch[..], &options].concat());
    let (signature, hash) = decode_signature(&raw);
    assert_eq!(signature.recover_signer(&hash).unwrap(), address);

    let access_key = PrivateKeySigner::random().address().to_string();
    let authorize = ["keychain", "authorize", &access_key];
    with_key(cmd, &key, &[&authorize[..], &options].concat());
    let stdout = cmd
        .cast_fuse()
        .args(["keychain", "check", &address.to_string(), &access_key])
        .args(["--rpc-url", &rpc, "--json"])
        .assert_success()
        .get_output()
        .stdout_lossy();
    assert_eq!(json_data(&stdout)["provisioned"], true, "{stdout}");

    // It also deploys, which an access key cannot. `--create` is a subcommand, so the options go
    // before it.
    let uri = format!("{key_type}://{}", key.private_key());
    cmd.cast_fuse()
        .arg("send")
        .args(options)
        .args(["--tempo.pq-key", &uri, "--create", "0x00"])
        .assert_success();
    last_tx_gas(&provider).await;

    // A sponsor pays the fee of the key's transaction.
    let sponsor = format!("private-key://{}", hex::encode_prefixed(root.to_bytes()));
    let sponsored = ["send", &root_address, "--tempo.sponsor", &root_address];
    let sponsored = [&sponsored[..], &["--tempo.sponsor-signer", &sponsor]].concat();
    with_key(cmd, &key, &[&sponsored[..], &options].concat());
    let block = provider.get_block_number().await.unwrap();
    let receipts = provider.get_block_receipts(block.into()).await.unwrap().unwrap();
    let receipt = receipts.last().unwrap();
    assert!(receipt.status());
    assert_eq!(receipt.from(), address);
    let fee_payer = receipt.other.get_deserialized::<Address>("feePayer").unwrap().unwrap();
    assert_eq!(fee_payer, root.address());
}

#[casttest]
async fn tempo_t15_ml_dsa_65_key_sends(cmd: _) {
    check_post_quantum_key_sends(&mut cmd, PqKeyType::MlDsa65).await;
}

#[casttest]
async fn tempo_t15_slh_dsa_128s_key_sends(cmd: _) {
    check_post_quantum_key_sends(&mut cmd, PqKeyType::SlhDsa128s).await;
}

/// `--tempo.pq-key` fails instead of ignoring another signer, and never prints the key.
#[casttest]
async fn tempo_post_quantum_key_rejections(cmd: _) {
    let spawn = async |hardfork: TempoHardfork| {
        anvil::spawn(NodeConfig::test_tempo().with_hardfork(Some(hardfork.into()))).await
    };
    let (_api, t14) = spawn(TempoHardfork::T14).await;
    let (_api, t15) = spawn(TempoHardfork::T15).await;
    let (t14, t15) = (t14.http_endpoint(), t15.http_endpoint());
    let secret = B256::repeat_byte(0x65);
    let address = PqSigningKey::from_ml_dsa_65_seed(&secret).address();
    let key = format!("ml-dsa-65://{secret}");
    let private_key = format!("private-key://{secret}");
    let session = B256::repeat_byte(0x11).to_string();
    let secret = secret.to_string();
    let other = "0x70997970C51812dc3A010C7d01b50e0d17dc79C8";
    let to = "0x4444444444444444444444444444444444444444";
    let as_access_key = format!("Sending as {other} with post-quantum access key {address}\n");
    let access_key_create = format!(
        "{as_access_key}Error: {address} cannot deploy as an access key of {other}: Tempo access keys cannot sign \
         CREATE\n"
    );

    let access_key_keychain = format!(
        "{as_access_key}Error: an access key cannot manage the keys of the account it signs for\n"
    );

    for (rpc, key, args, error) in [
        (&t14, &key, vec!["send", to], "Error: --tempo.pq-key requires the Tempo T15 hardfork\n"),
        (
            &t15,
            &private_key,
            vec!["send", to],
            "Error: unsupported --tempo.pq-key; expected ml-dsa-65://KEY, slh-dsa-128s://KEY, \
             ml-dsa-65+env://VAR, or slh-dsa-128s+env://VAR\n",
        ),
        (
            &t15,
            &key,
            vec!["send", to, "--private-key", &secret],
            "Error: --tempo.pq-key cannot be combined with explicit wallet signer options\n",
        ),
        (
            &t15,
            &key,
            vec!["send", to, "--tempo.session", &session],
            "error: the argument '--tempo.session <SESSION_ID>' cannot be used with \
             '--tempo.pq-key <SIGNER>'\n...\n",
        ),
        (
            &t15,
            &key,
            vec!["send", to, "--tempo.owner", "env://OWNER"],
            "error: the argument '--tempo.owner <SIGNER>' cannot be used with \
             '--tempo.pq-key <SIGNER>'\n...\n",
        ),
        (
            &t15,
            &key,
            vec!["send", to, "--unlocked", "--from", other],
            "Error: --tempo.pq-key cannot be combined with --unlocked, --browser or an access key\n",
        ),
        (
            &t15,
            &key,
            vec!["send", to, "--curl"],
            "Error: --tempo.pq-key cannot be combined with --curl\n",
        ),
        (&t15, &key, vec!["send", "--from", other, "--create", "0x00"], &access_key_create),
        (&t15, &key, vec!["mktx", "--from", other, "--create", "0x00"], &access_key_create),
        (
            &t15,
            &key,
            vec!["mktx", to, "--raw-unsigned", "--from", other],
            "Error: --tempo.pq-key cannot be combined with --raw-unsigned, --ethsign, --signature \
             or a Tempo access key\n",
        ),
        (
            &t15,
            &key,
            vec!["estimate", to, "--browser"],
            "Error: --tempo.pq-key cannot be combined with --browser\n",
        ),
        (&t15, &key, vec!["keychain", "authorize", to, "--from", other], &access_key_keychain),
        (
            &t15,
            &key,
            vec!["wallet", "owners", "threshold", other, "1"],
            "Error: --tempo.pq-key is not supported by cast wallet owners; pass owner keys with \
             --tempo.owner\n",
        ),
        (
            &t15,
            &key,
            vec!["wallet", "session", "--root", other, "--expires", "10m", "--for", "true"],
            "Error: --tempo.pq-key is not supported by cast wallet session\n",
        ),
    ] {
        let mut args = args;
        // `--create` is a subcommand, so options go before it.
        let position = args.iter().position(|arg| *arg == "--create").unwrap_or(args.len());
        args.splice(position..position, ["--rpc-url", rpc.as_str(), "--tempo.pq-key", key]);
        let assert = cmd.cast_fuse().args(args).assert_failure().stderr_eq(error);
        assert!(!assert.get_output().stderr_lossy().contains(&secret[2..]));
    }

    // A session in the environment does not replace the key either.
    cmd.cast_fuse().args(["estimate", to, "--rpc-url", &t15, "--tempo.pq-key", &key]);
    cmd.env("TEMPO_SESSION_ID", &session);
    cmd.assert_failure().stderr_eq(str![[r#"
Error: --tempo.pq-key cannot be combined with --tempo.session/TEMPO_SESSION_ID

"#]]);
}
