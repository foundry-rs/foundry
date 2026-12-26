//! Tempo execution over evm2: nested transactions keep their halt reason, keychain spending
//! limits settle storage credits as on chain, and spec changes keep Tempo's gas schedule.

use alloy_consensus::transaction::Recovered;
use alloy_primitives::{Address, B256, Bytes, TxKind, U256, keccak256};
use alloy_signer::SignerSync;
use alloy_signer_local::PrivateKeySigner;
use alloy_sol_types::SolCall;
use evm2::{
    Evm, SpecId, Version,
    bytecode::Bytecode,
    evm::{AccountInfo, DbResult, DynDatabase, InMemoryDB},
    interpreter::InstrStop,
};
use foundry_evm_core::{
    constants::TEST_CONTRACT_ADDRESS,
    evm::{
        EvmEnv, ExecutionLifecycle, ExecutionPhase, ForkInfo, FoundryDatabase, FoundryEvmFactory,
        FoundryTxConversion, TempoEvmNetwork, TxEnvelopeFor, TxPayload,
    },
    fork::ForkId,
};
use foundry_evm_hardforks::FoundryHardfork;
use tempo_alloy::primitives::{
    TempoSignature, TempoTransaction,
    transaction::{Call, KeychainSignature, PrimitiveSignature, calc_gas_balance_spending},
};
use tempo_contracts::precompiles::{
    INITIAL_FACTORY_OWNER, InitialZoneFactoryAccount, ZONE_FACTORY_ADDRESS,
    ZONE_PORTAL_IMPL_ADDRESS, initial_zone_factory_config, t14_zone_factory_state,
    t15_zone_factory_state,
};
use tempo_evm::{TempoEvmFactory, TempoEvmTypes, TempoTxEnv, tempo_execution_config};
use tempo_hardfork::TempoHardfork;
use tempo_precompiles::{
    ACCOUNT_KEYCHAIN_ADDRESS, DEFAULT_FEE_TOKEN,
    account_keychain::{
        KeyRestrictions, SignatureType as KeychainSignatureType, TokenLimit as KeychainTokenLimit,
        authorizeKeyCall,
    },
    storage::StorageCtx,
    storage_credits::StorageCredits,
    tip20::{ITIP20, TIP20Token},
};

const GAS_LIMIT: u64 = 500_000;
const GAS_PRICE: u128 = 1_000_000_000_000;
const TRANSFER_AMOUNT: u64 = 1_234;
const CHAIN_ID: u64 = 1;

fn tempo_env(spec: TempoHardfork) -> EvmEnv<TempoEvmTypes> {
    EvmEnv::new(spec, TempoEvmFactory::default().version(spec, CHAIN_ID), Default::default())
}

/// Funds `account` with enough of the default fee token to pay a full `GAS_LIMIT` at
/// `GAS_PRICE` and transfer `TRANSFER_AMOUNT`, and gives `recipient` a non-zero balance.
fn seed_fee_token_balances(evm: &mut Evm<'_, TempoEvmTypes>, account: Address, recipient: Address) {
    let amount = calc_gas_balance_spending(GAS_LIMIT, GAS_PRICE) + U256::from(TRANSFER_AMOUNT);
    StorageCtx::enter_evm(evm, || {
        let mut token = TIP20Token::from_address_unchecked(DEFAULT_FEE_TOKEN);
        token.mint(TEST_CONTRACT_ADDRESS, ITIP20::mintCall { to: account, amount }).unwrap();
        token
            .mint(TEST_CONTRACT_ADDRESS, ITIP20::mintCall { to: recipient, amount: U256::ONE })
            .unwrap();
    });
    evm.state_mut().commit_transaction();
}

fn storage_credit_balance(evm: &mut Evm<'_, TempoEvmTypes>, owner: Address) -> u64 {
    StorageCtx::enter_evm(evm, || StorageCredits::new().balance_of(owner).unwrap())
}

