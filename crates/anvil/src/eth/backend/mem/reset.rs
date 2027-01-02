//! Genesis initialization and staged fork and memory resets.

use super::*;

impl<N: Network> Backend<N> {
    /// Initialises the balance of the given accounts
    #[expect(clippy::too_many_arguments)]
    pub async fn with_genesis(
        db: Arc<AsyncRwLock<Box<dyn Db>>>,
        env: Arc<RwLock<EvmEnv>>,
        networks: NetworkConfigs,
        genesis: GenesisConfig,
        fees: FeeManager,
        fork: Arc<RwLock<Option<ClientFork>>>,
        print_logs: bool,
        print_traces: bool,
        call_trace_decoder: Arc<CallTraceDecoder>,
        prune_state_history_config: PruneStateHistoryConfig,
        max_persisted_states: Option<usize>,
        transaction_block_keeper: Option<usize>,
        automine_block_time: Option<Duration>,
        cache_path: Option<PathBuf>,
        node_config: Arc<AsyncRwLock<NodeConfig>>,
    ) -> Result<Self> {
        let last_fork_cache_source = fork.read().as_ref().and_then(ForkCacheSource::from_fork);
        let (slots_in_an_epoch, precompile_factory, disable_pool_balance_checks, hardfork) = {
            let cfg = node_config.read().await;
            (
                cfg.slots_in_an_epoch,
                cfg.precompile_factory.clone(),
                cfg.disable_pool_balance_checks,
                cfg.get_hardfork(),
            )
        };
        // if this is a fork then adjust the blockchain storage
        let blockchain = if let Some(fork) = fork.read().as_ref() {
            trace!(target: "backend", "using forked blockchain at {}", fork.block_number());
            Blockchain::forked(fork.block_number(), fork.block_hash(), fork.total_difficulty())
        } else {
            let header = if let Some(genesis) = genesis.genesis_init.as_ref() {
                genesis_json_header(genesis, hardfork)
            } else {
                genesis_header(
                    &env.read(),
                    fees.is_eip1559().then(|| fees.base_fee()),
                    genesis.timestamp,
                    genesis.number,
                )
            };
            Blockchain::new(foundry_header(fees.tempo_hardfork(), header))
        };

        // Sync EVM block.number with genesis for non-fork mode.
        // Fork mode syncs in setup_fork_db_config_for_reset() instead.
        if fork.read().is_none() {
            env.write().block_env.number = U256::from(genesis.number);

            // The genesis block keeps its base fee, but the next block must already follow Tempo's
            // rules (e.g. T7 clamps the seed down to the cap). Fork mode seeds this from the fork
            // block instead.
            if fees.tempo_hardfork().is_some() {
                let env = env.read();
                let next_base_fee = fees.get_next_block_base_fee_per_gas(
                    0,
                    env.block_env.gas_limit,
                    env.block_env.basefee,
                );
                drop(env);
                fees.set_base_fee(next_base_fee);
            }
        }

        let start_timestamp = if let Some(fork) = fork.read().as_ref() {
            fork.timestamp()
        } else {
            genesis.timestamp
        };

        let new_states = || {
            let mut states = if prune_state_history_config.is_config_enabled() {
                // if prune state history is enabled, configure the state cache only for memory
                prune_state_history_config
                    .max_memory_history
                    .map(|limit| InMemoryBlockStates::new(limit, 0))
                    .unwrap_or_default()
                    .memory_only()
            } else if let Some(limit) = max_persisted_states {
                InMemoryBlockStates::new(DEFAULT_HISTORY_LIMIT, limit)
            } else {
                Default::default()
            };

            if let Some(cache_path) = &cache_path {
                states = states.disk_path(cache_path.clone());
            }

            states
        };
        let states = new_states();

        if networks.is_tempo() {
            let cfg = node_config.read().await;
            let source = fork.read().clone();
            let consensus = if let Some(fork) = source {
                TempoChain::fork_consensus(&fork, &cfg).await?
            } else {
                TempoChain::local_consensus(&cfg, blockchain.storage.read().best_number)
            };
            let mut storage = blockchain.storage.write();
            let mut tempo = TempoChain::new(consensus);
            let mut proof_states = new_states();
            if prune_state_history_config.is_state_history_supported() {
                // Execution history counts past states; proof history also retains the head.
                proof_states = proof_states.with_current_state();
            } else {
                proof_states.set_cache_limit(1);
            }
            tempo.proof_states = Arc::new(RwLock::new(proof_states));
            storage.tempo = Some(tempo);
        }
        let startup_cache_lease = if fork.read().is_some() {
            let db = db.read().await;
            let inner = db
                .maybe_inner()
                .map_err(|err| eyre::eyre!("fork database is missing its cache backend: {err}"))?;
            StagedForkCacheLease::for_db(inner)
        } else {
            StagedForkCacheLease::default()
        };
        let startup_fork_cache_user =
            StagedForkDbUser { db: Some(Arc::clone(&db)), cache_lease: startup_cache_lease };
        #[cfg(feature = "base")]
        let base_activation_admin = node_config.read().await.base_activation_admin;
        let time = TimeManager::with_clock(start_timestamp, node_config.read().await.clock.clone());
        time.set_allow_equal_timestamps(node_config.read().await.allow_equal_timestamps);

        let backend = Self {
            db,
            blockchain,
            states: Arc::new(RwLock::new(states)),
            evm_env: env,
            networks,
            #[cfg(feature = "base")]
            base_activation_admin,
            hardfork: Arc::new(RwLock::new(hardfork)),
            fork,
            last_fork_cache_source: Arc::new(RwLock::new(last_fork_cache_source)),
            instance_id: Arc::new(RwLock::new(B256::random())),
            time,
            cheats: Default::default(),
            new_block_listeners: Default::default(),
            fees,
            genesis,
            active_state_snapshots: Arc::new(Mutex::new(Default::default())),
            fork_replayed_blocks: Arc::new(Mutex::new(Default::default())),
            print_logs,
            print_traces,
            call_trace_decoder: Arc::new(RwLock::new(call_trace_decoder)),
            prune_state_history_config,
            transaction_block_keeper,
            node_config,
            slots_in_an_epoch,
            precompile_factory,
            mining: Arc::new(tokio::sync::Mutex::new(())),
            #[cfg(test)]
            mining_commit_hook: Default::default(),
            #[cfg(test)]
            mining_state_root_hook: Default::default(),
            #[cfg(test)]
            rollback_unwind_hook: Default::default(),
            disable_pool_balance_checks,
            tempo_startup_funding: OnceLock::new(),
            startup_fork_cache_user,
        };

        #[cfg(feature = "monad")]
        let monad_fork =
            if backend.networks.is_monad() { backend.fork.read().clone() } else { None };
        #[cfg(feature = "monad")]
        if let Some(fork) = monad_fork {
            monad::cache_fork_context(&fork).await?;
        }

        if let Some(interval_block_time) = automine_block_time {
            backend.update_interval_mine_block_time(interval_block_time);
        }

        // Note: this can only fail in forking mode, in which case we can't recover
        backend.apply_genesis().await.wrap_err("failed to create genesis")?;
        Ok(backend)
    }

