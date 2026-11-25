use super::*;
use crate::{backend::RevertStateSnapshotAction, eip2935::HISTORY_SERVE_WINDOW, fork::ForkId};
use alloy_consensus::{Transaction as _, TxEip1559, transaction::Recovered};
use alloy_eips::{BlockNumHash, Encodable2718};
use alloy_network::{
    AnyRpcTransaction, AnyTxEnvelope, AnyTxType, NetworkTransactionBuilder, TransactionBuilder,
    TransactionResponse, TxSignerSync, UnknownTxEnvelope, UnknownTypedTransaction,
};
use alloy_primitives::{Address, B256, Bytes, TxKind, U256, address, b256, bytes};
use alloy_rpc_types::Transaction as RpcTransaction;
use alloy_serde::WithOtherFields;
use alloy_signer::SignerSync;
use alloy_signer_local::PrivateKeySigner;
use alloy_sol_types::SolCall;
use evm2::{
    EvmFeatures, Inspector, SpecId,
    bytecode::Bytecode,
    evm::{AccountInfo, Cache, DbResult, EmptyDB, InMemoryDB, State},
    interpreter::{Interpreter, Message, MessageResult},
};
use foundry_common::tempo::configurable_account::abi_owners;
use std::{array, num::NonZeroU64, sync::Arc};
use tempo_alloy::primitives::{TempoTransaction, TempoTxEnvelope, transaction::Call};
use tempo_contracts::precompiles::{CONFIGURABLE_ACCOUNT_ADDRESS, IConfigurableAccount};
use tempo_primitives::{
    TempoSignature,
    account::encode_config_commitment,
    transaction::{
        ConfigurableAccountConfig, ConfigurableAccountOwner, ConfigurableAccountSignature,
        PrimitiveSignature, configurable_account_digest,
    },
};

const GWEI: u128 = 1_000_000_000;
pub(crate) const ETHER: u128 = 1_000_000_000_000_000_000;

/// `sstore(0, calldataload(0))`.
pub(crate) const STORE: &[u8] = &[0x60, 0x00, 0x35, 0x60, 0x00, 0x55, 0x00];
/// `sstore(0, calldataload(0)); revert(0, 0)`.
const STORE_THEN_REVERT: &[u8] = &[0x60, 0x00, 0x35, 0x60, 0x00, 0x55, 0x60, 0x00, 0x80, 0xfd];

pub(crate) const STORE_ADDRESS: Address = Address::with_last_byte(0x5A);
pub(crate) const REVERT_ADDRESS: Address = Address::with_last_byte(0x5B);

pub(crate) fn db_with(accounts: &[(Address, u128)], slot: u64) -> InMemoryDB {
    let mut db = InMemoryDB::default();
    for (address, balance) in accounts {
        db.insert_account_info(address, AccountInfo::default().with_balance(U256::from(*balance)));
    }
    for (address, code) in [(STORE_ADDRESS, STORE), (REVERT_ADDRESS, STORE_THEN_REVERT)] {
        let info = AccountInfo::default().with_code(Bytecode::new_legacy(Bytes::from_static(code)));
        db.insert_account_info(&address, info);
    }
    db.insert_account_storage(&STORE_ADDRESS, &U256::ZERO, &U256::from(slot));
    db
}

pub(crate) fn balance<T: EvmTypes>(evm: &mut Evm<'_, T>, address: Address) -> U256 {
    evm.read_account_info(&address).unwrap().map(|info| info.balance).unwrap_or_default()
}

pub(crate) fn nonce<T: EvmTypes>(evm: &mut Evm<'_, T>, address: Address) -> u64 {
    evm.read_account_info(&address).unwrap().map(|info| info.nonce).unwrap_or_default()
}

pub(crate) fn slot<T: EvmTypes>(evm: &mut Evm<'_, T>) -> U256 {
    evm.state_mut().storage_slot_untracked(&STORE_ADDRESS, &U256::ZERO).unwrap()
}

/// A complete, fee-free request that stores `value` through the `STORE` contract.
pub(crate) fn store_request<FEN: FoundryEvmNetwork>(
    from: Address,
    to: Address,
    nonce: u64,
    value: u64,
    chain_id: u64,
) -> TransactionRequestFor<FEN>
where
    TransactionRequestFor<FEN>: Default,
{
    TransactionRequestFor::<FEN>::default()
        .with_from(from)
        .with_kind(TxKind::Call(to))
        .with_input(B256::from(U256::from(value)))
        .with_nonce(nonce)
        .with_chain_id(chain_id)
        .with_gas_limit(1_000_000)
        .with_max_fee_per_gas(0)
        .with_max_priority_fee_per_gas(0)
}

/// Lifecycle behavior every network family shares: native transactions, commit and revert,
/// snapshots, forks with persistent accounts, rolling, nested frames and nested transactions.
fn lifecycle_suite<FEN: FoundryEvmNetwork>(factory: EvmFactoryFor<FEN>, spec: SpecFor<FEN>)
where
    TransactionRequestFor<FEN>: Default,
{
    let chain_id = 31337;
    let signer = PrivateKeySigner::random();
    let caller = signer.address();
    let request =
        |to, nonce, value, chain_id| store_request::<FEN>(caller, to, nonce, value, chain_id);
    let env = EvmEnv::new(spec, factory.version(spec, chain_id), Default::default());
    let mut lifecycle =
        ExecutionLifecycle::new(factory.clone(), db_with(&[(caller, ETHER)], 1), env);
    let mut evm = lifecycle.create_evm();

    // An unsigned request converts once and commits.
    let tx = TypesFor::<FEN>::tx_from_request(request(STORE_ADDRESS, 0, 7, chain_id)).unwrap();
    assert_eq!(tx.signer(), caller);
    assert!(evm.transact(&tx).unwrap().commit().status);
    assert_eq!(slot(&mut evm), U256::from(7));

    // A signed envelope round-trips through its exact encoding and recovers its sender.
    let mut unsigned = request(STORE_ADDRESS, 1, 8, chain_id).build_unsigned().unwrap();
    let signature = signer.sign_transaction_sync(&mut unsigned).unwrap();
    let envelope = TxEnvelopeFor::<FEN>::from(unsigned.into_signed(signature));
    assert_eq!(envelope.recover_signer().unwrap(), caller);
    let bytes = alloy_eips::Encodable2718::encoded_2718(&envelope);
    let tx = TypesFor::<FEN>::decode_tx(&bytes).unwrap();
    assert_eq!(tx.signer(), caller);
    assert!(evm.transact(&tx).unwrap().commit().status);
    assert_eq!(slot(&mut evm), U256::from(8));

    // A reverted transaction keeps none of its writes; a discarded one neither.
    let tx = TypesFor::<FEN>::tx_from_request(request(REVERT_ADDRESS, 2, 9, chain_id)).unwrap();
    assert!(!evm.transact(&tx).unwrap().commit().status);
    let tx = TypesFor::<FEN>::tx_from_request(request(STORE_ADDRESS, 3, 10, chain_id)).unwrap();
    assert!(evm.transact(&tx).unwrap().discard().status);
    assert_eq!(slot(&mut evm), U256::from(8));
    assert_eq!(nonce(&mut evm, caller), 3);

    // Snapshots restore state; removal keeps later snapshots.
    let first = lifecycle.snapshot(&mut evm);
    let tx = TypesFor::<FEN>::tx_from_request(request(STORE_ADDRESS, 3, 11, chain_id)).unwrap();
    assert!(evm.transact(&tx).unwrap().commit().status);
    let second = lifecycle.snapshot(&mut evm);
    let keep = RevertStateSnapshotAction::RevertKeep;
    let remove = RevertStateSnapshotAction::RevertRemove;
    let phase = ExecutionPhase::Boundary;
    // A clone shares the snapshots, but restoring one there leaves the original's as it is.
    let mut clone = lifecycle.clone();
    let mut clone_evm = clone.create_evm();
    assert!(clone.revert(&mut clone_evm, first, remove, phase, true).is_some());
    assert_eq!(slot(&mut clone_evm), U256::from(8));
    drop(clone_evm);
    assert!(lifecycle.revert(&mut evm, first, keep, phase, true).is_some());
    assert_eq!((slot(&mut evm), nonce(&mut evm, caller)), (U256::from(8), 3));
    assert!(lifecycle.revert(&mut evm, first, remove, phase, true).is_some());
    assert!(lifecycle.revert(&mut evm, first, remove, phase, true).is_none());
    assert!(lifecycle.delete_snapshot(second), "later snapshot kept");

    // A nested transaction sees in-flight writes and merges its changes as journaled writes of
    // the running transaction; a failed one only keeps its nonce increment and fee payment.
    let checkpoint = evm.state().checkpoint();
    evm.state_mut().storage_slot(&STORE_ADDRESS, U256::ZERO).unwrap().set(U256::from(50));
    let other = Address::with_last_byte(0xC1);
    let tx = TypesFor::<FEN>::tx_from_request(store_request::<FEN>(
        other,
        REVERT_ADDRESS,
        0,
        51,
        chain_id,
    ))
    .unwrap();
    let nested = lifecycle.prepare_nested(&mut evm, tx, None, None).execute(&mut evm, None, false);
    assert!(!lifecycle.store_executed(nested.unwrap()).status);
    assert_eq!((slot(&mut evm), nonce(&mut evm, other)), (U256::from(50), 1));
    let tx = TypesFor::<FEN>::tx_from_request(store_request::<FEN>(
        other,
        STORE_ADDRESS,
        1,
        52,
        chain_id,
    ))
    .unwrap();
    let nested = lifecycle.prepare_nested(&mut evm, tx, None, None).execute(&mut evm, None, false);
    assert!(lifecycle.store_executed(nested.unwrap()).status);
    assert_eq!((slot(&mut evm), nonce(&mut evm, other)), (U256::from(52), 2));
    let features = evm.version().features;
    evm.state_mut().rollback(checkpoint, features);
    assert_eq!((slot(&mut evm), nonce(&mut evm, other)), (U256::from(8), 0));
    evm.state_mut().clear_transaction_state();

    // Forks keep their own accepted state; persistent accounts follow every switch.
    let persistent = Address::with_last_byte(0xD1);
    lifecycle.forks_mut().add_persistent(persistent);
    evm.state_mut().account(&persistent).unwrap().set_balance(U256::from(5));
    evm.state_mut().commit_transaction();
    let fork_env = EvmEnv::new(spec, factory.version(spec, chain_id), Default::default());
    let info = |n: u64| ForkInfo::new(ForkId::new("http://fork", Some(n)), "http://fork", Some(n));
    let fork = lifecycle.create_fork(info(1), db_with(&[(caller, ETHER)], 100), fork_env);
    lifecycle.select_fork(&mut evm, Some(fork), phase).unwrap();
    assert_eq!(lifecycle.forks().active(), Some(fork));
    assert_eq!(slot(&mut evm), U256::from(100));
    assert_eq!(balance(&mut evm, persistent), U256::from(5));
    let tx = TypesFor::<FEN>::tx_from_request(request(STORE_ADDRESS, 0, 101, chain_id)).unwrap();
    assert!(evm.transact(&tx).unwrap().commit().status);
    evm.state_mut().account(&persistent).unwrap().set_balance(U256::from(6));
    evm.state_mut().commit_transaction();

    // Reverting a snapshot taken on the fork restores that fork's state and selects it.
    let on_fork = lifecycle.snapshot(&mut evm);
    lifecycle.select_fork(&mut evm, None, phase).unwrap();
    assert_eq!(slot(&mut evm), U256::from(8));
    assert_eq!(balance(&mut evm, persistent), U256::from(6));
    lifecycle.select_fork(&mut evm, Some(fork), phase).unwrap();
    assert_eq!(slot(&mut evm), U256::from(101));
    lifecycle.select_fork(&mut evm, None, phase).unwrap();
    assert!(lifecycle.revert(&mut evm, on_fork, remove, phase, true).is_some());
    assert_eq!(lifecycle.forks().active(), Some(fork));
    assert_eq!(slot(&mut evm), U256::from(101));
    assert!(lifecycle.select_fork(&mut evm, Some(U256::from(9)), phase).is_err());

    // Rolling drops the fork's own writes but keeps persistent accounts.
    let rolled = db_with(&[(caller, ETHER)], 200);
    lifecycle.roll_fork(&mut evm, None, rolled, fork_env, None, phase).unwrap();
    assert_eq!(slot(&mut evm), U256::from(200));
    assert_eq!(nonce(&mut evm, caller), 0);
    assert_eq!(balance(&mut evm, persistent), U256::from(6));

    // A chain ID change in flight is deferred to the next transaction boundary.
    let other_chain = EvmEnv::new(spec, factory.version(spec, 1), Default::default());
    let chain_fork = lifecycle.create_fork(info(2), db_with(&[(caller, ETHER)], 300), other_chain);
    lifecycle.select_fork(&mut evm, Some(chain_fork), ExecutionPhase::InFlight).unwrap();
    assert_eq!(lifecycle.pending_env().map(EvmEnv::chain_id), Some(1));
    assert_eq!((slot(&mut evm), evm.version().chain_id), (U256::from(300), chain_id));
    lifecycle.begin_transaction(&mut evm);
    assert_eq!(evm.version().chain_id, 1);
    assert!(lifecycle.pending_env().is_none());
}

