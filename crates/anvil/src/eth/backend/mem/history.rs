//! Historical database access, account queries and proofs.

use super::*;

impl<N: Network> Backend<N> {
    pub fn get_code_with_state(
        &self,
        state: &dyn DatabaseRef,
        address: Address,
    ) -> Result<Bytes, BlockchainError> {
        trace!(target: "backend", "get code for {:?}", address);
        let account = state.basic_ref(address)?.unwrap_or_default();
        if account.code_hash == KECCAK256_EMPTY {
            // if the code hash is `KECCAK_EMPTY`, we check no further
            return Ok(Default::default());
        }
        let code = if let Some(code) = account.code {
            code
        } else {
            state.code_by_hash_ref(account.code_hash)?
        };
        Ok(code.original_bytes())
    }

    pub fn get_balance_with_state<D>(
        &self,
        state: D,
        address: Address,
    ) -> Result<U256, BlockchainError>
    where
        D: DatabaseRef,
    {
        trace!(target: "backend", "get balance for {:?}", address);
        Ok(state.basic_ref(address)?.unwrap_or_default().balance)
    }

    /// Calls `f` with the state after the block with the given hash, or with `None` if it is not
    /// retained.
    ///
    /// The state history stays locked until `f` returns. The lock is shared unless the state has to
    /// be loaded from disk first, so requests for past blocks run concurrently.
    pub(super) fn with_block_state<T>(
        &self,
        hash: &B256,
        f: impl FnOnce(Option<&StateDb>) -> T,
    ) -> T {
        let states = self.states.read();
        let state = states.get_loaded_state(hash);
        if state.is_some() || !states.contains(hash) {
            return f(state);
        }
        drop(states);

        let mut states = self.states.write();
        match states.get_on_disk_state(hash) {
            Some(state) => f(Some(state)),
            // The state cannot be read from disk, or it was replaced or removed since the first
            // lookup.
            None => f(states.get_loaded_state(hash)),
        }
    }
}