fn signed_tx(
    envelope: impl Into<TxEnvelopeFor<TempoEvmNetwork>>,
    sender: Address,
) -> Recovered<TempoTxEnv> {
    TempoEvmTypes::evm_tx(envelope.into(), sender, TxPayload::Signed).unwrap()
}

fn primitive_tx(account: &PrivateKeySigner, tx: TempoTransaction) -> Recovered<TempoTxEnv> {
    let signature = account.sign_hash_sync(&tx.signature_hash()).unwrap();
    signed_tx(tx.into_signed(signature.into()), account.address())
}

#[test]
fn nested_tempo_execution_preserves_halt_reason() {
    let account = PrivateKeySigner::random();
    let target = Address::repeat_byte(0xee);

    for (opcode, expected) in [(0x0c, InstrStop::OpcodeNotFound), (0x50, InstrStop::StackUnderflow)]
    {
        let mut db = InMemoryDB::default();
        let info = AccountInfo::default().with_code(Bytecode::new_raw(Bytes::from(vec![opcode])));
        db.insert_account_info(&target, info);
        let mut lifecycle =
            ExecutionLifecycle::new(TempoEvmFactory::default(), db, tempo_env(TempoHardfork::T11));
        let mut evm = lifecycle.create_evm();
        seed_fee_token_balances(&mut evm, account.address(), target);
        let tx = primitive_tx(
            &account,
            TempoTransaction {
                chain_id: CHAIN_ID,
                fee_token: Some(DEFAULT_FEE_TOKEN),
                gas_limit: GAS_LIMIT,
                calls: vec![Call {
                    to: TxKind::Call(target),
                    value: U256::ZERO,
                    input: Bytes::new(),
                }],
                ..Default::default()
            },
        );

        let executed = lifecycle
            .prepare_nested(&mut evm, tx, None, None)
            .execute(&mut evm, None, false)
            .expect("nested transaction executes");
        let result = lifecycle.store_executed(executed);
        assert!(!result.status);
        assert_eq!(result.stop, expected);
    }
}

fn keychain_spend_setup(evm: &mut Evm<'_, TempoEvmTypes>) -> Recovered<TempoTxEnv> {
    let root = PrivateKeySigner::random();
    let access_key = PrivateKeySigner::random();
    let recipient = Address::repeat_byte(0xee);
    let spending_limit =
        calc_gas_balance_spending(GAS_LIMIT, GAS_PRICE) + U256::from(TRANSFER_AMOUNT);

    let authorize = authorizeKeyCall {
        keyId: access_key.address(),
        signatureType: KeychainSignatureType::Secp256k1,
        config: KeyRestrictions {
            expiry: u64::MAX,
            enforceLimits: true,
            limits: vec![KeychainTokenLimit {
                token: DEFAULT_FEE_TOKEN,
                amount: spending_limit,
                period: 0,
            }],
            allowAnyCalls: true,
            allowedCalls: vec![],
        },
    };
    let auth_tx = primitive_tx(
        &root,
        TempoTransaction {
            chain_id: CHAIN_ID,
            fee_token: Some(DEFAULT_FEE_TOKEN),
            gas_limit: 2_000_000,
            calls: vec![Call {
                to: TxKind::Call(ACCOUNT_KEYCHAIN_ADDRESS),
                value: U256::ZERO,
                input: authorize.abi_encode().into(),
            }],
            ..Default::default()
        },
    );

    seed_fee_token_balances(evm, root.address(), recipient);
    let auth_result = evm.transact(&auth_tx).expect("auth transaction executes").commit();
    assert!(auth_result.status, "auth transaction should succeed: {auth_result:?}");

    let spend_tx = TempoTransaction {
        chain_id: CHAIN_ID,
        fee_token: Some(DEFAULT_FEE_TOKEN),
        max_priority_fee_per_gas: GAS_PRICE,
        max_fee_per_gas: GAS_PRICE,
        gas_limit: GAS_LIMIT,
        calls: vec![Call {
            to: TxKind::Call(DEFAULT_FEE_TOKEN),
            value: U256::ZERO,
            input: ITIP20::transferCall { to: recipient, amount: U256::from(TRANSFER_AMOUNT) }
                .abi_encode()
                .into(),
        }],
        nonce: 1,
        ..Default::default()
    };
    let keychain_hash = KeychainSignature::signing_hash(spend_tx.signature_hash(), root.address());
    let access_signature = access_key.sign_hash_sync(&keychain_hash).unwrap();
    signed_tx(
        spend_tx.into_signed(TempoSignature::Keychain(KeychainSignature::new(
            root.address(),
            PrimitiveSignature::Secp256k1(access_signature),
        ))),
        root.address(),
    )
}