#[test]
fn lifecycle() {
    lifecycle_suite::<EthEvmNetwork>(EthEvmFactory::default(), SpecId::PRAGUE);
    lifecycle_suite::<crate::evm::TempoEvmNetwork>(
        tempo_evm::TempoEvmFactory::default(),
        tempo_hardfork::TempoHardfork::default(),
    );
    #[cfg(feature = "optimism")]
    lifecycle_suite::<crate::evm::OpEvmNetwork>(op_evm2::OpEvmFactory, Default::default());
    #[cfg(feature = "monad")]
    lifecycle_suite::<crate::evm::MonadEvmNetwork>(monad_evm2::MonadEvmFactory, Default::default());
    #[cfg(feature = "arc")]
    lifecycle_suite::<crate::evm::ArcEvmNetwork>(arc_evm2::ArcEvmFactory, Default::default());
    #[cfg(feature = "base")]
    lifecycle_suite::<crate::evm::BaseEvmNetwork>(
        base_evm2::BaseEvmFactory::default(),
        base_evm2::BaseSpecId::new(base_evm2::BaseUpgrade::Beryl),
    );
}

/// A lifecycle over `db` and the transaction and environment of an isolated call in it.
fn isolation_setup(
    db: impl BackingDb,
) -> (ExecutionLifecycle<EthEvmFactory>, Recovered<TxFor<EthEvmNetwork>>, EvmEnvFor<EthEvmNetwork>)
{
    let factory = EthEvmFactory::default();
    let env = EvmEnv::new(SpecId::PRAGUE, factory.version(SpecId::PRAGUE, 1), Default::default());
    let request = store_request::<EthEvmNetwork>(Address::ZERO, STORE_ADDRESS, 0, 0, 1);
    let tx = TypesFor::<EthEvmNetwork>::tx_from_request(request).unwrap();
    (ExecutionLifecycle::new(factory, db, env), tx, env)
}

/// An isolated call reads the running state in place and finds what a nested transaction finds in
/// its copy.
#[test]
fn isolated_calls_read_the_running_state_in_place() {
    let [committed_code, new_code] = [bytes!("6001600055"), bytes!("6002600055")];
    let caller = Address::with_last_byte(0xCA);
    let accounts: [_; 17] = array::from_fn(|i| Address::with_last_byte(i as u8 + 1));
    let [
        loaded,
        changed,
        created,
        reverted,
        resumed,
        wiped,
        unloaded,
        refreshed,
        evicted,
        new,
        funded,
        known,
        revived,
        erased,
        deleted,
        gone,
        _unknown,
    ] = accounts;
    let existing = &accounts[..9];
    let keys = [0u64, 1, 2, 3].map(U256::from);
    let mut db = db_with(&[(caller, ETHER)], 0);
    for address in existing {
        db.insert_account_info(address, AccountInfo::default().with_balance(U256::ONE));
    }
    // The remote of a fork can hold storage of an account that it holds as empty.
    for address in &accounts[..16] {
        db.insert_account_storage(address, &keys[3], &U256::from(40));
    }
    let (mut lifecycle, tx, env) = isolation_setup(db);

    // Accept two slots of each account, so that executions read them through a shared view.
    let mut evm = lifecycle.create_evm();
    for address in existing {
        for (key, value) in [(keys[0], 10), (keys[1], 20)] {
            evm.state_mut().storage_slot(address, key).unwrap().set(U256::from(value));
        }
    }
    assert!(!evm.state_mut().account(&known).unwrap().exists());
    evm.state_mut().commit_transaction();
    lifecycle.park(evm);
    let delete = |cache: &mut Cache, address| {
        cache.accounts.insert(address, None);
        cache.storage.entry(address).or_default().wiped = true;
    };
    delete(lifecycle.accepted_mut(), erased);

    // An earlier transaction of the same EVM left what it changed in the overlay.
    let mut evm = lifecycle.create_evm();
    delete(&mut evm.state_mut().overlay_db_mut().cache, deleted);
    let code = Bytecode::new_raw(committed_code.clone());
    evm.state_mut().account(&unloaded).unwrap().set_code_slow(code);
    evm.state_mut().commit_transaction();
    evm.state_mut().clear_transaction_state();

    let features = evm.version().features;
    let create = |state: &mut State<'_>, address| {
        assert!(state.create_account(&caller, address, &U256::ZERO, features).unwrap().is_ok());
    };
    let state = evm.state_mut();
    state.storage_slot(&loaded, keys[0]).unwrap();
    state.storage_slot(&loaded, keys[1]).unwrap().set(U256::from(21));
    state.storage_slot(&loaded, keys[1]).unwrap().set(U256::from(20));
    state.storage_slot(&changed, keys[0]).unwrap().set(U256::from(11));
    state.storage_slot(&changed, keys[1]).unwrap().set(U256::ZERO);
    let mut account = state.account(&changed).unwrap();
    account.set_balance(U256::from(2));
    account.set_nonce(3);
    account.set_code_slow(Bytecode::new_raw(new_code.clone()));
    drop(account);
    // `vm.rpc` refreshes the accepted account, which stays in place if the running transaction then
    // sets the account back to what it started with.
    let mut account = state.account(&refreshed).unwrap();
    account.set_balance(U256::from(2));
    account.set_balance(U256::ONE);
    drop(account);
    let accounts_mut = &mut state.overlay_db_mut().cache.accounts;
    accounts_mut.get_mut(&refreshed).unwrap().as_mut().unwrap().balance = U256::from(2);
    // The running transaction can hold accounts that its database does not cache.
    state.account(&evicted).unwrap();
    state.overlay_db_mut().cache.accounts.remove(&evicted);
    // A creation discards the storage the account held before.
    create(state, &created);
    state.storage_slot(&created, keys[0]).unwrap();
    state.storage_slot(&created, keys[2]).unwrap().set(U256::from(32));
    // Reverting a creation restores that storage, but the slots it loaded stay loaded as zero.
    let checkpoint = state.checkpoint();
    create(state, &reverted);
    state.storage_slot(&reverted, keys[0]).unwrap();
    state.rollback(checkpoint, features);
    // An account a fork switch resumed as created keeps its storage.
    state.storage_slot(&resumed, keys[0]).unwrap();
    state.account(&resumed).unwrap().mark_created();
    // A nested transaction that deleted an account wiped its storage.
    state.storage_slot(&wiped, keys[0]).unwrap();
    state.storage(&wiped).unwrap().wipe();
    state.storage_slot(&wiped, keys[0]).unwrap().set(U256::from(10));
    state.storage_slot(&wiped, keys[1]).unwrap();
    state.storage_slot(&wiped, keys[2]).unwrap().set(U256::from(32));
    create(state, &new);
    state.storage_slot(&new, keys[0]).unwrap().set(U256::from(12));
    // The running transaction finds no storage of accounts that did not exist when it loaded them.
    for address in [funded, known, revived, erased, deleted] {
        state.account(&address).unwrap().set_balance(U256::ONE);
    }
    assert!(state.storage_slot(&known, keys[3]).unwrap().current().is_zero());
    state.storage(&revived).unwrap().wipe();
    assert!(!state.account(&gone).unwrap().exists());
    let hash = B256::with_last_byte(1);
    state.overlay_db_mut().insert_block_hash(&U256::ONE, &hash);

    let read = |evm: &mut Evm<'_, _>| {
        let db = evm.overlay_db_mut();
        assert_eq!(db.get_block_hash(&U256::ONE).unwrap(), hash);
        accounts.map(|address| {
            // Read the storage first, since the overlay finds none of an account that it knows to
            // be absent.
            let storage = keys.map(|key| db.get_storage(&address, &key).unwrap().to::<u64>());
            let info = db.get_account(&address).unwrap();
            let code = info
                .as_ref()
                .map(|info| db.get_code_by_hash(&info.code_hash).unwrap().original_bytes());
            (info, code, storage)
        })
    };
    let running = evm.state().overlay_db().cache.clone();
    let journal = evm.state().journal().len();
    let mut isolated = lifecycle.isolated_evm(&mut evm, &tx, env);
    assert!(RunningView::of(isolated.database()).is_some());
    let expected = read(&mut isolated);
    assert_eq!(
        expected.each_ref().map(|(.., storage)| *storage),
        [
            [10, 20, 0, 40],
            [11, 0, 0, 40],
            [0, 0, 32, 0],
            [10, 20, 0, 40],
            [10, 20, 0, 40],
            [10, 0, 32, 0],
            [10, 20, 0, 40],
            [10, 20, 0, 40],
            [10, 20, 0, 40],
            [12, 0, 0, 0],
            [0, 0, 0, 40],
            [0, 0, 0, 40],
            [0; 4],
            [0; 4],
            [0; 4],
            [0; 4],
            [0; 4],
        ],
    );
    assert_eq!([&expected[1].1, &expected[6].1], [&Some(new_code), &Some(committed_code)]);
    assert_eq!(expected[7].0.as_ref().unwrap().balance, U256::from(2));
    drop(isolated);

    // The running transaction does not cache what the isolated call read.
    let cache = &evm.state().overlay_db().cache;
    assert_eq!((&cache.accounts, &cache.storage), (&running.accounts, &running.storage));
    assert_eq!(evm.state().journal().len(), journal);

    // An isolated call that keeps the state it reads copies it, as nested transactions do.
    let mut isolated = lifecycle.isolated_evm(&mut evm, &tx, env);
    lifecycle.snapshot(&mut isolated);
    assert!(RunningView::of(isolated.database()).is_none());
    assert_eq!(read(&mut isolated), expected);
    drop(isolated);
    assert_eq!(read(&mut lifecycle.nested_evm(&mut evm, &tx, Some(env), None)), expected);
}

