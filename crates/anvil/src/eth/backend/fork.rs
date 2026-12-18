//! Support for forking off another client

use crate::eth::{
    backend::{
        db::{BlockchainDb, DatabaseError, DatabaseRef, DatabaseResult, Db},
        env::{BlobExcessGasAndPrice, SpecId},
        mem::state::storage_root,
    },
    error::BlockchainError,
    tempo_simulate::TempoSimulateV1Response,
};
use alloy_chains::NamedChain;
use alloy_consensus::{
    BlockHeader, TrieAccount,
    constants::{EMPTY_ROOT_HASH, KECCAK_EMPTY},
};
use alloy_eips::{eip2930::AccessListResult, eip7840::BlobParams};
use alloy_network::{
    AnyNetwork, AnyRpcBlock, BlockResponse, Network, TransactionResponse,
    primitives::HeaderResponse,
};
use alloy_primitives::{
    Address, B256, Bytes, StorageValue, U256,
    map::{FbHashMap, HashMap, HashSet, U256Map},
};
use alloy_provider::{
    Provider,
    ext::{DebugApi, TraceApi},
};
use alloy_rpc_types::{
    BlockId, BlockNumberOrTag as BlockNumber, BlockTransactions, EIP1186AccountProofResponse,
    FeeHistory, Filter, Index, Log,
    request::TransactionRequest,
    simulate::{SimulatePayload, SimulatedBlock},
    state::StateOverride,
    trace::{
        geth::{GethDebugTracingCallOptions, GethDebugTracingOptions, GethTrace, TraceResult},
        opcode::{BlockOpcodeGas, TransactionOpcodeGas},
        parity::{
            LocalizedTransactionTrace as Trace, TraceResults, TraceResultsWithTransactionHash,
            TraceType,
        },
    },
};
use alloy_rpc_types_eth::{AccountInfo, Bundle, EthCallResponse, StateContext};
use alloy_rpc_types_mev::{EthCallBundle, EthCallBundleResponse};
use alloy_serde::WithOtherFields;
use alloy_transport::TransportError;
use foundry_common::{
    provider::{RetryProvider, is_rpc_method_not_found},
    tempo::configurable_account::config_from_logs,
};
use foundry_evm_core::{
    backend::account_fetch_policy_for_source,
    fork::{cache_bal, validate_bal},
};
use foundry_evm_hardforks::FoundryHardfork;
use foundry_evm_networks::{NetworkConfigs, NetworkVariant, hyperevm};
use foundry_fork_db::AccountFetchPolicy;
use foundry_primitives::{FoundryHeader, FoundryTxReceipt};
use futures::{StreamExt, TryStreamExt};
use parking_lot::{
    RawRwLock, RwLock,
    lock_api::{RwLockReadGuard, RwLockWriteGuard},
};
use std::{collections::BTreeMap, num::NonZeroU64, sync::Arc, time::Duration};
use tempo_primitives::transaction::ConfigurableAccountConfig;
use tokio::sync::RwLock as AsyncRwLock;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ForkEndpointIdentity {
    pub(crate) execution_chain_id: u64,
    pub(crate) source_chain_id: u64,
    pub(crate) network: Option<NetworkVariant>,
    pub(crate) network_profile: Option<NetworkConfigs>,
    pub(crate) hardfork: Option<FoundryHardfork>,
    /// Blob params an Anvil endpoint prices blobs with, which can differ from its hardfork's.
    pub(crate) blob_params: Option<BlobParams>,
    pub(crate) instance_id: Option<B256>,
    pub(crate) source_fork_block_number: Option<u64>,
    pub(crate) source_fork_block_hash: Option<B256>,
}

impl ForkEndpointIdentity {
    /// Returns whether this identity was reported by an Anvil endpoint.
    pub(crate) const fn is_authoritative(self) -> bool {
        self.hardfork.is_some()
    }

    /// Returns whether two endpoints expose the same fork execution context.
    pub(crate) fn context_eq(self, other: Self) -> bool {
        self.execution_chain_id == other.execution_chain_id
            && self.source_chain_id == other.source_chain_id
            && self.network == other.network
            && self.network_profile == other.network_profile
            && self.hardfork == other.hardfork
            && self.blob_params == other.blob_params
            && self.source_fork_block_number == other.source_fork_block_number
            && self.source_fork_block_hash == other.source_fork_block_hash
    }
}

/// Ensures Anvil's EVM backend can execute the resolved upstream source chain.
///
/// Anvil's execution chain-ID override does not change the bytecode format in remote fork state.
pub(crate) fn ensure_fork_network_supported(chain_id: u64) -> Result<(), BlockchainError> {
    if matches!(NamedChain::try_from(chain_id), Ok(NamedChain::ZkSync | NamedChain::ZkSyncTestnet))
    {
        return Err(BlockchainError::UnsupportedForkNetwork {
            chain_id,
            reason: "Anvil's EVM backend cannot execute native EraVM bytecode; use `anvil-zksync` for zkSync Era forks",
        });
    }
    Ok(())
}

/// Represents a fork of a remote client
///
/// This type contains a subset of the [`EthApi`](crate::eth::EthApi) functions but will exclusively
/// fetch the requested data from the remote client, if it wasn't already fetched.
#[derive(Clone, Debug)]
pub struct ClientFork<N: Network = AnyNetwork> {
    /// Contains the cached data
    pub storage: Arc<RwLock<ForkedStorage<N>>>,
    /// contains the info how the fork is configured
    // Wrapping this in a lock, ensures we can update this on the fly via additional custom RPC
    // endpoints
    pub config: Arc<RwLock<ClientForkConfig<N>>>,
    /// This also holds a handle to the underlying database
    pub database: Arc<AsyncRwLock<Box<dyn Db>>>,
}

impl<N: Network> ClientFork<N> {
    /// Creates a new instance of the fork
    pub fn new(config: ClientForkConfig<N>, database: Arc<AsyncRwLock<Box<dyn Db>>>) -> Self {
        Self { storage: Default::default(), config: Arc::new(RwLock::new(config)), database }
    }

    /// Returns true whether the block predates the fork
    pub fn predates_fork(&self, block: u64) -> bool {
        block < self.block_number()
    }

    /// Returns true whether the block predates the fork _or_ is the same block as the fork
    pub fn predates_fork_inclusive(&self, block: u64) -> bool {
        block <= self.block_number()
    }

