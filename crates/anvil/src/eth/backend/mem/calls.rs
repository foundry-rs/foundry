//! Call preparation, execution, access lists and call tracing.

use super::*;

impl<N: Network> Backend<N> {
    /// ## EVM settings
    ///
    /// This modifies certain EVM settings to mirror geth's `SkipAccountChecks` when transacting requests, see also: <https://github.com/ethereum/go-ethereum/blob/380688c636a654becc8f114438c2a5d93d2db032/core/state_transition.go#L145-L148>:
    ///
    ///  - `disable_eip3607` is set to `true`
    ///  - the base fee is zero and its check disabled for a zero-fee call, while a priced call must
    ///    pay at least the base fee
    ///  - the blob base fee is zero for a blob call without a blob fee cap
    ///  - `tx_gas_limit_cap` is set to `Some(u64::MAX)` indicating no gas limit cap, except under
    ///    EIP-8037
    ///  - `nonce` check is skipped
    fn build_call_env_with_base(
        &self,
        request: &TransactionRequest,
        fee_details: &FeeDetails,
        block_env: BlockEnv,
        base_evm_env: Option<&EvmEnv>,
    ) -> (EvmEnv, CallFees) {
        let FeeDetails { max_priority_fee_per_gas, max_fee_per_blob_gas, .. } = *fee_details;

        let mut evm_env = base_evm_env.cloned().unwrap_or_else(|| self.evm_env.read().clone());
        evm_env.block_env = block_env;
        // we want to disable this in eth_call, since this is common practice used by other node
        // impls and providers <https://github.com/foundry-rs/foundry/issues/4388>
        evm_env.cfg_env.disable_block_gas_limit = true;
        // Under EIP-8037 the cap stays, because gas above it becomes the state gas reservoir.
        if evm_env.cfg_env.spec < SpecId::AMSTERDAM {
            evm_env.cfg_env.tx_gas_limit_cap = Some(u64::MAX);
        }

        // Calls can originate from contracts and need no matching nonce.
        evm_env.cfg_env.disable_eip3607 = true;
        evm_env.cfg_env.disable_nonce_check = true;

        let gas_price = fee_details.call_gas_price(evm_env.block_env.basefee);
        // A zero-fee call runs with a zero base fee, as in geth's eth_call, so BASEFEE never
        // exceeds the price the call pays. A priced call keeps the base fee check, so a price
        // below the base fee is rejected as it is for a transaction.
        if gas_price == 0 {
            evm_env.block_env.basefee = 0;
        }
        // Set the check on every call, because a cloned base environment can carry a disabled
        // check. Pre-London blocks have no protocol base fee, so they skip the check too.
        evm_env.cfg_env.disable_base_fee =
            evm_env.block_env.basefee == 0 || evm_env.cfg_env.spec < SpecId::LONDON;
        let has_blob_hashes =
            request.blob_versioned_hashes.as_ref().is_some_and(|hashes| !hashes.is_empty());
        // As in geth's eth_call, a blob call without a blob fee cap runs at a zero blob base fee
        // and pays no blob fee, while other calls keep the block's blob base fee.
        let is_blob_call = has_blob_hashes || max_fee_per_blob_gas.is_some();
        let max_fee_per_blob_gas = max_fee_per_blob_gas.unwrap_or_default();
        if is_blob_call
            && max_fee_per_blob_gas == 0
            && let Some(blob) = evm_env.block_env.blob_excess_gas_and_price.as_mut()
        {
            blob.blob_gasprice = 0;
        }
        // Execution rejects a gas limit above the EIP-8037 total cap, so lower an explicit one to
        // it.
        let gas_limit = match request.gas {
            Some(gas) => self.enforced_tx_gas_limit_cap(&evm_env).map_or(gas, |cap| gas.min(cap)),
            None => self.fallback_tx_gas_limit(&evm_env),
        };
        let fees = CallFees {
            gas_price,
            max_priority_fee_per_gas: max_priority_fee_per_gas.unwrap_or_default(),
            max_fee_per_blob_gas,
            gas_limit,
            chain_id: request.chain_id.unwrap_or(evm_env.cfg_env.chain_id),
        };
        (evm_env, fees)
    }

    pub(super) fn prepare_call_env(
        &self,
        state: &dyn DatabaseRef,
        request: WithOtherFields<TransactionRequest>,
        fee_details: FeeDetails,
        block_env: BlockEnv,
    ) -> Result<PreparedCall, BlockchainError>
    where
        N::ReceiptEnvelope: TxReceipt<Log = alloy_primitives::Log>,
    {
        self.prepare_call_env_from_base(state, request, fee_details, block_env, None)
    }

