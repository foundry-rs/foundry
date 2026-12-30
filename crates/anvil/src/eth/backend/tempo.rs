//! Tempo precompile and fee token initialization for Anvil.
//!
//! When running in Tempo mode, Anvil needs to set up Tempo-specific precompiles
//! and fee tokens (PathUSD, AlphaUSD, BetaUSD, ThetaUSD, OUSD) to enable proper
//! transaction validation. It also installs the zone contracts of the hardfork.
//!
//! Tempo precompile storage runs on a Tempo evm2 EVM over Anvil's `Db`, using the shared
//! initialization logic from `foundry-evm-core`; the changed state is written back to the `Db`.

use super::{
    db::{DatabaseRef, Db, EvmDb},
    env::EvmEnv,
    evm::{EvmOptions, TempoEvmNetwork, build_evm},
    genesis::GenesisConfig,
};
use crate::eth::error::BlockchainError;
use alloy_primitives::{Address, U256, address};
use anvil_core::types::TempoCreateTokenRequest;
use evm2::evm::{
    AccountChangeRef, BlockStateAccumulator, DynDatabase, StateChangeSink, StorageChange,
};
use foundry_evm_core::{
    backend::DatabaseResult,
    tempo::{
        ALPHA_USD_ADDRESS, BETA_USD_ADDRESS, OUSD_ADDRESS, PATH_USD_ADDRESS, THETA_USD_ADDRESS,
        active_tempo_precompile_addresses, initialize_tempo_genesis_inner, install_zone_contracts,
        tempo_genesis_contracts,
    },
};
use foundry_evm_hardforks::FoundryHardfork;
use std::collections::{BTreeMap, BTreeSet};
use tempo_contracts::precompiles::INITIAL_FACTORY_OWNER;
use tempo_evm::TempoStateAccess;
use tempo_hardfork::TempoHardfork;
use tempo_precompiles::{
    ACCOUNT_KEYCHAIN_ADDRESS, ADDRESS_REGISTRY_ADDRESS, CONFIGURABLE_ACCOUNT_ADDRESS,
    CURRENT_COMMITTEE_ADDRESS, NONCE_PRECOMPILE_ADDRESS, RECEIVE_POLICY_GUARD_ADDRESS,
    SIGNATURE_VERIFIER_ADDRESS, STABLECOIN_DEX_ADDRESS, STORAGE_CREDITS_ADDRESS,
    TIP_FEE_MANAGER_ADDRESS, TIP20_CHANNEL_RESERVE_ADDRESS, TIP20_FACTORY_ADDRESS,
    TIP403_REGISTRY_ADDRESS, VALIDATOR_CONFIG_ADDRESS, VALIDATOR_CONFIG_V2_ADDRESS,
    ZONE_FACTORY_ADDRESS, ZONE_VERIFIER_ADDRESS,
    account_keychain::{
        AccountKeychain,
        IAccountKeychain::{KeyRestrictions, SignatureType},
    },
    error::TempoPrecompileError,
    storage::{ContractStorage, Handler, StorageActions, StorageCtx},
    tip_fee_manager::{IFeeManager, TipFeeManager},
    tip20::{
        IRolesAuth, ITIP20, TIP20Error, TIP20Token, Tip20TokenMetadata, U128_MAX, USD_CURRENCY,
        roles::UNGRANTABLE_ROLE,
    },
    tip20_factory::{TIP20Factory, TIP20FactoryError},
};
use tempo_primitives::TempoAddressExt;

const SENDER: Address = address!("0x1804c8AB1F12E6bbf3894d4083f33e07309d1f38");
const ADMIN: Address = address!("0x5615dEB798BB3E4dFa0139dFa1b3D433Cc23b72f");

/// Fee token balance each test account gets: u64::MAX, safe since u128::MAX can hold ~18
/// quintillion u64::MAX values.
const TEST_ACCOUNT_FEE_TOKEN_BALANCE: U256 = U256::from_limbs([u64::MAX, 0, 0, 0]);

/// The fee tokens of Tempo's localnet genesis, which the testnet faucet also mints.
const FEE_TOKENS: [Address; 5] =
    [PATH_USD_ADDRESS, ALPHA_USD_ADDRESS, BETA_USD_ADDRESS, THETA_USD_ADDRESS, OUSD_ADDRESS];