    pub fn timestamp(&self) -> u64 {
        self.config.read().timestamp
    }

    pub fn block_number(&self) -> u64 {
        self.config.read().block_number
    }

    /// Returns the block the fork state is read at: the fork block's hash, or its number with
    /// `--fork-state-by-number`.
    pub fn state_block_id(&self) -> BlockId {
        let config = self.config.read();
        if config.state_by_number {
            BlockId::number(config.block_number)
        } else {
            BlockId::hash(config.block_hash)
        }
    }

    /// Converts a local RPC block number to its EVM-visible number.
    ///
    /// Local mining advances both numbers once per block, preserving the fork root's offset.
    pub fn evm_block_number(&self, rpc_number: u64) -> U256 {
        let config = self.config.read();
        U256::from(rpc_number)
            .saturating_add(U256::from(config.evm_block_number))
            .saturating_sub(U256::from(config.block_number))
    }

    /// Converts a local EVM-visible block number to its RPC number.
    pub fn rpc_block_number(&self, evm_number: U256) -> u64 {
        let config = self.config.read();
        evm_number
            .saturating_add(U256::from(config.block_number))
            .saturating_sub(U256::from(config.evm_block_number))
            .saturating_to()
    }

    /// Returns the transaction hash we forked off of, if any.
    pub fn transaction_hash(&self) -> Option<B256> {
        self.config.read().transaction_hash
    }

    pub fn total_difficulty(&self) -> U256 {
        self.config.read().total_difficulty
    }

    pub fn base_fee(&self) -> Option<u128> {
        self.config.read().base_fee
    }

    pub fn block_hash(&self) -> B256 {
        self.config.read().block_hash
    }

    pub fn eth_rpc_url(&self) -> Option<String> {
        self.config.read().eth_rpc_url().map(|s| s.to_string())
    }

    pub fn chain_id(&self) -> u64 {
        self.config.read().chain_id
    }

    /// Returns whether this fork source requires the combined account-info RPC.
    pub fn requires_account_info(&self) -> bool {
        let config = self.config.read();
        account_fetch_policy_for_source(
            config.chain_id,
            config.endpoint_identity.network_profile.unwrap_or_default(),
        ) != AccountFetchPolicy::Auto
    }

    /// Returns the execution chain ID exposed by the forked node.
    pub fn execution_chain_id(&self) -> u64 {
        self.config.read().execution_chain_id
    }

    fn provider(&self) -> Arc<RetryProvider<N>> {
        self.config.read().provider.clone()
    }

