//! Block, transaction, blob, log and receipt queries.

use super::*;

impl<N: Network> Backend<N> {
    /// Returns the block number for the given block id
    pub fn convert_block_number(&self, block: Option<BlockNumber>) -> u64 {
        self.convert_block_number_at(block, self.best_number())
    }

    /// Returns the block number for the given block id, resolving head-relative tags against
    /// `current`.
    ///
    /// Callers that compare against or resolve multiple tags from the head should read it once and
    /// pass the same snapshot, since mining can advance the head between separate reads.
    pub(crate) fn convert_block_number_at(&self, block: Option<BlockNumber>, current: u64) -> u64 {
        // The chain starts at the configured genesis number, so `earliest` and the epoch-based
        // tags never resolve below it.
        let genesis = self.genesis_number();
        match block.unwrap_or(BlockNumber::Latest) {
            BlockNumber::Latest | BlockNumber::Pending => current,
            BlockNumber::Earliest => genesis,
            BlockNumber::Number(num) => num,
            BlockNumber::Safe => current.saturating_sub(self.slots_in_an_epoch).max(genesis),
            BlockNumber::Finalized => {
                current.saturating_sub(self.slots_in_an_epoch * 2).max(genesis)
            }
        }
    }

    /// Returns the canonical hash for the given block number.
    pub(crate) fn block_hash_by_number(&self, number: u64) -> Option<B256> {
        self.blockchain.hash(BlockId::number(number), self.slots_in_an_epoch)
    }

    /// Returns the canonical hash for the given number if that block is stored locally.
    pub(crate) fn mined_block_hash_by_number(&self, number: u64) -> Option<B256> {
        let storage = self.blockchain.storage.read();
        storage.hashes.get(&number).copied().filter(|hash| storage.blocks.contains_key(hash))
    }

    /// Calls `f` with the locally stored block for the given id, without cloning the block.
    ///
    /// `f` runs under the storage read lock, so it must not take another backend lock.
    pub(crate) fn with_block<T>(
        &self,
        id: impl Into<BlockId>,
        f: impl FnOnce(&Block) -> T,
    ) -> Option<T> {
        let storage = self.blockchain.storage.read();
        let hash = match id.into() {
            BlockId::Hash(hash) => hash.block_hash,
            BlockId::Number(number) => storage.hash(number, self.slots_in_an_epoch)?,
        };
        storage.blocks.get(&hash).map(f)
    }

    /// Returns the block and its hash for the given id
    pub(crate) fn get_block_with_hash(&self, id: impl Into<BlockId>) -> Option<(Block, B256)> {
        let hash = self.blockchain.hash(id.into(), self.slots_in_an_epoch)?;
        let block = self.get_block_by_hash(hash)?;
        Some((block, hash))
    }

    pub fn get_block(&self, id: impl Into<BlockId>) -> Option<Block> {
        self.get_block_with_hash(id).map(|(block, _)| block)
    }

    pub fn get_block_by_hash(&self, hash: B256) -> Option<Block> {
        self.blockchain.get_block_by_hash(&hash)
    }

    /// Returns the base fees for the block after a fee history range.
    ///
    /// Mining publishes a new canonical block before advancing the fee manager. Holding the mining
    /// lock makes choosing between an existing child and the current head's pending fees atomic
    /// with that publication sequence.
    pub(crate) async fn fee_history_next_fees(&self, highest: u64) -> Option<(u128, u128)> {
        let _mining_guard = self.mining.lock().await;
        let next_number = highest.checked_add(1)?;
        let blob_params = self.blob_params();
        let next_fees = self.with_block(next_number, |block| {
            (
                block.header.base_fee_per_gas.unwrap_or_default() as u128,
                block.header.blob_fee(blob_params).unwrap_or_default(),
            )
        });
        if next_fees.is_some() {
            next_fees
        } else if highest == self.best_number() {
            Some((self.fees().base_fee() as u128, self.fees().base_fee_per_blob_gas()))
        } else {
            None
        }
    }

    /// Returns the mined transaction for the given hash
    pub(crate) fn mined_transaction(&self, hash: B256) -> Option<MinedTransaction<N>> {
        self.blockchain.storage.read().transactions.get(&hash).cloned()
    }

    /// Overrides the given signature to impersonate the specified address during ecrecover.
    pub async fn impersonate_signature(
        &self,
        signature: Bytes,
        address: Address,
    ) -> Result<(), BlockchainError> {
        self.cheats.add_recover_override(signature, address);
        Ok(())
    }

    /// Returns code by its hash
    pub async fn debug_code_by_hash(
        &self,
        code_hash: B256,
        block_id: Option<BlockId>,
    ) -> Result<Option<Bytes>, BlockchainError> {
        // `EmptyDb`-backed local state answers unknown hashes with empty code.
        if let Ok(code) = self.db.read().await.code_by_hash_ref(code_hash)
            && !code.is_empty()
        {
            return Ok(Some(code.original_bytes()));
        }
        if let Some(fork) = self.get_fork() {
            return Ok(fork.debug_code_by_hash(code_hash, block_id).await?);
        }

        Ok(None)
    }