/// The amount of each token the testnet faucet mints: one million units with 6 decimals.
const FAUCET_AMOUNT: U256 = U256::from_limbs([1_000_000_000_000, 0, 0, 0]);

/// Runs `f` in a Tempo precompile storage context over `db` at `env`, then writes the state it
/// changed back to `db` only if every operation succeeds.
///
/// The context executes on a Tempo evm2 EVM, so precompile storage follows the same rules as
/// transactions.
pub fn with_tempo_storage<R>(
    db: &mut dyn Db,
    env: &EvmEnv,
    hardfork: FoundryHardfork,
    f: impl FnOnce() -> Result<R, BlockchainError>,
) -> Result<R, BlockchainError> {
    let opts = EvmOptions { hardfork, ..Default::default() };
    let (result, changes) = {
        let state: &dyn DatabaseRef = &*db;
        let mut evm = build_evm::<TempoEvmNetwork>(state, env, &opts)?;
        evm.set_database(EvmDb::for_storage(state));
        let result = StorageCtx::enter_evm_without_tip1060_accounting(&mut evm, f)?;
        evm.state_mut().commit_transaction();
        let changes = overlay_changes(state, &evm.overlay_db().cache)?;
        (result, changes)
    };
    db.commit(&changes);
    Ok(result)
}

/// Returns the accounts and slots of `cache` that differ from `db`.
fn overlay_changes(
    db: &dyn DatabaseRef,
    cache: &evm2::evm::Cache,
) -> Result<BlockStateAccumulator, BlockchainError> {
    let mut changes = BlockStateAccumulator::new();
    for (address, info) in &cache.accounts {
        let Some(info) = info else { continue };
        let original = db.basic_ref(*address)?;
        if original.as_ref() == Some(info) {
            continue;
        }
        if let Some(code) = info.code.as_ref().or_else(|| cache.contracts.get(&info.code_hash)) {
            let Ok(()) = changes.bytecode(info.code_hash, code);
        }
        // Keep Anvil's original account, including empty accounts with unrelated storage.
        let Ok(()) = changes.account(AccountChangeRef {
            address: *address,
            original: original.as_ref(),
            current: Some(info),
            created: false,
            selfdestructed: false,
        });
    }
    for (address, slots) in &cache.storage {
        for (slot, value) in &slots.slots {
            let original = db.storage_ref(*address, *slot)?;
            if original != *value {
                let Ok(()) = StateChangeSink::storage(
                    &mut changes,
                    StorageChange { address: *address, key: *slot, original, current: *value },
                );
            }
        }
    }
    Ok(changes)
}

/// Initialize Tempo precompiles and fee tokens for Anvil.
///
/// This sets up the same precompiles and tokens as Tempo's genesis, enabling
/// proper fee token validation for transactions.
///
/// Additionally, mints fee tokens to the genesis test accounts so they can
/// send transactions in Tempo mode. Test account balances, keys and fee tokens, and FeeAMM pools,
/// that the genesis alloc sets explicitly are left as is.
///
/// Zones can be created by the first test account, which owns the ZoneFactory unless the genesis
/// alloc already has one.
///
/// Installing genesis code sets nonce 1 for ordinary contracts, native precompiles and fee tokens.
/// Reinitializing an existing genesis preserves nonces except for FeeManager, whose code is always
/// installed.
pub fn initialize_tempo_precompiles(
    db: &mut dyn Db,
    env: &EvmEnv,
    genesis: &GenesisConfig,
    hardfork: FoundryHardfork,
) -> Result<(), BlockchainError> {
    initialize_tempo_precompiles_funding(db, env, genesis, hardfork).map(drop)
}

/// Like [`initialize_tempo_precompiles`], and returns what it funded.
pub(crate) fn initialize_tempo_precompiles_funding(
    db: &mut dyn Db,
    env: &EvmEnv,
    genesis: &GenesisConfig,
    hardfork: FoundryHardfork,
) -> Result<TempoFunding, BlockchainError> {
    let (initialized, funding) = with_tempo_storage(db, env, hardfork, || {
        initialize_tempo_genesis(genesis, hardfork)
            .map_err(|err| BlockchainError::Message(format!("failed to initialize Tempo: {err}")))
    })?;
    let addresses = tempo_genesis_contracts()
        .map(|(address, _)| address)
        .chain(active_tempo_precompile_addresses(hardfork.into()))
        .chain(FEE_TOKENS)
        .filter(|address| initialized || *address == TIP_FEE_MANAGER_ADDRESS);
    for address in addresses {
        db.set_nonce(address, 1)?;
    }
    Ok(funding)
}