/// An isolated call does not read the storage that the creation of an account discarded, which a
/// fork would request from the remote.
#[test]
fn isolated_calls_read_no_discarded_storage() {
    /// A database that must never be asked for storage.
    #[derive(Clone)]
    struct NoStorageDb(InMemoryDB);

    impl DynDatabase for NoStorageDb {
        fn get_account(&mut self, address: &Address) -> DbResult<Option<AccountInfo>> {
            self.0.get_account(address)
        }

        fn get_code_by_hash(&mut self, code_hash: &B256) -> DbResult<Bytecode> {
            self.0.get_code_by_hash(code_hash)
        }

        fn get_storage(&mut self, address: &Address, key: &U256) -> DbResult<U256> {
            unreachable!("fetched slot {key} of {address}")
        }

        fn get_block_hash(&mut self, number: &U256) -> DbResult<B256> {
            self.0.get_block_hash(number)
        }
    }

    impl FoundryDatabase for NoStorageDb {}

    let [caller, created] = [0xCA, 0xCB].map(Address::with_last_byte);
    let db = NoStorageDb(db_with(&[(caller, ETHER), (created, 1)], 0));
    let (lifecycle, tx, env) = isolation_setup(db);
    let mut evm = lifecycle.create_evm();
    let features = evm.version().features;
    let state = evm.state_mut();
    assert!(state.create_account(&caller, &created, &U256::ZERO, features).unwrap().is_ok());
    assert!(state.storage_slot(&created, U256::ZERO).unwrap().current().is_zero());

    let mut isolated = lifecycle.isolated_evm(&mut evm, &tx, env);
    assert!(RunningView::of(isolated.database()).is_some());
    let slot = isolated.state_mut().storage_slot_untracked(&created, &U256::ZERO).unwrap();
    assert!(slot.is_zero());
}

/// An isolated call runs on a copy of a running state that it cannot read in place.
#[test]
fn isolated_calls_copy_the_running_state_if_needed() {
    let absent = Address::with_last_byte(1);
    let (mut lifecycle, tx, env) = isolation_setup(db_with(&[], 0));
    lifecycle.accepted_mut();
    let isolates_in_place = |lifecycle: &ExecutionLifecycle<_>, evm: &mut Evm<'_, _>, env| {
        let read = |mut evm: Evm<'_, _>| {
            let in_place = RunningView::of(evm.database()).is_some();
            let state = evm.state_mut();
            let untracked = state.storage_slot_untracked(&absent, &U256::ZERO).unwrap();
            (in_place, untracked, state.storage_slot(&absent, U256::ZERO).unwrap().current())
        };
        let (in_place, untracked, tracked) = read(lifecycle.isolated_evm(evm, &tx, env));
        let copied = read(lifecycle.nested_evm(evm, &tx, Some(env), None));
        assert_eq!((false, untracked, tracked), copied);
        in_place
    };

    // An isolated call with another empty-account policy, or inside another one.
    let mut evm = lifecycle.create_evm();
    assert!(isolates_in_place(&lifecycle, &mut evm, env));
    let mut frontier = env;
    frontier.set_feature(EvmFeatures::EIP161, false);
    assert!(!isolates_in_place(&lifecycle, &mut evm, frontier));
    let mut isolated = lifecycle.isolated_evm(&mut evm, &tx, env);
    assert!(!isolates_in_place(&lifecycle, &mut isolated, env));
    drop(isolated);

    // An isolated call whose frames run with another empty-account policy.
    let mut isolated = lifecycle.isolated_evm(&mut evm, &tx, env);
    // SAFETY: The frame's EVM does not outlive the isolated call's.
    let frame = unsafe { lifecycle.begin_frame_evm(&mut isolated, frontier) };
    assert!(RunningView::of(frame.database()).is_none());
    drop(frame);
    drop(isolated);

    // Storage of an account that does not exist, written by the running transaction, by an earlier
    // one on the same EVM, and accepted.
    evm.state_mut().storage_slot(&absent, U256::ZERO).unwrap().set(U256::from(5));
    assert!(!isolates_in_place(&lifecycle, &mut evm, env));
    evm.state_mut().commit_transaction();
    evm.state_mut().clear_transaction_state();
    assert!(!isolates_in_place(&lifecycle, &mut evm, env));
    lifecycle.park(evm);
    assert!(!isolates_in_place(&lifecycle, &mut lifecycle.create_evm(), env));
}

/// Snapshots share the accepted state that the running transaction reads. Restoring one accepts
/// what it holds, even in an execution whose own writes are discarded.
#[test]
fn snapshots_share_the_accepted_state() {
    let (mut lifecycle, ..) = isolation_setup(db_with(&[], 1));
    let phase = ExecutionPhase::InFlight;
    let keep = RevertStateSnapshotAction::RevertKeep;
    let shared = |evm: &Evm<'_, _>| AcceptedView::cache_of(evm.database()).map(Arc::as_ptr);
    let store = |evm: &mut Evm<'_, _>, address, value: u64| {
        evm.state_mut().storage_slot(&address, U256::ZERO).unwrap().set(U256::from(value));
    };
    let accepted = |lifecycle: &ExecutionLifecycle<_>| {
        lifecycle.accepted_db().get_storage(&STORE_ADDRESS, &U256::ZERO).unwrap().to::<u64>()
    };

    lifecycle.accepted_mut();
    let mut evm = lifecycle.create_evm();
    let state = shared(&evm);
    assert!(state.is_some());
    store(&mut evm, STORE_ADDRESS, 2);
    let snapshot = lifecycle.snapshot(&mut evm);
    store(&mut evm, STORE_ADDRESS, 3);
    lifecycle.revert(&mut evm, snapshot, keep, phase, true).unwrap();
    assert_eq!((slot(&mut evm), shared(&evm)), (U256::from(2), state));
    store(&mut evm, STORE_ADDRESS, 4);
    evm.state_mut().commit_transaction();
    lifecycle.park(evm);
    assert_eq!(accepted(&lifecycle), 4);

    // A failing frame reinstates the state that a restoration replaced over the accepted state
    // it read, not over the snapshot's.
    let mut evm = lifecycle.create_evm();
    let state = shared(&evm);
    let features = evm.version().features;
    let mut restores = SnapshotRestores::default();
    restores.frame_start(0, evm.state().checkpoint());
    store(&mut evm, STORE_ADDRESS, 5);
    assert!(restores.retains_next());
    let replaced = lifecycle.revert(&mut evm, snapshot, keep, phase, true).unwrap();
    assert_eq!(slot(&mut evm), U256::from(2));
    restores.capture(replaced, &[], 0);
    // Later restorations in the frame replace states that nothing reinstates.
    assert!(!restores.retains_next());
    store(&mut evm, STORE_ADDRESS, 6);
    let replaced = lifecycle.revert(&mut evm, snapshot, keep, phase, false).unwrap();
    assert!(replaced.is_none());
    assert_eq!(slot(&mut evm), U256::from(2));
    restores.capture(replaced, &[], 0);
    let backing = || lifecycle.active().db.clone_backing();
    restores.frame_end(evm.state_mut(), backing, &mut Vec::new(), 0, true, features);
    lifecycle.sync_database_policy(&mut evm);
    assert_eq!((slot(&mut evm), shared(&evm)), (U256::from(4), state));
    lifecycle.park_detached(evm);
    assert_eq!(accepted(&lifecycle), 4);

    // The writes of the earlier transaction that took the snapshot are accepted, unlike those of
    // the running one.
    let mut evm = lifecycle.create_evm();
    lifecycle.revert(&mut evm, snapshot, keep, phase, true).unwrap();
    store(&mut evm, STORE_ADDRESS, 6);
    lifecycle.park_detached(evm);
    assert_eq!(accepted(&lifecycle), 2);

    // A view reports an account that does not exist but has accepted storage as an empty one.
    let mut evm = lifecycle.create_evm();
    store(&mut evm, Address::with_last_byte(1), 1);
    evm.state_mut().commit_transaction();
    lifecycle.park(evm);
    let mut evm = lifecycle.create_evm();
    lifecycle.snapshot(&mut evm);
    assert_eq!(shared(&evm), None);
}