    /// Returns the value associated with a key from the database
    /// Currently only supports bytecode lookups.
    ///
    /// Based on Reth implementation: <https://github.com/paradigmxyz/reth/blob/66cfa9ed1a8c4bc2424aacf6fb2c1e67a78ee9a2/crates/rpc/rpc/src/debug.rs#L1146-L1178>
    ///
    /// Key should be: 0x63 (1-byte prefix) + 32 bytes (code_hash)
    /// Total key length must be 33 bytes.
    pub async fn debug_db_get(&self, key: String) -> Result<Option<Bytes>, BlockchainError> {
        let key_bytes = if key.starts_with("0x") {
            hex::decode(&key)
                .map_err(|_| BlockchainError::Message("Invalid hex key".to_string()))?
        } else {
            key.into_bytes()
        };

        // Validate key length: must be 33 bytes (1 byte prefix + 32 bytes code hash)
        if key_bytes.len() != 33 {
            return Err(BlockchainError::Message(format!(
                "Invalid key length: expected 33 bytes, got {}",
                key_bytes.len()
            )));
        }

        // Check for bytecode prefix (0x63 = 'c' in ASCII)
        if key_bytes[0] != 0x63 {
            return Err(BlockchainError::Message(
                "Key prefix must be 0x63 for code hash lookups".to_string(),
            ));
        }

        let code_hash = B256::from_slice(&key_bytes[1..33]);
        self.debug_code_by_hash(code_hash, None).await
    }

    fn mined_block_by_hash(&self, hash: B256) -> Option<AnyRpcBlock> {
        let block = self.blockchain.get_block_by_hash(&hash)?;
        Some(self.convert_block_with_hash(block, Some(hash)))
    }

    pub(crate) async fn mined_transactions_by_block_number(
        &self,
        number: BlockNumber,
    ) -> Option<Vec<AnyRpcTransaction>> {
        self.get_block(number).and_then(|block| self.mined_transactions_in_block(&block))
    }

    /// Returns all transactions given a block
    pub(crate) fn mined_transactions_in_block(
        &self,
        block: &Block,
    ) -> Option<Vec<AnyRpcTransaction>> {
        let mut transactions = Vec::with_capacity(block.body.transactions.len());
        let base_fee = block.header.base_fee_per_gas();
        let block_hash = block.header.hash_slow();
        let storage = self.blockchain.storage.read();
        for hash in block.body.transactions.iter().map(|tx| tx.hash()) {
            let info = &storage.transactions.get(&hash)?.info;
            let tx = block.body.transactions.get(info.transaction_index as usize)?.clone();

            let tx = transaction_build_with_block_hash(
                Some(hash),
                tx,
                Some((block, block_hash)),
                Some(info),
                base_fee,
            );
            transactions.push(tx);
        }
        Some(transactions)
    }

    pub fn mined_block_by_number(&self, number: BlockNumber) -> Option<AnyRpcBlock> {
        let (block, hash) = self.get_block_with_hash(number)?;
        let mut block = self.convert_block_with_hash(block, Some(hash));
        block.transactions.convert_to_hashes();
        Some(block)
    }

    pub fn get_full_block(&self, id: impl Into<BlockId>) -> Option<AnyRpcBlock> {
        let (block, hash) = self.get_block_with_hash(id)?;
        let transactions = self.mined_transactions_in_block(&block)?;
        let mut block = self.convert_block_with_hash(block, Some(hash));
        block.inner.transactions = BlockTransactions::Full(transactions);
        Some(block)
    }

    /// Takes a block as it's stored internally and returns the eth api conform block format.
    pub fn convert_block(&self, block: Block) -> AnyRpcBlock {
        self.convert_block_with_hash(block, None)
    }

    /// Takes a block as it's stored internally and returns the eth api conform block format.
    /// If `known_hash` is provided, it will be used instead of computing `hash_slow()`.
    pub fn convert_block_with_hash(&self, block: Block, known_hash: Option<B256>) -> AnyRpcBlock {
        let transactions = block.body.transactions.iter().map(|tx| tx.hash()).collect();
        let block = canonical_block(block);
        let size = U256::from(block.length() as u32);
        let header = block.header;

        let hash = known_hash.unwrap_or_else(|| header.hash_slow());
        let number = header.number();
        let withdrawals_root = header.withdrawals_root();
        // Blocks mined before a Tempo header was stored report the defaults of one, with the lane
        // gas limits of the hardfork.
        let header = match header {
            FoundryHeader::Ethereum(header) => foundry_header(self.fees.tempo_hardfork(), header),
            header => header,
        };
        let mut other = OtherFields::default();
        if let Some(header) = header.as_tempo() {
            insert_tempo_header_fields(&mut other, header);
        }

        let block = AlloyBlock {
            header: AlloyHeader {
                inner: AnyHeader::from(header.into_inner()),
                hash,
                total_difficulty: Some(self.total_difficulty()),
                size: Some(size),
            },
            transactions: alloy_rpc_types::BlockTransactions::Hashes(transactions),
            uncles: vec![],
            withdrawals: withdrawals_root.map(|_| Default::default()),
        };

        let mut block = WithOtherFields { inner: block, other };

        if arbitrum::is_arbitrum_chain(self.protocol_chain_id()) {
            block.other.insert(
                "l1BlockNumber".to_string(),
                serde_json::json!(self.evm_block_number(number)),
            );
        }

        AnyRpcBlock::from(block)
    }