impl<N: Network> Backend<N>
where
    Self: TransactionValidator<FoundryTxEnvelope>,
    N: Network<TxEnvelope = FoundryTxEnvelope, ReceiptEnvelope = FoundryReceiptEnvelope>,
{
    /// Helper function to execute a closure with the database at a specific block
    pub async fn with_database_at<F, T>(
        &self,
        block_request: Option<BlockRequest<FoundryTxEnvelope>>,
        f: F,
    ) -> Result<T, BlockchainError>
    where
        F: FnOnce(Box<dyn MaybeFullDatabase + '_>, BlockEnv) -> T,
    {
        let block_number = match block_request {
            Some(BlockRequest::Pending(pool_transactions)) => {
                let result = self
                    .with_pending_execution(
                        pool_transactions,
                        BlockExecutionKind::Complete,
                        |state, header, _, _| {
                            f(Box::new(state), self.block_env_from_header(&header))
                        },
                    )
                    .await?;
                return Ok(result);
            }
            Some(BlockRequest::Number(number)) => Some(number),
            None => None,
        };
        let (block_number, current_number) = self.mined_block_number(block_number)?;
        self.with_mined_database_at(block_number, current_number, f).await
    }

    /// Resolves a mined block request to its number, returned with the current best number.
    ///
    /// Rejects requests for future blocks that don't exist yet.
    fn mined_block_number(&self, number: Option<u64>) -> Result<(u64, u64), BlockchainError> {
        let block_number = self.convert_block_number(number.map(BlockNumber::Number));
        let current_number = self.best_number();
        if block_number > current_number {
            return Err(BlockchainError::BlockOutOfRange(current_number, block_number));
        }
        Ok((block_number, current_number))
    }

    async fn with_mined_database_at<T>(
        &self,
        block_number: u64,
        current_number: u64,
        f: impl FnOnce(Box<dyn MaybeFullDatabase + '_>, BlockEnv) -> T,
    ) -> Result<T, BlockchainError> {
        // The head can advance while waiting for the database lock. Serve the live state only if
        // the requested block is still the head or no state history is kept. Otherwise hold the
        // lock so the requested block's state cannot be pruned before it is read below.
        let _head_guard = if block_number == current_number {
            let db = self.db.read().await;
            if self.best_number() == block_number
                || !self.prune_state_history_config.is_state_history_supported()
            {
                let block = self.evm_env.read().block_env.clone();
                return Ok(f(Box::new(&**db), block));
            }
            Some(db)
        } else {
            None
        };

        if let Some((block_hash, block_env)) = self.block_hash_and_env(block_number).await? {
            return self.with_block_state(&block_hash, |state| {
                let Some(state) = state else {
                    warn!(target: "backend", "Not historic state found for block={}", block_number);
                    return Err(BlockchainError::StateUnavailable(block_number));
                };
                Ok(f(Box::new(state), block_env))
            });
        }

        Err(BlockchainError::BlockOutOfRange(self.best_number(), block_number))
    }

    /// Returns the hash and the block environment of the block with the given number.
    ///
    /// Reads the header of a locally stored block directly. Only a block that is not stored
    /// locally goes through the RPC block lookup.
    async fn block_hash_and_env(
        &self,
        number: u64,
    ) -> Result<Option<(B256, BlockEnv)>, BlockchainError> {
        let local = {
            let storage = self.blockchain.storage.read();
            storage
                .hashes
                .get(&number)
                .and_then(|hash| Some((*hash, storage.blocks.get(hash)?.header.clone())))
        };
        if let Some((hash, header)) = local {
            return Ok(Some((hash, self.block_env_from_header(&header))));
        }

        Ok(self
            .block_by_number(BlockNumber::Number(number))
            .await?
            .map(|block| (block.header.hash, self.block_env_from_header(&block.header))))
    }

    /// Executes a closure with both state and network context at a specific block.
    pub(crate) async fn with_database_at_and_context<F, T>(
        &self,
        block_request: Option<BlockRequest<FoundryTxEnvelope>>,
        f: F,
    ) -> Result<T, BlockchainError>
    where
        F: FnOnce(
            Box<dyn MaybeFullDatabase + '_>,
            BlockEnv,
            Option<MonadReplayContext>,
        ) -> Result<T, BlockchainError>,
    {
        self.with_database_at_and_pending_header(block_request, |state, block, context, _| {
            f(state, block, context)
        })
        .await
    }

    /// Provides the pending header alongside the state and network context, so callers
    /// can read the block's gas usage without replaying the pool.
    /// The closure receives `Some(&header)` for pending state and `None` for mined blocks.
    pub(super) async fn with_database_at_and_pending_header<F, T>(
        &self,
        block_request: Option<BlockRequest<FoundryTxEnvelope>>,
        f: F,
    ) -> Result<T, BlockchainError>
    where
        F: FnOnce(
            Box<dyn MaybeFullDatabase + '_>,
            BlockEnv,
            Option<MonadReplayContext>,
            Option<&Header>,
        ) -> Result<T, BlockchainError>,
    {
        let block_number = match block_request {
            Some(BlockRequest::Pending(pool_transactions)) => {
                // A transaction executed on the pending block runs before its post-block
                // transitions, such as the request queue drains.
                return self
                    .with_pending_execution(
                        pool_transactions,
                        BlockExecutionKind::TransactionPrefix,
                        |state, header, pool, _| {
                            let context = self.active_monad_context_before_mined_transaction(
                                header.parent_hash,
                                &pool.txs,
                                &pool.tx_info,
                                pool.txs.len(),
                            )?;
                            let block = self.block_env_from_header(&header);
                            f(Box::new(state), block, context, Some(&header))
                        },
                    )
                    .await?;
            }
            Some(BlockRequest::Number(number)) => Some(number),
            None => None,
        };
        let (block_number, current_number) = self.mined_block_number(block_number)?;

        #[cfg(feature = "monad")]
        let context = if self.is_monad() {
            Some(self.monad_context_for_child_of_block_number(block_number).await?)
        } else {
            None
        };
        #[cfg(not(feature = "monad"))]
        let context = None;

        self.with_mined_database_at(block_number, current_number, |db, block| {
            f(db, block, context, None)
        })
        .await?
    }

    /// Executes a closure with the state and network context of a block after its first
    /// `transaction_index` transactions, or after the whole block for `None` and for an index
    /// that covers all of its transactions.
    ///
    /// A transaction prefix is replayed on the parent state and runs in the block's environment,
    /// before the block's post-execution transitions. It needs a mined block stored locally. With
    /// any index, the closure also receives the environment and hardfork the block executed with.
    pub(super) async fn with_database_at_transaction_and_context<F, T>(
        &self,
        block_request: Option<BlockRequest<FoundryTxEnvelope>>,
        transaction_index: Option<usize>,
        f: F,
    ) -> Result<T, BlockchainError>
    where
        F: FnOnce(
            &dyn DatabaseRef,
            BlockEnv,
            Option<MonadReplayContext>,
            Option<(EvmEnv, FoundryHardfork)>,
        ) -> Result<T, BlockchainError>,
    {
        let Some(index) = transaction_index else {
            return self
                .with_database_at_and_context(block_request, |state, block_env, context| {
                    f(&*state, block_env, context, None)
                })
                .await;
        };
        let number = match block_request {
            Some(BlockRequest::Pending(_)) => {
                return Err(BlockchainError::RpcError(RpcError::invalid_params(
                    "transactionIndex is not supported for the pending block".to_string(),
                )));
            }
            Some(BlockRequest::Number(number)) => number,
            None => self.best_number(),
        };
        let block = self.get_block(number).ok_or(BlockchainError::BlockNotFound)?;
        let mined = self.mined_block_transactions(&block)?;
        if index >= block.body.transactions.len() {
            let (evm_env, hardfork) = self.tx_replay_evm_env(&block, &mined);
            return self
                .with_database_at_and_context(
                    Some(BlockRequest::Number(number)),
                    |state, _, context| {
                        f(&*state, evm_env.block_env.clone(), context, Some((evm_env, hardfork)))
                    },
                )
                .await;
        }

        let context = self.active_monad_context_before_mined_transaction(
            block.header.parent_hash,
            &block.body.transactions,
            mined.iter().map(|tx| &tx.info),
            index,
        )?;
        self.with_parent_state(&block, |parent_state| {
            let (cache_db, evm_env, hardfork) =
                self.replay_mined_transaction_prefix(&block, &mined, parent_state, index)?;
            f(&cache_db, evm_env.block_env.clone(), context, Some((evm_env, hardfork)))
        })
    }

    pub async fn storage_at(
        &self,
        address: Address,
        index: U256,
        block_request: Option<BlockRequest<FoundryTxEnvelope>>,
    ) -> Result<B256, BlockchainError> {
        self.with_database_at(block_request, |db, _| {
            trace!(target: "backend", "get storage for {:?} at {:?}", address, index);
            let val = db.storage_ref(address, index)?;
            Ok(val.into())
        })
        .await?
    }

    pub async fn tempo_nonce(
        &self,
        caller: Address,
        nonce_key: U256,
        block_request: Option<BlockRequest<FoundryTxEnvelope>>,
    ) -> Result<u64, BlockchainError> {
        self.with_database_at(block_request, |state, _| tempo_nonce(&state, caller, nonce_key))
            .await?
    }

    /// Returns storage values for multiple accounts and slots in a single call.
    pub async fn storage_values(
        &self,
        requests: HashMap<Address, Vec<B256>>,
        block_request: Option<BlockRequest<FoundryTxEnvelope>>,
    ) -> Result<HashMap<Address, Vec<B256>>, BlockchainError> {
        self.with_database_at(block_request, |db, _| {
            trace!(target: "backend", "get storage values for {} addresses", requests.len());
            let mut result: HashMap<Address, Vec<B256>> = HashMap::default();
            for (address, slots) in &requests {
                let mut values = Vec::with_capacity(slots.len());
                for slot in slots {
                    let val = db.storage_ref(*address, (*slot).into())?;
                    values.push(val.into());
                }
                result.insert(*address, values);
            }
            Ok(result)
        })
        .await?
    }

    /// Returns the code of the address
    ///
    /// If the code is not present and fork mode is enabled then this will try to fetch it from the
    /// forked client
    pub async fn get_code(
        &self,
        address: Address,
        block_request: Option<BlockRequest<FoundryTxEnvelope>>,
    ) -> Result<Bytes, BlockchainError> {
        self.with_database_at(block_request, |db, _| self.get_code_with_state(&db, address)).await?
    }

    /// Returns the balance of the address
    ///
    /// If the requested number predates the fork then this will fetch it from the endpoint
    pub async fn get_balance(
        &self,
        address: Address,
        block_request: Option<BlockRequest<FoundryTxEnvelope>>,
    ) -> Result<U256, BlockchainError> {
        self.with_database_at(block_request, |db, _| self.get_balance_with_state(db, address))
            .await?
    }

    pub async fn get_account_at_block(
        &self,
        address: Address,
        block_request: Option<BlockRequest<FoundryTxEnvelope>>,
    ) -> Result<TrieAccount, BlockchainError> {
        let account = self
            .with_account_at(address, block_request, |_, account| {
                trie_account(&account.info, storage_root(&account.storage))
            })
            .await?;
        match account {
            AccountAt::Local(account)
            | AccountAt::Fork(_, Some(account))
            | AccountAt::ForkStorage(account) => Ok(account),
            AccountAt::Fork(fork, None) => {
                Ok(fork.get_account(address, fork.state_block_id()).await?)
            }
        }
    }

    /// Reads `address` from the state at `block_request` with `f`, which also gets the state, or
    /// tells where to read it.
    ///
    /// The states of a fork only hold the accounts read or changed since the fork, with the slots
    /// read or written locally. An account that is not there is unchanged since the fork. For one
    /// that is, the fork tells whether its storage is unchanged, and so whether the fork's storage
    /// root still holds.
    pub(super) async fn with_account_at<T>(
        &self,
        address: Address,
        block_request: Option<BlockRequest<FoundryTxEnvelope>>,
        f: impl FnOnce(&dyn MaybeFullDatabase, &DbAccount) -> T,
    ) -> Result<AccountAt<T>, BlockchainError> {
        // The pending state only shows the accounts the pending block changed.
        let pending = matches!(block_request, Some(BlockRequest::Pending(_)));
        let (value, partial, fork) = self
            .with_database_at(block_request, |db, _| {
                // `anvil_reset` replaces the fork together with the state.
                let fork = self.get_fork();
                if let Some(account) = db.maybe_full_account(address) {
                    return (Some(f(&*db, &account)), None, fork);
                }
                match db.maybe_as_full_db().and_then(|accounts| accounts.get(&address)) {
                    Some(account) if !pending => {
                        (None, Some((f(&*db, account), account.clone())), fork)
                    }
                    _ => (None, None, fork),
                }
            })
            .await?;
        let Some(fork) = fork else {
            let value = value.or(partial.map(|(value, _)| value));
            return value.map(AccountAt::Local).ok_or(BlockchainError::DataUnavailable);
        };
        let Some((value, account)) = partial else {
            return match value {
                Some(value) => Ok(AccountAt::Local(value)),
                None if pending => Err(BlockchainError::DataUnavailable),
                None => Ok(AccountAt::Fork(fork, None)),
            };
        };
        // Any slot written locally is in the account, so its storage is unchanged since the fork if
        // its slots still have their values there.
        let remote = match fork
            .get_account_with_storage(address, &account.storage, fork.state_block_id())
            .await
        {
            Ok(Some(remote)) => remote,
            Ok(None) => return Err(BlockchainError::DataUnavailable),
            Err(err) => {
                debug!(target: "backend", ?err, "fork account unavailable");
                return Err(BlockchainError::DataUnavailable);
            }
        };
        if remote.storage_root == EMPTY_ROOT_HASH {
            return Ok(AccountAt::Local(value));
        }
        let account = trie_account(&account.info, remote.storage_root);
        Ok(if account == remote {
            AccountAt::Fork(fork, Some(remote))
        } else {
            AccountAt::ForkStorage(account)
        })
    }

    pub async fn get_account_info_at_block(
        &self,
        address: Address,
        block_request: Option<BlockRequest<FoundryTxEnvelope>>,
    ) -> Result<RpcAccountInfo, BlockchainError> {
        self.with_database_at(block_request, |db, _| {
            let account = db.basic_ref(address)?.unwrap_or_default();
            let code = self.get_code_with_state(&db, address)?;
            Ok(rpc_account_info(&account, code))
        })
        .await?
    }

    /// Returns the nonce of the address
    ///
    /// If the requested number predates the fork then this will fetch it from the endpoint
    pub async fn get_nonce(
        &self,
        address: Address,
        block_request: BlockRequest<FoundryTxEnvelope>,
    ) -> Result<u64, BlockchainError> {
        if let BlockRequest::Pending(pool_transactions) = &block_request {
            let pool_nonce = get_pool_transactions_nonce(pool_transactions, address);
            // The caller must read the pool before this reads the state: mining commits the state
            // before it prunes the pool, so a mined transaction is seen in at least one of them. If
            // it is in both, it can have raised the nonce by more than one, e.g. with an EIP-7702
            // authorization by its sender.
            let nonce = self.current_nonce(address).await?;
            return Ok(nonce.max(pool_nonce.unwrap_or_default()));
        }

        self.with_database_at(Some(block_request), |db, _| {
            trace!(target: "backend", "get nonce for {:?}", address);
            Ok(db.basic_ref(address)?.unwrap_or_default().nonce)
        })
        .await?
    }

    /// Prove an account's existence or nonexistence in the state trie.
    ///
    /// Returns a merkle proof of the account's trie node, `account_key` == keccak(address)
    ///
    /// On a fork, an account unchanged since the fork is proven by the fork at the fork block.
    pub async fn prove_account_at(
        &self,
        address: Address,
        keys: Vec<B256>,
        block_request: Option<BlockRequest<FoundryTxEnvelope>>,
    ) -> Result<AccountProof, BlockchainError> {
        let block_number = block_request.as_ref().map(|r| r.block_number());
        let pending = matches!(block_request, Some(BlockRequest::Pending(_)));
        if !pending {
            let height = self.convert_block_number(block_number);
            if let Some(proof) = self.prove_tempo_account_at(address, &keys, height).await? {
                return Ok(proof);
            }
        }

        let proof = self
            .with_account_at(address, block_request, |block_db, _| {
                trace!(target: "backend", "get proof for {:?} at {:?}", address, block_number);
                if let Some(proof) = block_db.maybe_account_proof(address, &keys) {
                    return Ok(proof);
                }
                let db = full_accounts(block_db, pending)?;
                Ok(prove_account(&db, address, &keys))
            })
            .await?;
        match proof {
            AccountAt::Local(proof) => proof,
            AccountAt::Fork(fork, _) => {
                Ok(fork.get_proof(address, keys, Some(fork.state_block_id())).await?)
            }
            // Neither the account nor its storage can be proven locally.
            AccountAt::ForkStorage(_) => Err(BlockchainError::DataUnavailable),
        }
    }
}
