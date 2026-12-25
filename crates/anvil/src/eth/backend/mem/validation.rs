//! Pool admission and mining validation.

use super::*;

impl<N: Network> Backend<N>
where
    N: Network<TxEnvelope = FoundryTxEnvelope, ReceiptEnvelope = FoundryReceiptEnvelope>,
{
    /// Validates a transaction candidate selected for mining.
    pub(super) fn validate_mining_pool_transaction_for(
        &self,
        pool_tx: &PoolTransaction<FoundryTxEnvelope>,
        account: &AccountInfo,
        evm_env: &EvmEnv,
    ) -> Result<(), InvalidTransactionError> {
        #[cfg(feature = "monad")]
        if self.validate_monad_mining_pool_transaction_for(pool_tx) {
            return Ok(());
        }

        self.validate_pool_transaction_for(&pool_tx.pending_transaction, account, evm_env)
    }

    /// Runs Tempo's transaction-pool validation for `pending` against the latest state.
    ///
    /// This is the pipeline the node runs before admitting a transaction: it resolves the fee
    /// token the way execution will, including a token inferred from the called TIP20 or DEX
    /// swap and a preference the transaction itself sets, charges intrinsic gas, and checks the
    /// fee payer's balance against the maximum fee with execution's rounding, all without
    /// committing state.
    async fn validate_tempo_pool_transaction(
        &self,
        pending: &PendingTransaction<FoundryTxEnvelope>,
        evm_env: &EvmEnv,
    ) -> Result<(), BlockchainError> {
        let tx = PreparedTx::pending(pending);
        let evm_env = evm_env.clone();
        let opts = self.evm_options(&evm_env);
        self.with_database_at(None, move |state, _| {
            let mut evm = build_evm::<TempoEvmNetwork>(&*state, &evm_env, &opts)?;
            // Pool admission does not require the lower validity bound.
            evm.ext_mut().skip_valid_after_check = true;
            let evm_tx = TempoEvmNetwork::prepared_evm_tx(&tx, opts.cheats.as_ref())?;
            TempoEvmNetwork::set_tx_context(&mut evm, &evm_tx, &TxContext::default());
            let Err(err) = evm.transact(&evm_tx) else { return Ok(()) };
            // Report a fee token shortfall with the payer's token balance and the required fee.
            if let HandlerError::External(err) = &err
                && let Some(TempoInvalidTransaction::CollectFeePreTx(
                    FeePaymentError::InsufficientFeeTokenBalance { fee, balance },
                )) = err.downcast_ref()
            {
                return Err(InvalidTransactionError::TempoInsufficientFeeTokenBalance {
                    balance: *balance,
                    required: *fee,
                }
                .into());
            }
            match err.into() {
                // The pool queues transactions ahead of their nonce lane; evm2 has no
                // validation-only entry point.
                BlockchainError::InvalidTransaction(InvalidTransactionError::NonceTooHigh) => {
                    // The nonce check runs before fees are collected, so check the FeeAMM route
                    // directly, as the Tempo pool does at every nonce, without depending on an
                    // access key or balance the transactions filling the gap may provide.
                    let Ok(fee_payer) = evm_tx.fee_payer() else { return Ok(()) };
                    let hardfork = opts.hardfork.into();
                    let mut db = EvmDb::for_storage(&*state);
                    let mut db: &mut dyn DynDatabase = &mut db;
                    let actions = StorageActions::disabled();
                    let Ok(fee_token) = TempoFeeManager::new().resolve_fee_token(
                        &mut db,
                        &evm_tx,
                        fee_payer,
                        hardfork,
                        actions.clone(),
                    ) else {
                        return Ok(());
                    };
                    let base_fee = evm_env.block_env.basefee;
                    let fee = calc_gas_balance_spending(
                        evm_tx.evm_tx().gas_limit(),
                        evm_tx.evm_tx().effective_gas_price(Some(base_fee)),
                    );
                    // Execution collects no fee, and so needs no liquidity, when it is zero.
                    if fee.is_zero() {
                        return Ok(());
                    }
                    let beneficiary = evm_env.block_env.beneficiary;
                    let (validator_token, route) = db
                        .with_read_only_storage_ctx(hardfork, actions, || {
                            let fee_manager = TipFeeManager::new();
                            let validator_token = fee_manager.get_validator_token(beneficiary)?;
                            let (route, ..) =
                                fee_manager.plan_fee_route(fee_token, validator_token, fee)?;
                            Ok::<_, TempoPrecompileError>((validator_token, route))
                        })
                        .map_err(|err| BlockchainError::Message(err.to_string()))?;
                    if route.is_some() {
                        return Ok(());
                    }
                    Err(HandlerError::external(TempoInvalidTransaction::CollectFeePreTx(
                        FeePaymentError::InsufficientAmmLiquidity {
                            user_token: Some(fee_token),
                            validator_token: Some(validator_token),
                            fee,
                        },
                    ))
                    .into())
                }
                err => Err(err),
            }
        })
        .await?
    }

    /// Runs base-evm2's verified EIP-8130 preparation against the latest state and discards it.
    ///
    /// Sender and payer authorization, account changes, replay checks and payer rules fail at
    /// admission instead of after entering the pool; no phase calls run. A sequence ahead of its
    /// channel nonce is the sole tolerated inclusion error: the pool queues it until the gap is
    /// filled.
    #[cfg(feature = "base")]
    async fn validate_eip8130_pool_transaction(
        &self,
        pending: &PendingTransaction<FoundryTxEnvelope>,
        evm_env: &EvmEnv,
        ready_for_execution: bool,
    ) -> Result<(), BlockchainError> {
        let tx = PreparedTx::pending(pending);
        let evm_env = evm_env.clone();
        let opts = self.evm_options(&evm_env);
        self.with_database_at(None, move |state, _| {
            let mut evm = build_evm::<BaseEvmNetwork>(&*state, &evm_env, &opts)?;
            let evm_tx = BaseEvmNetwork::prepared_evm_tx(&tx, opts.cheats.as_ref())?;
            BaseEvmNetwork::set_tx_context(&mut evm, &evm_tx, &TxContext::default());
            match evm.validate_tx(&evm_tx).map_err(BlockchainError::from) {
                Ok(()) => Ok(()),
                Err(BlockchainError::InvalidTransaction(InvalidTransactionError::NonceTooHigh))
                    if !ready_for_execution =>
                {
                    Ok(())
                }
                Err(err)
                    if !ready_for_execution
                        && err.to_string().contains("is ahead of the channel nonce") =>
                {
                    Ok(())
                }
                Err(BlockchainError::InvalidTransaction(InvalidTransactionError::Rejected(
                    reason,
                ))) => Err(BlockchainError::Eip8130TransactionRejected(reason)),
                Err(BlockchainError::InvalidTransaction(err)) => {
                    Err(BlockchainError::Eip8130TransactionRejected(err.to_string()))
                }
                Err(err) => Err(err),
            }
        })
        .await?
    }
}

