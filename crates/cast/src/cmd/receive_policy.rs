use crate::{
    cmd::{rpc_provider, tip20::send_tip20_transaction, tip403::policy_type_label},
    tempo::{ensure_tempo_precompile_active, print_payload, tempo_provider},
    tx::{SendTxOpts, TxParams},
};
use alloy_ens::NameOrAddress;
use alloy_primitives::{Address, Bytes, U256, keccak256};
use alloy_sol_types::{SolCall, SolValue};
use alloy_transport::TransportError;
use clap::{Parser, Subcommand};
use eyre::{Result, WrapErr, ensure};
use foundry_cli::opts::RpcOpts;
use foundry_common::{
    provider::{RetryProvider, is_rpc_method_not_found},
    tempo::is_tempo_hardfork_active,
};
use foundry_evm_networks::TEMPO_PRECOMPILE_ADDRESSES;
use serde_json::{Value, json};
use std::str::FromStr;
use tempo_alloy::{TempoNetwork, chainspec::hardfork::TempoHardfork};
use tempo_contracts::{
    precompiles::{
        ADDRESS_REGISTRY_ADDRESS, IAddressRegistry, IReceivePolicyGuard, ITIP403Registry,
        IZoneFactory, RECEIVE_POLICY_GUARD_ADDRESS, TIP403_REGISTRY_ADDRESS, ZONE_FACTORY_ADDRESS,
        ZONE_PORTAL_PREFIX,
    },
    zones::{ZoneDepositAddress, ZonePortal},
};
use tempo_primitives::TempoAddressExt;

/// Account-level receive policy operations (Tempo).
#[derive(Debug, Parser, Clone)]
pub enum ReceivePolicySubcommand {
    /// Set the caller's TIP-403 receive policy.
    ///
    /// Create the sender and token-filter policies referenced here with `cast tip403 create`.
    Set {
        /// Sender policy ID to evaluate for inbound transfer originators.
        sender_policy_id: u64,

        /// Token filter policy ID to evaluate for inbound TIP-20 tokens.
        token_filter_id: u64,

        /// Address authorized to recover held receipts. Defaults to originator recovery.
        #[arg(long, value_name = "ADDRESS", default_value_t = Address::ZERO)]
        recovery_authority: Address,

        /// Print the calldata and receive-policy warning without sending a transaction.
        #[arg(long, visible_alias = "dry-run")]
        preview: bool,

        /// Suppress the originator-recovery/system-sender warning.
        #[arg(long)]
        force: bool,

        #[command(flatten)]
        send_tx: SendTxOpts,

        #[command(flatten)]
        tx: TxParams,
    },

    /// Get an account's configured receive policy.
    Get {
        /// Account whose receive policy should be queried.
        #[arg(value_parser = NameOrAddress::from_str)]
        account: NameOrAddress,

        #[command(flatten)]
        rpc: RpcOpts,
    },

    /// Validate whether an inbound TIP-20 transfer or mint would be credited or held.
    ///
    /// From T15, a transfer to a TIP-1094 zone deposit address is checked against its zone's
    /// portal. A mint to a zone deposit address reverts with `InvalidRecipient` instead, which
    /// this command does not report.
    Validate {
        /// TIP-20 token address.
        #[arg(value_parser = NameOrAddress::from_str)]
        token: NameOrAddress,

        /// Inbound transfer sender or mint originator.
        #[arg(value_parser = NameOrAddress::from_str)]
        sender: NameOrAddress,

        /// Intended recipient.
        #[arg(value_parser = NameOrAddress::from_str)]
        receiver: NameOrAddress,

        #[command(flatten)]
        rpc: RpcOpts,
    },

    /// Blocked receive-policy receipt utilities.
    Receipt {
        #[command(subcommand)]
        command: ReceivePolicyReceiptSubcommand,
    },

    /// Claim held TIP-20 funds using a blocked receive-policy receipt.
    Claim {
        /// Desired release target. The guard decides onchain whether to resume or reroute.
        #[arg(value_parser = NameOrAddress::from_str)]
        to: NameOrAddress,

        /// ABI-encoded ReceivePolicyGuard claim receipt.
        receipt: Bytes,

        #[command(flatten)]
        send_tx: SendTxOpts,

        #[command(flatten)]
        tx: TxParams,
    },
}

#[derive(Debug, Subcommand, Clone)]
pub enum ReceivePolicyReceiptSubcommand {
    /// Decode an ABI-encoded ReceivePolicyGuard claim receipt.
    Decode {
        /// ABI-encoded ReceivePolicyGuard claim receipt.
        receipt: Bytes,
    },

