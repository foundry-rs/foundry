//! Tempo network utilities.

pub mod auth;
pub mod configurable_account;

use crate::FoundryTransactionBuilder;
use alloy_chains::NamedChain;
use alloy_consensus::BlockHeader;
use alloy_eips::BlockNumberOrTag;
use alloy_network::{BlockResponse, Network, TransactionBuilder};
use alloy_primitives::{
    Address, B256, Signature, TxKind, U256, address, hex, uint, utils::format_units,
};
use alloy_provider::Provider;
use alloy_signer::Signer;
use alloy_sol_types::{SolCall, SolError};
use configurable_account::ConfigurableAccountOwnerKey;
use eyre::{Context, Result};
use foundry_wallets::{RawWalletOpts, TempoWalletSpec, WalletOpts, WalletSigner};
use pq::PqSigningKey;
use std::sync::Arc;
pub use tempo_alloy::contracts::precompiles::{OUSD_ADDRESS, PATH_USD_ADDRESS};
use tempo_alloy::{
    TempoNetwork,
    accounts::TempoAccountsWallet,
    contracts::precompiles::{
        DEFAULT_FEE_TOKEN, IAccountKeychain, IFeeManager, INonce, IStablecoinDEX, ITIP20,
        ITIPFeeAMM, NONCE_PRECOMPILE_ADDRESS, STABLECOIN_DEX_ADDRESS, TIP_FEE_MANAGER_ADDRESS,
    },
    provider::TempoProviderExt,
};
use tempo_primitives::{
    TempoAddressExt,
    transaction::{TEMPO_EXPIRING_NONCE_KEY, calc_gas_balance_spending},
};

mod account_signer;
mod hardfork;
mod keystore;
mod lane;
pub mod pq;
mod session;
mod session_policy;
#[cfg(test)]
mod test_utils;
mod tip20;

pub use account_signer::TempoAccountSigner;
pub(crate) use auth::is_known_tempo_endpoint;
pub use auth::{AccessKeyOutcome, EnsureAccessKeyConfig, ensure_access_key};
pub use hardfork::{
    active_tempo_hardfork, ensure_expiring_nonce_discriminator_active, estimate_sponsored_gas,
    held_fallback_fee_tokens, is_tempo_hardfork_active,
};
pub use keystore::*;
pub use lane::{PaymentLane, PaymentLaneClassification, PaymentLaneReason, classify_payment_lane};
pub use session::*;
pub use session_policy::{
    GeneratedSessionKey, PreparedSessionAuthorization, SessionAuthorizationRequest,
    SessionSpendLimit,
};
pub use tip20::{
    TIP20_ALLOWED_LOGO_URI_SCHEMES, TIP20_MAX_LOGO_URI_BYTES, Tip20LogoUriValidationError,
    validate_tip20_logo_uri,
};

#[cfg(test)]
pub(crate) use test_utils::test_env_mutex;

#[cfg(test)]
mod tests;

/// Reserved Tempo TIP20 fee-token addresses created during Foundry genesis.
///
/// Unlike [`PATH_USD_ADDRESS`] and [`OUSD_ADDRESS`], these tokens are not defined by the
/// canonical `tempo-contracts` crate; they only exist in Foundry's local genesis setup, so
/// they are defined here as the single source of truth and re-exported elsewhere.
pub const ALPHA_USD_ADDRESS: Address = address!("0x20C0000000000000000000000000000000000001");
pub const BETA_USD_ADDRESS: Address = address!("0x20C0000000000000000000000000000000000002");
pub const THETA_USD_ADDRESS: Address = address!("0x20C0000000000000000000000000000000000003");

/// The balance a Tempo node answers `eth_getBalance` with, since Tempo has no native token.
pub const NATIVE_BALANCE_PLACEHOLDER: U256 =
    uint!(4242424242424242424242424242424242424242424242424242424242424242424242424242_U256);

/// Fee tokens the protocol falls back to from T13, in its order, when a transaction sets, stores
/// and infers none.
const FALLBACK_FEE_TOKENS: [Address; 2] = [PATH_USD_ADDRESS, OUSD_ADDRESS];

/// Gas sponsor configuration for Tempo fee-payer signatures.
#[derive(Clone, Debug)]
pub struct TempoSponsor {
    sponsor: Address,
    signer: Option<Arc<WalletSigner>>,
    signature: Option<Signature>,
}

impl TempoSponsor {
    pub const fn new(
        sponsor: Address,
        signer: Option<Arc<WalletSigner>>,
        signature: Option<Signature>,
    ) -> Self {
        Self { sponsor, signer, signature }
    }

    pub const fn sponsor(&self) -> Address {
        self.sponsor
    }