    /// Applies the configured genesis settings
    ///
    /// This will fund, create the genesis accounts
    async fn apply_genesis(&self) -> Result<(), DatabaseError> {
        trace!(target: "backend", "setting genesis balances");

        if self.fork.read().is_some() {
            let parent_env = self.evm_env.read().clone();
            let funding = self
                .apply_fork_genesis(
                    Arc::clone(&self.db),
                    self.startup_fork_cache_user.cache_lease.clone(),
                    &parent_env,
                    self.best_hash(),
                    self.hardfork(),
                    // A transaction-hash fork funds fee tokens after replaying its block prefix.
                    self.get_fork().is_some_and(|fork| fork.transaction_hash().is_none()),
                )
                .await?;
            if let Some(funding) = funding {
                let _ = self.tempo_startup_funding.set(funding);
            }
            return Ok(());
        }

        let mut db = self.db.write().await;
        for (account, info) in self.genesis.account_infos() {
            db.insert_account(account, info);
        }

        let evm_env = self.evm_env.read().clone();
        if let Some(transitions) = self.ethereum_block_transitions(
            &evm_env,
            self.hardfork(),
            None,
            BlockExecutionKind::Complete,
        ) {
            Self::install_system_contracts(&mut **db, &transitions)?;
        }
        // apply the genesis.json alloc
        self.genesis.apply_genesis_json_alloc(&mut **db)?;
        drop(db);
        self.apply_funded_accounts(&self.db).await?;

        // Seed Base protocol accounts and one-time state transitions for standalone nodes.
        #[cfg(feature = "base")]
        if self.is_base() && !self.is_fork() {
            let upgrade = self.base_upgrade();
            Self::apply_base_genesis(&mut **self.db.write().await, upgrade)?;
        }

        #[cfg(feature = "arc")]
        if self.networks.is_arc() && !self.is_fork() {
            let chain_id = self.evm_env.read().cfg_env.chain_id;
            Self::apply_arc_genesis(&mut **self.db.write().await, chain_id)?;
        }

        // Initialize Tempo precompiles and fee tokens when in Tempo mode (not in fork mode).
        // In fork mode, precompiles are inherited from the forked origin.
        if self.networks.is_tempo() && !self.is_fork() {
            let chain_id = self.evm_env.read().cfg_env.chain_id;
            let timestamp = self.genesis.timestamp;
            let hardfork = self.tempo_hardfork();
            let mut db = self.db.write().await;
            let funding = crate::eth::backend::tempo::initialize_tempo_precompiles_funding(
                &mut **db,
                &tempo_genesis_env(chain_id, timestamp, hardfork),
                &self.genesis,
                hardfork.into(),
            )
            .map_err(|e| {
                tracing::error!(target: "backend", "failed to initialize Tempo precompiles: {e}");
                DatabaseError::AnyRequest(Arc::new(eyre::eyre!("{e}")))
            })?;
            let _ = self.tempo_startup_funding.set(funding);
            trace!(target: "backend", "initialized Tempo precompiles and fee tokens for {} accounts", self.genesis.accounts.len());
        }

        // Write the default create2 deployer, if the option is not disabled.
        if !self.node_config.read().await.disable_default_create2_deployer {
            self.set_create2_deployer(DEFAULT_CREATE2_DEPLOYER).await?;
        }

        let mut db = self.db.write().await;
        Self::seal_genesis(&mut self.blockchain.storage.write(), &mut **db, &self.genesis);
        drop(db);

        trace!(target: "backend", "set genesis balances");

        Ok(())
    }