#[async_trait::async_trait]
impl<N: Network> TransactionValidator<FoundryTxEnvelope> for Backend<N>
where
    N: Network<TxEnvelope = FoundryTxEnvelope, ReceiptEnvelope = FoundryReceiptEnvelope>,
{
    async fn validate_pool_transaction(
        &self,
        tx: &PendingTransaction<FoundryTxEnvelope>,
    ) -> Result<(), BlockchainError> {
        let address = *tx.sender();
        #[cfg_attr(not(feature = "base"), allow(unused_mut))]
        let (account, mut evm_env) = {
            let db = self.db.read().await;
            let env = self.next_evm_env(&**db)?;
            let mut account = db.basic_ref(address)?.unwrap_or_default();
            if !env.cfg_env.disable_eip3607
                && !account.is_empty_code_hash()
                && account.code.is_none()
            {
                account.code = Some(db.code_by_hash_ref(account.code_hash)?);
            }
            (account, env)
        };
        #[cfg(feature = "base")]
        if tx.transaction.as_ref().is_eip8130() {
            evm_env.block_env.timestamp = U256::from(self.eip8130_pool_timestamp());
        }

        #[cfg(feature = "base")]
        if let FoundryTxEnvelope::Eip8130(signed) = tx.transaction.as_ref() {
            let body = signed.tx();
            let now = self.eip8130_pool_timestamp_ms();
            let rejected = |error: &dyn std::fmt::Display| {
                BlockchainError::Eip8130TransactionRejected(error.to_string())
            };
            signed.validate_admission_static(self.chain_id().to()).map_err(|e| rejected(&e))?;
            signed.validate_timestamp(now).map_err(|e| rejected(&e))?;
            // Authentication reads no state, so it runs before the nonce checks, which let a
            // future-nonce transaction into the queue without executing it.
            ResolvedSender::resolve(signed)
                .and_then(|sender| TransactionAuthorizer::authorize(signed, sender))
                .map_err(|e| rejected(&e))?;

            let channel_nonce = if body.nonce_key == TxBaseConstants::NONCE_KEY_MAX {
                None
            } else if body.nonce_key.is_zero() {
                Some(account.nonce)
            } else {
                let slot = NonceManagerSlots::nonce_slot(address, body.nonce_key)
                    .ok_or_else(|| rejected(&"nonce_key 0 is the protocol nonce"))?;
                let word = self.storage_at(NonceManagerSlots::ADDRESS, slot, None).await?;
                Some(TxBaseNonce::decode_channel_nonce(word.into()).to::<u64>())
            };
            if let Some(channel) = channel_nonce
                && body.nonce_sequence < channel
            {
                return Err(rejected(&format!(
                    "nonce sequence {} is below the channel nonce {channel}",
                    body.nonce_sequence
                )));
            }
            let ready_for_execution =
                channel_nonce.is_none_or(|nonce| body.nonce_sequence == nonce);

            // Intrinsic gas depends only on the transaction and its sender. Like Base's pool, the
            // gas limit must cover both the sender-intrinsic gas and the EIP-7623 calldata floor.
            let intrinsic = IntrinsicGas::compute(signed, address);
            if body.gas_limit < intrinsic.sender_floor() {
                return Err(rejected(
                    &"transaction gas limit is below the EIP-7623 calldata floor",
                ));
            }
            if intrinsic.execution_gas_available(body.gas_limit).is_none() {
                return Err(rejected(&"sender intrinsic gas exceeds transaction gas limit"));
            }

            let payer = body.payer.unwrap_or(address);
            let payer_balance = if payer == address {
                account.balance
            } else {
                self.get_account(payer).await?.balance
            };
            let required = base::eip8130_max_fee_charge(
                body.gas_limit,
                intrinsic.payer_auth_cost,
                body.max_fee_per_gas,
            );
            if payer_balance < required {
                return Err(rejected(&format!(
                    "gas payer balance {payer_balance} is below the required {required}"
                )));
            }

            self.validate_eip8130_pool_transaction(tx, &evm_env, ready_for_execution).await?;
        }

        // Tempo AA: validate time bounds (async checks)
        if let FoundryTxEnvelope::Tempo(aa_tx) = tx.transaction.as_ref() {
            let tempo_tx = aa_tx.tx();
            let current_time = evm_env.block_env.timestamp.saturating_to::<u64>();

            // Reject if valid_before is expired or too close to current time (< 3 seconds)
            const AA_VALID_BEFORE_MIN_SECS: u64 = 3;
            if let Some(valid_before) = tempo_tx.valid_before.map(|v| v.get()) {
                let min_allowed = current_time.saturating_add(AA_VALID_BEFORE_MIN_SECS);
                if valid_before <= min_allowed {
                    return Err(InvalidTransactionError::TempoValidBeforeExpired {
                        valid_before,
                        min_allowed,
                    }
                    .into());
                }

                let hardfork = self.tempo_hardfork();
                if hardfork.is_t1() && tempo_tx.is_expiring_nonce_tx() {
                    let max_expiry_secs = hardfork.expiring_nonce_max_expiry_secs();
                    let max_allowed = current_time.saturating_add(max_expiry_secs);
                    if valid_before > max_allowed {
                        return Err(InvalidTransactionError::TempoValidBeforeTooFar {
                            valid_before,
                            max_expiry_secs,
                            max_allowed,
                        }
                        .into());
                    }
                }
            }

            // Reject if valid_after is too far in the future. Mirrors Tempo's default pool limit
            // (`DEFAULT_AA_VALID_AFTER_MAX_SECS`), which is aligned with its queued transaction
            // lifetime.
            const AA_VALID_AFTER_MAX_SECS: u64 = 120;
            if let Some(valid_after) = tempo_tx.valid_after.map(|v| v.get()) {
                let max_allowed = current_time.saturating_add(AA_VALID_AFTER_MAX_SECS);
                if valid_after > max_allowed {
                    return Err(InvalidTransactionError::TempoValidAfterTooFar {
                        valid_after,
                        max_valid_after_secs: AA_VALID_AFTER_MAX_SECS,
                        max_allowed,
                    }
                    .into());
                }
            }
        }

        self.validate_pool_transaction_for(tx, &account, &evm_env)?;

        // Tempo charges gas in a fee token for every transaction type, never in the native token,
        // so the node's own pool validation replaces the native balance check skipped above.
        if self.is_tempo() && !self.disable_pool_balance_checks {
            self.validate_tempo_pool_transaction(tx, &evm_env).await?;
        }

        Ok(())
    }

    fn validate_pool_transaction_for(
        &self,
        pending: &PendingTransaction<FoundryTxEnvelope>,
        account: &AccountInfo,
        evm_env: &EvmEnv,
    ) -> Result<(), InvalidTransactionError> {
        let tx = &pending.transaction;

        if let Some(tx_chain_id) = tx.chain_id() {
            let chain_id = self.chain_id();
            if chain_id.to::<u64>() != tx_chain_id {
                // EIP-155 binds a legacy signature to one chain once Spurious Dragon is active.
                // <https://eips.ethereum.org/EIPS/eip-155>
                if tx.as_ref().is_legacy() {
                    if evm_env.cfg_env.spec >= SpecId::SPURIOUS_DRAGON {
                        debug!(target: "backend", ?chain_id, ?tx_chain_id, "incompatible EIP155-based V");
                        return Err(InvalidTransactionError::IncompatibleEIP155);
                    }
                } else {
                    debug!(target: "backend", ?chain_id, ?tx_chain_id, "invalid chain id");
                    return Err(InvalidTransactionError::InvalidChainId);
                }
            }
        }

        // Reject native value transfers on Tempo networks
        if self.is_tempo() && !tx.value().is_zero() {
            warn!(target: "backend", "[{:?}] native value transfer not allowed in Tempo mode", tx.hash());
            return Err(InvalidTransactionError::TempoNativeValueTransfer);
        }

        // Tempo AA T5: cap authorization list size
        if self.is_tempo_hardfork_active(TempoHardfork::T5)
            && let FoundryTxEnvelope::Tempo(aa_tx) = tx.as_ref()
        {
            const MAX_TEMPO_AUTHORIZATIONS: usize = 16;
            let auth_count = aa_tx.tx().tempo_authorization_list.len();
            if auth_count > MAX_TEMPO_AUTHORIZATIONS {
                warn!(target: "backend", "[{:?}] Tempo tx has too many authorizations: {}", tx.hash(), auth_count);
                return Err(InvalidTransactionError::TempoTooManyAuthorizations {
                    count: auth_count,
                    max: MAX_TEMPO_AUTHORIZATIONS,
                });
            }
        }

        #[cfg(feature = "base")]
        if let FoundryTxEnvelope::Eip8130(signed) = pending.transaction.as_ref() {
            signed
                .validate_admission_static(evm_env.cfg_env.chain_id)
                .map_err(|error| InvalidTransactionError::Eip8130(error.to_string()))?;
            signed
                .validate_timestamp(
                    evm_env.block_env.timestamp.saturating_to::<u64>().saturating_mul(1_000),
                )
                .map_err(|error| InvalidTransactionError::Eip8130(error.to_string()))?;
        }

        // Deposits, EIP-8130 and Tempo AA have their own sender and nonce rules.
        let is_deposit_tx = is_deposit(pending.transaction.as_ref());
        #[cfg(feature = "base")]
        let is_eip8130_tx = pending.transaction.as_ref().is_eip8130();
        #[cfg(not(feature = "base"))]
        let is_eip8130_tx = false;
        let is_tempo_tx = pending.transaction.as_ref().is_tempo();
        let check_sender = !is_deposit_tx && !is_eip8130_tx && !is_tempo_tx;
        if check_sender
            && !evm_env.cfg_env.disable_eip3607
            && let Some(code) = &account.code
            && !code.is_empty()
            && !code.is_eip7702()
        {
            return Err(InvalidTransactionError::SenderNoEOA);
        }

        let nonce = tx.nonce();
        if check_sender && nonce < account.nonce {
            debug!(target: "backend", "[{:?}] nonce too low", tx.hash());
            return Err(InvalidTransactionError::NonceTooLow);
        }

        #[cfg(feature = "monad")]
        self.validate_monad_transaction_type(tx)?;

        // EIP-7702 requires at least one authorization.
        if tx.authorization_list().is_some_and(<[_]>::is_empty) {
            return Err(HandlerError::EmptyAuthorizationList.into());
        }

        // EIP-4844 structural validation
        if evm_env.cfg_env.spec >= SpecId::CANCUN && tx.is_eip4844() {
            // Heavy (blob validation) checks
            let blob_tx = match tx.as_ref() {
                FoundryTxEnvelope::Eip4844(tx) => tx.tx(),
                _ => unreachable!(),
            };

            let blob_count = blob_tx.tx().blob_versioned_hashes.len();

            // Ensure there are blob hashes.
            if blob_count == 0 {
                return Err(InvalidTransactionError::NoBlobHashes);
            }

            // Ensure the tx does not exceed the max blobs per transaction.
            // Execution can cap it lower than the blob schedule, for example from Osaka on.
            let max_blobs_per_tx = (self.blob_params().max_blobs_per_tx as usize)
                .min(evm_env.cfg_env.blobs_per_tx_limit());
            if blob_count > max_blobs_per_tx {
                return Err(InvalidTransactionError::TooManyBlobs(blob_count, max_blobs_per_tx));
            }

            // Check for any blob validation errors if not impersonating.
            if !self.skip_blob_validation(Some(*pending.sender()))
                && let Err(err) = blob_tx.validate(EnvKzgSettings::default().get())
            {
                return Err(InvalidTransactionError::BlobTransactionValidationError(err));
            }
        }

        // EIP-3860 initcode size validation, respects --code-size-limit / --disable-code-size-limit
        if evm_env.cfg_env.spec >= SpecId::SHANGHAI && tx.kind().is_create() {
            let max_initcode_size = evm_env
                .cfg_env
                .limit_contract_code_size
                .map(|limit| limit.saturating_mul(2))
                .unwrap_or_else(|| self.max_initcode_size(evm_env));
            if tx.input().len() > max_initcode_size {
                return Err(InvalidTransactionError::MaxInitCodeSizeExceeded);
            }
        }

        // Balance and fee related checks
        if !self.disable_pool_balance_checks {
            // Gas limit validation. Under EIP-2780 a transaction's intrinsic gas starts at a lower
            // base, which execution then checks in full.
            let min_gas = Version::new(evm_env.cfg_env.spec).gas_params.get(GasId::TxBaseStipend);
            if tx.gas_limit() < min_gas {
                debug!(target: "backend", "[{:?}] gas too low", tx.hash());
                return Err(InvalidTransactionError::GasTooLow);
            }

            // Execution rejects a transaction whose gas limit does not cover its intrinsic gas,
            // including its EIP-7702 authorizations, or its EIP-7623 floor, so reject it here
            // instead of dropping it after admission. Under EIP-8037 it also rejects a gas limit
            // above the regular gas cap when the intrinsic or floor gas exceeds that cap. Tempo
            // and Monad, and deposit and EIP-8130 transactions, follow their own gas rules.
            if !self.is_tempo()
                && !self.is_monad()
                && !is_deposit_tx
                && !is_eip8130_tx
                && !is_tempo_tx
            {
                let mut version = Version::new(evm_env.cfg_env.spec);
                version.tx_gas_limit_cap = evm_env.cfg_env.tx_gas_limit_cap();
                let (accounts, storage_keys) =
                    tx.access_list().map(access_list_counts).unwrap_or_default();
                let (intrinsic_gas, floor_gas) = intrinsic_and_floor_gas(
                    &version,
                    *pending.sender(),
                    tx.kind(),
                    tx.input(),
                    accounts,
                    storage_keys,
                    tx.value(),
                );
                let intrinsic_gas = intrinsic_gas
                    + eip7702_authorization_gas(
                        &version,
                        tx.authorization_list().map_or(0, <[_]>::len),
                    );
                validate_intrinsic_gas(tx.gas_limit(), intrinsic_gas, 0)
                    .and_then(|()| validate_floor_gas(tx.gas_limit(), floor_gas))
                    .and_then(|()| {
                        validate_execution_gas_limit_cap(
                            &version,
                            tx.gas_limit(),
                            intrinsic_gas,
                            floor_gas,
                        )
                    })
                    .map_err(|err| {
                        debug!(target: "backend", "[{:?}] {err}", tx.hash());
                        InvalidTransactionError::from(err)
                    })?;
            }

            // Check tx gas limit against block gas limit, if block gas limit is set.
            if !evm_env.cfg_env.disable_block_gas_limit
                && tx.gas_limit() > evm_env.block_env.gas_limit
            {
                debug!(target: "backend", "[{:?}] gas too high", tx.hash());
                return Err(InvalidTransactionError::GasTooHigh(ErrDetail {
                    detail: String::from("tx.gas_limit > env.block.gas_limit"),
                }));
            }

            // Check tx gas limit against tx gas limit cap (Osaka hard fork and later).
            if let Some(cap) = self.enforced_tx_gas_limit_cap(evm_env)
                && tx.gas_limit() > cap
            {
                debug!(target: "backend", "[{:?}] gas too high", tx.hash());
                return Err(InvalidTransactionError::GasTooHigh(ErrDetail {
                    detail: String::from("tx.gas_limit > resolved tx gas limit cap"),
                }));
            }

            // EIP-1559 fee validation (London hard fork and later).
            if evm_env.cfg_env.spec >= SpecId::LONDON {
                if tx.max_fee_per_gas() < evm_env.block_env.basefee.into() && !is_deposit_tx {
                    debug!(target: "backend", "max fee per gas={}, too low, block basefee={}", tx.max_fee_per_gas(), evm_env.block_env.basefee);
                    return Err(InvalidTransactionError::FeeCapTooLow);
                }

                if !evm_env.cfg_env.disable_priority_fee_check
                    && let (Some(max_priority_fee_per_gas), max_fee_per_gas) =
                        (tx.as_ref().max_priority_fee_per_gas(), tx.as_ref().max_fee_per_gas())
                    && max_priority_fee_per_gas > max_fee_per_gas
                {
                    debug!(target: "backend", "max priority fee per gas={}, too high, max fee per gas={}", max_priority_fee_per_gas, max_fee_per_gas);
                    return Err(InvalidTransactionError::TipAboveFeeCap);
                }
            }

            // EIP-4844 blob fee validation
            if evm_env.cfg_env.spec >= SpecId::CANCUN
                && tx.is_eip4844()
                && let Some(max_fee_per_blob_gas) = tx.max_fee_per_blob_gas()
                && let Some(blob_gas_and_price) = &evm_env.block_env.blob_excess_gas_and_price
                && max_fee_per_blob_gas < blob_gas_and_price.blob_gasprice
            {
                debug!(target: "backend", "max fee per blob gas={}, too low, block blob gas price={}", max_fee_per_blob_gas, blob_gas_and_price.blob_gasprice);
                return Err(InvalidTransactionError::BlobFeeCapTooLow(
                    max_fee_per_blob_gas,
                    blob_gas_and_price.blob_gasprice,
                ));
            }

            let value = tx.value();
            match tx.as_ref() {
                #[cfg(any(feature = "base", feature = "optimism"))]
                FoundryTxEnvelope::Deposit(deposit_tx) => {
                    // Deposit transactions
                    // https://specs.optimism.io/protocol/deposits.html#execution
                    // 1. no gas cost check required since already have prepaid gas from L1
                    // 2. increment account balance by deposited amount before checking for
                    //    sufficient funds `tx.value <= existing account value + deposited value`
                    if value > account.balance + U256::from(deposit_tx.mint) {
                        debug!(target: "backend", "[{:?}] insufficient balance={}, required={} account={:?}", tx.hash(), account.balance + U256::from(deposit_tx.mint), value, *pending.sender());
                        return Err(InvalidTransactionError::InsufficientFunds);
                    }
                }
                #[cfg(feature = "base")]
                FoundryTxEnvelope::Eip8130(_) => {
                    // EIP-8130 affordability is checked asynchronously against
                    // the resolved payer, including payer-authentication gas.
                }
                FoundryTxEnvelope::Tempo(_) => {
                    // Tempo AA transactions pay gas with fee tokens, not ETH.
                    // Fee token balance is validated in validate_pool_transaction (async).
                }
                _ if self.is_tempo() => {
                    // Every transaction on Tempo pays gas in a fee token; forked mainnet senders
                    // hold no native balance at all. The fee token balance is validated in
                    // validate_pool_transaction (async).
                }
                #[cfg(feature = "monad")]
                _ if self.validate_monad_transaction_funds(pending, account, evm_env)? => {}
                _ => {
                    let max_cost = (tx.gas_limit() as u128)
                        .saturating_mul(tx.max_fee_per_gas())
                        .saturating_add(
                            tx.blob_gas_used()
                                .map(|g| g as u128)
                                .unwrap_or(0)
                                .mul(tx.max_fee_per_blob_gas().unwrap_or(0)),
                        );
                    // check sufficient funds: `gas * price + value`
                    let req_funds =
                        max_cost.checked_add(value.saturating_to()).ok_or_else(|| {
                            debug!(target: "backend", "[{:?}] cost too high", tx.hash());
                            InvalidTransactionError::InsufficientFunds
                        })?;
                    if account.balance < U256::from(req_funds) {
                        debug!(target: "backend", "[{:?}] insufficient balance={}, required={} account={:?}", tx.hash(), account.balance, req_funds, *pending.sender());
                        return Err(InvalidTransactionError::InsufficientFunds);
                    }
                }
            }
        }
        Ok(())
    }

    fn validate_for(
        &self,
        tx: &PendingTransaction<FoundryTxEnvelope>,
        account: &AccountInfo,
        evm_env: &EvmEnv,
    ) -> Result<(), InvalidTransactionError> {
        self.validate_pool_transaction_for(tx, account, evm_env)?;
        // EIP-8130 counts nonces per channel in the nonce manager, so `tx.nonce()` is not
        // comparable to the account's protocol nonce. Admission already validated the channel.
        #[cfg(feature = "base")]
        if tx.transaction.as_ref().is_eip8130() {
            return Ok(());
        }
        if tx.nonce() > account.nonce {
            return Err(InvalidTransactionError::NonceTooHigh);
        }
        Ok(())
    }
}