    fn storage_read(&self) -> RwLockReadGuard<'_, RawRwLock, ForkedStorage<N>> {
        self.storage.read()
    }

    fn storage_write(&self) -> RwLockWriteGuard<'_, RawRwLock, ForkedStorage<N>> {
        self.storage.write()
    }

    /// Returns the fee history  `eth_feeHistory`
    pub async fn fee_history(
        &self,
        block_count: u64,
        newest_block: BlockNumber,
        reward_percentiles: &[f64],
    ) -> Result<FeeHistory, TransportError> {
        self.provider().get_fee_history(block_count, newest_block, reward_percentiles).await
    }

    /// Sends `eth_getProof`
    pub async fn get_proof(
        &self,
        address: Address,
        keys: Vec<B256>,
        block_number: Option<BlockId>,
    ) -> Result<EIP1186AccountProofResponse, TransportError> {
        self.provider().get_proof(address, keys).block_id(block_number.unwrap_or_default()).await
    }

    /// Sends `eth_getBlockAccessList`
    pub async fn block_access_list(
        &self,
        block_id: BlockId,
    ) -> Result<Option<serde_json::Value>, TransportError> {
        self.provider().raw_request("eth_getBlockAccessList".into(), (block_id,)).await
    }

    /// Sends `eth_getBlockAccessListByBlockHash`
    pub async fn block_access_list_by_hash(
        &self,
        block_hash: B256,
    ) -> Result<Option<serde_json::Value>, TransportError> {
        self.provider().raw_request("eth_getBlockAccessListByBlockHash".into(), (block_hash,)).await
    }

    /// Sends `eth_getBlockAccessListByBlockNumber`
    pub async fn block_access_list_by_number(
        &self,
        block_number: BlockNumber,
    ) -> Result<Option<serde_json::Value>, TransportError> {
        self.provider()
            .raw_request("eth_getBlockAccessListByBlockNumber".into(), (block_number,))
            .await
    }

    /// Sends `eth_getBlockAccessListRaw`.
    pub async fn block_access_list_raw(
        &self,
        block_id: BlockId,
    ) -> Result<Option<Bytes>, TransportError> {
        self.provider().raw_request("eth_getBlockAccessListRaw".into(), (block_id,)).await
    }

    /// Sends `debug_getRawHeader`.
    pub async fn raw_header(&self, block_number: u64) -> Result<Option<Bytes>, TransportError> {
        self.provider()
            .raw_request("debug_getRawHeader".into(), (BlockId::number(block_number),))
            .await
    }

    /// Sends `debug_getRawBlock`.
    pub async fn raw_block(&self, block_number: u64) -> Result<Option<Bytes>, TransportError> {
        self.provider()
            .raw_request("debug_getRawBlock".into(), (BlockId::number(block_number),))
            .await
    }

    pub async fn storage_at(
        &self,
        address: Address,
        index: U256,
        number: Option<BlockNumber>,
    ) -> Result<StorageValue, TransportError> {
        self.provider()
            .get_storage_at(address, index)
            .block_id(number.unwrap_or_default().into())
            .await
    }

    pub async fn logs(&self, filter: &Filter) -> Result<Vec<Log>, TransportError> {
        if let Some(logs) = self.storage_read().logs.get(filter).cloned() {
            return Ok(logs);
        }

        let logs = self.provider().get_logs(filter).await?;

        let mut storage = self.storage_write();
        storage.logs.insert(filter.clone(), logs.clone());
        Ok(logs)
    }

    pub async fn get_code(
        &self,
        address: Address,
        blocknumber: u64,
    ) -> Result<Bytes, TransportError> {
        trace!(target: "backend::fork", "get_code={:?}", address);
        if let Some(code) = self.storage_read().code_at.get(&(address, blocknumber)).cloned() {
            return Ok(code);
        }

        let block_id = BlockId::number(blocknumber);

        let code = self.provider().get_code_at(address).block_id(block_id).await?;

        let mut storage = self.storage_write();
        storage.code_at.insert((address, blocknumber), code.clone());

        Ok(code)
    }

    pub async fn get_balance(
        &self,
        address: Address,
        blocknumber: u64,
    ) -> Result<U256, TransportError> {
        trace!(target: "backend::fork", "get_balance={:?}", address);
        self.provider().get_balance(address).block_id(blocknumber.into()).await
    }

    pub async fn get_account_info(
        &self,
        address: Address,
        blocknumber: u64,
    ) -> Result<AccountInfo, TransportError> {
        trace!(target: "backend::fork", "get_account_info={:?}", address);
        self.provider().get_account_info(address).block_id(blocknumber.into()).await
    }

    pub async fn get_nonce(&self, address: Address, block: u64) -> Result<u64, TransportError> {
        trace!(target: "backend::fork", "get_nonce={:?}", address);
        self.provider().get_transaction_count(address).block_id(block.into()).await
    }

    pub async fn get_account(
        &self,
        address: Address,
        block: BlockId,
    ) -> Result<TrieAccount, TransportError> {
        trace!(target: "backend::fork", "get_account={:?}", address);
        // Some clients return null for an account that does not exist.
        let err = match self
            .provider()
            .raw_request::<_, Option<TrieAccount>>("eth_getAccount".into(), (address, block))
            .await
        {
            Ok(account) => return Ok(account.unwrap_or_default()),
            Err(err) => err,
        };
        // Not every client serves `eth_getAccount`, or historical accounts, but a proof without
        // keys has the same fields. Other errors are returned, since a proof may then be just as
        // unavailable or incomplete.
        if !matches!(err.error_code(), Some(-32601 | -32000)) {
            return Err(err);
        }
        let Ok(proof) = self.get_proof(address, Vec::new(), Some(block)).await else {
            return Err(err);
        };
        // Some clients prove a missing account with zero hashes.
        let or_empty = |hash: B256, empty| if hash.is_zero() { empty } else { hash };
        Ok(TrieAccount::new(
            proof.nonce,
            proof.balance,
            or_empty(proof.storage_hash, EMPTY_ROOT_HASH),
            or_empty(proof.code_hash, KECCAK_EMPTY),
        ))
    }

    /// Returns the account at `block`, or `None` if it has storage there and a slot in `storage`
    /// has another value there.
    pub async fn get_account_with_storage(
        &self,
        address: Address,
        storage: &U256Map<U256>,
        block: BlockId,
    ) -> Result<Option<TrieAccount>, TransportError> {
        let account = self.get_account(address, block).await?;
        // `storage` is all of the account's storage if it has the same root.
        if account.storage_root == EMPTY_ROOT_HASH || account.storage_root == storage_root(storage)
        {
            return Ok(Some(account));
        }
        let provider = self.provider();
        let remote = futures::stream::iter(storage.keys().copied())
            .map(|slot| {
                let request = provider.get_storage_at(address, slot).block_id(block);
                async move { request.await }
            })
            .buffered(16)
            .try_collect::<Vec<_>>()
            .await?;
        Ok(storage.values().copied().eq(remote).then_some(account))
    }

    pub async fn trace_transaction(
        &self,
        hash: B256,
    ) -> Result<Option<Vec<Trace>>, TransportError> {
        if let Some(traces) = self.storage_read().transaction_traces.get(&hash).cloned() {
            return Ok(Some(traces));
        }

        let traces = self
            .provider()
            .raw_request::<_, Option<Vec<Trace>>>("trace_transaction".into(), (hash,))
            .await?;

        if let Some(traces) = &traces {
            self.storage_write().transaction_traces.insert(hash, traces.clone());
        }

        Ok(traces)
    }

    pub async fn trace_transaction_opcode_gas(
        &self,
        hash: B256,
    ) -> Result<Option<TransactionOpcodeGas>, TransportError> {
        self.provider().raw_request("trace_transactionOpcodeGas".into(), (hash,)).await
    }

    /// Sends `trace_call`.
    pub async fn trace_call(
        &self,
        request: WithOtherFields<TransactionRequest>,
        trace_types: HashSet<TraceType>,
        block: BlockId,
    ) -> Result<TraceResults, TransportError> {
        self.provider().raw_request("trace_call".into(), (request, trace_types, block)).await
    }

    /// Sends `trace_get`.
    pub async fn trace_get(
        &self,
        hash: B256,
        indices: Vec<Index>,
    ) -> Result<Option<Trace>, TransportError> {
        self.provider().raw_request("trace_get".into(), (hash, indices)).await
    }

    pub async fn debug_trace_transaction(
        &self,
        hash: B256,
        opts: GethDebugTracingOptions,
    ) -> Result<GethTrace, TransportError> {
        if let Some(trace) = self
            .storage_read()
            .geth_transaction_traces
            .get(&hash)
            .and_then(|traces| traces.iter().find(|(cached_opts, _)| cached_opts == &opts))
            .map(|(_, trace)| trace.clone())
        {
            return Ok(trace);
        }

        let trace = self.provider().debug_trace_transaction(hash, opts.clone()).await?;

        let mut storage = self.storage_write();
        let traces = storage.geth_transaction_traces.entry(hash).or_default();
        if !traces.iter().any(|(cached_opts, _)| cached_opts == &opts) {
            traces.push((opts, trace.clone()));
        }

        Ok(trace)
    }

    pub async fn debug_trace_call(
        &self,
        request: WithOtherFields<TransactionRequest>,
        block_id: BlockId,
        opts: GethDebugTracingCallOptions,
    ) -> Result<GethTrace, TransportError> {
        self.provider().raw_request("debug_traceCall".into(), (request, block_id, opts)).await
    }

    pub async fn debug_code_by_hash(
        &self,
        code_hash: B256,
        block_id: Option<BlockId>,
    ) -> Result<Option<Bytes>, TransportError> {
        self.provider().debug_code_by_hash(code_hash, block_id).await
    }

    pub async fn debug_account_info_at(
        &self,
        block_id: BlockId,
        tx_index: Index,
        address: Address,
    ) -> Result<Option<AccountInfo>, TransportError> {
        self.provider()
            .raw_request("debug_accountInfoAt".into(), (block_id, tx_index, address))
            .await
    }

    pub async fn debug_trace_block_by_hash(
        &self,
        block_hash: B256,
        opts: GethDebugTracingOptions,
    ) -> Result<Vec<TraceResult>, TransportError> {
        if let Some(traces) = self
            .storage_read()
            .geth_block_traces
            .get(&block_hash)
            .and_then(|traces| traces.iter().find(|(cached_opts, _)| cached_opts == &opts))
            .map(|(_, traces)| traces.clone())
        {
            return Ok(traces);
        }

        let trace_results =
            self.provider().debug_trace_block_by_hash(block_hash, opts.clone()).await?;

        let mut storage = self.storage_write();
        let traces = storage.geth_block_traces.entry(block_hash).or_default();
        if !traces.iter().any(|(cached_opts, _)| cached_opts == &opts) {
            traces.push((opts, trace_results.clone()));
        }

        Ok(trace_results)
    }

    pub async fn debug_trace_block_by_number(
        &self,
        number: u64,
        opts: GethDebugTracingOptions,
    ) -> Result<Vec<TraceResult>, TransportError> {
        if let Ok(Some(block)) = self.provider().get_block_by_number(number.into()).await {
            let block_hash = block.header().hash();
            return self.debug_trace_block_by_hash(block_hash, opts).await;
        }

        self.provider().debug_trace_block_by_number(number.into(), opts).await
    }

    pub async fn trace_block(&self, number: u64) -> Result<Vec<Trace>, TransportError> {
        if let Some(traces) = self.storage_read().block_traces.get(&number).cloned() {
            return Ok(traces);
        }

        let traces =
            self.provider().trace_block(number.into()).await?.into_iter().collect::<Vec<_>>();

        let mut storage = self.storage_write();
        storage.block_traces.insert(number, traces.clone());

        Ok(traces)
    }

    pub async fn trace_replay_block_transactions(
        &self,
        number: u64,
        trace_types: HashSet<TraceType>,
    ) -> Result<Vec<TraceResultsWithTransactionHash>, TransportError> {
        // Forward to upstream provider for historical blocks. Use the typed trace API so the block
        // and trace types are serialized in the format upstream providers expect.
        self.provider()
            .trace_replay_block_transactions(BlockId::number(number))
            .trace_types(trace_types)
            .await
    }

    pub async fn trace_replay_transaction(
        &self,
        hash: B256,
        trace_types: HashSet<TraceType>,
    ) -> Result<Option<TraceResults>, TransportError> {
        self.provider().raw_request("trace_replayTransaction".into(), (hash, trace_types)).await
    }

    pub async fn trace_block_opcode_gas(
        &self,
        block_id: BlockId,
    ) -> Result<Option<BlockOpcodeGas>, TransportError> {
        self.provider().raw_request("trace_blockOpcodeGas".into(), (block_id,)).await
    }

    /// Sends `eth_call`
    pub async fn call(
        &self,
        request: &N::TransactionRequest,
        block: Option<BlockNumber>,
    ) -> Result<Bytes, TransportError> {
        let block = block.unwrap_or(BlockNumber::Latest);
        let res = self.provider().call(request.clone()).block(block.into()).await?;

        Ok(res)
    }

    /// Sends `eth_call` with a network-specific request.
    pub async fn call_raw(
        &self,
        request: &WithOtherFields<TransactionRequest>,
        block: Option<BlockNumber>,
    ) -> Result<Bytes, TransportError> {
        self.provider()
            .raw_request("eth_call".into(), (request, block.unwrap_or(BlockNumber::Latest)))
            .await
    }

    /// Sends `eth_callMany`
    pub async fn call_many(
        &self,
        bundles: Vec<Bundle<WithOtherFields<TransactionRequest>>>,
        state_context: Option<StateContext>,
        state_override: Option<StateOverride>,
    ) -> Result<Vec<Vec<EthCallResponse>>, TransportError> {
        self.provider()
            .raw_request("eth_callMany".into(), (bundles, state_context, state_override))
            .await
    }

    /// Sends `eth_callBundle`.
    pub async fn call_bundle(
        &self,
        bundle: EthCallBundle,
    ) -> Result<EthCallBundleResponse, TransportError> {
        self.provider().raw_request("eth_callBundle".into(), (bundle,)).await
    }

    /// Sends `eth_simulateV1`
    pub async fn simulate_v1(
        &self,
        request: &SimulatePayload<WithOtherFields<TransactionRequest>>,
        block: Option<BlockId>,
    ) -> Result<Vec<SimulatedBlock<N::BlockResponse>>, TransportError> {
        self.provider().raw_request("eth_simulateV1".into(), (request, block)).await
    }

    /// Sends `eth_estimateGas`
    pub async fn estimate_gas(
        &self,
        request: &N::TransactionRequest,
        block: Option<BlockNumber>,
    ) -> Result<u128, TransportError> {
        let block = block.unwrap_or_default();
        let res = self.provider().estimate_gas(request.clone()).block(block.into()).await?;

        Ok(res as u128)
    }

    /// Sends `eth_estimateGas` with a network-specific request.
    pub async fn estimate_gas_raw(
        &self,
        request: &WithOtherFields<TransactionRequest>,
        block: Option<BlockNumber>,
    ) -> Result<u128, TransportError> {
        let gas: U256 = self
            .provider()
            .raw_request("eth_estimateGas".into(), (request, block.unwrap_or_default()))
            .await?;
        Ok(gas.saturating_to())
    }

    /// Sends `eth_createAccessList`
    pub async fn create_access_list(
        &self,
        request: &N::TransactionRequest,
        block: Option<BlockNumber>,
    ) -> Result<AccessListResult, TransportError> {
        self.provider().create_access_list(request).block_id(block.unwrap_or_default().into()).await
    }

    /// Sends `eth_createAccessList` with a network-specific request.
    pub async fn create_access_list_raw(
        &self,
        request: &WithOtherFields<TransactionRequest>,
        block: Option<BlockNumber>,
    ) -> Result<AccessListResult, TransportError> {
        self.provider()
            .raw_request("eth_createAccessList".into(), (request, block.unwrap_or_default()))
            .await
    }

    pub async fn transaction_by_block_number_and_index(
        &self,
        number: u64,
        index: usize,
    ) -> Result<Option<N::TransactionResponse>, TransportError> {
        let block = self.block_by_number(number).await?;
        self.transaction_at_block_index(block, index).await
    }

    pub async fn transaction_by_block_hash_and_index(
        &self,
        hash: B256,
        index: usize,
    ) -> Result<Option<N::TransactionResponse>, TransportError> {
        let block = self.block_by_hash(hash).await?;
        self.transaction_at_block_index(block, index).await
    }

    async fn transaction_at_block_index(
        &self,
        block: Option<N::BlockResponse>,
        index: usize,
    ) -> Result<Option<N::TransactionResponse>, TransportError> {
        if let Some(block) = block {
            match block.transactions() {
                BlockTransactions::Full(txs) => {
                    if let Some(tx) = txs.get(index) {
                        return Ok(Some(tx.clone()));
                    }
                }
                BlockTransactions::Hashes(hashes) => {
                    if let Some(tx_hash) = hashes.get(index) {
                        return self.transaction_by_hash(*tx_hash).await;
                    }
                }
                BlockTransactions::Uncle => {}
            }
        }
        Ok(None)
    }

    pub async fn transaction_by_hash(
        &self,
        hash: B256,
    ) -> Result<Option<N::TransactionResponse>, TransportError> {
        trace!(target: "backend::fork", "transaction_by_hash={:?}", hash);
        if let tx @ Some(_) = self.storage_read().transactions.get(&hash).cloned() {
            return Ok(tx);
        }

        let tx = self.provider().get_transaction_by_hash(hash).await?;
        if let Some(tx) = tx.clone() {
            let mut storage = self.storage_write();
            storage.transactions.insert(hash, tx);
        }
        Ok(tx)
    }

    pub async fn block_by_hash(
        &self,
        hash: B256,
    ) -> Result<Option<N::BlockResponse>, TransportError> {
        if let Some(mut block) = self.storage_read().blocks.get(&hash).cloned() {
            block.transactions_mut().convert_to_hashes();
            return Ok(Some(block));
        }

        Ok(self.fetch_full_block(hash).await?.map(|mut b| {
            b.transactions_mut().convert_to_hashes();
            b
        }))
    }

    pub async fn block_by_hash_full(
        &self,
        hash: B256,
    ) -> Result<Option<N::BlockResponse>, TransportError> {
        // Release the read guard before `convert_to_full_block` reacquires it. A writer queued
        // between the two acquisitions would otherwise deadlock this thread.
        let block = self.storage_read().blocks.get(&hash).cloned();
        if let Some(block) = block
            && let Some(block) = self.convert_to_full_block(block)
        {
            return Ok(Some(block));
        }
        self.fetch_full_block(hash).await
    }

    pub async fn block_by_number(
        &self,
        block_number: u64,
    ) -> Result<Option<N::BlockResponse>, TransportError> {
        // Read both maps through one guard. Reacquiring the read lock while holding it deadlocks
        // when a writer queues in between.
        let block = {
            let storage = self.storage_read();
            storage.hashes.get(&block_number).and_then(|hash| storage.blocks.get(hash).cloned())
        };
        if let Some(mut block) = block {
            block.transactions_mut().convert_to_hashes();
            return Ok(Some(block));
        }

        let mut block = self.fetch_full_block(block_number).await?;
        if let Some(block) = &mut block {
            block.transactions_mut().convert_to_hashes();
        }
        Ok(block)
    }

    pub async fn block_by_number_full(
        &self,
        block_number: u64,
    ) -> Result<Option<N::BlockResponse>, TransportError> {
        // See `block_by_number`. The guard must also be released before `convert_to_full_block`
        // reacquires it.
        let block = {
            let storage = self.storage_read();
            storage.hashes.get(&block_number).and_then(|hash| storage.blocks.get(hash).cloned())
        };
        if let Some(block) = block
            && let Some(block) = self.convert_to_full_block(block)
        {
            return Ok(Some(block));
        }

        self.fetch_full_block(block_number).await
    }

    /// Fetches a block selected by its original identifier directly from the fork provider.
    pub async fn fetch_block(
        &self,
        block_id: BlockId,
    ) -> Result<Option<N::BlockResponse>, TransportError> {
        self.fetch_full_block(block_id).await
    }

    async fn fetch_full_block(
        &self,
        block_id: impl Into<BlockId>,
    ) -> Result<Option<N::BlockResponse>, TransportError> {
        if let Some(block) = self.provider().get_block(block_id.into()).full().await? {
            self.cache_block(&block);
            return Ok(Some(block));
        }

        Ok(None)
    }

    /// Converts a block of hashes into a full block
    fn convert_to_full_block(&self, mut block: N::BlockResponse) -> Option<N::BlockResponse> {
        let storage = self.storage.read();
        let transactions = block
            .transactions()
            .hashes()
            .map(|hash| storage.transactions.get(&hash).cloned())
            .collect::<Option<Vec<_>>>()?;
        *block.transactions_mut() = BlockTransactions::Full(transactions);
        Some(block)
    }

    /// Caches a block and its full transactions, if present.
    fn cache_block(&self, block: &N::BlockResponse) {
        let hash = block.header().hash();
        let block_number = block.header().number();
        let mut storage = self.storage_write();
        if let BlockTransactions::Full(txs) = block.transactions() {
            storage.transactions.extend(txs.iter().map(|tx| (tx.tx_hash(), tx.clone())));
        }
        storage.hashes.insert(block_number, hash);
        storage.blocks.insert(hash, block.clone());
    }

    /// Returns the configuration of the Tempo configurable account `account` that `commitment`
    /// names, from the latest configuration event of `account` at or before the fork block.
    pub async fn configurable_account_config(
        &self,
        account: Address,
        commitment: B256,
    ) -> eyre::Result<ConfigurableAccountConfig> {
        let key = (account, commitment);
        if let Some(config) = self.storage_read().configurable_account_configs.get(&key).cloned() {
            return Ok(config);
        }

        let config =
            config_from_logs(&*self.provider(), account, commitment, self.block_number()).await?;

        self.storage_write().configurable_account_configs.insert(key, config.clone());
        Ok(config)
    }

    /// Reads HyperEVM's read precompile `address` from the endpoint `db` is forked from, or returns
    /// `None` if the precompile rejects `input`.
    ///
    /// The endpoint serves HyperCore state only for its head, so this reads the latest block
    /// whatever block was forked. The first output is kept for the local `block` it was read in:
    /// reads in one block agree, also parallel ones, and a new block reads again.
    pub fn hyperevm_read(
        &self,
        db: &dyn DatabaseRef,
        address: Address,
        input: Bytes,
        block: u64,
    ) -> DatabaseResult<Option<Bytes>> {
        let key = (address, input);
        if let Some(output) = self.storage_read().hyperevm_reads.get(block, &key) {
            return Ok(Some(output));
        }

        let output = match db.remote_call(address, key.1.clone())? {
            Ok(output) => output,
            Err(err) if hyperevm::is_rejected_read(err.code, &err.message) => return Ok(None),
            Err(err) => {
                let err = TransportError::ErrorResp(err);
                let context = format!("failed to read HyperEVM precompile {address}: {err}");
                let err = eyre::Report::new(err).wrap_err(context);
                return Err(DatabaseError::AnyRequest(Arc::new(err)));
            }
        };
        Ok(Some(self.storage_write().hyperevm_reads.insert(block, key, output)))
    }
}

