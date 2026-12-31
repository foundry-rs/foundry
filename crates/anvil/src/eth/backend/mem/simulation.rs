//! Bundle, multi-call and block simulation.

use super::*;

impl Backend<FoundryNetwork> {
    /// Simulates a bundle of signed transactions and returns Flashbots-compatible results.
    pub async fn call_bundle(
        &self,
        bundle: EthCallBundle,
        transactions: Vec<PendingTransaction<FoundryTxEnvelope>>,
        block_request: Option<BlockRequest<FoundryTxEnvelope>>,
    ) -> Result<EthCallBundleResponse, BlockchainError> {
        let EthCallBundle {
            block_number,
            coinbase,
            timestamp,
            gas_limit,
            difficulty,
            mut base_fee,
            ..
        } = bundle;

        let blob_gas_used = transactions
            .iter()
            .filter_map(|transaction| transaction.transaction.blob_gas_used())
            .sum::<u64>();
        let max_blob_gas = self.blob_params().max_blob_gas_per_block();
        if blob_gas_used > max_blob_gas {
            return Err(BlockchainError::RpcError(RpcError::invalid_params(format!(
                "blob gas usage exceeds the limit of {max_blob_gas} gas per block."
            ))));
        }

        // Like Reth, price the bundle as a child of the state block regardless of target height.
        // Anvil uses the mined child's base fee or, at the head, the configured next fee,
        // including any `anvil_setNextBlockBaseFeePerGas` override.
        if base_fee.is_none()
            && let Some(BlockRequest::Number(parent)) = block_request
            && self.is_eip1559()
        {
            base_fee = self.fee_history_next_fees(parent).await.map(|(fee, _)| fee);
        }

        self.with_database_at_and_pending_header(
            block_request,
            |state, mut block_env, mut monad_context, pending_header| {
                let state_block_number = block_env.number.to::<u64>();
                block_env.number = U256::from(block_number);
                block_env.timestamp = timestamp
                    .map(U256::from)
                    .unwrap_or_else(|| block_env.timestamp.saturating_add(U256::from(12)));
                if let Some(coinbase) = coinbase {
                    block_env.beneficiary = coinbase;
                }
                if let Some(gas_limit) = gas_limit {
                    block_env.gas_limit = gas_limit;
                }
                if let Some(difficulty) = difficulty {
                    block_env.difficulty = difficulty;
                }
                if let Some(base_fee) = base_fee {
                    block_env.basefee = base_fee.try_into().unwrap_or(u64::MAX);
                } else if let Some(header) = pending_header {
                    block_env.basefee = self.fees.get_next_block_base_fee_from_header(header);
                }

                let mut evm_env = self.evm_env.read().clone();
                evm_env.block_env = block_env;
                let coinbase = evm_env.block_env.beneficiary;
                let base_fee = evm_env.block_env.basefee;
                let mut cache_db = CacheDB::new(state);
                let initial_coinbase = cache_db
                    .basic_ref(coinbase)?
                    .map(|account| account.balance)
                    .unwrap_or_default();
                let mut coinbase_balance_before_tx = initial_coinbase;
                let mut coinbase_balance_after_tx = initial_coinbase;
                let mut total_gas_used = 0u64;
                let mut total_charged_gas = 0u64;
                let mut total_gas_fees = U256::ZERO;
                let mut bundle_hash = alloy_primitives::Keccak256::new();
                let mut results = Vec::with_capacity(transactions.len());

                for transaction in transactions {
                    let sender = *transaction.sender();
                    let tx = transaction.transaction.as_ref();
                    let tx_hash = tx.hash();
                    bundle_hash.update(tx_hash);

                    let mut inspector = self.build_inspector();
                    let Executed { result, state } = self
                        .transact_envelope_with_inspector_ref_and_context(
                            &cache_db,
                            &evm_env,
                            &mut inspector,
                            &transaction,
                            monad_context.as_mut().map(next_monad_context),
                        )?;

                    let gas_price = tx.effective_tip_per_gas(base_fee).unwrap_or_default();
                    let gas_used = result.tx_gas_used();
                    let charged_gas = result.ext.charged_gas;
                    let gas_fees = U256::from(charged_gas) * U256::from(gas_price);
                    total_gas_used += gas_used;
                    total_charged_gas += charged_gas;
                    total_gas_fees += gas_fees;

                    coinbase_balance_after_tx = state
                        .account_info(&coinbase)
                        .map(|account| account.balance)
                        .unwrap_or(coinbase_balance_before_tx);
                    let coinbase_diff =
                        coinbase_balance_after_tx.saturating_sub(coinbase_balance_before_tx);
                    let eth_sent_to_coinbase = coinbase_diff.saturating_sub(gas_fees);
                    coinbase_balance_before_tx = coinbase_balance_after_tx;

                    let output = result.output.clone();
                    let (value, revert) =
                        if result.status { (Some(output), None) } else { (None, Some(output)) };

                    results.push(EthCallBundleTransactionResult {
                        coinbase_diff,
                        eth_sent_to_coinbase,
                        from_address: sender,
                        gas_fees,
                        gas_price: U256::from(gas_price),
                        gas_used,
                        to_address: tx.to(),
                        tx_hash,
                        value,
                        revert,
                    });
                    commit_pending(&mut cache_db, &state);
                }

                let coinbase_diff = coinbase_balance_after_tx.saturating_sub(initial_coinbase);
                let eth_sent_to_coinbase = coinbase_diff.saturating_sub(total_gas_fees);
                // The coinbase is paid for charged gas, which can exceed consumption.
                let bundle_gas_price =
                    coinbase_diff.checked_div(U256::from(total_charged_gas)).unwrap_or_default();

                Ok(EthCallBundleResponse {
                    bundle_hash: bundle_hash.finalize(),
                    bundle_gas_price,
                    coinbase_diff,
                    eth_sent_to_coinbase,
                    gas_fees: total_gas_fees,
                    results,
                    state_block_number,
                    total_gas_used,
                })
            },
        )
        .await
    }