    pub async fn block_by_hash(&self, hash: B256) -> Result<Option<AnyRpcBlock>, BlockchainError> {
        trace!(target: "backend", "get block by hash {:?}", hash);
        if let tx @ Some(_) = self.mined_block_by_hash(hash) {
            return Ok(tx);
        }

        if let Some(fork) = self.get_fork() {
            return Ok(fork.block_by_hash(hash).await?);
        }

        Ok(None)
    }

    pub async fn block_by_hash_full(
        &self,
        hash: B256,
    ) -> Result<Option<AnyRpcBlock>, BlockchainError> {
        trace!(target: "backend", "get block by hash {:?}", hash);
        if let tx @ Some(_) = self.get_full_block(hash) {
            return Ok(tx);
        }

        if let Some(fork) = self.get_fork() {
            return Ok(fork.block_by_hash_full(hash).await?);
        }

        Ok(None)
    }

    pub async fn block_by_number(
        &self,
        number: BlockNumber,
    ) -> Result<Option<AnyRpcBlock>, BlockchainError> {
        trace!(target: "backend", "get block by number {:?}", number);
        if let tx @ Some(_) = self.mined_block_by_number(number) {
            return Ok(tx);
        }

        if let Some(fork) = self.get_fork() {
            let number = self.convert_block_number(Some(number));
            if fork.predates_fork_inclusive(number) {
                return Ok(fork.block_by_number(number).await?);
            }
        }

        Ok(None)
    }

    pub async fn block_by_number_full(
        &self,
        number: BlockNumber,
    ) -> Result<Option<AnyRpcBlock>, BlockchainError> {
        trace!(target: "backend", "get block by number {:?}", number);
        if let tx @ Some(_) = self.get_full_block(number) {
            return Ok(tx);
        }

        if let Some(fork) = self.get_fork() {
            let number = self.convert_block_number(Some(number));
            if fork.predates_fork_inclusive(number) {
                return Ok(fork.block_by_number_full(number).await?);
            }
        }

        Ok(None)
    }

    /// Converts the `BlockNumber` into a numeric value
    ///
    /// # Errors
    ///
    /// returns an error if the requested number is larger than the current height
    pub async fn ensure_block_number<T: Into<BlockId>>(
        &self,
        block_id: Option<T>,
    ) -> Result<u64, BlockchainError> {
        let current = self.best_number();
        let requested = match block_id.map(Into::into).unwrap_or(BlockId::latest()) {
            BlockId::Hash(hash) => {
                let local = self.with_block(hash.block_hash, |block| block.header.number());
                match local {
                    Some(number) => number,
                    None => {
                        self.block_by_hash(hash.block_hash)
                            .await?
                            .ok_or(BlockchainError::BlockNotFound)?
                            .header
                            .number
                    }
                }
            }
            BlockId::Number(num) => self.convert_block_number_at(Some(num), current),
        };

        if requested > current {
            Err(BlockchainError::BlockOutOfRange(current, requested))
        } else {
            Ok(requested)
        }
    }

    /// Returns the number of the block a trace method executes against.
    ///
    /// Unlike [`Self::ensure_block_number`], this reports every block that is not part of this
    /// chain as [`BlockchainError::BlockNotFound`]: a number past the head or below the genesis
    /// number, and a hash of a block that is neither stored locally nor the fork block or an
    /// upstream block below it.
    pub async fn ensure_trace_block_number(
        &self,
        block_id: BlockId,
    ) -> Result<u64, BlockchainError> {
        let number = match self.ensure_block_number(Some(block_id)).await {
            Err(BlockchainError::BlockOutOfRange(_, _)) => {
                return Err(BlockchainError::BlockNotFound);
            }
            result => result?,
        };
        let known = match block_id {
            BlockId::Hash(hash) => {
                self.blockchain.storage.read().blocks.contains_key(&hash.block_hash)
                    || self.get_fork().is_some_and(|fork| {
                        fork.predates_fork(number) || hash.block_hash == fork.block_hash()
                    })
            }
            BlockId::Number(_) => {
                self.mined_block_hash_by_number(number).is_some()
                    || self.get_fork().is_some_and(|fork| fork.predates_fork_inclusive(number))
            }
        };
        if known { Ok(number) } else { Err(BlockchainError::BlockNotFound) }
    }

