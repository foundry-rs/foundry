use crate::{
    eth::subscription::SubscriptionId,
    types::{ReorgOptions, TempoCreateTokenRequest},
};
use alloy_primitives::{
    Address, B64, B256, Bytes, TxHash, U64, U256,
    map::{HashMap, HashSet},
};
use alloy_rpc_types::{
    BlockId, BlockNumberOrTag as BlockNumber, BlockOverrides, Bundle, Filter, Index, StateContext,
    anvil::{Forking, MineOptions},
    erc4337::TransactionConditional,
    pubsub::{Params as SubscriptionParams, SubscriptionKind},
    request::TransactionRequest,
    serde_helpers::JsonStorageKey,
    simulate::SimulatePayload,
    state::StateOverride,
    trace::{
        filter::TraceFilter,
        geth::{GethDebugTracingCallOptions, GethDebugTracingOptions},
        parity::TraceType,
    },
};
use alloy_rpc_types_mev::EthCallBundle;
use alloy_serde::{WithOtherFields, json_rpc, null_as_default};
use foundry_common::serde_helpers::deserialize_u64_seq_opt;

pub mod block;
pub mod subscription;
pub mod transaction;
pub mod validity;

pub mod serde_helpers;
use self::serde_helpers::*;

/// Wrapper type that ensures the type is named `params`
#[derive(Clone, Debug, PartialEq, Eq, serde::Deserialize)]
pub struct Params<T> {
    #[serde(default)]
    pub params: T,
}

/// Parameters accepted by `eth_getTransactionCount`.
#[derive(Clone, Debug, serde::Deserialize)]
#[serde(untagged)]
pub enum TransactionCountParams {
    /// Address only.
    Address((Address,)),
    /// Standard address and block query.
    Standard((Address, Option<BlockId>)),
    /// EIP-8130 address, block, and nonce-key query.
    #[cfg(feature = "base")]
    Eip8130((Address, Option<BlockId>, U256)),
}

impl TransactionCountParams {
    /// Splits the request into address, block, and optional EIP-8130 nonce key.
    pub const fn into_parts(self) -> (Address, Option<BlockId>, Option<U256>) {
        match self {
            Self::Address((address,)) => (address, None, None),
            Self::Standard((address, block)) => (address, block, None),
            #[cfg(feature = "base")]
            Self::Eip8130((address, block, nonce_key)) => (address, block, Some(nonce_key)),
        }
    }
}

/// Represents ethereum JSON-RPC API
#[derive(Clone, Debug, serde::Deserialize)]
#[serde(tag = "method", content = "params")]
#[allow(clippy::large_enum_variant)]
pub enum EthRequest {
    #[serde(rename = "web3_clientVersion", with = "empty_params")]
    Web3ClientVersion(()),

    #[serde(rename = "web3_sha3", with = "sequence")]
    Web3Sha3(Bytes),

    /// Returns the current Ethereum protocol version.
    #[serde(rename = "eth_protocolVersion", with = "empty_params")]
    EthProtocolVersion(()),

    #[serde(rename = "eth_chainId", with = "empty_params")]
    EthChainId(()),

    #[serde(rename = "eth_networkId", alias = "net_version", with = "empty_params")]
    EthNetworkId(()),

    #[serde(rename = "net_listening", with = "empty_params")]
    NetListening(()),

    #[serde(rename = "net_peerCount", with = "empty_params")]
    NetPeerCount(()),

    /// Returns the number of hashes per second with which the node is mining.
    #[serde(rename = "eth_hashrate", with = "empty_params")]
    EthHashrate(()),

    #[serde(rename = "eth_gasPrice", with = "empty_params")]
    EthGasPrice(()),

    #[serde(rename = "eth_baseFee", with = "empty_params")]
    EthBaseFee(()),

    #[serde(rename = "eth_maxPriorityFeePerGas", with = "empty_params")]
    EthMaxPriorityFeePerGas(()),

    #[serde(rename = "eth_blobBaseFee", with = "empty_params")]
    EthBlobBaseFee(()),

    #[serde(rename = "eth_accounts", alias = "eth_requestAccounts", with = "empty_params")]
    EthAccounts(()),

    #[serde(rename = "eth_blockNumber", with = "empty_params")]
    EthBlockNumber(()),

    /// Returns the client coinbase address.
    #[serde(rename = "eth_coinbase", with = "empty_params")]
    EthCoinbase(()),

    #[serde(rename = "eth_getBalance")]
    EthGetBalance(Address, #[serde(default)] Option<BlockId>),

    #[serde(rename = "eth_getAccount")]
    EthGetAccount(Address, Option<BlockId>),

    #[serde(rename = "eth_getAccountInfo")]
    EthGetAccountInfo(Address, Option<BlockId>),

    #[serde(rename = "eth_getStorageAt")]
    EthGetStorageAt(Address, U256, #[serde(default)] Option<BlockId>),

    /// Returns storage values for multiple accounts and slots in a single call.
    #[serde(rename = "eth_getStorageValues")]
    EthGetStorageValues(
        #[serde(deserialize_with = "storage_keys::deserialize_by_address")]
        HashMap<Address, Vec<JsonStorageKey>>,
        #[serde(default)] Option<BlockId>,
    ),

    #[serde(rename = "eth_getBlockByHash")]
    EthGetBlockByHash(B256, bool),

    #[serde(rename = "eth_getHeaderByHash", with = "sequence")]
    EthGetHeaderByHash(B256),

    #[serde(rename = "eth_getBlockByNumber")]
    EthGetBlockByNumber(
        #[serde(deserialize_with = "lenient_block_number::lenient_block_number")] BlockNumber,
        bool,
    ),

    #[serde(
        rename = "eth_getHeaderByNumber",
        deserialize_with = "lenient_block_number::lenient_block_number_seq"
    )]
    EthGetHeaderByNumber(BlockNumber),

    #[serde(rename = "eth_getBlockAccessList", with = "sequence")]
    EthGetBlockAccessList(BlockId),

    #[serde(rename = "eth_getBlockAccessListByBlockHash", with = "sequence")]
    EthGetBlockAccessListByBlockHash(B256),

