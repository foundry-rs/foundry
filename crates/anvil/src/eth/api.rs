use super::{
    backend::{
        db::{CacheDB, DatabaseRef, apply_block_overrides, apply_state_overrides},
        env::{BlobExcessGasAndPrice, BlockEnv, SpecId},
        evm::PrecompileOverrides,
        mem::{
            BlockRequest, CallOutcome, ConsoleLogs, GasEstimateCallOptions, MonadReplayContext,
            call_gas_limit, halt_reason, sanitize_simulation_blocks,
        },
    },
    preserve_simulation_request_fields,
    tempo_consensus::{TempoCertifiedBlock, TempoConsensusState},
    tempo_simulate::TempoSimulateV1Response,
};
use crate::{
    ClientFork, LoggingManager, Miner, MiningMode, StorageInfo,
    eth::{
        backend::{
            self,
            db::SerializableState,
            mem::{MIN_TRANSACTION_GAS, ReorgBlockState},
            notifications::ChainNotifications,
            tempo_consensus::TempoConsensusIdentity,
            validate::TransactionValidator,
        },
        error::{
            BlockchainError, FeeHistoryError, InvalidTransactionError, Result, ToRpcResponseResult,
        },
        fees::{
            FeeDetails, FeeHistoryCache, FeeHistoryCacheItem, MIN_SUGGESTED_PRIORITY_FEE,
            create_fee_history_cache_item,
        },
        macros::rpc_info,
        miner::FixedBlockTimeMiner,
        pool::{
            Pool, PoolSnapshot,
            transactions::{
                PoolTransaction, TransactionOrder, TransactionPriority, TxMarker, to_marker,
            },
        },
        sign::Signer,
    },
    filter::{EthFilter, Filters, LogsFilter},
    mem::{transaction_build, transaction_build_with_block_hash},
};
use alloy_chains::NamedChain;
use alloy_consensus::{
    Blob, BlockHeader, Transaction, TrieAccount, TxEip4844Variant, TxReceipt, Typed2718,
    conditional::BlockConditionalAttributes,
    transaction::{Recovered, SignerRecoverable},
};
use alloy_dyn_abi::TypedData;
use alloy_eips::{
    eip2718::{EIP4844_TX_TYPE_ID, Encodable2718},
    eip4844::{
        BlobTransactionSidecar, DATA_GAS_PER_BLOB, deserialize_blobs, env_settings::EnvKzgSettings,
    },
    eip7594::BlobTransactionSidecarEip7594,
    eip7910::{EthConfig, EthForkConfig},
};
use alloy_network::{
    AnyRpcBlock, AnyRpcHeader, AnyRpcTransaction, BlockResponse, Network,
    NetworkTransactionBuilder, ReceiptResponse, TransactionBuilder, TransactionBuilder4844,
    TransactionResponse, eip2718::Decodable2718,
};
use alloy_primitives::{
    Address, B64, B256, Bytes, TxHash, TxKind, U64, U256,
    map::{AddressMap, AddressSet, B256Set, HashMap, HashSet},
};
use alloy_rlp::{EMPTY_STRING_CODE, Encodable, Header, PayloadView};
use alloy_rpc_types::{
    AccessListResult, BlockId, BlockNumberOrTag as BlockNumber, BlockTransactions,
    EIP1186AccountProofResponse, EIP1186StorageProof, FeeHistory, Filter, FilteredParams, Index,
    Log, Work,
    anvil::{
        ForkedNetwork, Forking, Metadata, MineOptions, NodeEnvironment, NodeForkConfig, NodeInfo,
    },
    debug::ExecutionWitness,
    erc4337::{AccountStorage, TransactionConditional},
    pubsub::TransactionReceiptsParams,
    request::TransactionRequest,
    serde_helpers::JsonStorageKey,
    simulate::{MAX_SIMULATE_BLOCKS, SimulatePayload, SimulatedBlock},
    state::{AccountOverride, EvmOverrides, StateOverride, StateOverridesBuilder},
    trace::{
        filter::TraceFilter,
        geth::{GethDebugTracingCallOptions, GethDebugTracingOptions, GethTrace, TraceResult},
        opcode::{BlockOpcodeGas, TransactionOpcodeGas},
        parity::{
            LocalizedTransactionTrace, TraceResults, TraceResultsWithTransactionHash, TraceType,
        },
    },
    txpool::{TxpoolContent, TxpoolContentFrom, TxpoolInspect, TxpoolInspectSummary, TxpoolStatus},
};
use alloy_rpc_types_eth::{AccountInfo, Bundle, EthCallResponse, FillTransaction, StateContext};
use alloy_rpc_types_mev::{EthCallBundle, EthCallBundleResponse};
use alloy_serde::WithOtherFields;
use alloy_sol_types::{SolCall, SolValue, sol};
use anvil_core::{
    eth::{
        EthRequest, TempoConsensusQuery,
        block::{Block, BlockInfo, canonical_block},
        transaction::{MaybeImpersonatedTransaction, PendingTransaction},
        validity::ValidityPredicate,
    },
    types::{NodeBlobParams, ReorgOptions, TempoCreateTokenRequest, TransactionData},
};
use anvil_rpc::{
    error::{ErrorCode, RpcError},
    response::ResponseResult,
};
use evm2::interpreter::InstrStop;
use foundry_common::{
    provider::redact_url,
    tempo::{PaymentLaneClassification, PaymentLaneReason, classify_payment_lane},
    version::{COMMIT_SHA, SEMVER_VERSION},
};
use foundry_evm_core::decode::RevertDecoder;
use foundry_primitives::{
    FoundryNetwork, FoundryReceiptEnvelope, FoundryTransactionRequest, FoundryTxEnvelope,
    FoundryTxReceipt, FoundryTypedTx,
};
use futures::{
    StreamExt, TryFutureExt,
    channel::{mpsc::Receiver, oneshot},
    future::BoxFuture,
};
use parking_lot::{Mutex, RwLock};
use std::{
    sync::Arc,
    time::{Duration, Instant},
};
use tempo_alloy::rpc::{ForkInfo, ForkSchedule};
use tempo_evm::account_access_gas;
use tempo_hardfork::{TempoHardfork, gas_params};
use tempo_primitives::{
    AASigned, TEMPO_TX_TYPE_ID,
    transaction::{
        FEE_PAYER_SIGNATURE_MARKER, calc_gas_balance_spending,
        tempo_transaction::FEE_PAYER_SIGNATURE_MAGIC_BYTE,
    },
};
use tokio::{
    sync::mpsc::{self, UnboundedReceiver, unbounded_channel},
    try_join,
};

#[cfg(feature = "base")]
use crate::eth::backend::mem::eip8130_max_fee_charge;
#[cfg(feature = "base")]
use alloy_eips::eip7702::constants::EIP7702_DELEGATION_DESIGNATOR;
#[cfg(feature = "base")]
use anvil_core::eth::validity::SendRawTransactionValidityOptions;
#[cfg(feature = "base")]
use anvil_core::types::{BaseTransactionStatus, BaseTransactionStatusResponse};
#[cfg(feature = "base")]
use base_common_base_tx::{IntrinsicGas, NonceManagerSlots as NonceManagerStorage};
#[cfg(feature = "base")]
use base_common_consensus::{
    BASE_TX_TYPE_ID as EIP8130_TRANSACTION_TYPE, TxBaseConstants, TxBaseSigned,
};
#[cfg(feature = "base")]
use base_common_rpc_types::{BaseTransactionRequest, TxBaseNonce};
#[cfg(feature = "base")]
use foundry_evm_hardforks::BaseUpgrade;

/// The client version: `anvil/v{major}.{minor}.{patch}`
pub const CLIENT_VERSION: &str = concat!("anvil/v", env!("CARGO_PKG_VERSION"));

/// The maximum number of accepted lifecycle transitions waiting to run.
///
/// Transitions run one at a time. If the queue is full, callers wait for space instead of failing.
const LIFECYCLE_QUEUE_CAPACITY: usize = 16;

/// A lifecycle transition that reports its result to the caller when it completes.
type LifecycleTransition = BoxFuture<'static, ()>;

#[derive(Clone, Copy)]
struct TransactionFeeDefaults {
    base_fee: u64,
    gas_price: u128,
    blob_gas_price: u128,
}

#[cfg(test)]
#[derive(Default)]
struct MineDetailedTestHook {
    first_block_mined: tokio::sync::Notify,
    before_block_reads: tokio::sync::Notify,
    resume: tokio::sync::Notify,
}

/// The entry point for executing eth api RPC call - The Eth RPC interface.
///
/// This type is cheap to clone and can be used concurrently
#[derive(Clone)]
pub struct EthApi<N: Network> {
    /// The transaction pool
    pool: Arc<Pool<N::TxEnvelope>>,
    /// Transaction pool state captured by `evm_snapshot`.
    pool_snapshots: Arc<Mutex<HashMap<U256, PoolSnapshot<N::TxEnvelope>>>>,
    /// Holds all blockchain related data
    /// In-Memory only for now
    pub backend: Arc<backend::mem::Backend<N>>,
    /// Whether this node is mining
    is_mining: bool,
    /// available signers
    signers: Arc<Vec<Box<dyn Signer<N>>>>,
    /// data required for `eth_feeHistory`
    fee_history_cache: FeeHistoryCache,
    /// max number of items kept in fee cache
    fee_history_limit: u64,
    /// access to the actual miner
    ///
    /// This access is required in order to adjust miner settings based on requests received from
    /// custom RPC endpoints
    miner: Miner<N::TxEnvelope>,
    /// allows to enabled/disable logging
    logger: LoggingManager,
    /// Tracks all active filters
    filters: Filters<N>,
    /// How transactions are ordered in the pool
    transaction_order: Arc<RwLock<TransactionOrder>>,
    /// Whether we're listening for RPC calls
    net_listening: bool,
    /// Queues lifecycle transitions for the lifecycle task, which runs them in order.
    lifecycle: mpsc::Sender<LifecycleTransition>,
    /// Serializes automatic nonce assignment through pool insertion for each sender.
    nonce_locks: Arc<RwLock<HashMap<Address, Arc<tokio::sync::Mutex<()>>>>>,
    #[cfg(test)]
    mine_detailed_test_hook: Option<Arc<MineDetailedTestHook>>,
}

// == impl EthApi<N: Network> generic methods ==

impl<N: Network> EthApi<N> {
    /// Creates a new instance and spawns its lifecycle task.
    ///
    /// Must be called within a Tokio runtime.
    #[expect(clippy::too_many_arguments)]
    pub fn new(
        pool: Arc<Pool<N::TxEnvelope>>,
        backend: Arc<backend::mem::Backend<N>>,
        signers: Arc<Vec<Box<dyn Signer<N>>>>,
        fee_history_cache: FeeHistoryCache,
        fee_history_limit: u64,
        miner: Miner<N::TxEnvelope>,
        logger: LoggingManager,
        filters: Filters<N>,
        transactions_order: TransactionOrder,
    ) -> Self {
        let (lifecycle, mut transitions) = mpsc::channel(LIFECYCLE_QUEUE_CAPACITY);
        // The task owns each accepted transition, so it completes even if its caller is dropped.
        // It exits after the last API handle drops the sender.
        tokio::spawn(async move {
            while let Some(transition) = transitions.recv().await {
                transition.await;
            }
        });
        Self {
            pool,
            pool_snapshots: Arc::new(Mutex::new(HashMap::default())),
            backend,
            is_mining: true,
            signers,
            fee_history_cache,
            fee_history_limit,
            miner,
            logger,
            filters,
            net_listening: true,
            transaction_order: Arc::new(RwLock::new(transactions_order)),
            lifecycle,
            nonce_locks: Default::default(),
            #[cfg(test)]
            mine_detailed_test_hook: None,
        }
    }

    /// Returns the current gas price
    pub fn gas_price(&self) -> u128 {
        self.gas_price_for_base_fee(self.backend.base_fee())
    }

    /// Returns the gas price for a block with the given base fee.
    fn gas_price_for_base_fee(&self, base_fee: u64) -> u128 {
        if self.backend.is_eip1559() {
            if self.backend.is_min_priority_fee_enforced() {
                (base_fee as u128).saturating_add(self.lowest_suggestion_tip())
            } else {
                base_fee as u128
            }
        } else {
            self.backend.fees().raw_gas_price()
        }
    }

    /// Returns the suggested fee cap.
    ///
    /// Returns at least [MIN_SUGGESTED_PRIORITY_FEE]
    fn lowest_suggestion_tip(&self) -> u128 {
        let block_number = self.backend.best_number();
        let cache = self.fee_history_cache.lock();
        let latest_tip = self
            .backend
            .mined_block_hash_by_number(block_number)
            .and_then(|hash| cache.get(&block_number).filter(|item| item.block_hash == hash))
            .and_then(|item| item.transactions.first().map(|&(_, reward)| reward));

        latest_tip
            .or_else(|| {
                cache
                    .iter()
                    .filter(|(number, item)| {
                        self.backend.mined_block_hash_by_number(**number) == Some(item.block_hash)
                    })
                    .filter_map(|(_, item)| item.transactions.first().map(|&(_, reward)| reward))
                    .min()
            })
            .map(|fee| fee.max(MIN_SUGGESTED_PRIORITY_FEE))
            .unwrap_or(MIN_SUGGESTED_PRIORITY_FEE)
    }

    /// Returns true if auto mining is enabled, and false.
    ///
    /// Handler for ETH RPC call: `anvil_getAutomine`
    pub fn anvil_get_auto_mine(&self) -> Result<bool> {
        rpc_info!("anvil_getAutomine");
        Ok(self.miner.is_auto_mine())
    }

    /// Returns the value of mining interval, if set.
    ///
    /// Handler for ETH RPC call: `anvil_getIntervalMining`.
    pub fn anvil_get_interval_mining(&self) -> Result<Option<u64>> {
        rpc_info!("anvil_getIntervalMining");
        Ok(self.miner.get_interval())
    }

    /// Enables or disables, based on the single boolean argument, the automatic mining of new
    /// blocks with each new transaction submitted to the network.
    ///
    /// Interval mining, if enabled, keeps running.
    ///
    /// Handler for ETH RPC call: `evm_setAutomine`
    pub async fn anvil_set_auto_mine(&self, enable_automine: bool) -> Result<()> {
        rpc_info!("evm_setAutomine");
        if self.miner.is_auto_mine() == enable_automine {
            return Ok(());
        }
        let auto = if enable_automine {
            let listener = self.pool.add_ready_listener();
            let window = self.backend.node_config.read().await.transaction_coalescing_window;
            MiningMode::instant(1_000, listener).with_coalescing_window(window).into_parts().0
        } else {
            None
        };
        self.miner.update_mining_mode(|mode| MiningMode::from_parts(auto, mode.into_parts().1));
        Ok(())
    }

    /// Sets the mining behavior to interval with the given interval (seconds)
    ///
    /// Interval mining replaces automine. An interval of zero only stops interval mining.
    ///
    /// Handler for ETH RPC call: `evm_setIntervalMining`
    pub fn anvil_set_interval_mining(&self, secs: u64) -> Result<()> {
        rpc_info!("evm_setIntervalMining");
        let interval = (secs != 0).then(|| {
            let block_time = Duration::from_secs(secs);

            // This ensures that memory limits are stricter in interval-mine mode
            self.backend.update_interval_mine_block_time(block_time);

            FixedBlockTimeMiner::new(block_time)
        });
        self.miner.update_mining_mode(|mode| {
            let auto = if interval.is_none() { mode.into_parts().0 } else { None };
            MiningMode::from_parts(auto, interval)
        });
        Ok(())
    }

    /// Pauses or resumes automatic block production.
    ///
    /// While paused, the block time interval keeps ticking but blocks that come due are skipped,
    /// so the next block is mined on the first tick after mining resumes. Once this returns with
    /// `paused` set, no automatic block is mined until mining resumes.
    ///
    /// Handler for RPC call: `anvil_setMiningPaused`
    pub async fn anvil_set_mining_paused(&self, paused: bool) -> Result<()> {
        rpc_info!("anvil_setMiningPaused");
        self.miner.set_paused(paused);
        if paused {
            // Wait for a block that is already being mined. Candidates that take the lock after
            // this are skipped by the mining task.
            drop(self.backend.lock_mining().await);
        }
        Ok(())
    }

    /// Returns `true` if automatic block production is paused.
    ///
    /// Handler for RPC call: `anvil_getMiningPaused`
    pub fn anvil_get_mining_paused(&self) -> Result<bool> {
        rpc_info!("anvil_getMiningPaused");
        Ok(self.miner.is_paused())
    }

    /// Removes transactions from the pool
    ///
    /// Handler for RPC call: `anvil_dropTransaction`
    pub async fn anvil_drop_transaction(&self, tx_hash: B256) -> Result<Option<B256>> {
        rpc_info!("anvil_dropTransaction");
        let dropped = self.pool.drop_transaction(tx_hash).map(|tx| tx.hash());
        // The dropped transaction may have kept ready ones out of earlier blocks.
        if dropped.is_some() {
            self.miner.retry_ready_transactions(Duration::ZERO);
        }
        Ok(dropped)
    }

    /// Removes all transactions from the pool
    ///
    /// Handler for RPC call: `anvil_dropAllTransactions`
    pub async fn anvil_drop_all_transactions(&self) -> Result<()> {
        rpc_info!("anvil_dropAllTransactions");
        self.pool.clear();
        Ok(())
    }

    /// Clears all transactions from the pool.
    ///
    /// Handler for RPC call: `debug_clearTxpool`
    pub async fn debug_clear_txpool(&self) -> Result<()> {
        rpc_info!("debug_clearTxpool");
        self.pool.clear();
        Ok(())
    }

    pub async fn anvil_set_chain_id(&self, chain_id: u64) -> Result<()> {
        rpc_info!("anvil_setChainId");
        self.backend.set_chain_id(chain_id);
        #[cfg(feature = "base")]
        self.invalidate_base_eip8130_pool();
        Ok(())
    }

    /// Invalidates EIP-8130 admission state after out-of-band state mutation.
    #[cfg(feature = "base")]
    fn invalidate_base_eip8130_pool(&self) {
        if self.backend.is_base() {
            let _ = self.pool.clear_transaction_type(EIP8130_TRANSACTION_TYPE);
        }
    }

    /// Modifies the balance of an account.
    ///
    /// Handler for RPC call: `anvil_setBalance`
    pub async fn anvil_set_balance(&self, address: Address, balance: U256) -> Result<()> {
        rpc_info!("anvil_setBalance");
        self.backend.set_balance(address, balance).await?;
        #[cfg(feature = "base")]
        self.invalidate_base_eip8130_pool();
        Ok(())
    }

    /// Sets the code of a contract.
    ///
    /// Native Tempo precompiles reject empty and unchanged writes as well to preserve their account
    /// markers. For TIP20, nonempty code marks the token as initialized.
    ///
    /// Handler for RPC call: `anvil_setCode`
    pub async fn anvil_set_code(&self, address: Address, code: Bytes) -> Result<()> {
        rpc_info!("anvil_setCode");
        // Check the precompile under the write guard so a reset cannot change the hardfork first.
        let mut db = self.backend.get_db().write().await;
        if self.backend.is_tempo()
            && let Some(name) =
                backend::tempo::native_precompile_name(address, self.backend.tempo_hardfork())
        {
            return Err(RpcError::invalid_params(format!(
                "cannot set code for native Tempo precompile {name} at {address}: calls are handled natively and do not execute account bytecode; code writes are rejected to preserve native account markers, including TIP20 initialization"
            ))
            .into());
        }
        db.set_code(address, code)?;
        drop(db);
        #[cfg(feature = "base")]
        self.invalidate_base_eip8130_pool();
        Ok(())
    }

    /// Sets the nonce of an address.
    ///
    /// Handler for RPC call: `anvil_setNonce`
    pub async fn anvil_set_nonce(&self, address: Address, nonce: U256) -> Result<()> {
        rpc_info!("anvil_setNonce");
        // Admission reads the nonce under this lock, so no transaction admitted against the old
        // nonce can reach the pool after the update below.
        let _mining = self.backend.lock_mining().await;
        self.backend.set_nonce(address, nonce).await?;
        // Drop the Base EIP-8130 transactions first, so they do not take the transactions that
        // the new nonce promotes with them.
        #[cfg(feature = "base")]
        self.invalidate_base_eip8130_pool();
        // Drop the transactions that the new nonce made stale, before the ready ones are
        // relinked.
        self.pool.prune_account_nonces(&[(address, nonce.saturating_to())].into_iter().collect());
        self.pool.set_sender_nonce(address, nonce.saturating_to());
        // Pruning a stale transaction may unblock its dependents without announcing them.
        self.miner.retry_ready_transactions(Duration::ZERO);
        Ok(())
    }

    /// Writes a single slot of the account's storage.
    ///
    /// Handler for RPC call: `anvil_setStorageAt`
    pub async fn anvil_set_storage_at(
        &self,
        address: Address,
        slot: U256,
        val: B256,
    ) -> Result<bool> {
        rpc_info!("anvil_setStorageAt");
        self.backend.set_storage_at(address, slot, val).await?;
        #[cfg(feature = "base")]
        self.invalidate_base_eip8130_pool();
        Ok(true)
    }

    /// Enable or disable logging.
    ///
    /// Handler for RPC call: `anvil_setLoggingEnabled`
    pub async fn anvil_set_logging(&self, enable: bool) -> Result<()> {
        rpc_info!("anvil_setLoggingEnabled");
        self.logger.set_enabled(enable);
        Ok(())
    }

    /// Set the minimum gas price for the node.
    ///
    /// Handler for RPC call: `anvil_setMinGasPrice`
    pub async fn anvil_set_min_gas_price(&self, gas: U256) -> Result<()> {
        rpc_info!("anvil_setMinGasPrice");
        if self.backend.is_eip1559() {
            return Err(RpcError::invalid_params(
                "anvil_setMinGasPrice is not supported when EIP-1559 is active",
            )
            .into());
        }
        self.backend.set_gas_price(gas.saturating_to());
        Ok(())
    }

    /// Sets the base fee of the next block.
    ///
    /// Handler for RPC call: `anvil_setNextBlockBaseFeePerGas`
    pub async fn anvil_set_next_block_base_fee_per_gas(&self, basefee: U256) -> Result<()> {
        rpc_info!("anvil_setNextBlockBaseFeePerGas");
        if !self.backend.is_eip1559() {
            return Err(RpcError::invalid_params(
                "anvil_setNextBlockBaseFeePerGas is only supported when EIP-1559 is active",
            )
            .into());
        }
        // Mining replaces the base fee when it publishes a block. Under this lock no block is
        // being mined, so the value applies to the next block.
        let _mining = self.backend.lock_mining().await;
        self.backend.set_base_fee(basefee.saturating_to());
        // A lower base fee may make waiting transactions mineable.
        self.miner.retry_ready_transactions(Duration::ZERO);
        Ok(())
    }

    /// Sets the coinbase address.
    ///
    /// Handler for RPC call: `anvil_setCoinbase`
    pub async fn anvil_set_coinbase(&self, address: Address) -> Result<()> {
        rpc_info!("anvil_setCoinbase");
        self.backend.set_coinbase(address);
        Ok(())
    }

    /// Sets the `prevrandao` value of the next block.
    ///
    /// This is a one-shot override: it applies to the next mined block only, after which anvil
    /// resumes deriving `prevrandao` from the parent hash and block number.
    ///
    /// Handler for RPC call: `anvil_setNextBlockPrevRandao`
    pub async fn anvil_set_next_block_prevrandao(&self, prevrandao: B256) -> Result<()> {
        rpc_info!("anvil_setNextBlockPrevRandao");
        self.backend.set_next_block_prevrandao(prevrandao);
        Ok(())
    }

    /// Sets the parent beacon block root of the next block.
    ///
    /// This is a one-shot override: it applies to the next mined block only, after which anvil
    /// resumes using the zero root. From Cancun the root is stored by the EIP-4788 beacon roots
    /// contract when the block is mined.
    ///
    /// Handler for RPC call: `anvil_setNextBlockParentBeaconBlockRoot`
    pub async fn anvil_set_next_block_parent_beacon_block_root(&self, root: B256) -> Result<()> {
        rpc_info!("anvil_setNextBlockParentBeaconBlockRoot");
        self.backend.set_next_block_parent_beacon_block_root(root);
        Ok(())
    }

    /// Retrieves the Anvil node configuration params.
    ///
    /// Handler for RPC call: `anvil_nodeInfo`
    pub async fn anvil_node_info(&self) -> Result<WithOtherFields<NodeInfo>> {
        rpc_info!("anvil_nodeInfo");
        // Lifecycle transitions publish under the database write lock.
        let _epoch = self.backend.get_db().read().await;

        let evm_env = self.backend.evm_env().read().clone();
        let fork_config = self.backend.get_fork();
        let tx_order = self.transaction_order.read();
        let hard_fork = self.backend.hardfork().name();

        let mut node_info = WithOtherFields::new(NodeInfo {
            current_block_number: self.backend.best_number(),
            current_block_timestamp: evm_env.block_env.timestamp.saturating_to(),
            current_block_hash: self.backend.best_hash(),
            hard_fork,
            transaction_order: match *tx_order {
                TransactionOrder::Fifo => "fifo".to_string(),
                TransactionOrder::Fees => "fees".to_string(),
            },
            environment: NodeEnvironment {
                base_fee: self.backend.base_fee() as u128,
                chain_id: self.backend.chain_id().to::<u64>(),
                gas_limit: self.backend.gas_limit(),
                gas_price: self.gas_price(),
            },
            fork_config: fork_config
                .map(|fork| {
                    let config = fork.config.read();

                    NodeForkConfig {
                        fork_url: config.eth_rpc_url().map(redact_url),
                        fork_block_number: Some(config.block_number),
                        fork_retry_backoff: Some(config.backoff.as_millis()),
                    }
                })
                .unwrap_or_default(),
            // Always emit the execution profile. Older Anvil versions omitted plain Ethereum, so
            // consumers must still treat `None` as legacy unspecified metadata.
            network: Some(self.backend.execution_profile_name().to_string()),
        });
        // Forks of this node price blobs with these params, which can differ from those of the
        // reported hardfork when this node is itself a fork.
        node_info
            .other
            .insert_value(
                "blobParams".to_string(),
                NodeBlobParams::from(self.backend.blob_params()),
            )
            .map_err(|err| BlockchainError::Internal(err.to_string()))?;
        Ok(node_info)
    }

    /// Retrieves metadata about the Anvil instance.
    ///
    /// Handler for RPC call: `anvil_metadata`
    pub async fn anvil_metadata(&self) -> Result<Metadata> {
        rpc_info!("anvil_metadata");
        // Lifecycle transitions publish under the database write lock.
        let _epoch = self.backend.get_db().read().await;
        let fork_config = self.backend.get_fork();

        Ok(Metadata {
            client_version: CLIENT_VERSION.to_string(),
            client_semver: Some(SEMVER_VERSION.to_string()),
            client_commit_sha: Some(COMMIT_SHA.to_string()),
            chain_id: self.backend.chain_id().to::<u64>(),
            latest_block_hash: self.backend.best_hash(),
            latest_block_number: self.backend.best_number(),
            instance_id: self.backend.instance_id(),
            forked_network: fork_config.map(|cfg| ForkedNetwork {
                chain_id: cfg.chain_id(),
                fork_block_number: cfg.block_number(),
                fork_block_hash: cfg.block_hash(),
            }),
            snapshots: self.backend.list_state_snapshots(),
        })
    }

    pub async fn anvil_remove_pool_transactions(&self, address: Address) -> Result<()> {
        rpc_info!("anvil_removePoolTransactions");
        // The removed transactions may have kept ready ones out of earlier blocks.
        if !self.pool.remove_transactions_by_address(address).is_empty() {
            self.miner.retry_ready_transactions(Duration::ZERO);
        }
        Ok(())
    }

    /// Snapshot the state of the blockchain at the current block.
    ///
    /// Handler for RPC call: `evm_snapshot`
    pub async fn evm_snapshot(&self) -> Result<U256> {
        rpc_info!("evm_snapshot");
        let _mining = self.backend.lock_mining().await;
        let pool = self.pool.snapshot();
        let id = self.backend.create_state_snapshot().await;
        self.pool_snapshots.lock().insert(id, pool);
        Ok(id)
    }

    /// Jump forward in time by the given amount of time, in seconds.
    ///
    /// Handler for RPC call: `evm_increaseTime`
    pub async fn evm_increase_time(&self, seconds: U256) -> Result<i64> {
        rpc_info!("evm_increaseTime");
        Ok(self.backend.time().increase_time(seconds.try_into().unwrap_or(u64::MAX)) as i64)
    }

    /// Similar to `evm_increaseTime` but takes the exact timestamp that you want in the next block
    ///
    /// Handler for RPC call: `evm_setNextBlockTimestamp`
    pub fn evm_set_next_block_timestamp(&self, seconds: u64) -> Result<()> {
        rpc_info!("evm_setNextBlockTimestamp");
        self.backend.time().set_next_block_timestamp(seconds)
    }

    /// Sets the specific timestamp and returns the number of seconds between the given timestamp
    /// and the current time.
    ///
    /// The `timestamp` is in seconds. The `evm_setTime` JSON-RPC method accepts both seconds and
    /// milliseconds (values above 1e12 are treated as milliseconds); the RPC handler normalises
    /// the input to seconds before calling this function.
    ///
    /// Handler for RPC call: `evm_setTime`
    pub fn evm_set_time(&self, timestamp: u64) -> Result<u64> {
        rpc_info!("evm_setTime");
        let now = self.backend.time().current_wall_timestamp();
        self.backend.time().set_time(timestamp);

        // number of seconds between the given timestamp and the current time.
        let offset = timestamp.saturating_sub(now);
        Ok(offset)
    }

    /// Set the next block gas limit
    ///
    /// Handler for RPC call: `evm_setBlockGasLimit`
    pub fn evm_set_block_gas_limit(&self, gas_limit: U256) -> Result<bool> {
        rpc_info!("evm_setBlockGasLimit");
        self.backend.set_gas_limit(gas_limit.saturating_to());
        Ok(true)
    }

    /// Sets an interval for the block timestamp
    ///
    /// Handler for RPC call: `anvil_setBlockTimestampInterval`
    pub fn evm_set_block_timestamp_interval(&self, seconds: u64) -> Result<()> {
        rpc_info!("anvil_setBlockTimestampInterval");
        self.backend.time().set_block_timestamp_interval(seconds);
        Ok(())
    }

    /// Sets an interval for the block timestamp
    ///
    /// Handler for RPC call: `anvil_removeBlockTimestampInterval`
    pub fn evm_remove_block_timestamp_interval(&self) -> Result<bool> {
        rpc_info!("anvil_removeBlockTimestampInterval");
        Ok(self.backend.time().remove_block_timestamp_interval())
    }

    /// Sets the backend rpc url
    ///
    /// Handler for ETH RPC call: `anvil_setRpcUrl`
    pub async fn anvil_set_rpc_url(&self, url: String) -> Result<()> {
        rpc_info!("anvil_setRpcUrl");
        let api = self.clone();
        self.run_lifecycle_transition(async move { api.set_rpc_url(url).await }).await
    }

    /// Replaces the fork RPC URL on the lifecycle task.
    async fn set_rpc_url(&self, url: String) -> Result<()> {
        let staged_fork = if let Some(fork) = self.backend.get_fork() {
            let mut validation_config = self.backend.node_config.read().await.clone();
            validation_config.warn_if_fork_headers_withheld(&url);
            let (expected_identity, block_number, block_hash) = {
                let config = fork.config.read();
                (config.endpoint_identity, config.block_number, config.block_hash)
            };
            // A new URL replaces an offline discovery hint. Resolve the actual source identity so
            // unsupported networks cannot be hidden behind the previous endpoint's hint.
            validation_config.fork_chain_id = None;
            let (provider, endpoint_identity, tempo_epoch_length) = validation_config
                .replacement_fork_provider(
                    &url,
                    expected_identity,
                    block_number,
                    block_hash,
                    self.instance_id(),
                )
                .await?;
            // Consensus is already built, so a replacement cannot change its schedule.
            if let Some(epoch_length) = tempo_epoch_length
                && epoch_length.get() != self.backend.tempo_consensus_identity().await?.epoch_length
            {
                return Err(BlockchainError::Message(
                    "replacement fork endpoint reveals a different Tempo epoch length; use \
                     anvil_reset to rebuild consensus"
                        .to_string(),
                ));
            }
            // The fork database's worker reads missing state with its own provider.
            let backend_provider = validation_config.fork_provider(&url)?;
            validation_config.fork_urls = vec![url.clone()];
            let source_id = validation_config.fork_source_id(&url);
            Some((fork, provider, (backend_provider, source_id), endpoint_identity))
        } else {
            None
        };

        let _mining = self.backend.lock_mining().await;
        if let Some((fork, _, (backend_provider, source_id), _)) = &staged_fork {
            fork.database
                .read()
                .await
                .maybe_set_fork_source(backend_provider.clone(), *source_id)
                .map_err(BlockchainError::Message)?;
        }
        let mut node_config = self.backend.node_config.write().await;
        if let Some((fork, provider, _, endpoint_identity)) = staged_fork {
            let mut config = fork.config.write();
            trace!(target: "backend", "Updated fork rpc from \"{}\" to \"{}\"", config.eth_rpc_url().map(redact_url).unwrap_or_else(|| "none".to_string()), redact_url(&url));
            config.provider = provider;
            config.fork_urls = vec![url.clone()];
            config.fork_chain_id = None;
            config.endpoint_identity = endpoint_identity;
            node_config.fork_endpoint_is_anvil = endpoint_identity.is_authoritative();
        }
        // Keep node_config in sync so a subsequent URL-less fork reset uses the updated endpoint.
        node_config.fork_urls = vec![url];
        node_config.fork_chain_id = None;
        Ok(())
    }

    /// Returns the number of transactions currently pending for inclusion in the next block(s), as
    /// well as the ones that are being scheduled for future execution only.
    /// Ref: [Here](https://geth.ethereum.org/docs/rpc/ns-txpool#txpool_status)
    ///
    /// Handler for ETH RPC call: `txpool_status`
    pub async fn txpool_status(&self) -> Result<TxpoolStatus> {
        rpc_info!("txpool_status");
        Ok(self.pool.txpool_status())
    }

    /// Executes the future on a new blocking task.
    async fn on_blocking_task<C, F, R>(&self, c: C) -> Result<R>
    where
        C: FnOnce(Self) -> F,
        F: Future<Output = Result<R>> + Send + 'static,
        R: Send + 'static,
    {
        let (tx, rx) = oneshot::channel();
        let this = self.clone();
        let f = c(this);
        tokio::task::spawn_blocking(move || {
            tokio::runtime::Handle::current().block_on(async move {
                let res = f.await;
                let _ = tx.send(res);
            })
        });
        rx.await.map_err(|_| BlockchainError::Internal("blocking task panicked".to_string()))?
    }

    /// Returns the chain ID used for transaction
    pub fn chain_id(&self) -> u64 {
        self.backend.chain_id().to::<u64>()
    }

    /// Returns the configured fork, if any.
    pub fn get_fork(&self) -> Option<ClientFork> {
        self.backend.get_fork()
    }

    /// Returns the current instance's ID.
    pub fn instance_id(&self) -> B256 {
        self.backend.instance_id()
    }

