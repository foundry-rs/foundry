//! Transaction and block tracing, replay and debug queries.

use super::*;

impl<N: Network> Backend<N> {
    /// Returns the call traces of a mined transaction, or `None` if it is unknown.
    ///
    /// Mined transactions do not keep their traces, so this replays the transaction on the state of
    /// the parent block. Transactions loaded from older dumps keep the traces that they saved.
    pub(crate) fn trace_mined_transaction<T>(
        &self,
        hash: B256,
        f: impl FnOnce(&MinedTransaction<N>, Vec<CallTraceNode>) -> T,
    ) -> Result<Option<T>, BlockchainError> {
        // Read the block and the records of its transactions in the same chain view, so a reorg
        // cannot move the transaction between the reads.
        let (mut tx, replay) = {
            let storage = self.blockchain.storage.read();
            let Some(tx) = storage.transactions.get(&hash) else { return Ok(None) };
            let replay =
                tx.info.traces.is_empty().then(|| stored_block_replay(&storage, tx.block_hash));
            (tx.clone(), replay)
        };
        let Some(replay) = replay else {
            let traces = std::mem::take(&mut tx.info.traces);
            return Ok(Some(f(&tx, traces)));
        };
        let (block, mined) = replay?;
        self.replay_block_tx_with_inspector(
            &block,
            &mined,
            hash,
            |inspector| inspector.with_tracing_config(TracingInspectorConfig::default_parity()),
            |_, _, inspector, _, _| {
                let tracer = inspector.tracer.expect("the replay inspector traces");
                f(&tx, tracer.into_traces().into_nodes())
            },
        )
        .map(Some)
    }

    /// Returns the traces for the given transaction
    pub(crate) fn mined_parity_trace_transaction(
        &self,
        hash: B256,
    ) -> Result<Option<Vec<LocalizedTransactionTrace>>, BlockchainError> {
        self.trace_mined_transaction(hash, |tx, traces| tx.parity_traces(traces))
    }

    /// Returns the traces for the given block
    pub(crate) fn mined_parity_trace_block(
        &self,
        block: u64,
    ) -> Result<Option<Vec<LocalizedTransactionTrace>>, BlockchainError> {
        let Some(block) = self.get_block(block) else { return Ok(None) };
        self.parity_trace_block(&block).map(Some)
    }

    /// Returns the traces of the stored transactions of a mined block.
    ///
    /// Blocks loaded from older dumps keep the traces that they saved. Other blocks replay on the
    /// state of the parent block.
    pub(super) fn parity_trace_block(
        &self,
        block: &Block,
    ) -> Result<Vec<LocalizedTransactionTrace>, BlockchainError> {
        let saved = {
            let storage = self.blockchain.storage.read();
            block
                .body
                .transactions
                .iter()
                .map(|tx| {
                    let mined = storage.transactions.get(&tx.hash())?;
                    (!mined.info.traces.is_empty())
                        .then(|| mined.parity_traces(mined.info.traces.clone()))
                })
                .collect::<Option<Vec<_>>>()
        };
        if let Some(traces) = saved {
            return Ok(traces.into_iter().flatten().collect());
        }

        let traces = self.replay_block_with_tracer(
            block,
            TracingInspectorConfig::default_parity(),
            |tx, tracer, _, _, _| Ok(tx.parity_traces(tracer.into_traces().into_nodes())),
        )?;
        Ok(traces.into_iter().flatten().collect())
    }

    /// Returns the traces for the given transaction
    pub async fn trace_transaction(
        &self,
        hash: B256,
    ) -> Result<Option<Vec<LocalizedTransactionTrace>>, BlockchainError> {
        if let Some(traces) = self.mined_parity_trace_transaction(hash)? {
            return Ok(Some(traces));
        }

        if let Some(fork) = self.get_fork() {
            return Ok(fork.trace_transaction(hash).await?);
        }

        Ok(None)
    }

    /// Returns the transaction trace at the given trace address, where `[]` is the root call.
    pub async fn trace_get(
        &self,
        hash: B256,
        indices: Vec<Index>,
    ) -> Result<Option<LocalizedTransactionTrace>, BlockchainError> {
        if let Some(traces) = self.mined_parity_trace_transaction(hash)? {
            let trace_address = indices.iter().copied().map(usize::from).collect::<Vec<_>>();
            return Ok(traces.into_iter().find(|trace| trace.trace.trace_address == trace_address));
        }

        if let Some(fork) = self.get_fork() {
            return Ok(fork.trace_get(hash, indices).await?);
        }

        Ok(None)
    }

    /// Returns the traces for the given block
    pub async fn trace_block(
        &self,
        block: BlockNumber,
    ) -> Result<Vec<LocalizedTransactionTrace>, BlockchainError> {
        ensure_mined_trace_block(block)?;
        let number = self.convert_block_number(Some(block));
        if let Some(traces) = self.mined_parity_trace_block(number)? {
            return Ok(traces);
        }

        if let Some(fork) = self.get_fork()
            && fork.predates_fork_inclusive(number)
        {
            return Ok(fork.trace_block(number).await?);
        }

        Err(BlockchainError::BlockNotFound)
    }