impl ClientFork {
    /// Returns canonical upstream block traces, bypassing caches keyed only by block number.
    pub(crate) async fn trace_block_by_hash(
        &self,
        hash: B256,
    ) -> Result<Vec<Trace>, BlockchainError> {
        let (provider, fork_number, fork_hash) = {
            let config = self.config.read();
            (config.provider.clone(), config.block_number, config.block_hash)
        };
        let block =
            provider.get_block_by_hash(hash).await?.ok_or(BlockchainError::BlockNotFound)?;
        let number = block.header().number();
        if number > fork_number || (number == fork_number && hash != fork_hash) {
            return Err(BlockchainError::BlockNotFound);
        }
        // Like the local path, a pruned body is unavailable rather than an empty block.
        if block.transactions().is_empty() && block.header().transactions_root() != EMPTY_ROOT_HASH
        {
            return Err(BlockchainError::DataUnavailable);
        }
        if number > self.canonical_fork_anchor(&provider, fork_number, fork_hash).await? {
            return Err(BlockchainError::BlockNotFound);
        }
        let canonical = provider
            .get_block_by_number(number.into())
            .await?
            .ok_or(BlockchainError::BlockNotFound)?;
        if canonical.header().hash() != hash {
            return Err(BlockchainError::BlockNotFound);
        }
        let traces = provider.trace_block(number.into()).await?;
        // A reorg between resolution and tracing must never return a replacement block's traces.
        if traces
            .iter()
            .any(|trace| trace.block_hash != Some(hash) || trace.block_number != Some(number))
        {
            return Err(BlockchainError::BlockNotFound);
        }
        // In particular, a replacement empty block must not look like an empty selected block.
        let traced_transactions =
            traces.iter().filter_map(|trace| trace.transaction_hash).collect::<HashSet<_>>();
        if block.transactions().hashes().any(|tx| !traced_transactions.contains(&tx)) {
            return Err(BlockchainError::DataUnavailable);
        }
        // Recheck both identities after tracing, without using cached headers.
        if number > self.canonical_fork_anchor(&provider, fork_number, fork_hash).await? {
            return Err(BlockchainError::BlockNotFound);
        }
        let canonical = provider
            .get_block_by_number(number.into())
            .await?
            .ok_or(BlockchainError::BlockNotFound)?;
        if canonical.header().hash() != hash {
            return Err(BlockchainError::BlockNotFound);
        }
        Ok(traces)
    }