    /// Returns the timestamp represented by a block request.
    #[cfg(feature = "base")]
    pub async fn block_request_timestamp(
        &self,
        block_request: &BlockRequest<FoundryTxEnvelope>,
    ) -> Result<u64, BlockchainError> {
        match block_request {
            BlockRequest::Pending(_) => Ok(self.time.current_call_timestamp()),
            BlockRequest::Number(number) => self
                .block_by_number(BlockNumber::Number(*number))
                .await?
                .map(|block| block.header.timestamp())
                .ok_or(BlockchainError::BlockNotFound),
        }
    }

    pub async fn transaction_by_block_number_and_index(
        &self,
        number: BlockNumber,
        index: Index,
    ) -> Result<Option<AnyRpcTransaction>, BlockchainError> {
        {
            let storage = self.blockchain.storage.read();
            // The fork point can have a known hash without a local block.
            if let Some(hash) = storage.hash(number, self.slots_in_an_epoch)
                && let Some(block) = storage.blocks.get(&hash)
            {
                return Ok(Self::mined_transaction_at_index(&storage, block, hash, index));
            }
        }

        if let Some(fork) = self.get_fork() {
            let number = self.convert_block_number(Some(number));
            if fork.predates_fork_inclusive(number) {
                return Ok(fork
                    .transaction_by_block_number_and_index(number, index.into())
                    .await?);
            }
        }

        Ok(None)
    }

    pub async fn transaction_by_block_hash_and_index(
        &self,
        hash: B256,
        index: Index,
    ) -> Result<Option<AnyRpcTransaction>, BlockchainError> {
        if let tx @ Some(_) = self.mined_transaction_by_block_hash_and_index(hash, index) {
            return Ok(tx);
        }

        if let Some(fork) = self.get_fork() {
            return Ok(fork.transaction_by_block_hash_and_index(hash, index.into()).await?);
        }

        Ok(None)
    }

    pub fn mined_transaction_by_block_hash_and_index(
        &self,
        block_hash: B256,
        index: Index,
    ) -> Option<AnyRpcTransaction> {
        let storage = self.blockchain.storage.read();
        let block = storage.blocks.get(&block_hash)?;
        Self::mined_transaction_at_index(&storage, block, block_hash, index)
    }

    fn mined_transaction_at_index(
        storage: &BlockchainStorage<N>,
        block: &Block,
        block_hash: B256,
        index: Index,
    ) -> Option<AnyRpcTransaction> {
        let tx = block.body.transactions.get(usize::from(index))?;
        let info = &storage.transactions.get(&tx.hash())?.info;

        Some(transaction_build_with_block_hash(
            Some(info.transaction_hash),
            tx.clone(),
            Some((block, block_hash)),
            Some(info),
            block.header.base_fee_per_gas(),
        ))
    }

    pub async fn transaction_by_hash(
        &self,
        hash: B256,
    ) -> Result<Option<AnyRpcTransaction>, BlockchainError> {
        trace!(target: "backend", "transaction_by_hash={:?}", hash);
        if let tx @ Some(_) = self.mined_transaction_by_hash(hash) {
            return Ok(tx);
        }

        if let Some(fork) = self.get_fork() {
            return fork
                .transaction_by_hash(hash)
                .await
                .map_err(BlockchainError::AlloyForkProvider);
        }

        Ok(None)
    }

    pub fn mined_transaction_by_hash(&self, hash: B256) -> Option<AnyRpcTransaction> {
        let storage = self.blockchain.storage.read();
        let MinedTransaction { info, block_hash, .. } = storage.transactions.get(&hash)?;
        let block = storage.blocks.get(block_hash)?;
        let tx = block.body.transactions.get(info.transaction_index as usize)?.clone();

        Some(transaction_build_with_block_hash(
            Some(info.transaction_hash),
            tx,
            Some((block, *block_hash)),
            Some(info),
            block.header.base_fee_per_gas(),
        ))
    }

    pub fn get_blobs_by_block_id(
        &self,
        id: impl Into<BlockId>,
        versioned_hashes: Vec<B256>,
    ) -> Result<Option<Vec<alloy_consensus::Blob>>> {
        Ok(self.get_block(id).map(|block| {
            block_blobs(&block)
                .filter(|(_, hash)| versioned_hashes.is_empty() || versioned_hashes.contains(hash))
                .map(|(blob, _)| *blob)
                .collect()
        }))
    }