    /// Query the held TIP-20 balance for a claim receipt.
    Balance {
        /// ABI-encoded ReceivePolicyGuard claim receipt.
        receipt: Bytes,

        #[command(flatten)]
        rpc: RpcOpts,
    },

    /// Burn held funds for a blocked receipt when authorized by the token.
    Burn {
        /// ABI-encoded ReceivePolicyGuard claim receipt.
        receipt: Bytes,

        #[command(flatten)]
        send_tx: Box<SendTxOpts>,

        #[command(flatten)]
        tx: Box<TxParams>,
    },
}

impl ReceivePolicySubcommand {
    pub async fn run(self) -> Result<()> {
        match self {
            Self::Set {
                sender_policy_id,
                token_filter_id,
                recovery_authority,
                preview,
                force,
                send_tx,
                tx,
            } => {
                set(
                    sender_policy_id,
                    token_filter_id,
                    recovery_authority,
                    preview,
                    force,
                    send_tx,
                    tx,
                )
                .await?
            }
            Self::Get { account, rpc } => get(account, rpc).await?,
            Self::Validate { token, sender, receiver, rpc } => {
                validate(token, sender, receiver, rpc).await?
            }
            Self::Receipt { command } => match command {
                ReceivePolicyReceiptSubcommand::Decode { receipt } => decode_receipt(receipt)?,
                ReceivePolicyReceiptSubcommand::Balance { receipt, rpc } => {
                    receipt_balance(receipt, rpc).await?
                }
                ReceivePolicyReceiptSubcommand::Burn { receipt, send_tx, tx } => {
                    burn_receipt(receipt, *send_tx, *tx).await?
                }
            },
            Self::Claim { to, receipt, send_tx, tx } => claim(to, receipt, send_tx, tx).await?,
        }

        Ok(())
    }
}

async fn set(
    sender_policy_id: u64,
    token_filter_id: u64,
    recovery_authority: Address,
    preview: bool,
    force: bool,
    send_tx: SendTxOpts,
    tx: TxParams,
) -> Result<()> {
    // Reject authorities that can never satisfy `ReceivePolicyGuard.claim()` before doing
    // anything else; `--force` only suppresses the softer originator-recovery warning below.
    if let Some(message) = invalid_recovery_authority_message(recovery_authority) {
        eyre::bail!("{message}");
    }

    let warning = if force {
        None
    } else {
        recovery_warning(sender_policy_id, recovery_authority, &send_tx.eth.rpc).await?
    };

    let calldata = ITIP403Registry::setReceivePolicyCall {
        senderPolicyId: sender_policy_id,
        tokenFilterId: token_filter_id,
        recoveryAuthority: recovery_authority,
    }
    .abi_encode();

    if preview {
        let payload = json!({
            "action": "set_receive_policy",
            "registry": format!("{TIP403_REGISTRY_ADDRESS}"),
            "sender_policy_id": sender_policy_id,
            "token_filter_id": token_filter_id,
            "recovery_authority": format!("{recovery_authority}"),
            "recovery_mode": recovery_mode(recovery_authority),
            "calldata": Bytes::from(calldata),
            "warning": warning,
        });
        return print_payload(payload, |payload| {
            sh_println!(
                "Registry:           {TIP403_REGISTRY_ADDRESS}\n\
                 Sender policy ID:   {sender_policy_id}\n\
                 Token filter ID:    {token_filter_id}\n\
                 Recovery authority: {recovery_authority}\n\
                 Recovery mode:      {}\n\
                 Calldata:           {}",
                recovery_mode(recovery_authority),
                payload["calldata"].as_str().unwrap_or_default(),
            )?;
            if let Some(warning) = payload["warning"].as_str() {
                sh_warn!("{warning}")?;
            }
            Ok(())
        });
    }

    if let Some(warning) = warning.as_deref() {
        sh_warn!("{warning}")?;
    }

    send_tip20_transaction(TIP403_REGISTRY_ADDRESS, calldata, send_tx, tx).await
}

