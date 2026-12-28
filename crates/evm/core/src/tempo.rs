//! Tempo precompile and contract initialization for Foundry.
//!
//! This module provides the core initialization logic for Tempo-specific precompiles,
//! fee tokens (PathUSD, AlphaUSD, BetaUSD, ThetaUSD, OUSD), zone contracts, and standard contracts.
//!
//! It includes the shared genesis initialization function used by both anvil and forge.

use alloy_primitives::{Address, B256, Bytes, KECCAK256_EMPTY, U256, address, b256, keccak256};
use evm2::{
    bytecode::Bytecode,
    evm::{CacheDB, DbResult, DynDatabase},
};
use tempo_contracts::{
    ARACHNID_CREATE2_FACTORY_ADDRESS, CREATEX_ADDRESS, CreateX, MULTICALL3_ADDRESS, Multicall3,
    PERMIT2_ADDRESS, Permit2, SAFE_DEPLOYER_ADDRESS, SafeDeployer,
    contracts::ARACHNID_CREATE2_FACTORY_BYTECODE,
    precompiles::{
        INITIAL_FACTORY_OWNER, InitialZoneFactoryAccount, VALIDATOR_CONFIG_ADDRESS,
        ZONE_FACTORY_ADDRESS, initial_zone_factory_state, t13_zone_factory_state,
        t14_zone_factory_state, t15_zone_factory_state,
    },
};
use tempo_hardfork::TempoHardfork;
use tempo_precompiles::{
    error::TempoPrecompileError,
    storage::StorageCtx,
    tip20::{ITIP20, TIP20Token},
    tip20_factory::{TIP20Factory, createTokenCall},
    validator_config,
};

use crate::constants::SYSTEM_PRECOMPILE_STUB;

pub use foundry_common::tempo::{
    ALPHA_USD_ADDRESS, BETA_USD_ADDRESS, OUSD_ADDRESS, PATH_USD_ADDRESS, THETA_USD_ADDRESS,
};
pub use foundry_evm_networks::{
    TEMPO_PRECOMPILE_ADDRESSES, active_tempo_precompile_addresses, is_tempo_precompile_active_at,
};
pub use tempo_contracts::precompiles::{
    ACCOUNT_KEYCHAIN_ADDRESS, ADDRESS_REGISTRY_ADDRESS, IAccountKeychain, IAddressRegistry,
    IFeeManager, IReceivePolicyGuard, ISignatureVerifier, IStablecoinDEX, ITIP20ChannelReserve,
    ITIP403Registry, RECEIVE_POLICY_GUARD_ADDRESS, SIGNATURE_VERIFIER_ADDRESS,
    STABLECOIN_DEX_ADDRESS, TIP_FEE_MANAGER_ADDRESS, TIP20_CHANNEL_RESERVE_ADDRESS,
    TIP20_FACTORY_ADDRESS, TIP403_REGISTRY_ADDRESS,
};
pub use tempo_precompiles::{
    address_registry::{AddressRegistry, IMPLICIT_APPROVAL_LIST, is_implicitly_approved},
    signature_verifier::SignatureVerifier,
    stablecoin_dex::StablecoinDEX,
    tip_fee_manager::TipFeeManager,
    tip20::is_tip20_prefix,
    tip20_channel_reserve::TIP20ChannelReserve,
};

/// The creator and salt with which the TIP-20 factory puts OUSD at [`OUSD_ADDRESS`], its mainnet
/// and Moderato address, as in Tempo's localnet genesis.
const OUSD_CREATOR: Address = address!("0x22c01F26b74c808C89bbBaBDC31A4f03bDD4A020");
const OUSD_SALT: B256 = b256!("0xf33dc2a859c2e7b057c1b3c1d2c3dd002405b1afab213e14d51cf86bd941e73b");

/// All well-known TIP20 fee token addresses on Tempo networks.
///
/// Not every genesis creates OUSD, so its address may have no code.
pub const TEMPO_TIP20_TOKENS: &[Address] = &[PATH_USD_ADDRESS, OUSD_ADDRESS];

/// Inner genesis initialization logic. Must be called within a [`StorageCtx`] scope
/// (either via [`StorageCtx::enter`] or [`StorageCtx::enter_evm`]).
/// Returns whether genesis code was installed rather than already initialized.
pub fn initialize_tempo_genesis_inner(
    admin: Address,
    recipient: Address,
    hardfork: TempoHardfork,
) -> Result<bool, TempoPrecompileError> {
    initialize_tempo_genesis_inner_with_precompiles(
        admin,
        recipient,
        active_tempo_precompile_addresses(hardfork),
    )
}