    /// Returns the first signer that can sign for the given address
    #[expect(clippy::borrowed_box)]
    pub fn get_signer(&self, address: Address) -> Option<&Box<dyn Signer<N>>> {
        self.signers.iter().find(|signer| signer.is_signer_for(address))
    }

    /// Returns a new listeners for ready transactions
    pub fn new_ready_transactions(&self) -> Receiver<TxHash> {
        self.pool.add_ready_listener()
    }

    /// Returns a ready-transaction stream that ends if its bounded listener overflows.
    pub(crate) fn new_ready_transaction_subscription(&self) -> Receiver<TxHash> {
        self.pool.add_ready_subscription_listener()
    }

    /// Returns true if forked
    pub fn is_fork(&self) -> bool {
        self.backend.is_fork()
    }

    /// Returns the current state root
    pub async fn state_root(&self) -> Option<B256> {
        self.backend.get_db().read().await.maybe_state_root()
    }

    /// Returns true if the `addr` is currently impersonated
    pub fn is_impersonated(&self, addr: Address) -> bool {
        self.backend.cheats().is_impersonated(addr)
    }

    /// Returns a new accessor for certain storage elements
    pub fn storage_info(&self) -> StorageInfo<N> {
        StorageInfo::new(Arc::clone(&self.backend))
    }

    /// Handler for RPC call: `anvil_getBlobByHash`
    #[allow(clippy::large_stack_frames)]
    pub fn anvil_get_blob_by_versioned_hash(
        &self,
        hash: B256,
    ) -> Result<Option<alloy_consensus::Blob>> {
        rpc_info!("anvil_getBlobByHash");
        Ok(self.backend.get_blob_by_versioned_hash(hash)?)
    }

    /// Returns the blobs for a Beacon API `block_id`.
    ///
    /// With `--block-time`, a numeric `block_id` is a beacon slot whose length is the block time
    /// rounded up to whole seconds, as beacon clients address blobs by slot.
    ///
    /// Handler for Beacon API call: `GET /eth/v1/beacon/blobs/{block_id}`
    pub async fn anvil_get_blobs_by_block_id(
        &self,
        block_id: impl Into<BlockId>,
        versioned_hashes: Vec<B256>,
    ) -> Result<Option<Vec<Blob>>> {
        rpc_info!("anvil_getBlobsByBlockId");
        let block_id = block_id.into();
        let block_time = self.backend.node_config.read().await.block_time;
        if let BlockId::Number(BlockNumber::Number(slot)) = block_id
            && let Some(block_time) = block_time
        {
            let seconds_per_slot = block_time.as_secs() + u64::from(block_time.subsec_nanos() != 0);
            return Ok(self.backend.get_blobs_by_slot(slot, seconds_per_slot, &versioned_hashes));
        }
        Ok(self.backend.get_blobs_by_block_id(block_id, versioned_hashes)?)
    }

    /// Returns the genesis time for the Beacon chain
    ///
    /// Handler for Beacon API call: `GET /eth/v1/beacon/genesis`
    pub fn anvil_get_genesis_time(&self) -> Result<u64> {
        rpc_info!("anvil_getGenesisTime");
        Ok(self.backend.genesis_time())
    }

    /// Returns the UNIX wall time in milliseconds when the current head was installed.
    ///
    /// Handler for RPC call: `anvil_getLastBlockWallTime`
    pub fn anvil_get_last_block_wall_time(&self) -> Result<u64> {
        rpc_info!("anvil_getLastBlockWallTime");
        Ok(self.backend.time().last_block_wall_time())
    }

    /// Reset the fork to a fresh forked state, and optionally update the fork config.
    ///
    /// If `forking` is `None` then this will disable forking entirely.
    ///
    /// Handler for RPC call: `anvil_reset`
    pub async fn anvil_reset(&self, forking: Option<Forking>) -> Result<()> {
        rpc_info!("anvil_reset");
        let api = self.clone();
        self.run_lifecycle_transition(async move { api.reset(forking).await }).await
    }

    /// Resets the node on the lifecycle task.
    async fn reset(&self, forking: Option<Forking>) -> Result<()> {
        let mining;
        let warning = if let Some(forking) = forking {
            let staged = self.backend.prepare_fork_reset(forking, self.instance_id()).await?;
            // Stop an old-context block before publishing the replacement DB and environment.
            mining = self.backend.lock_mining().await;
            self.backend.commit_fork_reset(staged).await?
        } else {
            // Unlike fork preparation, memory preparation does no remote I/O. Keep it and its
            // publication under one mining guard.
            mining = self.backend.lock_mining().await;
            let staged = self.backend.prepare_memory_reset().await?;
            self.backend.commit_memory_reset(staged).await?;
            None
        };
        self.pool.clear();
        self.pool_snapshots.lock().clear();
        self.fee_history_cache.lock().clear();
        drop(mining);
        // Diagnostics describe the completed reset and must not hold its state locks.
        if let Some(warning) = warning {
            let _ = sh_warn!("{warning}");
        }
        Ok(())
    }

    /// Revert the state of the blockchain to a previous snapshot.
    /// Takes a single parameter, which is the snapshot id to revert to.
    ///
    /// Handler for RPC call: `evm_revert`
    pub async fn evm_revert(&self, id: U256) -> Result<bool>
    where
        N::ReceiptEnvelope: TxReceipt<Log = alloy_primitives::Log>,
    {
        rpc_info!("evm_revert");
        let _mining = self.backend.lock_mining().await;
        let reverted = self.backend.revert_state_snapshot(id).await?;
        if reverted {
            let pool = {
                let mut snapshots = self.pool_snapshots.lock();
                let pool = snapshots.remove(&id);
                snapshots.retain(|snapshot_id, _| *snapshot_id < id);
                pool
            };
            if let Some(pool) = pool {
                self.pool.restore(pool);
            }
        }
        Ok(reverted)
    }

    /// Send transactions impersonating specific account and contract addresses.
    ///
    /// Handler for ETH RPC call: `anvil_impersonateAccount`
    pub async fn anvil_impersonate_account(&self, address: Address) -> Result<()> {
        rpc_info!("anvil_impersonateAccount");
        self.backend.impersonate(address);
        Ok(())
    }

    /// Stops impersonating an account if previously set with `anvil_impersonateAccount`.
    ///
    /// Handler for ETH RPC call: `anvil_stopImpersonatingAccount`
    pub async fn anvil_stop_impersonating_account(&self, address: Address) -> Result<()> {
        rpc_info!("anvil_stopImpersonatingAccount");
        self.backend.stop_impersonating(address);
        Ok(())
    }

    /// If set to true will make every account impersonated
    ///
    /// Handler for ETH RPC call: `anvil_autoImpersonateAccount`
    pub async fn anvil_auto_impersonate_account(&self, enabled: bool) -> Result<()> {
        rpc_info!("anvil_autoImpersonateAccount");
        self.backend.auto_impersonate_account(enabled);
        Ok(())
    }

    /// Registers a new address and signature pair to impersonate.
    pub async fn anvil_impersonate_signature(
        &self,
        signature: Bytes,
        address: Address,
    ) -> Result<()> {
        rpc_info!("anvil_impersonateSignature");
        self.backend.impersonate_signature(signature, address).await
    }

    /// Returns a new block event stream that yields Notifications when a new block was added or
    /// when logs were removed from the canonical chain due to a reorg
    pub fn new_block_notifications(&self) -> ChainNotifications {
        self.backend.new_block_notifications()
    }

    /// Returns the current client version.
    ///
    /// Handler for ETH RPC call: `web3_clientVersion`
    pub fn client_version(&self) -> Result<String> {
        rpc_info!("web3_clientVersion");
        Ok(CLIENT_VERSION.to_string())
    }

    /// Returns Keccak-256 (not the standardized SHA3-256) of the given data.
    ///
    /// Handler for ETH RPC call: `web3_sha3`
    pub fn sha3(&self, bytes: Bytes) -> Result<String> {
        rpc_info!("web3_sha3");
        let hash = alloy_primitives::keccak256(bytes.as_ref());
        Ok(alloy_primitives::hex::encode_prefixed(&hash[..]))
    }

    /// Returns protocol version encoded as a string (quotes are necessary).
    ///
    /// Handler for ETH RPC call: `eth_protocolVersion`
    pub fn protocol_version(&self) -> Result<u64> {
        rpc_info!("eth_protocolVersion");
        Ok(1)
    }

    /// Returns the number of hashes per second that the node is mining with.
    ///
    /// Handler for ETH RPC call: `eth_hashrate`
    pub fn hashrate(&self) -> Result<U256> {
        rpc_info!("eth_hashrate");
        Ok(U256::ZERO)
    }

    /// Returns the client coinbase address.
    ///
    /// Handler for ETH RPC call: `eth_coinbase`
    pub fn author(&self) -> Result<Address> {
        rpc_info!("eth_coinbase");
        Ok(self.backend.coinbase())
    }

    /// Returns true if client is actively mining new blocks.
    ///
    /// Handler for ETH RPC call: `eth_mining`
    pub fn is_mining(&self) -> Result<bool> {
        rpc_info!("eth_mining");
        Ok(self.is_mining)
    }

    /// Returns the chain ID used for transaction signing at the
    /// current best block. None is returned if not
    /// available.
    ///
    /// Handler for ETH RPC call: `eth_chainId`
    pub fn eth_chain_id(&self) -> Result<Option<U64>> {
        rpc_info!("eth_chainId");
        Ok(Some(self.backend.chain_id().to::<U64>()))
    }

    /// Returns the same as `chain_id`
    ///
    /// Handler for ETH RPC call: `eth_networkId`
    pub fn network_id(&self) -> Result<Option<String>> {
        rpc_info!("eth_networkId");
        let chain_id = self.backend.chain_id().to::<u64>();
        Ok(Some(format!("{chain_id}")))
    }

    /// Returns true if client is actively listening for network connections.
    ///
    /// Handler for ETH RPC call: `net_listening`
    pub fn net_listening(&self) -> Result<bool> {
        rpc_info!("net_listening");
        Ok(self.net_listening)
    }

    /// Returns the number of peers connected to the node, which is always zero.
    ///
    /// Handler for ETH RPC call: `net_peerCount`
    pub fn net_peer_count(&self) -> Result<U64> {
        rpc_info!("net_peerCount");
        Ok(U64::ZERO)
    }

    /// Returns the current gas price
    fn eth_gas_price(&self) -> Result<U256> {
        rpc_info!("eth_gasPrice");
        Ok(U256::from(self.gas_price()))
    }

    /// Returns the base fee for the next block, or null before London.
    ///
    /// Handler for ETH RPC call: `eth_baseFee`
    pub fn base_fee(&self) -> Result<Option<U256>> {
        rpc_info!("eth_baseFee");
        Ok(self.backend.is_eip1559().then(|| U256::from(self.backend.base_fee())))
    }

    /// Returns the excess blob gas and current blob gas price
    pub fn excess_blob_gas_and_price(&self) -> Result<Option<BlobExcessGasAndPrice>> {
        Ok(self.backend.excess_blob_gas_and_price())
    }

    /// Returns a fee per gas that is an estimate of how much you can pay as a priority fee, or
    /// 'tip', to get a transaction included in the current block.
    ///
    /// Handler for ETH RPC call: `eth_maxPriorityFeePerGas`
    pub fn gas_max_priority_fee_per_gas(&self) -> Result<U256> {
        self.max_priority_fee_per_gas()
    }

    /// Returns the base fee per blob required to send an EIP-4844 tx.
    ///
    /// Handler for ETH RPC call: `eth_blobBaseFee`
    pub fn blob_base_fee(&self) -> Result<U256> {
        Ok(U256::from(self.backend.fees().base_fee_per_blob_gas()))
    }

    /// Returns the block gas limit
    pub fn gas_limit(&self) -> U256 {
        U256::from(self.backend.gas_limit())
    }

    /// Returns the accounts list
    ///
    /// Handler for ETH RPC call: `eth_accounts`
    pub fn accounts(&self) -> Result<Vec<Address>> {
        rpc_info!("eth_accounts");
        let mut unique = AddressSet::default();
        let mut accounts = Vec::new();
        for signer in self.signers.iter() {
            accounts.extend(signer.accounts().into_iter().filter(|acc| unique.insert(*acc)));
        }
        accounts.extend(
            self.backend
                .cheats()
                .impersonated_accounts()
                .into_iter()
                .filter(|acc| unique.insert(*acc)),
        );
        Ok(accounts)
    }

    /// Returns the number of most recent block.
    ///
    /// Handler for ETH RPC call: `eth_blockNumber`
    pub fn block_number(&self) -> Result<U256> {
        rpc_info!("eth_blockNumber");
        Ok(U256::from(self.backend.best_number()))
    }

    /// Returns block with given hash.
    ///
    /// Handler for ETH RPC call: `eth_getBlockByHash`
    pub async fn block_by_hash(&self, hash: B256) -> Result<Option<AnyRpcBlock>> {
        rpc_info!("eth_getBlockByHash");
        self.backend.block_by_hash(hash).await
    }

    /// Returns block header with given hash.
    ///
    /// Handler for ETH RPC call: `eth_getHeaderByHash`
    pub async fn header_by_hash(
        &self,
        hash: B256,
    ) -> Result<Option<WithOtherFields<AnyRpcHeader>>> {
        rpc_info!("eth_getHeaderByHash");
        Ok(self.backend.block_by_hash(hash).await?.map(rpc_header))
    }

    /// Returns a _full_ block with given hash.
    ///
    /// Handler for ETH RPC call: `eth_getBlockByHash`
    pub async fn block_by_hash_full(&self, hash: B256) -> Result<Option<AnyRpcBlock>> {
        rpc_info!("eth_getBlockByHash");
        self.backend.block_by_hash_full(hash).await
    }

    /// Returns the number of transactions in a block with given hash.
    ///
    /// Handler for ETH RPC call: `eth_getBlockTransactionCountByHash`
    pub async fn block_transaction_count_by_hash(&self, hash: B256) -> Result<Option<U256>> {
        rpc_info!("eth_getBlockTransactionCountByHash");
        if let Some(count) = self.backend.with_block(hash, |block| block.body.transactions.len()) {
            return Ok(Some(U256::from(count)));
        }

        let block = self.backend.block_by_hash(hash).await?;
        Ok(block.map(|b| U256::from(b.transactions().len())))
    }

    /// Returns the number of uncles in a block with given hash.
    ///
    /// Handler for ETH RPC call: `eth_getUncleCountByBlockHash`
    pub async fn block_uncles_count_by_hash(&self, hash: B256) -> Result<U256> {
        rpc_info!("eth_getUncleCountByBlockHash");
        let block =
            self.backend.block_by_hash(hash).await?.ok_or(BlockchainError::BlockNotFound)?;
        Ok(U256::from(block.uncles.len()))
    }

    /// Returns the number of uncles in a block with given block number.
    ///
    /// Handler for ETH RPC call: `eth_getUncleCountByBlockNumber`
    pub async fn block_uncles_count_by_number(&self, block_number: BlockNumber) -> Result<U256> {
        rpc_info!("eth_getUncleCountByBlockNumber");
        let block = self
            .backend
            .block_by_number(block_number)
            .await?
            .ok_or(BlockchainError::BlockNotFound)?;
        Ok(U256::from(block.uncles.len()))
    }

    /// Signs data via [EIP-712](https://github.com/ethereum/EIPs/blob/master/EIPS/eip-712.md).
    ///
    /// Handler for ETH RPC call: `eth_signTypedData`
    pub async fn sign_typed_data(
        &self,
        _address: Address,
        _data: serde_json::Value,
    ) -> Result<String> {
        rpc_info!("eth_signTypedData");
        Err(BlockchainError::RpcUnimplemented)
    }

    /// Signs data via [EIP-712](https://github.com/ethereum/EIPs/blob/master/EIPS/eip-712.md).
    ///
    /// Handler for ETH RPC call: `eth_signTypedData_v3`
    pub async fn sign_typed_data_v3(
        &self,
        _address: Address,
        _data: serde_json::Value,
    ) -> Result<String> {
        rpc_info!("eth_signTypedData_v3");
        Err(BlockchainError::RpcUnimplemented)
    }

    /// Signs data via [EIP-712](https://github.com/ethereum/EIPs/blob/master/EIPS/eip-712.md), and includes full support of arrays and recursive data structures.
    ///
    /// Handler for ETH RPC call: `eth_signTypedData_v4`
    pub async fn sign_typed_data_v4(&self, address: Address, data: &TypedData) -> Result<String> {
        rpc_info!("eth_signTypedData_v4");
        let signer = self.get_signer(address).ok_or(BlockchainError::NoSignerAvailable)?;
        let signature = signer.sign_typed_data(address, data).await?;
        Ok(alloy_primitives::hex::encode_prefixed(signature.as_bytes()))
    }

    /// The sign method calculates an Ethereum specific signature
    ///
    /// Handler for ETH RPC call: `eth_sign`
    pub async fn sign(&self, address: Address, content: impl AsRef<[u8]>) -> Result<String> {
        rpc_info!("eth_sign");
        let signer = self.get_signer(address).ok_or(BlockchainError::NoSignerAvailable)?;
        let signature = signer.sign(address, content.as_ref()).await?;
        Ok(alloy_primitives::hex::encode_prefixed(signature.as_bytes()))
    }

    /// Returns transaction at given block hash and index.
    ///
    /// Handler for ETH RPC call: `eth_getTransactionByBlockHashAndIndex`
    pub async fn transaction_by_block_hash_and_index(
        &self,
        hash: B256,
        index: Index,
    ) -> Result<Option<AnyRpcTransaction>> {
        rpc_info!("eth_getTransactionByBlockHashAndIndex");
        self.backend.transaction_by_block_hash_and_index(hash, index).await
    }

    /// Returns an uncles at given block and index.
    ///
    /// Handler for ETH RPC call: `eth_getUncleByBlockHashAndIndex`
    pub async fn uncle_by_block_hash_and_index(
        &self,
        block_hash: B256,
        idx: Index,
    ) -> Result<Option<AnyRpcBlock>> {
        rpc_info!("eth_getUncleByBlockHashAndIndex");
        let number = self.backend.ensure_block_number(Some(BlockId::hash(block_hash))).await?;
        if let Some(fork) = self.get_fork()
            && fork.predates_fork_inclusive(number)
        {
            return Ok(fork.uncle_by_block_hash_and_index(block_hash, idx.into()).await?);
        }
        // It's impossible to have uncles outside of fork mode
        Ok(None)
    }

    /// Returns an uncles at given block and index.
    ///
    /// Handler for ETH RPC call: `eth_getUncleByBlockNumberAndIndex`
    pub async fn uncle_by_block_number_and_index(
        &self,
        block_number: BlockNumber,
        idx: Index,
    ) -> Result<Option<AnyRpcBlock>> {
        rpc_info!("eth_getUncleByBlockNumberAndIndex");
        let number = self.backend.ensure_block_number(Some(BlockId::Number(block_number))).await?;
        if let Some(fork) = self.get_fork()
            && fork.predates_fork_inclusive(number)
        {
            return Ok(fork.uncle_by_block_number_and_index(number, idx.into()).await?);
        }
        // It's impossible to have uncles outside of fork mode
        Ok(None)
    }

    /// Returns the hash of the current block, the seedHash, and the boundary condition to be met.
    ///
    /// Handler for ETH RPC call: `eth_getWork`
    pub fn work(&self) -> Result<Work> {
        rpc_info!("eth_getWork");
        Err(BlockchainError::RpcUnimplemented)
    }

    /// Returns the sync status, always be fails.
    ///
    /// Handler for ETH RPC call: `eth_syncing`
    pub fn syncing(&self) -> Result<bool> {
        rpc_info!("eth_syncing");
        Ok(false)
    }

    /// Returns the current configuration of the chain.
    /// This is useful for finding out what precompiles and system contracts are available.
    ///
    /// Note: the activation timestamp is always 0 as the configuration is set at genesis.
    /// Note: the `fork_id` is always `0x00000000` as this node does not participate in any forking
    /// on the network.
    /// Note: the `next` and `last` fields are always `null` as this node does not participate in
    /// any forking on the network.
    ///
    /// Handler for ETH RPC call: `eth_config`
    pub fn config(&self) -> Result<EthConfig> {
        rpc_info!("eth_config");
        Ok(EthConfig {
            current: EthForkConfig {
                activation_time: 0,
                blob_schedule: self.backend.blob_params(),
                chain_id: self.backend.chain_id().to::<u64>(),
                fork_id: Bytes::from_static(&[0; 4]),
                precompiles: self.backend.precompiles(),
                system_contracts: self.backend.system_contracts(),
            },
            next: None,
            last: None,
        })
    }

    /// Used for submitting a proof-of-work solution.
    ///
    /// Handler for ETH RPC call: `eth_submitWork`
    pub fn submit_work(&self, _: B64, _: B256, _: B256) -> Result<bool> {
        rpc_info!("eth_submitWork");
        Err(BlockchainError::RpcUnimplemented)
    }

    /// Used for submitting mining hashrate.
    ///
    /// Handler for ETH RPC call: `eth_submitHashrate`
    pub fn submit_hashrate(&self, _: U256, _: B256) -> Result<bool> {
        rpc_info!("eth_submitHashrate");
        Err(BlockchainError::RpcUnimplemented)
    }

    /// Introduced in EIP-1559 for getting information on the appropriate priority fee to use.
    ///
    /// Handler for ETH RPC call: `eth_feeHistory`
    pub async fn fee_history(
        &self,
        block_count: U256,
        newest_block: BlockNumber,
        reward_percentiles: Vec<f64>,
    ) -> Result<FeeHistory>
    where
        N::ReceiptEnvelope: TxReceipt<Log = alloy_primitives::Log>,
    {
        rpc_info!("eth_feeHistory");

        if reward_percentiles.iter().any(|p| !(0.0..=100.0).contains(p))
            || reward_percentiles.windows(2).any(|pair| pair[0] >= pair[1])
        {
            return Err(FeeHistoryError::InvalidRewardPercentiles.into());
        }
        if block_count.is_zero() {
            return Ok(FeeHistory::default());
        }

        // max number of blocks in the requested range

        let number = self.backend.convert_block_number(Some(newest_block));

        // Snapshot the fork block once so the early return here and the pre-fork split below agree
        // on the same value. Reading it a second time lets an `anvil_reset` move the fork between
        // the reads: the newest block could clear this early return, then the split treats the
        // whole range as pre-fork and tacks on a stray local next-block fee.
        let fork = self.get_fork();
        let fork_block = fork.as_ref().map(|fork| fork.block_number());

        // check if the number predates the fork, if in fork mode
        if let (Some(fork), Some(fork_block)) = (fork.as_ref(), fork_block) {
            // if we're still at the forked block we don't have any history and can't compute it
            // efficiently, instead we fetch it from the fork
            if number <= fork_block {
                return fork
                    .fee_history(
                        block_count.saturating_to(),
                        BlockNumber::Number(number),
                        &reward_percentiles,
                    )
                    .await
                    .map_err(BlockchainError::AlloyForkProvider);
            }
        }

        const MAX_BLOCK_COUNT: u64 = 1024u64;
        let block_count = block_count.saturating_to::<u64>().min(MAX_BLOCK_COUNT);

        // highest and lowest block num in the requested range
        let highest = number;
        let lowest = highest.saturating_sub(block_count.saturating_sub(1));
        // A local chain starts at its genesis number, so clamp the range to `[genesis, highest]`.
        // A newest block below genesis keeps failing as not found.
        let lowest = if fork.is_none() {
            lowest.max(self.backend.genesis_number().min(highest))
        } else {
            lowest
        };

        // only support ranges that are in cache range
        if lowest < self.backend.best_number().saturating_sub(self.fee_history_limit) {
            return Err(FeeHistoryError::InvalidBlockRange.into());
        }

        let mut response = FeeHistory {
            oldest_block: lowest,
            base_fee_per_gas: Vec::new(),
            gas_used_ratio: Vec::new(),
            reward: Some(Default::default()),
            base_fee_per_blob_gas: Default::default(),
            blob_gas_used_ratio: Default::default(),
        };
        let mut rewards = Vec::new();

        // The early return above only delegates when the *newest* block predates the fork, but a
        // range can dip below the fork block while its newest block is post-fork. Local storage
        // has no pre-fork blocks, so resolving them via `backend.get_block` below would fail.
        // Serve the pre-fork portion from the fork provider and compute only post-fork locally.
        // Reuse the `fork_block` snapshot from above so this split stays consistent with the early
        // return; we didn't return, so `fork_block < highest` and only a crossing range splits.
        let local_lowest = if let (Some(fork), Some(fork_block)) = (fork.as_ref(), fork_block) {
            if lowest <= fork_block {
                let count_pre = fork_block - lowest + 1;
                let pre = fork
                    .fee_history(count_pre, BlockNumber::Number(fork_block), &reward_percentiles)
                    .await
                    .map_err(BlockchainError::AlloyForkProvider)?;
                merge_pre_fork_fee_history(&mut response, &mut rewards, pre, fork_block);
                // Compute only post-fork blocks locally; the pre-fork portion is served above.
                fork_block + 1
            } else {
                lowest
            }
        } else {
            lowest
        };

        {
            let storage_info = self.storage_info();
            let blob_params = self.backend.blob_params();

            // Snapshot the cached entries for the whole range under a single lock. The
            // `FeeHistoryService` populates the cache asynchronously and can lag the chain head,
            // so some entries may still be missing here.
            let cached: Vec<Option<FeeHistoryCacheItem>> = {
                let cache = self.fee_history_cache.lock();
                (local_lowest..=highest).map(|n| cache.get(&n).cloned()).collect()
            };

            // Resolve the whole range into concrete items. Cache entries include their block hash
            // so a reset or reorg that reuses a block number cannot return data from the old
            // canonical chain. Compute misses and stale entries on demand without holding the
            // lock. A block that can't be found is a hard error rather than a silently dropped
            // entry, so `items` always holds exactly one entry per requested block.
            let mut warmed: Vec<(u64, FeeHistoryCacheItem)> = Vec::new();
            let mut items: Vec<FeeHistoryCacheItem> = Vec::with_capacity(cached.len());
            for (cached_item, n) in cached.into_iter().zip(local_lowest..=highest) {
                let hash = self
                    .backend
                    .block_hash_by_number(n)
                    .ok_or(FeeHistoryError::BlockNotFound(BlockNumber::Number(n)))?;
                let item = match cached_item {
                    Some(item) if item.block_hash == hash => item,
                    _ => {
                        let header = self
                            .backend
                            .with_block(hash, |block| block.header.clone())
                            .ok_or(FeeHistoryError::BlockNotFound(BlockNumber::Number(n)))?;
                        let (item, block_number) = create_fee_history_cache_item(
                            hash,
                            &header,
                            &storage_info,
                            blob_params,
                        );
                        // The block was found above, but missing stored block/receipts make the
                        // helper hand back a zero-filled item. Error out rather than serve
                        // synthetic data for a block we already confirmed exists.
                        let block_number = block_number
                            .ok_or(FeeHistoryError::BlockNotFound(BlockNumber::Number(n)))?;
                        warmed.push((block_number, item.clone()));
                        item
                    }
                };
                items.push(item);
            }

            // Warm the cache with the on-demand entries under a single lock, then trim to the
            // limit by dropping the oldest blocks so the fallback can't grow the cache unbounded.
            if !warmed.is_empty() {
                let mut cache = self.fee_history_cache.lock();
                for (block_number, item) in warmed {
                    cache.insert(block_number, item);
                }
                while cache.len() as u64 > self.fee_history_limit {
                    cache.pop_first();
                }
            }

            for item in items {
                response.base_fee_per_gas.push(item.base_fee);
                response.base_fee_per_blob_gas.push(item.base_fee_per_blob_gas.unwrap_or(0));
                response.blob_gas_used_ratio.push(item.blob_gas_used_ratio);
                response.gas_used_ratio.push(item.gas_used_ratio);

                // requested percentiles
                if !reward_percentiles.is_empty() {
                    rewards.push(item.rewards(&reward_percentiles));
                }
            }
        }

        response.reward = Some(rewards);

        // Both base-fee arrays include the block after the returned range. For a historical
        // request, use that block's header; the fee manager tracks the block after the current
        // chain head and would therefore append an unrelated value. Prefer an existing child even
        // when `highest` was the head at the start of this request, since mining can advance it.
        let next_number = highest
            .checked_add(1)
            .ok_or(FeeHistoryError::BlockNotFound(BlockNumber::Number(highest)))?;
        let (next_base_fee, next_blob_base_fee) = self
            .backend
            .fee_history_next_fees(highest)
            .await
            .ok_or(FeeHistoryError::BlockNotFound(BlockNumber::Number(next_number)))?;
        response.base_fee_per_gas.push(next_base_fee);
        response.base_fee_per_blob_gas.push(next_blob_base_fee);

        Ok(response)
    }

    /// Introduced in EIP-1159, a Geth-specific and simplified priority fee oracle.
    /// Leverages the already existing fee history cache.
    ///
    /// Returns a suggestion for a gas tip cap for dynamic fee transactions.
    ///
    /// Handler for ETH RPC call: `eth_maxPriorityFeePerGas`
    pub fn max_priority_fee_per_gas(&self) -> Result<U256> {
        rpc_info!("eth_maxPriorityFeePerGas");
        Ok(U256::from(self.lowest_suggestion_tip()))
    }

    /// Returns code by its hash
    ///
    /// Handler for RPC call: `debug_codeByHash`
    pub async fn debug_code_by_hash(
        &self,
        hash: B256,
        block_id: Option<BlockId>,
    ) -> Result<Option<Bytes>> {
        rpc_info!("debug_codeByHash");
        self.backend.debug_code_by_hash(hash, block_id).await
    }

    /// Returns the value associated with a key from the database
    /// Only supports bytecode lookups.
    ///
    /// Handler for RPC call: `debug_dbGet`
    pub async fn debug_db_get(&self, key: String) -> Result<Option<Bytes>> {
        rpc_info!("debug_dbGet");
        self.backend.debug_db_get(key).await
    }

    /// Handles reth's no-op `debug_getModifiedAccountsByNumber` endpoint.
    pub fn debug_get_modified_accounts_by_number(
        &self,
        _start_number: u64,
        _end_number: u64,
    ) -> Result<()> {
        rpc_info!("debug_getModifiedAccountsByNumber");
        Ok(())
    }

    /// Handles reth's no-op `debug_freeOSMemory` endpoint.
    pub fn debug_free_os_memory(&self) -> Result<()> {
        rpc_info!("debug_freeOSMemory");
        Ok(())
    }

    /// Executes a transaction and returns requested parity trace results.
    ///
    /// Handler for RPC call: `trace_call`
    pub async fn trace_call(
        &self,
        request: WithOtherFields<TransactionRequest>,
        trace_types: HashSet<TraceType>,
        block_id: Option<BlockId>,
    ) -> Result<TraceResults>
    where
        N: Network<TxEnvelope = FoundryTxEnvelope, ReceiptEnvelope = FoundryReceiptEnvelope>,
    {
        rpc_info!("trace_call");
        let block_id = block_id.unwrap_or_default();
        let block_request = self.trace_block_request(block_id).await?;
        let fees = FeeDetails::for_call(&request)?;
        self.on_blocking_task(|this| async move {
            this.backend.trace_call(request, fees, trace_types, block_request, block_id).await
        })
        .await
    }

    /// Returns traces for the transaction hash via parity's tracing endpoint
    ///
    /// Handler for RPC call: `trace_transaction`
    pub async fn trace_transaction(
        &self,
        tx_hash: B256,
    ) -> Result<Option<Vec<LocalizedTransactionTrace>>> {
        rpc_info!("trace_transaction");
        self.backend.trace_transaction(tx_hash).await
    }

    /// Returns traces for the transaction hash via parity's tracing endpoint
    ///
    /// Handler for RPC call: `trace_block`
    pub async fn trace_block(&self, block: BlockNumber) -> Result<Vec<LocalizedTransactionTrace>> {
        rpc_info!("trace_block");
        self.backend.trace_block(block).await
    }

    /// Returns filtered traces over blocks
    ///
    /// Handler for RPC call: `trace_filter`
    pub async fn trace_filter(
        &self,
        filter: TraceFilter,
    ) -> Result<Vec<LocalizedTransactionTrace>> {
        rpc_info!("trace_filter");
        self.backend.trace_filter(filter).await
    }

    /// Returns the transaction trace at the given trace address.
    ///
    /// Handler for RPC call: `trace_get`.
    pub async fn trace_get(
        &self,
        hash: B256,
        indices: Vec<Index>,
    ) -> Result<Option<LocalizedTransactionTrace>> {
        rpc_info!("trace_get");
        self.backend.trace_get(hash, indices).await
    }

    /// Replays all transactions in a block returning the requested traces for each transaction
    ///
    /// Handler for RPC call: `trace_replayBlockTransactions`
    pub async fn trace_replay_block_transactions(
        &self,
        block: BlockNumber,
        trace_types: HashSet<TraceType>,
    ) -> Result<Vec<TraceResultsWithTransactionHash>> {
        rpc_info!("trace_replayBlockTransactions");
        self.backend.trace_replay_block_transactions(block, trace_types).await
    }

    /// Replays a transaction returning the requested traces.
    ///
    /// Handler for RPC call: `trace_replayTransaction`.
    pub async fn trace_replay_transaction(
        &self,
        transaction: B256,
        trace_types: HashSet<TraceType>,
    ) -> Result<Option<TraceResultsWithTransactionHash>> {
        rpc_info!("trace_replayTransaction");
        self.backend.trace_replay_transaction(transaction, trace_types).await
    }

    /// Returns the block request a trace method executes against.
    async fn trace_block_request(
        &self,
        block_id: BlockId,
    ) -> Result<BlockRequest<FoundryTxEnvelope>>
    where
        N: Network<TxEnvelope = FoundryTxEnvelope>,
    {
        if block_id.is_pending() {
            return Ok(BlockRequest::Pending(self.pool.ready_transactions().collect()));
        }
        Ok(BlockRequest::Number(self.backend.ensure_trace_block_number(block_id).await?))
    }

    /// Runs a reset, RPC URL replacement, rollback, or reorg on the lifecycle task.
    ///
    /// Transitions run one at a time in submission order. Requests never wait for them, because
    /// each transition publishes its state under the backend database write lock.
    async fn run_lifecycle_transition<T: Send + 'static>(
        &self,
        transition: impl Future<Output = Result<T>> + Send + 'static,
    ) -> Result<T> {
        let (tx, rx) = oneshot::channel();
        self.lifecycle
            .send(Box::pin(async move {
                let _ = tx.send(transition.await);
            }))
            .await
            .map_err(|_| BlockchainError::Internal("lifecycle task stopped".to_string()))?;
        rx.await
            .map_err(|_| BlockchainError::Internal("lifecycle transition aborted".to_string()))?
    }
}

impl<N: Network<ReceiptEnvelope = FoundryReceiptEnvelope>> EthApi<N> {
    /// Returns the current state
    pub async fn serialized_state(
        &self,
        preserve_historical_states: bool,
    ) -> Result<SerializableState> {
        self.backend.serialized_state(preserve_historical_states).await
    }
}

// == impl EthApi anvil endpoints ==

impl EthApi<FoundryNetwork> {
    /// Returns transaction by given block number and index.
    ///
    /// Handler for ETH RPC call: `eth_getTransactionByBlockNumberAndIndex`
    pub async fn transaction_by_block_number_and_index(
        &self,
        block: BlockNumber,
        idx: Index,
    ) -> Result<Option<AnyRpcTransaction>> {
        rpc_info!("eth_getTransactionByBlockNumberAndIndex");
        if block.is_pending() {
            return Ok(self.pending_block_full().await?.and_then(|block| {
                let WithOtherFields { inner: block, .. } = block.0;
                block.transactions.into_transactions().nth(idx.into())
            }));
        }

        self.backend.transaction_by_block_number_and_index(block, idx).await
    }

