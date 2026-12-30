use super::*;
use crate::{
    eth::{EthApi, backend::db::BlockchainDbMeta},
    spawn,
};
use alloy_network::TransactionBuilder;
use alloy_provider::Provider;
use alloy_rpc_types::Block;
use futures::StreamExt;
use std::task::{Context, Wake, Waker};
use tempfile::tempdir;

#[cfg(not(feature = "base"))]
use evm2::bytecode::Bytecode;

#[cfg(any(feature = "base", feature = "monad"))]
use foundry_evm_traces::CallTraceDecoderBuilder;

fn test_cache_db(root: &Path) -> (BlockchainDb, PathBuf) {
    let cache_path = root.join("1/storage.json");
    let db = BlockchainDb::new(BlockchainDbMeta::default(), Some(cache_path.clone()));
    db.block_hashes().write().insert(U256::ZERO, B256::repeat_byte(0x11));
    db.cache().flush();
    (db, cache_path)
}

#[test]
fn arbitrum_transaction_replay_uses_l1_block_number() {
    let header = AnyHeader { number: 75_219_831, ..Default::default() };
    let mut block = AnyRpcBlock::new(
        Block::new(
            AnyRpcHeader::from_sealed(header.seal(B256::ZERO)),
            BlockTransactions::Full(Vec::new()),
        )
        .into(),
    );
    block.other.insert("l1BlockNumber".to_string(), serde_json::json!("0x10276d3"));

    assert_eq!(arbitrum_replay_block_number(&block), U256::from(16_938_707));
}

#[cfg(all(feature = "base", feature = "optimism"))]
#[tokio::test(flavor = "multi_thread")]
async fn optimism_fork_uses_optimism_schedule_for_base_headers() {
    let timestamp = 1_710_374_401;
    let (_, origin) = spawn(
        NodeConfig::test_base()
            .with_hardfork(Some(BaseUpgrade::Ecotone.into()))
            .with_genesis_timestamp(Some(timestamp)),
    )
    .await;
    let (api, _) = spawn(
        NodeConfig::test()
            .with_networks(NetworkConfigs::with_optimism())
            .with_eth_rpc_url(Some(origin.http_endpoint())),
    )
    .await;

    assert!(api.backend.is_optimism());
    assert_eq!(api.backend.hardfork(), OpHardfork::Ecotone.into());
    assert!(
        !api.backend
            .is_optimism_jovian_at_header(&Header { timestamp, ..Default::default() }, None)
    );
}

#[tokio::test]
async fn reject_block_height_overflow() {
    let config = NodeConfig::test().with_genesis_block_number(Some(u64::MAX - 1));
    let (api, _handle) = spawn(config).await;
    let backend = &api.backend;
    let pending = backend.pending_block(Vec::new()).await.unwrap();
    assert_eq!(pending.block.header.number, u64::MAX);
    let mined = backend.mine_block(Vec::new()).await.unwrap();
    assert_eq!(mined.block_number, u64::MAX);
    let hash = backend.best_hash();

    assert!(matches!(
        backend.pending_block(Vec::new()).await,
        Err(BlockchainError::Internal(message)) if message == "block height overflow"
    ));
    assert!(matches!(
        backend.mine_block(Vec::new()).await,
        Err(BlockchainError::Internal(message)) if message == "block height overflow"
    ));
    let request = WithOtherFields::new(TransactionRequest::default().to(Address::ZERO));
    assert!(matches!(
        api.estimate_gas(request.clone(), None, EvmOverrides::default()).await,
        Err(BlockchainError::Internal(message)) if message == "block height overflow"
    ));
    assert!(matches!(
        api.call(request, Some(BlockId::pending()), EvmOverrides::default()).await,
        Err(BlockchainError::Internal(message)) if message == "block height overflow"
    ));
    assert_eq!(backend.best_number(), u64::MAX);
    assert_eq!(backend.best_hash(), hash);
}

#[tokio::test]
async fn fork_arbitrum_transaction_replay_preserves_rpc_block_number() {
    const GENESIS_BLOCK: u64 = 101;
    const L1_BLOCK: u64 = 10;
    const REPLAY_BLOCK: u64 = GENESIS_BLOCK + 1;

    let config = || {
        NodeConfig::test()
            .with_chain_id(Some(NamedChain::Arbitrum as u64))
            .with_genesis_block_number(Some(GENESIS_BLOCK))
    };
    let (_source_api, source_handle) = spawn(config()).await;
    let source_provider = source_handle.http_provider();
    let sender = source_provider.get_accounts().await.unwrap()[0];
    let receipt = source_provider
        .send_transaction(WithOtherFields::new(
            TransactionRequest::default()
                .with_from(sender)
                .with_to(arbitrum::ARB_SYS_ADDRESS)
                .with_input(Bytes::from(arbitrum::ARB_BLOCK_NUMBER_SELECTOR)),
        ))
        .await
        .unwrap()
        .get_receipt()
        .await
        .unwrap();
    let mut source_block = source_provider
        .get_block_by_hash(receipt.block_hash.unwrap())
        .full()
        .await
        .unwrap()
        .unwrap();
    source_block
        .other
        .insert("l1BlockNumber".to_string(), serde_json::json!(format!("0x{L1_BLOCK:x}")));

    let (replay_api, _replay_handle) = spawn(config()).await;
    replay_api
        .backend
        .apply_fork_transaction_replay(ForkTransactionReplay { source_block, target_index: 0 })
        .await
        .unwrap();

    let expected = arbitrum::arb_block_number_output(REPLAY_BLOCK);
    let replayed = replay_api.backend.mined_transaction_receipt(receipt.transaction_hash).unwrap();
    assert_eq!(replayed.out.unwrap(), expected);
    assert_eq!(replay_api.block_number().unwrap(), U256::from(REPLAY_BLOCK));

    let output = replay_api
        .call(
            WithOtherFields::new(
                TransactionRequest::default()
                    .with_to(arbitrum::ARB_SYS_ADDRESS)
                    .with_input(Bytes::from(arbitrum::ARB_BLOCK_NUMBER_SELECTOR)),
            ),
            None,
            EvmOverrides::default(),
        )
        .await
        .unwrap();
    assert_eq!(output, expected);
}