    /// Resolves the fee token paid by this sponsor and applies it to the transaction request.
    ///
    /// This must happen before computing a sponsor digest, because Tempo sponsor signatures commit
    /// to the fee token.
    pub async fn resolve_and_set_fee_token<N>(
        &self,
        provider: Option<&dyn Provider<N>>,
        tx: &mut N::TransactionRequest,
    ) -> Result<Option<Address>>
    where
        N: Network,
        N::TransactionRequest: FoundryTransactionBuilder<N>,
    {
        resolve_and_set_fee_token(provider, tx, Some(self.sponsor)).await
    }

    pub async fn attach_and_print<N: Network>(
        &self,
        tx: &mut N::TransactionRequest,
        sender: Address,
    ) -> Result<TempoSponsorPreview>
    where
        N::TransactionRequest: FoundryTransactionBuilder<N>,
    {
        if self.sponsor == sender {
            eyre::bail!(
                "invalid Tempo sponsorship: sponsor {} must not equal transaction sender",
                self.sponsor
            );
        }

        let digest = tx.compute_sponsor_hash(sender).ok_or_else(|| {
            eyre::eyre!(
                "failed to compute Tempo sponsor digest; make sure this is a complete Tempo AA transaction"
            )
        })?;

        let preview = TempoSponsorPreview {
            sponsor: self.sponsor,
            fee_token: tx.fee_token(),
            valid_before: tx.valid_before().map(|v| v.get()),
            valid_after: tx.valid_after().map(|v| v.get()),
            digest,
        };
        preview.print()?;

        let signature = if let Some(signature) = self.signature {
            signature
        } else if let Some(signer) = &self.signer {
            signer.sign_hash(&digest).await.context("failed to sign Tempo sponsor digest")?
        } else {
            eyre::bail!("missing Tempo sponsor signature or signer");
        };

        let recovered = signature
            .recover_address_from_prehash(&digest)
            .context("failed to recover Tempo sponsor signature")?;
        if recovered != self.sponsor {
            eyre::bail!(
                "Tempo sponsor signature recovered {recovered}, expected {}; the signature must \
                 cover this exact transaction's sponsor digest — when signing a digest produced \
                 with `--tempo.print-sponsor-hash`, pass the same --tempo.sponsor and pin --nonce, \
                 --gas-limit, --gas-price and --priority-gas-price on both commands so the \
                 digest does not change in between",
                self.sponsor
            );
        }
        if recovered == sender {
            eyre::bail!(
                "invalid Tempo sponsorship: recovered fee payer {recovered} must not equal transaction sender"
            );
        }

        tx.set_fee_payer_signature(signature);
        Ok(preview)
    }
}

/// User-visible sponsor digest metadata for a single outgoing Tempo transaction.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TempoSponsorPreview {
    pub sponsor: Address,
    pub fee_token: Option<Address>,
    pub valid_before: Option<u64>,
    pub valid_after: Option<u64>,
    pub digest: B256,
}

impl TempoSponsorPreview {
    pub fn print(&self) -> Result<()> {
        crate::sh_eprintln!("Tempo sponsor: {}", self.sponsor)?;
        crate::sh_eprintln!(
            "Tempo fee token: {}",
            self.fee_token.map_or_else(|| "network default".to_string(), |addr| addr.to_string())
        )?;
        crate::sh_eprintln!(
            "Tempo validity: after {}, before {}",
            self.valid_after.map_or_else(|| "none".to_string(), |v| v.to_string()),
            self.valid_before.map_or_else(|| "none".to_string(), |v| v.to_string())
        )?;
        crate::sh_eprintln!("Tempo sponsor digest: {:?}", self.digest)?;
        Ok(())
    }
}

/// The flag of a signer URI, whose errors name its role.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TempoSignerRole {
    /// `--tempo.sponsor-signer`.
    Sponsor,
    /// `--tempo.owner`.
    Owner,
}