    /// Create a buffer that represents all state on the chain, which can be loaded to separate
    /// process by calling `anvil_loadState`
    ///
    /// Handler for RPC call: `anvil_dumpState`
    pub async fn anvil_dump_state(
        &self,
        preserve_historical_states: Option<bool>,
    ) -> Result<Bytes> {
        rpc_info!("anvil_dumpState");
        self.backend.dump_state(preserve_historical_states.unwrap_or(false)).await
    }

    /// Append chain state buffer to current chain. Will overwrite any conflicting addresses or
    /// storage.
    ///
    /// Handler for RPC call: `anvil_loadState`
    pub async fn anvil_load_state(&self, buf: Bytes) -> Result<bool> {
        rpc_info!("anvil_loadState");
        let loaded = self.backend.load_state_bytes(buf).await?;
        if loaded {
            #[cfg(feature = "base")]
            self.invalidate_base_eip8130_pool();
            let _mining = self.backend.lock_mining().await;
            self.prune_pool_to_account_nonces().await;
        }
        Ok(loaded)
    }

    /// Drops the pooled transactions that the current account nonces made stale and lets the
    /// miner select the rest again, after the chain state moved without mining them, like a state
    /// load, reorg or rollback. The caller holds the mining lock.
    ///
    /// The state change already took effect, so a sender whose nonce can't be read, e.g. after a
    /// fork error, is skipped instead of failing the call.
    async fn prune_pool_to_account_nonces(&self) {
        let senders = self
            .pool
            .ready_transactions()
            .chain(self.pool.pending_transactions())
            .map(|tx| *tx.pending_transaction.sender())
            .collect::<AddressSet>();
        let mut nonces = AddressMap::default();
        for sender in senders {
            match self.backend.current_nonce(sender).await {
                Ok(nonce) => {
                    nonces.insert(sender, nonce);
                }
                Err(err) => warn!(target: "node", ?sender, ?err, "failed to read nonce for pool"),
            }
        }
        self.pool.prune_account_nonces(&nonces);
        self.miner.retry_ready_transactions(Duration::ZERO);
    }

    async fn block_request(
        &self,
        block_number: Option<BlockId>,
    ) -> Result<BlockRequest<FoundryTxEnvelope>> {
        if block_number == Some(BlockId::Number(BlockNumber::Pending)) {
            return Ok(BlockRequest::Pending(self.pool.ready_transactions().collect()));
        }
        Ok(BlockRequest::Number(self.backend.ensure_block_number(block_number).await?))
    }

    /// Pending requests and the fork block itself use local state.
    fn pre_fork_block(
        &self,
        request: &BlockRequest<FoundryTxEnvelope>,
    ) -> Option<(ClientFork, u64)> {
        let BlockRequest::Number(number) = *request else { return None };
        let fork = self.get_fork()?;
        fork.predates_fork(number).then_some((fork, number))
    }

    /// Returns account information after replaying a block through a transaction index.
    ///
    /// Handler for RPC call: `debug_accountInfoAt`.
    pub async fn debug_account_info_at(
        &self,
        block_id: BlockId,
        tx_index: Index,
        address: Address,
    ) -> Result<Option<AccountInfo>> {
        rpc_info!("debug_accountInfoAt");
        self.backend.debug_account_info_at(block_id, tx_index, address).await
    }

    /// Returns a best-effort execution witness for the given block, built from the full parent
    /// state. See [`crate::eth::backend::mem::Backend::debug_execution_witness`] for the exact
    /// contents and limitations.
    ///
    /// Handler for RPC call: `debug_executionWitness`.
    pub async fn debug_execution_witness(&self, block: BlockNumber) -> Result<ExecutionWitness> {
        rpc_info!("debug_executionWitness");
        self.backend.debug_execution_witness(block).await
    }

    /// Returns opcode gas usage for a transaction.
    ///
    /// Handler for RPC call: `trace_transactionOpcodeGas`.
    pub async fn trace_transaction_opcode_gas(
        &self,
        tx_hash: B256,
    ) -> Result<Option<TransactionOpcodeGas>> {
        rpc_info!("trace_transactionOpcodeGas");
        self.backend.trace_transaction_opcode_gas(tx_hash).await
    }

    /// Returns opcode gas usage for all transactions in a block.
    ///
    /// Handler for RPC call: `trace_blockOpcodeGas`.
    pub async fn trace_block_opcode_gas(
        &self,
        block_id: BlockId,
    ) -> Result<Option<BlockOpcodeGas>> {
        rpc_info!("trace_blockOpcodeGas");
        self.backend.trace_block_opcode_gas(block_id).await
    }

    /// Traces a raw signed transaction without importing it into the mempool.
    ///
    /// Handler for RPC call: `trace_rawTransaction`.
    pub async fn trace_raw_transaction(
        &self,
        tx: Bytes,
        trace_types: HashSet<TraceType>,
        block_number: Option<BlockId>,
    ) -> Result<TraceResults> {
        rpc_info!("trace_rawTransaction");

        if tx.is_empty() {
            return Err(BlockchainError::EmptyRawTransactionData);
        }

        let transaction = FoundryTxEnvelope::decode_2718_exact(&tx)
            .map_err(|_| BlockchainError::FailedToDecodeSignedTransaction)?;
        self.ensure_typed_transaction_supported(&transaction)?;

        let pending_transaction = new_pending_transaction(transaction)?;
        let block_request = self.trace_block_request(block_number.unwrap_or_default()).await?;

        self.on_blocking_task(|this| async move {
            this.backend
                .trace_raw_transaction(pending_transaction, trace_types, Some(block_request))
                .await
        })
        .await
    }

    /// Increases the balance of an account.
    ///
    /// Handler for RPC call: `anvil_addBalance`
    pub async fn anvil_add_balance(&self, address: Address, balance: U256) -> Result<()> {
        rpc_info!("anvil_addBalance");
        self.backend.add_balance(address, balance).await?;
        Ok(())
    }

    /// Returns a local rollback ancestor, a Monad replay ancestor, or the pinned fork root.
    async fn rollback_block(&self, number: u64) -> Result<Option<Block>> {
        if let Some(block) = self.backend.get_block(number) {
            return Ok(Some(block));
        }
        #[cfg(feature = "monad")]
        if self.backend.is_monad()
            && let Some(block) = self.backend.monad_rollback_block(number).await?
        {
            return Ok(Some(block));
        }

        let Some(fork) = self.get_fork().filter(|fork| fork.block_number() == number) else {
            return Ok(None);
        };
        let Some(header) = fork.root_header().await? else { return Ok(None) };

        // Rollback only needs the header; do not publish this placeholder as a complete block.
        Ok(Some(Block { header, body: Default::default() }))
    }

    /// Rewinds through the selected execution family's recovery path.
    async fn rollback_backend(
        &self,
        common_block: Block,
        mining_guard: &tokio::sync::MutexGuard<'_, ()>,
    ) -> Result<()> {
        #[cfg(feature = "monad")]
        if self.backend.is_monad() {
            return self.backend.rollback_monad(common_block, mining_guard).await;
        }
        self.backend.rollback(common_block, mining_guard).await
    }

    /// Rollback the chain to a specific depth.
    ///
    /// e.g depth = 3
    ///     A  -> B  -> C  -> D  -> E
    ///     A  -> B
    ///
    /// Depth specifies the height to rollback the chain back to. Depth must not exceed the current
    /// chain height, i.e. can't rollback past the genesis block.
    ///
    /// Handler for RPC call: `anvil_rollback`
    pub async fn anvil_rollback(&self, depth: Option<u64>) -> Result<()> {
        rpc_info!("anvil_rollback");
        let api = self.clone();
        self.run_lifecycle_transition(async move { api.rollback(depth).await }).await
    }

    /// Returns the current height and the height of the common ancestor `depth` blocks below it,
    /// which must not precede the genesis block. `operation` names the unwind in the error.
    fn unwind_heights(&self, depth: u64, operation: &str) -> Result<(u64, u64)> {
        let current_height = self.backend.best_number();
        let genesis = if self.get_fork().is_some() { 0 } else { self.backend.genesis_number() };
        let common_height = current_height.checked_sub(depth).filter(|h| *h >= genesis).ok_or(
            BlockchainError::RpcError(RpcError::invalid_params(format!(
                "{operation} depth must not exceed current chain height: current height {current_height}, depth {depth}, genesis {genesis}"
            ))),
        )?;
        Ok((current_height, common_height))
    }

    /// Rolls back the chain on the lifecycle task.
    async fn rollback(&self, depth: Option<u64>) -> Result<()> {
        let mining_guard = self.backend.lock_mining().await;
        let depth = depth.unwrap_or(1);

        let (_, common_height) = self.unwind_heights(depth, "Rollback")?;

        // Get the common ancestor block
        let common_block =
            self.rollback_block(common_height).await?.ok_or(BlockchainError::BlockNotFound)?;

        self.rollback_backend(common_block, &mining_guard).await?;
        self.prune_pool_to_account_nonces().await;
        Ok(())
    }

    /// Estimates the gas usage of the `request` with the state.
    ///
    /// From T14 a fee payer signature costs one cold account access: the fee payer's account is
    /// read to check its root key. Like a Tempo node, a request carrying
    /// [`FEE_PAYER_SIGNATURE_MARKER`] is sponsored by a fee payer that is not known yet, so it is
    /// estimated without the marker, plus that access, and the request or block gas limit bounds
    /// the total.
    /// Before T14 the marker is not handled and the request is estimated as it is.
    fn do_estimate_gas_with_state(
        &self,
        mut request: FoundryTransactionRequest,
        state: &dyn DatabaseRef,
        block_env: BlockEnv,
        monad_context: Option<MonadReplayContext>,
        precompile_overrides: PrecompileOverrides,
    ) -> Result<u128> {
        let mut fee_payer_access = 0;
        if let FoundryTransactionRequest::Tempo(request) = &mut request
            && request.fee_payer_signature == Some(FEE_PAYER_SIGNATURE_MARKER)
            && self.backend.is_tempo_hardfork_active(TempoHardfork::T14)
        {
            let hardfork = self.backend.tempo_hardfork();
            let version = gas_params::version(hardfork.into(), hardfork, false);
            fee_payer_access = account_access_gas(&version.gas_params, true);
            request.fee_payer_signature = None;
            // Reserve the access from the search bound, so the estimate stays within the block
            // gas limit when the request sets no gas limit.
            let bound = request.inner.gas.unwrap_or_else(|| call_gas_limit(block_env.gas_limit));
            request.inner.gas = Some(bound.saturating_sub(fee_payer_access));
        }
        let estimate = self.estimate_unsponsored_gas_with_state(
            request,
            state,
            block_env,
            monad_context,
            precompile_overrides,
        )?;
        Ok(estimate.saturating_add(u128::from(fee_payer_access)))
    }

    /// Estimates the gas usage of the `request` with the state, charging no fee payer access.
    ///
    /// This will execute the transaction request and find the best gas limit via binary search.
    fn estimate_unsponsored_gas_with_state(
        &self,
        mut request: FoundryTransactionRequest,
        state: &dyn DatabaseRef,
        block_env: BlockEnv,
        monad_context: Option<MonadReplayContext>,
        precompile_overrides: PrecompileOverrides,
    ) -> Result<u128> {
        // A blob request may carry only its sidecar. Take its versioned hashes first, so that the
        // funds check and every execution below price the blob fee.
        if request.as_ref().blob_versioned_hashes.is_none() {
            request.as_mut().populate_blob_hashes();
        }
        let inner = request.as_ref();
        let fees = FeeDetails::for_call(inner)?;

        #[cfg(feature = "base")]
        if self.backend.is_base() && request.is_base() {
            self.backend.ensure_base_eip8130_active_at(block_env.timestamp.saturating_to())?;
            let gas_limit = if request.as_ref().gas.is_some() {
                block_env.gas_limit
            } else {
                call_gas_limit(block_env.gas_limit)
            };
            let result = self
                .backend
                .call_with_state_typed_gas_limit(
                    state,
                    request,
                    fees,
                    block_env,
                    GasEstimateCallOptions::new(
                        gas_limit,
                        false,
                        monad_context,
                        ConsoleLogs::OnFailure,
                        precompile_overrides,
                    ),
                )
                .try_into()?;
            return match result {
                GasEstimationCallResult::Success { gas_used, .. } => Ok(gas_used),
                GasEstimationCallResult::OutOfGas => {
                    Err(InvalidTransactionError::BasicOutOfGas(u128::from(gas_limit)).into())
                }
                GasEstimationCallResult::Revert(output) => {
                    Err(InvalidTransactionError::Revert(output).into())
                }
                GasEstimationCallResult::EvmError(error) => Err(BlockchainError::EvmError(error)),
            };
        }

        // get the highest possible gas limit, either the request's set value or the currently
        // configured gas limit
        let mut highest_gas_limit =
            inner.gas.map_or(call_gas_limit(block_env.gas_limit).into(), |g| g as u128);
        // A limit above the per-transaction cap, such as Tempo's, is rejected when sent.
        if let Some(cap) = self.backend.enforced_tx_gas_limit_cap(&self.backend.evm_env().read()) {
            highest_gas_limit = highest_gas_limit.min(cap.into());
        }

        // Every Tempo transaction, Tempo AA or not, pays fees in TIP-20 fee tokens, not ETH.
        // Outside Tempo mode, `feeToken` does not bypass ETH funds checks.
        let pays_fee_token = self.backend.is_tempo();
        // Like a Tempo node, a Tempo estimate charges no fee: charging the sender warms and
        // dirties its fee token balance, which a sponsored transaction leaves cold. The fee
        // payer's fee token balance caps the gas instead, below.
        let disable_fee_charge = pays_fee_token || inner.from.is_none();

        // Requests without a sender historically estimate value transfers without requiring the
        // default caller to hold ETH. Fund only the simulation overlay so the execution probe
        // preserves that behavior, including transfers that need new-account state gas.
        let mut funded_state;
        let state = if !pays_fee_token
            && inner.from.is_none()
            && let Some(value) = inner.value
            && !value.is_zero()
        {
            funded_state = CacheDB::new(state);
            let mut caller = state.basic_ref(Address::ZERO)?.unwrap_or_default();
            caller.balance = caller.balance.max(value);
            funded_state.insert_account_info(Address::ZERO, caller);
            &funded_state as &dyn DatabaseRef
        } else {
            state
        };

        let gas_price = fees.call_gas_price(block_env.basefee);
        // Check transfer value before any fast path, and cap gas limit by sender balance when the
        // request has a non-zero gas price. Only enforce this for explicit senders: calls without
        // `from` historically estimate against the default caller and must not be capped by the
        // zero address balance.
        if !pays_fee_token && let Some(from) = inner.from {
            let mut available_funds = self.backend.get_balance_with_state(state, from)?;
            if let Some(value) = inner.value {
                if value > available_funds {
                    return Err(InvalidTransactionError::InsufficientFunds.into());
                }
                // safe: value <= available_funds
                available_funds -= value;
            }
            if gas_price > 0 {
                // Blob gas is paid on top of execution gas, so reserve its maximum cost first. Like
                // the call itself, pay no blob fee when no cap is given.
                if inner.minimal_tx_type().is_eip4844()
                    && let Some(hashes) = &inner.blob_versioned_hashes
                {
                    let max_fee_per_blob_gas = fees.max_fee_per_blob_gas.unwrap_or_default();
                    let blob_gas = U256::from(hashes.len() as u64 * DATA_GAS_PER_BLOB);
                    let blob_cost = blob_gas.saturating_mul(U256::from(max_fee_per_blob_gas));
                    if blob_cost >= available_funds {
                        return Err(InvalidTransactionError::InsufficientFunds.into());
                    }
                    available_funds -= blob_cost;
                }
                // amount of gas the sender can afford with the `gas_price`
                let allowance =
                    available_funds.checked_div(U256::from(gas_price)).unwrap_or_default();
                highest_gas_limit = std::cmp::min(highest_gas_limit, allowance.saturating_to());
            }
        }
        if pays_fee_token
            && inner.from.is_some()
            && let Some(allowance) = self.backend.tempo_fee_payer_gas_allowance(
                state,
                request.clone(),
                fees.clone(),
                block_env.clone(),
            )?
        {
            highest_gas_limit = highest_gas_limit.min(u128::from(allowance));
        }

        // If the request is a simple native token transfer we can optimize
        // We assume it's a transfer if we have no input data.
        // Skip this optimization for Tempo mode since native ETH transfers are not allowed
        // and Tempo AA transactions have higher intrinsic gas costs (~46k).
        if !self.backend.is_tempo()
            && is_simple_transfer_request(inner)
            && let Some(to) = inner.to.as_ref().and_then(TxKind::to)
            && !self.backend.is_precompile(to, &block_env)
            && let Ok(target_code) = self.backend.get_code_with_state(&state, *to)
            && target_code.as_ref().is_empty()
        {
            // Execute the transfer to account for fork-dependent gas costs and validation.
            // With no bytecode or authorizations, a successful run receives no refunds and
            // its gas used is the exact gas required. A new-account state charge can make
            // this probe fail, in which case estimation continues below.
            let probe = self.backend.call_with_state_typed_gas_limit(
                &state,
                request.clone(),
                fees.clone(),
                block_env.clone(),
                GasEstimateCallOptions::new(
                    highest_gas_limit.min(MIN_TRANSACTION_GAS) as u64,
                    disable_fee_charge,
                    monad_context.clone(),
                    ConsoleLogs::Never,
                    precompile_overrides.clone(),
                ),
            );
            if let Ok(GasEstimationCallResult::Success { gas_used, .. }) = probe.try_into() {
                return Ok(gas_used);
            }
        }

        // Execute the call without writing to db. Its console logs are printed only if it fails,
        // where they explain the error. A successful estimate is usually followed by the
        // transaction itself, which prints them.
        let ethres = self.backend.call_with_state_typed_gas_limit(
            &state,
            request.clone(),
            fees.clone(),
            block_env.clone(),
            GasEstimateCallOptions::new(
                highest_gas_limit as u64,
                disable_fee_charge,
                monad_context.clone(),
                ConsoleLogs::OnFailure,
                precompile_overrides.clone(),
            ),
        );

        let (gas_used, gas_spent) = match ethres.try_into()? {
            GasEstimationCallResult::Success { gas_used, gas_spent } => Ok((gas_used, gas_spent)),
            GasEstimationCallResult::OutOfGas => {
                Err(InvalidTransactionError::BasicOutOfGas(highest_gas_limit).into())
            }
            GasEstimationCallResult::Revert(output) => {
                Err(InvalidTransactionError::Revert(output).into())
            }
            GasEstimationCallResult::EvmError(err) => {
                warn!(target: "node", "estimation failed due to {:?}", err);
                Err(BlockchainError::EvmError(err))
            }
        }?;

        // at this point we know the call succeeded but want to find the _best_ (lowest) gas the
        // transaction succeeds with. we find this by doing a binary search over the
        // possible range NOTE: this is the gas the transaction used, which is less than the
        // transaction requires to succeed

        // Gas used is a lower bound on the gas required. Keep it inside the search interval so
        // exact-cost transactions, including Amsterdam calls below 21,000 gas, are considered.
        let mut lowest_gas_limit = gas_used.saturating_sub(1);

        // Most calls need exactly the gas they spent before refunds, so confirm that first. A call
        // that forwards all but 1/64 of its gas to another one needs up to 1/63 more.
        let mut likely_gas_limits =
            [gas_spent, gas_spent.saturating_sub(1), gas_spent * 64 / 63, gas_used * 3].into_iter();

        // Binary search for the ideal gas limit. The probes do not print console logs: a probe that
        // runs out of gas is expected, and the call above already succeeded.
        while lowest_gas_limit + 1 < highest_gas_limit {
            let gas_limit = likely_gas_limits
                .find(|limit| (lowest_gas_limit + 1..highest_gas_limit).contains(limit))
                .unwrap_or((highest_gas_limit + lowest_gas_limit) / 2);
            let ethres = self.backend.call_with_state_typed_gas_limit(
                &state,
                request.clone(),
                fees.clone(),
                block_env.clone(),
                GasEstimateCallOptions::new(
                    gas_limit as u64,
                    disable_fee_charge,
                    monad_context.clone(),
                    ConsoleLogs::Never,
                    precompile_overrides.clone(),
                ),
            );

            match ethres.try_into()? {
                GasEstimationCallResult::Success { .. } => {
                    // If the transaction succeeded, we can set a ceiling for the highest gas limit
                    // at the probed limit, as spending any more gas would
                    // make no sense (as the TX would still succeed).
                    highest_gas_limit = gas_limit;
                }
                GasEstimationCallResult::OutOfGas
                | GasEstimationCallResult::Revert(_)
                | GasEstimationCallResult::EvmError(_) => {
                    // If the transaction failed, we can set a floor for the lowest gas limit at the
                    // probed limit, as spending any less gas would make no
                    // sense (as the TX would still revert due to lack of gas).
                    //
                    // We don't care about the reason here, as we known that transaction is correct
                    // as it succeeded earlier
                    lowest_gas_limit = gas_limit;
                }
            };
        }

        trace!(target : "node", "Estimated Gas for call {:?}", highest_gas_limit);

        Ok(highest_gas_limit)
    }

    /// Executes the [EthRequest] and returns an RPC [ResponseResult].
    #[allow(clippy::large_stack_frames)]
    pub async fn execute(&self, request: EthRequest) -> ResponseResult {
        trace!(target: "rpc::api", "executing eth request");
        match request {
            EthRequest::EthProtocolVersion(()) => self.protocol_version().to_rpc_result(),
            EthRequest::Web3ClientVersion(()) => self.client_version().to_rpc_result(),
            EthRequest::Web3Sha3(content) => self.sha3(content).to_rpc_result(),
            EthRequest::EthGetAccount(addr, block) => {
                self.get_account(addr, block).await.to_rpc_result()
            }
            EthRequest::EthGetAccountInfo(addr, block) => {
                self.get_account_info(addr, block).await.to_rpc_result()
            }
            EthRequest::EthGetBalance(addr, block) => {
                self.balance(addr, block).await.to_rpc_result()
            }
            EthRequest::EthGetTransactionByHash(hash) => {
                self.transaction_by_hash(hash).await.to_rpc_result()
            }
            #[cfg(feature = "base")]
            EthRequest::BaseTransactionStatus(hash) => {
                self.base_transaction_status(hash).await.to_rpc_result()
            }
            EthRequest::EthPendingTransactions(_) => {
                self.pending_transactions().await.to_rpc_result()
            }
            EthRequest::EthSendTransaction(request) => {
                self.send_transaction(*request).await.to_rpc_result()
            }
            EthRequest::EthResend(request, gas_price, gas_limit) => {
                self.resend_transaction(*request, gas_price, gas_limit).await.to_rpc_result()
            }
            EthRequest::EthSendTransactionSync(request) => {
                self.send_transaction_sync(*request).await.to_rpc_result()
            }
            EthRequest::EthChainId(_) => self.eth_chain_id().to_rpc_result(),
            EthRequest::EthNetworkId(_) => self.network_id().to_rpc_result(),
            EthRequest::NetListening(_) => self.net_listening().to_rpc_result(),
            EthRequest::NetPeerCount(_) => self.net_peer_count().to_rpc_result(),
            EthRequest::EthHashrate(()) => self.hashrate().to_rpc_result(),
            EthRequest::EthGasPrice(_) => self.eth_gas_price().to_rpc_result(),
            EthRequest::EthBaseFee(_) => self.base_fee().to_rpc_result(),
            EthRequest::EthMaxPriorityFeePerGas(_) => {
                self.gas_max_priority_fee_per_gas().to_rpc_result()
            }
            EthRequest::EthBlobBaseFee(_) => self.blob_base_fee().to_rpc_result(),
            EthRequest::EthAccounts(_) => self.accounts().to_rpc_result(),
            EthRequest::EthBlockNumber(_) => self.block_number().to_rpc_result(),
            EthRequest::EthCoinbase(()) => self.author().to_rpc_result(),
            EthRequest::EthGetStorageAt(addr, slot, block) => {
                self.storage_at(addr, slot, block).await.to_rpc_result()
            }
            EthRequest::EthGetStorageValues(requests, block) => {
                let requests = requests
                    .into_iter()
                    .map(|(address, keys)| {
                        (address, keys.iter().map(JsonStorageKey::as_b256).collect())
                    })
                    .collect();
                self.storage_values(requests, block).await.to_rpc_result()
            }
            EthRequest::EthGetBlockByHash(hash, full) => {
                if full {
                    self.block_by_hash_full(hash).await.to_rpc_result()
                } else {
                    self.block_by_hash(hash).await.to_rpc_result()
                }
            }
            EthRequest::EthGetHeaderByHash(hash) => self.header_by_hash(hash).await.to_rpc_result(),
            EthRequest::EthGetBlockByNumber(num, full) => {
                if full {
                    self.block_by_number_full(num).await.to_rpc_result()
                } else {
                    self.block_by_number(num).await.to_rpc_result()
                }
            }
            EthRequest::EthGetHeaderByNumber(num) => {
                self.header_by_number(num).await.to_rpc_result()
            }
            EthRequest::EthGetBlockAccessList(block_id) => {
                self.block_access_list(block_id).await.to_rpc_result()
            }
            EthRequest::EthGetBlockAccessListByBlockHash(block_hash) => {
                self.block_access_list_by_hash(block_hash).await.to_rpc_result()
            }
            EthRequest::EthGetBlockAccessListByBlockNumber(block_number) => {
                self.block_access_list_by_number(block_number).await.to_rpc_result()
            }
            EthRequest::EthGetBlockAccessListRaw(block_id) => {
                self.block_access_list_raw(block_id).await.to_rpc_result()
            }
            EthRequest::EthGetTransactionCount(params) => {
                let (address, block, nonce_key) = params.into_parts();
                #[cfg(feature = "base")]
                {
                    self.transaction_count_with_key(address, block, nonce_key).await.to_rpc_result()
                }
                #[cfg(not(feature = "base"))]
                {
                    if nonce_key.is_some() {
                        return ResponseResult::Error(RpcError::invalid_params(
                            "nonce-key transaction counts require Base support",
                        ));
                    }
                    self.transaction_count(address, block).await.to_rpc_result()
                }
            }
            EthRequest::EthGetTransactionCountByHash(hash) => {
                self.block_transaction_count_by_hash(hash).await.to_rpc_result()
            }
            EthRequest::EthGetTransactionCountByNumber(num) => {
                self.block_transaction_count_by_number(num).await.to_rpc_result()
            }
            EthRequest::EthGetUnclesCountByHash(hash) => {
                self.block_uncles_count_by_hash(hash).await.to_rpc_result()
            }
            EthRequest::EthGetUnclesCountByNumber(num) => {
                self.block_uncles_count_by_number(num).await.to_rpc_result()
            }
            EthRequest::EthGetCodeAt(addr, block) => {
                self.get_code(addr, block).await.to_rpc_result()
            }
            EthRequest::EthGetProof(addr, keys, block) => {
                self.get_proof(addr, keys, block).await.to_rpc_result()
            }
            EthRequest::EthSign(addr, content) => self.sign(addr, content).await.to_rpc_result(),
            EthRequest::PersonalSign(content, addr) => {
                self.sign(addr, content).await.to_rpc_result()
            }
            EthRequest::EthSignTransaction(request) => {
                self.sign_transaction(*request).await.to_rpc_result()
            }
            EthRequest::EthSignTypedData(addr, data) => {
                self.sign_typed_data(addr, data).await.to_rpc_result()
            }
            EthRequest::EthSignTypedDataV3(addr, data) => {
                self.sign_typed_data_v3(addr, data).await.to_rpc_result()
            }
            EthRequest::EthSignTypedDataV4(addr, data) => {
                self.sign_typed_data_v4(addr, &data).await.to_rpc_result()
            }
            EthRequest::EthSendRawTransaction(tx) => {
                self.send_raw_transaction(tx).await.to_rpc_result()
            }
            EthRequest::EthSendRawTransactionSync(tx, timeout_ms) => {
                self.send_raw_transaction_sync(tx, timeout_ms).await.to_rpc_result()
            }
            EthRequest::EthSendRawTransactionConditional(tx, condition) => {
                self.send_raw_transaction_conditional(tx, condition).await.to_rpc_result()
            }
            #[cfg(feature = "base")]
            EthRequest::BaseSendRawTransactionValidity(tx, options) => {
                self.send_raw_transaction_validity(tx, options).await.to_rpc_result()
            }
            EthRequest::EthSignRawTransaction(tx) => {
                self.sign_raw_transaction(tx).await.to_rpc_result()
            }
            EthRequest::AnvilClassifyTransaction(tx) => {
                self.anvil_classify_transaction(tx).to_rpc_result()
            }
            EthRequest::EthCall(call, block, state_override, block_overrides) => self
                .call(call, block, EvmOverrides::new(state_override, block_overrides))
                .await
                .to_rpc_result(),
            EthRequest::EthCallMany(bundles, state_context, state_override) => {
                self.call_many(bundles, state_context, state_override).await.to_rpc_result()
            }
            EthRequest::EthCallBundle(bundle) => self.call_bundle(bundle).await.to_rpc_result(),
            EthRequest::EthSimulateV1(simulation, block) => {
                self.simulate_v1_raw(simulation, block).await.to_rpc_result()
            }
            EthRequest::EthCreateAccessList(call, block, state_override) => {
                self.create_access_list(call, block, state_override).await.to_rpc_result()
            }
            EthRequest::EthEstimateGas(call, block, state_override, block_overrides) => self
                .estimate_gas(call, block, EvmOverrides::new(state_override, block_overrides))
                .await
                .to_rpc_result(),
            EthRequest::EthFillTransaction(request) => {
                self.fill_transaction(request).await.to_rpc_result()
            }
            EthRequest::EthGetRawTransactionByHash(hash) => {
                self.raw_transaction(hash).await.to_rpc_result()
            }
            EthRequest::GetBlobByHash(hash) => {
                self.anvil_get_blob_by_versioned_hash(hash).to_rpc_result()
            }
            EthRequest::GetBlobByTransactionHash(hash) => {
                self.anvil_get_blob_by_tx_hash(hash).to_rpc_result()
            }
            EthRequest::GetGenesisTime(()) => self.anvil_get_genesis_time().to_rpc_result(),
            EthRequest::GetLastBlockWallTime(()) => {
                self.anvil_get_last_block_wall_time().to_rpc_result()
            }
            EthRequest::EthGetRawTransactionByBlockHashAndIndex(hash, index) => {
                self.raw_transaction_by_block_hash_and_index(hash, index).await.to_rpc_result()
            }
            EthRequest::EthGetRawTransactionByBlockNumberAndIndex(num, index) => {
                self.raw_transaction_by_block_number_and_index(num, index).await.to_rpc_result()
            }
            EthRequest::EthGetTransactionByBlockHashAndIndex(hash, index) => {
                self.transaction_by_block_hash_and_index(hash, index).await.to_rpc_result()
            }
            EthRequest::EthGetTransactionByBlockNumberAndIndex(num, index) => {
                self.transaction_by_block_number_and_index(num, index).await.to_rpc_result()
            }
            EthRequest::EthGetTransactionReceipt(tx) => {
                self.transaction_receipt(tx).await.to_rpc_result()
            }
            EthRequest::EthGetBlockReceipts(number) => {
                self.block_receipts(number).await.to_rpc_result()
            }
            EthRequest::EthGetUncleByBlockHashAndIndex(hash, index) => {
                self.uncle_by_block_hash_and_index(hash, index).await.to_rpc_result()
            }
            EthRequest::EthGetUncleByBlockNumberAndIndex(num, index) => {
                self.uncle_by_block_number_and_index(num, index).await.to_rpc_result()
            }
            EthRequest::EthGetLogs(filter) => self.logs(filter).await.to_rpc_result(),
            EthRequest::EthGetWork(_) => self.work().to_rpc_result(),
            EthRequest::EthSyncing(_) => self.syncing().to_rpc_result(),
            EthRequest::EthConfig(_) => self.config().to_rpc_result(),
            EthRequest::EthSubmitWork(nonce, pow, digest) => {
                self.submit_work(nonce, pow, digest).to_rpc_result()
            }
            EthRequest::EthSubmitHashRate(rate, id) => {
                self.submit_hashrate(rate, id).to_rpc_result()
            }
            EthRequest::EthFeeHistory(count, newest, reward_percentiles) => {
                self.fee_history(count, newest, reward_percentiles).await.to_rpc_result()
            }
            // non eth-standard rpc calls
            EthRequest::DebugGetRawTransaction(hash) => {
                self.raw_transaction(hash).await.to_rpc_result()
            }
            EthRequest::DebugGetRawReceipts(block) => {
                self.raw_receipts(block).await.to_rpc_result()
            }
            EthRequest::DebugGetRawTransactions(block) => {
                self.raw_transactions(block).await.to_rpc_result()
            }
            EthRequest::DebugGetRawHeader(block) => self.raw_header(block).await.to_rpc_result(),
            EthRequest::DebugGetRawBlock(block) => self.raw_block(block).await.to_rpc_result(),
            // non eth-standard rpc calls
            EthRequest::DebugClearTxpool(_) => self.debug_clear_txpool().await.to_rpc_result(),
            // non eth-standard rpc calls
            EthRequest::DebugTraceTransaction(tx, opts) => {
                self.debug_trace_transaction(tx, opts).await.to_rpc_result()
            }
            // non eth-standard rpc calls
            EthRequest::DebugTraceCall(tx, block, opts) => {
                self.debug_trace_call(tx, block, opts).await.to_rpc_result()
            }
            EthRequest::DebugTraceCallMany(bundles, state_context, opts) => {
                self.debug_trace_call_many(bundles, state_context, opts).await.to_rpc_result()
            }
            EthRequest::DebugCodeByHash(hash, block) => {
                self.debug_code_by_hash(hash, block).await.to_rpc_result()
            }
            EthRequest::DebugDbGet(key) => self.debug_db_get(key).await.to_rpc_result(),
            EthRequest::DebugGetModifiedAccountsByNumber(start_number, end_number) => {
                self.debug_get_modified_accounts_by_number(start_number, end_number).to_rpc_result()
            }
            EthRequest::DebugFreeOsMemory(()) => self.debug_free_os_memory().to_rpc_result(),
            EthRequest::DebugAccountInfoAt(block_id, tx_index, address) => {
                self.debug_account_info_at(block_id, tx_index, address).await.to_rpc_result()
            }
            EthRequest::DebugExecutionWitness(block) => {
                self.debug_execution_witness(block).await.to_rpc_result()
            }
            EthRequest::DebugTraceBlock(rlp_block, opts) => {
                self.debug_trace_block(rlp_block, opts).await.to_rpc_result()
            }
            EthRequest::DebugTraceBlockByHash(block_hash, opts) => {
                self.debug_trace_block_by_hash(block_hash, opts).await.to_rpc_result()
            }
            EthRequest::DebugTraceBlockByNumber(block_number, opts) => {
                self.debug_trace_block_by_number(block_number, opts).await.to_rpc_result()
            }
            EthRequest::TraceCall(tx, trace_types, block) => {
                self.trace_call(tx, trace_types, block).await.to_rpc_result()
            }
            EthRequest::TraceTransaction(tx) => self.trace_transaction(tx).await.to_rpc_result(),
            EthRequest::TraceBlock(block) => self.trace_block(block).await.to_rpc_result(),
            EthRequest::TraceFilter(filter) => self.trace_filter(filter).await.to_rpc_result(),
            EthRequest::TraceGet(hash, indices) => {
                self.trace_get(hash, indices).await.to_rpc_result()
            }
            EthRequest::TraceReplayBlockTransactions(block, trace_types) => {
                self.trace_replay_block_transactions(block, trace_types).await.to_rpc_result()
            }
            EthRequest::TraceReplayTransaction(transaction, trace_types) => {
                self.trace_replay_transaction(transaction, trace_types).await.to_rpc_result()
            }
            EthRequest::TraceTransactionOpcodeGas(tx_hash) => {
                self.trace_transaction_opcode_gas(tx_hash).await.to_rpc_result()
            }
            EthRequest::TraceBlockOpcodeGas(block_id) => {
                self.trace_block_opcode_gas(block_id).await.to_rpc_result()
            }
            EthRequest::TraceRawTransaction(tx, trace_types, block_number) => {
                self.trace_raw_transaction(tx, trace_types, block_number).await.to_rpc_result()
            }
            EthRequest::TraceCallMany(calls, block_number) => {
                self.trace_call_many(calls, block_number).await.to_rpc_result()
            }
            EthRequest::ImpersonateAccount(addr) => {
                self.anvil_impersonate_account(addr).await.to_rpc_result()
            }
            EthRequest::StopImpersonatingAccount(addr) => {
                self.anvil_stop_impersonating_account(addr).await.to_rpc_result()
            }
            EthRequest::AutoImpersonateAccount(enable) => {
                self.anvil_auto_impersonate_account(enable).await.to_rpc_result()
            }
            EthRequest::ImpersonateSignature(signature, address) => {
                self.anvil_impersonate_signature(signature, address).await.to_rpc_result()
            }
            EthRequest::GetAutoMine(()) => self.anvil_get_auto_mine().to_rpc_result(),
            EthRequest::Mine(blocks, interval) => {
                self.anvil_mine(blocks, interval).await.to_rpc_result()
            }
            EthRequest::SetAutomine(enabled) => {
                self.anvil_set_auto_mine(enabled).await.to_rpc_result()
            }
            EthRequest::SetIntervalMining(interval) => {
                self.anvil_set_interval_mining(interval).to_rpc_result()
            }
            EthRequest::GetIntervalMining(()) => self.anvil_get_interval_mining().to_rpc_result(),
            EthRequest::SetMiningPaused(paused) => {
                self.anvil_set_mining_paused(paused).await.to_rpc_result()
            }
            EthRequest::GetMiningPaused(()) => self.anvil_get_mining_paused().to_rpc_result(),
            EthRequest::DropTransaction(tx) => {
                self.anvil_drop_transaction(tx).await.to_rpc_result()
            }
            EthRequest::DropAllTransactions() => {
                self.anvil_drop_all_transactions().await.to_rpc_result()
            }
            EthRequest::Reset(fork) => {
                self.anvil_reset(fork.and_then(|p| p.params)).await.to_rpc_result()
            }
            EthRequest::SetBalance(addr, val) => {
                self.anvil_set_balance(addr, val).await.to_rpc_result()
            }
            EthRequest::AddBalance(addr, val) => {
                self.anvil_add_balance(addr, val).await.to_rpc_result()
            }
            EthRequest::DealERC20(addr, token_addr, val) => {
                self.anvil_deal_erc20(addr, token_addr, val).await.to_rpc_result()
            }
            EthRequest::DealTIP20(addr, token_addr, val) => {
                self.anvil_deal_tip20(addr, token_addr, val).await.to_rpc_result()
            }
            EthRequest::SetERC20Allowance(owner, spender, token_addr, val) => self
                .anvil_set_erc20_allowance(owner, spender, token_addr, val)
                .await
                .to_rpc_result(),
            EthRequest::SetCode(addr, code) => {
                self.anvil_set_code(addr, code).await.to_rpc_result()
            }
            EthRequest::SetNonce(addr, nonce) => {
                self.anvil_set_nonce(addr, nonce).await.to_rpc_result()
            }
            EthRequest::SetStorageAt(addr, slot, val) => {
                self.anvil_set_storage_at(addr, slot, val).await.to_rpc_result()
            }
            EthRequest::SetCoinbase(addr) => self.anvil_set_coinbase(addr).await.to_rpc_result(),
            EthRequest::SetNextBlockPrevRandao(prevrandao) => {
                self.anvil_set_next_block_prevrandao(prevrandao).await.to_rpc_result()
            }
            EthRequest::SetNextBlockParentBeaconBlockRoot(root) => {
                self.anvil_set_next_block_parent_beacon_block_root(root).await.to_rpc_result()
            }
            EthRequest::SetChainId(id) => self.anvil_set_chain_id(id).await.to_rpc_result(),
            EthRequest::SetLogging(log) => self.anvil_set_logging(log).await.to_rpc_result(),
            EthRequest::SetMinGasPrice(gas) => {
                self.anvil_set_min_gas_price(gas).await.to_rpc_result()
            }
            EthRequest::SetNextBlockBaseFeePerGas(gas) => {
                self.anvil_set_next_block_base_fee_per_gas(gas).await.to_rpc_result()
            }
            EthRequest::DumpState(preserve_historical_states) => self
                .anvil_dump_state(preserve_historical_states.and_then(|s| s.params))
                .await
                .to_rpc_result(),
            EthRequest::LoadState(buf) => self.anvil_load_state(buf).await.to_rpc_result(),
            EthRequest::NodeInfo(_) => self.anvil_node_info().await.to_rpc_result(),
            EthRequest::AnvilMetadata(_) => self.anvil_metadata().await.to_rpc_result(),
            EthRequest::EvmSnapshot(_) => self.evm_snapshot().await.to_rpc_result(),
            EthRequest::EvmRevert(id) => self.evm_revert(id).await.to_rpc_result(),
            EthRequest::EvmIncreaseTime(time) => self.evm_increase_time(time).await.to_rpc_result(),
            EthRequest::EvmSetNextBlockTimeStamp(time) => {
                if time >= U256::from(u64::MAX) {
                    return ResponseResult::Error(RpcError::invalid_params(
                        "The timestamp is too big",
                    ));
                }
                let time = time.to::<u64>();
                self.evm_set_next_block_timestamp(time).to_rpc_result()
            }
            EthRequest::EvmSetTime(timestamp) => {
                if timestamp >= U256::from(u64::MAX) {
                    return ResponseResult::Error(RpcError::invalid_params(
                        "The timestamp is too big",
                    ));
                }
                // evm_setTime accepts either seconds or milliseconds for Ganache compatibility.
                // Timestamps above 1e12 are interpreted as milliseconds and converted to
                // seconds; below that threshold they are treated as seconds directly.
                let raw = timestamp.to::<u64>();
                let time = if raw > 1_000_000_000_000 {
                    Duration::from_millis(raw).as_secs()
                } else {
                    raw
                };
                self.evm_set_time(time).to_rpc_result()
            }
            EthRequest::EvmSetBlockGasLimit(gas_limit) => {
                self.evm_set_block_gas_limit(gas_limit).to_rpc_result()
            }
            EthRequest::EvmSetBlockTimeStampInterval(time) => {
                self.evm_set_block_timestamp_interval(time).to_rpc_result()
            }
            EthRequest::EvmRemoveBlockTimeStampInterval(()) => {
                self.evm_remove_block_timestamp_interval().to_rpc_result()
            }
            EthRequest::EvmMine(mine) => {
                self.evm_mine(mine.and_then(|p| p.params)).await.to_rpc_result()
            }
            EthRequest::EvmMineDetailed(mine) => {
                self.evm_mine_detailed(mine.and_then(|p| p.params)).await.to_rpc_result()
            }
            EthRequest::SetRpcUrl(url) => self.anvil_set_rpc_url(url).await.to_rpc_result(),
            EthRequest::EthSendUnsignedTransaction(tx) => {
                self.eth_send_unsigned_transaction(*tx).await.to_rpc_result()
            }
            EthRequest::EthNewFilter(filter) => self.new_filter(filter).await.to_rpc_result(),
            EthRequest::EthGetFilterChanges(id) => self.get_filter_changes(&id).await,
            EthRequest::EthNewBlockFilter(_) => self.new_block_filter().await.to_rpc_result(),
            EthRequest::EthNewPendingTransactionFilter(full) => {
                self.new_pending_transaction_filter(full.unwrap_or(false)).await.to_rpc_result()
            }
            EthRequest::EthGetFilterLogs(id) => self.get_filter_logs(&id).await.to_rpc_result(),
            EthRequest::EthUninstallFilter(id) => self.uninstall_filter(&id).await.to_rpc_result(),
            EthRequest::TxPoolStatus(_) => self.txpool_status().await.to_rpc_result(),
            EthRequest::TxPoolInspect(_) => self.txpool_inspect().await.to_rpc_result(),
            EthRequest::TxPoolContent(_) => self.txpool_content().await.to_rpc_result(),
            EthRequest::TxPoolContentFrom(from) => {
                self.txpool_content_from(from).await.to_rpc_result()
            }
            EthRequest::ErigonGetHeaderByNumber(num) => {
                self.erigon_get_header_by_number(num).await.to_rpc_result()
            }
            EthRequest::OtsGetApiLevel(_) => self.ots_get_api_level().await.to_rpc_result(),
            EthRequest::OtsGetInternalOperations(hash) => {
                self.ots_get_internal_operations(hash).await.to_rpc_result()
            }
            EthRequest::OtsHasCode(addr, num) => self.ots_has_code(addr, num).await.to_rpc_result(),
            EthRequest::OtsTraceTransaction(hash) => {
                self.ots_trace_transaction(hash).await.to_rpc_result()
            }
            EthRequest::OtsGetTransactionError(hash) => {
                self.ots_get_transaction_error(hash).await.to_rpc_result()
            }
            EthRequest::OtsGetBlockDetails(num) => {
                self.ots_get_block_details(num).await.to_rpc_result()
            }
            EthRequest::OtsGetBlockDetailsByHash(hash) => {
                self.ots_get_block_details_by_hash(hash).await.to_rpc_result()
            }
            EthRequest::OtsGetBlockTransactions(num, page, page_size) => {
                self.ots_get_block_transactions(num, page, page_size).await.to_rpc_result()
            }
            EthRequest::OtsSearchTransactionsBefore(address, num, page_size) => {
                self.ots_search_transactions_before(address, num, page_size).await.to_rpc_result()
            }
            EthRequest::OtsSearchTransactionsAfter(address, num, page_size) => {
                self.ots_search_transactions_after(address, num, page_size).await.to_rpc_result()
            }
            EthRequest::OtsGetTransactionBySenderAndNonce(address, nonce) => {
                self.ots_get_transaction_by_sender_and_nonce(address, nonce).await.to_rpc_result()
            }
            EthRequest::EthGetTransactionBySenderAndNonce(sender, nonce) => {
                self.transaction_by_sender_and_nonce(sender, nonce).await.to_rpc_result()
            }
            EthRequest::OtsGetContractCreator(address) => {
                self.ots_get_contract_creator(address).await.to_rpc_result()
            }
            EthRequest::RemovePoolTransactions(address) => {
                self.anvil_remove_pool_transactions(address).await.to_rpc_result()
            }
            EthRequest::Reorg(reorg_options) => {
                self.anvil_reorg(reorg_options).await.to_rpc_result()
            }
            EthRequest::Rollback(depth) => self.anvil_rollback(depth).await.to_rpc_result(),
            EthRequest::SetFeeToken(user, token) => {
                self.anvil_set_fee_token(user, token).await.to_rpc_result()
            }
            EthRequest::SetValidatorFeeToken(validator, token) => {
                self.anvil_set_validator_fee_token(validator, token).await.to_rpc_result()
            }
            EthRequest::SetFeeAmmLiquidity(user_token, validator_token, amount) => self
                .anvil_set_fee_amm_liquidity(user_token, validator_token, amount)
                .await
                .to_rpc_result(),
            EthRequest::ConsensusGetFinalization(query) => {
                self.consensus_get_finalization(query).await.to_rpc_result()
            }
            EthRequest::ConsensusGetLatest(()) => self.consensus_get_latest().await.to_rpc_result(),
            EthRequest::TempoConsensusIdentity(()) => {
                self.anvil_tempo_consensus_identity().await.to_rpc_result()
            }
            EthRequest::TempoRotateConsensusIdentity(()) => {
                self.anvil_tempo_rotate_consensus_identity().await.to_rpc_result()
            }
            EthRequest::TempoCreateToken(request) => {
                self.anvil_tempo_create_token(request).await.to_rpc_result()
            }
            EthRequest::TempoForkSchedule(()) => self.tempo_fork_schedule().to_rpc_result(),
            EthRequest::TempoFundAddress(address) => {
                self.tempo_fund_address(address).await.to_rpc_result()
            }
            EthRequest::TempoSimulateV1(simulation, block) => {
                self.tempo_simulate_v1(simulation, block).await.to_rpc_result()
            }
        }
    }