    /// Returns the newest block number at which the upstream chain still matches the fork's chain.
    ///
    /// A reorg that replaced only the fork root keeps its parent canonical, so the blocks below the
    /// root stay available. A deeper reorg can't be checked without the root's ancestors, so it
    /// fails. The root header is cached on first use, so a later reorg that drops it upstream can
    /// still be checked.
    async fn canonical_fork_anchor(
        &self,
        provider: &RetryProvider<AnyNetwork>,
        fork_number: u64,
        fork_hash: B256,
    ) -> Result<u64, BlockchainError> {
        let root = self.root_header().await?.ok_or(BlockchainError::BlockNotFound)?;
        let tip = provider
            .get_block_by_number(fork_number.into())
            .await?
            .ok_or(BlockchainError::BlockNotFound)?;
        if tip.header().hash() == fork_hash {
            return Ok(fork_number);
        }
        let parent_number = fork_number.checked_sub(1).ok_or(BlockchainError::BlockNotFound)?;
        let parent = provider
            .get_block_by_number(parent_number.into())
            .await?
            .ok_or(BlockchainError::BlockNotFound)?;
        if parent.header().hash() != root.parent_hash() {
            return Err(BlockchainError::BlockNotFound);
        }
        Ok(parent_number)
    }

    pub async fn transaction_receipt(
        &self,
        hash: B256,
    ) -> Result<Option<FoundryTxReceipt>, BlockchainError> {
        if let Some(receipt) = self.storage_read().transaction_receipts.get(&hash).cloned() {
            return Ok(Some(receipt));
        }

        if let Some(receipt) = self.provider().get_transaction_receipt(hash).await? {
            let receipt = FoundryTxReceipt::try_from(receipt)
                .map_err(|_| BlockchainError::FailedToDecodeReceipt)?;
            let mut storage = self.storage_write();
            storage.transaction_receipts.insert(hash, receipt.clone());
            return Ok(Some(receipt));
        }

        Ok(None)
    }