    /// Executes a transaction call and returns requested parity trace results.
    pub async fn trace_call(
        &self,
        request: WithOtherFields<TransactionRequest>,
        fee_details: FeeDetails,
        trace_types: HashSet<TraceType>,
        block_request: BlockRequest<FoundryTxEnvelope>,
        block_id: BlockId,
    ) -> Result<TraceResults, BlockchainError>
    where
        Self: TransactionValidator<FoundryTxEnvelope>,
        N: Network<TxEnvelope = FoundryTxEnvelope, ReceiptEnvelope = FoundryReceiptEnvelope>,
    {
        if let BlockRequest::Number(number) = &block_request
            && let Some(fork) = self.get_fork()
            && fork.predates_fork(*number)
        {
            // Delegate the resolved block number so tags (`latest`/`pending`/`safe`/
            // `finalized`) are resolved against the fork's head instead of drifting with
            // the upstream chain. Hashes are forwarded unchanged.
            let resolved = match block_id {
                BlockId::Hash(_) => block_id,
                _ => BlockId::number(*number),
            };
            return Ok(fork.trace_call(request, trace_types, resolved).await?);
        }

        self.prefetch_impersonated_configurable_accounts([request.from]).await;
        self.with_database_at_and_context(Some(block_request), |state, block, mut monad_context| {
            let mut inspector =
                TracingInspector::new(TracingInspectorConfig::from_parity_config(&trace_types));
            let PreparedCall { evm_env, tx, .. } =
                self.prepare_call_env(&*state, request, fee_details, block)?;
            let executed = self.transact_call_with_inspector_ref(
                &*state,
                &evm_env,
                &mut inspector,
                &tx,
                monad_context.as_mut().map(next_monad_context),
            )?;

            parity_trace_results(inspector, &executed, &trace_types, &*state, evm_env.cfg_env.spec)
        })
        .await
    }

    /// Replays all transactions in a block and returns the requested traces for each transaction.
    pub async fn trace_replay_block_transactions(
        &self,
        block: BlockNumber,
        trace_types: HashSet<TraceType>,
    ) -> Result<Vec<TraceResultsWithTransactionHash>, BlockchainError> {
        ensure_mined_trace_block(block)?;
        let block_number = self.convert_block_number(Some(block));

        // Try mined blocks first
        if let Some(results) =
            self.mined_parity_trace_replay_block_transactions(block_number, &trace_types)?
        {
            return Ok(results);
        }

        // Fallback to fork if block predates fork
        if let Some(fork) = self.get_fork()
            && fork.predates_fork_inclusive(block_number)
        {
            return Ok(fork.trace_replay_block_transactions(block_number, trace_types).await?);
        }

        Err(BlockchainError::BlockNotFound)
    }

    /// Replays a mined transaction and returns the requested traces, or `None` if the transaction
    /// is unknown.
    pub async fn trace_replay_transaction(
        &self,
        hash: B256,
        trace_types: HashSet<TraceType>,
    ) -> Result<Option<TraceResultsWithTransactionHash>, BlockchainError> {
        let mined = self.blockchain.storage.read().transactions.contains_key(&hash);

        // If the transaction was mined locally, replay it locally. Do not fall
        // through to the fork when the local replay fails; that would misreport
        // a local data problem as an upstream transaction lookup.
        let full_trace = if mined {
            self.replay_tx_with_inspector(
                hash,
                |inspector| {
                    inspector.with_tracing_config(TracingInspectorConfig::from_parity_config(
                        &trace_types,
                    ))
                },
                |executed, cache_db, inspector, _, env| {
                    parity_trace_results(
                        inspector.tracer.expect("the replay inspector traces"),
                        &executed,
                        &trace_types,
                        cache_db,
                        env.cfg_env.spec,
                    )
                },
            )??
        } else if let Some(fork) = self.get_fork() {
            // Not known locally: forward to the fork if present.
            let Some(full_trace) = fork.trace_replay_transaction(hash, trace_types).await? else {
                return Ok(None);
            };
            full_trace
        } else {
            return Ok(None);
        };

        Ok(Some(TraceResultsWithTransactionHash { transaction_hash: hash, full_trace }))
    }

    /// Traces a raw transaction without committing it to the chain state or mempool.
    pub async fn trace_raw_transaction(
        &self,
        pending_transaction: PendingTransaction<FoundryTxEnvelope>,
        trace_types: HashSet<TraceType>,
        block_request: Option<BlockRequest<FoundryTxEnvelope>>,
    ) -> Result<TraceResults, BlockchainError>
    where
        N: Network<TxEnvelope = FoundryTxEnvelope, ReceiptEnvelope = FoundryReceiptEnvelope>,
    {
        let trace_config = TracingInspectorConfig::from_parity_config(&trace_types);

        self.with_database_at_and_context(block_request, |state, block_env, mut monad_context| {
            let mut evm_env = self.evm_env.read().clone();
            evm_env.block_env = block_env;
            // A signed transaction cannot be impersonated, so reject senders with code that is not
            // an EIP-7702 delegation, as block execution would.
            evm_env.cfg_env.disable_eip3607 = false;

            let mut inspector = TracingInspector::new(trace_config);
            let executed = self.transact_envelope_with_inspector_ref_and_context(
                &*state,
                &evm_env,
                &mut inspector,
                &pending_transaction,
                monad_context.as_mut().map(next_monad_context),
            )?;

            parity_trace_results(inspector, &executed, &trace_types, &*state, evm_env.cfg_env.spec)
        })
        .await
    }