    #[serde(
        rename = "eth_getBlockAccessListByBlockNumber",
        deserialize_with = "lenient_block_number::lenient_block_number_seq"
    )]
    EthGetBlockAccessListByBlockNumber(BlockNumber),

    #[serde(rename = "eth_getBlockAccessListRaw", with = "sequence")]
    EthGetBlockAccessListRaw(BlockId),

    #[serde(rename = "eth_getTransactionCount")]
    EthGetTransactionCount(TransactionCountParams),

    #[serde(rename = "eth_getBlockTransactionCountByHash", with = "sequence")]
    EthGetTransactionCountByHash(B256),

    #[serde(
        rename = "eth_getBlockTransactionCountByNumber",
        deserialize_with = "lenient_block_number::lenient_block_number_seq"
    )]
    EthGetTransactionCountByNumber(BlockNumber),

    #[serde(rename = "eth_getUncleCountByBlockHash", with = "sequence")]
    EthGetUnclesCountByHash(B256),

    #[serde(
        rename = "eth_getUncleCountByBlockNumber",
        deserialize_with = "lenient_block_number::lenient_block_number_seq"
    )]
    EthGetUnclesCountByNumber(BlockNumber),

    #[serde(rename = "eth_getCode")]
    EthGetCodeAt(Address, #[serde(default)] Option<BlockId>),

    /// Returns the account and storage values of the specified account including the Merkle-proof.
    /// This call can be used to verify that the data you are pulling from is not tampered with.
    #[serde(rename = "eth_getProof")]
    EthGetProof(
        Address,
        #[serde(deserialize_with = "storage_keys::deserialize")] Vec<JsonStorageKey>,
        #[serde(default)] Option<BlockId>,
    ),

    /// The sign method calculates an Ethereum specific signature with:
    #[serde(rename = "eth_sign")]
    EthSign(Address, Bytes),

    /// The sign method calculates an Ethereum specific signature, equivalent to eth_sign:
    /// <https://docs.metamask.io/wallet/reference/personal_sign/>
    #[serde(rename = "personal_sign")]
    PersonalSign(Bytes, Address),

    #[serde(rename = "eth_signTransaction", with = "sequence")]
    EthSignTransaction(Box<WithOtherFields<TransactionRequest>>),

    /// Signs data via [EIP-712](https://github.com/ethereum/EIPs/blob/master/EIPS/eip-712.md).
    #[serde(rename = "eth_signTypedData")]
    EthSignTypedData(Address, serde_json::Value),

    /// Signs data via [EIP-712](https://github.com/ethereum/EIPs/blob/master/EIPS/eip-712.md).
    #[serde(rename = "eth_signTypedData_v3")]
    EthSignTypedDataV3(Address, serde_json::Value),

    /// Signs data via [EIP-712](https://github.com/ethereum/EIPs/blob/master/EIPS/eip-712.md), and includes full support of arrays and recursive data structures.
    #[serde(rename = "eth_signTypedData_v4")]
    EthSignTypedDataV4(Address, alloy_dyn_abi::TypedData),

    #[serde(rename = "eth_sendTransaction", with = "sequence")]
    EthSendTransaction(Box<WithOtherFields<TransactionRequest>>),

    #[serde(rename = "eth_resend")]
    EthResend(Box<WithOtherFields<TransactionRequest>>, Option<U256>, Option<U64>),

    #[serde(rename = "eth_sendTransactionSync", with = "sequence")]
    EthSendTransactionSync(Box<WithOtherFields<TransactionRequest>>),

    #[serde(rename = "eth_sendRawTransaction", with = "sequence")]
    EthSendRawTransaction(Bytes),

    #[serde(rename = "eth_sendRawTransactionSync")]
    EthSendRawTransactionSync(Bytes, #[serde(default)] Option<u64>),

    #[serde(rename = "eth_sendRawTransactionConditional")]
    EthSendRawTransactionConditional(Bytes, TransactionConditional),

    /// Submits a raw transaction that is only included where its validity predicates hold.
    #[cfg(feature = "base")]
    #[serde(rename = "base_sendRawTransactionValidity")]
    BaseSendRawTransactionValidity(Bytes, validity::SendRawTransactionValidityOptions),

    /// Signs a raw Tempo transaction as the node's fee payer (sponsor) without broadcasting it.
    #[serde(rename = "eth_signRawTransaction", with = "sequence")]
    EthSignRawTransaction(Bytes),

    #[serde(rename = "anvil_classifyTransaction", with = "sequence")]
    AnvilClassifyTransaction(Bytes),

    #[serde(rename = "eth_call")]
    EthCall(
        WithOtherFields<TransactionRequest>,
        #[serde(default)] Option<BlockId>,
        #[serde(default)] Option<StateOverride>,
        #[serde(default)] Option<Box<BlockOverrides>>,
    ),

    #[serde(rename = "eth_callMany")]
    EthCallMany(
        Vec<Bundle<WithOtherFields<TransactionRequest>>>,
        #[serde(default)] Option<StateContext>,
        #[serde(default)] Option<StateOverride>,
    ),

    #[serde(rename = "eth_callBundle", with = "sequence")]
    EthCallBundle(EthCallBundle),

    #[serde(rename = "eth_simulateV1")]
    EthSimulateV1(
        SimulatePayload<WithOtherFields<TransactionRequest>>,
        #[serde(default)] Option<BlockId>,
    ),

    #[serde(rename = "eth_createAccessList")]
    EthCreateAccessList(
        WithOtherFields<TransactionRequest>,
        #[serde(default)] Option<BlockId>,
        #[serde(default)] Option<StateOverride>,
    ),

    #[serde(rename = "eth_estimateGas")]
    EthEstimateGas(
        WithOtherFields<TransactionRequest>,
        #[serde(default)] Option<BlockId>,
        #[serde(default)] Option<StateOverride>,
        #[serde(default)] Option<Box<BlockOverrides>>,
    ),

    #[serde(rename = "eth_fillTransaction", with = "sequence")]
    EthFillTransaction(WithOtherFields<TransactionRequest>),

    #[serde(rename = "eth_getTransactionByHash", with = "sequence")]
    EthGetTransactionByHash(TxHash),

    /// Base's `base_transactionStatus` endpoint.
    #[cfg(feature = "base")]
    #[serde(rename = "base_transactionStatus", with = "sequence")]
    BaseTransactionStatus(TxHash),

    #[serde(rename = "eth_pendingTransactions", with = "empty_params")]
    EthPendingTransactions(()),

    /// Returns the blob for a given blob versioned hash.
    #[serde(rename = "anvil_getBlobByHash", with = "sequence")]
    GetBlobByHash(B256),

    /// Returns the blobs for a given transaction hash.
    #[serde(rename = "anvil_getBlobsByTransactionHash", with = "sequence")]
    GetBlobByTransactionHash(TxHash),

    /// Returns the genesis time for the chain
    #[serde(rename = "anvil_getGenesisTime", with = "empty_params")]
    GetGenesisTime(()),

    /// Returns the UNIX wall time in milliseconds when the current head was installed.
    #[serde(rename = "anvil_getLastBlockWallTime", with = "empty_params")]
    GetLastBlockWallTime(()),

    #[serde(rename = "eth_getTransactionByBlockHashAndIndex")]
    EthGetTransactionByBlockHashAndIndex(B256, Index),

    #[serde(rename = "eth_getTransactionByBlockNumberAndIndex")]
    EthGetTransactionByBlockNumberAndIndex(BlockNumber, Index),

    #[serde(rename = "eth_getRawTransactionByHash", with = "sequence")]
    EthGetRawTransactionByHash(TxHash),

    #[serde(rename = "eth_getRawTransactionByBlockHashAndIndex")]
    EthGetRawTransactionByBlockHashAndIndex(B256, Index),

    #[serde(rename = "eth_getRawTransactionByBlockNumberAndIndex")]
    EthGetRawTransactionByBlockNumberAndIndex(BlockNumber, Index),

    #[serde(rename = "eth_getTransactionReceipt", with = "sequence")]
    EthGetTransactionReceipt(B256),

    #[serde(rename = "eth_getBlockReceipts", with = "sequence")]
    EthGetBlockReceipts(BlockId),

    #[serde(rename = "eth_getUncleByBlockHashAndIndex")]
    EthGetUncleByBlockHashAndIndex(B256, Index),

    #[serde(rename = "eth_getUncleByBlockNumberAndIndex")]
    EthGetUncleByBlockNumberAndIndex(
        #[serde(deserialize_with = "lenient_block_number::lenient_block_number")] BlockNumber,
        Index,
    ),

    #[serde(rename = "eth_getLogs", with = "sequence")]
    EthGetLogs(Filter),

    /// Creates a filter object, based on filter options, to notify when the state changes (logs).
    #[serde(rename = "eth_newFilter", with = "sequence")]
    EthNewFilter(Filter),

    /// Polling method for a filter, which returns an array of logs which occurred since last poll.
    #[serde(rename = "eth_getFilterChanges", with = "sequence")]
    EthGetFilterChanges(String),

    /// Creates a filter in the node, to notify when a new block arrives.
    /// To check if the state has changed, call `eth_getFilterChanges`.
    #[serde(rename = "eth_newBlockFilter", with = "empty_params")]
    EthNewBlockFilter(()),

    /// Creates a filter in the node, to notify when new pending transactions arrive.
    /// To check if the state has changed, call `eth_getFilterChanges`.
    #[serde(rename = "eth_newPendingTransactionFilter", with = "optional_sequence")]
    EthNewPendingTransactionFilter(Option<bool>),

    /// Returns an array of all logs matching filter with given id.
    #[serde(rename = "eth_getFilterLogs", with = "sequence")]
    EthGetFilterLogs(String),

    /// Removes the filter, returns true if the filter was installed
    #[serde(rename = "eth_uninstallFilter", with = "sequence")]
    EthUninstallFilter(String),

    #[serde(rename = "eth_getWork", with = "empty_params")]
    EthGetWork(()),

    #[serde(rename = "eth_submitWork")]
    EthSubmitWork(B64, B256, B256),

    #[serde(rename = "eth_submitHashrate")]
    EthSubmitHashRate(U256, B256),

    #[serde(rename = "eth_feeHistory")]
    EthFeeHistory(
        #[serde(deserialize_with = "json_rpc::deserialize")] U256,
        BlockNumber,
        #[serde(default, deserialize_with = "null_as_default")] Vec<f64>,
    ),

    #[serde(rename = "eth_syncing", with = "empty_params")]
    EthSyncing(()),

    #[serde(rename = "eth_config", with = "empty_params")]
    EthConfig(()),

    /// geth's `debug_getRawTransaction`  endpoint
    #[serde(rename = "debug_getRawTransaction", with = "sequence")]
    DebugGetRawTransaction(TxHash),

    /// reth's `debug_getRawReceipts` endpoint.
    #[serde(rename = "debug_getRawReceipts", with = "sequence")]
    DebugGetRawReceipts(BlockId),

    /// reth's `debug_getRawTransactions` endpoint.
    #[serde(rename = "debug_getRawTransactions", with = "sequence")]
    DebugGetRawTransactions(BlockId),

    /// geth's `debug_getRawHeader` endpoint.
    #[serde(rename = "debug_getRawHeader", with = "sequence")]
    DebugGetRawHeader(BlockId),

    /// geth's `debug_getRawBlock` endpoint.
    #[serde(rename = "debug_getRawBlock", with = "sequence")]
    DebugGetRawBlock(BlockId),

    /// geth's `debug_clearTxpool` endpoint
    #[serde(rename = "debug_clearTxpool", with = "empty_params")]
    DebugClearTxpool(()),

    /// geth's `debug_traceTransaction`  endpoint
    #[serde(rename = "debug_traceTransaction")]
    DebugTraceTransaction(
        B256,
        #[serde(default, deserialize_with = "null_as_default")] GethDebugTracingOptions,
    ),

    /// geth's `debug_traceCall`  endpoint
    #[serde(rename = "debug_traceCall")]
    DebugTraceCall(
        WithOtherFields<TransactionRequest>,
        #[serde(default)] Option<BlockId>,
        #[serde(default, deserialize_with = "null_as_default")] GethDebugTracingCallOptions,
    ),

    /// `debug_traceCallMany` endpoint
    #[serde(rename = "debug_traceCallMany")]
    DebugTraceCallMany(
        Vec<Bundle<WithOtherFields<TransactionRequest>>>,
        #[serde(default)] Option<StateContext>,
        #[serde(default, deserialize_with = "null_as_default")] GethDebugTracingCallOptions,
    ),

    /// reth's `debug_codeByHash` endpoint
    #[serde(rename = "debug_codeByHash")]
    DebugCodeByHash(B256, #[serde(default)] Option<BlockId>),

    /// reth's `debug_dbGet` endpoint
    #[serde(rename = "debug_dbGet", with = "sequence")]
    DebugDbGet(String),

    /// reth's `debug_getModifiedAccountsByNumber` endpoint.
    #[serde(rename = "debug_getModifiedAccountsByNumber")]
    DebugGetModifiedAccountsByNumber(u64, u64),

    /// reth's `debug_freeOSMemory` endpoint.
    #[serde(rename = "debug_freeOSMemory", with = "empty_params")]
    DebugFreeOsMemory(()),

    /// reth's `debug_accountInfoAt` endpoint.
    #[serde(rename = "debug_accountInfoAt")]
    DebugAccountInfoAt(BlockId, Index, Address),

    /// reth's `debug_executionWitness` endpoint.
    #[serde(rename = "debug_executionWitness", with = "sequence")]
    DebugExecutionWitness(BlockNumber),

    /// geth's `debug_traceBlock` endpoint.
    #[serde(rename = "debug_traceBlock")]
    DebugTraceBlock(
        Bytes,
        #[serde(default, deserialize_with = "null_as_default")] GethDebugTracingOptions,
    ),

    /// geth's `debug_traceBlockByHash` endpoint
    #[serde(rename = "debug_traceBlockByHash")]
    DebugTraceBlockByHash(
        B256,
        #[serde(default, deserialize_with = "null_as_default")] GethDebugTracingOptions,
    ),

    /// geth's `debug_traceBlockByNumber` endpoint
    #[serde(rename = "debug_traceBlockByNumber")]
    DebugTraceBlockByNumber(
        BlockNumber,
        #[serde(default, deserialize_with = "null_as_default")] GethDebugTracingOptions,
    ),

    /// Trace call endpoint for parity's `trace_call`.
    #[serde(rename = "trace_call")]
    TraceCall(
        WithOtherFields<TransactionRequest>,
        #[serde(default)] HashSet<TraceType>,
        #[serde(default)] Option<BlockId>,
    ),

    /// Trace transaction endpoint for parity's `trace_transaction`
    #[serde(rename = "trace_transaction", with = "sequence")]
    TraceTransaction(B256),

    /// Trace transaction endpoint for parity's `trace_block`
    #[serde(
        rename = "trace_block",
        deserialize_with = "lenient_block_number::lenient_block_number_seq"
    )]
    TraceBlock(BlockNumber),

    // Return filtered traces over blocks
    #[serde(rename = "trace_filter", with = "sequence")]
    TraceFilter(TraceFilter),

    /// Trace get endpoint for parity's `trace_get`.
    #[serde(rename = "trace_get")]
    TraceGet(B256, #[serde(deserialize_with = "trace_address::deserialize")] Vec<Index>),

    /// Trace transaction endpoint for parity's `trace_replayBlockTransactions`
    #[serde(rename = "trace_replayBlockTransactions")]
    TraceReplayBlockTransactions(
        #[serde(deserialize_with = "lenient_block_number::lenient_block_number")] BlockNumber,
        HashSet<TraceType>,
    ),

    /// Trace transaction endpoint for parity's `trace_replayTransaction`.
    #[serde(rename = "trace_replayTransaction")]
    TraceReplayTransaction(B256, HashSet<TraceType>),

    /// Opcode gas trace endpoint for reth's `trace_transactionOpcodeGas`.
    #[serde(rename = "trace_transactionOpcodeGas", with = "sequence")]
    TraceTransactionOpcodeGas(B256),

    /// Opcode gas trace endpoint for reth's `trace_blockOpcodeGas`.
    #[serde(rename = "trace_blockOpcodeGas", with = "sequence")]
    TraceBlockOpcodeGas(BlockId),

    /// Trace raw transaction endpoint for parity's `trace_rawTransaction`.
    #[serde(rename = "trace_rawTransaction")]
    TraceRawTransaction(Bytes, HashSet<TraceType>, #[serde(default)] Option<BlockId>),

    /// Trace call list endpoint for parity's `trace_callMany`.
    #[serde(rename = "trace_callMany")]
    TraceCallMany(
        Vec<(WithOtherFields<TransactionRequest>, HashSet<TraceType>)>,
        #[serde(default)] Option<BlockId>,
    ),

    // Custom endpoints, they're not extracted to a separate type out of serde convenience
    /// send transactions impersonating specific account and contract addresses.
    #[serde(
        rename = "anvil_impersonateAccount",
        alias = "hardhat_impersonateAccount",
        with = "sequence"
    )]
    ImpersonateAccount(Address),
    /// Stops impersonating an account if previously set with `anvil_impersonateAccount`
    #[serde(
        rename = "anvil_stopImpersonatingAccount",
        alias = "hardhat_stopImpersonatingAccount",
        with = "sequence"
    )]
    StopImpersonatingAccount(Address),
    /// Will make every account impersonated
    #[serde(
        rename = "anvil_autoImpersonateAccount",
        alias = "hardhat_autoImpersonateAccount",
        with = "sequence"
    )]
    AutoImpersonateAccount(bool),

    /// Registers a signature/address pair for faking `ecrecover` results
    #[serde(rename = "anvil_impersonateSignature", with = "sequence")]
    ImpersonateSignature(Bytes, Address),

    /// Returns true if automatic mining is enabled, and false.
    #[serde(rename = "anvil_getAutomine", alias = "hardhat_getAutomine", with = "empty_params")]
    GetAutoMine(()),
    /// Mines a series of blocks
    #[serde(rename = "anvil_mine", alias = "hardhat_mine")]
    Mine(
        /// Number of blocks to mine, if not set `1` block is mined
        #[serde(default, deserialize_with = "json_rpc::opt::deserialize")]
        Option<U256>,
        /// The time interval between each block in seconds, defaults to `1` seconds
        /// The interval is applied only to blocks mined in the given method invocation, not to
        /// blocks mined afterwards. Set this to `0` to instantly mine _all_ blocks
        #[serde(default, deserialize_with = "json_rpc::opt::deserialize")]
        Option<U256>,
    ),

    /// Enables or disables, based on the single boolean argument, the automatic mining of new
    /// blocks with each new transaction submitted to the network.
    #[serde(rename = "anvil_setAutomine", alias = "evm_setAutomine", with = "sequence")]
    SetAutomine(bool),

    /// Sets the mining behavior to interval with the given interval (seconds)
    #[serde(
        rename = "anvil_setIntervalMining",
        alias = "evm_setIntervalMining",
        deserialize_with = "json_rpc::seq::deserialize"
    )]
    SetIntervalMining(u64),

    /// Gets the current mining behavior
    #[serde(rename = "anvil_getIntervalMining", with = "empty_params")]
    GetIntervalMining(()),

    /// Pauses or resumes automatic block production, keeping the block time schedule
    #[serde(rename = "anvil_setMiningPaused", with = "sequence")]
    SetMiningPaused(bool),

    /// Returns true if automatic block production is paused
    #[serde(rename = "anvil_getMiningPaused", with = "empty_params")]
    GetMiningPaused(()),

    /// Removes transactions from the pool
    #[serde(rename = "anvil_dropTransaction", alias = "hardhat_dropTransaction", with = "sequence")]
    DropTransaction(B256),

    /// Removes transactions from the pool
    #[serde(
        rename = "anvil_dropAllTransactions",
        alias = "hardhat_dropAllTransactions",
        with = "empty_params"
    )]
    DropAllTransactions(),

    /// Reset the fork to a fresh forked state, and optionally update the fork config
    #[serde(rename = "anvil_reset", alias = "hardhat_reset")]
    Reset(#[serde(default)] Option<Params<Option<Forking>>>),

    /// Sets the backend rpc url
    #[serde(rename = "anvil_setRpcUrl", with = "sequence")]
    SetRpcUrl(String),

    /// Modifies the balance of an account.
    #[serde(
        rename = "anvil_setBalance",
        alias = "hardhat_setBalance",
        alias = "tenderly_setBalance"
    )]
    SetBalance(Address, #[serde(deserialize_with = "json_rpc::deserialize")] U256),

    /// Increases the balance of an account.
    #[serde(
        rename = "anvil_addBalance",
        alias = "hardhat_addBalance",
        alias = "tenderly_addBalance"
    )]
    AddBalance(Address, #[serde(deserialize_with = "json_rpc::deserialize")] U256),

    /// Modifies the ERC20 balance of an account.
    #[serde(
        rename = "anvil_dealERC20",
        alias = "hardhat_dealERC20",
        alias = "anvil_setERC20Balance"
    )]
    DealERC20(Address, Address, #[serde(deserialize_with = "json_rpc::deserialize")] U256),

    /// Modifies the TIP-20 balance of an account.
    #[serde(rename = "anvil_dealTIP20")]
    DealTIP20(Address, Address, #[serde(deserialize_with = "json_rpc::deserialize")] U256),

    /// Sets the ERC20 allowance for a spender
    #[serde(rename = "anvil_setERC20Allowance")]
    SetERC20Allowance(
        Address,
        Address,
        Address,
        #[serde(deserialize_with = "json_rpc::deserialize")] U256,
    ),

    /// Sets the code of a contract
    #[serde(rename = "anvil_setCode", alias = "hardhat_setCode")]
    SetCode(Address, Bytes),

    /// Sets the nonce of an address
    #[serde(rename = "anvil_setNonce", alias = "hardhat_setNonce", alias = "evm_setAccountNonce")]
    SetNonce(Address, #[serde(deserialize_with = "json_rpc::deserialize")] U256),

    /// Writes a single slot of the account's storage
    #[serde(rename = "anvil_setStorageAt", alias = "hardhat_setStorageAt")]
    SetStorageAt(
        Address,
        /// slot
        U256,
        /// value
        B256,
    ),

    /// Sets the coinbase address
    #[serde(rename = "anvil_setCoinbase", alias = "hardhat_setCoinbase", with = "sequence")]
    SetCoinbase(Address),

    /// Sets the `prevrandao` value of the next block
    #[serde(
        rename = "anvil_setNextBlockPrevRandao",
        alias = "hardhat_setPrevRandao",
        alias = "anvil_setPrevRandao",
        with = "sequence"
    )]
    SetNextBlockPrevRandao(B256),

    /// Sets the parent beacon block root of the next block
    #[serde(rename = "anvil_setNextBlockParentBeaconBlockRoot", with = "sequence")]
    SetNextBlockParentBeaconBlockRoot(B256),

    /// Sets the chain id
    #[serde(rename = "anvil_setChainId", deserialize_with = "json_rpc::seq::deserialize")]
    SetChainId(u64),

    /// Enable or disable logging
    #[serde(
        rename = "anvil_setLoggingEnabled",
        alias = "hardhat_setLoggingEnabled",
        with = "sequence"
    )]
    SetLogging(bool),

    /// Set the minimum gas price for the node
    #[serde(
        rename = "anvil_setMinGasPrice",
        alias = "hardhat_setMinGasPrice",
        deserialize_with = "json_rpc::seq::deserialize"
    )]
    SetMinGasPrice(U256),

    /// Sets the base fee of the next block
    #[serde(
        rename = "anvil_setNextBlockBaseFeePerGas",
        alias = "hardhat_setNextBlockBaseFeePerGas",
        deserialize_with = "json_rpc::seq::deserialize"
    )]
    SetNextBlockBaseFeePerGas(U256),

    /// Sets the specific timestamp
    /// Accepts timestamp (Unix epoch) with millisecond precision and returns the number of seconds
    /// between the given timestamp and the current time.
    #[serde(
        rename = "anvil_setTime",
        alias = "evm_setTime",
        deserialize_with = "json_rpc::seq::deserialize"
    )]
    EvmSetTime(U256),

    /// Serializes the current state (including contracts code, contract's storage, accounts
    /// properties, etc.) into a saveable data blob
    #[serde(rename = "anvil_dumpState", alias = "hardhat_dumpState")]
    DumpState(#[serde(default)] Option<Params<Option<bool>>>),

    /// Adds state previously dumped with `DumpState` to the current chain
    #[serde(rename = "anvil_loadState", alias = "hardhat_loadState", with = "sequence")]
    LoadState(Bytes),

    /// Retrieves the Anvil node configuration params
    #[serde(rename = "anvil_nodeInfo", with = "empty_params")]
    NodeInfo(()),

    /// Retrieves the Anvil node metadata.
    #[serde(rename = "anvil_metadata", alias = "hardhat_metadata", with = "empty_params")]
    AnvilMetadata(()),

    // Ganache compatible calls
    /// Snapshot the state of the blockchain at the current block.
    ///
    /// Ref <https://github.com/trufflesuite/ganache/blob/ef1858d5d6f27e4baeb75cccd57fb3dc77a45ae8/src/chains/ethereum/ethereum/RPC-METHODS.md#evm_snapshot>
    #[serde(rename = "anvil_snapshot", alias = "evm_snapshot", with = "empty_params")]
    EvmSnapshot(()),

    /// Revert the state of the blockchain to a previous snapshot.
    /// Takes a single parameter, which is the snapshot id to revert to.
    ///
    /// Ref <https://github.com/trufflesuite/ganache/blob/ef1858d5d6f27e4baeb75cccd57fb3dc77a45ae8/src/chains/ethereum/ethereum/RPC-METHODS.md#evm_revert>
    #[serde(
        rename = "anvil_revert",
        alias = "evm_revert",
        deserialize_with = "json_rpc::seq::deserialize"
    )]
    EvmRevert(U256),

    /// Jump forward in time by the given amount of time, in seconds.
    #[serde(
        rename = "anvil_increaseTime",
        alias = "evm_increaseTime",
        deserialize_with = "json_rpc::seq::deserialize"
    )]
    EvmIncreaseTime(U256),

    /// Similar to `evm_increaseTime` but takes the exact timestamp that you want in the next block
    #[serde(
        rename = "anvil_setNextBlockTimestamp",
        alias = "evm_setNextBlockTimestamp",
        deserialize_with = "json_rpc::seq::deserialize"
    )]
    EvmSetNextBlockTimeStamp(U256),

    /// Set the exact gas limit that you want in the next block
    #[serde(
        rename = "anvil_setBlockGasLimit",
        alias = "evm_setBlockGasLimit",
        deserialize_with = "json_rpc::seq::deserialize"
    )]
    EvmSetBlockGasLimit(U256),

    /// Similar to `evm_increaseTime` but takes sets a block timestamp `interval`.
    ///
    /// The timestamp of the next block will be computed as `lastBlock_timestamp + interval`.
    #[serde(
        rename = "anvil_setBlockTimestampInterval",
        deserialize_with = "json_rpc::seq::deserialize"
    )]
    EvmSetBlockTimeStampInterval(u64),

    /// Removes a `anvil_setBlockTimestampInterval` if it exists
    #[serde(rename = "anvil_removeBlockTimestampInterval", with = "empty_params")]
    EvmRemoveBlockTimeStampInterval(()),

    /// Mine a single block
    #[serde(rename = "evm_mine")]
    EvmMine(#[serde(default)] Option<Params<Option<MineOptions>>>),

    /// Mine a single block and return detailed data
    ///
    /// This behaves exactly as `EvmMine` but returns different output, for compatibility reasons
    /// this is a separate call since `evm_mine` is not an anvil original.
    #[serde(rename = "anvil_mine_detailed", alias = "evm_mine_detailed")]
    EvmMineDetailed(#[serde(default)] Option<Params<Option<MineOptions>>>),

    /// Execute a transaction regardless of signature status
    #[serde(rename = "eth_sendUnsignedTransaction", with = "sequence")]
    EthSendUnsignedTransaction(Box<WithOtherFields<TransactionRequest>>),

    /// Returns the number of transactions currently pending for inclusion in the next block(s), as
    /// well as the ones that are being scheduled for future execution only.
    /// Ref: <https://geth.ethereum.org/docs/rpc/ns-txpool#txpool_status>
    #[serde(rename = "txpool_status", with = "empty_params")]
    TxPoolStatus(()),

    /// Returns a summary of all the transactions currently pending for inclusion in the next
    /// block(s), as well as the ones that are being scheduled for future execution only.
    /// Ref: <https://geth.ethereum.org/docs/rpc/ns-txpool#txpool_inspect>
    #[serde(rename = "txpool_inspect", with = "empty_params")]
    TxPoolInspect(()),

    /// Returns the details of all transactions currently pending for inclusion in the next
    /// block(s), as well as the ones that are being scheduled for future execution only.
    /// Ref: <https://geth.ethereum.org/docs/rpc/ns-txpool#txpool_content>
    #[serde(rename = "txpool_content", with = "empty_params")]
    TxPoolContent(()),

    /// Returns the details of all transactions currently pending for inclusion in the next
    /// block(s), as well as the ones that are being scheduled for future execution only, filtered
    /// by sender.
    /// Ref: <https://geth.ethereum.org/docs/rpc/ns-txpool#txpool_contentFrom>
    #[serde(rename = "txpool_contentFrom", with = "sequence")]
    TxPoolContentFrom(Address),

    /// Otterscan's `ots_getApiLevel` endpoint
    /// Otterscan currently requires this endpoint, even though it's not part of the ots_*
    /// <https://github.com/otterscan/otterscan/blob/071d8c55202badf01804f6f8d53ef9311d4a9e47/src/useProvider.ts#L71>
    /// Related upstream issue: <https://github.com/otterscan/otterscan/issues/1081>
    #[serde(rename = "erigon_getHeaderByNumber")]
    ErigonGetHeaderByNumber(
        #[serde(deserialize_with = "lenient_block_number::lenient_block_number_seq")] BlockNumber,
    ),

    /// Otterscan's `ots_getApiLevel` endpoint
    /// Used as a simple API versioning scheme for the ots_* namespace
    #[serde(rename = "ots_getApiLevel", with = "empty_params")]
    OtsGetApiLevel(()),

    /// Otterscan's `ots_getInternalOperations` endpoint
    /// Traces internal ETH transfers, contracts creation (CREATE/CREATE2) and self-destructs for a
    /// certain transaction.
    #[serde(rename = "ots_getInternalOperations", with = "sequence")]
    OtsGetInternalOperations(B256),

    /// Otterscan's `ots_hasCode` endpoint
    /// Check if an ETH address contains code at a certain block number.
    #[serde(rename = "ots_hasCode")]
    OtsHasCode(
        Address,
        #[serde(
            deserialize_with = "lenient_block_number::lenient_block_number_or_default",
            default
        )]
        BlockNumber,
    ),

    /// Otterscan's `ots_traceTransaction` endpoint
    /// Trace a transaction and generate a trace call tree.
    #[serde(rename = "ots_traceTransaction", with = "sequence")]
    OtsTraceTransaction(B256),

    /// Otterscan's `ots_getTransactionError` endpoint
    /// Given a transaction hash, returns its raw revert reason.
    #[serde(rename = "ots_getTransactionError", with = "sequence")]
    OtsGetTransactionError(B256),

    /// Otterscan's `ots_getBlockDetails` endpoint
    /// Given a block number, return its data. Similar to the standard eth_getBlockByNumber/Hash
    /// method, but can be optimized by excluding unnecessary data such as transactions and
    /// logBloom
    #[serde(rename = "ots_getBlockDetails")]
    OtsGetBlockDetails(
        #[serde(deserialize_with = "lenient_block_number::lenient_block_number_seq", default)]
        BlockNumber,
    ),

    /// Otterscan's `ots_getBlockDetails` endpoint
    /// Same as `ots_getBlockDetails`, but receiving a block hash instead of number
    #[serde(rename = "ots_getBlockDetailsByHash", with = "sequence")]
    OtsGetBlockDetailsByHash(B256),

    /// Otterscan's `ots_getBlockTransactions` endpoint
    /// Gets paginated transaction data for a certain block. Return data is similar to
    /// eth_getBlockBy* + eth_getTransactionReceipt.
    #[serde(rename = "ots_getBlockTransactions")]
    OtsGetBlockTransactions(u64, usize, usize),

    /// Otterscan's `ots_searchTransactionsBefore` endpoint
    /// Address history navigation. searches backwards from certain point in time.
    #[serde(rename = "ots_searchTransactionsBefore")]
    OtsSearchTransactionsBefore(Address, u64, usize),

    /// Otterscan's `ots_searchTransactionsAfter` endpoint
    /// Address history navigation. searches forward from certain point in time.
    #[serde(rename = "ots_searchTransactionsAfter")]
    OtsSearchTransactionsAfter(Address, u64, usize),

    /// Otterscan's `ots_getTransactionBySenderAndNonce` endpoint
    /// Given a sender address and a nonce, returns the tx hash or null if not found. It returns
    /// only the tx hash on success, you can use the standard eth_getTransactionByHash after that
    /// to get the full transaction data.
    #[serde(rename = "ots_getTransactionBySenderAndNonce")]
    OtsGetTransactionBySenderAndNonce(
        Address,
        #[serde(deserialize_with = "json_rpc::deserialize")] U256,
    ),

    /// Returns the transaction by sender and nonce
    /// Returns the full transaction data.
    #[serde(rename = "eth_getTransactionBySenderAndNonce")]
    EthGetTransactionBySenderAndNonce(
        Address,
        #[serde(deserialize_with = "json_rpc::deserialize")] U256,
    ),

    /// Otterscan's `ots_getTransactionBySenderAndNonce` endpoint
    /// Given an ETH contract address, returns the tx hash and the direct address who created the
    /// contract.
    #[serde(rename = "ots_getContractCreator", with = "sequence")]
    OtsGetContractCreator(Address),

    /// Removes transactions from the pool by sender origin.
    #[serde(rename = "anvil_removePoolTransactions", with = "sequence")]
    RemovePoolTransactions(Address),

    /// Reorg the chain
    #[serde(rename = "anvil_reorg")]
    Reorg(ReorgOptions),

    /// Rollback the chain
    #[serde(rename = "anvil_rollback", deserialize_with = "deserialize_u64_seq_opt")]
    Rollback(Option<u64>),

    /// Sets the fee token for a user (Tempo-only)
    #[serde(rename = "anvil_setFeeToken")]
    SetFeeToken(Address, Address),

    /// Sets the fee token for a validator (Tempo-only)
    #[serde(rename = "anvil_setValidatorFeeToken")]
    SetValidatorFeeToken(Address, Address),

    /// Mints FeeAMM liquidity for a token pair (Tempo-only)
    #[serde(rename = "anvil_setFeeAmmLiquidity")]
    SetFeeAmmLiquidity(
        /// user_token
        Address,
        /// validator_token
        Address,
        /// amount
        #[serde(deserialize_with = "json_rpc::deserialize")]
        U256,
    ),

    /// Returns a Tempo finalization certificate and its native block.
    #[serde(rename = "consensus_getFinalization", with = "sequence")]
    ConsensusGetFinalization(TempoConsensusQuery),

    /// Returns the latest local Tempo consensus state.
    #[serde(rename = "consensus_getLatest", with = "empty_params")]
    ConsensusGetLatest(()),

    /// Returns the public development consensus identity (Tempo-only).
    #[serde(rename = "anvil_tempoConsensusIdentity", with = "empty_params")]
    TempoConsensusIdentity(()),

    /// Schedules a new development consensus identity (Tempo-only).
    #[serde(rename = "anvil_tempoRotateConsensusIdentity", with = "empty_params")]
    TempoRotateConsensusIdentity(()),

    /// Creates a native TIP-20 token at a chosen address (Tempo-only).
    #[serde(rename = "anvil_tempoCreateToken", with = "sequence")]
    TempoCreateToken(TempoCreateTokenRequest),

    /// Returns the Tempo fork schedule and the active fork, like a Tempo node (Tempo-only).
    #[serde(rename = "tempo_forkSchedule", with = "empty_params")]
    TempoForkSchedule(()),

    /// Mints Tempo's fee tokens to an address, like the testnet faucet (Tempo-only).
    #[serde(rename = "tempo_fundAddress", with = "sequence")]
    TempoFundAddress(Address),

    /// Simulates like `eth_simulateV1` and adds the metadata of the TIP-20 tokens involved
    /// (Tempo-only).
    #[serde(rename = "tempo_simulateV1")]
    TempoSimulateV1(
        SimulatePayload<WithOtherFields<TransactionRequest>>,
        #[serde(default)] Option<BlockId>,
    ),
}