    /// Returns the blobs of the blocks in the given beacon slot, or `None` if no block is in it.
    ///
    /// Slot `n` covers the timestamps in
    /// `[genesis_time + n * seconds_per_slot, genesis_time + (n + 1) * seconds_per_slot)`. Anvil
    /// can mine more than one block in a slot, so this returns the blobs of all of them.
    /// When hashes are supplied, each is returned at most as often as requested.
    pub fn get_blobs_by_slot(
        &self,
        slot: u64,
        seconds_per_slot: u64,
        versioned_hashes: &[B256],
    ) -> Option<Vec<Blob>> {
        let start = slot
            .checked_mul(seconds_per_slot)
            .and_then(|offset| self.genesis_time().checked_add(offset))?;
        let end = start.saturating_add(seconds_per_slot);
        let storage = self.blockchain.storage.read();
        // Check every local canonical block, since `evm_setTime` can move timestamps backwards.
        // State loading can leave gaps in the locally stored block numbers.
        let mut blocks = storage
            .hashes
            .iter()
            .filter(|(number, _)| **number <= storage.best_number)
            .filter_map(|(_, hash)| storage.blocks.get(hash))
            .filter(|block| (start..end).contains(&block.header.timestamp()))
            .collect::<Vec<_>>();
        if blocks.is_empty() {
            return None;
        }
        blocks.sort_unstable_by_key(|block| block.header.number());
        let mut remaining = versioned_hashes.to_vec();
        Some(
            blocks
                .into_iter()
                .flat_map(block_blobs)
                .filter(|(_, hash)| {
                    if versioned_hashes.is_empty() {
                        return true;
                    }
                    // The same blob can appear in multiple blocks in a slot. Return only as many
                    // occurrences as requested, rather than every matching occurrence in the slot.
                    if let Some(index) = remaining.iter().position(|remaining| remaining == hash) {
                        remaining.swap_remove(index);
                        true
                    } else {
                        false
                    }
                })
                .map(|(blob, _)| *blob)
                .collect(),
        )
    }

    #[allow(clippy::large_stack_frames)]
    pub fn get_blob_by_versioned_hash(&self, hash: B256) -> Result<Option<Blob>> {
        let storage = self.blockchain.storage.read();
        for block in storage.blocks.values() {
            for tx in &block.body.transactions {
                let typed_tx = tx.as_ref();
                if let Some(sidecar) = typed_tx.sidecar() {
                    for versioned_hash in sidecar.sidecar.versioned_hashes() {
                        if versioned_hash == hash
                            && let Some(index) =
                                sidecar.sidecar.commitments().iter().position(|commitment| {
                                    kzg_to_versioned_hash(commitment.as_slice()) == *hash
                                })
                            && let Some(blob) = sidecar.sidecar.blobs().get(index)
                        {
                            return Ok(Some(*blob));
                        }
                    }
                }
            }
        }
        Ok(None)
    }
}