/// Inner genesis initialization for Forge's local test EVM.
///
/// Forge tests use sentinel bytecode to identify well-known Tempo precompile accounts, even when
/// the current setup spec is earlier than the precompile's activation hardfork. This does not
/// affect hardfork-aware execution, which remains handled by the precompile lookup. The zone
/// contracts are ordinary bytecode, so they follow the setup spec.
pub fn initialize_tempo_test_genesis_inner(
    admin: Address,
    recipient: Address,
) -> Result<(), TempoPrecompileError> {
    if initialize_tempo_genesis_inner_with_precompiles(
        admin,
        recipient,
        TEMPO_PRECOMPILE_ADDRESSES.iter().copied(),
    )? {
        install_zone_contracts(admin)?;
    }
    Ok(())
}

fn initialize_tempo_genesis_inner_with_precompiles(
    admin: Address,
    recipient: Address,
    precompiles: impl IntoIterator<Item = Address>,
) -> Result<bool, TempoPrecompileError> {
    // Idempotent: PATH_USD is the first token created during genesis; if it already exists, skip.
    if TIP20Factory::new().is_tip20(PATH_USD_ADDRESS)? {
        return Ok(false);
    }

    let mut ctx = StorageCtx;

    // Set sentinel bytecode for precompile addresses
    for precompile in precompiles {
        ctx.set_code(precompile, Bytes::from_static(SYSTEM_PRECOMPILE_STUB))?;
    }

    // The other genesis tokens use PathUSD as their quote token.
    let path_usd =
        create_and_mint_token(PATH_USD_ADDRESS, "PathUSD", Address::ZERO, admin, recipient)?;
    for (address, symbol) in [
        (ALPHA_USD_ADDRESS, "AlphaUSD"),
        (BETA_USD_ADDRESS, "BetaUSD"),
        (THETA_USD_ADDRESS, "ThetaUSD"),
    ] {
        create_and_mint_token(address, symbol, path_usd, admin, recipient)?;
    }

    // Initialize ValidatorConfig with admin as owner
    ctx.sstore(VALIDATOR_CONFIG_ADDRESS, validator_config::slots::OWNER, admin.into_word().into())?;

    // Create OUSD at its mainnet and Moderato address, as Tempo's localnet genesis does. From
    // T13 it is the second fallback fee token.
    let ousd_token_address = TIP20Factory::new().create_token(
        OUSD_CREATOR,
        createTokenCall {
            name: "OpenUSD".into(),
            symbol: "OUSD".into(),
            currency: "USD".into(),
            quoteToken: path_usd,
            salt: OUSD_SALT,
            admin,
        },
    )?;
    debug_assert_eq!(ousd_token_address, OUSD_ADDRESS);
    mint_genesis_token(ousd_token_address, admin, recipient)?;

    // Set bytecode for standard contracts.
    for (address, code) in tempo_genesis_contracts() {
        ctx.set_code(address, code)?;
    }

    Ok(true)
}

/// Creates a reserved USD token whose name matches its symbol.
fn create_and_mint_token(
    address: Address,
    symbol: &str,
    quote_token: Address,
    admin: Address,
    recipient: Address,
) -> Result<Address, TempoPrecompileError> {
    let token_address = TIP20Factory::new().create_token_reserved_address(
        address,
        symbol,
        symbol,
        "USD",
        quote_token,
        admin,
    )?;
    mint_genesis_token(token_address, admin, recipient)?;
    Ok(token_address)
}

/// Grants `admin` the issuer role and mints the genesis balance to `recipient` and `admin`.
fn mint_genesis_token(
    token_address: Address,
    admin: Address,
    recipient: Address,
) -> Result<(), TempoPrecompileError> {
    let mint_amount = U256::from(u64::MAX);
    let mut token = TIP20Token::from_address(token_address)?;
    token.grant_role_internal(admin, TIP20Token::issuer_role())?;
    token.mint(admin, ITIP20::mintCall { to: recipient, amount: mint_amount })?;
    if admin != recipient {
        token.mint(admin, ITIP20::mintCall { to: admin, amount: mint_amount })?;
    }
    Ok(())
}