    pub(super) fn prepare_call_env_from_base(
        &self,
        state: &dyn DatabaseRef,
        request: WithOtherFields<TransactionRequest>,
        fee_details: FeeDetails,
        block_env: BlockEnv,
        base_evm_env: Option<&EvmEnv>,
    ) -> Result<PreparedCall, BlockchainError>
    where
        N::ReceiptEnvelope: TxReceipt<Log = alloy_primitives::Log>,
    {
        let gas_omitted = request.gas.is_none();
        let request = self.parse_transaction_request(request)?;
        let mut prepared = self.prepare_typed_call_env_with_base(
            state,
            request,
            fee_details,
            block_env,
            base_evm_env,
        )?;
        // Without a gas limit, a priced call gets at most the gas its sender can pay for, rather
        // than failing the funds check for the default limit. Tempo pays fees in tokens instead,
        // and OP deposits mint funds before paying for execution.
        let tx = &prepared.tx.tx;
        // A Base EIP-8130 simulation settles no fees and may be paid by a sponsor.
        #[cfg(feature = "base")]
        let is_eip8130 = tx.is_eip8130();
        #[cfg(not(feature = "base"))]
        let is_eip8130 = false;
        let cap_by_balance = !tx.is_tempo() && !is_deposit(tx) && !is_eip8130;
        let min_gas =
            Version::new(prepared.evm_env.cfg_env.spec).gas_params.get(GasId::TxBaseStipend);
        let gas_price = tx.max_fee_per_gas();
        if gas_omitted && cap_by_balance && gas_price > 0 {
            let balance =
                state.basic_ref(prepared.tx.sender)?.map(|info| info.balance).unwrap_or_default();
            let max_data_fee = U256::from(tx.blob_gas_used().unwrap_or_default())
                .saturating_mul(U256::from(tx.max_fee_per_blob_gas().unwrap_or_default()));
            let upfront = tx.value().saturating_add(max_data_fee);
            // A sender that cannot pay for the cheapest transaction keeps the default limit, so
            // the call fails the funds check.
            if let Some(allowance) =
                balance.checked_sub(upfront).map(|available| available / U256::from(gas_price))
                && allowance >= U256::from(min_gas)
            {
                let gas_limit = tx.gas_limit().min(allowance.saturating_to());
                prepared.tx.tx = with_gas_limit(prepared.tx.tx.clone(), gas_limit);
            }
        }
        Ok(prepared)
    }

    /// Builds the executed transaction of an Ethereum-shaped call request.
    fn build_call_tx(
        &self,
        request: TransactionRequest,
        fees: &CallFees,
        deposit: Option<DepositParts>,
    ) -> Result<PreparedTx, BlockchainError> {
        let sender = request.from.unwrap_or_default();
        #[cfg(any(feature = "base", feature = "optimism"))]
        if let Some(deposit) = deposit {
            let tx = op_alloy_consensus::TxDeposit {
                from: sender,
                source_hash: deposit.source_hash,
                to: request.to.unwrap_or_default(),
                mint: deposit.mint.unwrap_or_default(),
                value: request.value.unwrap_or_default(),
                gas_limit: fees.gas_limit,
                is_system_transaction: deposit.is_system_transaction,
                input: request.input.into_input().unwrap_or_default(),
            };
            return Ok(PreparedTx::simulated(
                FoundryTypedTx::Deposit(tx).into_impersonated(),
                sender,
            ));
        }
        #[cfg(not(any(feature = "base", feature = "optimism")))]
        let _ = deposit;
        let tx_type = request.minimal_tx_type();
        let to = request.to.unwrap_or_default();
        let nonce = request.nonce.unwrap_or_default();
        let value = request.value.unwrap_or_default();
        let access_list = request.access_list.clone().unwrap_or_default();
        let input = request.input.into_input().unwrap_or_default();
        let CallFees {
            gas_price,
            max_priority_fee_per_gas,
            max_fee_per_blob_gas,
            gas_limit,
            chain_id,
        } = *fees;
        let typed = match tx_type {
            alloy_consensus::TxType::Legacy => FoundryTypedTx::Legacy(alloy_consensus::TxLegacy {
                chain_id: Some(chain_id),
                nonce,
                gas_price,
                gas_limit,
                to,
                value,
                input,
            }),
            alloy_consensus::TxType::Eip2930 => {
                FoundryTypedTx::Eip2930(alloy_consensus::TxEip2930 {
                    chain_id,
                    nonce,
                    gas_price,
                    gas_limit,
                    to,
                    value,
                    access_list,
                    input,
                })
            }
            alloy_consensus::TxType::Eip1559 => {
                FoundryTypedTx::Eip1559(alloy_consensus::TxEip1559 {
                    chain_id,
                    nonce,
                    gas_limit,
                    max_fee_per_gas: gas_price,
                    max_priority_fee_per_gas,
                    to,
                    value,
                    access_list,
                    input,
                })
            }
            alloy_consensus::TxType::Eip4844 => {
                let to = *to.to().ok_or(InvalidTransactionError::BlobCreateTransaction)?;
                FoundryTypedTx::Eip4844(TxEip4844Variant::TxEip4844(alloy_consensus::TxEip4844 {
                    chain_id,
                    nonce,
                    gas_limit,
                    max_fee_per_gas: gas_price,
                    max_priority_fee_per_gas,
                    to,
                    value,
                    access_list,
                    blob_versioned_hashes: request.blob_versioned_hashes.unwrap_or_default(),
                    max_fee_per_blob_gas,
                    input,
                }))
            }
            alloy_consensus::TxType::Eip7702 => {
                let to = *to.to().ok_or_else(|| {
                    InvalidTransactionError::Rejected(
                        "EIP-7702 transactions cannot create contracts".to_string(),
                    )
                })?;
                FoundryTypedTx::Eip7702(alloy_consensus::TxEip7702 {
                    chain_id,
                    nonce,
                    gas_limit,
                    max_fee_per_gas: gas_price,
                    max_priority_fee_per_gas,
                    to,
                    value,
                    access_list,
                    authorization_list: request.authorization_list.unwrap_or_default(),
                    input,
                })
            }
        };
        Ok(PreparedTx::simulated(typed.into_impersonated(), sender))
    }

