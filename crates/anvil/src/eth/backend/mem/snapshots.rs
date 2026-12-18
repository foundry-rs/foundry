//! State snapshots, rollback and state dumps.

use super::*;

impl<N: Network> Backend<N> {
    /// Creates a new `evm_snapshot` at the current height.
    ///
    /// Returns the id of the snapshot created.
    pub async fn create_state_snapshot(&self) -> U256 {
        let mut db = self.db.write().await;
        let num = self.best_number();
        let hash = self.best_hash();
        let id = db.snapshot_state();
        let proof_state = self.tempo_proof_states().and_then(|states| {
            // Explicit snapshots keep the sealed head independently of bounded proof history.
            // Live execution may already contain unmined development edits.
            let states = states.upgradable_read();
            if let Some(state) = states.get_state(&hash) {
                return state.maybe_shared_full_db();
            }
            let mut states = RwLockUpgradableReadGuard::upgrade(states);
            states.get_on_disk_state(&hash).and_then(|state| state.maybe_shared_full_db())
        });
        if let Some(tempo) = &mut self.blockchain.storage.write().tempo {
            tempo.snapshot(id, proof_state);
        }
        trace!(target: "backend", "creating snapshot {} at {}", id, num);
        self.active_state_snapshots.lock().insert(
            id,
            StateSnapshot {
                block_number: num,
                block_hash: hash,
                fees: self.fees.snapshot(),
                time: self.time.snapshot(),
                next_block: self.cheats.next_block_overrides(),
                replayed_block: self.fork_replayed_blocks.lock().get(&hash).copied(),
                gas_limit: self.evm_env.read().block_env.gas_limit,
            },
        );
        id
    }

    pub fn list_state_snapshots(&self) -> BTreeMap<U256, (u64, B256)> {
        self.active_state_snapshots
            .lock()
            .iter()
            .map(|(&id, snapshot)| (id, (snapshot.block_number, snapshot.block_hash)))
            .collect()
    }

    /// Reverts the state to the state snapshot identified by the given `id`.
    pub async fn revert_state_snapshot(&self, id: U256) -> Result<bool, BlockchainError>
    where
        N::ReceiptEnvelope: TxReceipt<Log = alloy_primitives::Log>,
    {
        let Some((num, hash, fees, time, next_block, replayed_block, gas_limit)) =
            self.active_state_snapshots.lock().get(&id).map(|snapshot| {
                (
                    snapshot.block_number,
                    snapshot.block_hash,
                    snapshot.fees,
                    snapshot.time,
                    snapshot.next_block,
                    snapshot.replayed_block,
                    snapshot.gas_limit,
                )
            })
        else {
            return Ok(false);
        };
        let block = self.block_by_hash(hash).await?.ok_or(BlockchainError::BlockNotFound)?;
        if let Some(replayed_block) = replayed_block {
            self.fork_replayed_blocks.lock().insert(hash, replayed_block);
        }
        let removed_logs = self.removed_logs_since(num);
        let mut db = self.db.write().await;
        let tempo_anchor = {
            let storage = self.blockchain.storage.read();
            storage
                .tempo
                .as_ref()
                .map(|tempo| {
                    if let Some(block) = storage.blocks.get(&hash) {
                        return tempo.prepare_anchor(&block.header);
                    }
                    let header = serde_json::to_value(&block)
                        .and_then(serde_json::from_value::<FoundryHeader>)
                        .map_err(|error| BlockchainError::Internal(error.to_string()))?;
                    tempo.prepare_anchor(&header)
                })
                .transpose()?
        };
        if !db.revert_state(id, RevertStateSnapshotAction::RevertRemove) {
            return Ok(false);
        }
        {
            let mut snapshots = self.active_state_snapshots.lock();
            snapshots.remove(&id);
            snapshots.retain(|snapshot_id, _| *snapshot_id < id);
        }
        // Revert the storage that's newer than the snapshot.
        let (removed_blocks, proof_state) = {
            let mut storage = self.blockchain.storage.write();
            let proof_state = storage.tempo.as_mut().and_then(|tempo| {
                tempo
                    .restore(id, tempo_anchor.expect("Tempo snapshot anchor was prepared"))
                    .map(|state| (Arc::clone(&tempo.proof_states), state))
            });
            let removed_blocks = storage.unwind_to(num, hash);
            // Queue the removed logs before readers can observe the unwound blocks as missing.
            if !removed_logs.is_empty() {
                self.notify_on_removed_logs(removed_logs);
            }
            (removed_blocks, proof_state)
        };
        if let Some((states, accounts)) = proof_state {
            let mut states = states.write();
            states.remove_block_states(&[hash]);
            states.insert(hash, StateDb::new(SealedAccounts(accounts)));
        }
        let removed_hashes: Vec<_> = removed_blocks.iter().map(|b| b.header.hash_slow()).collect();
        self.states.write().remove_block_states(&removed_hashes);
        if let Some(states) = self.tempo_proof_states() {
            states.write().remove_block_states(&removed_hashes);
        }

        self.time.restore(time);
        self.cheats.restore_next_block_overrides(&next_block);

        {
            let mut env = self.evm_env.write();
            env.block_env = BlockEnv {
                number: self.evm_block_number(num),
                timestamp: U256::from(block.header.timestamp()),
                difficulty: block.header.difficulty(),
                // ensures prevrandao is set
                prevrandao: Some(block.header.mix_hash().unwrap_or_default()),
                gas_limit,
                // Keep previous `beneficiary` and `basefee` value
                beneficiary: env.block_env.beneficiary,
                basefee: env.block_env.basefee,
                ..Default::default()
            };
        }
        self.fees.restore(fees);
        Ok(true)
    }
}