    fn sign_request(&self, from: &Address, typed_tx: FoundryTypedTx) -> Result<FoundryTxEnvelope> {
        match typed_tx {
            #[cfg(feature = "optimism")]
            FoundryTypedTx::Deposit(_) => return Ok(typed_tx.into_impersonated()),
            _ => {
                for signer in self.signers.iter() {
                    if signer.accounts().contains(from) {
                        return signer.sign_transaction_from(from, typed_tx);
                    }
                }
            }
        }
        Err(BlockchainError::NoSignerAvailable)
    }

    /// Signs `typed_tx` as `from`, or impersonates `from` if it is impersonated.
    async fn sign_or_impersonate(
        &self,
        typed_tx: FoundryTypedTx,
        from: Address,
    ) -> Result<PendingTransaction<FoundryTxEnvelope>> {
        if self.is_impersonated(from) {
            let transaction = self.backend.impersonated_transaction(typed_tx, from).await?;
            self.ensure_typed_transaction_supported(&transaction)?;
            Ok(PendingTransaction::with_impersonated(transaction, from))
        } else {
            let transaction = self.sign_request(&from, typed_tx)?;
            self.ensure_typed_transaction_supported(&transaction)?;
            // The key of `from` signed the transaction, or `from` is the sender of an unsigned
            // deposit, so the sender needs no recovery.
            debug_assert_eq!(transaction.recover().ok(), Some(from));
            Ok(PendingTransaction::with_sender(transaction.into(), from))
        }
    }

    /// Returns `from`, or the first account if it is `None`.
    fn sender_or_first_account(&self, from: Option<Address>) -> Result<Address> {
        from.map(Ok).unwrap_or_else(|| {
            self.accounts()?.first().copied().ok_or(BlockchainError::NoSignerAvailable)
        })
    }

    async fn inner_raw_transaction(&self, hash: B256) -> Result<Option<Bytes>> {
        let pooled = self.pool.get_transaction(hash);
        // The pool drops a transaction only after its block is stored, so prefer the mined one.
        // Only local blocks count: the remote may have mined a pooled transaction after the fork.
        let mined = if pooled.is_some() {
            self.backend.mined_transaction_by_hash(hash)
        } else {
            self.backend.transaction_by_hash(hash).await?
        };
        match mined {
            Some(tx) => encode_rpc_transaction(&tx).map(Some),
            None => Ok(pooled.map(|tx| tx.transaction.encoded_2718().into())),
        }
    }

    /// Returns balance of the given account.
    ///
    /// Handler for ETH RPC call: `eth_getBalance`
    pub async fn balance(&self, address: Address, block_number: Option<BlockId>) -> Result<U256> {
        rpc_info!("eth_getBalance");
        let block_request = self.block_request(block_number).await?;

        if let Some((fork, number)) = self.pre_fork_block(&block_request) {
            return Ok(fork.get_balance(address, number).await?);
        }

        self.backend.get_balance(address, Some(block_request)).await
    }

    /// Returns the ethereum account.
    ///
    /// Handler for ETH RPC call: `eth_getAccount`
    pub async fn get_account(
        &self,
        address: Address,
        block_number: Option<BlockId>,
    ) -> Result<TrieAccount> {
        rpc_info!("eth_getAccount");
        let block_request = self.block_request(block_number).await?;

        if let Some((fork, number)) = self.pre_fork_block(&block_request) {
            return Ok(fork.get_account(address, number.into()).await?);
        }

        self.backend.get_account_at_block(address, Some(block_request)).await
    }

    /// Returns the account information including balance, nonce, code and storage
    ///
    /// Note: This isn't support by all providers
    pub async fn get_account_info(
        &self,
        address: Address,
        block_number: Option<BlockId>,
    ) -> Result<alloy_rpc_types::eth::AccountInfo> {
        rpc_info!("eth_getAccountInfo");

        let block_request = self.block_request(block_number).await?;
        if let BlockRequest::Number(number) = block_request
            && let Some(fork) = self.get_fork()
        {
            trace!(target: "node", "get_account_info: fork block {}, requested block {number}", fork.block_number());
            if block_number.is_some_and(|block| !block.is_latest())
                && fork.predates_fork_inclusive(number)
            {
                if fork.requires_account_info() {
                    return Ok(fork.get_account_info(address, number).await?);
                }
                let balance = fork.get_balance(address, number).map_err(BlockchainError::from);
                let code = fork.get_code(address, number).map_err(BlockchainError::from);
                let nonce = fork.get_nonce(address, number).map_err(BlockchainError::from);
                let (balance, code, nonce) = try_join!(balance, code, nonce)?;
                return Ok(alloy_rpc_types::eth::AccountInfo {
                    balance,
                    nonce,
                    code,
                    ..Default::default()
                });
            }
        }

        self.backend.get_account_info_at_block(address, Some(block_request)).await
    }
    /// Returns content of the storage at given address.
    ///
    /// Handler for ETH RPC call: `eth_getStorageAt`
    pub async fn storage_at(
        &self,
        address: Address,
        index: U256,
        block_number: Option<BlockId>,
    ) -> Result<B256> {
        rpc_info!("eth_getStorageAt");
        let block_request = self.block_request(block_number).await?;

        if let Some((fork, number)) = self.pre_fork_block(&block_request) {
            return Ok(B256::from(
                fork.storage_at(address, index, Some(BlockNumber::Number(number))).await?,
            ));
        }

        self.backend.storage_at(address, index, Some(block_request)).await
    }

    /// Returns storage values for multiple accounts and slots in a single call.
    ///
    /// Handler for ETH RPC call: `eth_getStorageValues`
    pub async fn storage_values(
        &self,
        requests: HashMap<Address, Vec<B256>>,
        block_number: Option<BlockId>,
    ) -> Result<HashMap<Address, Vec<B256>>> {
        rpc_info!("eth_getStorageValues");

        if requests.is_empty() {
            return Err(RpcError::invalid_params("empty request").into());
        }

        let total_slots: usize = requests.values().map(|s| s.len()).sum();
        if total_slots > 1024 {
            return Err(BlockchainError::RpcError(RpcError::invalid_params(format!(
                "total slot count {total_slots} exceeds limit 1024"
            ))));
        }

        let block_request = self.block_request(block_number).await?;

        if let Some((fork, number)) = self.pre_fork_block(&block_request) {
            let mut result: HashMap<Address, Vec<B256>> = HashMap::default();
            for (address, slots) in requests {
                let mut values = Vec::with_capacity(slots.len());
                for slot in &slots {
                    let val = fork
                        .storage_at(address, (*slot).into(), Some(BlockNumber::Number(number)))
                        .await?;
                    values.push(B256::from(val));
                }
                result.insert(address, values);
            }
            return Ok(result);
        }

        self.backend.storage_values(requests, Some(block_request)).await
    }

    /// Returns block with given number.
    ///
    /// Handler for ETH RPC call: `eth_getBlockByNumber`
    pub async fn block_by_number(&self, number: BlockNumber) -> Result<Option<AnyRpcBlock>> {
        rpc_info!("eth_getBlockByNumber");
        if number.is_pending() {
            return Ok(Some(self.pending_block().await?));
        }

        self.backend.block_by_number(number).await
    }

    /// Returns block header with given number.
    ///
    /// Handler for ETH RPC call: `eth_getHeaderByNumber`
    pub async fn header_by_number(
        &self,
        number: BlockNumber,
    ) -> Result<Option<WithOtherFields<AnyRpcHeader>>> {
        rpc_info!("eth_getHeaderByNumber");
        if number.is_pending() {
            return Ok(Some(rpc_header(self.pending_block().await?)));
        }

        Ok(self.backend.block_by_number(number).await?.map(rpc_header))
    }

    /// Returns a _full_ block with given number
    ///
    /// Handler for ETH RPC call: `eth_getBlockByNumber`
    pub async fn block_by_number_full(&self, number: BlockNumber) -> Result<Option<AnyRpcBlock>> {
        rpc_info!("eth_getBlockByNumber");
        if number.is_pending() {
            return self.pending_block_full().await;
        }
        self.backend.block_by_number_full(number).await
    }

    /// Returns the EIP-7928 block access list for a block.
    ///
    /// Handler for ETH RPC call: `eth_getBlockAccessList`
    pub async fn block_access_list(&self, block_id: BlockId) -> Result<Option<serde_json::Value>> {
        rpc_info!("eth_getBlockAccessList");
        let block_request = self.block_request(Some(block_id)).await?;
        let BlockRequest::Number(number) = block_request else { return Ok(None) };

        if let Some(fork) = self.get_fork()
            && fork.predates_fork_inclusive(number)
        {
            return Ok(fork.block_access_list(block_id).await?);
        }

        let block_access_list = match block_id {
            BlockId::Hash(hash) => self.backend.block_access_list_by_hash(hash.block_hash),
            BlockId::Number(_) => self.backend.block_access_list_by_number(number),
        };
        Ok(block_access_list
            .map(|bal| serde_json::to_value(bal).expect("BAL serialization is infallible")))
    }

    /// Returns the EIP-7928 block access list for a block hash.
    ///
    /// Handler for ETH RPC call: `eth_getBlockAccessListByBlockHash`
    pub async fn block_access_list_by_hash(
        &self,
        block_hash: B256,
    ) -> Result<Option<serde_json::Value>> {
        rpc_info!("eth_getBlockAccessListByBlockHash");
        if let Some(block_access_list) = self.backend.block_access_list_by_hash(block_hash) {
            return Ok(Some(
                serde_json::to_value(block_access_list).expect("BAL serialization is infallible"),
            ));
        }

        let Some(fork) = self.get_fork() else { return Ok(None) };

        // Only blocks we know to be mined after the fork point are guaranteed to be unknown
        // upstream. Anything else, including hashes we cannot resolve locally, is left to the fork.
        if let Some(block) = self.backend.get_block_by_hash(block_hash)
            && !fork.predates_fork_inclusive(block.header.number)
        {
            return Ok(None);
        }

        Ok(fork.block_access_list_by_hash(block_hash).await?)
    }

    /// Returns the EIP-7928 block access list for a block number.
    ///
    /// Handler for ETH RPC call: `eth_getBlockAccessListByBlockNumber`
    pub async fn block_access_list_by_number(
        &self,
        block_number: BlockNumber,
    ) -> Result<Option<serde_json::Value>> {
        rpc_info!("eth_getBlockAccessListByBlockNumber");
        let block_request = self.block_request(Some(BlockId::Number(block_number))).await?;
        let BlockRequest::Number(number) = block_request else { return Ok(None) };

        if let Some(fork) = self.get_fork()
            && fork.predates_fork_inclusive(number)
        {
            return Ok(fork.block_access_list_by_number(block_number).await?);
        }

        Ok(self
            .backend
            .block_access_list_by_number(number)
            .map(|bal| serde_json::to_value(bal).expect("BAL serialization is infallible")))
    }

    /// Returns the raw EIP-7928 block access list for a block.
    ///
    /// Handler for ETH RPC call: `eth_getBlockAccessListRaw`
    pub async fn block_access_list_raw(&self, block_id: BlockId) -> Result<Option<Bytes>> {
        rpc_info!("eth_getBlockAccessListRaw");
        let block_request = self.block_request(Some(block_id)).await?;
        let BlockRequest::Number(number) = block_request else { return Ok(None) };

        if let Some(fork) = self.get_fork()
            && fork.predates_fork_inclusive(number)
        {
            return Ok(fork.block_access_list_raw(block_id).await?);
        }

        let block_access_list = match block_id {
            BlockId::Hash(hash) => self.backend.block_access_list_by_hash(hash.block_hash),
            BlockId::Number(_) => self.backend.block_access_list_by_number(number),
        };
        Ok(block_access_list.map(|bal| {
            let mut encoded = Vec::new();
            alloy_rlp::encode_list(&bal, &mut encoded);
            encoded.into()
        }))
    }

    /// Returns the number of transactions sent from given address at given time (block number).
    ///
    /// Also checks the pending transactions if `block_number` is
    /// `BlockId::Number(BlockNumber::Pending)`
    ///
    /// Handler for ETH RPC call: `eth_getTransactionCount`
    pub async fn transaction_count(
        &self,
        address: Address,
        block_number: Option<BlockId>,
    ) -> Result<U256> {
        rpc_info!("eth_getTransactionCount");
        self.get_transaction_count(address, block_number).await.map(U256::from)
    }

    /// Returns a protocol or EIP-8130 channel nonce.
    #[cfg(feature = "base")]
    pub async fn transaction_count_with_key(
        &self,
        address: Address,
        block_number: Option<BlockId>,
        nonce_key: Option<U256>,
    ) -> Result<U256> {
        let Some(nonce_key) = nonce_key.filter(|key| !key.is_zero()) else {
            return self.transaction_count(address, block_number).await;
        };

        let block_request = self.block_request(block_number).await?;
        let timestamp = self.backend.block_request_timestamp(&block_request).await?;
        self.backend.ensure_base_eip8130_active_at(timestamp)?;
        if nonce_key == TxBaseConstants::NONCE_KEY_MAX {
            return Err(RpcError::invalid_params(
                "nonce_key NONCE_KEY_MAX selects the expiring-nonce channel which has no \
                 per-channel counter",
            )
            .into());
        }
        let slot = NonceManagerStorage::nonce_slot(address, nonce_key)
            .ok_or_else(|| RpcError::invalid_params("nonce_key 0 is the protocol nonce"))?;
        let word = self
            .backend
            .storage_at(NonceManagerStorage::ADDRESS, slot, Some(block_request))
            .await?;
        Ok(TxBaseNonce::decode_channel_nonce(word.into()))
    }

    /// Returns the number of transactions in a block with given block number.
    ///
    /// Handler for ETH RPC call: `eth_getBlockTransactionCountByNumber`
    pub async fn block_transaction_count_by_number(
        &self,
        block_number: BlockNumber,
    ) -> Result<Option<U256>> {
        rpc_info!("eth_getBlockTransactionCountByNumber");
        if block_number.is_pending() {
            let txs = self.pool.ready_transactions().collect();
            let block = self.backend.pending_block(txs).await?;
            return Ok(Some(U256::from(block.block.body.transactions.len())));
        }

        if let Some(count) =
            self.backend.with_block(block_number, |block| block.body.transactions.len())
        {
            return Ok(Some(U256::from(count)));
        }

        let block = self.backend.block_by_number(block_number).await?;
        Ok(block.map(|b| U256::from(b.transactions().len())))
    }

    /// Returns the code at given address at given time (block number).
    ///
    /// Handler for ETH RPC call: `eth_getCode`
    pub async fn get_code(&self, address: Address, block_number: Option<BlockId>) -> Result<Bytes> {
        rpc_info!("eth_getCode");
        let block_request = self.block_request(block_number).await?;
        if let Some((fork, number)) = self.pre_fork_block(&block_request) {
            return Ok(fork.get_code(address, number).await?);
        }
        self.backend.get_code(address, Some(block_request)).await
    }

    /// Returns the account and storage values of the specified account including the Merkle-proof.
    /// This call can be used to verify that the data you are pulling from is not tampered with.
    ///
    /// Handler for ETH RPC call: `eth_getProof`
    pub async fn get_proof(
        &self,
        address: Address,
        keys: Vec<JsonStorageKey>,
        block_number: Option<BlockId>,
    ) -> Result<EIP1186AccountProofResponse> {
        rpc_info!("eth_getProof");
        let block_request = self.block_request(block_number).await?;
        let slots = keys.iter().map(JsonStorageKey::as_b256).collect();

        // The fork block and earlier are proven by the fork, matching their published headers.
        let mut proof = if let BlockRequest::Number(number) = block_request
            && let Some(fork) = self.get_fork()
            && fork.predates_fork_inclusive(number)
        {
            fork.get_proof(address, slots, Some(number.into())).await?
        } else {
            self.backend.prove_account_at(address, slots, Some(block_request)).await?
        };

        // Return one proof per requested key, in request order and in the form it was requested.
        // A fork upstream can deduplicate repeated slots, so look each key's proof up by slot.
        let mut proofs = HashMap::<_, _>::default();
        for storage_proof in std::mem::take(&mut proof.storage_proof) {
            proofs.entry(storage_proof.key.as_b256()).or_insert(storage_proof);
        }
        proof.storage_proof = keys
            .iter()
            .filter_map(|key| {
                let storage_proof = proofs.get(&key.as_b256())?;
                Some(EIP1186StorageProof { key: *key, ..storage_proof.clone() })
            })
            .collect();
        Ok(proof)
    }

    /// Signs a transaction
    ///
    /// Handler for ETH RPC call: `eth_signTransaction`
    pub async fn sign_transaction(
        &self,
        request: WithOtherFields<TransactionRequest>,
    ) -> Result<String> {
        rpc_info!("eth_signTransaction");
        let request = self.parse_send_request(request)?;

        let from = self.sender_or_first_account(request.from())?;

        let nonce = self.request_nonce_for_transaction(&request, from).await?;

        let request = self.build_tx_request(request, nonce).await?;

        let signed_transaction = self.sign_request(&from, request)?.encoded_2718();
        Ok(alloy_primitives::hex::encode_prefixed(signed_transaction))
    }

    /// Sends a transaction
    ///
    /// Handler for ETH RPC call: `eth_sendTransaction`
    pub async fn send_transaction(
        &self,
        request: WithOtherFields<TransactionRequest>,
    ) -> Result<TxHash> {
        rpc_info!("eth_sendTransaction");
        let request = self.parse_send_request(request)?;

        let from = self.sender_or_first_account(request.from())?;
        // Keep nonce selection and pool insertion atomic with respect to other requests from
        // this sender. Explicit nonces retain the pool's normal replacement behavior.
        let _nonce_guard = if request.nonce().is_none() {
            let lock = self.nonce_locks.write().entry(from).or_default().clone();
            Some(lock.lock_owned().await)
        } else {
            None
        };
        let nonce = self.request_nonce_for_transaction(&request, from).await?;

        let typed_tx = self.build_tx_request(request, nonce).await?;

        let pending_transaction = self.sign_or_impersonate(typed_tx, from).await?;
        if pending_transaction.transaction.is_impersonated() {
            trace!(target : "node", ?from, "eth_sendTransaction: impersonating");
        }
        self.add_pending_transaction(pending_transaction).await
    }

    /// Resends a pending transaction with an updated gas price or gas limit.
    ///
    /// Handler for ETH RPC call: `eth_resend`
    pub async fn resend_transaction(
        &self,
        request: WithOtherFields<TransactionRequest>,
        gas_price: Option<U256>,
        gas_limit: Option<U64>,
    ) -> Result<TxHash> {
        rpc_info!("eth_resend");
        let mut request = self.parse_send_request(request)?;

        let from = self.sender_or_first_account(request.from())?;
        let nonce = request.nonce().ok_or_else(|| {
            BlockchainError::InvalidTransactionRequest(
                "missing transaction nonce in transaction spec".to_string(),
            )
        })?;

        if !self.pool.contains_sender_nonce(from, nonce) {
            return Err(BlockchainError::TransactionNotFound);
        }

        if let Some(gas_price) = gas_price.filter(|gas_price| !gas_price.is_zero()) {
            request.set_gas_price(gas_price.saturating_to());
        }

        if let Some(gas_limit) = gas_limit.filter(|gas_limit| *gas_limit != U64::ZERO) {
            request.set_gas_limit(gas_limit.to());
        }

        let typed_tx = self.build_tx_request(request, nonce).await?;

        let pending_transaction = self.sign_or_impersonate(typed_tx, from).await?;
        if pending_transaction.transaction.is_impersonated() {
            trace!(target : "node", ?from, "eth_resend: impersonating");
        }
        self.add_pending_transaction(pending_transaction).await
    }

    /// Waits for a transaction to be included in a block and returns its receipt (no timeout).
    async fn await_transaction_inclusion(&self, hash: TxHash) -> Result<FoundryTxReceipt> {
        let mut stream = self.new_block_notifications();
        // Check if the transaction is already included before listening for new blocks.
        if let Some(receipt) = self.backend.transaction_receipt(hash).await? {
            return Ok(receipt);
        }
        while let Some(notification) = stream.next().await {
            if let Some(new_block) = notification.as_new_block()
                && let Some(block) = self.backend.get_block_by_hash(new_block.hash)
                && block.body.transactions.iter().any(|tx| tx.hash() == hash)
                && let Some(receipt) = self.backend.transaction_receipt(hash).await?
            {
                return Ok(receipt);
            }
        }

        Err(BlockchainError::Message("Failed to await transaction inclusion".to_string()))
    }

    fn transaction_confirmation_timeout(timeout_ms: Option<u64>) -> Duration {
        const TIMEOUT_DURATION: Duration = Duration::from_secs(30);
        timeout_ms
            .filter(|timeout_ms| *timeout_ms > 0)
            .map(Duration::from_millis)
            .map(|timeout| timeout.min(TIMEOUT_DURATION))
            .unwrap_or(TIMEOUT_DURATION)
    }

    /// Waits for a transaction to be included in a block and returns its receipt, with timeout.
    async fn check_transaction_inclusion(
        &self,
        hash: TxHash,
        timeout_ms: Option<u64>,
    ) -> Result<FoundryTxReceipt> {
        let timeout_duration = Self::transaction_confirmation_timeout(timeout_ms);
        tokio::time::timeout(timeout_duration, self.await_transaction_inclusion(hash))
            .await
            .unwrap_or_else(|_elapsed| {
                Err(BlockchainError::TransactionConfirmationTimeout {
                    hash,
                    duration: timeout_duration,
                })
            })
    }

    /// Sends a transaction and waits for receipt
    ///
    /// Handler for ETH RPC call: `eth_sendTransactionSync`
    pub async fn send_transaction_sync(
        &self,
        request: WithOtherFields<TransactionRequest>,
    ) -> Result<FoundryTxReceipt> {
        rpc_info!("eth_sendTransactionSync");
        let hash = self.send_transaction(request).await?;
        self.check_transaction_inclusion(hash, None).await
    }

    /// Sends signed transaction, returning its hash.
    ///
    /// Handler for ETH RPC call: `eth_sendRawTransaction`
    pub async fn send_raw_transaction(&self, tx: Bytes) -> Result<TxHash> {
        rpc_info!("eth_sendRawTransaction");
        self.send_raw_transaction_with_validity(tx, Vec::new(), None).await
    }

