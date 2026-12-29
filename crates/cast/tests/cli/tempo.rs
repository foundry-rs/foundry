//! CLI tests for shared Tempo transaction options.

use alloy_consensus::Transaction;
use alloy_eips::eip2718::{Decodable2718, Encodable2718};
use alloy_network::{AnyNetwork, ReceiptResponse, TransactionBuilder};
use alloy_primitives::{Address, B256, U256, address, b256, hex, keccak256};
use alloy_provider::Provider;
use alloy_rpc_types::TransactionRequest;
use alloy_serde::WithOtherFields;
use alloy_signer::Signer;
use alloy_signer_local::PrivateKeySigner;
use alloy_sol_types::{SolCall, SolEvent, SolValue};
use anvil::{NodeConfig, eth::pool::transactions::TransactionOrder};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use foundry_cli::utils::parse_json;
use foundry_common::{
    provider::ProviderBuilder,
    tempo::{NATIVE_BALANCE_PLACEHOLDER, OUSD_ADDRESS},
};
use foundry_evm::core::tempo::{ALPHA_USD_ADDRESS, PATH_USD_ADDRESS};
use foundry_test_utils::{
    rpc::{next_tempo_testnet_rpc_endpoint, spawn_rpc_proxy_recording_method},
    util::OutputExt,
};
use std::time::{SystemTime, UNIX_EPOCH};
use tempo_contracts::{
    precompiles::{
        CONFIGURABLE_ACCOUNT_ADDRESS, CURRENT_COMMITTEE_ADDRESS, IConfigurableAccount,
        ICurrentCommittee, IReceivePolicyGuard, IRolesAuth, ITIP20, ITIP20Factory, ITIP403Registry,
        IZoneFactory, NONCE_PRECOMPILE_ADDRESS, STABLECOIN_DEX_ADDRESS, TIP_FEE_MANAGER_ADDRESS,
        TIP20_CHANNEL_RESERVE_ADDRESS, TIP20_FACTORY_ADDRESS, TIP403_REGISTRY_ADDRESS,
        ZONE_FACTORY_ADDRESS, ZONE_PORTAL_IMPL_ADDRESS,
    },
    zones::ZonePortal,
};
use tempo_hardfork::{TempoHardfork, constants::gas::TEMPO_T7_BASE_FEE_CAP};
use tempo_primitives::{
    TempoSignature, TempoTransaction, TempoTxEnvelope,
    transaction::{
        Call, ConfigurableAccountConfig, ConfigurableAccountOwner, ConfigurableAccountSignature,
        PrimitiveSignature, configurable_account_digest,
    },
};

fn json_success_data(output: &str) -> serde_json::Value {
    let envelope: serde_json::Value = parse_json(output.trim()).expect("command emits JSON");
    assert_eq!(envelope["success"], true, "unexpected JSON envelope: {envelope}");
    envelope["data"].clone()
}

#[casttest]
fn tempo_state_changing_help_includes_expires(cmd: _) {
    let cases: &[(&str, &[&str])] = &[
        ("batch-mktx", &["batch-mktx", "--help"]),
        ("batch-send", &["batch-send", "--help"]),
        ("keychain authorize", &["keychain", "authorize", "--help"]),
        ("tip20 create", &["tip20", "create", "--help"]),
        ("tip20 logo-set", &["tip20", "logo-set", "--help"]),
        ("tip20 mine", &["tip20", "mine", "--help"]),
        ("tip20 grant-role", &["tip20", "grant-role", "--help"]),
        ("tip20 revoke-role", &["tip20", "revoke-role", "--help"]),
        ("storage-credits set-mode", &["storage-credits", "set-mode", "--help"]),
        ("storage-credits set-budget", &["storage-credits", "set-budget", "--help"]),
        ("vaddr create", &["vaddr", "create", "--help"]),
    ];

    for (name, args) in cases {
        let output = cmd.cast_fuse().args(*args).assert_success().get_output().stdout_lossy();
        assert!(
            output.contains("--tempo.expires <SECONDS>"),
            "expected {name} help to expose --tempo.expires, got:\n{output}",
        );
    }
}

#[casttest]
async fn receive_policy_receipt_json_and_claim_flow(cmd: _) {
    let (_, handle) =
        anvil::spawn(NodeConfig::test_tempo().with_hardfork(Some(TempoHardfork::T6.into()))).await;
    let rpc = handle.http_endpoint();
    let provider = handle.http_provider();
    let accounts: Vec<Address> = handle.dev_accounts().collect();
    let sender = accounts[0];
    let receiver = accounts[1];
    let recovery = accounts[2];
    let claim_target = accounts[3];
    let recovery_wallet = handle.dev_wallets().nth(2).unwrap();
    assert_eq!(recovery_wallet.address(), recovery);
    let recovery_pk = hex::encode_prefixed(recovery_wallet.credential().to_bytes());
    let amount = U256::from(77_000u64);
    let path_usd = PATH_USD_ADDRESS.to_string();
    let sender_arg = sender.to_string();
    let receiver_arg = receiver.to_string();
    let recovery_arg = recovery.to_string();
    let claim_target_arg = claim_target.to_string();

    let warning_preview = cmd
        .cast_fuse()
        .args(["--json", "receive-policy", "set", "0", "1", "--preview", "--rpc-url", &rpc])
        .assert_success()
        .get_output()
        .stdout_lossy();
    let warning_preview = json_success_data(&warning_preview);
    let warning = warning_preview["warning"].as_str().expect("warning should be present");
    assert!(warning.contains("originator recovery is enabled"), "{warning}");
    assert!(warning.contains("system/precompile sender"), "{warning}");

    let safe_preview = cmd
        .cast_fuse()
        .args([
            "--json",
            "receive-policy",
            "set",
            "0",
            "1",
            "--recovery-authority",
            &recovery_arg,
            "--preview",
            "--rpc-url",
            &rpc,
        ])
        .assert_success()
        .get_output()
        .stdout_lossy();
    let safe_preview = json_success_data(&safe_preview);
    assert_eq!(safe_preview["action"], "set_receive_policy");
    assert_eq!(safe_preview["recovery_mode"], "authority");
    assert!(safe_preview["calldata"].as_str().is_some_and(|s| s.starts_with("0x")));
    assert!(safe_preview["warning"].is_null());

    let registry = ITIP403Registry::new(TIP403_REGISTRY_ADDRESS, &provider);
    let set_policy_tx = TransactionRequest::default()
        .from(receiver)
        .to(TIP403_REGISTRY_ADDRESS)
        .with_input(registry.setReceivePolicy(0, 1, recovery).calldata().clone())
        .with_gas_limit(10_000_000);
    let set_policy = provider
        .send_transaction(WithOtherFields::new(set_policy_tx))
        .await
        .unwrap()
        .get_receipt()
        .await
        .unwrap();
    assert!(set_policy.status(), "setReceivePolicy should succeed");

    let validate = cmd
        .cast_fuse()
        .args([
            "--json",
            "receive-policy",
            "validate",
            &path_usd,
            &sender_arg,
            &receiver_arg,
            "--rpc-url",
            &rpc,
        ])
        .assert_success()
        .get_output()
        .stdout_lossy();
    let validate = json_success_data(&validate);
    assert_eq!(validate["authorized"], false);
    assert_eq!(validate["blocked_reason"], "receive_policy");
    assert_eq!(validate["delivery_state"], "held");

    let token = ITIP20::new(PATH_USD_ADDRESS, &provider);
    let claim_target_before = token.balanceOf(claim_target).call().await.unwrap();
    let transfer_tx = TransactionRequest::default()
        .from(sender)
        .to(PATH_USD_ADDRESS)
        .with_input(token.transfer(receiver, amount).calldata().clone())
        .with_gas_limit(10_000_000);
    let transfer = provider
        .send_transaction(WithOtherFields::new(transfer_tx))
        .await
        .unwrap()
        .get_receipt()
        .await
        .unwrap();
    assert!(transfer.status(), "blocked transfer should still succeed");

    let blocked = transfer
        .inner
        .logs()
        .iter()
        .find_map(|log| IReceivePolicyGuard::TransferBlocked::decode_log(&log.inner).ok())
        .expect("transfer should emit TransferBlocked");
    assert_eq!(blocked.token, PATH_USD_ADDRESS);
    assert_eq!(blocked.receiver, receiver);
    assert_eq!(blocked.amount, amount);
    let decoded = IReceivePolicyGuard::ClaimReceiptV1::abi_decode(&blocked.receipt).unwrap();
    assert_eq!(decoded.version, 1);
    assert_eq!(decoded.recoveryAuthority, recovery);
    assert_eq!(decoded.originator, sender);
    assert_eq!(decoded.recipient, receiver);
    assert_eq!(decoded.blockedReason, ITIP403Registry::BlockedReason::RECEIVE_POLICY as u8);
    assert_eq!(decoded.memo, B256::ZERO);

    let receipt_arg = blocked.receipt.to_string();
    let decoded_output = cmd
        .cast_fuse()
        .args(["--json", "receive-policy", "receipt", "decode", &receipt_arg])
        .assert_success()
        .get_output()
        .stdout_lossy();
    let decoded_output = json_success_data(&decoded_output);
    assert_eq!(decoded_output["receipt"], receipt_arg);
    assert_eq!(decoded_output["token"], path_usd);
    assert_eq!(decoded_output["recovery_mode"], "authority");
    assert_eq!(decoded_output["originator"], sender_arg);
    assert_eq!(decoded_output["recipient"], receiver_arg);
    assert_eq!(decoded_output["blocked_reason"], "receive_policy");
    assert_eq!(decoded_output["kind"], "transfer");
    assert_eq!(decoded_output["delivery_state"], "unknown");
    assert_eq!(decoded_output["claim_target"], receiver_arg);

    let human_decode = cmd
        .cast_fuse()
        .args(["receive-policy", "receipt", "decode", &receipt_arg])
        .assert_success()
        .get_output()
        .stdout_lossy();
    assert!(human_decode.contains("cast receive-policy claim"), "{human_decode}");
    assert!(human_decode.contains(&receipt_arg), "{human_decode}");

    let balance_output = cmd
        .cast_fuse()
        .args(["--json", "receive-policy", "receipt", "balance", &receipt_arg, "--rpc-url", &rpc])
        .assert_success()
        .get_output()
        .stdout_lossy();
    let balance_output = json_success_data(&balance_output);
    assert_eq!(balance_output["held_balance"], amount.to_string());
    assert_eq!(balance_output["delivery_state"], "held");

    cmd.cast_fuse()
        .args([
            "receive-policy",
            "claim",
            &claim_target_arg,
            &receipt_arg,
            "--private-key",
            &recovery_pk,
            "--rpc-url",
            &rpc,
        ])
        .assert_success();

    assert_eq!(token.balanceOf(claim_target).call().await.unwrap(), claim_target_before + amount);

    let claimed_balance_output = cmd
        .cast_fuse()
        .args(["--json", "receive-policy", "receipt", "balance", &receipt_arg, "--rpc-url", &rpc])
        .assert_success()
        .get_output()
        .stdout_lossy();
    let claimed_balance_output = json_success_data(&claimed_balance_output);
    assert_eq!(claimed_balance_output["held_balance"], "0");
    assert_eq!(claimed_balance_output["delivery_state"], "not_held");
}

// The ReceivePolicyGuard precompile is only active from T6, so claim/burn must fail early on a
// pre-T6 RPC instead of submitting a transaction that would silently succeed as a no-op.
#[casttest]
async fn receive_policy_claim_and_burn_require_t6(cmd: _) {
    let (_, handle) =
        anvil::spawn(NodeConfig::test_tempo().with_hardfork(Some(TempoHardfork::T5.into()))).await;
    let rpc = handle.http_endpoint();
    let wallet = handle.dev_wallets().next().unwrap();
    let pk = hex::encode_prefixed(wallet.credential().to_bytes());

    let receipt = IReceivePolicyGuard::ClaimReceiptV1::new(
        PATH_USD_ADDRESS,
        Address::ZERO,
        wallet.address(),
        Address::with_last_byte(0xbe),
        1_780_000_000,
        1,
        ITIP403Registry::BlockedReason::RECEIVE_POLICY as u8,
        IReceivePolicyGuard::InboundKind::TRANSFER,
        B256::ZERO,
    )
    .abi_encode();
    let receipt_arg = hex::encode_prefixed(&receipt);

    let claim_err = cmd
        .cast_fuse()
        .args([
            "receive-policy",
            "claim",
            &wallet.address().to_string(),
            &receipt_arg,
            "--private-key",
            &pk,
            "--rpc-url",
            &rpc,
        ])
        .assert_failure()
        .get_output()
        .stderr_lossy();
    assert!(
        claim_err
            .contains("cast receive-policy claim requires a Tempo T6-capable ReceivePolicy RPC"),
        "{claim_err}"
    );

    let burn_err = cmd
        .cast_fuse()
        .args([
            "receive-policy",
            "receipt",
            "burn",
            &receipt_arg,
            "--private-key",
            &pk,
            "--rpc-url",
            &rpc,
        ])
        .assert_failure()
        .get_output()
        .stderr_lossy();
    assert!(
        burn_err.contains(
            "cast receive-policy receipt burn requires a Tempo T6-capable ReceivePolicy RPC"
        ),
        "{burn_err}"
    );
}

// Exercises the full TIP-403 policy lifecycle: create, inspect, check, and modify membership.
#[casttest]
async fn tip403_policy_lifecycle(cmd: _) {
    let (_, handle) =
        anvil::spawn(NodeConfig::test_tempo().with_hardfork(Some(TempoHardfork::T6.into()))).await;
    let rpc = handle.http_endpoint();
    let wallet = handle.dev_wallets().next().unwrap();
    let pk = hex::encode_prefixed(wallet.credential().to_bytes());
    let admin = wallet.address();
    let member = handle.dev_wallets().nth(1).unwrap().address();

    // IDs 0 and 1 are reserved, so the first user policy on a fresh node is ID 2.
    let create_err = cmd
        .cast_fuse()
        .args([
            "tip403",
            "create",
            "whitelist",
            "--admin",
            &admin.to_string(),
            "--private-key",
            &pk,
            "--rpc-url",
            &rpc,
        ])
        .assert_success()
        .get_output()
        .stderr_lossy();
    assert!(create_err.contains("Expected policy ID: 2"), "{create_err}");

    let info = cmd
        .cast_fuse()
        .args(["--json", "tip403", "info", "2", "--rpc-url", &rpc])
        .assert_success()
        .get_output()
        .stdout_lossy();
    let info = json_success_data(&info);
    assert_eq!(info["exists"], true);
    assert_eq!(info["policy_type"], "whitelist");
    assert_eq!(info["admin"], admin.to_string());

    // Non-member is not authorized by a whitelist policy until added.
    let before = cmd
        .cast_fuse()
        .args(["--json", "tip403", "check", "2", &member.to_string(), "--rpc-url", &rpc])
        .assert_success()
        .get_output()
        .stdout_lossy();
    assert_eq!(json_success_data(&before)["authorized"], false);

    cmd.cast_fuse()
        .args([
            "tip403",
            "whitelist",
            "add",
            "2",
            &member.to_string(),
            "--private-key",
            &pk,
            "--rpc-url",
            &rpc,
        ])
        .assert_success();

    let after = cmd
        .cast_fuse()
        .args(["--json", "tip403", "check", "2", &member.to_string(), "--rpc-url", &rpc])
        .assert_success()
        .get_output()
        .stdout_lossy();
    assert_eq!(json_success_data(&after)["authorized"], true);

    // Built-in policies are labeled.
    let allow_all = cmd
        .cast_fuse()
        .args(["--json", "tip403", "info", "1", "--rpc-url", &rpc])
        .assert_success()
        .get_output()
        .stdout_lossy();
    assert_eq!(json_success_data(&allow_all)["builtin"], "allow-all");
}

#[casttest]
async fn tip403_create_warns_on_virtual_member(cmd: _) {
    let (_, handle) =
        anvil::spawn(NodeConfig::test_tempo().with_hardfork(Some(TempoHardfork::T6.into()))).await;
    let rpc = handle.http_endpoint();
    let pk = hex::encode_prefixed(handle.dev_wallets().next().unwrap().credential().to_bytes());

    // A TIP-1022 virtual address (bytes [4:14] == 0xFD) is rejected on-chain on T3+; cast warns
    // and lets the chain enforce rather than hard-failing client-side.
    let virtual_addr = "0x12345678fdfdfdfdfdfdfdfdfdfdaabbccdd0011";
    let err = cmd
        .cast_fuse()
        .args([
            "tip403",
            "create",
            "whitelist",
            "--admin",
            "0x0000000000000000000000000000000000000001",
            "--member",
            virtual_addr,
            "--private-key",
            &pk,
            "--rpc-url",
            &rpc,
        ])
        .assert_failure()
        .get_output()
        .stderr_lossy();
    assert!(err.contains("looks like a TIP-1022 virtual address"), "{err}");
}