    /// Traces calls sequentially against a shared in-memory state.
    pub async fn trace_call_many(
        &self,
        calls: Vec<(WithOtherFields<TransactionRequest>, HashSet<TraceType>)>,
        block_request: Option<BlockRequest<FoundryTxEnvelope>>,
    ) -> Result<Vec<TraceResults>, BlockchainError>
    where
        N: Network<TxEnvelope = FoundryTxEnvelope, ReceiptEnvelope = FoundryReceiptEnvelope>,
    {
        let senders = calls.iter().map(|(request, _)| request.from).collect::<Vec<_>>();
        self.prefetch_impersonated_configurable_accounts(senders).await;
        self.with_database_at_and_context(block_request, |state, block_env, mut monad_context| {
            let mut cache_db = CacheDB::new(&*state);
            let mut results = Vec::with_capacity(calls.len());
            let mut calls = calls.into_iter().peekable();

            while let Some((request, trace_types)) = calls.next() {
                let fee_details = FeeDetails::new(
                    request.gas_price,
                    request.max_fee_per_gas,
                    request.max_priority_fee_per_gas,
                    request.max_fee_per_blob_gas,
                )?
                .or_zero_fees();
                let PreparedCall { evm_env, mut tx, simulated_tempo_tx, .. } =
                    self.prepare_call_env(&cache_db, request, fee_details, block_env.clone())?;
                apply_tempo_envelope_identity(&mut tx, simulated_tempo_tx.as_ref());

                let trace_config = TracingInspectorConfig::from_parity_config(&trace_types);
                let mut inspector = TracingInspector::new(trace_config);
                let executed = self.transact_call_with_inspector_ref(
                    &cache_db,
                    &evm_env,
                    &mut inspector,
                    &tx,
                    monad_context.as_mut().map(next_monad_context),
                )?;

                let trace_result = parity_trace_results(
                    inspector,
                    &executed,
                    &trace_types,
                    &cache_db,
                    evm_env.cfg_env.spec,
                )?;
                results.push(trace_result);

                if calls.peek().is_some() {
                    commit_pending(&mut cache_db, &executed.state);
                }
            }

            Ok(results)
        })
        .await
    }

    /// Returns the trace results for all transactions in a mined block by replaying them
    fn mined_parity_trace_replay_block_transactions(
        &self,
        block_number: u64,
        trace_types: &HashSet<TraceType>,
    ) -> Result<Option<Vec<TraceResultsWithTransactionHash>>, BlockchainError> {
        let Some(block) = self.get_block(block_number) else { return Ok(None) };
        let trace_config = TracingInspectorConfig::from_parity_config(trace_types);
        self.replay_block_with_tracer(&block, trace_config, |tx, tracer, executed, db, spec| {
            let full_trace = parity_trace_results(tracer, executed, trace_types, db, spec)?;
            Ok(TraceResultsWithTransactionHash {
                transaction_hash: tx.info.transaction_hash,
                full_trace,
            })
        })
        .map(Some)
    }

    /// Keep the parent state locked during replay, upgrading only for a disk lookup.
    pub(super) fn with_parent_state<T>(
        &self,
        block: &Block,
        replay: impl FnOnce(&StateDb) -> Result<T, BlockchainError>,
    ) -> Result<T, BlockchainError> {
        let hash = &block.header.parent_hash;
        let states = self.states.upgradable_read();
        if let Some(state) = states.get_state(hash) {
            return replay(state);
        }

        let mut states = RwLockUpgradableReadGuard::upgrade(states);
        let state = states
            .get_on_disk_state(hash)
            .ok_or(BlockchainError::HistoricalStateUnavailable(block.header.number()))?;
        replay(state)
    }

    /// Replays the transactions of a mined block on the parent state and traces each of them.
    ///
    /// `f` receives the stored record, tracer, and result of each transaction, and the state
    /// before it.
    fn replay_block_with_tracer<T>(
        &self,
        block: &Block,
        trace_config: TracingInspectorConfig,
        mut f: impl FnMut(
            &MinedTransaction<N>,
            TracingInspector,
            &Executed,
            &dyn DatabaseRef,
            SpecId,
        ) -> Result<T, BlockchainError>,
    ) -> Result<Vec<T>, BlockchainError> {
        // Blocks without transactions, such as genesis, have nothing to replay.
        if block.body.transactions.is_empty() {
            return Ok(Vec::new());
        }
        // Check the parent state before the records are read, so scans that skip blocks without
        // it pay one lookup per block.
        if !self.states.read().contains(&block.header.parent_hash) {
            return Err(BlockchainError::HistoricalStateUnavailable(block.header.number()));
        }

        let mined = self.mined_block_transactions(block)?;
        self.with_parent_state(block, |parent_state| {
            let (mut cache_db, evm_env, hardfork) =
                self.prepare_block_replay(block, &mined, parent_state)?;
            let monad_context = self.active_monad_context_for_mined_block(block, &mined)?;
            let mut results = Vec::with_capacity(block.body.transactions.len());
            for (index, (tx_envelope, mined)) in
                block.body.transactions.iter().zip(&mined).enumerate()
            {
                let mut inspector =
                    self.build_replay_inspector(&mined.info).with_tracing_config(trace_config);
                let pending_tx =
                    self.pending_mined_transaction(tx_envelope.clone(), &mined.info)?;
                let transaction_context = monad_execution_context_at(monad_context.as_ref(), index);
                let executed = self.replay_envelope_with_inspector_ref_and_context(
                    &cache_db,
                    &evm_env,
                    &mut inspector,
                    &pending_tx,
                    EnvelopeExecution::replay(transaction_context, hardfork, &mined.info),
                )?;
                ensure_replay_matches_mined(&mined.info, &executed)?;
                let tracer = inspector.tracer.expect("the replay inspector traces");
                results.push(f(mined, tracer, &executed, &cache_db, evm_env.cfg_env.spec)?);
                commit_pending(&mut cache_db, &executed.state);
            }
            Ok(results)
        })
    }

    /// Replays the mined transaction `hash` on the parent state.
    ///
    /// `inspector` builds on the replay inspector, which reverts malformed console calls when
    /// mining did. Inspectors that do not build on it can fail with a replay mismatch on such
    /// calls.
    fn replay_tx_with_inspector<I, F, T>(
        &self,
        hash: B256,
        inspector: impl FnOnce(AnvilInspector) -> I,
        f: F,
    ) -> Result<T, BlockchainError>
    where
        I: AnyInspector,
        F: FnOnce(Executed, &dyn DatabaseRef, I, PreparedTx, EvmEnv) -> T,
    {
        let (block, mined) = {
            let storage = self.blockchain.storage.read();
            let MinedTransaction { block_hash, .. } =
                storage.transactions.get(&hash).ok_or(BlockchainError::TransactionNotFound)?;
            stored_block_replay(&storage, *block_hash)?
        };
        self.replay_block_tx_with_inspector(&block, &mined, hash, inspector, f)
    }