impl<N: Network> Backend<N>
where
    N::ReceiptEnvelope: TxReceipt<Log = alloy_primitives::Log>,
{
    /// Appends all `Log`s mined by the node that were emitted in the `block` and match the
    /// `Filter`.
    pub(super) fn mined_logs_for_block(
        storage: &BlockchainStorage<N>,
        filter: &Filter,
        block: &Block,
        block_hash: B256,
        all_logs: &mut Vec<Log>,
    ) {
        let transactions = block
            .body
            .transactions
            .iter()
            .filter_map(|tx| storage.transactions.get(&tx.hash()))
            .map(|tx| (&tx.info, &tx.receipt));
        Self::append_block_logs(filter, block, block_hash, transactions, all_logs);
    }

    /// Appends all `Log`s of the `block` that match the `Filter`, given the transaction infos and
    /// receipts of the block in order.
    fn append_block_logs<'a>(
        filter: &Filter,
        block: &Block,
        block_hash: B256,
        transactions: impl Iterator<Item = (&'a TransactionInfo, &'a N::ReceiptEnvelope)>,
        all_logs: &mut Vec<Log>,
    ) {
        if !filter.matches_bloom(block.header.logs_bloom) {
            return;
        }

        let mut block_log_index = 0u32;
        for (info, receipt) in transactions {
            for log in receipt.logs() {
                if filter.matches(log) {
                    all_logs.push(Log {
                        inner: log.clone(),
                        block_hash: Some(block_hash),
                        block_number: Some(block.header.number()),
                        block_timestamp: Some(block.header.timestamp()),
                        transaction_hash: Some(info.transaction_hash),
                        transaction_index: Some(info.transaction_index),
                        log_index: Some(block_log_index as u64),
                        removed: false,
                    });
                }
                block_log_index += 1;
            }
        }
    }

    /// Returns all logs of the blocks with a number greater than `block_number`, marked as
    /// removed.
    ///
    /// This captures the logs of blocks that are about to be unwound before their transactions
    /// and receipts are cleared from storage, so they can be re-delivered to log subscriptions
    /// and filters with `removed: true`.
    pub(super) fn removed_logs_since(&self, block_number: u64) -> Vec<Log> {
        let storage = self.blockchain.storage.read();
        let mut all_logs = Vec::new();

        for num in (block_number + 1)..=storage.best_number {
            if let Some(hash) = storage.hashes.get(&num)
                && let Some(block) = storage.blocks.get(hash)
            {
                let mut block_log_index = 0u64;
                for tx in &block.body.transactions {
                    if let Some(tx) = storage.transactions.get(&tx.hash()) {
                        for log in tx.receipt.logs() {
                            all_logs.push(Log {
                                inner: log.clone(),
                                block_hash: Some(*hash),
                                block_number: Some(num),
                                block_timestamp: Some(block.header.timestamp()),
                                transaction_hash: Some(tx.info.transaction_hash),
                                transaction_index: Some(tx.info.transaction_index),
                                log_index: Some(block_log_index),
                                removed: true,
                            });
                            block_log_index += 1;
                        }
                    }
                }
            }
        }

        all_logs
    }

    /// Returns the logs of the block that match the filter
    async fn logs_for_block(
        &self,
        filter: Filter,
        hash: B256,
    ) -> Result<Vec<Log>, BlockchainError> {
        {
            let storage = self.blockchain.storage.read();
            if let Some(block) = storage.blocks.get(&hash) {
                let mut logs = Vec::new();
                Self::mined_logs_for_block(&storage, &filter, block, hash, &mut logs);
                return Ok(logs);
            }
        }

        if let Some(fork) = self.get_fork() {
            return Ok(fork.logs(&filter).await?);
        }

        Err(BlockchainError::UnknownBlock)
    }

    /// Returns the logs that match the filter in the given range of blocks
    async fn logs_for_range(
        &self,
        filter: &Filter,
        mut from: u64,
        to: u64,
    ) -> Result<Vec<Log>, BlockchainError> {
        let mut all_logs = Vec::new();

        // get the range that predates the fork if any
        if let Some(fork) = self.get_fork() {
            let to_on_fork = if fork.predates_fork(to) {
                to
            } else {
                // adjust the ranges
                fork.block_number()
            };

            if fork.predates_fork_inclusive(from) {
                // this data is only available on the forked client
                let filter = filter.clone().from_block(from).to_block(to_on_fork);
                all_logs = fork.logs(&filter).await?;

                // update the range
                from = fork.block_number() + 1;
            }
        }

        let storage = self.blockchain.storage.read();
        for number in from..=to {
            if let Some(&hash) = storage.hashes.get(&number)
                && let Some(block) = storage.blocks.get(&hash)
            {
                Self::mined_logs_for_block(&storage, filter, block, hash, &mut all_logs);
            }
        }

        Ok(all_logs)
    }

    /// Returns the logs according to the filter
    pub async fn logs(&self, filter: Filter) -> Result<Vec<Log>, BlockchainError> {
        self.logs_at(filter, self.best_number()).await
    }

    /// Returns the logs according to the filter, resolving its block range against the head
    /// `best`.
    ///
    /// Blocks mined on top of `best` are not part of the result. Local blocks are read by height
    /// when the query runs, so the result follows a reorg, rollback or `evm_revert` that replaces
    /// blocks up to `best` after it was read.
    pub(crate) async fn logs_at(
        &self,
        filter: Filter,
        best: u64,
    ) -> Result<Vec<Log>, BlockchainError> {
        trace!(target: "backend", "get logs [{:?}]", filter);
        if let Some(hash) = filter.get_block_hash() {
            self.logs_for_block(filter, hash).await
        } else {
            self.logs_until(&filter, best).await
        }
    }

    /// Returns the mined logs that match the range filter, with `best` as the head of the chain.
    async fn logs_until(&self, filter: &Filter, best: u64) -> Result<Vec<Log>, BlockchainError> {
        let to_block = self
            .convert_block_number_at(filter.block_option.get_to_block().copied(), best)
            .min(best);
        let from_block =
            self.convert_block_number_at(filter.block_option.get_from_block().copied(), best);
        if from_block > best {
            return Err(BlockchainError::BlockOutOfRange(best, from_block));
        }
        if from_block > to_block {
            return Err(BlockchainError::RpcError(RpcError::invalid_params(
                "invalid block range params",
            )));
        }

        self.logs_for_range(filter, from_block, to_block).await
    }

    /// Returns all receipts of the block
    pub fn mined_receipts(&self, hash: B256) -> Option<Vec<N::ReceiptEnvelope>> {
        let storage = self.blockchain.storage.read();
        let block = storage.blocks.get(&hash)?;
        block
            .body
            .transactions
            .iter()
            .map(|transaction| {
                storage.transactions.get(&transaction.hash()).map(|tx| tx.receipt.clone())
            })
            .collect()
    }

    /// Calls `f` with the block with the given hash and its receipts, without cloning them.
    ///
    /// `f` runs under the storage read lock, so it must not take another backend lock.
    pub(crate) fn with_block_and_receipts<T>(
        &self,
        hash: B256,
        f: impl FnOnce(&Block, &[&N::ReceiptEnvelope]) -> T,
    ) -> Option<T> {
        let storage = self.blockchain.storage.read();
        let block = storage.blocks.get(&hash)?;
        let receipts = block
            .body
            .transactions
            .iter()
            .map(|transaction| storage.transactions.get(&transaction.hash()).map(|tx| &tx.receipt))
            .collect::<Option<Vec<_>>>()?;
        Some(f(block, &receipts))
    }

    /// Returns the EIP-7928 block access list stored for a locally mined block hash.
    pub fn block_access_list_by_hash(&self, hash: B256) -> Option<BlockAccessList> {
        self.blockchain.storage.read().block_access_lists.get(&hash).cloned()
    }

    /// Returns the EIP-7928 block access list stored for a locally mined block number.
    pub fn block_access_list_by_number(&self, number: u64) -> Option<BlockAccessList> {
        let storage = self.blockchain.storage.read();
        storage.hashes.get(&number).and_then(|hash| storage.block_access_lists.get(hash)).cloned()
    }
}