async fn get(account: NameOrAddress, rpc: RpcOpts) -> Result<()> {
    let provider = rpc_provider(&rpc)?;
    let account = account.resolve(&provider).await?;
    let registry = ITIP403Registry::new(TIP403_REGISTRY_ADDRESS, provider);
    let policy = registry.receivePolicy(account).call().await?;

    let payload = json!({
        "account": format!("{account}"),
        "has_receive_policy": policy.hasReceivePolicy,
        "sender_policy_id": policy.senderPolicyId,
        "sender_policy_type": policy_type_label(policy.senderPolicyType),
        "token_filter_id": policy.tokenFilterId,
        "token_filter_type": policy_type_label(policy.tokenFilterType),
        "recovery_authority": format!("{}", policy.recoveryAuthority),
        "recovery_mode": recovery_mode(policy.recoveryAuthority),
    });
    print_payload(payload, |payload| {
        sh_println!(
            "Account:            {}\n\
             Has receive policy: {}\n\
             Sender policy ID:   {}\n\
             Sender policy type: {}\n\
             Token filter ID:    {}\n\
             Token filter type:  {}\n\
             Recovery authority: {}\n\
             Recovery mode:      {}",
            payload["account"].as_str().unwrap_or_default(),
            payload["has_receive_policy"].as_bool().unwrap_or_default(),
            payload["sender_policy_id"],
            payload["sender_policy_type"].as_str().unwrap_or_default(),
            payload["token_filter_id"],
            payload["token_filter_type"].as_str().unwrap_or_default(),
            payload["recovery_authority"].as_str().unwrap_or_default(),
            payload["recovery_mode"].as_str().unwrap_or_default(),
        )
    })
}

async fn validate(
    token: NameOrAddress,
    sender: NameOrAddress,
    receiver: NameOrAddress,
    rpc: RpcOpts,
) -> Result<()> {
    let provider = rpc_provider(&rpc)?;
    let token = token.resolve(&provider).await?;
    let sender = sender.resolve(&provider).await?;
    let receiver = receiver.resolve(&provider).await?;
    // From T15, TIP-20 transfers route a TIP-1094 zone deposit address to its zone's portal, so
    // the receive policy applies to the portal. Before T15 the address is an ordinary receiver,
    // which is also how it is validated when the RPC does not report its hardfork.
    let deposit = match ZoneDepositAddress::decode(&receiver) {
        Some(deposit) => match is_tempo_hardfork_active(&provider, TempoHardfork::T15).await {
            Ok(active) => active.then_some(deposit),
            Err(err)
                if err.downcast_ref::<TransportError>().is_some_and(is_rpc_method_not_found) =>
            {
                sh_warn!(
                    "the RPC does not report its Tempo hardfork; validating {receiver} as an \
                     ordinary receiver, which is only correct before T15"
                )?;
                None
            }
            Err(err) => return Err(err),
        },
        None => None,
    };
    let effective_receiver = if let Some(deposit) = deposit {
        let next_zone_id =
            IZoneFactory::new(ZONE_FACTORY_ADDRESS, &provider).nextZoneId().call().await?;
        let portal = zone_deposit_portal(deposit, next_zone_id)?;
        let minimum_version =
            ZonePortal::new(portal, &provider).minimumAddressVersion().call().await?;
        ensure_deposit_version_accepted(deposit, minimum_version)?;
        portal
    } else {
        IAddressRegistry::new(ADDRESS_REGISTRY_ADDRESS, &provider)
            .resolveRecipient(receiver)
            .call()
            .await?
    };
    let registry = ITIP403Registry::new(TIP403_REGISTRY_ADDRESS, provider);
    let result = registry.validateReceivePolicy(token, sender, effective_receiver).call().await?;
    let delivery_state = if result.authorized { "credited" } else { "held" };

    let payload = validate_payload(
        token,
        sender,
        receiver,
        effective_receiver,
        result.authorized,
        result.blockedReason,
        delivery_state,
    );
    print_payload(payload, |payload| {
        sh_println!(
            "Token:          {}\n\
             Sender:         {}\n\
             Receiver:       {}\n\
             Effective recv: {}\n\
             Authorized:     {}\n\
             Blocked reason: {}\n\
             Delivery state: {}",
            payload["token"].as_str().unwrap_or_default(),
            payload["sender"].as_str().unwrap_or_default(),
            payload["receiver"].as_str().unwrap_or_default(),
            payload["effective_receiver"].as_str().unwrap_or_default(),
            payload["authorized"].as_bool().unwrap_or_default(),
            payload["blocked_reason"].as_str().unwrap_or_default(),
            payload["delivery_state"].as_str().unwrap_or_default(),
        )
    })
}

fn validate_payload(
    token: Address,
    sender: Address,
    receiver: Address,
    effective_receiver: Address,
    authorized: bool,
    blocked_reason_value: ITIP403Registry::BlockedReason,
    delivery_state: &str,
) -> Value {
    json!({
        "token": format!("{token}"),
        "sender": format!("{sender}"),
        "receiver": format!("{receiver}"),
        "effective_receiver": format!("{effective_receiver}"),
        "receiver_was_resolved": receiver != effective_receiver,
        "authorized": authorized,
        "blocked_reason": blocked_reason(blocked_reason_value as u8),
        "delivery_state": delivery_state,
    })
}