    /// Classifies an RPC request according to the active network.
    pub(crate) fn parse_transaction_request(
        &self,
        request: WithOtherFields<TransactionRequest>,
    ) -> Result<FoundryTransactionRequest, BlockchainError> {
        request
            .input
            .unique_input()
            .map_err(|err| BlockchainError::RpcError(RpcError::invalid_params(err.to_string())))?;
        // No transaction carries both fee styles, so reject the request rather than pick one.
        if request.gas_price.is_some()
            && (request.max_fee_per_gas.is_some() || request.max_priority_fee_per_gas.is_some())
        {
            return Err(BlockchainError::ConflictingFeeFields);
        }
        let transaction_type = request.transaction_type;
        if transaction_type == Some(foundry_primitives::CIP64_TX_TYPE)
            || request.other.get("feeCurrency").is_some_and(|value| !value.is_null())
        {
            self.ensure_cip64_active()?;
            return FoundryTransactionRequest::new(request)
                .map_err(|err| BlockchainError::InvalidTransactionRequest(err.to_string()));
        }
        #[cfg(feature = "base")]
        if self.is_base() {
            let parsed = FoundryTransactionRequest::try_from(request.clone()).map_err(
                |err: serde_json::Error| {
                    BlockchainError::InvalidTransactionRequest(err.to_string())
                },
            )?;
            if parsed.is_base() {
                return Ok(parsed);
            }
            if transaction_type == Some(DEPOSIT_TX_TYPE_ID)
                || get_deposit_tx_parts(&request.other).is_ok()
            {
                return Ok(FoundryTransactionRequest::Op(request));
            }
            return Ok(FoundryTransactionRequest::Ethereum(request.into_inner()));
        }
        #[cfg(feature = "base")]
        if transaction_type == Some(foundry_primitives::FoundryTxType::Eip8130.into())
            || matches!(
                FoundryTransactionRequest::try_from(request.clone()),
                Ok(FoundryTransactionRequest::Base(_))
            )
        {
            return Err(BlockchainError::BaseTransactionUnsupported);
        }
        if !self.is_tempo() && transaction_type != Some(TEMPO_TX_TYPE_ID) {
            #[cfg(feature = "optimism")]
            if transaction_type == Some(DEPOSIT_TX_TYPE_ID)
                || transaction_type == Some(POST_EXEC_TX_TYPE_ID)
                || get_deposit_tx_parts(&request.other).is_ok()
            {
                return Ok(FoundryTransactionRequest::Op(request));
            }
            return Ok(FoundryTransactionRequest::Ethereum(request.into_inner()));
        }

        let parsed: FoundryTransactionRequest =
            FoundryTransactionRequest::new(request).map_err(|err: serde_json::Error| {
                BlockchainError::InvalidTransactionRequest(err.to_string())
            })?;
        if parsed.is_tempo() {
            self.ensure_tempo_active()?;
        }
        if parsed.is_tempo()
            && self.is_tempo()
            && transaction_type.is_some_and(|ty| ty != TEMPO_TX_TYPE_ID)
        {
            return Err(BlockchainError::FailedToDecodeTransaction);
        }
        Ok(parsed)
    }

    fn build_tempo_request_env(
        &self,
        state: &dyn DatabaseRef,
        request: TempoTransactionRequest,
        fees: &CallFees,
    ) -> Result<(PreparedTx, AASigned), BlockchainError>
    where
        N::ReceiptEnvelope: TxReceipt<Log = alloy_primitives::Log>,
    {
        let caller = request.inner.from.unwrap_or_default();
        let fee_payer = request.fee_payer_signature.and_then(|_| {
            request.clone().build_aa().ok().and_then(|tx| tx.recover_fee_payer(caller).ok())
        });
        let mut request = request;
        request.inner.from = Some(caller);
        request.inner.gas = Some(fees.gas_limit);
        request.inner.nonce = Some(request.inner.nonce.unwrap_or_default());
        request.inner.chain_id = Some(fees.chain_id);
        request.inner.max_fee_per_gas = Some(fees.gas_price);
        request.inner.max_priority_fee_per_gas = Some(fees.max_priority_fee_per_gas);
        request.inner.access_list = Some(request.inner.access_list.clone().unwrap_or_default());
        request.inner.gas_price = None;
        let input = request.inner.input.clone().into_input().unwrap_or_default();
        if request.calls.is_empty() && request.inner.to.is_none() && !input.is_empty() {
            // Alloy represents an omitted top-level `to` as `None`; preserve Ethereum CREATE
            // semantics by materializing it as the Tempo call.
            request.inner.to = Some(TxKind::Create);
        }

        let mut signature = simulated_configurable_account_signature(&mut request)?;
        // An impersonated configurable account is simulated with the placeholder quorum it sends
        // with, unless the request names another signer.
        if signature.is_none()
            && self.cheats.is_impersonated(caller)
            && request.key_id.is_none()
            && request
                .key_type
                .is_none_or(|key_type| key_type == SignatureType::ConfigurableAccount)
        {
            signature = self
                .impersonated_configurable_account_signature(state, caller)?
                .map(TempoSignature::ConfigurableAccount);
        }
        let signature = match signature {
            Some(signature) => signature,
            None => mock_tempo_signature(
                request.key_type.unwrap_or(SignatureType::Secp256k1),
                request.key_data.as_ref(),
                request.key_id,
                caller,
                self.tempo_hardfork().is_t1c(),
            )
            .ok_or_else(|| {
                BlockchainError::InvalidTransactionRequest(
                    "configurable account simulation requires a configuration witness".into(),
                )
            })?,
        };

        // Build the response representation separately so the mocked execution signature does not
        // leak into RPC output.
        let aa = request
            .clone()
            .build_aa()
            .map_err(|err| BlockchainError::InvalidTransactionRequest(err.to_string()))?;
        let response_tx = aa.clone().into_signed(TempoSignature::default());
        let tx = PreparedTx {
            tx: FoundryTxEnvelope::Tempo(aa.into_signed(signature)),
            sender: caller,
            payload: TxPayload::Simulated,
            tempo: Some(TempoSimulation {
                unique_tx_identifier: TEMPO_RPC_SIMULATION_CONTEXT,
                fee_payer,
                key_id: request.key_id,
            }),
            eip8130_sender_actor_id: None,
        };
        Ok((tx, response_tx))
    }