/// Resolves a `--tempo.sponsor-signer` or `--tempo.owner` URI into a Foundry wallet signer.
pub async fn resolve_tempo_signer(spec: &str, role: TempoSignerRole) -> Result<WalletSigner> {
    let sponsor = role == TempoSignerRole::Sponsor;
    let role = if sponsor { "sponsor signer" } else { "owner key" };
    let spec = spec.trim();
    let (scheme, value) = spec
        .split_once("://")
        .map(|(scheme, value)| (scheme.to_ascii_lowercase(), value))
        .unwrap_or_else(|| (spec.to_ascii_lowercase(), ""));

    match scheme.as_str() {
        "env" => {
            if value.is_empty() {
                eyre::bail!("env:// {role} requires an environment variable name");
            }
            foundry_wallets::utils::create_private_key_signer(&signer_env_var(value)?)
        }
        "private-key" => {
            if value.is_empty() {
                eyre::bail!("private-key:// {role} requires a private key");
            }
            foundry_wallets::utils::create_private_key_signer(value)
        }
        "keystore" => {
            if value.is_empty() {
                eyre::bail!("keystore:// {role} requires a keystore path");
            }
            WalletOpts { keystore_path: Some(value.to_string()), ..Default::default() }
                .signer()
                .await
        }
        "account" => {
            if value.is_empty() {
                eyre::bail!("account:// {role} requires an account name");
            }
            WalletOpts { keystore_account_name: Some(value.to_string()), ..Default::default() }
                .signer()
                .await
        }
        "ledger" => {
            let raw = RawWalletOpts {
                hd_path: (!value.is_empty()).then(|| value.to_string()),
                ..Default::default()
            };
            WalletOpts { ledger: true, raw, ..Default::default() }.signer().await
        }
        "trezor" => {
            let raw = RawWalletOpts {
                hd_path: (!value.is_empty()).then(|| value.to_string()),
                ..Default::default()
            };
            WalletOpts { trezor: true, raw, ..Default::default() }.signer().await
        }
        "aws" => WalletOpts { aws: true, ..Default::default() }.signer().await,
        "gcp" => WalletOpts { gcp: true, ..Default::default() }.signer().await,
        "turnkey" => WalletOpts { turnkey: true, ..Default::default() }.signer().await,
        "azure" => WalletOpts { azure: true, ..Default::default() }.signer().await,
        "browser" => {
            let alternative = if sponsor { "--tempo.sponsor-sig or " } else { "" };
            eyre::bail!(
                "browser:// {role} is not supported by the current browser wallet API; use \
                 {alternative}another {role}"
            );
        }
        _ => {
            // Only name the scheme; the value itself may be a key.
            let scheme = if spec.contains("://") {
                format!("scheme `{scheme}://`")
            } else {
                "value without a scheme".to_string()
            };
            let post_quantum = if sponsor { "" } else { "ml-dsa-65://KEY, slh-dsa-128s://KEY, " };
            eyre::bail!(
                "unsupported Tempo {role} {scheme}; expected env://VAR, keystore://PATH, account://NAME, ledger://, trezor://, aws://, gcp://, turnkey://, azure://, {post_quantum}or private-key://KEY"
            );
        }
    }
}

/// Resolves a `--tempo.owner` URI into an owner key: a post-quantum key, or a signer that
/// [`resolve_tempo_signer`] resolves.
pub async fn resolve_tempo_owner_key(spec: &str) -> Result<ConfigurableAccountOwnerKey> {
    if let Some(key) = PqSigningKey::from_uri(spec)? {
        return Ok(key.into());
    }
    resolve_tempo_signer(spec, TempoSignerRole::Owner).await.map(Into::into)
}

/// Reads the environment variable `name` that a signer URI takes its key from.
fn signer_env_var(name: &str) -> Result<String> {
    std::env::var(name).map_err(|err| match err {
        std::env::VarError::NotPresent => {
            eyre::eyre!("environment variable named by env:// is not set")
        }
        std::env::VarError::NotUnicode(_) => {
            eyre::eyre!("environment variable named by env:// is not valid Unicode")
        }
    })
}

/// Placeholder rendered by `Debug` impls in place of secret key material.
fn redacted_debug(value: &str) -> &'static str {
    if value.trim().is_empty() { "<empty>" } else { "<redacted>" }
}