/// Native Tempo consensus selector: `"latest"` or `{"height": N}` with a numeric height.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum TempoConsensusQuery {
    /// The latest locally certified block.
    Latest,
    /// A specific block height.
    Height(u64),
}

/// Represents ethereum JSON-RPC API
#[derive(Clone, Debug, PartialEq, Eq, serde::Deserialize)]
#[serde(tag = "method", content = "params")]
pub enum EthPubSub {
    /// Subscribe to an eth subscription
    #[serde(rename = "eth_subscribe")]
    EthSubscribe(SubscriptionKind, #[serde(default)] Box<SubscriptionParams>),

    /// Cancels a subscription on the current connection.
    #[serde(rename = "eth_unsubscribe", with = "sequence")]
    EthUnSubscribe(SubscriptionId),

    /// Subscribes to locally finalized Tempo blocks.
    #[serde(rename = "consensus_subscribe", with = "empty_params")]
    ConsensusSubscribe(()),

    /// Alias for `eth_unsubscribe`.
    #[serde(rename = "consensus_unsubscribe", with = "sequence")]
    ConsensusUnsubscribe(SubscriptionId),
}

/// Container type for either a request or a pub sub
#[derive(Clone, Debug)]
pub enum EthRpcCall {
    Request(Box<EthRequest>),
    PubSub(EthPubSub),
}

impl<'de> serde::Deserialize<'de> for EthRpcCall {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let value = serde_json::Value::deserialize(deserializer)?;
        match value.get("method").and_then(serde_json::Value::as_str) {
            Some("consensus_subscribe") if value.get("params").is_none() => {
                Ok(Self::PubSub(EthPubSub::ConsensusSubscribe(())))
            }
            Some(
                "eth_subscribe"
                | "eth_unsubscribe"
                | "consensus_subscribe"
                | "consensus_unsubscribe",
            ) => serde_json::from_value(value)
                .map(Self::PubSub)
                .map_err(<D::Error as serde::de::Error>::custom),
            _ => serde_json::from_value(value)
                .map(Box::new)
                .map(Self::Request)
                .map_err(<D::Error as serde::de::Error>::custom),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_web3_client_version() {
        let s = r#"{"method": "web3_clientVersion", "params":[]}"#;
        let value: serde_json::Value = serde_json::from_str(s).unwrap();
        let _req = serde_json::from_value::<EthRequest>(value).unwrap();
    }

    #[test]
    fn test_web3_sha3() {
        let s = r#"{"method": "web3_sha3", "params":["0x68656c6c6f20776f726c64"]}"#;
        let value: serde_json::Value = serde_json::from_str(s).unwrap();
        let _req = serde_json::from_value::<EthRequest>(value).unwrap();
    }

    #[test]
    fn unknown_rpc_call_preserves_method_error() {
        let err = serde_json::from_str::<EthRpcCall>(r#"{"method":"no_such_method","params":[]}"#)
            .unwrap_err();

        assert!(err.to_string().contains("unknown variant"));
    }

    #[test]
    fn test_eth_accounts() {
        let s = r#"{"method": "eth_accounts", "params":[]}"#;
        let value: serde_json::Value = serde_json::from_str(s).unwrap();
        let _req = serde_json::from_value::<EthRequest>(value).unwrap();
    }

    #[test]
    fn test_eth_network_id() {
        let s = r#"{"method": "eth_networkId", "params":[]}"#;
        let value: serde_json::Value = serde_json::from_str(s).unwrap();
        let _req = serde_json::from_value::<EthRequest>(value).unwrap();
    }

    #[test]
    fn test_eth_get_proof() {
        let s = r#"{"method":"eth_getProof","params":["0x7F0d15C7FAae65896648C8273B6d7E43f58Fa842",["0x56e81f171bcc55a6ff8345e692c0f86e5b48e01b996cadc001622fb5e363b421","0x0"],"latest"]}"#;
        let value: serde_json::Value = serde_json::from_str(s).unwrap();
        let _req = serde_json::from_value::<EthRequest>(value).unwrap();
    }

    #[test]
    fn test_eth_chain_id() {
        let s = r#"{"method": "eth_chainId", "params":[]}"#;
        let value: serde_json::Value = serde_json::from_str(s).unwrap();
        let _req = serde_json::from_value::<EthRequest>(value).unwrap();
    }

    #[test]
    fn test_net_listening() {
        let s = r#"{"method": "net_listening", "params":[]}"#;
        let value: serde_json::Value = serde_json::from_str(s).unwrap();
        let _req = serde_json::from_value::<EthRequest>(value).unwrap();
    }

    #[test]
    fn test_net_peer_count() {
        let s = r#"{"method": "net_peerCount", "params":[]}"#;
        let value: serde_json::Value = serde_json::from_str(s).unwrap();
        let req = serde_json::from_value::<EthRequest>(value).unwrap();
        assert!(matches!(req, EthRequest::NetPeerCount(())));
    }

    #[test]
    fn test_eth_block_number() {
        let s = r#"{"method": "eth_blockNumber", "params":[]}"#;
        let value: serde_json::Value = serde_json::from_str(s).unwrap();
        let _req = serde_json::from_value::<EthRequest>(value).unwrap();
    }

    #[test]
    fn test_eth_pending_transactions() {
        let s = r#"{"method": "eth_pendingTransactions", "params":[]}"#;
        let value: serde_json::Value = serde_json::from_str(s).unwrap();
        let _req = serde_json::from_value::<EthRequest>(value).unwrap();
    }

    #[test]
    fn test_eth_create_access_list_with_state_override() {
        let s = r#"{"method":"eth_createAccessList","params":[{"to":"0x0000000000000000000000000000000000000001"},"latest",{"0x0000000000000000000000000000000000000001":{"code":"0x60005400"}}]}"#;
        let value: serde_json::Value = serde_json::from_str(s).unwrap();
        let _req = serde_json::from_value::<EthRequest>(value).unwrap();
    }

    #[test]
    fn test_eth_get_header_by_hash() {
        let s = r#"{"method": "eth_getHeaderByHash", "params":["0x12e65af7b09d4e08ec0a7786ee606b1b6b710d3f9c39f73d7e065527e0e839d3"]}"#;
        let value: serde_json::Value = serde_json::from_str(s).unwrap();
        let _req = serde_json::from_value::<EthRequest>(value).unwrap();
    }

    #[test]
    fn test_txpool_content_from() {
        let address = "0x7F0d15C7FAae65896648C8273B6d7E43f58Fa842";
        let s = format!(r#"{{"method": "txpool_contentFrom", "params":["{address}"]}}"#);
        let value: serde_json::Value = serde_json::from_str(&s).unwrap();
        let req = serde_json::from_value::<EthRequest>(value).unwrap();
        match req {
            EthRequest::TxPoolContentFrom(from) => {
                assert_eq!(from, address.parse::<Address>().unwrap());
            }
            _ => unreachable!(),
        }
    }

    #[test]
    fn test_eth_get_header_by_number() {
        let s = r#"{"method": "eth_getHeaderByNumber", "params":["latest"]}"#;
        let value: serde_json::Value = serde_json::from_str(s).unwrap();
        let _req = serde_json::from_value::<EthRequest>(value).unwrap();
    }

    #[test]
    fn test_eth_max_priority_fee() {
        let s = r#"{"method": "eth_maxPriorityFeePerGas", "params":[]}"#;
        let value: serde_json::Value = serde_json::from_str(s).unwrap();
        let _req = serde_json::from_value::<EthRequest>(value).unwrap();
    }

    #[test]
    fn test_eth_send_raw_transaction_sync() {
        let s = r#"{"method": "eth_sendRawTransactionSync", "params":["0xdeadbeef"]}"#;
        let value: serde_json::Value = serde_json::from_str(s).unwrap();
        let req = serde_json::from_value::<EthRequest>(value).unwrap();
        match req {
            EthRequest::EthSendRawTransactionSync(tx, timeout) => {
                assert_eq!(tx, Bytes::from_static(&[0xde, 0xad, 0xbe, 0xef]));
                assert_eq!(timeout, None);
            }
            _ => unreachable!(),
        }

        let s = r#"{"method": "eth_sendRawTransactionSync", "params":["0xdeadbeef", null]}"#;
        let value: serde_json::Value = serde_json::from_str(s).unwrap();
        let req = serde_json::from_value::<EthRequest>(value).unwrap();
        match req {
            EthRequest::EthSendRawTransactionSync(tx, timeout) => {
                assert_eq!(tx, Bytes::from_static(&[0xde, 0xad, 0xbe, 0xef]));
                assert_eq!(timeout, None);
            }
            _ => unreachable!(),
        }

        let s = r#"{"method": "eth_sendRawTransactionSync", "params":["0xdeadbeef", 1]}"#;
        let value: serde_json::Value = serde_json::from_str(s).unwrap();
        let req = serde_json::from_value::<EthRequest>(value).unwrap();
        match req {
            EthRequest::EthSendRawTransactionSync(tx, timeout) => {
                assert_eq!(tx, Bytes::from_static(&[0xde, 0xad, 0xbe, 0xef]));
                assert_eq!(timeout, Some(1));
            }
            _ => unreachable!(),
        }
    }

    #[test]
    fn test_eth_base_fee() {
        let s = r#"{"method": "eth_baseFee", "params":[]}"#;
        let value: serde_json::Value = serde_json::from_str(s).unwrap();
        let _req = serde_json::from_value::<EthRequest>(value).unwrap();
    }

    #[test]
    fn test_eth_syncing() {
        let s = r#"{"method": "eth_syncing", "params":[]}"#;
        let value: serde_json::Value = serde_json::from_str(s).unwrap();
        let _req = serde_json::from_value::<EthRequest>(value).unwrap();
    }

    #[test]
    fn test_custom_impersonate_account() {
        let s = r#"{"method": "anvil_impersonateAccount", "params":
["0xd84de507f3fada7df80908082d3239466db55a71"]}"#;
        let value: serde_json::Value = serde_json::from_str(s).unwrap();
        let _req = serde_json::from_value::<EthRequest>(value).unwrap();
    }

    #[test]
    fn test_custom_stop_impersonate_account() {
        let s = r#"{"method": "anvil_stopImpersonatingAccount",  "params":
["0x364d6D0333432C3Ac016Ca832fb8594A8cE43Ca6"]}"#;
        let value: serde_json::Value = serde_json::from_str(s).unwrap();
        let _req = serde_json::from_value::<EthRequest>(value).unwrap();
    }

    #[test]
    fn test_custom_auto_impersonate_account() {
        let s = r#"{"method": "anvil_autoImpersonateAccount",  "params": [true]}"#;
        let value: serde_json::Value = serde_json::from_str(s).unwrap();
        let _req = serde_json::from_value::<EthRequest>(value).unwrap();
    }

    #[test]
    fn test_custom_get_automine() {
        let s = r#"{"method": "anvil_getAutomine", "params": []}"#;
        let value: serde_json::Value = serde_json::from_str(s).unwrap();
        let _req = serde_json::from_value::<EthRequest>(value).unwrap();
    }

    #[test]
    fn test_custom_get_last_block_wall_time() {
        let s = r#"{"method": "anvil_getLastBlockWallTime", "params": []}"#;
        let value: serde_json::Value = serde_json::from_str(s).unwrap();
        assert!(matches!(
            serde_json::from_value::<EthRequest>(value).unwrap(),
            EthRequest::GetLastBlockWallTime(())
        ));
    }

    #[test]
    fn test_custom_mine() {
        let s = r#"{"method": "anvil_mine", "params": []}"#;
        let value: serde_json::Value = serde_json::from_str(s).unwrap();
        let req = serde_json::from_value::<EthRequest>(value).unwrap();
        match req {
            EthRequest::Mine(num, time) => {
                assert!(num.is_none());
                assert!(time.is_none());
            }
            _ => unreachable!(),
        }
        let s = r#"{"method": "anvil_mine", "params":
["0xd84de507f3fada7df80908082d3239466db55a71"]}"#;
        let value: serde_json::Value = serde_json::from_str(s).unwrap();
        let req = serde_json::from_value::<EthRequest>(value).unwrap();
        match req {
            EthRequest::Mine(num, time) => {
                assert!(num.is_some());
                assert!(time.is_none());
            }
            _ => unreachable!(),
        }
        let s = r#"{"method": "anvil_mine", "params": ["0xd84de507f3fada7df80908082d3239466db55a71", "0xd84de507f3fada7df80908082d3239466db55a71"]}"#;
        let value: serde_json::Value = serde_json::from_str(s).unwrap();
        let req = serde_json::from_value::<EthRequest>(value).unwrap();
        match req {
            EthRequest::Mine(num, time) => {
                assert!(num.is_some());
                assert!(time.is_some());
            }
            _ => unreachable!(),
        }
    }