/// A local chain has the same block hashes as an empty database, whether it remembers them or not.
#[test]
fn local_block_hashes_depend_on_the_number() {
    let window = HISTORY_SERVE_WINDOW as u64;
    let near = (0..2 * window).map(U256::from);
    let far = (0..=64).map(|shift| U256::from(window) << (3 * shift)).chain([U256::MAX]);
    let numbers = near.chain(far).collect::<Vec<_>>();
    for number in numbers.iter().chain(numbers.iter().rev()) {
        let expected = EmptyDB::default().get_block_hash(number).unwrap();
        for _ in 0..2 {
            assert_eq!(LocalDb::default().get_block_hash(number).unwrap(), expected, "{number}");
        }
    }
}

/// An execution that is not committed leaves the accepted state shared with its other holders,
/// unless a cheatcode set a block hash, which outlives it.
#[test]
fn set_block_hashes_outlive_uncommitted_executions() {
    let (mut lifecycle, ..) = isolation_setup(db_with(&[], 1));
    let shared = |evm: &Evm<'_, _>| Arc::clone(AcceptedView::cache_of(evm.database()).unwrap());
    let hash = B256::with_last_byte(1);

    lifecycle.accepted_mut();
    for set in [false, true] {
        let mut evm = lifecycle.create_evm();
        let accepted = shared(&evm);
        evm.state_mut().storage_slot(&STORE_ADDRESS, U256::ZERO).unwrap().set(U256::from(2));
        assert_ne!(evm.overlay_db_mut().get_block_hash(&U256::ONE).unwrap(), hash);
        if set {
            set_block_hash(evm.state_mut(), U256::ONE, hash);
        }
        assert_eq!(evm.overlay_db_mut().get_block_hash(&U256::ONE).unwrap() == hash, set);
        lifecycle.park_detached(evm);

        assert_eq!(Arc::ptr_eq(&shared(&lifecycle.create_evm()), &accepted), !set);
        let mut db = lifecycle.accepted_db();
        assert_eq!(db.get_storage(&STORE_ADDRESS, &U256::ZERO).unwrap(), U256::ONE);
        assert_eq!(db.get_block_hash(&U256::ONE).unwrap() == hash, set);
    }
}

/// A transaction on an inactive context that restores a snapshot, which shares the accepted state
/// it was taken on, keeps the context's whole accepted state.
#[test]
fn inactive_transactions_keep_the_accepted_state_of_restored_snapshots() {
    type Types = TypesFor<EthEvmNetwork>;

    /// Restores a snapshot at the start of a transaction.
    struct Restore {
        lifecycle: ExecutionLifecycle<EthEvmFactory>,
        snapshot: U256,
    }

    impl Inspector<Types> for Restore {
        fn call(
            &mut self,
            interp: &mut Interpreter<'_, '_, Types>,
            _: &mut Message<Types>,
        ) -> Option<MessageResult<Types>> {
            let keep = RevertStateSnapshotAction::RevertKeep;
            let phase = ExecutionPhase::InFlight;
            self.lifecycle.revert(interp.host(), self.snapshot, keep, phase, false).unwrap();
            None
        }
    }

    let (mut lifecycle, tx, env) = isolation_setup(db_with(&[], 1));
    let mut evm = lifecycle.create_evm();
    evm.state_mut().storage_slot(&STORE_ADDRESS, U256::ONE).unwrap().set(U256::from(2));
    evm.state_mut().commit_transaction();
    lifecycle.park(evm);
    let mut evm = lifecycle.create_evm();
    let snapshot = lifecycle.snapshot(&mut evm);
    assert!(AcceptedView::of(evm.database()).is_some());
    let info = ForkInfo::new(ForkId::new("memory", Some(1)), "memory", Some(1));
    let fork = lifecycle.create_fork(info, db_with(&[], 1), env);
    lifecycle.select_fork(&mut evm, Some(fork), ExecutionPhase::Boundary).unwrap();

    let mut restore = Restore { lifecycle: lifecycle.clone(), snapshot };
    restore.lifecycle.activate_detached(None);
    let prepared = lifecycle.prepare_on_inactive(&mut evm, None, tx, None, None).unwrap();
    let executed = prepared.execute(&mut evm, Some(&mut restore), false).unwrap();
    assert!(lifecycle.store_executed(executed).status);

    lifecycle.select_fork(&mut evm, None, ExecutionPhase::Boundary).unwrap();
    let slots = [U256::ZERO, U256::ONE]
        .map(|key| evm.state_mut().storage_slot_untracked(&STORE_ADDRESS, &key).unwrap());
    assert_eq!(slots, [U256::ZERO, U256::from(2)]);
}

#[test]
fn eth_signed_transactions_pay_effective_fees() {
    let signer = PrivateKeySigner::random();
    let (caller, to, coinbase) =
        (signer.address(), Address::with_last_byte(0xA2), Address::with_last_byte(0xA3));
    let factory = EthEvmFactory::default();
    let mut env =
        EvmEnv::new(SpecId::PRAGUE, factory.version(SpecId::PRAGUE, 1), Default::default());
    env.block.basefee = U256::from(5 * GWEI);
    env.block.beneficiary = coinbase;
    let mut evm = FoundryEvmFactory::create_evm(&factory, db_with(&[(caller, ETHER)], 0), env);

    let mut unsigned = alloy_rpc_types::TransactionRequest::default()
        .with_to(to)
        .with_value(U256::from(7))
        .with_nonce(0)
        .with_chain_id(1)
        .with_gas_limit(50_000)
        .with_max_fee_per_gas(10 * GWEI)
        .with_max_priority_fee_per_gas(2 * GWEI)
        .build_unsigned()
        .unwrap();
    let signature = signer.sign_transaction_sync(&mut unsigned).unwrap();
    let envelope = alloy_consensus::TxEnvelope::from(unsigned.into_signed(signature));
    let tx = TypesFor::<EthEvmNetwork>::tx_from_signed(envelope).unwrap();
    let result = evm.transact(&tx).unwrap().commit();

    assert!(result.status);
    assert_eq!(result.tx_gas_used(), 21_000);
    // Effective price is min(max fee, base fee + priority) = 7 gwei; the coinbase earns only the
    // 2 gwei priority fee, so swapped fee fields would change both balances.
    assert_eq!(balance(&mut evm, caller), U256::from(ETHER - 7 - 21_000 * 7 * GWEI));
    assert_eq!(balance(&mut evm, to), U256::from(7));
    assert_eq!(balance(&mut evm, coinbase), U256::from(21_000 * 2 * GWEI));
}

#[test]
fn requests_without_sender_or_fields_fail() {
    let request = store_request::<EthEvmNetwork>(Address::ZERO, STORE_ADDRESS, 0, 1, 1);
    let mut no_sender = request.clone();
    no_sender.from = None;
    assert!(TypesFor::<EthEvmNetwork>::tx_from_request(no_sender).is_err());
    let mut no_gas = request;
    no_gas.gas = None;
    assert!(TypesFor::<EthEvmNetwork>::tx_from_request(no_gas).is_err());
    assert!(TypesFor::<EthEvmNetwork>::decode_tx(&[0x02, 0xc0]).is_err());
}

#[test]
fn spec_changes_keep_foundry_policy() {
    let caller = Address::with_last_byte(0xA1);
    let factory = EthEvmFactory::default();
    let mut env =
        EvmEnv::new(SpecId::CANCUN, factory.version(SpecId::CANCUN, 31337), Default::default());
    env.set_feature(EvmFeatures::NONCE_CHECK, false);
    env.version.memory_limit = 1 << 20;
    let delegated = Address::with_last_byte(0xD7);
    let mut db = db_with(&[(caller, ETHER)], 0);
    let info = AccountInfo::default().with_code(Bytecode::new_eip7702(STORE_ADDRESS));
    db.insert_account_info(&delegated, info);
    let mut evm = FoundryEvmFactory::create_evm(&factory, db, env);

    // An existing delegation resolves before Prague and runs in the delegating account.
    let request = store_request::<EthEvmNetwork>(caller, delegated, 0, 42, 31337);
    assert!(
        evm.transact(&TypesFor::<EthEvmNetwork>::tx_from_request(request).unwrap())
            .unwrap()
            .commit()
            .status
    );
    let stored = evm.state_mut().storage_slot_untracked(&delegated, &U256::ZERO).unwrap();
    assert_eq!(stored, U256::from(42));

    let env = EvmEnv::new(SpecId::PRAGUE, *evm.version(), *evm.block());
    factory.set_env(&mut evm, env);

    assert_eq!(evm.config_spec_id(), SpecId::PRAGUE);
    assert!(evm.feature(EvmFeatures::EIP7623), "fork features follow the new spec");
    assert!(!evm.feature(EvmFeatures::NONCE_CHECK), "disabled checks stay disabled");
    assert!(evm.feature(EvmFeatures::BALANCE_CHECK), "untouched checks stay enabled");
    assert_eq!(evm.version().chain_id, 31337);
    assert_eq!(evm.version().memory_limit, 1 << 20);

    // A cap disabled before the cap existed stays disabled at Osaka.
    let mut env = evm_env(&evm);
    env.version.tx_gas_limit_cap = u64::MAX;
    assert_eq!(factory.env_with_spec(env, SpecId::OSAKA).version.tx_gas_limit_cap, u64::MAX);
    assert_ne!(factory.version(SpecId::OSAKA, 31337).tx_gas_limit_cap, u64::MAX);

    // A disabled EIP-8037 total cap stays disabled at Amsterdam.
    let mut env = evm_env(&evm);
    env.version.tx_total_gas_cap = u64::MAX;
    assert_eq!(factory.env_with_spec(env, SpecId::AMSTERDAM).version.tx_total_gas_cap, u64::MAX);
    assert_ne!(factory.version(SpecId::AMSTERDAM, 31337).tx_total_gas_cap, u64::MAX);

    let request = store_request::<EthEvmNetwork>(caller, STORE_ADDRESS, 9, 1, 31337);
    let result = evm
        .transact(&TypesFor::<EthEvmNetwork>::tx_from_request(request).unwrap())
        .unwrap()
        .commit();
    assert!(result.status, "a wrong nonce executes with the nonce check off");
}