/// Resolves and applies the Tempo fee token selected by the network.
///
/// This must happen before computing a sponsor digest, because Tempo sponsor signatures commit to
/// the fee token. The selected network's request type decides whether a fee token applies, so a
/// local Tempo node is handled the same way as a canonical Tempo chain.
pub async fn resolve_and_set_fee_token<N>(
    provider: Option<&dyn Provider<N>>,
    tx: &mut N::TransactionRequest,
    fee_payer: Option<Address>,
) -> Result<Option<Address>>
where
    N: Network,
    N::TransactionRequest: FoundryTransactionBuilder<N>,
{
    if let Some(fee_token) = tx.fee_token() {
        return Ok(Some(fee_token));
    }
    if !tx.supports_fee_token() {
        return Ok(None);
    }
    let fee_payer = fee_payer.or_else(|| tx.from());
    let calls = tx.tempo_calls();
    let has_call_list = tx.has_tempo_call_list();
    let is_aa = tx.is_tempo_aa();
    let tx_from = tx.from();

    if keeps_fee_token_unset::<N>(tx) {
        return Ok(None);
    }

    let immediate_user_token =
        infer_fee_token_from_set_user_token_call(&calls, is_aa, tx_from, fee_payer);
    let stored_fee_token = if immediate_user_token.is_none()
        && let (Some(provider), Some(fee_payer)) = (provider, fee_payer)
    {
        stored_user_fee_token(provider, fee_payer).await?
    } else {
        None
    };
    let inferred_fee_token = if immediate_user_token.is_none()
        && stored_fee_token.is_none()
        && !calls.is_empty()
    {
        let inferred = infer_fee_token_from_tip20_calls(&calls, tx_from, fee_payer).or_else(|| {
            infer_fee_token_from_stablecoin_dex_calls(&calls, has_call_list, tx_from, fee_payer)
        });
        match (inferred, provider, fee_payer) {
            (Some((token, spent)), Some(provider), Some(fee_payer)) => {
                let max_fee = match (tx.gas_limit(), tx.max_fee_per_gas()) {
                    (Some(gas_limit), Some(max_fee_per_gas)) => {
                        calc_gas_balance_spending(gas_limit, max_fee_per_gas)
                    }
                    _ => U256::ZERO,
                };
                payable_inferred_fee_token(provider, fee_payer, token, spent, max_fee).await
            }
            (inferred, ..) => inferred.map(|(token, _)| token),
        }
    } else {
        None
    };
    let fee_token = immediate_user_token.or(stored_fee_token).or(inferred_fee_token);

    let Some(fee_token) = fee_token else { return Ok(None) };
    tx.set_fee_token(fee_token);
    Ok(Some(fee_token))
}

/// Whether no fee token is resolved for `tx`.
///
/// A resolved fee token would classify the request as Tempo AA. AA transactions require a
/// non-empty call list, which a contract creation lacks, and carry authorizations in their own
/// list, so an EIP-7702 request would silently lose its Ethereum authorization list. Both are left
/// as Ethereum transactions; the protocol selects the same fee token for them when charging fees.
fn keeps_fee_token_unset<N>(tx: &N::TransactionRequest) -> bool
where
    N: Network,
    N::TransactionRequest: FoundryTransactionBuilder<N>,
{
    (!tx.has_tempo_call_list() && tx.tempo_calls().iter().any(|(to, _)| to.is_create()))
        || (!tx.is_tempo_aa() && tx.authorization_list().is_some_and(|auths| !auths.is_empty()))
}

/// Returns the fee token `fee_payer` stored in the Tempo fee manager. Fails when the endpoint does
/// not serve the fee manager, as on a non-Tempo node.
pub async fn stored_user_fee_token<N>(
    provider: &dyn Provider<N>,
    fee_payer: Address,
) -> Result<Option<Address>>
where
    N: Network,
{
    let call = IFeeManager::userTokensCall { user: fee_payer };
    let tx = N::TransactionRequest::default()
        .with_to(TIP_FEE_MANAGER_ADDRESS)
        .with_input(call.abi_encode());
    let output = provider
        .call(tx)
        .await
        .wrap_err_with(|| format!("failed to resolve Tempo fee token for {fee_payer}"))?;
    let fee_token = IFeeManager::userTokensCall::abi_decode_returns(&output)
        .wrap_err("failed to decode Tempo fee token lookup")?;
    Ok((!fee_token.is_zero()).then_some(fee_token))
}

/// Picks the fee token for a transaction from whose calls the protocol infers `inferred`, which
/// the calls spend `spent` of.
///
/// The protocol pays with an inferred USD TIP-20 even when the fee cannot be swapped to the
/// validator's token or the calls spend the balance the fee needs; the node then rejects the
/// transaction or it reverts. Keeps `inferred` when `fee_payer` can pay `max_fee` with it after the
/// calls, otherwise picks the first fallback token it can pay with. Returns `None`, leaving the
/// choice to the protocol, when no candidate can pay.
async fn payable_inferred_fee_token<N: Network>(
    provider: &dyn Provider<N>,
    fee_payer: Address,
    inferred: Address,
    spent: U256,
    max_fee: U256,
) -> Option<Address> {
    if can_pay_fee(provider, fee_payer, inferred, spent.saturating_add(max_fee), max_fee).await {
        return Some(inferred);
    }
    for token in FALLBACK_FEE_TOKENS {
        if token != inferred && can_pay_fee(provider, fee_payer, token, max_fee, max_fee).await {
            return Some(token);
        }
    }
    None
}