/// Loads the state [`fund_fork_test_accounts`] reads for `account`, so a fork database can fetch
/// it concurrently before the write lock serializes those reads.
pub fn prefetch_fork_test_account(
    db: &dyn DatabaseRef,
    account: Address,
    hardfork: TempoHardfork,
) -> DatabaseResult<()> {
    let slot = TipFeeManager::new().user_tokens[account].slot();
    let preferred = Address::from_word(db.storage_ref(TIP_FEE_MANAGER_ADDRESS, slot)?.into());
    for &token in hardfork.fallback_fee_tokens().iter().chain([&preferred]) {
        if token.is_tip20() && db.basic_ref(token)?.is_some() {
            let slot = TIP20Token::from_address_unchecked(token).balances[account].slot();
            db.storage_ref(token, slot)?;
        }
    }
    Ok(())
}

/// Tops up test accounts on a forked Tempo chain to the fee token balance a fresh genesis mints.
///
/// Each account is funded only in the token it pays fees with by default: its preferred fee
/// token, or else the fallback fee token it already holds the most of, so funding does not change
/// which token pays. The top-up is accounted like a mint, keeping the total supply and pre-T8
/// opted-in reward supply consistent, without the issuer role the local node lacks on a forked
/// chain. Unlike a mint, the top-up raises the supply cap by its amount, so the account can always
/// pay fees and the token keeps the headroom it had for real mints. A balance set explicitly in
/// the genesis alloc is left as is.
pub fn fund_fork_test_accounts(
    db: &mut dyn Db,
    env: &EvmEnv,
    genesis: &GenesisConfig,
    hardfork: FoundryHardfork,
) -> Result<(), BlockchainError> {
    fund_fork_test_accounts_funding(db, env, genesis, hardfork).map(drop)
}

/// Like [`fund_fork_test_accounts`], and returns what it funded.
pub(crate) fn fund_fork_test_accounts_funding(
    db: &mut dyn Db,
    env: &EvmEnv,
    genesis: &GenesisConfig,
    hardfork: FoundryHardfork,
) -> Result<TempoFunding, BlockchainError> {
    with_tempo_storage(db, env, hardfork, || {
        (|| -> Result<TempoFunding, TempoPrecompileError> {
            let mut funding = TempoFunding::default();
            let factory = TIP20Factory::new();
            let fallback_tokens = TempoHardfork::from(hardfork).fallback_fee_tokens();
            for &account in &genesis.accounts {
                let mut fee_token = TipFeeManager::new().user_tokens[account].read()?;
                funding.accounts.push(((!fee_token.is_zero()).then_some(fee_token), Vec::new()));
                if fee_token.is_zero() {
                    let mut richest = U256::ZERO;
                    // An undeployed token reads as a zero balance and is skipped below.
                    for &token in fallback_tokens {
                        let balance =
                            TIP20Token::from_address_unchecked(token).balances[account].read()?;
                        if fee_token.is_zero() || balance > richest {
                            (fee_token, richest) = (token, balance);
                        }
                    }
                }
                if !factory.is_tip20(fee_token)? {
                    continue;
                }
                let mut token = TIP20Token::from_address(fee_token)?;
                if genesis.allocates_storage(fee_token, token.balances[account].slot()) {
                    continue;
                }
                let amount =
                    TEST_ACCOUNT_FEE_TOKEN_BALANCE.saturating_sub(token.balances[account].read()?);
                if amount.is_zero() {
                    continue;
                }
                mint_without_issuer(&mut token, account, amount)?;
                if let Some((_, minted)) = funding.accounts.last_mut() {
                    minted.push((fee_token, amount));
                }
            }
            Ok(funding)
        })()
        .map_err(|err| {
            BlockchainError::Message(format!("failed to fund Tempo fork accounts: {err}"))
        })
    })
}