    #[test]
    fn test_custom_auto_mine() {
        let s = r#"{"method": "anvil_setAutomine", "params": [false]}"#;
        let value: serde_json::Value = serde_json::from_str(s).unwrap();
        let _req = serde_json::from_value::<EthRequest>(value).unwrap();
        let s = r#"{"method": "evm_setAutomine", "params": [false]}"#;
        let value: serde_json::Value = serde_json::from_str(s).unwrap();
        let _req = serde_json::from_value::<EthRequest>(value).unwrap();
    }

    #[test]
    fn test_custom_interval_mining() {
        let s = r#"{"method": "anvil_setIntervalMining", "params": [100]}"#;
        let value: serde_json::Value = serde_json::from_str(s).unwrap();
        let _req = serde_json::from_value::<EthRequest>(value).unwrap();
        let s = r#"{"method": "evm_setIntervalMining", "params": [100]}"#;
        let value: serde_json::Value = serde_json::from_str(s).unwrap();
        let _req = serde_json::from_value::<EthRequest>(value).unwrap();
    }

    #[test]
    fn test_set_mining_paused() {
        let s = r#"{"method": "anvil_setMiningPaused", "params": [true]}"#;
        let value: serde_json::Value = serde_json::from_str(s).unwrap();
        let req = serde_json::from_value::<EthRequest>(value).unwrap();
        assert!(matches!(req, EthRequest::SetMiningPaused(true)));
    }

    #[test]
    fn test_get_mining_paused() {
        let s = r#"{"method": "anvil_getMiningPaused", "params": []}"#;
        let value: serde_json::Value = serde_json::from_str(s).unwrap();
        let req = serde_json::from_value::<EthRequest>(value).unwrap();
        assert!(matches!(req, EthRequest::GetMiningPaused(())));
    }

    #[test]
    fn test_numeric_params_accept_hex_and_decimal_strings() {
        // Standard JSON-RPC clients (web3.js / ethers / viem) encode numeric params as hex
        // strings. These methods keep their internal `u64` types, but use a U64-aware
        // deserializer for RPC params.
        let parse = |s: &str| {
            let value: serde_json::Value = serde_json::from_str(s).unwrap();
            serde_json::from_value::<EthRequest>(value)
        };

        match parse(r#"{"method": "anvil_setIntervalMining", "params": [100]}"#).unwrap() {
            EthRequest::SetIntervalMining(interval) => assert_eq!(interval, 100),
            req => panic!("unexpected request: {req:?}"),
        }
        match parse(r#"{"method": "anvil_setIntervalMining", "params": 100}"#).unwrap() {
            EthRequest::SetIntervalMining(interval) => assert_eq!(interval, 100),
            req => panic!("unexpected request: {req:?}"),
        }
        match parse(r#"{"method": "anvil_setIntervalMining", "params": ["0x64"]}"#).unwrap() {
            EthRequest::SetIntervalMining(interval) => assert_eq!(interval, 100),
            req => panic!("unexpected request: {req:?}"),
        }
        match parse(r#"{"method": "anvil_setIntervalMining", "params": "0x64"}"#).unwrap() {
            EthRequest::SetIntervalMining(interval) => assert_eq!(interval, 100),
            req => panic!("unexpected request: {req:?}"),
        }
        match parse(r#"{"method": "anvil_setIntervalMining", "params": ["100"]}"#).unwrap() {
            EthRequest::SetIntervalMining(interval) => assert_eq!(interval, 100),
            req => panic!("unexpected request: {req:?}"),
        }
        match parse(r#"{"method": "anvil_setIntervalMining", "params": "100"}"#).unwrap() {
            EthRequest::SetIntervalMining(interval) => assert_eq!(interval, 100),
            req => panic!("unexpected request: {req:?}"),
        }
        match parse(r#"{"method": "anvil_setChainId", "params": ["0x539"]}"#).unwrap() {
            EthRequest::SetChainId(chain_id) => assert_eq!(chain_id, 1337),
            req => panic!("unexpected request: {req:?}"),
        }
        match parse(r#"{"method": "anvil_setBlockTimestampInterval", "params": ["0xa"]}"#).unwrap()
        {
            EthRequest::EvmSetBlockTimeStampInterval(interval) => assert_eq!(interval, 10),
            req => panic!("unexpected request: {req:?}"),
        }
        match parse(r#"{"method": "anvil_rollback", "params": ["0x5"]}"#).unwrap() {
            EthRequest::Rollback(depth) => assert_eq!(depth, Some(5)),
            req => panic!("unexpected request: {req:?}"),
        }
        match parse(r#"{"method": "anvil_rollback", "params": []}"#).unwrap() {
            EthRequest::Rollback(depth) => assert_eq!(depth, None),
            req => panic!("unexpected request: {req:?}"),
        }
        match parse(r#"{"method": "anvil_rollback", "params": [null]}"#).unwrap() {
            EthRequest::Rollback(depth) => assert_eq!(depth, None),
            req => panic!("unexpected request: {req:?}"),
        }
        // Like other u64 params, rollback rejects negative zero.
        assert!(parse(r#"{"method": "anvil_rollback", "params": [-0]}"#).is_err());

        assert!(
            parse(r#"{"method": "anvil_setIntervalMining", "params": ["0x10000000000000000"]}"#)
                .is_err()
        );
        assert!(parse(r#"{"method": "anvil_setIntervalMining", "params": []}"#).is_err());
        assert!(parse(r#"{"method": "anvil_setIntervalMining", "params": [1, 2]}"#).is_err());
        assert!(parse(r#"{"method": "anvil_setIntervalMining", "params": null}"#).is_err());
    }

    #[test]
    fn test_u256_params_accept_json_numbers_above_u64() {
        let parse = |s: &str| {
            let value: serde_json::Value = serde_json::from_str(s).unwrap();
            serde_json::from_value::<EthRequest>(value)
        };

        // JSON integers above `u64::MAX` reach the deserializer as `u128` from a `Value`.
        match parse(
            r#"{"method": "anvil_setBalance", "params": ["0x00000000000000000000000000000000000000aa", 20000000000000000000]}"#,
        )
        .unwrap()
        {
            EthRequest::SetBalance(_, balance) => {
                assert_eq!(balance, U256::from(20_000_000_000_000_000_000u128))
            }
            req => panic!("unexpected request: {req:?}"),
        }
        match parse(r#"{"method": "anvil_setMinGasPrice", "params": [20000000000000000000]}"#)
            .unwrap()
        {
            EthRequest::SetMinGasPrice(price) => {
                assert_eq!(price, U256::from(20_000_000_000_000_000_000u128))
            }
            req => panic!("unexpected request: {req:?}"),
        }
    }

    #[test]
    fn test_custom_drop_tx() {
        let s = r#"{"method": "anvil_dropTransaction", "params":
["0x4a3b0fce2cb9707b0baa68640cf2fe858c8bb4121b2a8cb904ff369d38a560ff"]}"#;
        let value: serde_json::Value = serde_json::from_str(s).unwrap();
        let _req = serde_json::from_value::<EthRequest>(value).unwrap();
    }

    #[test]
    fn test_custom_reset() {
        let s = r#"{"method": "anvil_reset", "params": [{"forking": {"jsonRpcUrl": "https://ethereumpublicnode.com",
        "blockNumber": "18441649"
      }
    }]}"#;
        let value: serde_json::Value = serde_json::from_str(s).unwrap();
        let req = serde_json::from_value::<EthRequest>(value).unwrap();
        match req {
            EthRequest::Reset(forking) => {
                let forking = forking.and_then(|f| f.params);
                assert_eq!(
                    forking,
                    Some(Forking {
                        json_rpc_url: Some("https://ethereumpublicnode.com".into()),
                        block_number: Some(18441649)
                    })
                )
            }
            _ => unreachable!(),
        }

        let s = r#"{"method": "anvil_reset", "params": [ { "forking": {
                "jsonRpcUrl": "https://eth-mainnet.alchemyapi.io/v2/<key>",
                "blockNumber": 11095000
        }}]}"#;
        let value: serde_json::Value = serde_json::from_str(s).unwrap();
        let req = serde_json::from_value::<EthRequest>(value).unwrap();
        match req {
            EthRequest::Reset(forking) => {
                let forking = forking.and_then(|f| f.params);
                assert_eq!(
                    forking,
                    Some(Forking {
                        json_rpc_url: Some(
                            "https://eth-mainnet.alchemyapi.io/v2/<key>".to_string()
                        ),
                        block_number: Some(11095000)
                    })
                )
            }
            _ => unreachable!(),
        }

        let s = r#"{"method": "anvil_reset", "params": [ { "forking": {
                "jsonRpcUrl": "https://eth-mainnet.alchemyapi.io/v2/<key>"
        }}]}"#;
        let value: serde_json::Value = serde_json::from_str(s).unwrap();
        let req = serde_json::from_value::<EthRequest>(value).unwrap();
        match req {
            EthRequest::Reset(forking) => {
                let forking = forking.and_then(|f| f.params);
                assert_eq!(
                    forking,
                    Some(Forking {
                        json_rpc_url: Some(
                            "https://eth-mainnet.alchemyapi.io/v2/<key>".to_string()
                        ),
                        block_number: None
                    })
                )
            }
            _ => unreachable!(),
        }