/// Fee selection treats a missing token or failed balance lookup as a zero balance.
async fn fee_token_balance<N: Network>(
    provider: &dyn Provider<N>,
    token: Address,
    account: Address,
) -> U256 {
    let tx = N::TransactionRequest::default()
        .with_to(token)
        .with_input(ITIP20::balanceOfCall { account }.abi_encode());
    let Ok(output) = provider.call(tx).await else { return U256::ZERO };
    ITIP20::balanceOfCall::abi_decode_returns(&output).unwrap_or_default()
}

/// Returns whether `fee_payer` holds a non-zero balance of at least `needed` in `token`, and the
/// FeeAMM can swap `max_fee` of `token` to [`DEFAULT_FEE_TOKEN`].
///
/// Validators take PathUSD, the default validator token, or OUSD, which PathUSD pools to where
/// validators take it. A token pooled only with OUSD does not count, because a network where every
/// validator takes PathUSD rejects it. The FeeAMM only pools USD TIP-20s, so a pool also shows that
/// `token` is a valid fee token, and a token that does not exist yet has none. A failed read counts
/// as unable to pay.
async fn can_pay_fee<N: Network>(
    provider: &dyn Provider<N>,
    fee_payer: Address,
    token: Address,
    needed: U256,
    max_fee: U256,
) -> bool {
    let balance = fee_token_balance(provider, token, fee_payer);
    let swappable = async {
        if token == DEFAULT_FEE_TOKEN {
            return true;
        }
        let call = ITIPFeeAMM::getPoolCall { userToken: token, validatorToken: DEFAULT_FEE_TOKEN };
        let tx = N::TransactionRequest::default()
            .with_to(TIP_FEE_MANAGER_ADDRESS)
            .with_input(call.abi_encode());
        let Ok(output) = provider.call(tx).await else { return false };
        ITIPFeeAMM::getPoolCall::abi_decode_returns(&output).is_ok_and(|pool| {
            let reserve = U256::from(pool.reserveValidatorToken);
            !reserve.is_zero() && reserve >= max_fee
        })
    };
    let (balance, swappable) = tokio::join!(balance, swappable);
    swappable && !balance.is_zero() && balance >= needed
}

/// Returns the TIP-20 the protocol infers as fee token from `calls` and the amount they transfer.
fn infer_fee_token_from_tip20_calls(
    calls: &[(TxKind, &[u8])],
    tx_from: Option<Address>,
    fee_payer: Option<Address>,
) -> Option<(Address, U256)> {
    let mut spent = U256::ZERO;
    for (_, input) in calls {
        spent = spent.saturating_add(tip20_fee_token_call_amount(input)?);
    }

    let target = common_call_target(calls)?;
    if fee_payer != tx_from {
        return None;
    }
    target.is_tip20().then_some((target, spent))
}

/// Returns whether `calls` set their sender's fee token preference in the FeeManager, which the
/// fee token of the sender's later transactions is resolved from.
pub fn sets_user_fee_token(calls: &[(TxKind, &[u8])]) -> bool {
    calls.iter().any(|(to, input)| {
        *to == TxKind::Call(TIP_FEE_MANAGER_ADDRESS)
            && input.starts_with(&IFeeManager::setUserTokenCall::SELECTOR)
    })
}

/// Returns the TIP-20 the protocol infers as fee token from the calls of `tx`, sent and paid by
/// the same account, when it stores none. Foundry pins it only if it covers `tx`'s gas limit and
/// fees, so those must be set before resolving the fee token of such a request.
pub fn inferred_fee_token<N>(tx: &N::TransactionRequest) -> Option<Address>
where
    N: Network,
    N::TransactionRequest: FoundryTransactionBuilder<N>,
{
    let calls = tx.tempo_calls();
    let from = tx.from();
    infer_fee_token_from_tip20_calls(&calls, from, from)
        .or_else(|| {
            infer_fee_token_from_stablecoin_dex_calls(&calls, tx.has_tempo_call_list(), from, from)
        })
        .map(|(token, _)| token)
}

fn infer_fee_token_from_set_user_token_call(
    calls: &[(TxKind, &[u8])],
    is_aa: bool,
    tx_from: Option<Address>,
    fee_payer: Option<Address>,
) -> Option<Address> {
    if is_aa || fee_payer != tx_from {
        return None;
    }

    let (to, input) = calls.first()?;
    if *to != TxKind::Call(TIP_FEE_MANAGER_ADDRESS) {
        return None;
    }

    let call = IFeeManager::setUserTokenCall::abi_decode(input).ok()?;
    call.token.is_tip20().then_some(call.token)
}