#[test]
fn tempo_factory_seeds_local_genesis() {
    let factory = tempo_evm::TempoEvmFactory::default();
    let spec = tempo_hardfork::TempoHardfork::default();
    let env = EvmEnv::new(spec, factory.version(spec, 31337), Default::default());
    let mut evm = FoundryEvmFactory::create_evm(&factory, InMemoryDB::default(), env);

    let code_hash = |evm: &mut Evm<'_, _>, address| {
        evm.read_account_info(&address).unwrap().map(|info| info.code_hash).unwrap_or_default()
    };
    for address in [
        crate::tempo::PATH_USD_ADDRESS,
        crate::tempo::OUSD_ADDRESS,
        crate::tempo::TIP_FEE_MANAGER_ADDRESS,
    ] {
        let hash = code_hash(&mut evm, address);
        assert!(hash != B256::ZERO && hash != alloy_primitives::KECCAK256_EMPTY, "{address}");
    }
}

#[test]
fn tempo_factory_seeds_fork_precompiles_without_fetching() {
    /// A forked database that must never be asked for a Tempo precompile account.
    struct ForkedDb(InMemoryDB);

    impl DynDatabase for ForkedDb {
        fn get_account(&mut self, address: &Address) -> DbResult<Option<AccountInfo>> {
            assert!(
                *address != crate::tempo::PATH_USD_ADDRESS
                    && !foundry_evm_networks::TEMPO_PRECOMPILE_ADDRESSES.contains(address),
                "fetched seeded account {address}"
            );
            self.0.get_account(address)
        }

        fn get_code_by_hash(&mut self, code_hash: &B256) -> DbResult<Bytecode> {
            self.0.get_code_by_hash(code_hash)
        }

        fn get_storage(&mut self, address: &Address, key: &U256) -> DbResult<U256> {
            self.0.get_storage(address, key)
        }

        fn get_block_hash(&mut self, number: &U256) -> DbResult<B256> {
            self.0.get_block_hash(number)
        }
    }

    impl FoundryDatabase for ForkedDb {
        fn is_forked_mode(&self) -> bool {
            true
        }
    }

    let path_usd = crate::tempo::PATH_USD_ADDRESS;
    let mut fork = InMemoryDB::default();
    fork.insert_account_storage(&path_usd, &U256::from(7), &U256::from(42));
    let factory = tempo_evm::TempoEvmFactory::default();
    let spec = tempo_hardfork::TempoHardfork::default();
    let env = EvmEnv::new(spec, factory.version(spec, 4217), Default::default());
    let mut evm = FoundryEvmFactory::new_evm(&factory, ForkedDb(fork), env);
    // An account cached as absent is seeded, and one already cached, such as an etched
    // persistent precompile, is kept.
    let fee_manager = crate::tempo::TIP_FEE_MANAGER_ADDRESS;
    let etched = Bytecode::new_legacy(Bytes::from_static(STORE));
    let overlay = evm.overlay_db_mut();
    overlay.cache.accounts.insert(path_usd, None);
    overlay.insert_account_info(&fee_manager, AccountInfo::default().with_code(etched.clone()));
    factory.initialize_evm(&mut evm, true);

    let etched_hash = evm.read_account_info(&fee_manager).unwrap().unwrap().code_hash;
    assert_eq!(etched_hash, etched.hash_slow());
    let info = evm.read_account_info(&path_usd).unwrap().unwrap();
    assert_eq!(
        info.code_hash,
        alloy_primitives::keccak256(crate::constants::SYSTEM_PRECOMPILE_STUB)
    );
    assert_eq!((info.balance, info.nonce), (U256::ZERO, 0));
    // Seeding the account keeps its storage reading from the fork.
    assert_eq!(
        evm.state_mut().storage_slot_untracked(&path_usd, &U256::from(7)).unwrap(),
        U256::from(42)
    );
}

/// A nested transaction that only changes an account's extension, by replacing the owners of a
/// Tempo configurable account, merges the change on every path.
#[test]
fn nested_transactions_merge_account_extensions() {
    let chain_id = 31337;
    let owner = PrivateKeySigner::random();
    let config = |version, owner| ConfigurableAccountConfig {
        salt: B256::repeat_byte(0x5a),
        version,
        threshold: 1,
        owners: vec![ConfigurableAccountOwner { owner, weight: 1 }],
    };
    let current = config(0, owner.address());
    let next = config(1, Address::with_last_byte(0xB1));
    let extension =
        |config: &ConfigurableAccountConfig| encode_config_commitment(config.commitment().unwrap());
    let account = current.derive_account().unwrap();

    // The account's owner replaces itself in a signed transaction.
    let tx = TempoTransaction {
        chain_id,
        gas_limit: 5_000_000,
        calls: vec![Call {
            to: TxKind::Call(CONFIGURABLE_ACCOUNT_ADDRESS),
            value: U256::ZERO,
            input: IConfigurableAccount::updateConfigCall {
                current: IConfigurableAccount::ConfigurableAccountConfig {
                    salt: current.salt,
                    version: current.version,
                    threshold: current.threshold,
                    owners: abi_owners(&current),
                },
                threshold: next.threshold,
                owners: abi_owners(&next),
            }
            .abi_encode()
            .into(),
        }],
        ..Default::default()
    };
    let digest = configurable_account_digest(tx.signature_hash(), account, current.version);
    let approval = PrimitiveSignature::Secp256k1(owner.sign_hash_sync(&digest).unwrap());
    let signature =
        ConfigurableAccountSignature::try_new(account, current.clone(), vec![approval]).unwrap();
    let tx = TempoTxEnvelope::AA(tx.into_signed(TempoSignature::ConfigurableAccount(signature)));
    let tx = TypesFor::<crate::evm::TempoEvmNetwork>::decode_tx(&tx.encoded_2718()).unwrap();
    assert_eq!(tx.signer(), account);

    let factory = tempo_evm::TempoEvmFactory::default();
    let spec = tempo_hardfork::TempoHardfork::T14;
    let env = EvmEnv::new(spec, factory.version(spec, chain_id), Default::default());
    let mut info =
        AccountInfo::default().with_code(Bytecode::new_legacy(Bytes::from_static(&[0xef])));
    info.extension = extension(&current).into();
    let mut db = InMemoryDB::default();
    db.insert_account_info(&account, info);
    let stored = |state: &mut State<'_>| {
        let info = state.account_info_untracked(&account).unwrap().unwrap();
        Bytes::copy_from_slice(&info.extension)
    };

    // A tracked merge reverts with the enclosing call.
    let mut lifecycle = ExecutionLifecycle::new(factory.clone(), db.clone(), env);
    let mut evm = lifecycle.create_evm();
    let features = evm.version().features;
    let checkpoint = evm.state().checkpoint();
    let nested =
        lifecycle.prepare_nested(&mut evm, tx.clone(), None, None).execute(&mut evm, None, false);
    assert!(lifecycle.store_executed(nested.unwrap()).status);
    assert_eq!(stored(evm.state_mut()), extension(&next));
    evm.state_mut().rollback(checkpoint, features);
    assert_eq!(stored(evm.state_mut()), extension(&current));
    drop(evm);

    // An untracked merge into an account the running transaction loaded is replayed after the
    // enclosing call reverts.
    let mut lifecycle = ExecutionLifecycle::new(factory.clone(), db.clone(), env);
    let mut evm = lifecycle.create_evm();
    evm.state_mut().account(&account).unwrap();
    let checkpoint = evm.state().checkpoint();
    let mut nested = lifecycle
        .prepare_nested(&mut evm, tx.clone(), None, None)
        .execute(&mut evm, None, true)
        .unwrap();
    let persistent = nested.take_persistent();
    assert!(lifecycle.store_executed(nested).status);
    assert_eq!(stored(evm.state_mut()), extension(&next));
    evm.state_mut().rollback(checkpoint, features);
    assert_eq!(stored(evm.state_mut()), extension(&current));
    PersistentWrite::apply_all(&persistent, evm.state_mut()).unwrap();
    assert_eq!(stored(evm.state_mut()), extension(&next));
    drop(evm);

    // One into an account it had not loaded is accepted, and replayed when the running state is
    // discarded.
    let mut lifecycle = ExecutionLifecycle::new(factory, db.clone(), env);
    let mut evm = lifecycle.create_evm();
    let mut nested =
        lifecycle.prepare_nested(&mut evm, tx, None, None).execute(&mut evm, None, true).unwrap();
    let accepted = nested.take_accepted();
    assert!(lifecycle.store_executed(nested).status);
    assert_eq!(stored(evm.state_mut()), extension(&next));
    let mut state = State::new(db);
    PersistentWrite::apply_all(&accepted, &mut state).unwrap();
    assert_eq!(stored(&mut state), extension(&next));
}

