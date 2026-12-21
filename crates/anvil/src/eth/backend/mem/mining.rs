//! Block mining, fork transaction replay, reorgs and pending blocks.

use super::*;

impl<N: Network> Backend<N>
where
    Self: TransactionValidator<FoundryTxEnvelope>,
    N: Network<TxEnvelope = FoundryTxEnvelope, ReceiptEnvelope = FoundryReceiptEnvelope>,
{
    /// Mines a new block and stores it.
    ///
    /// this will execute all transaction in the order they come in and return all the markers they
    /// provide.
    pub async fn mine_block(
        &self,
        pool_transactions: Vec<Arc<PoolTransaction<FoundryTxEnvelope>>>,
    ) -> Result<MinedBlockOutcome<FoundryTxEnvelope>, BlockchainError> {
        self.do_mine_block(pool_transactions).await
    }

    /// Mines a new block while the caller holds the mining lock.
    ///
    /// With `retry_deferred`, a block whose pool transactions a fork error all deferred fails
    /// with that error instead of being mined empty.
    pub(crate) async fn mine_block_locked(
        &self,
        pool_transactions: Vec<Arc<PoolTransaction<FoundryTxEnvelope>>>,
        pin_timestamp: bool,
        retry_deferred: bool,
    ) -> Result<MinedBlockOutcome<FoundryTxEnvelope>, BlockchainError> {
        self.do_mine_block_locked(pool_transactions, pin_timestamp, retry_deferred, None).await
    }

    /// Replays a transaction-hash fork prefix before the live pool and miner are created.
    pub(crate) async fn apply_fork_transaction_replay(
        &self,
        replay: ForkTransactionReplay,
    ) -> Result<()> {
        let source_chain_id = self.protocol_chain_id();
        let arbitrum_block_numbers = arbitrum::is_arbitrum_chain(source_chain_id).then(|| {
            (
                replay.source_block.header().number(),
                arbitrum_replay_block_number(&replay.source_block),
            )
        });
        let prepared = prepare_fork_transaction_replay(replay, self.is_monad(), self.is_celo())?;
        let fallback_execution_chain_id = self
            .get_fork()
            .map(|fork| fork.execution_chain_id())
            .unwrap_or_else(|| self.chain_id().to());
        let execution_chain_id = prepared.execution_chain_id(fallback_execution_chain_id)?;
        let PreparedForkTransactionReplay {
            transactions,
            beneficiary,
            gas_limit,
            prevrandao,
            source_block,
            timestamp,
            parent_beacon_block_root,
        } = prepared;
        eyre::ensure!(!transactions.is_empty(), "fork transaction replay prefix is empty");
        let next_timestamp = timestamp.checked_add(1).ok_or_else(|| {
            eyre::eyre!("fork transaction replay timestamp cannot be incremented")
        })?;

        let _mining_guard = self.mining.lock().await;
        let current_base_fee = self.base_fee();
        let current_excess_blob_gas_and_price = self.excess_blob_gas_and_price();
        let mut evm_env = self.evm_env.read().clone();
        if evm_env.block_env.basefee == 0 {
            evm_env.cfg_env.disable_base_fee = true;
        }

        let (block_number, best_hash) = self.next_block_number_and_parent()?;
        evm_env.block_env.number = evm_env.block_env.number.saturating_add(U256::ONE);
        evm_env.block_env.basefee = current_base_fee;
        evm_env.block_env.blob_excess_gas_and_price = current_excess_blob_gas_and_price;
        evm_env.block_env.timestamp = U256::from(timestamp);

        let mut prevrandao_input = [0u8; 40];
        prevrandao_input[..32].copy_from_slice(best_hash.as_slice());
        prevrandao_input[32..].copy_from_slice(&block_number.to_le_bytes());
        evm_env.block_env.prevrandao = Some(
            self.cheats.take_next_block_prevrandao().unwrap_or_else(|| keccak256(prevrandao_input)),
        );

        let mut replay_env = evm_env.clone();
        // Execute the prefix with the source block's coinbase so priority fees, COINBASE, and the
        // header miner match the source. Later blocks keep the local beneficiary.
        replay_env.block_env.beneficiary = beneficiary;
        let local_gas_limit = replay_env.block_env.gas_limit;
        if gas_limit != 0 {
            replay_env.block_env.gas_limit = gas_limit;
        }
        replay_env.block_env.prevrandao = prevrandao;
        let blob_excess_gas_and_price = replay_env.block_env.blob_excess_gas_and_price;
        replay_env.block_env.difficulty = source_block.header().difficulty();
        apply_chain_and_block_specific_env_changes_for_chain::<AnyNetwork>(
            &mut replay_env,
            &source_block,
            source_chain_id,
            self.networks,
        );
        replay_env.block_env.blob_excess_gas_and_price = blob_excess_gas_and_price;
        let arbitrum_rpc_block_number = arbitrum_block_numbers.map(|(rpc, evm)| {
            replay_env.block_env.number = evm;
            rpc
        });
        replay_env.cfg_env.chain_id = execution_chain_id;
        apply_chain_specific_tx_replay_env_changes_for_chain(&mut replay_env, source_chain_id);
        let inspector_tx_config = self.inspector_tx_config();

        let scheduled_hardfork = source_hardfork(
            self.networks.execution_network(),
            source_chain_id,
            timestamp,
        )
        .map(|hardfork| {
            arbitrum::block_hardfork(source_chain_id, timestamp, source_block.header().mix_hash())
                .unwrap_or(hardfork)
        });
        #[cfg(feature = "monad")]
        let mut monad_replay = self
            .prepare_monad_fork_replay(source_chain_id, execution_chain_id, timestamp, best_hash)
            .await?;
        #[cfg(feature = "monad")]
        let hardfork = monad_replay
            .as_ref()
            .map(monad::ForkReplay::hardfork)
            .unwrap_or_else(|| scheduled_hardfork.unwrap_or_else(|| self.hardfork()));
        #[cfg(not(feature = "monad"))]
        let hardfork = scheduled_hardfork.unwrap_or_else(|| self.hardfork());
        if !self.is_optimism() && !self.is_tempo() {
            replay_env.cfg_env.spec = SpecId::from(hardfork);
        }
        let replay_spec = SpecId::from(hardfork);
        // Cancun-family execution requires blob excess gas even for non-blob transactions. Some
        // OP Stack source headers omit it, so use the neutral value for historical replay.
        if !self.is_tempo()
            && replay_spec >= SpecId::CANCUN
            && replay_env.block_env.blob_excess_gas_and_price.is_none()
        {
            replay_env.block_env.blob_excess_gas_and_price = Some(BlobExcessGasAndPrice::new(
                0,
                get_blob_base_fee_update_fraction_by_spec_id(replay_spec),
            ));
        }

        #[cfg(feature = "monad")]
        let monad_context = monad_replay.as_mut().and_then(monad::ForkReplay::take_context);
        #[cfg(not(feature = "monad"))]
        let monad_context = None;

        let (block_info, state_changes, block_hash) = {
            let db = self.db.read().await;
            let mut overlay = CacheDB::new(&**db);
            let ExecutedHistoricalReplay {
                block_result,
                transactions,
                transaction_infos,
                state_changes,
            } = self.execute_with_replay_block_executor(
                &overlay,
                &replay_env,
                best_hash,
                arbitrum_rpc_block_number,
                hardfork,
                parent_beacon_block_root,
                &transactions,
                &inspector_tx_config,
                monad_context,
            )?;
            overlay.commit(&state_changes);
            let state_root = overlay.maybe_state_root().unwrap_or_default();
            let mut block_info = self.build_block_info(
                &replay_env,
                best_hash,
                block_number,
                state_root,
                block_result,
                transactions,
                transaction_infos,
                parent_beacon_block_root,
                None,
            );
            if let Some(tempo) = &self.blockchain.storage.read().tempo
                && let FoundryHeader::Tempo(header) = &mut block_info.block.header
            {
                // Keep the source block's own millisecond timestamp (the helper reads it from
                // the block it is given), which already follows its parent's.
                header.timestamp_millis_part = tempo_simulation_parent_fields(&source_block).2;
                tempo.prepare(header, self.tempo_hardfork())?;
            }
            let block_hash = block_info.block.header.hash_slow();
            (block_info, state_changes, block_hash)
        };

        if self.prune_state_history_config.is_state_history_supported() {
            let state = self.db.read().await.current_state();
            self.states.write().insert(best_hash, state);
        }

        let mut db = self.db.write().await;
        let tempo_anchor = self
            .blockchain
            .storage
            .read()
            .tempo
            .as_ref()
            .map(TempoChain::prepare_unsigned_successor)
            .transpose()?;
        db.commit(&state_changes);
        db.insert_block_hash(U256::from(block_number), block_hash);
        if self.is_tempo() {
            crate::eth::backend::tempo::fund_fork_test_accounts(
                &mut **db,
                &evm_env,
                &self.genesis,
                self.hardfork(),
            )?;
        }

        let BlockInfo { block, transactions, receipts } = block_info;
        let header = block.header.clone();
        {
            let mut storage = self.blockchain.storage.write();
            storage.best_number = block_number;
            storage.best_hash = block_hash;
            if let Some(tempo) = &mut storage.tempo {
                tempo.reanchor(tempo_anchor.expect("Tempo replay anchor was prepared"));
            }
            if !self.is_eip3675() {
                storage.total_difficulty =
                    storage.total_difficulty.saturating_add(header.difficulty);
            }
            #[cfg(feature = "monad")]
            if let Some(replay) = &monad_replay {
                let participants =
                    monad::mined_block_participants(&block.body.transactions, &transactions);
                replay.store_metadata(&mut storage, block_hash, participants);
            }
            storage.blocks.insert(block_hash, block);
            storage.hashes.insert(block_number, block_hash);
            for (info, receipt) in transactions.into_iter().zip(receipts) {
                let mined_tx = MinedTransaction { info, receipt, block_hash, block_number };
                storage.transactions.insert(mined_tx.info.transaction_hash, mined_tx);
            }

            if let Some(transaction_block_keeper) = self.transaction_block_keeper
                && storage.blocks.len() > transaction_block_keeper
            {
                let to_clear = block_number
                    .saturating_sub(transaction_block_keeper.try_into().unwrap_or(u64::MAX));
                storage.remove_block_transactions_by_number(to_clear)
            }
        }

        #[cfg(feature = "monad")]
        if let Some(replay) = &monad_replay {
            self.finalize_monad_fork_replay(replay, &mut evm_env);
        }

        self.publish_block_env(evm_env);
        self.fork_replayed_blocks
            .lock()
            .insert(block_hash, ForkReplayedBlock { local_gas_limit, hardfork: Some(hardfork) });
        self.time.reset(timestamp);
        self.time.set_next_block_timestamp(next_timestamp)?;

        #[cfg(feature = "optimism")]
        if self.is_optimism() {
            self.fees.set_optimism_base_fee_rules(header.extra_data());
        }
        let next_block_base_fee = self.fees.get_next_block_base_fee_from_header(&header);
        let blob_params = self.fees.blob_params();
        let next_block_excess_blob_gas = self.networks.next_block_blob_excess_gas(
            blob_params,
            header.excess_blob_gas.unwrap_or_default(),
            header.blob_gas_used.unwrap_or_default(),
            header.base_fee_per_gas.unwrap_or_default(),
        );
        self.fees.set_base_fee(next_block_base_fee);
        self.fees.set_blob_excess_gas_and_price(BlobExcessGasAndPrice::new(
            next_block_excess_blob_gas,
            blob_params.update_fraction as u64,
        ));
        drop(db);
        self.notify_on_new_block(header.into_inner(), block_hash);

        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn execute_with_replay_block_executor(
        &self,
        db: &dyn DatabaseRef,
        evm_env: &EvmEnv,
        parent_hash: B256,
        arbitrum_rpc_block_number: Option<u64>,
        hardfork: FoundryHardfork,
        parent_beacon_block_root: Option<B256>,
        transactions: &[HistoricalReplayTransaction],
        inspector_tx_config: &InspectorTxConfig,
        #[cfg_attr(not(feature = "monad"), allow(unused_variables))] monad_context: Option<
            MonadReplayContext,
        >,
    ) -> Result<ExecutedHistoricalReplay> {
        #[cfg(feature = "monad")]
        let mut monad_context = if self.is_monad() {
            Some(
                monad_context
                    .ok_or_else(|| eyre::eyre!("Monad replay ancestor context is unavailable"))?,
            )
        } else {
            None
        };
        let transitions = self.ethereum_block_transitions(
            evm_env,
            hardfork,
            parent_beacon_block_root,
            BlockExecutionKind::TransactionPrefix,
        );
        let mut opts = self.evm_options_at(evm_env, hardfork);
        if let Some(block_number) = arbitrum_rpc_block_number {
            opts.arbitrum_block_number = Some(block_number);
        }
        with_evm_network!(self.networks.execution_network(), E => {
            // Historical replay has no local blob budget.
            let mut executor = self.block_executor::<E>(
                db,
                evm_env,
                &opts,
                parent_hash,
                transitions,
                self.build_inspector(),
                u64::MAX,
            )?;
            executor
                .apply_pre_execution_changes()
                .wrap_err("failed to apply replay block-start transitions")?;
            // The Monad context recovers authorities with the overrides that the block executes
            // with.
            #[cfg(feature = "monad")]
            let cheats = executor.cheats().cloned().unwrap_or_default();
            let (stored_transactions, transaction_infos) = execute_historical_replay(
                &mut executor,
                transactions,
                inspector_tx_config,
                &mut |_replay| {
                    #[cfg(feature = "monad")]
                    if let Some(context) = monad_context.as_mut() {
                        let tx = PreparedTx::signed(
                            _replay.transaction.inner().clone(),
                            _replay.transaction.signer(),
                        );
                        return TxContext {
                            monad: monad::resolve_execution_context(
                                Some(MonadExecutionContext::Next(context)),
                                &tx,
                                &cheats,
                            ),
                            // The source block is trusted history; only envelopes the source
                            // attributes to the system sender are prepared with it.
                            monad_protocol_replay: true,
                        };
                    }
                    TxContext::default()
                },
            )?;
            let (block_result, state_changes, _) =
                executor.finish().wrap_err("failed to finish replay block execution")?;
            Ok(ExecutedHistoricalReplay {
                block_result,
                transactions: stored_transactions,
                transaction_infos,
                state_changes,
            })
        })
    }

    /// Builds a [`BlockInfo`] from the EVM environment, execution results, and transactions.
    #[allow(clippy::too_many_arguments)]
    fn build_block_info(
        &self,
        evm_env: &EvmEnv,
        parent_hash: B256,
        number: u64,
        state_root: B256,
        block_result: BlockExecutionResult,
        transactions: Vec<MaybeImpersonatedTransaction<FoundryTxEnvelope>>,
        transaction_infos: Vec<TransactionInfo>,
        parent_beacon_block_root: Option<B256>,
        block_access_list: Option<&BlockAccessList>,
    ) -> BlockInfo<N> {
        let header = self.executed_block_header(
            evm_env,
            parent_hash,
            number,
            &block_result,
            parent_beacon_block_root,
            block_access_list,
        );
        self.finish_block_info(
            header,
            state_root,
            block_result.receipts,
            transactions,
            transaction_infos,
        )
    }

    /// Builds the header fields known after execution, before computing the trie roots.
    fn executed_block_header(
        &self,
        evm_env: &EvmEnv,
        parent_hash: B256,
        number: u64,
        block_result: &BlockExecutionResult,
        parent_beacon_block_root: Option<B256>,
        block_access_list: Option<&BlockAccessList>,
    ) -> Header {
        let spec_id = *evm_env.spec_id();
        let is_shanghai = spec_id >= SpecId::SHANGHAI;
        let is_cancun = spec_id >= SpecId::CANCUN;
        let is_prague = spec_id >= SpecId::PRAGUE;

        Header {
            parent_hash,
            ommers_hash: Default::default(),
            beneficiary: evm_env.block_env.beneficiary,
            state_root: Default::default(),
            transactions_root: Default::default(),
            receipts_root: Default::default(),
            logs_bloom: Default::default(),
            difficulty: evm_env.block_env.difficulty,
            number,
            gas_limit: evm_env.block_env.gas_limit,
            gas_used: block_result.gas_used,
            timestamp: evm_env.block_env.timestamp.saturating_to(),
            extra_data: self.fees.base_fee_extra_data(),
            mix_hash: evm_env.block_env.prevrandao.unwrap_or_default(),
            nonce: Default::default(),
            base_fee_per_gas: (spec_id >= SpecId::LONDON).then_some(evm_env.block_env.basefee),
            parent_beacon_block_root: is_cancun
                .then(|| parent_beacon_block_root.unwrap_or_default()),
            blob_gas_used: is_cancun.then_some(block_result.blob_gas_used),
            excess_blob_gas: if is_cancun { evm_env.block_env.blob_excess_gas() } else { None },
            withdrawals_root: is_shanghai.then_some(EMPTY_WITHDRAWALS),
            requests_hash: is_prague.then(|| block_result.requests.requests_hash()),
            block_access_list_hash: block_access_list
                .map(|bal| compute_block_access_list_hash(bal.as_slice())),
            slot_number: None,
        }
    }

    /// Computes the roots and logs bloom for a block that will be returned or published.
    fn finish_block_info(
        &self,
        mut header: Header,
        state_root: B256,
        receipts: Vec<FoundryReceiptEnvelope>,
        transactions: Vec<MaybeImpersonatedTransaction<FoundryTxEnvelope>>,
        transaction_infos: Vec<TransactionInfo>,
    ) -> BlockInfo<N> {
        header.state_root = state_root;
        header.receipts_root = calculate_receipt_root(&receipts);
        for receipt in &receipts {
            header.logs_bloom.accrue_bloom(receipt.logs_bloom());
        }

        let block = create_block(foundry_header(self.fees.tempo_hardfork(), header), transactions);
        BlockInfo { block, transactions: transaction_infos, receipts }
    }

    async fn do_mine_block(
        &self,
        pool_transactions: Vec<Arc<PoolTransaction<FoundryTxEnvelope>>>,
    ) -> Result<MinedBlockOutcome<FoundryTxEnvelope>, BlockchainError> {
        let _mining_guard = self.mining.lock().await;
        self.do_mine_block_locked(pool_transactions, false, false, None).await
    }

    /// Mines a block while the caller holds the mining lock.
    ///
    /// `replaced_block` is the hash of the block a reorg replaces at this height. It salts the
    /// derived `prevrandao`, so the new block never equals the one it replaces. See
    /// [`Self::mine_block_locked`] for `retry_deferred`.
    async fn do_mine_block_locked(
        &self,
        pool_transactions: Vec<Arc<PoolTransaction<FoundryTxEnvelope>>>,
        pin_timestamp: bool,
        retry_deferred: bool,
        replaced_block: Option<B256>,
    ) -> Result<MinedBlockOutcome<FoundryTxEnvelope>, BlockchainError> {
        trace!(target: "backend", "creating new block with {} transactions", pool_transactions.len());

        let (outcome, header, block_hash) = {
            let current_base_fee = self.base_fee();
            let current_excess_blob_gas_and_price = self.excess_blob_gas_and_price();

            let mut evm_env = self.evm_env.read().clone();
            #[cfg(feature = "monad")]
            let execution_chain_id = evm_env.cfg_env.chain_id;
            let hardfork = self.hardfork();

            if evm_env.block_env.basefee == 0 {
                // this is an edge case because the evm fails if `tx.effective_gas_price < base_fee`
                // 0 is only possible if it's manually set
                evm_env.cfg_env.disable_base_fee = true;
            }

            let (block_number, best_hash) = self.next_block_number_and_parent()?;
            let tempo_parent_timestamp_millis =
                self.is_tempo().then(|| self.tempo_timestamp_millis(best_hash));

            // Advance the EVM number independently of the RPC header number. On Arbitrum
            // forks this preserves the L1 number read by NUMBER while the header tracks L2.
            evm_env.block_env.number = evm_env.block_env.number.saturating_add(U256::ONE);

            evm_env.block_env.basefee = current_base_fee;
            evm_env.block_env.blob_excess_gas_and_price = current_excess_blob_gas_and_price;

            // Use the values set via `anvil_setNextBlockPrevRandao` and
            // `anvil_setNextBlockParentBeaconBlockRoot` for this block if provided, otherwise
            // derive `prevrandao` and use the zero root.
            // The overrides are consumed once the block is committed so they only apply to it.
            let next_block = self.cheats.next_block_overrides();
            evm_env.block_env.prevrandao = Some(
                next_block
                    .prevrandao
                    .value
                    .unwrap_or_else(|| derive_prevrandao(best_hash, block_number, replaced_block)),
            );
            let parent_beacon_block_root =
                Some(next_block.parent_beacon_block_root.value.unwrap_or_default());

            let (
                db_guard,
                block_info,
                included,
                stale,
                invalid,
                not_yet_valid,
                block_hash,
                parent_state,
                next_block_base_fee,
                next_block_blob_fees,
                block_access_list,
                account_nonces,
            ) = {
                let mut db = self.db.write().await;

                // finally set the next block timestamp, this is done just before execution, because
                // there can be concurrent requests that can delay acquiring the db lock and we want
                // to ensure the timestamp is as close as possible to the actual execution.
                let mut pending_timestamp = self.prepare_block_timestamp(
                    &**db,
                    evm_env.block_env.timestamp.saturating_to(),
                    pin_timestamp,
                )?;
                // Tempo blocks can share a second but must advance their millisecond timestamps.
                let tempo_timestamp_millis_part = tempo_parent_timestamp_millis.map(|parent| {
                    let millis = tempo_next_timestamp_millis(parent, pending_timestamp.timestamp);
                    pending_timestamp.timestamp = millis / 1000;
                    millis % 1000
                });
                let block_timestamp = pending_timestamp.timestamp;
                evm_env.block_env.timestamp = U256::from(block_timestamp);

                // Forced historical transactions bypass pool admission and are replayed while
                // mining. Keep this exception local to the disposable mining environment.
                let mut mining_evm_env = evm_env.clone();
                if pool_transactions.iter().any(|tx| tx.is_replay) {
                    apply_chain_specific_tx_replay_env_changes_for_chain(
                        &mut mining_evm_env,
                        self.protocol_chain_id(),
                    );
                }

                #[cfg(feature = "base")]
                let (protocol_transactions, system_transaction_count) = {
                    let mut transactions = self.base_system_transactions(
                        &**db,
                        block_number,
                        block_timestamp,
                        best_hash,
                    )?;
                    let system_transaction_count = transactions.len();
                    transactions.extend(pool_transactions);
                    (transactions, system_transaction_count)
                };
                #[cfg(not(feature = "base"))]
                let protocol_transactions = pool_transactions;

                // Transactions print their output once the block is committed, so a failed block
                // that is mined again doesn't print it twice.
                let inspector_tx_config =
                    InspectorTxConfig { defer_output: true, ..self.inspector_tx_config() };
                let gas_config = self.pool_tx_gas_config(&mining_evm_env);

                #[cfg_attr(not(feature = "base"), allow(unused_mut))]
                let ExecutedBlock {
                    pool: mut pool_result,
                    result: block_result,
                    state: block_state,
                    bal: block_access_list,
                    output,
                } = self.execute_with_block_executor(
                    &**db,
                    &mining_evm_env,
                    best_hash,
                    hardfork,
                    parent_beacon_block_root,
                    BlockExecutionKind::Complete,
                    &protocol_transactions,
                    &gas_config,
                    &inspector_tx_config,
                    &|pool_tx, account| {
                        let validation_env =
                            if pool_tx.is_replay { &mining_evm_env } else { &evm_env };
                        self.validate_mining_pool_transaction_for(pool_tx, account, validation_env)
                    },
                )?;

                #[cfg(feature = "base")]
                base::validate_system_transactions(
                    &protocol_transactions[..system_transaction_count],
                    &mut pool_result,
                )?;

                #[cfg_attr(not(feature = "base"), allow(unused_mut))]
                let mut included = pool_result.included;
                // System deposits are generated per block rather than taken from the pool. Report
                // only pool transactions so the pool does not treat every block as progress.
                #[cfg(feature = "base")]
                included.drain(..system_transaction_count);
                let stale = pool_result.stale;
                let invalid = pool_result.invalid;
                // A block that would neither include nor drop a pool transaction because a fork
                // error deferred them would only be empty, so auto mining fails it like a block
                // hitting that error and retries.
                if retry_deferred
                    && included.is_empty()
                    && stale.is_empty()
                    && invalid.is_empty()
                    && let Some(err) = pool_result.fork_error
                {
                    return Err(err);
                }
                let not_yet_valid = pool_result.not_yet_valid;

                let account_nonces = block_state
                    .accounts()
                    .filter_map(|(address, account)| {
                        Some((address, account.current.as_ref()?.nonce))
                    })
                    .collect();
                let parent_state = self
                    .prune_state_history_config
                    .is_state_history_supported()
                    .then(|| db.current_state());
                let mut block_info = self.build_block_info(
                    &mining_evm_env,
                    best_hash,
                    block_number,
                    B256::ZERO,
                    block_result,
                    pool_result.txs,
                    pool_result.tx_info,
                    parent_beacon_block_root,
                    block_access_list.as_ref(),
                );

                if let FoundryHeader::Tempo(header) = &mut block_info.block.header {
                    header.timestamp_millis_part = tempo_timestamp_millis_part.unwrap_or_default();
                    let storage = self.blockchain.storage.read();
                    let tempo = storage.tempo.as_ref().expect("Tempo chain is initialized");
                    tempo.prepare(header, TempoHardfork::from(hardfork))?;
                }

                // The database guard protects the prepared consensus state until publication.
                // Keep the expensive execution commit and state root outside the storage lock.
                db.commit(&block_state);
                output.iter().for_each(TxOutput::print);
                #[cfg(test)]
                if let Some(hook) = self.mining_state_root_hook.lock().as_ref() {
                    hook();
                }
                // The one copy of the live account cache, shared by proof history, the next
                // seal's diff base, and EVM snapshots.
                let proof_state = (matches!(block_info.block.header, FoundryHeader::Tempo(_))
                    && self.get_fork().is_some())
                .then(|| {
                    Arc::new(
                        db.maybe_as_full_db()
                            .expect("a fork database exposes its cached accounts")
                            .clone(),
                    )
                });
                let state_root = proof_state.as_ref().map_or_else(
                    || db.maybe_state_root().unwrap_or_default(),
                    |accounts| {
                        let proof_root = Arc::clone(
                            &self
                                .blockchain
                                .storage
                                .read()
                                .tempo
                                .as_ref()
                                .expect("Tempo chain is initialized")
                                .proof_root,
                        );
                        let (cache, previous) = &mut *proof_root.lock();
                        // Rehash only the paths that changed since the previous seal.
                        cache.record_diff(accounts, previous);
                        let root = cache.root(accounts);
                        *previous = Arc::clone(accounts);
                        root
                    },
                );
                match &mut block_info.block.header {
                    FoundryHeader::Tempo(header) => header.inner.state_root = state_root,
                    FoundryHeader::Ethereum(header) => {
                        header.state_root = state_root;
                        if let Some(root) = self.isthmus_withdrawals_root(&**db) {
                            header.withdrawals_root = Some(root);
                        }
                    }
                }

                // Update the new blockhash in the db itself.
                let block_hash = block_info.block.header.hash_slow();
                if let Some(proof_state) = proof_state {
                    let proof_states =
                        self.tempo_proof_states().expect("Tempo chain is initialized");
                    let mut proof_states = proof_states.write();
                    // Re-mining after a rewind can produce an already cached hash.
                    proof_states.remove_block_states(&[block_hash]);
                    proof_states.insert(block_hash, StateDb::new(SealedAccounts(proof_state)));
                }
                db.insert_block_hash(U256::from(block_info.block.header.number()), block_hash);
                self.time.commit_next_timestamp(pending_timestamp);
                self.cheats.consume_next_block_overrides(&next_block);

                let header = &block_info.block.header;
                let next_block_base_fee = self.fees.get_next_block_base_fee_from_header(header);
                let next_block_excess_blob_gas = self.networks.next_block_blob_excess_gas(
                    self.fees.blob_params(),
                    header.excess_blob_gas.unwrap_or_default(),
                    header.blob_gas_used.unwrap_or_default(),
                    header.base_fee_per_gas.unwrap_or_default(),
                );
                let next_block_blob_fees = BlobExcessGasAndPrice::new(
                    next_block_excess_blob_gas,
                    self.fees.blob_params().update_fraction as u64,
                );

                (
                    db,
                    block_info,
                    included,
                    stale,
                    invalid,
                    not_yet_valid,
                    block_hash,
                    parent_state,
                    next_block_base_fee,
                    next_block_blob_fees,
                    block_access_list,
                    account_nonces,
                )
            };

            // create the new block with the current timestamp
            let BlockInfo { block, transactions, receipts } = block_info;

            let header = block.header.clone();
            #[cfg(feature = "monad")]
            let monad_participants = self
                .is_monad()
                .then(|| monad::mined_block_participants(&block.body.transactions, &transactions));

            if let Some(parent_state) = parent_state {
                self.states.write().insert(best_hash, parent_state);
            }

            trace!(
                target: "backend",
                "Mined block {} with {} tx {:?}",
                block_number,
                transactions.len(),
                transactions.iter().map(|tx| tx.transaction_hash).collect::<Vec<_>>()
            );
            #[cfg(test)]
            let mining_commit_hook = { self.mining_commit_hook.lock().clone() };
            #[cfg(test)]
            if let Some(hook) = mining_commit_hook {
                hook.reached.notify_one();
                hook.resume.notified().await;
            }
            // Pruning reads both state histories. Lock them before storage so a historical reader
            // holding a history write guard delays this publication instead of every storage
            // reader.
            let proof_states = self.tempo_proof_states();
            let history =
                proof_states.as_ref().map(|proof_states| (self.states.read(), proof_states.read()));
            let mut storage = self.blockchain.storage.write();
            if let FoundryHeader::Tempo(header) = &header {
                storage
                    .tempo
                    .as_mut()
                    .expect("Tempo chain is initialized")
                    .finalize(header, TempoHardfork::from(hardfork));
            }
            // update block metadata
            storage.best_number = block_number;
            storage.best_hash = block_hash;
            // Difficulty is removed and not used after Paris (aka TheMerge). Value is replaced with
            // prevrandao. https://github.com/bluealloy/revm/blob/1839b3fce8eaeebb85025576f2519b80615aca1e/crates/interpreter/src/instructions/host_env.rs#L27
            if !self.is_eip3675() {
                storage.total_difficulty =
                    storage.total_difficulty.saturating_add(header.difficulty);
            }

            if let Some(tempo) = &mut storage.tempo {
                tempo.publish(&block);
            }
            storage.blocks.insert(block_hash, block);
            storage.hashes.insert(block_number, block_hash);
            {
                let storage = &mut *storage;
                if let Some(tempo) = &mut storage.tempo
                    && let Some((states, proof_states)) = &history
                {
                    tempo.prune(&storage.hashes, states, proof_states);
                }
            }
            drop(history);
            if let Some(block_access_list) = block_access_list {
                storage.block_access_lists.insert(block_hash, block_access_list);
            }
            #[cfg(feature = "monad")]
            if let Some(participants) = monad_participants {
                monad::store_block_metadata(
                    &mut storage,
                    block_hash,
                    participants,
                    execution_chain_id,
                    hardfork,
                );
            }

            node_info!("");
            // insert all transactions
            for (info, receipt) in transactions.into_iter().zip(receipts) {
                // log some tx info
                node_info!("    Transaction: {:?}", info.transaction_hash);
                if let Some(contract) = &info.contract_address {
                    node_info!("    Contract created: {contract}");
                }
                node_info!("    Gas used: {}", info.gas_used);
                if !info.exit.is_success() {
                    let r = RevertDecoder::new().decode(
                        info.out.as_ref().map(|b| &b[..]).unwrap_or_default(),
                        Some(info.exit),
                    );
                    node_info!("    Error: reverted with: {r}");
                }
                node_info!("");

                let mined_tx = MinedTransaction { info, receipt, block_hash, block_number };
                storage.transactions.insert(mined_tx.info.transaction_hash, mined_tx);
            }

            // remove old transactions that exceed the transaction block keeper
            if let Some(transaction_block_keeper) = self.transaction_block_keeper
                && storage.blocks.len() > transaction_block_keeper
            {
                let to_clear = block_number
                    .saturating_sub(transaction_block_keeper.try_into().unwrap_or(u64::MAX));
                storage.remove_block_transactions_by_number(to_clear)
            }

            // Live execution readers acquire the database read lock before cloning the block
            // environment, next-block fee state, and canonical head. Publish the complete snapshot
            // while retaining the database write lock so readers observe either the parent or newly
            // mined state. The database is always the outer lock, and no path holds a storage,
            // environment, or fee guard while waiting for it, so these acquisitions cannot form a
            // lock cycle.
            self.publish_block_env(evm_env);
            self.fees.set_next_block_fees(next_block_base_fee, next_block_blob_fees);
            let finalization =
                storage.tempo.as_ref().map_or(Ok(None), TempoChain::pending_finalization);
            drop(storage);
            drop(db_guard);
            if let Err(err) = finalization.and_then(|finalization| {
                finalization.map_or(Ok(()), |finalization| finalization.send())
            }) {
                warn!(target: "backend", %err, "failed to publish Tempo finalization");
            }

            self.time.mark_block_created();

            let timestamp = utc_from_secs(header.timestamp);

            node_info!("    Block Number: {}", block_number);
            node_info!("    Block Hash: {:?}", block_hash);
            if timestamp.year() > 9999 {
                // rf2822 panics with more than 4 digits
                node_info!("    Block Time: {:?}\n", timestamp.to_rfc3339());
            } else {
                node_info!("    Block Time: {:?}\n", timestamp.to_rfc2822());
            }

            let outcome = MinedBlockOutcome {
                block_number,
                included,
                stale,
                invalid,
                not_yet_valid,
                account_nonces,
                timestamp: header.timestamp,
                base_fee: header.base_fee_per_gas.unwrap_or_default(),
                blob_base_fee: current_excess_blob_gas_and_price
                    .map_or(0, |blob| blob.blob_gasprice),
            };

            (outcome, header, block_hash)
        };
        // notify all listeners
        self.notify_on_new_block(header.into_inner(), block_hash);

        Ok(outcome)
    }

    /// Mines a replacement block after the caller has rewound the chain for a reorg.
    ///
    /// `replaced_block` is the hash of the removed block at this height. The replacement block
    /// derives its `prevrandao` from it, so the new chain always differs from the old one.
    ///
    /// The caller must hold the mining lock across ancestor selection, rollback, and every
    /// replacement block.
    pub async fn mine_reorg_block(
        &self,
        transactions: Vec<Arc<PoolTransaction<FoundryTxEnvelope>>>,
        replaced_block: B256,
        _mining_guard: &tokio::sync::MutexGuard<'_, ()>,
    ) -> Result<(), BlockchainError> {
        let outcome =
            self.do_mine_block_locked(transactions, false, false, Some(replaced_block)).await?;
        node_info!(
            "    Mined reorg block number {}. With {} valid txs and with invalid {} txs",
            outcome.block_number,
            outcome.included.len(),
            outcome.invalid.len()
        );
        Ok(())
    }

    /// Runs `f` on the state of the reorg block that replaces `replaced_block`, after
    /// `transactions`, the block's transactions so far.
    ///
    /// Only the transactions `state` has not executed yet run, on the block's environment and
    /// `prevrandao`. Each call starts a new block gas budget, so a prefix that fills the block
    /// still runs in full.
    pub(crate) async fn with_reorg_block_state<T>(
        &self,
        state: &mut ReorgBlockState,
        transactions: &[Arc<PoolTransaction<FoundryTxEnvelope>>],
        replaced_block: B256,
        f: impl FnOnce(
            &dyn DatabaseRef,
            BlockEnv,
            Option<MonadReplayContext>,
        ) -> Result<T, BlockchainError>,
    ) -> Result<T, BlockchainError> {
        let db = self.db.read().await;
        // A Monad executor tracks the senders of the whole block, so run the prefix in one go.
        #[cfg(feature = "monad")]
        if self.is_monad() {
            *state = ReorgBlockState::default();
        }
        let mut cache_db = CacheDB { cache: std::mem::take(&mut state.cache), db: &**db };
        let advanced = (|| {
            #[cfg(feature = "base")]
            let first = state.env.is_none();
            let (evm_env, block_number, parent_hash) = match state.env.take() {
                Some(env) => env,
                None => {
                    let (block_number, parent_hash) = self.next_block_number_and_parent()?;
                    let mut evm_env = self.next_evm_env(&**db)?;
                    evm_env.block_env.prevrandao =
                        Some(self.cheats.next_block_overrides().prevrandao.value.unwrap_or_else(
                            || derive_prevrandao(parent_hash, block_number, Some(replaced_block)),
                        ));
                    (evm_env, block_number, parent_hash)
                }
            };

            let new_transactions = &transactions[state.executed..];
            #[cfg(feature = "base")]
            let (new_transactions, system_transaction_count) = {
                let mut system_transactions = if first {
                    self.base_system_transactions(
                        &**db,
                        block_number,
                        evm_env.block_env.timestamp.saturating_to(),
                        parent_hash,
                    )?
                } else {
                    Vec::new()
                };
                let count = system_transactions.len();
                system_transactions.extend_from_slice(new_transactions);
                (system_transactions, count)
            };
            let inspector_tx_config = InspectorTxConfig {
                print_traces: false,
                print_logs: false,
                ..self.inspector_tx_config()
            };
            #[cfg_attr(not(feature = "base"), allow(unused_mut))]
            let ExecutedBlock { pool: mut executed, state: changes, .. } = self
                .execute_with_block_executor(
                    &cache_db,
                    &evm_env,
                    parent_hash,
                    self.hardfork(),
                    Some(
                        self.cheats
                            .next_block_overrides()
                            .parent_beacon_block_root
                            .value
                            .unwrap_or_default(),
                    ),
                    BlockExecutionKind::TransactionPrefix,
                    &new_transactions,
                    &self.pool_tx_gas_config(&evm_env),
                    &inspector_tx_config,
                    &|pool_tx, account| {
                        self.validate_pool_transaction_for(
                            &pool_tx.pending_transaction,
                            account,
                            &evm_env,
                        )
                    },
                )?;
            #[cfg(feature = "base")]
            base::validate_system_transactions(
                &new_transactions[..system_transaction_count],
                &mut executed,
            )
            .map_err(BlockchainError::redact_fork_request)?;
            cache_db.commit(&changes);
            state.executed = transactions.len();
            state.txs.extend(executed.txs);
            state.tx_info.extend(executed.tx_info);
            let context = self.active_monad_context_before_mined_transaction(
                parent_hash,
                &state.txs,
                &state.tx_info,
                state.txs.len(),
            )?;
            let block_env = evm_env.block_env.clone();
            state.env = Some((evm_env, block_number, parent_hash));
            Ok((context, block_env))
        })();
        let (context, block_env) = match advanced {
            Ok(advanced) => advanced,
            Err(err) => {
                // The next call runs the whole prefix again.
                *state = ReorgBlockState::default();
                return Err(err);
            }
        };
        let result = f(&cache_db, block_env, context);
        state.cache = cache_db.cache;
        result
    }

    /// Creates the pending block
    ///
    /// This will execute all transaction in the order they come but will not mine the block
    pub async fn pending_block(
        &self,
        pool_transactions: Vec<Arc<PoolTransaction<FoundryTxEnvelope>>>,
    ) -> Result<BlockInfo<N>, BlockchainError> {
        self.with_pending_block(pool_transactions, |_, block| block).await
    }

    /// Creates the pending block
    ///
    /// This will execute all transaction in the order they come but will not mine the block
    pub async fn with_pending_block<F, T>(
        &self,
        pool_transactions: Vec<Arc<PoolTransaction<FoundryTxEnvelope>>>,
        f: F,
    ) -> Result<T, BlockchainError>
    where
        F: FnOnce(Box<dyn MaybeFullDatabase + '_>, BlockInfo<N>) -> T,
    {
        self.with_pending_execution(
            pool_transactions,
            BlockExecutionKind::Complete,
            |state, mut header, pool, receipts| {
                let root = state.maybe_state_root().unwrap_or_default();
                if let Some(root) = self.isthmus_withdrawals_root(&state) {
                    header.withdrawals_root = Some(root);
                }
                let mut block =
                    self.finish_block_info(header, root, receipts, pool.txs, pool.tx_info);
                // Report the millisecond timestamp the next mined block will use.
                if let FoundryHeader::Tempo(header) = &mut block.block.header {
                    let parent = self.tempo_timestamp_millis(header.inner.parent_hash);
                    header.timestamp_millis_part =
                        tempo_next_timestamp_millis(parent, header.inner.timestamp) % 1000;
                }
                f(Box::new(state), block)
            },
        )
        .await
    }

    /// Executes and commits the pending transactions to a disposable overlay. State reads only
    /// need its environment; consumers returning a block also compute its commitments.
    pub(super) async fn with_pending_execution<F, T>(
        &self,
        pool_transactions: Vec<Arc<PoolTransaction<FoundryTxEnvelope>>>,
        kind: BlockExecutionKind,
        f: F,
    ) -> Result<T, BlockchainError>
    where
        F: FnOnce(
            CacheDB<&dyn Db>,
            Header,
            ExecutedPoolTransactions<FoundryTxEnvelope>,
            Vec<FoundryReceiptEnvelope>,
        ) -> T,
    {
        let db = self.db.read().await;
        let (block_number, parent_hash) = self.next_block_number_and_parent()?;
        let evm_env = self.next_evm_env(&**db)?;
        let mut cache_db = CacheDB::new(&**db);

        #[cfg(feature = "base")]
        let (pool_transactions, system_transaction_count) = {
            let mut transactions = self.base_system_transactions(
                &**db,
                block_number,
                evm_env.block_env.timestamp.saturating_to(),
                parent_hash,
            )?;
            let system_transaction_count = transactions.len();
            transactions.extend(pool_transactions);
            (transactions, system_transaction_count)
        };
        // Read the next block's beacon root override without consuming it, so the pending block
        // sees the root the next mined block will use.
        let parent_beacon_block_root = Some(
            self.cheats.next_block_overrides().parent_beacon_block_root.value.unwrap_or_default(),
        );

        // The pending block is rebuilt for every request that reads it, and its transactions are
        // printed when they are mined, so don't print their logs and traces here.
        let inspector_tx_config = InspectorTxConfig {
            print_traces: false,
            print_logs: false,
            ..self.inspector_tx_config()
        };
        let gas_config = self.pool_tx_gas_config(&evm_env);

        #[cfg_attr(not(feature = "base"), allow(unused_mut))]
        let ExecutedBlock { pool: mut pool_result, result: block_result, state, .. } = self
            .execute_with_block_executor(
                &cache_db,
                &evm_env,
                parent_hash,
                self.hardfork(),
                parent_beacon_block_root,
                kind,
                &pool_transactions,
                &gas_config,
                &inspector_tx_config,
                &|pool_tx, account| {
                    self.validate_pool_transaction_for(
                        &pool_tx.pending_transaction,
                        account,
                        &evm_env,
                    )
                },
            )?;

        #[cfg(feature = "base")]
        base::validate_system_transactions(
            &pool_transactions[..system_transaction_count],
            &mut pool_result,
        )
        .map_err(BlockchainError::redact_fork_request)?;

        cache_db.commit(&state);

        let header = self.executed_block_header(
            &evm_env,
            parent_hash,
            block_number,
            &block_result,
            parent_beacon_block_root,
            None,
        );
        Ok(f(cache_db, header, pool_result, block_result.receipts))
    }
}