    pub async fn block_receipts(
        &self,
        number: u64,
    ) -> Result<Option<Vec<FoundryTxReceipt>>, BlockchainError> {
        if let receipts @ Some(_) = self.storage_read().block_receipts.get(&number).cloned() {
            return Ok(receipts);
        }

        // TODO Needs to be removed.
        // Since alloy doesn't indicate in the result whether the block exists,
        // this is being temporarily implemented in anvil.
        if self.predates_fork_inclusive(number) {
            let receipts = self.provider().get_block_receipts(BlockId::from(number)).await?;
            let receipts = receipts
                .map(|r| {
                    r.into_iter()
                        .map(|r| {
                            FoundryTxReceipt::try_from(r)
                                .map_err(|_| BlockchainError::FailedToDecodeReceipt)
                        })
                        .collect::<Result<Vec<_>, _>>()
                })
                .transpose()?;

            if let Some(receipts) = receipts.clone() {
                let mut storage = self.storage_write();
                storage.block_receipts.insert(number, receipts);
            }

            return Ok(receipts);
        }

        Ok(None)
    }

    pub async fn uncle_by_block_hash_and_index(
        &self,
        hash: B256,
        index: usize,
    ) -> Result<Option<AnyRpcBlock>, TransportError> {
        if let Some(block) = self.block_by_hash(hash).await? {
            return self.uncles_by_block_and_index(block, index).await;
        }
        Ok(None)
    }