    pub(super) fn prepare_typed_call_env(
        &self,
        state: &dyn DatabaseRef,
        request: FoundryTransactionRequest,
        fee_details: FeeDetails,
        block_env: BlockEnv,
    ) -> Result<PreparedCall, BlockchainError>
    where
        N::ReceiptEnvelope: TxReceipt<Log = alloy_primitives::Log>,
    {
        self.prepare_typed_call_env_with_base(state, request, fee_details, block_env, None)
    }

    fn prepare_typed_call_env_with_base(
        &self,
        state: &dyn DatabaseRef,
        request: FoundryTransactionRequest,
        fee_details: FeeDetails,
        block_env: BlockEnv,
        base_evm_env: Option<&EvmEnv>,
    ) -> Result<PreparedCall, BlockchainError>
    where
        N::ReceiptEnvelope: TxReceipt<Log = alloy_primitives::Log>,
    {
        // Started before any read, so the reads of the call can join it.
        state.prefetch_call(request.as_ref());
        let (request, deposit) = match request {
            FoundryTransactionRequest::Tempo(tempo_request) => {
                self.ensure_tempo_active()?;
                let mut tempo_request = *tempo_request;
                if tempo_request.inner.nonce.is_none() {
                    let caller = tempo_request.inner.from.unwrap_or_default();
                    tempo_request.inner.nonce = Some(tempo_nonce(
                        state,
                        caller,
                        tempo_request.nonce_key.unwrap_or_default(),
                    )?);
                }
                let (evm_env, fees) = self.build_call_env_with_base(
                    &tempo_request.inner,
                    &fee_details,
                    block_env,
                    base_evm_env,
                );
                let (tx, simulated_tempo_tx) =
                    self.build_tempo_request_env(state, tempo_request, &fees)?;
                return Ok(PreparedCall {
                    evm_env,
                    tx,
                    simulated_tempo_tx: Some(simulated_tempo_tx),
                    #[cfg(feature = "base")]
                    simulated_envelope: None,
                });
            }
            #[cfg(feature = "base")]
            FoundryTransactionRequest::Base(request) => {
                self.ensure_base_eip8130_active_at(block_env.timestamp.saturating_to())?;
                // Bounds an explicit gas limit, and is the gas limit of a request without one.
                let gas_limit = if request.as_ref().gas.is_some() {
                    block_env.gas_limit
                } else {
                    call_gas_limit(block_env.gas_limit)
                };
                let (evm_env, _) = self.build_call_env_with_base(
                    request.as_ref(),
                    &fee_details,
                    block_env,
                    base_evm_env,
                );
                let invalid = || {
                    BlockchainError::InvalidTransactionRequest(
                        "invalid EIP-8130 simulation request: missing or conflicting sender, \
                         oversized authentication data, or invalid payer authenticator"
                            .to_string(),
                    )
                };
                // Base's RPC conversion resolves the sender and shapes representative sender and
                // payer authentication blobs, so intrinsic gas prices the authentication scheme.
                let simulation = request
                    .to_base_tx_simulation_tx(self.chain_id().to(), gas_limit)
                    .map_err(|err| {
                        BlockchainError::InvalidTransactionRequest(format!(
                            "invalid EIP-8130 simulation request: {err}"
                        ))
                    })?
                    .base_tx
                    .ok_or_else(invalid)?;
                let sender = request
                    .as_base_tx()
                    .and_then(|aa| aa.sender)
                    .or(request.as_ref().from)
                    .ok_or_else(invalid)?;
                let envelope = FoundryTxEnvelope::Eip8130(simulation.signed);
                let mut tx = PreparedTx::simulated(envelope.clone(), sender);
                tx.eip8130_sender_actor_id = Some(sender.into_word());
                return Ok(PreparedCall {
                    evm_env,
                    tx,
                    simulated_tempo_tx: None,
                    simulated_envelope: Some(envelope),
                });
            }
            FoundryTransactionRequest::Ethereum(mut request)
            | FoundryTransactionRequest::Celo(foundry_primitives::Cip64TransactionRequest {
                inner: mut request,
                ..
            }) => {
                // Account-creation gas depends on the nonce: EIP-8037 checks the address a
                // creation would deploy to, and Tempo charges for nonce 0. So an omitted nonce
                // must not default to 0. A transaction nonce of `u64::MAX` is rejected even
                // without the nonce check, so such a sender keeps the default outside Tempo,
                // where falling back to 0 would incorrectly charge account-creation gas.
                if request.nonce.is_none() {
                    let nonce = tempo_nonce(state, request.from.unwrap_or_default(), U256::ZERO)?;
                    request.nonce = (self.is_tempo() || nonce != u64::MAX).then_some(nonce);
                }
                (request, None)
            }
            #[cfg(any(feature = "base", feature = "optimism"))]
            FoundryTransactionRequest::Op(request) => {
                #[cfg(feature = "optimism")]
                if request.transaction_type == Some(POST_EXEC_TX_TYPE_ID) {
                    return Err(BlockchainError::InvalidTransactionRequest(
                        "OP post-execution transactions cannot be executed on evm2".to_string(),
                    ));
                }
                let deposit = (request.transaction_type == Some(DEPOSIT_TX_TYPE_ID))
                    .then(|| {
                        self.ensure_deposits_active().and_then(|()| {
                            get_deposit_tx_parts(&request.other).map_err(|missing| {
                                BlockchainError::InvalidTransactionRequest(format!(
                                    "missing deposit fields: {}",
                                    missing.join(", ")
                                ))
                            })
                        })
                    })
                    .transpose()?;
                (request.inner, deposit)
            }
        };
        let (evm_env, fees) =
            self.build_call_env_with_base(&request, &fee_details, block_env, base_evm_env);
        let tx = self.build_call_tx(request, &fees, deposit)?;
        Ok(PreparedCall {
            evm_env,
            tx,
            simulated_tempo_tx: None,
            #[cfg(feature = "base")]
            simulated_envelope: None,
        })
    }