/// Installs the zone contracts of a hardfork that the forked chain has not activated yet.
///
/// A ZoneFactory that the chain already has keeps its owner and zones. A missing one gets Tempo's
/// protocol owner, so creating a zone there takes `anvil_impersonateAccount` for that owner and
/// `tempo_fundAddress` for its fees.
pub fn install_fork_zone_contracts(
    db: &mut dyn Db,
    env: &EvmEnv,
    hardfork: FoundryHardfork,
) -> Result<(), BlockchainError> {
    with_tempo_storage(db, env, hardfork, || {
        install_zone_contracts(INITIAL_FACTORY_OWNER).map_err(|err| {
            BlockchainError::Message(format!("failed to install Tempo zone contracts: {err}"))
        })
    })
}

/// Mints each deployed testnet faucet token to `account`, like `tempo_fundAddress` on Moderato.
///
/// Must run within a [`StorageCtx`] scope. Tokens the chain lacks, such as OUSD on a fork of an
/// earlier block, are skipped.
pub fn fund_faucet_account(account: Address) -> Result<(), TempoPrecompileError> {
    let factory = TIP20Factory::new();
    for token in FEE_TOKENS {
        if factory.is_tip20(token)? {
            mint_without_issuer(&mut TIP20Token::from_address(token)?, account, FAUCET_AMOUNT)?;
        }
    }
    Ok(())
}

/// Credits `amount` to `account` like a mint, keeping the total supply and reward accounting
/// consistent, without the issuer role that a local node may lack on a fork or a custom genesis.
///
/// The supply cap rises by `amount`, up to its maximum, so later mints keep the headroom the token
/// had before.
fn mint_without_issuer(
    token: &mut TIP20Token,
    account: Address,
    amount: U256,
) -> Result<(), TempoPrecompileError> {
    token.handle_rewards_on_mint(account, amount)?;
    let supply = token
        .total_supply()?
        .checked_add(amount)
        .ok_or_else(TempoPrecompileError::under_overflow)?;
    token.total_supply.write(supply)?;
    let supply_cap = token.supply_cap()?.saturating_add(amount).min(U128_MAX);
    token.supply_cap.write(supply_cap)?;
    token.increment_balance(account, amount)
}

