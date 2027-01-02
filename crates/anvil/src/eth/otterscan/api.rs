use crate::eth::{
    EthApi,
    error::{BlockchainError, Result},
    macros::rpc_info,
};
use alloy_consensus::{BlockHeader, Transaction as TransactionTrait};
use alloy_network::{
    AnyHeader, AnyRpcBlock, AnyRpcHeader, AnyRpcTransaction, AnyTxEnvelope, BlockResponse,
    ReceiptResponse, TransactionResponse,
};
use alloy_primitives::{Address, B256, Bytes, U256};
use alloy_rpc_types::{
    Block, BlockId, BlockNumberOrTag as BlockNumber, BlockTransactions,
    trace::{
        geth::{CallConfig, GethDebugTracingOptions},
        otterscan::{
            BlockDetails, ContractCreator, InternalOperation, OperationType, OtsBlock,
            OtsBlockTransactions, OtsReceipt, OtsSlimBlock, OtsTransactionReceipt, TraceEntry,
            TransactionsWithReceipts,
        },
        parity::{Action, CallType, CreateAction, CreateOutput, CreationMethod, TraceOutput},
    },
};
use evm2_inspectors::tracing::types::{CallKind, CallTraceNode};
use foundry_primitives::FoundryNetwork;
use futures::future::join_all;
use itertools::Itertools;

impl EthApi<FoundryNetwork> {
    /// Otterscan currently requires this endpoint, even though it's not part of the `ots_*`.
    /// Ref: <https://github.com/otterscan/otterscan/blob/071d8c55202badf01804f6f8d53ef9311d4a9e47/src/useProvider.ts#L71>
    ///
    /// As a faster alternative to `eth_getBlockByNumber` (by excluding uncle block
    /// information), which is not relevant in the context of an anvil node
    pub async fn erigon_get_header_by_number(
        &self,
        number: BlockNumber,
    ) -> Result<Option<AnyRpcBlock>> {
        rpc_info!("erigon_getHeaderByNumber");

        self.backend.block_by_number(number).await
    }

    /// As per the latest Otterscan source code, at least version 8 is needed.
    /// Ref: <https://github.com/otterscan/otterscan/blob/071d8c55202badf01804f6f8d53ef9311d4a9e47/src/params.ts#L1C2-L1C2>
    pub async fn ots_get_api_level(&self) -> Result<u64> {
        rpc_info!("ots_getApiLevel");

        // as required by current otterscan's source code
        Ok(8)
    }

    /// Trace internal ETH transfers, contracts creation (CREATE/CREATE2) and self-destructs for a
    /// certain transaction.
    pub async fn ots_get_internal_operations(&self, hash: B256) -> Result<Vec<InternalOperation>> {
        rpc_info!("ots_getInternalOperations");

        self.backend
            .trace_mined_transaction(hash, |_, traces| ots_internal_operations(traces))?
            .ok_or(BlockchainError::DataUnavailable)
    }

    /// Check if an ETH address contains code at a certain block number.
    pub async fn ots_has_code(&self, address: Address, block_number: BlockNumber) -> Result<bool> {
        rpc_info!("ots_hasCode");
        let block_id = Some(BlockId::Number(block_number));
        Ok(!self.get_code(address, block_id).await?.is_empty())
    }