fn test_endpoint_identity(
    hardfork: Option<FoundryHardfork>,
    instance_id: Option<B256>,
) -> super::ForkEndpointIdentity {
    super::ForkEndpointIdentity {
        execution_chain_id: 1,
        source_chain_id: 1,
        network: None,
        network_profile: None,
        hardfork,
        blob_params: None,
        instance_id,
        source_fork_block_number: None,
        source_fork_block_hash: None,
    }
}

/// Pauses mining after its database commit until the returned hook is resumed.
fn install_mining_commit_hook(api: &EthApi<FoundryNetwork>) -> MiningCommitHook {
    let hook =
        MiningCommitHook { reached: Arc::new(Notify::new()), resume: Arc::new(Notify::new()) };
    *api.backend.mining_commit_hook.lock() = Some(hook.clone());
    hook
}

/// Sends `tx`, mines a block and asserts it holds the transaction.
async fn assert_mines(api: &EthApi<FoundryNetwork>, tx: WithOtherFields<TransactionRequest>) {
    let hash = api.send_transaction(tx).await.unwrap();
    api.mine_one().await.unwrap();
    assert!(api.transaction_receipt(hash).await.unwrap().is_some());
}

#[tokio::test]
async fn eip3607_is_opt_in_until_impersonation() {
    for enabled in [false, true] {
        let (api, _handle) = spawn(NodeConfig::test().with_eip3607(enabled)).await;
        let env = api.backend.evm_env();
        assert_eq!(env.read().cfg_env.disable_eip3607, !enabled);
        let sender = Address::random();
        assert!(!api.backend.impersonate(sender));
        assert!(env.read().cfg_env.disable_eip3607);

        api.anvil_reset(None).await.unwrap();
        assert!(env.read().cfg_env.disable_eip3607);
        assert!(api.backend.impersonate(sender));

        api.backend.stop_impersonating(sender);
        api.backend.auto_impersonate_account(true);
        api.anvil_reset(None).await.unwrap();
        assert_eq!(env.read().cfg_env.disable_eip3607, !enabled);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn eip3607_impersonation_during_mining() {
    let config = NodeConfig::test().with_eip3607(true).with_no_mining(true);
    let (api, _handle) = spawn(config).await;
    let sender = Address::random();
    api.anvil_set_code(sender, vec![0x00].into()).await.unwrap();
    api.anvil_set_balance(sender, U256::from(u64::MAX)).await.unwrap();

    let hook = install_mining_commit_hook(&api);
    let mining_api = api.clone();
    let mining = tokio::spawn(async move { mining_api.mine_one().await });
    hook.reached.notified().await;
    api.backend.impersonate(sender);
    hook.resume.notify_one();
    mining.await.unwrap().unwrap();
    *api.backend.mining_commit_hook.lock() = None;

    let tx = TransactionRequest::default().from(sender).to(Address::random());
    assert_mines(&api, WithOtherFields::new(tx)).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn setters_during_mining_apply_to_next_block() {
    let (api, _handle) = spawn(NodeConfig::test().with_no_mining(true)).await;
    let coinbase = Address::repeat_byte(0x42);
    let gas_limit = 12_345_678;
    let base_fee = 7_000_000_000;

    let hook = install_mining_commit_hook(&api);
    let mining_api = api.clone();
    let mining = tokio::spawn(async move { mining_api.mine_one().await });
    hook.reached.notified().await;
    api.anvil_set_coinbase(coinbase).await.unwrap();
    api.evm_set_block_gas_limit(U256::from(gas_limit)).unwrap();
    api.anvil_set_chain_id(4242).await.unwrap();
    // The base fee setter waits for the block that is being mined.
    let mut set_base_fee =
        Box::pin(api.anvil_set_next_block_base_fee_per_gas(U256::from(base_fee)));
    assert!(futures::poll!(set_base_fee.as_mut()).is_pending());
    hook.resume.notify_one();
    mining.await.unwrap().unwrap();
    *api.backend.mining_commit_hook.lock() = None;
    set_base_fee.await.unwrap();

    api.mine_one().await.unwrap();
    let block = api.block_by_number(BlockNumber::Latest).await.unwrap().unwrap();
    assert_eq!(
        (block.header.beneficiary, block.header.gas_limit, block.header.base_fee_per_gas),
        (coinbase, gas_limit, Some(base_fee))
    );
    assert_eq!(api.chain_id(), 4242);
}

#[tokio::test(flavor = "multi_thread")]
async fn eip3607_fork_reset_uses_current_impersonation() {
    let (_, origin) = spawn(NodeConfig::test()).await;
    let (api, _handle) = spawn(NodeConfig::test().with_eip3607(true)).await;
    let sender = Address::random();
    let fork = Forking { json_rpc_url: Some(origin.http_endpoint()), block_number: None };
    let staged = api.backend.prepare_fork_reset(fork.clone(), api.instance_id()).await.unwrap();
    api.backend.impersonate(sender);
    {
        let _mining = api.backend.lock_mining().await;
        api.backend.commit_fork_reset(staged).await.unwrap();
    }
    assert!(api.backend.evm_env().read().cfg_env.disable_eip3607);

    api.backend.stop_impersonating(sender);
    api.anvil_reset(Some(fork)).await.unwrap();
    assert!(!api.backend.evm_env().read().cfg_env.disable_eip3607);
}

#[tokio::test]
async fn eip3607_checks_sends_but_allows_contract_calls() {
    // Existing delegations work even before Prague enables new authorizations.
    let config = NodeConfig::test()
        .with_hardfork(Some(EthereumHardfork::Cancun.into()))
        .with_eip3607(true)
        .with_no_mining(true);
    let (api, handle) = spawn(config).await;
    let sender = handle.dev_wallets().next().unwrap().address();
    let tx = WithOtherFields::new(TransactionRequest::default().from(sender).to(Address::random()));
    api.anvil_set_code(sender, vec![0x00].into()).await.unwrap();

    api.call(tx.clone(), None, Default::default()).await.unwrap();
    api.estimate_gas(tx.clone(), None, Default::default()).await.unwrap();
    api.create_access_list(tx.clone(), None, None).await.unwrap();
    api.debug_trace_call(tx.clone(), None, Default::default()).await.unwrap();
    let err = api.send_transaction(tx.clone()).await.unwrap_err();
    assert_eq!(err.to_string(), "sender not an eoa");

    let delegation = Bytecode::new_eip7702(Address::random()).original_bytes();
    api.anvil_set_code(sender, delegation).await.unwrap();
    assert_mines(&api, tx).await;
}

#[tokio::test]
async fn eip3607_mines_impersonated_contract_after_reset() {
    let config = NodeConfig::test().with_eip3607(true).with_no_mining(true);
    let (api, _handle) = spawn(config).await;
    let sender = Address::random();
    api.anvil_impersonate_account(sender).await.unwrap();
    api.anvil_reset(None).await.unwrap();

    api.anvil_set_code(sender, vec![0x00].into()).await.unwrap();
    api.anvil_set_balance(sender, U256::from(u64::MAX)).await.unwrap();
    let tx = TransactionRequest::default().from(sender).to(Address::random());
    assert_mines(&api, WithOtherFields::new(tx)).await;
}

#[tokio::test]
async fn missing_snapshot_block_does_not_change_head() {
    let (api, _handle) = spawn(NodeConfig::test()).await;
    let snapshot_hash = api.backend.best_hash();
    let snapshot = api.backend.create_state_snapshot().await;
    api.mine_one().await.unwrap();
    let best_number = api.backend.best_number();
    let best_hash = api.backend.best_hash();
    let head_wall_time = api.backend.time().last_block_wall_time();

    api.backend.blockchain.storage.write().blocks.remove(&snapshot_hash);
    let err = api.backend.revert_state_snapshot(snapshot).await.unwrap_err();

    assert!(matches!(err, super::BlockchainError::BlockNotFound));
    assert_eq!(api.backend.best_number(), best_number);
    assert_eq!(api.backend.best_hash(), best_hash);
    assert_eq!(api.backend.time().last_block_wall_time(), head_wall_time);
}

#[tokio::test(flavor = "multi_thread")]
async fn live_execution_snapshot_is_coherent_during_mining() {
    let (api, handle) = spawn(NodeConfig::test().with_no_mining(true)).await;
    let sender = handle.dev_wallets().next().unwrap().address();
    let recipient = Address::repeat_byte(0x11);
    let contract = Address::repeat_byte(0x22);

    // Return the recipient balance followed by NUMBER. At block 0 both are zero; at block 1,
    // after the queued transfer is mined, both are one.
    let mut code = vec![0x73];
    code.extend_from_slice(recipient.as_slice());
    code.extend_from_slice(&[
        0x31, 0x60, 0x00, 0x52, 0x43, 0x60, 0x20, 0x52, 0x60, 0x40, 0x60, 0x00, 0xf3,
    ]);
    api.anvil_set_code(contract, code.into()).await.unwrap();
    api.send_transaction(WithOtherFields::new(
        TransactionRequest::default().from(sender).to(recipient).value(U256::ONE),
    ))
    .await
    .unwrap();

    let resolved_head = api.backend.best_number();
    let db_guard = api.backend.db.write().await;

    // Polling while holding the database makes the lock queue deterministic: mining owns the
    // first waiter and the call that already resolved `latest` owns the second.
    let mining_api = api.clone();
    let mut mining = Box::pin(async move { mining_api.mine_one().await });
    assert!(futures::poll!(mining.as_mut()).is_pending());

    let request = WithOtherFields::new(TransactionRequest::default().to(contract));
    let mut call = Box::pin(api.backend.call(
        request,
        FeeDetails::zero(),
        Some(BlockRequest::Number(resolved_head)),
        EvmOverrides::default(),
    ));
    assert!(futures::poll!(call.as_mut()).is_pending());

    let mut pending_block = Box::pin(api.backend.pending_block(Vec::new()));
    assert!(futures::poll!(pending_block.as_mut()).is_pending());

    let mut state = Box::pin(api.serialized_state(false));
    assert!(futures::poll!(state.as_mut()).is_pending());

    // Pause mining after the database commit but before canonical publication without locking
    // storage, so an incorrectly unblocked pending reader can observe the old parent.
    let hook = install_mining_commit_hook(&api);
    drop(db_guard);
    let mining = tokio::spawn(mining);
    hook.reached.notified().await;

    // Mining retains the database write lock while waiting to publish the canonical head, so
    // neither a live call nor a pending block can observe the partially published snapshot.
    assert!(futures::poll!(call.as_mut()).is_pending());
    assert!(futures::poll!(pending_block.as_mut()).is_pending());
    assert!(futures::poll!(state.as_mut()).is_pending());

    hook.resume.notify_one();
    mining.await.unwrap().unwrap();

    let CallOutcome { exit, output, .. } = call.await.unwrap();
    let pending_block = pending_block.await.unwrap();
    let state = state.await.unwrap();

    assert_eq!(state.accounts[&recipient].balance, U256::ONE);
    assert_eq!(state.block.unwrap().number, U256::ONE);
    assert_eq!(state.best_block_number, Some(1));

    assert_eq!(exit, InstrStop::Return);
    assert_eq!(output.len(), 64);
    let balance = U256::from_be_slice(&output[..32]);
    let block_number = U256::from_be_slice(&output[32..]);
    // The call requested block 0, so it sees block 0's balance and number.
    assert_eq!((balance, block_number), (U256::ZERO, U256::ZERO));

    assert_eq!(pending_block.block.header.number, api.backend.best_number() + 1);
    assert_eq!(pending_block.block.header.parent_hash, api.backend.best_hash());
    assert_eq!(pending_block.block.header.base_fee_per_gas, Some(875_175_000));
}

/// Reads the recipient balance at head block 0 while block 1, which funds it, is being mined.
async fn read_head_balance_while_mining(config: NodeConfig) -> U256 {
    let (api, handle) = spawn(config.with_no_mining(true)).await;
    let sender = handle.dev_wallets().next().unwrap().address();
    let recipient = Address::repeat_byte(0x11);
    api.send_transaction(WithOtherFields::new(
        TransactionRequest::default().from(sender).to(recipient).value(U256::from(1)),
    ))
    .await
    .unwrap();

    // Pause mining after the next block's state is committed while it still holds the
    // database write lock and before it publishes the new head.
    let hook = install_mining_commit_hook(&api);
    let mining_api = api.clone();
    let mining = tokio::spawn(async move { mining_api.mine_one().await });
    hook.reached.notified().await;

    // The read names the current head, block 0, and queues behind the miner's write lock.
    let head = api.backend.best_number();
    assert_eq!(head, 0);
    let mut balance =
        Box::pin(api.backend.get_balance(recipient, Some(BlockRequest::Number(head))));
    assert!(futures::poll!(balance.as_mut()).is_pending());

    hook.resume.notify_one();
    mining.await.unwrap().unwrap();
    assert_eq!(api.backend.best_number(), 1);

    balance.await.unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn head_number_read_waiting_on_mining_keeps_requested_state() {
    // The read must be answered from block 0, not from block 1 mined while it waited.
    assert_eq!(read_head_balance_while_mining(NodeConfig::test()).await, U256::ZERO);
}

#[tokio::test(flavor = "multi_thread")]
async fn head_number_read_waiting_on_mining_without_history_reads_live_state() {
    // Without state history block 0's state is gone, so the read is served from the live state
    // instead of failing.
    let config = NodeConfig::test().set_pruned_history(Some(None));
    assert_eq!(read_head_balance_while_mining(config).await, U256::from(1));
}

struct CacheFlushingDb(BlockchainDb);

impl Drop for CacheFlushingDb {
    fn drop(&mut self) {
        self.0.block_hashes().write().insert(U256::ONE, B256::repeat_byte(0x22));
        self.0.cache().flush();
    }
}

#[test]
fn staged_fork_cache_lease_waits_for_last_owner() {
    let root = tempdir().unwrap();
    let (db, cache_path) = test_cache_db(root.path());
    let sibling_cache_path = cache_path.with_file_name("storage-sibling.json");
    std::fs::write(&sibling_cache_path, b"sibling").unwrap();
    let lease = StagedForkCacheLease::for_db(&db);
    let last_user = lease.clone();

    lease.rollback().unwrap();
    assert!(!db.block_hashes().read().is_empty());
    drop(lease);
    assert!(!db.block_hashes().read().is_empty());

    drop(last_user);
    assert!(db.block_hashes().read().is_empty());
    assert!(!cache_path.exists());
    assert!(sibling_cache_path.exists());
}

#[tokio::test]
async fn staged_fork_cache_lease_survives_task_cancellation() {
    let root = tempdir().unwrap();
    let (cache_db, cache_path) = test_cache_db(root.path());
    let lease = StagedForkCacheLease::for_db(&cache_db);
    let db = Arc::new(tokio::sync::RwLock::new(CacheFlushingDb(cache_db.clone())));
    let task_user = StagedForkDbUser { db: Some(Arc::clone(&db)), cache_lease: lease.clone() };
    drop(db);
    let task = tokio::spawn(async move {
        let _db = task_user.db().read().await;
        std::future::pending::<()>().await;
    });
    tokio::task::yield_now().await;

    // Precise closure capture must not detach the lease from the task's database handle.
    assert_eq!(Arc::strong_count(lease.0.as_ref().unwrap()), 2);
    lease.rollback().unwrap();
    drop(lease);

    task.abort();
    assert!(task.await.unwrap_err().is_cancelled());

    assert!(cache_db.block_hashes().read().is_empty());
    assert!(!cache_path.exists());
}

#[test]
fn staged_fork_cache_lease_disarm_preserves_committed_cache() {
    let root = tempdir().unwrap();
    let (db, cache_path) = test_cache_db(root.path());
    let lease = StagedForkCacheLease::for_db(&db);

    lease.disarm();
    drop(lease);

    assert!(!db.block_hashes().read().is_empty());
    assert!(cache_path.exists());
}

#[test]
fn fork_cache_namespace_preserves_sibling_endpoints() {
    let root = tempdir().unwrap();
    let target_file = "storage-target.json";
    let sibling_file = "storage-sibling.json";
    let regular_cache_entry = root.path().join("latest.json");
    std::fs::write(&regular_cache_entry, b"ordinary RPC cache entry").unwrap();
    for block in ["1", "2"] {
        let block_dir = root.path().join(block);
        std::fs::create_dir_all(&block_dir).unwrap();
        std::fs::write(block_dir.join(target_file), b"target").unwrap();
        std::fs::write(block_dir.join(sibling_file), b"sibling").unwrap();
    }
    let namespace = ForkCacheNamespace {
        chain_cache_dir: root.path().to_path_buf(),
        file_name: target_file.to_string(),
    };

    namespace.invalidate().unwrap();

    for block in ["1", "2"] {
        let block_dir = root.path().join(block);
        assert!(!block_dir.join(target_file).exists());
        assert!(block_dir.join(sibling_file).exists());
    }
    assert!(regular_cache_entry.exists());
}

fn startup_fork_cache_user(db: &BlockchainDb) -> StagedForkDbUser<CacheFlushingDb> {
    StagedForkDbUser {
        db: Some(Arc::new(AsyncRwLock::new(CacheFlushingDb(db.clone())))),
        cache_lease: StagedForkCacheLease::for_db(db),
    }
}

#[test]
fn startup_fork_cache_user_rolls_back_after_database_flush() {
    let root = tempdir().unwrap();
    let (cache_db, cache_path) = test_cache_db(root.path());
    drop(startup_fork_cache_user(&cache_db));

    assert!(cache_db.block_hashes().read().is_empty());
    assert!(!cache_path.exists());
}

#[test]
fn startup_fork_cache_user_preserves_cache_after_commit() {
    let root = tempdir().unwrap();
    let (cache_db, cache_path) = test_cache_db(root.path());
    let user = startup_fork_cache_user(&cache_db);
    user.cache_lease.disarm();

    drop(user);

    assert_eq!(cache_db.block_hashes().read().get(&U256::ONE), Some(&B256::repeat_byte(0x22)));
    assert!(cache_path.exists());
}

#[test]
fn fork_cache_source_invalidates_only_same_url_authoritative_replacements() {
    let anonymous = test_endpoint_identity(None, None);
    let anonymous_source =
        ForkCacheSource { rpc_url: "http://localhost".to_string(), endpoint_identity: anonymous };
    let mut changed_anonymous = anonymous;
    changed_anonymous.source_chain_id = 2;

    assert!(
        !anonymous_source
            .authoritative_identity_changed_at_same_url("http://localhost", changed_anonymous)
    );
    assert!(
        !anonymous_source.authoritative_identity_changed_at_same_url("http://mirror", anonymous)
    );

    let hardfork = Some(FoundryHardfork::Ethereum(EthereumHardfork::Prague));
    let authoritative = test_endpoint_identity(hardfork, Some(B256::repeat_byte(0x22)));
    let authoritative_source = ForkCacheSource {
        rpc_url: "http://localhost".to_string(),
        endpoint_identity: authoritative,
    };
    let replacement = test_endpoint_identity(hardfork, Some(B256::repeat_byte(0x33)));

    assert!(
        !authoritative_source
            .authoritative_identity_changed_at_same_url("http://localhost", authoritative)
    );
    assert!(
        authoritative_source
            .authoritative_identity_changed_at_same_url("http://localhost", replacement)
    );
    assert!(
        anonymous_source
            .authoritative_identity_changed_at_same_url("http://localhost", authoritative)
    );
    assert!(
        authoritative_source
            .authoritative_identity_changed_at_same_url("http://localhost", anonymous)
    );
}

#[tokio::test]
async fn test_deterministic_block_mining() {
    // Two backends with the same initial conditions mine blocks with the same hashes.
    let config = || NodeConfig::test().with_genesis_timestamp(1743944919u64.into());
    let (api_a, _handle_a) = spawn(config()).await;
    let (api_b, _handle_b) = spawn(config()).await;

    let mut hashes = Vec::new();
    for round in 1..=2 {
        let outcome_a = api_a.backend.mine_block(vec![]).await.unwrap();
        let outcome_b = api_b.backend.mine_block(vec![]).await.unwrap();
        assert_eq!(outcome_a.block_number, outcome_b.block_number, "block {round}");

        let block_a = api_a.block_by_number(outcome_a.block_number.into()).await.unwrap().unwrap();
        let block_b = api_b.block_by_number(outcome_b.block_number.into()).await.unwrap().unwrap();
        assert_eq!(
            block_a.header.hash, block_b.header.hash,
            "Block {round} hashes should be deterministic. Got {} vs {}",
            block_a.header.hash, block_b.header.hash
        );
        hashes.push(block_a.header.hash);
    }

    // Ensure the blocks are different (sanity check)
    assert_ne!(hashes[0], hashes[1], "Different blocks should have different hashes");
}

#[cfg(feature = "monad")]
fn monad_nine() -> NodeConfig {
    NodeConfig::test_monad()
        .with_hardfork(Some(foundry_evm_hardforks::MonadHardfork::MonadNine.into()))
}

/// Sends one wei from `from` to `to` and waits for the receipt.
#[cfg(feature = "monad")]
async fn monad_transfer(
    provider: &foundry_common::provider::RetryProvider,
    from: Address,
    to: Address,
    nonce: Option<u64>,
) -> alloy_network::AnyTransactionReceipt {
    let mut tx = alloy_rpc_types::TransactionRequest::default().with_from(from).with_to(to);
    if let Some(nonce) = nonce {
        tx = tx.with_nonce(nonce);
    }
    let tx = tx.with_value(U256::ONE);
    provider.send_transaction(tx.into()).await.unwrap().get_receipt().await.unwrap()
}

#[cfg(feature = "monad")]
#[tokio::test]
async fn monad_load_state_rebuilds_participant_cache() {
    let (api, handle) = spawn(monad_nine()).await;
    let provider = handle.http_provider();
    let accounts = provider.get_accounts().await.unwrap();
    let sender = accounts[0];

    let receipt = monad_transfer(&provider, sender, accounts[1], None).await;
    let block_hash = receipt.block_hash.unwrap();
    let state = api.serialized_state(false).await.unwrap();

    let (loaded_api, _handle) = spawn(monad_nine()).await;
    loaded_api.backend.load_state(state).await.unwrap();

    let storage = loaded_api.backend.blockchain.storage.read();
    let participants = storage.monad_block_participants.get(&block_hash).unwrap();
    assert!(participants.contains(&sender));
}

#[cfg(feature = "monad")]
#[tokio::test]
async fn monad_load_state_restores_pruned_participant_cache() {
    let config = || monad_nine().with_transaction_block_keeper(Some(1usize));
    let (api, handle) = spawn(config()).await;
    let provider = handle.http_provider();
    let accounts = provider.get_accounts().await.unwrap();
    let sender = accounts[0];

    let first_receipt = monad_transfer(&provider, sender, accounts[1], None).await;
    let second_receipt = monad_transfer(&provider, sender, accounts[1], None).await;
    let first_block_hash = first_receipt.block_hash.unwrap();
    let second_block_hash = second_receipt.block_hash.unwrap();

    {
        let storage = api.backend.blockchain.storage.read();
        let first_block = storage.blocks.get(&first_block_hash).unwrap();
        assert!(first_block.body.transactions.is_empty());
        assert_ne!(
            first_block.header.transactions_root(),
            alloy_consensus::constants::EMPTY_ROOT_HASH
        );
        assert!(storage.monad_block_participants[&first_block_hash].contains(&sender));
        assert!(!storage.blocks[&second_block_hash].body.transactions.is_empty());
    }

    let state = api.serialized_state(false).await.unwrap();
    assert!(state.monad_block_participants[&first_block_hash].contains(&sender));
    assert_eq!(state.monad_block_participants.len(), 2);
    assert!(state.monad_block_participants[&second_block_hash].contains(&sender));

    let (loaded_api, _handle) = spawn(config()).await;
    loaded_api.backend.load_state(state).await.unwrap();

    {
        let storage = loaded_api.backend.blockchain.storage.read();
        assert!(storage.monad_block_participants[&first_block_hash].contains(&sender));
        assert!(storage.monad_block_participants[&second_block_hash].contains(&sender));
    }

    let outcome = loaded_api.backend.mine_block(vec![]).await.unwrap();
    assert_eq!(outcome.block_number, 3);
}

#[cfg(feature = "monad")]
#[tokio::test]
async fn monad_load_state_rejection_is_atomic() {
    let config = || monad_nine().with_transaction_block_keeper(Some(1usize));
    let (source_api, source_handle) = spawn(config()).await;
    let source_provider = source_handle.http_provider();
    let accounts = source_provider.get_accounts().await.unwrap();
    let sentinel = alloy_primitives::Address::repeat_byte(0x77);

    source_api.anvil_set_balance(sentinel, U256::from(123)).await.unwrap();
    for nonce in 0..2 {
        monad_transfer(&source_provider, accounts[0], accounts[1], Some(nonce)).await;
    }

    let mut invalid_state = source_api.serialized_state(false).await.unwrap();
    let pruned_block_hash = invalid_state
        .blocks
        .iter()
        .find(|block| {
            block.transactions.is_empty()
                && block.header.transactions_root() != alloy_consensus::constants::EMPTY_ROOT_HASH
        })
        .unwrap()
        .header
        .hash_slow();
    assert!(invalid_state.monad_block_participants.remove(&pruned_block_hash).is_some());

    let (target_api, _handle) = spawn(config()).await;
    target_api.anvil_set_balance(sentinel, U256::from(7)).await.unwrap();
    target_api.mine_one().await.unwrap();
    let original_best_hash = target_api.backend.best_hash();
    let original_best_number = target_api.backend.best_number();
    let original_block_env = target_api.backend.evm_env.read().block_env.clone();
    let original_balance = target_api.backend.current_balance(sentinel).await.unwrap();

    let err = target_api.backend.load_state(invalid_state).await.unwrap_err();
    assert!(matches!(err, super::BlockchainError::DataUnavailable));
    assert_eq!(target_api.backend.best_hash(), original_best_hash);
    assert_eq!(target_api.backend.best_number(), original_best_number);
    assert_eq!(target_api.backend.evm_env.read().block_env, original_block_env);
    assert_eq!(target_api.backend.current_balance(sentinel).await.unwrap(), original_balance);

    let outcome = target_api.backend.mine_block(vec![]).await.unwrap();
    assert_eq!(outcome.block_number, original_best_number + 1);
}

#[tokio::test]
async fn trace_decoder_follows_executed_hardfork_for_cross_namespace_override() {
    let (api, _) = spawn(
        NodeConfig::test_tempo()
            .with_hardfork(Some(FoundryHardfork::Ethereum(EthereumHardfork::Prague))),
    )
    .await;

    let decoder = api.backend.call_trace_decoder();
    assert_eq!(decoder.hardfork(), Some(FoundryHardfork::Tempo(api.backend.tempo_hardfork())));
    // The refresh compares the same coerced value, so repeated calls stay stable.
    assert!(Arc::ptr_eq(&decoder, &api.backend.call_trace_decoder()));
}

/// Spawns `config`, plants a decoder built for the `stale` hardfork and returns the decoder the
/// backend hands out afterwards.
#[cfg(any(feature = "base", feature = "monad"))]
async fn refreshed_trace_decoder(
    config: NodeConfig,
    stale: FoundryHardfork,
) -> Arc<CallTraceDecoder> {
    let (api, _) = spawn(config).await;
    let stale = CallTraceDecoderBuilder::new().with_hardfork(Some(stale)).build();
    *api.backend.call_trace_decoder.write() = Arc::new(stale);
    api.backend.call_trace_decoder()
}

#[cfg(feature = "monad")]
#[tokio::test]
async fn monad_trace_decoder_follows_resolved_hardfork() {
    use foundry_evm_hardforks::MonadHardfork::{MonadEight, MonadNine};

    let config = |hardfork: FoundryHardfork| NodeConfig::test_monad().with_hardfork(Some(hardfork));
    let decoder = refreshed_trace_decoder(config(MonadEight.into()), MonadNine.into()).await;
    assert_eq!(decoder.hardfork(), Some(MonadEight.into()));
    assert!(!decoder.labels.contains_key(&monad_evm2::reserve_balance::RESERVE_BALANCE_ADDRESS));

    let decoder = refreshed_trace_decoder(config(MonadNine.into()), MonadEight.into()).await;
    assert_eq!(decoder.hardfork(), Some(MonadNine.into()));
    assert_eq!(
        decoder
            .labels
            .get(&monad_evm2::reserve_balance::RESERVE_BALANCE_ADDRESS)
            .map(String::as_str),
        Some("ReserveBalance")
    );
}

#[cfg(feature = "base")]
#[tokio::test]
async fn base_trace_decoder_follows_resolved_upgrade() {
    let config = |upgrade: BaseUpgrade| NodeConfig::test_base().with_hardfork(Some(upgrade.into()));
    let decoder =
        refreshed_trace_decoder(config(BaseUpgrade::Azul), BaseUpgrade::Beryl.into()).await;
    assert_eq!(decoder.hardfork(), Some(BaseUpgrade::Azul.into()));
    assert!(!decoder.labels.values().any(|label| label == "B20Factory"));
    assert!(!decoder.labels.values().any(|label| label == "ActivationRegistry"));

    let decoder =
        refreshed_trace_decoder(config(BaseUpgrade::Beryl), BaseUpgrade::Azul.into()).await;
    assert_eq!(decoder.hardfork(), Some(BaseUpgrade::Beryl.into()));
    assert!(decoder.labels.values().any(|label| label == "B20Factory"));
    assert!(decoder.labels.values().any(|label| label == "ActivationRegistry"));
}

#[tokio::test]
async fn tempo_storage_preserves_database_errors() {
    let (api, _handle) = spawn(NodeConfig::test_tempo().with_no_mining(true)).await;
    let source = Arc::new(eyre::eyre!("Tempo storage callback failed"));
    let error = api
        .backend
        .with_tempo_storage(|| Err::<(), _>(DatabaseError::AnyRequest(Arc::clone(&source))))
        .await
        .unwrap_err();
    let DatabaseError::AnyRequest(error) = error else {
        panic!("expected the original AnyRequest error");
    };
    assert!(Arc::ptr_eq(&source, &error));
}

// A cached account that is known not to exist is absent from the trie, so it gets the same
// exclusion proof as an uncached one and zero hashes.
#[test]
fn prove_account_treats_not_existing_as_absent() {
    let address = Address::random();
    let mut db = AddressMap::default();
    db.insert(Address::random(), DbAccount::default());
    let uncached = super::prove_account(&db, address, &[B256::ZERO]);

    let mut not_existing = DbAccount::new_not_existing();
    not_existing.storage.insert(U256::ZERO, U256::ONE);
    db.insert(address, not_existing);
    let proof = super::prove_account(&db, address, &[B256::ZERO]);

    assert_eq!(proof, uncached);
    assert_eq!((proof.code_hash, proof.storage_hash), (B256::ZERO, B256::ZERO));
    assert_eq!(proof.storage_proof[0].value, U256::ZERO);
    assert!(proof.storage_proof[0].proof.is_empty());
}

// A block replay does not use the records of the block that replaced the block in a reorg.
#[tokio::test(flavor = "multi_thread")]
async fn block_replay_rejects_records_of_replacement_block() {
    let (api, handle) = spawn(NodeConfig::test()).await;
    let provider = handle.http_provider();
    api.mine_one().await.unwrap();
    let snapshot = api.evm_snapshot().await.unwrap();
    let from = handle.dev_accounts().next().unwrap();
    let tx = TransactionRequest::default().from(from).to(Address::random()).value(U256::ONE);
    let receipt = provider
        .send_transaction(WithOtherFields::new(tx))
        .await
        .unwrap()
        .get_receipt()
        .await
        .unwrap();
    let block = api.backend.get_block(receipt.block_number.unwrap()).unwrap();
    assert_eq!(api.backend.parity_trace_block(&block).unwrap().len(), 1);

    // Mine the same transaction in a replacement block.
    let raw = api.raw_transaction(receipt.transaction_hash).await.unwrap().unwrap();
    assert!(api.evm_revert(snapshot).await.unwrap());
    api.evm_set_next_block_timestamp(block.header.timestamp + 1).unwrap();
    provider.send_raw_transaction(&raw).await.unwrap().get_receipt().await.unwrap();
    let mined = api.backend.mined_transaction(receipt.transaction_hash).unwrap();
    assert_ne!(mined.block_hash, block.header.hash_slow());

    let err = api.backend.parity_trace_block(&block).unwrap_err();
    assert!(matches!(err, BlockchainError::TransactionNotFound), "{err:?}");
}

// Listeners look up the blocks in their queue. A block that is queued while the storage is locked
// is always found, and no client can see it before that.
#[tokio::test(flavor = "multi_thread")]
async fn new_block_is_queued_before_it_is_visible() {
    /// Records whether readers have to wait when the listener's queue receives the block.
    struct Listener {
        api: EthApi<FoundryNetwork>,
        locked: AtomicBool,
    }

    impl Wake for Listener {
        fn wake(self: Arc<Self>) {
            let locked = self.api.backend.blockchain.storage.try_read().is_none();
            self.locked.store(locked, Ordering::Relaxed);
        }
    }

    let (api, _handle) = spawn(NodeConfig::test().with_no_mining(true)).await;
    let listener = Arc::new(Listener { api: api.clone(), locked: AtomicBool::new(false) });
    let mut blocks = api.new_block_notifications();
    let waker = Waker::from(listener.clone());
    assert!(blocks.poll_next_unpin(&mut Context::from_waker(&waker)).is_pending());

    api.mine_one().await.unwrap();
    assert!(listener.locked.load(Ordering::Relaxed));
}

// Only one reader at a time gets an upgradable lock, so taking one shows that the state is read
// under a shared lock.
#[tokio::test]
async fn past_states_are_read_under_a_shared_lock() {
    let (api, _handle) = spawn(NodeConfig::test().with_no_mining(true)).await;
    let backend = &api.backend;
    backend.states.write().set_cache_limit(1);
    for _ in 0..3 {
        api.mine_one().await.unwrap();
    }
    let [old, recent] = [0, 2].map(|number| backend.get_block(number).unwrap().header.hash_slow());
    assert!(backend.states.read().get_state(&old).is_none());

    for hash in [old, recent] {
        backend.with_block_state(&hash, |state| {
            assert!(state.is_some());
            assert!(backend.states.try_upgradable_read().is_some());
        });
    }
}