/// Returns the portal a T15+ TIP-20 transfer to a zone deposit address is credited to, failing as
/// TIP-20 routing does for version `0x00` and for zones that `ZoneFactory`, whose next zone ID is
/// `next_zone_id`, has not registered.
fn zone_deposit_portal(deposit: ZoneDepositAddress, next_zone_id: u32) -> Result<Address> {
    ensure!(
        deposit.version != 0,
        "transfers to {} revert with UnsupportedAddressVersion({})",
        deposit.encode(),
        deposit.version
    );
    ensure!(
        deposit.zone_id != 0 && deposit.zone_id < next_zone_id,
        "transfers to {} revert with ZoneUnregistered({})",
        deposit.encode(),
        deposit.zone_id
    );
    let mut portal = [0u8; 20];
    portal[..12].copy_from_slice(ZONE_PORTAL_PREFIX.as_slice());
    portal[12..].copy_from_slice(&u64::from(deposit.zone_id).to_be_bytes());
    Ok(Address::from(portal))
}

/// Fails as the portal's `depositVirtual` does, rolling back the transfer, when the deposit
/// address's key version is below the portal's `minimum_version`.
fn ensure_deposit_version_accepted(deposit: ZoneDepositAddress, minimum_version: u8) -> Result<()> {
    ensure!(
        deposit.version >= minimum_version,
        "transfers to {} revert with AddressVersionRetired({})",
        deposit.encode(),
        deposit.version
    );
    Ok(())
}

fn decode_receipt(receipt: Bytes) -> Result<()> {
    let decoded = decode_claim_receipt(&receipt)?;
    let payload = receipt_payload(&receipt, &decoded, None);
    print_payload(payload, |payload| {
        print_decoded_receipt(payload)?;
        print_claim_hint(payload)
    })
}

async fn receipt_balance(receipt: Bytes, rpc: RpcOpts) -> Result<()> {
    let provider = rpc_provider(&rpc)?;
    let guard = IReceivePolicyGuard::new(RECEIVE_POLICY_GUARD_ADDRESS, provider);
    let amount = guard.balanceOf(receipt.clone()).call().await?;
    let decoded = decode_claim_receipt(&receipt)?;
    let payload = receipt_payload(&receipt, &decoded, Some(amount));
    print_payload(payload, |payload| {
        print_decoded_receipt(payload)?;
        sh_println!("Held balance: {}", payload["held_balance"].as_str().unwrap_or_default())
    })
}

/// Checks the receipt and that the RPC is T6+: the ReceivePolicyGuard precompile only has code from
/// T6 onwards, so a pre-T6 call would succeed as a silent no-op instead of reverting.
async fn guard_provider(
    receipt: &Bytes,
    send_tx: &SendTxOpts,
    command: &str,
) -> Result<RetryProvider<TempoNetwork>> {
    decode_claim_receipt(receipt)?;
    let (_, provider) = tempo_provider(&send_tx.eth.rpc)?;
    ensure_tempo_precompile_active(
        &provider,
        TempoHardfork::T6,
        RECEIVE_POLICY_GUARD_ADDRESS,
        &format!("{command} requires a Tempo T6-capable ReceivePolicy RPC"),
    )
    .await?;
    Ok(provider)
}

async fn burn_receipt(receipt: Bytes, send_tx: SendTxOpts, tx: TxParams) -> Result<()> {
    guard_provider(&receipt, &send_tx, "cast receive-policy receipt burn").await?;
    let data = IReceivePolicyGuard::burnBlockedReceiptCall { receipt }.abi_encode();
    send_tip20_transaction(RECEIVE_POLICY_GUARD_ADDRESS, data, send_tx, tx).await
}

async fn claim(to: NameOrAddress, receipt: Bytes, send_tx: SendTxOpts, tx: TxParams) -> Result<()> {
    let provider = guard_provider(&receipt, &send_tx, "cast receive-policy claim").await?;
    let to = to.resolve(&provider).await?;
    let data = IReceivePolicyGuard::claimCall { to, receipt }.abi_encode();
    send_tip20_transaction(RECEIVE_POLICY_GUARD_ADDRESS, data, send_tx, tx).await
}