fn initialize_tempo_genesis(
    genesis: &GenesisConfig,
    hardfork: FoundryHardfork,
) -> Result<(bool, TempoFunding), TempoPrecompileError> {
    let initialized = initialize_tempo_genesis_inner(ADMIN, SENDER, hardfork.into())?;
    // Unlike the token admin, the factory owner needs a key: only it can create zones. The first
    // test account also administers Tempo's localnet genesis.
    install_zone_contracts(genesis.accounts.first().copied().unwrap_or(ADMIN))?;
    // A genesis that already has the tokens, such as one passed with `--init`, may lack the
    // ones added later, such as OUSD.
    let factory = TIP20Factory::new();
    let mut tokens = Vec::with_capacity(FEE_TOKENS.len());
    for token in FEE_TOKENS {
        if factory.is_tip20(token)? {
            tokens.push(token);
        }
    }

    let mut funding = TempoFunding {
        symbols: Vec::new(),
        accounts: vec![Default::default(); genesis.accounts.len()],
    };
    let mint = |accounts: &[Address], mut record: Option<&mut TempoFunding>| {
        for &address in &tokens {
            let mut token = TIP20Token::from_address(address)?;
            if let Some(funding) = record.as_deref_mut()
                // Symbols only label the banner, so an unreadable one is left out.
                && let Ok(symbol) = token.symbol()
            {
                funding.symbols.push((address, symbol));
            }
            for (idx, &account) in accounts.iter().enumerate() {
                if !genesis.allocates_storage(address, token.balances[account].slot()) {
                    mint_without_issuer(&mut token, account, TEST_ACCOUNT_FEE_TOKEN_BALANCE)?;
                    if let Some(funding) = record.as_deref_mut() {
                        funding.accounts[idx].1.push((address, TEST_ACCOUNT_FEE_TOKEN_BALANCE));
                    }
                }
            }
        }
        Ok::<_, TempoPrecompileError>(())
    };
    mint(&genesis.accounts, Some(&mut funding))?;

    // Each test account authorizes its own secp256k1 key, which Tempo rejects from T16.
    let mut keychain = AccountKeychain::new();
    for &account in &genesis.accounts {
        let slot = keychain.keys[account][account].base_slot();
        if StorageCtx.spec().is_t16() || genesis.allocates_storage(ACCOUNT_KEYCHAIN_ADDRESS, slot) {
            continue;
        }
        // Seed tx_origin so ensure_admin_caller passes on T2+ (requires
        // tx_origin != zero && tx_origin == msg_sender).
        keychain.set_tx_origin(account)?;
        // From T14 `authorize_key` reads the caller's account without loading it, as a
        // transaction's sender is already warm; load it here the same way.
        StorageCtx.with_account_info(account, |_| Ok(()))?;
        keychain.authorize_key(
            account,
            account,
            SignatureType::Secp256k1,
            KeyRestrictions {
                expiry: u64::MAX,     // never expires
                enforceLimits: false, // no spending limits
                limits: vec![],
                allowAnyCalls: true,
                allowedCalls: vec![],
            },
            None,
        )?;
    }

    let mut fee_manager = TipFeeManager::new();
    fee_manager.initialize()?;

    let defaults = [ALPHA_USD_ADDRESS, BETA_USD_ADDRESS, THETA_USD_ADDRESS];
    for (i, &account) in genesis.accounts.iter().enumerate() {
        let slot = fee_manager.user_tokens[account].slot();
        if genesis.allocates_storage(TIP_FEE_MANAGER_ADDRESS, slot) {
            continue;
        }
        let token = defaults.get(i).copied().filter(|token| tokens.contains(token));
        let token = token.unwrap_or(PATH_USD_ADDRESS);
        fee_manager.set_user_token(account, IFeeManager::setUserTokenCall { token })?;
        funding.accounts[i].0 = Some(token);
    }

    // Fund both directions of each FeeAMM pair for fee swaps.
    mint(&[TIP_FEE_MANAGER_ADDRESS], None)?;
    let liquidity_amount = U256::from(10u64.pow(10));
    for &user_token in &tokens {
        for &validator_token in &tokens {
            let pool_id = fee_manager.pool_id(user_token, validator_token);
            let slot = fee_manager.pools[pool_id].base_slot();
            if user_token != validator_token
                && !genesis.allocates_storage(TIP_FEE_MANAGER_ADDRESS, slot)
            {
                if !initialized {
                    // The admin only holds the tokens created above.
                    let mut token = TIP20Token::from_address(validator_token)?;
                    mint_without_issuer(&mut token, ADMIN, liquidity_amount)?;
                }
                fee_manager.mint(ADMIN, user_token, validator_token, liquidity_amount, ADMIN)?;
            }
        }
    }

    Ok((initialized, funding))
}

/// What Tempo initialization did for each dev account: the fee token preference it stored, if
/// any, and the TIP-20 amounts it minted.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct TempoFunding {
    /// Symbols of the funded tokens, when they were read from local state.
    pub symbols: Vec<(Address, String)>,
    /// Per dev account, in order: its stored fee token preference and the amounts minted to it.
    pub accounts: Vec<(Option<Address>, TempoMinted)>,
}

/// TIP-20 tokens and the amounts minted of each.
pub(crate) type TempoMinted = Vec<(Address, U256)>;

/// Returns the name of a native precompile active at `hardfork`, using Tempo's execution lookup.
pub(crate) fn native_precompile_name(address: Address, hardfork: TempoHardfork) -> Option<String> {
    if !address.is_precompile(hardfork) {
        return None;
    }
    // evm2's `TempoPrecompiles` dispatches by address without naming its native precompiles.
    let name = match address {
        _ if address.is_tip20() => "TIP20Token",
        TIP20_FACTORY_ADDRESS => "TIP20Factory",
        TIP20_CHANNEL_RESERVE_ADDRESS => "TIP20ChannelReserve",
        ADDRESS_REGISTRY_ADDRESS => "AddressRegistry",
        TIP403_REGISTRY_ADDRESS => "TIP403Registry",
        TIP_FEE_MANAGER_ADDRESS => "TipFeeManager",
        STABLECOIN_DEX_ADDRESS => "StablecoinDEX",
        NONCE_PRECOMPILE_ADDRESS => "NonceManager",
        CONFIGURABLE_ACCOUNT_ADDRESS => "ConfigurableAccount",
        VALIDATOR_CONFIG_ADDRESS => "ValidatorConfig",
        ACCOUNT_KEYCHAIN_ADDRESS => "AccountKeychain",
        VALIDATOR_CONFIG_V2_ADDRESS => "ValidatorConfigV2",
        SIGNATURE_VERIFIER_ADDRESS => "SignatureVerifier",
        RECEIVE_POLICY_GUARD_ADDRESS => "ReceivePolicyGuard",
        STORAGE_CREDITS_ADDRESS => "StorageCredits",
        CURRENT_COMMITTEE_ADDRESS => "CurrentCommittee",
        ZONE_FACTORY_ADDRESS => "ZoneFactory",
        ZONE_VERIFIER_ADDRESS => "ZoneVerifier",
        _ => return None,
    };
    Some(name.to_string())
}