        let s = r#"{"method":"anvil_reset","params":[{"jsonRpcUrl": "http://localhost:8545", "blockNumber": 14000000}]}"#;
        let value: serde_json::Value = serde_json::from_str(s).unwrap();
        let req = serde_json::from_value::<EthRequest>(value).unwrap();
        match req {
            EthRequest::Reset(forking) => {
                let forking = forking.and_then(|f| f.params);
                assert_eq!(
                    forking,
                    Some(Forking {
                        json_rpc_url: Some("http://localhost:8545".to_string()),
                        block_number: Some(14000000)
                    })
                )
            }
            _ => unreachable!(),
        }

        let s = r#"{"method":"anvil_reset","params":[{ "blockNumber": 14000000}]}"#;
        let value: serde_json::Value = serde_json::from_str(s).unwrap();
        let req = serde_json::from_value::<EthRequest>(value).unwrap();
        match req {
            EthRequest::Reset(forking) => {
                let forking = forking.and_then(|f| f.params);
                assert_eq!(
                    forking,
                    Some(Forking { json_rpc_url: None, block_number: Some(14000000) })
                )
            }
            _ => unreachable!(),
        }

        let s = r#"{"method":"anvil_reset","params":[{ "blockNumber": "14000000"}]}"#;
        let value: serde_json::Value = serde_json::from_str(s).unwrap();
        let req = serde_json::from_value::<EthRequest>(value).unwrap();
        match req {
            EthRequest::Reset(forking) => {
                let forking = forking.and_then(|f| f.params);
                assert_eq!(
                    forking,
                    Some(Forking { json_rpc_url: None, block_number: Some(14000000) })
                )
            }
            _ => unreachable!(),
        }

        let s = r#"{"method":"anvil_reset","params":[{"jsonRpcUrl": "http://localhost:8545"}]}"#;
        let value: serde_json::Value = serde_json::from_str(s).unwrap();
        let req = serde_json::from_value::<EthRequest>(value).unwrap();
        match req {
            EthRequest::Reset(forking) => {
                let forking = forking.and_then(|f| f.params);
                assert_eq!(
                    forking,
                    Some(Forking {
                        json_rpc_url: Some("http://localhost:8545".to_string()),
                        block_number: None
                    })
                )
            }
            _ => unreachable!(),
        }

        let s = r#"{"method": "anvil_reset"}"#;
        let value: serde_json::Value = serde_json::from_str(s).unwrap();
        let req = serde_json::from_value::<EthRequest>(value).unwrap();
        match req {
            EthRequest::Reset(forking) => {
                assert!(forking.is_none())
            }
            _ => unreachable!(),
        }
    }

    #[test]
    fn test_custom_set_balance() {
        let s = r#"{"method": "anvil_setBalance", "params":
["0xd84de507f3fada7df80908082d3239466db55a71", "0x0"]}"#;
        let value: serde_json::Value = serde_json::from_str(s).unwrap();
        let _req = serde_json::from_value::<EthRequest>(value).unwrap();

        let s = r#"{"method": "anvil_setBalance", "params":
["0xd84de507f3fada7df80908082d3239466db55a71", 1337]}"#;
        let value: serde_json::Value = serde_json::from_str(s).unwrap();
        let _req = serde_json::from_value::<EthRequest>(value).unwrap();
    }

    #[test]
    fn test_simulate_preserves_transaction_extension_fields() {
        let value = serde_json::json!({
            "method": "eth_simulateV1",
            "params": [{
                "blockStateCalls": [{
                    "calls": [{
                        "to": "0x0000000000000000000000000000000000000001",
                        "tempoExtension": "preserved"
                    }]
                }]
            }]
        });

        let request = serde_json::from_value::<EthRequest>(value).unwrap();
        let EthRequest::EthSimulateV1(payload, _) = request else { panic!() };
        let transaction = &payload.block_state_calls[0].calls[0];

        assert_eq!(transaction.other["tempoExtension"], serde_json::json!("preserved"));
    }

    #[test]
    fn test_custom_set_code() {
        let s = r#"{"method": "anvil_setCode", "params":
["0xd84de507f3fada7df80908082d3239466db55a71", "0x0123456789abcdef"]}"#;
        let value: serde_json::Value = serde_json::from_str(s).unwrap();
        let _req = serde_json::from_value::<EthRequest>(value).unwrap();

        let s = r#"{"method": "anvil_setCode", "params":
["0xd84de507f3fada7df80908082d3239466db55a71", "0x"]}"#;
        let value: serde_json::Value = serde_json::from_str(s).unwrap();
        let _req = serde_json::from_value::<EthRequest>(value).unwrap();

        let s = r#"{"method": "anvil_setCode", "params":
["0xd84de507f3fada7df80908082d3239466db55a71", ""]}"#;
        let value: serde_json::Value = serde_json::from_str(s).unwrap();
        let _req = serde_json::from_value::<EthRequest>(value).unwrap();
    }

    #[test]
    fn test_custom_set_nonce() {
        let s = r#"{"method": "anvil_setNonce", "params":
["0xd84de507f3fada7df80908082d3239466db55a71", "0x0"]}"#;
        let value: serde_json::Value = serde_json::from_str(s).unwrap();
        let _req = serde_json::from_value::<EthRequest>(value).unwrap();
        let s = r#"{"method":
"hardhat_setNonce", "params": ["0xd84de507f3fada7df80908082d3239466db55a71", "0x0"]}"#;
        let value: serde_json::Value = serde_json::from_str(s).unwrap();
        let _req = serde_json::from_value::<EthRequest>(value).unwrap();
        let s = r#"{"method": "evm_setAccountNonce", "params":
["0xd84de507f3fada7df80908082d3239466db55a71", "0x0"]}"#;
        let value: serde_json::Value = serde_json::from_str(s).unwrap();
        let _req = serde_json::from_value::<EthRequest>(value).unwrap();
    }

    #[test]
    fn test_serde_custom_set_storage_at() {
        let s = r#"{"method": "anvil_setStorageAt", "params":
["0x295a70b2de5e3953354a6a8344e616ed314d7251", "0x0",
"0x0000000000000000000000000000000000000000000000000000000000003039"]}"#;
        let value: serde_json::Value = serde_json::from_str(s).unwrap();
        let _req = serde_json::from_value::<EthRequest>(value).unwrap();

        let s = r#"{"method": "hardhat_setStorageAt", "params":