    /// Applies genesis allocations to a fork database before it becomes live.
    async fn apply_fork_genesis(
        &self,
        db: Arc<AsyncRwLock<Box<dyn Db>>>,
        cache_lease: StagedForkCacheLease,
        parent_env: &EvmEnv,
        parent_hash: B256,
        hardfork: FoundryHardfork,
        fund_fee_tokens: bool,
    ) -> Result<Option<crate::eth::backend::tempo::TempoFunding>, DatabaseError> {
        let user = StagedForkDbUser { db: Some(db), cache_lease };
        #[cfg(feature = "base")]
        let denim =
            matches!(hardfork, FoundryHardfork::Base(upgrade) if upgrade >= BaseUpgrade::Denim);
        // The Denim checks below read Base system state one key at a time, so it is fetched
        // alongside the genesis accounts.
        #[cfg(feature = "base")]
        let mut base_reads =
            if denim { base::prefetch_fork_system_state(&user) } else { JoinSet::new() };
        let is_tempo = self.is_tempo();
        let tempo_hardfork = TempoHardfork::from(hardfork);
        // The zone contracts are checked below one at a time, so they are fetched alongside too.
        let mut zone_reads = JoinSet::new();
        if is_tempo && tempo_hardfork.is_t10() {
            for address in [
                ZONE_FACTORY_ADDRESS,
                ZONE_PORTAL_IMPL_ADDRESS,
                ZONE_VERIFIER_ADDRESS,
                ZONE_MESSENGER_ADDRESS,
            ] {
                let user = user.clone();
                zone_reads.spawn(async move {
                    let _ = user.db().read().await.basic_ref(address);
                });
            }
        }
        let mut genesis_accounts = JoinSet::new();
        for address in self.genesis.accounts.iter().copied() {
            let task_user = user.clone();

            // The fork database can fetch independent accounts concurrently.
            genesis_accounts.spawn(async move {
                let db = task_user.db().read().await;
                let info = db.basic_ref(address)?.unwrap_or_default();
                if is_tempo {
                    crate::eth::backend::tempo::prefetch_fork_test_account(
                        &**db,
                        address,
                        tempo_hardfork,
                    )?;
                }
                Ok::<_, DatabaseError>((address, info))
            });
        }

        let mut account_infos = Vec::with_capacity(self.genesis.accounts.len());
        while let Some(result) = genesis_accounts.join_next().await {
            match result {
                Ok(Ok(account)) => account_infos.push(account),
                Ok(Err(err)) => {
                    genesis_accounts.shutdown().await;
                    return Err(err);
                }
                Err(err) => {
                    genesis_accounts.shutdown().await;
                    return Err(DatabaseError::AnyRequest(Arc::new(eyre::eyre!(
                        "fork genesis account task failed: {err}"
                    ))));
                }
            }
        }
        #[cfg(feature = "base")]
        while base_reads.join_next().await.is_some() {}
        while zone_reads.join_next().await.is_some() {}
        let mut db_guard = user.db().write().await;
        for (address, mut info) in account_infos {
            info.balance = self.genesis.balance;
            db_guard.insert_account(address, info);
        }
        self.genesis.apply_genesis_json_alloc(&mut **db_guard)?;
        // The fork can run a later hardfork than the forked chain.
        if is_tempo {
            crate::eth::backend::tempo::install_fork_zone_contracts(
                &mut **db_guard,
                parent_env,
                hardfork,
            )
            .map_err(tempo_db_err)?;
        }
        // Tempo pays fees in TIP-20 tokens, so dev accounts also need fee tokens to transact.
        let funding = if is_tempo && fund_fee_tokens {
            Some(
                crate::eth::backend::tempo::fund_fork_test_accounts_funding(
                    &mut **db_guard,
                    parent_env,
                    &self.genesis,
                    hardfork,
                )
                .map_err(tempo_db_err)?,
            )
        } else {
            None
        };
        // A fork taken before the remote chain activated Denim has no BaseTime deployment, but
        // Denim blocks mined locally still send the BaseTime deposit. Existing deployments and
        // their admin are preserved.
        #[cfg(feature = "base")]
        if denim {
            base::ensure_base_time_predeploy(&mut **db_guard, false)?;
            self.ensure_fork_accepts_system_transactions(
                &**db_guard,
                parent_env,
                parent_hash,
                hardfork,
            )?;
        }
        #[cfg(not(feature = "base"))]
        let _ = parent_hash;
        drop(db_guard);
        self.apply_funded_accounts(user.db()).await?;
        Ok(funding)
    }

    /// Applies explicit `--fund` balances while preserving account metadata inherited from a fork.
    async fn apply_funded_accounts(
        &self,
        db: &Arc<AsyncRwLock<Box<dyn Db>>>,
    ) -> Result<(), DatabaseError> {
        let funded_accounts = self.node_config.read().await.funded_accounts.clone();
        let mut accounts = Vec::with_capacity(funded_accounts.len());
        for (address, balance) in funded_accounts {
            let mut info = db.read().await.basic_ref(address)?.unwrap_or_default();
            info.balance = balance;
            accounts.push((address, info));
        }
        let mut db = db.write().await;
        for (address, info) in accounts {
            db.insert_account(address, info);
        }
        Ok(())
    }

    /// Installs Arc's genesis accounts, including the stub for not-yet-active CallFrom.
    #[cfg(feature = "arc")]
    fn apply_arc_genesis(db: &mut dyn Db, chain_id: u64) -> Result<(), DatabaseError> {
        let stub = evm2::bytecode::Bytecode::new_legacy(Bytes::from_static(
            arc_evm2::arc_precompile_stub(chain_id),
        ));
        for address in arc_evm2::ARC_PRECOMPILE_ADDRESSES {
            let mut account = db.basic_ref(address)?.unwrap_or_default();
            if account.is_empty_code_hash() {
                account.set_code(stub.clone());
                account.nonce = account.nonce.max(1);
                db.insert_account(address, account);
            }
        }
        Ok(())
    }