    /// Replays the transaction `hash` of a mined block, whose transactions have the stored records
    /// `mined`, on the parent state.
    fn replay_block_tx_with_inspector<I, F, T>(
        &self,
        block: &Block,
        mined: &[MinedTransaction<N>],
        hash: B256,
        inspector: impl FnOnce(AnvilInspector) -> I,
        f: F,
    ) -> Result<T, BlockchainError>
    where
        I: AnyInspector,
        F: FnOnce(Executed, &dyn DatabaseRef, I, PreparedTx, EvmEnv) -> T,
    {
        let index = block
            .body
            .transactions
            .iter()
            .position(|tx| tx.hash() == hash)
            .expect("transaction not found in block");
        let target = &mined[index].info;

        self.with_parent_state(block, |parent_state| {
            let (cache_db, evm_env, hardfork) =
                self.replay_mined_transaction_prefix(block, mined, parent_state, index)?;

            let target_tx = block.body.transactions[index].clone();
            let target_tx = self.pending_mined_transaction(target_tx, target)?;
            let monad_context = self.active_monad_context_for_mined_block(block, mined)?;
            let transaction_context = monad_execution_context_at(monad_context.as_ref(), index);
            let mut inspector = inspector(self.build_replay_inspector(target));
            let executed = self.replay_envelope_with_inspector_ref_and_context(
                &cache_db,
                &evm_env,
                &mut inspector,
                &target_tx,
                EnvelopeExecution::replay(transaction_context, hardfork, target),
            )?;
            ensure_replay_matches_mined(target, &executed)?;
            let prepared = PreparedTx::pending(&target_tx);

            Ok(f(executed, &cache_db, inspector, prepared, evm_env))
        })
    }

    // Returns the traces matching a given filter
    pub async fn trace_filter(
        &self,
        filter: TraceFilter,
    ) -> Result<Vec<LocalizedTransactionTrace>, BlockchainError> {
        let block_option = filter
            .block_option()
            .map_err(|err| BlockchainError::RpcError(RpcError::invalid_params(err.to_string())))?;
        let matcher = filter.matcher();
        let traces = match block_option {
            TraceFilterBlockOption::AtBlockHash(hash) => {
                // Resolve canonicality and check the stored transactions in the same chain view.
                let block = {
                    let storage = self.blockchain.storage.read();
                    if let Some(block) = storage.blocks.get(&hash) {
                        let number = block.header.number();
                        if number > storage.best_number
                            || storage.hashes.get(&number) != Some(&hash)
                        {
                            return Err(BlockchainError::BlockNotFound);
                        }
                        if block.body.transactions.is_empty()
                            && block.header.transactions_root() != EMPTY_ROOT_HASH
                        {
                            return Err(BlockchainError::DataUnavailable);
                        }
                        for tx in &block.body.transactions {
                            let mined = storage
                                .transactions
                                .get(&tx.hash())
                                .ok_or(BlockchainError::DataUnavailable)?;
                            if mined.block_hash != hash {
                                return Err(BlockchainError::DataUnavailable);
                            }
                        }
                        Some(block.clone())
                    } else {
                        None
                    }
                };
                if let Some(block) = block {
                    self.parity_trace_block(&block)?
                } else if let Some(fork) = self.get_fork() {
                    fork.trace_block_by_hash(hash).await?
                } else {
                    return Err(BlockchainError::BlockNotFound);
                }
            }
            TraceFilterBlockOption::Range { from_block, to_block } => {
                let best_number = self.best_number();
                let start = from_block.unwrap_or(best_number);
                let end = to_block.unwrap_or(best_number);
                if start > best_number || end > best_number {
                    return Err(BlockchainError::BlockNotFound);
                }
                if start > end {
                    return Err(BlockchainError::RpcError(RpcError::invalid_params(
                        "invalid block range, ensure that to block is greater than from block"
                            .to_string(),
                    )));
                }
                if end - start > 300 {
                    return Err(BlockchainError::RpcError(RpcError::invalid_params(
                        "block range too large, currently limited to 300".to_string(),
                    )));
                }
                let mut trace_tasks = vec![];
                for num in start..=end {
                    trace_tasks.push(self.trace_block(num.into()));
                }
                futures::future::try_join_all(trace_tasks).await?.into_iter().flatten().collect()
            }
        };
        let filtered_traces = traces.into_iter().filter(|trace| matcher.matches(&trace.trace));

        // Apply after and count
        let filtered_traces: Vec<_> = if let Some(after) = filter.after {
            filtered_traces.skip(after as usize).collect()
        } else {
            filtered_traces.collect()
        };

        let filtered_traces: Vec<_> = if let Some(count) = filter.count {
            filtered_traces.into_iter().take(count as usize).collect()
        } else {
            filtered_traces
        };

        Ok(filtered_traces)
    }
}

impl<N: Network> Backend<N>
where
    Self: TransactionValidator<FoundryTxEnvelope>,
    N: Network<TxEnvelope = FoundryTxEnvelope, ReceiptEnvelope = FoundryReceiptEnvelope>,
{
    /// Traces the transaction with the js tracer
    #[cfg(feature = "js-tracer")]
    pub async fn trace_tx_with_js_tracer(
        &self,
        hash: B256,
        code: String,
        opts: GethDebugTracingOptions,
    ) -> Result<GethTrace, BlockchainError> {
        // Boa is thread-local: construct, execute and drop the inspector before any await.
        let trace = {
            let context = self.blockchain.storage.read().transactions.get(&hash).map(|tx| {
                TransactionContext {
                    block_hash: Some(tx.block_hash),
                    tx_index: Some(tx.info.transaction_index as usize),
                    tx_hash: Some(hash),
                }
            });
            let inspector = JsInspector::with_transaction_context(
                code,
                opts.tracer_config.clone().into_json(),
                context.unwrap_or_default(),
            )
            .map_err(|err| RpcError::invalid_params(err.to_string()))?;
            self.replay_tx_with_inspector(
                hash,
                |_| inspector,
                |executed, db, mut inspector, tx, env| {
                    with_evm_network!(self.networks.execution_network(), E => {
                        js_trace_result::<E>(&mut inspector, executed, &tx, &env, db)
                    })
                },
            )
        };
        match trace {
            Ok(trace) => trace,
            Err(BlockchainError::TransactionNotFound) => {
                if let Some(fork) = self.get_fork() {
                    return Ok(fork.debug_trace_transaction(hash, opts).await?);
                }
                Err(BlockchainError::TransactionNotFound)
            }
            Err(err) => Err(err),
        }
    }
}