#[cfg(feature = "optimism")]
#[test]
fn op_deposits_mint_without_fees() {
    let (caller, to) = (Address::with_last_byte(0xA1), Address::with_last_byte(0xA2));
    let factory = op_evm2::OpEvmFactory;
    let spec = op_evm2::OpSpecId::default();
    let env = EvmEnv::new(spec, factory.version(spec, 10), Default::default());
    let mut evm = FoundryEvmFactory::create_evm(&factory, InMemoryDB::default(), env);

    let deposit = op_alloy_consensus::TxDeposit {
        from: caller,
        to: TxKind::Call(to),
        mint: 10,
        value: U256::from(3),
        gas_limit: 100_000,
        ..Default::default()
    };
    let envelope =
        op_alloy_consensus::OpTxEnvelope::Deposit(alloy_primitives::Sealed::new(deposit));
    let bytes = alloy_eips::Encodable2718::encoded_2718(&envelope);
    let tx = TypesFor::<crate::evm::OpEvmNetwork>::decode_tx(&bytes).unwrap();
    let result = evm.transact(&tx).unwrap().commit();

    assert!(result.status);
    assert!(!result.ext.is_failed_deposit());
    // The deposit mints to the unfunded caller, then transfers the value without charging fees.
    assert_eq!(balance(&mut evm, caller), U256::from(7));
    assert_eq!(balance(&mut evm, to), U256::from(3));
}

#[cfg(feature = "arc")]
#[test]
fn arc_pays_the_whole_fee_to_the_beneficiary_and_logs_transfers() {
    let (caller, to, coinbase) = (
        Address::with_last_byte(0xA1),
        Address::with_last_byte(0xA2),
        Address::with_last_byte(0xC0),
    );
    let factory = arc_evm2::ArcEvmFactory;
    let spec = arc_evm2::ArcSpecId::default();
    let mut env =
        EvmEnv::new(spec, FoundryEvmFactory::version(&factory, spec, 1), Default::default());
    env.block.basefee = U256::from(5 * GWEI);
    env.block.beneficiary = coinbase;
    let mut evm = FoundryEvmFactory::create_evm(&factory, db_with(&[(caller, ETHER)], 0), env);

    let request = alloy_rpc_types::TransactionRequest::default()
        .with_from(caller)
        .with_to(to)
        .with_value(U256::from(7))
        .with_nonce(0)
        .with_chain_id(1)
        .with_gas_limit(50_000)
        .with_max_fee_per_gas(10 * GWEI)
        .with_max_priority_fee_per_gas(2 * GWEI);
    let tx = TypesFor::<crate::evm::ArcEvmNetwork>::tx_from_request(request).unwrap();
    let result = evm.transact(&tx).unwrap().commit();
    assert!(result.status);
    assert_eq!(result.tx_gas_used(), 21_000);
    // Arc emits an EIP-7708 `Transfer` log for the native value and burns no base fee.
    assert_eq!(result.logs.len(), 1);
    assert_eq!(result.logs[0].address, evm2::evm::SYSTEM_ADDRESS);
    assert_eq!(balance(&mut evm, coinbase), U256::from(21_000 * 7 * GWEI));
}

#[cfg(feature = "monad")]
#[test]
fn monad_charges_the_full_gas_limit() {
    let (caller, to) = (Address::with_last_byte(0xA1), Address::with_last_byte(0xA2));
    let factory = monad_evm2::MonadEvmFactory;
    let spec = monad_evm2::MonadHardfork::default();
    let mut env = EvmEnv::new(spec, factory.version(spec, 1), Default::default());
    env.block.basefee = U256::from(5 * GWEI);
    let mut evm = FoundryEvmFactory::create_evm(&factory, db_with(&[(caller, ETHER)], 0), env);

    let request = alloy_rpc_types::TransactionRequest::default()
        .with_from(caller)
        .with_to(to)
        .with_value(U256::from(7))
        .with_nonce(0)
        .with_chain_id(1)
        .with_gas_limit(50_000)
        .with_max_fee_per_gas(10 * GWEI)
        .with_max_priority_fee_per_gas(2 * GWEI);
    let tx = TypesFor::<crate::evm::MonadEvmNetwork>::tx_from_request(request).unwrap();
    evm.ext_mut().for_transaction(&tx);
    assert_eq!(evm.ext().chain.current_block_senders, vec![caller]);
    let result = evm.transact(&tx).unwrap().commit();
    assert!(result.status);
    assert_eq!(result.ext.charged_gas, 50_000);
    assert_eq!(result.tx_gas_used(), 21_000);
    assert_eq!(result.floor_gas, 21_000);
    assert_eq!(result.total_gas_spent, 21_000);
    // Monad charges the whole 50k gas limit, not the 21k used.
    assert_eq!(balance(&mut evm, caller), U256::from(ETHER - 7 - 50_000 * 7 * GWEI));
}

#[cfg(feature = "monad")]
#[test]
fn monad_caps_configured_memory_limit() {
    let factory = monad_evm2::MonadEvmFactory;
    let spec = monad_evm2::MonadHardfork::MonadNine;
    let mut env = EvmEnv::new(spec, factory.version(spec, 1), Default::default());
    env.version.memory_limit = 128 * 1024 * 1024;
    let evm = FoundryEvmFactory::create_evm(&factory, db_with(&[], 0), env);

    assert_eq!(evm.version().memory_limit, monad_evm2::MONAD_MEMORY_LIMIT);
}

#[cfg(feature = "monad")]
#[test]
fn monad_block_cursor_excludes_synthetic_and_future_transactions() {
    let tx = |from: Address| {
        let request = alloy_rpc_types::TransactionRequest::default()
            .with_from(from)
            .with_to(Address::ZERO)
            .with_nonce(0)
            .with_chain_id(1)
            .with_gas_limit(21_000)
            .with_max_fee_per_gas(GWEI)
            .with_max_priority_fee_per_gas(GWEI);
        TypesFor::<crate::evm::MonadEvmNetwork>::tx_from_request(request).unwrap()
    };
    let [parent, replayed, future, synthetic, running] =
        [1, 2, 3, 4, 5].map(Address::with_last_byte);

    // A cursor before the second transaction of a block excludes the block's later ones.
    let context = BlockContext::<crate::evm::MonadEvmNetwork>::new(
        Vec::new(),
        vec![tx(parent)],
        vec![tx(replayed), tx(future)],
    );
    let mut cursor = monad_evm2::MonadEvmExt::default();
    context.clone().before_transaction(1).unwrap().prepare(&mut cursor, 1);
    assert_eq!(cursor.chain.current_block_senders, vec![replayed]);

    // Synthetic transactions are appended at the cursor without extending it.
    let mut ext = cursor.clone();
    ext.for_next_transaction(&tx(synthetic));
    ext.for_next_transaction(&tx(running));
    assert_eq!(ext.chain.current_block_senders, vec![replayed, running]);
    assert_eq!(ext.chain.current_tx_index, 1);
    assert!(!ext.chain.sender_can_dip(replayed, false));
    assert!(!ext.chain.sender_can_dip(parent, false));
    assert!(ext.chain.sender_can_dip(future, false));
    assert!(ext.chain.sender_can_dip(synthetic, false));

    // Adopting another cursor keeps the running transaction's own entry.
    let mut child = monad_evm2::MonadEvmExt::default();
    let mut context = context;
    context.advance_block();
    context.prepare(&mut child, 0);
    ext.adopt_cursor(&child);
    assert_eq!(ext.chain.current_block_senders, vec![running]);
    assert_eq!(ext.chain.current_tx_index, 0);
    assert!(!ext.chain.sender_can_dip(future, false));
    assert!(!ext.chain.sender_can_dip(parent, false));
    assert!(ext.chain.sender_can_dip(synthetic, false));
}

#[test]
fn fork_position_only_advances_to_the_immediate_transaction() {
    let parent = BlockNumHash::new(9, B256::with_last_byte(9));
    let block = BlockNumHash::new(10, B256::with_last_byte(10));
    let after_parent = ForkPosition::AfterBlock(parent);

    assert_eq!(
        after_parent.after_transaction(block, parent.hash, 0, 2),
        Some(ForkPosition::BeforeTransaction { block, index: 1 })
    );
    assert_eq!(after_parent.after_transaction(block, parent.hash, 1, 2), None);
    assert_eq!(after_parent.after_transaction(block, B256::ZERO, 0, 2), None);

    let before_last = ForkPosition::BeforeTransaction { block, index: 1 };
    assert_eq!(
        before_last.after_transaction(block, parent.hash, 1, 2),
        Some(ForkPosition::AfterBlock(block))
    );
    assert_eq!(before_last.after_transaction(block, parent.hash, 0, 2), None);
    assert_eq!(before_last.after_transaction(block, parent.hash, 1, 1), None);
}

#[cfg(feature = "base")]
#[test]
fn base_factory_plants_precompile_sentinels() {
    let factory = base_evm2::BaseEvmFactory::default();
    let spec = base_evm2::BaseSpecId::new(base_evm2::BaseUpgrade::Beryl);
    let env = EvmEnv::new(spec, factory.version(spec, 8453), Default::default());
    let mut evm = FoundryEvmFactory::create_evm(&factory, InMemoryDB::default(), env);

    let mut planted = 0;
    for address in foundry_evm_networks::BASE_CODE_SENTINEL_ADDRESSES {
        let info = evm.read_account_info(address).unwrap();
        let active = foundry_evm_networks::is_base_precompile_active_at(*address, spec.upgrade());
        let has_code = info.is_some_and(|info| !info.is_empty_code_hash());
        assert_eq!(has_code, active, "{address}");
        planted += usize::from(has_code);
    }
    assert!(planted > 0);
}

/// An Ethereum EIP-1559 transaction as a fork RPC endpoint returns it.
fn eth_rpc_transaction(from: Address) -> AnyRpcTransaction {
    let tx = TxEip1559 {
        chain_id: 1,
        nonce: 42,
        gas_limit: 21001,
        to: TxKind::Call(Address::with_last_byte(0xBB)),
        value: U256::from(101),
        ..Default::default()
    };
    let signed =
        Signed::new_unchecked(tx, Signature::new(U256::ZERO, U256::ZERO, false), B256::ZERO);
    rpc_transaction(AnyTxEnvelope::Ethereum(signed.into()), from)
}

fn rpc_transaction(envelope: AnyTxEnvelope, from: Address) -> AnyRpcTransaction {
    AnyRpcTransaction::new(WithOtherFields::new(RpcTransaction {
        inner: Recovered::new_unchecked(envelope, from),
        block_hash: None,
        block_number: None,
        transaction_index: None,
        effective_gas_price: None,
        block_timestamp: None,
    }))
}