    /// Seeds Base protocol accounts and one-time state transitions for a standalone node.
    #[cfg(feature = "base")]
    fn apply_base_genesis(db: &mut dyn Db, upgrade: BaseUpgrade) -> Result<(), DatabaseError> {
        for address in [
            Predeploys::L1_BLOCK_INFO,
            Predeploys::SEQUENCER_FEE_VAULT,
            Predeploys::BASE_FEE_VAULT,
            Predeploys::L1_FEE_VAULT,
            Predeploys::OPERATOR_FEE_VAULT,
            Predeploys::BASE_TIME,
        ] {
            if db.basic_ref(address)?.is_none() {
                db.insert_account(address, AccountInfo::default());
            }
        }

        db.set_storage_at(
            Predeploys::L1_BLOCK_INFO,
            L1BlockInfo::L1_BASE_FEE_SLOT.into(),
            U256::from(DEFAULT_BASE_L1_BASE_FEE).into(),
        )?;
        db.set_storage_at(
            Predeploys::L1_BLOCK_INFO,
            L1BlockInfo::ECOTONE_L1_BLOB_BASE_FEE_SLOT.into(),
            B256::with_last_byte(1),
        )?;
        let mut l1_fee_scalars = [0u8; 32];
        l1_fee_scalars
            [L1BlockInfo::BASE_FEE_SCALAR_OFFSET..L1BlockInfo::BASE_FEE_SCALAR_OFFSET + 4]
            .copy_from_slice(&DEFAULT_BASE_L1_FEE_SCALAR.to_be_bytes());
        db.set_storage_at(
            Predeploys::L1_BLOCK_INFO,
            L1BlockInfo::ECOTONE_L1_FEE_SCALARS_SLOT.into(),
            B256::from(l1_fee_scalars),
        )?;

        if upgrade >= BaseUpgrade::Canyon {
            base::ensure_create2_deployer(db)?;
        }
        if upgrade >= BaseUpgrade::Denim {
            base::ensure_base_time_predeploy(db, true)?;
        }
        if upgrade.is_feature_enabled(BaseFeature::NativeNonceManager) {
            base::ensure_base_tx_system_accounts(db)?;
        }

        // Give the installed Base precompiles a sentinel byte so Solidity's `extcodesize`
        // check on high-level calls to functions without return data does not revert in the
        // caller. `ensure_base_tx_system_accounts` only covers the Everest nonce manager.
        for address in foundry_evm_networks::BASE_CODE_SENTINEL_ADDRESSES
            .iter()
            .copied()
            .filter(|address| foundry_evm_networks::is_base_precompile_active_at(*address, upgrade))
        {
            let mut account = db.basic_ref(address)?.unwrap_or_default();
            if account.code.as_ref().is_none_or(|code| code.is_empty()) {
                let code = Bytecode::new_legacy(Bytes::from_static(
                    foundry_evm_core::constants::SYSTEM_PRECOMPILE_STUB,
                ));
                account.set_code(code);
                db.insert_account(address, account);
            }
        }

        Ok(())
    }

    /// Completes the genesis block once the genesis state is in `db`.
    ///
    /// The genesis header commits to that state. A `genesis.json` header keeps the root of its
    /// alloc, so that the genesis hash matches other clients. The database then learns the
    /// genesis hash, so it is available for the next block in the EVM.
    fn seal_genesis(storage: &mut BlockchainStorage<N>, db: &mut dyn Db, genesis: &GenesisConfig) {
        if genesis.genesis_init.is_none()
            && let Some(state_root) = db.maybe_state_root()
        {
            storage.set_genesis_state_root(state_root);
        }
        db.insert_block_hash(U256::from(storage.genesis_number), storage.genesis_hash);
    }

    /// Populates a detached in-memory database from explicit reset inputs.
    #[allow(clippy::too_many_arguments)]
    fn populate_memory_db(
        db: &mut dyn Db,
        genesis: &GenesisConfig,
        funded_accounts: &HashMap<Address, U256>,
        transitions: Option<EthereumBlockTransitions>,
        chain_id: u64,
        is_tempo: bool,
        tempo_hardfork: Option<TempoHardfork>,
        install_create2_deployer: bool,
    ) -> Result<(), DatabaseError> {
        for (account, info) in genesis.account_infos() {
            db.insert_account(account, info);
        }

        if let Some(transitions) = &transitions {
            Self::install_system_contracts(db, transitions)?;
        }

        genesis.apply_genesis_json_alloc(db)?;
        for (&address, &balance) in funded_accounts {
            let mut info = db.basic_ref(address)?.unwrap_or_default();
            info.balance = balance;
            db.insert_account(address, info);
        }

        if is_tempo {
            let hardfork = tempo_hardfork.ok_or_else(|| {
                DatabaseError::AnyRequest(Arc::new(eyre::eyre!(
                    "missing Tempo hardfork during memory reset"
                )))
            })?;
            crate::eth::backend::tempo::initialize_tempo_precompiles(
                db,
                &tempo_genesis_env(chain_id, genesis.timestamp, hardfork),
                genesis,
                hardfork.into(),
            )
            .map_err(|err| DatabaseError::AnyRequest(Arc::new(eyre::eyre!("{err}"))))?;
        }

        if install_create2_deployer {
            db.set_code(
                DEFAULT_CREATE2_DEPLOYER,
                Bytes::from_static(DEFAULT_CREATE2_DEPLOYER_RUNTIME_CODE),
            )?;
        }

        Ok(())
    }