    /// Trace a transaction and generate a trace call tree.
    /// Converts the list of traces for a transaction into the expected Otterscan format.
    ///
    /// Follows format specified in the [`ots_traceTransaction`](https://docs.otterscan.io/api-docs/ots-api#ots_tracetransaction) spec.
    pub async fn ots_trace_transaction(&self, hash: B256) -> Result<Vec<TraceEntry>> {
        rpc_info!("ots_traceTransaction");
        if let Some(entries) =
            self.backend.trace_mined_transaction(hash, |_, traces| ots_trace_entries(traces))?
        {
            return Ok(entries);
        }

        // Transactions before the fork only have the fork's parity traces.
        let traces = self
            .backend
            .trace_transaction(hash)
            .await?
            .unwrap_or_default()
            .into_iter()
            .filter_map(|trace| {
                let trace = trace.trace;
                let depth = trace.trace_address.len() as u32;
                let output = trace.result.as_ref().map(|out| out.output().clone());
                let entry = match trace.action {
                    Action::Call(call) => TraceEntry {
                        r#type: call.call_type.to_string(),
                        depth,
                        from: call.from,
                        to: call.to,
                        value: (!matches!(
                            call.call_type,
                            CallType::StaticCall | CallType::DelegateCall
                        ))
                        .then_some(call.value),
                        input: call.input,
                        output: output.unwrap_or_default(),
                    },
                    Action::Create(create) => TraceEntry {
                        r#type: if create.creation_method == CreationMethod::Create2 {
                            "CREATE2"
                        } else {
                            "CREATE"
                        }
                        .to_string(),
                        depth,
                        from: create.from,
                        // Parity results of failed creates carry no address.
                        to: trace
                            .result
                            .as_ref()
                            .and_then(TraceOutput::created_contract)
                            .unwrap_or_default(),
                        value: Some(create.value),
                        input: create.init,
                        output: output.unwrap_or_default(),
                    },
                    Action::Selfdestruct(selfdestruct) => TraceEntry {
                        r#type: "SELFDESTRUCT".to_string(),
                        depth,
                        from: selfdestruct.address,
                        to: selfdestruct.refund_address,
                        value: Some(selfdestruct.balance),
                        input: Bytes::new(),
                        output: Bytes::new(),
                    },
                    Action::Reward(_) => return None,
                };
                Some(entry)
            })
            .collect();
        Ok(traces)
    }

    /// Given a transaction hash, returns its raw revert reason.
    pub async fn ots_get_transaction_error(&self, hash: B256) -> Result<Bytes> {
        rpc_info!("ots_getTransactionError");

        if let Some(receipt) = self.backend.mined_transaction_receipt(hash)
            && !receipt.inner.as_ref().status()
        {
            return Ok(receipt.out.unwrap_or_default());
        }

        // Pre-fork receipts have no local `out`; take revert bytes from the fork call trace.
        if let Some(receipt) = self.backend.transaction_receipt(hash).await?
            && !receipt.status()
            && let Some(fork) = self.backend.get_fork()
        {
            let frame = fork
                .debug_trace_transaction(
                    hash,
                    GethDebugTracingOptions::call_tracer(CallConfig::default().only_top_call()),
                )
                .await?
                .try_into_call_frame()
                .map_err(|err| BlockchainError::Internal(err.to_string()))?;
            if frame.is_revert() {
                return Ok(frame.output.unwrap_or_default());
            }
        }

        Ok(Bytes::default())
    }

    /// For simplicity purposes, we return the entire block instead of emptying the values that
    /// Otterscan doesn't want. This is the original purpose of the endpoint (to save bandwidth),
    /// but it doesn't seem necessary in the context of an anvil node
    pub async fn ots_get_block_details(
        &self,
        number: BlockNumber,
    ) -> Result<BlockDetails<AnyRpcHeader>> {
        rpc_info!("ots_getBlockDetails");
        let block =
            self.backend.block_by_number(number).await?.ok_or(BlockchainError::BlockNotFound)?;
        self.build_ots_block_details(block).await
    }

    /// For simplicity purposes, we return the entire block instead of emptying the values that
    /// Otterscan doesn't want. This is the original purpose of the endpoint (to save bandwidth),
    /// but it doesn't seem necessary in the context of an anvil node
    pub async fn ots_get_block_details_by_hash(
        &self,
        hash: B256,
    ) -> Result<BlockDetails<AnyRpcHeader>> {
        rpc_info!("ots_getBlockDetailsByHash");
        let block =
            self.backend.block_by_hash(hash).await?.ok_or(BlockchainError::BlockNotFound)?;
        self.build_ots_block_details(block).await
    }

    /// Gets paginated transaction data for a certain block. Return data is similar to
    /// eth_getBlockBy* + eth_getTransactionReceipt.
    pub async fn ots_get_block_transactions(
        &self,
        number: u64,
        page: usize,
        page_size: usize,
    ) -> Result<OtsBlockTransactions<AnyRpcTransaction, AnyRpcHeader>> {
        rpc_info!("ots_getBlockTransactions");

        let block = self
            .backend
            .block_by_number_full(number.into())
            .await?
            .ok_or(BlockchainError::BlockNotFound)?;
        self.build_ots_block_tx(block, page, page_size).await
    }

    /// Address history navigation. searches backwards from certain point in time.
    pub async fn ots_search_transactions_before(
        &self,
        address: Address,
        block_number: u64,
        page_size: usize,
    ) -> Result<TransactionsWithReceipts<alloy_rpc_types::Transaction<AnyTxEnvelope>>> {
        rpc_info!("ots_searchTransactionsBefore");

        let best = self.backend.best_number();
        // we go from given block (defaulting to best) down to first block
        // considering only post-fork (or post-genesis in non-fork mode)
        let from = if block_number == 0 { best } else { (block_number - 1).min(best) };
        let to = self.first_local_block() + 1;

        let first_page = from >= best;
        let mut last_page = false;

        let mut res: Vec<_> = vec![];

        for n in (to..=from).rev() {
            if res.len() >= page_size {
                break;
            }

            match self.backend.mined_parity_trace_block(n) {
                Ok(Some(traces)) => {
                    let hashes = traces
                        .into_iter()
                        .rev()
                        .filter(|trace| trace.contains_address(address))
                        .filter_map(|trace| trace.transaction_hash)
                        .unique();
                    res.extend(hashes);
                }
                // A block without saved traces or a parent state cannot be traced. Older blocks
                // can still have saved traces, so the search goes on.
                Ok(None) | Err(BlockchainError::HistoricalStateUnavailable(_)) => {}
                Err(err) => return Err(err),
            }

            if n == to {
                last_page = true;
            }
        }

        self.build_ots_search_transactions(res, first_page, last_page).await
    }

    /// Address history navigation. searches forward from certain point in time.
    pub async fn ots_search_transactions_after(
        &self,
        address: Address,
        block_number: u64,
        page_size: usize,
    ) -> Result<TransactionsWithReceipts<alloy_rpc_types::Transaction<AnyTxEnvelope>>> {
        rpc_info!("ots_searchTransactionsAfter");

        let best = self.backend.best_number();
        // we go from the first post-fork (or post-genesis) block, up to the tip
        let first_block = self.first_local_block() + 1;
        let from = if block_number == 0 { first_block } else { block_number.saturating_add(1) };
        let to = best;

        let mut first_page = from >= best;
        let mut last_page = false;

        let mut res: Vec<_> = vec![];

        for n in from..=to {
            if n == first_block {
                last_page = true;
            }

            if res.len() >= page_size {
                break;
            }

            match self.backend.mined_parity_trace_block(n) {
                Ok(Some(traces)) => {
                    let hashes = traces
                        .into_iter()
                        .filter(|trace| trace.contains_address(address))
                        .filter_map(|trace| trace.transaction_hash)
                        .unique();
                    res.extend(hashes);
                }
                // Skip the blocks that the search before skips.
                Ok(None) | Err(BlockchainError::HistoricalStateUnavailable(_)) => {}
                Err(err) => return Err(err),
            }

            if n == to {
                first_page = true;
            }
        }

        // Results are always sent in reverse chronological order, according to the Otterscan spec
        res.reverse();
        self.build_ots_search_transactions(res, first_page, last_page).await
    }

    /// Given a sender address and a nonce, returns the tx hash or null if not found. It returns
    /// only the tx hash on success, you can use the standard eth_getTransactionByHash after that to
    /// get the full transaction data.
    pub async fn ots_get_transaction_by_sender_and_nonce(
        &self,
        address: Address,
        nonce: U256,
    ) -> Result<Option<B256>> {
        rpc_info!("ots_getTransactionBySenderAndNonce");

        let from = self.first_local_block() + 1;
        let to = self.backend.best_number();

        for n in (from..=to).rev() {
            if let Some(txs) = self.backend.mined_transactions_by_block_number(n.into()).await {
                for tx in txs {
                    if U256::from(tx.nonce()) == nonce && tx.from() == address {
                        return Ok(Some(tx.tx_hash()));
                    }
                }
            }
        }

        Ok(None)
    }

    /// Given an ETH contract address, returns the tx hash and the direct address who created the
    /// contract.
    pub async fn ots_get_contract_creator(&self, addr: Address) -> Result<Option<ContractCreator>> {
        rpc_info!("ots_getContractCreator");

        let from = self.first_local_block();
        let to = self.backend.best_number();

        // loop in reverse, since we want the latest deploy to the address
        for n in (from..=to).rev() {
            // A block without saved traces or a parent state may hold a newer deployment than any
            // older match, so return its error.
            if let Some(traces) = self.backend.mined_parity_trace_block(n)? {
                for trace in traces.into_iter().rev() {
                    match (trace.trace.action, trace.trace.result) {
                        (
                            Action::Create(CreateAction { from, .. }),
                            Some(TraceOutput::Create(CreateOutput { address, .. })),
                        ) if address == addr => {
                            return Ok(Some(ContractCreator {
                                hash: trace.transaction_hash.unwrap(),
                                creator: from,
                            }));
                        }
                        _ => {}
                    }
                }
            }
        }

        Ok(None)
    }
    /// The response for ots_getBlockDetails includes an `issuance` object that requires computing
    /// the total gas spent in a given block.
    ///
    /// The only way to do this with the existing API is to explicitly fetch all receipts, to get
    /// their `gas_used`. This would be extremely inefficient in a real blockchain RPC, but we can
    /// get away with that in this context.
    ///
    /// The [original spec](https://docs.otterscan.io/api-docs/ots-api#ots_getblockdetails)
    /// also mentions we can hardcode `transactions` and `logsBloom` to an empty array to save
    /// bandwidth, because fields weren't intended to be used in the Otterscan UI at this point.
    ///
    /// This has two problems though:
    ///   - It makes the endpoint too specific to Otterscan's implementation
    ///   - It breaks the abstraction built in `OtsBlock<TX>` which computes `transaction_count`
    ///     based on the existing list.
    ///
    /// Therefore we keep it simple by keeping the data in the response
    pub async fn build_ots_block_details(
        &self,
        block: AnyRpcBlock,
    ) -> Result<BlockDetails<alloy_rpc_types::Header<AnyHeader>>> {
        if block.transactions.is_uncle() {
            return Err(BlockchainError::DataUnavailable);
        }
        let receipts_futs = block
            .transactions
            .hashes()
            .map(|hash| async move { self.transaction_receipt(hash).await });

        // fetch all receipts
        let receipts = join_all(receipts_futs)
            .await
            .into_iter()
            .map(|r| match r {
                Ok(Some(r)) => Ok(r),
                _ => Err(BlockchainError::DataUnavailable),
            })
            .collect::<Result<Vec<_>>>()?;

        let total_fees = receipts.iter().fold(0, |acc, receipt| {
            acc + (receipt.gas_used() as u128) * receipt.effective_gas_price()
        });

        let Block { header, uncles, transactions, withdrawals } = block.into_inner();

        let block =
            OtsSlimBlock { header, uncles, transaction_count: transactions.len(), withdrawals };

        Ok(BlockDetails {
            block,
            total_fees: U256::from(total_fees),
            // issuance has no meaningful value in anvil's backend. just default to 0
            issuance: Default::default(),
        })
    }

    /// Fetches all receipts for the blocks's transactions, as required by the
    /// [`ots_getBlockTransactions`] endpoint spec, and returns the final response object.
    ///
    /// [`ots_getBlockTransactions`]: https://docs.otterscan.io/api-docs/ots-api#ots_getblocktransactions
    pub async fn build_ots_block_tx(
        &self,
        mut block: AnyRpcBlock,
        page: usize,
        page_size: usize,
    ) -> Result<OtsBlockTransactions<AnyRpcTransaction, AnyRpcHeader>> {
        if block.transactions.is_uncle() {
            return Err(BlockchainError::DataUnavailable);
        }

        // Preserve the total transaction count before pagination.
        let transaction_count = block.transactions().len();

        // Like Erigon, pages start from the end of the block and keep block order within a page,
        // which Otterscan relies on to reverse pages and resolve transaction indexes.
        let page_end = transaction_count.saturating_sub(page.saturating_mul(page_size));
        let page_start = page_end.saturating_sub(page_size);

        block.transactions = match block.transactions() {
            BlockTransactions::Full(txs) => {
                BlockTransactions::Full(txs[page_start..page_end].to_vec())
            }
            BlockTransactions::Hashes(txs) => {
                BlockTransactions::Hashes(txs[page_start..page_end].to_vec())
            }
            BlockTransactions::Uncle => unreachable!(),
        };

        let receipt_futs = block.transactions.hashes().map(|hash| self.transaction_receipt(hash));

        // Reuse timestamp from the block we already have
        let timestamp = block.header.timestamp();

        let receipts = join_all(receipt_futs.map(|r| async move {
            if let Ok(Some(r)) = r.await {
                let receipt = r.as_ref().inner.clone().map_inner(OtsReceipt::from);
                Ok(OtsTransactionReceipt { receipt, timestamp: Some(timestamp) })
            } else {
                Err(BlockchainError::BlockNotFound)
            }
        }))
        .await
        .into_iter()
        .collect::<Result<Vec<_>>>()?;

        let fullblock = OtsBlock { block: block.inner.clone(), transaction_count };

        let ots_block_txs = OtsBlockTransactions { fullblock, receipts };

        Ok(ots_block_txs)
    }

    pub async fn build_ots_search_transactions(
        &self,
        hashes: Vec<B256>,
        first_page: bool,
        last_page: bool,
    ) -> Result<TransactionsWithReceipts<alloy_rpc_types::Transaction<AnyTxEnvelope>>> {
        let txs_futs = hashes.iter().map(|hash| async { self.transaction_by_hash(*hash).await });

        let txs = join_all(txs_futs)
            .await
            .into_iter()
            .map(|t| match t {
                Ok(Some(t)) => Ok(t.into_inner()),
                _ => Err(BlockchainError::DataUnavailable),
            })
            .collect::<Result<Vec<_>>>()?;

        let receipts = join_all(hashes.iter().zip(&txs).map(|(hash, tx)| async move {
            if let Ok(Some(r)) = self.transaction_receipt(*hash).await {
                // Try to get timestamp from the mined transaction first, fallback to block lookup
                // for fork transactions that may not have it.
                let timestamp = if let Some(ts) = tx.block_timestamp {
                    ts
                } else {
                    let block = self.block_by_number(r.block_number().unwrap().into()).await?;
                    block.ok_or(BlockchainError::BlockNotFound)?.header.timestamp()
                };
                let receipt = r.as_ref().inner.clone().map_inner(OtsReceipt::from);
                Ok(OtsTransactionReceipt { receipt, timestamp: Some(timestamp) })
            } else {
                Err(BlockchainError::BlockNotFound)
            }
        }))
        .await
        .into_iter()
        .collect::<Result<Vec<_>>>()?;

        Ok(TransactionsWithReceipts { txs, receipts, first_page, last_page })
    }

    /// Returns the fork block, or the genesis block when not forking.
    fn first_local_block(&self) -> u64 {
        self.get_fork().map_or_else(|| self.backend.genesis_number(), |fork| fork.block_number())
    }
}