["0xe9e7CEA3DedcA5984780Bafc599bD69ADd087D56",
"0xa6eef7e35abe7026729641147f7915573c7e97b47efa546f5f6e3230263bcb49",
"0x0000000000000000000000000000000000000000000000000000000000003039"]}"#;
        let value: serde_json::Value = serde_json::from_str(s).unwrap();
        let _req = serde_json::from_value::<EthRequest>(value).unwrap();
    }

    #[test]
    fn test_serde_custom_coinbase() {
        let s = r#"{"method": "anvil_setCoinbase", "params":
["0x295a70b2de5e3953354a6a8344e616ed314d7251"]}"#;
        let value: serde_json::Value = serde_json::from_str(s).unwrap();
        let _req = serde_json::from_value::<EthRequest>(value).unwrap();
    }

    #[test]
    fn test_serde_custom_set_next_block_prevrandao() {
        let s = r#"{"method": "anvil_setNextBlockPrevRandao", "params": ["0x1234567890abcdef1234567890abcdef1234567890abcdef1234567890abcdef"]}"#;
        let value: serde_json::Value = serde_json::from_str(s).unwrap();
        let _req = serde_json::from_value::<EthRequest>(value).unwrap();
    }

    #[test]
    fn test_serde_custom_set_prev_randao_aliases() {
        let s = r#"{"method": "hardhat_setPrevRandao", "params": ["0x1234567890abcdef1234567890abcdef1234567890abcdef1234567890abcdef"]}"#;
        let req = serde_json::from_str::<EthRequest>(s).unwrap();
        assert!(matches!(req, EthRequest::SetNextBlockPrevRandao(_)));

        let s = r#"{"method": "anvil_setPrevRandao", "params": ["1234567890abcdef1234567890abcdef1234567890abcdef1234567890abcdef"]}"#;
        let req = serde_json::from_str::<EthRequest>(s).unwrap();
        assert!(matches!(req, EthRequest::SetNextBlockPrevRandao(_)));
    }

    #[test]
    fn test_serde_custom_set_next_block_parent_beacon_block_root() {
        let s = r#"{"method": "anvil_setNextBlockParentBeaconBlockRoot", "params": ["0x1234567890abcdef1234567890abcdef1234567890abcdef1234567890abcdef"]}"#;
        let value: serde_json::Value = serde_json::from_str(s).unwrap();
        let _req = serde_json::from_value::<EthRequest>(value).unwrap();
    }

    #[test]
    fn test_serde_custom_logging() {
        let s = r#"{"method": "anvil_setLoggingEnabled", "params": [false]}"#;
        let value: serde_json::Value = serde_json::from_str(s).unwrap();
        let _req = serde_json::from_value::<EthRequest>(value).unwrap();
    }

    #[test]
    fn test_serde_custom_min_gas_price() {
        let s = r#"{"method": "anvil_setMinGasPrice", "params": ["0x0"]}"#;
        let value: serde_json::Value = serde_json::from_str(s).unwrap();
        let _req = serde_json::from_value::<EthRequest>(value).unwrap();
    }

    #[test]
    fn test_serde_custom_next_block_base_fee() {
        let s = r#"{"method": "anvil_setNextBlockBaseFeePerGas", "params": ["0x0"]}"#;
        let value: serde_json::Value = serde_json::from_str(s).unwrap();
        let _req = serde_json::from_value::<EthRequest>(value).unwrap();
    }

    #[test]
    fn test_serde_set_time() {
        let s = r#"{"method": "anvil_setTime", "params": ["0x0"]}"#;
        let value: serde_json::Value = serde_json::from_str(s).unwrap();
        let _req = serde_json::from_value::<EthRequest>(value).unwrap();

        let s = r#"{"method": "anvil_increaseTime", "params": 1}"#;
        let value: serde_json::Value = serde_json::from_str(s).unwrap();
        let _req = serde_json::from_value::<EthRequest>(value).unwrap();
    }

    #[test]
    fn test_serde_custom_dump_state() {
        let s = r#"{"method": "anvil_dumpState", "params": [true]}"#;
        let value: serde_json::Value = serde_json::from_str(s).unwrap();
        let _req = serde_json::from_value::<EthRequest>(value).unwrap();

        let s = r#"{"method": "anvil_dumpState"}"#;
        let value: serde_json::Value = serde_json::from_str(s).unwrap();
        let req = serde_json::from_value::<EthRequest>(value).unwrap();
        match req {
            EthRequest::DumpState(param) => {
                assert!(param.is_none());
            }
            _ => unreachable!(),
        }
    }

    #[test]
    fn test_serde_custom_load_state() {
        let s = r#"{"method": "anvil_loadState", "params": ["0x0001"] }"#;
        let value: serde_json::Value = serde_json::from_str(s).unwrap();
        let _req = serde_json::from_value::<EthRequest>(value).unwrap();
    }

    #[test]
    fn test_serde_custom_snapshot() {
        let s = r#"{"method": "anvil_snapshot", "params": [] }"#;
        let value: serde_json::Value = serde_json::from_str(s).unwrap();
        let _req = serde_json::from_value::<EthRequest>(value).unwrap();

        let s = r#"{"method": "evm_snapshot", "params": [] }"#;
        let value: serde_json::Value = serde_json::from_str(s).unwrap();
        let _req = serde_json::from_value::<EthRequest>(value).unwrap();
    }

    #[test]
    fn test_serde_custom_revert() {
        let s = r#"{"method": "anvil_revert", "params": ["0x0"]}"#;
        let value: serde_json::Value = serde_json::from_str(s).unwrap();
        let _req = serde_json::from_value::<EthRequest>(value).unwrap();
    }

    #[test]
    fn test_serde_custom_increase_time() {
        let s = r#"{"method": "anvil_increaseTime", "params": ["0x0"]}"#;
        let value: serde_json::Value = serde_json::from_str(s).unwrap();
        let _req = serde_json::from_value::<EthRequest>(value).unwrap();

        let s = r#"{"method": "anvil_increaseTime", "params": [1]}"#;
        let value: serde_json::Value = serde_json::from_str(s).unwrap();
        let _req = serde_json::from_value::<EthRequest>(value).unwrap();

        let s = r#"{"method": "anvil_increaseTime", "params": 1}"#;
        let value: serde_json::Value = serde_json::from_str(s).unwrap();
        let _req = serde_json::from_value::<EthRequest>(value).unwrap();

        let s = r#"{"method": "evm_increaseTime", "params": ["0x0"]}"#;
        let value: serde_json::Value = serde_json::from_str(s).unwrap();
        let _req = serde_json::from_value::<EthRequest>(value).unwrap();

        let s = r#"{"method": "evm_increaseTime", "params": [1]}"#;
        let value: serde_json::Value = serde_json::from_str(s).unwrap();
        let _req = serde_json::from_value::<EthRequest>(value).unwrap();

        let s = r#"{"method": "evm_increaseTime", "params": 1}"#;
        let value: serde_json::Value = serde_json::from_str(s).unwrap();
        let _req = serde_json::from_value::<EthRequest>(value).unwrap();
    }

    #[test]
    fn test_serde_custom_next_timestamp() {
        let s = r#"{"method": "anvil_setNextBlockTimestamp", "params": [100]}"#;
        let value: serde_json::Value = serde_json::from_str(s).unwrap();
        let _req = serde_json::from_value::<EthRequest>(value).unwrap();
        let s = r#"{"method": "evm_setNextBlockTimestamp", "params": [100]}"#;
        let value: serde_json::Value = serde_json::from_str(s).unwrap();
        let _req = serde_json::from_value::<EthRequest>(value).unwrap();
        let s = r#"{"method": "evm_setNextBlockTimestamp", "params": ["0x64e0f308"]}"#;
        let value: serde_json::Value = serde_json::from_str(s).unwrap();
        let _req = serde_json::from_value::<EthRequest>(value).unwrap();
    }

    #[test]
    fn test_serde_custom_timestamp_interval() {
        let s = r#"{"method": "anvil_setBlockTimestampInterval", "params": [100]}"#;
        let value: serde_json::Value = serde_json::from_str(s).unwrap();
        let _req = serde_json::from_value::<EthRequest>(value).unwrap();
    }

    #[test]
    fn test_serde_custom_remove_timestamp_interval() {
        let s = r#"{"method": "anvil_removeBlockTimestampInterval", "params": []}"#;
        let value: serde_json::Value = serde_json::from_str(s).unwrap();
        let _req = serde_json::from_value::<EthRequest>(value).unwrap();
    }

    #[test]
    fn test_serde_custom_evm_mine() {
        let s = r#"{"method": "evm_mine", "params": [100]}"#;
        let value: serde_json::Value = serde_json::from_str(s).unwrap();
        let _req = serde_json::from_value::<EthRequest>(value).unwrap();
        let s = r#"{"method": "evm_mine", "params": [{
            "timestamp": 100,
            "blocks": 100
        }]}"#;
        let value: serde_json::Value = serde_json::from_str(s).unwrap();
        let req = serde_json::from_value::<EthRequest>(value).unwrap();
        match req {
            EthRequest::EvmMine(params) => {
                assert_eq!(
                    params.unwrap().params.unwrap_or_default(),
                    MineOptions::Options { timestamp: Some(100), blocks: Some(100) }
                )
            }
            _ => unreachable!(),
        }

        let s = r#"{"method": "evm_mine"}"#;
        let value: serde_json::Value = serde_json::from_str(s).unwrap();
        let req = serde_json::from_value::<EthRequest>(value).unwrap();

        match req {
            EthRequest::EvmMine(params) => {
                assert!(params.is_none())
            }
            _ => unreachable!(),
        }

        let s = r#"{"method": "evm_mine", "params": []}"#;
        let value: serde_json::Value = serde_json::from_str(s).unwrap();
        let _req = serde_json::from_value::<EthRequest>(value).unwrap();
    }

    #[test]
    fn test_serde_custom_evm_mine_detailed() {
        let s = r#"{"method": "anvil_mine_detailed", "params": [100]}"#;
        let value: serde_json::Value = serde_json::from_str(s).unwrap();
        let _req = serde_json::from_value::<EthRequest>(value).unwrap();
        let s = r#"{"method": "anvil_mine_detailed", "params": [{
            "timestamp": 100,
            "blocks": 100
        }]}"#;
        let value: serde_json::Value = serde_json::from_str(s).unwrap();
        let req = serde_json::from_value::<EthRequest>(value).unwrap();
        match req {
            EthRequest::EvmMineDetailed(params) => {
                assert_eq!(
                    params.unwrap().params.unwrap_or_default(),
                    MineOptions::Options { timestamp: Some(100), blocks: Some(100) }
                )
            }
            _ => unreachable!(),
        }

        let s = r#"{"method": "evm_mine_detailed"}"#;
        let value: serde_json::Value = serde_json::from_str(s).unwrap();
        let req = serde_json::from_value::<EthRequest>(value).unwrap();

        match req {
            EthRequest::EvmMineDetailed(params) => {
                assert!(params.is_none())
            }
            _ => unreachable!(),
        }

        let s = r#"{"method": "anvil_mine_detailed", "params": []}"#;
        let value: serde_json::Value = serde_json::from_str(s).unwrap();
        let _req = serde_json::from_value::<EthRequest>(value).unwrap();
    }

    #[test]
    fn test_serde_custom_evm_mine_hex() {
        let s = r#"{"method": "evm_mine", "params": ["0x63b6ff08"]}"#;
        let value: serde_json::Value = serde_json::from_str(s).unwrap();
        let req = serde_json::from_value::<EthRequest>(value).unwrap();
        match req {
            EthRequest::EvmMine(params) => {
                assert_eq!(
                    params.unwrap().params.unwrap_or_default(),
                    MineOptions::Timestamp(Some(1672937224))
                )
            }
            _ => unreachable!(),
        }

        let s = r#"{"method": "evm_mine", "params": [{"timestamp": "0x63b6ff08"}]}"#;
        let value: serde_json::Value = serde_json::from_str(s).unwrap();
        let req = serde_json::from_value::<EthRequest>(value).unwrap();
        match req {
            EthRequest::EvmMine(params) => {
                assert_eq!(
                    params.unwrap().params.unwrap_or_default(),
                    MineOptions::Options { timestamp: Some(1672937224), blocks: None }
                )
            }
            _ => unreachable!(),
        }
    }

    #[test]
    fn test_eth_uncle_count_by_block_hash() {
        let s = r#"{"jsonrpc":"2.0","method":"eth_getUncleCountByBlockHash","params":["0x4a3b0fce2cb9707b0baa68640cf2fe858c8bb4121b2a8cb904ff369d38a560ff"]}"#;
        let value: serde_json::Value = serde_json::from_str(s).unwrap();
        let _req = serde_json::from_value::<EthRequest>(value).unwrap();
    }

    #[test]
    fn test_eth_block_tx_count_by_block_hash() {
        let s = r#"{"jsonrpc":"2.0","method":"eth_getBlockTransactionCountByHash","params":["0x4a3b0fce2cb9707b0baa68640cf2fe858c8bb4121b2a8cb904ff369d38a560ff"]}"#;
        let value: serde_json::Value = serde_json::from_str(s).unwrap();
        let _req = serde_json::from_value::<EthRequest>(value).unwrap();
    }

    #[test]
    fn test_eth_get_logs() {
        let s = r#"{"jsonrpc":"2.0","method":"eth_getLogs","params":[{"topics":["0x000000000000000000000000a94f5374fce5edbc8e2a8697c15331677e6ebf0b"]}],"id":74}"#;
        let value: serde_json::Value = serde_json::from_str(s).unwrap();
        let _req = serde_json::from_value::<EthRequest>(value).unwrap();
    }

    #[test]
    fn test_eth_new_filter() {
        let s = r#"{"method": "eth_newFilter", "params": [{"topics":["0x000000000000000000000000a94f5374fce5edbc8e2a8697c15331677e6ebf0b"]}],"id":73}"#;
        let value: serde_json::Value = serde_json::from_str(s).unwrap();
        let _req = serde_json::from_value::<EthRequest>(value).unwrap();
    }

    #[test]
    fn test_serde_raw_transaction_conditional() {
        let s = r#"{"method": "eth_sendRawTransactionConditional", "params":
["0x4a3b0fce2cb9707b0baa68640cf2fe858c8bb4121b2a8cb904ff369d38a560ff", {"knownAccounts":{}}]}"#;
        let value: serde_json::Value = serde_json::from_str(s).unwrap();
        let _req = serde_json::from_value::<EthRequest>(value).unwrap();
    }

    #[test]
    fn test_eth_new_pending_transaction_filter() {
        let s = r#"{"method": "eth_newPendingTransactionFilter", "params":[],"id":73}"#;
        let value: serde_json::Value = serde_json::from_str(s).unwrap();
        let req = serde_json::from_value::<EthRequest>(value).unwrap();
        assert!(matches!(req, EthRequest::EthNewPendingTransactionFilter(None)));

        let s = r#"{"method": "eth_newPendingTransactionFilter", "params":[null],"id":73}"#;
        let value: serde_json::Value = serde_json::from_str(s).unwrap();
        let req = serde_json::from_value::<EthRequest>(value).unwrap();
        assert!(matches!(req, EthRequest::EthNewPendingTransactionFilter(None)));

        let s = r#"{"method": "eth_newPendingTransactionFilter", "params":[false],"id":73}"#;
        let value: serde_json::Value = serde_json::from_str(s).unwrap();
        let req = serde_json::from_value::<EthRequest>(value).unwrap();
        assert!(matches!(req, EthRequest::EthNewPendingTransactionFilter(Some(false))));

        let s = r#"{"method": "eth_newPendingTransactionFilter", "params":[true],"id":73}"#;
        let value: serde_json::Value = serde_json::from_str(s).unwrap();
        let req = serde_json::from_value::<EthRequest>(value).unwrap();
        assert!(matches!(req, EthRequest::EthNewPendingTransactionFilter(Some(true))));
    }

    #[test]
    fn test_serde_eth_unsubscribe() {
        let s = r#"{"id": 1, "method": "eth_unsubscribe", "params":
["0x9cef478923ff08bf67fde6c64013158d"]}"#;
        let value: serde_json::Value = serde_json::from_str(s).unwrap();
        let _req = serde_json::from_value::<EthPubSub>(value).unwrap();
    }

    #[test]
    fn test_serde_eth_subscribe() {
        let s = r#"{"id": 1, "method": "eth_subscribe", "params": ["newHeads"]}"#;
        let value: serde_json::Value = serde_json::from_str(s).unwrap();
        let _req = serde_json::from_value::<EthPubSub>(value).unwrap();
        assert!(matches!(serde_json::from_str(s).unwrap(), EthRpcCall::PubSub(_)));

        let s = r#"{"id": 1, "method": "eth_subscribe", "params": ["logs", {"address":
"0x8320fe7702b96808f7bbc0d4a888ed1468216cfd", "topics":
["0xd78a0cb8bb633d06981248b816e7bd33c2a35a6089241d099fa519e361cab902"]}]}"#;
        let value: serde_json::Value = serde_json::from_str(s).unwrap();
        let _req = serde_json::from_value::<EthPubSub>(value).unwrap();

        let s = r#"{"id": 1, "method": "eth_subscribe", "params": ["newPendingTransactions"]}"#;
        let value: serde_json::Value = serde_json::from_str(s).unwrap();
        let _req = serde_json::from_value::<EthPubSub>(value).unwrap();

        let s = r#"{"id": 1, "method": "eth_subscribe", "params": ["syncing"]}"#;
        let value: serde_json::Value = serde_json::from_str(s).unwrap();
        let _req = serde_json::from_value::<EthPubSub>(value).unwrap();
    }

    #[test]
    fn test_serde_debug_raw_transaction() {
        let s = r#"{"jsonrpc":"2.0","method":"debug_getRawTransaction","params":["0x3ed3a89bc10115a321aee238c02de214009f8532a65368e5df5eaf732ee7167c"],"id":1}"#;
        let value: serde_json::Value = serde_json::from_str(s).unwrap();
        let _req = serde_json::from_value::<EthRequest>(value).unwrap();

        let s = r#"{"jsonrpc":"2.0","method":"eth_getRawTransactionByHash","params":["0x3ed3a89bc10115a321aee238c02de214009f8532a65368e5df5eaf732ee7167c"],"id":1}"#;
        let value: serde_json::Value = serde_json::from_str(s).unwrap();
        let _req = serde_json::from_value::<EthRequest>(value).unwrap();

        let s = r#"{"jsonrpc":"2.0","method":"eth_getRawTransactionByBlockHashAndIndex","params":["0x3ed3a89bc10115a321aee238c02de214009f8532a65368e5df5eaf732ee7167c",1],"id":1}"#;
        let value: serde_json::Value = serde_json::from_str(s).unwrap();
        let _req = serde_json::from_value::<EthRequest>(value).unwrap();

        let s = r#"{"jsonrpc":"2.0","method":"eth_getRawTransactionByBlockNumberAndIndex","params":["0x3ed3a89b",0],"id":1}"#;
        let value: serde_json::Value = serde_json::from_str(s).unwrap();
        let _req = serde_json::from_value::<EthRequest>(value).unwrap();
    }

    #[test]
    fn test_serde_debug_raw_receipts() {
        let s = r#"{"jsonrpc":"2.0","method":"debug_getRawReceipts","params":["latest"],"id":1}"#;
        let value: serde_json::Value = serde_json::from_str(s).unwrap();
        let _req = serde_json::from_value::<EthRequest>(value).unwrap();

        let s = r#"{"jsonrpc":"2.0","method":"debug_getRawReceipts","params":["0x3ed3a89bc10115a321aee238c02de214009f8532a65368e5df5eaf732ee7167c"],"id":1}"#;
        let value: serde_json::Value = serde_json::from_str(s).unwrap();
        let _req = serde_json::from_value::<EthRequest>(value).unwrap();
    }

    #[test]
    fn test_serde_debug_raw_transactions() {
        let s =
            r#"{"jsonrpc":"2.0","method":"debug_getRawTransactions","params":["latest"],"id":1}"#;
        let value: serde_json::Value = serde_json::from_str(s).unwrap();
        let _req = serde_json::from_value::<EthRequest>(value).unwrap();

        let s = r#"{"jsonrpc":"2.0","method":"debug_getRawTransactions","params":["0x3ed3a89bc10115a321aee238c02de214009f8532a65368e5df5eaf732ee7167c"],"id":1}"#;
        let value: serde_json::Value = serde_json::from_str(s).unwrap();
        let _req = serde_json::from_value::<EthRequest>(value).unwrap();
    }

    #[test]
    fn test_serde_debug_raw_header() {
        let s = r#"{"jsonrpc":"2.0","method":"debug_getRawHeader","params":["latest"],"id":1}"#;
        let value: serde_json::Value = serde_json::from_str(s).unwrap();
        let _req = serde_json::from_value::<EthRequest>(value).unwrap();

        let s = r#"{"jsonrpc":"2.0","method":"debug_getRawHeader","params":["0x3ed3a89bc10115a321aee238c02de214009f8532a65368e5df5eaf732ee7167c"],"id":1}"#;
        let value: serde_json::Value = serde_json::from_str(s).unwrap();
        let _req = serde_json::from_value::<EthRequest>(value).unwrap();
    }

    #[test]
    fn test_serde_debug_raw_block() {
        let s = r#"{"jsonrpc":"2.0","method":"debug_getRawBlock","params":["latest"],"id":1}"#;
        let value: serde_json::Value = serde_json::from_str(s).unwrap();
        let _req = serde_json::from_value::<EthRequest>(value).unwrap();

        let s = r#"{"jsonrpc":"2.0","method":"debug_getRawBlock","params":["0x3ed3a89bc10115a321aee238c02de214009f8532a65368e5df5eaf732ee7167c"],"id":1}"#;
        let value: serde_json::Value = serde_json::from_str(s).unwrap();
        let _req = serde_json::from_value::<EthRequest>(value).unwrap();
    }

    #[test]
    fn test_serde_debug_clear_txpool() {
        let s = r#"{"jsonrpc":"2.0","method":"debug_clearTxpool","params":[],"id":1}"#;
        let value: serde_json::Value = serde_json::from_str(s).unwrap();
        let _req = serde_json::from_value::<EthRequest>(value).unwrap();
    }

    #[test]
    fn test_serde_debug_trace_transaction() {
        let s = r#"{"method": "debug_traceTransaction", "params":
["0x4a3b0fce2cb9707b0baa68640cf2fe858c8bb4121b2a8cb904ff369d38a560ff"]}"#;
        let value: serde_json::Value = serde_json::from_str(s).unwrap();
        let _req = serde_json::from_value::<EthRequest>(value).unwrap();

        let s = r#"{"method": "debug_traceTransaction", "params":
["0x4a3b0fce2cb9707b0baa68640cf2fe858c8bb4121b2a8cb904ff369d38a560ff", {}]}"#;
        let value: serde_json::Value = serde_json::from_str(s).unwrap();
        let _req = serde_json::from_value::<EthRequest>(value).unwrap();

        let s = r#"{"method": "debug_traceTransaction", "params":
["0x4a3b0fce2cb9707b0baa68640cf2fe858c8bb4121b2a8cb904ff369d38a560ff", {"disableStorage":
true}]}"#;
        let value: serde_json::Value = serde_json::from_str(s).unwrap();
        let _req = serde_json::from_value::<EthRequest>(value).unwrap();

        let s = r#"{"method": "debug_traceTransaction", "params":