    /// Installs the Ethereum system contracts that `transitions` activates.
    fn install_system_contracts(
        db: &mut dyn Db,
        transitions: &EthereumBlockTransitions,
    ) -> Result<(), DatabaseError> {
        let hardfork = transitions.hardfork;
        if hardfork >= EthereumHardfork::Prague {
            db.set_code(eip2935::HISTORY_STORAGE_ADDRESS, eip2935::HISTORY_STORAGE_CODE.clone())?;
        }
        if transitions.history_predeploy_only {
            // Tempo's genesis deploys the history contract with nonce 1, as a CREATE would.
            return db.set_nonce(eip2935::HISTORY_STORAGE_ADDRESS, 1);
        }
        if hardfork >= EthereumHardfork::Cancun {
            db.set_code(eip4788::BEACON_ROOTS_ADDRESS, eip4788::BEACON_ROOTS_CODE.clone())?;
        }
        if hardfork >= EthereumHardfork::Prague {
            db.set_code(
                eip7002::WITHDRAWAL_REQUEST_PREDEPLOY_ADDRESS,
                eip7002::WITHDRAWAL_REQUEST_PREDEPLOY_CODE.clone(),
            )?;
            db.set_code(
                eip7251::CONSOLIDATION_REQUEST_PREDEPLOY_ADDRESS,
                eip7251::CONSOLIDATION_REQUEST_PREDEPLOY_CODE.clone(),
            )?;
        }
        Ok(())
    }

    /// Prepares a fresh fork without mutating the live backend.
    pub(crate) async fn prepare_fork_reset(
        &self,
        forking: Forking,
        serving_instance_id: B256,
    ) -> Result<StagedForkReset, BlockchainError> {
        let previous_fork = self.get_fork();
        let previous_source = self
            .last_fork_cache_source
            .read()
            .clone()
            .or_else(|| previous_fork.as_ref().and_then(ForkCacheSource::from_fork));
        let configured_rpc_urls = self.node_config.read().await.fork_urls.clone();
        let rpc_url_was_provided = forking.json_rpc_url.is_some();
        let target_rpc_urls = if let Some(url) = forking.json_rpc_url {
            vec![url]
        } else if !configured_rpc_urls.is_empty() {
            configured_rpc_urls
        } else {
            previous_fork
                .as_ref()
                .map(|fork| fork.config.read().fork_urls.clone())
                .filter(|urls| !urls.is_empty())
                .ok_or_else(|| {
                    RpcError::invalid_params(
                        "Forking not enabled and RPC URL not provided to start forking",
                    )
                })?
        };
        let flush_old_cache = previous_fork.is_some();
        if flush_old_cache {
            // Staging opens a separate BlockchainDb from disk. Persist the live remote cache first
            // so an unchanged source and block can reuse it without copying locally modified state.
            self.db.write().await.maybe_flush_cache().map_err(BlockchainError::Internal)?;
        }

        for _ in 0..3 {
            if let Some(staged) = self
                .stage_fork_reset(
                    &target_rpc_urls,
                    forking.block_number,
                    serving_instance_id,
                    previous_source.clone(),
                    flush_old_cache,
                    rpc_url_was_provided,
                )
                .await?
            {
                return Ok(staged);
            }
        }
        Err(BlockchainError::Internal(
            "fork endpoint changed while the replacement was being staged".to_string(),
        ))
    }