/// Creates a native TIP-20 at the requested address inside the current storage context.
///
/// Unlike genesis's reserved-address factory entry point, this development operation accepts any
/// TIP-20 address. All other quote-token checks follow the ordinary factory creation path.
/// Previously initialized tokens remain occupied even if their code has been cleared.
pub(super) fn create_token(
    request: &TempoCreateTokenRequest,
) -> Result<Address, TempoPrecompileError> {
    let mut token = TIP20Token::from_address(request.address)?;
    let factory = TIP20Factory::new();
    // Role initialization leaves this self-admin record even at zero supply and after code removal.
    if factory.is_tip20(request.address)?
        || token.get_role_admin(IRolesAuth::getRoleAdminCall { role: UNGRANTABLE_ROLE })?
            == UNGRANTABLE_ROLE
    {
        return Err(TIP20FactoryError::token_already_exists(request.address).into());
    }
    if !factory.is_tip20(request.quote_token)?
        || (request.currency == USD_CURRENCY
            && TIP20Token::from_address(request.quote_token)?.currency()? != USD_CURRENCY)
    {
        return Err(TIP20Error::invalid_quote_token().into());
    }

    token.initialize(
        request.admin,
        &request.name,
        &request.symbol,
        &request.currency,
        request.quote_token,
        request.admin,
    )?;
    token.grant_role_internal(request.admin, TIP20Token::issuer_role())?;
    for mint in &request.mint {
        token.mint(request.admin, ITIP20::mintCall { to: mint.to, amount: mint.amount })?;
    }
    Ok(request.address)
}