#[test]
fn foundry_factory_keychain_limit_refund_does_not_leak_storage_credit() {
    let factory = TempoEvmFactory::default();
    let mut evm = FoundryEvmFactory::create_evm(
        &factory,
        InMemoryDB::default(),
        tempo_env(TempoHardfork::T7),
    );
    let spend_tx = keychain_spend_setup(&mut evm);
    assert_keychain_refund(&mut evm, &spend_tx);
}

fn assert_keychain_refund(evm: &mut Evm<'_, TempoEvmTypes>, spend_tx: &Recovered<TempoTxEnv>) {
    let spend_result = evm.transact(spend_tx).expect("spend transaction executes").commit();
    assert!(spend_result.status, "keychain spend should succeed: {spend_result:?}");
    assert_eq!(
        storage_credit_balance(evm, ACCOUNT_KEYCHAIN_ADDRESS),
        0,
        "post-tx fee refund recreates the keychain spending-limit slot, so the same-tx clear credit must be canceled",
    );
}

#[test]
fn tempo_execution_spec_preserves_network_gas() {
    let factory = TempoEvmFactory::default();
    let mut evm = FoundryEvmFactory::create_evm(
        &factory,
        InMemoryDB::default(),
        tempo_env(TempoHardfork::default()),
    );
    for spec in [TempoHardfork::T3, TempoHardfork::T7, TempoHardfork::T14] {
        let env = EvmEnv::new(spec, *evm.version(), *evm.block());
        factory.set_env(&mut evm, env);
        assert_eq!(evm.config_spec_id(), spec);
        assert_eq!(
            evm.version().gas_params,
            tempo_execution_config(spec, CHAIN_ID).version().gas_params
        );
        assert_ne!(evm.version().gas_params, Version::new(SpecId::OSAKA).gas_params);
    }
}

fn keychain_lifecycle()
-> (ExecutionLifecycle<TempoEvmFactory>, Evm<'static, TempoEvmTypes>, Recovered<TempoTxEnv>) {
    let lifecycle = ExecutionLifecycle::new(
        TempoEvmFactory::default(),
        InMemoryDB::default(),
        tempo_env(TempoHardfork::T7),
    );
    let mut evm = lifecycle.create_evm();
    let spend_tx = keychain_spend_setup(&mut evm);
    (lifecycle, evm, spend_tx)
}

#[test]
fn cached_tempo_keychain_refund_does_not_leak_storage_credit() {
    let (mut lifecycle, evm, spend_tx) = keychain_lifecycle();
    lifecycle.park(evm);
    let mut evm = lifecycle.create_evm();
    assert_keychain_refund(&mut evm, &spend_tx);
}

#[test]
fn nested_tempo_keychain_refund_does_not_leak_storage_credit() {
    let (lifecycle, mut evm, spend_tx) = keychain_lifecycle();
    let mut nested = lifecycle.nested_evm(&mut evm, &spend_tx, None, None);
    assert_keychain_refund(&mut nested, &spend_tx);
}

#[test]
fn isolated_tempo_keychain_refund_does_not_leak_storage_credit() {
    let (lifecycle, mut evm, spend_tx) = keychain_lifecycle();
    let mut isolated = lifecycle.isolated_evm(&mut evm, &spend_tx, tempo_env(TempoHardfork::T7));
    assert_keychain_refund(&mut isolated, &spend_tx);
}