    /// Builds and validates one complete fork replacement without mutating the live backend.
    async fn stage_fork_reset(
        &self,
        target_rpc_urls: &[String],
        block_number: Option<u64>,
        serving_instance_id: B256,
        previous_source: Option<ForkCacheSource>,
        flush_old_cache: bool,
        rpc_url_was_provided: bool,
    ) -> Result<Option<StagedForkReset>, BlockchainError> {
        let target_rpc_url = target_rpc_urls.first().ok_or_else(|| {
            BlockchainError::Internal("at least one fork URL is required".to_string())
        })?;
        let mut staged_config = self.node_config.read().await.clone();
        if rpc_url_was_provided {
            staged_config.fork_chain_id = None;
        }
        staged_config.warn_if_fork_headers_withheld(target_rpc_url);
        let configured_endpoint_is_anvil = staged_config.fork_endpoint_is_anvil
            && staged_config.fork_urls.contains(target_rpc_url);
        let cached_endpoint_is_anvil = previous_source.as_ref().is_some_and(|source| {
            source.rpc_url == *target_rpc_url && source.endpoint_identity.is_authoritative()
        });
        staged_config.fork_endpoint_is_anvil =
            configured_endpoint_is_anvil || cached_endpoint_is_anvil;
        staged_config.fork_urls = target_rpc_urls.to_vec();
        staged_config.fork_choice = block_number.map(|number| ForkChoice::Block(number as i128));
        let mut staged_env = self.evm_env.read().clone();
        staged_config.apply_tempo_fork_beneficiary_default(&mut staged_env);
        let staged_fees = self.fees.detached();
        let (mut staged_db, staged_client_config) = staged_config
            .setup_fork_db_config_for_reset(
                target_rpc_url.clone(),
                &mut staged_env,
                &staged_fees,
                self.networks,
            )
            .await?;
        let cache_lease = StagedForkCacheLease::for_db(staged_db.inner());
        let cache_identity_changed = previous_source.as_ref().is_some_and(|source| {
            source.authoritative_identity_changed_at_same_url(
                target_rpc_url,
                staged_client_config.endpoint_identity,
            )
        });
        if cache_identity_changed {
            staged_db.clear_into_state_snapshot();
            staged_db.insert_block_hash(
                U256::from(staged_client_config.block_number),
                staged_client_config.block_hash,
            );
        }
        if !staged_config.no_bal && !staged_config.no_fork_node_info {
            staged_client_config.prefill_cache(staged_db.inner()).await;
        }
        let mut invalidated_cache_namespaces = Vec::new();
        if cache_identity_changed && !staged_config.no_storage_caching {
            if let Some(source) = &previous_source
                && let Some(namespace) = ForkCacheNamespace::new(
                    source.endpoint_identity.source_chain_id,
                    target_rpc_url,
                )
            {
                invalidated_cache_namespaces.push(namespace);
            }
            if let Some(namespace) =
                ForkCacheNamespace::new(staged_client_config.chain_id, target_rpc_url)
                && !invalidated_cache_namespaces.contains(&namespace)
            {
                invalidated_cache_namespaces.push(namespace);
            }
        }
        let discard_old_cached_state =
            cache_identity_changed && flush_old_cache && !invalidated_cache_namespaces.is_empty();
        let staged_db: Arc<AsyncRwLock<Box<dyn Db>>> =
            Arc::new(AsyncRwLock::new(Box::new(staged_db)));
        let staged_fork = ClientFork::new(staged_client_config.clone(), Arc::clone(&staged_db));
        let attempt = async {
            let target_networks =
                staged_client_config.endpoint_identity.network_profile.unwrap_or_default();
            if !staged_config.has_explicit_network_selection()
                && !self.networks.supports_fork_source(&target_networks)
            {
                return Err(RpcError::invalid_params(format!(
                    "cannot reset Anvil across network families ({} -> {}); start a new \
                     instance with matching network configuration",
                    self.execution_profile_name(),
                    target_networks.execution_profile_name()
                ))
                .into());
            }
            if staged_client_config.endpoint_identity.instance_id == Some(serving_instance_id) {
                return Err(
                    RpcError::invalid_params("cannot reset Anvil to its own RPC endpoint").into()
                );
            }
            let fork_block = staged_fork
                .block_by_number(staged_fork.block_number())
                .await?
                .ok_or(BlockchainError::BlockNotFound)?;
            if fork_block.header.hash != staged_client_config.block_hash {
                return Ok(None);
            }
            let tempo_consensus = if self.blockchain.storage.read().tempo.is_some() {
                Some(TempoChain::fork_consensus(&staged_fork, &staged_config).await?)
            } else {
                None
            };
            self.apply_fork_genesis(
                Arc::clone(&staged_db),
                cache_lease.clone(),
                &staged_env,
                staged_client_config.block_hash,
                staged_client_config.hardfork.unwrap_or_else(|| staged_config.get_hardfork()),
                true,
            )
            .await?;

            #[cfg(feature = "monad")]
            if self.is_monad() {
                monad::cache_fork_context(&staged_fork).await?;
            }

            if !staged_config
                .fork_urls_match_context(
                    target_rpc_urls,
                    staged_client_config.endpoint_identity,
                    staged_client_config.block_number,
                    staged_client_config.block_hash,
                )
                .await?
            {
                return Ok(None);
            }

            Ok(Some((fork_block, staged_fork.storage.read().clone(), tempo_consensus)))
        }
        .await;
        drop(staged_fork);
        let (fork_block, staged_storage, tempo_consensus) = match attempt {
            Ok(Some(staged)) => staged,
            attempt => {
                drop(staged_db);
                self.rollback_staged_fork_cache(cache_lease, flush_old_cache).await?;
                return attempt.map(|_| None);
            }
        };
        let staged_db = match Arc::try_unwrap(staged_db) {
            Ok(staged_db) => staged_db.into_inner(),
            Err(staged_db) => {
                drop(staged_db);
                self.rollback_staged_fork_cache(cache_lease, flush_old_cache).await?;
                return Err(BlockchainError::Internal(
                    "staged fork database still has active references".to_string(),
                ));
            }
        };

        let fork = ClientFork::new(staged_client_config, Arc::clone(&self.db));
        *fork.storage.write() = staged_storage;
        Ok(Some(StagedForkReset {
            node_config: staged_config,
            db: staged_db,
            fees: staged_fees,
            evm_env: staged_env,
            fork,
            timestamp: fork_block.header.timestamp(),
            discard_old_cached_state,
            invalidated_cache_namespaces,
            flush_old_cache,
            cache_lease,
            tempo_consensus,
        }))
    }

    async fn rollback_staged_fork_cache(
        &self,
        cache_lease: StagedForkCacheLease,
        restore_live_cache: bool,
    ) -> Result<(), BlockchainError> {
        let rollback_err = cache_lease.rollback().err();
        // If immediate invalidation failed, dropping the final lease retries cleanup before the
        // live cache is restored at a potentially shared path.
        drop(cache_lease);
        let restore_err =
            if restore_live_cache { self.db.read().await.maybe_flush_cache().err() } else { None };
        match (rollback_err, restore_err) {
            (None, None) => Ok(()),
            (Some(err), None) => Err(err),
            (None, Some(err)) => Err(BlockchainError::Internal(format!(
                "failed to restore the live fork cache after staged reset rollback: {err}"
            ))),
            (Some(rollback), Some(restore)) => Err(BlockchainError::Internal(format!(
                "{rollback}; restoring the live fork cache also failed: {restore}"
            ))),
        }
    }