/// Returns the internal ETH transfers, contract creations, and self-destructs of a traced
/// transaction.
///
/// Like Erigon, this omits the transaction's own top-level call or creation.
fn ots_internal_operations(traces: Vec<CallTraceNode>) -> Vec<InternalOperation> {
    traces
        .into_iter()
        .filter_map(|node| {
            let r#type = match node.trace.kind {
                _ if node.is_selfdestruct() => OperationType::OpSelfDestruct,
                _ if node.parent.is_none() => return None,
                CallKind::Call if !node.trace.value.is_zero() => OperationType::OpTransfer,
                CallKind::Create => OperationType::OpCreate,
                CallKind::Create2 => OperationType::OpCreate2,
                _ => return None,
            };
            let (from, to, value) = if node.is_selfdestruct() {
                (
                    node.trace.address,
                    node.trace.selfdestruct_refund_target().unwrap_or_default(),
                    node.trace.selfdestruct_transferred_value().unwrap_or_default(),
                )
            } else {
                (node.trace.caller, node.trace.address, node.trace.value)
            };
            Some(InternalOperation { r#type, from, to, value })
        })
        .collect()
}

/// Returns the `ots_traceTransaction` entries of a traced transaction.
///
/// Like parity traces, these omit nested zero-value precompile calls. A selfdestruct is a child of
/// the call that ran it, after that call's own children.
fn ots_trace_entries(traces: Vec<CallTraceNode>) -> Vec<TraceEntry> {
    let mut entries = Vec::with_capacity(traces.len());
    let mut selfdestructs = Vec::<TraceEntry>::new();
    for node in traces {
        // The precompiles the inspector marks run no calls, so this leaves out no other frames.
        if node.parent.is_some() && node.is_precompile() && node.trace.value.is_zero() {
            continue;
        }
        let trace = node.trace;
        let depth = trace.depth as u32;
        // The nodes are in call order, so a pending selfdestruct deeper than this call belongs to
        // a call that has returned.
        while let Some(entry) = selfdestructs.pop_if(|entry| entry.depth > depth) {
            entries.push(entry);
        }
        if let Some(to) = trace.selfdestruct_refund_target() {
            selfdestructs.push(TraceEntry {
                r#type: "SELFDESTRUCT".to_string(),
                depth: depth + 1,
                from: trace.selfdestruct_address().unwrap_or(trace.address),
                to,
                value: trace.selfdestruct_transferred_value(),
                input: Bytes::new(),
                output: Bytes::new(),
            });
        }
        entries.push(TraceEntry {
            r#type: trace.kind.to_string(),
            depth,
            from: trace.caller,
            to: trace.address,
            value: (!matches!(trace.kind, CallKind::StaticCall | CallKind::DelegateCall))
                .then_some(trace.value),
            input: trace.data,
            output: trace.output,
        });
    }
    entries.extend(selfdestructs.into_iter().rev());
    entries
}