async fn recovery_warning(
    sender_policy_id: u64,
    recovery_authority: Address,
    rpc: &RpcOpts,
) -> Result<Option<String>> {
    if !recovery_authority.is_zero() {
        return Ok(None);
    }

    let provider = rpc_provider(rpc)?;
    let registry = ITIP403Registry::new(TIP403_REGISTRY_ADDRESS, provider);
    let mut blocked = Vec::new();
    for address in TEMPO_PRECOMPILE_ADDRESSES {
        if !registry.isAuthorizedSender(sender_policy_id, *address).call().await.unwrap_or(true) {
            blocked.push(*address);
        }
    }

    if blocked.is_empty() {
        return Ok(None);
    }

    Ok(Some(format!(
        "originator recovery is enabled because recovery authority is 0x0, but sender policy \
         {sender_policy_id} blocks {} Tempo system/precompile sender(s): {}. Receipts created \
         for those senders may not be claimable by a user. Choose receiver or third-party \
         recovery authority when blocking system senders, or pass --force if this is intentional.",
        blocked.len(),
        blocked.iter().map(Address::to_string).collect::<Vec<_>>().join(", ")
    )))
}

/// Returns an error message when `recovery_authority` could never pass
/// `ReceivePolicyGuard.claim()` and would leave held receipts unclaimable.
///
/// `address(0)` is the originator-recovery sentinel and a receiver's own address is valid
/// (receiver recovery), so those pass. Virtual and TIP-20 addresses are always rejected. Fixed
/// system precompiles are rejected conservatively against the full known list (a superset of the
/// registry's spec-aware check), since a not-yet-active precompile is never a sound authority and
/// becomes unclaimable once it activates.
fn invalid_recovery_authority_message(recovery_authority: Address) -> Option<String> {
    if recovery_authority.is_zero() {
        return None;
    }
    if recovery_authority.is_virtual() {
        return Some("recovery authority cannot be a TIP-1022 virtual address".to_string());
    }
    if recovery_authority.is_tip20() {
        return Some("recovery authority cannot be a TIP-20 token address".to_string());
    }
    if TEMPO_PRECOMPILE_ADDRESSES.contains(&recovery_authority) {
        return Some(format!(
            "recovery authority cannot be a fixed Tempo system precompile: {recovery_authority}"
        ));
    }
    None
}

fn decode_claim_receipt(receipt: &Bytes) -> Result<IReceivePolicyGuard::ClaimReceiptV1> {
    let decoded = IReceivePolicyGuard::ClaimReceiptV1::abi_decode(receipt)
        .wrap_err("invalid ReceivePolicyGuard claim receipt")?;

    ensure!(
        decoded.version == 1,
        "unsupported ReceivePolicyGuard claim receipt version {}",
        decoded.version
    );
    ensure!(!decoded.token.is_zero(), "ReceivePolicyGuard claim receipt token is zero");
    ensure!(
        decoded.recipient != RECEIVE_POLICY_GUARD_ADDRESS,
        "ReceivePolicyGuard claim receipt recipient cannot be the guard precompile"
    );
    ensure!(
        decoded.blockedReason == ITIP403Registry::BlockedReason::TOKEN_FILTER as u8
            || decoded.blockedReason == ITIP403Registry::BlockedReason::RECEIVE_POLICY as u8,
        "ReceivePolicyGuard claim receipt blocked reason is not claimable"
    );
    ensure!(
        matches!(
            decoded.kind,
            IReceivePolicyGuard::InboundKind::TRANSFER | IReceivePolicyGuard::InboundKind::MINT
        ),
        "ReceivePolicyGuard claim receipt inbound kind is unknown"
    );

    Ok(decoded)
}

fn receipt_payload(
    receipt: &Bytes,
    decoded: &IReceivePolicyGuard::ClaimReceiptV1,
    amount: Option<U256>,
) -> Value {
    let receipt_key = keccak256(receipt);
    let delivery_state = match amount {
        Some(amount) if amount > U256::ZERO => "held",
        Some(_) => "not_held",
        None => "unknown",
    };
    let mut payload = json!({
        "receipt": format!("{receipt}"),
        "receipt_key": format!("{receipt_key}"),
        "version": decoded.version,
        "token": format!("{}", decoded.token),
        "recovery_authority": format!("{}", decoded.recoveryAuthority),
        "recovery_mode": recovery_mode(decoded.recoveryAuthority),
        "originator": format!("{}", decoded.originator),
        "recipient": format!("{}", decoded.recipient),
        "recipient_is_virtual": decoded.recipient.is_virtual(),
        "claim_target": if decoded.recipient.is_virtual() || decoded.recoveryAuthority.is_zero() {
            Value::Null
        } else {
            json!(format!("{}", decoded.recipient))
        },
        "blocked_at": decoded.blockedAt,
        "blocked_nonce": decoded.blockedNonce,
        "blocked_reason": blocked_reason(decoded.blockedReason),
        "kind": inbound_kind(decoded.kind),
        "memo": format!("{}", decoded.memo),
        "delivery_state": delivery_state,
    });
    if let Some(amount) = amount {
        payload["held_balance"] = json!(amount.to_string());
    }
    payload
}