/// Returns the swap input token the protocol infers as fee token from `calls` and the amount of it
/// the fee payer spends on the swap.
fn infer_fee_token_from_stablecoin_dex_calls(
    calls: &[(TxKind, &[u8])],
    has_call_list: bool,
    tx_from: Option<Address>,
    fee_payer: Option<Address>,
) -> Option<(Address, U256)> {
    if has_call_list && calls.len() != 1 {
        return None;
    }
    let (to, input) = calls.first()?;
    if *to != TxKind::Call(STABLECOIN_DEX_ADDRESS) {
        return None;
    }
    let (token, amount_in) = decode_stablecoin_dex_fee_token(input)?;
    Some((token, if fee_payer == tx_from { U256::from(amount_in) } else { U256::ZERO }))
}

fn common_call_target(calls: &[(TxKind, &[u8])]) -> Option<Address> {
    let mut targets = calls.iter().map(|(to, _)| match to {
        TxKind::Call(target) => Some(*target),
        TxKind::Create => None,
    });
    let target = targets.next()??;
    targets.all(|next| next == Some(target)).then_some(target)
}

/// Returns the amount a TIP-20 call that triggers fee token inference transfers, `None` for any
/// other call.
///
/// The protocol infers from the selector alone; calldata that does not decode cannot execute.
fn tip20_fee_token_call_amount(input: &[u8]) -> Option<U256> {
    let selector = input.get(..4)?;
    if selector == ITIP20::transferCall::SELECTOR {
        Some(ITIP20::transferCall::abi_decode(input).map_or(U256::ZERO, |call| call.amount))
    } else if selector == ITIP20::transferWithMemoCall::SELECTOR {
        Some(ITIP20::transferWithMemoCall::abi_decode(input).map_or(U256::ZERO, |call| call.amount))
    } else {
        None
    }
}

/// Returns the input token of a Stablecoin DEX swap and the most it spends of it.
fn decode_stablecoin_dex_fee_token(input: &[u8]) -> Option<(Address, u128)> {
    let selector = input.get(..4)?;
    let (token, amount_in) = if selector == IStablecoinDEX::swapExactAmountInCall::SELECTOR {
        IStablecoinDEX::swapExactAmountInCall::abi_decode(input)
            .ok()
            .map(|call| (call.tokenIn, call.amountIn))
    } else if selector == IStablecoinDEX::swapExactAmountOutCall::SELECTOR {
        IStablecoinDEX::swapExactAmountOutCall::abi_decode(input)
            .ok()
            .map(|call| (call.tokenIn, call.maxAmountIn))
    } else {
        None
    }?;
    token.is_tip20().then_some((token, amount_in))
}

/// Returns the known symbol for a Tempo fee token without making an RPC call.
pub const fn known_fee_token_symbol(fee_token: Address) -> Option<&'static str> {
    match fee_token {
        PATH_USD_ADDRESS => Some("PathUSD"),
        ALPHA_USD_ADDRESS => Some("AlphaUSD"),
        BETA_USD_ADDRESS => Some("BetaUSD"),
        THETA_USD_ADDRESS => Some("ThetaUSD"),
        OUSD_ADDRESS => Some("OUSD"),
        _ => None,
    }
}

async fn resolve_fee_token_symbol<N, P>(provider: &P, fee_token: Address) -> Option<String>
where
    N: Network,
    P: Provider<N>,
{
    if let Some(symbol) = known_fee_token_symbol(fee_token) {
        return Some(symbol.to_string());
    }

    let tx = N::TransactionRequest::default()
        .with_to(fee_token)
        .with_input(ITIP20::symbolCall.abi_encode());
    let output = provider.call(tx).await.ok()?;
    let symbol = ITIP20::symbolCall::abi_decode_returns(&output).ok()?;
    (!symbol.is_empty()).then_some(symbol)
}

/// Prints the fee token selected for display.
///
/// Unknown symbols are resolved on-chain only when a provider is supplied, because some provider
/// modes such as `--curl` must preserve the first RPC request for the user's intended action.
pub async fn maybe_print_fee_token<N, P>(
    provider: Option<&P>,
    fee_token: Option<Address>,
) -> Result<()>
where
    N: Network,
    P: Provider<N>,
{
    if let Some(fee_token) = fee_token {
        let symbol = match provider {
            Some(provider) => resolve_fee_token_symbol(provider, fee_token).await,
            None => known_fee_token_symbol(fee_token).map(str::to_owned),
        };
        match symbol {
            Some(symbol) => sh_status!("Paying gas in {} ({})", symbol, fee_token)?,
            None => sh_status!("Paying gas in {}", fee_token)?,
        }
    }
    Ok(())
}