impl<N: Network> Backend<N>
where
    N: Network<TxEnvelope = FoundryTxEnvelope, ReceiptEnvelope = FoundryReceiptEnvelope>,
{
    pub async fn transaction_receipt(
        &self,
        hash: B256,
    ) -> Result<Option<FoundryTxReceipt>, BlockchainError> {
        if let Some(receipt) = self.mined_transaction_receipt(hash) {
            return Ok(Some(receipt.inner));
        }

        if let Some(fork) = self.get_fork() {
            let receipt = fork.transaction_receipt(hash).await?;
            let number = self.convert_block_number(
                receipt.clone().and_then(|r| r.block_number()).map(BlockNumber::from),
            );

            if fork.predates_fork_inclusive(number) {
                return Ok(receipt);
            }
        }

        Ok(None)
    }

    /// Returns all transaction receipts of the block
    pub fn mined_block_receipts(&self, id: impl Into<BlockId>) -> Option<Vec<FoundryTxReceipt>> {
        let storage = self.blockchain.storage.read();
        let hash = match id.into() {
            BlockId::Hash(hash) => hash.block_hash,
            BlockId::Number(number) => storage.hash(number, self.slots_in_an_epoch)?,
        };
        let block = storage.blocks.get(&hash)?;

        if block.body.transactions.iter().enumerate().any(|(index, transaction)| {
            storage.transactions.get(&transaction.hash()).is_none_or(|transaction| {
                transaction.block_hash != hash
                    || transaction.info.transaction_index as usize != index
            })
        }) {
            let hashes = block.body.transactions.iter().map(|tx| tx.hash()).collect::<Vec<_>>();
            drop(storage);
            return hashes
                .into_iter()
                .map(|hash| self.mined_transaction_receipt(hash).map(|receipt| receipt.inner))
                .collect();
        }

        let mut receipts = Vec::with_capacity(block.body.transactions.len());
        let mut next_log_index = 0;

        for block_transaction in &block.body.transactions {
            let transaction = storage.transactions.get(&block_transaction.hash())?;
            let log_count = transaction.receipt.logs().len();
            let receipt = self.build_mined_transaction_receipt(
                &transaction.info,
                transaction.receipt.clone(),
                transaction.block_hash,
                block,
                next_log_index,
            );
            receipts.push(receipt.inner);
            next_log_index += log_count;
        }

        Some(receipts)
    }

    /// Returns the transaction receipt for the given hash
    pub(crate) fn mined_transaction_receipt(
        &self,
        hash: B256,
    ) -> Option<MinedTransactionReceipt<FoundryNetwork>> {
        let storage = self.blockchain.storage.read();
        let transaction = storage.transactions.get(&hash)?;

        let index = transaction.info.transaction_index as usize;
        let block = storage.blocks.get(&transaction.block_hash)?;
        let mut next_log_index = 0;
        for block_transaction in &block.body.transactions[..index] {
            next_log_index +=
                storage.transactions.get(&block_transaction.hash())?.receipt.logs().len();
        }

        Some(self.build_mined_transaction_receipt(
            &transaction.info,
            transaction.receipt.clone(),
            transaction.block_hash,
            block,
            next_log_index,
        ))
    }

    fn build_mined_transaction_receipt(
        &self,
        info: &TransactionInfo,
        tx_receipt: FoundryReceiptEnvelope,
        block_hash: B256,
        block: &Block,
        next_log_index: usize,
    ) -> MinedTransactionReceipt<FoundryNetwork> {
        let transaction = &block.body.transactions[info.transaction_index as usize];

        // Cancun specific
        let blob_gas_used = transaction.blob_gas_used();
        let blob_gas_price = blob_gas_used.and_then(|_| block.header.blob_fee(self.blob_params()));

        let effective_gas_price = transaction.effective_gas_price(block.header.base_fee_per_gas());

        // The RPC reports one status per phase, derived from the receipt's committed phase count.
        #[cfg(feature = "base")]
        let eip8130_phase_statuses = match (&tx_receipt, transaction.as_ref()) {
            (FoundryReceiptEnvelope::Eip8130(receipt), FoundryTxEnvelope::Eip8130(tx)) => {
                receipt.receipt.phase_statuses(tx.tx().calls.len()).unwrap_or_default()
            }
            _ => Vec::new(),
        };
        let tx_receipt = tx_receipt.convert_logs_rpc(
            BlockNumHash::new(block.header.number(), block_hash),
            block.header.timestamp(),
            info.transaction_hash,
            info.transaction_index,
            next_log_index,
        );

        let receipt = TransactionReceipt {
            inner: tx_receipt,
            transaction_hash: info.transaction_hash,
            transaction_index: Some(info.transaction_index),
            block_number: Some(block.header.number()),
            gas_used: info.gas_used,
            contract_address: info.contract_address,
            effective_gas_price,
            block_hash: Some(block_hash),
            from: info.from,
            to: info.to,
            blob_gas_price,
            blob_gas_used,
        };

        let mut inner = FoundryTxReceipt::new(receipt);
        if let FoundryTxEnvelope::Celo(tx) = transaction.as_ref() {
            inner
                .0
                .other
                .insert("feeCurrency".into(), serde_json::to_value(tx.tx().fee_currency).unwrap());
        }
        if let Some(l1_fee) = info.l1_fee {
            inner.0.other.insert("l1Fee".into(), serde_json::to_value(l1_fee).unwrap());
        }
        if self.is_tempo() {
            let fee_payer = match transaction.as_ref() {
                FoundryTxEnvelope::Tempo(tx) => match tx.tx().recover_fee_payer(info.from) {
                    Ok(fee_payer) => fee_payer,
                    Err(error) => {
                        warn!(
                            target: "backend",
                            %error,
                            tx_hash = ?info.transaction_hash,
                            "failed to recover Tempo fee payer for mined receipt"
                        );
                        info.from
                    }
                },
                _ => info.from,
            };
            inner = inner.with_fee_payer(fee_payer);

            // Match Tempo's receipt conversion: the final log of every non-free
            // transaction is the fee token transfer to TIPFeeManager.
            if inner.effective_gas_price() > 0
                && inner.gas_used() > 0
                && let Some(fee_token) = inner.0.inner.logs().last().map(|log| log.address())
            {
                inner = inner.with_fee_token(fee_token);
            }
        }
        #[cfg(feature = "base")]
        if self.is_base()
            && let FoundryTxEnvelope::Eip8130(tx) = transaction.as_ref()
        {
            let fields = TxBaseReceiptFields {
                payer: Some(tx.tx().payer.unwrap_or(info.from)),
                phase_statuses: eip8130_phase_statuses,
                metadata: (!tx.tx().metadata.is_empty()).then(|| tx.tx().metadata.clone()),
            };
            inner
                .0
                .other
                .extend(OtherFields::try_from(fields).expect("EIP-8130 receipt fields serialize"));
        }
        MinedTransactionReceipt { inner, out: info.out.clone() }
    }

    /// Executes the pending block and returns its transaction receipts.
    pub async fn pending_block_receipts(
        &self,
        pool_transactions: Vec<Arc<PoolTransaction<FoundryTxEnvelope>>>,
    ) -> Result<Vec<FoundryTxReceipt>, BlockchainError> {
        let BlockInfo { block, transactions, receipts } =
            self.pending_block(pool_transactions).await?;
        let block_hash = block.header.hash_slow();
        let mut pending_receipts = Vec::with_capacity(receipts.len());
        let mut next_log_index = 0;

        for (info, receipt) in transactions.iter().zip(receipts) {
            let log_count = receipt.logs().len();
            let receipt = self.build_mined_transaction_receipt(
                info,
                receipt,
                block_hash,
                &block,
                next_log_index,
            );
            pending_receipts.push(receipt.inner);
            next_log_index += log_count;
        }

        Ok(pending_receipts)
    }

    /// Returns the logs according to a range filter that ends at the pending block.
    ///
    /// The mined part of the range ends at the parent of the pending block. A range that also
    /// starts at `pending` only covers the pending block.
    pub async fn logs_with_pending_block(
        &self,
        filter: Filter,
        pool_transactions: Vec<Arc<PoolTransaction<FoundryTxEnvelope>>>,
    ) -> Result<Vec<Log>, BlockchainError> {
        let BlockInfo { block, transactions, receipts } =
            self.pending_block(pool_transactions).await?;
        let mut logs = if filter.is_pending_block_filter() {
            Vec::new()
        } else {
            self.logs_until(&filter, block.header.number() - 1).await?
        };
        let block_hash = block.header.hash_slow();
        let transactions = transactions.iter().zip(&receipts);
        Self::append_block_logs(&filter, &block, block_hash, transactions, &mut logs);
        Ok(logs)
    }

    /// Returns the blocks receipts for the given number
    pub async fn block_receipts(
        &self,
        number: BlockId,
    ) -> Result<Option<Vec<FoundryTxReceipt>>, BlockchainError> {
        if let Some(receipts) = self.mined_block_receipts(number) {
            return Ok(Some(receipts));
        }

        if let Some(fork) = self.get_fork() {
            let Ok(block_number) = self.ensure_block_number(Some(number)).await else {
                return Ok(None);
            };

            if fork.predates_fork_inclusive(block_number) {
                let receipts = fork.block_receipts(number, block_number).await?;

                return Ok(receipts);
            }
        }

        Ok(None)
    }
}