    /// Atomically publishes a fully prepared fork replacement and captures its fallback warning.
    /// The caller emits the warning after releasing its state locks.
    pub(crate) async fn commit_fork_reset(
        &self,
        staged: StagedForkReset,
    ) -> Result<Option<String>, BlockchainError> {
        let fork_block_number = staged.fork.block_number();
        let fork_block_hash = staged.fork.block_hash();
        let fork_total_difficulty = staged.fork.total_difficulty();
        let fork_cache_source = ForkCacheSource::from_fork(&staged.fork);

        // Acquire asynchronous write guards before flushing and replacing the live database so no
        // old-context request can populate its cache between those operations.
        let mut node_config = self.node_config.write().await;
        let mut db = self.db.write().await;
        if staged.flush_old_cache {
            db.maybe_flush_cache().map_err(BlockchainError::Internal)?;
        }
        if let Err(err) =
            staged.invalidated_cache_namespaces.iter().try_for_each(ForkCacheNamespace::invalidate)
        {
            // Prevent the rejected staged backend from flushing partial target state, then restore
            // the still-live cache after the endpoint namespace cleanup failed.
            let StagedForkReset { db: staged_db, cache_lease, flush_old_cache, .. } = staged;
            drop(staged_db);
            let rollback_err = cache_lease.rollback().err();
            drop(cache_lease);
            let restore_err = if flush_old_cache { db.maybe_flush_cache().err() } else { None };
            let mut message = err.to_string();
            if let Some(err) = rollback_err {
                message.push_str(&format!("; staged cache rollback also failed: {err}"));
            }
            if let Some(err) = restore_err {
                message.push_str(&format!("; restoring the live fork cache also failed: {err}"));
            }
            return Err(BlockchainError::Internal(message));
        }
        if staged.discard_old_cached_state {
            db.clear_into_state_snapshot();
        }
        staged.cache_lease.disarm();
        let StagedForkReset {
            node_config: staged_node_config,
            db: staged_db,
            fees,
            evm_env,
            fork,
            timestamp,
            tempo_consensus,
            ..
        } = staged;
        *node_config = staged_node_config;
        *db = staged_db;
        self.fees.replace_from(&fees);
        self.publish_reset_env(evm_env, &node_config);
        // Readers of a state read the fork while holding it, so no state outlives its fork.
        self.states.write().clear();
        *self.fork.write() = Some(fork);
        *self.last_fork_cache_source.write() = fork_cache_source;
        self.reset_instance_id();
        {
            let mut storage = self.blockchain.storage.write();
            let mut replacement = BlockchainStorage::forked(
                fork_block_number,
                fork_block_hash,
                fork_total_difficulty,
            );
            replacement.tempo = storage.tempo.take();
            if let Some(tempo) = &mut replacement.tempo {
                tempo.reanchor(tempo_consensus.expect("Tempo fork consensus was staged"));
            }
            *storage = replacement;
        }
        self.active_state_snapshots.lock().clear();
        self.time.reset(timestamp);
        self.cheats.clear_next_block_overrides();

        trace!(target: "backend", "reset fork");
        let storage = self.blockchain.storage.read();
        if storage.tempo.is_some()
            && let Some(fork) = self.get_fork()
        {
            Ok(TempoChain::epoch_length_fallback_warning(&node_config, &fork))
        } else {
            Ok(None)
        }
    }