/// Every family converts Ethereum envelopes fetched over RPC and rejects unknown types.
fn rpc_conversion_suite<FEN: FoundryEvmNetwork>() {
    let from = Address::with_last_byte(0xAA);
    let tx = TypesFor::<FEN>::tx_from_any_rpc(&eth_rpc_transaction(from)).unwrap();
    assert_eq!((tx.signer(), tx.ty()), (from, 2));

    let unknown = AnyTxEnvelope::Unknown(UnknownTxEnvelope {
        hash: B256::ZERO,
        inner: UnknownTypedTransaction::new(AnyTxType(0xFF), Default::default()),
    });
    assert!(TypesFor::<FEN>::tx_from_any_rpc(&rpc_transaction(unknown, from)).is_err());
}

#[test]
fn from_any_rpc_transaction_for_eth() {
    let from = Address::random();
    let tx = TypesFor::<EthEvmNetwork>::tx_from_any_rpc(&eth_rpc_transaction(from)).unwrap();

    assert_eq!(tx.signer(), from);
    assert_eq!(tx.nonce(), 42);
    assert_eq!(tx.gas_limit(), 21001);
    assert_eq!(tx.value(), U256::from(101));
    assert_eq!(tx.kind(), TxKind::Call(Address::with_last_byte(0xBB)));
}

#[test]
fn rpc_transactions_convert_natively() {
    rpc_conversion_suite::<EthEvmNetwork>();
    rpc_conversion_suite::<crate::evm::TempoEvmNetwork>();
    #[cfg(feature = "optimism")]
    rpc_conversion_suite::<crate::evm::OpEvmNetwork>();
    #[cfg(feature = "monad")]
    rpc_conversion_suite::<crate::evm::MonadEvmNetwork>();
    #[cfg(feature = "arc")]
    rpc_conversion_suite::<crate::evm::ArcEvmNetwork>();
    #[cfg(feature = "base")]
    rpc_conversion_suite::<crate::evm::BaseEvmNetwork>();
}

#[test]
fn celo_fee_currency_transactions_execute_as_eip1559() {
    let mut json = serde_json::json!({
        "accessList": [],
        "blockHash": B256::ZERO,
        "blockNumber": "0x1",
        "chainId": "0x1",
        "feeCurrency": Address::with_last_byte(0xCC),
        "from": Address::with_last_byte(0xAA),
        "gas": "0x5208",
        "gasPrice": "0x3",
        "hash": B256::ZERO,
        "input": "0x1234",
        "maxFeePerGas": "0x3",
        "maxPriorityFeePerGas": "0x1",
        "nonce": "0x2a",
        "r": B256::ZERO,
        "s": B256::ZERO,
        "to": Address::with_last_byte(0xBB),
        "transactionIndex": "0x0",
        "type": "0x7b",
        "v": "0x0",
        "value": "0x65",
        "yParity": "0x0"
    });
    // Another network's type 0x7b envelope does not acquire CIP-64 semantics.
    let tx: AnyRpcTransaction = serde_json::from_value(json.clone()).unwrap();
    assert!(TypesFor::<EthEvmNetwork>::tx_from_any_rpc(&tx).is_err());

    json["chainId"] = "0xa4ec".into();
    let tx: AnyRpcTransaction = serde_json::from_value(json).unwrap();
    let tx = TypesFor::<EthEvmNetwork>::tx_from_any_rpc(&tx).unwrap();
    assert_eq!((tx.signer(), tx.ty(), tx.nonce()), (Address::with_last_byte(0xAA), 2, 42));
    assert_eq!((tx.max_fee_per_gas(), tx.max_priority_fee_per_gas()), (3, Some(1)));
    assert_eq!((tx.value(), tx.input().as_ref()), (U256::from(0x65), &[0x12, 0x34][..]));
    assert_eq!(tx.kind(), TxKind::Call(Address::with_last_byte(0xBB)));
}

#[test]
fn from_any_rpc_transaction_for_tempo_eth_envelope() {
    let from = Address::random();
    // evm2 hashes the re-encoded envelope, so the RPC hash must be the real one.
    let signed = eth_rpc_transaction(from).as_envelope().unwrap().as_eip1559().unwrap().clone();
    let signature = *signed.signature();
    let signed = Signed::new_unhashed(signed.strip_signature(), signature);
    let any_tx = rpc_transaction(AnyTxEnvelope::Ethereum(signed.into()), from);
    let tx = TypesFor::<crate::evm::TempoEvmNetwork>::tx_from_any_rpc(&any_tx).unwrap();

    assert_eq!(tx.signer(), from);
    assert_eq!(tx.nonce(), 42);
    assert_eq!(tx.gas_limit(), 21001);
    assert_eq!(tx.value(), U256::from(101));
    assert_eq!(tx.evm_tx().fee_token(), None);
    let tx_hash = any_tx.tx_hash();
    assert_eq!(tx.execution_context(), tempo_evm::ExecutionContext::Transaction { tx_hash });
    let envelope = TypesFor::<crate::evm::TempoEvmNetwork>::envelope_from_any_rpc(&any_tx).unwrap();
    assert_eq!(tx.unique_tx_identifier(), envelope.unique_tx_identifier(from));
    assert!(tx.as_aa().is_none());
}

#[test]
fn from_any_rpc_transaction_for_tempo_aa() {
    let sender = PrivateKeySigner::random();
    let sponsor = PrivateKeySigner::random();
    let fee_token = Some(Address::random());
    let calls = vec![
        Call {
            to: TxKind::Call(Address::with_last_byte(0x11)),
            value: U256::ZERO,
            input: Bytes::from_static(&[0xaa, 0xbb]),
        },
        Call {
            to: TxKind::Call(Address::with_last_byte(0x22)),
            value: U256::ZERO,
            input: Bytes::from_static(&[0xcc, 0xdd]),
        },
    ];
    let mut tempo_tx = TempoTransaction {
        chain_id: 42431,
        nonce: 42,
        gas_limit: 424242,
        fee_token,
        nonce_key: U256::from(4242),
        valid_after: NonZeroU64::new(1800000000),
        valid_before: NonZeroU64::new(1900000000),
        calls,
        ..Default::default()
    };
    tempo_tx.fee_payer_signature =
        Some(sponsor.sign_hash_sync(&tempo_tx.fee_payer_signature_hash(sender.address())).unwrap());
    let signature = sender.sign_hash_sync(&tempo_tx.signature_hash()).unwrap();
    let aa_signed = tempo_tx.into_signed(signature.into());
    let tx_hash = *aa_signed.hash();
    let unique_tx_identifier = aa_signed.expiring_nonce_hash(sender.address());

    // Round-trip a Tempo RPC transaction through JSON, as `AnyNetwork` providers receive it.
    let rpc_tx = RpcTransaction::from_transaction(
        Recovered::new_unchecked(TempoTxEnvelope::AA(aa_signed), sender.address()),
        alloy_rpc_types::TransactionInfo::default(),
    );
    let any_tx: AnyRpcTransaction =
        serde_json::from_value(serde_json::to_value(&rpc_tx).unwrap()).unwrap();
    assert!((*any_tx.inner.inner).is_unknown());

    let tx = TypesFor::<crate::evm::TempoEvmNetwork>::tx_from_any_rpc(&any_tx).unwrap();
    assert_eq!(tx.ty(), 0x76);
    assert_eq!(tx.signer(), sender.address());
    assert_eq!(tx.nonce(), 42);
    assert_eq!(tx.gas_limit(), 424242);
    assert_eq!(tx.chain_id(), Some(42431));
    assert_eq!(tx.evm_tx().fee_token(), fee_token);
    assert_eq!(tx.fee_payer().unwrap(), sponsor.address());
    assert_eq!(tx.execution_context(), tempo_evm::ExecutionContext::Transaction { tx_hash });
    assert_eq!(tx.unique_tx_identifier(), unique_tx_identifier);

    let aa = tx.as_aa().unwrap().tx();
    assert_eq!(
        aa.calls.iter().map(|call| (call.to, call.input.clone())).collect::<Vec<_>>(),
        [
            (TxKind::Call(Address::with_last_byte(0x11)), Bytes::from_static(&[0xaa, 0xbb])),
            (TxKind::Call(Address::with_last_byte(0x22)), Bytes::from_static(&[0xcc, 0xdd])),
        ]
    );
    assert_eq!(aa.nonce_key, U256::from(4242));
    assert_eq!(aa.valid_after.map(NonZeroU64::get), Some(1800000000));
    assert_eq!(aa.valid_before.map(NonZeroU64::get), Some(1900000000));
    assert_eq!(tx.tx_hash(), tx_hash);
}

/// Decodes a captured Tempo `eth_getTransactionByHash` result.
fn captured_tempo_aa(json: &str) -> Recovered<tempo_evm::TempoTxEnv> {
    let any_tx: AnyRpcTransaction = serde_json::from_str(json).unwrap();
    let envelope = TypesFor::<crate::evm::TempoEvmNetwork>::envelope_from_any_rpc(&any_tx).unwrap();
    assert_eq!(alloy_primitives::keccak256(envelope.encoded_2718()), any_tx.tx_hash());
    let tx = TypesFor::<crate::evm::TempoEvmNetwork>::tx_from_any_rpc(&any_tx).unwrap();
    let aa = tx.as_aa().unwrap();
    // Recovery over the recomputed signing hash only succeeds if every signed field decoded.
    assert_eq!(aa.signature().recover_signer(&aa.signature_hash()).unwrap(), tx.signer());
    assert_eq!(tx.ty(), 0x76);
    tx
}

fn tempo_call(to: Address, input: Bytes) -> (TxKind, U256, Bytes) {
    (TxKind::Call(to), U256::ZERO, input)
}

fn tempo_calls(tx: &tempo_evm::TempoTxEnv) -> Vec<(TxKind, U256, Bytes)> {
    tx.as_aa()
        .unwrap()
        .tx()
        .calls
        .iter()
        .map(|call| (call.to, call.value, call.input.clone()))
        .collect()
}