impl<N: Network> Backend<N>
where
    N: Network<TxEnvelope = FoundryTxEnvelope, ReceiptEnvelope = FoundryReceiptEnvelope>,
{
    /// Returns opcode gas usage for the given transaction.
    pub async fn trace_transaction_opcode_gas(
        &self,
        hash: B256,
    ) -> Result<Option<TransactionOpcodeGas>, BlockchainError> {
        match self.replay_tx_with_inspector(
            hash,
            |_| OpcodeGasInspector::new(),
            move |_, _, inspector, _, _| TransactionOpcodeGas {
                transaction_hash: hash,
                opcode_gas: inspector.opcode_gas_iter().collect(),
            },
        ) {
            Ok(trace) => Ok(Some(trace)),
            Err(BlockchainError::TransactionNotFound) => {
                if let Some(fork) = self.get_fork() {
                    return Ok(fork.trace_transaction_opcode_gas(hash).await?);
                }

                Ok(None)
            }
            Err(err) => Err(err),
        }
    }

    /// Returns opcode gas usage for all transactions in the given block.
    pub async fn trace_block_opcode_gas(
        &self,
        block_id: BlockId,
    ) -> Result<Option<BlockOpcodeGas>, BlockchainError> {
        if let Some((block, block_hash)) = self.get_block_with_hash(block_id) {
            return self.mined_block_opcode_gas(&block, block_hash).map(Some);
        }

        if let Some(fork) = self.get_fork() {
            let number = self.ensure_block_number(Some(block_id)).await?;
            if fork.predates_fork_inclusive(number) {
                // Delegate the resolved block number so tags (`latest`/`pending`/`safe`/
                // `finalized`) are resolved against the fork's head instead of drifting with
                // the upstream chain. Hashes are forwarded unchanged.
                let resolved = match block_id {
                    BlockId::Hash(_) => block_id,
                    _ => BlockId::number(number),
                };
                return Ok(fork.trace_block_opcode_gas(resolved).await?);
            }
        }

        Err(BlockchainError::BlockNotFound)
    }

    fn mined_block_opcode_gas(
        &self,
        block: &Block,
        block_hash: B256,
    ) -> Result<BlockOpcodeGas, BlockchainError> {
        // Genesis has no parent state or protocol pre-execution to replay.
        if block.header.number() == self.genesis_number() {
            return Ok(BlockOpcodeGas {
                block_hash,
                block_number: block.header.number(),
                transactions: Vec::new(),
            });
        }

        let mined = self.mined_block_transactions(block)?;
        let transactions = self.with_parent_state(block, |parent_state| {
            let (mut cache_db, evm_env, hardfork) =
                self.prepare_block_replay(block, &mined, parent_state)?;
            let mut transactions = Vec::with_capacity(block.body.transactions.len());
            let monad_context = self.active_monad_context_for_mined_block(block, &mined)?;

            for (tx_envelope, mined) in block.body.transactions.iter().zip(&mined) {
                let mut inspector = OpcodeGasInspector::new();
                let pending_tx =
                    self.pending_mined_transaction(tx_envelope.clone(), &mined.info)?;
                let transaction_context =
                    monad_execution_context_at(monad_context.as_ref(), transactions.len());
                let executed = self.replay_envelope_with_inspector_ref_and_context(
                    &cache_db,
                    &evm_env,
                    &mut inspector,
                    &pending_tx,
                    EnvelopeExecution::replay(transaction_context, hardfork, &mined.info),
                )?;
                ensure_replay_matches_mined(&mined.info, &executed)?;

                transactions.push(TransactionOpcodeGas {
                    transaction_hash: tx_envelope.hash(),
                    opcode_gas: inspector.opcode_gas_iter().collect(),
                });

                commit_pending(&mut cache_db, &executed.state);
            }

            Ok(transactions)
        })?;

        Ok(BlockOpcodeGas { block_hash, block_number: block.header.number(), transactions })
    }

    /// Returns a best-effort execution witness for the given block, in the same format as reth's
    /// `debug_executionWitness`.
    ///
    /// Anvil does not track which state a block's execution actually touched, so this returns a
    /// witness for the entire parent state instead: the RLP encoding of every node of the parent
    /// state trie (including all storage tries), all contract codes, and the preimages of all
    /// account addresses and storage slots. This is a strict superset of the minimal witness, so
    /// stateless re-execution of the block against it works, but the witness size grows with the
    /// total state instead of the state accessed by the block.
    ///
    /// Limitations:
    /// - Not supported while forking: only remotely accessed accounts are known locally, and the
    ///   locally computed state roots do not match the remote chain's roots.
    /// - The parent block's state must still be available in the state history, i.e. it must not
    ///   have been discarded via `--prune-history`.
    /// - The genesis block has no witness since it has no parent state.
    /// - `headers` contains the ancestor headers within the 256 block `BLOCKHASH` window that are
    ///   known locally, which may be fewer than 256.
    pub async fn debug_execution_witness(
        &self,
        block: BlockNumber,
    ) -> Result<ExecutionWitness, BlockchainError> {
        let number = self.convert_block_number(Some(block));
        let best = self.best_number();
        if number > best {
            return Err(BlockchainError::BlockOutOfRange(best, number));
        }
        let genesis = if self.is_fork() { 0 } else { self.genesis_number() };
        let Some(parent) = (number > genesis).then(|| number - 1) else {
            return Err(BlockchainError::Message(
                "genesis block has no parent state to build a witness from".to_string(),
            ));
        };

        let mut headers = Vec::new();
        for ancestor in (number.saturating_sub(BLOCK_HASH_HISTORY)..number).rev() {
            let Some(header) =
                self.with_block(ancestor, |block| alloy_rlp::encode(&block.header).into())
            else {
                break;
            };
            headers.push(header);
        }

        self.with_database_at(Some(BlockRequest::Number(parent)), |state, _| {
            let Some(accounts) = state.maybe_full_db() else {
                return Err(BlockchainError::Message(
                    "debug_executionWitness is not supported while forking".to_string(),
                ));
            };

            let (_, nodes) = state_trie_witness(&accounts);
            let mut codes = Vec::new();
            let mut seen_codes = B256Set::default();
            let mut keys = Vec::new();
            for (address, account) in &accounts {
                keys.push(Bytes::copy_from_slice(address.as_slice()));
                for slot in account.storage.keys() {
                    keys.push(Bytes::from(slot.to_be_bytes::<32>()));
                }
                if !account.info.is_empty_code_hash() && seen_codes.insert(account.info.code_hash) {
                    let code = match &account.info.code {
                        Some(code) => code.original_bytes(),
                        None => state.code_by_hash_ref(account.info.code_hash)?.original_bytes(),
                    };
                    codes.push(code);
                }
            }
            keys.sort_unstable();
            keys.dedup();

            Ok(ExecutionWitness { state: nodes, codes, keys, headers })
        })
        .await?
    }

    /// Returns account information after replaying a block through the transaction at `tx_index`.
    pub async fn debug_account_info_at(
        &self,
        block_id: BlockId,
        tx_index: Index,
        address: Address,
    ) -> Result<Option<RpcAccountInfo>, BlockchainError> {
        if let Some((block, _)) = self.get_block_with_hash(block_id) {
            return self.mined_debug_account_info_at(&block, tx_index, address).map(Some);
        }

        if let Some(fork) = self.get_fork() {
            let number = self.ensure_block_number(Some(block_id)).await?;
            if fork.predates_fork_inclusive(number) {
                // Delegate the resolved block number so tags (`latest`/`pending`/`safe`/
                // `finalized`) are resolved against the fork's head instead of drifting with
                // the upstream chain. Hashes are forwarded unchanged.
                let resolved = match block_id {
                    BlockId::Hash(_) => block_id,
                    _ => BlockId::number(number),
                };
                return Ok(fork.debug_account_info_at(resolved, tx_index, address).await?);
            }
        }

        Err(BlockchainError::BlockNotFound)
    }

    fn mined_debug_account_info_at(
        &self,
        block: &Block,
        tx_index: Index,
        address: Address,
    ) -> Result<RpcAccountInfo, BlockchainError> {
        let tx_index = tx_index.0;
        let transaction_count = block.body.transactions.len();
        if tx_index >= transaction_count {
            return Err(BlockchainError::RpcError(RpcError::invalid_params(format!(
                "tx_index {tx_index} out of bounds for block with {transaction_count} transactions"
            ))));
        }

        let mined = self.mined_block_transactions(block)?;
        self.with_parent_state(block, |parent_state| {
            let (cache_db, _, _) =
                self.replay_mined_transaction_prefix(block, &mined, parent_state, tx_index + 1)?;
            let account = cache_db.basic_ref(address)?.unwrap_or_default();
            let code = self.get_code_with_state(&cache_db, address)?;
            Ok(rpc_account_info(&account, code))
        })
    }

    /// Returns the traces for the given transaction
    pub async fn debug_trace_transaction(
        &self,
        hash: B256,
        opts: GethDebugTracingOptions,
    ) -> Result<GethTrace, BlockchainError> {
        #[cfg(feature = "js-tracer")]
        if let Some(tracer_type) = opts.tracer.as_ref()
            && tracer_type.is_js()
        {
            return self
                .trace_tx_with_js_tracer(hash, tracer_type.as_str().to_string(), opts.clone())
                .await;
        }

        if let Some(trace) = self.mined_geth_trace_transaction(hash, opts.clone()).await {
            return trace;
        }

        if let Some(fork) = self.get_fork() {
            return Ok(fork.debug_trace_transaction(hash, opts).await?);
        }

        Err(BlockchainError::TransactionNotFound)
    }

    /// Returns geth-style traces for all transactions in an RLP-encoded block.
    pub async fn debug_trace_block(
        &self,
        rlp_block: Bytes,
        opts: GethDebugTracingOptions,
    ) -> Result<Vec<TraceResult>, BlockchainError> {
        let mut rlp = rlp_block.as_ref();
        let block = Block::<FoundryTxEnvelope>::decode(&mut rlp).map_err(|err| {
            BlockchainError::RpcError(RpcError::invalid_params(format!(
                "failed to decode block: {err}"
            )))
        })?;
        if !rlp.is_empty() {
            return Err(BlockchainError::RpcError(RpcError::invalid_params(
                "failed to decode block: trailing bytes".to_string(),
            )));
        }

        self.debug_trace_block_by_hash(block.header.hash_slow(), opts).await
    }

    /// Returns geth-style traces for all transactions in a block by hash.
    pub async fn debug_trace_block_by_hash(
        &self,
        block_hash: B256,
        opts: GethDebugTracingOptions,
    ) -> Result<Vec<TraceResult>, BlockchainError> {
        if let Some(block) = self.blockchain.get_block_by_hash(&block_hash) {
            return self.debug_trace_mined_block(&block, opts).await;
        }

        if let Some(fork) = self.get_fork() {
            return Ok(fork.debug_trace_block_by_hash(block_hash, opts).await?);
        }

        Err(BlockchainError::BlockNotFound)
    }

    /// Returns geth-style traces for all transactions in a block by number.
    pub async fn debug_trace_block_by_number(
        &self,
        block_number: BlockNumber,
        opts: GethDebugTracingOptions,
    ) -> Result<Vec<TraceResult>, BlockchainError> {
        // `pending` resolves to the head, which on a fresh node is the untraceable genesis block.
        // The pending block builds on top of it, so keep returning the empty genesis traces.
        if block_number.is_pending()
            && let Some(head) = self.get_block_by_hash(self.best_hash())
            && self.is_local_genesis(&head)
        {
            return Ok(Vec::new());
        }
        let number = self.convert_block_number(Some(block_number));

        if let Some(block) = self.get_block(BlockId::number(number)) {
            return self.debug_trace_mined_block(&block, opts).await;
        }

        if let Some(fork) = self.get_fork() {
            return Ok(fork.debug_trace_block_by_number(number, opts).await?);
        }

        Err(BlockchainError::BlockNotFound)
    }

    async fn debug_trace_mined_block(
        &self,
        block: &Block,
        opts: GethDebugTracingOptions,
    ) -> Result<Vec<TraceResult>, BlockchainError> {
        // Like geth, the genesis block cannot be traced, as it has no parent state to replay from.
        if self.is_local_genesis(block) {
            return Err(BlockchainError::RpcError(RpcError {
                code: ErrorCode::ServerError(-32000),
                message: "genesis is not traceable".into(),
                data: None,
            }));
        }
        if block.body.transactions.is_empty() {
            return Ok(Vec::new());
        }

        // A single transaction has no prefix replay to share.
        if block.body.transactions.len() > 1 {
            let traces = match &opts.tracer {
                Some(GethDebugTracerType::BuiltInTracer(
                    GethDebugBuiltInTracerType::CallTracer,
                )) => {
                    call_config_from_tracer_config(opts.tracer_config.clone())
                        .ok()
                        .map(|config| self.replay_block_call_tracer_traces(block, config))
                }
                None => Some(self.replay_block_geth_traces(
                    block,
                    TracingInspectorConfig::from_geth_config(&opts.config),
                    |inspector, gas_used, failed, output| {
                        inspector
                            .geth_builder()
                            .geth_traces(gas_used, failed, output, opts.config)
                            .into()
                    },
                )),
                _ => None,
            };
            if let Some(Ok(traces)) = traces {
                return Ok(traces);
            }
        }

        // Preserve per-transaction errors and fork lookup when sequential replay is unavailable.
        let mut traces = Vec::with_capacity(block.body.transactions.len());
        for tx in &block.body.transactions {
            let tx_hash = tx.hash();
            traces.push(match self.debug_trace_transaction(tx_hash, opts.clone()).await {
                Ok(result) => TraceResult::Success { result, tx_hash: Some(tx_hash) },
                Err(error) => {
                    TraceResult::Error { error: error.to_string(), tx_hash: Some(tx_hash) }
                }
            });
        }
        Ok(traces)
    }

    /// Returns whether `block` is the earliest block of a local chain, whose parent is not stored.
    ///
    /// Checks the parent instead of the configured genesis number or hash, which can point at a
    /// block with a known parent after `--init` or `anvil_loadState`. Forked chains are excluded,
    /// as their local blocks build on fork blocks that are not stored locally.
    fn is_local_genesis(&self, block: &Block) -> bool {
        !self.is_fork()
            && !self.blockchain.storage.read().blocks.contains_key(&block.header.parent_hash)
    }

    /// Replays a local block for callTracer, retaining Tempo handler logs on reverted roots.
    fn replay_block_call_tracer_traces(
        &self,
        block: &Block,
        call_config: CallConfig,
    ) -> Result<Vec<TraceResult>, BlockchainError> {
        let tracing_config = TracingInspectorConfig::from_geth_call_config(&call_config);
        let mined = self.mined_block_transactions(block)?;
        self.with_parent_state(block, |parent_state| {
            let (mut cache_db, evm_env, hardfork) =
                self.prepare_block_replay(block, &mined, parent_state)?;
            let monad_context = self.active_monad_context_for_mined_block(block, &mined)?;
            let mut traces = Vec::with_capacity(block.body.transactions.len());
            for (index, (tx, mined)) in block.body.transactions.iter().zip(&mined).enumerate() {
                let mined = &mined.info;
                let mut inspector =
                    self.build_replay_inspector(mined).with_tracing_config(tracing_config);
                let pending = self.pending_mined_transaction(tx.clone(), mined)?;
                let transaction_context = monad_execution_context_at(monad_context.as_ref(), index);
                let executed = self.replay_envelope_with_inspector_ref_and_context(
                    &cache_db,
                    &evm_env,
                    &mut inspector,
                    &pending,
                    EnvelopeExecution::replay(transaction_context, hardfork, mined),
                )?;
                ensure_replay_matches_mined(mined, &executed)?;
                traces.push(TraceResult::Success {
                    result: inspector
                        .into_geth_call_traces(
                            call_config,
                            tx.gas_limit(),
                            mined.gas_used,
                            &executed.result.logs,
                        )
                        .into(),
                    tx_hash: Some(tx.hash()),
                });
                commit_pending(&mut cache_db, &executed.state);
            }
            Ok(traces)
        })
    }

    /// Replays a local block once, keeping each transaction's committed state for the next call.
    fn replay_block_geth_traces(
        &self,
        block: &Block,
        tracing_config: TracingInspectorConfig,
        build_trace: impl Fn(&TracingInspector, u64, bool, Bytes) -> GethTrace,
    ) -> Result<Vec<TraceResult>, BlockchainError> {
        let mined = self.mined_block_transactions(block)?;
        self.with_parent_state(block, |parent_state| {
            let (mut cache_db, evm_env, hardfork) =
                self.prepare_block_replay(block, &mined, parent_state)?;
            let monad_context = self.active_monad_context_for_mined_block(block, &mined)?;
            let mut traces = Vec::with_capacity(block.body.transactions.len());
            for (index, (tx, mined)) in block.body.transactions.iter().zip(&mined).enumerate() {
                let mined = &mined.info;
                let mut inspector =
                    self.build_replay_inspector(mined).with_tracing_config(tracing_config);
                let pending = self.pending_mined_transaction(tx.clone(), mined)?;
                let transaction_context = monad_execution_context_at(monad_context.as_ref(), index);
                let executed = self.replay_envelope_with_inspector_ref_and_context(
                    &cache_db,
                    &evm_env,
                    &mut inspector,
                    &pending,
                    EnvelopeExecution::replay(transaction_context, hardfork, mined),
                )?;
                ensure_replay_matches_mined(mined, &executed)?;
                let tracer = inspector.tracer.as_mut().expect("the replay inspector traces");
                tracer.set_transaction_gas_limit(tx.gas_limit());
                let output = mined.out.clone().unwrap_or_default();
                traces.push(TraceResult::Success {
                    result: build_trace(tracer, mined.gas_used, !mined.exit.is_success(), output),
                    tx_hash: Some(tx.hash()),
                });
                commit_pending(&mut cache_db, &executed.state);
            }
            Ok(traces)
        })
    }

    fn geth_trace(
        &self,
        tx: &MinedTransaction<N>,
        opts: GethDebugTracingOptions,
    ) -> Result<GethTrace, BlockchainError> {
        let GethDebugTracingOptions { config, tracer, tracer_config, .. } = opts;

        if let Some(tracer) = tracer {
            match tracer {
                GethDebugTracerType::BuiltInTracer(tracer) => match tracer {
                    GethDebugBuiltInTracerType::FourByteTracer => {
                        let res = self.replay_tx_with_inspector(
                            tx.info.transaction_hash,
                            |_| FourByteInspector::default(),
                            |_, _, inspector, _, _| FourByteFrame::from(inspector).into(),
                        )?;
                        return Ok(res);
                    }
                    GethDebugBuiltInTracerType::CallTracer => {
                        return match call_config_from_tracer_config(tracer_config) {
                            Ok(call_config) => {
                                let frame = self.replay_tx_with_inspector(
                                    tx.info.transaction_hash,
                                    |inspector| {
                                        inspector.with_tracing_config(
                                            TracingInspectorConfig::from_geth_call_config(
                                                &call_config,
                                            ),
                                        )
                                    },
                                    |executed, _, inspector, prepared, _| {
                                        inspector
                                            .into_geth_call_traces(
                                                call_config,
                                                prepared.tx.gas_limit(),
                                                tx.info.gas_used,
                                                &executed.result.logs,
                                            )
                                            .into()
                                    },
                                )?;
                                Ok(frame)
                            }
                            Err(e) => Err(RpcError::invalid_params(e.to_string()).into()),
                        };
                    }
                    GethDebugBuiltInTracerType::PreStateTracer => {
                        return match tracer_config.into_pre_state_config() {
                            Ok(pre_state_config) => {
                                let inspector = TracingInspector::new(
                                    TracingInspectorConfig::from_geth_prestate_config(
                                        &pre_state_config,
                                    ),
                                );
                                let frame = self.replay_tx_with_inspector(
                                    tx.info.transaction_hash,
                                    |_| inspector,
                                    |executed, db, inspector, _, evm_env| {
                                        geth_prestate_traces(
                                            inspector,
                                            executed,
                                            &pre_state_config,
                                            db,
                                            evm_env.cfg_env.spec,
                                        )
                                    },
                                )??;
                                Ok(frame.into())
                            }
                            Err(e) => Err(RpcError::invalid_params(e.to_string()).into()),
                        };
                    }
                    GethDebugBuiltInTracerType::NoopTracer => {}
                    GethDebugBuiltInTracerType::MuxTracer
                    | GethDebugBuiltInTracerType::Erc7562Tracer
                    | GethDebugBuiltInTracerType::FlatCallTracer
                    | GethDebugBuiltInTracerType::StateGasTracer => {
                        return Err(RpcError::invalid_params("unsupported tracer type").into());
                    }
                },
                #[cfg(not(feature = "js-tracer"))]
                GethDebugTracerType::JsTracer(_) => return Err(js_tracer_unsupported()),
                #[cfg(feature = "js-tracer")]
                GethDebugTracerType::JsTracer(_) => {}
            }

            return Ok(NoopFrame::default().into());
        }

        // default structlog tracer
        let return_value = tx.info.out.clone().unwrap_or_default();
        let failed = !tx.info.exit.is_success();

        // Steps are not recorded when mining because they would be kept for every transaction, so
        // replay the transaction to record only what this request asks for.
        self.replay_tx_with_inspector(
            tx.info.transaction_hash,
            |inspector| {
                inspector.with_tracing_config(TracingInspectorConfig::from_geth_config(&config))
            },
            |_, _, inspector, _, _| {
                let tracer = inspector.tracer.expect("the replay inspector traces");
                tracer
                    .geth_builder()
                    .geth_traces(tx.info.gas_used, failed, return_value, config)
                    .into()
            },
        )
    }

    async fn mined_geth_trace_transaction(
        &self,
        hash: B256,
        opts: GethDebugTracingOptions,
    ) -> Option<Result<GethTrace, BlockchainError>> {
        // Replay may wait for a state history lock, which mining holds while it waits for storage.
        self.mined_transaction(hash).map(|tx| self.geth_trace(&tx, opts))
    }
}