/// Explains a node's "gas required exceeds allowance" gas estimation error for a Tempo request.
///
/// A Tempo node caps gas by the fee payer's fee-token balance, so the error does not say which
/// token is missing. Returns the fee tokens the payer could pay with, their balances and how to
/// choose or fund one, or `None` when `error` is another error, `request` does not pay fees in a
/// fee token, or the balance of the token the node charges covers the fee at the gas limit it
/// estimates up to, as when the transaction runs out of gas. The payer is `request`'s sender, so
/// callers skip sponsored requests.
pub async fn explain_fee_allowance_error<N, P>(
    provider: &P,
    request: &N::TransactionRequest,
    error: &impl std::fmt::Display,
) -> Option<String>
where
    N: Network,
    N::TransactionRequest: FoundryTransactionBuilder<N>,
    P: Provider<N>,
{
    if !request.supports_fee_token()
        || !error.to_string().contains("gas required exceeds allowance")
    {
        return None;
    }
    let payer = request.from()?;
    // Whether the node charges the first token, rather than the first fallback token held.
    let (tokens, charges_first) = match request.fee_token() {
        Some(token) => (vec![token], true),
        None => match stored_user_fee_token(provider, payer).await.ok().flatten() {
            Some(token) => (vec![token], true),
            None => {
                // The node caps gas by the token the protocol infers from the calls first.
                let inferred = inferred_fee_token::<N>(request);
                let mut tokens = Vec::from_iter(inferred);
                tokens.extend(FALLBACK_FEE_TOKENS.into_iter().filter(|t| Some(*t) != inferred));
                (tokens, inferred.is_some())
            }
        },
    };
    // The node caps gas by the charged fee token's balance only at a non-zero fee, and at most at
    // the request's or the block's gas limit; when that balance covers the fee at that limit, the
    // transaction ran out of gas instead.
    let fee_per_gas =
        request.max_fee_per_gas().or_else(|| request.gas_price()).filter(|fee| *fee != 0)?;
    let gas_cap = match request.gas_limit() {
        Some(gas_limit) => gas_limit,
        None => {
            provider.get_block_by_number(BlockNumberOrTag::Latest).await.ok()??.header().gas_limit()
        }
    };
    let max_fee = calc_gas_balance_spending(gas_cap, fee_per_gas);
    let mut balances = Vec::with_capacity(tokens.len());
    for token in tokens {
        balances.push((token, fee_token_balance(provider, token, payer).await));
    }
    let charged = if charges_first {
        balances.first()
    } else {
        balances.iter().find(|(_, balance)| !balance.is_zero())
    };
    if charged.is_some_and(|(_, balance)| *balance >= max_fee) {
        return None;
    }
    let mut listed = Vec::with_capacity(balances.len());
    for (token, balance) in balances {
        let balance = format_units(balance, 6).unwrap_or_else(|_| balance.to_string());
        let balance = balance.trim_end_matches('0').trim_end_matches('.');
        listed.push(match resolve_fee_token_symbol(provider, token).await {
            Some(symbol) => format!("{balance} {symbol} ({token})"),
            None => format!("{balance} of {token}"),
        });
    }
    let mut message = format!(
        "the Tempo fee payer {payer} holds {}, not enough for the transaction fee. Fund it, or \
         pass --tempo.fee-token with a USD TIP-20 it holds",
        listed.join(" and ")
    );
    if request.chain_id() != Some(NamedChain::Tempo as u64) {
        message.push_str(&format!(
            "; on a testnet, `cast rpc tempo_fundAddress {payer}` mints test fee tokens"
        ));
    }
    Some(message)
}

/// Explains a Tempo node's `CallNotAllowed` or `SpendingLimitExceeded` error for a transaction an
/// access key signs, or returns `error` unchanged.
///
/// Gas estimation returns the error as revert data of the call that failed it. The node names the
/// error when it rejects the transaction, which includes a fee over the key's spending limit: fees
/// the sender pays count against the limit for the fee token, so a key limited in one token fails
/// when the fee is charged in another. A contract can revert with an error of the same signature,
/// so callers pass only errors for access-key transactions, and a revert's hint says it likely
/// comes from the key.
pub fn explain_access_key_error(error: eyre::Report) -> eyre::Report {
    let message = format!("{error:#}");
    let reverted = |selector: [u8; 4]| message.contains(&hex::encode_prefixed(selector));
    // A revert names the error only when it is decoded, and the node reverts with the selector,
    // so a name in a revert is a contract's own error. Names within longer names, such as
    // `DelegateCallNotAllowed`, are other errors.
    let rejected = !message.contains("execution reverted");
    let named = |name: &str| {
        let in_word = |c: char| c.is_ascii_alphanumeric() || c == '_';
        rejected
            && message.match_indices(name).any(|(at, _)| {
                !message[..at].ends_with(in_word)
                    && !message[at + name.len()..].starts_with(in_word)
            })
    };
    let hint = if reverted(IAccountKeychain::CallNotAllowed::SELECTOR) {
        "the call likely falls outside the Tempo access key's scopes; send it with the owner key or \
         a key whose scopes allow it"
    } else if named("CallNotAllowed") {
        "the Tempo access key's scopes do not allow this call; send it with the owner key or a key \
         whose scopes allow it"
    } else if reverted(IAccountKeychain::SpendingLimitExceeded::SELECTOR) {
        "a call in the transaction likely spends more of a token than the Tempo access key's \
         remaining spending limit allows"
    } else if named("SpendingLimitExceeded") {
        "the transaction exceeds the Tempo access key's spending limit. Fees the sender pays count \
         against the limit for the fee token, so pass --tempo.fee-token with a token the key may \
         spend"
    } else {
        return error;
    };
    error.wrap_err(hint)
}