    /// Executes bundles of call requests and returns each call output.
    ///
    /// With a `transaction_index` the calls run on the state before that transaction of the
    /// block.
    pub async fn call_many(
        &self,
        bundles: Vec<Bundle<WithOtherFields<TransactionRequest>>>,
        block_request: Option<BlockRequest<FoundryTxEnvelope>>,
        transaction_index: Option<usize>,
        state_override: Option<alloy_rpc_types::state::StateOverride>,
    ) -> Result<Vec<Vec<EthCallResponse>>, BlockchainError> {
        if bundles.is_empty() {
            return Err(BlockchainError::RpcError(RpcError::invalid_params(
                "bundles are empty.".to_string(),
            )));
        }

        let senders = bundles
            .iter()
            .flat_map(|bundle| &bundle.transactions)
            .map(|request| request.from)
            .collect::<Vec<_>>();
        self.prefetch_impersonated_configurable_accounts(senders).await;
        self.with_database_at_transaction_and_context(
            block_request,
            transaction_index,
            |state, mut block_env, mut monad_context, historical_execution| {
                let base_evm_env = historical_execution.as_ref().map(|(evm_env, _)| evm_env);
                let hardfork = historical_execution
                    .as_ref()
                    .map(|(_, hardfork)| *hardfork)
                    .unwrap_or_else(|| self.hardfork());
                let mut cache_db = CacheDB::new(state);
                if let Some(state_override) = state_override {
                    apply_state_overrides(state_override, &mut cache_db)?;
                }

                let mut results = Vec::with_capacity(bundles.len());
                for bundle in bundles {
                    let Bundle { transactions, block_override } = bundle;
                    if let Some(block_override) = block_override {
                        apply_block_overrides(block_override, &mut cache_db, &mut block_env);
                    }

                    let mut bundle_results = Vec::with_capacity(transactions.len());
                    for request in transactions {
                        let fee_details = FeeDetails::for_call(&request)?;
                        let PreparedCall { evm_env, mut tx, simulated_tempo_tx, .. } = self
                            .prepare_call_env_from_base(
                                &cache_db,
                                request,
                                fee_details,
                                block_env.clone(),
                                base_evm_env,
                            )?;
                        apply_tempo_envelope_identity(&mut tx, simulated_tempo_tx.as_ref());

                        let mut inspector = self.build_inspector();
                        let Executed { result, state } = self
                            .transact_call_with_inspector_ref_at_hardfork(
                                &cache_db,
                                &evm_env,
                                &mut inspector,
                                &tx,
                                monad_context.as_mut().map(next_monad_context),
                                hardfork,
                                &PrecompileOverrides::default(),
                            )?;

                        let output = result.output.clone();
                        let response = if result.status {
                            EthCallResponse { value: Some(output), error: None }
                        } else {
                            let error = RevertDecoder::new()
                                .maybe_decode(&output, None)
                                .unwrap_or_else(|| "execution failed".to_string());
                            EthCallResponse { value: None, error: Some(error) }
                        };

                        commit_pending(&mut cache_db, &state);
                        bundle_results.push(response);
                    }

                    results.push(bundle_results);
                    block_env.number = block_env.number.saturating_add(U256::ONE);
                    block_env.timestamp = block_env.timestamp.saturating_add(U256::ONE);
                    #[cfg(feature = "monad")]
                    self::monad::advance_block_context(&mut monad_context);
                }

                Ok(results)
            },
        )
        .await
    }

    /// Traces bundles of call requests and returns a trace per call.
    ///
    /// Like [`Self::call_many`], each call sees the state changes of the calls before it, and with
    /// a `transaction_index` the calls run on the state before that transaction of the block.
    pub async fn debug_trace_call_many(
        &self,
        bundles: Vec<Bundle<WithOtherFields<TransactionRequest>>>,
        block_request: Option<BlockRequest<FoundryTxEnvelope>>,
        transaction_index: Option<usize>,
        opts: GethDebugTracingCallOptions,
    ) -> Result<Vec<Vec<GethTrace>>, BlockchainError> {
        if bundles.is_empty() {
            return Err(BlockchainError::RpcError(RpcError::invalid_params(
                "bundles are empty.".to_string(),
            )));
        }
        let GethDebugTracingCallOptions { tracing_options, state_overrides, .. } = opts;

        let senders = bundles
            .iter()
            .flat_map(|bundle| &bundle.transactions)
            .map(|request| request.from)
            .collect::<Vec<_>>();
        self.prefetch_impersonated_configurable_accounts(senders).await;
        self.with_database_at_transaction_and_context(
            block_request,
            transaction_index,
            |state, mut block_env, mut monad_context, historical_execution| {
                let mut cache_db = CacheDB::new(state);
                let precompile_overrides =
                    self.call_precompile_overrides(state_overrides.as_ref(), &block_env)?;
                if let Some(state_overrides) = state_overrides {
                    apply_state_overrides(state_overrides, &mut cache_db)?;
                }

                let mut results = Vec::with_capacity(bundles.len());
                for bundle in bundles {
                    let Bundle { transactions, block_override } = bundle;
                    if let Some(block_override) = block_override {
                        apply_block_overrides(block_override, &mut cache_db, &mut block_env);
                    }

                    let mut bundle_traces = Vec::with_capacity(transactions.len());
                    for request in transactions {
                        let fee_details = FeeDetails::for_call(&request)?;
                        let (trace, state) = self.trace_call_on_db(
                            request,
                            fee_details,
                            block_env.clone(),
                            &cache_db,
                            tracing_options.clone(),
                            &precompile_overrides,
                            monad_context.as_mut(),
                            historical_execution.as_ref(),
                            true,
                        )?;
                        commit_pending(&mut cache_db, &state);
                        bundle_traces.push(trace);
                    }

                    results.push(bundle_traces);
                    block_env.number = block_env.number.saturating_add(U256::ONE);
                    block_env.timestamp = block_env.timestamp.saturating_add(U256::ONE);
                    #[cfg(feature = "monad")]
                    self::monad::advance_block_context(&mut monad_context);
                }

                Ok(results)
            },
        )
        .await
    }