    /// Executes a prepared call with `inspector`.
    pub(super) fn transact_call_with_inspector_ref<I: AnyInspector>(
        &self,
        db: &dyn DatabaseRef,
        evm_env: &EvmEnv,
        inspector: &mut I,
        tx: &PreparedTx,
        monad_context: Option<MonadExecutionContext<'_>>,
    ) -> Result<Executed, BlockchainError> {
        self.transact_call_with_inspector_ref_at_hardfork(
            db,
            evm_env,
            inspector,
            tx,
            monad_context,
            self.hardfork(),
            &PrecompileOverrides::default(),
        )
    }

    /// Executes a prepared call with `inspector` at `hardfork`, with `precompile_overrides`.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn transact_call_with_inspector_ref_at_hardfork<I: AnyInspector>(
        &self,
        db: &dyn DatabaseRef,
        evm_env: &EvmEnv,
        inspector: &mut I,
        tx: &PreparedTx,
        monad_context: Option<MonadExecutionContext<'_>>,
        hardfork: FoundryHardfork,
        precompile_overrides: &PrecompileOverrides,
    ) -> Result<Executed, BlockchainError> {
        let mut opts = self.evm_options_at(evm_env, hardfork);
        opts.precompile_overrides = precompile_overrides.clone();
        let context = self.tx_context(monad_context, tx, false);
        self.execute_tx(db, evm_env, &opts, tx, &context, inspector)
    }

    pub(crate) fn call_with_state_and_context(
        &self,
        state: &dyn DatabaseRef,
        request: WithOtherFields<TransactionRequest>,
        fee_details: FeeDetails,
        block_env: BlockEnv,
        mut monad_context: Option<MonadReplayContext>,
        precompile_overrides: &PrecompileOverrides,
    ) -> Result<CallOutcome, BlockchainError>
    where
        N::ReceiptEnvelope: TxReceipt<Log = alloy_primitives::Log>,
    {
        let mut inspector = self.build_inspector();
        let PreparedCall { evm_env, tx, .. } =
            self.prepare_call_env(state, request, fee_details, block_env)?;
        let executed = self.transact_call_with_inspector_ref_at_hardfork(
            state,
            &evm_env,
            &mut inspector,
            &tx,
            monad_context.as_mut().map(next_monad_context),
            self.hardfork(),
            precompile_overrides,
        )?;
        inspector.print_logs();
        if self.print_traces {
            inspector.into_print_traces(self.call_trace_decoder());
        }
        Ok(CallOutcome::from(executed))
    }

    /// Returns the gas the fee payer of `request` in Tempo mode pays for at its max fee per gas
    /// with its balance of the fee token the protocol charges, or `None` when it is unpriced.
    ///
    /// A Tempo node caps a gas estimate by this allowance, since estimates charge no fee.
    pub(crate) fn tempo_fee_payer_gas_allowance(
        &self,
        state: &dyn DatabaseRef,
        request: FoundryTransactionRequest,
        fee_details: FeeDetails,
        block_env: BlockEnv,
    ) -> Result<Option<u64>, BlockchainError>
    where
        N::ReceiptEnvelope: TxReceipt<Log = alloy_primitives::Log>,
    {
        let PreparedCall { tx, .. } =
            self.prepare_typed_call_env(state, request, fee_details, block_env)?;
        let tx = TempoEvmNetwork::prepared_evm_tx(&tx, None)?;
        let max_fee_per_gas = tx.max_fee_per_gas();
        if max_fee_per_gas == 0 {
            return Ok(None);
        }
        let fee_payer = tx.fee_payer().map_err(|_| {
            BlockchainError::Message(format!(
                "tempo transaction error: {}",
                TempoInvalidTransaction::InvalidFeePayerSignature
            ))
        })?;
        let hardfork = self.tempo_hardfork();
        let mut db = EvmDb::for_storage(state);
        let mut db: &mut dyn DynDatabase = &mut db;
        let actions = StorageActions::disabled();
        let balance = match TempoFeeManager::new().resolve_fee_token(
            &mut db,
            &tx,
            fee_payer,
            hardfork,
            actions.clone(),
        ) {
            Ok(fee_token) => db.get_token_balance(fee_token, fee_payer, hardfork, actions),
            // No fallback token covers the fee at the request's gas limit; cap by the largest.
            Err(TempoPrecompileError::TIP20(TIP20Error::InsufficientBalance(error))) => {
                Ok(error.available)
            }
            Err(error) => Err(error),
        }
        .map_err(|error| BlockchainError::Message(error.to_string()))?;
        Ok(Some(
            balance
                .saturating_mul(TEMPO_GAS_PRICE_SCALING_FACTOR)
                .checked_div(U256::from(max_fee_per_gas))
                .unwrap_or_default()
                .saturating_to(),
        ))
    }

    pub(crate) fn call_with_state_typed_gas_limit(
        &self,
        state: &dyn DatabaseRef,
        request: FoundryTransactionRequest,
        fee_details: FeeDetails,
        block_env: BlockEnv,
        mut options: GasEstimateCallOptions,
    ) -> Result<CallOutcome, BlockchainError>
    where
        N::ReceiptEnvelope: TxReceipt<Log = alloy_primitives::Log>,
    {
        // Estimation probes do not return or print traces, but still collect console logs.
        let mut inspector = AnvilInspector::default();
        if self.print_logs {
            inspector = inspector.with_log_collector();
        }
        let PreparedCall { mut evm_env, mut tx, .. } =
            self.prepare_typed_call_env(state, request, fee_details, block_env)?;
        evm_env.cfg_env.disable_fee_charge = options.disable_fee_charge;
        tx.tx = with_gas_limit(tx.tx, options.gas_limit);
        let executed = self.transact_call_with_inspector_ref_at_hardfork(
            state,
            &evm_env,
            &mut inspector,
            &tx,
            options.monad_context.as_mut().map(next_monad_context),
            self.hardfork(),
            &options.precompile_overrides,
        )?;
        let print_logs = match options.console_logs {
            ConsoleLogs::OnFailure => !executed.result.stop.is_success(),
            ConsoleLogs::Never => false,
        };
        if print_logs {
            inspector.print_logs();
        }
        Ok(CallOutcome::from(executed))
    }

    pub(crate) fn build_access_list_with_state_and_context(
        &self,
        state: &dyn DatabaseRef,
        request: FoundryTransactionRequest,
        block_env: BlockEnv,
        monad_context: Option<MonadReplayContext>,
        deadline: Instant,
    ) -> Result<(InstrStop, u64, AccessList), BlockchainError>
    where
        N::ReceiptEnvelope: TxReceipt<Log = alloy_primitives::Log>,
    {
        let block_fees = (block_env.basefee, block_env.blob_excess_gas_and_price);
        let initial = request.as_ref().access_list.clone().unwrap_or_default();
        let PreparedCall { mut evm_env, mut tx, .. } =
            self.prepare_typed_call_env(state, request, FeeDetails::zero(), block_env)?;
        Self::use_block_fees(&mut evm_env, &mut tx, block_fees);
        let mut inspector = (
            AccessListInspector::new(initial)
                .with_excluded_from_tx(&tx.tx, evm_env.cfg_env.chain_id),
            AnvilInspector::default(),
        );
        let mut applied = None;
        // Warming one slot can change the path and expose another. Keep the collector across
        // replays so slots from earlier paths survive, but start each execution at the same state.
        loop {
            let executed = self.transact_call_with_inspector_ref(
                state,
                &evm_env,
                &mut inspector,
                &tx,
                monad_context.clone().as_mut().map(next_monad_context),
            )?;
            let access_list = inspector.0.access_list();
            #[cfg(feature = "monad")]
            let access_list = if self.is_monad() {
                monad::normalize_access_list(access_list, self.monad_hardfork())
            } else {
                access_list
            };
            if applied.as_ref() == Some(&access_list) {
                inspector.1.print_logs();
                return Ok((executed.result.stop, executed.result.tx_gas_used(), access_list));
            }
            // A cold fork can spend the entire budget fetching slots. Always replay the first
            // list to measure its gas, and only time out if that replay discovers more accesses.
            if applied.is_some() && Instant::now() >= deadline {
                break;
            }
            tx.tx = with_access_list(tx.tx, access_list.clone())?;
            applied = Some(access_list);
            if self.print_logs {
                inspector.1 = AnvilInspector::default().with_log_collector();
            }
        }
        Err(RpcError {
            code: ErrorCode::ServerError(-32002),
            message: "request timed out".into(),
            data: None,
        }
        .into())
    }

    /// Restores the block's base and blob base fees that a zero-fee call env clears. Like geth,
    /// access lists are built at the block's fees.
    fn use_block_fees(
        evm_env: &mut EvmEnv,
        tx: &mut PreparedTx,
        (basefee, blob_excess_gas_and_price): (u64, Option<BlobExcessGasAndPrice>),
    ) {
        evm_env.block_env.basefee = basefee;
        evm_env.block_env.blob_excess_gas_and_price = blob_excess_gas_and_price;
        if let FoundryTxEnvelope::Eip4844(signed) = &tx.tx
            && signed.tx().tx().max_fee_per_blob_gas == 0
        {
            let blob_gasprice = evm_env.block_env.blob_gasprice().unwrap_or_default();
            let mut inner = signed.tx().tx().clone();
            inner.max_fee_per_blob_gas = blob_gasprice;
            tx.tx = FoundryTypedTx::Eip4844(TxEip4844Variant::TxEip4844(inner)).into_impersonated();
        }
    }
}