["0x4a3b0fce2cb9707b0baa68640cf2fe858c8bb4121b2a8cb904ff369d38a560ff", null]}"#;
        match serde_json::from_str::<EthRequest>(s).unwrap() {
            EthRequest::DebugTraceTransaction(_, opts) => {
                assert_eq!(opts, GethDebugTracingOptions::default())
            }
            req => panic!("unexpected request: {req:?}"),
        }
    }

    #[test]
    fn test_serde_debug_account_info_at() {
        let s = r#"{"method": "debug_accountInfoAt", "params": ["0x1", "0x0", "0xd84de507f3fada7df80908082d3239466db55a71"]}"#;
        let value: serde_json::Value = serde_json::from_str(s).unwrap();
        let _req = serde_json::from_value::<EthRequest>(value).unwrap();

        let s = r#"{"method": "debug_accountInfoAt", "params": [{"blockHash": "0xd4e56740f876aef8c010b86a40d5f56745a118d0906a34e69aec8c0db1cb8fa3"}, 0, "0xd84de507f3fada7df80908082d3239466db55a71"]}"#;
        let value: serde_json::Value = serde_json::from_str(s).unwrap();
        let _req = serde_json::from_value::<EthRequest>(value).unwrap();
    }

    #[test]
    fn test_serde_debug_execution_witness() {
        let s = r#"{"method": "debug_executionWitness", "params": ["0x1"]}"#;
        let value: serde_json::Value = serde_json::from_str(s).unwrap();
        let _req = serde_json::from_value::<EthRequest>(value).unwrap();

        let s = r#"{"method": "debug_executionWitness", "params": ["latest"]}"#;
        let value: serde_json::Value = serde_json::from_str(s).unwrap();
        let _req = serde_json::from_value::<EthRequest>(value).unwrap();
    }

    #[test]
    fn test_serde_trace_transaction_opcode_gas() {
        let s = r#"{"method": "trace_transactionOpcodeGas", "params": ["0x4a3b0fce2cb9707b0baa68640cf2fe858c8bb4121b2a8cb904ff369d38a560ff"]}"#;
        let value: serde_json::Value = serde_json::from_str(s).unwrap();
        let _req = serde_json::from_value::<EthRequest>(value).unwrap();
    }

    #[test]
    fn test_serde_trace_replay_transaction() {
        let s = r#"{"method":"trace_replayTransaction","params":["0x4a3b0fce2cb9707b0baa68640cf2fe858c8bb4121b2a8cb904ff369d38a560ff",["trace","stateDiff"]]}"#;
        let value: serde_json::Value = serde_json::from_str(s).unwrap();
        let _req = serde_json::from_value::<EthRequest>(value).unwrap();
    }

    #[test]
    fn test_serde_trace_block_opcode_gas() {
        let s = r#"{"method": "trace_blockOpcodeGas", "params": ["0x1"]}"#;
        let value: serde_json::Value = serde_json::from_str(s).unwrap();
        let _req = serde_json::from_value::<EthRequest>(value).unwrap();

        let s = r#"{"method": "trace_blockOpcodeGas", "params": [{"blockHash": "0xd4e56740f876aef8c010b86a40d5f56745a118d0906a34e69aec8c0db1cb8fa3"}]}"#;
        let value: serde_json::Value = serde_json::from_str(s).unwrap();
        let _req = serde_json::from_value::<EthRequest>(value).unwrap();
    }

    #[test]
    fn test_serde_trace_raw_transaction() {
        let s = r#"{"method": "trace_rawTransaction", "params": ["0x02f866827a690a65648252089470997970c51812dc3a010c7d01b50e0d17dc79c88203e980c001a0e4de88aefcf87ccb04466e60de66a83192e46aa26177d5ea35efbfd43fd0ecdca00e3148e0e8e0b9a6f9b329efd6e30c4a461920f3a27497be3dbefaba996601da", ["trace"]]}"#;
        let value: serde_json::Value = serde_json::from_str(s).unwrap();
        let _req = serde_json::from_value::<EthRequest>(value).unwrap();

        let s = r#"{"method": "trace_rawTransaction", "params": ["0x02f866827a690a65648252089470997970c51812dc3a010c7d01b50e0d17dc79c88203e980c001a0e4de88aefcf87ccb04466e60de66a83192e46aa26177d5ea35efbfd43fd0ecdca00e3148e0e8e0b9a6f9b329efd6e30c4a461920f3a27497be3dbefaba996601da", ["trace", "stateDiff", "vmTrace"], "latest"]}"#;
        let value: serde_json::Value = serde_json::from_str(s).unwrap();
        let _req = serde_json::from_value::<EthRequest>(value).unwrap();
    }

    #[test]
    fn test_serde_debug_trace_call() {
        let s = r#"{"method": "debug_traceCall", "params": [{"data":"0xcfae3217","from":"0xd84de507f3fada7df80908082d3239466db55a71","to":"0xcbe828fdc46e3b1c351ec90b1a5e7d9742c0398d"}]}"#;
        let value: serde_json::Value = serde_json::from_str(s).unwrap();
        let _req = serde_json::from_value::<EthRequest>(value).unwrap();

        let s = r#"{"method": "debug_traceCall", "params": [{"data":"0xcfae3217","from":"0xd84de507f3fada7df80908082d3239466db55a71","to":"0xcbe828fdc46e3b1c351ec90b1a5e7d9742c0398d"}, { "blockNumber": "latest" }]}"#;
        let value: serde_json::Value = serde_json::from_str(s).unwrap();
        let _req = serde_json::from_value::<EthRequest>(value).unwrap();

        let s = r#"{"method": "debug_traceCall", "params": [{"data":"0xcfae3217","from":"0xd84de507f3fada7df80908082d3239466db55a71","to":"0xcbe828fdc46e3b1c351ec90b1a5e7d9742c0398d"}, { "blockNumber": "0x0" }]}"#;
        let value: serde_json::Value = serde_json::from_str(s).unwrap();
        let _req = serde_json::from_value::<EthRequest>(value).unwrap();

        let s = r#"{"method": "debug_traceCall", "params": [{"data":"0xcfae3217","from":"0xd84de507f3fada7df80908082d3239466db55a71","to":"0xcbe828fdc46e3b1c351ec90b1a5e7d9742c0398d"}, { "blockHash": "0xd4e56740f876aef8c010b86a40d5f56745a118d0906a34e69aec8c0db1cb8fa3" }]}"#;
        let value: serde_json::Value = serde_json::from_str(s).unwrap();
        let _req = serde_json::from_value::<EthRequest>(value).unwrap();

        let s = r#"{"method": "debug_traceCall", "params": [{"data":"0xcfae3217","from":"0xd84de507f3fada7df80908082d3239466db55a71","to":"0xcbe828fdc46e3b1c351ec90b1a5e7d9742c0398d"}, { "blockNumber": "0x0" }, {"disableStorage": true}]}"#;
        let value: serde_json::Value = serde_json::from_str(s).unwrap();
        let _req = serde_json::from_value::<EthRequest>(value).unwrap();

        let s = r#"{"method": "debug_traceCall", "params": [{"data":"0xcfae3217","from":"0xd84de507f3fada7df80908082d3239466db55a71","to":"0xcbe828fdc46e3b1c351ec90b1a5e7d9742c0398d"}, { "blockNumber": "0x1" }, {"txIndex": "0x0"}]}"#;
        let value: serde_json::Value = serde_json::from_str(s).unwrap();
        let req = serde_json::from_value::<EthRequest>(value).unwrap();
        match req {
            EthRequest::DebugTraceCall(_, _, opts) => assert_eq!(opts.tx_index, Some(0)),
            _ => panic!("expected debug_traceCall"),
        }

        let s = r#"{"method": "debug_traceCall", "params": [{"data":"0xcfae3217","from":"0xd84de507f3fada7df80908082d3239466db55a71","to":"0xcbe828fdc46e3b1c351ec90b1a5e7d9742c0398d"}, "latest", null]}"#;
        match serde_json::from_str::<EthRequest>(s).unwrap() {
            EthRequest::DebugTraceCall(_, Some(_), opts) => {
                assert_eq!(opts, GethDebugTracingCallOptions::default())
            }
            req => panic!("unexpected request: {req:?}"),
        }
    }

    #[test]
    fn test_serde_debug_get_modified_accounts_by_number() {
        let s = r#"{"method": "debug_getModifiedAccountsByNumber", "params": [0, 1]}"#;
        let value: serde_json::Value = serde_json::from_str(s).unwrap();
        match serde_json::from_value::<EthRequest>(value).unwrap() {
            EthRequest::DebugGetModifiedAccountsByNumber(0, 1) => {}
            req => panic!("unexpected request: {req:?}"),
        }
    }

    #[test]
    fn test_serde_debug_free_os_memory() {
        let s = r#"{"method": "debug_freeOSMemory", "params": []}"#;
        let value: serde_json::Value = serde_json::from_str(s).unwrap();
        match serde_json::from_value::<EthRequest>(value).unwrap() {
            EthRequest::DebugFreeOsMemory(()) => {}
            req => panic!("unexpected request: {req:?}"),
        }
    }

    #[test]
    fn test_serde_debug_db_get() {
        let s = r#"{"method": "debug_dbGet", "params": ["0x00"]}"#;
        let value: serde_json::Value = serde_json::from_str(s).unwrap();
        match serde_json::from_value::<EthRequest>(value).unwrap() {
            EthRequest::DebugDbGet(key) => assert_eq!(key, "0x00"),
            req => panic!("unexpected request: {req:?}"),
        }
    }

    #[test]
    fn test_serde_trace_call() {
        let s = r#"{"method": "trace_call", "params": [{"data":"0xcfae3217","from":"0xd84de507f3fada7df80908082d3239466db55a71","to":"0xcbe828fdc46e3b1c351ec90b1a5e7d9742c0398d"}, ["trace", "stateDiff"], "latest"]}"#;
        let value: serde_json::Value = serde_json::from_str(s).unwrap();
        let _req = serde_json::from_value::<EthRequest>(value).unwrap();

        let s = r#"{"method": "trace_call", "params": [{"data":"0xcfae3217","from":"0xd84de507f3fada7df80908082d3239466db55a71","to":"0xcbe828fdc46e3b1c351ec90b1a5e7d9742c0398d"}]}"#;
        let value: serde_json::Value = serde_json::from_str(s).unwrap();
        let _req = serde_json::from_value::<EthRequest>(value).unwrap();
    }

    #[test]
    fn test_serde_trace_call_many() {
        let s = r#"{"method": "trace_callMany", "params": [[[{"from":"0xd84de507f3fada7df80908082d3239466db55a71","to":"0xcbe828fdc46e3b1c351ec90b1a5e7d9742c0398d","value":"0x1"}, ["trace"]], [{"from":"0xd84de507f3fada7df80908082d3239466db55a71","to":"0xcbe828fdc46e3b1c351ec90b1a5e7d9742c0398d","value":"0x2"}, ["trace", "stateDiff"]]]]}"#;
        let value: serde_json::Value = serde_json::from_str(s).unwrap();
        let _req = serde_json::from_value::<EthRequest>(value).unwrap();

        let s = r#"{"method": "trace_callMany", "params": [[[{"from":"0xd84de507f3fada7df80908082d3239466db55a71","to":"0xcbe828fdc46e3b1c351ec90b1a5e7d9742c0398d"}, ["trace"]]], "latest"]}"#;
        let value: serde_json::Value = serde_json::from_str(s).unwrap();
        let _req = serde_json::from_value::<EthRequest>(value).unwrap();
    }

    #[test]
    fn test_serde_trace_get() {
        let s = r#"{"method": "trace_get", "params": ["0x4a3b0fce2cb9707b0baa68640cf2fe858c8bb4121b2a8cb904ff369d38a560ff", ["0x6", "0xa0"]]}"#;
        let req = serde_json::from_str::<EthRequest>(s).unwrap();
        let EthRequest::TraceGet(_, indices) = req else { panic!("unexpected request {req:?}") };
        assert_eq!(indices.into_iter().map(usize::from).collect::<Vec<_>>(), [6, 160]);

        for indices in
            [r#"[6, 0]"#, r#"["6"]"#, r#"["0x00"]"#, r#"["0x06"]"#, r#"["0xA"]"#, r#"["0x"]"#]
        {
            let s = format!(
                r#"{{"method": "trace_get", "params": ["0x4a3b0fce2cb9707b0baa68640cf2fe858c8bb4121b2a8cb904ff369d38a560ff", {indices}]}}"#
            );
            serde_json::from_str::<EthRequest>(&s).unwrap_err();
        }
    }

    #[test]
    fn test_serde_debug_trace_block() {
        let s = r#"{"method":"debug_traceBlock","params":["0xc0",{"tracer":"callTracer"}]}"#;
        let value: serde_json::Value = serde_json::from_str(s).unwrap();
        let _req = serde_json::from_value::<EthRequest>(value).unwrap();

        let requests = [
            r#"{"method":"debug_traceBlock","params":["0xc0",null]}"#,
            r#"{"method":"debug_traceBlockByHash","params":["0x4a3b0fce2cb9707b0baa68640cf2fe858c8bb4121b2a8cb904ff369d38a560ff",null]}"#,
            r#"{"method":"debug_traceBlockByNumber","params":["latest",null]}"#,
        ];
        for request in requests {
            match serde_json::from_str::<EthRequest>(request).unwrap() {
                EthRequest::DebugTraceBlock(_, opts)
                | EthRequest::DebugTraceBlockByHash(_, opts)
                | EthRequest::DebugTraceBlockByNumber(_, opts) => {
                    assert_eq!(opts, GethDebugTracingOptions::default())
                }
                req => panic!("unexpected request: {req:?}"),
            }
        }
    }

    #[test]
    fn test_serde_null_optional_params() {
        for params in [r#"["0x1","latest"]"#, r#"["0x1","latest",null]"#] {
            let s = format!(r#"{{"method":"eth_feeHistory","params":{params}}}"#);
            match serde_json::from_str::<EthRequest>(&s).unwrap() {
                EthRequest::EthFeeHistory(_, BlockNumber::Latest, percentiles) => {
                    assert!(percentiles.is_empty())
                }
                req => panic!("unexpected request: {req:?}"),
            }
        }

        let address = r#""0x295a70b2de5e3953354a6a8344e616ed314d7251""#;
        for (block, expected) in [
            ("", BlockNumber::Latest),
            (",null", BlockNumber::Latest),
            (",1", BlockNumber::Number(1)),
            (r#","0x2""#, BlockNumber::Number(2)),
        ] {
            let s = format!(r#"{{"method":"ots_hasCode","params":[{address}{block}]}}"#);
            match serde_json::from_str::<EthRequest>(&s).unwrap() {
                EthRequest::OtsHasCode(_, block) => assert_eq!(block, expected),
                req => panic!("unexpected request: {req:?}"),
            }
        }

        // A value of the wrong type is still an error.
        for (method, params) in [
            ("eth_feeHistory", r#""0x1","latest","x""#.to_string()),
            ("ots_hasCode", format!(r#"{address},"x""#)),
            ("debug_traceTransaction", format!(r#""{}","x""#, B256::ZERO)),
        ] {
            let s = format!(r#"{{"method":"{method}","params":[{params}]}}"#);
            assert!(serde_json::from_str::<EthRequest>(&s).is_err(), "{s}");
        }
    }

    #[test]
    fn test_serde_eth_storage() {
        let s = r#"{"method": "eth_getStorageAt", "params":
["0x295a70b2de5e3953354a6a8344e616ed314d7251", "0x0", "latest"]}"#;
        let value: serde_json::Value = serde_json::from_str(s).unwrap();
        let _req = serde_json::from_value::<EthRequest>(value).unwrap();
    }

    #[test]
    fn test_serde_state_requests_without_block() {
        let requests = [
            r#"{"method":"eth_getBalance","params":["0x295a70b2de5e3953354a6a8344e616ed314d7251"]}"#,
            r#"{"method":"eth_getCode","params":["0x295a70b2de5e3953354a6a8344e616ed314d7251"]}"#,
            r#"{"method":"eth_getStorageAt","params":["0x295a70b2de5e3953354a6a8344e616ed314d7251","0x0"]}"#,
            r#"{"method":"eth_getStorageValues","params":[{"0x295a70b2de5e3953354a6a8344e616ed314d7251":["0x0000000000000000000000000000000000000000000000000000000000000000"]}]}"#,
            r#"{"method":"eth_getTransactionCount","params":["0x295a70b2de5e3953354a6a8344e616ed314d7251"]}"#,
            r#"{"method":"eth_getProof","params":["0x295a70b2de5e3953354a6a8344e616ed314d7251",[]]}"#,
        ];

        for request in requests {
            if let EthRequest::EthGetTransactionCount(params) =
                serde_json::from_str::<EthRequest>(request).unwrap()
            {
                let (_, block, nonce_key) = params.into_parts();
                assert!(block.is_none());
                assert!(nonce_key.is_none());
                continue;
            }
            assert!(matches!(
                serde_json::from_str::<EthRequest>(request).unwrap(),
                EthRequest::EthGetBalance(_, None)
                    | EthRequest::EthGetCodeAt(_, None)
                    | EthRequest::EthGetStorageAt(_, _, None)
                    | EthRequest::EthGetStorageValues(_, None)
                    | EthRequest::EthGetProof(_, _, None)
            ));
        }
    }

    #[test]
    fn test_serde_transaction_count_nonce_key_is_base_gated() {
        let request = r#"{"method":"eth_getTransactionCount","params":["0x295a70b2de5e3953354a6a8344e616ed314d7251","latest","0x7"]}"#;
        let result = serde_json::from_str::<EthRequest>(request);

        #[cfg(feature = "base")]
        {
            let EthRequest::EthGetTransactionCount(params) = result.unwrap() else {
                panic!("unexpected request variant")
            };
            let (_, block, nonce_key) = params.into_parts();
            assert_eq!(block, Some(BlockId::latest()));
            assert_eq!(nonce_key, Some(U256::from(7)));
        }
        #[cfg(not(feature = "base"))]
        assert!(result.is_err());
    }

    #[test]
    fn test_eth_call() {
        let req = r#"{"data":"0xcfae3217","from":"0xd84de507f3fada7df80908082d3239466db55a71","to":"0xcbe828fdc46e3b1c351ec90b1a5e7d9742c0398d"}"#;
        let _req = serde_json::from_str::<TransactionRequest>(req).unwrap();

        let s = r#"{"method": "eth_call", "params":[{"data":"0xcfae3217","from":"0xd84de507f3fada7df80908082d3239466db55a71","to":"0xcbe828fdc46e3b1c351ec90b1a5e7d9742c0398d"},"latest"]}"#;
        let _req = serde_json::from_str::<EthRequest>(s).unwrap();

        let s = r#"{"method": "eth_call", "params":[{"data":"0xcfae3217","from":"0xd84de507f3fada7df80908082d3239466db55a71","to":"0xcbe828fdc46e3b1c351ec90b1a5e7d9742c0398d"}]}"#;
        let _req = serde_json::from_str::<EthRequest>(s).unwrap();

        let s = r#"{"method": "eth_call", "params":[{"data":"0xcfae3217","from":"0xd84de507f3fada7df80908082d3239466db55a71","to":"0xcbe828fdc46e3b1c351ec90b1a5e7d9742c0398d"}, { "blockNumber": "latest" }]}"#;
        let _req = serde_json::from_str::<EthRequest>(s).unwrap();

        let s = r#"{"method": "eth_call", "params":[{"data":"0xcfae3217","from":"0xd84de507f3fada7df80908082d3239466db55a71","to":"0xcbe828fdc46e3b1c351ec90b1a5e7d9742c0398d"}, { "blockNumber": "0x0" }]}"#;
        let _req = serde_json::from_str::<EthRequest>(s).unwrap();

        let s = r#"{"method": "eth_call", "params":[{"data":"0xcfae3217","from":"0xd84de507f3fada7df80908082d3239466db55a71","to":"0xcbe828fdc46e3b1c351ec90b1a5e7d9742c0398d"}, { "blockHash":"0xd4e56740f876aef8c010b86a40d5f56745a118d0906a34e69aec8c0db1cb8fa3" }]}"#;
        let _req = serde_json::from_str::<EthRequest>(s).unwrap();
    }

    #[test]
    fn test_eth_call_many() {
        let s = r#"{"method":"eth_callMany","params":[[{"transactions":[{"from":"0xd84de507f3fada7df80908082d3239466db55a71","to":"0xcbe828fdc46e3b1c351ec90b1a5e7d9742c0398d","data":"0xcfae3217"}]}],{"blockNumber":"latest"},{"0x0000000000000000000000000000000000000001":{"balance":"0x1"}}]}"#;
        let _req = serde_json::from_str::<EthRequest>(s).unwrap();
    }

    #[test]
    fn test_eth_call_bundle() {
        let s = r#"{"method":"eth_callBundle","params":[{"txs":["0x1234"],"blockNumber":"0x1","stateBlockNumber":"latest"}]}"#;
        let _req = serde_json::from_str::<EthRequest>(s).unwrap();
    }

    #[test]
    fn test_serde_eth_balance() {
        let s = r#"{"method": "eth_getBalance", "params":
["0x295a70b2de5e3953354a6a8344e616ed314d7251", "latest"]}"#;
        let value: serde_json::Value = serde_json::from_str(s).unwrap();

        let _req = serde_json::from_value::<EthRequest>(value).unwrap();
    }

    #[test]
    fn test_serde_eth_block_by_number() {
        let s = r#"{"method": "eth_getBlockByNumber", "params": ["0x0", true]}"#;
        let value: serde_json::Value = serde_json::from_str(s).unwrap();
        let _req = serde_json::from_value::<EthRequest>(value).unwrap();
        let s = r#"{"method": "eth_getBlockByNumber", "params": ["latest", true]}"#;
        let value: serde_json::Value = serde_json::from_str(s).unwrap();
        let _req = serde_json::from_value::<EthRequest>(value).unwrap();
        let s = r#"{"method": "eth_getBlockByNumber", "params": ["earliest", true]}"#;
        let value: serde_json::Value = serde_json::from_str(s).unwrap();
        let _req = serde_json::from_value::<EthRequest>(value).unwrap();
        let s = r#"{"method": "eth_getBlockByNumber", "params": ["pending", true]}"#;
        let value: serde_json::Value = serde_json::from_str(s).unwrap();
        let _req = serde_json::from_value::<EthRequest>(value).unwrap();

        // this case deviates from the spec, but we're supporting this for legacy reasons: <https://github.com/foundry-rs/foundry/issues/1868>
        let s = r#"{"method": "eth_getBlockByNumber", "params": [0, true]}"#;
        let value: serde_json::Value = serde_json::from_str(s).unwrap();
        let _req = serde_json::from_value::<EthRequest>(value).unwrap();
    }

    #[test]
    fn test_eth_sign() {
        let s = r#"{"method": "eth_sign", "params":
["0xd84de507f3fada7df80908082d3239466db55a71", "0x00"]}"#;
        let value: serde_json::Value = serde_json::from_str(s).unwrap();
        let _req = serde_json::from_value::<EthRequest>(value).unwrap();
        let s = r#"{"method": "personal_sign", "params":
["0x00", "0xd84de507f3fada7df80908082d3239466db55a71"]}"#;
        let value: serde_json::Value = serde_json::from_str(s).unwrap();
        let _req = serde_json::from_value::<EthRequest>(value).unwrap();
    }

    #[test]
    fn test_eth_sign_typed_data() {
        let s = r#"{"method":"eth_signTypedData_v4","params":["0xCD2a3d9F938E13CD947Ec05AbC7FE734Df8DD826", {"types":{"EIP712Domain":[{"name":"name","type":"string"},{"name":"version","type":"string"},{"name":"chainId","type":"uint256"},{"name":"verifyingContract","type":"address"}],"Person":[{"name":"name","type":"string"},{"name":"wallet","type":"address"}],"Mail":[{"name":"from","type":"Person"},{"name":"to","type":"Person"},{"name":"contents","type":"string"}]},"primaryType":"Mail","domain":{"name":"Ether Mail","version":"1","chainId":1,"verifyingContract":"0xCcCCccccCCCCcCCCCCCcCcCccCcCCCcCcccccccC"},"message":{"from":{"name":"Cow","wallet":"0xCD2a3d9F938E13CD947Ec05AbC7FE734Df8DD826"},"to":{"name":"Bob","wallet":"0xbBbBBBBbbBBBbbbBbbBbbbbBBbBbbbbBbBbbBBbB"},"contents":"Hello, Bob!"}}]}"#;
        let value: serde_json::Value = serde_json::from_str(s).unwrap();
        let _req = serde_json::from_value::<EthRequest>(value).unwrap();
    }

    #[test]
    fn test_remove_pool_transactions() {
        let s = r#"{"method": "anvil_removePoolTransactions",  "params":["0x364d6D0333432C3Ac016Ca832fb8594A8cE43Ca6"]}"#;
        let value: serde_json::Value = serde_json::from_str(s).unwrap();
        let _req = serde_json::from_value::<EthRequest>(value).unwrap();
    }

    #[test]
    fn test_serde_anvil_reorg() {
        // TransactionData::JSON
        let s = r#"
        {
            "method": "anvil_reorg",
            "params": [
                5,
                [
                    [
                        {
                            "from": "0x976EA74026E726554dB657fA54763abd0C3a0aa9",
                            "to": "0x1199bc69f16FDD6690DC40339EC445FaE1b6DD11",
                            "value": 100
                        },
                        1
                    ],
                    [
                        {
                            "from": "0x976EA74026E726554dB657fA54763abd0C3a0aa9",
                            "to": "0x1199bc69f16FDD6690DC40339EC445FaE1b6DD11",
                            "value": 200
                        },
                        2
                    ]
                ]
            ]
        }
        "#;
        let value: serde_json::Value = serde_json::from_str(s).unwrap();
        let _req = serde_json::from_value::<EthRequest>(value).unwrap();
        // TransactionData::Raw
        let s = r#"
        {
            "method": "anvil_reorg",
            "params": [
                5,
                [
                    [
                        "0x19d55c67e1ba8f1bbdfed75f8ad524ebf087e4ecb848a2d19881d7a5e3d2c54e1732cb1b462da3b3fdb05bdf4c4d3c8e3c9fcebdc2ab5fa5d59a3f752888f27e1b",
                        1
                    ]
                ]
            ]
        }
        "#;
        let value: serde_json::Value = serde_json::from_str(s).unwrap();
        let _req = serde_json::from_value::<EthRequest>(value).unwrap();
        // TransactionData::Raw and TransactionData::JSON
        let s = r#"
        {
            "method": "anvil_reorg",
            "params": [
                5,
                [
                    [
                        "0x19d55c67e1ba8f1bbdfed75f8ad524ebf087e4ecb848a2d19881d7a5e3d2c54e1732cb1b462da3b3fdb05bdf4c4d3c8e3c9fcebdc2ab5fa5d59a3f752888f27e1b",
                        1
                    ],
                    [
                        {
                            "from": "0x976EA74026E726554dB657fA54763abd0C3a0aa9",
                            "to": "0x1199bc69f16FDD6690DC40339EC445FaE1b6DD11",
                            "value": 200
                        },
                        2
                    ]
                ]
            ]
        }
        "#;
        let value: serde_json::Value = serde_json::from_str(s).unwrap();
        let _req = serde_json::from_value::<EthRequest>(value).unwrap();
    }

    #[test]
    fn tempo_consensus_requests() {
        for request in [
            r#"{"method":"consensus_getFinalization","params":["latest"]}"#,
            r#"{"method":"consensus_getFinalization","params":[{"height":0}]}"#,
            r#"{"method":"consensus_getFinalization","params":[{"height":18446744073709551615}]}"#,
            r#"{"method":"consensus_getLatest","params":[]}"#,
            r#"{"method":"anvil_tempoConsensusIdentity","params":[]}"#,
            r#"{"method":"anvil_tempoRotateConsensusIdentity","params":[]}"#,
        ] {
            serde_json::from_str::<EthRequest>(request).unwrap();
        }
        for request in [
            r#"{"method":"consensus_getFinalization","params":["Latest"]}"#,
            r#"{"method":"consensus_getFinalization","params":["pending"]}"#,
            r#"{"method":"consensus_getFinalization","params":[{"height":"0x1"}]}"#,
            r#"{"method":"consensus_getFinalization","params":[{"height":-1}]}"#,
            r#"{"method":"consensus_getFinalization","params":[{"height":18446744073709551616}]}"#,
            r#"{"method":"consensus_getFinalization","params":[]}"#,
            r#"{"method":"consensus_getFinalization","params":["latest",1]}"#,
            r#"{"method":"consensus_getLatest","params":[1]}"#,
            r#"{"method":"anvil_tempoRotateConsensusIdentity","params":[1]}"#,
        ] {
            assert!(serde_json::from_str::<EthRequest>(request).is_err(), "{request}");
        }
    }

    #[test]
    fn test_tempo_consensus_pubsub_requests() {
        for request in [
            serde_json::json!({ "method": "consensus_subscribe", "params": [] }),
            serde_json::json!({ "method": "consensus_subscribe", "params": null }),
            serde_json::json!({ "method": "consensus_subscribe" }),
            serde_json::json!({ "method": "consensus_unsubscribe", "params": ["0x1234"] }),
        ] {
            let call = serde_json::from_value::<EthRpcCall>(request).unwrap();
            assert!(matches!(call, EthRpcCall::PubSub(_)));
        }

        for request in [
            serde_json::json!({ "method": "consensus_subscribe", "params": [1] }),
            serde_json::json!({ "method": "consensus_subscribe", "params": ["finalized"] }),
            serde_json::json!({ "method": "consensus_subscribe", "params": { "type": "finalized" } }),
            serde_json::json!({ "method": "consensus_unsubscribe", "params": [] }),
            serde_json::json!({ "method": "consensus_unsubscribe", "params": ["0x1", "0x2"] }),
        ] {
            assert!(serde_json::from_value::<EthRpcCall>(request).is_err());
        }
    }

    #[test]
    fn test_tempo_create_token_request() {
        let parse = |params: &serde_json::Value| {
            serde_json::from_value::<EthRequest>(serde_json::json!({
                "method": "anvil_tempoCreateToken",
                "params": [params]
            }))
        };
        let mut params = serde_json::json!({
            "address": "0x20c0000000000000000000006a37da5c996874be",
            "name": "OUSD",
            "symbol": "OUSD",
            "currency": "USD",
            "quoteToken": "0x20c0000000000000000000000000000000000000",
            "admin": "0x0000000000000000000000000000000000000001"
        });
        let Ok(EthRequest::TempoCreateToken(request)) = parse(&params) else {
            panic!("expected TempoCreateToken");
        };
        assert!(request.mint.is_empty());

        params["mint"] = serde_json::json!([
            { "to": "0x0000000000000000000000000000000000000002", "amount": "0x2a" },
            { "to": "0x0000000000000000000000000000000000000003", "amount": 43 }
        ]);
        let Ok(EthRequest::TempoCreateToken(request)) = parse(&params) else {
            panic!("expected TempoCreateToken");
        };
        let mut expected = params.clone();
        expected["mint"][1]["amount"] = serde_json::json!("0x2b");
        assert_eq!(serde_json::to_value(request).unwrap(), expected);

        params["mint"][0]["from"] = serde_json::json!("0x0000000000000000000000000000000000000001");
        assert!(parse(&params).is_err());
        params["mint"][0].as_object_mut().unwrap().remove("from");

        let mint = params.as_object_mut().unwrap().remove("mint").unwrap();
        params["mints"] = mint;
        assert!(parse(&params).is_err());
    }
}