impl<N: Network> Backend<N>
where
    N: Network<TxEnvelope = FoundryTxEnvelope, ReceiptEnvelope = FoundryReceiptEnvelope>,
{
    /// Rollback the chain to a common height.
    ///
    /// The state of the chain is rewound using `rewind` to the common block, including the db,
    /// storage, env, and next-block fees. Pending next-block overrides, including a base fee set
    /// with `anvil_setNextBlockBaseFeePerGas`, are discarded.
    pub async fn rollback(
        &self,
        common_block: Block,
        mining_guard: &tokio::sync::MutexGuard<'_, ()>,
    ) -> Result<(), BlockchainError> {
        self.rollback_and_publish(common_block, mining_guard, || {}).await
    }

    /// Rolls back to `common_block` and runs `publish` before releasing the database write lock,
    /// so readers see the rewound state and the published state together.
    pub(crate) async fn rollback_and_publish(
        &self,
        common_block: Block,
        _mining_guard: &tokio::sync::MutexGuard<'_, ()>,
        publish: impl FnOnce(),
    ) -> Result<(), BlockchainError> {
        let hash = common_block.header.hash_slow();

        // Get the database at the common block
        let (common_state, replace_accounts) = {
            let return_state_or_throw_err =
                |db: Option<&StateDb>| -> Result<AddressMap<DbAccount>, BlockchainError> {
                    let state_db = db.ok_or(BlockchainError::DataUnavailable)?;
                    let db_full =
                        state_db.maybe_as_full_db().ok_or(BlockchainError::DataUnavailable)?;
                    Ok(db_full.clone())
                };

            let read_guard = self.states.upgradable_read();
            if let Some(db) = read_guard.get_state(&hash) {
                (return_state_or_throw_err(Some(db))?, true)
            } else {
                let mut write_guard = RwLockUpgradableReadGuard::upgrade(read_guard);
                let state = write_guard.get_on_disk_state(&hash);
                // Structurally shared states stay whole in the secondary tier.
                let replace_accounts = state.is_some_and(|state| state.is_persistent());
                (return_state_or_throw_err(state)?, replace_accounts)
            }
        };

        // Acquire the only awaited mutation lock before publishing any part of the rewind.
        let replayed_gas_limit = self
            .fork_replayed_blocks
            .lock()
            .get(&common_block.header.hash_slow())
            .map(|block| block.local_gas_limit);
        let (rollback_gas_limit, rollback_base_fee) = if self
            .get_fork()
            .is_some_and(|fork| fork.block_number() == common_block.header.number())
        {
            let node_config = self.node_config.read().await;
            (
                replayed_gas_limit.unwrap_or_else(|| {
                    self.get_block(common_block.header.number().saturating_add(1))
                        .filter(|child| {
                            !self
                                .fork_replayed_blocks
                                .lock()
                                .contains_key(&child.header.hash_slow())
                        })
                        .map(|child| child.header.gas_limit())
                        .unwrap_or_else(|| node_config.gas_limit())
                }),
                node_config.base_fee.unwrap_or_default(),
            )
        } else {
            (
                replayed_gas_limit.unwrap_or_else(|| common_block.header.gas_limit()),
                common_block.header.base_fee_per_gas().unwrap_or_default(),
            )
        };
        let mut db = self.db.write().await;
        // Read the next-block fees while the retained block's child is still canonical.
        let (next_base_fee, next_blob_fees) = self.next_block_fees_after(&common_block.header);
        {
            // Collect the logs of the blocks that are about to be removed from the canonical
            // chain, while their transactions and receipts are still in storage
            let removed_logs = self.removed_logs_since(common_block.header.number());

            // Unwind the storage back to the common ancestor first
            let removed_blocks = {
                let mut storage = self.blockchain.storage.write();
                if let Some(tempo) = &mut storage.tempo {
                    tempo.unwind(&common_block)?;
                }
                #[cfg(test)]
                if let Some(hook) = self.rollback_unwind_hook.lock().as_ref() {
                    hook();
                }
                let removed_blocks = storage.unwind_to(common_block.header.number(), hash);
                // Notify all log subscriptions and filters about the removed logs, so they
                // receive them again marked as removed, before any new chain notifications are
                // emitted and before readers can observe the unwound blocks as missing.
                if !removed_logs.is_empty() {
                    self.notify_on_removed_logs(removed_logs);
                }
                removed_blocks
            };

            // Clean up in-memory and on-disk states for removed blocks
            let removed_hashes: Vec<_> =
                removed_blocks.iter().map(|b| b.header.hash_slow()).collect();
            self.states.write().remove_block_states(&removed_hashes);
            if let Some(states) = self.tempo_proof_states() {
                states.write().remove_block_states(&removed_hashes);
            }

            // Set environment back to common block
            let mut env = self.evm_env.write();
            env.block_env.number = self.evm_block_number(common_block.header.number());
            env.block_env.timestamp = U256::from(common_block.header.timestamp());
            env.block_env.gas_limit = rollback_gas_limit;
            env.block_env.difficulty = common_block.header.difficulty();
            env.block_env.prevrandao = common_block.header.mix_hash();
            env.block_env.basefee = rollback_base_fee;
            // Keep the blob environment set whenever Cancun is active, even for fork blocks whose
            // headers omit blob fields, because the EVM requires it.
            env.block_env.blob_excess_gas_and_price = self.fees.is_eip4844().then(|| {
                BlobExcessGasAndPrice::new(
                    common_block.header.excess_blob_gas().unwrap_or_default(),
                    self.fees.blob_params().update_fraction as u64,
                )
            });
            self.fees.set_next_block_fees(next_base_fee, next_blob_fees);

            self.time.reset(env.block_env.timestamp.saturating_to());
            // drop any pending next-block overrides so they do not leak into a block
            self.cheats.clear_next_block_overrides();
        }

        // Only collect the last 256 block hashes since that's all BLOCKHASH can access.
        let block_hashes: Vec<_> = {
            let storage = self.blockchain.storage.read();
            let min_block = common_block.header.number().saturating_sub(BLOCK_HASH_HISTORY);
            storage
                .hashes
                .iter()
                .filter(|(num, _)| **num >= min_block)
                .map(|(&num, &hash)| (U256::from(num), hash))
                .collect()
        };

        db.clear();

        if replace_accounts && let Some(accounts) = db.maybe_as_full_db_mut() {
            *accounts = common_state;
        } else {
            // Insert account info before storage to prevent fork-mode RPC fetches after clear.
            for (address, acc) in common_state {
                db.insert_account(address, acc.info);
                for (key, value) in acc.storage {
                    db.set_storage_at(address, key.into(), value.into())?;
                }
            }
        }

        // Replace the cached block hashes with those from blockchain storage (now unwound, contains
        // only valid blocks). Inserting them one by one is not enough: the fork database keeps its
        // cached hashes across `clear`, so its pre-rollback head would evict the restored ones.
        db.set_block_hashes(block_hashes);
        publish();

        Ok(())
    }
}