    /// Sends a signed transaction that is only included where `validity` and `conditional` hold.
    async fn send_raw_transaction_with_validity(
        &self,
        tx: Bytes,
        validity: Vec<ValidityPredicate>,
        conditional: Option<TransactionConditional>,
    ) -> Result<TxHash> {
        if tx.is_empty() {
            return Err(BlockchainError::EmptyRawTransactionData);
        }

        // Built-in Tempo fee payer: raw transactions submitted in the fee payer service encoding,
        // in ox's `0x78` fee payer format or carrying the sponsorship placeholder ask the node to
        // sponsor them before submission (the sign-and-relay mode of the fee payer service
        // contract).
        let service_encoded = if self.backend.is_tempo() {
            normalize_fee_payer_service_encoding(tx.as_ref())
        } else {
            None
        };
        let raw = service_encoded.map(Bytes::from).unwrap_or(tx);

        let transaction = if raw.first() == Some(&EIP4844_TX_TYPE_ID) {
            // Pooled EIP-4844 decoding uses large stack frames for inline blobs. Isolate it from
            // the already-large RPC dispatcher without increasing every worker's stack.
            let raw = raw.clone();
            tokio::task::spawn_blocking(move || FoundryTxEnvelope::decode_2718_exact(&raw))
                .await
                .map_err(|_| {
                    BlockchainError::Internal("transaction decoding task panicked".into())
                })?
        } else {
            FoundryTxEnvelope::decode_2718_exact(&raw)
        }
        .map_err(|_| BlockchainError::FailedToDecodeSignedTransaction)?;

        self.ensure_typed_transaction_supported(&transaction)?;

        let transaction = match transaction {
            FoundryTxEnvelope::Tempo(aa_tx)
                if self.backend.is_tempo()
                    && aa_tx.tx().fee_payer_signature == Some(FEE_PAYER_SIGNATURE_MARKER) =>
            {
                FoundryTxEnvelope::Tempo(self.sponsor_sign_tempo_transaction(aa_tx).await?)
            }
            transaction => transaction,
        };

        if self.backend.is_tempo() {
            let classification = classify_payment_lane(raw.as_ref(), self.backend.tempo_hardfork());
            trace!(target: "node", tx = ?transaction.hash(), ?classification, "classified transaction lane");
        }

        let pending_transaction = new_pending_transaction(transaction)?;

        self.add_pending_transaction_with_validity(pending_transaction, validity, conditional).await
    }

    /// Sends a signed transaction that is only included where its validity predicates hold: at
    /// the state the transaction would execute on, in the block being built.
    ///
    /// A transaction whose predicates don't hold stays in the pool until the block-number bound
    /// they must carry has passed, which can lie at most [`MAX_VALIDITY_EXPIRY_SECS`] of Base block
    /// time ahead. The predicate signature is not checked.
    ///
    /// [`MAX_VALIDITY_EXPIRY_SECS`]: anvil_core::eth::validity::MAX_VALIDITY_EXPIRY_SECS
    ///
    /// Handler for RPC call: `base_sendRawTransactionValidity`
    #[cfg(feature = "base")]
    pub async fn send_raw_transaction_validity(
        &self,
        tx: Bytes,
        options: SendRawTransactionValidityOptions,
    ) -> Result<TxHash> {
        rpc_info!("base_sendRawTransactionValidity");
        if !self.backend.is_base() {
            return Err(RpcError::invalid_params(
                "base_sendRawTransactionValidity is only supported on Base networks",
            )
            .into());
        }
        let next_block = self.backend.best_number().saturating_add(1);
        // Base measures the expiry window at its own block time, which drops from 2 seconds to
        // 200 milliseconds with Denim, including for the block that activates it.
        let next_timestamp = self.backend.eip8130_pool_timestamp().saturating_add(2);
        let block_interval_millis =
            if self.backend.base_upgrade_at_timestamp(next_timestamp) >= BaseUpgrade::Denim {
                200
            } else {
                2_000
            };
        ValidityPredicate::validate_batch(&options.validity, next_block, block_interval_millis)
            .map_err(|err| RpcError::invalid_params(err.to_string()))?;
        self.send_raw_transaction_with_validity(tx, options.validity, None).await
    }

    /// Sends a signed transaction that is only included where `condition` holds.
    ///
    /// The condition must hold against the latest block and state when the transaction is sent,
    /// and again at the state the transaction would execute on, in the block being built. Like a
    /// sequencer, the pool drops a transaction whose `knownAccounts` don't match there, or whose
    /// `blockNumberMax` or `timestampMax` has passed. Storage-root conditions are rejected, since a
    /// fork only holds the storage it has touched.
    ///
    /// Handler for ETH RPC call: `eth_sendRawTransactionConditional`
    pub async fn send_raw_transaction_conditional(
        &self,
        tx: Bytes,
        condition: TransactionConditional,
    ) -> Result<TxHash> {
        rpc_info!("eth_sendRawTransactionConditional");
        self.send_raw_transaction_with_validity(tx, Vec::new(), Some(condition)).await
    }

    /// Classifies a raw transaction with the Tempo payment-lane rules of the active hardfork.
    pub fn anvil_classify_transaction(&self, tx: Bytes) -> Result<PaymentLaneClassification> {
        rpc_info!("anvil_classifyTransaction");
        if tx.is_empty() {
            return Err(BlockchainError::EmptyRawTransactionData);
        }

        FoundryTxEnvelope::decode_2718_exact(&tx)
            .map_err(|_| BlockchainError::FailedToDecodeSignedTransaction)?;

        Ok(self.classify_transaction_lane(tx.as_ref()))
    }

    fn classify_transaction_lane(&self, raw: &[u8]) -> PaymentLaneClassification {
        if !self.backend.is_tempo() {
            return PaymentLaneClassification::general(PaymentLaneReason::NotTempo);
        }

        classify_payment_lane(raw, self.backend.tempo_hardfork())
    }

    /// Sends signed transaction, returning its receipt.
    ///
    /// Handler for ETH RPC call: `eth_sendRawTransactionSync`
    pub async fn send_raw_transaction_sync(
        &self,
        tx: Bytes,
        timeout_ms: Option<u64>,
    ) -> Result<FoundryTxReceipt> {
        rpc_info!("eth_sendRawTransactionSync");

        let hash = self.send_raw_transaction(tx).await?;
        self.check_transaction_inclusion(hash, timeout_ms).await
    }

    /// Signs a raw Tempo transaction as the node's fee payer (sponsor) and returns the fully
    /// signed raw transaction without broadcasting it.
    ///
    /// This is the sign-only mode of the Tempo fee payer service contract, so
    /// `cast send --sponsor-url` and the tempo SDK relay transport can point directly at this
    /// node. Only available on Tempo networks.
    ///
    /// Handler for ETH RPC call: `eth_signRawTransaction`
    pub async fn sign_raw_transaction(&self, tx: Bytes) -> Result<Bytes> {
        rpc_info!("eth_signRawTransaction");
        if !self.backend.is_tempo() {
            return Err(BlockchainError::RpcUnimplemented);
        }

        if tx.is_empty() {
            return Err(BlockchainError::EmptyRawTransactionData);
        }

        // Fee payer service clients submit the request in the service encoding (a `0x00`
        // placeholder in the fee payer signature field) or in ox's `0x78` fee payer format.
        let service_encoded = normalize_fee_payer_service_encoding(tx.as_ref());
        let data = service_encoded.as_deref().unwrap_or(tx.as_ref());

        let transaction = FoundryTxEnvelope::decode_2718_exact(data)
            .map_err(|_| BlockchainError::FailedToDecodeSignedTransaction)?;

        let FoundryTxEnvelope::Tempo(aa_tx) = transaction else {
            return Err(RpcError::invalid_params(
                "only Tempo (0x76) transactions can be fee-payer signed",
            )
            .into());
        };

        let signed = self.sponsor_sign_tempo_transaction(aa_tx).await?;
        Ok(FoundryTxEnvelope::Tempo(signed).encoded_2718().into())
    }

    /// Fills the sponsor-owned fields of a sender-signed Tempo AA transaction.
    ///
    /// Mirrors the hosted Tempo fee payer service: the node's fee payer account selects the fee
    /// token when the sender left it open and signs the fee payer digest. Only the fee token and
    /// fee payer signature are touched, so the sender signature stays valid.
    async fn sponsor_sign_tempo_transaction(&self, tx: AASigned) -> Result<AASigned> {
        // The sender must have signed in the sponsored state (fee payer placeholder set): the
        // sender signature commits to whether a fee payer is present, so sponsoring a
        // transaction signed without the placeholder would invalidate it.
        match tx.tx().fee_payer_signature {
            Some(FEE_PAYER_SIGNATURE_MARKER) => {}
            Some(_) => {
                return Err(
                    RpcError::invalid_params("transaction is already fee-payer signed").into()
                );
            }
            None => {
                return Err(RpcError::invalid_params(
                    "transaction does not request sponsorship; sign it with the fee payer \
                     signature placeholder",
                )
                .into());
            }
        }

        let sender = tx.recover_signer().map_err(|_| {
            BlockchainError::RpcError(RpcError::invalid_params(
                "transaction must be signed by the sender before fee-payer signing",
            ))
        })?;

        let Some(sponsor) = self.backend.tempo_fee_payer().await else {
            return Err(RpcError::invalid_params("no Tempo fee payer account available").into());
        };
        if sponsor == sender {
            return Err(RpcError::invalid_params(format!(
                "Tempo fee payer {sponsor} must not equal the transaction sender"
            ))
            .into());
        }
        let signer = self.get_signer(sponsor).ok_or(BlockchainError::NoSignerAvailable)?;

        let (mut tx, sender_signature, _) = tx.into_parts();
        // The fee payer digest commits to the fee token, so it must be resolved first. The
        // service encoding omits the sender's fee token preference, letting the sponsor pick the
        // token it pays with.
        if tx.fee_token.is_none() {
            let max_fee = calc_gas_balance_spending(tx.gas_limit, tx.max_fee_per_gas);
            tx.fee_token = Some(self.backend.tempo_fee_payer_token(sponsor, max_fee).await?);
        }
        let digest = tx.fee_payer_signature_hash(sender);
        tx.fee_payer_signature = Some(signer.sign_hash(sponsor, digest).await?);

        Ok(tx.into_signed(sender_signature))
    }

    /// Call contract, returning the output data.
    ///
    /// Handler for ETH RPC call: `eth_call`
    pub async fn call(
        &self,
        request: WithOtherFields<TransactionRequest>,
        block_number: Option<BlockId>,
        overrides: EvmOverrides,
    ) -> Result<Bytes> {
        rpc_info!("eth_call");
        ensure_blob_fee_has_hashes(&request, false)?;
        let block_request = self.block_request(block_number).await?;
        if let Some((fork, number)) = self.pre_fork_block(&block_request) {
            if overrides.has_state() || overrides.has_block() {
                return Err(BlockchainError::EvmOverrideError(
                    "not available on past forked blocks".to_string(),
                ));
            }
            return Ok(fork.call_raw(&request, Some(number.into())).await?);
        }

        #[cfg(feature = "base")]
        if self.backend.is_base() && is_base_tx_request(&request) {
            let timestamp = self.backend.block_request_timestamp(&block_request).await?;
            self.backend.ensure_base_eip8130_active_at(timestamp)?;
        }

        let fees = FeeDetails::for_call(&request)?;
        // this can be blocking for a bit, especially in forking mode
        // <https://github.com/foundry-rs/foundry/issues/6036>
        self.on_blocking_task(|this| async move {
            let CallOutcome { exit, output, gas_used, .. } =
                this.backend.call(request, fees, Some(block_request), overrides).await?;
            trace!(target : "node", "Call status {:?}, gas {}", exit, gas_used);

            ensure_return_ok(exit, output)
        })
        .await
    }

    pub async fn call_many(
        &self,
        bundles: Vec<Bundle<WithOtherFields<TransactionRequest>>>,
        state_context: Option<StateContext>,
        state_override: Option<StateOverride>,
    ) -> Result<Vec<Vec<EthCallResponse>>> {
        rpc_info!("eth_callMany");
        let StateContext { transaction_index, block_number } = state_context.unwrap_or_default();
        let tx_index = transaction_index.and_then(|index| index.index());

        let block_request = self.block_request(block_number).await?;
        if let BlockRequest::Number(number) = block_request
            && let Some(fork) = self.get_fork()
            // The transactions of the fork block itself are only known to the fork.
            && (fork.predates_fork(number)
                || (tx_index.is_some()
                    && fork.predates_fork_inclusive(number)
                    && self.backend.get_block(number).is_none()))
        {
            return Ok(fork
                .call_many(
                    bundles,
                    Some(StateContext { transaction_index, block_number: Some(number.into()) }),
                    state_override,
                )
                .await?);
        }

        self.on_blocking_task(|this| async move {
            this.backend.call_many(bundles, Some(block_request), tx_index, state_override).await
        })
        .await
    }

    /// Simulates a bundle of signed transactions against the requested state.
    ///
    /// Handler for ETH RPC call: `eth_callBundle`.
    pub async fn call_bundle(&self, bundle: EthCallBundle) -> Result<EthCallBundleResponse> {
        rpc_info!("eth_callBundle");
        if bundle.txs.is_empty() {
            return Err(BlockchainError::RpcError(RpcError::invalid_params(
                "bundle missing txs".to_string(),
            )));
        }
        if bundle.block_number == 0 {
            return Err(BlockchainError::RpcError(RpcError::invalid_params(
                "bundle missing blockNumber".to_string(),
            )));
        }

        let block_request = self.block_request(Some(bundle.state_block_number.into())).await?;
        if let Some((fork, _)) = self.pre_fork_block(&block_request) {
            return Ok(fork.call_bundle(bundle).await?);
        }

        let transactions = bundle
            .txs
            .iter()
            .map(|raw| {
                if raw.is_empty() {
                    return Err(BlockchainError::EmptyRawTransactionData);
                }
                let transaction = FoundryTxEnvelope::decode_2718_exact(raw)
                    .map_err(|_| BlockchainError::FailedToDecodeSignedTransaction)?;
                self.ensure_typed_transaction_supported(&transaction)?;
                PendingTransaction::new(transaction).map_err(Into::into)
            })
            .collect::<Result<Vec<_>>>()?;

        self.on_blocking_task(|this| async move {
            this.backend.call_bundle(bundle, transactions, Some(block_request)).await
        })
        .await
    }

    pub async fn simulate_v1(
        &self,
        request: SimulatePayload,
        block_number: Option<BlockId>,
    ) -> Result<Vec<SimulatedBlock<AnyRpcBlock>>> {
        self.simulate_v1_raw(preserve_simulation_request_fields(request), block_number).await
    }

    pub(crate) async fn simulate_v1_raw(
        &self,
        request: SimulatePayload<WithOtherFields<TransactionRequest>>,
        block_number: Option<BlockId>,
    ) -> Result<Vec<SimulatedBlock<AnyRpcBlock>>> {
        rpc_info!("eth_simulateV1");
        match self.simulation_base(request, block_number).await? {
            SimulationBase::Fork { fork, request, block } => {
                Ok(fork.simulate_v1(&request, Some(block)).await?)
            }
            SimulationBase::Local { request, block_request } => {
                self.simulate_locally(request, block_request).await
            }
        }
    }

    /// Validates a simulation and resolves the block it builds on.
    ///
    /// A block that predates the fork has no local state, so its simulation runs on the fork's
    /// upstream with calls sanitized for this node's block interval.
    async fn simulation_base(
        &self,
        mut request: SimulatePayload<WithOtherFields<TransactionRequest>>,
        block_number: Option<BlockId>,
    ) -> Result<SimulationBase> {
        if request.block_state_calls.is_empty() {
            return Err(BlockchainError::RpcError(RpcError::invalid_params("empty input")));
        }
        if request.block_state_calls.len() > MAX_SIMULATE_BLOCKS as usize {
            return Err(BlockchainError::RpcError(RpcError {
                code: ErrorCode::ServerError(-38026),
                message: "too many blocks".into(),
                data: None,
            }));
        }
        let header_not_found = || {
            BlockchainError::RpcError(RpcError {
                code: ErrorCode::ServerError(-32000),
                message: "header not found".into(),
                data: None,
            })
        };
        let block_request =
            self.block_request(block_number).await.map_err(|error| match error {
                BlockchainError::BlockOutOfRange(_, _) | BlockchainError::BlockNotFound => {
                    header_not_found()
                }
                error => error,
            })?;

        if let Some((fork, number)) = self.pre_fork_block(&block_request) {
            let block_id = match block_number {
                Some(BlockId::Hash(hash)) => BlockId::Hash(hash),
                _ => number.into(),
            };
            let base_block = fork.fetch_block(block_id).await?.ok_or_else(header_not_found)?;
            request.block_state_calls = sanitize_simulation_blocks(
                request.block_state_calls,
                base_block.header.number(),
                base_block.header.timestamp(),
                self.simulation_block_interval(),
            )?;
            return Ok(SimulationBase::Fork {
                fork,
                request,
                block: base_block.header.hash.into(),
            });
        }

        Ok(SimulationBase::Local { request, block_request })
    }

    /// Returns the seconds between simulated blocks that do not override their time.
    fn simulation_block_interval(&self) -> u64 {
        const DEFAULT_BLOCK_INTERVAL_SECS: u64 = 12;

        self.backend.time().block_timestamp_interval().unwrap_or_else(|| {
            self.miner
                .block_interval()
                .map(|duration| {
                    duration
                        .as_secs()
                        .saturating_add(u64::from(duration.subsec_nanos() != 0))
                        .max(1)
                })
                .unwrap_or(DEFAULT_BLOCK_INTERVAL_SECS)
        })
    }

    /// Simulates `request` on a block with local state.
    async fn simulate_locally(
        &self,
        request: SimulatePayload<WithOtherFields<TransactionRequest>>,
        block_request: BlockRequest<FoundryTxEnvelope>,
    ) -> Result<Vec<SimulatedBlock<AnyRpcBlock>>> {
        let block_interval = self.simulation_block_interval();
        // this can be blocking for a bit, especially in forking mode
        // <https://github.com/foundry-rs/foundry/issues/6036>
        self.on_blocking_task(|this| async move {
            let simulated_blocks =
                this.backend.simulate_raw(request, Some(block_request), block_interval).await?;
            trace!(target : "node", "Simulate status {:?}", simulated_blocks);

            Ok(simulated_blocks)
        })
        .await
    }

    /// This method creates an EIP2930 type accessList based on a given Transaction. The accessList
    /// contains all storage slots and addresses read and written by the transaction, except for the
    /// sender account and the precompiles.
    ///
    /// It returns list of addresses and storage keys used by the transaction, plus the gas
    /// consumed when the access list is added. That is, it gives you the list of addresses and
    /// storage keys that will be used by that transaction, plus the gas consumed if the access
    /// list is included. Like eth_estimateGas, this is an estimation; the list could change
    /// when the transaction is actually mined. Adding an accessList to your transaction does
    /// not necessary result in lower gas usage compared to a transaction without an access
    /// list.
    ///
    /// Handler for ETH RPC call: `eth_createAccessList`
    pub async fn create_access_list(
        &self,
        request: WithOtherFields<TransactionRequest>,
        block_number: Option<BlockId>,
        state_override: Option<StateOverride>,
    ) -> Result<AccessListResult> {
        // Limit extra replays to geth's default HTTP timeout.
        const REPLAY_TIMEOUT: Duration = Duration::from_secs(30);

        rpc_info!("eth_createAccessList");
        let deadline = Instant::now() + REPLAY_TIMEOUT;
        ensure_blob_fee_has_hashes(&request, false)?;
        let block_request = self.block_request(block_number).await?;
        if let Some((fork, number)) = self.pre_fork_block(&block_request) {
            if state_override.is_some() {
                return Err(BlockchainError::EvmOverrideError(
                    "not available on past forked blocks".to_string(),
                ));
            }
            return Ok(fork.create_access_list_raw(&request, Some(number.into())).await?);
        }
        let typed_request = self.parse_transaction_request(request.clone())?;

        #[cfg(feature = "base")]
        if self.backend.is_base() && is_base_tx_request(&request) {
            let timestamp = self.backend.block_request_timestamp(&block_request).await?;
            self.backend.ensure_base_eip8130_active_at(timestamp)?;
            return Err(BlockchainError::InvalidTransactionRequest(
                "eth_createAccessList does not support EIP-8130 transaction requests".to_string(),
            ));
        }

        self.backend.prefetch_impersonated_configurable_accounts([request.from]).await;
        self.on_blocking_task(|this| async move {
            this.backend
                .with_database_at_and_context(
                    Some(block_request),
                    |state, block_env, monad_context| {
                        let mut cache_db = CacheDB::new(&*state);
                        if let Some(state_override) = state_override {
                            apply_state_overrides(state_override, &mut cache_db)?;
                        }

                        let (exit, gas_used, access_list) =
                            this.backend.build_access_list_with_state_and_context(
                                &cache_db,
                                typed_request,
                                block_env,
                                monad_context,
                                deadline,
                            )?;

                        Ok(AccessListResult {
                            access_list,
                            gas_used: U256::from(gas_used),
                            error: execution_error(exit),
                        })
                    },
                )
                .await
        })
        .await
    }

    /// Estimate gas needed for execution of given contract.
    /// If no block parameter is given, it will use the pending block by default
    ///
    /// Handler for ETH RPC call: `eth_estimateGas`
    pub async fn estimate_gas(
        &self,
        request: WithOtherFields<TransactionRequest>,
        block_number: Option<BlockId>,
        overrides: EvmOverrides,
    ) -> Result<U256> {
        rpc_info!("eth_estimateGas");
        ensure_blob_fee_has_hashes(&request, true)?;
        self.do_estimate_gas(request, block_number.or_else(|| Some(BlockId::pending())), overrides)
            .await
            .map(U256::from)
    }

    /// Fills a transaction request with default values for missing fields.
    ///
    /// This method populates missing transaction fields like nonce, gas limit,
    /// chain ID, and fee parameters with appropriate defaults.
    ///
    /// Handler for ETH RPC call: `eth_fillTransaction`
    pub async fn fill_transaction(
        &self,
        request: WithOtherFields<TransactionRequest>,
    ) -> Result<FillTransaction<AnyRpcTransaction>> {
        rpc_info!("eth_fillTransaction");
        let mut request = self.parse_send_request(request)?;

        let from = self.sender_or_first_account(request.from())?;

        let nonce = self.request_nonce_for_transaction(&request, from).await?;

        // Prefill gas limit with estimated gas and bubble up estimation errors directly.
        if request.gas_limit().is_none() {
            let block_request = self.block_request(Some(BlockId::pending())).await?;
            let estimated_gas = self.do_estimate_gas_typed(request.clone(), block_request).await?;
            request.set_gas_limit(estimated_gas as u64);
        }

        let typed_tx = self.build_tx_request(request, nonce).await?;
        let tx = typed_tx.into_impersonated();

        let raw = tx.encoded_2718().into();

        let mut tx =
            transaction_build(None, MaybeImpersonatedTransaction::new(tx), None, None, None);

        // Set the correct `from` address (overrides the recovered zero address from dummy
        // signature)
        tx.0.inner.inner = Recovered::new_unchecked(tx.0.inner.inner.into_inner(), from);

        Ok(FillTransaction { raw, tx })
    }

    /// Handler for RPC call: `anvil_getBlobsByTransactionHash`
    pub fn anvil_get_blob_by_tx_hash(&self, hash: B256) -> Result<Option<Vec<Blob>>> {
        rpc_info!("anvil_getBlobsByTransactionHash");
        Ok(self.backend.get_blob_by_tx_hash(hash)?)
    }

    /// Get transaction by its hash.
    ///
    /// This will check the storage for a matching transaction, if no transaction exists in storage
    /// this will also scan the mempool for a matching pending transaction
    ///
    /// Handler for ETH RPC call: `eth_getTransactionByHash`
    pub async fn transaction_by_hash(&self, hash: B256) -> Result<Option<AnyRpcTransaction>> {
        rpc_info!("eth_getTransactionByHash");
        let mut tx = self
            .pool
            .get_transaction(hash)
            .map(|pending| self.build_mined_or_pool_transaction(pending));
        if tx.is_none() {
            tx = self.backend.transaction_by_hash(hash).await?
        }

        Ok(tx)
    }

    /// Returns whether the transaction is in the pool or mined.
    ///
    /// Handler for RPC call: `base_transactionStatus`
    #[cfg(feature = "base")]
    pub async fn base_transaction_status(
        &self,
        hash: B256,
    ) -> Result<BaseTransactionStatusResponse> {
        rpc_info!("base_transactionStatus");
        if !self.backend.is_base() {
            return Err(RpcError::invalid_params(
                "base_transactionStatus is only supported on Base networks",
            )
            .into());
        }
        // Receipts include fork-block transactions but not ones the remote mined after the fork.
        let known =
            self.pool.contains(&hash) || self.backend.transaction_receipt(hash).await?.is_some();
        let status =
            if known { BaseTransactionStatus::Known } else { BaseTransactionStatus::Unknown };
        Ok(BaseTransactionStatusResponse { status })
    }

    fn build_pool_transaction(
        &self,
        pending: PendingTransaction<FoundryTxEnvelope>,
    ) -> AnyRpcTransaction {
        let from = *pending.sender();
        let tx = transaction_build(Some(*pending.hash()), pending.transaction, None, None, None);

        let WithOtherFields { inner: mut tx, other } = tx.0;
        // we set the from field here explicitly to the set sender of the pending transaction,
        // in case the transaction is impersonated.
        tx.inner = Recovered::new_unchecked(tx.inner.into_inner(), from);

        AnyRpcTransaction(WithOtherFields { inner: tx, other })
    }

    /// Builds a pooled transaction, or its mined version if its block is already stored, because
    /// the pool drops a transaction only after that.
    fn build_mined_or_pool_transaction(
        &self,
        pending: PendingTransaction<FoundryTxEnvelope>,
    ) -> AnyRpcTransaction {
        self.backend
            .mined_transaction_by_hash(*pending.hash())
            .unwrap_or_else(|| self.build_pool_transaction(pending))
    }

    /// Returns all ready transactions from the local pending pool.
    ///
    /// Handler for ETH RPC call: `eth_pendingTransactions`
    pub async fn pending_transactions(&self) -> Result<Vec<AnyRpcTransaction>> {
        rpc_info!("eth_pendingTransactions");
        Ok(self
            .pool
            .ready_transactions()
            .map(|pending| self.build_pool_transaction(pending.pending_transaction.clone()))
            .collect())
    }

    /// Returns the transaction by sender and nonce.
    ///
    /// This will check the mempool for pending transactions first, then perform a binary search
    /// over mined blocks to find the transaction.
    ///
    /// Handler for ETH RPC call: `eth_getTransactionBySenderAndNonce`
    pub async fn transaction_by_sender_and_nonce(
        &self,
        sender: Address,
        nonce: U256,
    ) -> Result<Option<AnyRpcTransaction>> {
        rpc_info!("eth_getTransactionBySenderAndNonce");

        // check pending txs first
        for pending_tx in self.pool.ready_transactions().chain(self.pool.pending_transactions()) {
            if U256::from(pending_tx.pending_transaction.nonce()) == nonce
                && *pending_tx.pending_transaction.sender() == sender
            {
                return Ok(Some(
                    self.build_mined_or_pool_transaction(pending_tx.pending_transaction.clone()),
                ));
            }
        }

        let highest_nonce = self.transaction_count(sender, None).await?.saturating_to::<u64>();
        let target_nonce = nonce.saturating_to::<u64>();

        // if the nonce is higher or equal to the highest nonce, the transaction doesn't exist
        if target_nonce >= highest_nonce {
            return Ok(None);
        }

        // no mined blocks yet
        let latest_block = self.backend.best_number();
        let first_block = if self.get_fork().is_some() { 0 } else { self.backend.genesis_number() };
        if latest_block <= first_block {
            return Ok(None);
        }

        // binary search for the block containing the transaction
        let mut low = first_block + 1;
        let mut high = latest_block;

        while low <= high {
            let mid = low + (high - low) / 2;
            let mid_nonce =
                self.transaction_count(sender, Some(mid.into())).await?.saturating_to::<u64>();

            if mid_nonce > target_nonce {
                high = mid - 1;
            } else {
                low = mid + 1;
            }
        }

        // Search the target block, which may predate the fork.
        let target_block = low;
        if target_block <= latest_block
            && let Some(block) = self.backend.block_by_number_full(target_block.into()).await?
        {
            return Ok(block
                .0
                .inner
                .transactions
                .into_transactions()
                .find(|tx| tx.from() == sender && tx.nonce() == target_nonce));
        }

        Ok(None)
    }

    /// Returns transaction receipt by transaction hash.
    ///
    /// Handler for ETH RPC call: `eth_getTransactionReceipt`
    pub async fn transaction_receipt(&self, hash: B256) -> Result<Option<FoundryTxReceipt>> {
        rpc_info!("eth_getTransactionReceipt");
        // The fork cannot know a pooled transaction. The pool drops a transaction only after its
        // block is stored, so its receipt, if any, is local.
        if self.pool.contains(&hash) {
            return Ok(self.backend.mined_transaction_receipt(hash).map(|receipt| receipt.inner));
        }
        self.backend.transaction_receipt(hash).await
    }

    /// Returns block receipts by block number.
    ///
    /// Handler for ETH RPC call: `eth_getBlockReceipts`
    pub async fn block_receipts(&self, number: BlockId) -> Result<Option<Vec<FoundryTxReceipt>>> {
        rpc_info!("eth_getBlockReceipts");
        if number == BlockId::pending() {
            let transactions = self.pool.ready_transactions().collect::<Vec<_>>();
            return Ok(Some(self.backend.pending_block_receipts(transactions).await?));
        }

        self.backend.block_receipts(number).await
    }

    /// Returns logs matching given filter object.
    ///
    /// Handler for ETH RPC call: `eth_getLogs`
    pub async fn logs(&self, filter: Filter) -> Result<Vec<Log>> {
        rpc_info!("eth_getLogs");
        let best = self.backend.best_number();
        let to_block =
            self.backend.convert_block_number_at(filter.block_option.get_to_block().copied(), best);
        if to_block > best {
            return Err(BlockchainError::BlockOutOfRange(best, to_block));
        }
        self.inner_logs(filter).await
    }

    async fn inner_logs(&self, filter: Filter) -> Result<Vec<Log>> {
        if filter.block_option.get_to_block().is_some_and(BlockNumber::is_pending) {
            let transactions = self.pool.ready_transactions().collect();
            return self.backend.logs_with_pending_block(filter, transactions).await;
        }
        self.backend.logs(filter).await
    }

    /// Creates a filter object, based on filter options, to notify when the state changes (logs).
    ///
    /// Handler for ETH RPC call: `eth_newFilter`
    pub async fn new_filter(&self, filter: Filter) -> Result<String> {
        rpc_info!("eth_newFilter");
        // Mining publishes a block and notifies its listeners under the mining lock. Take the
        // listener and the head under that lock, so a block mined during this call is neither
        // lost nor reported twice: the historic query covers the blocks up to `best` and the
        // listener reports each later block. The historic query runs without the lock and reads
        // the local blocks by height, so a reorg, rollback or `evm_revert` during this call is
        // not covered.
        let (blocks, best) = {
            let _mining = self.backend.lock_mining().await;
            (self.new_block_notifications(), self.backend.best_number())
        };
        // Valid future ranges have no historic logs to seed yet.
        let historic = match filter.block_option.get_from_block() {
            Some(BlockNumber::Number(from))
                if *from > best
                    && filter.block_option.get_to_block().is_none_or(|to| {
                        to.is_latest() || to.as_number().is_some_and(|to| to >= *from)
                    }) =>
            {
                vec![]
            }
            // Like an omitted `fromBlock`, `latest` only matches newly mined logs.
            Some(BlockNumber::Latest)
                if filter.block_option.get_to_block().is_none_or(|to| to.is_latest()) =>
            {
                vec![]
            }
            Some(_) => self.backend.logs_at(filter.clone(), best).await?,
            None => vec![],
        };
        let filter = EthFilter::Logs(Box::new(LogsFilter {
            blocks,
            storage: self.storage_info(),
            filter: FilteredParams::new(Some(filter)),
            historic: Some(historic),
            historic_blocks: Default::default(),
        }));
        Ok(self.filters.add_filter(filter).await)
    }

    /// Creates a filter in the node, to notify when a new block arrives.
    ///
    /// Handler for ETH RPC call: `eth_newBlockFilter`
    pub async fn new_block_filter(&self) -> Result<String> {
        rpc_info!("eth_newBlockFilter");
        let filter = EthFilter::Blocks(self.new_block_notifications());
        Ok(self.filters.add_filter(filter).await)
    }

    /// Creates a filter in the node, to notify when new pending transactions arrive.
    ///
    /// Handler for ETH RPC call: `eth_newPendingTransactionFilter`
    pub async fn new_pending_transaction_filter(&self, full: bool) -> Result<String> {
        rpc_info!("eth_newPendingTransactionFilter");
        let filter = if full {
            EthFilter::FullPendingTransactions(self.full_pending_transactions_filter())
        } else {
            EthFilter::PendingTransactions(self.new_ready_transactions())
        };
        Ok(self.filters.add_filter(filter).await)
    }

    /// Polling method for a filter, which returns an array of logs which occurred since last poll.
    ///
    /// Handler for ETH RPC call: `eth_getFilterChanges`
    pub async fn get_filter_changes(&self, id: &str) -> ResponseResult {
        rpc_info!("eth_getFilterChanges");
        self.filters.get_filter_changes(id).await
    }

    /// Returns an array of all logs matching filter with given id.
    ///
    /// Handler for ETH RPC call: `eth_getFilterLogs`
    pub async fn get_filter_logs(&self, id: &str) -> Result<Vec<Log>> {
        rpc_info!("eth_getFilterLogs");
        if let Some(filter) = self.filters.get_log_filter(id).await {
            self.inner_logs(filter).await
        } else {
            Err(BlockchainError::FilterNotFound)
        }
    }

    /// Handler for ETH RPC call: `eth_uninstallFilter`
    pub async fn uninstall_filter(&self, id: &str) -> Result<bool> {
        rpc_info!("eth_uninstallFilter");
        Ok(self.filters.uninstall_filter(id).await.is_some())
    }

    /// Returns EIP-2718 encoded raw transaction
    ///
    /// Handler for RPC call: `debug_getRawTransaction`
    pub async fn raw_transaction(&self, hash: B256) -> Result<Option<Bytes>> {
        rpc_info!("debug_getRawTransaction");
        self.inner_raw_transaction(hash).await
    }

    /// Returns EIP-2718 encoded raw receipts for the block.
    ///
    /// Handler for RPC call: `debug_getRawReceipts`.
    pub async fn raw_receipts(&self, block: BlockId) -> Result<Vec<Bytes>> {
        rpc_info!("debug_getRawReceipts");

        // In fork mode, serve pre-fork blocks from the upstream provider.
        if let BlockRequest::Number(number) = self.block_request(Some(block)).await?
            && let Some(fork) = self.get_fork()
            && fork.predates_fork_inclusive(number)
        {
            let receipts = fork.block_receipts(number).await?.unwrap_or_default();
            return Ok(receipts
                .into_iter()
                .map(|receipt| {
                    receipt.0.inner.inner.map_logs(|log| log.inner).encoded_2718().into()
                })
                .collect());
        }

        let block = self.backend.get_block(block).ok_or(BlockchainError::BlockNotFound)?;
        let receipts = self
            .backend
            .mined_receipts(block.header.hash_slow())
            .ok_or(BlockchainError::BlockNotFound)?;
        Ok(receipts.into_iter().map(|receipt| receipt.encoded_2718().into()).collect())
    }