#[test]
fn from_any_rpc_transaction_for_captured_sponsored_tempo_aa_batch() {
    let tx = captured_tempo_aa(include_str!("../../test-data/tempo-aa-sponsored-batch.json"));
    assert_eq!(tx.signer(), address!("0x0a0d9bc4dda3a659699ce05153ffe9298f99ce89"));
    assert_eq!(tx.nonce(), 0);
    assert_eq!(tx.gas_limit(), 1403789);
    assert_eq!(tx.chain_id(), Some(4217));
    assert_eq!(
        tx.evm_tx().fee_token(),
        Some(address!("0x20c0000000000000000000006a37da5c996874be"))
    );
    assert_eq!(tx.fee_payer().unwrap(), address!("0x58aa7ce42e1d13b2919e2ac7e006c4fbc171442c"));
    assert_eq!(
        tx.execution_context(),
        tempo_evm::ExecutionContext::Transaction {
            tx_hash: b256!("0xbb23551c35bc2c2539ac3637c7464a22b5fb38bbb9cf39fa1f533ca6c2c981a3")
        }
    );
    // Expiring nonces are replay-protected by this sender-scoped identifier.
    assert_eq!(
        tx.channel_open_context_hash(),
        b256!("0xadb35ee9830a691a8dbd8f42208a1553d9a242b8750a218d841cc78a0dea20ca")
    );

    assert_eq!(
        tempo_calls(&tx),
        [
            tempo_call(
                address!("0x20c0000000000000000000000000000000000000"),
                bytes!(
                    "0x095ea7b300000000000000000000000083a1491f3e7f8daab8f787a631334b9ca7a870230000000000000000000000000000000000000000000000000000000077359400"
                ),
            ),
            tempo_call(
                address!("0x83a1491f3e7f8daab8f787a631334b9ca7a87023"),
                bytes!(
                    "0x6e553f6500000000000000000000000000000000000000000000000000000000773594000000000000000000000000000a0d9bc4dda3a659699ce05153ffe9298f99ce89"
                ),
            ),
        ]
    );
    let aa = tx.as_aa().unwrap().tx();
    assert_eq!(aa.nonce_key, U256::MAX);
    assert_eq!(aa.valid_after.map(|v| v.get()), Some(542204929));
    assert_eq!(aa.valid_before.map(|v| v.get()), Some(1790813692));
}

#[test]
fn from_any_rpc_transaction_for_captured_nonce_lane_tempo_aa() {
    let tx = captured_tempo_aa(include_str!("../../test-data/tempo-aa-nonce-lane.json"));
    let sender = address!("0xfdd1c606b498f5fcaaf27bd318b14caf52e8f6c2");
    assert_eq!(tx.signer(), sender);
    assert_eq!(tx.nonce(), 22496);
    assert_eq!(tx.gas_limit(), 99408);
    assert_eq!(tx.chain_id(), Some(42431));
    assert_eq!(tx.evm_tx().fee_token(), None);
    // Without a sponsor the sender pays.
    assert_eq!(tx.fee_payer().unwrap(), sender);
    assert_eq!(
        tx.execution_context(),
        tempo_evm::ExecutionContext::Transaction {
            tx_hash: b256!("0x4df0a9b9e859be6c91c00edf8478939d0b91f6f9eb39dd9c8a93946ac70ff740")
        }
    );

    let calls = tempo_calls(&tx);
    let [(to, value, input)] = calls.as_slice() else { panic!("expected one call") };
    assert_eq!(*to, TxKind::Call(address!("0x5ad0000000000000000000000000000000000003")));
    assert_eq!(*value, U256::ZERO);
    assert_eq!(input.len(), 868);
    let aa = tx.as_aa().unwrap().tx();
    assert_eq!(aa.nonce_key, U256::ONE);
    assert_eq!(aa.valid_after, None);
    assert_eq!(aa.valid_before, None);
}

#[test]
fn from_any_rpc_transaction_for_captured_keychain_tempo_aa() {
    let tx = captured_tempo_aa(include_str!("../../test-data/tempo-aa-keychain.json"));
    let sender = address!("0x5f704c6c7075acd14ee36527f03b5b5dcb4a966f");
    let key_id = address!("0x240a31713e851acdc0c590fe45ef72baeff55f91");
    assert_eq!(tx.signer(), sender);
    assert_eq!(tx.nonce(), 0);
    assert_eq!(tx.gas_limit(), 322821);
    assert_eq!(tx.chain_id(), Some(42431));
    assert_eq!(tx.evm_tx().fee_token(), None);
    assert_eq!(tx.fee_payer().unwrap(), address!("0x133d7736f290fa2758cf0d1e0862f5a93ae1dcbf"));
    assert_eq!(
        tx.execution_context(),
        tempo_evm::ExecutionContext::Transaction {
            tx_hash: b256!("0xd4d372ad5cfa4cdf476aeb25d4a76fb80fe2d6169eb9354c544500c0496a19d6")
        }
    );
    // Expiring nonces are replay-protected by this sender-scoped identifier.
    assert_eq!(
        tx.channel_open_context_hash(),
        b256!("0xdb2722c83d8893c1637bbabfe2ad924bcc044653f6c9fa91d472d70ddfa97de3")
    );

    assert_eq!(tempo_calls(&tx), [tempo_call(Address::ZERO, Bytes::new())]);
    let signed = tx.as_aa().unwrap();
    let aa = signed.tx();
    assert_eq!(aa.nonce_key, U256::MAX);
    assert_eq!(aa.valid_after.map(|v| v.get()), Some(949691873));
    assert_eq!(aa.valid_before.map(|v| v.get()), Some(1790811579));
    let TempoSignature::Keychain(keychain) = signed.signature() else {
        panic!("expected keychain")
    };
    assert_eq!(keychain.user_address, sender);
    assert_eq!(keychain.key_id(&signed.signature_hash()).unwrap(), key_id);
    let key_authorization = aa.key_authorization.as_ref().unwrap();
    assert_eq!(key_authorization.key_id, key_id);
    assert_eq!(key_authorization.recover_signer().unwrap(), sender);
}

#[test]
fn from_any_rpc_transaction_for_captured_authorization_list_tempo_aa() {
    let tx = captured_tempo_aa(include_str!("../../test-data/tempo-aa-authorization-list.json"));
    let sender = address!("0xd410bcea80de9214e0e49df7d19c4c5e3db60f2a");
    assert_eq!(tx.signer(), sender);
    assert_eq!(tx.nonce(), 0);
    assert_eq!(tx.gas_limit(), 2000000);
    assert_eq!(tx.chain_id(), Some(42431));
    assert_eq!(
        tx.evm_tx().fee_token(),
        Some(address!("0x20c0000000000000000000000000000000000000"))
    );
    assert_eq!(tx.fee_payer().unwrap(), sender);
    assert_eq!(
        tx.execution_context(),
        tempo_evm::ExecutionContext::Transaction {
            tx_hash: b256!("0xfff5a6fa344fa9d6d7410374f40b6f711735500892cccdf480670fd7c5adcf93")
        }
    );

    let call = tempo_call(address!("0xa98d41b22c17ae4f4a94420a29a3095464c037e3"), Bytes::new());
    assert_eq!(tempo_calls(&tx), [call.clone(), call]);
    let aa = tx.as_aa().unwrap().tx();
    assert_eq!(aa.nonce_key, U256::ZERO);
    // Secp256k1, P256 and WebAuthn authorizations, in that order.
    let delegate = address!("0xaaaaaaaa00000000000000000000000000000000");
    assert_eq!(
        aa.tempo_authorization_list
            .iter()
            .map(|auth| (auth.address, auth.recover_authority().ok()))
            .collect::<Vec<_>>(),
        [
            (delegate, Some(address!("0xd9aa283bc5643587f9623a0e9683df78588404a8"))),
            (delegate, Some(address!("0x883b644ccaa219845187fd0932a8ef6e7d484bd6"))),
            (delegate, Some(address!("0x732c32ec8e029d8989b9d1db9914376b17e20676"))),
        ]
    );
}

#[test]
fn from_any_rpc_transaction_for_tempo_aa_without_signature_errors() {
    let mut json: serde_json::Value =
        serde_json::from_str(include_str!("../../test-data/tempo-aa-sponsored-batch.json"))
            .unwrap();
    json.as_object_mut().unwrap().remove("signature");
    let any_tx: AnyRpcTransaction = serde_json::from_value(json).unwrap();

    let err = TypesFor::<crate::evm::TempoEvmNetwork>::tx_from_any_rpc(&any_tx).unwrap_err();
    assert_eq!(err.to_string(), "cannot decode Tempo AA transaction: missing field `signature`");
}

#[cfg(feature = "monad")]
#[test]
fn monad_fork_refresh_retains_originals_for_later_reserve_reads() {
    let address = Address::with_last_byte(0xA1);
    let factory = monad_evm2::MonadEvmFactory;
    let spec = monad_evm2::MonadHardfork::default();
    let env = EvmEnv::new(spec, factory.version(spec, 1), Default::default());
    let mut evm = FoundryEvmFactory::create_evm(&factory, db_with(&[(address, 2 * ETHER)], 0), env);
    let original = alloy_primitives::map::AddressMap::from_iter([(
        address,
        Some(AccountInfo::default().with_balance(U256::from(12 * ETHER))),
    )]);

    // The account need not have been tracked before the fork switch.
    monad_evm2::MonadEvmTypes::refresh_switched_transaction(&mut evm, &original);
    for _ in 0..2 {
        let view = monad_evm2::reserve_balance::reserve_account(&mut evm, address).unwrap();
        assert_eq!(view.balance, U256::from(2 * ETHER));
        assert_eq!(view.original_balance, U256::from(12 * ETHER));
    }

    // An explicit state refresh starts a new baseline for cheatcode writes.
    monad_evm2::MonadEvmTypes::refresh_transaction(&mut evm);
    let view = monad_evm2::reserve_balance::reserve_account(&mut evm, address).unwrap();
    assert_eq!(view.original_balance, U256::from(2 * ETHER));
}