    pub async fn uncle_by_block_number_and_index(
        &self,
        number: u64,
        index: usize,
    ) -> Result<Option<AnyRpcBlock>, TransportError> {
        if let Some(block) = self.block_by_number(number).await? {
            return self.uncles_by_block_and_index(block, index).await;
        }
        Ok(None)
    }

    async fn uncles_by_block_and_index(
        &self,
        block: AnyRpcBlock,
        index: usize,
    ) -> Result<Option<AnyRpcBlock>, TransportError> {
        let block_hash = block.header().hash();
        let block_number = block.header().number();
        if let Some(uncles) = self.storage_read().uncles.get(&block_hash) {
            return Ok(uncles.get(index).cloned());
        }

        let mut uncles = Vec::with_capacity(block.uncles.len());
        for (uncle_idx, _) in block.uncles.iter().enumerate() {
            let Some(uncle) =
                self.provider().get_uncle(block_number.into(), uncle_idx as u64).await?
            else {
                return Ok(None);
            };
            uncles.push(uncle);
        }
        self.storage_write().uncles.insert(block_hash, uncles.clone());
        Ok(uncles.get(index).cloned())
    }

    /// Returns the pinned fork root's native header, validating it before caching fetched data.
    pub(crate) async fn root_header(&self) -> Result<Option<FoundryHeader>, BlockchainError> {
        let (number, hash, provider) = {
            let config = self.config.read();
            (config.block_number, config.block_hash, config.provider.clone())
        };
        let cached = self.storage_read().blocks.get(&hash).cloned();
        let was_cached = cached.is_some();
        let block = if let Some(block) = cached {
            block
        } else {
            // Do not expose an unverified root through the shared block or transaction caches.
            let Some(block) = provider.get_block(BlockId::hash(hash)).full().await? else {
                return Ok(None);
            };
            block
        };

        // Native header fields can live at the RPC block level, outside its Ethereum header.
        let header = serde_json::to_value(&block)
            .and_then(serde_json::from_value::<FoundryHeader>)
            .map_err(|error| BlockchainError::Internal(error.to_string()))?;
        if block.header.hash != hash || header.number() != number || header.hash_slow() != hash {
            return Err(BlockchainError::Internal(
                "Fork root header does not match its pinned hash".into(),
            ));
        }

        if !was_cached {
            self.cache_block(&block);
        }
        Ok(Some(header))
    }

    /// Sends `tempo_simulateV1`.
    pub async fn tempo_simulate_v1(
        &self,
        request: &SimulatePayload<WithOtherFields<TransactionRequest>>,
        block: BlockId,
    ) -> Result<TempoSimulateV1Response, TransportError> {
        self.provider().raw_request("tempo_simulateV1".into(), (request, block)).await
    }
}

/// Contains all fork metadata
#[derive(Clone, Debug)]
pub struct ClientForkConfig<N: Network = AnyNetwork> {
    /// All fork URLs. The first entry is the primary endpoint.
    /// When multiple URLs are present, requests are distributed using
    /// round-robin load balancing with failover to the next endpoint.
    pub fork_urls: Vec<String>,
    /// The block number of the forked block
    pub block_number: u64,
    /// The EVM-visible block number of the fork root, which is the L1 number on Arbitrum.
    pub evm_block_number: u64,
    /// The hash of the forked block
    pub block_hash: B256,
    /// Whether the fork state is read by block number rather than by block hash.
    pub state_by_number: bool,
    /// The transaction hash we forked off of, if any.
    pub transaction_hash: Option<B256>,
    pub provider: Arc<RetryProvider<N>>,
    /// Chain ID of the remote fork source.
    pub chain_id: u64,
    /// Chain ID exposed by the fork endpoint, including inherited execution overrides.
    pub execution_chain_id: u64,
    /// Explicit execution chain ID exposed by the local node.
    pub override_chain_id: Option<u64>,
    /// User-provided source chain ID that avoids remote discovery.
    pub fork_chain_id: Option<u64>,
    /// The effective hardfork used to execute the forked block.
    pub hardfork: Option<FoundryHardfork>,
    /// Stable endpoint identity captured with the fork block.
    pub(crate) endpoint_identity: ForkEndpointIdentity,
    /// Discovery identified a local node or could not rule out mutable source state.
    pub(crate) state_is_mutable: bool,
    /// Tempo consensus epoch length reported by the fork source, if it exposes one.
    pub(crate) tempo_epoch_length: Option<NonZeroU64>,
    /// The timestamp for the forked block
    pub timestamp: u64,
    /// The millisecond part of the forked block's Tempo timestamp, zero on other networks.
    pub timestamp_millis_part: u64,
    /// The basefee of the forked block
    pub base_fee: Option<u128>,
    /// Blob gas used of the forked block
    pub blob_gas_used: Option<u128>,
    /// Blob excess gas and price of the forked block
    pub blob_excess_gas_and_price: Option<BlobExcessGasAndPrice>,
    /// request timeout
    pub timeout: Duration,
    /// request retries for spurious networks
    pub retries: u32,
    /// request retries for spurious networks
    pub backoff: Duration,
    /// available CUPS
    pub compute_units_per_second: u64,
    /// Headers to include with RPC requests
    pub headers: Vec<String>,
    /// total difficulty of the chain until this block
    pub total_difficulty: U256,
}

impl<N: Network> ClientForkConfig<N> {
    /// Returns the primary RPC URL (first entry in `fork_urls`).
    pub fn eth_rpc_url(&self) -> Option<&str> {
        self.fork_urls.first().map(|s| s.as_str())
    }