#[casttest]
async fn tip403_blacklist_semantics(cmd: _) {
    let (_, handle) =
        anvil::spawn(NodeConfig::test_tempo().with_hardfork(Some(TempoHardfork::T6.into()))).await;
    let rpc = handle.http_endpoint();
    let wallet = handle.dev_wallets().next().unwrap();
    let pk = hex::encode_prefixed(wallet.credential().to_bytes());
    let admin = wallet.address();
    let member = handle.dev_wallets().nth(1).unwrap().address();

    cmd.cast_fuse()
        .args([
            "tip403",
            "create",
            "blacklist",
            "--admin",
            &admin.to_string(),
            "--private-key",
            &pk,
            "--rpc-url",
            &rpc,
        ])
        .assert_success();

    // A blacklist authorizes everyone until they are explicitly added.
    let before = cmd
        .cast_fuse()
        .args(["--json", "tip403", "check", "2", &member.to_string(), "--rpc-url", &rpc])
        .assert_success()
        .get_output()
        .stdout_lossy();
    assert_eq!(json_success_data(&before)["authorized"], true);

    cmd.cast_fuse()
        .args([
            "tip403",
            "blacklist",
            "add",
            "2",
            &member.to_string(),
            "--private-key",
            &pk,
            "--rpc-url",
            &rpc,
        ])
        .assert_success();
    let blocked = cmd
        .cast_fuse()
        .args(["--json", "tip403", "check", "2", &member.to_string(), "--rpc-url", &rpc])
        .assert_success()
        .get_output()
        .stdout_lossy();
    assert_eq!(json_success_data(&blocked)["authorized"], false);

    cmd.cast_fuse()
        .args([
            "tip403",
            "blacklist",
            "remove",
            "2",
            &member.to_string(),
            "--private-key",
            &pk,
            "--rpc-url",
            &rpc,
        ])
        .assert_success();
    let restored = cmd
        .cast_fuse()
        .args(["--json", "tip403", "check", "2", &member.to_string(), "--rpc-url", &rpc])
        .assert_success()
        .get_output()
        .stdout_lossy();
    assert_eq!(json_success_data(&restored)["authorized"], true);
}

#[casttest]
async fn tip403_create_with_members(cmd: _) {
    let (_, handle) =
        anvil::spawn(NodeConfig::test_tempo().with_hardfork(Some(TempoHardfork::T6.into()))).await;
    let rpc = handle.http_endpoint();
    let wallet = handle.dev_wallets().next().unwrap();
    let pk = hex::encode_prefixed(wallet.credential().to_bytes());
    let admin = wallet.address();
    let member = handle.dev_wallets().nth(1).unwrap().address();

    // `--member` seeds the whitelist via createPolicyWithAccounts, so the member is authorized
    // immediately without a follow-up modify.
    cmd.cast_fuse()
        .args([
            "tip403",
            "create",
            "whitelist",
            "--admin",
            &admin.to_string(),
            "--member",
            &member.to_string(),
            "--private-key",
            &pk,
            "--rpc-url",
            &rpc,
        ])
        .assert_success();
    let check = cmd
        .cast_fuse()
        .args(["--json", "tip403", "check", "2", &member.to_string(), "--rpc-url", &rpc])
        .assert_success()
        .get_output()
        .stdout_lossy();
    assert_eq!(json_success_data(&check)["authorized"], true);
}

#[casttest]
async fn tip403_works_pre_t6(cmd: _) {
    // TIP-403 is a Genesis precompile, so the base policy commands work before T6 activates.
    let (_, handle) =
        anvil::spawn(NodeConfig::test_tempo().with_hardfork(Some(TempoHardfork::T5.into()))).await;
    let rpc = handle.http_endpoint();
    let wallet = handle.dev_wallets().next().unwrap();
    let pk = hex::encode_prefixed(wallet.credential().to_bytes());
    let admin = wallet.address();
    let member = handle.dev_wallets().nth(1).unwrap().address();

    cmd.cast_fuse()
        .args([
            "tip403",
            "create",
            "whitelist",
            "--admin",
            &admin.to_string(),
            "--private-key",
            &pk,
            "--rpc-url",
            &rpc,
        ])
        .assert_success();
    let info = cmd
        .cast_fuse()
        .args(["--json", "tip403", "info", "2", "--rpc-url", &rpc])
        .assert_success()
        .get_output()
        .stdout_lossy();
    assert_eq!(json_success_data(&info)["policy_type"], "whitelist");

    cmd.cast_fuse()
        .args([
            "tip403",
            "whitelist",
            "add",
            "2",
            &member.to_string(),
            "--private-key",
            &pk,
            "--rpc-url",
            &rpc,
        ])
        .assert_success();
    let check = cmd
        .cast_fuse()
        .args(["--json", "tip403", "check", "2", &member.to_string(), "--rpc-url", &rpc])
        .assert_success()
        .get_output()
        .stdout_lossy();
    assert_eq!(json_success_data(&check)["authorized"], true);
}

#[casttest]
async fn storage_credits_reads_and_writes(cmd: _) {
    let (_, handle) =
        anvil::spawn(NodeConfig::test_tempo().with_hardfork(Some(TempoHardfork::T7.into()))).await;
    let rpc = handle.http_endpoint();
    let wallet = handle.dev_wallets().next().unwrap();
    let pk = hex::encode_prefixed(wallet.credential().to_bytes());
    let account = wallet.address();

    // A fresh account starts with no credits, the default `refund` mode, and a zero budget.
    let balance = cmd
        .cast_fuse()
        .args(["--json", "storage-credits", "balance", &account.to_string(), "--rpc-url", &rpc])
        .assert_success()
        .get_output()
        .stdout_lossy();
    assert_eq!(json_success_data(&balance)["balance"], 0);

    let mode = cmd
        .cast_fuse()
        .args(["--json", "storage-credits", "mode", &account.to_string(), "--rpc-url", &rpc])
        .assert_success()
        .get_output()
        .stdout_lossy();
    assert_eq!(json_success_data(&mode)["mode"], "refund");

    let budget = cmd
        .cast_fuse()
        .args(["--json", "storage-credits", "budget", &account.to_string(), "--rpc-url", &rpc])
        .assert_success()
        .get_output()
        .stdout_lossy();
    assert_eq!(json_success_data(&budget)["budget"], 0);

    // set-mode / set-budget send valid transactions that the precompile accepts.
    cmd.cast_fuse()
        .args(["storage-credits", "set-mode", "direct", "--private-key", &pk, "--rpc-url", &rpc])
        .assert_success();
    cmd.cast_fuse()
        .args(["storage-credits", "set-budget", "42", "--private-key", &pk, "--rpc-url", &rpc])
        .assert_success();

    // Mode and budget are transaction-local transient state (TIP-1060), so they reset to defaults
    // after the setter transaction ends; a standalone read never observes the previous write.
    let mode = cmd
        .cast_fuse()
        .args(["--json", "storage-credits", "mode", &account.to_string(), "--rpc-url", &rpc])
        .assert_success()
        .get_output()
        .stdout_lossy();
    assert_eq!(json_success_data(&mode)["mode"], "refund");

    let budget = cmd
        .cast_fuse()
        .args(["--json", "storage-credits", "budget", &account.to_string(), "--rpc-url", &rpc])
        .assert_success()
        .get_output()
        .stdout_lossy();
    assert_eq!(json_success_data(&budget)["budget"], 0);
}

#[casttest]
async fn storage_credits_require_t7(cmd: _) {
    // The StorageCredits precompile only activates at T7, so reads must fail cleanly before then.
    let (_, handle) =
        anvil::spawn(NodeConfig::test_tempo().with_hardfork(Some(TempoHardfork::T6.into()))).await;
    let rpc = handle.http_endpoint();
    let account = handle.dev_wallets().next().unwrap().address();

    let pk = hex::encode_prefixed(handle.dev_wallets().next().unwrap().credential().to_bytes());
    let expected = "requires a Tempo T7-capable StorageCredits RPC";

    let read_err = cmd
        .cast_fuse()
        .args(["storage-credits", "balance", &account.to_string(), "--rpc-url", &rpc])
        .assert_failure()
        .get_output()
        .stderr_lossy();
    assert!(read_err.contains(expected), "{read_err}");

    // Writes must fail closed too; otherwise a pre-T7 send would look like a successful no-op.
    let set_mode_err = cmd
        .cast_fuse()
        .args(["storage-credits", "set-mode", "direct", "--private-key", &pk, "--rpc-url", &rpc])
        .assert_failure()
        .get_output()
        .stderr_lossy();
    assert!(set_mode_err.contains(expected), "{set_mode_err}");

    let set_budget_err = cmd
        .cast_fuse()
        .args(["storage-credits", "set-budget", "1", "--private-key", &pk, "--rpc-url", &rpc])
        .assert_failure()
        .get_output()
        .stderr_lossy();
    assert!(set_budget_err.contains(expected), "{set_budget_err}");
}

#[casttest]
async fn current_committee_cast_run_decoding(cmd: _) {
    let (_, handle) =
        anvil::spawn(NodeConfig::test_tempo().with_hardfork(Some(TempoHardfork::T8.into()))).await;
    let provider = handle.http_provider();
    let caller = handle.dev_accounts().next().unwrap();
    let committee = ICurrentCommittee::new(CURRENT_COMMITTEE_ADDRESS, &provider);
    let public_key = B256::repeat_byte(0x11);

    let getter = TransactionRequest::default()
        .from(caller)
        .to(CURRENT_COMMITTEE_ADDRESS)
        .with_input(committee.getCommitteeMembers().calldata().clone())
        .with_gas_limit(1_000_000);
    let getter_receipt = provider
        .send_transaction(WithOtherFields::new(getter))
        .await
        .unwrap()
        .get_receipt()
        .await
        .unwrap();
    assert!(getter_receipt.status());

    cmd.cast_fuse();
    cmd.env("FOUNDRY_HARDFORK", "tempo:T8");
    let getter_stdout = cmd
        .args([
            "run",
            &getter_receipt.transaction_hash.to_string(),
            "--rpc-url",
            &handle.http_endpoint(),
        ])
        .assert_success()
        .get_output()
        .stdout_lossy();
    assert!(getter_stdout.contains("CurrentCommittee::getCommitteeMembers()"), "{getter_stdout}");
    assert!(getter_stdout.contains("← [Return] 0, []"), "{getter_stdout}");

    let setter = TransactionRequest::default()
        .from(caller)
        .to(CURRENT_COMMITTEE_ADDRESS)
        .with_input(committee.setCommitteeMembers(1, vec![public_key]).calldata().clone())
        .with_gas_limit(1_000_000);
    let setter_receipt = provider
        .send_transaction(WithOtherFields::new(setter))
        .await
        .unwrap()
        .get_receipt()
        .await
        .unwrap();
    assert!(!setter_receipt.status());

    cmd.cast_fuse();
    cmd.env("FOUNDRY_HARDFORK", "tempo:T8");
    let setter_stdout = cmd
        .args([
            "run",
            &setter_receipt.transaction_hash.to_string(),
            "--rpc-url",
            &handle.http_endpoint(),
        ])
        .assert_success()
        .get_output()
        .stdout_lossy();
    assert!(setter_stdout.contains("CurrentCommittee::setCommitteeMembers(1"), "{setter_stdout}");
    assert!(setter_stdout.contains("← [Revert] Unauthorized()"), "{setter_stdout}");
}