    /// Simulates the payload by executing the calls in request.
    pub async fn simulate(
        &self,
        request: SimulatePayload,
        block_request: Option<BlockRequest<FoundryTxEnvelope>>,
        block_interval: u64,
    ) -> Result<Vec<SimulatedBlock<AnyRpcBlock>>, BlockchainError> {
        self.simulate_raw(
            preserve_simulation_request_fields(request),
            block_request,
            block_interval,
        )
        .await
    }

    /// Simulates a payload while preserving transaction extension fields.
    pub(crate) async fn simulate_raw(
        &self,
        request: SimulatePayload<WithOtherFields<TransactionRequest>>,
        block_request: Option<BlockRequest<FoundryTxEnvelope>>,
        block_interval: u64,
    ) -> Result<Vec<SimulatedBlock<AnyRpcBlock>>, BlockchainError> {
        let (blocks, ()) =
            self.simulate_raw_with(request, block_request, block_interval, |_, _| ()).await?;
        Ok(blocks)
    }

    /// Simulates like `eth_simulateV1` and adds the metadata of each TIP-20 token that is called,
    /// used as a fee token, or emits a `Transfer` log, read from the base block's state like a
    /// Tempo node (Tempo-only).
    pub(crate) async fn tempo_simulate_raw(
        &self,
        request: SimulatePayload<WithOtherFields<TransactionRequest>>,
        block_request: BlockRequest<FoundryTxEnvelope>,
        block_interval: u64,
    ) -> Result<TempoSimulateV1Response, BlockchainError> {
        let mut tokens = tip20_targets(&request);
        let hardfork = self.tempo_hardfork();
        let (blocks, token_metadata) = self
            .simulate_raw_with(request, Some(block_request), block_interval, |base, blocks| {
                tokens.extend(transferred_tip20s(blocks));
                crate::eth::backend::tempo::tip20_metadata(base, hardfork, tokens)
            })
            .await?;
        Ok(TempoSimulateV1Response { blocks, token_metadata })
    }