    /// Updates the block forked off `(block number, block hash, timestamp)`
    pub fn update_block(
        &mut self,
        block_number: u64,
        evm_block_number: u64,
        block_hash: B256,
        timestamp: u64,
        base_fee: Option<u128>,
        total_difficulty: U256,
    ) {
        self.block_number = block_number;
        self.evm_block_number = evm_block_number;
        self.block_hash = block_hash;
        self.timestamp = timestamp;
        self.base_fee = base_fee;
        self.total_difficulty = total_difficulty;
        trace!(target: "fork", "Updated block number={} hash={:?}", block_number, block_hash);
    }
}

impl ClientForkConfig {
    /// Accepts only a single, immutable Ethereum source under Cancun deletion rules.
    fn bal_eligible(&self) -> bool {
        let identity = self.endpoint_identity;
        !self.state_is_mutable
            && self.fork_urls.len() == 1
            && !identity.is_authoritative()
            && identity.network.is_none_or(|network| network.is_ethereum())
            && matches!(
                NamedChain::try_from(identity.source_chain_id),
                Ok(NamedChain::Mainnet
                    | NamedChain::Sepolia
                    | NamedChain::Holesky
                    | NamedChain::Hoodi)
            )
            && matches!(
                FoundryHardfork::from_chain_and_timestamp(identity.source_chain_id, self.timestamp),
                Some(hardfork @ FoundryHardfork::Ethereum(_)) if SpecId::from(hardfork) >= SpecId::CANCUN
            )
    }

    /// Prefills the remote cache before local overrides, without making BAL support mandatory.
    pub(crate) async fn prefill_cache(&self, db: &BlockchainDb) {
        if !self.bal_eligible() || db.meta().read().fork_hash != Some(self.block_hash) {
            return;
        }

        let prefill = async {
            let Some(bal) =
                self.provider.get_block_access_list(BlockId::hash(self.block_hash)).await?
            else {
                return Ok(());
            };
            let Some(block) = self.provider.get_block(BlockId::hash(self.block_hash)).await? else {
                return Ok(());
            };
            eyre::ensure!(block.header.hash == self.block_hash, "fork block hash mismatch");
            validate_bal(&bal, block.transactions.len(), block.header.block_access_list_hash())?;

            // Anvil can mutate state without changing the block hash. Discard the BAL if
            // the source became local or its identity is now inconclusive.
            match self
                .provider
                .raw_request::<_, serde_json::Value>("anvil_nodeInfo".into(), ())
                .await
            {
                Err(error) if is_rpc_method_not_found(&error) => {}
                _ => return Ok(()),
            }
            cache_bal(db.db(), bal);
            Ok::<_, eyre::Report>(())
        };
        // Include retries and validation RPCs in the optional startup budget.
        match tokio::time::timeout(Duration::from_millis(500), prefill).await {
            Ok(Ok(())) => {}
            Ok(Err(_)) => debug!(target: "node", "fork BAL prefill unavailable"),
            Err(_) => debug!(target: "node", "fork BAL prefill timed out"),
        }
    }
}

#[cfg(test)]
mod bal_tests;

/// Contains cached state fetched to serve EthApi requests
///
/// This is used as a cache so repeated requests to the same data are not sent to the remote client
#[derive(Clone, Debug)]
pub struct ForkedStorage<N: Network = AnyNetwork> {
    pub uncles: FbHashMap<32, Vec<N::BlockResponse>>,
    pub blocks: FbHashMap<32, N::BlockResponse>,
    pub hashes: HashMap<u64, B256>,
    pub transactions: FbHashMap<32, N::TransactionResponse>,
    pub transaction_receipts: FbHashMap<32, FoundryTxReceipt>,
    pub transaction_traces: FbHashMap<32, Vec<Trace>>,
    pub logs: HashMap<Filter, Vec<Log>>,
    pub geth_transaction_traces: FbHashMap<32, Vec<(GethDebugTracingOptions, GethTrace)>>,
    pub geth_block_traces: FbHashMap<32, Vec<(GethDebugTracingOptions, Vec<TraceResult>)>>,
    pub block_traces: HashMap<u64, Vec<Trace>>,
    pub block_receipts: HashMap<u64, Vec<FoundryTxReceipt>>,
    pub code_at: HashMap<(Address, u64), Bytes>,
    pub configurable_account_configs: HashMap<(Address, B256), ConfigurableAccountConfig>,
    pub hyperevm_reads: HyperEvmReads,
}

impl<N: Network> Default for ForkedStorage<N> {
    fn default() -> Self {
        Self {
            uncles: Default::default(),
            blocks: Default::default(),
            hashes: Default::default(),
            transactions: Default::default(),
            transaction_receipts: Default::default(),
            transaction_traces: Default::default(),
            logs: Default::default(),
            geth_transaction_traces: Default::default(),
            geth_block_traces: Default::default(),
            block_traces: Default::default(),
            block_receipts: Default::default(),
            code_at: Default::default(),
            configurable_account_configs: Default::default(),
            hyperevm_reads: Default::default(),
        }
    }
}

impl<N: Network> ForkedStorage<N> {
    /// Clears all data
    pub fn clear(&mut self) {
        // simply replace with a completely new, empty instance
        *self = Self::default()
    }
}

/// Outputs of HyperEVM's read precompiles, by address and input, for the latest local blocks they
/// were read in.
#[derive(Clone, Debug, Default)]
pub struct HyperEvmReads {
    blocks: BTreeMap<u64, HashMap<(Address, Bytes), Bytes>>,
}

impl HyperEvmReads {
    /// Number of blocks whose outputs are kept.
    const BLOCKS: usize = 256;

    fn get(&self, block: u64, key: &(Address, Bytes)) -> Option<Bytes> {
        self.blocks.get(&block)?.get(key).cloned()
    }

    /// Keeps `output` unless the read already has one in `block`, and returns the kept output.
    fn insert(&mut self, block: u64, key: (Address, Bytes), output: Bytes) -> Bytes {
        let output = self.blocks.entry(block).or_default().entry(key).or_insert(output).clone();
        if self.blocks.len() > Self::BLOCKS {
            self.blocks.pop_first();
        }
        output
    }

    /// Drops the outputs read in blocks after `block`, which are no longer part of the chain.
    pub(crate) fn unwind_to(&mut self, block: u64) {
        self.blocks.split_off(&block.saturating_add(1));
    }
}