    /// Builds a complete in-memory replacement without mutating the live backend.
    pub(crate) async fn prepare_memory_reset(
        &self,
    ) -> Result<StagedMemoryReset<N>, BlockchainError> {
        let reset_from_fork = self.is_fork();
        let genesis_timestamp = self.genesis.timestamp;
        let genesis_number = self.genesis.number;
        let mut staged_config = self.node_config.read().await.clone();
        staged_config.fork_source_chain_id = None;
        staged_config.fork_execution_chain_id = None;
        staged_config.fork_endpoint_is_anvil = false;
        staged_config.restore_fork_overrides();
        let local_chain_id = staged_config.get_chain_id();
        staged_config.update_wallet_chain_id(local_chain_id);
        let (
            local_gas_limit,
            local_base_fee,
            local_gas_price,
            local_blob_params,
            local_blob_excess_gas_and_price,
            local_beneficiary,
            install_create2_deployer,
        ) = {
            (
                staged_config.gas_limit(),
                staged_config.get_base_fee(),
                staged_config.get_gas_price(),
                staged_config.get_blob_params(),
                staged_config.get_blob_excess_gas_and_price(),
                staged_config.genesis.as_ref().map(|genesis| genesis.coinbase).unwrap_or_default(),
                !staged_config.disable_default_create2_deployer,
            )
        };

        let local_hardfork = staged_config.get_hardfork();
        let local_spec = SpecId::from(local_hardfork);
        let local_tempo_hardfork =
            self.networks.is_tempo().then(|| TempoHardfork::from(local_hardfork));
        let staged_fees = self.fees.detached();
        staged_fees.set_execution_rules(
            local_spec,
            self.networks.base_fee_params(genesis_timestamp),
            local_tempo_hardfork,
        );
        #[cfg(feature = "optimism")]
        if self.networks.is_optimism() {
            staged_fees.set_optimism_hardfork(local_hardfork.into());
        }
        staged_fees.set_blob_params(local_blob_params);
        staged_fees.set_blob_excess_gas_and_price(local_blob_excess_gas_and_price);

        // The reset genesis uses the configured base fee, as a fresh start does, so the env,
        // storage, and fee manager all agree.
        let genesis_base_fee = local_base_fee;

        let mut staged_cfg = CfgEnv::default();
        staged_config.set_cfg_spec(&mut staged_cfg, local_hardfork);
        staged_cfg.max_blobs_per_tx =
            staged_config.genesis_blob_params().map(|params| params.max_blobs_per_tx as usize);
        staged_cfg.chain_id = local_chain_id;
        staged_cfg.limit_contract_code_size = staged_config.code_size_limit;
        staged_cfg.disable_block_gas_limit = staged_config.disable_block_gas_limit;
        if let Some(memory_limit) = staged_config.memory_limit {
            staged_cfg.memory_limit = memory_limit;
        }
        let staged_env = EvmEnv::new(
            staged_cfg,
            BlockEnv {
                number: U256::from(genesis_number),
                beneficiary: local_beneficiary,
                timestamp: U256::from(genesis_timestamp),
                gas_limit: local_gas_limit,
                basefee: genesis_base_fee,
                prevrandao: Some(B256::ZERO),
                ..Default::default()
            },
        );

        let base_fee = staged_fees.is_eip1559().then_some(genesis_base_fee);
        let header = genesis_header(&staged_env, base_fee, genesis_timestamp, genesis_number);
        let mut staged_storage =
            BlockchainStorage::new(foundry_header(staged_fees.tempo_hardfork(), header));

        // Seed the next block's fee state. Tempo always advances through its hardfork rule, while
        // Ethereum resets retain the local configured value.
        staged_fees.set_base_fee(genesis_base_fee);
        if staged_fees.is_eip1559() {
            let next_base_fee = if staged_fees.tempo_hardfork().is_some() {
                staged_fees.get_next_block_base_fee_per_gas(
                    0,
                    staged_env.block_env.gas_limit,
                    genesis_base_fee,
                )
            } else {
                genesis_base_fee
            };
            staged_fees.set_base_fee(next_base_fee);
        }
        staged_fees.set_gas_price(local_gas_price);

        let mut staged_db: Box<dyn Db> = Box::new(StateRootDb::new(
            self.prune_state_history_config.is_state_history_supported(),
        ));
        Self::populate_memory_db(
            &mut *staged_db,
            &self.genesis,
            &staged_config.funded_accounts,
            self.ethereum_block_transitions(
                &staged_env,
                local_hardfork,
                None,
                BlockExecutionKind::Complete,
            ),
            local_chain_id,
            self.networks.is_tempo(),
            local_tempo_hardfork,
            install_create2_deployer,
        )?;
        #[cfg(feature = "base")]
        if self.is_base() {
            let upgrade = match local_hardfork {
                FoundryHardfork::Base(upgrade) => upgrade,
                _ => BaseUpgrade::Azul,
            };
            Self::apply_base_genesis(&mut *staged_db, upgrade)?;
        }
        #[cfg(feature = "arc")]
        if self.networks.is_arc() {
            Self::apply_arc_genesis(&mut *staged_db, local_chain_id)?;
        }
        Self::seal_genesis(&mut staged_storage, &mut *staged_db, &self.genesis);

        Ok(StagedMemoryReset {
            node_config: staged_config,
            db: staged_db,
            fees: staged_fees,
            evm_env: staged_env,
            hardfork: local_hardfork,
            storage: staged_storage,
            timestamp: genesis_timestamp,
            flush_old_cache: reset_from_fork,
        })
    }

    /// Atomically publishes a fully prepared in-memory replacement.
    pub(crate) async fn commit_memory_reset(
        &self,
        staged: StagedMemoryReset<N>,
    ) -> Result<(), BlockchainError> {
        let StagedMemoryReset {
            node_config,
            db,
            fees,
            evm_env,
            hardfork,
            mut storage,
            timestamp,
            flush_old_cache,
        } = staged;
        let mut live_config = self.node_config.write().await;
        let mut live_db = self.db.write().await;
        if flush_old_cache {
            live_db.maybe_flush_cache().map_err(BlockchainError::Internal)?;
        }

        let tempo_anchor = self
            .blockchain
            .storage
            .read()
            .tempo
            .as_ref()
            .map(|_| TempoChain::local_consensus(&node_config, storage.best_number));

        *live_config = node_config;
        *live_db = db;
        self.fees.replace_from(&fees);
        self.publish_reset_env(evm_env, &live_config);
        *self.hardfork.write() = hardfork;
        // Readers of a state read the fork while holding it, so no state outlives its fork.
        self.states.write().clear();
        *self.fork.write() = None;
        self.reset_instance_id();
        {
            let mut live_storage = self.blockchain.storage.write();
            storage.tempo = live_storage.tempo.take();
            if let Some(tempo) = &mut storage.tempo {
                tempo.reanchor(tempo_anchor.expect("Tempo memory consensus was prepared"));
            }
            *live_storage = storage;
        }
        self.active_state_snapshots.lock().clear();
        // An implicit genesis timestamp is the startup wall clock, so later blocks follow the
        // wall clock again instead of lagging by the uptime before the reset.
        if live_config.genesis_timestamp.is_none() && live_config.genesis.is_none() {
            self.time.reset_to_wall_clock(timestamp);
        } else {
            self.time.reset(timestamp);
        }
        self.cheats.clear_next_block_overrides();
        trace!(target: "backend", "reset to fresh in-memory state");
        Ok(())
    }
}