fn print_decoded_receipt(payload: &Value) -> Result<()> {
    sh_println!(
        "Receipt key:        {}\n\
         Token:              {}\n\
         Recovery authority: {}\n\
         Recovery mode:      {}\n\
         Originator:         {}\n\
         Recipient:          {}\n\
         Blocked at:         {}\n\
         Blocked nonce:      {}\n\
         Blocked reason:     {}\n\
         Kind:               {}\n\
         Memo:               {}\n\
         Delivery state:     {}",
        payload["receipt_key"].as_str().unwrap_or_default(),
        payload["token"].as_str().unwrap_or_default(),
        payload["recovery_authority"].as_str().unwrap_or_default(),
        payload["recovery_mode"].as_str().unwrap_or_default(),
        payload["originator"].as_str().unwrap_or_default(),
        payload["recipient"].as_str().unwrap_or_default(),
        payload["blocked_at"],
        payload["blocked_nonce"],
        payload["blocked_reason"].as_str().unwrap_or_default(),
        payload["kind"].as_str().unwrap_or_default(),
        payload["memo"].as_str().unwrap_or_default(),
        payload["delivery_state"].as_str().unwrap_or_default(),
    )
}

fn print_claim_hint(payload: &Value) -> Result<()> {
    let recipient = payload["recipient"].as_str().unwrap_or_default();
    let receipt = payload["receipt"].as_str().unwrap_or_default();
    if payload["recovery_mode"].as_str() == Some("originator") {
        sh_println!(
            "\nClaim target: originator recovery reroutes funds, so do not default to the blocked recipient. Claim to an address that can receive the token:\n  cast receive-policy claim <target-address> {receipt}"
        )
    } else if payload["recipient_is_virtual"].as_bool().unwrap_or_default() {
        sh_println!(
            "\nClaim target: recipient is a virtual address; resolve it first with:\n  cast vaddr resolve {recipient}\nThen claim to the registered master address:\n  cast receive-policy claim <master-address> {receipt}"
        )
    } else {
        sh_println!("\nClaim path: cast receive-policy claim {recipient} {receipt}")
    }
}

fn recovery_mode(recovery_authority: Address) -> &'static str {
    if recovery_authority.is_zero() { "originator" } else { "authority" }
}

/// Labels a `BlockedReason` discriminant; receipts carry it as a raw `u8`.
const fn blocked_reason(reason: u8) -> &'static str {
    match reason {
        0 => "none",
        1 => "token_filter",
        2 => "receive_policy",
        _ => "unknown",
    }
}

const fn inbound_kind(kind: IReceivePolicyGuard::InboundKind) -> &'static str {
    match kind {
        IReceivePolicyGuard::InboundKind::TRANSFER => "transfer",
        IReceivePolicyGuard::InboundKind::MINT => "mint",
        _ => "unknown",
    }
}

#[cfg(test)]
mod tests {

    use super::*;
    use alloy_primitives::{B256, address};
    use tempo_primitives::{MasterId, UserTag};

    fn sample_receipt() -> Bytes {
        IReceivePolicyGuard::ClaimReceiptV1::new(
            Address::with_last_byte(0x10),
            Address::with_last_byte(0x20),
            Address::with_last_byte(0x30),
            Address::with_last_byte(0x40),
            1_780_000_000,
            7,
            ITIP403Registry::BlockedReason::RECEIVE_POLICY as u8,
            IReceivePolicyGuard::InboundKind::TRANSFER,
            B256::with_last_byte(0x42),
        )
        .abi_encode()
        .into()
    }

    #[test]
    fn decodes_guard_claim_receipt() {
        let receipt = sample_receipt();
        let decoded = decode_claim_receipt(&receipt).unwrap();
        assert_eq!(decoded.version, 1);
        assert_eq!(decoded.token, Address::with_last_byte(0x10));
        assert_eq!(decoded.recoveryAuthority, Address::with_last_byte(0x20));
        assert_eq!(decoded.originator, Address::with_last_byte(0x30));
        assert_eq!(decoded.recipient, Address::with_last_byte(0x40));
        assert_eq!(decoded.blockedNonce, 7);
        assert_eq!(decoded.kind, IReceivePolicyGuard::InboundKind::TRANSFER);
    }