impl<N: Network<ReceiptEnvelope = FoundryReceiptEnvelope>> Backend<N> {
    /// Get the current state.
    pub async fn serialized_state(
        &self,
        preserve_historical_states: bool,
    ) -> Result<SerializableState, BlockchainError> {
        // Keep account state and head metadata coherent across mining and state replacement.
        let _mining_guard = self.mining.lock().await;
        let at = self.evm_env.read().block_env.clone();
        #[cfg(feature = "monad")]
        let mut monad_block_participants = BTreeMap::new();
        #[cfg(feature = "monad")]
        let mut monad_block_replay_profiles = BTreeMap::new();
        let (best_number, blocks, transactions) = {
            let storage = self.blockchain.storage.read();
            #[cfg(feature = "monad")]
            if self.is_monad() {
                monad_block_participants = storage
                    .monad_block_participants
                    .iter()
                    .filter(|(hash, _)| storage.blocks.contains_key(*hash))
                    .map(|(hash, participants)| (*hash, participants.iter().copied().collect()))
                    .collect();
                monad_block_replay_profiles = storage
                    .monad_block_replay_profiles
                    .iter()
                    .filter(|(hash, _)| storage.blocks.contains_key(*hash))
                    .map(|(hash, profile)| (*hash, *profile))
                    .collect();
            }
            (storage.best_number, storage.serialized_blocks(), storage.serialized_transactions())
        };
        let historical_states =
            preserve_historical_states.then(|| self.states.write().serialized_states());

        let state = self
            .db
            .read()
            .await
            .dump_state(at, best_number, blocks, transactions, historical_states)?
            .ok_or_else(|| {
                BlockchainError::RpcError(RpcError::invalid_params(
                    "Dumping state not supported with the current configuration",
                ))
            })?;
        #[cfg(feature = "monad")]
        let state = {
            let mut state = state;
            state.monad_block_participants = monad_block_participants;
            state.monad_block_replay_profiles = monad_block_replay_profiles;
            state
        };
        let mut state = state;
        state.fork_replayed_blocks = self.fork_replayed_blocks.lock().clone();
        Ok(state)
    }