/// Standard contracts and their runtime bytecode installed by Tempo genesis initialization.
pub fn tempo_genesis_contracts() -> impl Iterator<Item = (Address, Bytes)> {
    [
        (MULTICALL3_ADDRESS, Multicall3::DEPLOYED_BYTECODE.clone()),
        (CREATEX_ADDRESS, CreateX::DEPLOYED_BYTECODE.clone()),
        (SAFE_DEPLOYER_ADDRESS, SafeDeployer::DEPLOYED_BYTECODE.clone()),
        (PERMIT2_ADDRESS, Permit2::DEPLOYED_BYTECODE.clone()),
        (ARACHNID_CREATE2_FACTORY_ADDRESS, ARACHNID_CREATE2_FACTORY_BYTECODE),
    ]
    .into_iter()
}

/// Installs the zone contracts of the active hardfork, as Tempo does when it activates the fork.
///
/// A missing ZoneFactory is created with `owner`. An existing one keeps its storage, and only the
/// shared runtimes that an earlier hardfork installed are replaced. Must be called within a
/// [`StorageCtx`] scope.
pub fn install_zone_contracts(owner: Address) -> Result<(), TempoPrecompileError> {
    let mut ctx = StorageCtx;
    let accounts = outdated_zone_accounts(ctx.spec(), owner, |address| {
        StorageCtx.with_account_info(address, |info| Ok(info.code_hash))
    })?;
    for InitialZoneFactoryAccount { address, code, storage } in accounts {
        ctx.set_code(address, code)?;
        if let Some((slot, value)) = storage {
            ctx.sstore(address, slot, value)?;
        }
    }
    Ok(())
}

/// Installs the zone contracts of `hardfork` in the accepted state `db` of a fork, like
/// [`install_zone_contracts`] with Tempo's initial factory owner.
///
/// This writes below the transaction overlay, so a fork selected by a running transaction gets the
/// contracts without warming them or journaling the change.
pub fn install_fork_zone_contracts<DB: DynDatabase>(
    db: &mut CacheDB<DB>,
    hardfork: TempoHardfork,
) -> DbResult<()> {
    let accounts = outdated_zone_accounts(hardfork, INITIAL_FACTORY_OWNER, |address| {
        Ok(db.get_account(&address)?.map_or(KECCAK256_EMPTY, |info| info.code_hash))
    })?;
    for InitialZoneFactoryAccount { address, code, storage } in accounts {
        let info = db.get_account(&address)?.unwrap_or_default();
        db.insert_account_info(&address, info.with_code(Bytecode::new_raw(code)));
        if let Some((slot, value)) = storage {
            db.insert_account_storage(&address, &slot, &value);
        }
    }
    Ok(())
}

/// Returns the zone accounts to write to a state whose code hashes `code_hash` reads, so that it
/// has the zone contracts of `hardfork`.
///
/// Without a ZoneFactory these are all of them, created with `owner`. Otherwise they are the shared
/// runtimes that still have the code of an earlier hardfork.
fn outdated_zone_accounts<E>(
    hardfork: TempoHardfork,
    owner: Address,
    mut code_hash: impl FnMut(Address) -> Result<B256, E>,
) -> Result<Vec<InitialZoneFactoryAccount>, E> {
    let Some(accounts) = zone_accounts(hardfork, owner) else { return Ok(Vec::new()) };
    if code_hash(ZONE_FACTORY_ADDRESS)? == KECCAK256_EMPTY {
        return Ok(accounts.into());
    }

    let earlier = TempoHardfork::VARIANTS
        .iter()
        .filter(|fork| **fork < hardfork)
        .filter_map(|fork| zone_accounts(*fork, owner))
        .flatten()
        .map(|account| (account.address, keccak256(&account.code)))
        .collect::<Vec<_>>();
    let [_factory, runtimes @ ..] = accounts;
    let mut outdated = Vec::new();
    for runtime in runtimes {
        let current = code_hash(runtime.address)?;
        if current != keccak256(&runtime.code) && earlier.contains(&(runtime.address, current)) {
            outdated.push(runtime);
        }
    }
    Ok(outdated)
}

/// Returns the ZoneFactory and the shared zone runtimes at `hardfork`, or `None` before T10.
fn zone_accounts(
    hardfork: TempoHardfork,
    owner: Address,
) -> Option<[InitialZoneFactoryAccount; 4]> {
    if hardfork.is_t15() {
        Some(t15_zone_factory_state(owner))
    } else if hardfork.is_t14() {
        Some(t14_zone_factory_state(owner))
    } else if hardfork.is_t13() {
        Some(t13_zone_factory_state(owner))
    } else if hardfork.is_t10() {
        Some(initial_zone_factory_state(owner))
    } else {
        None
    }
}