    #[test]
    fn rejects_invalid_guard_claim_receipt() {
        let err = decode_claim_receipt(&Bytes::from_static(&[0xde, 0xad])).unwrap_err();
        assert!(err.to_string().contains("invalid ReceivePolicyGuard claim receipt"));
    }

    #[test]
    fn rejects_semantically_invalid_guard_claim_receipts() {
        let receipt = sample_receipt();
        let decoded = IReceivePolicyGuard::ClaimReceiptV1::abi_decode(&receipt).unwrap();

        let mut bad_version = decoded.clone();
        bad_version.version = 2;
        let err = decode_claim_receipt(&bad_version.abi_encode().into()).unwrap_err();
        assert!(err.to_string().contains("unsupported ReceivePolicyGuard claim receipt version"));

        let mut bad_token = decoded.clone();
        bad_token.token = Address::ZERO;
        let err = decode_claim_receipt(&bad_token.abi_encode().into()).unwrap_err();
        assert!(err.to_string().contains("token is zero"));

        let mut bad_recipient = decoded.clone();
        bad_recipient.recipient = RECEIVE_POLICY_GUARD_ADDRESS;
        let err = decode_claim_receipt(&bad_recipient.abi_encode().into()).unwrap_err();
        assert!(err.to_string().contains("recipient cannot be the guard precompile"));

        let mut bad_reason = decoded;
        bad_reason.blockedReason = ITIP403Registry::BlockedReason::NONE as u8;
        let err = decode_claim_receipt(&bad_reason.abi_encode().into()).unwrap_err();
        assert!(err.to_string().contains("blocked reason is not claimable"));
    }

    #[test]
    fn validate_payload_records_effective_receiver() {
        let receiver = Address::new_virtual(
            MasterId::from([0x12, 0x34, 0x56, 0x78]),
            UserTag::from([0xab, 0xcd, 0xef, 0x01, 0x23, 0x45]),
        );
        let effective_receiver = Address::with_last_byte(0x40);

        let payload = validate_payload(
            Address::with_last_byte(0x10),
            Address::with_last_byte(0x30),
            receiver,
            effective_receiver,
            false,
            ITIP403Registry::BlockedReason::RECEIVE_POLICY,
            "held",
        );

        assert_eq!(payload["receiver"], format!("{receiver}"));
        assert_eq!(payload["effective_receiver"], format!("{effective_receiver}"));
        assert_eq!(payload["receiver_was_resolved"], true);
        assert_eq!(payload["authorized"], false);
        assert_eq!(payload["blocked_reason"], "receive_policy");
        assert_eq!(payload["delivery_state"], "held");

        // TIP-1094's example zone 7 deposit address routes to zone 7's TIP-1091 portal.
        let deposit_receiver = address!("0x00000007fcfcfcfcfcfcfcfcfc015a951fcc7419");
        let zone_7_portal = address!("0x5AD0000000000000000000000000000000000007");
        let deposit = ZoneDepositAddress::decode(&deposit_receiver).unwrap();
        let portal = zone_deposit_portal(deposit, 8).unwrap();
        assert_eq!(portal, zone_7_portal);

        let payload = validate_payload(
            Address::with_last_byte(0x10),
            Address::with_last_byte(0x30),
            deposit_receiver,
            portal,
            true,
            ITIP403Registry::BlockedReason::NONE,
            "credited",
        );
        assert_eq!(payload["receiver"], format!("{deposit_receiver}"));
        assert_eq!(payload["effective_receiver"], format!("{zone_7_portal}"));
        assert_eq!(payload["receiver_was_resolved"], true);

        // Version 0 is unsupported, and zone 7 is unregistered until `nextZoneId` passes it.
        let version_zero = ZoneDepositAddress { version: 0, ..deposit };
        assert_eq!(
            zone_deposit_portal(version_zero, 8).unwrap_err().to_string(),
            format!(
                "transfers to {} revert with UnsupportedAddressVersion(0)",
                address!("0x00000007fcfcfcfcfcfcfcfcfc005a951fcc7419")
            )
        );
        assert_eq!(
            zone_deposit_portal(deposit, 7).unwrap_err().to_string(),
            format!("transfers to {deposit_receiver} revert with ZoneUnregistered(7)")
        );
        let zone_zero = ZoneDepositAddress { zone_id: 0, ..deposit };
        assert_eq!(
            zone_deposit_portal(zone_zero, u32::MAX).unwrap_err().to_string(),
            format!(
                "transfers to {} revert with ZoneUnregistered(0)",
                address!("0x00000000fcfcfcfcfcfcfcfcfc015a951fcc7419")
            )
        );

        // The portal accepts versions at or above its minimum, so retiring version 1 rejects it.
        ensure_deposit_version_accepted(deposit, 1).unwrap();
        assert_eq!(
            ensure_deposit_version_accepted(deposit, 2).unwrap_err().to_string(),
            format!("transfers to {deposit_receiver} revert with AddressVersionRetired(1)")
        );
    }