    /// Returns EIP-2718 encoded raw transactions for the block.
    ///
    /// Handler for RPC call: `debug_getRawTransactions`.
    pub async fn raw_transactions(&self, block: BlockId) -> Result<Vec<Bytes>> {
        rpc_info!("debug_getRawTransactions");

        if let Some(block) = self.backend.get_block(block) {
            return Ok(block
                .body
                .transactions
                .into_iter()
                .map(|tx| tx.into_inner().into_canonical().encoded_2718().into())
                .collect());
        }

        // In fork mode, serve pre-fork blocks from the upstream provider. Genuinely unknown or
        // out-of-range blocks yield an empty result, mirroring reth; transport errors propagate.
        let Some(fork) = self.get_fork() else {
            return Ok(Vec::new());
        };
        let block = match block {
            BlockId::Number(BlockNumber::Pending) => None,
            BlockId::Number(number) => {
                let number = self.backend.convert_block_number(Some(number));
                if !fork.predates_fork_inclusive(number) {
                    return Ok(Vec::new());
                }
                fork.block_by_number_full(number).await?
            }
            BlockId::Hash(hash) => fork
                .block_by_hash_full(hash.block_hash)
                .await?
                .filter(|block| fork.predates_fork_inclusive(block.header().number())),
        };
        let Some(block) = block else {
            return Ok(Vec::new());
        };
        let BlockTransactions::Full(txs) = block.transactions() else {
            return Err(BlockchainError::Internal(
                "fork provider returned a non-full block for a full block request".to_string(),
            ));
        };
        txs.iter().map(encode_rpc_transaction).collect()
    }

    /// Returns RLP encoded raw block header.
    ///
    /// Handler for RPC call: `debug_getRawHeader`.
    pub async fn raw_header(&self, block: BlockId) -> Result<Bytes> {
        rpc_info!("debug_getRawHeader");
        if let Some(block) = self.backend.get_block(block) {
            return Ok(alloy_rlp::encode(&block.header).into());
        }
        // In fork mode, serve pre-fork blocks from the upstream provider.
        if let Some(fork) = self.get_fork()
            && let BlockRequest::Number(number) = self.trace_block_request(block).await?
            && fork.predates_fork_inclusive(number)
        {
            if let BlockId::Hash(hash) = block {
                let by_hash = fork.raw_header(block).await;
                if let Ok(Some(raw)) = &by_hash
                    && alloy_primitives::keccak256(raw) == hash.block_hash
                {
                    return Ok(raw.clone());
                }
                // Some upstreams only accept numbers. Do not attribute a new canonical block
                // at the same height to an old hash after a reorg.
                let by_number = fork.raw_header(BlockId::number(number)).await;
                if let Ok(Some(raw)) = &by_number
                    && alloy_primitives::keccak256(raw) == hash.block_hash
                {
                    return Ok(raw.clone());
                }
                return match (by_hash, by_number) {
                    (Err(error), _) | (_, Err(error)) => Err(error.into()),
                    _ => Err(BlockchainError::BlockNotFound),
                };
            }
            return fork
                .raw_header(BlockId::number(number))
                .await?
                .ok_or(BlockchainError::BlockNotFound);
        }
        Err(BlockchainError::BlockNotFound)
    }

    /// Returns RLP encoded raw block.
    ///
    /// Handler for RPC call: `debug_getRawBlock`.
    pub async fn raw_block(&self, block: BlockId) -> Result<Bytes> {
        rpc_info!("debug_getRawBlock");
        if let Some(block) = self.backend.get_block(block) {
            return Ok(alloy_rlp::encode(canonical_block(block)).into());
        }
        // In fork mode, serve pre-fork blocks from the upstream provider.
        if let Some(fork) = self.get_fork()
            && let BlockRequest::Number(number) = self.trace_block_request(block).await?
            && fork.predates_fork_inclusive(number)
        {
            if let BlockId::Hash(hash) = block {
                let by_hash = fork.raw_block(block).await;
                if let Ok(Some(raw)) = &by_hash
                    && raw_block_matches_hash(raw, hash.block_hash)
                {
                    return Ok(raw.clone());
                }
                let by_number = fork.raw_block(BlockId::number(number)).await;
                if let Ok(Some(raw)) = &by_number
                    && raw_block_matches_hash(raw, hash.block_hash)
                {
                    return Ok(raw.clone());
                }
                return match (by_hash, by_number) {
                    (Err(error), _) | (_, Err(error)) => Err(error.into()),
                    _ => Err(BlockchainError::BlockNotFound),
                };
            }
            return fork
                .raw_block(BlockId::number(number))
                .await?
                .ok_or(BlockchainError::BlockNotFound);
        }
        Err(BlockchainError::BlockNotFound)
    }

    /// Returns EIP-2718 encoded raw transaction by block hash and index
    ///
    /// Handler for RPC call: `eth_getRawTransactionByBlockHashAndIndex`
    pub async fn raw_transaction_by_block_hash_and_index(
        &self,
        block_hash: B256,
        index: Index,
    ) -> Result<Option<Bytes>> {
        rpc_info!("eth_getRawTransactionByBlockHashAndIndex");
        match self.backend.transaction_by_block_hash_and_index(block_hash, index).await? {
            Some(tx) => self.inner_raw_transaction(tx.tx_hash()).await,
            None => Ok(None),
        }
    }

    /// Returns EIP-2718 encoded raw transaction by block number and index
    ///
    /// Handler for RPC call: `eth_getRawTransactionByBlockNumberAndIndex`
    pub async fn raw_transaction_by_block_number_and_index(
        &self,
        block_number: BlockNumber,
        index: Index,
    ) -> Result<Option<Bytes>> {
        rpc_info!("eth_getRawTransactionByBlockNumberAndIndex");
        match self.transaction_by_block_number_and_index(block_number, index).await? {
            Some(tx) => self.inner_raw_transaction(tx.tx_hash()).await,
            None => Ok(None),
        }
    }

    /// Returns traces for the transaction hash for geth's tracing endpoint
    ///
    /// Handler for RPC call: `debug_traceTransaction`
    pub async fn debug_trace_transaction(
        &self,
        tx_hash: B256,
        opts: GethDebugTracingOptions,
    ) -> Result<GethTrace> {
        rpc_info!("debug_traceTransaction");
        self.backend.debug_trace_transaction(tx_hash, opts).await
    }

    /// Returns traces for all transactions in an RLP-encoded block.
    ///
    /// Handler for RPC call: `debug_traceBlock`
    pub async fn debug_trace_block(
        &self,
        rlp_block: Bytes,
        opts: GethDebugTracingOptions,
    ) -> Result<Vec<TraceResult>> {
        rpc_info!("debug_traceBlock");
        self.backend.debug_trace_block(rlp_block, opts).await
    }

    /// Returns traces for all transactions in a block by hash.
    ///
    /// Handler for RPC call: `debug_traceBlockByHash`
    pub async fn debug_trace_block_by_hash(
        &self,
        block_hash: B256,
        opts: GethDebugTracingOptions,
    ) -> Result<Vec<TraceResult>> {
        rpc_info!("debug_traceBlockByHash");
        self.backend.debug_trace_block_by_hash(block_hash, opts).await
    }

    /// Returns traces for all transactions in a block by number.
    ///
    /// Handler for RPC call: `debug_traceBlockByNumber`
    pub async fn debug_trace_block_by_number(
        &self,
        block_number: BlockNumber,
        opts: GethDebugTracingOptions,
    ) -> Result<Vec<TraceResult>> {
        rpc_info!("debug_traceBlockByNumber");
        self.backend.debug_trace_block_by_number(block_number, opts).await
    }

    /// Returns traces for the transaction for geth's tracing endpoint
    ///
    /// Handler for RPC call: `debug_traceCall`
    pub async fn debug_trace_call(
        &self,
        request: WithOtherFields<TransactionRequest>,
        block_number: Option<BlockId>,
        opts: GethDebugTracingCallOptions,
    ) -> Result<GethTrace> {
        rpc_info!("debug_traceCall");
        let block_request = self.block_request(block_number).await?;
        let fees = FeeDetails::for_call(&request)?;
        self.on_blocking_task(|this| async move {
            this.backend.call_with_tracing(request, fees, Some(block_request), opts).await
        })
        .await
    }

    /// Traces bundles of calls on top of a block, optionally at a transaction index of it.
    ///
    /// Handler for RPC call: `debug_traceCallMany`
    pub async fn debug_trace_call_many(
        &self,
        bundles: Vec<Bundle<WithOtherFields<TransactionRequest>>>,
        state_context: Option<StateContext>,
        opts: GethDebugTracingCallOptions,
    ) -> Result<Vec<Vec<GethTrace>>> {
        rpc_info!("debug_traceCallMany");
        let StateContext { transaction_index, block_number } = state_context.unwrap_or_default();
        let tx_index = transaction_index.and_then(|index| index.index());

        let block_request = self.block_request(block_number).await?;
        if let BlockRequest::Number(number) = block_request
            && let Some(fork) = self.get_fork()
            // The transactions of the fork block itself are only known to the fork.
            && (fork.predates_fork(number)
                || (tx_index.is_some()
                    && fork.predates_fork_inclusive(number)
                    && self.backend.get_block(number).is_none()))
        {
            return Ok(fork
                .debug_trace_call_many(
                    bundles,
                    Some(StateContext { transaction_index, block_number: Some(number.into()) }),
                    opts,
                )
                .await?);
        }

        self.on_blocking_task(|this| async move {
            this.backend.debug_trace_call_many(bundles, Some(block_request), tx_index, opts).await
        })
        .await
    }

    /// Traces calls sequentially on top of the same block.
    ///
    /// Handler for RPC call: `trace_callMany`.
    pub async fn trace_call_many(
        &self,
        calls: Vec<(WithOtherFields<TransactionRequest>, HashSet<TraceType>)>,
        block_number: Option<BlockId>,
    ) -> Result<Vec<TraceResults>> {
        rpc_info!("trace_callMany");
        let block_request = self.trace_block_request(block_number.unwrap_or_default()).await?;

        self.on_blocking_task(|this| async move {
            this.backend.trace_call_many(calls, Some(block_request)).await
        })
        .await
    }
}

// == impl EthApi anvil endpoints ==

impl EthApi<FoundryNetwork> {
    /// Mines a series of blocks.
    ///
    /// Handler for ETH RPC call: `anvil_mine`
    pub async fn anvil_mine(&self, num_blocks: Option<U256>, interval: Option<U256>) -> Result<()> {
        rpc_info!("anvil_mine");
        let interval = interval.map(|i| i.saturating_to::<u64>());
        let pin_timestamp = interval == Some(0);
        let blocks = num_blocks.unwrap_or(U256::ONE);
        if blocks.is_zero() {
            return Ok(());
        }

        self.on_blocking_task(|this| async move {
            // Hold the mining lock for the whole run, so a concurrent chain-height mutation cannot
            // unwind blocks this call already mined, and so an interval's time increase stays
            // paired with the block it was applied for.
            let _mining_guard = this.backend.lock_mining_owned().await;
            let time = this.backend.time();
            // mine all the blocks
            for index in 0..blocks.saturating_to::<u64>() {
                // With an interval, the first block jumps forwards in time by it and later blocks
                // follow their parent plus it, so time spent mining cannot widen a gap.
                let pending_increase = interval.map(|interval| {
                    if interval > 0 && index > 0 {
                        time.apply_logical_time_increase(interval)
                    } else {
                        time.apply_time_increase(interval)
                    }
                });
                if let Err(error) = this.mine_one_locked(pin_timestamp).await {
                    if let Some(pending) = pending_increase {
                        time.revert_time_increase(pending);
                    }
                    return Err(error);
                }
            }
            Ok(())
        })
        .await?;

        Ok(())
    }

    /// Helper function to find the storage slot for an ERC20 function call by testing slots
    /// from an access list until one holds the function's result.
    ///
    /// Rather than trying to reverse-engineer the storage layout, this function uses a
    /// "trial and error" approach: try overriding each slot that the function accesses,
    /// and see which one actually determines the function's return value.
    ///
    /// A slot is accepted only if it currently stores exactly the function's result, which
    /// rejects unrelated slots and words that pack the value with other non-zero data, and if
    /// overriding it with `expected_value` makes the function return `expected_value`. When the
    /// value is already set, writing such a slot is a no-op.
    ///
    /// ## Parameters
    /// - `token_address`: The ERC20 token contract address
    /// - `calldata`: The encoded function call (e.g., `balanceOf(user)` or `allowance(owner,
    ///   spender)`)
    /// - `expected_value`: The value we want to set (balance or allowance amount)
    ///
    /// ## Returns
    /// The storage slot (B256) that contains the target ERC20 data, or an error if no slot is
    /// found.
    async fn find_erc20_storage_slot(
        &self,
        token_address: Address,
        calldata: Bytes,
        expected_value: U256,
    ) -> Result<B256> {
        let tx = TransactionRequest::default().with_to(token_address).with_input(calldata.clone());

        // Returns the decoded result of the call with `overrides` applied.
        let call_value = |overrides: EvmOverrides| {
            let tx = WithOtherFields::new(tx.clone());
            async move {
                let result = self.call(tx, None, overrides).await?;
                U256::abi_decode(&result).map_err(|_| {
                    BlockchainError::Message("ERC20 call did not return a uint256".to_string())
                })
            }
        };
        let current_value = call_value(EvmOverrides::default()).await?;

        // first collect all the slots that are used by the function call
        let access_list_result =
            self.create_access_list(WithOtherFields::new(tx.clone()), None, None).await?;
        let access_list = access_list_result.access_list;

        // iterate over all the accessed slots and try to find the one that holds the result by
        // overriding the slot and checking the function call result
        for item in access_list.0 {
            if item.address != token_address {
                continue;
            };
            for slot in &item.storage_keys {
                if self.storage_at(token_address, (*slot).into(), None).await?
                    != B256::from(current_value)
                {
                    continue;
                }

                // A failed call means the slot does not hold the value.
                let account_override = AccountOverride::default()
                    .with_state_diff(std::iter::once((*slot, B256::from(expected_value))));
                let state_override = StateOverridesBuilder::default()
                    .append(token_address, account_override)
                    .build();
                if call_value(EvmOverrides::state(Some(state_override))).await.ok()
                    == Some(expected_value)
                {
                    return Ok(*slot);
                }
            }
        }

        Err(BlockchainError::Message("Unable to find storage slot".to_string()))
    }

    /// Sets the storage slot of `token_address` that holds the result of `calldata` to `value`.
    async fn set_erc20_storage_slot(
        &self,
        token_address: Address,
        calldata: Bytes,
        value: U256,
        what: &str,
    ) -> Result<()> {
        let slot =
            self.find_erc20_storage_slot(token_address, calldata, value).await.map_err(|_| {
                BlockchainError::Message(format!("Unable to set ERC20 {what}, no slot found"))
            })?;
        self.anvil_set_storage_at(token_address, slot.into(), value.into()).await?;
        Ok(())
    }

    /// Deals ERC20 tokens to a address
    ///
    /// Handler for RPC call: `anvil_dealERC20`
    pub async fn anvil_deal_erc20(
        &self,
        address: Address,
        token_address: Address,
        balance: U256,
    ) -> Result<()> {
        rpc_info!("anvil_dealERC20");

        if self.backend.is_tempo()
            && self.backend.try_set_tip20_balance(address, token_address, balance).await?
        {
            return Ok(());
        }

        sol! {
            #[sol(rpc)]
            contract IERC20 {
                function balanceOf(address target) external view returns (uint256);
            }
        }

        let calldata = IERC20::balanceOfCall { target: address }.abi_encode().into();
        self.set_erc20_storage_slot(token_address, calldata, balance, "balance").await
    }

    /// Deals TIP-20 tokens to an address.
    ///
    /// Handler for RPC call: `anvil_dealTIP20`.
    pub async fn anvil_deal_tip20(
        &self,
        address: Address,
        token_address: Address,
        balance: U256,
    ) -> Result<()> {
        rpc_info!("anvil_dealTIP20");
        self.ensure_tempo_mode()?;
        self.backend.set_tip20_balance(address, token_address, balance).await?;
        Ok(())
    }

    /// Sets the ERC20 allowance for a spender
    ///
    /// Handler for RPC call: `anvil_set_erc20_allowance`
    pub async fn anvil_set_erc20_allowance(
        &self,
        owner: Address,
        spender: Address,
        token_address: Address,
        amount: U256,
    ) -> Result<()> {
        rpc_info!("anvil_setERC20Allowance");

        if self.backend.is_tempo()
            && self.backend.try_set_tip20_allowance(owner, spender, token_address, amount).await?
        {
            return Ok(());
        }

        sol! {
            #[sol(rpc)]
            contract IERC20 {
                function allowance(address owner, address spender) external view returns (uint256);
            }
        }

        let calldata = IERC20::allowanceCall { owner, spender }.abi_encode().into();
        self.set_erc20_storage_slot(token_address, calldata, amount, "allowance").await
    }

    /// Recognizes a canonical Monad protocol envelope without requiring its reserved sender to be
    /// globally impersonated or recoverable from the envelope signature.
    ///
    /// The explicit reorg is trusted history, so a canonical envelope is attributed to the system
    /// sender, keeping its exact bytes and hash, and replays as a protocol system call. Other
    /// envelopes keep their ordinary sender resolution.
    #[cfg(feature = "monad")]
    fn monad_protocol_reorg_transaction(
        &self,
        transaction: &FoundryTxEnvelope,
    ) -> Option<PendingTransaction<FoundryTxEnvelope>> {
        if !self.backend.is_monad_protocol_envelope(transaction) {
            return None;
        }
        Some(PendingTransaction::with_sender(
            MaybeImpersonatedTransaction::new(transaction.clone()),
            monad_evm2::staking::constants::SYSTEM_ADDRESS,
        ))
    }

    /// Reorg the chain to a specific depth and mine new blocks back to the canonical height.
    ///
    /// e.g depth = 3
    ///     A  -> B  -> C  -> D  -> E
    ///     A  -> B  -> C' -> D' -> E'
    ///
    /// Depth specifies the height to reorg the chain back to. Depth must not exceed the current
    /// chain height, i.e. can't reorg past the genesis block.
    ///
    /// Optionally supply a list of transaction and block pairs that will populate the reorged
    /// blocks. The maximum block number of the pairs must not exceed the specified depth.
    ///
    /// Handler for RPC call: `anvil_reorg`
    pub async fn anvil_reorg(&self, options: ReorgOptions) -> Result<()> {
        rpc_info!("anvil_reorg");
        let api = self.clone();
        self.run_lifecycle_transition(async move { api.reorg(options).await })
            .await
            .map_err(BlockchainError::redact_fork_request)
    }

    /// Builds and signs a JSON transaction of `anvil_reorg`, estimating a missing gas limit on
    /// `gas_estimation_block`.
    async fn reorg_json_transaction(
        &self,
        request: FoundryTransactionRequest,
        from: Address,
        nonce: u64,
        fee_defaults: Option<TransactionFeeDefaults>,
        estimate_gas: impl AsyncFnOnce(FoundryTransactionRequest) -> Result<u128>,
    ) -> Result<PendingTransaction<FoundryTxEnvelope>> {
        let typed_tx = self
            .build_tx_request_with_fee_defaults(request, nonce, fee_defaults, estimate_gas)
            .await?;
        let protocol_pending = {
            #[cfg(feature = "monad")]
            {
                if from == monad_evm2::staking::constants::SYSTEM_ADDRESS {
                    self.monad_protocol_reorg_transaction(&typed_tx.clone().into_impersonated())
                } else {
                    None
                }
            }
            #[cfg(not(feature = "monad"))]
            {
                None
            }
        };
        match protocol_pending {
            Some(pending) => Ok(pending),
            None => self.sign_or_impersonate(typed_tx, from).await,
        }
    }

    /// Reorgs the chain on the lifecycle task.
    async fn reorg(&self, options: ReorgOptions) -> Result<()> {
        let mining_guard = self.backend.lock_mining().await;
        let depth = options.depth;
        let mut tx_block_pairs = options.tx_block_pairs;

        if let Some((_, num)) = tx_block_pairs.iter().find(|(_, num)| *num >= depth) {
            // A reorg of depth 0 mines no blocks, so there is nowhere to place the transactions.
            let Some(last_block) = depth.checked_sub(1) else {
                return Err(BlockchainError::RpcError(RpcError::invalid_params(
                    "Reorg depth must be at least 1 to include transactions",
                )));
            };
            return Err(BlockchainError::RpcError(RpcError::invalid_params(format!(
                "Block number for reorg tx will exceed the reorged chain height. Block number {num} must not exceed (depth-1) {last_block}"
            ))));
        }
        tx_block_pairs.sort_by_key(|a| a.1);

        let (current_height, common_height) = self.unwind_heights(depth, "Reorg")?;

        // Get the common ancestor block
        let common_block =
            self.rollback_block(common_height).await?.ok_or(BlockchainError::BlockNotFound)?;

        // Remember the blocks about to be replaced, so the replacement blocks differ from them
        // even when they hold the same transactions.
        let replaced_blocks = (common_height + 1..=current_height)
            .map(|number| {
                self.backend.block_hash_by_number(number).ok_or(BlockchainError::BlockNotFound)
            })
            .collect::<Result<Vec<_>>>()?;

        #[cfg(feature = "monad")]
        let fee_defaults = if self.backend.is_monad() {
            self.backend
                .monad_rollback_fee_defaults(&common_block, self.lowest_suggestion_tip())
                .await
                .map(|(base_fee, gas_price, blob_gas_price)| TransactionFeeDefaults {
                    base_fee,
                    gas_price,
                    blob_gas_price,
                })
        } else {
            None
        };
        #[cfg(not(feature = "monad"))]
        let fee_defaults = None;
        // Price fee-less transactions for the blocks mined on top of the common block, not for the
        // head that is about to be discarded.
        let fee_defaults = fee_defaults.or_else(|| {
            let (base_fee, blob_fees) = self.backend.next_block_fees_after(&common_block.header);
            Some(TransactionFeeDefaults {
                base_fee,
                gas_price: self.gas_price_for_base_fee(base_fee),
                blob_gas_price: self
                    .backend
                    .fees()
                    .blob_params()
                    .calc_blob_fee(blob_fees.excess_blob_gas),
            })
        });

        // Convert the transaction requests to pool transactions if they exist, otherwise use empty
        // hashmap
        let mut block_pool_txs = if tx_block_pairs.is_empty() {
            HashMap::default()
        } else {
            // Manage nonces for each signer
            // address -> cumulative nonce
            let mut nonces: HashMap<Address, u64> = HashMap::default();

            let mut txs = HashMap::<_, Vec<_>>::default();
            for pair in tx_block_pairs {
                let (tx_data, block_index) = pair;

                let (pending, rebuild) = match tx_data {
                    TransactionData::Raw(bytes) => {
                        let decoded = FoundryTxEnvelope::decode_2718_exact(bytes.as_ref())
                            .map_err(|_| BlockchainError::FailedToDecodeSignedTransaction)?;
                        if matches!(&decoded, FoundryTxEnvelope::Celo(_)) {
                            self.ensure_typed_transaction_supported(&decoded)?;
                        }
                        let protocol_pending = {
                            #[cfg(feature = "monad")]
                            {
                                self.monad_protocol_reorg_transaction(&decoded)
                            }
                            #[cfg(not(feature = "monad"))]
                            {
                                None
                            }
                        };
                        let pending = if let Some(pending) = protocol_pending {
                            pending
                        } else {
                            PendingTransaction::new(decoded)?
                        };
                        (pending, None)
                    }

                    TransactionData::JSON(mut request) => {
                        self.fill_blob_sidecar(&mut request)?;
                        let request = if request.transaction_type
                            == Some(foundry_primitives::CIP64_TX_TYPE)
                            || request
                                .other
                                .get("feeCurrency")
                                .is_some_and(|value| !value.is_null())
                        {
                            self.parse_transaction_request(request)?
                        } else {
                            request.inner.into()
                        };
                        let from = self.sender_or_first_account(request.from())?;

                        // Get the nonce at the common block
                        let curr_nonce = nonces.entry(from).or_insert(
                            self.get_transaction_count(
                                from,
                                Some(common_block.header.number().into()),
                            )
                            .await?,
                        );
                        let nonce = *curr_nonce;
                        *curr_nonce += 1;

                        // A missing gas limit is estimated again once the earlier transactions of
                        // its block have run on the new chain; this build only validates it.
                        let rebuild =
                            request.gas_limit().is_none().then(|| (request.clone(), from, nonce));
                        let pending = self
                            .reorg_json_transaction(
                                request,
                                from,
                                nonce,
                                fee_defaults,
                                async |request| {
                                    self.do_estimate_gas_typed(
                                        request,
                                        BlockRequest::Number(common_block.header.number()),
                                    )
                                    .await
                                },
                            )
                            .await?;
                        (pending, rebuild)
                    }
                };

                let pooled = PoolTransaction::new(pending).with_replay();
                txs.entry(block_index).or_default().push((Arc::new(pooled), rebuild));
            }

            txs
        };

        self.rollback_backend(common_block, &mining_guard).await?;
        for (index, replaced_block) in (0..depth).zip(replaced_blocks) {
            let mut block_txs = Vec::new();
            let mut state = ReorgBlockState::default();
            for (pooled, rebuild) in block_pool_txs.remove(&index).unwrap_or_default() {
                let pooled = match rebuild {
                    Some((request, from, nonce)) => {
                        let pending = self
                            .reorg_json_transaction(
                                request,
                                from,
                                nonce,
                                fee_defaults,
                                async |request| {
                                    self.backend
                                        .prefetch_impersonated_configurable_accounts([
                                            request.from()
                                        ])
                                        .await;
                                    self.backend
                                        .with_reorg_block_state(
                                            &mut state,
                                            &block_txs,
                                            replaced_block,
                                            |state, block, monad_context| {
                                                self.do_estimate_gas_with_state(
                                                    request,
                                                    state,
                                                    block,
                                                    monad_context,
                                                    PrecompileOverrides::default(),
                                                )
                                            },
                                        )
                                        .await
                                },
                            )
                            .await?;
                        Arc::new(PoolTransaction::new(pending).with_replay())
                    }
                    None => pooled,
                };
                block_txs.push(pooled);
            }
            self.backend.mine_reorg_block(block_txs, replaced_block, &mining_guard).await?;
        }
        self.prune_pool_to_account_nonces().await;
        Ok(())
    }

    /// Mine blocks, instantly.
    ///
    /// Handler for RPC call: `evm_mine`
    ///
    /// This will mine the blocks regardless of the configured mining mode.
    /// **Note**: ganache returns `0x0` here as placeholder for additional meta-data in the future.
    pub async fn evm_mine(&self, opts: Option<MineOptions>) -> Result<String> {
        rpc_info!("evm_mine");

        self.do_evm_mine(opts).await?;

        Ok("0x0".to_string())
    }

    /// Mine blocks, instantly and return the mined blocks.
    ///
    /// Handler for RPC call: `evm_mine_detailed`
    ///
    /// This will mine the blocks regardless of the configured mining mode.
    ///
    /// **Note**: This behaves exactly as [Self::evm_mine] but returns different output, for
    /// compatibility reasons, this is a separate call since `evm_mine` is not an anvil original.
    /// and `ganache` may change the `0x0` placeholder.
    pub async fn evm_mine_detailed(&self, opts: Option<MineOptions>) -> Result<Vec<AnyRpcBlock>> {
        rpc_info!("evm_mine_detailed");

        // Keep the mining lock for the block reads below: the chain height this reports must still
        // cover every block that was just mined.
        let (mined_blocks, _mining_guard) = self.do_evm_mine(opts).await?;

        #[cfg(test)]
        if let Some(hook) = &self.mine_detailed_test_hook {
            hook.before_block_reads.notify_one();
            hook.resume.notified().await;
        }

        let mut blocks = Vec::with_capacity(mined_blocks as usize);

        let latest = self.backend.best_number();
        for offset in (0..mined_blocks).rev() {
            let block_num = latest - offset;
            if let Some(mut block) =
                self.backend.block_by_number_full(BlockNumber::Number(block_num)).await?
            {
                let block_txs = match block.transactions_mut() {
                    BlockTransactions::Full(txs) => txs,
                    BlockTransactions::Hashes(_) | BlockTransactions::Uncle => unreachable!(),
                };
                for tx in block_txs.iter_mut() {
                    if let Some(receipt) = self.backend.mined_transaction_receipt(tx.tx_hash())
                        && let Some(output) = receipt.out
                    {
                        // insert revert reason if failure
                        if !receipt.inner.as_ref().status()
                            && let Some(reason) = RevertDecoder::new().maybe_decode(&output, None)
                        {
                            tx.other.insert(
                                "revertReason".to_string(),
                                serde_json::to_value(reason).expect("Infallible"),
                            );
                        }
                        tx.other.insert(
                            "output".to_string(),
                            serde_json::to_value(output).expect("Infallible"),
                        );
                    }
                }
                block.transactions = BlockTransactions::Full(block_txs.clone());
                blocks.push(block);
            }
        }

        Ok(blocks)
    }

    /// Execute a transaction regardless of signature status
    ///
    /// Handler for ETH RPC call: `eth_sendUnsignedTransaction`
    pub async fn eth_send_unsigned_transaction(
        &self,
        request: WithOtherFields<TransactionRequest>,
    ) -> Result<TxHash> {
        rpc_info!("eth_sendUnsignedTransaction");
        let request = self.parse_send_request(request)?;
        // either use the impersonated account of the request's `from` field
        let from = request.from().ok_or(BlockchainError::NoSignerAvailable)?;

        let nonce = self.request_nonce_for_transaction(&request, from).await?;

        let typed_tx = self.build_tx_request(request, nonce).await?;

        let transaction = typed_tx.into_impersonated();

        self.ensure_typed_transaction_supported(&transaction)?;

        let pending_transaction = PendingTransaction::with_impersonated(transaction, from);

        self.add_pending_transaction(pending_transaction).await
    }

    /// Returns a summary of all the transactions currently pending for inclusion in the next
    /// block(s), as well as the ones that are being scheduled for future execution only.
    ///
    /// See [here](https://geth.ethereum.org/docs/rpc/ns-txpool#txpool_inspect) for more details
    ///
    /// Handler for ETH RPC call: `txpool_inspect`
    pub async fn txpool_inspect(&self) -> Result<TxpoolInspect> {
        rpc_info!("txpool_inspect");
        let mut inspect = TxpoolInspect::default();

        fn convert(tx: Arc<PoolTransaction<FoundryTxEnvelope>>) -> TxpoolInspectSummary {
            let tx = &tx.pending_transaction.transaction;
            let to = tx.to();
            let gas_price = tx.max_fee_per_gas();
            let value = tx.value();
            let gas = tx.gas_limit();
            TxpoolInspectSummary { to, value, gas, gas_price }
        }

        // Note: naming differs geth vs anvil:
        //
        // _Pending transactions_ are transactions that are ready to be processed and included in
        // the block. _Queued transactions_ are transactions where the transaction nonce is
        // not in sequence. The transaction nonce is an incrementing number for each transaction
        // with the same From address.
        for pending in self.pool.ready_transactions() {
            let entry = inspect.pending.entry(*pending.pending_transaction.sender()).or_default();
            let key = txpool_transaction_key(&pending.pending_transaction);
            entry.insert(key, convert(pending));
        }
        for queued in self.pool.pending_transactions() {
            let entry = inspect.queued.entry(*queued.pending_transaction.sender()).or_default();
            let key = txpool_transaction_key(&queued.pending_transaction);
            entry.insert(key, convert(queued));
        }
        Ok(inspect)
    }

    /// Returns the details of all transactions currently pending for inclusion in the next
    /// block(s), as well as the ones that are being scheduled for future execution only.
    ///
    /// See [here](https://geth.ethereum.org/docs/rpc/ns-txpool#txpool_content) for more details
    ///
    /// Handler for ETH RPC call: `txpool_content`
    pub async fn txpool_content(&self) -> Result<TxpoolContent<AnyRpcTransaction>> {
        rpc_info!("txpool_content");
        Ok(self.build_txpool_content(None))
    }

    /// Builds the txpool content, optionally filtered to a single sender.
    ///
    /// When `filter` is `Some`, only transactions from that sender are converted, avoiding the
    /// cost of building RPC transactions for unrelated senders.
    fn build_txpool_content(&self, filter: Option<Address>) -> TxpoolContent<AnyRpcTransaction> {
        let mut content = TxpoolContent::<AnyRpcTransaction>::default();
        let convert = |tx: Arc<PoolTransaction<FoundryTxEnvelope>>| {
            self.build_pool_transaction(tx.pending_transaction.clone())
        };

        for pending in self.pool.ready_transactions() {
            let sender = *pending.pending_transaction.sender();
            if filter.is_some_and(|from| from != sender) {
                continue;
            }
            let entry = content.pending.entry(sender).or_default();
            let key = txpool_transaction_key(&pending.pending_transaction);
            entry.insert(key, convert(pending));
        }
        for queued in self.pool.pending_transactions() {
            let sender = *queued.pending_transaction.sender();
            if filter.is_some_and(|from| from != sender) {
                continue;
            }
            let entry = content.queued.entry(sender).or_default();
            let key = txpool_transaction_key(&queued.pending_transaction);
            entry.insert(key, convert(queued));
        }

        content
    }

    /// Returns the details of all transactions currently pending for inclusion in the next
    /// block(s), as well as the ones that are being scheduled for future execution only, filtered
    /// by sender.
    ///
    /// See [here](https://geth.ethereum.org/docs/rpc/ns-txpool#txpool_contentFrom) for more details
    ///
    /// Handler for ETH RPC call: `txpool_contentFrom`
    pub async fn txpool_content_from(
        &self,
        from: Address,
    ) -> Result<TxpoolContentFrom<AnyRpcTransaction>> {
        rpc_info!("txpool_contentFrom");
        let mut content = self.build_txpool_content(Some(from));
        Ok(content.remove_from(&from))
    }
}

impl EthApi<FoundryNetwork> {
    /// Executes the `evm_mine` and returns the number of blocks mined, along with the mining lock
    /// they were mined under so a caller can keep reading the chain it just extended.
    async fn do_evm_mine(
        &self,
        opts: Option<MineOptions>,
    ) -> Result<(u64, tokio::sync::OwnedMutexGuard<()>)> {
        let mut blocks_to_mine = 1u64;
        let next_timestamp = if let Some(opts) = opts {
            match opts {
                MineOptions::Timestamp(timestamp) => timestamp,
                MineOptions::Options { timestamp, blocks } => {
                    if let Some(blocks) = blocks {
                        blocks_to_mine = blocks;
                    }
                    timestamp
                }
            }
        } else {
            None
        };

        // this can be blocking for a bit, especially in forking mode
        // <https://github.com/foundry-rs/foundry/issues/6036>
        //
        // Hold the mining lock for the whole run instead of re-taking it per block, so that no
        // concurrent chain-height mutation can unwind blocks this call already mined, and so the
        // requested next-block timestamp cannot be consumed by another block producer first.
        let mining_guard = self
            .on_blocking_task(|this| async move {
                let mining_guard = this.backend.lock_mining_owned().await;
                if let Some(timestamp) = next_timestamp {
                    // timestamp was explicitly provided to be the next timestamp
                    this.evm_set_next_block_timestamp(timestamp)?;
                }
                #[cfg(test)]
                let mut first_block_hook = this.mine_detailed_test_hook.as_ref();
                // mine all the blocks
                for _ in 0..blocks_to_mine {
                    this.mine_one_locked(false).await?;
                    #[cfg(test)]
                    if let Some(hook) = first_block_hook.take() {
                        hook.first_block_mined.notify_one();
                        hook.resume.notified().await;
                    }
                }
                Ok(mining_guard)
            })
            .await?;

        Ok((blocks_to_mine, mining_guard))
    }