#[test]
fn inactive_fork_tempo_keychain_refund_does_not_leak_storage_credit() {
    for cached in [false, true] {
        let (mut lifecycle, mut evm, spend_tx) = keychain_lifecycle();
        let db = InMemoryDB { cache: evm.state().overlay_db().cache.clone(), ..Default::default() };
        let info = ForkInfo::new(ForkId::new("http://fork", Some(1)), "http://fork", Some(1));
        let fork = lifecycle.create_fork(info, db, tempo_env(TempoHardfork::T7));
        if cached {
            lifecycle.select_fork(&mut evm, Some(fork), ExecutionPhase::Boundary).unwrap();
            lifecycle.select_fork(&mut evm, None, ExecutionPhase::Boundary).unwrap();
        }

        let executed = lifecycle
            .prepare_on_inactive(&mut evm, Some(fork), spend_tx, None, None)
            .unwrap()
            .execute(&mut evm, None, false)
            .expect("inactive transaction executes");
        let result = lifecycle.store_executed(executed);
        assert!(result.status, "keychain spend should succeed: {result:?}");
        lifecycle.select_fork(&mut evm, Some(fork), ExecutionPhase::Boundary).unwrap();
        assert_eq!(storage_credit_balance(&mut evm, ACCOUNT_KEYCHAIN_ADDRESS), 0);
    }
}

/// The remote state of a Tempo fork that is at `hardfork`, if known.
#[derive(Clone)]
struct ZoneFork {
    db: InMemoryDB,
    hardfork: Option<TempoHardfork>,
    /// Whether reading a zone account fails the test.
    unread: bool,
}

impl ZoneFork {
    /// Returns a fork at `hardfork` that holds `accounts`, each with a balance of one.
    fn new(
        hardfork: Option<TempoHardfork>,
        accounts: impl IntoIterator<Item = InitialZoneFactoryAccount>,
    ) -> Self {
        let mut db = InMemoryDB::default();
        for InitialZoneFactoryAccount { address, code, storage } in accounts {
            let info = AccountInfo::default().with_balance(U256::ONE);
            db.insert_account_info(&address, info.with_code(Bytecode::new_raw(code)));
            if let Some((slot, value)) = storage {
                db.insert_account_storage(&address, &slot, &value);
            }
        }
        Self { db, hardfork, unread: false }
    }
}

impl DynDatabase for ZoneFork {
    fn get_account(&mut self, address: &Address) -> DbResult<Option<AccountInfo>> {
        let is_zone_account =
            t15_zone_factory_state(Address::ZERO).iter().any(|zone| zone.address == *address);
        assert!(!self.unread || !is_zone_account, "fetched zone account {address}");
        self.db.get_account(address)
    }

    fn get_code_by_hash(&mut self, code_hash: &B256) -> DbResult<Bytecode> {
        self.db.get_code_by_hash(code_hash)
    }

    fn get_storage(&mut self, address: &Address, key: &U256) -> DbResult<U256> {
        self.db.get_storage(address, key)
    }

    fn get_block_hash(&mut self, number: &U256) -> DbResult<B256> {
        self.db.get_block_hash(number)
    }
}

impl FoundryDatabase for ZoneFork {
    fn is_forked_mode(&self) -> bool {
        true
    }

    fn active_fork_hardfork(&self) -> Option<FoundryHardfork> {
        self.hardfork.map(Into::into)
    }
}

/// Returns a lifecycle whose running EVM selected `fork` at `spec`.
fn zone_fork_lifecycle(
    fork: ZoneFork,
    spec: TempoHardfork,
) -> (ExecutionLifecycle<TempoEvmFactory>, Evm<'static, TempoEvmTypes>, U256) {
    let factory = TempoEvmFactory::default();
    let mut lifecycle = ExecutionLifecycle::new(factory, InMemoryDB::default(), tempo_env(spec));
    let id = create_zone_fork(&mut lifecycle, fork, spec);
    let mut evm = lifecycle.create_evm();
    lifecycle.select_fork(&mut evm, Some(id), ExecutionPhase::Boundary).unwrap();
    (lifecycle, evm, id)
}