/// Resolves the signer and Tempo Accounts wallet selected by `wallet`, pinning the Tempo wallet
/// to `chain_id` when given.
///
/// `foundry-wallets` only describes the Tempo wallet so that it does not link its own
/// `tempo-alloy`; the wallet is built here with Foundry's.
pub async fn maybe_signer(
    wallet: &WalletOpts,
    chain_id: Option<u64>,
) -> Result<(Option<WalletSigner>, Option<TempoAccountsWallet>)> {
    let (signer, spec) = wallet.maybe_signer().await?;
    let tempo_wallet = match spec {
        None => None,
        Some(TempoWalletSpec::AccessKey { root_account, signer }) => {
            Some(TempoAccountsWallet::from_secp256k1(root_account, signer, None))
        }
        Some(TempoWalletSpec::Store { from }) => match try_tempo_accounts_wallet()? {
            Some(store) if store.has_account(from)? => Some(store),
            _ => None,
        },
    };
    let tempo_wallet = match chain_id {
        Some(chain_id) => tempo_wallet.map(|wallet| wallet.with_chain_id(chain_id)),
        None => tempo_wallet,
    };
    Ok((signer, tempo_wallet))
}

/// Returns the next nonce of `account` on the Tempo 2D nonce lane `nonce_key`, which the Nonce
/// Manager precompile counts apart from the protocol nonce. `nonce_key` must be a lane, see
/// [`is_lane_nonce_key`].
pub async fn lane_nonce<N: Network, P: Provider<N>>(
    provider: &P,
    account: Address,
    nonce_key: U256,
) -> Result<u64> {
    let call = INonce::getNonceCall { account, nonceKey: nonce_key };
    let request = N::TransactionRequest::default()
        .with_to(NONCE_PRECOMPILE_ADDRESS)
        .with_input(call.abi_encode());
    let output = provider.call(request).await?;
    Ok(INonce::getNonceCall::abi_decode_returns(&output)?)
}

/// Returns whether `nonce_key` selects a 2D nonce lane with its own counter: any key but the
/// protocol key `0` and the expiring nonce key.
pub fn is_lane_nonce_key(nonce_key: U256) -> bool {
    !nonce_key.is_zero() && nonce_key != TEMPO_EXPIRING_NONCE_KEY
}

/// Why `--browser` rejects Tempo transaction options.
pub const BROWSER_TEMPO_OPTIONS_ERROR: &str = "Tempo transaction options cannot be combined with \
    --browser: browser wallets sign standard EVM transactions";

/// Rejects a request a browser wallet would sign wrongly: the page hands it to a standard EVM
/// wallet, which drops every Tempo transaction field, such as a nonce key, validity window or
/// calls.
pub fn ensure_browser_request<N>(tx: &N::TransactionRequest) -> Result<()>
where
    N: Network,
    N::TransactionRequest: FoundryTransactionBuilder<N>,
{
    eyre::ensure!(!tx.is_tempo_aa(), BROWSER_TEMPO_OPTIONS_ERROR);
    Ok(())
}

/// Remaining spending limit for `token` and, on T3+, the current period end.
pub async fn remaining_limit<P: Provider<TempoNetwork>>(
    provider: &P,
    root_account: Address,
    key_address: Address,
    token: Address,
    is_t3: bool,
) -> Result<(U256, Option<u64>)> {
    if is_t3 {
        let limit = provider
            .get_keychain_remaining_limit_with_period(root_account, key_address, token)
            .await?;
        Ok((limit.remaining, Some(limit.periodEnd)))
    } else {
        let remaining = provider
            .account_keychain()
            .getRemainingLimit(root_account, key_address, token)
            .call()
            .await?;
        Ok((remaining, None))
    }
}