    /// Write all chain data to serialized bytes buffer
    pub async fn dump_state(
        &self,
        preserve_historical_states: bool,
    ) -> Result<Bytes, BlockchainError> {
        let state = self.serialized_state(preserve_historical_states).await?;
        let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
        encoder
            .write_all(&serde_json::to_vec(&state).unwrap_or_default())
            .map_err(|_| BlockchainError::DataUnavailable)?;
        Ok(encoder.finish().unwrap_or_default().into())
    }

    /// Apply [SerializableState] data to the backend storage.
    pub async fn load_state(&self, mut state: SerializableState) -> Result<bool, BlockchainError> {
        let _mining_guard = self.mining.lock().await;
        let gas_limit_override = self.node_config.read().await.gas_limit_override();
        let mut block_env = state.block.take();
        let replayed_blocks = std::mem::take(&mut state.fork_replayed_blocks);
        let mut fork_block_boundary = None;
        let mut selected_head = None;
        let mut selected_header = None;
        let mut checkpoint = None;
        let fork_head = self.get_fork().map(|f| (f.block_number(), f.block_hash(), f.timestamp()));
        if let Some(block) = &mut block_env {
            if self.is_tempo() && self.is_fork() && block.beneficiary.is_zero() {
                block.beneficiary = TIP_FEE_MANAGER_ADDRESS;
            }
            // Set the current best block number.
            // Defaults to block number for compatibility with existing state files.
            let best_number = state.best_block_number.unwrap_or(block.number.saturating_to());
            let (selected_best_number, selected_best_hash) = if let Some((number, hash, _)) =
                fork_head
            {
                trace!(target: "backend", state_block_number=?best_number, fork_block_number=?number);
                // If the state.block_number is greater than the fork block number, set best number
                // to the state block number.
                // Ref: https://github.com/foundry-rs/foundry/issues/9539
                if best_number > number {
                    (best_number, None)
                } else {
                    // If loading state file on a fork, set best number to the fork block number.
                    // Ref: https://github.com/foundry-rs/foundry/pull/9215#issue-2618681838
                    fork_block_boundary = Some(number);
                    (number, Some(hash))
                }
            } else {
                (best_number, None)
            };

            let best_hash = if let Some(hash) = selected_best_hash {
                selected_header = state
                    .blocks
                    .iter()
                    .rev()
                    .find(|block| block.header.hash_slow() == hash)
                    .map(|block| block.header.clone());
                hash
            } else if state.blocks.is_empty() {
                let spec_id = self.spec_id();
                let is_cancun = spec_id >= SpecId::CANCUN;
                let parent_hash = selected_best_number
                    .checked_sub(1)
                    .and_then(|number| self.blockchain.storage.read().hashes.get(&number).copied())
                    .unwrap_or_default();
                let header = Header {
                    parent_hash,
                    beneficiary: block.beneficiary,
                    difficulty: block.difficulty,
                    number: selected_best_number,
                    gas_limit: block.gas_limit,
                    timestamp: block.timestamp.saturating_to(),
                    mix_hash: block.prevrandao.unwrap_or_default(),
                    base_fee_per_gas: (spec_id >= SpecId::LONDON).then_some(block.basefee),
                    parent_beacon_block_root: is_cancun.then_some(Default::default()),
                    blob_gas_used: is_cancun.then_some(0),
                    excess_blob_gas: if is_cancun { block.blob_excess_gas() } else { None },
                    withdrawals_root: (spec_id >= SpecId::SHANGHAI).then_some(EMPTY_WITHDRAWALS),
                    requests_hash: (spec_id >= SpecId::PRAGUE).then_some(EMPTY_REQUESTS_HASH),
                    ..Default::default()
                };
                let header = foundry_header(self.fees.tempo_hardfork(), header);
                let best_hash = header.hash_slow();
                selected_header = Some(header.clone());
                checkpoint = Some(create_block(
                    header,
                    Vec::<MaybeImpersonatedTransaction<FoundryTxEnvelope>>::new(),
                ));
                warn!(
                    target: "backend",
                    block_number = selected_best_number,
                    "state dump has no block history; created a synthetic checkpoint block"
                );
                best_hash
            } else if let Some(header) = state
                .blocks
                .iter()
                .rev()
                .find(|block| block.header.number() == selected_best_number)
                .map(|block| block.header.clone())
            {
                let best_hash = header.hash_slow();
                selected_header = Some(header);
                best_hash
            } else {
                return Err(BlockchainError::RpcError(RpcError::internal_error_with(format!(
                    "Best hash not found for best number {selected_best_number}",
                ))));
            };

            selected_head = Some((selected_best_number, best_hash));
        }

        // Stage the complete chain update first. Besides keeping blocks and transactions atomic for
        // concurrent readers, this ensures validation failures cannot leave a partially loaded
        // chain behind.
        let blocks = std::mem::take(&mut state.blocks);
        let transactions = std::mem::take(&mut state.transactions);
        let mut storage = self.blockchain.storage.read().clone();
        storage.load_blocks(blocks, fork_block_boundary);
        if !self.is_celo()
            && storage.blocks.values().any(|block| {
                block
                    .body
                    .transactions
                    .iter()
                    .any(|tx| matches!(tx.as_ref(), FoundryTxEnvelope::Celo(_)))
            })
        {
            self.ensure_cip64_active()?;
        }
        storage.load_transactions(transactions, fork_block_boundary);
        if let Some(checkpoint) = checkpoint {
            storage.insert_block(checkpoint);
        }
        if let Some((number, hash)) = selected_head {
            storage.hashes.insert(number, hash);
            storage.best_number = number;
            storage.best_hash = hash;
            storage.hashes.retain(|block_number, _| *block_number <= number);
        }

        #[cfg(feature = "monad")]
        if self.is_monad() {
            for (hash, profile) in &state.monad_block_replay_profiles {
                if storage.blocks.contains_key(hash) {
                    storage.monad_block_replay_profiles.insert(*hash, *profile);
                }
            }
            for (hash, participants) in &state.monad_block_participants {
                if storage.blocks.contains_key(hash) {
                    storage
                        .monad_block_participants
                        .insert(*hash, participants.iter().copied().collect());
                }
            }
            self.rebuild_monad_block_participant_cache(&mut storage)?;
            // Reject state that cannot supply the ancestor metadata required by the next block
            // before changing the live chain, EVM environment, or database.
            self.monad_context_for_child_of_in_storage(&storage, storage.best_hash)?;
        }

        // Re-anchor block time to the canonical head selected above so the next blocks continue
        // its timeline: the saved one when the loaded head stays canonical, the fork's when the
        // state file is at or below the fork block. Resolve the timestamp from staged storage so a
        // later validation or database failure cannot modify the live clock.
        let canonical_timestamp = match fork_head {
            Some((_, fork_hash, fork_timestamp)) if storage.best_hash == fork_hash => {
                Some(fork_timestamp)
            }
            _ => storage.blocks.get(&storage.best_hash).map(|block| block.header.timestamp),
        };

        if let Some(block) = block_env.as_mut() {
            // Keep NUMBER aligned with the canonical local head chosen above. Arbitrum state dumps
            // can intentionally keep BlockEnv.number distinct from the best L2 block number.
            if !arbitrum::is_arbitrum_chain(self.protocol_chain_id())
                && let Some((number, _)) = selected_head
            {
                block.number = U256::from(number);
            }
        }

        let next_fees = selected_header.as_ref().map(|header| {
            let parent_fees = self.fees.get_parent_header_fees(header);
            let blob_params = self.fees.blob_params();
            let next_block_excess_blob_gas = self.networks.next_block_blob_excess_gas(
                blob_params,
                header.excess_blob_gas().unwrap_or_default(),
                header.blob_gas_used().unwrap_or_default(),
                header.base_fee_per_gas().unwrap_or_default(),
            );
            let blob_excess_gas_and_price = BlobExcessGasAndPrice::new(
                next_block_excess_blob_gas,
                blob_params.update_fraction as u64,
            );
            (parent_fees, blob_excess_gas_and_price)
        });

        // A fork root may live only in the provider cache. Resolve it before taking the commit
        // lock; all other imported heads are already present in staged storage.
        let tempo_header = if storage.tempo.is_some() {
            if let Some(block) = storage.blocks.get(&storage.best_hash) {
                Some(block.header.clone())
            } else if let Some(fork) = self.get_fork()
                && storage.best_hash == fork.block_hash()
            {
                fork.root_header().await?
            } else {
                None
            }
        } else {
            None
        };
        let historical_states = state.historical_states.take();
        let mut db = self.db.write().await;
        let tempo_anchor =
            {
                // Keep the live controller when loading identical canonical history, including any
                // rotations or snapshots created since staging. Validate changed history before DB
                // load.
                let live_storage = self.blockchain.storage.read();
                if let Some(tempo) = &live_storage.tempo
                    && (storage.best_number != live_storage.best_number
                        || storage.best_hash != live_storage.best_hash
                        || storage.genesis_number != live_storage.genesis_number
                        || storage.genesis_hash != live_storage.genesis_hash
                        || storage.hashes != live_storage.hashes)
                {
                    Some(tempo.prepare_anchor(
                        tempo_header.as_ref().ok_or(BlockchainError::BlockNotFound)?,
                    )?)
                } else {
                    None
                }
            };
        let db_snapshot = db.snapshot_state();
        let load_result = (|| -> Result<(), BlockchainError> {
            if !db.load_state(state)? {
                return Err(RpcError::invalid_params(
                    "Loading state not supported with the current configuration",
                )
                .into());
            }
            // A pre-Denim dump has no BaseTime deployment, but Denim blocks still send its
            // deposit.
            #[cfg(feature = "base")]
            if self.is_base() && self.base_upgrade() >= BaseUpgrade::Denim {
                base::ensure_base_time_predeploy(&mut **db, false)?;
            }
            Ok(())
        })();
        if let Err(err) = load_result {
            db.revert_state(db_snapshot, RevertStateSnapshotAction::RevertRemove);
            return Err(err);
        }
        db.delete_state_snapshot(db_snapshot);

        // Backfill the EVM-level block hash cache from the freshly loaded blocks so that the
        // BLOCKHASH opcode stays consistent after loading state. Reuses the hashes already
        // computed by `load_blocks` above. Only collect the last 256 blocks since that's all
        // BLOCKHASH can access.
        let block_hashes = {
            let min_block = storage.best_number.saturating_sub(BLOCK_HASH_HISTORY);
            storage
                .hashes
                .iter()
                .filter(|(num, _)| (min_block..=storage.best_number).contains(*num))
                .map(|(&num, &hash)| (U256::from(num), hash))
                .collect()
        };

        {
            let mut live_storage = self.blockchain.storage.write();
            // Keep the live consensus, including snapshots or rotations created since staging.
            storage.tempo = live_storage.tempo.take();
            if let Some(anchor) = tempo_anchor
                && let Some(tempo) = &mut storage.tempo
            {
                tempo.reanchor(anchor);
            }
            *live_storage = storage;
        }
        if let Some(timestamp) = canonical_timestamp {
            self.time.reset(timestamp);
        }
        if let Some(mut block_env) = block_env {
            // The node's `--gas-limit` or `--disable-block-gas-limit` replaces the saved limit.
            if let Some(gas_limit) = gas_limit_override {
                block_env.gas_limit = gas_limit;
            }
            self.evm_env.write().block_env = block_env;
        }
        if let Some((parent_fees, blob_excess_gas_and_price)) = next_fees {
            #[cfg(feature = "optimism")]
            if self.is_optimism() {
                self.fees.set_optimism_base_fee_rules(&parent_fees.extra_data);
            }
            self.fees.set_base_fee(parent_fees.base_fee);
            self.fees.set_blob_excess_gas_and_price(blob_excess_gas_and_price);
        }

        db.set_block_hashes(block_hashes);

        if let Some(historical_states) = historical_states {
            let mut states = self.states.write();
            for (hash, state_snapshot) in historical_states {
                states.insert(hash, db.historical_state(state_snapshot));
            }
        }

        // A dump without the marker keeps the current one; the hash check ignores stale markers.
        self.fork_replayed_blocks.lock().extend(replayed_blocks);
        Ok(true)
    }

    /// Deserialize and add all chain data to the backend storage
    pub async fn load_state_bytes(&self, buf: Bytes) -> Result<bool, BlockchainError> {
        let orig_buf = &buf.0[..];
        let mut decoder = GzDecoder::new(orig_buf);
        let mut decoded_data = Vec::new();

        let state: SerializableState = serde_json::from_slice(if decoder.header().is_some() {
            decoder
                .read_to_end(decoded_data.as_mut())
                .map_err(|_| BlockchainError::FailedToDecodeStateDump)?;
            &decoded_data
        } else {
            &buf.0
        })
        .map_err(|_| BlockchainError::FailedToDecodeStateDump)?;

        self.load_state(state).await
    }
}