    /// Simulates a payload while preserving transaction extension fields, then passes the base
    /// block's state and the simulated blocks to `inspect`.
    async fn simulate_raw_with<T>(
        &self,
        request: SimulatePayload<WithOtherFields<TransactionRequest>>,
        block_request: Option<BlockRequest<FoundryTxEnvelope>>,
        block_interval: u64,
        inspect: impl FnOnce(&dyn DatabaseRef, &[SimulatedBlock<AnyRpcBlock>]) -> T,
    ) -> Result<(Vec<SimulatedBlock<AnyRpcBlock>>, T), BlockchainError> {
        let senders = request
            .block_state_calls
            .iter()
            .flat_map(|block| &block.calls)
            .map(|call| call.from)
            .collect::<Vec<_>>();
        self.prefetch_impersonated_configurable_accounts(senders).await;
        let simulate_at = |state: Box<dyn MaybeFullDatabase + '_>,
                           base_block_env: BlockEnv,
                           base_number,
                           base_timestamp,
                           base_hash,
                           base_fee,
                           mut monad_context: Option<MonadReplayContext>,
                           base_base_fee_per_gas,
                           base_excess_blob_gas,
                           base_blob_gas_used,
                           base_fee_extra_data: Bytes,
                           optimism_jovian: bool,
                           tempo_parent_fields: Option<(u64, u64, u64)>| {
            let SimulatePayload {
                block_state_calls,
                trace_transfers,
                validation,
                return_full_transactions,
            } = request;
            let block_state_calls = sanitize_simulation_blocks(
                block_state_calls,
                base_number,
                base_timestamp,
                block_interval,
            )?;
            let mut cache_db = CacheDB::new(state);
            cache_db.cache.block_hashes.insert(U256::from(base_number), base_hash);
            let mut block_res = Vec::with_capacity(block_state_calls.len());
            // A single block cannot amortize building an incremental trie.
            let cache_state_roots = block_state_calls.len() > 1;
            let mut state_root_cache = None::<(StateRootCache, AddressMap<DbAccount>)>;
            let mut parent_hash = base_hash;
            let mut next_base_fee = base_fee;
            let mut inherited_block_env = base_block_env;
            let (is_merge, is_cancun, is_amsterdam, tx_gas_limit_cap) = {
                let cfg_env = &self.evm_env.read().cfg_env;
                (
                    cfg_env.spec >= SpecId::MERGE,
                    cfg_env.spec >= SpecId::CANCUN,
                    cfg_env.spec >= SpecId::AMSTERDAM,
                    cfg_env.tx_gas_limit_cap(),
                )
            };
            let mut parent_base_fee_per_gas = base_base_fee_per_gas;
            let mut parent_excess_blob_gas = base_excess_blob_gas;
            let mut parent_blob_gas_used = base_blob_gas_used;
            let mut rpc_gas_budget = SIMULATE_GAS_CAP;

            // A post-merge block has zero difficulty, so, as in geth, an override of it is
            // rejected before any block is executed.
            if is_merge
                && !arbitrum::is_arbitrum_chain(self.protocol_chain_id())
                && let Some(number) = block_state_calls.iter().find_map(|block| {
                    let overrides = block.block_overrides.as_ref()?;
                    overrides.difficulty.and(overrides.number)
                })
            {
                return Err(BlockchainError::RpcError(RpcError::invalid_params(format!(
                    "block {number}: difficulty override is not allowed after the merge"
                ))));
            }

            // execute the blocks
            for block in block_state_calls {
                let SimBlock { block_overrides, state_overrides, calls } = block;
                let mut block_env = inherited_block_env.clone();
                let overridden_beacon_root =
                    block_overrides.as_ref().and_then(|overrides| overrides.beacon_root);
                // Applied in post-execution, since `apply_block_overrides` also serves `eth_call`.
                let overridden_withdrawals =
                    block_overrides.as_ref().and_then(|overrides| overrides.withdrawals.clone());
                let block_timestamp = block_overrides
                    .as_ref()
                    .and_then(|overrides| overrides.time)
                    .unwrap_or_else(|| block_env.timestamp.saturating_to());
                let blob_params = self.simulation_blob_params_at_timestamp(block_timestamp);
                if is_cancun {
                    let excess_blob_gas = self.networks.next_block_blob_excess_gas(
                        blob_params,
                        parent_excess_blob_gas,
                        parent_blob_gas_used,
                        parent_base_fee_per_gas,
                    );
                    block_env.set_blob_excess_gas_and_price(
                        excess_blob_gas,
                        blob_params.update_fraction as u64,
                    );
                } else {
                    block_env.blob_excess_gas_and_price = None;
                }
                block_env.basefee = if validation { next_base_fee } else { 0 };
                block_env.prevrandao = Some(B256::ZERO);
                if is_merge && !arbitrum::is_arbitrum_chain(self.protocol_chain_id()) {
                    block_env.difficulty = U256::ZERO;
                }
                let mut call_res = Vec::with_capacity(calls.len());
                let mut log_index = 0;
                let mut cumulative_gas_used = 0;
                let mut cumulative_charged_gas = 0u64;
                let mut block_regular_gas_used = 0;
                let mut block_state_gas_used = 0;
                let mut block_blob_gas_used = 0u64;
                let mut transactions = Vec::with_capacity(calls.len());
                let mut transaction_envelopes = Vec::with_capacity(calls.len());
                let mut receipts = Vec::with_capacity(calls.len());
                let overridden_block_hashes = block_overrides
                    .as_ref()
                    .and_then(|overrides| overrides.block_hash.as_ref())
                    .map(|overrides| {
                        overrides
                            .keys()
                            .map(|number| {
                                let number = U256::from(*number);
                                (number, cache_db.cache.block_hashes.get(&number).copied())
                            })
                            .collect::<Vec<_>>()
                    })
                    .unwrap_or_default();

                if let Some(block_overrides) = block_overrides {
                    apply_block_overrides(block_overrides, &mut cache_db, &mut block_env);
                }
                // Simulation overrides and RPC results use L2 numbers, while Arbitrum
                // execution reads the corresponding L1 number through NUMBER.
                let rpc_block_number = block_env.number.saturating_to();
                block_env.number = self.evm_block_number(rpc_block_number);
                let simulation_evm_env =
                    EvmEnv::new(self.evm_env.read().cfg_env.clone(), block_env.clone());
                let spec_id = *simulation_evm_env.spec_id();
                let ethereum_transitions = self
                    .ethereum_block_transitions(
                        &simulation_evm_env,
                        self.hardfork(),
                        None,
                        BlockExecutionKind::Complete,
                    )
                    .map(|mut transitions| {
                        transitions.parent_beacon_block_root = (transitions.hardfork
                            >= EthereumHardfork::Cancun)
                            .then_some(overridden_beacon_root.unwrap_or_default());
                        transitions
                    });
                let precompile_overrides =
                    self.precompile_overrides(state_overrides.as_ref(), &simulation_evm_env)?;

                // Apply state overrides after validating precompile moves against this block's
                // active precompile set.
                if let Some(mut state_overrides) = state_overrides {
                    state_overrides.retain(|_, account| {
                        account.balance.is_some()
                            || account.nonce.is_some()
                            || account.code.is_some()
                            || account.state.is_some()
                            || account
                                .state_diff
                                .as_ref()
                                .is_some_and(|state_diff| !state_diff.is_empty())
                    });
                    let previously_deleted = previously_deleted_accounts(
                        &cache_db.cache.accounts,
                        state_overrides.keys().copied(),
                    );
                    apply_state_overrides(state_overrides, &mut cache_db)?;
                    preserve_deleted_storage(&mut cache_db.cache.accounts, previously_deleted);
                }

                // Overrides define the starting state, so only execution contributes BAL writes.
                let mut block_access_list = if let Some(transitions) = ethereum_transitions {
                    self.apply_simulation_pre_execution_changes(
                        &mut cache_db,
                        &simulation_evm_env,
                        &precompile_overrides,
                        parent_hash,
                        transitions,
                    )?
                } else {
                    BalContext::default()
                };

                // execute all calls in that block
                for (req_idx, mut request) in calls.into_iter().enumerate() {
                    #[cfg(feature = "base")]
                    if request.transaction_type == Some(base_common_consensus::BASE_TX_TYPE_ID) {
                        return Err(BlockchainError::InvalidTransactionRequest(
                            "eth_simulateV1 does not accept EIP-8130 transaction requests"
                                .to_string(),
                        ));
                    }

                    let classified_request = self.parse_transaction_request(request.clone())?;
                    #[cfg(feature = "base")]
                    if classified_request.is_base() {
                        return Err(BlockchainError::InvalidTransactionRequest(
                            "eth_simulateV1 does not accept EIP-8130 transaction requests"
                                .to_string(),
                        ));
                    }
                    let is_ethereum_request = classified_request.is_ethereum();
                    let mut parsed_request = self.is_tempo().then_some(classified_request);
                    if is_ethereum_request {
                        request.populate_blob_hashes();
                        let preferred_type = request.preferred_type();
                        request.transaction_type = Some(preferred_type as u8);
                        request.trim_conflicting_keys();
                        request.populate_blob_hashes();
                    }
                    let request_blob_gas_used = if is_ethereum_request && !optimism_jovian {
                        u64::try_from(request.blob_versioned_hashes.as_ref().map_or(0, Vec::len))
                            .unwrap_or(u64::MAX)
                            .saturating_mul(DATA_GAS_PER_BLOB)
                    } else {
                        0
                    };
                    let max_blob_gas = crate::eth::backend::executor::block_blob_gas_limit(
                        optimism_jovian,
                        block_env.gas_limit,
                        blob_params.max_blob_gas_per_block(),
                    );
                    if !optimism_jovian
                        && block_blob_gas_used.saturating_add(request_blob_gas_used) > max_blob_gas
                    {
                        return Err(BlockchainError::RpcError(RpcError::invalid_params(format!(
                            "blob gas usage exceeds the limit of {max_blob_gas} gas per block."
                        ))));
                    }
                    block_blob_gas_used = block_blob_gas_used.saturating_add(request_blob_gas_used);

                    let inner = request.as_ref();
                    let remaining_regular_gas =
                        block_env.gas_limit.saturating_sub(block_regular_gas_used);
                    let remaining_state_gas =
                        block_env.gas_limit.saturating_sub(block_state_gas_used);
                    let remaining_gas = if is_amsterdam {
                        remaining_regular_gas.min(remaining_state_gas)
                    } else {
                        block_env.gas_limit.saturating_sub(cumulative_gas_used)
                    };
                    let requested_gas = inner.gas.unwrap_or(remaining_gas);
                    let exceeds_gas_limit = if is_amsterdam {
                        let requested_regular_gas = requested_gas.min(tx_gas_limit_cap);
                        requested_regular_gas > remaining_regular_gas
                            || requested_gas > remaining_state_gas
                    } else {
                        requested_gas > remaining_gas
                    };
                    if exceeds_gas_limit {
                        return Err(BlockchainError::RpcError(RpcError {
                            code: ErrorCode::ServerError(-38015),
                            message: format!(
                                "block gas limit exceeded: remaining {remaining_gas}, requested {requested_gas}"
                            )
                            .into(),
                            data: None,
                        }));
                    }
                    let execution_gas_limit = requested_gas.min(rpc_gas_budget);
                    let preserve_signed_gas = matches!(
                        &parsed_request,
                        Some(FoundryTransactionRequest::Tempo(request))
                            if request.fee_payer_signature.is_some()
                    );
                    request.gas = Some(execution_gas_limit);
                    if !preserve_signed_gas && let Some(parsed_request) = &mut parsed_request {
                        parsed_request.as_mut().gas = Some(execution_gas_limit);
                    }

                    let caller = request.from.unwrap_or_default();
                    let caller_nonce = cache_db
                        .basic_ref(caller)?
                        .map(|account| account.nonce)
                        .unwrap_or_default();
                    let tempo_nonce_key =
                        parsed_request.as_ref().and_then(|request| match request {
                            FoundryTransactionRequest::Tempo(request) => request.nonce_key,
                            _ => None,
                        });
                    if request.nonce.is_none() {
                        let nonce = tempo_nonce_key.map_or(Ok(caller_nonce), |nonce_key| {
                            tempo_nonce(&cache_db, caller, nonce_key)
                        })?;
                        request.nonce = Some(nonce);
                        if let Some(parsed_request) = &mut parsed_request {
                            parsed_request.as_mut().nonce = Some(nonce);
                        }
                    }

                    // A tip without a fee cap pays the block base fee plus the tip, as in a call.
                    // Fill the cap before canonicalizing the request, which defaults it to zero.
                    if request.gas_price.is_none()
                        && request.max_fee_per_gas.is_none()
                        && let Some(tip) = request.max_priority_fee_per_gas.filter(|tip| *tip > 0)
                    {
                        let max_fee = u128::from(block_env.basefee).saturating_add(tip);
                        request.max_fee_per_gas = Some(max_fee);
                        if let Some(parsed_request) = &mut parsed_request {
                            parsed_request.as_mut().max_fee_per_gas = Some(max_fee);
                        }
                    }

                    if is_ethereum_request {
                        let mut canonical_request =
                            FoundryTransactionRequest::Ethereum(request.inner.clone());
                        canonical_request.prep_for_submission();
                        request.inner = canonical_request.as_ref().clone();
                        if let Some(parsed_request) = &mut parsed_request {
                            *parsed_request = canonical_request;
                        }
                    }

                    let fee_details = FeeDetails::for_call(&request)?;

                    let PreparedCall {
                        mut evm_env,
                        mut tx,
                        simulated_tempo_tx,
                        #[cfg(feature = "base")]
                        simulated_envelope,
                    } = if let Some(parsed_request) = parsed_request {
                        self.prepare_typed_call_env(
                            &cache_db,
                            parsed_request,
                            fee_details,
                            block_env.clone(),
                        )?
                    } else {
                        self.prepare_call_env(
                            &cache_db,
                            request.clone(),
                            fee_details,
                            block_env.clone(),
                        )?
                    };
                    tx.tx = with_gas_limit(tx.tx, execution_gas_limit);
                    apply_tempo_envelope_identity(&mut tx, simulated_tempo_tx.as_ref());
                    // EIP-2681 caps the sender nonce, and the cap holds without validation too.
                    // With validation, a mismatched protocol nonce is reported first.
                    if caller_nonce == u64::MAX
                        && (!validation || request.nonce == Some(u64::MAX))
                        && hits_max_nonce_cap(&tx.tx)
                    {
                        return Err(simulate_rpc_error(
                            -32603,
                            format!("nonce has max value: address {caller}, nonce: {caller_nonce}"),
                        ));
                    }
                    if !validation
                        && tempo_nonce_key.is_none_or(|key| key.is_zero())
                        && request.nonce == Some(u64::MAX)
                    {
                        tx.tx = with_nonce(tx.tx, 0);
                    }
                    #[cfg(feature = "base")]
                    let simulated_envelope = simulated_envelope
                        .or_else(|| simulated_tempo_tx.map(FoundryTxEnvelope::Tempo));
                    #[cfg(not(feature = "base"))]
                    let simulated_envelope = simulated_tempo_tx.map(FoundryTxEnvelope::Tempo);

                    // Always disable EIP-3607
                    evm_env.cfg_env.disable_eip3607 = true;

                    // Simulated blocks keep their own base and blob base fees, which are what
                    // BASEFEE and BLOBBASEFEE read and what validation checks fees against.
                    evm_env.block_env.basefee = block_env.basefee;
                    evm_env.block_env.blob_excess_gas_and_price =
                        block_env.blob_excess_gas_and_price;
                    // Without validation, calls run at any price against the simulated block's
                    // fees.
                    evm_env.cfg_env.disable_base_fee = !validation;
                    // Only zero-cap blob calls bypass blob pricing; an explicit cap still pays
                    // the simulated block's blob fee and must cover it.
                    evm_env.cfg_env.disable_blob_base_fee =
                        !validation && request.max_fee_per_blob_gas.unwrap_or_default() == 0;
                    if validation {
                        evm_env.cfg_env.disable_nonce_check = false;
                        evm_env.cfg_env.disable_block_gas_limit = false;
                    }

                    let mut inspector = self.build_inspector();

                    // transact
                    inspector = inspector.with_simulation_logs(trace_transfers);
                    trace!(target: "backend", env=?evm_env, spec=?evm_env.spec_id(),"simulate evm env");
                    let mut opts = self.evm_options(&evm_env);
                    opts.precompile_overrides = precompile_overrides.clone();
                    let context =
                        self.tx_context(monad_context.as_mut().map(next_monad_context), &tx, false);
                    let execution_result =
                        self.execute_tx(&cache_db, &evm_env, &opts, &tx, &context, &mut inspector);
                    let Executed { result, state } = match execution_result {
                        Err(BlockchainError::InvalidTransaction(error)) => {
                            return Err(simulate_transaction_error(error));
                        }
                        result => result?,
                    };
                    trace!(target: "backend", ?result, ?request, "simulate call");

                    let canonical_logs = result.logs.clone();
                    let response_logs = inspector
                        .take_simulation_logs(&canonical_logs, result.status)
                        .expect("simulation log collector is installed");
                    let response_log_count = response_logs.len() as u64;
                    inspector.print_logs();
                    if self.print_traces {
                        inspector.into_print_traces(self.call_trace_decoder());
                    }

                    // REVM turns a previously deleted account into `Touched` when a later call
                    // recreates it without storage. Preserve the cleared-storage provenance so
                    // subsequent calls and the recursively merged state cannot reload old slots.
                    let previously_deleted = previously_deleted_accounts(
                        &cache_db.cache.accounts,
                        state.account_changes().map(|changes| changes.address),
                    );

                    // Simulation allowances measure consumption independently of receipt charges.
                    let gas_used = result.tx_gas_used();
                    rpc_gas_budget = rpc_gas_budget.saturating_sub(gas_used);
                    cumulative_gas_used = cumulative_gas_used.saturating_add(gas_used);
                    cumulative_charged_gas =
                        cumulative_charged_gas.saturating_add(result.ext.charged_gas);
                    // Amsterdam budgets regular and state gas separately, using consumption.
                    block_regular_gas_used =
                        block_regular_gas_used.saturating_add(result.execution_gas_spent());
                    block_state_gas_used =
                        block_state_gas_used.saturating_add(result.state_gas_spent());

                    // create the transaction from a request
                    let from = caller;
                    request.sidecar = None;
                    let tx = if let Some(envelope) = simulated_envelope {
                        MaybeImpersonatedTransaction::impersonated(envelope, from)
                    } else {
                        if request.to.is_none() {
                            request.to = Some(TxKind::Create);
                        }
                        let mut request = self.parse_transaction_request(request)?;
                        // Typed transactions default to the node's chain id, as in geth; legacy
                        // ones stay unprotected.
                        if !request.preferred_type().is_legacy() {
                            request.as_mut().chain_id.get_or_insert(evm_env.cfg_env.chain_id);
                        }
                        request.prep_for_submission();
                        let typed_tx = request.build_unsigned().map_err(|e| {
                            BlockchainError::InvalidTransactionRequest(e.to_string())
                        })?;
                        MaybeImpersonatedTransaction::impersonated(
                            typed_tx.into_impersonated(),
                            from,
                        )
                    };
                    let tx_hash = tx.as_ref().hash();
                    #[cfg(feature = "optimism")]
                    if optimism_jovian {
                        let tx_blob_gas = {
                            let mut evm = build_evm::<crate::eth::backend::evm::OpEvmNetwork>(
                                &cache_db, &evm_env, &opts,
                            )?;
                            crate::eth::backend::executor::optimism::blob_gas_used(
                                &mut evm,
                                tx.as_ref(),
                                true,
                            )?
                        };
                        if block_blob_gas_used.saturating_add(tx_blob_gas) > max_blob_gas {
                            return Err(BlockchainError::RpcError(RpcError::invalid_params(
                                format!(
                                    "blob gas usage exceeds the limit of {max_blob_gas} gas per block."
                                ),
                            )));
                        }
                        block_blob_gas_used = block_blob_gas_used.saturating_add(tx_blob_gas);
                    }

                    // Commit after calculating the footprint so the scalar comes from pre-tx
                    // state, matching the upstream OP block executor.
                    commit_pending(&mut cache_db, &state);
                    block_access_list.set_bal_index(BlockAccessIndex::new(req_idx as u64 + 1));
                    block_access_list.commit_pending(&state);
                    preserve_deleted_storage(&mut cache_db.cache.accounts, previously_deleted);
                    #[cfg(any(feature = "base", feature = "optimism"))]
                    let receipt = if tx.as_ref().is_deposit() {
                        crate::eth::backend::executor::optimism::build_deposit_receipt(
                            result.status,
                            canonical_logs.clone(),
                            Some(self.hardfork()),
                            caller_nonce,
                            cumulative_charged_gas,
                        )
                    } else {
                        build_receipt(
                            tx.as_ref().tx_type(),
                            result.status,
                            canonical_logs.clone(),
                            cumulative_charged_gas,
                            result.ext.eip8130_committed_phases,
                        )
                    };
                    #[cfg(not(any(feature = "base", feature = "optimism")))]
                    let receipt = build_receipt(
                        tx.as_ref().tx_type(),
                        result.status,
                        canonical_logs.clone(),
                        cumulative_charged_gas,
                        result.ext.eip8130_committed_phases,
                    );
                    receipts.push(receipt);
                    transaction_envelopes.push(tx.as_ref().clone());
                    let rpc_tx =
                        transaction_build(Some(tx_hash), tx, None, None, Some(block_env.basefee));
                    transactions.push(rpc_tx);

                    let return_data =
                        if result.status { result.output.clone() } else { Bytes::new() };
                    let sim_res = SimCallResult {
                        return_data,
                        gas_used: result.ext.charged_gas,
                        max_used_gas: Some(result.total_gas_spent.max(result.floor_gas)),
                        status: result.status,
                        error: if result.status {
                            None
                        } else if result.stop.is_revert() && !result.ext.failed_deposit {
                            let output = &result.output;
                            let message = RevertDecoder::new()
                                .maybe_decode(output, None)
                                .map(|reason| format!("execution reverted: {reason}"))
                                .unwrap_or_else(|| "execution reverted".to_string());
                            Some(SimulateError {
                                code: SimulateError::EXECUTION_REVERTED_CODE,
                                message,
                                data: Some(output.clone()),
                            })
                        } else {
                            Some(SimulateError {
                                code: SimulateError::VM_EXECUTION_ERROR_CODE,
                                message: if result.stop.is_out_of_gas() {
                                    "out of gas".to_string()
                                } else {
                                    format!("vm execution error: {}", halt_reason(result.stop))
                                },
                                data: None,
                            })
                        },
                        // Logs of reverted frames were dropped, so indices have no gaps.
                        logs: response_logs
                            .into_iter()
                            .enumerate()
                            .map(|(idx, log)| Log {
                                inner: log,
                                block_number: Some(rpc_block_number),
                                block_timestamp: Some(block_env.timestamp.saturating_to()),
                                transaction_index: Some(req_idx as u64),
                                log_index: Some(idx as u64 + log_index),
                                removed: false,

                                block_hash: None,
                                transaction_hash: Some(tx_hash),
                            })
                            .collect(),
                    };
                    log_index += response_log_count;
                    call_res.push(sim_res);
                }

                for (number, hash) in overridden_block_hashes {
                    if let Some(hash) = hash {
                        cache_db.cache.block_hashes.insert(number, hash);
                    } else {
                        cache_db.cache.block_hashes.remove(&number);
                    }
                }

                // Credited after the calls. OP Stack keeps its own `withdrawalsRoot`.
                let simulated_withdrawals = (spec_id >= SpecId::SHANGHAI
                    && ethereum_transitions.is_some())
                .then(|| overridden_withdrawals.unwrap_or_default());

                // The header reports consumption, like the block budget, so simulated blocks stay
                // within their gas limit and keep the next base fee meaningful. Calls and receipts
                // report the charged gas, which can exceed consumption.
                let gas_used = if is_amsterdam {
                    block_regular_gas_used.max(block_state_gas_used)
                } else {
                    cumulative_gas_used
                };
                let (requests, block_access_list) = if let Some(transitions) = ethereum_transitions
                {
                    self.apply_simulation_post_execution_changes(
                        &mut cache_db,
                        &simulation_evm_env,
                        &precompile_overrides,
                        transitions,
                        &receipts,
                        block_access_list,
                        simulated_withdrawals.as_ref().map(|list| list.as_slice()).unwrap_or(&[]),
                    )?
                } else {
                    Default::default()
                };

                // Fork databases are partial, so their synthetic blocks use a zero state root.
                let incremental = state_root_cache.as_mut().is_some_and(|(cache, previous)| {
                    cache.record_overlay(&cache_db.cache.accounts, previous)
                });
                let state_root = if incremental {
                    let (cache, previous) = state_root_cache.as_mut().unwrap();
                    let root = cache.root(&cache_db.cache.accounts);
                    previous.clone_from(&cache_db.cache.accounts);
                    root
                } else {
                    cache_db
                        .maybe_full_db()
                        .map(|accounts| {
                            // A deleted base account can retain storage written by
                            // anvil_setStorageAt. A later touch exposes it in the full merge,
                            // although it has no trie leaf. Keep the full rebuild in that case.
                            if cache_state_roots
                                && accounts.values().all(|account| {
                                    account.account_state != AccountState::NotExisting
                                        || account.storage.is_empty()
                                })
                            {
                                let (cache, previous) =
                                    state_root_cache.get_or_insert_with(Default::default);
                                let root = cache.root(&accounts);
                                previous.clone_from(&cache_db.cache.accounts);
                                root
                            } else {
                                state_root_cache = None;
                                state_root(&accounts)
                            }
                        })
                        .unwrap_or_default()
                };
                let block_access_list_hash =
                    block_access_list.map(|bal| compute_block_access_list_hash(bal.as_slice()));
                let withdrawals = simulated_withdrawals
                    .or_else(|| (spec_id >= SpecId::SHANGHAI).then_some(Default::default()));
                let withdrawals_root = withdrawals.as_ref().map(|withdrawals| {
                    if ethereum_transitions.is_some() {
                        calculate_withdrawals_root(withdrawals)
                    } else {
                        EMPTY_WITHDRAWALS
                    }
                });
                let header = Header {
                    block_access_list_hash,
                    logs_bloom: receipts.iter().fold(Bloom::ZERO, |mut bloom, receipt| {
                        bloom.accrue_bloom(receipt.logs_bloom());
                        bloom
                    }),
                    transactions_root: calculate_transaction_root(&transaction_envelopes),
                    receipts_root: calculate_receipt_root(&receipts),
                    parent_hash,
                    beneficiary: block_env.beneficiary,
                    state_root,
                    difficulty: block_env.difficulty,
                    number: rpc_block_number,
                    gas_limit: block_env.gas_limit,
                    gas_used,
                    timestamp: block_env.timestamp.saturating_to(),
                    extra_data: base_fee_extra_data.clone(),
                    mix_hash: block_env.prevrandao.unwrap_or_default(),
                    nonce: Default::default(),
                    base_fee_per_gas: (spec_id >= SpecId::LONDON).then_some(block_env.basefee),
                    withdrawals_root,
                    blob_gas_used: is_cancun.then_some(block_blob_gas_used),
                    excess_blob_gas: if is_cancun { block_env.blob_excess_gas() } else { None },
                    parent_beacon_block_root: ethereum_transitions.and_then(|transitions| {
                        (transitions.hardfork >= EthereumHardfork::Cancun)
                            .then_some(transitions.parent_beacon_block_root.unwrap_or_default())
                    }),
                    requests_hash: ethereum_transitions.and_then(|transitions| {
                        (transitions.hardfork >= EthereumHardfork::Prague)
                            .then(|| requests.requests_hash())
                    }),
                    ..Default::default()
                };
                let header = match tempo_parent_fields {
                    Some((general_gas_limit, shared_gas_limit, timestamp_millis_part)) => {
                        FoundryHeader::Tempo(TempoHeader {
                            inner: header,
                            general_gas_limit,
                            shared_gas_limit,
                            timestamp_millis_part,
                            consensus_context: None,
                        })
                    }
                    None => header.into(),
                };
                let block_hash = header.hash_slow();
                let size = U256::from(
                    BlockBody {
                        transactions: transaction_envelopes,
                        ommers: vec![],
                        withdrawals: withdrawals.clone(),
                    }
                    .into_block(header.clone())
                    .length(),
                );
                let mut other = OtherFields::default();
                if let Some(header) = header.as_tempo() {
                    insert_tempo_header_fields(&mut other, header);
                }
                for (transaction_index, transaction) in transactions.iter_mut().enumerate() {
                    transaction.block_hash = Some(block_hash);
                    transaction.block_number = Some(header.number);
                    transaction.transaction_index = Some(transaction_index as u64);
                    transaction.block_timestamp = Some(header.timestamp);
                }
                let mut block = alloy_rpc_types::Block {
                    header: AnyRpcHeader {
                        hash: block_hash,
                        inner: header.into_inner().into(),
                        total_difficulty: None,
                        size: Some(size),
                    },
                    uncles: vec![],
                    transactions: BlockTransactions::Full(transactions),
                    withdrawals,
                };

                if !return_full_transactions {
                    block.transactions.convert_to_hashes();
                }

                for res in &mut call_res {
                    res.logs.iter_mut().for_each(|log| {
                        log.block_hash = Some(block.header.hash);
                    });
                }

                let mut block = AnyRpcBlock::new(WithOtherFields { inner: block, other });
                if arbitrum::is_arbitrum_chain(self.protocol_chain_id()) {
                    block
                        .other
                        .insert("l1BlockNumber".to_string(), serde_json::json!(block_env.number));
                }
                let simulated_block = SimulatedBlock { inner: block, calls: call_res };

                parent_hash = block_hash;
                cache_db.cache.block_hashes.insert(U256::from(rpc_block_number), block_hash);
                inherited_block_env.beneficiary = block_env.beneficiary;
                inherited_block_env.difficulty = block_env.difficulty;
                inherited_block_env.gas_limit = block_env.gas_limit;
                // Route through the fee manager so Tempo chains use their own base fee rules.
                let header = &simulated_block.inner.header;
                next_base_fee = self.fees.calculate_next_block_base_fee_from_header(&header.inner);
                parent_base_fee_per_gas = header.base_fee_per_gas().unwrap_or_default();
                parent_excess_blob_gas = header.excess_blob_gas().unwrap_or_default();
                parent_blob_gas_used = header.blob_gas_used().unwrap_or_default();

                block_res.push(simulated_block);
                #[cfg(feature = "monad")]
                self::monad::advance_block_context(&mut monad_context);
            }

            let inspected = inspect(&*cache_db.db, &block_res);
            Ok((block_res, inspected))
        };

        match block_request {
            Some(BlockRequest::Pending(pool_transactions)) => {
                self.with_pending_block(pool_transactions, |state, block| {
                    let header = &block.block.header;
                    let parent_fees = self.fees.calculate_parent_header_fees(header);
                    let optimism_jovian =
                        self.is_optimism_jovian_at_header(header, parent_fees.optimism_jovian);
                    let monad_context = self.active_monad_context_before_mined_transaction(
                        block.block.header.parent_hash,
                        &block.block.body.transactions,
                        &block.transactions,
                        block.block.body.transactions.len(),
                    )?;
                    #[cfg(feature = "monad")]
                    let monad_context = {
                        let mut monad_context = monad_context;
                        self::monad::advance_block_context(&mut monad_context);
                        monad_context
                    };
                    simulate_at(
                        state,
                        self.block_env_from_header(header),
                        header.number(),
                        header.timestamp(),
                        header.hash_slow(),
                        parent_fees.base_fee,
                        monad_context,
                        header.base_fee_per_gas().unwrap_or_default(),
                        header.excess_blob_gas().unwrap_or_default(),
                        header.blob_gas_used().unwrap_or_default(),
                        parent_fees.extra_data,
                        optimism_jovian,
                        self.is_tempo().then(|| {
                            header.as_tempo().map_or((header.gas_limit, 0, 0), |header| {
                                (
                                    header.general_gas_limit,
                                    header.shared_gas_limit,
                                    header.timestamp_millis_part,
                                )
                            })
                        }),
                    )
                })
                .await?
            }
            block_request => {
                let base_block_number = match block_request.as_ref() {
                    Some(BlockRequest::Number(number)) => BlockNumber::Number(*number),
                    Some(BlockRequest::Pending(_)) => unreachable!(),
                    None => BlockNumber::Latest,
                };
                let base_block = self
                    .block_by_number(base_block_number)
                    .await?
                    .ok_or(BlockchainError::BlockNotFound)?;
                let base_number = base_block.header.number();
                let base_timestamp = base_block.header.timestamp();
                let base_hash = base_block.header.hash;
                let parent_fees = self.fees.calculate_parent_header_fees(&base_block.header.inner);
                let optimism_jovian = self.is_optimism_jovian_at_header(
                    &base_block.header.inner,
                    parent_fees.optimism_jovian,
                );
                let tempo_parent_fields =
                    self.is_tempo().then(|| tempo_simulation_parent_fields(&base_block));

                #[cfg(feature = "monad")]
                let monad_context = if self.is_monad() {
                    Some(self.monad_context_for_child_of_block_number(base_number).await?)
                } else {
                    None
                };
                #[cfg(not(feature = "monad"))]
                let monad_context = None;

                self.with_database_at(block_request, |state, block_env| {
                    simulate_at(
                        state,
                        block_env,
                        base_number,
                        base_timestamp,
                        base_hash,
                        parent_fees.base_fee,
                        monad_context,
                        base_block.header.base_fee_per_gas().unwrap_or_default(),
                        base_block.header.excess_blob_gas().unwrap_or_default(),
                        base_block.header.blob_gas_used().unwrap_or_default(),
                        parent_fees.extra_data,
                        optimism_jovian,
                        tempo_parent_fields,
                    )
                })
                .await?
            }
        }
    }
}