fn create_zone_fork(
    lifecycle: &mut ExecutionLifecycle<TempoEvmFactory>,
    fork: ZoneFork,
    spec: TempoHardfork,
) -> U256 {
    let info = ForkInfo::new(ForkId::new("http://fork", Some(1)), "http://fork", Some(1));
    lifecycle.create_fork(info, fork, tempo_env(spec))
}

fn assert_zone_accounts(
    evm: &mut Evm<'_, TempoEvmTypes>,
    accounts: impl IntoIterator<Item = InitialZoneFactoryAccount>,
    balance: U256,
    case: &str,
) {
    for InitialZoneFactoryAccount { address, code, storage } in accounts {
        let info = evm.read_account_info(&address).unwrap().unwrap();
        assert_eq!(info.code_hash, keccak256(&code), "{case}: code of {address}");
        assert_eq!((info.balance, info.nonce), (balance, 0), "{case}: account {address}");
        if let Some((slot, value)) = storage {
            let current = evm.state_mut().storage_slot_untracked(&address, &slot).unwrap();
            assert_eq!(current, value, "{case}: storage of {address}");
        }
    }
}

#[test]
fn tempo_fork_has_zone_contracts_of_later_hardfork() {
    let owner = Address::repeat_byte(0x0e);
    let t14 = || t14_zone_factory_state(owner);
    let t15 = || t15_zone_factory_state(owner);
    let known = Some(TempoHardfork::T14);
    for (case, fork, spec, expected) in [
        ("later", ZoneFork::new(known, t14()), TempoHardfork::T15, t15()),
        ("later than unknown", ZoneFork::new(None, t14()), TempoHardfork::T15, t15()),
        ("same as unknown", ZoneFork::new(None, t15()), TempoHardfork::T15, t15()),
        ("earlier than unknown", ZoneFork::new(None, t15()), TempoHardfork::T14, t15()),
    ] {
        let (_, mut evm, _) = zone_fork_lifecycle(fork, spec);
        // The fork keeps the owner of its factory and the balances of the accounts.
        assert_zone_accounts(&mut evm, expected, U256::ONE, case);
    }

    // A fork from before the zones gets a new factory.
    let (_, mut evm, _) =
        zone_fork_lifecycle(ZoneFork::new(Some(TempoHardfork::T9), []), TempoHardfork::T15);
    let created = t15_zone_factory_state(INITIAL_FACTORY_OWNER);
    assert_zone_accounts(&mut evm, created, U256::ZERO, "before zones");
    assert_eq!(
        evm.state_mut().storage_slot_untracked(&ZONE_FACTORY_ADDRESS, &U256::ZERO).unwrap(),
        initial_zone_factory_config(INITIAL_FACTORY_OWNER)
    );

    // Code that no hardfork installed, such as an override, is kept.
    let [factory, mut portal, verifier, messenger] = t14();
    portal.code = Bytes::from_static(&[0x00]);
    let accounts = [factory, portal, verifier, messenger];
    let (_, mut evm, _) =
        zone_fork_lifecycle(ZoneFork::new(known, accounts.clone()), TempoHardfork::T15);
    assert_zone_accounts(&mut evm, accounts, U256::ONE, "custom portal");
}

/// Forks at their own hardfork or an earlier one do not fetch the zone accounts.
#[test]
fn tempo_fork_at_active_hardfork_reads_no_zone_accounts() {
    for spec in [TempoHardfork::T9, TempoHardfork::T14] {
        let accounts = t14_zone_factory_state(Address::ZERO);
        let fork = ZoneFork { unread: true, ..ZoneFork::new(Some(TempoHardfork::T14), accounts) };
        let (mut lifecycle, evm, id) = zone_fork_lifecycle(fork, spec);
        lifecycle.park(evm);
        lifecycle.set_context_env(Some(id), tempo_env(TempoHardfork::T13));
    }
}