/// Returns the metadata of each deployed TIP-20 token among `tokens` in `db`.
///
/// Addresses without a deployed token are skipped, as are tokens whose metadata cannot be read.
pub(super) fn tip20_metadata(
    db: &dyn DatabaseRef,
    hardfork: TempoHardfork,
    tokens: BTreeSet<Address>,
) -> BTreeMap<Address, Tip20TokenMetadata> {
    let mut state: &mut dyn DynDatabase = &mut EvmDb::for_storage(db);
    state.with_read_only_storage_ctx(hardfork, StorageActions::disabled(), || {
        tokens
            .into_iter()
            .filter_map(|address| {
                let token = TIP20Token::from_address_unchecked(address);
                let metadata = match token.is_initialized() {
                    Ok(true) => token.metadata(),
                    Ok(false) => return None,
                    Err(err) => Err(err),
                };
                match metadata {
                    Ok(metadata) => Some((address, metadata)),
                    Err(err) => {
                        warn!(target: "backend", %address, %err, "failed to read TIP-20 metadata");
                        None
                    }
                }
            })
            .collect()
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::eth::backend::{
        db::{AccountInfo, Bytecode},
        env::{BlockEnv, CfgEnv},
        mem::in_memory_db::MemDb,
    };
    use alloy_primitives::{B256, bytes};
    use tempo_contracts::{
        ARACHNID_CREATE2_FACTORY_ADDRESS, CREATEX_ADDRESS, MULTICALL3_ADDRESS, PERMIT2_ADDRESS,
        SAFE_DEPLOYER_ADDRESS,
    };

    #[test]
    fn genesis_sets_nonces_preserving_balances_and_storage() {
        let mut db = MemDb::default();
        let accounts = [
            (MULTICALL3_ADDRESS, AccountInfo::default().with_nonce(7)),
            (CREATEX_ADDRESS, AccountInfo::default().with_balance(U256::from(123_456))),
            (
                SAFE_DEPLOYER_ADDRESS,
                AccountInfo::default().with_code(Bytecode::new_raw(bytes!("00"))),
            ),
            (PERMIT2_ADDRESS, AccountInfo::default()),
            (ARACHNID_CREATE2_FACTORY_ADDRESS, AccountInfo::default()),
            (TIP20_FACTORY_ADDRESS, AccountInfo::default().with_nonce(9)),
            (PATH_USD_ADDRESS, AccountInfo::default().with_nonce(11)),
        ];
        for (address, info) in &accounts {
            db.insert_account(*address, info.clone());
        }
        // CurrentCommittee is inactive at T7, so genesis must not change its nonce.
        db.set_nonce(CURRENT_COMMITTEE_ADDRESS, 13).unwrap();
        db.set_storage_at(ARACHNID_CREATE2_FACTORY_ADDRESS, B256::ZERO, B256::from(U256::from(42)))
            .unwrap();

        initialize_tempo_precompiles(
            &mut db,
            &genesis_env(),
            &GenesisConfig::default(),
            TempoHardfork::T7.into(),
        )
        .unwrap();

        for (address, expected) in accounts {
            let info = db.basic_ref(address).unwrap().unwrap();
            assert_eq!(info.balance, expected.balance, "{address}");
            assert_eq!(info.nonce, 1, "{address}");
            assert!(!info.is_empty_code_hash(), "{address}");
        }
        let inactive = db.basic_ref(CURRENT_COMMITTEE_ADDRESS).unwrap().unwrap();
        assert_eq!(inactive.nonce, 13);
        assert!(inactive.is_empty_code_hash());
        assert_eq!(
            db.storage_ref(ARACHNID_CREATE2_FACTORY_ADDRESS, U256::ZERO).unwrap(),
            U256::from(42)
        );
    }

    #[test]
    fn genesis_preserves_accounts_when_reinitialized() {
        let mut db = MemDb::default();
        let env = genesis_env();
        initialize_tempo_precompiles(
            &mut db,
            &env,
            &GenesisConfig::default(),
            TempoHardfork::T7.into(),
        )
        .unwrap();

        db.set_nonce(CREATEX_ADDRESS, 7).unwrap();
        db.set_balance(CREATEX_ADDRESS, U256::from(123_456)).unwrap();
        db.set_storage_at(CREATEX_ADDRESS, B256::ZERO, B256::from(U256::from(42))).unwrap();
        db.set_nonce(SAFE_DEPLOYER_ADDRESS, 0).unwrap();
        db.set_nonce(TIP20_FACTORY_ADDRESS, 9).unwrap();
        db.set_nonce(PATH_USD_ADDRESS, 11).unwrap();
        db.set_nonce(TIP_FEE_MANAGER_ADDRESS, 17).unwrap();
        db.set_balance(PATH_USD_ADDRESS, U256::from(99)).unwrap();
        db.insert_account(MULTICALL3_ADDRESS, AccountInfo::default());

        initialize_tempo_precompiles(
            &mut db,
            &env,
            &GenesisConfig::default(),
            TempoHardfork::T7.into(),
        )
        .unwrap();

        let createx = db.basic_ref(CREATEX_ADDRESS).unwrap().unwrap();
        assert_eq!(createx.nonce, 7);
        assert_eq!(createx.balance, U256::from(123_456));
        assert_eq!(db.storage_ref(CREATEX_ADDRESS, U256::ZERO).unwrap(), U256::from(42));
        assert_eq!(db.basic_ref(SAFE_DEPLOYER_ADDRESS).unwrap().unwrap().nonce, 0);
        assert_eq!(db.basic_ref(TIP20_FACTORY_ADDRESS).unwrap().unwrap().nonce, 9);
        assert_eq!(db.basic_ref(TIP_FEE_MANAGER_ADDRESS).unwrap().unwrap().nonce, 1);
        let path_usd = db.basic_ref(PATH_USD_ADDRESS).unwrap().unwrap();
        assert_eq!(path_usd.nonce, 11);
        assert_eq!(path_usd.balance, U256::from(99));
        assert!(db.basic_ref(MULTICALL3_ADDRESS).unwrap().unwrap().is_empty());
    }

    fn genesis_env() -> EvmEnv {
        EvmEnv {
            cfg_env: CfgEnv {
                chain_id: 31337,
                spec: FoundryHardfork::from(TempoHardfork::T7).into(),
                ..Default::default()
            },
            block_env: BlockEnv { timestamp: U256::ZERO, ..Default::default() },
        }
    }
}