    async fn do_estimate_gas(
        &self,
        request: WithOtherFields<TransactionRequest>,
        block_number: Option<BlockId>,
        overrides: EvmOverrides,
    ) -> Result<u128> {
        let block_request = self.block_request(block_number).await?;
        if let Some((fork, number)) = self.pre_fork_block(&block_request) {
            if overrides.has_state() || overrides.has_block() {
                return Err(BlockchainError::EvmOverrideError(
                    "not available on past forked blocks".to_string(),
                ));
            }
            return Ok(fork.estimate_gas_raw(&request, Some(number.into())).await?);
        }

        self.backend.prefetch_impersonated_configurable_accounts([request.from]).await;
        // this can be blocking for a bit, especially in forking mode
        // <https://github.com/foundry-rs/foundry/issues/6036>
        self.on_blocking_task(|this| async move {
            let request = this.parse_transaction_request(request)?;
            this.backend
                .with_database_at_and_context(
                    Some(block_request),
                    |state, mut block, monad_context| {
                        let mut cache_db = CacheDB::new(&*state);
                        if let Some(block_overrides) = overrides.block {
                            apply_block_overrides(*block_overrides, &mut cache_db, &mut block);
                        }
                        let precompile_overrides = this
                            .backend
                            .call_precompile_overrides(overrides.state.as_ref(), &block)?;
                        if let Some(state_overrides) = overrides.state {
                            apply_state_overrides(state_overrides, &mut cache_db)?;
                        }
                        this.do_estimate_gas_with_state(
                            request,
                            &cache_db,
                            block,
                            monad_context,
                            precompile_overrides,
                        )
                    },
                )
                .await
        })
        .await
    }

    async fn do_estimate_gas_typed(
        &self,
        request: FoundryTransactionRequest,
        block_request: BlockRequest<FoundryTxEnvelope>,
    ) -> Result<u128> {
        self.backend.prefetch_impersonated_configurable_accounts([request.from()]).await;
        self.on_blocking_task(|this| async move {
            this.backend
                .with_database_at_and_context(Some(block_request), |state, block, monad_context| {
                    this.do_estimate_gas_with_state(
                        request,
                        &state,
                        block,
                        monad_context,
                        PrecompileOverrides::default(),
                    )
                })
                .await
        })
        .await
    }

    /// Returns the priority of the transaction based on the current `TransactionOrder`
    fn transaction_priority(&self, tx: &FoundryTxEnvelope) -> TransactionPriority {
        self.transaction_order.read().priority(tx)
    }

    /// Returns a listener for pending transactions, yielding full transactions
    pub fn full_pending_transactions(&self) -> UnboundedReceiver<AnyRpcTransaction> {
        let (tx, rx) = unbounded_channel();
        let mut hashes = self.new_ready_transaction_subscription();

        let this = self.clone();

        tokio::spawn(async move {
            while let Some(hash) = hashes.next().await {
                if let Ok(Some(txn)) = this.full_pending_transaction(hash).await
                    && tx.send(txn).is_err()
                {
                    break;
                }
            }
        });

        rx
    }

    /// Returns a bounded stream of full pending transactions for poll-based filters.
    ///
    /// Unlike [`Self::full_pending_transactions`], this applies backpressure via a bounded channel,
    /// so an unpolled filter cannot buffer transactions without bound.
    pub fn full_pending_transactions_filter(&self) -> mpsc::Receiver<AnyRpcTransaction> {
        // Mirror the pool's ready-listener buffer so a full filter is bounded like a hash filter.
        let (tx, rx) = mpsc::channel(2048);
        let mut hashes = self.new_ready_transactions();
        let this = self.clone();

        tokio::spawn(async move {
            while let Some(hash) = hashes.next().await {
                if let Ok(Some(txn)) = this.full_pending_transaction(hash).await
                    && tx.send(txn).await.is_err()
                {
                    break;
                }
            }
        });

        rx
    }

    /// Returns a transaction for the streams of full pending transactions. They show it as pending
    /// while the pool has it, even if its block is already stored.
    async fn full_pending_transaction(&self, hash: B256) -> Result<Option<AnyRpcTransaction>> {
        match self.pool.get_transaction(hash) {
            Some(pending) => Ok(Some(self.build_pool_transaction(pending))),
            None => self.backend.transaction_by_hash(hash).await,
        }
    }

    /// Returns a listener for new block receipts.
    pub fn transaction_receipts_subscription(
        &self,
        filter: TransactionReceiptsParams,
    ) -> UnboundedReceiver<Vec<FoundryTxReceipt>> {
        let (tx, rx) = unbounded_channel();
        let mut blocks = self.new_block_notifications();
        let this = self.clone();

        tokio::spawn(async move {
            // Precompute the hash filter once.
            let hash_filter = filter
                .transaction_hashes
                .filter(|hashes| !hashes.is_empty())
                .map(|hashes| hashes.into_iter().collect::<B256Set>());

            loop {
                let notification = tokio::select! {
                    biased;
                    // Exit when the subscriber unsubscribes, even while awaiting the next block.
                    _ = tx.closed() => break,
                    maybe_block = blocks.next() => match maybe_block {
                        Some(block) => block,
                        None => break,
                    },
                };

                let Some(block) = notification.as_new_block() else {
                    continue;
                };

                let receipts = match this.block_receipts(BlockId::hash(block.hash)).await {
                    Ok(Some(mut receipts)) => {
                        if let Some(hashes) = &hash_filter {
                            receipts.retain(|receipt| hashes.contains(&receipt.transaction_hash()));
                        }
                        receipts
                    }
                    Ok(None) => continue,
                    Err(err) => {
                        trace!(target: "node", %err, "failed to build block receipts for subscription");
                        continue;
                    }
                };

                if receipts.is_empty() {
                    continue;
                }

                if tx.send(receipts).is_err() {
                    break;
                }
            }
        });

        rx
    }

    /// Mines exactly one block
    pub async fn mine_one(&self) -> Result<()> {
        let _mining = self.backend.lock_mining().await;
        self.mine_one_locked(false).await
    }

    /// Mines exactly one block while the caller holds the mining lock.
    async fn mine_one_locked(&self, pin_timestamp: bool) -> Result<()> {
        let transactions = self.pool.ready_transactions().collect::<Vec<_>>();
        let mut outcome = self
            .backend
            .mine_block_locked(transactions, pin_timestamp, false)
            .await
            .map_err(BlockchainError::redact_fork_request)?;

        trace!(target: "node", blocknumber = ?outcome.block_number, "mined block");
        self.pool.add_expired_transactions(&mut outcome);
        if let Some(delay) = self.pool.on_mined_block(outcome) {
            self.miner.retry_ready_transactions(delay);
        }
        Ok(())
    }

    /// Returns the pending block with tx hashes
    async fn pending_block(&self) -> Result<AnyRpcBlock> {
        let transactions = self.pool.ready_transactions().collect::<Vec<_>>();
        let info = self.backend.pending_block(transactions).await?;
        Ok(self.backend.convert_block(info.block))
    }

    /// Returns the full pending block with `Transaction` objects
    async fn pending_block_full(&self) -> Result<Option<AnyRpcBlock>> {
        let transactions = self.pool.ready_transactions().collect::<Vec<_>>();
        let BlockInfo { block, transactions, receipts: _ } =
            self.backend.pending_block(transactions).await?;

        let mut partial_block = self.backend.convert_block(block.clone());

        let mut block_transactions = Vec::with_capacity(block.body.transactions.len());
        let base_fee = self.backend.base_fee();
        let block_hash = partial_block.header.hash;

        for info in &transactions {
            let Some(tx) = block.body.transactions.get(info.transaction_index as usize).cloned()
            else {
                return Ok(None);
            };

            let tx = transaction_build_with_block_hash(
                Some(info.transaction_hash),
                tx,
                Some((&block, block_hash)),
                Some(info),
                Some(base_fee),
            );
            block_transactions.push(tx);
        }

        partial_block.transactions = BlockTransactions::from(block_transactions);

        Ok(Some(partial_block))
    }

    /// Prepares transaction request by filling missing fields using Anvil's API, then attempts
    /// to build a [`FoundryTypedTx`].
    async fn build_tx_request(
        &self,
        request: FoundryTransactionRequest,
        nonce: u64,
    ) -> Result<FoundryTypedTx> {
        // Estimate a missing gas limit on the next block after the ready transactions with lower
        // nonces in the same nonce lane, the only ones guaranteed to execute before it.
        let mut prefix = Vec::new();
        if request.gas_limit().is_none()
            && let Some(from) = request.from().or(self.accounts()?.first().copied())
        {
            let nonce_key = match &request {
                FoundryTransactionRequest::Tempo(tx) => tx.nonce_key.unwrap_or_default(),
                _ => U256::ZERO,
            };
            // Expiring-nonce transactions do not depend on other transactions.
            if nonce_key != U256::MAX {
                let lane_marker = |nonce| {
                    if nonce_key.is_zero() {
                        to_marker(nonce, from)
                    } else {
                        tempo_nonce_marker(from, nonce_key, nonce)
                    }
                };
                prefix = self.pool.ready_transactions_by_sender(from);
                prefix.retain(|tx| {
                    let tx_nonce = tx.pending_transaction.nonce();
                    tx_nonce < nonce && tx.provides == [lane_marker(tx_nonce)]
                });
                prefix.sort_unstable_by_key(|tx| tx.pending_transaction.nonce());
            }
        }
        self.build_tx_request_with_fee_defaults(request, nonce, None, async |request| {
            self.do_estimate_gas_typed(request, BlockRequest::Pending(prefix)).await
        })
        .await
    }

    async fn build_tx_request_with_fee_defaults(
        &self,
        mut request: FoundryTransactionRequest,
        nonce: u64,
        fee_defaults: Option<TransactionFeeDefaults>,
        estimate_gas: impl AsyncFnOnce(FoundryTransactionRequest) -> Result<u128>,
    ) -> Result<FoundryTypedTx> {
        let from = request.from().or(self.accounts()?.first().copied());
        if let Some(from) = from {
            request.set_from(from);
        }

        // Fill common fields for all tx types
        request.chain_id().is_none().then(|| request.set_chain_id(self.chain_id()));
        request.nonce().is_none().then(|| request.set_nonce(nonce));
        let is_tempo_batch =
            matches!(&request, FoundryTransactionRequest::Tempo(tx) if !tx.calls.is_empty());
        if request.kind().is_none() && !is_tempo_batch {
            request.set_kind(TxKind::default());
        }
        let gas_price = || fee_defaults.map_or_else(|| self.gas_price(), |fees| fees.gas_price);
        // Pre-London chains have no EIP-1559 fees, so a request without fees is a legacy one.
        if !self.backend.is_eip1559()
            && request.preferred_type().is_eip1559()
            && request.max_fee_per_gas().is_none()
            && request.max_priority_fee_per_gas().is_none()
        {
            request.set_gas_price(gas_price());
        }
        if request.gas_limit().is_none() {
            let fallback_gas_limit = {
                let evm_env = self.backend.evm_env().read();
                self.backend.fallback_tx_gas_limit(&evm_env)
            };
            let estimated_gas =
                estimate_gas(request.clone()).await.map(|v| v as u64).unwrap_or_else(|_| {
                    if is_simple_transfer_request(request.as_ref()) {
                        MIN_TRANSACTION_GAS as u64
                    } else {
                        fallback_gas_limit
                    }
                });
            request.set_gas_limit(estimated_gas);
        }

        // Fill missing tx type specific fields
        if let Err((tx_type, _)) = request.missing_keys() {
            if tx_type.is_legacy() || tx_type.is_eip2930() {
                request.gas_price().is_none().then(|| request.set_gas_price(gas_price()));
            }
            if tx_type.is_eip2930() {
                request
                    .access_list()
                    .is_none()
                    .then(|| request.set_access_list(Default::default()));
            }
            if tx_type.is_eip1559()
                || tx_type.is_eip4844()
                || tx_type.is_eip7702()
                || tx_type.is_tempo()
                || tx_type.is_celo()
            {
                if request.max_fee_per_gas().is_none() {
                    // A tip without a fee cap still covers the next base fee plus that tip.
                    let tip = request.max_priority_fee_per_gas().unwrap_or_default();
                    let base_fee =
                        fee_defaults.map_or_else(|| self.backend.base_fee(), |fees| fees.base_fee);
                    let min_fee = u128::from(base_fee).saturating_add(tip);
                    request.set_max_fee_per_gas(gas_price().max(min_fee));
                }
                request.max_priority_fee_per_gas().is_none().then(|| {
                    let tip = if self.backend.is_min_priority_fee_enforced() {
                        MIN_SUGGESTED_PRIORITY_FEE
                    } else {
                        0
                    };
                    request.set_max_priority_fee_per_gas(tip)
                });
            }
            if tx_type.is_eip4844() {
                request.as_ref().max_fee_per_blob_gas().is_none().then(|| {
                    let blob_gas_price = fee_defaults.map_or_else(
                        || self.backend.fees().get_next_block_blob_base_fee_per_gas(),
                        |fees| fees.blob_gas_price,
                    );
                    request.as_mut().set_max_fee_per_blob_gas(blob_gas_price)
                });
            }
        }

        match request
            .build_unsigned()
            .map_err(|e| BlockchainError::InvalidTransactionRequest(e.to_string()))?
        {
            FoundryTypedTx::Eip4844(TxEip4844Variant::TxEip4844(_))
                if !self.backend.skip_blob_validation(from) =>
            {
                // If blob validation is not skipped, reject TxEip4844 variant without sidecar.
                Err(BlockchainError::FailedToDecodeTransaction)
            }
            res => Ok(res),
        }
    }

    /// Returns the nonce of the `address` depending on the `block_number`
    async fn get_transaction_count(
        &self,
        address: Address,
        block_number: Option<BlockId>,
    ) -> Result<u64> {
        let block_request = if block_number == Some(BlockId::pending()) {
            // Only the account's own transactions move its pending nonce.
            BlockRequest::Pending(self.pool.ready_transactions_by_sender(address))
        } else {
            self.block_request(block_number).await?
        };

        if let Some((fork, number)) = self.pre_fork_block(&block_request) {
            return Ok(fork.get_nonce(address, number).await?);
        }

        self.backend.get_nonce(address, block_request).await
    }

    /// Returns the nonce for this request
    ///
    /// If the nonce field of the `request` is `None`, this accounts for pending transactions from
    /// the sender.
    async fn request_nonce(&self, request: &TransactionRequest, from: Address) -> Result<u64> {
        if let Some(nonce) = request.nonce {
            Ok(nonce)
        } else {
            self.get_transaction_count(from, Some(BlockId::pending())).await
        }
    }

    /// Adds the given transaction to the pool
    async fn add_pending_transaction(
        &self,
        pending_transaction: PendingTransaction<FoundryTxEnvelope>,
    ) -> Result<TxHash> {
        self.add_pending_transaction_with_validity(pending_transaction, Vec::new(), None).await
    }

    /// Adds the given transaction to the pool, to be included where `validity` and `conditional`
    /// hold.
    async fn add_pending_transaction_with_validity(
        &self,
        pending_transaction: PendingTransaction<FoundryTxEnvelope>,
        validity: Vec<ValidityPredicate>,
        conditional: Option<TransactionConditional>,
    ) -> Result<TxHash> {
        let _mining = self.backend.lock_mining().await;
        self.backend.validate_pool_transaction(&pending_transaction).await?;
        if let Some(conditional) = &conditional {
            self.check_transaction_conditional(conditional).await?;
        }

        let from = *pending_transaction.sender();
        // Like Base, keep delegation out of validity transactions: reject one that delegates an
        // account or comes from a delegated sender.
        #[cfg(feature = "base")]
        if !validity.is_empty() {
            let transaction = pending_transaction.transaction.as_ref();
            let delegates = transaction.authorization_list().is_some()
                || matches!(
                    transaction,
                    FoundryTxEnvelope::Eip8130(tx) if !tx.tx().account_changes.is_empty()
                );
            if delegates
                || self
                    .backend
                    .get_code(from, None)
                    .await?
                    .starts_with(&EIP7702_DELEGATION_DESIGNATOR)
            {
                return Err(RpcError {
                    code: ErrorCode::ServerError(-32000),
                    message: "validity predicates are not allowed on EIP-7702 transactions or \
                              delegated senders"
                        .into(),
                    data: None,
                }
                .into());
            }
        }
        #[cfg(feature = "base")]
        let base_markers = self.eip8130_nonce_markers(&pending_transaction).await?;
        #[cfg(not(feature = "base"))]
        let base_markers = None;

        let markers = if base_markers.is_some() {
            base_markers
        } else {
            self.tempo_nonce_markers(&pending_transaction).await?
        };
        let (requires, provides) = if let Some(markers) = markers {
            markers
        } else {
            let nonce = pending_transaction.transaction.nonce();
            let on_chain_nonce = self.backend.current_nonce(from).await?;
            (required_marker(nonce, on_chain_nonce, from), vec![to_marker(nonce, from)])
        };

        debug_assert!(requires != provides);
        let priority = self.transaction_priority(&pending_transaction.transaction);
        let pool_transaction = PoolTransaction {
            requires,
            provides,
            pending_transaction,
            priority,
            is_replay: false,
            validity,
            conditional,
        };
        let tx = self.pool.add_transaction(pool_transaction)?;
        trace!(target: "node", "Added transaction: [{:?}] sender={:?}", tx.hash(), from);
        Ok(*tx.hash())
    }

    /// Checks a transaction condition against the latest block and state, failing with ERC-7796's
    /// `-32003` error when it doesn't hold.
    async fn check_transaction_conditional(
        &self,
        conditional: &TransactionConditional,
    ) -> Result<()> {
        if conditional.known_accounts.values().any(AccountStorage::is_root) {
            return Err(RpcError::invalid_params(
                "storage root conditions in knownAccounts are not supported",
            )
            .into());
        }
        let rejected = |message: String| -> BlockchainError {
            RpcError { code: ErrorCode::ServerError(-32003), message: message.into(), data: None }
                .into()
        };
        // A fork stores no block until it mines one, so its head is then the fork block.
        let timestamp = self
            .backend
            .get_block_by_hash(self.backend.best_hash())
            .map(|block| block.header.timestamp())
            .or_else(|| self.backend.get_fork().map(|fork| fork.timestamp()))
            .ok_or(BlockchainError::BlockNotFound)?;
        let latest = BlockConditionalAttributes::new(self.backend.best_number(), timestamp);
        if !conditional.matches_block_attributes(&latest) {
            return Err(rejected(
                "transaction conditional failed: block number or timestamp out of range".into(),
            ));
        }
        for (&address, storage) in &conditional.known_accounts {
            let AccountStorage::Slots(slots) = storage else { continue };
            for (&slot, &value) in slots {
                if self.backend.storage_at(address, slot, None).await? != value {
                    return Err(rejected(format!(
                        "transaction conditional failed: storage slot {slot} of {address} does not match"
                    )));
                }
            }
        }
        Ok(())
    }

    /// Returns Tempo lane/replay markers when the transaction does not use the protocol nonce.
    async fn tempo_nonce_markers(
        &self,
        pending: &PendingTransaction<FoundryTxEnvelope>,
    ) -> Result<Option<(Vec<TxMarker>, Vec<TxMarker>)>> {
        let FoundryTxEnvelope::Tempo(signed) = pending.transaction.as_ref() else {
            return Ok(None);
        };
        let tx = signed.tx();
        if tx.nonce_key.is_zero() {
            return Ok(None);
        }
        if tx.nonce_key == U256::MAX {
            return Ok(Some((Vec::new(), vec![pending.hash().to_vec()])));
        }

        let state_nonce = self.backend.tempo_nonce(*pending.sender(), tx.nonce_key, None).await?;
        if tx.nonce < state_nonce {
            return Err(InvalidTransactionError::NonceTooLow.into());
        }

        let requires = if tx.nonce == state_nonce {
            Vec::new()
        } else {
            vec![tempo_nonce_marker(*pending.sender(), tx.nonce_key, tx.nonce - 1)]
        };
        let provides = vec![tempo_nonce_marker(*pending.sender(), tx.nonce_key, tx.nonce)];
        Ok(Some((requires, provides)))
    }

    /// Returns Base EIP-8130 channel/replay markers when the transaction does not use the
    /// protocol nonce lane.
    #[cfg(feature = "base")]
    async fn eip8130_nonce_markers(
        &self,
        pending: &PendingTransaction<FoundryTxEnvelope>,
    ) -> Result<Option<(Vec<TxMarker>, Vec<TxMarker>)>> {
        if let FoundryTxEnvelope::Eip8130(signed) = pending.transaction.as_ref() {
            let tx = signed.tx();
            let now = self.backend.eip8130_pool_timestamp_ms();
            signed
                .validate_admission_static(self.backend.chain_id().to())
                .map_err(|error| BlockchainError::Eip8130TransactionRejected(error.to_string()))?;
            signed
                .validate_timestamp(now)
                .map_err(|error| BlockchainError::Eip8130TransactionRejected(error.to_string()))?;
            if tx.nonce_key.is_zero() {
                let state_nonce = self.backend.current_nonce(*pending.sender()).await?;
                if tx.nonce_sequence < state_nonce {
                    return Err(InvalidTransactionError::NonceTooLow.into());
                }
                let provides = vec![to_marker(tx.nonce_sequence, *pending.sender())];
                self.ensure_eip8130_replacement_price(pending, &provides)?;
                self.ensure_eip8130_payer_reservation(pending, &provides).await?;
                return Ok(None);
            }
            if tx.nonce_key == TxBaseConstants::NONCE_KEY_MAX {
                let replay_id = tx.replay_id(*pending.sender());
                let slot = NonceManagerStorage::expiring_nonce_seen_slot(replay_id);
                let word =
                    self.backend.storage_at(NonceManagerStorage::ADDRESS, slot, None).await?;
                let recorded_expiry = (Into::<U256>::into(word) & U256::from(u64::MAX)).to::<u64>();
                if recorded_expiry > now {
                    return Err(BlockchainError::Eip8130TransactionRejected(
                        "expiring nonce replay has already been recorded".to_string(),
                    ));
                }
                let provides = vec![eip8130_replay_marker(replay_id)];
                self.ensure_eip8130_replacement_price(pending, &provides)?;
                self.ensure_eip8130_payer_reservation(pending, &provides).await?;
                return Ok(Some((Vec::new(), provides)));
            }

            let slot = NonceManagerStorage::nonce_slot(*pending.sender(), tx.nonce_key)
                .ok_or_else(|| {
                    BlockchainError::InvalidTransactionRequest(
                        "nonce_key 0 is the protocol nonce".to_string(),
                    )
                })?;
            let word = self.backend.storage_at(NonceManagerStorage::ADDRESS, slot, None).await?;
            let state_nonce = TxBaseNonce::decode_channel_nonce(word.into()).to::<u64>();
            if tx.nonce_sequence < state_nonce {
                return Err(InvalidTransactionError::NonceTooLow.into());
            }

            let requires = if tx.nonce_sequence == state_nonce {
                Vec::new()
            } else {
                vec![eip8130_channel_marker(*pending.sender(), tx.nonce_key, tx.nonce_sequence - 1)]
            };
            let provides =
                vec![eip8130_channel_marker(*pending.sender(), tx.nonce_key, tx.nonce_sequence)];
            self.ensure_eip8130_replacement_price(pending, &provides)?;
            self.ensure_eip8130_payer_reservation(pending, &provides).await?;
            return Ok(Some((requires, provides)));
        }

        Ok(None)
    }

    /// Enforces Base's default ten-percent EIP-8130 replacement price bump.
    #[cfg(feature = "base")]
    fn ensure_eip8130_replacement_price(
        &self,
        pending: &PendingTransaction<FoundryTxEnvelope>,
        provides: &[TxMarker],
    ) -> Result<()> {
        let Some(existing) = self.pool.transaction_with_markers(*pending.sender(), provides) else {
            return Ok(());
        };
        let FoundryTxEnvelope::Eip8130(incoming) = pending.transaction.as_ref() else {
            return Ok(());
        };
        let FoundryTxEnvelope::Eip8130(current) = existing.pending_transaction.transaction.as_ref()
        else {
            return Ok(());
        };

        const PRICE_BUMP_PERCENT: u128 = 10;
        let bumped =
            |price: u128| price.saturating_mul(100 + PRICE_BUMP_PERCENT).saturating_add(99) / 100;
        if incoming.tx().max_fee_per_gas < bumped(current.tx().max_fee_per_gas)
            || incoming.tx().max_priority_fee_per_gas
                < bumped(current.tx().max_priority_fee_per_gas)
        {
            return Err(
                crate::eth::error::PoolError::ReplacementUnderpriced(*pending.hash()).into()
            );
        }
        Ok(())
    }

    /// Reserves each payer's maximum EIP-8130 fee across pending transactions.
    #[cfg(feature = "base")]
    async fn ensure_eip8130_payer_reservation(
        &self,
        pending: &PendingTransaction<FoundryTxEnvelope>,
        replacing_markers: &[TxMarker],
    ) -> Result<()> {
        let FoundryTxEnvelope::Eip8130(incoming) = pending.transaction.as_ref() else {
            return Ok(());
        };
        let payer = incoming.tx().payer.unwrap_or(*pending.sender());
        // Payer authentication is metered on top of the gas limit, so each reservation includes
        // its worst-case cost.
        let max_fee_charge = |signed: &TxBaseSigned| {
            Ok::<_, BlockchainError>(eip8130_max_fee_charge(
                signed.tx().gas_limit,
                IntrinsicGas::payer_auth_cost_of(signed),
                signed.tx().max_fee_per_gas,
            ))
        };
        let incoming_cost = max_fee_charge(incoming)?;
        // An expired transaction can wait in the pool while its fee cap is too low, but it can
        // never be included, so it reserves nothing.
        let now = self.backend.eip8130_pool_timestamp_ms();
        let mut reserved = U256::ZERO;
        for pooled in self.pool.all_transactions() {
            if pooled.provides == replacing_markers {
                continue;
            }
            let FoundryTxEnvelope::Eip8130(signed) =
                pooled.pending_transaction.transaction.as_ref()
            else {
                continue;
            };
            if signed.tx().payer.unwrap_or(*pooled.pending_transaction.sender()) != payer
                || signed.tx().is_expired_at(now)
            {
                continue;
            }
            reserved = reserved.saturating_add(max_fee_charge(signed)?);
        }
        let balance = self.backend.get_account(payer).await?.balance;
        let required = reserved.saturating_add(incoming_cost);
        if balance < required {
            return Err(BlockchainError::Eip8130TransactionRejected(format!(
                "gas payer balance {balance} is below pending reservation {required}"
            )));
        }
        Ok(())
    }

    /// additional validation against hardfork
    fn ensure_typed_transaction_supported(&self, tx: &FoundryTxEnvelope) -> Result<()> {
        match &tx {
            FoundryTxEnvelope::Eip2930(_) => self.backend.ensure_eip2930_active(),
            FoundryTxEnvelope::Eip1559(_) => self.backend.ensure_eip1559_active(),
            FoundryTxEnvelope::Eip4844(_) => self.backend.ensure_eip4844_active(),
            FoundryTxEnvelope::Eip7702(_) => self.backend.ensure_eip7702_active(),
            #[cfg(any(feature = "base", feature = "optimism"))]
            FoundryTxEnvelope::Deposit(_) => self.backend.ensure_deposits_active(),
            #[cfg(feature = "optimism")]
            FoundryTxEnvelope::PostExec(_) => Err(BlockchainError::InvalidTransactionRequest(
                "not implemented for post-exec tx".to_string(),
            )),
            #[cfg(feature = "base")]
            FoundryTxEnvelope::Eip8130(_) => self.backend.ensure_base_eip8130_submission_active(),
            FoundryTxEnvelope::Celo(_) => self.backend.ensure_cip64_active(),
            FoundryTxEnvelope::Legacy(_) => Ok(()),
            FoundryTxEnvelope::Tempo(_) => self.backend.ensure_tempo_active(),
        }
    }

    /// Sets the fee token for a user address.
    ///
    /// Handler for RPC call: `anvil_setFeeToken`
    ///
    /// Only supported when running in Tempo mode (`--tempo`).
    pub async fn anvil_set_fee_token(&self, user: Address, token: Address) -> Result<()> {
        rpc_info!("anvil_setFeeToken");
        self.ensure_tempo_mode()?;
        self.backend.set_fee_token(user, token).await?;
        Ok(())
    }

    /// Sets the fee token for a validator address.
    ///
    /// Handler for RPC call: `anvil_setValidatorFeeToken`
    ///
    /// Only supported when running in Tempo mode (`--tempo`).
    pub async fn anvil_set_validator_fee_token(
        &self,
        validator: Address,
        token: Address,
    ) -> Result<()> {
        rpc_info!("anvil_setValidatorFeeToken");
        self.ensure_tempo_mode()?;
        self.backend.set_validator_fee_token(validator, token).await?;
        Ok(())
    }

    /// Mints FeeAMM liquidity for a token pair.
    ///
    /// Handler for RPC call: `anvil_setFeeAmmLiquidity`
    ///
    /// Only supported when running in Tempo mode (`--tempo`).
    pub async fn anvil_set_fee_amm_liquidity(
        &self,
        user_token: Address,
        validator_token: Address,
        amount: U256,
    ) -> Result<()> {
        rpc_info!("anvil_setFeeAmmLiquidity");
        self.ensure_tempo_mode()?;
        self.backend.set_fee_amm_liquidity(user_token, validator_token, amount).await?;
        Ok(())
    }

    /// Ensures anvil runs in Tempo mode (`--tempo`), the RPC method is unavailable otherwise.
    fn ensure_tempo_mode(&self) -> Result<()> {
        if self.backend.is_tempo() { Ok(()) } else { Err(BlockchainError::RpcUnimplemented) }
    }

    fn parse_transaction_request(
        &self,
        request: WithOtherFields<TransactionRequest>,
    ) -> Result<FoundryTransactionRequest> {
        self.backend.parse_transaction_request(request)
    }

    /// Parses a request a transaction is built from, building its blob sidecar first.
    fn parse_send_request(
        &self,
        mut request: WithOtherFields<TransactionRequest>,
    ) -> Result<FoundryTransactionRequest> {
        self.fill_blob_sidecar(&mut request)?;
        self.parse_transaction_request(request)
    }

    /// Builds the sidecar of a request that carries only blobs, as geth does, since they don't
    /// form one and would otherwise be dropped. Requests with blob hashes are left unchanged.
    fn fill_blob_sidecar(&self, request: &mut WithOtherFields<TransactionRequest>) -> Result<()> {
        if request.sidecar.is_some() || request.blob_versioned_hashes.is_some() {
            return Ok(());
        }
        // Empty blobs carry nothing, so like a missing field they keep the request's type.
        let Some(blobs) = request
            .other
            .get("blobs")
            .filter(|blobs| blobs.as_array().is_some_and(|blobs| !blobs.is_empty()))
        else {
            return Ok(());
        };
        // alloy parses blobs with complete commitments and proofs into the sidecar, so these are
        // partial.
        if ["commitments", "proofs", "cellProofs"]
            .iter()
            .any(|key| request.other.get(*key).is_some_and(|value| !value.is_null()))
        {
            return Err(RpcError::invalid_params("blobs require commitments and proofs").into());
        }
        // Blob transactions are priced with dynamic fees, so a legacy price would be ignored.
        if request.gas_price.is_some() {
            return Err(RpcError::invalid_params("blob transactions don't take gasPrice").into());
        }
        let blobs =
            deserialize_blobs(blobs).map_err(|err| RpcError::invalid_params(err.to_string()))?;
        let settings = EnvKzgSettings::Default.get();
        let sidecar = if self.backend.spec_id() >= SpecId::OSAKA {
            BlobTransactionSidecarEip7594::try_from_blobs_with_settings(blobs, settings)
                .map(Into::into)
        } else {
            BlobTransactionSidecar::try_from_blobs_with_settings(blobs, settings).map(Into::into)
        }
        .map_err(|err| RpcError::invalid_params(err.to_string()))?;
        request.sidecar = Some(sidecar);
        Ok(())
    }

    async fn request_nonce_for_transaction(
        &self,
        request: &FoundryTransactionRequest,
        from: Address,
    ) -> Result<u64> {
        if let FoundryTransactionRequest::Tempo(request) = request
            && let Some(nonce_key) = request.nonce_key.filter(|key| !key.is_zero())
        {
            if let Some(nonce) = request.nonce() {
                return Ok(nonce);
            }
            // Continue after the ready transactions on this nonce lane, as Tempo does. Read the
            // pool before the state: mining commits the state before it prunes the pool, so the
            // latest transaction is always seen in one of them.
            let pool_nonce = self
                .pool
                .ready_transactions_by_sender(from)
                .into_iter()
                .filter_map(|tx| {
                    let nonce = tx.pending_transaction.nonce();
                    (tx.provides == [tempo_nonce_marker(from, nonce_key, nonce)]).then_some(nonce)
                })
                .max();
            let nonce = self.backend.tempo_nonce(from, nonce_key, None).await?;
            return match pool_nonce {
                Some(pool_nonce) if pool_nonce >= nonce => pool_nonce
                    .checked_add(1)
                    .ok_or_else(|| InvalidTransactionError::NonceMaxValue.into()),
                _ => Ok(nonce),
            };
        }
        self.request_nonce(request.as_ref(), from).await
    }

    /// Returns a local Tempo finalization or history at or before the pinned fork root.
    ///
    /// Handler for `consensus_getFinalization`; unavailable on non-Tempo networks.
    /// Local signing leaves genesis and fork anchors unsigned. Historical fork queries use the
    /// upstream committee; `latest` never advances past the pinned root without local mining.
    /// Local `latest` uses the retained complete body; height queries require a matching stored
    /// body. Returns JSON-RPC error code 503 if the requested certificate or a complete block
    /// matching its commitments is unavailable.
    pub async fn consensus_get_finalization(
        &self,
        query: TempoConsensusQuery,
    ) -> Result<TempoCertifiedBlock> {
        rpc_info!("consensus_getFinalization");
        let height = match query {
            TempoConsensusQuery::Latest => None,
            TempoConsensusQuery::Height(height) => Some(height),
        };
        self.backend.tempo_finalization(height).await
    }

    /// Returns the latest local or pinned upstream finalization, with `notarized: null` as on
    /// Tempo.
    ///
    /// Handler for `consensus_getLatest`; unavailable on non-Tempo networks.
    /// Returns `finalized: null` for unsigned standalone history. A fork queries its pinned root
    /// until local mining produces a certificate, preserving upstream errors.
    /// Returns JSON-RPC error code 503 if a certificate exists but its complete block is
    /// unavailable or no longer matches its commitments, including after rollback to a pruned
    /// body.
    pub async fn consensus_get_latest(&self) -> Result<TempoConsensusState> {
        rpc_info!("consensus_getLatest");
        let finalized = self.backend.tempo_latest_finalization().await?;
        Ok(TempoConsensusState { finalized, notarized: None })
    }