// At a later hardfork than the node's, `cast call --trace` and `cast run` execute its zone
// contracts, also for the earlier transactions of the replayed block.
#[casttest]
async fn trace_hardfork_upgrades_zone_contracts(cmd: _) {
    let config = NodeConfig::test_tempo()
        .with_hardfork(Some(TempoHardfork::T14.into()))
        .with_transaction_order(TransactionOrder::Fifo);
    let (api, handle) = anvil::spawn(config).await;
    let rpc = handle.http_endpoint();
    let provider = handle.http_provider();
    let owner = handle.dev_accounts().next().unwrap();
    let portal_impl = ZONE_PORTAL_IMPL_ADDRESS.to_string();
    // Added by the T15 portal.
    let signature = "isIdentityEnforced()(bool)";
    let later = ["--hardfork", "tempo:T15"];

    let call = ["call", &portal_impl, signature, "--rpc-url", &rpc, "--trace"];
    cmd.cast_fuse().args(call).assert_success().stdout_eq(str![[r#"
Traces:
  [..] 0x5AD1000000000000000000000000000000000000::[..]
    └─ ← [Revert] EvmError: Revert


[GAS]

"#]]);
    cmd.cast_fuse().args(call).args(later).assert_success().stdout_eq(str![[r#"
Traces:
  [..] 0x5AD1000000000000000000000000000000000000::[..]
    └─ ← [Return] 0x0000000000000000000000000000000000000000000000000000000000000000


Transaction successfully executed.
[GAS]

"#]]);

    // Mine a block that creates a zone and calls its portal.
    api.anvil_set_auto_mine(false).await.unwrap();
    let factory = IZoneFactory::new(ZONE_FACTORY_ADDRESS, &provider);
    let create = factory
        .createZone(IZoneFactory::CreateZoneParams {
            initialToken: PATH_USD_ADDRESS,
            accessMode: false,
            gatewayMode: false,
            allowedAccounts: vec![],
            zoneGateways: vec![],
            admin: owner,
            sequencers: vec![owner],
            threshold: 1,
            rpcUrl: String::new(),
        })
        .from(owner);
    let zone = create.call().await.unwrap().portal;
    let create = create.send().await.unwrap();
    let input = keccak256("isIdentityEnforced()")[..4].to_vec();
    let mut calls = Vec::new();
    for portal in [zone, ZONE_PORTAL_IMPL_ADDRESS] {
        let call = TransactionRequest::default()
            .from(owner)
            .to(portal)
            .with_input(input.clone())
            .with_gas_limit(1_000_000);
        calls.push(provider.send_transaction(call.into()).await.unwrap());
    }
    api.evm_mine(None).await.unwrap();
    assert!(create.get_receipt().await.unwrap().status());
    let mut hashes = Vec::new();
    for call in calls {
        let receipt = call.get_receipt().await.unwrap();
        assert!(!receipt.status());
        assert_eq!(receipt.block_number, Some(1));
        hashes.push(receipt.transaction_hash.to_string());
    }

    // The block's first transaction creates the zone, so this also covers the replayed state.
    let run = ["run", &hashes[0], "--rpc-url", &rpc];
    cmd.cast_fuse().args(run).assert_success().stdout_eq(str![[r#"
Traces:
  [..] 0x5ad0000000000000000000000000000000000001::[..]
    ├─ [..] 0x5AD1000000000000000000000000000000000000::[..] [delegatecall]
    │   └─ ← [Revert] EvmError: Revert
    └─ ← [Revert] EvmError: Revert


[GAS]

"#]]);
    cmd.cast_fuse().args(run).args(later).assert_success().stdout_eq(str![[r#"
Traces:
  [..] 0x5ad0000000000000000000000000000000000001::[..]
    ├─ [..] 0x5AD1000000000000000000000000000000000000::[..] [delegatecall]
    │   └─ ← [Return] 0x0000000000000000000000000000000000000000000000000000000000000000
    └─ ← [Return] 0x0000000000000000000000000000000000000000000000000000000000000000


Transaction successfully executed.
[GAS]

"#]]);

    // Without replaying the block.
    for source in ["--quick", "--prestate-tracer"] {
        cmd.cast_fuse()
            .args(["run", &hashes[1], "--rpc-url", &rpc, source])
            .args(later)
            .assert_success()
            .stdout_eq(str![[r#"
Traces:
  [..] 0x5AD1000000000000000000000000000000000000::[..]
    └─ ← [Return] 0x0000000000000000000000000000000000000000000000000000000000000000


Transaction successfully executed.
[GAS]

"#]]);
    }
}

#[casttest]
fn tip20_logo_create_help_includes_logo_uri(cmd: _) {
    let output = cmd
        .cast_fuse()
        .args(["tip20", "create", "--help"])
        .assert_success()
        .get_output()
        .stdout_lossy();

    assert!(
        output.contains("--logo-uri <URI>"),
        "expected tip20 create help to expose --logo-uri, got:\n{output}",
    );
}

#[casttest]
fn tip20_logo_commands_expose_browser_and_remote_sponsor_options(cmd: _) {
    for args in [["tip20", "create", "--help"], ["tip20", "logo-set", "--help"]] {
        let output = cmd.cast_fuse().args(args).assert_success().get_output().stdout_lossy();
        assert!(output.contains("--browser"), "expected --browser in help, got:\n{output}");
        assert!(
            output.contains("--sponsor-url <URL>"),
            "expected --sponsor-url in help, got:\n{output}"
        );
    }
}

#[casttest]
fn mktx_rejects_remote_sponsor_instead_of_ignoring_it(cmd: _) {
    let stderr = cmd
        .cast_fuse()
        .args([
            "mktx",
            "0x0000000000000000000000000000000000000001",
            "--private-key",
            "0xac0974bec39a17e36ba4a6b4d238ff944bacb478cbed5efcae784d7bf4f2ff80",
            "--sponsor-url",
            "http://localhost:1",
        ])
        .assert_failure()
        .get_output()
        .stderr_lossy();

    assert!(stderr.contains("--sponsor-url is not supported by cast mktx"), "{stderr}");
}

#[casttest]
async fn send_with_presigned_sponsor_signature_keeps_digest_stable(cmd: _) {
    let (_, handle) = anvil::spawn(NodeConfig::test_tempo()).await;
    let rpc = handle.http_endpoint();
    let provider = handle.http_provider();
    let accounts: Vec<Address> = handle.dev_accounts().collect();
    let sender = accounts[0];
    let sponsor = accounts[1];
    let filler = accounts[2];
    let recipient = accounts[3];
    let sender_wallet = handle.dev_wallets().next().unwrap();
    assert_eq!(sender_wallet.address(), sender);
    let sender_pk = hex::encode_prefixed(sender_wallet.credential().to_bytes());
    let sponsor_wallet = handle.dev_wallets().nth(1).unwrap();
    assert_eq!(sponsor_wallet.address(), sponsor);
    let sponsor_pk = hex::encode_prefixed(sponsor_wallet.credential().to_bytes());
    let token = PATH_USD_ADDRESS.to_string();
    let recipient_arg = recipient.to_string();
    let sponsor_arg = sponsor.to_string();

    // The sponsor digest commits to the full transaction, so nonce, gas limit and fees must be
    // pinned for `cast mktx` and `cast send` to build the identical transaction. The gas limit
    // must cover actual usage: a Tempo transaction that runs out of gas during AA validation is
    // dropped without a receipt.
    let nonce = provider.get_transaction_count(sender).await.unwrap().to_string();
    let pinned = [
        "--nonce",
        nonce.as_str(),
        "--gas-limit",
        "1000000",
        "--gas-price",
        "40gwei",
        "--priority-gas-price",
        "1gwei",
    ];

    let mut mktx_args = vec![
        "mktx",
        &token,
        "transfer(address,uint256)",
        &recipient_arg,
        "1",
        "--private-key",
        &sender_pk,
        "--rpc-url",
        &rpc,
        "--tempo.print-sponsor-hash",
        "--tempo.sponsor",
        &sponsor_arg,
    ];
    mktx_args.extend(pinned);
    let hash = cmd
        .cast_fuse()
        .args(&mktx_args)
        .assert_success()
        .get_output()
        .stdout_lossy()
        .trim()
        .to_string();
    assert!(hash.starts_with("0x") && hash.len() == 66, "unexpected sponsor hash: {hash}");

    let sig = cmd
        .cast_fuse()
        .args(["wallet", "sign", "--private-key", &sponsor_pk, "--no-hash", &hash])
        .assert_success()
        .get_output()
        .stdout_lossy()
        .trim()
        .to_string();

    // Mine an unrelated transaction between hash generation and send; the pinned fields must
    // keep the digest stable across the chain-state change.
    let tip20 = ITIP20::new(PATH_USD_ADDRESS, &provider);
    let filler_tx = TransactionRequest::default()
        .from(filler)
        .to(PATH_USD_ADDRESS)
        .with_input(tip20.transfer(recipient, U256::from(5u64)).calldata().clone())
        .with_gas_limit(10_000_000);
    let filler_receipt = provider
        .send_transaction(WithOtherFields::new(filler_tx))
        .await
        .unwrap()
        .get_receipt()
        .await
        .unwrap();
    assert!(filler_receipt.status(), "filler transfer should succeed");

    let mut send_args = vec![
        "send",
        &token,
        "transfer(address,uint256)",
        &recipient_arg,
        "1",
        "--private-key",
        &sender_pk,
        "--rpc-url",
        &rpc,
        "--tempo.sponsor",
        &sponsor_arg,
        "--tempo.sponsor-signature",
        &sig,
        "--json",
    ];
    send_args.extend(pinned);
    let send_assert = cmd.cast_fuse().args(&send_args).assert_success();
    let output = send_assert.get_output();

    let stderr = output.stderr_lossy();
    assert!(
        stderr.to_lowercase().contains(&format!("tempo sponsor digest: {}", hash.to_lowercase())),
        "sponsor digest drifted from the pre-signed hash {hash}:\n{stderr}"
    );

    let receipt: serde_json::Value =
        parse_json(output.stdout_lossy().trim()).expect("receipt should be JSON");
    assert_eq!(receipt["status"], "0x1", "unexpected receipt: {receipt}");
    let fee_payer: Address =
        receipt["feePayer"].as_str().expect("receipt has feePayer").parse().unwrap();
    assert_eq!(fee_payer, sponsor, "receipt fee payer should be the sponsor");
}

#[casttest]
async fn send_with_presigned_sponsor_signature_rejects_stale_digest(cmd: _) {
    let (_, handle) = anvil::spawn(NodeConfig::test_tempo()).await;
    let rpc = handle.http_endpoint();
    let provider = handle.http_provider();
    let accounts: Vec<Address> = handle.dev_accounts().collect();
    let sender = accounts[0];
    let sponsor = accounts[1];
    let recipient = accounts[2];
    let sender_wallet = handle.dev_wallets().next().unwrap();
    assert_eq!(sender_wallet.address(), sender);
    let sender_pk = hex::encode_prefixed(sender_wallet.credential().to_bytes());
    let sponsor_wallet = handle.dev_wallets().nth(1).unwrap();
    assert_eq!(sponsor_wallet.address(), sponsor);
    let sponsor_pk = hex::encode_prefixed(sponsor_wallet.credential().to_bytes());
    let token = PATH_USD_ADDRESS.to_string();
    let recipient_arg = recipient.to_string();
    let sponsor_arg = sponsor.to_string();

    // Without pinned fields, both commands fill nonce and fees from live chain state.
    let hash = cmd
        .cast_fuse()
        .args([
            "mktx",
            &token,
            "transfer(address,uint256)",
            &recipient_arg,
            "1",
            "--private-key",
            &sender_pk,
            "--rpc-url",
            &rpc,
            "--tempo.print-sponsor-hash",
        ])
        .assert_success()
        .get_output()
        .stdout_lossy()
        .trim()
        .to_string();

    let sig = cmd
        .cast_fuse()
        .args(["wallet", "sign", "--private-key", &sponsor_pk, "--no-hash", &hash])
        .assert_success()
        .get_output()
        .stdout_lossy()
        .trim()
        .to_string();

    // Consume the sender nonce so the refilled transaction no longer matches the signed digest.
    let tip20 = ITIP20::new(PATH_USD_ADDRESS, &provider);
    let bump_tx = TransactionRequest::default()
        .from(sender)
        .to(PATH_USD_ADDRESS)
        .with_input(tip20.transfer(recipient, U256::ONE).calldata().clone())
        .with_gas_limit(10_000_000);
    let bump_receipt = provider
        .send_transaction(WithOtherFields::new(bump_tx))
        .await
        .unwrap()
        .get_receipt()
        .await
        .unwrap();
    assert!(bump_receipt.status(), "nonce bump transfer should succeed");

    let stderr = cmd
        .cast_fuse()
        .args([
            "send",
            &token,
            "transfer(address,uint256)",
            &recipient_arg,
            "1",
            "--private-key",
            &sender_pk,
            "--rpc-url",
            &rpc,
            "--tempo.sponsor",
            &sponsor_arg,
            "--tempo.sponsor-signature",
            &sig,
        ])
        .assert_failure()
        .get_output()
        .stderr_lossy();

    assert!(stderr.contains("Tempo sponsor signature recovered"), "{stderr}");
    assert!(stderr.contains("--tempo.print-sponsor-hash"), "{stderr}");
}

#[casttest]
async fn send_with_sponsor_url_uses_anvil_builtin_fee_payer(cmd: _) {
    let (_, handle) = anvil::spawn(NodeConfig::test_tempo()).await;
    let rpc = handle.http_endpoint();
    let provider = handle.http_provider();
    let accounts: Vec<Address> = handle.dev_accounts().collect();
    let sender = accounts[0];
    let sponsor = *accounts.last().unwrap();
    let recipient = accounts[3];
    let sender_wallet = handle.dev_wallets().next().unwrap();
    assert_eq!(sender_wallet.address(), sender);
    let sender_pk = hex::encode_prefixed(sender_wallet.credential().to_bytes());
    let token = PATH_USD_ADDRESS.to_string();
    let recipient_arg = recipient.to_string();
    let amount = U256::from(1000u64);

    let tip20 = ITIP20::new(PATH_USD_ADDRESS, &provider);
    let sender_before = tip20.balanceOf(sender).call().await.unwrap();
    let sponsor_before = tip20.balanceOf(sponsor).call().await.unwrap();

    // No local sponsor key or address: anvil's built-in fee payer signs the sponsorship request
    // via `eth_signRawTransaction`, so the sponsor URL is simply the node itself.
    let stdout = cmd
        .cast_fuse()
        .args([
            "send",
            &token,
            "transfer(address,uint256)",
            &recipient_arg,
            "1000",
            "--private-key",
            &sender_pk,
            "--rpc-url",
            &rpc,
            "--sponsor-url",
            &rpc,
            "--json",
        ])
        .assert_success()
        .get_output()
        .stdout_lossy();

    let receipt: serde_json::Value =
        serde_json::from_str(stdout.trim()).expect("receipt should be JSON");
    assert_eq!(receipt["status"], "0x1", "unexpected receipt: {receipt}");
    assert_eq!(
        receipt["feePayer"],
        serde_json::to_value(sponsor).unwrap(),
        "fee payer should be anvil's default sponsor (last dev account): {receipt}"
    );
    assert_eq!(
        receipt["feeToken"],
        serde_json::to_value(PATH_USD_ADDRESS).unwrap(),
        "sponsor pays with its stored fee token: {receipt}"
    );

    let sender_after = tip20.balanceOf(sender).call().await.unwrap();
    let sponsor_after = tip20.balanceOf(sponsor).call().await.unwrap();
    assert_eq!(
        sender_after,
        sender_before - amount,
        "sender must only pay the transfer amount, fees are sponsored"
    );
    assert!(sponsor_after < sponsor_before, "sponsor must pay the transaction fee");
}

// An access key capped at 5 PathUSD and scoped to `transferWithMemo` sends a 3 PathUSD memo
// transfer that anvil's built-in fee payer sponsors through `--sponsor-url`. The root account pays
// only the amount, which alone counts against the cap, and a second transfer above the remaining
// limit fails without moving funds.
#[casttest]
async fn send_sponsored_memo_transfer_from_capped_access_key(cmd: _) {
    let (_, handle) = anvil::spawn(NodeConfig::test_tempo()).await;
    let rpc = handle.http_endpoint();
    let provider = handle.http_provider();
    let (root, root_key) = dev_account(&handle, 0);
    let sponsor = handle.dev_accounts().last().unwrap();
    let recipient = Address::repeat_byte(0x42);
    let access_key = PrivateKeySigner::random();
    let token = PATH_USD_ADDRESS.to_string();
    cmd.cast_fuse()
        .args(["keychain", "authorize", &access_key.address().to_string(), "--enforce-limits"])
        .args([
            "--limit",
            &format!("{token}:5000000"),
            "--scope",
            &format!("{token}:transferWithMemo"),
        ])
        .args(["--private-key", &root_key, "--rpc-url", &rpc])
        .assert_success();

    let tip20 = ITIP20::new(PATH_USD_ADDRESS, &provider);
    let balances = async || {
        (
            tip20.balanceOf(root).call().await.unwrap(),
            tip20.balanceOf(recipient).call().await.unwrap(),
            tip20.balanceOf(sponsor).call().await.unwrap(),
        )
    };
    let remaining = |cmd: &mut foundry_test_utils::TestCommand| {
        cmd.cast_fuse()
            .args(["keychain", "rl", &root.to_string(), &access_key.address().to_string(), &token])
            .args(["--rpc-url", &rpc])
            .assert_success()
            .get_output()
            .stdout_lossy()
            .trim()
            .to_string()
    };
    // Matches `cast format-bytes32-string invoice-42` in the starter README.
    let memo = B256::right_padding_from(b"invoice-42");
    let (key_arg, root_arg, recipient_arg, memo_arg) = (
        hex::encode_prefixed(access_key.to_bytes()),
        root.to_string(),
        recipient.to_string(),
        memo.to_string(),
    );
    let send = |amount: &'static str| {
        [
            "send",
            &token,
            "transferWithMemo(address,uint256,bytes32)",
            &recipient_arg,
            amount,
            &memo_arg,
            "--tempo.access-key",
            &key_arg,
            "--tempo.root-account",
            &root_arg,
            "--rpc-url",
            &rpc,
            "--sponsor-url",
            &rpc,
            "--json",
        ]
        .map(str::to_string)
    };

    let before = balances().await;
    let output = cmd.cast_fuse().args(send("3000000")).assert_success().get_output().stdout_lossy();
    let receipt: serde_json::Value = parse_json(output.trim()).unwrap();
    assert_eq!(receipt["status"], "0x1", "{receipt}");
    assert_eq!(receipt["from"], serde_json::to_value(root).unwrap(), "{receipt}");
    assert_eq!(receipt["feePayer"], serde_json::to_value(sponsor).unwrap(), "{receipt}");
    assert_eq!(receipt["feeToken"], serde_json::to_value(PATH_USD_ADDRESS).unwrap(), "{receipt}");
    let receipt = provider
        .get_transaction_receipt(receipt["transactionHash"].as_str().unwrap().parse().unwrap())
        .await
        .unwrap()
        .unwrap();
    let event = receipt
        .inner
        .logs()
        .iter()
        .find_map(|log| ITIP20::TransferWithMemo::decode_log(&log.inner).ok())
        .expect("transfer should emit TransferWithMemo");
    assert_eq!(
        (event.from, event.to, event.amount, event.memo),
        (root, recipient, U256::from(3_000_000), memo)
    );

    let after = balances().await;
    assert_eq!(after.0, before.0 - U256::from(3_000_000), "root pays only the amount");
    assert_eq!(after.1, before.1 + U256::from(3_000_000));
    assert!(after.2 < before.2, "sponsor pays the fee");
    assert_eq!(remaining(&mut cmd), "2000000", "only the amount counts against the cap");

    cmd.cast_fuse()
        .args(send("3000000"))
        .assert_json_stdout_with_status(
            false,
            str![[r#"
{
  "schema_version": 1,
  "success": false,
  "data": null,
  "errors": [
    {
      "level": "error",
      "code": "cast.revert",
      "message": "Failed to estimate gas: server returned an error response: error code 3: execution reverted: custom error 0x8a9e71ea, data: \"0x8a9e71ea\": SpendingLimitExceeded",
      "details": { "data": "0x8a9e71ea", "reason": "SpendingLimitExceeded" }
    },
    {
      "level": "error",
      "code": "cast.error.context",
      "message": "server returned an error response: error code 3: execution reverted: custom error 0x8a9e71ea, data: \"0x8a9e71ea\""
    }
  ],
  "warnings": []
}
"#]],
        )
        .stderr_eq(str![[r#"
Transaction expires at unix timestamp [..]

"#]]);
    assert_eq!(balances().await, after, "over-limit transfer must not move funds");
    assert_eq!(remaining(&mut cmd), "2000000");
}

/// A T14 Tempo node, whose genesis stores a fee token for the first dev accounts: AlphaUSD for
/// account 0, BetaUSD for 1, ThetaUSD for 2 and PathUSD for the others.
fn tempo_t14() -> NodeConfig {
    NodeConfig::test_tempo().with_hardfork(Some(TempoHardfork::T14.into()))
}

// The sponsor of a sender holding no fee token to spare pays in another token than the PathUSD
// the sender moves. The estimate must be unpriced, or the node caps it by the sender's balance,
// and must use the sponsor's fee token, or the transfer runs out of gas.
#[casttest]
async fn send_sponsored_for_sender_without_fee_token_balance(cmd: _) {
    let (api, handle) = anvil::spawn(tempo_t14()).await;
    let rpc = handle.http_endpoint();
    let provider = handle.http_provider();
    let (funder, _) = dev_account(&handle, 0);
    let (sponsor, sponsor_key) = dev_account(&handle, 1);
    api.anvil_set_fee_token(sponsor, ALPHA_USD_ADDRESS).await.unwrap();
    let sender = PrivateKeySigner::random();
    let recipient = Address::repeat_byte(0x42).to_string();

    let tip20 = ITIP20::new(PATH_USD_ADDRESS, &provider);
    let fund = TransactionRequest::default()
        .from(funder)
        .to(PATH_USD_ADDRESS)
        .with_input(tip20.transfer(sender.address(), U256::from(1000)).calldata().clone());
    let funded =
        provider.send_transaction(WithOtherFields::new(fund)).await.unwrap().get_receipt().await;
    assert!(funded.unwrap().status());

    let output = cmd
        .cast_fuse()
        .args(["send", &PATH_USD_ADDRESS.to_string(), "transfer(address,uint256)", &recipient])
        .args(["1000", "--private-key", &hex::encode_prefixed(sender.to_bytes())])
        .args(["--tempo.sponsor", &sponsor.to_string()])
        .args(["--tempo.sponsor-signer", &format!("private-key://{sponsor_key}")])
        .args(["--rpc-url", &rpc, "--json"])
        .assert_success()
        .get_output()
        .stdout_lossy();
    let receipt: serde_json::Value = parse_json(output.trim()).unwrap();
    assert_eq!(receipt["status"], "0x1", "{receipt}");
    assert_eq!(receipt["feePayer"], serde_json::to_value(sponsor).unwrap(), "{receipt}");
    assert_eq!(receipt["feeToken"], serde_json::to_value(ALPHA_USD_ADDRESS).unwrap(), "{receipt}");
}

// A sponsor relay pays with the fee token it chooses, here PathUSD, while the sender's estimate
// used its own AlphaUSD, which it transfers. The transaction is estimated again for PathUSD before
// it is broadcast, or it runs out of gas. Relays only sign transactions that expire within an
// hour, so it expires five minutes after it is built.
#[casttest]
async fn send_with_sponsor_url_estimates_for_relay_fee_token(cmd: _) {
    let (_, handle) = anvil::spawn(tempo_t14()).await;
    let rpc = handle.http_endpoint();
    let provider = handle.http_provider();
    let (_, sender_key) = dev_account(&handle, 0);
    let sponsor = handle.dev_accounts().last().unwrap();
    let recipient = Address::repeat_byte(0x42).to_string();

    let built_at = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs();
    let output = cmd
        .cast_fuse()
        .args(["send", &ALPHA_USD_ADDRESS.to_string(), "transfer(address,uint256)", &recipient])
        .args(["1000", "--private-key", &sender_key, "--rpc-url", &rpc, "--sponsor-url", &rpc])
        .arg("--json")
        .assert_success();
    let output = output.get_output();
    let sent_at = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs();
    let receipt: serde_json::Value = parse_json(output.stdout_lossy().trim()).unwrap();
    assert_eq!(receipt["status"], "0x1", "{receipt}");
    assert_eq!(receipt["feePayer"], serde_json::to_value(sponsor).unwrap(), "{receipt}");
    assert_eq!(receipt["feeToken"], serde_json::to_value(PATH_USD_ADDRESS).unwrap(), "{receipt}");
    let stderr = output.stderr_lossy();
    assert!(stderr.contains("The sponsor relay pays with fee token"), "{stderr}");

    let tx = provider
        .raw_request::<_, serde_json::Value>(
            "eth_getTransactionByHash".into(),
            (receipt["transactionHash"].clone(),),
        )
        .await
        .unwrap();
    let valid_before = u64::from_str_radix(
        tx["validBefore"].as_str().expect("validBefore").trim_start_matches("0x"),
        16,
    )
    .unwrap();
    assert!((built_at + 300..=sent_at + 300).contains(&valid_before), "{tx}");
}

// `cast estimate` prepares the request as `cast send` does, so a transaction an access key signs
// or a sponsor pays for succeeds with the gas limit it estimates. The sponsor pays in PathUSD for
// a sender moving its own AlphaUSD.
#[casttest]
async fn estimate_covers_access_key_and_sponsored_sends(cmd: _) {
    let (_, handle) = anvil::spawn(tempo_t14()).await;
    let rpc = handle.http_endpoint();
    let (_, sender_key) = dev_account(&handle, 0);
    let (root, root_key) = dev_account(&handle, 1);
    let (sponsor, sponsor_key) = dev_account(&handle, 3);
    let access_key = PrivateKeySigner::random();
    cmd.cast_fuse()
        .args(["keychain", "authorize", &access_key.address().to_string()])
        .args(["--private-key", &root_key, "--rpc-url", &rpc])
        .assert_success();

    let access_key = hex::encode_prefixed(access_key.to_bytes());
    let (root, sponsor, sponsor_signer) =
        (root.to_string(), sponsor.to_string(), format!("private-key://{sponsor_key}"));
    let signers = [
        vec!["--tempo.access-key", &access_key, "--tempo.root-account", &root],
        vec!["--private-key", &sender_key, "--tempo.sponsor", &sponsor],
    ];
    let recipient = Address::repeat_byte(0x42).to_string();
    let token = ALPHA_USD_ADDRESS.to_string();
    let call = [token.as_str(), "transfer(address,uint256)", &recipient, "1000"];
    for mut signer in signers {
        if signer.contains(&"--tempo.sponsor") {
            signer.extend(["--tempo.sponsor-signer", &sponsor_signer]);
        }
        let gas = cmd
            .cast_fuse()
            .arg("estimate")
            .args(call)
            .args(&signer)
            .args(["--rpc-url", &rpc])
            .assert_success()
            .get_output()
            .stdout_lossy();
        let output = cmd
            .cast_fuse()
            .arg("send")
            .args(call)
            .args(&signer)
            .args(["--gas-limit", gas.trim(), "--timeout", "10", "--rpc-url", &rpc, "--json"])
            .assert_success()
            .get_output()
            .stdout_lossy();
        let receipt: serde_json::Value = parse_json(output.trim()).unwrap();
        assert_eq!(receipt["status"], "0x1", "{signer:?} ran out of its estimate {gas}: {receipt}");
    }
}

// A sponsor signs the digest of a transaction that names no fee token when it is printed without
// the sponsor. Sending it with the sponsor named must keep that digest, also for a sponsor without
// a stored preference, which the protocol charges a fallback fee token.
#[casttest]
async fn send_with_sponsor_signature_over_digest_printed_without_sponsor(cmd: _) {
    let (_, handle) = anvil::spawn(tempo_t14()).await;
    let rpc = handle.http_endpoint();
    let provider = handle.http_provider();
    let (sender, sender_key) = dev_account(&handle, 0);
    let sponsor = PrivateKeySigner::random();
    let tip20 = ITIP20::new(PATH_USD_ADDRESS, &provider);
    let fund = TransactionRequest::default().from(sender).to(PATH_USD_ADDRESS).with_input(
        tip20.transfer(sponsor.address(), U256::from(1_000_000_000)).calldata().clone(),
    );
    let funded =
        provider.send_transaction(WithOtherFields::new(fund)).await.unwrap().get_receipt().await;
    assert!(funded.unwrap().status());

    let (token, recipient) = (PATH_USD_ADDRESS.to_string(), Address::repeat_byte(0x42).to_string());
    let nonce = provider.get_transaction_count(sender).await.unwrap().to_string();
    let tx = [&token, "transfer(address,uint256)", &recipient, "1", "--private-key", &sender_key];
    let pinned = ["--nonce", &nonce, "--gas-limit", "1000000", "--gas-price", "40gwei"];
    let hash = cmd
        .cast_fuse()
        .arg("mktx")
        .args(tx)
        .args(pinned)
        .args(["--priority-gas-price", "1gwei", "--rpc-url", &rpc, "--tempo.print-sponsor-hash"])
        .assert_success()
        .get_output()
        .stdout_lossy();
    let sponsor_key = hex::encode_prefixed(sponsor.to_bytes());
    let sig = cmd
        .cast_fuse()
        .args(["wallet", "sign", "--private-key", &sponsor_key, "--no-hash", hash.trim()])
        .assert_success()
        .get_output()
        .stdout_lossy();

    let output = cmd
        .cast_fuse()
        .arg("send")
        .args(tx)
        .args(pinned)
        .args(["--priority-gas-price", "1gwei", "--rpc-url", &rpc, "--json"])
        .args(["--tempo.sponsor", &sponsor.address().to_string()])
        .args(["--tempo.sponsor-signature", sig.trim()])
        .assert_success()
        .get_output()
        .stdout_lossy();
    let receipt: serde_json::Value = parse_json(output.trim()).unwrap();
    assert_eq!(receipt["status"], "0x1", "{receipt}");
    assert_eq!(receipt["feePayer"], serde_json::to_value(sponsor.address()).unwrap(), "{receipt}");
}

#[casttest]
fn tip20_logo_check_accepts_valid_values(cmd: _) {
    for uri in ["", "https://example.com/logo.png", "HTTP://example.com/logo.png", "ipfs://token"] {
        cmd.cast_fuse().args(["tip20", "logo-check", uri]).assert_success();
    }
}

#[casttest]
fn tip20_logo_check_rejects_invalid_values(cmd: _) {
    let invalid = cmd
        .cast_fuse()
        .args(["tip20", "logo-check", "ftp://example.com/logo.png"])
        .assert_failure()
        .get_output()
        .stderr_lossy();
    assert!(invalid.contains("InvalidLogoURI"), "got:\n{invalid}");

    let too_long = format!("https://{}", "a".repeat(249));
    let output = cmd
        .cast_fuse()
        .args(["tip20", "logo-check", &too_long])
        .assert_failure()
        .get_output()
        .stderr_lossy();
    assert!(output.contains("LogoURITooLong"), "got:\n{output}");
}

#[casttest]
fn tip20_create_validates_logo_uri_before_network_setup(cmd: _) {
    let output = cmd
        .cast_fuse()
        .args([
            "tip20",
            "create",
            "Logo Token",
            "LOGO",
            "USD",
            "0x0000000000000000000000000000000000000001",
            "0x0000000000000000000000000000000000000002",
            "0x0000000000000000000000000000000000000000000000000000000000000003",
            "--logo-uri",
            "ftp://example.com/logo.png",
        ])
        .assert_failure()
        .get_output()
        .stderr_lossy();

    assert!(output.contains("client-side validation failed: InvalidLogoURI"), "got:\n{output}");
}

#[casttest]
fn tip20_logo_set_validates_logo_uri_before_network_setup(cmd: _) {
    let output = cmd
        .cast_fuse()
        .args([
            "tip20",
            "logo-set",
            "0x0000000000000000000000000000000000000001",
            "ftp://example.com/logo.png",
        ])
        .assert_failure()
        .get_output()
        .stderr_lossy();

    assert!(output.contains("client-side validation failed: InvalidLogoURI"), "got:\n{output}");
}

#[casttest]
async fn channel_id_defaults(cmd: _) {
    let (_api, handle) =
        anvil::spawn(NodeConfig::test_tempo().with_hardfork(Some(TempoHardfork::T5.into()))).await;
    let provider = handle.http_provider();
    let chain_id = provider.get_chain_id().await.unwrap();

    let payer = address!("0000000000000000000000000000000000000101");
    let payee = address!("0000000000000000000000000000000000000202");
    let salt = B256::with_last_byte(0x42);
    let expected = keccak256(
        (
            payer,
            payee,
            Address::ZERO,
            PATH_USD_ADDRESS,
            salt,
            Address::ZERO,
            B256::ZERO,
            TIP20_CHANNEL_RESERVE_ADDRESS,
            U256::from(chain_id),
        )
            .abi_encode(),
    );

    cmd.args([
        "channel-id",
        &payer.to_string(),
        &payee.to_string(),
        &PATH_USD_ADDRESS.to_string(),
        &salt.to_string(),
        "--rpc-url",
        handle.http_endpoint().as_str(),
    ])
    .assert_success()
    .stdout_eq(format!("{expected:#x}\n"));
}

#[casttest]
fn tempo_options_reject_conflicting_network(prj: _, cmd: _) {
    prj.update_config(|config| {
        config.networks = foundry_evm_networks::NetworkVariant::Ethereum.into();
    });
    for command in ["access-list", "estimate", "send", "mktx", "call"] {
        cmd.cast_fuse()
            .current_dir(prj.root())
            .args([
                command,
                "0x0000000000000000000000000000000000000001",
                "--tempo.fee-token",
                "0x20c0000000000000000000000000000000000000",
                "--rpc-url",
                "http://127.0.0.1:1",
            ])
            .assert_failure()
            .stderr_eq(str![[r#"
Error: Tempo transaction options conflict with configured network `ethereum`

"#]]);
    }
}

#[casttest]
fn tempo_sessions_reject_conflicting_network(prj: _, cmd: _) {
    prj.update_config(|config| {
        config.networks = foundry_evm_networks::NetworkVariant::Ethereum.into();
    });
    for command in ["access-list", "estimate", "send", "mktx", "call"] {
        cmd.cast_fuse()
            .current_dir(prj.root())
            .args([
                command,
                "0x0000000000000000000000000000000000000001",
                "--tempo.session",
                "0x4444444444444444444444444444444444444444444444444444444444444444",
                "--rpc-url",
                "http://127.0.0.1:1",
            ])
            .assert_failure()
            .stderr_eq(str![[r#"
Error: Tempo transaction options conflict with configured network `ethereum`

"#]]);
    }
}

#[casttest]
async fn tempo_mktx_selects_network_without_tempo_options(prj: _, cmd: _) {
    let (_, handle) = anvil::spawn(NodeConfig::test_tempo().with_chain_id(Some(4217u64))).await;
    let rpc = handle.http_endpoint();
    for network in [
        None,
        Some(foundry_evm_networks::NetworkVariant::Tempo),
        Some(foundry_evm_networks::NetworkVariant::Ethereum),
    ] {
        prj.update_config(|config| {
            config.networks = network.map(Into::into).unwrap_or_default();
        });
        let expected = if network == Some(foundry_evm_networks::NetworkVariant::Ethereum) {
            str![[r#"
0x02[..]

"#]]
        } else {
            str![[r#"
0x76[..]

"#]]
        };
        cmd.cast_fuse()
            .current_dir(prj.root())
            .args([
                "mktx",
                "0x0000000000000000000000000000000000000001",
                "--private-key",
                "0xac0974bec39a17e36ba4a6b4d238ff944bacb478cbed5efcae784d7bf4f2ff80",
                "--rpc-url",
                &rpc,
            ])
            .assert_success()
            .stdout_eq(expected);
    }
}

// A local Tempo node runs on chain 31337; once Tempo is selected, fee tokens must resolve as they
// do on a canonical Tempo chain ID.
#[casttest]
async fn tempo_selected_network_ignores_local_chain_id(prj: _, cmd: _) {
    prj.update_config(|config| {
        config.networks = foundry_evm_networks::NetworkVariant::Tempo.into();
    });
    let private_key = "0xac0974bec39a17e36ba4a6b4d238ff944bacb478cbed5efcae784d7bf4f2ff80";
    let sponsor_key =
        "private-key://0x2a871d0798f97d79848a013d4936a73bf4cc922c825d33c1cf7073dff6d409c6";
    for chain_id in [Some(4217u64), None] {
        let (_, handle) = anvil::spawn(NodeConfig::test_tempo().with_chain_id(chain_id)).await;
        let rpc = handle.http_endpoint();
        let mktx = ["mktx", "0x0000000000000000000000000000000000000001", "--private-key"];

        cmd.cast_fuse()
            .current_dir(prj.root())
            .args(mktx)
            .args([private_key, "--rpc-url", &rpc])
            .assert_success()
            .stdout_eq(str![[r#"
0x76[..]

"#]])
            .stderr_eq(str![[r#"
Paying gas in AlphaUSD (0x20C0000000000000000000000000000000000001)

"#]]);

        cmd.cast_fuse()
            .current_dir(prj.root())
            .args(mktx)
            .args([private_key, "--rpc-url", &rpc])
            .args(["--tempo.sponsor", "0xa0Ee7A142d267C1f36714E4a8F75612F20a79720"])
            .args(["--tempo.sponsor-signer", sponsor_key])
            .assert_success()
            .stdout_eq(str![[r#"
0x76[..]

"#]])
            .stderr_eq(str![[r#"
Tempo sponsor: 0xa0Ee7A142d267C1f36714E4a8F75612F20a79720
Tempo fee token: 0x20C0000000000000000000000000000000000000
Tempo validity: after none, before none
Tempo sponsor digest: 0x[..]

"#]]);
    }
}

#[casttest]
fn tempo_zone_rejects_zero_amount(cmd: _) {
    for args in [
        vec!["tempo", "zone", "deposit", "--portal", "0x1111111111111111111111111111111111111111"],
        vec!["tempo", "zone", "withdraw", "--zone-id", "42", "--zone-chain-id", "1337"],
    ] {
        cmd.cast_fuse()
            .args(args)
            .args(["--amount", "0"])
            .assert_failure()
            .stdout_eq("")
            .stderr_eq(str![[r#"
Error: amount must be greater than zero

"#]]);
    }
}

#[casttest]
fn tempo_zone_rejects_callback_without_gas(cmd: _) {
    cmd.args([
        "tempo",
        "zone",
        "withdraw",
        "--zone-id",
        "7",
        "--zone-chain-id",
        "421700007",
        "--amount",
        "1",
        "--callback-data",
        "0x1234",
    ])
    .assert_failure()
    .stdout_eq("")
    .stderr_eq(str![[r#"
Error: --callback-data requires a nonzero --callback-gas-limit

"#]]);
}

#[casttest]
fn tempo_zone_rejects_invalid_org_reveal(cmd: _) {
    let withdraw = [
        "tempo",
        "zone",
        "withdraw",
        "--zone-id",
        "7",
        "--zone-chain-id",
        "421700007",
        "--amount",
        "1",
        "--reveal-org",
    ];
    cmd.args(withdraw).assert_failure().stdout_eq("").stderr_eq(str![[r#"
Error: --reveal-org requires a nonzero --callback-gas-limit

"#]]);

    cmd.cast_fuse()
        .args(withdraw)
        .args(["--callback-gas-limit", "1", "--reveal-to", "0x02"])
        .assert_failure()
        .stdout_eq("")
        .stderr_eq(str![[r#"
error: the argument '--reveal-org' cannot be used with '--reveal-to <REVEAL_TO>'
...
"#]]);
}

/// `--reveal-org` calls the T15 `requestWithdrawal` overload, while other withdrawals keep calling
/// the original one, which every zone has. The outbox is a stub that returns a zero fee.
#[casttest]
async fn tempo_zone_withdraw_reveals_org_only_on_request(cmd: _) {
    let (api, handle) = anvil::spawn(NodeConfig::test_tempo()).await;
    let rpc = handle.http_endpoint();
    let provider = handle.http_provider();
    let wallet = handle.dev_wallets().next().unwrap();
    let outbox = address!("0x1c00000000000000000000000000000000000002");
    // `return(0, 0x20)`.
    api.anvil_set_code(outbox, hex!("60206000f3").into()).await.unwrap();
    api.anvil_deal_tip20(wallet.address(), PATH_USD_ADDRESS, U256::from(1_000_000_000_000u64))
        .await
        .unwrap();

    let token = PATH_USD_ADDRESS.to_string();
    let to = Address::repeat_byte(0x11).to_string();
    let memo = B256::repeat_byte(0x22).to_string();
    let fallback = Address::repeat_byte(0x33).to_string();
    let request = [token.as_str(), &to, "1000", &memo, "500000", &fallback, "0x1234", "0x"];
    let signature = "requestWithdrawal(address,address,uint128,bytes32,uint64,address,bytes,bytes";
    for (flag, signature, reveal_org) in [
        (None, format!("{signature})"), None),
        (Some("--reveal-org"), format!("{signature},bool)"), Some("true")),
    ] {
        let hash = cmd
            .cast_fuse()
            .args(["tempo", "zone", "withdraw", "--zone-id", "7"])
            .args(["--zone-chain-id", &handle.config().get_chain_id().to_string()])
            .args(["--token", &token, "--to", &to, "--amount", "1000", "--memo", &memo])
            .args(["--callback-gas-limit", "500000", "--callback-data", "0x1234"])
            .args(["--fallback-recipient", &fallback, "--approve", "--rpc-url", &rpc])
            .args(["--private-key", &format!("0x{}", hex::encode(wallet.to_bytes()))])
            .args(flag)
            .assert_success()
            .get_output()
            .stdout_lossy();
        let tx =
            provider.get_transaction_by_hash(hash.trim().parse().unwrap()).await.unwrap().unwrap();
        assert_eq!(tx.to(), Some(outbox));
        cmd.cast_fuse()
            .args(["calldata", &signature])
            .args(request)
            .args(reveal_org)
            .assert_success()
            .stdout_eq(format!("{}\n", tx.input()));
    }
}

/// `--symmetric` deposits a TIP-1196 code from the zone RPC that the portal publishes, but only a
/// code whose tag commits to the recipient and memo on that zone, and fails before T15. The zone
/// RPC is a stub that issues one code for `recipient`, for another zone when asked for
/// `other_zone`.
#[casttest]
async fn tempo_zone_symmetric_deposit_checks_code(cmd: _) {
    let (_, t14) =
        anvil::spawn(NodeConfig::test_tempo().with_hardfork(Some(TempoHardfork::T14.into()))).await;
    let key = format!("0x{}", hex::encode(t14.dev_wallets().next().unwrap().to_bytes()));
    cmd.cast_fuse()
        .args(["tempo", "zone", "deposit", "--symmetric", "--amount", "1000"])
        .args(["--portal", &Address::repeat_byte(0x50).to_string()])
        .args(["--rpc-url", &t14.http_endpoint(), "--private-key", &key])
        .assert_failure()
        .stderr_eq(str![[r#"
Error: symmetric zone deposits require the Tempo T15 hardfork

"#]]);

    let (api, handle) =
        anvil::spawn(NodeConfig::test_tempo().with_hardfork(Some(TempoHardfork::T15.into()))).await;
    let rpc = handle.http_endpoint();
    let provider = handle.http_provider();
    let owner = handle.dev_accounts().next().unwrap();
    let wallet = handle.dev_wallets().nth(1).unwrap();
    let key = format!("0x{}", hex::encode(wallet.to_bytes()));
    api.anvil_deal_tip20(wallet.address(), PATH_USD_ADDRESS, U256::from(1_000_000_000_000u64))
        .await
        .unwrap();

    // Zone 1's chain ID on a generic parent chain.
    let zone_chain_id = (handle.config().get_chain_id() << 32) | 1;
    let recipient = Address::repeat_byte(0x11);
    let other_zone = Address::repeat_byte(0x13);
    let memo = B256::repeat_byte(0x22);
    let (c0, c1, blind) =
        (B256::repeat_byte(0xc0), B256::repeat_byte(0xc1), B256::repeat_byte(0xb1));
    let tag = keccak256(
        [
            b"tempo.zone.deposit.v1".as_slice(),
            &zone_chain_id.to_be_bytes(),
            blind.as_slice(),
            recipient.as_slice(),
            memo.as_slice(),
        ]
        .concat(),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let zone_rpc = format!("http://{}", listener.local_addr().unwrap());
    let app = axum::Router::new().route(
        "/",
        axum::routing::post(move |axum::Json(request): axum::Json<serde_json::Value>| async move {
            assert_eq!(request["method"], "zone_issueDepositCodes");
            let params = &request["params"][0];
            let mut fields = params.as_object().unwrap().keys().collect::<Vec<_>>();
            fields.sort();
            assert_eq!(fields, ["callerEntropy", "count", "memo", "recipient"]);
            assert_eq!((&params["count"], &params["memo"]), (&1.into(), &serde_json::json!(memo)));
            let other = params["recipient"] == serde_json::json!(other_zone);
            axum::Json(serde_json::json!({
                "jsonrpc": "2.0",
                "id": request["id"],
                "result": {
                    "zoneId": 1,
                    "chainId": zone_chain_id + u64::from(other),
                    "keyVersion": 3,
                    "expiresAt": 4_000_000_000u64,
                    "codes": [{ "c0": c0, "c1": c1, "tag": tag, "blind": blind }],
                },
            }))
        }),
    );
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let factory = IZoneFactory::new(ZONE_FACTORY_ADDRESS, &provider);
    let receipt = factory
        .createZone(IZoneFactory::CreateZoneParams {
            initialToken: PATH_USD_ADDRESS,
            accessMode: false,
            gatewayMode: false,
            allowedAccounts: vec![],
            zoneGateways: vec![],
            admin: owner,
            sequencers: vec![owner],
            threshold: 1,
            rpcUrl: zone_rpc.clone(),
        })
        .from(owner)
        .send()
        .await
        .unwrap()
        .get_receipt()
        .await
        .unwrap();
    assert!(receipt.status());
    let portal = ZonePortal::new(factory.zones(1).call().await.unwrap().portal, &provider);
    let (portal_arg, memo_arg) = (portal.address().to_string(), memo.to_string());
    let deposit = ["tempo", "zone", "deposit", "--symmetric", "--amount", "1000", "--approve"];
    let common =
        ["--portal", &portal_arg, "--memo", &memo_arg, "--rpc-url", &rpc, "--private-key", &key];

    for (to, error) in [
        (Address::repeat_byte(0x12), "that does not commit to the recipient and memo"),
        (other_zone, "for another zone"),
    ] {
        cmd.cast_fuse()
            .args(deposit)
            .args(common)
            .args(["--to", &to.to_string()])
            .assert_failure()
            .stderr_eq(format!("Error: zone RPC {zone_rpc} issued a deposit code {error}\n"));
    }
    assert_eq!(portal.depositCount().call().await.unwrap(), 0);

    cmd.cast_fuse()
        .args(deposit)
        .args(common)
        .args(["--to", &recipient.to_string()])
        .assert_success();
    let [(event, _)] = <[_; 1]>::try_from(
        portal.SymmetricDepositMade_filter().from_block(0).query().await.unwrap(),
    )
    .unwrap();
    assert_eq!((event.c0, event.c1, event.tag), (c0, c1, tag));
    assert_eq!((event.sender, event.tempoRefundRecipient), (wallet.address(), wallet.address()));
    assert_eq!((event.token, event.netAmount + event.fee), (PATH_USD_ADDRESS, 1000));
}

// TIP-1106: from T12 the nonce of an expiring nonce transaction is an opaque discriminator.
#[casttest]
async fn tempo_expiring_nonce_keeps_explicit_discriminator(cmd: _) {
    let (_, handle) =
        anvil::spawn(NodeConfig::test_tempo().with_hardfork(Some(TempoHardfork::T12.into()))).await;
    let rpc = handle.http_endpoint();
    let sender = handle.dev_accounts().next().unwrap().to_string();
    let valid_before =
        (SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs() + 25).to_string();

    // Every field but the nonce is pinned, so the two transactions are otherwise identical.
    let mut transactions = Vec::new();
    for nonce in ["7", "8"] {
        let raw = cmd
            .cast_fuse()
            .args([
                "mktx",
                "0x0000000000000000000000000000000000000001",
                "--nonce",
                nonce,
                "--tempo.expiring-nonce",
                "--tempo.valid-before",
                &valid_before,
                "--gas-limit",
                "100000",
                "--gas-price",
                "20000000000",
                "--priority-gas-price",
                "1",
                "--private-key",
                "0xac0974bec39a17e36ba4a6b4d238ff944bacb478cbed5efcae784d7bf4f2ff80",
                "--rpc-url",
                &rpc,
            ])
            .assert_success()
            .get_output()
            .stdout_lossy();
        let raw = raw.trim();
        let TempoTxEnvelope::AA(signed) =
            TempoTxEnvelope::decode_2718_exact(&hex::decode(raw).unwrap()).unwrap()
        else {
            panic!("expected a Tempo AA transaction");
        };
        transactions.push(signed.tx().clone());

        let hash = cmd
            .cast_fuse()
            .args(["publish", "--async", raw, "--rpc-url", &rpc])
            .assert_success()
            .get_output()
            .stdout_lossy();
        cmd.cast_fuse()
            .args(["receipt", hash.trim(), "status", "--rpc-url", &rpc])
            .assert_success()
            .stdout_eq(str![[r#"
true

"#]]);
    }

    let [mut first, second] = <[_; 2]>::try_from(transactions).unwrap();
    assert_eq!((first.nonce, second.nonce), (7, 8));
    assert_eq!(first.nonce_key, U256::MAX);
    first.nonce = second.nonce;
    assert_eq!(first, second);

    // The discriminator never touches nonce state.
    cmd.cast_fuse().args(["nonce", &sender, "--rpc-url", &rpc]).assert_success().stdout_eq(str![[
        r#"
0

"#
    ]]);
}

#[casttest]
async fn tempo_expiring_nonce_discriminator_requires_t12(cmd: _) {
    let (_, t11) =
        anvil::spawn(NodeConfig::test_tempo().with_hardfork(Some(TempoHardfork::T11.into()))).await;
    let (_, t12) =
        anvil::spawn(NodeConfig::test_tempo().with_hardfork(Some(TempoHardfork::T12.into()))).await;
    let mktx = [
        "mktx",
        "0x0000000000000000000000000000000000000001",
        "--nonce",
        "7",
        "--tempo.expires",
        "20",
        "--gas-limit",
        "100000",
        "--private-key",
        "0xac0974bec39a17e36ba4a6b4d238ff944bacb478cbed5efcae784d7bf4f2ff80",
        "--rpc-url",
    ];

    // Cast does not build a discriminator for a chain that is known to reject it.
    cmd.cast_fuse()
        .args(mktx)
        .arg(t11.http_endpoint())
        .assert_failure()
        .stdout_eq("")
        .stderr_eq(str![[r#"
Error: expiring nonce transactions must use nonce 0 before the Tempo T12 hardfork, got nonce 7; non-zero expiring nonce discriminators (TIP-1106) are not active on this chain

"#]]);

    // The node enforces the same rule for a transaction that was built for T12.
    let raw = cmd
        .cast_fuse()
        .args(mktx)
        .arg(t12.http_endpoint())
        .assert_success()
        .get_output()
        .stdout_lossy();
    cmd.cast_fuse()
        .args(["publish", raw.trim(), "--rpc-url", &t11.http_endpoint()])
        .assert_failure()
        .stdout_eq("")
        .stderr_eq(str![[r#"
Error: server returned an error response: error code -32603: tempo transaction error: expiring nonce transaction must have nonce == 0 before T12

"#]]);
}

/// Returns the address and private key of the dev account at `index`.
fn dev_account(handle: &anvil::NodeHandle, index: usize) -> (Address, String) {
    let wallet = handle.dev_wallets().nth(index).unwrap();
    (wallet.address(), hex::encode_prefixed(wallet.credential().to_bytes()))
}

/// Creates a TIP-20 token administered by the first dev account and returns its address.
async fn create_role_test_token(
    cmd: &mut foundry_test_utils::TestCommand,
    handle: &anvil::NodeHandle,
) -> Address {
    let (admin, admin_pk) = dev_account(handle, 0);
    let salt = B256::with_last_byte(1);
    cmd.cast_fuse()
        .args([
            "tip20",
            "create",
            "Role Test",
            "ROLE",
            "USD",
            &PATH_USD_ADDRESS.to_string(),
            &admin.to_string(),
            &salt.to_string(),
            "--private-key",
            &admin_pk,
            "--rpc-url",
            &handle.http_endpoint(),
        ])
        .assert_success();
    ITIP20Factory::new(TIP20_FACTORY_ADDRESS, handle.http_provider())
        .getTokenAddress(admin, salt)
        .call()
        .await
        .unwrap()
}

/// Expected `cast --json tip20 has-role` output.
fn has_role_json(
    token: Address,
    role: B256,
    role_name: Option<&str>,
    account: Address,
    has_role: bool,
) -> String {
    serde_json::json!({
        "schema_version": 1,
        "success": true,
        "data": {
            "token": token.to_string(),
            "role": role.to_string(),
            "role_name": role_name,
            "account": account.to_string(),
            "has_role": has_role,
        },
        "errors": [],
        "warnings": [],
    })
    .to_string()
}

// A freshly created token only assigns `DEFAULT_ADMIN_ROLE`, so minting is gated on granting
// `ISSUER_ROLE` and stops working again once the role is revoked.
#[casttest]
async fn tip20_issuer_role_grant_and_revoke_gate_minting(cmd: _) {
    let (_, handle) =
        anvil::spawn(NodeConfig::test_tempo().with_hardfork(Some(TempoHardfork::T12.into()))).await;
    let rpc = handle.http_endpoint();
    let provider = handle.http_provider();
    let (admin, admin_pk) = dev_account(&handle, 0);
    let token = create_role_test_token(&mut cmd, &handle).await;
    let token_arg = token.to_string();
    let admin_arg = admin.to_string();
    let tip20 = ITIP20::new(token, &provider);
    let issuer_role = tip20.ISSUER_ROLE().call().await.unwrap();

    cmd.cast_fuse()
        .args(["tip20", "has-role", &token_arg, "admin", &admin_arg, "--rpc-url", &rpc])
        .assert_success()
        .stdout_eq(str![[r#"
Token:    0x20c000000000000000000000A3C1274aaDd82e4D
Role:     DEFAULT_ADMIN_ROLE (0x0000000000000000000000000000000000000000000000000000000000000000)
Account:  0xf39Fd6e51aad88F6F4ce6aB8827279cffFb92266
Has role: true

"#]]);
    cmd.cast_fuse()
        .args(["--json", "tip20", "has-role", &token_arg, "issuer", &admin_arg, "--rpc-url", &rpc])
        .assert_json_stdout(has_role_json(token, issuer_role, Some("ISSUER_ROLE"), admin, false));

    let mint = ["erc20", "mint", &token_arg, &admin_arg, "1000", "--private-key", &admin_pk];
    cmd.cast_fuse().args(mint).args(["--rpc-url", &rpc]).assert_failure().stderr_eq(str![[r#"
Error: Failed to estimate gas: server returned an error response: error code 3: execution reverted: custom error 0x82b42900, data: "0x82b42900": Unauthorized

"#]]);

    cmd.cast_fuse()
        .args(["tip20", "grant-role", &token_arg, "issuer", &admin_arg, "--private-key", &admin_pk])
        .args(["--rpc-url", &rpc])
        .assert_success();
    cmd.cast_fuse()
        .args(["--json", "tip20", "has-role", &token_arg, "ISSUER_ROLE", &admin_arg])
        .args(["--rpc-url", &rpc])
        .assert_json_stdout(has_role_json(token, issuer_role, Some("ISSUER_ROLE"), admin, true));

    cmd.cast_fuse().args(mint).args(["--rpc-url", &rpc]).assert_success();
    assert_eq!(tip20.balanceOf(admin).call().await.unwrap(), U256::from(1000));

    cmd.cast_fuse()
        .args([
            "tip20",
            "revoke-role",
            &token_arg,
            "issuer",
            &admin_arg,
            "--private-key",
            &admin_pk,
        ])
        .args(["--rpc-url", &rpc])
        .assert_success();
    cmd.cast_fuse()
        .args(["--json", "tip20", "has-role", &token_arg, "issuer", &admin_arg, "--rpc-url", &rpc])
        .assert_json_stdout(has_role_json(token, issuer_role, Some("ISSUER_ROLE"), admin, false));
    cmd.cast_fuse().args(mint).args(["--rpc-url", &rpc]).assert_failure();
    assert_eq!(tip20.balanceOf(admin).call().await.unwrap(), U256::from(1000));
}

// T12 activates TIP-1006 `burnAt`, which only accounts holding `BURN_AT_ROLE` may call.
#[casttest]
async fn tip20_burn_at_role_enables_burn_at_on_t12(cmd: _) {
    let (_, handle) =
        anvil::spawn(NodeConfig::test_tempo().with_hardfork(Some(TempoHardfork::T12.into()))).await;
    let rpc = handle.http_endpoint();
    let provider = handle.http_provider();
    let (admin, admin_pk) = dev_account(&handle, 0);
    let (burner, burner_pk) = dev_account(&handle, 1);
    let holder = handle.dev_accounts().nth(2).unwrap();
    let token = create_role_test_token(&mut cmd, &handle).await;
    let token_arg = token.to_string();
    let burner_arg = burner.to_string();
    let holder_arg = holder.to_string();
    let tip20 = ITIP20::new(token, &provider);
    let burn_at_role = tip20.BURN_AT_ROLE().call().await.unwrap();

    cmd.cast_fuse()
        .args(["tip20", "grant-role", &token_arg, "issuer", &admin.to_string()])
        .args(["--private-key", &admin_pk, "--rpc-url", &rpc])
        .assert_success();
    cmd.cast_fuse()
        .args(["erc20", "mint", &token_arg, &holder_arg, "1000"])
        .args(["--private-key", &admin_pk, "--rpc-url", &rpc])
        .assert_success();

    let burn_at = ["send", &token_arg, "burnAt(address,uint256)", &holder_arg, "400"];
    cmd.cast_fuse()
        .args(burn_at)
        .args(["--private-key", &burner_pk, "--rpc-url", &rpc])
        .assert_failure()
        .stderr_eq(str![[r#"
Error: Failed to estimate gas: server returned an error response: error code 3: execution reverted: custom error 0x82b42900, data: "0x82b42900": Unauthorized

"#]]);

    cmd.cast_fuse()
        .args(["tip20", "grant-role", &token_arg, "burn-at", &burner_arg])
        .args(["--private-key", &admin_pk, "--rpc-url", &rpc])
        .assert_success();
    cmd.cast_fuse()
        .args([
            "--json",
            "tip20",
            "has-role",
            &token_arg,
            "burn-at",
            &burner_arg,
            "--rpc-url",
            &rpc,
        ])
        .assert_json_stdout(has_role_json(token, burn_at_role, Some("BURN_AT_ROLE"), burner, true));

    cmd.cast_fuse()
        .args(burn_at)
        .args(["--private-key", &burner_pk, "--rpc-url", &rpc])
        .assert_success();
    assert_eq!(tip20.balanceOf(holder).call().await.unwrap(), U256::from(600));
    assert_eq!(tip20.totalSupply().call().await.unwrap(), U256::from(600));
}

// Role updates are rejected before a transaction is sent when the sender does not hold the
// role's admin role, including an admin role reconfigured to a role the precompile does not name.
#[casttest]
async fn tip20_role_updates_require_role_admin(cmd: _) {
    let (_, handle) =
        anvil::spawn(NodeConfig::test_tempo().with_hardfork(Some(TempoHardfork::T12.into()))).await;
    let rpc = handle.http_endpoint();
    let provider = handle.http_provider();
    let (admin, admin_pk) = dev_account(&handle, 0);
    let (delegate, delegate_pk) = dev_account(&handle, 1);
    let token = create_role_test_token(&mut cmd, &handle).await;
    let token_arg = token.to_string();
    let admin_arg = admin.to_string();
    let delegate_arg = delegate.to_string();
    let issuer_role = keccak256("ISSUER_ROLE");
    let issuer_admin_role = B256::with_last_byte(0xab);
    let issuer_admin_role_arg = issuer_admin_role.to_string();

    cmd.cast_fuse()
        .args(["tip20", "grant-role", &token_arg, "issuer", &delegate_arg])
        .args(["--private-key", &delegate_pk, "--rpc-url", &rpc])
        .assert_failure()
        .stderr_eq(str![[r#"
Error: 0x70997970C51812dc3A010C7d01b50e0d17dc79C8 cannot grant ISSUER_ROLE on TIP-20 token 0x20c000000000000000000000A3C1274aaDd82e4D: it does not hold DEFAULT_ADMIN_ROLE, the role's admin role

"#]]);
    cmd.cast_fuse()
        .args(["tip20", "revoke-role", &token_arg, "admin", &admin_arg])
        .args(["--private-key", &delegate_pk, "--rpc-url", &rpc])
        .assert_failure()
        .stderr_eq(str![[r#"
Error: 0x70997970C51812dc3A010C7d01b50e0d17dc79C8 cannot revoke DEFAULT_ADMIN_ROLE on TIP-20 token 0x20c000000000000000000000A3C1274aaDd82e4D: it does not hold DEFAULT_ADMIN_ROLE, the role's admin role

"#]]);
    assert_eq!(provider.get_transaction_count(delegate).await.unwrap(), 0);

    let set_role_admin = TransactionRequest::default()
        .from(admin)
        .to(token)
        .with_input(
            IRolesAuth::new(token, &provider)
                .setRoleAdmin(issuer_role, issuer_admin_role)
                .calldata()
                .clone(),
        )
        .with_gas_limit(10_000_000);
    let receipt = provider
        .send_transaction(WithOtherFields::new(set_role_admin))
        .await
        .unwrap()
        .get_receipt()
        .await
        .unwrap();
    assert!(receipt.status(), "setRoleAdmin should succeed");

    cmd.cast_fuse()
        .args(["tip20", "grant-role", &token_arg, "issuer", &admin_arg])
        .args(["--private-key", &admin_pk, "--rpc-url", &rpc])
        .assert_failure()
        .stderr_eq(str![[r#"
Error: 0xf39Fd6e51aad88F6F4ce6aB8827279cffFb92266 cannot grant ISSUER_ROLE on TIP-20 token 0x20c000000000000000000000A3C1274aaDd82e4D: it does not hold 0x00000000000000000000000000000000000000000000000000000000000000ab, the role's admin role

"#]]);

    cmd.cast_fuse()
        .args(["tip20", "grant-role", &token_arg, &issuer_admin_role_arg, &delegate_arg])
        .args(["--private-key", &admin_pk, "--rpc-url", &rpc])
        .assert_success();
    cmd.cast_fuse()
        .args(["tip20", "has-role", &token_arg, &issuer_admin_role_arg, &delegate_arg])
        .args(["--rpc-url", &rpc])
        .assert_success()
        .stdout_eq(str![[r#"
Token:    0x20c000000000000000000000A3C1274aaDd82e4D
Role:     0x00000000000000000000000000000000000000000000000000000000000000ab
Account:  0x70997970C51812dc3A010C7d01b50e0d17dc79C8
Has role: true

"#]]);

    cmd.cast_fuse()
        .args(["tip20", "grant-role", &token_arg, "issuer", &admin_arg])
        .args(["--private-key", &delegate_pk, "--rpc-url", &rpc])
        .assert_success();
    cmd.cast_fuse()
        .args(["--json", "tip20", "has-role", &token_arg, "issuer", &admin_arg, "--rpc-url", &rpc])
        .assert_json_stdout(has_role_json(token, issuer_role, Some("ISSUER_ROLE"), admin, true));
}

// Roles are plain hashes, so `BURN_AT_ROLE` can be granted ahead of T12 even though the `burnAt`
// selector it guards is not active yet.
#[casttest]
async fn tip20_burn_at_role_can_be_granted_before_t12(cmd: _) {
    let (_, handle) =
        anvil::spawn(NodeConfig::test_tempo().with_hardfork(Some(TempoHardfork::T11.into()))).await;
    let rpc = handle.http_endpoint();
    let (_, admin_pk) = dev_account(&handle, 0);
    let (burner, burner_pk) = dev_account(&handle, 1);
    let holder = handle.dev_accounts().nth(2).unwrap();
    let token = create_role_test_token(&mut cmd, &handle).await;
    let token_arg = token.to_string();
    let burner_arg = burner.to_string();
    let burn_at_role = keccak256("BURN_AT_ROLE");

    cmd.cast_fuse()
        .args(["tip20", "grant-role", &token_arg, "burn-at", &burner_arg])
        .args(["--private-key", &admin_pk, "--rpc-url", &rpc])
        .assert_success();
    cmd.cast_fuse()
        .args([
            "--json",
            "tip20",
            "has-role",
            &token_arg,
            "burn-at",
            &burner_arg,
            "--rpc-url",
            &rpc,
        ])
        .assert_json_stdout(has_role_json(token, burn_at_role, Some("BURN_AT_ROLE"), burner, true));

    cmd.cast_fuse()
        .args(["send", &token_arg, "burnAt(address,uint256)", &holder.to_string(), "1"])
        .args(["--private-key", &burner_pk, "--rpc-url", &rpc])
        .assert_failure()
        .stderr_eq(str![[r#"
Error: Failed to estimate gas: server returned an error response: error code 3: execution reverted: custom error 0xaa4bc69a: 9803f21600000000000000000000000000000000000000000000000000000000, data: "0xaa4bc69a9803f21600000000000000000000000000000000000000000000000000000000": UnknownFunctionSelector(0x9803f216)

"#]]);
}

#[casttest]
fn tip20_role_commands_reject_unknown_role_names(cmd: _) {
    cmd.cast_fuse()
        .args(["tip20", "has-role", &PATH_USD_ADDRESS.to_string(), "minter"])
        .arg("0x0000000000000000000000000000000000000001")
        .assert_failure()
        .stderr_eq(str![[r#"
error: invalid value 'minter' for '<ROLE>': unknown TIP-20 role `minter`; expected one of admin, issuer, pause, unpause, burn-blocked, burn-at, or a 32-byte role hash

For more information, try '--help'.

"#]]);
}

/// Returns a protocol-lane Tempo transaction with `nonce` that pays its fees in PathUSD.
async fn t14_tempo_tx(
    provider: &impl Provider<AnyNetwork>,
    nonce: u64,
    calls: Vec<Call>,
) -> TempoTransaction {
    let base_fee = provider.get_gas_price().await.unwrap();
    TempoTransaction {
        chain_id: provider.get_chain_id().await.unwrap(),
        fee_token: Some(ALPHA_USD_ADDRESS),
        max_priority_fee_per_gas: base_fee / 10,
        max_fee_per_gas: base_fee * 2,
        gas_limit: 5_000_000,
        calls,
        nonce,
        ..Default::default()
    }
}

/// Returns the approval of every owner of `config` whose key is in `owners` over `tx` for the
/// configurable `account`.
async fn configurable_account_signature(
    account: Address,
    config: &ConfigurableAccountConfig,
    owners: &[PrivateKeySigner],
    tx: &TempoTransaction,
) -> TempoSignature {
    let digest = configurable_account_digest(tx.signature_hash(), account, config.version);
    let mut signatures = Vec::new();
    for owner in &config.owners {
        if let Some(key) = owners.iter().find(|key| key.address() == owner.owner) {
            signatures.push(PrimitiveSignature::Secp256k1(key.sign_hash(&digest).await.unwrap()));
        }
    }
    TempoSignature::ConfigurableAccount(
        ConfigurableAccountSignature::try_new(account, config.clone(), signatures).unwrap(),
    )
}

/// Returns `config`'s owners as `IConfigurableAccount` encodes them.
fn abi_owners(
    config: &ConfigurableAccountConfig,
) -> Vec<IConfigurableAccount::ConfigurableAccountOwner> {
    config
        .owners
        .iter()
        .map(|owner| IConfigurableAccount::ConfigurableAccountOwner {
            owner: owner.owner,
            weight: owner.weight,
        })
        .collect()
}

/// `cast run` forks a T14 node at the parent of each `0x05` transaction of a configurable account,
/// replays the block up to it, and reproduces the status and gas the node charged: the
/// transaction that registers the account, its `updateConfig`, and a later transaction that the
/// updated owners authorize. The last two read the configuration commitment, which the account
/// extension stores, from the fork. The node is a local Anvil T14 node so the test controls the
/// account's owners; `tempo_t14_configurable_account_run_moderato_fork_matches_receipt` replays
/// transactions that Moderato executed.
#[casttest]
async fn tempo_t14_configurable_account_run_fork_replay_matches_node(cmd: _) {
    let (api, handle) =
        anvil::spawn(NodeConfig::test_tempo().with_hardfork(Some(TempoHardfork::T14.into()))).await;
    let provider = handle.http_provider();
    let rpc = handle.http_endpoint();
    let sender = handle.dev_wallets().next().unwrap();

    let owners =
        [0x11, 0x22].map(|byte| PrivateKeySigner::from_bytes(&B256::repeat_byte(byte)).unwrap());
    let mut config = ConfigurableAccountConfig {
        salt: B256::repeat_byte(0x5a),
        version: 0,
        threshold: 2,
        owners: owners
            .iter()
            .map(|key| ConfigurableAccountOwner { owner: key.address(), weight: 1 })
            .collect(),
    };
    config.owners.sort_by_key(|owner| owner.owner);
    let account = config.derive_account().unwrap();
    api.anvil_deal_tip20(account, ALPHA_USD_ADDRESS, U256::from(1_000_000_000_000u64))
        .await
        .unwrap();

    let call = |to: Address, input: Vec<u8>| Call {
        to: to.into(),
        value: U256::ZERO,
        input: input.into(),
    };
    let get_commitment = IConfigurableAccount::getConfigCommitmentCall { account }.abi_encode();
    let target = Address::repeat_byte(0x73);

    // A primitive transaction precedes the registration in its block, so replay has to run it
    // first. The registration batch calls the same target twice, which T14 charges as one cold
    // access.
    api.anvil_set_auto_mine(false).await.unwrap();
    let tx = t14_tempo_tx(&provider, 0, vec![call(target, vec![])]).await;
    let signature = sender.sign_hash(&tx.signature_hash()).await.unwrap();
    let primitive = *provider
        .send_raw_transaction(&TempoTxEnvelope::AA(tx.into_signed(signature.into())).encoded_2718())
        .await
        .unwrap()
        .tx_hash();
    let tx = t14_tempo_tx(
        &provider,
        0,
        vec![
            call(CONFIGURABLE_ACCOUNT_ADDRESS, get_commitment),
            call(target, vec![]),
            call(target, vec![]),
        ],
    )
    .await;
    let signature = configurable_account_signature(account, &config, &owners, &tx).await;
    let registration = *provider
        .send_raw_transaction(&TempoTxEnvelope::AA(tx.into_signed(signature)).encoded_2718())
        .await
        .unwrap()
        .tx_hash();
    api.evm_mine(None).await.unwrap();
    api.anvil_set_auto_mine(true).await.unwrap();
    let primitive = provider.get_transaction_receipt(primitive).await.unwrap().unwrap();
    let registered = provider.get_transaction_receipt(registration).await.unwrap().unwrap();
    assert_eq!(registered.block_number, primitive.block_number);
    assert_eq!(registered.transaction_index, Some(1));

    // The registered account rotates its owners to threshold one over keys `0x22..22` and
    // `0x44..44`, then key `0x44..44` alone authorizes a transaction, each in a later block.
    let keys =
        [0x22, 0x44].map(|byte| PrivateKeySigner::from_bytes(&B256::repeat_byte(byte)).unwrap());
    let mut rotated = ConfigurableAccountConfig {
        salt: config.salt,
        version: 1,
        threshold: 1,
        owners: keys
            .iter()
            .map(|key| ConfigurableAccountOwner { owner: key.address(), weight: 1 })
            .collect(),
    };
    rotated.owners.sort_by_key(|owner| owner.owner);
    let update = IConfigurableAccount::updateConfigCall {
        current: IConfigurableAccount::ConfigurableAccountConfig {
            salt: config.salt,
            version: config.version,
            threshold: config.threshold,
            owners: abi_owners(&config),
        },
        threshold: rotated.threshold,
        owners: abi_owners(&rotated),
    };
    let tx = t14_tempo_tx(
        &provider,
        1,
        vec![call(CONFIGURABLE_ACCOUNT_ADDRESS, update.abi_encode()), call(target, vec![])],
    )
    .await;
    let signature = configurable_account_signature(account, &config, &owners, &tx).await;
    let update = provider
        .send_raw_transaction(&TempoTxEnvelope::AA(tx.into_signed(signature)).encoded_2718())
        .await
        .unwrap()
        .get_receipt()
        .await
        .unwrap()
        .transaction_hash();
    let get_commitment = IConfigurableAccount::getConfigCommitmentCall { account }.abi_encode();
    let tx = t14_tempo_tx(
        &provider,
        2,
        vec![call(CONFIGURABLE_ACCOUNT_ADDRESS, get_commitment), call(target, vec![])],
    )
    .await;
    let signature = configurable_account_signature(account, &rotated, &keys[1..], &tx).await;
    let rotated_tx = provider
        .send_raw_transaction(&TempoTxEnvelope::AA(tx.into_signed(signature)).encoded_2718())
        .await
        .unwrap()
        .get_receipt()
        .await
        .unwrap()
        .transaction_hash();

    // Replay forks at each transaction's parent block. The account is unregistered at the
    // registration's parent and registered with its commitment at the others'.
    for hash in [registration, update, rotated_tx] {
        let receipt = provider.get_transaction_receipt(hash).await.unwrap().unwrap();
        assert!(receipt.status(), "{receipt:?}");
        assert_eq!(receipt.from, account);
        let raw = provider.get_raw_transaction_by_hash(hash).await.unwrap().unwrap();
        let TempoTxEnvelope::AA(signed) = TempoTxEnvelope::decode_2718_exact(&raw).unwrap() else {
            panic!("expected a Tempo transaction");
        };
        assert!(signed.signature().is_configurable_account());

        cmd.cast_fuse();
        cmd.env("FOUNDRY_HARDFORK", "tempo:T14");
        let output = cmd
            .args(["run", &hash.to_string(), "--rpc-url", &rpc])
            .assert_success()
            .stdout_eq(str![[r#"
...
Transaction successfully executed.
[GAS]

"#]]);
        // The snapshot redacts gas, which must match the node's.
        let stdout = output.get_output().stdout_lossy();
        let gas = stdout.lines().find_map(|line| line.strip_prefix("Gas used: ")?.parse().ok());
        assert_eq!(gas, Some(receipt.gas_used), "replayed {hash}:\n{stdout}");
    }
}

/// `cast run` replays `0x05` transactions that Moderato executed under T14 with the status and gas
/// in their receipts, selecting T14 from the block timestamp. Account
/// `0x800bc40f66919760de7b61c455ea5fa964fbb893` registers with its first transaction, a TIP-20
/// transfer, and calls `updateConfig` in the next block. Neither is the first transaction of its
/// block, so replay runs the transactions before it.
#[casttest]
async fn tempo_t14_configurable_account_run_moderato_fork_matches_receipt(cmd: _) {
    let rpc = next_tempo_testnet_rpc_endpoint();
    let provider = ProviderBuilder::<AnyNetwork>::new(&rpc).build().unwrap();
    let account = address!("0x800bc40f66919760de7b61c455ea5fa964fbb893");
    for (hash, nonce) in [
        (b256!("0x0e72123fb7034cab90afdf5a3e68ed0c10910eb0d5c416156aa254d9706486da"), 0),
        (b256!("0x9d27c73c01412c1f0619c5389ad5257bdeccaeb2d8219d262bb84e5ab2866061"), 1),
    ] {
        let receipt = provider.get_transaction_receipt(hash).await.unwrap().unwrap();
        assert!(receipt.status(), "{receipt:?}");
        assert_eq!(receipt.from, account);
        assert_ne!(receipt.transaction_index, Some(0));
        let raw = provider.get_raw_transaction_by_hash(hash).await.unwrap().unwrap();
        let TempoTxEnvelope::AA(signed) = TempoTxEnvelope::decode_2718_exact(&raw).unwrap() else {
            panic!("expected a Tempo transaction");
        };
        assert!(signed.signature().is_configurable_account());
        assert_eq!(signed.tx().nonce, nonce);

        // Moderato returns block access lists, from which replay would read the prestate
        // instead of running the transactions before this one; `--no-bal` makes it run them.
        cmd.cast_fuse();
        let output = cmd
            .args(["run", &hash.to_string(), "--rpc-url", &rpc, "--no-bal"])
            .assert_success()
            .stderr_eq(str![[r#"
...
Executing previous transactions from the block.
...

"#]])
            .stdout_eq(str![[r#"
...
Transaction successfully executed.
[GAS]

"#]]);
        // The snapshot redacts gas, which must match the node's.
        let stdout = output.get_output().stdout_lossy();
        let gas = stdout.lines().find_map(|line| line.strip_prefix("Gas used: ")?.parse().ok());
        assert_eq!(gas, Some(receipt.gas_used), "replayed {hash}:\n{stdout}");
    }
}

// From T14 a sponsored transaction pays to load its fee payer's account, which checks the fee
// payer's root key, so its gas estimate must include that access. Before T14 it must not.
#[casttest]
async fn tempo_sponsored_send_estimate_covers_fee_payer_access(cmd: _) {
    for hardfork in [TempoHardfork::T13, TempoHardfork::T14] {
        let (_, handle) =
            anvil::spawn(NodeConfig::test_tempo().with_hardfork(Some(hardfork.into()))).await;
        let rpc = handle.http_endpoint();
        let wallets = handle.dev_wallets().take(2).collect::<Vec<_>>();
        let sponsor_key =
            format!("private-key://{}", hex::encode_prefixed(wallets[1].credential().to_bytes()));

        let receipt = cmd
            .cast_fuse()
            .args([
                "send",
                "0x7373737373737373737373737373737373737373",
                "--private-key",
                &hex::encode_prefixed(wallets[0].credential().to_bytes()),
                "--tempo.sponsor",
                &wallets[1].address().to_string(),
                "--tempo.sponsor-signer",
                &sponsor_key,
                "--json",
                "--rpc-url",
                &rpc,
            ])
            .assert_success()
            .get_output()
            .stdout_lossy();
        let hash = serde_json::from_str::<serde_json::Value>(&receipt).unwrap()["transactionHash"]
            .as_str()
            .unwrap()
            .parse::<B256>()
            .unwrap();

        let provider = handle.http_provider();
        let receipt = provider.get_transaction_receipt(hash).await.unwrap().unwrap();
        assert!(receipt.status(), "{hardfork:?}: {receipt:?}");
        let raw = provider.get_raw_transaction_by_hash(hash).await.unwrap().unwrap();
        let TempoTxEnvelope::AA(signed) = TempoTxEnvelope::decode_2718_exact(&raw).unwrap() else {
            panic!("expected a Tempo transaction");
        };
        assert!(signed.tx().fee_payer_signature.is_some());
        assert_eq!(signed.tx().gas_limit, receipt.gas_used, "{hardfork:?}");
    }
}

/// Transactions on a Tempo 2D nonce lane take the lane's own nonce, not the protocol nonce, for
/// an EOA, an access key and a configurable account sender.
#[casttest]
async fn tempo_nonce_key_lane_uses_lane_nonce(cmd: _) {
    let (_, handle) =
        anvil::spawn(NodeConfig::test_tempo().with_hardfork(Some(TempoHardfork::T14.into()))).await;
    let rpc = handle.http_endpoint();
    let target = Address::repeat_byte(0x73).to_string();
    let (eoa, eoa_key) = dev_account(&handle, 0);
    let (root, root_key) = dev_account(&handle, 1);
    let (account, account_key) = dev_account(&handle, 2);
    let access_key = PrivateKeySigner::from_bytes(&B256::repeat_byte(0x51)).unwrap();
    let owner = PrivateKeySigner::from_bytes(&B256::repeat_byte(0x52)).unwrap();

    // Each sender's first transaction advances its protocol nonce to 1, so a lane nonce taken
    // from it is 1 instead of 0.
    cmd.cast_fuse()
        .args(["send", &target, "--private-key", &eoa_key, "--rpc-url", &rpc])
        .assert_success();
    cmd.cast_fuse()
        .args(["keychain", "authorize", &access_key.address().to_string()])
        .args(["--private-key", &root_key, "--rpc-url", &rpc])
        .assert_success();
    cmd.cast_fuse()
        .args(["wallet", "upgrade", "--owner", &owner.address().to_string(), "--threshold", "1"])
        .args(["--private-key", &account_key, "--rpc-url", &rpc, "--force"])
        .assert_success();

    let access_key = hex::encode_prefixed(access_key.to_bytes());
    let owner = hex::encode_prefixed(owner.to_bytes());
    let (eoa, root, account) = (eoa.to_string(), root.to_string(), account.to_string());
    let senders: [(&str, &[&str]); 3] = [
        (&eoa, &["--private-key", &eoa_key]),
        (&root, &["--tempo.access-key", &access_key, "--tempo.root-account", &root]),
        (&account, &["--from", &account, "--private-key", &owner]),
    ];
    for (sender, signer) in senders {
        // Without the lane nonce the first transaction is never mined, so time out early.
        for command in [&["send", &target][..], &["batch-send", "--call", &target]] {
            cmd.cast_fuse()
                .args(command)
                .args(signer)
                .args(["--tempo.nonce-key", "42", "--timeout", "10", "--rpc-url", &rpc])
                .assert_success();
        }

        cmd.cast_fuse()
            .args(["call", &NONCE_PRECOMPILE_ADDRESS.to_string()])
            .args(["getNonce(address,uint256)(uint64)", sender, "42", "--rpc-url", &rpc])
            .assert_success()
            .stdout_eq(str![[r#"
2

"#]]);
        cmd.cast_fuse().args(["nonce", sender, "--rpc-url", &rpc]).assert_success().stdout_eq(
            str![[r#"
1

"#]],
        );
    }
}

/// `--auth` on a Tempo nonce lane or expiring nonce transaction is carried in the AA
/// authorization list and signed with the sender's protocol nonce, which these transactions do
/// not bump.
#[casttest]
async fn tempo_nonce_key_auth_uses_protocol_nonce(cmd: _) {
    let (_, handle) = anvil::spawn(NodeConfig::test_tempo()).await;
    let rpc = handle.http_endpoint();
    let (sender, key) = dev_account(&handle, 0);
    let sender = sender.to_string();

    // A protocol nonce of 3 differs from both the lane nonce plus one and itself plus one.
    for _ in 0..3 {
        cmd.cast_fuse()
            .args(["send", &Address::repeat_byte(0x73).to_string(), "--private-key", &key])
            .args(["--rpc-url", &rpc])
            .assert_success();
    }

    let cases: [(&str, &[&str], _); 2] = [
        (
            "0x00000000000000000000000000000000000000aa",
            &["--tempo.nonce-key", "42"],
            str![[r#"
0xef010000000000000000000000000000000000000000aa

"#]],
        ),
        (
            "0x00000000000000000000000000000000000000bb",
            &["--tempo.expires", "20"],
            str![[r#"
0xef010000000000000000000000000000000000000000bb

"#]],
        ),
    ];
    for (delegate, nonce_args, code) in cases {
        cmd.cast_fuse()
            .args(["send", &sender, "--auth", delegate, "--private-key", &key, "--force"])
            .args(nonce_args)
            .args(["--rpc-url", &rpc])
            .assert_success();
        cmd.cast_fuse().args(["code", &sender, "--rpc-url", &rpc]).assert_success().stdout_eq(code);
    }
}

/// Before T1 the expiring nonce key is an ordinary lane, so its nonce comes from the Nonce Manager.
#[casttest]
async fn tempo_t0_expiring_nonce_key_uses_lane_nonce(cmd: _) {
    let (_, handle) =
        anvil::spawn(NodeConfig::test_tempo().with_hardfork(Some(TempoHardfork::T0.into()))).await;
    let rpc = handle.http_endpoint();
    let (sender, key) = dev_account(&handle, 0);
    let nonce_key = U256::MAX.to_string();
    let send = ["send", "0x7373737373737373737373737373737373737373", "--private-key", &key];

    // The first transaction advances the lane to 1; the second only mines with that nonce.
    cmd.cast_fuse()
        .args(send)
        .args(["--tempo.nonce-key", &nonce_key, "--nonce", "0", "--rpc-url", &rpc])
        .assert_success();
    cmd.cast_fuse()
        .args(send)
        .args(["--tempo.nonce-key", &nonce_key, "--timeout", "10", "--rpc-url", &rpc])
        .assert_success();

    cmd.cast_fuse()
        .args(["call", &NONCE_PRECOMPILE_ADDRESS.to_string()])
        .args(["getNonce(address,uint256)(uint64)", &sender.to_string(), &nonce_key])
        .args(["--rpc-url", &rpc])
        .assert_success()
        .stdout_eq(str![[r#"
2

"#]]);
}

/// `cast send` on a Tempo chain reads the chain ID once, to select the network, and the sender's
/// fee token at most once, while filling the nonce and fees, whether or not the sender stored one.
#[casttest]
async fn tempo_send_reads_chain_id_and_fee_token_once(cmd: _) {
    let (api, handle) = anvil::spawn(NodeConfig::test_tempo().with_chain_id(Some(4217u64))).await;
    let node = handle.http_endpoint();
    let (rpc, chain_ids) = spawn_rpc_proxy_recording_method(node.clone(), "eth_chainId").await;
    let (rpc, calls) = spawn_rpc_proxy_recording_method(rpc, "eth_call").await;

    // A new sender has not stored a fee token yet. Anvil caps its gas estimates by the native
    // balance.
    let (_, funder) = dev_account(&handle, 0);
    let sender = PrivateKeySigner::from_bytes(&B256::repeat_byte(0x61)).unwrap();
    api.anvil_set_balance(sender.address(), U256::from(10).pow(U256::from(18))).await.unwrap();
    for token in [PATH_USD_ADDRESS, ALPHA_USD_ADDRESS] {
        cmd.cast_fuse()
            .args(["send", &token.to_string(), "transfer(address,uint256)"])
            .args([&sender.address().to_string(), "1000000000", "--private-key", &funder])
            .args(["--rpc-url", &node])
            .assert_success();
    }
    let key = hex::encode_prefixed(sender.to_bytes());
    let (target, fee_manager) = (Address::repeat_byte(0x73), TIP_FEE_MANAGER_ADDRESS);
    let set_user_token = ["setUserToken(address)".to_string(), PATH_USD_ADDRESS.to_string()];

    // Setting the fee token needs no lookup, since the call names it, and the last transaction
    // pays with the stored fee token.
    for (to, args, lookups) in
        [(target, &[][..], 1), (fee_manager, &set_user_token[..], 0), (target, &[], 1)]
    {
        chain_ids.lock().unwrap().clear();
        calls.lock().unwrap().clear();

        cmd.cast_fuse()
            .args(["send", &to.to_string()])
            .args(args)
            .args(["--private-key", &key, "--rpc-url", &rpc])
            .assert_success();

        assert_eq!(chain_ids.lock().unwrap().len(), 1, "{args:?}");
        let fee_token_lookups = calls
            .lock()
            .unwrap()
            .iter()
            .filter(|params| {
                serde_json::from_value::<Address>(params[0]["to"].clone()).ok() == Some(fee_manager)
            })
            .count();
        assert_eq!(fee_token_lookups, lookups, "{args:?}");
    }
}

// Tempo has no native token, so its nodes answer `eth_getBalance` with a placeholder.
#[casttest]
async fn balance_warns_about_tempo_placeholder(cmd: _) {
    let (api, handle) = anvil::spawn(NodeConfig::test()).await;
    let account = Address::repeat_byte(0x42);
    api.anvil_set_balance(account, NATIVE_BALANCE_PLACEHOLDER).await.unwrap();

    cmd.args(["balance", &account.to_string(), "--rpc-url", &handle.http_endpoint()])
        .assert_success()
        .stdout_eq(str![[r#"
4242424242424242424242424242424242424242424242424242424242424242424242424242

"#]])
        .stderr_eq(str![[r#"
Warning: Tempo has no native token, so this balance is a placeholder; use `cast erc20 balance <TOKEN> 0x4242424242424242424242424242424242424242` for a TIP-20 balance, such as PathUSD (0x20C0000000000000000000000000000000000000) or OUSD (0x20c0000000000000000000006a37DA5C996874BE)

"#]]);
}

/// Creates an account that stores no fee token preference.
///
/// Anvil caps the gas estimate of a non-AA transaction by the sender's native balance, which a
/// Tempo node does not, so the account gets the native balance a Tempo node reports.
async fn fresh_tempo_account(provider: &impl Provider<AnyNetwork>) -> (Address, String) {
    let account = PrivateKeySigner::random();
    provider
        .raw_request::<_, ()>(
            "anvil_setBalance".into(),
            (account.address(), NATIVE_BALANCE_PLACEHOLDER),
        )
        .await
        .unwrap();
    (account.address(), hex::encode_prefixed(account.credential().to_bytes()))
}

/// Returns the transaction and receipt of a `cast send --json` output.
async fn sent_transaction(
    provider: &impl Provider<AnyNetwork>,
    receipt: &str,
) -> (TempoTxEnvelope, serde_json::Value) {
    let receipt: serde_json::Value = serde_json::from_str(receipt.trim()).unwrap();
    let hash = receipt["transactionHash"].as_str().unwrap().parse::<B256>().unwrap();
    let raw = provider.get_raw_transaction_by_hash(hash).await.unwrap().unwrap();
    (TempoTxEnvelope::decode_2718_exact(&raw).unwrap(), receipt)
}

/// TIP-1067's base fee prices congestion, so a tip does not buy earlier inclusion: Tempo sends pay
/// none unless asked to. `maxFeePerGas`, which Tempo reserves from the fee token up front, stops at
/// the base-fee cap plus the tip that is sent.
#[casttest]
async fn tempo_send_pays_no_tip_by_default(cmd: _) {
    let (api, handle) = anvil::spawn(NodeConfig::test_tempo().with_chain_id(Some(42431u64))).await;
    let provider = handle.http_provider();
    let rpc = handle.http_endpoint();
    let (_, key) = dev_account(&handle, 0);
    let cap = u128::from(TEMPO_T7_BASE_FEE_CAP);

    // The genesis header carries the fixed T1 base fee; later blocks follow TIP-1067 and their
    // base fees stay above half the cap for a few blocks, so the base-fee buffer is the cap.
    api.evm_mine(None).await.unwrap();
    for (args, tip) in [(&[][..], 0), (&["--priority-gas-price", "5"][..], 5)] {
        let receipt = cmd
            .cast_fuse()
            .args(["send", "0x7373737373737373737373737373737373737373", "--json"])
            .args(["--private-key", &key, "--rpc-url", &rpc])
            .args(args)
            .assert_success()
            .get_output()
            .stdout_lossy();
        let (tx, _) = sent_transaction(&provider, &receipt).await;
        assert_eq!((tx.max_fee_per_gas(), tx.max_priority_fee_per_gas()), (cap + tip, Some(tip)));
    }
}

/// The protocol pays with a TIP-20 inferred from a transfer only when it is a USD token, and then
/// even when its fee cannot be swapped to the validator's token or the transfer spends the balance
/// the fee needs. Such a token is not pinned: a fallback fee token the sender holds pays instead.
#[casttest]
async fn tempo_send_pins_inferred_fee_token_only_when_it_can_pay(cmd: _) {
    let (_, handle) = anvil::spawn(NodeConfig::test_tempo().with_chain_id(Some(42431u64))).await;
    let provider = handle.http_provider();
    let rpc = handle.http_endpoint();
    let (admin, _) = dev_account(&handle, 0);
    let (sender, key) = fresh_tempo_account(&provider).await;
    let balance = U256::from(1_000_000_000u64);
    let create_token = async |address: Address, currency: &str| {
        let request = serde_json::json!({
            "address": address,
            "name": currency,
            "symbol": currency,
            "currency": currency,
            "quoteToken": PATH_USD_ADDRESS,
            "admin": admin,
            "mint": [{ "to": sender, "amount": balance }],
        });
        provider
            .raw_request::<_, Address>("anvil_tempoCreateToken".into(), [request])
            .await
            .unwrap();
        address
    };
    let euro = create_token(address!("0x20C0000000000000000000000000000000000E70"), "EUR").await;
    let unpooled =
        create_token(address!("0x20C0000000000000000000000000000000000B0B"), "USD").await;
    for token in [PATH_USD_ADDRESS, ALPHA_USD_ADDRESS] {
        provider
            .raw_request::<_, ()>("anvil_dealERC20".into(), (sender, token, balance))
            .await
            .unwrap();
    }

    let recipient = Address::random();
    // Unlike the node, Anvil's gas estimate pays with the token the protocol infers, so it fails
    // where that token cannot pay; those cases pin the gas limit.
    let pinned_gas = &["--gas-limit", "1000000"][..];
    for (token, amount, fee_token, args) in [
        // Not a USD token, so the protocol would not pay with it either.
        (euro, Some(1000), PATH_USD_ADDRESS, &[][..]),
        // No FeeAMM pool swaps it to the validator's token.
        (unpooled, Some(1000), PATH_USD_ADDRESS, pinned_gas),
        // Enough is left for the fee.
        (ALPHA_USD_ADDRESS, Some(1000), ALPHA_USD_ADDRESS, &[][..]),
        // Sending the whole balance leaves nothing for the fee.
        (ALPHA_USD_ADDRESS, None, PATH_USD_ADDRESS, pinned_gas),
    ] {
        let amount = match amount {
            Some(amount) => U256::from(amount),
            None => ITIP20::new(token, &provider).balanceOf(sender).call().await.unwrap(),
        };
        let receipt = cmd
            .cast_fuse()
            .args(["send", &token.to_string(), "transfer(address,uint256)"])
            .args([&recipient.to_string(), &amount.to_string()])
            .args(["--private-key", &key, "--json", "--timeout", "10", "--rpc-url", &rpc])
            .args(args)
            .assert_success()
            .get_output()
            .stdout_lossy();
        let (tx, receipt) = sent_transaction(&provider, &receipt).await;
        assert_eq!(receipt["status"], "0x1", "{token}: {receipt}");
        assert_eq!(tx.fee_token(), Some(fee_token), "{token}: {receipt}");
    }

    // Without PathUSD, the next fallback token pays.
    let (sender, key) = fresh_tempo_account(&provider).await;
    for token in [OUSD_ADDRESS, ALPHA_USD_ADDRESS] {
        provider
            .raw_request::<_, ()>("anvil_dealERC20".into(), (sender, token, balance))
            .await
            .unwrap();
    }
    let receipt = cmd
        .cast_fuse()
        .args(["send", &ALPHA_USD_ADDRESS.to_string(), "transfer(address,uint256)"])
        .args([&recipient.to_string(), &balance.to_string()])
        .args(["--private-key", &key, "--json", "--timeout", "10", "--rpc-url", &rpc])
        .args(pinned_gas)
        .assert_success()
        .get_output()
        .stdout_lossy();
    let (tx, receipt) = sent_transaction(&provider, &receipt).await;
    assert_eq!(receipt["status"], "0x1", "{receipt}");
    assert_eq!(tx.fee_token(), Some(OUSD_ADDRESS), "{receipt}");
}

/// A Tempo node reports a fee payer without fee tokens as "gas required exceeds allowance (0)";
/// the error names the tokens it could pay with and how to get one.
#[casttest]
async fn tempo_send_explains_missing_fee_token_balance(cmd: _) {
    let (_, handle) = anvil::spawn(NodeConfig::test_tempo().with_chain_id(Some(42431u64))).await;
    let sender = PrivateKeySigner::random();
    cmd.cast_fuse()
        .args(["send", &PATH_USD_ADDRESS.to_string(), "transfer(address,uint256)"])
        .args(["0x7373737373737373737373737373737373737373", "1"])
        .args(["--private-key", &hex::encode_prefixed(sender.credential().to_bytes())])
        .args(["--rpc-url", &handle.http_endpoint()])
        .assert_failure()
        .stderr_eq(str![[r#"
Error: Failed to estimate gas: the Tempo fee payer [..] holds 0 PathUSD (0x20C0000000000000000000000000000000000000) and 0 OUSD (0x20c0000000000000000000006a37DA5C996874BE), not enough for the transaction fee. Fund it, or pass --tempo.fee-token with a USD TIP-20 it holds; on a testnet, `cast rpc tempo_fundAddress [..]` mints test fee tokens

Context:
- [..]gas required exceeds allowance[..]

"#]]);

    // The protocol pays with the token a transfer infers, so its balance is named first.
    let provider = handle.http_provider();
    provider
        .raw_request::<_, ()>(
            "anvil_dealERC20".into(),
            (sender.address(), PATH_USD_ADDRESS, U256::from(1u64)),
        )
        .await
        .unwrap();
    cmd.cast_fuse()
        .args(["send", &ALPHA_USD_ADDRESS.to_string(), "transfer(address,uint256)"])
        .args(["0x7373737373737373737373737373737373737373", "1"])
        .args(["--private-key", &hex::encode_prefixed(sender.credential().to_bytes())])
        .args(["--rpc-url", &handle.http_endpoint()])
        .assert_failure()
        .stderr_eq(str![[r#"
Error: Failed to estimate gas: the Tempo fee payer [..] holds 0 AlphaUSD (0x20C0000000000000000000000000000000000001) and 0.000001 PathUSD (0x20C0000000000000000000000000000000000000) and 0 OUSD (0x20c0000000000000000000006a37DA5C996874BE), not enough for the transaction fee. Fund it, or pass --tempo.fee-token with a USD TIP-20 it holds; on a testnet, `cast rpc tempo_fundAddress [..]` mints test fee tokens

Context:
- [..]gas required exceeds allowance[..]

"#]]);

    // A funded payer whose call runs out of gas at the gas cap gets only the node's error.
    let looping = Address::random();
    provider.raw_request::<_, ()>("anvil_setCode".into(), (looping, "0x5b600056")).await.unwrap();
    let (_, key) = dev_account(&handle, 0);
    cmd.cast_fuse()
        .args(["send", &looping.to_string(), "--private-key", &key])
        .args(["--rpc-url", &handle.http_endpoint()])
        .assert_failure()
        .stderr_eq(str![[r#"
Error: Failed to estimate gas: server returned an error response: error code -32003: Out of gas: gas required exceeds allowance: [..]

"#]]);

    // The protocol charges any PathUSD before OUSD, so PathUSD dust caps gas despite OUSD.
    let (payer, key) = fresh_tempo_account(&provider).await;
    for (token, amount) in [(PATH_USD_ADDRESS, 1u64), (OUSD_ADDRESS, 1_000_000_000)] {
        provider
            .raw_request::<_, ()>("anvil_dealERC20".into(), (payer, token, U256::from(amount)))
            .await
            .unwrap();
    }
    cmd.cast_fuse()
        .args(["send", &looping.to_string(), "--private-key", &key])
        .args(["--rpc-url", &handle.http_endpoint()])
        .assert_failure()
        .stderr_eq(str![[r#"
Error: Failed to estimate gas: the Tempo fee payer [..] holds 0.000001 PathUSD (0x20C0000000000000000000000000000000000000) and 1000 OUSD (0x20c0000000000000000000006a37DA5C996874BE), not enough for the transaction fee. Fund it, or pass --tempo.fee-token with a USD TIP-20 it holds; on a testnet, `cast rpc tempo_fundAddress [..]` mints test fee tokens

Context:
- [..]gas required exceeds allowance[..]

"#]]);
}

#[casttest]
async fn tempo_login_token_adds_the_spending_limit(cmd: _) {
    let app = axum::Router::new().route(
        "/device/code",
        axum::routing::post(
            |axum::Form(form): axum::Form<std::collections::HashMap<String, String>>| async move {
                let request = URL_SAFE_NO_PAD.decode(&form["key_authorization"]).unwrap();
                let request: serde_json::Value = serde_json::from_slice(&request).unwrap();
                let tokens = |field: &str, key: &str| {
                    request[field]
                        .as_array()
                        .unwrap()
                        .iter()
                        .map(|entry| entry[key].as_str().unwrap().parse::<Address>().unwrap())
                        .map(|token| token.to_string())
                        .collect::<Vec<_>>()
                        .join(" ")
                };
                let description = format!(
                    "limits {}, scopes {}",
                    tokens("limits", "token"),
                    tokens("scopes", "address")
                );
                (
                    axum::http::StatusCode::BAD_REQUEST,
                    axum::Json(serde_json::json!({
                        "error": "invalid_request",
                        "error_description": description,
                    })),
                )
            },
        ),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let tempo_id = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let home = tempfile::tempdir().unwrap();

    for token in [None, Some(ALPHA_USD_ADDRESS)] {
        cmd.cast_fuse().args(["tempo", "login", "--chain-id", "42431", "--no-browser"]);
        cmd.env("TEMPO_HOME", home.path());
        cmd.env("TEMPO_ID_URL", &tempo_id);
        if let Some(token) = token {
            cmd.args(["--token", &token.to_string()]);
        }
        let stderr = cmd.assert_failure().get_output().stderr_lossy();
        let expected = match token {
            None => format!(
                "limits {PATH_USD_ADDRESS}, scopes {PATH_USD_ADDRESS} {PATH_USD_ADDRESS} \
                 {PATH_USD_ADDRESS} {TIP20_CHANNEL_RESERVE_ADDRESS} \
                 {TIP20_CHANNEL_RESERVE_ADDRESS} {STABLECOIN_DEX_ADDRESS}"
            ),
            Some(token) => format!(
                "limits {PATH_USD_ADDRESS} {token}, scopes {PATH_USD_ADDRESS} {PATH_USD_ADDRESS} \
                 {PATH_USD_ADDRESS} {token} {token} {TIP20_CHANNEL_RESERVE_ADDRESS} \
                 {TIP20_CHANNEL_RESERVE_ADDRESS} {STABLECOIN_DEX_ADDRESS}"
            ),
        };
        assert_eq!(
            stderr,
            format!(
                "Error: Tempo ID refused the device code request (400 Bad Request): \
                 invalid_request: {expected}\n"
            )
        );
    }
}