#[test]
fn seeded_tempo_fork_gets_zone_contracts_when_its_spec_changes() {
    let owner = Address::repeat_byte(0x0e);
    let t14 = ZoneFork::new(Some(TempoHardfork::T14), t14_zone_factory_state(owner));
    let (mut lifecycle, mut evm, id) = zone_fork_lifecycle(t14.clone(), TempoHardfork::T14);
    let other = create_zone_fork(&mut lifecycle, t14, TempoHardfork::T14);
    let portal_code = |evm: &mut Evm<'_, TempoEvmTypes>| {
        evm.read_account_info(&ZONE_PORTAL_IMPL_ADDRESS).unwrap().unwrap().code_hash
    };
    let [t14_portal, t15_portal] = [t14_zone_factory_state(owner), t15_zone_factory_state(owner)]
        .map(|[_, portal, ..]| keccak256(portal.code));

    // Cache the earlier code in both forks.
    assert_eq!(portal_code(&mut evm), t14_portal);
    lifecycle.select_fork(&mut evm, Some(other), ExecutionPhase::Boundary).unwrap();
    assert_eq!(portal_code(&mut evm), t14_portal);
    lifecycle.park(evm);

    // The active fork.
    let snapshot = lifecycle.clone();
    lifecycle.set_context_env(Some(other), tempo_env(TempoHardfork::T15));
    let mut evm = lifecycle.create_evm();
    assert_eq!(portal_code(&mut evm), t15_portal);

    // The inactive fork.
    lifecycle.set_context_env(Some(id), tempo_env(TempoHardfork::T15));
    lifecycle.select_fork(&mut evm, Some(id), ExecutionPhase::Boundary).unwrap();
    assert_zone_accounts(&mut evm, t15_zone_factory_state(owner), U256::ONE, "inactive");

    // Accepted state shared with a clone is not changed.
    assert_eq!(portal_code(&mut snapshot.create_evm()), t14_portal);

    // A running EVM that changed the spec leaves it to the context.
    let mut evm = snapshot.create_evm();
    TempoEvmFactory::default().set_env(&mut evm, tempo_env(TempoHardfork::T15));
    let mut lifecycle = snapshot;
    lifecycle.park(evm);
    assert_eq!(portal_code(&mut lifecycle.create_evm()), t15_portal);
}

/// A transaction that runs on a fork which was never selected uses the later zone contracts too.
#[test]
fn transaction_on_inactive_tempo_fork_has_zone_contracts_of_later_hardfork() {
    let account = PrivateKeySigner::random();
    let fork = ZoneFork::new(Some(TempoHardfork::T14), t14_zone_factory_state(Address::ZERO));
    for (spec, has_function) in [(TempoHardfork::T14, false), (TempoHardfork::T15, true)] {
        let mut lifecycle = ExecutionLifecycle::new(
            TempoEvmFactory::default(),
            InMemoryDB::default(),
            tempo_env(spec),
        );
        let id = create_zone_fork(&mut lifecycle, fork.clone(), spec);
        let mut evm = lifecycle.create_evm();
        let tx = primitive_tx(
            &account,
            TempoTransaction {
                chain_id: CHAIN_ID,
                fee_token: Some(DEFAULT_FEE_TOKEN),
                gas_limit: GAS_LIMIT,
                calls: vec![Call {
                    to: TxKind::Call(ZONE_PORTAL_IMPL_ADDRESS),
                    value: U256::ZERO,
                    // Added by the T15 portal.
                    input: Bytes::copy_from_slice(&keccak256("isIdentityEnforced()")[..4]),
                }],
                ..Default::default()
            },
        );

        let executed = lifecycle
            .prepare_on_inactive(&mut evm, Some(id), tx, None, None)
            .unwrap()
            .execute(&mut evm, None, false)
            .expect("inactive transaction executes");
        assert_eq!(lifecycle.store_executed(executed).status, has_function, "{spec:?}");
    }
}