    #[test]
    fn receipt_payload_preserves_delivery_state_confidence() {
        let receipt = sample_receipt();
        let decoded = decode_claim_receipt(&receipt).unwrap();

        let unknown = receipt_payload(&receipt, &decoded, None);
        assert_eq!(unknown["delivery_state"], "unknown");

        let held = receipt_payload(&receipt, &decoded, Some(U256::ONE));
        assert_eq!(held["delivery_state"], "held");
        assert_eq!(held["blocked_reason"], "receive_policy");
        assert_eq!(held["kind"], "transfer");
        assert_eq!(held["held_balance"], "1");
        assert_eq!(held["recipient_is_virtual"], false);
        assert_eq!(held["claim_target"], format!("{}", decoded.recipient));

        let not_held = receipt_payload(&receipt, &decoded, Some(U256::ZERO));
        assert_eq!(not_held["delivery_state"], "not_held");
        assert_eq!(not_held["held_balance"], "0");
    }

    #[test]
    fn virtual_receipt_recipient_requires_resolved_claim_target() {
        let receipt = sample_receipt();
        let mut decoded = decode_claim_receipt(&receipt).unwrap();
        decoded.recipient = Address::new_virtual(
            MasterId::from([0x12, 0x34, 0x56, 0x78]),
            UserTag::from([0xab, 0xcd, 0xef, 0x01, 0x23, 0x45]),
        );

        let payload = receipt_payload(&receipt, &decoded, None);
        assert_eq!(payload["recipient"], format!("{}", decoded.recipient));
        assert_eq!(payload["recipient_is_virtual"], true);
        assert_eq!(payload["claim_target"], Value::Null);
    }

    #[test]
    fn originator_recovery_receipt_requires_explicit_claim_target() {
        let receipt = sample_receipt();
        let mut decoded = decode_claim_receipt(&receipt).unwrap();
        decoded.recoveryAuthority = Address::ZERO;

        let payload = receipt_payload(&receipt, &decoded, None);
        assert_eq!(payload["recovery_mode"], "originator");
        assert_eq!(payload["recipient_is_virtual"], false);
        assert_eq!(payload["claim_target"], Value::Null);
    }

    #[test]
    fn originator_recovery_takes_precedence_over_virtual_recipient() {
        let receipt = sample_receipt();
        let mut decoded = decode_claim_receipt(&receipt).unwrap();
        decoded.recoveryAuthority = Address::ZERO;
        decoded.recipient = Address::new_virtual(
            MasterId::from([0x12, 0x34, 0x56, 0x78]),
            UserTag::from([0xab, 0xcd, 0xef, 0x01, 0x23, 0x45]),
        );

        let payload = receipt_payload(&receipt, &decoded, None);
        assert_eq!(payload["recovery_mode"], "originator");
        assert_eq!(payload["recipient_is_virtual"], true);
        assert_eq!(payload["claim_target"], Value::Null);
    }

    #[test]
    fn rejects_unclaimable_recovery_authorities() {
        // Originator recovery and a plain EOA authority are valid.
        assert_eq!(invalid_recovery_authority_message(Address::ZERO), None);
        assert_eq!(invalid_recovery_authority_message(Address::repeat_byte(0x11)), None);

        // Every fixed Tempo system precompile is unclaimable.
        for authority in TEMPO_PRECOMPILE_ADDRESSES {
            let err = invalid_recovery_authority_message(*authority).unwrap();
            assert!(err.contains("fixed Tempo system precompile"));
        }

        // TIP-20 token and TIP-1022 virtual addresses are unclaimable too.
        let err = invalid_recovery_authority_message(address!(
            "20c0000000000000000000000000000000000001"
        ))
        .unwrap();
        assert!(err.contains("TIP-20 token address"));

        let virtual_address = Address::new_virtual(
            MasterId::from([0x12, 0x34, 0x56, 0x78]),
            UserTag::from([0xab, 0xcd, 0xef, 0x01, 0x23, 0x45]),
        );
        let err = invalid_recovery_authority_message(virtual_address).unwrap();
        assert!(err.contains("TIP-1022 virtual address"));
    }
}