impl<N: Network> Backend<N>
where
    Self: TransactionValidator<FoundryTxEnvelope>,
    N: Network<TxEnvelope = FoundryTxEnvelope, ReceiptEnvelope = FoundryReceiptEnvelope>,
{
    /// Executes the [TransactionRequest] without writing to the DB
    ///
    /// # Errors
    ///
    /// Returns an error if the `block_number` is greater than the current height
    pub async fn call(
        &self,
        request: WithOtherFields<TransactionRequest>,
        fee_details: FeeDetails,
        block_request: Option<BlockRequest<FoundryTxEnvelope>>,
        overrides: EvmOverrides,
    ) -> Result<CallOutcome, BlockchainError> {
        self.prefetch_impersonated_configurable_accounts([request.from]).await;
        self.with_database_at_and_context(block_request, |state, mut block, monad_context| {
            let block_number = block.number;
            let outcome = {
                let mut cache_db = CacheDB::new(state);
                if let Some(block_overrides) = overrides.block {
                    apply_block_overrides(*block_overrides, &mut cache_db, &mut block);
                }
                let precompile_overrides =
                    self.call_precompile_overrides(overrides.state.as_ref(), &block)?;
                if let Some(state_overrides) = overrides.state {
                    apply_state_overrides(state_overrides, &mut cache_db)?;
                }
                self.call_with_state_and_context(
                    &cache_db,
                    request,
                    fee_details,
                    block,
                    monad_context,
                    &precompile_overrides,
                )
            }?;
            trace!(target: "backend", "call return {:?} out: {:?} gas {} on block {}", outcome.exit, outcome.output, outcome.gas_used, block_number);
            Ok(outcome)
        })
        .await
    }

    pub async fn call_with_tracing(
        &self,
        request: WithOtherFields<TransactionRequest>,
        fee_details: FeeDetails,
        block_request: Option<BlockRequest<FoundryTxEnvelope>>,
        opts: GethDebugTracingCallOptions,
    ) -> Result<GethTrace, BlockchainError> {
        self.prefetch_impersonated_configurable_accounts([request.from]).await;
        let GethDebugTracingCallOptions {
            tracing_options,
            block_overrides,
            state_overrides,
            tx_index,
        } = opts;

        if let Some(tx_index) = tx_index {
            return self
                .call_with_tracing_at_tx_index(
                    request,
                    fee_details,
                    block_request,
                    tx_index,
                    tracing_options,
                    state_overrides,
                    block_overrides,
                )
                .await;
        }

        self.with_database_at_and_context(block_request, |state, block, monad_context| {
            let cache_db = CacheDB::new(&*state as &dyn DatabaseRef);
            self.trace_call_with_state(
                request,
                fee_details,
                block,
                cache_db,
                tracing_options,
                state_overrides,
                block_overrides,
                monad_context,
                None,
            )
        })
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn call_with_tracing_at_tx_index(
        &self,
        request: WithOtherFields<TransactionRequest>,
        fee_details: FeeDetails,
        block_request: Option<BlockRequest<FoundryTxEnvelope>>,
        tx_index: u64,
        tracing_options: GethDebugTracingOptions,
        state_overrides: Option<StateOverride>,
        block_overrides: Option<BlockOverrides>,
    ) -> Result<GethTrace, BlockchainError> {
        let tx_index = usize::try_from(tx_index).map_err(|_| {
            BlockchainError::RpcError(RpcError::invalid_params(format!(
                "tx_index {tx_index} does not fit in usize"
            )))
        })?;
        let block_number = match block_request {
            Some(BlockRequest::Pending(_)) => {
                return Err(BlockchainError::RpcError(RpcError::invalid_params(
                    "tx_index is not supported for pending blocks".to_string(),
                )));
            }
            Some(BlockRequest::Number(number)) => number,
            None => self.best_number(),
        };
        let block_id = BlockId::number(block_number);

        if let Some(block) = self.get_block(block_id) {
            return self.mined_trace_call_at_tx_index(
                request,
                fee_details,
                &block,
                tx_index,
                tracing_options,
                state_overrides,
                block_overrides,
            );
        }

        if let Some(fork) = self.get_fork()
            && fork.predates_fork_inclusive(block_number)
        {
            let opts = GethDebugTracingCallOptions {
                tracing_options,
                state_overrides,
                block_overrides,
                tx_index: Some(tx_index as u64),
            };
            return Ok(fork.debug_trace_call(request, block_id, opts).await?);
        }

        Err(BlockchainError::BlockNotFound)
    }

    #[allow(clippy::too_many_arguments)]
    fn mined_trace_call_at_tx_index(
        &self,
        request: WithOtherFields<TransactionRequest>,
        fee_details: FeeDetails,
        block: &Block,
        tx_index: usize,
        tracing_options: GethDebugTracingOptions,
        state_overrides: Option<StateOverride>,
        block_overrides: Option<BlockOverrides>,
    ) -> Result<GethTrace, BlockchainError> {
        let transaction_count = block.body.transactions.len();
        if tx_index >= transaction_count {
            return Err(BlockchainError::RpcError(RpcError::invalid_params(format!(
                "tx_index {tx_index} out of bounds for block with {transaction_count} transactions"
            ))));
        }

        let mined = self.mined_block_transactions(block)?;
        self.with_parent_state(block, |parent_state| {
            let (cache_db, evm_env, hardfork) =
                self.replay_mined_transaction_prefix(block, &mined, parent_state, tx_index)?;
            self.trace_call_with_state(
                request,
                fee_details,
                evm_env.block_env.clone(),
                cache_db,
                tracing_options,
                state_overrides,
                block_overrides,
                self.active_monad_context_before_mined_transaction(
                    block.header.parent_hash,
                    &block.body.transactions,
                    mined.iter().map(|tx| &tx.info),
                    tx_index,
                )?,
                Some((evm_env, hardfork)),
            )
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn trace_call_with_state(
        &self,
        request: WithOtherFields<TransactionRequest>,
        fee_details: FeeDetails,
        mut block: BlockEnv,
        mut cache_db: CacheDB<&dyn DatabaseRef>,
        tracing_options: GethDebugTracingOptions,
        state_overrides: Option<StateOverride>,
        block_overrides: Option<BlockOverrides>,
        mut monad_context: Option<MonadReplayContext>,
        historical_execution: Option<(EvmEnv, FoundryHardfork)>,
    ) -> Result<GethTrace, BlockchainError> {
        if let Some(block_overrides) = block_overrides {
            apply_block_overrides(block_overrides, &mut cache_db, &mut block);
        }
        let precompile_overrides =
            self.call_precompile_overrides(state_overrides.as_ref(), &block)?;
        if let Some(state_overrides) = state_overrides {
            apply_state_overrides(state_overrides, &mut cache_db)?;
        }

        let (trace, _) = self.trace_call_on_db(
            request,
            fee_details,
            block,
            &cache_db,
            tracing_options,
            &precompile_overrides,
            monad_context.as_mut(),
            historical_execution.as_ref(),
            false,
        )?;
        Ok(trace)
    }

    /// Traces `request` on `cache_db` and returns the trace with the state changes of the call,
    /// which are not committed.
    ///
    /// With `tempo_envelope_identity`, a simulated Tempo call gets the identity of its envelope
    /// instead of the fixed simulation context, so calls that see each other's state changes do
    /// not collide.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn trace_call_on_db(
        &self,
        request: WithOtherFields<TransactionRequest>,
        fee_details: FeeDetails,
        block: BlockEnv,
        cache_db: &CacheDB<&dyn DatabaseRef>,
        tracing_options: GethDebugTracingOptions,
        precompile_overrides: &PrecompileOverrides,
        monad_context: Option<&mut MonadReplayContext>,
        historical_execution: Option<&(EvmEnv, FoundryHardfork)>,
        tempo_envelope_identity: bool,
    ) -> Result<(GethTrace, PendingState), BlockchainError> {
        let GethDebugTracingOptions { config, tracer, tracer_config, .. } = tracing_options;
        let block_number = block.number;
        let base_evm_env = historical_execution.map(|(evm_env, _)| evm_env);
        let hardfork =
            historical_execution.map(|(_, hardfork)| *hardfork).unwrap_or_else(|| self.hardfork());
        let prepare = || -> Result<_, BlockchainError> {
            let PreparedCall { evm_env, mut tx, simulated_tempo_tx, .. } = self
                .prepare_call_env_from_base(cache_db, request, fee_details, block, base_evm_env)?;
            if tempo_envelope_identity {
                apply_tempo_envelope_identity(&mut tx, simulated_tempo_tx.as_ref());
            }
            Ok((evm_env, tx))
        };

        if let Some(tracer) = tracer {
            return match tracer {
                GethDebugTracerType::BuiltInTracer(tracer) => match tracer {
                    GethDebugBuiltInTracerType::CallTracer => {
                        let call_config = call_config_from_tracer_config(tracer_config)
                            .map_err(|e| RpcError::invalid_params(e.to_string()))?;

                        let mut inspector = self.build_inspector().with_tracing_config(
                            TracingInspectorConfig::from_geth_call_config(&call_config),
                        );

                        let (evm_env, tx) = prepare()?;
                        let executed = self.transact_call_with_inspector_ref_at_hardfork(
                            cache_db,
                            &evm_env,
                            &mut inspector,
                            &tx,
                            monad_context.map(next_monad_context),
                            hardfork,
                            precompile_overrides,
                        )?;

                        inspector.print_logs();
                        if self.print_traces {
                            inspector.print_traces(self.call_trace_decoder());
                        }

                        let tracing_inspector = inspector.tracer.expect("tracer disappeared");

                        let trace = tracing_inspector
                            .with_transaction_gas_limit(tx.tx.gas_limit())
                            .into_geth_builder()
                            .geth_call_traces(call_config, executed.result.ext.charged_gas);
                        Ok((trace.into(), executed.state))
                    }
                    GethDebugBuiltInTracerType::PreStateTracer => {
                        let pre_state_config = tracer_config
                            .into_pre_state_config()
                            .map_err(|e| RpcError::invalid_params(e.to_string()))?;

                        let mut inspector = TracingInspector::new(
                            TracingInspectorConfig::from_geth_prestate_config(&pre_state_config),
                        );

                        let (evm_env, tx) = prepare()?;
                        let executed = self.transact_call_with_inspector_ref_at_hardfork(
                            cache_db,
                            &evm_env,
                            &mut inspector,
                            &tx,
                            monad_context.map(next_monad_context),
                            hardfork,
                            precompile_overrides,
                        )?;

                        let state = executed.state.clone();
                        let trace = geth_prestate_traces(
                            inspector,
                            executed,
                            &pre_state_config,
                            cache_db,
                            evm_env.cfg_env.spec,
                        )?;
                        Ok((trace.into(), state))
                    }
                    GethDebugBuiltInTracerType::NoopTracer => {
                        Ok((NoopFrame::default().into(), PendingState::default()))
                    }
                    GethDebugBuiltInTracerType::FourByteTracer
                    | GethDebugBuiltInTracerType::MuxTracer
                    | GethDebugBuiltInTracerType::FlatCallTracer
                    | GethDebugBuiltInTracerType::Erc7562Tracer
                    | GethDebugBuiltInTracerType::StateGasTracer => {
                        Err(RpcError::invalid_params("unsupported tracer type").into())
                    }
                },
                #[cfg(not(feature = "js-tracer"))]
                GethDebugTracerType::JsTracer(_) => Err(js_tracer_unsupported()),
                #[cfg(feature = "js-tracer")]
                GethDebugTracerType::JsTracer(code) => {
                    let mut inspector = JsInspector::new(code, tracer_config.into_json())
                        .map_err(|err| RpcError::invalid_params(err.to_string()))?;
                    let (evm_env, tx) = prepare()?;
                    let executed = self.transact_call_with_inspector_ref_at_hardfork(
                        cache_db,
                        &evm_env,
                        &mut inspector,
                        &tx,
                        monad_context.map(next_monad_context),
                        hardfork,
                        precompile_overrides,
                    )?;
                    let state = executed.state.clone();
                    let trace = with_evm_network!(self.networks.execution_network(), E => {
                        js_trace_result::<E>(&mut inspector, executed, &tx, &evm_env, cache_db)
                    })?;
                    Ok((trace, state))
                }
            };
        }

        // defaults to StructLog tracer used since no tracer is specified
        let mut inspector = self
            .build_inspector()
            .with_tracing_config(TracingInspectorConfig::from_geth_config(&config));

        let (evm_env, tx) = prepare()?;
        let executed = self.transact_call_with_inspector_ref_at_hardfork(
            cache_db,
            &evm_env,
            &mut inspector,
            &tx,
            monad_context.map(next_monad_context),
            hardfork,
            precompile_overrides,
        )?;

        let tracing_inspector = inspector.tracer.expect("tracer disappeared");
        let result = executed.result;
        let exit_reason = result.stop;
        let gas_used = result.tx_gas_used();

        let charged_gas = result.ext.charged_gas;
        trace!(target: "backend", ?exit_reason, out = ?result.output, %gas_used, %charged_gas, %block_number, "trace call");

        let mut res = tracing_inspector.into_geth_builder().geth_traces_with_result_gas(
            &result,
            result.output.clone(),
            config,
        );
        // Only the root summary reports the charge; opcode and multidimensional gas stay intact.
        res.gas = charged_gas;

        Ok((res.into(), executed.state))
    }
}