    /// Returns the public local development committee on Tempo networks.
    ///
    /// Handler for `anvil_tempoConsensusIdentity`.
    pub async fn anvil_tempo_consensus_identity(&self) -> Result<TempoConsensusIdentity> {
        rpc_info!("anvil_tempoConsensusIdentity");
        self.backend.tempo_consensus_identity().await
    }

    /// Schedules a new identity two epochs after the next block's epoch.
    ///
    /// The first boundary announces a full DKG; the following boundary publishes the new key.
    /// The returned `fromEpoch` is the first epoch that uses it.
    ///
    /// Handler for `anvil_tempoRotateConsensusIdentity`; unavailable on non-Tempo networks.
    pub async fn anvil_tempo_rotate_consensus_identity(&self) -> Result<TempoConsensusIdentity> {
        rpc_info!("anvil_tempoRotateConsensusIdentity");
        self.backend.tempo_rotate_consensus_identity().await
    }

    /// Creates a native TIP-20 token with optional initial mints at a chosen address.
    ///
    /// Handler for `anvil_tempoCreateToken`; unavailable on non-Tempo networks.
    pub async fn anvil_tempo_create_token(
        &self,
        request: TempoCreateTokenRequest,
    ) -> Result<Address> {
        rpc_info!("anvil_tempoCreateToken");
        self.ensure_tempo_mode()?;
        let _mining = self.backend.lock_mining().await;
        self.backend.create_tempo_token(request).await
    }

    /// Returns the Tempo fork schedule and the active fork, like a Tempo node.
    ///
    /// Every fork up to the node's hardfork is active, as on Tempo a fork is active exactly when
    /// its activation time is at or before the head. A fork of Tempo mainnet or Moderato reports
    /// that chain's activation times, capped at the head for a fork the node runs early, and its
    /// forks scheduled after the head that the node does not run; on other chains, the active forks
    /// activate at time 0 as in Tempo's localnet genesis. Fork IDs are not reported.
    ///
    /// Handler for `tempo_forkSchedule`; unavailable on non-Tempo networks.
    pub fn tempo_fork_schedule(&self) -> Result<ForkSchedule> {
        rpc_info!("tempo_forkSchedule");
        self.ensure_tempo_mode()?;
        let active = self.backend.tempo_hardfork();
        let chain_id = self.backend.protocol_chain_id();
        // A fork stores no block until it mines one, so its head is then the fork block.
        let head = self
            .backend
            .get_block_by_hash(self.backend.best_hash())
            .map(|block| block.header.timestamp())
            .or_else(|| self.backend.get_fork().map(|fork| fork.timestamp()))
            .ok_or(BlockchainError::BlockNotFound)?;
        let schedule = TempoHardfork::VARIANTS
            .iter()
            .filter(|&&fork| fork != TempoHardfork::Genesis)
            .filter_map(|&fork| {
                let scheduled = if chain_id == NamedChain::Tempo as u64 {
                    fork.mainnet_activation_timestamp()
                } else if chain_id == NamedChain::TempoModerato as u64 {
                    fork.moderato_activation_timestamp()
                } else {
                    Some(0)
                };
                let is_active = fork <= active;
                let activation_time = if is_active {
                    scheduled.map_or(head, |time| time.min(head))
                } else {
                    scheduled.filter(|&time| time > head)?
                };
                Some(ForkInfo {
                    name: fork.to_string(),
                    activation_time,
                    active: is_active,
                    fork_id: None,
                })
            })
            .collect();
        Ok(ForkSchedule { schedule, active: active.to_string() })
    }

    /// Mints Tempo's testnet faucet tokens to `address`, like `tempo_fundAddress` on Moderato:
    /// one million each of PathUSD, AlphaUSD, BetaUSD, ThetaUSD and OUSD, where deployed.
    ///
    /// The balances change without a transaction, so no transaction hashes are returned.
    ///
    /// Handler for `tempo_fundAddress`; unavailable on non-Tempo networks.
    pub async fn tempo_fund_address(&self, address: Address) -> Result<Vec<B256>> {
        rpc_info!("tempo_fundAddress");
        self.ensure_tempo_mode()?;
        self.backend.fund_tempo_faucet_account(address).await?;
        Ok(Vec::new())
    }

    /// Simulates like `eth_simulateV1` and adds the metadata of each TIP-20 token that is called,
    /// used as a fee token, or emits a `Transfer` log, like a Tempo node.
    ///
    /// Metadata comes from the simulation's base block, so tokens deployed only by the simulation
    /// or after that block are left out. A base block that predates the fork is simulated by the
    /// fork's upstream.
    ///
    /// Handler for `tempo_simulateV1`; unavailable on non-Tempo networks.
    pub async fn tempo_simulate_v1(
        &self,
        request: SimulatePayload<WithOtherFields<TransactionRequest>>,
        block: Option<BlockId>,
    ) -> Result<TempoSimulateV1Response> {
        rpc_info!("tempo_simulateV1");
        self.ensure_tempo_mode()?;
        match self.simulation_base(request, block).await? {
            SimulationBase::Fork { fork, request, block } => {
                Ok(fork.tempo_simulate_v1(&request, block).await?)
            }
            SimulationBase::Local { request, block_request } => {
                let block_interval = self.simulation_block_interval();
                self.on_blocking_task(|this| async move {
                    this.backend.tempo_simulate_raw(request, block_request, block_interval).await
                })
                .await
            }
        }
    }
}

fn is_simple_transfer_request(request: &TransactionRequest) -> bool {
    request.to.as_ref().and_then(TxKind::to).is_some()
        && request.input.input().is_none_or(|data| data.is_empty())
        && request.authorization_list.is_none()
        && request.access_list.is_none()
        && request.blob_versioned_hashes.is_none()
}

fn required_marker(provided_nonce: u64, on_chain_nonce: u64, from: Address) -> Vec<TxMarker> {
    if provided_nonce == on_chain_nonce {
        return Vec::new();
    }
    let prev_nonce = provided_nonce.saturating_sub(1);
    if on_chain_nonce <= prev_nonce { vec![to_marker(prev_nonce, from)] } else { Vec::new() }
}

fn tempo_nonce_marker(sender: Address, nonce_key: U256, nonce: u64) -> TxMarker {
    nonce_lane_marker(b"tempo-nonce", sender, nonce_key, nonce)
}

#[cfg(feature = "base")]
fn eip8130_channel_marker(sender: Address, nonce_key: U256, nonce_sequence: u64) -> TxMarker {
    nonce_lane_marker(b"base-eip8130-channel", sender, nonce_key, nonce_sequence)
}

fn nonce_lane_marker(prefix: &[u8], sender: Address, nonce_key: U256, nonce: u64) -> TxMarker {
    let mut marker = prefix.to_vec();
    marker.extend_from_slice(sender.as_slice());
    marker.extend_from_slice(&nonce_key.to_be_bytes::<32>());
    marker.extend_from_slice(&nonce.to_be_bytes());
    marker
}

#[cfg(feature = "base")]
fn eip8130_replay_marker(replay_id: B256) -> TxMarker {
    let mut marker = b"base-eip8130-replay".to_vec();
    marker.extend_from_slice(replay_id.as_slice());
    marker
}

/// Rewrites the Tempo fee payer service encoding of a raw transaction into the standard envelope
/// encoding.
///
/// Fee payer service clients submit sponsorship requests with a `0x00` placeholder in the fee
/// payer signature field (and the fee token left empty for the sponsor to fill), which the
/// standard envelope decoder rejects. Clients built on ox, such as viem's relay transport, instead
/// send the fee payer format: the `0x78` type byte with the sender address (or the `0x00`
/// placeholder) in that field. Either is rewritten to the standard `0x76` encoding with
/// [`FEE_PAYER_SIGNATURE_MARKER`], preserving the sponsored signing state the sender committed
/// to. Returns the normalized raw transaction when the input is in one of these encodings and
/// `None` for any other encoding.
fn normalize_fee_payer_service_encoding(raw: &[u8]) -> Option<Vec<u8>> {
    let (&tx_type, mut encoded_fields) = raw.split_first()?;
    if tx_type != TEMPO_TX_TYPE_ID && tx_type != FEE_PAYER_SIGNATURE_MAGIC_BYTE {
        return None;
    }
    let PayloadView::List(fields) = Header::decode_raw(&mut encoded_fields).ok()? else {
        return None;
    };
    if !encoded_fields.is_empty() {
        return None;
    }
    // The fee payer signature is the twelfth field of a Tempo AA transaction. The fee payer format
    // may carry the sender address there, encoded as a 20-byte string.
    let is_sponsorship_request = |field: &[u8]| {
        field == [0x00]
            || (tx_type == FEE_PAYER_SIGNATURE_MAGIC_BYTE
                && field.len() == 21
                && field[0] == EMPTY_STRING_CODE + 20)
    };
    if fields.get(11).is_none_or(|field| !is_sponsorship_request(field)) {
        return None;
    }

    // The standard encoding of the marker signature, mirroring the fee payer signature closure of
    // `TempoTransaction::rlp_encode_fields_default`.
    let marker = FEE_PAYER_SIGNATURE_MARKER;
    let mut marker_field = Vec::new();
    Header { list: true, payload_length: marker.rlp_rs_len() + marker.v().length() }
        .encode(&mut marker_field);
    marker.write_rlp_vrs(&mut marker_field, marker.v());

    let mut payload = Vec::new();
    for (index, field) in fields.into_iter().enumerate() {
        if index == 11 {
            payload.extend_from_slice(&marker_field);
        } else {
            payload.extend_from_slice(field);
        }
    }
    let mut normalized = vec![TEMPO_TX_TYPE_ID];
    Header { list: true, payload_length: payload.len() }.encode(&mut normalized);
    normalized.extend_from_slice(&payload);
    Some(normalized)
}

/// Recovers the sender of a signed transaction, reporting a rejected Base EIP-8130 transaction
/// as such.
fn new_pending_transaction(
    transaction: FoundryTxEnvelope,
) -> Result<PendingTransaction<FoundryTxEnvelope>> {
    #[cfg(feature = "base")]
    let is_eip8130 = transaction.is_eip8130();
    PendingTransaction::new(transaction).map_err(|error| {
        #[cfg(feature = "base")]
        if is_eip8130 {
            return BlockchainError::Eip8130TransactionRejected(error.to_string());
        }
        BlockchainError::RecoveryError(error)
    })
}

/// Returns whether `request` is a Base EIP-8130 transaction request.
#[cfg(feature = "base")]
fn is_base_tx_request(request: &WithOtherFields<TransactionRequest>) -> bool {
    serde_json::to_value(request)
        .and_then(serde_json::from_value::<BaseTransactionRequest>)
        .is_ok_and(|request| request.as_base_tx().is_some())
}

/// EIP-2718 encodes a transaction held in its JSON-RPC form, reporting the types anvil cannot
/// encode as [`BlockchainError::UnsupportedTransactionEncoding`].
fn encode_rpc_transaction(transaction: &AnyRpcTransaction) -> Result<Bytes> {
    FoundryTxEnvelope::encode_rpc_2718(transaction)
        .map_err(|_| BlockchainError::UnsupportedTransactionEncoding(transaction.ty()))
}

/// Checks the hash of the first RLP item (the encoded header) in a raw block.
fn raw_block_matches_hash(raw: &[u8], expected: B256) -> bool {
    let mut encoded = raw;
    let Ok(PayloadView::List(fields)) = Header::decode_raw(&mut encoded) else {
        return false;
    };
    encoded.is_empty()
        && fields.first().is_some_and(|header| alloy_primitives::keccak256(header) == expected)
}

fn txpool_transaction_key(pending_transaction: &PendingTransaction<FoundryTxEnvelope>) -> String {
    match pending_transaction.transaction.as_ref() {
        #[cfg(feature = "base")]
        FoundryTxEnvelope::Eip8130(signed) if !signed.tx().nonce_key.is_zero() => {
            if signed.tx().nonce_key == TxBaseConstants::NONCE_KEY_MAX {
                return signed.tx().replay_id(*pending_transaction.sender()).to_string();
            }
            format!("{}:{}", signed.tx().nonce_key, signed.tx().nonce_sequence)
        }
        FoundryTxEnvelope::Tempo(tx) if !tx.tx().nonce_key.is_zero() => {
            let tx = tx.tx();
            format!("{}:{}", tx.nonce_key, tx.nonce)
        }
        _ => pending_transaction.nonce().to_string(),
    }
}

/// Rejects a blob fee cap without blob hashes, which no transaction can carry, as geth does for
/// `eth_call`, `eth_estimateGas` and `eth_createAccessList`.
///
/// Gas estimation takes the hashes of a request without them from its sidecar, so with
/// `sidecar_hashes` those hashes count.
fn ensure_blob_fee_has_hashes(request: &TransactionRequest, sidecar_hashes: bool) -> Result<()> {
    let has_hashes = match &request.blob_versioned_hashes {
        Some(hashes) => !hashes.is_empty(),
        None => {
            sidecar_hashes
                && request
                    .sidecar
                    .as_ref()
                    .is_some_and(|sidecar| sidecar.versioned_hashes().next().is_some())
        }
    };
    if request.max_fee_per_blob_gas.is_some() && !has_hashes {
        return Err(RpcError::invalid_params(
            "maxFeePerBlobGas specified without blobVersionedHashes",
        )
        .into());
    }
    Ok(())
}

/// Returns an error if the `exit` code is _not_ ok
fn ensure_return_ok(exit: InstrStop, out: Bytes) -> Result<Bytes> {
    if exit.is_success() {
        Ok(out)
    } else if exit.is_revert() {
        Err(InvalidTransactionError::Revert(Some(out)).into())
    } else {
        Err(BlockchainError::EvmError(exit))
    }
}

/// Maps an EVM exit code to the optional `error` string reported in
/// `eth_createAccessList` results.
fn execution_error(exit: InstrStop) -> Option<String> {
    if exit.is_success() {
        None
    } else if exit.is_revert() {
        Some("execution reverted".to_string())
    } else {
        Some(halt_reason(exit))
    }
}

/// Keeps result of a call to the EVM used for gas estimation.
enum GasEstimationCallResult {
    Success { gas_used: u128, gas_spent: u128 },
    OutOfGas,
    Revert(Option<Bytes>),
    EvmError(InstrStop),
}

/// Converts the result of a call to the EVM into a [`GasEstimationCallResult`].
impl TryFrom<Result<CallOutcome>> for GasEstimationCallResult {
    type Error = BlockchainError;

    fn try_from(res: Result<CallOutcome>) -> Result<Self> {
        match res {
            // A gas limit below the intrinsic gas or calldata floor, or above a gas limit cap, is
            // out of gas.
            Err(BlockchainError::InvalidTransaction(
                InvalidTransactionError::GasTooLow | InvalidTransactionError::GasTooHigh(_),
            )) => Ok(Self::OutOfGas),
            // Tempo intrinsic gas errors come through as Message variants
            Err(BlockchainError::Message(ref msg))
                if msg.contains("insufficient gas for intrinsic cost") =>
            {
                Ok(Self::OutOfGas)
            }
            Err(err) => Err(err),
            Ok(CallOutcome { exit, output, gas_used, gas_spent, .. }) => {
                if exit.is_success() {
                    Ok(Self::Success { gas_used, gas_spent })
                } else if exit.is_revert() {
                    Ok(Self::Revert(Some(output)))
                } else if exit.is_out_of_gas() {
                    Ok(Self::OutOfGas)
                } else {
                    Ok(Self::EvmError(exit))
                }
            }
        }
    }
}

/// Appends the upstream part of a fee-history range that crosses the fork boundary.
fn merge_pre_fork_fee_history(
    response: &mut FeeHistory,
    rewards: &mut Vec<Vec<u128>>,
    pre: FeeHistory,
    fork_block: u64,
) {
    // Upstream may return fewer blocks than requested when its available history starts later.
    response.oldest_block = pre.oldest_block;
    let count = fork_block.checked_sub(pre.oldest_block).map_or(0, |count| count.saturating_add(1))
        as usize;

    // Base-fee arrays include a trailing next-block entry. The caller computes that block locally.
    response.base_fee_per_gas.extend(pre.base_fee_per_gas.into_iter().take(count));
    response.gas_used_ratio.extend(pre.gas_used_ratio.into_iter().take(count));
    if let Some(reward) = pre.reward {
        rewards.extend(reward.into_iter().take(count));
    }

    // EIP-4844 fields may be omitted for pre-Cancun blocks. Pad to the actual returned count.
    response.base_fee_per_blob_gas.extend(pre.base_fee_per_blob_gas.into_iter().take(count));
    response.base_fee_per_blob_gas.resize(count, 0);
    response.blob_gas_used_ratio.extend(pre.blob_gas_used_ratio.into_iter().take(count));
    response.blob_gas_used_ratio.resize(count, 0.0);
}

/// The block a simulation builds on.
enum SimulationBase {
    /// A block that predates the fork, simulated by the fork's upstream.
    Fork {
        fork: ClientFork,
        request: SimulatePayload<WithOtherFields<TransactionRequest>>,
        block: BlockId,
    },
    /// A block with local state.
    Local {
        request: SimulatePayload<WithOtherFields<TransactionRequest>>,
        block_request: BlockRequest<FoundryTxEnvelope>,
    },
}

/// Splits the header out of a block, dropping the block-only `size` and `totalDifficulty`.
fn rpc_header(block: AnyRpcBlock) -> WithOtherFields<AnyRpcHeader> {
    let WithOtherFields { inner: block, other } = block.0;
    let mut header = block.header;
    header.size = None;
    header.total_difficulty = None;
    WithOtherFields { inner: header, other }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{NodeConfig, spawn};
    use alloy_primitives::{bytes, keccak256};
    use foundry_evm_core::constants::HARDHAT_CONSOLE_ADDRESS;
    use foundry_evm_hardforks::EthereumHardfork;

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn evm_mine_detailed_handles_concurrent_rollback() {
        tokio::time::timeout(Duration::from_secs(30), async {
            let (mut api, _handle) = spawn(NodeConfig::test().with_no_mining(true)).await;
            let hook = Arc::new(MineDetailedTestHook::default());
            api.mine_detailed_test_hook = Some(hook.clone());

            let mining_api = api.clone();
            let mining = tokio::spawn(async move {
                mining_api
                    .evm_mine_detailed(Some(MineOptions::Options {
                        timestamp: None,
                        blocks: Some(3),
                    }))
                    .await
            });

            hook.first_block_mined.notified().await;
            let rollback = api.anvil_rollback(Some(1));
            tokio::pin!(rollback);
            assert!(futures::poll!(rollback.as_mut()).is_pending());

            hook.resume.notify_one();
            tokio::select! {
                result = rollback.as_mut() => panic!("rollback completed during multi-block mining: {result:?}"),
                () = hook.before_block_reads.notified() => {}
            }
            assert!(futures::poll!(rollback.as_mut()).is_pending());

            hook.resume.notify_one();
            let blocks = mining.await.unwrap().unwrap();
            rollback.await.unwrap();

            assert_eq!(
                blocks.iter().map(|block| block.header.number).collect::<Vec<_>>(),
                [1, 2, 3]
            );
            assert_eq!(api.backend.best_number(), 2);
        })
        .await
        .unwrap();
    }

    #[cfg(feature = "base")]
    #[tokio::test(flavor = "multi_thread")]
    async fn base_requests_are_rejected_without_execution() {
        let (api, _handle) = spawn(NodeConfig::test()).await;
        for request in [serde_json::json!({ "type": "0x79" }), serde_json::json!({ "calls": [[]] })]
        {
            let request = serde_json::from_value(request).unwrap();
            assert!(matches!(
                api.parse_transaction_request(request),
                Err(BlockchainError::BaseTransactionUnsupported)
            ));
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn set_rpc_url_installs_context_equivalent_identity_with_new_instance() {
        let genesis_timestamp = 1_700_000_000u64;
        let (_origin_api, origin_handle) =
            spawn(NodeConfig::test().with_genesis_timestamp(Some(genesis_timestamp))).await;
        let (api, _handle) =
            spawn(NodeConfig::test().with_eth_rpc_url(Some(origin_handle.http_endpoint()))).await;
        let (target_api, target_handle) =
            spawn(NodeConfig::test().with_genesis_timestamp(Some(genesis_timestamp))).await;
        let target_url = target_handle.http_endpoint();
        let fork = api.backend.get_fork().unwrap();
        let identity_before = fork.config.read().endpoint_identity;

        api.anvil_set_rpc_url(target_url.clone()).await.unwrap();

        let fork = api.backend.get_fork().unwrap();
        let config = fork.config.read();
        assert!(config.endpoint_identity.context_eq(identity_before));
        assert_ne!(config.endpoint_identity.instance_id, identity_before.instance_id);
        assert_eq!(config.endpoint_identity.instance_id, Some(target_api.instance_id()));
        assert_eq!(config.eth_rpc_url(), Some(target_url.as_str()));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn memory_reset_waits_for_active_mining() {
        let (api, _handle) = spawn(NodeConfig::test()).await;
        api.backend.set_base_fee(123);

        // Model an in-flight miner that publishes its final fee update before completing. Reset
        // must wait until mining finishes, and the published fee must not leak into the reset.
        let mining = api.backend.lock_mining().await;
        let mut reset = std::pin::pin!(api.anvil_reset(None));
        assert!(tokio::time::timeout(Duration::from_millis(200), &mut reset).await.is_err());

        api.backend.set_base_fee(456);
        drop(mining);
        tokio::time::timeout(Duration::from_secs(5), reset).await.unwrap().unwrap();

        let initial = crate::eth::fees::INITIAL_BASE_FEE;
        assert_eq!(api.backend.evm_env().read().block_env.basefee, initial);
        assert_eq!(api.base_fee().unwrap(), Some(U256::from(initial)));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn new_filter_waits_for_active_mining() {
        let (api, handle) = spawn(NodeConfig::test().with_no_mining(true)).await;
        let from = handle.dev_accounts().next().unwrap();
        // The init code is `PUSH1 0 PUSH1 0 LOG0 STOP`, so the block has one log.
        let tx = TransactionRequest::default().from(from).with_deploy_code(bytes!("60006000a000"));
        api.send_transaction(WithOtherFields::new(tx)).await.unwrap();

        // Model an in-flight miner that publishes its block before completing. The filter must
        // wait for it: a listener taken before the block also gets the block that the historic
        // query covers, and a head read before the block loses it.
        let mining = api.backend.lock_mining().await;
        let mut install = std::pin::pin!(api.new_filter(Filter::new().from_block(0)));
        assert!(futures::poll!(install.as_mut()).is_pending());
        api.mine_one_locked(false).await.unwrap();
        drop(mining);

        let id = install.await.unwrap();
        let logs = api.logs(Filter::new().from_block(0)).await.unwrap();
        assert_eq!(logs.len(), 1);
        assert_eq!(api.get_filter_changes(&id).await, ResponseResult::success(logs));
        assert_eq!(api.get_filter_changes(&id).await, ResponseResult::success(Vec::<Log>::new()));
    }

    // Gas estimation runs the call at the highest gas limit, then once per step of a binary
    // search. Console logs are printed only when the estimation fails, and then once.
    #[tokio::test]
    async fn estimate_gas_prints_console_logs_only_on_failure() {
        let (api, handle) = spawn(NodeConfig::test()).await;
        let from = handle.dev_accounts().next().unwrap();
        // Calls `console.log(uint256)` with 1, then stops or reverts.
        let mut log =
            alloy_primitives::hex!("63f82c50f160e01b60005260016004526000600060246000").to_vec();
        log.push(0x73);
        log.extend_from_slice(HARDHAT_CONSOLE_ADDRESS.as_slice());
        log.extend_from_slice(&[0x5a, 0xfa, 0x50]);
        let succeeds = Address::repeat_byte(0x42);
        let reverts = Address::repeat_byte(0x43);
        api.anvil_set_code(succeeds, [log.as_slice(), &[0x00]].concat().into()).await.unwrap();
        api.anvil_set_code(reverts, [log.as_slice(), &[0x60, 0x00, 0x80, 0xfd]].concat().into())
            .await
            .unwrap();

        for (to, expected) in [(succeeds, ""), (reverts, " INFO node::console: 1\n")] {
            let request = api
                .parse_transaction_request(WithOtherFields::new(
                    TransactionRequest::default().from(from).to(to),
                ))
                .unwrap();
            let file = tempfile::NamedTempFile::new().unwrap();
            let subscriber = tracing_subscriber::fmt()
                .with_env_filter("off,node::console=info")
                .without_time()
                .with_ansi(false)
                .with_writer(Arc::new(file.reopen().unwrap()))
                .finish();
            let _subscriber = tracing::subscriber::set_default(subscriber);
            // Runs on this thread, so the subscriber above sees the logs.
            let result = api
                .backend
                .with_database_at_and_context(None, |state, block, monad_context| {
                    api.do_estimate_gas_with_state(
                        request,
                        &state,
                        block,
                        monad_context,
                        PrecompileOverrides::default(),
                    )
                })
                .await;
            assert_eq!(result.is_ok(), to == succeeds);
            assert_eq!(std::fs::read_to_string(file.path()).unwrap(), expected);
        }
    }

    // The pending block executes the queued transactions again for every request that reads it.
    // Only mining prints their console logs and traces, without changing console call results.
    #[tokio::test(flavor = "multi_thread")]
    async fn pending_block_does_not_print_logs_or_traces_and_preserves_collectors() {
        let (api, handle) =
            spawn(NodeConfig::test().with_no_mining(true).with_print_traces(true)).await;
        let from = handle.dev_accounts().next().unwrap();
        // Calls `console.log(uint256)` with 11, then stops.
        let mut code =
            alloy_primitives::hex!("63f82c50f160e01b600052600b6004526000600060246000").to_vec();
        code.push(0x73);
        code.extend_from_slice(HARDHAT_CONSOLE_ADDRESS.as_slice());
        code.extend_from_slice(&[0x5a, 0xfa, 0x50, 0x00]);
        let to = Address::repeat_byte(0x42);
        api.anvil_set_code(to, code.into()).await.unwrap();
        // An empty console call reverts with the log collector installed. Store 1 + its success
        // flag, so removing the collector after the first transaction would store 2 instead of 1.
        let mut probe = alloy_primitives::hex!("600060006000600073").to_vec();
        probe.extend_from_slice(HARDHAT_CONSOLE_ADDRESS.as_slice());
        probe.extend_from_slice(&alloy_primitives::hex!("5afa60010160005500"));
        let probe_address = Address::repeat_byte(0x43);
        api.anvil_set_code(probe_address, probe.into()).await.unwrap();
        for (nonce, to) in [(0, to), (1, probe_address)] {
            let request =
                TransactionRequest::default().from(from).to(to).nonce(nonce).gas_limit(100_000);
            api.send_transaction(WithOtherFields::new(request)).await.unwrap();
        }

        let file = tempfile::NamedTempFile::new().unwrap();
        let subscriber = tracing_subscriber::fmt()
            .with_env_filter("off,node::user=info,node::console=info")
            .without_time()
            .with_ansi(false)
            .with_writer(Arc::new(file.reopen().unwrap()))
            .finish();
        let _subscriber = tracing::subscriber::set_default(subscriber);
        let output = || std::fs::read_to_string(file.path()).unwrap();

        api.pending_block().await.unwrap();
        api.pending_block().await.unwrap();
        let pending_request = api.block_request(Some(BlockId::pending())).await.unwrap();
        let pending =
            api.backend.storage_at(probe_address, U256::ZERO, Some(pending_request)).await.unwrap();
        assert_eq!(pending, B256::from(U256::from(1)));
        assert_eq!(output(), "");

        api.mine_one().await.unwrap();
        let mined = api.backend.storage_at(probe_address, U256::ZERO, None).await.unwrap();
        assert_eq!(mined, pending);
        let output = output();
        assert_eq!(output.matches("node::console: 11\n").count(), 1, "{output}");
        assert_eq!(output.matches("Traces=").count(), 2, "{output}");
    }

    // Regression test for <https://github.com/foundry-rs/foundry/issues/13680>.
    #[tokio::test(flavor = "multi_thread")]
    async fn fee_history_is_complete_when_cache_entries_are_missing() {
        let (api, _handle) = spawn(NodeConfig::test()).await;
        let count = 10u64;
        api.anvil_mine(Some(U256::from(count)), None).await.unwrap();

        // Wait until the asynchronous service has consumed all block notifications, then clear
        // its cache. With no notifications left to repopulate it, this deterministically exercises
        // the RPC handler's fallback for canonical blocks whose cache entries are absent.
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if (1..=count).all(|number| api.fee_history_cache.lock().contains_key(&number)) {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        api.fee_history_cache.lock().clear();

        let fee_history =
            api.fee_history(U256::from(count), BlockNumber::Latest, vec![50.0]).await.unwrap();

        assert_eq!(fee_history.oldest_block, 1);
        assert_eq!(fee_history.gas_used_ratio.len(), count as usize);
        assert_eq!(fee_history.blob_gas_used_ratio.len(), count as usize);
        assert_eq!(fee_history.base_fee_per_gas.len(), count as usize + 1);
        assert_eq!(fee_history.base_fee_per_blob_gas.len(), count as usize + 1);
        let rewards = fee_history.reward.unwrap();
        assert_eq!(rewards.len(), count as usize);
        assert!(rewards.iter().all(|reward| reward.len() == 1));
    }

    // Cache entries from the previous chain must not survive `anvil_reset` merely because the new
    // chain reuses the same block number.
    #[tokio::test(flavor = "multi_thread")]
    async fn fee_history_ignores_stale_cache_after_reset() {
        let (api, _handle) = spawn(NodeConfig::test()).await;
        let cached = async || {
            tokio::time::timeout(Duration::from_secs(5), async {
                loop {
                    if let Some(item) = api.fee_history_cache.lock().get(&1) {
                        break item.clone();
                    }
                    tokio::task::yield_now().await;
                }
            })
            .await
            .unwrap()
        };
        api.anvil_set_next_block_base_fee_per_gas(U256::from(123)).await.unwrap();
        api.mine_one().await.unwrap();
        let stale = cached().await;

        api.anvil_reset(None).await.unwrap();
        api.mine_one().await.unwrap();
        cached().await;
        api.fee_history_cache.lock().insert(1, stale);

        let history = api.fee_history(U256::ONE, BlockNumber::Number(1), vec![]).await.unwrap();
        assert_eq!(history.base_fee_per_gas[0], crate::eth::fees::INITIAL_BASE_FEE as u128);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn fee_history_rejects_invalid_reward_percentiles() {
        let (api, _handle) = spawn(NodeConfig::test()).await;

        for percentiles in [vec![-0.5], vec![100.5], vec![50.0, 25.0], vec![50.0, 50.0]] {
            let err =
                api.fee_history(U256::ONE, BlockNumber::Latest, percentiles).await.unwrap_err();
            assert!(matches!(
                err,
                BlockchainError::FeeHistory(FeeHistoryError::InvalidRewardPercentiles)
            ));
        }

        for percentiles in [vec![], vec![0.0, 100.0]] {
            api.fee_history(U256::ONE, BlockNumber::Latest, percentiles).await.unwrap();
        }
    }

    #[test]
    fn shortened_pre_fork_fee_history_uses_upstream_start() {
        let requested_lowest = 4;
        let fork_block = 10;
        let pre = FeeHistory {
            oldest_block: 5,
            base_fee_per_gas: vec![1; 7],
            gas_used_ratio: vec![0.0; 6],
            reward: Some(vec![vec![]; 6]),
            base_fee_per_blob_gas: vec![],
            blob_gas_used_ratio: vec![],
        };

        let mut response = FeeHistory { oldest_block: requested_lowest, ..Default::default() };
        let mut rewards = Vec::new();

        merge_pre_fork_fee_history(&mut response, &mut rewards, pre, fork_block);

        assert_eq!(response.oldest_block, 5);
        assert_eq!(response.gas_used_ratio.len(), 6);
        assert_eq!(response.base_fee_per_gas.len(), 6);
        assert_eq!(response.blob_gas_used_ratio.len(), 6);
        assert_eq!(response.base_fee_per_blob_gas.len(), 6);
        assert_eq!(rewards.len(), 6);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn set_code_checks_native_guard_under_db_lock() {
        let (api, _handle) = spawn(NodeConfig::test_tempo().with_no_mining(true)).await;
        let db = api.backend.get_db().write().await;
        let mut write = std::pin::pin!(
            api.anvil_set_code(foundry_evm_core::tempo::PATH_USD_ADDRESS, Bytes::new())
        );

        assert!(futures::poll!(write.as_mut()).is_pending());
        drop(db);
        let error = tokio::time::timeout(Duration::from_secs(5), write).await.unwrap().unwrap_err();
        assert!(matches!(error, BlockchainError::RpcError(_)));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn access_list_deadline_only_limits_extra_replays() {
        let (api, _handle) =
            spawn(NodeConfig::test().with_hardfork(Some(EthereumHardfork::Cancun.into()))).await;
        let target = Address::random();
        let replay = async |code| {
            api.anvil_set_code(target, code).await.unwrap();
            api.backend
                .with_database_at_and_context(None, |state, block, context| {
                    api.backend.build_access_list_with_state_and_context(
                        &*state,
                        TransactionRequest::default().to(target).gas_limit(100_000).into(),
                        block,
                        context,
                        Instant::now(),
                    )
                })
                .await
        };

        // SLOAD(0) converges on the first replay. Its gas includes the applied list.
        let (_, gas_used, list) = replay(bytes!("60005400")).await.unwrap();
        assert_eq!(list[0].storage_keys, [B256::ZERO]);
        assert_eq!(gas_used, 25_403);

        // SLOAD(GAS) discovers a different slot on the replay and needs another pass.
        let error = replay(bytes!("5a5400")).await.unwrap_err();
        let BlockchainError::RpcError(error) = error else { panic!("{error}") };
        assert_eq!(error.code, ErrorCode::ServerError(-32002));
        assert_eq!(error.message, "request timed out");
    }

    // Mining stores a block before the pool drops its transactions.
    #[tokio::test(flavor = "multi_thread")]
    async fn stored_transactions_are_not_served_from_the_pool() {
        let (api, handle) = spawn(NodeConfig::test().with_no_mining(true)).await;
        let from = handle.dev_accounts().next().unwrap();
        let request = serde_json::json!({ "from": from, "to": from, "blobs": [Blob::ZERO] });
        let hash = api.send_transaction(serde_json::from_value(request).unwrap()).await.unwrap();

        // Mining on the backend stores the block and leaves the pool as it is.
        api.backend.mine_block(api.pool.ready_transactions().collect()).await.unwrap();
        assert!(api.pool.contains(&hash));

        let block_hash = Some(api.backend.best_hash());
        let tx = api.transaction_by_hash(hash).await.unwrap().unwrap();
        assert_eq!(tx.block_hash, block_hash);
        let tx = api.transaction_by_sender_and_nonce(from, U256::ZERO).await.unwrap().unwrap();
        assert_eq!(tx.block_hash, block_hash);
        // The pool encodes the transaction with its blobs, which its hash doesn't cover.
        let raw = api.raw_transaction(hash).await.unwrap().unwrap();
        assert_eq!(keccak256(raw), hash);
        // Streams of pending transactions show it as pending. A restored pool announces it again.
        let mut subscription = api.full_pending_transactions();
        let mut filter = api.full_pending_transactions_filter();
        api.pool.restore(api.pool.snapshot());
        assert_eq!(subscription.recv().await.unwrap().block_hash, None);
        assert_eq!(filter.recv().await.unwrap().block_hash, None);
    }
}
