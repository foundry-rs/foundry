//! In-memory blockchain backend.
use self::{
    in_memory_db::StateRootDb,
    state::trie_storage,
    tempo::{SealedAccounts, TempoChain},
};
use crate::{
    ForkChoice, NodeConfig, PrecompileFactory,
    config::{ForkTransactionReplay, PruneStateHistoryConfig, source_hardfork},
    eth::{
        backend::{
            cheats::{CheatsManager, NextBlockOverrides},
            db::{
                AccountState, BLOCKHASH_HISTORY, BlockChanges, BlockchainDb, Cache, CacheDB,
                DatabaseRef, Db, DbAccount, EvmDb, ForkReplayedBlock, MaybeFullDatabase,
                RevertStateSnapshotAction, SerializableState, StateDb, apply_block_overrides,
                apply_state_overrides,
            },
            env::{
                BlobExcessGasAndPrice, BlockEnv, CfgEnv, EvmEnv, SpecId,
                apply_chain_and_block_specific_env_changes_for_chain,
                apply_chain_specific_tx_replay_env_changes_for_chain, block_env_from_header,
            },
            evm::{
                AnvilEvmNetwork, AnyInspector, EthEvmNetwork, EvmOptions, Executed,
                PrecompileOverrides, PreparedTx, TempoEvmNetwork, TempoSimulation, TxContext,
                TxPayload, bsc_p256, build_evm, with_evm_network,
            },
            executor::{
                AnvilBlockExecutor, BlockExecutionKind, BlockExecutionResult,
                EthereumBlockTransitions, ExecutedPoolTransactions, PoolTxGasConfig, build_receipt,
                system_call_prefetch_keys,
            },
            fork::{ClientFork, ForkEndpointIdentity},
            genesis::GenesisConfig,
            mem::{
                state::{
                    StateRootCache, state_root, state_trie_witness, storage_root, trie_accounts,
                },
                storage::MinedTransactionReceipt,
            },
            notifications::{ChainNotification, ChainNotifications, NewBlockNotification},
            replay::{
                ExecutedHistoricalReplay, HistoricalReplayTransaction,
                PreparedForkTransactionReplay, execute_historical_replay,
                prepare_fork_transaction_replay,
            },
            tempo_consensus::TempoConsensus,
            time::{PendingBlockTimestamp, TimeManager, TimeSnapshot, utc_from_secs},
            validate::TransactionValidator,
        },
        error::{BlockchainError, ErrDetail, InvalidTransactionError},
        fees::{FeeDetails, FeeManager, FeeSnapshot},
        macros::node_info,
        pool::transactions::PoolTransaction,
        preserve_simulation_request_fields,
        tempo_simulate::{TempoSimulateV1Response, tip20_targets, transferred_tip20s},
    },
    mem::{
        inspector::{AnvilInspector, InspectorTxConfig, TxOutput},
        storage::{BlockchainStorage, InMemoryBlockStates, MinedBlockOutcome},
    },
};
use alloy_chains::NamedChain;
use alloy_consensus::{
    Blob, BlockBody, BlockHeader, EnvKzgSettings, Header, Signed, Transaction as TransactionTrait,
    TransactionEnvelope, TrieAccount, TxEip4844Variant, TxEnvelope, TxReceipt, Typed2718,
    constants::{EMPTY_ROOT_HASH, EMPTY_WITHDRAWALS},
    proofs::{calculate_receipt_root, calculate_transaction_root},
    transaction::Recovered,
};
use alloy_eips::{
    BlockNumHash, eip2935, eip4788,
    eip4844::{DATA_GAS_PER_BLOB, kzg_to_versioned_hash},
    eip6110::MAINNET_DEPOSIT_CONTRACT_ADDRESS,
    eip7002, eip7251,
    eip7685::EMPTY_REQUESTS_HASH,
    eip7840::BlobParams,
    eip7910::SystemContract,
    eip7928::{BlockAccessList, EMPTY_BLOCK_ACCESS_LIST_HASH, compute_block_access_list_hash},
};
use alloy_genesis::Genesis;
use alloy_network::{
    AnyHeader, AnyNetwork, AnyRpcBlock, AnyRpcHeader, AnyRpcTransaction, AnyTxEnvelope, AnyTxType,
    BlockResponse, Network, NetworkTransactionBuilder, ReceiptResponse, UnknownTxEnvelope,
    UnknownTypedTransaction,
};
use alloy_primitives::{
    Address, B256, Bloom, Bytes, FixedBytes, KECCAK256_EMPTY, Signature, TxKind, U64, U256,
    address, hex, keccak256,
    map::{AddressMap, B256Set, HashMap, HashSet},
};
use alloy_rlp::{Decodable, Encodable};
use alloy_rpc_types::{
    AccessList, Block as AlloyBlock, BlockId, BlockNumberOrTag as BlockNumber, BlockOverrides,
    BlockTransactions, EIP1186AccountProofResponse as AccountProof,
    EIP1186StorageProof as StorageProof, Filter, Header as AlloyHeader, Index, Log, Transaction,
    TransactionReceipt,
    anvil::Forking,
    debug::ExecutionWitness,
    request::TransactionRequest,
    serde_helpers::JsonStorageKey,
    simulate::{
        MAX_SIMULATE_BLOCKS, SimBlock, SimCallResult, SimulateError, SimulatePayload,
        SimulatedBlock,
    },
    state::{EvmOverrides, StateOverride},
    trace::{
        filter::{TraceFilter, TraceFilterBlockOption},
        geth::{
            CallConfig, FourByteFrame, GethDebugBuiltInTracerType, GethDebugTracerConfig,
            GethDebugTracerType, GethDebugTracingCallOptions, GethDebugTracingOptions, GethTrace,
            NoopFrame, TraceResult,
        },
        opcode::{BlockOpcodeGas, TransactionOpcodeGas},
        parity::{
            LocalizedTransactionTrace, TraceResults, TraceResultsWithTransactionHash, TraceType,
        },
    },
};
use alloy_rpc_types_eth::{AccountInfo as RpcAccountInfo, Bundle, EthCallResponse};
use alloy_rpc_types_mev::{EthCallBundle, EthCallBundleResponse, EthCallBundleTransactionResult};
use alloy_serde::{OtherFields, WithOtherFields};
use alloy_sol_types::{SolCall, SolEvent};
use alloy_trie::{
    AccountExtension, HashBuilder, Nibbles, proof::ProofRetainer, root::state_root_ref_unhashed,
};
use anvil_core::{
    eth::{
        block::{Block, BlockInfo, canonical_block, create_block},
        transaction::{MaybeImpersonatedTransaction, PendingTransaction, TransactionInfo},
    },
    types::TempoCreateTokenRequest,
};
use anvil_rpc::error::{ErrorCode, RpcError};
use chrono::Datelike;
use evm2::{
    AccountInfo, PrecompileError, Version,
    ethereum::{
        access_list_counts, eip7702::eip7702_authorization_gas, intrinsic_and_floor_gas,
        validate_floor_gas, validate_intrinsic_gas,
    },
    evm::{
        BalContext, BlockAccessIndex, BlockStateAccumulator, DynDatabase, PendingState,
        StateChangeSource,
    },
    interpreter::InstrStop,
    registry::HandlerError,
};
use evm2_inspectors::{
    access_list::AccessListInspector,
    opcode::OpcodeGasInspector,
    tracing::{FourByteInspector, TracingInspector, TracingInspectorConfig, types::CallTraceNode},
};
use eyre::{Context, Result};
use flate2::{Compression, read::GzDecoder, write::GzEncoder};
use foundry_common::tempo::configurable_account::{config_from_log, simulation_spec};
use foundry_evm_core::{
    backend::{DatabaseError, DatabaseResult},
    constants::{DEFAULT_CREATE2_DEPLOYER, DEFAULT_CREATE2_DEPLOYER_RUNTIME_CODE},
    decode::RevertDecoder,
    utils::{get_blob_base_fee_update_fraction_by_spec_id, get_blob_params_by_hardfork},
};
use foundry_evm_hardforks::{EthereumHardfork, FoundryHardfork};
use foundry_evm_networks::{NetworkConfigs, arbitrum};
use foundry_evm_traces::CallTraceDecoder;
use foundry_primitives::{
    FoundryHeader, FoundryNetwork, FoundryReceiptEnvelope, FoundryTransactionRequest,
    FoundryTxEnvelope, FoundryTxReceipt, FoundryTypedTx, TempoTransactionRequest,
};
use futures::channel::mpsc::{UnboundedSender, unbounded};
use parking_lot::{Mutex, RwLock, RwLockUpgradableReadGuard};
use std::{
    borrow::Cow,
    collections::BTreeMap,
    fmt::{self, Debug},
    io::{Read, Write},
    ops::Mul,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};
use storage::{Blockchain, DEFAULT_HISTORY_LIMIT, MinedTransaction};
use tempo_alloy::rpc::{ConfigurableAccountSimulationSpec, PrimitiveSignatureType};
use tempo_contracts::precompiles::IConfigurableAccount;
use tempo_evm::{
    FeePaymentError, FeeTokenResolver, TempoFeeManager, TempoInvalidTransaction, TempoStateAccess,
};
use tempo_hardfork::TempoHardfork;
use tempo_precompiles::{
    CONFIGURABLE_ACCOUNT_ADDRESS, DEFAULT_FEE_TOKEN, NONCE_PRECOMPILE_ADDRESS,
    TIP_FEE_MANAGER_ADDRESS,
    error::TempoPrecompileError,
    nonce::NonceManager,
    storage::{Handler, StorageActions, account_config_commitment},
    tip_fee_manager::{IFeeManager, TipFeeManager},
    tip20::{ITIP20, TIP20Error, TIP20Token},
    tip20_factory::TIP20Factory,
};
use tempo_primitives::{
    AASigned, SignatureType, TEMPO_TX_TYPE_ID, TempoHeader, TempoSignature,
    transaction::{
        ConfigurableAccountConfig, ConfigurableAccountQuorumError, ConfigurableAccountSignature,
        ConfigurableAccountWeightAccumulator, KeychainSignature, MAX_WEBAUTHN_SIGNATURE_LENGTH,
        MlDsa65Signature, PrimitiveSignature, SlhDsa128sSignature, TEMPO_GAS_PRICE_SCALING_FACTOR,
        calc_gas_balance_spending,
        tt_signature::{P256SignatureWithPreHash, WebAuthnSignature},
    },
};
#[cfg(test)]
use tokio::sync::Notify;
use tokio::{sync::RwLock as AsyncRwLock, task::JoinSet};

#[cfg(feature = "js-tracer")]
use crate::eth::backend::evm::{TxFor, TypesFor, block_env};
#[cfg(feature = "js-tracer")]
use evm2_inspectors::tracing::{TransactionContext, js::JsInspector};

#[cfg(any(feature = "base", feature = "optimism"))]
use foundry_primitives::get_deposit_tx_parts;
#[cfg(any(feature = "base", feature = "optimism"))]
use op_alloy_consensus::{DEPOSIT_TX_TYPE_ID, L2_TO_L1_MESSAGE_PASSER_ADDRESS};

#[cfg(feature = "base")]
use crate::eth::backend::evm::BaseEvmNetwork;
#[cfg(feature = "base")]
use base_common_base_tx::{IntrinsicGas, NonceManagerSlots};
#[cfg(feature = "base")]
use base_common_chains::ChainConfig;
#[cfg(feature = "base")]
use base_common_consensus::{
    BASE_TX_REJECTION_MSG, BaseTransactionInfo, BaseTxEnvelope, Predeploys, TxBaseConstants,
    TxBaseSigned,
};
#[cfg(feature = "base")]
use base_common_genesis::BaseFeature;
#[cfg(feature = "base")]
use base_common_rpc_types::{
    BASE_TX_PRE_EVEREST_RPC_ERROR, Transaction as BaseRpcTransaction, TxBaseNonce,
    TxBaseReceiptFields,
};
#[cfg(feature = "base")]
use base_evm2::L1BlockInfo;
#[cfg(feature = "base")]
use base_execution_base_tx::{ResolvedSender, TransactionAuthorizer};
#[cfg(feature = "base")]
use evm2::bytecode::Bytecode;
#[cfg(feature = "base")]
use foundry_evm_hardforks::BaseUpgrade;

#[cfg(feature = "optimism")]
use foundry_evm_hardforks::OpHardfork;
#[cfg(feature = "optimism")]
use foundry_evm_networks::NetworkVariant;
#[cfg(feature = "optimism")]
use op_alloy_consensus::POST_EXEC_TX_TYPE_ID;

/// Fully prepared fork replacement awaiting an atomic backend commit.
pub(crate) struct StagedForkReset {
    node_config: NodeConfig,
    db: Box<dyn Db>,
    fees: FeeManager,
    evm_env: EvmEnv,
    fork: ClientFork,
    timestamp: u64,
    discard_old_cached_state: bool,
    invalidated_cache_namespaces: Vec<ForkCacheNamespace>,
    flush_old_cache: bool,
    cache_lease: StagedForkCacheLease,
    tempo_consensus: Option<TempoConsensus>,
}

/// Fully prepared in-memory replacement awaiting an atomic backend commit.
pub(crate) struct StagedMemoryReset<N: Network> {
    node_config: NodeConfig,
    db: Box<dyn Db>,
    fees: FeeManager,
    evm_env: EvmEnv,
    hardfork: FoundryHardfork,
    storage: BlockchainStorage<N>,
    timestamp: u64,
    flush_old_cache: bool,
}

/// Identifies the endpoint that supplied the most recently committed fork.
#[derive(Clone, Debug, PartialEq, Eq)]
struct ForkCacheSource {
    rpc_url: String,
    endpoint_identity: ForkEndpointIdentity,
}

impl ForkCacheSource {
    fn from_fork(fork: &ClientFork) -> Option<Self> {
        let config = fork.config.read();
        Some(Self {
            rpc_url: config.eth_rpc_url()?.to_string(),
            endpoint_identity: config.endpoint_identity,
        })
    }

    fn authoritative_identity_changed_at_same_url(
        &self,
        rpc_url: &str,
        endpoint_identity: ForkEndpointIdentity,
    ) -> bool {
        // `hardfork` is populated only when `anvil_nodeInfo` succeeds, which makes the complete
        // endpoint identity authoritative. Anonymous RPC endpoints intentionally retain Foundry's
        // existing cache behavior when reused through the same URL.
        let authoritative =
            self.endpoint_identity.is_authoritative() || endpoint_identity.is_authoritative();
        self.rpc_url == rpc_url && authoritative && self.endpoint_identity != endpoint_identity
    }
}

/// Identifies one endpoint's persisted cache files across all blocks of a source chain.
#[derive(Clone, Debug, PartialEq, Eq)]
struct ForkCacheNamespace {
    chain_cache_dir: PathBuf,
    file_name: String,
}

impl ForkCacheNamespace {
    fn new(source_chain_id: u64, rpc_url: &str) -> Option<Self> {
        Some(Self {
            chain_cache_dir: foundry_config::Config::foundry_chain_cache_dir(source_chain_id)?,
            file_name: format!("storage-{:x}.json", keccak256(rpc_url)),
        })
    }

    fn invalidate(&self) -> Result<(), BlockchainError> {
        let entries = match std::fs::read_dir(&self.chain_cache_dir) {
            Ok(entries) => entries,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(err) => {
                return Err(BlockchainError::Internal(format!(
                    "failed to inspect fork cache at {}: {err}",
                    self.chain_cache_dir.display()
                )));
            }
        };

        for entry in entries {
            let entry = entry.map_err(|err| {
                BlockchainError::Internal(format!(
                    "failed to inspect fork cache at {}: {err}",
                    self.chain_cache_dir.display()
                ))
            })?;
            let file_type = entry.file_type().map_err(|err| {
                BlockchainError::Internal(format!(
                    "failed to inspect fork cache entry at {}: {err}",
                    entry.path().display()
                ))
            })?;
            if !file_type.is_dir() {
                continue;
            }
            let cache_path = entry.path().join(&self.file_name);
            if let Err(err) = std::fs::remove_file(&cache_path)
                && err.kind() != std::io::ErrorKind::NotFound
            {
                return Err(BlockchainError::Internal(format!(
                    "failed to invalidate fork cache at {}: {err}",
                    cache_path.display()
                )));
            }
        }
        Ok(())
    }
}

/// Keeps a staged fork from persisting remote state unless it is committed.
#[derive(Clone, Debug, Default)]
struct StagedForkCacheLease(Option<Arc<StagedForkCacheLeaseInner>>);

#[derive(Debug)]
struct StagedForkCacheLeaseInner {
    db: BlockchainDb,
    cache_path: PathBuf,
    armed: AtomicBool,
}

impl StagedForkCacheLease {
    fn new(db: BlockchainDb, cache_path: Option<PathBuf>) -> Self {
        Self(cache_path.map(|cache_path| {
            Arc::new(StagedForkCacheLeaseInner { db, cache_path, armed: AtomicBool::new(true) })
        }))
    }

    fn for_db(db: &BlockchainDb) -> Self {
        Self::new(db.clone(), db.cache().cache_path().map(Path::to_path_buf))
    }

    fn disarm(&self) {
        if let Some(inner) = &self.0 {
            inner.armed.store(false, Ordering::Release);
        }
    }

    fn rollback(&self) -> Result<(), BlockchainError> {
        let Some(inner) = &self.0 else { return Ok(()) };
        // A clone owned by an in-flight database user must outlive that user's SharedBackend.
        // Leave cleanup armed for the final owner instead of racing its eventual cache flush.
        if Arc::strong_count(inner) == 1 && inner.armed.load(Ordering::Acquire) {
            inner.invalidate()?;
            inner.armed.store(false, Ordering::Release);
        }
        Ok(())
    }
}

impl StagedForkCacheLeaseInner {
    fn invalidate(&self) -> Result<(), BlockchainError> {
        self.db.db().clear();
        self.db.cache().flush();
        // Forge can store the block cache as a file, so a child endpoint cache cannot exist.
        if let Err(err) = std::fs::remove_file(&self.cache_path)
            && !matches!(
                err.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
            )
        {
            return Err(BlockchainError::Internal(format!(
                "failed to invalidate fork cache at {}: {err}",
                self.cache_path.display()
            )));
        }
        Ok(())
    }
}

impl Drop for StagedForkCacheLeaseInner {
    fn drop(&mut self) {
        if self.armed.swap(false, Ordering::AcqRel)
            && let Err(err) = self.invalidate()
        {
            warn!(target: "backend", %err, "failed to roll back staged fork cache");
        }
    }
}

/// Couples an asynchronous staged-database user to its rollback lease.
///
/// Fields drop in declaration order, so the database handle (and its SharedBackend) is released
/// before the lease can perform final cache cleanup.
struct StagedForkDbUser<D> {
    db: Option<Arc<AsyncRwLock<D>>>,
    cache_lease: StagedForkCacheLease,
}

impl<D> Clone for StagedForkDbUser<D> {
    fn clone(&self) -> Self {
        Self { db: self.db.clone(), cache_lease: self.cache_lease.clone() }
    }
}

impl<D> StagedForkDbUser<D> {
    const fn db(&self) -> &Arc<AsyncRwLock<D>> {
        self.db.as_ref().expect("staged fork database must be present until drop")
    }
}

impl<D> Drop for StagedForkDbUser<D> {
    fn drop(&mut self) {
        // Explicitly release the SharedBackend before `cache_lease` can invalidate its cache.
        drop(self.db.take());
    }
}

#[cfg(feature = "monad")]
pub(crate) type MonadReplayContext = monad_evm2::MonadChainContext;
// Opaque stand-in that keeps feature-independent replay context plumbing type-stable.
#[cfg(not(feature = "monad"))]
#[derive(Clone)]
pub(crate) struct MonadReplayContext;

#[cfg(feature = "monad")]
enum MonadExecutionContext<'a> {
    Exact(Box<MonadReplayContext>),
    Next(&'a mut MonadReplayContext),
}

#[cfg(not(feature = "monad"))]
struct MonadExecutionContext<'a> {
    _marker: std::marker::PhantomData<&'a mut MonadReplayContext>,
}

#[cfg_attr(not(feature = "monad"), allow(dead_code))]
struct EnvelopeExecution<'a> {
    monad_context: Option<MonadExecutionContext<'a>>,
    hardfork: FoundryHardfork,
    /// The stored record of a mined transaction, which replays with the execution inputs of
    /// mining. Only trusted mined history replays protocol transactions.
    mined: Option<&'a TransactionInfo>,
}

impl<'a> EnvelopeExecution<'a> {
    const fn transaction(
        monad_context: Option<MonadExecutionContext<'a>>,
        hardfork: FoundryHardfork,
    ) -> Self {
        Self { monad_context, hardfork, mined: None }
    }

    const fn replay(
        monad_context: Option<MonadExecutionContext<'a>>,
        hardfork: FoundryHardfork,
        mined: &'a TransactionInfo,
    ) -> Self {
        Self { monad_context, hardfork, mined: Some(mined) }
    }
}

#[cfg(feature = "monad")]
fn monad_execution_context_at(
    context: Option<&MonadReplayContext>,
    current_tx_index: usize,
) -> Option<MonadExecutionContext<'static>> {
    context.map(|context| {
        let mut context = context.clone();
        context.current_tx_index = current_tx_index;
        MonadExecutionContext::Exact(Box::new(context))
    })
}

#[cfg(not(feature = "monad"))]
const fn monad_execution_context_at(
    _context: Option<&MonadReplayContext>,
    _current_tx_index: usize,
) -> Option<MonadExecutionContext<'static>> {
    None
}

#[cfg(feature = "monad")]
const fn next_monad_context(context: &mut MonadReplayContext) -> MonadExecutionContext<'_> {
    MonadExecutionContext::Next(context)
}

#[cfg(not(feature = "monad"))]
const fn next_monad_context(_context: &mut MonadReplayContext) -> MonadExecutionContext<'_> {
    MonadExecutionContext { _marker: std::marker::PhantomData }
}

/// Maximum cumulative gas available to one `eth_simulateV1` request.
const SIMULATE_GAS_CAP: u64 = 50_000_000;
/// Gas of a call without a gas limit while the block gas limit is unlimited.
const UNLIMITED_BLOCK_CALL_GAS_CAP: u64 = 1 << 30;
const SEPOLIA_DEPOSIT_CONTRACT_ADDRESS: Address =
    address!("7f02c3e3c98b133055b8b348b2ac625669ed295d");
const HOLESKY_DEPOSIT_CONTRACT_ADDRESS: Address = Address::repeat_byte(0x42);

/// Fixed transaction context for direct Tempo RPC simulations.
const TEMPO_RPC_SIMULATION_CONTEXT: B256 = B256::new(*b"TEMPO_RPC_SIMULATION_MPP_CONTEXT");

/// Fee and limit fields of a call request, resolved against the call environment.
#[derive(Clone, Copy, Debug)]
struct CallFees {
    gas_price: u128,
    max_priority_fee_per_gas: u128,
    max_fee_per_blob_gas: u128,
    gas_limit: u64,
    chain_id: u64,
}

/// Result of a call executed against a state without committing it.
#[derive(Clone, Debug)]
pub struct CallOutcome {
    /// How execution stopped.
    pub exit: InstrStop,
    /// Return or revert data.
    pub output: Bytes,
    /// Gas consumed by the call, including calldata floors and refunds.
    pub gas_used: u128,
    /// State changes of the call.
    pub state: PendingState,
}

impl From<Executed> for CallOutcome {
    fn from(Executed { result, state }: Executed) -> Self {
        Self {
            exit: result.stop,
            gas_used: result.tx_gas_used() as u128,
            output: result.output,
            state,
        }
    }
}

/// Outputs of a block executed by [`Backend::execute_with_block_executor`].
struct ExecutedBlock {
    pool: ExecutedPoolTransactions<FoundryTxEnvelope>,
    result: BlockExecutionResult,
    state: BlockStateAccumulator,
    bal: Option<BlockAccessList>,
    /// Output of the transactions that [`InspectorTxConfig::defer_output`] kept for the caller.
    output: Vec<TxOutput>,
}

/// State of a reorg block after the transactions [`Backend::with_reorg_block_state`] has run, so
/// each of them executes once however many requests are estimated on top of them.
#[derive(Default)]
pub(crate) struct ReorgBlockState {
    /// Environment, number, and parent hash of the block, derived on the first call.
    env: Option<(EvmEnv, u64, B256)>,
    cache: Cache,
    /// Number of the block's transactions already executed into `cache`.
    executed: usize,
    txs: Vec<MaybeImpersonatedTransaction<FoundryTxEnvelope>>,
    tx_info: Vec<TransactionInfo>,
}

/// Deposit fields of an OP-stack call request.
#[cfg(any(feature = "base", feature = "optimism"))]
type DepositParts = foundry_primitives::DepositTransactionParts;
#[cfg(not(any(feature = "base", feature = "optimism")))]
type DepositParts = std::convert::Infallible;

/// EIP-2780 base cost of a transaction.
const EIP2780_TX_BASE_COST: u64 = 12_000;

/// Returns whether `tx` is an OP-stack deposit.
const fn is_deposit(tx: &FoundryTxEnvelope) -> bool {
    #[cfg(any(feature = "base", feature = "optimism"))]
    if let FoundryTxEnvelope::Deposit(_) = tx {
        return true;
    }
    let _ = tx;
    false
}

/// Applies `f` to the fields of a simulated transaction, keeping a Tempo mock signature and the
/// representative authentication blobs of a Base EIP-8130 simulation.
fn map_simulated_tx(
    tx: FoundryTxEnvelope,
    f: impl FnOnce(&mut FoundryTypedTx) -> Result<(), BlockchainError>,
) -> Result<FoundryTxEnvelope, BlockchainError> {
    #[cfg(feature = "base")]
    if let FoundryTxEnvelope::Eip8130(signed) = tx {
        let sender_auth = signed.sender_auth().clone();
        let payer_auth = signed.payer_auth().clone();
        let mut typed = FoundryTypedTx::Eip8130(signed.into_tx());
        f(&mut typed)?;
        let FoundryTypedTx::Eip8130(tx) = typed else { unreachable!("EIP-8130 stays EIP-8130") };
        return Ok(FoundryTxEnvelope::Eip8130(TxBaseSigned::new(tx, sender_auth, payer_auth)));
    }
    if let FoundryTxEnvelope::Tempo(signed) = tx {
        let (tx, signature, _) = signed.into_parts();
        let mut typed = FoundryTypedTx::Tempo(tx);
        f(&mut typed)?;
        let FoundryTypedTx::Tempo(tx) = typed else { unreachable!("Tempo stays Tempo") };
        return Ok(FoundryTxEnvelope::Tempo(tx.into_signed(signature)));
    }
    let mut typed = FoundryTypedTx::from(tx);
    f(&mut typed)?;
    Ok(typed.into_impersonated())
}

/// Returns a simulated transaction with `gas_limit`.
fn with_gas_limit(tx: FoundryTxEnvelope, gas_limit: u64) -> FoundryTxEnvelope {
    let set = |typed: &mut FoundryTypedTx| {
        match typed {
            FoundryTypedTx::Legacy(tx) => tx.gas_limit = gas_limit,
            FoundryTypedTx::Eip2930(tx) => tx.gas_limit = gas_limit,
            FoundryTypedTx::Eip1559(tx) => tx.gas_limit = gas_limit,
            FoundryTypedTx::Eip4844(TxEip4844Variant::TxEip4844(tx)) => tx.gas_limit = gas_limit,
            FoundryTypedTx::Eip4844(TxEip4844Variant::TxEip4844WithSidecar(tx)) => {
                tx.tx.gas_limit = gas_limit
            }
            FoundryTypedTx::Eip7702(tx) => tx.gas_limit = gas_limit,
            FoundryTypedTx::Celo(tx) => tx.inner.gas_limit = gas_limit,
            FoundryTypedTx::Tempo(tx) => tx.gas_limit = gas_limit,
            #[cfg(any(feature = "base", feature = "optimism"))]
            FoundryTypedTx::Deposit(tx) => tx.gas_limit = gas_limit,
            #[cfg(feature = "base")]
            FoundryTypedTx::Eip8130(tx) => tx.gas_limit = gas_limit,
            #[allow(unreachable_patterns)]
            _ => {}
        }
        Ok(())
    };
    map_simulated_tx(tx, set).expect("setting the gas limit is infallible")
}

/// Returns a simulated transaction with `access_list`, upgrading a legacy transaction to EIP-2930.
fn with_access_list(
    tx: FoundryTxEnvelope,
    access_list: AccessList,
) -> Result<FoundryTxEnvelope, BlockchainError> {
    map_simulated_tx(tx, |typed| {
        match typed {
            FoundryTypedTx::Legacy(tx) => {
                *typed = FoundryTypedTx::Eip2930(alloy_consensus::TxEip2930 {
                    chain_id: tx.chain_id.unwrap_or_default(),
                    nonce: tx.nonce,
                    gas_price: tx.gas_price,
                    gas_limit: tx.gas_limit,
                    to: tx.to,
                    value: tx.value,
                    access_list,
                    input: std::mem::take(&mut tx.input),
                })
            }
            FoundryTypedTx::Eip2930(tx) => tx.access_list = access_list,
            FoundryTypedTx::Eip1559(tx) => tx.access_list = access_list,
            FoundryTypedTx::Eip4844(TxEip4844Variant::TxEip4844(tx)) => {
                tx.access_list = access_list
            }
            FoundryTypedTx::Eip4844(TxEip4844Variant::TxEip4844WithSidecar(tx)) => {
                tx.tx.access_list = access_list
            }
            FoundryTypedTx::Eip7702(tx) => tx.access_list = access_list,
            FoundryTypedTx::Celo(tx) => tx.inner.access_list = access_list,
            FoundryTypedTx::Tempo(tx) => tx.access_list = access_list,
            #[allow(unreachable_patterns)]
            _ => {}
        }
        Ok(())
    })
}

/// Returns a simulated transaction with `nonce`.
fn with_nonce(tx: FoundryTxEnvelope, nonce: u64) -> FoundryTxEnvelope {
    let set = |typed: &mut FoundryTypedTx| {
        match typed {
            FoundryTypedTx::Legacy(tx) => tx.nonce = nonce,
            FoundryTypedTx::Eip2930(tx) => tx.nonce = nonce,
            FoundryTypedTx::Eip1559(tx) => tx.nonce = nonce,
            FoundryTypedTx::Eip4844(TxEip4844Variant::TxEip4844(tx)) => tx.nonce = nonce,
            FoundryTypedTx::Eip4844(TxEip4844Variant::TxEip4844WithSidecar(tx)) => {
                tx.tx.nonce = nonce
            }
            FoundryTypedTx::Eip7702(tx) => tx.nonce = nonce,
            FoundryTypedTx::Celo(tx) => tx.inner.nonce = nonce,
            FoundryTypedTx::Tempo(tx) => tx.nonce = nonce,
            #[allow(unreachable_patterns)]
            _ => {}
        }
        Ok(())
    };
    map_simulated_tx(tx, set).expect("setting the nonce is infallible")
}

/// Returns whether `tx` is rejected when its sender's protocol nonce is already `u64::MAX`.
fn hits_max_nonce_cap(tx: &FoundryTxEnvelope) -> bool {
    match tx {
        // 2D lanes have their own nonce, and an exhausted creation there is a no-op in Tempo.
        FoundryTxEnvelope::Tempo(tx) => tx.tx().nonce_key.is_zero(),
        tx if is_deposit(tx) => false,
        // EIP-8130 transactions count nonces in the nonce manager or the protocol lane.
        #[cfg(feature = "base")]
        FoundryTxEnvelope::Eip8130(_) => false,
        _ => true,
    }
}

/// Returns the gas limit of a call that sets none: the block gas limit, capped when it is
/// unlimited (`--disable-block-gas-limit`) so a call that never stops still ends.
pub(crate) const fn call_gas_limit(block_gas_limit: u64) -> u64 {
    if block_gas_limit == u64::MAX { UNLIMITED_BLOCK_CALL_GAS_CAP } else { block_gas_limit }
}

/// Describes an exceptional halt with Anvil's RPC halt messages.
pub(crate) fn halt_reason(stop: InstrStop) -> String {
    match stop {
        InstrStop::OutOfGas => "out of gas",
        InstrStop::MemoryOOG => "out of gas: memory expansion",
        InstrStop::MemoryLimitOOG => "out of gas: memory limit exceeded",
        InstrStop::PrecompileOOG => "out of gas: precompile",
        InstrStop::InvalidOperandOOG => "out of gas: invalid operand",
        InstrStop::ReentrancySentryOOG => "out of gas: reentrancy sentry",
        InstrStop::OpcodeNotFound | InstrStop::InvalidImmediateEncoding => "opcode not found",
        InstrStop::InvalidFEOpcode => "invalid 0xFE opcode",
        InstrStop::InvalidJump => "invalid jump destination",
        InstrStop::NotActivated => "feature or opcode not activated",
        InstrStop::StackUnderflow => "stack underflow",
        InstrStop::StackOverflow => "stack overflow",
        InstrStop::OutOfOffset => "out of offset",
        InstrStop::CreateCollision => "create collision",
        InstrStop::PrecompileError => "precompile error",
        InstrStop::NonceOverflow => "nonce overflow",
        InstrStop::CreateContractSizeLimit => "create contract size limit",
        InstrStop::CreateContractStartingWithEF => "create contract starting with 0xEF",
        InstrStop::CreateInitCodeSizeLimit => "create initcode size limit",
        InstrStop::StateChangeDuringStaticCall => "state change during static call",
        InstrStop::CallNotAllowedInsideStatic => "call not allowed inside static call",
        InstrStop::OutOfFunds => "out of funds",
        InstrStop::CallTooDeep => "call too deep",
        InstrStop::FatalExternalError => "fatal external error",
        stop => return format!("{stop:?}"),
    }
    .to_string()
}

/// Derives the `prevrandao` of block `block_number` on top of `parent_hash`.
///
/// On a reorg the hash of the replaced block is folded in, so the replacement differs from it.
fn derive_prevrandao(parent_hash: B256, block_number: u64, replaced_block: Option<B256>) -> B256 {
    let mut input = [0u8; 40];
    input[..32].copy_from_slice(parent_hash.as_slice());
    input[32..].copy_from_slice(&block_number.to_le_bytes());
    let derived = keccak256(input);
    replaced_block
        .map_or(derived, |replaced| keccak256([derived.as_slice(), replaced.as_slice()].concat()))
}

/// Applies a transaction's detached state changes to `db`.
fn commit_pending<DB: DatabaseRef>(db: &mut CacheDB<DB>, state: &PendingState) {
    let mut changes = BlockStateAccumulator::new();
    let Ok(()) = state.visit(&mut BlockChanges::new(&mut changes));
    db.commit(&changes);
}

/// Returns [`BlockchainError::ReplayMismatch`] if the replayed transaction's success differs
/// from its mined result in `mined`.
///
/// State the replay cannot see, such as a signature override that a transaction loaded from an
/// older dump used, can change the outcome. The replay then describes an execution that was never
/// mined, and later transactions of the block would replay on a state that was never mined.
const fn ensure_replay_matches_mined(
    mined: &TransactionInfo,
    executed: &Executed,
) -> Result<(), BlockchainError> {
    if mined.exit.is_success() != executed.result.stop.is_success() {
        return Err(BlockchainError::ReplayMismatch(mined.transaction_hash));
    }
    Ok(())
}

/// Returns the block that `storage` keeps under `block_hash` and the records of its
/// transactions.
fn stored_block_replay<N: Network>(
    storage: &BlockchainStorage<N>,
    block_hash: B256,
) -> Result<(Block, Vec<MinedTransaction<N>>), BlockchainError> {
    let block = storage.blocks.get(&block_hash).cloned().ok_or(BlockchainError::BlockNotFound)?;
    let mined = storage
        .mined_block_transactions(&block, block_hash)
        .ok_or(BlockchainError::TransactionNotFound)?;
    Ok((block, mined))
}

struct PreparedCall {
    evm_env: EvmEnv,
    tx: PreparedTx,
    simulated_tempo_tx: Option<AASigned>,
    #[cfg(feature = "base")]
    simulated_envelope: Option<FoundryTxEnvelope>,
}

/// Gives a simulated Tempo request the identity of its response envelope.
fn apply_tempo_envelope_identity(tx: &mut PreparedTx, simulated_tx: Option<&AASigned>) {
    if let (Some(tempo), Some(simulated_tx)) = (tx.tempo.as_mut(), simulated_tx) {
        tempo.unique_tx_identifier = simulated_tx.expiring_nonce_hash(tx.sender);
    }
}

/// When a call prints the `console.log` output it collected.
///
/// This does not change whether the console collector is installed, because the collector can
/// change execution.
pub(crate) enum ConsoleLogs {
    /// Only if the call reverts or halts.
    OnFailure,
    Never,
}

pub(crate) struct GasEstimateCallOptions {
    gas_limit: u64,
    disable_fee_charge: bool,
    monad_context: Option<MonadReplayContext>,
    console_logs: ConsoleLogs,
    precompile_overrides: PrecompileOverrides,
}

impl GasEstimateCallOptions {
    pub(crate) const fn new(
        gas_limit: u64,
        disable_fee_charge: bool,
        monad_context: Option<MonadReplayContext>,
        console_logs: ConsoleLogs,
        precompile_overrides: PrecompileOverrides,
    ) -> Self {
        Self { gas_limit, disable_fee_charge, monad_context, console_logs, precompile_overrides }
    }
}

#[cfg(feature = "base")]
mod base;
pub mod cache;
mod calls;
pub mod fork_db;
mod history;
pub mod in_memory_db;
pub mod inspector;
mod mining;
#[cfg(feature = "monad")]
mod monad;
mod queries;
mod reset;
mod simulation;
mod snapshots;
pub mod state;
pub mod storage;
mod tempo;
mod traces;
mod validation;

#[cfg(feature = "base")]
pub(crate) use base::eip8130_max_fee_charge;

// Gas per transaction not creating a contract.
pub const MIN_TRANSACTION_GAS: u128 = 21000;
// Gas per transaction creating a contract.
pub const MIN_CREATE_GAS: u128 = 53000;
/// Standalone Base L1 base fee, in wei.
#[cfg(feature = "base")]
const DEFAULT_BASE_L1_BASE_FEE: u64 = 1_000_000_000;
/// Standalone Base L1 base-fee scalar, with six decimal places.
#[cfg(feature = "base")]
const DEFAULT_BASE_L1_FEE_SCALAR: u32 = 1_000_000;

/// Returns whether OP Stack Isthmus is active at `hardfork`, which makes a header's
/// `withdrawalsRoot` the storage root of the `L2ToL1MessagePasser` predeploy.
#[cfg(any(feature = "optimism", feature = "base"))]
fn is_isthmus(hardfork: FoundryHardfork) -> bool {
    match hardfork {
        #[cfg(feature = "optimism")]
        FoundryHardfork::Optimism(hardfork) => hardfork >= OpHardfork::Isthmus,
        #[cfg(feature = "base")]
        FoundryHardfork::Base(upgrade) => upgrade >= BaseUpgrade::Isthmus,
        _ => false,
    }
}

fn tempo_nonce(
    state: &dyn DatabaseRef,
    caller: Address,
    nonce_key: U256,
) -> Result<u64, BlockchainError> {
    if nonce_key.is_zero() {
        return Ok(state.basic_ref(caller)?.map(|account| account.nonce).unwrap_or_default());
    }
    if nonce_key == U256::MAX {
        return Ok(0);
    }
    let slot = NonceManager::new().nonces[caller][nonce_key].slot();
    Ok(state.storage_ref(NONCE_PRECOMPILE_ADDRESS, slot)?.saturating_to())
}

/// Largest `WebAuthn` data a mock transaction signature models.
const MAX_MOCK_WEBAUTHN_DATA_LEN: usize = 8192;

/// Largest `WebAuthn` data a mock configurable account owner approval models: the signature
/// without its r, s and public key coordinates.
const MAX_OWNER_WEBAUTHN_DATA_LEN: usize = MAX_WEBAUTHN_SIGNATURE_LENGTH - 4 * size_of::<B256>();

/// Creates the mock signature a Tempo node simulates a request with, from its key type hints.
///
/// Returns `None` for a configurable account, whose owner quorum a primitive placeholder cannot
/// stand in for.
fn mock_tempo_signature(
    key_type: SignatureType,
    key_data: Option<&Bytes>,
    key_id: Option<Address>,
    caller: Address,
    is_t1c: bool,
) -> Option<TempoSignature> {
    let key_type = match key_type {
        SignatureType::ConfigurableAccount => return None,
        SignatureType::Secp256k1 => PrimitiveSignatureType::Secp256k1,
        SignatureType::P256 => PrimitiveSignatureType::P256,
        SignatureType::WebAuthn => PrimitiveSignatureType::WebAuthn,
        SignatureType::SlhDsa128s => PrimitiveSignatureType::SlhDsa128,
        SignatureType::MlDsa65 => PrimitiveSignatureType::MlDsa65,
    };
    let signature = mock_primitive_signature(key_type, key_data, MAX_MOCK_WEBAUTHN_DATA_LEN);
    Some(if key_id.is_some() {
        let signature = if is_t1c {
            KeychainSignature::new(caller, signature)
        } else {
            KeychainSignature::new_v1(caller, signature)
        };
        TempoSignature::Keychain(signature)
    } else {
        TempoSignature::Primitive(signature)
    })
}

/// Creates a mock primitive signature, clamping a `WebAuthn` data-length hint to
/// `max_webauthn_data_len`.
fn mock_primitive_signature(
    key_type: PrimitiveSignatureType,
    key_data: Option<&Bytes>,
    max_webauthn_data_len: usize,
) -> PrimitiveSignature {
    match key_type {
        PrimitiveSignatureType::Secp256k1 => {
            PrimitiveSignature::Secp256k1(Signature::new(U256::ZERO, U256::ZERO, false))
        }
        PrimitiveSignatureType::P256 => PrimitiveSignature::P256(P256SignatureWithPreHash {
            r: B256::ZERO,
            s: B256::ZERO,
            pub_key_x: B256::ZERO,
            pub_key_y: B256::ZERO,
            pre_hash: false,
        }),
        PrimitiveSignatureType::WebAuthn => {
            const DEFAULT_SIZE: usize = 800;
            let size = key_data
                .and_then(|data| match data.len() {
                    1 => Some(data[0] as usize),
                    2 => Some(u16::from_be_bytes([data[0], data[1]]) as usize),
                    4 => Some(u32::from_be_bytes([data[0], data[1], data[2], data[3]]) as usize),
                    _ => None,
                })
                .unwrap_or(DEFAULT_SIZE);
            mock_webauthn_signature(size.min(max_webauthn_data_len))
        }
        // Every byte nonzero, so the estimate bounds the calldata gas of the fixed-size encoding.
        PrimitiveSignatureType::SlhDsa128 => {
            PrimitiveSignature::SlhDsa128s(Box::new(SlhDsa128sSignature {
                public_key: B256::repeat_byte(0xff),
                signature: FixedBytes::repeat_byte(0xff),
            }))
        }
        PrimitiveSignatureType::MlDsa65 => {
            PrimitiveSignature::MlDsa65(Box::new(MlDsa65Signature {
                public_key: FixedBytes::repeat_byte(0xff),
                signature: FixedBytes::repeat_byte(0xff),
            }))
        }
    }
}

/// Creates a mock `WebAuthn` signature with `size` bytes of data, at least the base template's.
fn mock_webauthn_signature(size: usize) -> PrimitiveSignature {
    const CLIENT_JSON: &str = r#"{"type":"webauthn.get","challenge":"","origin":""}"#;
    const AUTH_DATA_SIZE: usize = 37;
    const MIN_SIZE: usize = AUTH_DATA_SIZE + CLIENT_JSON.len();

    // Price every authenticator byte as nonzero; real RP-ID hashes and counters vary.
    let mut webauthn_data = vec![0xff; AUTH_DATA_SIZE];
    webauthn_data[32] = 0x01;
    let padding = "x".repeat(size.max(MIN_SIZE) - MIN_SIZE);
    webauthn_data.extend_from_slice(
        format!(r#"{{"type":"webauthn.get","challenge":"","origin":"{padding}"}}"#).as_bytes(),
    );
    PrimitiveSignature::WebAuthn(WebAuthnSignature {
        webauthn_data: webauthn_data.into(),
        r: B256::ZERO,
        s: B256::ZERO,
        pub_key_x: B256::ZERO,
        pub_key_y: B256::ZERO,
    })
}

/// Builds the mock owner approvals of `spec` for `account`, after checking the claimed quorum
/// against its configuration, which simulation does not recover.
fn mock_configurable_account_signature(
    spec: &ConfigurableAccountSimulationSpec,
    account: Address,
) -> Result<ConfigurableAccountSignature, BlockchainError> {
    let invalid =
        |error: &dyn fmt::Display| BlockchainError::InvalidTransactionRequest(error.to_string());
    let mut weight = ConfigurableAccountWeightAccumulator::new(spec.config.threshold)
        .map_err(|e| invalid(&e))?;
    let mut signatures = Vec::with_capacity(spec.approvals.len());
    for approval in &spec.approvals {
        let owner_weight = spec
            .config
            .owner_weight(approval.owner)
            .ok_or_else(|| invalid(&ConfigurableAccountQuorumError::SignerNotOwner))?;
        weight.record_owner(approval.owner, owner_weight).map_err(|e| invalid(&e))?;
        signatures.push(match approval.key_type {
            // An omitted key type conservatively models a maximum-size `WebAuthn` approval.
            None => mock_webauthn_signature(MAX_OWNER_WEBAUTHN_DATA_LEN),
            Some(key_type) => mock_primitive_signature(
                key_type,
                approval.key_data.as_ref(),
                MAX_OWNER_WEBAUTHN_DATA_LEN,
            ),
        });
    }
    weight.finish().map_err(|e| invalid(&e))?;
    ConfigurableAccountSignature::try_new(account, spec.config.clone(), signatures)
        .map_err(|e| invalid(&e))
}

/// Returns the placeholder owner quorum that the impersonated configurable account `account`
/// with `config` signs with: zero secp256k1 approvals of the fewest owners that reach the
/// threshold, standing in for owner keys Anvil does not hold.
fn placeholder_configurable_account_signature(
    account: Address,
    config: &ConfigurableAccountConfig,
) -> Result<ConfigurableAccountSignature, BlockchainError> {
    let mut owners = config.owners.clone();
    owners.sort_by_key(|owner| std::cmp::Reverse(owner.weight));
    let mut weight = 0;
    let approvals = owners
        .iter()
        .take_while(|owner| {
            let below = weight < u16::from(config.threshold);
            weight += u16::from(owner.weight);
            below
        })
        .map(|owner| (owner.owner, PrimitiveSignatureType::Secp256k1))
        .collect::<Vec<_>>();
    mock_configurable_account_signature(&simulation_spec(account, config, &approvals), account)
}

/// Returns the configurable account signatures of a simulated Tempo request, as a Tempo node
/// builds them.
///
/// Installs the mock grant `keyAuthorizationSimulation` describes when a key authorization is
/// attached, and returns the mock outer signature `configurableAccountSimulation` describes, or
/// `None` without one. The configuration is checked against the account's commitment when the
/// call executes.
fn simulated_configurable_account_signature(
    request: &mut TempoTransactionRequest,
) -> Result<Option<TempoSignature>, BlockchainError> {
    let invalid = |message: &str| BlockchainError::InvalidTransactionRequest(message.to_string());
    let from = request.inner.from.filter(|from| !from.is_zero());
    let parent = || from.ok_or_else(|| invalid("configurable account simulation requires `from`"));
    if let Some(spec) = &request.key_authorization_simulation
        && let Some(grant) = &request.key_authorization
    {
        let signer = spec.signer.unwrap_or(parent()?);
        let grant = grant
            .authorization()
            .clone()
            .into_signed(mock_configurable_account_signature(spec, signer)?);
        request.set_key_authorization(grant);
    } else if let Some(grant) = &request.key_authorization
        && let Some(signature) = grant.signature().as_configurable_account()
    {
        // Simulation skips owner cryptography, so a real configurable grant is verified here.
        signature
            .verify_approvals(grant.signature_hash())
            .map_err(|error| invalid(&error.to_string()))?;
    }
    let Some(spec) = &request.configurable_account_simulation else { return Ok(None) };
    let parent = parent()?;
    if request.key_id == Some(parent) {
        return Err(invalid("a configurable delegate cannot be its own parent"));
    }
    let account = request.key_id.unwrap_or(parent);
    if spec.signer.is_some_and(|signer| signer != account) {
        return Err(invalid(
            "configurable account simulation signer does not match the role account",
        ));
    }
    let signature = mock_configurable_account_signature(spec, account)?;
    Ok(Some(if request.key_id.is_some() {
        TempoSignature::Keychain(KeychainSignature::new(parent, signature))
    } else {
        TempoSignature::ConfigurableAccount(signature)
    }))
}

fn call_config_from_tracer_config(
    tracer_config: GethDebugTracerConfig,
) -> Result<CallConfig, serde_json::Error> {
    let mut tracer_config = tracer_config.into_json();
    if let Some(config) = tracer_config.as_object_mut()
        && !config.contains_key("onlyTopCall")
        && let Some(only_top_level_call) = config.remove("onlyTopLevelCall")
    {
        config.insert("onlyTopCall".to_string(), only_top_level_call);
    }

    GethDebugTracerConfig(tracer_config).into_call_config()
}

/// Builds Parity trace results for `result`, with `db` as the state before the transaction.
///
/// The state diff treats empty accounts as absent, so created and newly funded accounts are
/// marked as added.
fn parity_trace_results(
    inspector: TracingInspector,
    executed: &Executed,
    trace_types: &HashSet<TraceType>,
    db: &dyn DatabaseRef,
    spec: SpecId,
) -> Result<TraceResults, BlockchainError> {
    Ok(inspector.into_parity_builder().into_trace_results_with_state_parts(
        &executed.result,
        &executed.state,
        trace_types,
        &mut EvmDb::new(db, spec, None),
    )?)
}

/// Builds a geth prestate trace for `executed`, with `db` as the state before the transaction.
fn geth_prestate_traces(
    inspector: TracingInspector,
    executed: Executed,
    config: &alloy_rpc_types::trace::geth::PreStateConfig,
    db: &dyn DatabaseRef,
    spec: SpecId,
) -> Result<alloy_rpc_types::trace::geth::PreStateFrame, BlockchainError> {
    let detached = evm2::evm::TxResultWithState::<evm2::BaseEvmTypes> {
        result: executed.result.map_ext(|_| ()),
        pending_state: executed.state,
        ..Default::default()
    };
    Ok(inspector.into_geth_builder().geth_prestate_traces(
        &detached,
        config,
        &mut EvmDb::new(db, spec, None),
    )?)
}

/// Returns the error of a JavaScript tracer request when the feature is disabled.
#[cfg(not(feature = "js-tracer"))]
fn js_tracer_unsupported() -> BlockchainError {
    RpcError::invalid_params("JavaScript tracers are not supported by this build of anvil").into()
}

/// Collects a JavaScript trace over the same network transaction and backing state that ran.
#[cfg(feature = "js-tracer")]
fn js_trace_result<E: AnvilEvmNetwork>(
    inspector: &mut JsInspector,
    executed: Executed,
    tx: &PreparedTx,
    env: &EvmEnv,
    db: &dyn DatabaseRef,
) -> Result<GethTrace, BlockchainError>
where
    TxFor<E>: TransactionTrait,
{
    let result = evm2::evm::TxResultWithState::<TypesFor<E>> {
        result: executed.result.map_ext(|_| Default::default()),
        pending_state: executed.state,
        ..Default::default()
    };
    let tx = E::prepared_evm_tx(tx, None)?;
    inspector
        .json_result(
            &result,
            &tx,
            &block_env::<TypesFor<E>>(env),
            &mut EvmDb::new(db, *env.spec_id(), None),
        )
        .map(GethTrace::JS)
        .map_err(|err| BlockchainError::Message(err.to_string()))
}

/// Rejects the `pending` tag for block trace methods, which only trace mined blocks.
///
/// Resolving it to the latest block would present mined transactions as the pending block.
fn ensure_mined_trace_block(block: BlockNumber) -> Result<(), BlockchainError> {
    if block.is_pending() {
        return Err(BlockchainError::RpcError(RpcError::invalid_params(
            "pending block traces are not supported",
        )));
    }
    Ok(())
}

/// A block request, which includes the Pool Transactions if it's Pending
pub enum BlockRequest<T> {
    Pending(Vec<Arc<PoolTransaction<T>>>),
    Number(u64),
}

impl<T> fmt::Debug for BlockRequest<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Pending(txs) => f.debug_tuple("Pending").field(&txs.len()).finish(),
            Self::Number(n) => f.debug_tuple("Number").field(n).finish(),
        }
    }
}

impl<T> BlockRequest<T> {
    pub const fn block_number(&self) -> BlockNumber {
        match *self {
            Self::Pending(_) => BlockNumber::Pending,
            Self::Number(n) => BlockNumber::Number(n),
        }
    }
}

struct StateSnapshot {
    block_number: u64,
    block_hash: B256,
    fees: FeeSnapshot,
    time: TimeSnapshot,
    next_block: NextBlockOverrides,
    /// The snapshot block, when it is a transaction-hash fork replay block.
    replayed_block: Option<ForkReplayedBlock>,
    /// The pending block gas limit, which runtime changes and a loaded state may have set apart
    /// from the snapshot block's header.
    gas_limit: u64,
}

/// Where [`Backend::with_account_at`] found an account.
enum AccountAt<T> {
    /// In the state, read with the given function.
    Local(T),
    /// Unchanged since the fork, to be read from the fork at its state block unless the fork's
    /// account was already read.
    Fork(ClientFork, Option<TrieAccount>),
    /// Changed since the fork except for its storage, with the fork's storage root.
    ForkStorage(TrieAccount),
}

#[cfg(test)]
#[derive(Clone)]
struct MiningCommitHook {
    reached: Arc<Notify>,
    resume: Arc<Notify>,
}

#[cfg(test)]
type StorageAccessHook = Box<dyn Fn() + Send + Sync>;

/// Owns the chain state and executes transactions on evm2.
#[derive(Clone)]
pub struct Backend<N: Network> {
    /// Access to Anvil's [`Db`] abstraction.
    ///
    /// [`EvmDb`] serves reads to [`evm2::Evm`]; committed changes are applied to this database.
    ///
    /// At time of writing, there are two different types of `Db`:
    ///   - [`MemDb`](crate::mem::in_memory_db::MemDb): everything is stored in memory
    ///   - [`ForkDb`](crate::mem::fork_db::ForkedDatabase): forks off a remote client, missing
    ///     data is retrieved via RPC-calls
    ///
    /// Committing changes requires mutable access and a write-lock on this `db`. In forking mode,
    /// the time during which the write-lock is active depends on whether the `ForkDb` can
    /// provide all requested data from memory or whether it has to retrieve it via RPC calls
    /// first. This means that it potentially blocks for some time, even taking into account
    /// the rate limits of RPC endpoints. Therefore the `Db` is guarded by a
    /// `tokio::sync::RwLock` here so calls that need to read from it, while it's currently
    /// written to, don't block. E.g. a new block is currently mined and a new
    /// [`Self::set_storage_at()`] request is being executed.
    ///
    /// Resets, rollbacks, snapshot reverts, and mining publish all the state they replace while
    /// they hold the write lock. A reader that needs several fields from one state holds the read
    /// lock across those reads.
    db: Arc<AsyncRwLock<Box<dyn Db>>>,
    /// stores all block related data in memory.
    blockchain: Blockchain<N>,
    /// Historic states of previous blocks.
    states: Arc<RwLock<InMemoryBlockStates>>,
    /// EVM environment data of the chain (block env, cfg env).
    evm_env: Arc<RwLock<EvmEnv>>,
    /// Network configuration (optimism, custom precompiles, etc.)
    networks: NetworkConfigs,
    /// Base activation-registry administrator override.
    #[cfg(feature = "base")]
    base_activation_admin: Option<Address>,
    /// The active hardfork.
    hardfork: Arc<RwLock<FoundryHardfork>>,
    /// This is set if this is currently forked off another client.
    fork: Arc<RwLock<Option<ClientFork>>>,
    /// The last source that supplied the live fork backend, retained across memory resets.
    last_fork_cache_source: Arc<RwLock<Option<ForkCacheSource>>>,
    /// The instance ID. Changes on every reset.
    instance_id: Arc<RwLock<B256>>,
    /// Provides time related info, like timestamp.
    time: TimeManager,
    /// Contains state of custom overrides.
    cheats: CheatsManager,
    /// Contains fee data.
    fees: FeeManager,
    /// Initialised genesis.
    genesis: GenesisConfig,
    /// Listeners for new blocks that get notified when a new block was imported or when logs were
    /// removed from the canonical chain due to a reorg.
    new_block_listeners: Arc<Mutex<Vec<UnboundedSender<ChainNotification>>>>,
    /// Keeps track of active state snapshots at a specific block.
    active_state_snapshots: Arc<Mutex<HashMap<U256, StateSnapshot>>>,
    /// Blocks mined by transaction-hash fork replays, by block hash.
    fork_replayed_blocks: Arc<Mutex<BTreeMap<B256, ForkReplayedBlock>>>,
    print_logs: bool,
    print_traces: bool,
    /// Recorder used for decoding traces, used together with print_traces.
    call_trace_decoder: Arc<RwLock<Arc<CallTraceDecoder>>>,
    /// How to keep history state
    prune_state_history_config: PruneStateHistoryConfig,
    /// max number of blocks with transactions in memory
    transaction_block_keeper: Option<usize>,
    pub(crate) node_config: Arc<AsyncRwLock<NodeConfig>>,
    /// Slots in an epoch
    slots_in_an_epoch: u64,
    /// Precompiles to inject to the EVM.
    precompile_factory: Option<Arc<dyn PrecompileFactory>>,
    /// Prevent race conditions during mining
    mining: Arc<tokio::sync::Mutex<()>>,
    /// Test-only synchronization point after database commit and before canonical publication.
    #[cfg(test)]
    mining_commit_hook: Arc<Mutex<Option<MiningCommitHook>>>,
    /// Test-only observer immediately before the mined state root is computed.
    #[cfg(test)]
    mining_state_root_hook: Arc<Mutex<Option<StorageAccessHook>>>,
    /// Test-only observer between consensus and canonical rollback updates.
    #[cfg(test)]
    rollback_unwind_hook: Arc<Mutex<Option<StorageAccessHook>>>,
    /// Disable pool balance checks
    disable_pool_balance_checks: bool,
    /// Keeps startup fork-cache rollback armed until startup initialization completes.
    ///
    /// This must remain the final field so all other backend-held database references are released
    /// before a rejected startup invalidates its cache.
    startup_fork_cache_user: StagedForkDbUser<Box<dyn Db>>,
}

impl<N: Network> fmt::Debug for Backend<N> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Backend").finish_non_exhaustive()
    }
}

// Methods that are generic over any Network.
impl<N: Network> Backend<N> {
    /// Sets the account to impersonate
    ///
    /// Returns `true` if the account is already impersonated
    pub fn impersonate(&self, addr: Address) -> bool {
        // Publish the override and the account together with respect to environment updates.
        let mut env = self.evm_env.write();
        env.cfg_env.disable_eip3607 = true;
        self.cheats.impersonate(addr)
    }

    /// Removes the account that from the impersonated set
    ///
    /// If the impersonated `addr` is a contract then we also reset the code here
    pub fn stop_impersonating(&self, addr: Address) {
        self.cheats.stop_impersonating(&addr);
    }

    /// If set to true will make every account impersonated
    pub fn auto_impersonate_account(&self, enabled: bool) {
        self.cheats.set_auto_impersonate_account(enabled);
    }

    /// Returns the configured fork, if any
    pub fn get_fork(&self) -> Option<ClientFork> {
        self.fork.read().clone()
    }

    /// Marks startup fork-cache writes as belonging to the validated live backend.
    pub(crate) fn commit_startup_fork_cache(&self) {
        self.startup_fork_cache_user.cache_lease.disarm();
    }

    /// Returns the database
    pub fn get_db(&self) -> &Arc<AsyncRwLock<Box<dyn Db>>> {
        &self.db
    }

    /// Returns the current instance's ID.
    pub fn instance_id(&self) -> B256 {
        *self.instance_id.read()
    }

    /// Resets the instance ID.
    pub(crate) fn reset_instance_id(&self) {
        *self.instance_id.write() = B256::random();
    }

    /// Locks block production while a backend-wide lifecycle transition is committed.
    pub(crate) async fn lock_mining(&self) -> tokio::sync::MutexGuard<'_, ()> {
        self.mining.lock().await
    }

    /// Locks block production with a guard that can be moved into a mining task.
    pub(crate) async fn lock_mining_owned(self: &Arc<Self>) -> tokio::sync::OwnedMutexGuard<()> {
        self.mining.clone().lock_owned().await
    }

    /// Returns the `AccountInfo` from the database
    pub async fn get_account(&self, address: Address) -> DatabaseResult<AccountInfo> {
        Ok(self.db.read().await.basic_ref(address)?.unwrap_or_default())
    }

    /// Whether we're forked off some remote client
    pub fn is_fork(&self) -> bool {
        self.fork.read().is_some()
    }

    /// Writes the CREATE2 deployer code directly to the database at the address provided.
    pub async fn set_create2_deployer(&self, address: Address) -> DatabaseResult<()> {
        self.set_code(address, Bytes::from_static(DEFAULT_CREATE2_DEPLOYER_RUNTIME_CODE)).await?;
        Ok(())
    }

    /// Updates memory limits that should be more strict when auto-mine is enabled
    pub(crate) fn update_interval_mine_block_time(&self, block_time: Duration) {
        self.states.write().update_interval_mine_block_time(block_time);
        if let Some(states) = self.tempo_proof_states() {
            states.write().update_interval_mine_block_time(block_time);
        }
    }

    /// Returns the `TimeManager` responsible for timestamps
    pub const fn time(&self) -> &TimeManager {
        &self.time
    }

    /// Returns the `CheatsManager` responsible for executing cheatcodes
    pub const fn cheats(&self) -> &CheatsManager {
        &self.cheats
    }

    /// Whether to skip blob validation
    pub fn skip_blob_validation(&self, impersonator: Option<Address>) -> bool {
        self.cheats().auto_impersonate_accounts()
            || impersonator
                .is_some_and(|addr| self.cheats().impersonated_accounts().contains(&addr))
    }

    /// Returns the `FeeManager` that manages fee/pricings
    pub const fn fees(&self) -> &FeeManager {
        &self.fees
    }

    /// The EVM environment data of the blockchain
    pub const fn evm_env(&self) -> &Arc<RwLock<EvmEnv>> {
        &self.evm_env
    }

    /// Impersonation can change while a mined or replayed block is executing.
    fn publish_block_env(&self, mut next: EvmEnv) {
        next.block_env.difficulty = U256::ZERO;
        let mut live = self.evm_env.write();
        next.cfg_env.disable_eip3607 = live.cfg_env.disable_eip3607;
        *live = next;
    }

    /// Resets restore the configured check unless an explicit impersonation is still active.
    fn publish_reset_env(&self, mut next: EvmEnv, config: &NodeConfig) {
        let mut live = self.evm_env.write();
        next.cfg_env.disable_eip3607 =
            !config.enable_eip3607 || self.cheats.has_explicit_impersonation();
        *live = next;
    }

    /// Returns the current best hash of the chain
    pub fn best_hash(&self) -> B256 {
        self.blockchain.storage.read().best_hash
    }

    /// Returns the current best number of the chain
    pub fn best_number(&self) -> u64 {
        self.blockchain.storage.read().best_number
    }

    /// Reads the next RPC block number and its parent hash from the same head.
    fn next_block_number_and_parent(&self) -> Result<(u64, B256), BlockchainError> {
        let storage = self.blockchain.storage.read();
        let number = storage
            .best_number
            .checked_add(1)
            .ok_or_else(|| BlockchainError::Internal("block height overflow".into()))?;
        Ok((number, storage.best_hash))
    }

    /// Returns the client coinbase address.
    pub fn coinbase(&self) -> Address {
        self.evm_env.read().block_env.beneficiary
    }

    /// Returns the client coinbase address.
    pub fn chain_id(&self) -> U256 {
        U256::from(self.evm_env.read().cfg_env.chain_id)
    }

    /// Returns the chain ID that defines protocol behavior.
    pub(crate) fn protocol_chain_id(&self) -> u64 {
        self.protocol_chain_id_at(&self.evm_env.read())
    }

    /// Returns the chain ID that defines protocol behavior when executing in `evm_env`.
    fn protocol_chain_id_at(&self, evm_env: &EvmEnv) -> u64 {
        self.get_fork().map_or(evm_env.cfg_env.chain_id, |fork| fork.chain_id())
    }

    pub fn set_chain_id(&self, chain_id: u64) {
        self.evm_env.write().cfg_env.chain_id = chain_id;
    }

    /// Returns the genesis data for the Beacon API.
    pub const fn genesis_time(&self) -> u64 {
        self.genesis.timestamp
    }

    /// Returns the configured genesis block number.
    pub const fn genesis_number(&self) -> u64 {
        self.genesis.number
    }

    /// Returns balance of the given account.
    pub async fn current_balance(&self, address: Address) -> DatabaseResult<U256> {
        Ok(self.get_account(address).await?.balance)
    }

    /// Returns balance of the given account.
    pub async fn current_nonce(&self, address: Address) -> DatabaseResult<u64> {
        Ok(self.get_account(address).await?.nonce)
    }

    /// Sets the coinbase address
    pub fn set_coinbase(&self, address: Address) {
        self.evm_env.write().block_env.beneficiary = address;
    }

    /// Sets the `prevrandao` value to use for the next mined block.
    ///
    /// This is a one-shot override that is consumed by the next block; afterwards anvil resumes its
    /// default per-block `prevrandao` derivation.
    pub fn set_next_block_prevrandao(&self, prevrandao: B256) {
        self.cheats.set_next_block_prevrandao(prevrandao);
    }

    /// Sets the parent beacon block root to use for the next mined block.
    ///
    /// This is a one-shot override that is consumed by the next block; afterwards anvil resumes
    /// using the zero root.
    pub fn set_next_block_parent_beacon_block_root(&self, root: B256) {
        self.cheats.set_next_block_parent_beacon_block_root(root);
    }

    /// Sets the nonce of the given address
    pub async fn set_nonce(&self, address: Address, nonce: U256) -> DatabaseResult<()> {
        self.db.write().await.set_nonce(address, nonce.try_into().unwrap_or(u64::MAX))
    }

    /// Sets the balance of the given address
    pub async fn set_balance(&self, address: Address, balance: U256) -> DatabaseResult<()> {
        self.db.write().await.set_balance(address, balance)
    }

    /// Increases the balance of the given address, saturating at `U256::MAX`.
    pub(crate) async fn add_balance(&self, address: Address, balance: U256) -> DatabaseResult<()> {
        let mut db = self.db.write().await;
        let current_balance = db.basic_ref(address)?.unwrap_or_default().balance;
        db.set_balance(address, current_balance.saturating_add(balance))
    }

    /// Sets the code of the given address
    pub async fn set_code(&self, address: Address, code: Bytes) -> DatabaseResult<()> {
        self.db.write().await.set_code(address, code)
    }

    /// Sets the value for the given slot of the given address
    pub async fn set_storage_at(
        &self,
        address: Address,
        slot: U256,
        val: B256,
    ) -> DatabaseResult<()> {
        self.db.write().await.set_storage_at(address, slot.into(), val)
    }

    /// Returns the configured specid
    pub fn spec_id(&self) -> SpecId {
        *self.evm_env.read().spec_id()
    }

    /// Returns true for post London
    pub fn is_eip1559(&self) -> bool {
        self.spec_id().enables(SpecId::LONDON)
    }

    /// Returns true for post Merge
    pub fn is_eip3675(&self) -> bool {
        self.spec_id().enables(SpecId::MERGE)
    }

    /// Returns true for post Berlin
    pub fn is_eip2930(&self) -> bool {
        self.spec_id().enables(SpecId::BERLIN)
    }

    /// Returns true for post Cancun
    pub fn is_eip4844(&self) -> bool {
        self.spec_id().enables(SpecId::CANCUN)
    }

    /// Returns true for post Prague
    pub fn is_eip7702(&self) -> bool {
        self.spec_id().enables(SpecId::PRAGUE)
    }

    /// Returns true if op-stack deposits are active.
    ///
    /// Always `false` when built without the `optimism` feature.
    pub const fn is_optimism(&self) -> bool {
        self.networks.is_optimism()
    }

    /// Returns true if Tempo network mode is active
    pub const fn is_tempo(&self) -> bool {
        self.networks.is_tempo()
    }

    /// Returns whether Celo compatibility is enabled.
    pub const fn is_celo(&self) -> bool {
        self.networks.is_celo()
    }

    /// Returns true if Monad network mode is active
    pub const fn is_monad(&self) -> bool {
        self.networks.is_monad()
    }

    /// Returns the active execution profile name.
    pub const fn execution_profile_name(&self) -> &'static str {
        self.networks.execution_profile_name()
    }

    /// Reconstructs a locally mined transaction, using on Monad the authoritative sender that its
    /// stored record `mined` keeps.
    #[cfg_attr(not(feature = "monad"), allow(unused_variables))]
    fn pending_mined_transaction(
        &self,
        transaction: MaybeImpersonatedTransaction<FoundryTxEnvelope>,
        mined: &TransactionInfo,
    ) -> Result<PendingTransaction<FoundryTxEnvelope>, BlockchainError> {
        #[cfg(feature = "monad")]
        if self.is_monad() {
            return Ok(PendingTransaction::with_sender(transaction, mined.from));
        }
        Ok(PendingTransaction::from_maybe_impersonated(transaction)?)
    }

    #[cfg(not(feature = "monad"))]
    fn active_monad_context_for_mined_block(
        &self,
        _block: &Block,
        _mined: &[MinedTransaction<N>],
    ) -> Result<Option<MonadReplayContext>, BlockchainError> {
        Ok(None)
    }

    #[cfg(not(feature = "monad"))]
    fn active_monad_context_before_mined_transaction<'a>(
        &self,
        _parent_hash: B256,
        _transactions: &[MaybeImpersonatedTransaction<FoundryTxEnvelope>],
        _mined: impl IntoIterator<Item = &'a TransactionInfo>,
        _current_tx_index: usize,
    ) -> Result<Option<MonadReplayContext>, BlockchainError> {
        Ok(None)
    }

    /// Returns true if Base network mode is active.
    #[cfg(feature = "base")]
    pub const fn is_base(&self) -> bool {
        self.networks.is_base()
    }

    /// Returns the active hardfork.
    pub fn hardfork(&self) -> FoundryHardfork {
        if let Some(hardfork) =
            self.fork.read().as_ref().and_then(|fork| fork.config.read().hardfork)
        {
            return hardfork;
        }
        *self.hardfork.read()
    }

    /// Returns canonical Ethereum transition configuration only for an Ethereum network.
    fn ethereum_block_transitions(
        &self,
        evm_env: &EvmEnv,
        hardfork: FoundryHardfork,
        parent_beacon_block_root: Option<B256>,
        execution_kind: BlockExecutionKind,
    ) -> Option<EthereumBlockTransitions> {
        if self.is_optimism() || self.is_tempo() {
            return None;
        }
        let FoundryHardfork::Ethereum(hardfork) = hardfork else { return None };
        Some(EthereumBlockTransitions {
            hardfork,
            deposit_contract_address: self.ethereum_deposit_contract_address(),
            parent_beacon_block_root,
            // Chains without a beacon chain never call the EIP-4788 contract, and their headers
            // carry no beacon root: Scroll's l2geth (which still applies EIP-2935), Arbitrum and
            // its Orbit chains, Polygon PoS, and Sonic.
            eip4788: {
                let chain_id = self.protocol_chain_id_at(evm_env);
                !(is_arbitrum(chain_id)
                    || matches!(
                        NamedChain::try_from(chain_id),
                        Ok(NamedChain::Scroll
                            | NamedChain::ScrollSepolia
                            | NamedChain::Polygon
                            | NamedChain::PolygonAmoy
                            | NamedChain::Sonic
                            | NamedChain::SonicTestnet)
                    ))
            },
            execution_kind,
        })
    }

    /// Returns the configured deposit contract, then the canonical address for known chains.
    fn ethereum_deposit_contract_address(&self) -> Address {
        if let Some(address) = self
            .genesis
            .genesis_init
            .as_ref()
            .and_then(|genesis| genesis.config.deposit_contract_address)
        {
            return address;
        }

        match NamedChain::try_from(self.evm_env.read().cfg_env.chain_id) {
            Ok(NamedChain::Sepolia) => SEPOLIA_DEPOSIT_CONTRACT_ADDRESS,
            Ok(NamedChain::Holesky) => HOLESKY_DEPOSIT_CONTRACT_ADDRESS,
            // Hoodi shares the mainnet address; other chains use Alloy's mainnet fallback.
            _ => MAINNET_DEPOSIT_CONTRACT_ADDRESS,
        }
    }

    /// Returns the active Tempo hardfork.
    pub fn tempo_hardfork(&self) -> TempoHardfork {
        TempoHardfork::from(self.hardfork())
    }

    /// Returns the active Monad hardfork.
    #[cfg(feature = "monad")]
    pub fn monad_hardfork(&self) -> foundry_evm_hardforks::MonadHardfork {
        foundry_evm_hardforks::MonadHardfork::from(self.hardfork())
    }

    /// Returns the active Base upgrade.
    #[cfg(feature = "base")]
    pub fn base_upgrade(&self) -> BaseUpgrade {
        match self.hardfork() {
            FoundryHardfork::Base(upgrade) => upgrade,
            _ => BaseUpgrade::Azul,
        }
    }

    /// Returns the configured Base activation-registry administrator override.
    #[cfg(feature = "base")]
    pub const fn base_activation_admin(&self) -> Option<Address> {
        self.base_activation_admin
    }

    /// Returns the Base upgrade active at `timestamp`.
    #[cfg(feature = "base")]
    pub fn base_upgrade_at_timestamp(&self, timestamp: u64) -> BaseUpgrade {
        if self.is_fork() {
            BaseUpgrade::from_chain_and_timestamp(self.chain_id().to(), timestamp)
                .unwrap_or_else(|| self.base_upgrade())
        } else {
            self.base_upgrade()
        }
    }

    /// Prepares the clock for a candidate block without consuming its time controls.
    fn prepare_block_timestamp(
        &self,
        db: &dyn DatabaseRef,
        parent_timestamp: u64,
        pin_timestamp: bool,
    ) -> Result<PendingBlockTimestamp, DatabaseError> {
        #[cfg(feature = "base")]
        if self.is_base() && self.base_upgrade() >= BaseUpgrade::Denim {
            return base::prepare_block_timestamp(db, &self.time, parent_timestamp);
        }
        let _ = (db, parent_timestamp);
        Ok(self.time.prepare_next_timestamp(pin_timestamp))
    }

    /// Returns the millisecond timestamp of the block `hash`, the fork block when it is not stored
    /// locally.
    fn tempo_timestamp_millis(&self, hash: B256) -> u64 {
        if let Some(block) = self.blockchain.storage.read().blocks.get(&hash) {
            return block.header.as_tempo().map_or_else(
                || block.header.timestamp().saturating_mul(1000),
                |header| header.timestamp_millis(),
            );
        }
        self.get_fork().map_or(0, |fork| {
            let config = fork.config.read();
            config.timestamp.saturating_mul(1000).saturating_add(config.timestamp_millis_part)
        })
    }

    /// Builds the required deposits from the same parent state used to prepare the clock.
    #[cfg(feature = "base")]
    fn base_system_transactions(
        &self,
        db: &dyn DatabaseRef,
        block_number: u64,
        timestamp: u64,
        parent_hash: B256,
    ) -> Result<Vec<Arc<PoolTransaction<FoundryTxEnvelope>>>, DatabaseError> {
        if self.is_base() && self.base_upgrade() >= BaseUpgrade::Denim {
            base::system_transactions(db, block_number, timestamp, parent_hash, self.is_fork())
        } else {
            Ok(Vec::new())
        }
    }

    /// Returns the head timestamp snapshot used for EIP-8130 pool admission.
    #[cfg(feature = "base")]
    pub fn eip8130_pool_timestamp(&self) -> u64 {
        self.evm_env.read().block_env.timestamp.saturating_to()
    }

    /// Returns the EIP-8130 pool admission snapshot in Unix milliseconds.
    ///
    /// EIP-8130 validity windows are millisecond timestamps evaluated against
    /// `block.timestamp * 1000`, so protocol validation must use this rather than the
    /// second-valued block timestamp.
    #[cfg(feature = "base")]
    pub fn eip8130_pool_timestamp_ms(&self) -> u64 {
        self.eip8130_pool_timestamp().saturating_mul(1_000)
    }

    /// Returns whether a Tempo hardfork is active on this backend.
    pub fn is_tempo_hardfork_active(&self, hardfork: TempoHardfork) -> bool {
        self.is_tempo() && self.tempo_hardfork() >= hardfork
    }

    /// Returns the precompiles for the current spec.
    pub fn precompiles(&self) -> BTreeMap<String, Address> {
        let evm_env = self.evm_env.read().clone();
        let opts = self.evm_options(&evm_env);
        let db = crate::eth::backend::db::EmptyDb;
        let ids = with_evm_network!(self.networks.execution_network(), E => {
            build_evm::<E>(&db, &evm_env, &opts).map(|evm| evm.precompiles().precompile_ids())
        })
        .unwrap_or_default();
        let mut precompiles_map = ids
            .into_iter()
            .map(|(address, id)| (id.name().to_string(), address))
            .collect::<BTreeMap<_, _>>();

        // Extend with configured network precompiles.
        precompiles_map.extend(self.networks.precompiles(Some(self.hardfork())));
        precompiles_map
    }

    /// Returns whether the address is an active precompile in the given block environment.
    pub fn is_precompile(&self, address: &Address, block_env: &BlockEnv) -> bool {
        let mut evm_env = self.evm_env.read().clone();
        evm_env.block_env = block_env.clone();
        self.precompile_addresses(&evm_env).is_ok_and(|addresses| addresses.contains(address))
    }

    /// Returns the system contracts for the current spec.
    pub fn system_contracts(&self) -> BTreeMap<SystemContract, Address> {
        let mut system_contracts = BTreeMap::<SystemContract, Address>::default();

        let spec_id = self.spec_id();

        if spec_id >= SpecId::CANCUN {
            system_contracts.extend(SystemContract::cancun());
        }

        if spec_id >= SpecId::PRAGUE {
            system_contracts.extend(SystemContract::prague(None));
        }

        system_contracts
    }

    /// Returns the active [`BlobParams`].
    pub fn blob_params(&self) -> BlobParams {
        self.fees.blob_params()
    }

    fn simulation_blob_params_at_timestamp(&self, timestamp: u64) -> BlobParams {
        // A custom genesis blob schedule defines the local chain, even on a known chain ID. Outside
        // forks, only that schedule sets the per-transaction blob limit.
        if self.get_fork().is_none() && self.evm_env.read().cfg_env.max_blobs_per_tx.is_some() {
            return self.blob_params();
        }
        let configured_hardfork = self.hardfork();
        if let FoundryHardfork::Ethereum(
            configured
            @ (EthereumHardfork::Osaka | EthereumHardfork::Bpo1 | EthereumHardfork::Bpo2),
        ) = configured_hardfork
            && let Some(hardfork) = FoundryHardfork::from_chain_and_timestamp(
                self.evm_env.read().cfg_env.chain_id,
                timestamp,
            )
            && let FoundryHardfork::Ethereum(
                scheduled @ (EthereumHardfork::Osaka
                | EthereumHardfork::Bpo1
                | EthereumHardfork::Bpo2),
            ) = hardfork
        {
            let hardfork = match (configured, scheduled) {
                (EthereumHardfork::Bpo2, _) | (_, EthereumHardfork::Bpo2) => EthereumHardfork::Bpo2,
                (EthereumHardfork::Bpo1, _) | (_, EthereumHardfork::Bpo1) => EthereumHardfork::Bpo1,
                _ => EthereumHardfork::Osaka,
            };
            return get_blob_params_by_hardfork(hardfork.into());
        }
        self.blob_params()
    }

    #[cfg(feature = "optimism")]
    fn is_optimism_jovian_at_header<H: BlockHeader>(
        &self,
        header: &H,
        decoded: Option<bool>,
    ) -> bool {
        if !self.is_optimism() {
            return false;
        }
        if let Some(jovian) = decoded {
            return jovian;
        }
        if !header.extra_data().is_empty() {
            return false;
        }
        let hardfork = if self.get_fork().is_some() {
            NetworkVariant::Optimism
                .historical_hardfork(self.protocol_chain_id(), header.timestamp())
                .unwrap_or_else(|| self.hardfork())
        } else {
            self.hardfork()
        };
        OpHardfork::from(hardfork) >= OpHardfork::Jovian
    }

    #[cfg(not(feature = "optimism"))]
    const fn is_optimism_jovian_at_header<H: BlockHeader>(
        &self,
        _header: &H,
        _decoded: Option<bool>,
    ) -> bool {
        false
    }

    /// Returns the `withdrawalsRoot` of a block executed on `db` once OP Stack Isthmus is active:
    /// the storage root of the `L2ToL1MessagePasser` predeploy after the block.
    ///
    /// Returns `None` on a fork, where the local state only holds the slots used since the fork
    /// and the header keeps the empty withdrawals root, like it keeps no state root.
    #[cfg(any(feature = "optimism", feature = "base"))]
    fn isthmus_withdrawals_root(&self, db: &dyn MaybeFullDatabase) -> Option<B256> {
        if !is_isthmus(self.hardfork()) || self.is_fork() {
            return None;
        }
        db.maybe_full_account(L2_TO_L1_MESSAGE_PASSER_ADDRESS)
            .map(|account| storage_root(&account.storage))
    }

    #[cfg(not(any(feature = "optimism", feature = "base")))]
    const fn isthmus_withdrawals_root(&self, _db: &dyn MaybeFullDatabase) -> Option<B256> {
        None
    }

    /// Returns an error if EIP1559 is not active (pre Berlin)
    pub fn ensure_eip1559_active(&self) -> Result<(), BlockchainError> {
        if self.is_eip1559() {
            return Ok(());
        }
        Err(BlockchainError::EIP1559TransactionUnsupportedAtHardfork)
    }

    /// Returns an error if EIP1559 is not active (pre muirGlacier)
    pub fn ensure_eip2930_active(&self) -> Result<(), BlockchainError> {
        if self.is_eip2930() {
            return Ok(());
        }
        Err(BlockchainError::EIP2930TransactionUnsupportedAtHardfork)
    }

    pub fn ensure_eip4844_active(&self) -> Result<(), BlockchainError> {
        // Tempo has no blob transaction type, so its EVM cannot represent one.
        if self.is_tempo() {
            return Err(InvalidTransactionError::TempoBlobTransactionUnsupported.into());
        }
        // OP Stack chains have no blob transaction type either.
        #[cfg(feature = "base")]
        if self.is_base() {
            return Err(InvalidTransactionError::OpStackBlobTransactionUnsupported.into());
        }
        if self.is_optimism() {
            return Err(InvalidTransactionError::OpStackBlobTransactionUnsupported.into());
        }
        if self.is_eip4844() {
            return Ok(());
        }
        Err(BlockchainError::EIP4844TransactionUnsupportedAtHardfork)
    }

    pub fn ensure_eip7702_active(&self) -> Result<(), BlockchainError> {
        if self.is_eip7702() {
            return Ok(());
        }
        Err(BlockchainError::EIP7702TransactionUnsupportedAtHardfork)
    }

    /// Returns an error if deposit transactions are not active.
    #[cfg(any(feature = "base", feature = "optimism"))]
    pub const fn ensure_deposits_active(&self) -> Result<(), BlockchainError> {
        #[cfg(feature = "base")]
        if self.is_base() {
            return Ok(());
        }
        #[cfg(feature = "optimism")]
        if self.is_optimism() {
            return Ok(());
        }
        Err(BlockchainError::DepositTransactionUnsupported)
    }

    /// Returns an error if Base EIP-8130 RPC features are not active at `timestamp`.
    #[cfg(feature = "base")]
    pub fn ensure_base_eip8130_active_at(&self, timestamp: u64) -> Result<(), BlockchainError> {
        let upgrade = self.base_upgrade_at_timestamp(timestamp);
        if self.is_base() && upgrade.is_feature_enabled(BaseFeature::TxBase) {
            return Ok(());
        }
        Err(BlockchainError::InvalidTransactionRequest(BASE_TX_PRE_EVEREST_RPC_ERROR.to_string()))
    }

    /// Returns an admission error if Base EIP-8130 submissions are not active.
    #[cfg(feature = "base")]
    pub fn ensure_base_eip8130_submission_active(&self) -> Result<(), BlockchainError> {
        if self.is_base() && self.base_upgrade().is_feature_enabled(BaseFeature::TxBase) {
            return Ok(());
        }
        Err(BlockchainError::Eip8130TransactionRejected(BASE_TX_REJECTION_MSG.to_string()))
    }

    /// Returns an error if Tempo transactions are not active
    pub const fn ensure_tempo_active(&self) -> Result<(), BlockchainError> {
        if self.is_tempo() {
            return Ok(());
        }
        Err(BlockchainError::TempoTransactionUnsupported)
    }

    /// Returns an error unless CIP-64 native-fee compatibility is active.
    pub fn ensure_cip64_active(&self) -> Result<(), BlockchainError> {
        if !self.is_celo() {
            return Err(BlockchainError::InvalidTransactionRequest(
                "CIP-64 transactions require Celo mode (--celo)".into(),
            ));
        }
        self.ensure_eip1559_active()
    }

    /// Builds the [`InspectorTxConfig`] from the backend's current settings.
    fn inspector_tx_config(&self) -> InspectorTxConfig {
        InspectorTxConfig {
            print_traces: self.print_traces,
            print_logs: self.print_logs,
            call_trace_decoder: self.call_trace_decoder(),
            defer_output: false,
        }
    }

    /// Returns a trace decoder configured for the currently resolved hardfork.
    fn call_trace_decoder(&self) -> Arc<CallTraceDecoder> {
        let hardfork = Some(self.networks.executed_hardfork(self.hardfork()));
        let decoder = self.call_trace_decoder.read();
        if decoder.hardfork() == hardfork {
            return Arc::clone(&decoder);
        }
        drop(decoder);

        let mut decoder = self.call_trace_decoder.write();
        let mut updated = decoder.as_ref().clone();
        updated.set_hardfork(hardfork);
        *decoder = Arc::new(updated);
        Arc::clone(&decoder)
    }

    /// Builds the [`PoolTxGasConfig`] from the given EVM environment.
    fn pool_tx_gas_config(&self, evm_env: &EvmEnv) -> PoolTxGasConfig {
        let spec_id = *evm_env.spec_id();
        let is_cancun = spec_id >= SpecId::CANCUN;
        let blob_params = self.blob_params();
        PoolTxGasConfig {
            disable_block_gas_limit: evm_env.cfg_env.disable_block_gas_limit,
            enforced_tx_gas_limit_cap: self.enforced_tx_gas_limit_cap(evm_env),
            max_blob_gas_per_block: blob_params.max_blob_gas_per_block(),
            is_cancun,
        }
    }

    /// Returns the cap enforced on a transaction's gas limit, such as EIP-7825's or Tempo's, or
    /// `None` when it is lifted with `u64::MAX`.
    ///
    /// Under EIP-8037 the cap only bounds regular gas, and gas above it becomes the state gas
    /// reservoir, so the gas limit itself is not capped.
    pub(crate) fn enforced_tx_gas_limit_cap(&self, evm_env: &EvmEnv) -> Option<u64> {
        if evm_env.cfg_env.tx_gas_limit_cap == Some(u64::MAX)
            || evm_env.cfg_env.spec >= SpecId::AMSTERDAM
        {
            return None;
        }
        #[cfg(feature = "monad")]
        if self.is_monad() {
            return Some(monad_evm2::MONAD_TX_GAS_LIMIT_CAP);
        }
        Some(evm_env.cfg_env.tx_gas_limit_cap())
    }

    pub(crate) fn fallback_tx_gas_limit(&self, evm_env: &EvmEnv) -> u64 {
        let block_gas_limit = call_gas_limit(evm_env.block_env.gas_limit);
        self.enforced_tx_gas_limit_cap(evm_env)
            .map_or(block_gas_limit, |cap| block_gas_limit.min(cap))
    }

    fn max_initcode_size(&self, evm_env: &EvmEnv) -> usize {
        #[cfg(feature = "monad")]
        if self.is_monad() {
            return monad_evm2::MONAD_MAX_INITCODE_SIZE;
        }
        evm_env.cfg_env.max_initcode_size()
    }

    /// Returns the block gas limit
    pub fn gas_limit(&self) -> u64 {
        self.evm_env.read().block_env.gas_limit
    }

    /// Sets the block gas limit
    pub fn set_gas_limit(&self, gas_limit: u64) {
        self.evm_env.write().block_env.gas_limit = gas_limit;
    }

    /// Returns the current base fee
    pub fn base_fee(&self) -> u64 {
        self.fees.base_fee()
    }

    /// Returns whether the minimum suggested priority fee is enforced
    pub const fn is_min_priority_fee_enforced(&self) -> bool {
        self.fees.is_min_priority_fee_enforced()
    }

    pub fn excess_blob_gas_and_price(&self) -> Option<BlobExcessGasAndPrice> {
        self.fees.excess_blob_gas_and_price()
    }

    /// Sets the current basefee
    pub fn set_base_fee(&self, basefee: u64) {
        self.fees.set_base_fee(basefee)
    }

    /// Sets the gas price
    pub fn set_gas_price(&self, price: u128) {
        self.fees.set_gas_price(price)
    }

    pub fn elasticity(&self) -> f64 {
        self.fees.elasticity()
    }

    /// Returns the total difficulty of the chain until this block
    ///
    /// Note: this will always be `0` in memory mode
    /// In forking mode this will always be the total difficulty of the forked block
    pub fn total_difficulty(&self) -> U256 {
        self.blockchain.storage.read().total_difficulty
    }

    /// Returns the EVM-visible number for a locally mined RPC block.
    fn evm_block_number(&self, rpc_number: u64) -> U256 {
        self.get_fork()
            .map_or_else(|| U256::from(rpc_number), |fork| fork.evm_block_number(rpc_number))
    }

    /// Restores the execution number separately from the RPC header number.
    fn block_env_from_header(&self, header: &impl BlockHeader) -> BlockEnv {
        let mut block = block_env_from_header(header);
        block.number = self.evm_block_number(header.number());
        if let Some(excess_blob_gas) = header.excess_blob_gas() {
            block.set_blob_excess_gas_and_price(
                excess_blob_gas,
                self.blob_params().update_fraction as u64,
            );
        }
        block
    }

    /// Returns the base fee and blob excess gas that the child of `parent` inherits.
    ///
    /// Derives the zero-base-fee sentinel from `parent` rather than the live fee state. A local
    /// genesis header may not record the fees seeded for its child, so those come from the mined
    /// child, or from the live fee state when no child has been mined yet.
    pub(crate) fn next_block_fees_after(
        &self,
        parent: &impl BlockHeader,
    ) -> (u64, BlobExcessGasAndPrice) {
        let blob_params = self.fees.blob_params();
        let update_fraction = blob_params.update_fraction as u64;
        let is_fork_root =
            self.get_fork().is_some_and(|fork| fork.block_number() == parent.number());
        if is_fork_root || (!self.is_fork() && parent.number() == self.genesis_number()) {
            let Some((base_fee, excess_blob_gas)) = self.with_block(parent.number() + 1, |child| {
                (
                    child.header.base_fee_per_gas().unwrap_or_default(),
                    child.header.excess_blob_gas().unwrap_or_default(),
                )
            }) else {
                let fees = self.fees.snapshot();
                return (fees.base_fee, fees.blob_excess_gas_and_price);
            };
            return (base_fee, BlobExcessGasAndPrice::new(excess_blob_gas, update_fraction));
        }
        let base_fee = parent.base_fee_per_gas().unwrap_or_default();
        let excess_blob_gas = parent.excess_blob_gas().unwrap_or_default();
        let next_base_fee = if base_fee == 0 {
            0
        } else {
            self.fees.calculate_next_block_base_fee_from_header(parent)
        };
        let next_excess_blob_gas = self.networks.next_block_blob_excess_gas(
            blob_params,
            excess_blob_gas,
            parent.blob_gas_used().unwrap_or_default(),
            base_fee,
        );
        (next_base_fee, BlobExcessGasAndPrice::new(next_excess_blob_gas, update_fraction))
    }

    /// Returns the environment for the next block
    fn next_evm_env(&self, db: &dyn DatabaseRef) -> Result<EvmEnv, DatabaseError> {
        let mut evm_env = self.evm_env.read().clone();
        // increase block number for this block
        evm_env.block_env.number = evm_env.block_env.number.saturating_add(U256::ONE);
        evm_env.block_env.basefee = self.base_fee();
        evm_env.block_env.blob_excess_gas_and_price = self.excess_blob_gas_and_price();
        let mut timestamp = self
            .prepare_block_timestamp(db, evm_env.block_env.timestamp.saturating_to(), false)?
            .timestamp;
        // Execute at the second the next mined block will use.
        if self.is_tempo() {
            let best_hash = self.blockchain.storage.read().best_hash;
            timestamp =
                tempo_next_timestamp_millis(self.tempo_timestamp_millis(best_hash), timestamp)
                    / 1000;
        }
        evm_env.block_env.timestamp = U256::from(timestamp);
        Ok(evm_env)
    }

    /// Returns the environment for replaying transactions from a historical block, whose
    /// transactions have the stored records `mined`.
    fn tx_replay_evm_env(
        &self,
        block: &Block,
        mined: &[MinedTransaction<N>],
    ) -> (EvmEnv, FoundryHardfork) {
        let mut evm_env = self.evm_env.read().clone();
        evm_env.block_env = self.block_env_from_header(&block.header);
        // `anvil_setChainId` may have changed the chain ID since the block was mined. Dumps from
        // before the stored execution chain ID existed fall back to the signed envelopes.
        let stored = mined.first().and_then(|tx| tx.info.chain_id);
        if let Some(chain_id) =
            stored.or_else(|| block.body.transactions.iter().find_map(|tx| tx.chain_id()))
        {
            evm_env.cfg_env.chain_id = chain_id;
        }
        // Transaction-hash fork replays execute their prefix block with the source hardfork.
        let replayed_hardfork = self
            .fork_replayed_blocks
            .lock()
            .get(&block.header.hash_slow())
            .and_then(|block| block.hardfork);
        let hardfork = replayed_hardfork.unwrap_or_else(|| self.hardfork());
        if replayed_hardfork.is_some() && !self.is_optimism() && !self.is_tempo() {
            evm_env.cfg_env.spec = SpecId::from(hardfork);
        }
        #[cfg(feature = "monad")]
        let hardfork = if self.is_monad() {
            let block_hash = block.header.hash_slow();
            let fallback = crate::eth::backend::db::MonadBlockReplayProfile {
                execution_chain_id: evm_env.cfg_env.chain_id,
                hardfork: self.monad_hardfork(),
            };
            let profile = self
                .blockchain
                .storage
                .read()
                .monad_block_replay_profiles
                .get(&block_hash)
                .copied()
                .unwrap_or(fallback);
            evm_env.cfg_env.chain_id = profile.execution_chain_id;
            let hardfork = FoundryHardfork::from(profile.hardfork);
            evm_env.cfg_env.spec = hardfork.into();
            hardfork
        } else {
            hardfork
        };
        let protocol_chain_id = self.protocol_chain_id_at(&evm_env);
        apply_chain_specific_tx_replay_env_changes_for_chain(&mut evm_env, protocol_chain_id);
        (evm_env, hardfork)
    }

    /// Creates the database and environment for replaying a locally mined block.
    ///
    /// An empty block execution applies protocol-level pre-execution changes, such as the
    /// EIP-2935 parent hash system call, through the same network-specific executor used while
    /// mining.
    fn prepare_block_replay<'a>(
        &self,
        block: &Block,
        mined: &[MinedTransaction<N>],
        db: &'a dyn DatabaseRef,
    ) -> Result<(CacheDB<&'a dyn DatabaseRef>, EvmEnv, FoundryHardfork), BlockchainError> {
        let (evm_env, hardfork) = self.tx_replay_evm_env(block, mined);
        let mut cache_db = CacheDB::new(db);
        let inspector_tx_config = self.inspector_tx_config();
        let gas_config = self.pool_tx_gas_config(&evm_env);

        let executed = self.execute_with_block_executor(
            &cache_db,
            &evm_env,
            block.header.parent_hash,
            hardfork,
            block.header.parent_beacon_block_root,
            BlockExecutionKind::TransactionPrefix,
            &[],
            &gas_config,
            &inspector_tx_config,
            &|_, _| Ok(()),
        )?;
        cache_db.commit(&executed.state);

        Ok((cache_db, evm_env, hardfork))
    }

    /// Builds the block overlay after replaying the stored transaction prefix `[0, end)`.
    fn replay_mined_transaction_prefix<'a>(
        &self,
        block: &Block,
        mined: &[MinedTransaction<N>],
        parent_state: &'a StateDb,
        end: usize,
    ) -> Result<(CacheDB<&'a dyn DatabaseRef>, EvmEnv, FoundryHardfork), BlockchainError> {
        let (mut cache_db, evm_env, hardfork) =
            self.prepare_block_replay(block, mined, parent_state)?;
        let monad_context = self.active_monad_context_for_mined_block(block, mined)?;
        for (index, (transaction, mined)) in
            block.body.transactions[..end].iter().zip(mined).enumerate()
        {
            let pending = self.pending_mined_transaction(transaction.clone(), &mined.info)?;
            let mut inspector = self.build_replay_inspector(&mined.info);
            let transaction_context = monad_execution_context_at(monad_context.as_ref(), index);
            let executed = self.replay_envelope_with_inspector_ref_and_context(
                &cache_db,
                &evm_env,
                &mut inspector,
                &pending,
                EnvelopeExecution::replay(transaction_context, hardfork, &mined.info),
            )?;
            ensure_replay_matches_mined(&mined.info, &executed)?;
            commit_pending(&mut cache_db, &executed.state);
        }
        Ok((cache_db, evm_env, hardfork))
    }

    /// Returns the records of the transactions of the stored `block`.
    fn mined_block_transactions(
        &self,
        block: &Block,
    ) -> Result<Vec<MinedTransaction<N>>, BlockchainError> {
        self.blockchain
            .storage
            .read()
            .mined_block_transactions(block, block.header.hash_slow())
            .ok_or(BlockchainError::TransactionNotFound)
    }

    /// Builds [`AnvilInspector`] with the configured options.
    fn build_inspector(&self) -> AnvilInspector {
        let mut inspector = AnvilInspector::default();

        if self.print_logs {
            inspector = inspector.with_log_collector();
        }
        if self.print_traces {
            inspector = inspector.with_trace_printer();
        }

        inspector
    }

    /// Builds an inspector that replays the mined transaction `mined` along the path mining took.
    ///
    /// The log collector reverts console calls with malformed input, so replays install it
    /// whenever mining did. Dumps of older versions do not store this and use the node setting.
    fn build_replay_inspector(&self, mined: &TransactionInfo) -> AnvilInspector {
        let inspector = AnvilInspector::default();
        if mined.console_log.unwrap_or(self.print_logs) {
            inspector.with_log_collector()
        } else {
            inspector
        }
    }

    /// Returns a new block event stream that yields Notifications when a new block was added or
    /// when logs were removed from the canonical chain due to a reorg
    pub fn new_block_notifications(&self) -> ChainNotifications {
        let (tx, rx) = unbounded();
        self.new_block_listeners.lock().push(tx);
        trace!(target: "backed", "added new block listener");
        rx
    }

    /// Returns the number of new-block listeners. Closed listeners are pruned lazily on the next
    /// new block notification.
    pub fn new_block_listeners_count(&self) -> usize {
        self.new_block_listeners.lock().len()
    }

    /// Notifies all `new_block_listeners` about the new block
    fn notify_on_new_block(&self, header: Header, hash: B256) {
        self.notify_listeners(ChainNotification::Block(NewBlockNotification {
            hash,
            header: Arc::new(header),
        }));
    }

    /// Notifies all `new_block_listeners` about the logs that were removed from the canonical
    /// chain due to a reorg.
    fn notify_on_removed_logs(&self, logs: Vec<Log>) {
        self.notify_listeners(ChainNotification::RemovedLogs(Arc::new(logs)));
    }

    /// Sends the notification to all `new_block_listeners`.
    fn notify_listeners(&self, notification: ChainNotification) {
        // A send to a closed notification stream fails, which also removes its sender half from
        // the set.
        self.new_block_listeners
            .lock()
            .retain(|tx| tx.unbounded_send(notification.clone()).is_ok());
    }

    /// Returns the hardfork executing a block at `timestamp` when `hardfork` is configured.
    #[cfg_attr(not(feature = "base"), allow(unused_variables))]
    fn execution_hardfork_at(&self, hardfork: FoundryHardfork, timestamp: u64) -> FoundryHardfork {
        #[cfg(feature = "base")]
        if self.is_base() {
            let configured = match hardfork {
                FoundryHardfork::Base(upgrade) => upgrade,
                _ => BaseUpgrade::Azul,
            };
            let upgrade = if self.is_fork() {
                BaseUpgrade::from_chain_and_timestamp(self.chain_id().to(), timestamp)
                    .unwrap_or(configured)
            } else {
                configured
            };
            return FoundryHardfork::Base(upgrade);
        }
        hardfork
    }

    /// Returns the options configuring an EVM for `evm_env` at the active hardfork.
    fn evm_options(&self, evm_env: &EvmEnv) -> EvmOptions {
        self.evm_options_at(evm_env, self.hardfork())
    }

    /// Returns the options configuring an EVM for `evm_env` at `hardfork`.
    fn evm_options_at(&self, evm_env: &EvmEnv, hardfork: FoundryHardfork) -> EvmOptions {
        let timestamp = evm_env.block_env.timestamp.saturating_to();
        let hardfork = self.execution_hardfork_at(hardfork, timestamp);
        #[cfg(feature = "base")]
        let base_activation_admin = match hardfork {
            FoundryHardfork::Base(upgrade) => self.base_activation_admin().or_else(|| {
                ChainConfig::activation_admin_address_for_upgrade_by_chain_id(
                    evm_env.cfg_env.chain_id,
                    upgrade,
                )
            }),
            _ => None,
        };
        #[cfg(not(feature = "base"))]
        let base_activation_admin = None;
        EvmOptions {
            hardfork,
            celo_transfer: self.networks.is_celo(),
            precompile_factory: self.precompile_factory.clone(),
            cheats: Some(self.cheats.clone()),
            arbitrum_block_number: self.arbitrum_block_number(evm_env),
            bsc_p256: bsc_p256(self.protocol_chain_id_at(evm_env), timestamp),
            precompile_overrides: PrecompileOverrides::default(),
            fork_source_chain_id: self.get_fork().map(|fork| fork.chain_id()),
            base_activation_admin,
        }
    }

    /// Executes `tx` over `db` without committing it.
    fn execute_tx<I: AnyInspector>(
        &self,
        db: &dyn DatabaseRef,
        evm_env: &EvmEnv,
        opts: &EvmOptions,
        tx: &PreparedTx,
        context: &TxContext,
        inspector: &mut I,
    ) -> Result<Executed, BlockchainError> {
        with_evm_network!(self.networks.execution_network(), E => {
            crate::eth::backend::evm::execute::<E, I>(db, evm_env, opts, tx, context, inspector)
        })
    }

    /// Returns the evm2 precompile addresses active in `evm_env`.
    fn precompile_addresses(&self, evm_env: &EvmEnv) -> Result<Vec<Address>, BlockchainError> {
        let opts = self.evm_options(evm_env);
        let db = crate::eth::backend::db::EmptyDb;
        with_evm_network!(self.networks.execution_network(), E => {
            let evm = build_evm::<E>(&db, evm_env, &opts)?;
            Ok(evm.precompiles().addresses())
        })
    }

    /// Returns the precompile changes of `state_overrides` in `evm_env`: precompile moves, and
    /// precompiles replaced by code overrides. Other networks keep their precompiles.
    fn precompile_overrides(
        &self,
        state_overrides: Option<&StateOverride>,
        evm_env: &EvmEnv,
    ) -> Result<PrecompileOverrides, BlockchainError> {
        let mut moves = state_overrides
            .into_iter()
            .flatten()
            .filter_map(|(source, account)| {
                account.move_precompile_to.map(|destination| (*source, destination))
            })
            .collect::<Vec<_>>();
        moves.sort_unstable();
        if !self.networks.execution_network().is_ethereum() {
            if moves.is_empty() {
                return Ok(PrecompileOverrides::default());
            }
            return Err(simulate_rpc_error(
                -32000,
                "precompile moves are not supported on this network",
            ));
        }
        let code = state_overrides
            .into_iter()
            .flatten()
            .filter_map(|(address, account)| account.code.is_some().then_some(*address))
            .collect();
        if moves.is_empty() {
            return Ok(PrecompileOverrides { moves, code });
        }

        let precompile_addresses =
            self.precompile_addresses(evm_env)?.into_iter().collect::<HashSet<_>>();

        // Validate every source first so invalid-source errors take precedence over the more
        // specific move errors below.
        for (source, _) in &moves {
            if !precompile_addresses.contains(source) {
                return Err(simulate_rpc_error(
                    -32000,
                    format!("account {source} is not a precompile"),
                ));
            }
        }
        for (source, destination) in &moves {
            if source == destination {
                return Err(simulate_rpc_error(
                    -38022,
                    format!("cannot move precompile {source} to itself"),
                ));
            }
        }
        // As in geth, a precompile cannot move to an address that has its own override. Several
        // precompiles may move to the same destination; as `moves` is sorted by source, the
        // highest source is served there, like geth's in-order application.
        if let Some((_, destination)) = moves.iter().find(|(_, destination)| {
            state_overrides.is_some_and(|overrides| overrides.contains_key(destination))
        }) {
            return Err(simulate_rpc_error(
                -32000,
                format!("account {destination} is already overridden"),
            ));
        }

        Ok(PrecompileOverrides { moves, code })
    }

    /// Returns the precompile changes of a call's `state_overrides` on `block_env`.
    pub(crate) fn call_precompile_overrides(
        &self,
        state_overrides: Option<&StateOverride>,
        block_env: &BlockEnv,
    ) -> Result<PrecompileOverrides, BlockchainError> {
        let evm_env = EvmEnv::new(self.evm_env.read().cfg_env.clone(), block_env.clone());
        self.precompile_overrides(state_overrides, &evm_env)
    }

    /// Returns the network context of executing `tx` as the next transaction of `context`.
    ///
    /// `protocol_replay` marks `tx` as trusted mined history, whose protocol transactions replay.
    #[cfg_attr(not(feature = "monad"), allow(unused_variables))]
    fn tx_context(
        &self,
        context: Option<MonadExecutionContext<'_>>,
        tx: &PreparedTx,
        protocol_replay: bool,
    ) -> TxContext {
        #[cfg(feature = "monad")]
        if self.is_monad() {
            return TxContext {
                monad: monad::resolve_execution_context(context, tx, self.cheats()),
                monad_protocol_replay: protocol_replay,
            };
        }
        TxContext::default()
    }

    /// Executes a signed or impersonated envelope with optional Monad block context.
    fn transact_envelope_with_inspector_ref_and_context<I: AnyInspector>(
        &self,
        db: &dyn DatabaseRef,
        evm_env: &EvmEnv,
        inspector: &mut I,
        pending: &PendingTransaction<FoundryTxEnvelope>,
        monad_context: Option<MonadExecutionContext<'_>>,
    ) -> Result<Executed, BlockchainError> {
        self.replay_envelope_with_inspector_ref_and_context(
            db,
            evm_env,
            inspector,
            pending,
            EnvelopeExecution::transaction(monad_context, self.hardfork()),
        )
    }

    /// Replays a mined envelope through the active network's canonical entry point.
    fn replay_envelope_with_inspector_ref_and_context<I: AnyInspector>(
        &self,
        db: &dyn DatabaseRef,
        evm_env: &EvmEnv,
        inspector: &mut I,
        pending: &PendingTransaction<FoundryTxEnvelope>,
        execution: EnvelopeExecution<'_>,
    ) -> Result<Executed, BlockchainError> {
        let tx = PreparedTx::pending(pending);
        let mut opts = self.evm_options_at(evm_env, execution.hardfork);
        if let Some(mined) = execution.mined {
            // A mined transaction replays with the ecrecover overrides that it used.
            opts.cheats = Some(CheatsManager::with_recover_overrides(&mined.recover_overrides));
        }
        let context = self.tx_context(execution.monad_context, &tx, execution.mined.is_some());
        self.execute_tx(db, evm_env, &opts, &tx, &context, inspector)
    }

    /// Builds a block executor of family `N` over `db`.
    #[allow(clippy::too_many_arguments)]
    fn block_executor<'a, E: AnvilEvmNetwork>(
        &self,
        db: &'a dyn DatabaseRef,
        evm_env: &EvmEnv,
        opts: &EvmOptions,
        parent_hash: B256,
        transitions: Option<EthereumBlockTransitions>,
        inspector: AnvilInspector,
        max_blob_gas_per_block: u64,
    ) -> Result<AnvilBlockExecutor<'a, E>, BlockchainError> {
        // Execute the block on a copy of the ecrecover overrides, and record the ones that each
        // transaction uses, so its replays apply them.
        let cheats = self.cheats.recording();
        let evm = build_evm::<E>(
            db,
            evm_env,
            &EvmOptions { cheats: Some(cheats.clone()), ..opts.clone() },
        )?;
        let is_cancun = evm_env.cfg_env.spec >= SpecId::CANCUN;
        #[cfg_attr(not(any(feature = "base", feature = "optimism")), allow(unused_mut))]
        let mut executor =
            AnvilBlockExecutor::new(evm, inspector, parent_hash, is_cancun, transitions)
                .with_max_blob_gas_per_block(max_blob_gas_per_block)
                .with_cheats(cheats);
        #[cfg(any(feature = "base", feature = "optimism"))]
        {
            #[cfg(feature = "base")]
            let is_base = matches!(opts.hardfork, FoundryHardfork::Base(_));
            #[cfg(not(feature = "base"))]
            let is_base = false;
            if self.is_optimism() || is_base {
                executor = executor.with_deposit_hardfork(opts.hardfork);
            }
        }
        if matches!(
            opts.hardfork,
            FoundryHardfork::Ethereum(hardfork) if hardfork >= EthereumHardfork::Amsterdam
        ) {
            executor = executor.with_block_access_list();
        }
        Ok(executor)
    }

    /// Creates a block executor, runs pre-execution changes and executes pool transactions.
    #[allow(clippy::too_many_arguments, clippy::type_complexity)]
    fn execute_with_block_executor(
        &self,
        db: &dyn DatabaseRef,
        evm_env: &EvmEnv,
        parent_hash: B256,
        hardfork: FoundryHardfork,
        parent_beacon_block_root: Option<B256>,
        execution_kind: BlockExecutionKind,
        pool_transactions: &[Arc<PoolTransaction<FoundryTxEnvelope>>],
        gas_config: &PoolTxGasConfig,
        inspector_tx_config: &InspectorTxConfig,
        validator: &dyn Fn(
            &PoolTransaction<FoundryTxEnvelope>,
            &AccountInfo,
        ) -> Result<(), InvalidTransactionError>,
    ) -> Result<ExecutedBlock, BlockchainError> {
        let transitions = self.ethereum_block_transitions(
            evm_env,
            hardfork,
            parent_beacon_block_root,
            execution_kind,
        );
        if self.is_fork()
            && let Some(transitions) = &transitions
        {
            let (accounts, slots) = system_call_prefetch_keys(
                transitions,
                evm_env.block_env.number.saturating_to(),
                evm_env.block_env.timestamp.saturating_to(),
            );
            db.prefetch(&accounts, &slots);
        }
        let opts = self.evm_options_at(evm_env, hardfork);
        #[cfg(feature = "monad")]
        let mut monad_context =
            self.is_monad().then(|| self.monad_context_for_child_of(parent_hash)).transpose()?;
        with_evm_network!(self.networks.execution_network(), E => {
            let mut executor = self.block_executor::<E>(
                db,
                evm_env,
                &opts,
                parent_hash,
                transitions,
                self.build_inspector(),
                gas_config.max_blob_gas_per_block,
            )?;
            executor.apply_pre_execution_changes()?;
            // The Monad context recovers authorities with the overrides that the block executes
            // with.
            #[cfg(feature = "monad")]
            let cheats = executor.cheats().cloned().unwrap_or_default();
            #[cfg(feature = "monad")]
            let monad_context = std::cell::RefCell::new(monad_context.take());
            let pool = executor.execute_pool_transactions(
                pool_transactions,
                gas_config,
                inspector_tx_config,
                validator,
                &mut |_pool_tx| {
                    #[cfg(feature = "monad")]
                    if let Some(context) = monad_context.borrow_mut().as_mut() {
                        let tx = PreparedTx::pending(&_pool_tx.pending_transaction);
                        return TxContext {
                            monad: monad::resolve_execution_context(
                                Some(MonadExecutionContext::Next(context)),
                                &tx,
                                &cheats,
                            ),
                            // Only forced historical replays are trusted protocol history; pool
                            // admission keeps rejecting protocol envelopes.
                            monad_protocol_replay: _pool_tx.is_replay,
                        };
                    }
                    TxContext::default()
                },
                &mut || {
                    #[cfg(feature = "monad")]
                    if let Some(context) = monad_context.borrow_mut().as_mut() {
                        monad::rollback_transaction(context);
                    }
                },
            );
            let output = executor.inspector.take_deferred_output();
            let (result, state, bal) = executor.finish()?;
            Ok(ExecutedBlock { pool, result, state, bal, output })
        })
    }

    /// Applies Ethereum block-start transitions to a disposable simulation candidate.
    fn apply_simulation_pre_execution_changes<DB: DatabaseRef>(
        &self,
        db: &mut CacheDB<DB>,
        evm_env: &EvmEnv,
        precompile_overrides: &PrecompileOverrides,
        parent_hash: B256,
        transitions: EthereumBlockTransitions,
    ) -> Result<BalContext, BlockchainError> {
        let mut opts = self.evm_options(evm_env);
        opts.precompile_overrides = precompile_overrides.clone();
        let (state, bal) = {
            let mut executor = self.block_executor::<EthEvmNetwork>(
                &*db as &dyn DatabaseRef,
                evm_env,
                &opts,
                parent_hash,
                Some(transitions),
                AnvilInspector::default(),
                u64::MAX,
            )?;
            executor.apply_pre_execution_changes()?;
            let bal = std::mem::take(&mut executor.evm.overlay_db_mut().bal_context);
            (executor.state, bal)
        };
        db.commit(&state);
        Ok(bal)
    }

    /// Applies Ethereum post-block transitions to a disposable simulation candidate.
    fn apply_simulation_post_execution_changes<DB: DatabaseRef>(
        &self,
        db: &mut CacheDB<DB>,
        evm_env: &EvmEnv,
        precompile_overrides: &PrecompileOverrides,
        transitions: EthereumBlockTransitions,
        receipts: &[FoundryReceiptEnvelope],
        bal: BalContext,
    ) -> Result<(alloy_eips::eip7685::Requests, Option<BlockAccessList>), BlockchainError> {
        let mut opts = self.evm_options(evm_env);
        opts.precompile_overrides = precompile_overrides.clone();
        let (result, state, bal) = {
            let mut executor = self.block_executor::<EthEvmNetwork>(
                &*db as &dyn DatabaseRef,
                evm_env,
                &opts,
                B256::ZERO,
                Some(transitions),
                AnvilInspector::default(),
                u64::MAX,
            )?;
            executor.evm.overlay_db_mut().bal_context = bal;
            executor.receipts = receipts.to_vec();
            executor.finish()?
        };
        db.commit(&state);
        Ok((result.requests, bal))
    }

    fn arbitrum_block_number(&self, evm_env: &EvmEnv) -> Option<u64> {
        if !arbitrum::is_arbitrum_chain(self.protocol_chain_id_at(evm_env)) {
            return None;
        }

        let env_block = evm_env.block_env.number;
        Some(
            self.get_fork()
                .map_or_else(|| env_block.saturating_to(), |fork| fork.rpc_block_number(env_block)),
        )
    }

    fn tempo_proof_states(&self) -> Option<Arc<RwLock<InMemoryBlockStates>>> {
        self.blockchain.storage.read().tempo.as_ref().map(|tempo| Arc::clone(&tempo.proof_states))
    }
}

impl<N: Network> Backend<N>
where
    N::ReceiptEnvelope: TxReceipt<Log = alloy_primitives::Log>,
{
    /// Signs `tx` with the placeholder signature of the impersonated `sender`.
    ///
    /// A Tempo transaction from a configurable account, whose root key is retired, carries
    /// placeholder owner approvals of the configuration its commitment names.
    pub async fn impersonated_transaction(
        &self,
        tx: FoundryTypedTx,
        sender: Address,
    ) -> Result<FoundryTxEnvelope, BlockchainError> {
        if let FoundryTypedTx::Tempo(tempo) = &tx {
            self.prefetch_impersonated_configurable_accounts([Some(sender)]).await;
            if let Some(signature) =
                self.impersonated_configurable_account_signature(&**self.db.read().await, sender)?
            {
                let signature = TempoSignature::ConfigurableAccount(signature);
                return Ok(FoundryTxEnvelope::Tempo(tempo.clone().into_signed(signature)));
            }
        }
        Ok(tx.into_impersonated())
    }

    /// Looks up on the forked chain the configurations of the impersonated configurable accounts
    /// among `senders`, ahead of simulating their requests, so that the simulation does not scan
    /// the forked chain while it holds the database.
    ///
    /// Failures are left for the simulation to report, since a request with its own witness or
    /// key does not need the configuration.
    pub(crate) async fn prefetch_impersonated_configurable_accounts(
        &self,
        senders: impl IntoIterator<Item = Option<Address>>,
    ) {
        let Some(fork) = self.get_fork() else { return };
        for sender in senders.into_iter().flatten() {
            if !self.cheats.is_impersonated(sender) {
                continue;
            }
            let commitment = self.configurable_account_commitment(&**self.db.read().await, sender);
            if let Ok(Some(commitment)) = commitment
                && self.configurable_account_config(sender, commitment).is_none()
                && let Err(error) = fork.configurable_account_config(sender, commitment).await
            {
                debug!(target: "backend", %sender, %error, "failed to prefetch configurable account configuration");
            }
        }
    }

    /// Returns the placeholder owner quorum that the impersonated configurable account `account`
    /// signs with in `state`, or `None` when it has no configuration commitment.
    ///
    /// The configuration the commitment names is recovered from the configuration events in this
    /// node's blocks or, on a fork, from the latest one at or before the fork block.
    fn impersonated_configurable_account_signature(
        &self,
        state: &dyn DatabaseRef,
        account: Address,
    ) -> Result<Option<ConfigurableAccountSignature>, BlockchainError> {
        let Some(commitment) = self.configurable_account_commitment(state, account)? else {
            return Ok(None);
        };
        let config = match self.configurable_account_config(account, commitment) {
            Some(config) => config,
            None => {
                let missing = format!(
                    "cannot impersonate configurable account {account}: no configuration event in \
                     this node's blocks matches its commitment {commitment}"
                );
                let Some(fork) = self.get_fork() else {
                    return Err(BlockchainError::Message(missing));
                };
                // Callers prefetch the configuration before they take the database, so this only
                // scans the forked chain when that failed or the state's commitment differs. Fork
                // state reads already block here.
                tokio::task::block_in_place(|| {
                    tokio::runtime::Handle::current()
                        .block_on(fork.configurable_account_config(account, commitment))
                })
                .map_err(|err| {
                    BlockchainError::Message(format!(
                        "{missing}, and the forked chain up to block {} does not give it: {err:#}",
                        fork.block_number()
                    ))
                })?
            }
        };
        placeholder_configurable_account_signature(account, &config).map(Some)
    }

    /// Returns the configuration commitment of the Tempo account `account` in `state`, or `None`
    /// when it has none.
    fn configurable_account_commitment(
        &self,
        state: &dyn DatabaseRef,
        account: Address,
    ) -> Result<Option<B256>, BlockchainError> {
        if !self.is_tempo() {
            return Ok(None);
        }
        let Some(info) = state.basic_ref(account)? else { return Ok(None) };
        let commitment = account_config_commitment(&info, self.tempo_hardfork())
            .map_err(|err| BlockchainError::Message(err.to_string()))?;
        Ok((!commitment.is_zero()).then_some(commitment))
    }

    /// Returns the configuration of `account` that `commitment` names, from the
    /// `ConfigurableAccountConfigUpdated` and `AccountUpgraded` events in this node's blocks.
    fn configurable_account_config(
        &self,
        account: Address,
        commitment: B256,
    ) -> Option<ConfigurableAccountConfig> {
        let filter = Filter::new()
            .address(CONFIGURABLE_ACCOUNT_ADDRESS)
            .event_signature(vec![
                IConfigurableAccount::ConfigurableAccountConfigUpdated::SIGNATURE_HASH,
                IConfigurableAccount::AccountUpgraded::SIGNATURE_HASH,
            ])
            .topic1(account.into_word());
        let storage = self.blockchain.storage.read();
        let mut logs = Vec::new();
        for number in storage.genesis_number..=storage.best_number {
            if let Some(hash) = storage.hashes.get(&number)
                && let Some(block) = storage.blocks.get(hash)
            {
                Self::mined_logs_for_block(&storage, &filter, block, *hash, &mut logs);
            }
        }
        logs.iter().find_map(|log| {
            config_from_log(log)
                .ok()
                .flatten()
                .filter(|config| config.commitment().is_ok_and(|config| config == commitment))
        })
    }
}

impl<N: Network> Backend<N>
where
    Self: TransactionValidator<FoundryTxEnvelope>,
    N: Network<TxEnvelope = FoundryTxEnvelope, ReceiptEnvelope = FoundryReceiptEnvelope>,
{
    /// Returns the account used to sponsor Tempo fee-payer requests handled by this node.
    ///
    /// Returns `None` on non-Tempo networks.
    pub async fn tempo_fee_payer(&self) -> Option<Address> {
        if !self.is_tempo() {
            return None;
        }
        self.node_config.read().await.tempo_fee_payer_address()
    }

    /// Returns the fee token Tempo charges `fee_payer` for a transaction that names none and
    /// costs at most `max_fee`.
    ///
    /// This is the payer's preference stored in the fee manager. Without one, from T13 it is the
    /// first fallback fee token whose balance covers `max_fee`, or else the one the payer holds
    /// the most of, so validation reports the shortfall the protocol would. Before T13, or for a
    /// zero `max_fee`, it is PathUSD. A failed lookup reads as no preference or a zero balance.
    pub async fn tempo_fee_payer_token(
        &self,
        fee_payer: Address,
        max_fee: U256,
    ) -> Result<Address, BlockchainError> {
        let preferred = self
            .tempo_view_call(
                TIP_FEE_MANAGER_ADDRESS,
                IFeeManager::userTokensCall { user: fee_payer },
            )
            .await?
            .unwrap_or_default();
        if !preferred.is_zero() {
            return Ok(preferred);
        }

        let hardfork = self.tempo_hardfork();
        if !hardfork.is_t13() || max_fee.is_zero() {
            return Ok(DEFAULT_FEE_TOKEN);
        }

        let (mut richest, mut highest_balance) = (DEFAULT_FEE_TOKEN, U256::ZERO);
        for &token in hardfork.fallback_fee_tokens() {
            // A token missing from this chain's genesis, like OUSD on a devnet, reads as a zero
            // balance.
            let balance = self
                .tempo_view_call(token, ITIP20::balanceOfCall { account: fee_payer })
                .await?
                .unwrap_or_default();
            if balance >= max_fee {
                return Ok(token);
            }
            if balance > highest_balance {
                (richest, highest_balance) = (token, balance);
            }
        }
        Ok(richest)
    }

    /// Calls `to` with `call` on the latest state, returning `None` if it does not return or its
    /// output does not decode.
    async fn tempo_view_call<C: SolCall>(
        &self,
        to: Address,
        call: C,
    ) -> Result<Option<C::Return>, BlockchainError> {
        let request = WithOtherFields::new(TransactionRequest {
            from: Some(Address::ZERO),
            to: Some(TxKind::Call(to)),
            input: call.abi_encode().into(),
            ..Default::default()
        });
        let outcome = self.call(request, FeeDetails::zero(), None, Default::default()).await?;
        if outcome.exit != InstrStop::Return {
            return Ok(None);
        }
        Ok(C::abi_decode_returns(&outcome.output).ok())
    }
}

impl Backend<FoundryNetwork> {
    pub fn get_blob_by_tx_hash(&self, hash: B256) -> Result<Option<Vec<alloy_consensus::Blob>>> {
        let storage = self.blockchain.storage.read();
        Ok(storage.transactions.get(&hash).and_then(|mined| {
            storage
                .blocks
                .get(&mined.block_hash)?
                .body
                .transactions
                .get(mined.info.transaction_index as usize)?
                .as_ref()
                .sidecar()
                .map(|sidecar| sidecar.sidecar.blobs().to_vec())
        }))
    }

    /// Sets the fee token for a user address (Tempo-only).
    pub async fn set_fee_token(&self, user: Address, token: Address) -> DatabaseResult<()> {
        self.with_tempo_storage(|| {
            let mut fee_manager = TipFeeManager::new();
            fee_manager
                .set_user_token(user, IFeeManager::setUserTokenCall { token })
                .map_err(tempo_db_err)
        })
        .await
    }

    /// Sets the fee token for a validator address (Tempo-only).
    pub async fn set_validator_fee_token(
        &self,
        validator: Address,
        token: Address,
    ) -> DatabaseResult<()> {
        self.with_tempo_storage(|| {
            let mut fee_manager = TipFeeManager::new();
            // Use Address::ZERO as beneficiary so the check `sender != beneficiary` passes
            fee_manager
                .set_validator_token(
                    validator,
                    IFeeManager::setValidatorTokenCall { token },
                    Address::ZERO,
                )
                .map_err(tempo_db_err)
        })
        .await
    }

    /// Mints FeeAMM liquidity for a token pair (Tempo-only).
    pub async fn set_fee_amm_liquidity(
        &self,
        user_token: Address,
        validator_token: Address,
        amount: U256,
    ) -> DatabaseResult<()> {
        // T3+ rejects minting to the zero address.
        let admin = Address::repeat_byte(0x11);
        self.with_tempo_storage(|| {
            // Mint the required tokens to admin so it can provide liquidity.
            // grant_role_internal bypasses the caller check, matching genesis seeding.
            for &token_address in &[user_token, validator_token] {
                let mut token = TIP20Token::from_address(token_address).map_err(tempo_db_err)?;
                token
                    .grant_role_internal(admin, TIP20Token::issuer_role())
                    .map_err(tempo_db_err)?;
                token.mint(admin, ITIP20::mintCall { to: admin, amount }).map_err(tempo_db_err)?;
            }
            let mut fee_manager = TipFeeManager::new();
            fee_manager
                .mint(admin, user_token, validator_token, amount, admin)
                .map_err(tempo_db_err)?;
            Ok(())
        })
        .await
    }

    /// Sets an account's balance for a deployed TIP-20 token (Tempo-only).
    pub async fn set_tip20_balance(
        &self,
        address: Address,
        token_address: Address,
        balance: U256,
    ) -> DatabaseResult<()> {
        if self.try_set_tip20_balance(address, token_address, balance).await? {
            return Ok(());
        }

        Err(tempo_db_err(format!("address {token_address} is not a deployed TIP-20 token")))
    }

    /// Sets an account's balance if the address is a deployed TIP-20 token (Tempo-only).
    pub async fn try_set_tip20_balance(
        &self,
        address: Address,
        token_address: Address,
        balance: U256,
    ) -> DatabaseResult<bool> {
        self.with_tempo_storage(|| {
            if !TIP20Factory::new().is_tip20(token_address).map_err(tempo_db_err)? {
                return Ok(false);
            }

            let mut token = TIP20Token::from_address(token_address).map_err(tempo_db_err)?;
            token.balances[address].write(balance).map_err(tempo_db_err)?;
            Ok(true)
        })
        .await
    }

    /// Sets an allowance if the address is a deployed TIP-20 token (Tempo-only).
    pub async fn try_set_tip20_allowance(
        &self,
        owner: Address,
        spender: Address,
        token_address: Address,
        amount: U256,
    ) -> DatabaseResult<bool> {
        self.with_tempo_storage(|| {
            if !TIP20Factory::new().is_tip20(token_address).map_err(tempo_db_err)? {
                return Ok(false);
            }

            let mut token = TIP20Token::from_address(token_address).map_err(tempo_db_err)?;
            token.allowances[owner][spender].write(amount).map_err(tempo_db_err)?;
            Ok(true)
        })
        .await
    }

    /// Mints the testnet faucet tokens to `address`, like `tempo_fundAddress` (Tempo-only).
    pub async fn fund_tempo_faucet_account(&self, address: Address) -> DatabaseResult<()> {
        self.with_tempo_storage(|| {
            crate::eth::backend::tempo::fund_faucet_account(address).map_err(tempo_db_err)
        })
        .await
    }

    /// Creates a native TIP-20 at the requested address with optional initial minting.
    pub async fn create_tempo_token(
        &self,
        request: TempoCreateTokenRequest,
    ) -> Result<Address, BlockchainError> {
        // Read the context under the database guard so a reset cannot replace it in between.
        let mut db = self.db.write().await;
        let hardfork = self.hardfork();
        let env = self.evm_env.read().clone();
        crate::eth::backend::tempo::with_tempo_storage(&mut **db, &env, hardfork, || {
            crate::eth::backend::tempo::create_token(&request).map_err(|error| {
                match error.into_precompile_result() {
                    Err(PrecompileError::Revert(data)) => {
                        InvalidTransactionError::Revert(Some(data)).into()
                    }
                    Err(error) => BlockchainError::Internal(error.to_string()),
                    Ok(output) => InvalidTransactionError::Revert(Some(output.into_bytes())).into(),
                }
            })
        })
    }

    /// Runs `f` inside a Tempo storage context initialized from the current state and writes
    /// its changes back (Tempo-only).
    async fn with_tempo_storage<R>(
        &self,
        f: impl FnOnce() -> Result<R, DatabaseError>,
    ) -> Result<R, DatabaseError> {
        // Read the context under the database guard so a reset cannot replace it in between.
        let mut db = self.db.write().await;
        let hardfork = self.hardfork();
        let env = self.evm_env.read().clone();
        crate::eth::backend::tempo::with_tempo_storage(&mut **db, &env, hardfork, || {
            f().map_err(Into::into)
        })
        .map_err(|error| match error {
            BlockchainError::DatabaseError(error) => error,
            error => tempo_db_err(error),
        })
    }
}

/// Returns the genesis environment Tempo precompiles are initialized in.
fn tempo_genesis_env(chain_id: u64, timestamp: u64, hardfork: TempoHardfork) -> EvmEnv {
    EvmEnv {
        cfg_env: CfgEnv {
            chain_id,
            spec: FoundryHardfork::from(hardfork).into(),
            ..Default::default()
        },
        block_env: BlockEnv { timestamp: U256::from(timestamp), ..Default::default() },
    }
}

/// Converts a Tempo error into an anvil [`DatabaseError`].
fn tempo_db_err<E: std::fmt::Display>(e: E) -> DatabaseError {
    DatabaseError::AnyRequest(Arc::new(eyre::eyre!("{e}")))
}

/// Get max nonce from transaction pool by address.
fn get_pool_transactions_nonce(
    pool_transactions: &[Arc<PoolTransaction<FoundryTxEnvelope>>],
    address: Address,
) -> Option<u64> {
    if let Some(highest_nonce) = pool_transactions
        .iter()
        .filter(|tx| {
            *tx.pending_transaction.sender() == address
                && !tx.pending_transaction.transaction.as_ref().has_nonzero_tempo_nonce_key()
        })
        .map(|tx| tx.pending_transaction.nonce())
        .max()
    {
        let tx_count = highest_nonce.saturating_add(1);
        return Some(tx_count);
    }
    None
}

/// Replaces the cached hash of a [`Signed`] transaction, preserving the inner tx and signature.
fn rehash<T>(signed: Signed<T>, hash: B256) -> Signed<T>
where
    T: alloy_consensus::transaction::RlpEcdsaEncodableTx,
{
    let (t, sig, _) = signed.into_parts();
    Signed::new_unchecked(t, sig, hash)
}

fn build_rpc_transaction(
    envelope: AnyTxEnvelope,
    from: Address,
    block: Option<(&Block, B256)>,
    info: Option<&TransactionInfo>,
    effective_gas_price: Option<u128>,
) -> AnyRpcTransaction {
    let tx = Transaction {
        inner: Recovered::new_unchecked(envelope, from),
        block_hash: block.map(|(_, hash)| hash),
        block_number: block.map(|(block, _)| block.header.number()),
        transaction_index: info.map(|info| info.transaction_index),
        effective_gas_price,
        block_timestamp: block.map(|(block, _)| block.header.timestamp()),
    };
    AnyRpcTransaction::from(WithOtherFields::new(tx))
}

/// Creates a `AnyRpcTransaction` as it's expected for the `eth` RPC api from storage data
pub fn transaction_build(
    tx_hash: Option<B256>,
    eth_transaction: MaybeImpersonatedTransaction<FoundryTxEnvelope>,
    block: Option<&Block>,
    info: Option<TransactionInfo>,
    base_fee: Option<u64>,
) -> AnyRpcTransaction {
    transaction_build_with_block_hash(
        tx_hash,
        eth_transaction,
        block.map(|block| (block, block.header.hash_slow())),
        info.as_ref(),
        base_fee,
    )
}

/// Same as [`transaction_build`], but borrows the transaction info and takes the block together
/// with its known hash.
pub(crate) fn transaction_build_with_block_hash(
    tx_hash: Option<B256>,
    eth_transaction: MaybeImpersonatedTransaction<FoundryTxEnvelope>,
    block: Option<(&Block, B256)>,
    info: Option<&TransactionInfo>,
    base_fee: Option<u64>,
) -> AnyRpcTransaction {
    let mined_from = info.map(|info| info.from);

    #[cfg(any(feature = "base", feature = "optimism"))]
    if let FoundryTxEnvelope::Deposit(deposit_tx) = eth_transaction.as_ref() {
        let dep_tx = deposit_tx;

        let ser = serde_json::to_value(dep_tx).expect("could not serialize TxDeposit");
        let maybe_deposit_fields = OtherFields::try_from(ser);

        match maybe_deposit_fields {
            Ok(mut fields) => {
                fields.remove("hash");
                fields.remove("from");
                // Add zeroed signature fields for backwards compatibility
                // https://specs.optimism.io/protocol/deposits.html#the-deposited-transaction-type
                fields.insert("v".to_string(), serde_json::to_value("0x0").unwrap());
                fields.insert("r".to_string(), serde_json::to_value(B256::ZERO).unwrap());
                fields.insert(String::from("s"), serde_json::to_value(B256::ZERO).unwrap());
                fields.insert(String::from("nonce"), serde_json::to_value("0x0").unwrap());

                let inner = UnknownTypedTransaction::new(AnyTxType(DEPOSIT_TX_TYPE_ID), fields);

                let envelope = AnyTxEnvelope::Unknown(UnknownTxEnvelope {
                    hash: tx_hash.unwrap_or_else(|| eth_transaction.hash()),
                    inner,
                });

                return build_rpc_transaction(
                    envelope,
                    mined_from.unwrap_or(deposit_tx.from),
                    block,
                    info,
                    None,
                );
            }
            Err(_) => {
                error!(target: "backend", "failed to serialize deposit transaction");
            }
        }
    }

    #[cfg(feature = "base")]
    if let FoundryTxEnvelope::Eip8130(eip8130_tx) = eth_transaction.as_ref() {
        let from = mined_from.unwrap_or_else(|| eth_transaction.recover().unwrap_or_default());
        let rpc_tx = BaseRpcTransaction::from_transaction(
            Recovered::new_unchecked(BaseTxEnvelope::Base(eip8130_tx.clone()), from),
            BaseTransactionInfo::default(),
        );
        let mut fields = OtherFields::try_from(
            serde_json::to_value(rpc_tx)
                .expect("could not serialize canonical EIP-8130 transaction"),
        )
        .expect("EIP-8130 transaction must serialize to an object");
        for key in [
            "hash",
            "type",
            "from",
            "blockHash",
            "blockNumber",
            "transactionIndex",
            "effectiveGasPrice",
        ] {
            fields.remove(key);
        }
        let envelope = AnyTxEnvelope::Unknown(UnknownTxEnvelope {
            hash: eth_transaction.hash(),
            inner: UnknownTypedTransaction::new(
                AnyTxType(base_common_consensus::BASE_TX_TYPE_ID),
                fields,
            ),
        });
        return build_rpc_transaction(envelope, from, block, info, None);
    }

    if let FoundryTxEnvelope::Celo(tx) = eth_transaction.as_ref() {
        let mut fields =
            OtherFields::try_from(serde_json::to_value(tx).expect("valid CIP-64 transaction"))
                .expect("CIP-64 transaction serializes to an object");
        fields.remove("hash");
        let envelope = AnyTxEnvelope::Unknown(UnknownTxEnvelope {
            hash: tx_hash.unwrap_or_else(|| eth_transaction.hash()),
            inner: UnknownTypedTransaction::new(
                AnyTxType(foundry_primitives::CIP64_TX_TYPE),
                fields,
            ),
        });
        let from = mined_from.unwrap_or_else(|| eth_transaction.recover().unwrap_or_default());
        let effective_gas_price = block.map(|_| eth_transaction.effective_gas_price(base_fee));
        return build_rpc_transaction(envelope, from, block, info, effective_gas_price);
    }
    if let FoundryTxEnvelope::Tempo(tempo_tx) = eth_transaction.as_ref() {
        let from = mined_from.unwrap_or_else(|| eth_transaction.recover().unwrap_or_default());
        let ser = serde_json::to_value(tempo_tx).expect("could not serialize Tempo transaction");
        let maybe_tempo_fields = OtherFields::try_from(ser);

        match maybe_tempo_fields {
            Ok(mut fields) => {
                fields.remove("hash");
                let inner = UnknownTypedTransaction::new(AnyTxType(TEMPO_TX_TYPE_ID), fields);

                let envelope = AnyTxEnvelope::Unknown(UnknownTxEnvelope {
                    hash: tx_hash.unwrap_or_else(|| eth_transaction.hash()),
                    inner,
                });

                return build_rpc_transaction(envelope, from, block, info, None);
            }
            Err(_) => {
                error!(target: "backend", "failed to serialize tempo transaction");
            }
        }
    }

    let from = mined_from.unwrap_or_else(|| eth_transaction.recover().unwrap_or_default());
    let effective_gas_price = eth_transaction.effective_gas_price(base_fee);

    // if a specific hash was provided we update the transaction's hash
    // This is important for impersonated transactions since they all use the
    // `BYPASS_SIGNATURE` which would result in different hashes
    // Note: for impersonated transactions this only concerns pending transactions because
    // there's no `info` yet.
    let hash = tx_hash.unwrap_or_else(|| eth_transaction.hash());

    let eth_envelope = FoundryTxEnvelope::from(eth_transaction)
        .try_into_eth()
        .expect("non-standard transactions are handled above");

    let envelope = match eth_envelope {
        TxEnvelope::Legacy(s) => AnyTxEnvelope::Ethereum(TxEnvelope::Legacy(rehash(s, hash))),
        TxEnvelope::Eip1559(s) => AnyTxEnvelope::Ethereum(TxEnvelope::Eip1559(rehash(s, hash))),
        TxEnvelope::Eip2930(s) => AnyTxEnvelope::Ethereum(TxEnvelope::Eip2930(rehash(s, hash))),
        TxEnvelope::Eip4844(s) => {
            let s = if block.is_some() { s.map(TxEip4844Variant::drop_sidecar) } else { s };
            AnyTxEnvelope::Ethereum(TxEnvelope::Eip4844(rehash(s, hash)))
        }
        TxEnvelope::Eip7702(s) => AnyTxEnvelope::Ethereum(TxEnvelope::Eip7702(rehash(s, hash))),
    };

    build_rpc_transaction(envelope, from, block, info, Some(effective_gas_price))
}

/// Prove a storage key's existence or nonexistence in the account's storage trie.
///
/// `storage_key` is the hash of the desired storage key, meaning
/// this will only work correctly under a secure trie.
/// `storage_key` == keccak(key)
pub fn prove_storage(
    storage: &alloy_primitives::map::U256Map<U256>,
    keys: &[B256],
) -> (B256, Vec<Vec<Bytes>>) {
    let keys: Vec<_> = keys.iter().map(|key| Nibbles::unpack(keccak256(key))).collect();

    let mut builder = HashBuilder::default().with_proof_retainer(ProofRetainer::new(keys.clone()));

    for (key, value) in trie_storage(storage) {
        builder.add_leaf(key, &value);
    }

    let root = builder.root();

    let mut proofs = Vec::new();
    let all_proof_nodes = builder.take_proof_nodes();

    for proof_key in keys {
        // Iterate over all proof nodes and find the matching ones.
        // The filtered results are guaranteed to be in order.
        let matching_proof_nodes =
            all_proof_nodes.matching_nodes_sorted(&proof_key).into_iter().map(|(_, node)| node);
        proofs.push(matching_proof_nodes.collect());
    }

    (root, proofs)
}

/// Returns every account of a state that [`Backend::with_database_at`] provides.
///
/// The pending state only holds the accounts the pending block touched on top of the head state,
/// so it is merged with the head state.
fn full_accounts(
    db: &dyn MaybeFullDatabase,
    pending: bool,
) -> Result<Cow<'_, AddressMap<DbAccount>>, BlockchainError> {
    let accounts = if pending {
        db.maybe_full_db().map(Cow::Owned)
    } else {
        db.maybe_as_full_db().map(Cow::Borrowed)
    };
    accounts.ok_or(BlockchainError::DataUnavailable)
}

/// Builds an account and storage proof from one fixed local account set.
fn prove_account(db: &AddressMap<DbAccount>, address: Address, keys: &[B256]) -> AccountProof {
    let mut builder = HashBuilder::default()
        .with_proof_retainer(ProofRetainer::new(vec![Nibbles::unpack(keccak256(address))]));

    for (key, account) in trie_accounts(db) {
        builder.add_leaf(key, &account);
    }

    let _ = builder.root();

    let proof =
        builder.take_proof_nodes().into_nodes_sorted().into_iter().map(|(_, v)| v).collect();

    // An account that is not in the state trie has zero code and storage hashes, and its storage
    // entries have empty proofs.
    let Some(account) =
        db.get(&address).filter(|account| account.account_state != AccountState::NotExisting)
    else {
        return AccountProof {
            address,
            account_proof: proof,
            storage_proof: keys
                .iter()
                .map(|&key| StorageProof { key: JsonStorageKey::Hash(key), ..Default::default() })
                .collect(),
            ..Default::default()
        };
    };

    let (storage_hash, storage_proofs) = prove_storage(&account.storage, keys);

    AccountProof {
        address,
        balance: account.info.balance,
        nonce: account.info.nonce,
        code_hash: account.info.code_hash,
        storage_hash,
        account_proof: proof,
        storage_proof: keys
            .iter()
            .copied()
            .zip(storage_proofs)
            .map(|(key, proof)| {
                let storage_key: U256 = key.into();
                let value = account.storage.get(&storage_key).copied().unwrap_or_default();
                StorageProof { key: JsonStorageKey::Hash(key), value, proof }
            })
            .collect(),
    }
}

pub fn is_arbitrum(chain_id: u64) -> bool {
    if let Ok(chain) = NamedChain::try_from(chain_id) {
        return chain.is_arbitrum();
    }
    false
}

fn simulate_rpc_error(code: i64, message: impl Into<String>) -> BlockchainError {
    BlockchainError::RpcError(RpcError {
        code: ErrorCode::from(code),
        message: message.into().into(),
        data: None,
    })
}

fn previously_deleted_accounts(
    accounts: &AddressMap<DbAccount>,
    addresses: impl IntoIterator<Item = Address>,
) -> Vec<Address> {
    addresses
        .into_iter()
        .filter(|address| {
            accounts
                .get(address)
                .is_some_and(|account| account.account_state == AccountState::NotExisting)
        })
        .collect()
}

fn preserve_deleted_storage(
    accounts: &mut AddressMap<DbAccount>,
    previously_deleted: Vec<Address>,
) {
    for address in previously_deleted {
        if let Some(account) = accounts.get_mut(&address)
            && account.account_state != AccountState::NotExisting
        {
            account.account_state = AccountState::StorageCleared;
        }
    }
}

fn simulate_transaction_error(error: InvalidTransactionError) -> BlockchainError {
    let code = match &error {
        InvalidTransactionError::NonceTooLow => -38010,
        InvalidTransactionError::NonceTooHigh => -38011,
        InvalidTransactionError::NonceMaxValue => -32603,
        InvalidTransactionError::FeeCapTooLow => -38012,
        InvalidTransactionError::GasTooLow | InvalidTransactionError::GasTooHigh(_) => -38013,
        InvalidTransactionError::InsufficientFunds
        | InvalidTransactionError::InsufficientFundsForTransfer => -38014,
        _ => return BlockchainError::InvalidTransaction(error),
    };

    simulate_rpc_error(code, format!("err: {error}"))
}

pub(in crate::eth) fn sanitize_simulation_blocks<T>(
    blocks: Vec<SimBlock<T>>,
    base_number: u64,
    base_timestamp: u64,
    block_interval: u64,
) -> Result<Vec<SimBlock<T>>, BlockchainError> {
    let block_interval = block_interval.max(1);
    let mut sanitized = Vec::with_capacity(blocks.len());
    let mut previous_number = base_number;
    let mut previous_timestamp = base_timestamp;

    for mut block in blocks {
        let mut overrides = block.block_overrides.take().unwrap_or_default();
        let default_number = previous_number.checked_add(1).ok_or_else(|| {
            simulate_rpc_error(-38020, "block number overflow while constructing sequence")
        })?;
        let number =
            overrides.number.map(|number| number.saturating_to()).unwrap_or(default_number);

        if number <= previous_number {
            return Err(simulate_rpc_error(
                -38020,
                format!("block numbers must be in order: {number} <= {previous_number}"),
            ));
        }

        let gap = number - previous_number - 1;
        let remaining = MAX_SIMULATE_BLOCKS as usize - sanitized.len();
        if gap as usize >= remaining {
            return Err(simulate_rpc_error(-38026, "too many blocks"));
        }

        for offset in 0..gap {
            let timestamp = previous_timestamp.checked_add(block_interval).ok_or_else(|| {
                simulate_rpc_error(-38021, "block timestamp overflow while filling number gap")
            })?;
            sanitized.push(SimBlock {
                block_overrides: Some(BlockOverrides {
                    number: Some(U256::from(default_number + offset)),
                    time: Some(timestamp),
                    ..Default::default()
                }),
                state_overrides: None,
                calls: Vec::new(),
            });
            previous_timestamp = timestamp;
        }

        let timestamp = match overrides.time {
            Some(timestamp) => timestamp,
            None => previous_timestamp.checked_add(block_interval).ok_or_else(|| {
                simulate_rpc_error(-38021, "block timestamp overflow while constructing sequence")
            })?,
        };
        if timestamp <= previous_timestamp {
            return Err(simulate_rpc_error(
                -38021,
                format!("block timestamps must be in order: {timestamp} <= {previous_timestamp}"),
            ));
        }

        overrides.number = Some(U256::from(number));
        overrides.time = Some(timestamp);
        block.block_overrides = Some(overrides);
        sanitized.push(block);
        previous_number = number;
        previous_timestamp = timestamp;
    }

    Ok(sanitized)
}

fn arbitrum_replay_block_number(block: &AnyRpcBlock) -> U256 {
    block
        .other
        .get("l1BlockNumber")
        .cloned()
        .and_then(|number| serde_json::from_value(number).ok())
        .unwrap_or_else(|| U256::from(block.header().number()))
}

/// Creates an Ethereum-shaped genesis header from the EVM environment.
fn genesis_header(
    evm_env: &EvmEnv,
    base_fee: Option<u64>,
    timestamp: u64,
    genesis_number: u64,
) -> Header {
    let spec_id = *evm_env.spec_id();
    Header {
        timestamp,
        base_fee_per_gas: base_fee,
        gas_limit: evm_env.block_env.gas_limit,
        beneficiary: evm_env.block_env.beneficiary,
        difficulty: evm_env.block_env.difficulty,
        blob_gas_used: evm_env.block_env.blob_excess_gas_and_price.as_ref().map(|_| 0),
        excess_blob_gas: evm_env.block_env.blob_excess_gas(),
        number: genesis_number,
        parent_beacon_block_root: (spec_id >= SpecId::CANCUN).then_some(Default::default()),
        withdrawals_root: (spec_id >= SpecId::SHANGHAI).then_some(EMPTY_WITHDRAWALS),
        requests_hash: (spec_id >= SpecId::PRAGUE).then_some(EMPTY_REQUESTS_HASH),
        ..Default::default()
    }
}

/// Creates an Ethereum header from a `genesis.json` configuration.
fn genesis_json_header(genesis: &Genesis, hardfork: FoundryHardfork) -> Header {
    let number = genesis.number.unwrap_or_default();
    let timestamp = genesis.timestamp;
    let is_london = genesis.config.is_london_active_at_block(number);
    let is_shanghai = genesis.config.is_shanghai_active_at_block_and_timestamp(number, timestamp);
    let is_cancun = genesis.config.is_cancun_active_at_block_and_timestamp(number, timestamp);
    let is_prague = genesis.config.prague_time.is_some_and(|fork| fork <= timestamp);
    let is_amsterdam = genesis.config.amsterdam_time.is_some_and(|fork| fork <= timestamp);

    Header {
        number,
        parent_hash: genesis.parent_hash.unwrap_or_default(),
        gas_limit: genesis.gas_limit,
        difficulty: genesis.difficulty,
        nonce: genesis.nonce.into(),
        extra_data: genesis.extra_data.clone(),
        state_root: state_root_ref_unhashed(&genesis.alloc),
        timestamp,
        mix_hash: genesis.mix_hash,
        beneficiary: genesis.coinbase,
        base_fee_per_gas: is_london.then(|| {
            genesis
                .base_fee_per_gas
                .map(|fee| fee as u64)
                .unwrap_or(crate::eth::fees::INITIAL_BASE_FEE)
        }),
        withdrawals_root: is_shanghai.then(|| {
            isthmus_genesis_withdrawals_root(genesis, hardfork).unwrap_or(EMPTY_WITHDRAWALS)
        }),
        parent_beacon_block_root: is_cancun.then_some(B256::ZERO),
        blob_gas_used: is_cancun.then_some(genesis.blob_gas_used.unwrap_or_default()),
        excess_blob_gas: is_cancun.then_some(genesis.excess_blob_gas.unwrap_or_default()),
        requests_hash: is_prague.then_some(EMPTY_REQUESTS_HASH),
        block_access_list_hash: is_amsterdam.then_some(EMPTY_BLOCK_ACCESS_LIST_HASH),
        slot_number: is_amsterdam.then_some(genesis.slot_number.unwrap_or_default()),
        ..Default::default()
    }
}

/// Returns the genesis `withdrawalsRoot` once OP Stack Isthmus is active: the storage root of the
/// `L2ToL1MessagePasser` predeploy in the `genesis.json` alloc.
#[cfg(any(feature = "optimism", feature = "base"))]
fn isthmus_genesis_withdrawals_root(genesis: &Genesis, hardfork: FoundryHardfork) -> Option<B256> {
    is_isthmus(hardfork).then(|| {
        genesis
            .alloc
            .get(&L2_TO_L1_MESSAGE_PASSER_ADDRESS)
            .map_or(EMPTY_ROOT_HASH, |account| TrieAccount::from(account.clone()).storage_root)
    })
}

#[cfg(not(any(feature = "optimism", feature = "base")))]
const fn isthmus_genesis_withdrawals_root(
    _genesis: &Genesis,
    _hardfork: FoundryHardfork,
) -> Option<B256> {
    None
}

/// Wraps an Ethereum-shaped header in the consensus header of the network: a Tempo header when
/// `tempo_hardfork` is set, with that hardfork's general and shared gas limits.
fn foundry_header(tempo_hardfork: Option<TempoHardfork>, header: Header) -> FoundryHeader {
    let Some(hardfork) = tempo_hardfork else { return header.into() };
    let (general_gas_limit, shared_gas_limit) = tempo_lane_gas_limits(hardfork, header.gas_limit);
    let mut header = FoundryHeader::tempo(header);
    if let FoundryHeader::Tempo(header) = &mut header {
        header.general_gas_limit = general_gas_limit;
        header.shared_gas_limit = shared_gas_limit;
    }
    header
}

/// Returns the millisecond timestamp of a Tempo block mined at `timestamp` on a parent at
/// `parent_millis`. Tempo blocks can share a second, but their millisecond timestamps must advance
/// past the parent's, so this moves to a later second when the parent used up the requested one
/// or the clock was set behind the parent.
fn tempo_next_timestamp_millis(parent_millis: u64, timestamp: u64) -> u64 {
    parent_millis.saturating_add(1).max(timestamp.saturating_mul(1000))
}

/// Returns the general (non-payment) and shared gas limits of a Tempo block, as Tempo's consensus
/// requires them: the shared lane is a tenth of the block before T4, and the general lane is fixed
/// from T1 and half of the rest before.
fn tempo_lane_gas_limits(hardfork: TempoHardfork, gas_limit: u64) -> (u64, u64) {
    let shared = hardfork.shared_gas_limit(gas_limit);
    (hardfork.general_gas_limit().unwrap_or((gas_limit - shared) / 2), shared)
}

/// Adds the fields a Tempo header has beyond an Ethereum one to its RPC block, like a Tempo node.
fn insert_tempo_header_fields(block: &mut OtherFields, header: &TempoHeader) {
    for (key, value) in [
        ("timestampMillis", header.timestamp_millis()),
        ("mainBlockGeneralGasLimit", header.general_gas_limit),
        ("sharedGasLimit", header.shared_gas_limit),
        ("timestampMillisPart", header.timestamp_millis_part),
    ] {
        block.insert(key.to_string(), serde_json::Value::String(format!("{value:#x}")));
    }
    if let Some(consensus_context) = header.consensus_context {
        block.insert(
            "consensusContext".to_string(),
            serde_json::to_value(consensus_context).expect("Tempo consensus context serializes"),
        );
    }
}

/// Returns the Tempo header fields that a block simulated on `parent` keeps, like a Tempo node's
/// pending block environment: `(general_gas_limit, shared_gas_limit, timestamp_millis_part)`.
fn tempo_simulation_parent_fields(parent: &AnyRpcBlock) -> (u64, u64, u64) {
    let field =
        |key| parent.other.get_deserialized::<U64>(key).and_then(Result::ok).map(|v| v.to());
    (
        field("mainBlockGeneralGasLimit").unwrap_or_else(|| parent.header.gas_limit()),
        field("sharedGasLimit").unwrap_or_default(),
        field("timestampMillisPart").unwrap_or_default(),
    )
}

/// Returns the blobs in `block` with their versioned hashes, in transaction order.
fn block_blobs(block: &Block) -> impl Iterator<Item = (&Blob, B256)> {
    block
        .body
        .transactions
        .iter()
        .filter_map(|tx| tx.as_ref().sidecar())
        .flat_map(|sidecar| sidecar.sidecar.blobs().iter().zip(sidecar.sidecar.versioned_hashes()))
}

/// Returns `account`, whose code is `code`, as `eth_getAccountInfo` reports it, including its
/// extension, as Tempo nodes do.
fn rpc_account_info(account: &AccountInfo, code: Bytes) -> RpcAccountInfo {
    RpcAccountInfo {
        balance: account.balance,
        nonce: account.nonce,
        code,
        extension: AccountExtension::copy_from_slice(&account.extension),
    }
}

/// Returns `account` with `storage_root` as `eth_getAccount` reports it.
fn trie_account(account: &AccountInfo, storage_root: B256) -> TrieAccount {
    TrieAccount::new(account.nonce, account.balance, storage_root, account.code_hash)
        .with_extension(AccountExtension::copy_from_slice(&account.extension))
}

#[cfg(test)]
mod tests {
    use super::{
        BlockRequest, BlockchainError, CallOutcome, FeeDetails, ForkCacheNamespace,
        ForkCacheSource, InstrStop, MiningCommitHook, StagedForkCacheLease, StagedForkDbUser,
        arbitrum_replay_block_number,
    };
    use crate::{
        NodeConfig,
        config::ForkTransactionReplay,
        eth::backend::db::{BlockchainDb, BlockchainDbMeta, DatabaseError, DbAccount},
        spawn,
    };
    use alloy_network::{AnyHeader, AnyRpcBlock, AnyRpcHeader, TransactionBuilder};
    use alloy_primitives::{Address, B256, Bytes, U256, map::AddressMap};
    use alloy_provider::Provider;
    use alloy_rpc_types::{
        Block, BlockId, BlockTransactions, TransactionRequest, anvil::Forking, state::EvmOverrides,
    };
    use alloy_serde::WithOtherFields;
    use evm2::bytecode::Bytecode;
    use foundry_config::NamedChain;
    use foundry_evm_hardforks::{EthereumHardfork, FoundryHardfork};
    use foundry_evm_networks::arbitrum;
    use std::sync::Arc;
    use tempfile::tempdir;
    use tokio::sync::Notify;

    #[cfg(feature = "base")]
    use foundry_evm_hardforks::BaseUpgrade;
    #[cfg(feature = "base")]
    use foundry_evm_traces::CallTraceDecoderBuilder;

    #[cfg(all(feature = "base", feature = "optimism"))]
    use alloy_consensus::Header;
    #[cfg(all(feature = "base", feature = "optimism"))]
    use foundry_evm_hardforks::OpHardfork;
    #[cfg(all(feature = "base", feature = "optimism"))]
    use foundry_evm_networks::NetworkConfigs;

    fn test_cache_db(cache_path: std::path::PathBuf) -> BlockchainDb {
        let db = BlockchainDb::new(BlockchainDbMeta::default(), Some(cache_path));
        db.block_hashes().write().insert(U256::ZERO, B256::repeat_byte(0x11));
        db.cache().flush();
        db
    }

    #[test]
    fn arbitrum_transaction_replay_uses_l1_block_number() {
        let header = AnyHeader { number: 75_219_831, ..Default::default() };
        let mut block = AnyRpcBlock::new(
            Block::new(
                AnyRpcHeader::from_sealed(header.seal(B256::ZERO)),
                BlockTransactions::Full(Vec::new()),
            )
            .into(),
        );
        block.other.insert("l1BlockNumber".to_string(), serde_json::json!("0x10276d3"));

        assert_eq!(arbitrum_replay_block_number(&block), U256::from(16_938_707));
    }

    #[cfg(all(feature = "base", feature = "optimism"))]
    #[tokio::test(flavor = "multi_thread")]
    async fn optimism_fork_uses_optimism_schedule_for_base_headers() {
        let timestamp = 1_710_374_401;
        let (_, origin) = spawn(
            NodeConfig::test_base()
                .with_hardfork(Some(BaseUpgrade::Ecotone.into()))
                .with_genesis_timestamp(Some(timestamp)),
        )
        .await;
        let (api, _) = spawn(
            NodeConfig::test()
                .with_networks(NetworkConfigs::with_optimism())
                .with_eth_rpc_url(Some(origin.http_endpoint())),
        )
        .await;

        assert!(api.backend.is_optimism());
        assert_eq!(api.backend.hardfork(), OpHardfork::Ecotone.into());
        assert!(
            !api.backend
                .is_optimism_jovian_at_header(&Header { timestamp, ..Default::default() }, None)
        );
    }

    #[tokio::test]
    async fn reject_block_height_overflow() {
        let config = NodeConfig::test().with_genesis_block_number(Some(u64::MAX - 1));
        let (api, _handle) = spawn(config).await;
        let backend = &api.backend;
        let pending = backend.pending_block(Vec::new()).await.unwrap();
        assert_eq!(pending.block.header.number, u64::MAX);
        let mined = backend.mine_block(Vec::new()).await.unwrap();
        assert_eq!(mined.block_number, u64::MAX);
        let hash = backend.best_hash();

        assert!(matches!(
            backend.pending_block(Vec::new()).await,
            Err(BlockchainError::Internal(message)) if message == "block height overflow"
        ));
        assert!(matches!(
            backend.mine_block(Vec::new()).await,
            Err(BlockchainError::Internal(message)) if message == "block height overflow"
        ));
        let request = WithOtherFields::new(TransactionRequest::default().to(Address::ZERO));
        assert!(matches!(
            api.estimate_gas(request.clone(), None, EvmOverrides::default()).await,
            Err(BlockchainError::Internal(message)) if message == "block height overflow"
        ));
        assert!(matches!(
            api.call(request, Some(BlockId::pending()), EvmOverrides::default()).await,
            Err(BlockchainError::Internal(message)) if message == "block height overflow"
        ));
        assert_eq!(backend.best_number(), u64::MAX);
        assert_eq!(backend.best_hash(), hash);
    }

    #[tokio::test]
    async fn fork_arbitrum_transaction_replay_preserves_rpc_block_number() {
        const GENESIS_BLOCK: u64 = 101;
        const L1_BLOCK: u64 = 10;
        const REPLAY_BLOCK: u64 = GENESIS_BLOCK + 1;

        let config = || {
            NodeConfig::test()
                .with_chain_id(Some(NamedChain::Arbitrum as u64))
                .with_genesis_block_number(Some(GENESIS_BLOCK))
        };
        let (_source_api, source_handle) = spawn(config()).await;
        let source_provider = source_handle.http_provider();
        let sender = source_provider.get_accounts().await.unwrap()[0];
        let receipt = source_provider
            .send_transaction(WithOtherFields::new(
                TransactionRequest::default()
                    .with_from(sender)
                    .with_to(arbitrum::ARB_SYS_ADDRESS)
                    .with_input(Bytes::from(arbitrum::ARB_BLOCK_NUMBER_SELECTOR)),
            ))
            .await
            .unwrap()
            .get_receipt()
            .await
            .unwrap();
        let mut source_block = source_provider
            .get_block_by_hash(receipt.block_hash.unwrap())
            .full()
            .await
            .unwrap()
            .unwrap();
        source_block
            .other
            .insert("l1BlockNumber".to_string(), serde_json::json!(format!("0x{L1_BLOCK:x}")));

        let (replay_api, _replay_handle) = spawn(config()).await;
        replay_api
            .backend
            .apply_fork_transaction_replay(ForkTransactionReplay { source_block, target_index: 0 })
            .await
            .unwrap();

        let expected = arbitrum::arb_block_number_output(REPLAY_BLOCK);
        let replayed =
            replay_api.backend.mined_transaction_receipt(receipt.transaction_hash).unwrap();
        assert_eq!(replayed.out.unwrap(), expected);
        assert_eq!(replay_api.block_number().unwrap(), U256::from(REPLAY_BLOCK));

        let output = replay_api
            .call(
                WithOtherFields::new(
                    TransactionRequest::default()
                        .with_to(arbitrum::ARB_SYS_ADDRESS)
                        .with_input(Bytes::from(arbitrum::ARB_BLOCK_NUMBER_SELECTOR)),
                ),
                None,
                EvmOverrides::default(),
            )
            .await
            .unwrap();
        assert_eq!(output, expected);
    }

    fn test_endpoint_identity(
        hardfork: Option<FoundryHardfork>,
        instance_id: Option<B256>,
    ) -> super::ForkEndpointIdentity {
        super::ForkEndpointIdentity {
            execution_chain_id: 1,
            source_chain_id: 1,
            network: None,
            network_profile: None,
            hardfork,
            blob_params: None,
            instance_id,
            source_fork_block_number: None,
            source_fork_block_hash: None,
        }
    }

    #[tokio::test]
    async fn eip3607_is_opt_in_until_impersonation() {
        for enabled in [false, true] {
            let (api, _handle) = spawn(NodeConfig::test().with_eip3607(enabled)).await;
            let env = api.backend.evm_env();
            assert_eq!(env.read().cfg_env.disable_eip3607, !enabled);
            let sender = Address::random();
            assert!(!api.backend.impersonate(sender));
            assert!(env.read().cfg_env.disable_eip3607);

            api.anvil_reset(None).await.unwrap();
            assert!(env.read().cfg_env.disable_eip3607);
            assert!(api.backend.impersonate(sender));

            api.backend.stop_impersonating(sender);
            api.backend.auto_impersonate_account(true);
            api.anvil_reset(None).await.unwrap();
            assert_eq!(env.read().cfg_env.disable_eip3607, !enabled);
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn eip3607_impersonation_during_mining() {
        let config = NodeConfig::test().with_eip3607(true).with_no_mining(true);
        let (api, _handle) = spawn(config).await;
        let sender = Address::random();
        api.anvil_set_code(sender, vec![0x00].into()).await.unwrap();
        api.anvil_set_balance(sender, U256::from(u64::MAX)).await.unwrap();

        let hook =
            MiningCommitHook { reached: Arc::new(Notify::new()), resume: Arc::new(Notify::new()) };
        *api.backend.mining_commit_hook.lock() = Some(hook.clone());
        let mining_api = api.clone();
        let mining = tokio::spawn(async move { mining_api.mine_one().await });
        hook.reached.notified().await;
        api.backend.impersonate(sender);
        hook.resume.notify_one();
        mining.await.unwrap().unwrap();
        *api.backend.mining_commit_hook.lock() = None;

        let tx = TransactionRequest::default().from(sender).to(Address::random());
        let hash = api.send_transaction(WithOtherFields::new(tx)).await.unwrap();
        api.mine_one().await.unwrap();
        assert!(api.transaction_receipt(hash).await.unwrap().is_some());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn eip3607_fork_reset_uses_current_impersonation() {
        let (_, origin) = spawn(NodeConfig::test()).await;
        let (api, _handle) = spawn(NodeConfig::test().with_eip3607(true)).await;
        let sender = Address::random();
        let fork = Forking { json_rpc_url: Some(origin.http_endpoint()), block_number: None };
        let staged = api.backend.prepare_fork_reset(fork.clone(), api.instance_id()).await.unwrap();
        api.backend.impersonate(sender);
        {
            let _mining = api.backend.lock_mining().await;
            api.backend.commit_fork_reset(staged).await.unwrap();
        }
        assert!(api.backend.evm_env().read().cfg_env.disable_eip3607);

        api.backend.stop_impersonating(sender);
        api.anvil_reset(Some(fork)).await.unwrap();
        assert!(!api.backend.evm_env().read().cfg_env.disable_eip3607);
    }

    #[tokio::test]
    async fn eip3607_checks_sends_but_allows_contract_calls() {
        // Existing delegations work even before Prague enables new authorizations.
        let config = NodeConfig::test()
            .with_hardfork(Some(EthereumHardfork::Cancun.into()))
            .with_eip3607(true)
            .with_no_mining(true);
        let (api, handle) = spawn(config).await;
        let sender = handle.dev_wallets().next().unwrap().address();
        let tx =
            WithOtherFields::new(TransactionRequest::default().from(sender).to(Address::random()));
        api.anvil_set_code(sender, vec![0x00].into()).await.unwrap();

        api.call(tx.clone(), None, Default::default()).await.unwrap();
        api.estimate_gas(tx.clone(), None, Default::default()).await.unwrap();
        api.create_access_list(tx.clone(), None, None).await.unwrap();
        api.debug_trace_call(tx.clone(), None, Default::default()).await.unwrap();
        let err = api.send_transaction(tx.clone()).await.unwrap_err();
        assert_eq!(err.to_string(), "sender not an eoa");

        let delegation = Bytecode::new_eip7702(Address::random()).original_bytes();
        api.anvil_set_code(sender, delegation).await.unwrap();
        let hash = api.send_transaction(tx).await.unwrap();
        api.mine_one().await.unwrap();
        assert!(api.transaction_receipt(hash).await.unwrap().is_some());
    }

    #[tokio::test]
    async fn eip3607_mines_impersonated_contract_after_reset() {
        let config = NodeConfig::test().with_eip3607(true).with_no_mining(true);
        let (api, _handle) = spawn(config).await;
        let sender = Address::random();
        api.anvil_impersonate_account(sender).await.unwrap();
        api.anvil_reset(None).await.unwrap();

        api.anvil_set_code(sender, vec![0x00].into()).await.unwrap();
        api.anvil_set_balance(sender, U256::from(u64::MAX)).await.unwrap();
        let tx = TransactionRequest::default().from(sender).to(Address::random());
        let hash = api.send_transaction(WithOtherFields::new(tx)).await.unwrap();
        api.mine_one().await.unwrap();
        assert!(api.transaction_receipt(hash).await.unwrap().is_some());
    }

    #[tokio::test]
    async fn missing_snapshot_block_does_not_change_head() {
        let (api, _handle) = spawn(NodeConfig::test()).await;
        let snapshot_hash = api.backend.best_hash();
        let snapshot = api.backend.create_state_snapshot().await;
        api.mine_one().await.unwrap();
        let best_number = api.backend.best_number();
        let best_hash = api.backend.best_hash();
        let head_wall_time = api.backend.time().last_block_wall_time();

        api.backend.blockchain.storage.write().blocks.remove(&snapshot_hash);
        let err = api.backend.revert_state_snapshot(snapshot).await.unwrap_err();

        assert!(matches!(err, super::BlockchainError::BlockNotFound));
        assert_eq!(api.backend.best_number(), best_number);
        assert_eq!(api.backend.best_hash(), best_hash);
        assert_eq!(api.backend.time().last_block_wall_time(), head_wall_time);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn live_execution_snapshot_is_coherent_during_mining() {
        let (api, handle) = spawn(NodeConfig::test().with_no_mining(true)).await;
        let sender = handle.dev_wallets().next().unwrap().address();
        let recipient = Address::repeat_byte(0x11);
        let contract = Address::repeat_byte(0x22);

        // Return the recipient balance followed by NUMBER. At block 0 both are zero; at block 1,
        // after the queued transfer is mined, both are one.
        let mut code = vec![0x73];
        code.extend_from_slice(recipient.as_slice());
        code.extend_from_slice(&[
            0x31, 0x60, 0x00, 0x52, 0x43, 0x60, 0x20, 0x52, 0x60, 0x40, 0x60, 0x00, 0xf3,
        ]);
        api.anvil_set_code(contract, code.into()).await.unwrap();
        api.send_transaction(WithOtherFields::new(
            TransactionRequest::default().from(sender).to(recipient).value(U256::ONE),
        ))
        .await
        .unwrap();

        let resolved_head = api.backend.best_number();
        let db_guard = api.backend.db.write().await;

        // Polling while holding the database makes the lock queue deterministic: mining owns the
        // first waiter and the call that already resolved `latest` owns the second.
        let mining_api = api.clone();
        let mut mining = Box::pin(async move { mining_api.mine_one().await });
        assert!(futures::poll!(mining.as_mut()).is_pending());

        let request = WithOtherFields::new(TransactionRequest::default().to(contract));
        let mut call = Box::pin(api.backend.call(
            request,
            FeeDetails::zero(),
            Some(BlockRequest::Number(resolved_head)),
            EvmOverrides::default(),
        ));
        assert!(futures::poll!(call.as_mut()).is_pending());

        let mut pending_block = Box::pin(api.backend.pending_block(Vec::new()));
        assert!(futures::poll!(pending_block.as_mut()).is_pending());

        let mut state = Box::pin(api.serialized_state(false));
        assert!(futures::poll!(state.as_mut()).is_pending());

        // Pause mining after the database commit but before canonical publication without locking
        // storage, so an incorrectly unblocked pending reader can observe the old parent.
        let hook =
            MiningCommitHook { reached: Arc::new(Notify::new()), resume: Arc::new(Notify::new()) };
        *api.backend.mining_commit_hook.lock() = Some(hook.clone());
        drop(db_guard);
        let mining = tokio::spawn(mining);
        hook.reached.notified().await;

        // Mining retains the database write lock while waiting to publish the canonical head, so
        // neither a live call nor a pending block can observe the partially published snapshot.
        assert!(futures::poll!(call.as_mut()).is_pending());
        assert!(futures::poll!(pending_block.as_mut()).is_pending());
        assert!(futures::poll!(state.as_mut()).is_pending());

        hook.resume.notify_one();
        mining.await.unwrap().unwrap();

        let CallOutcome { exit, output, .. } = call.await.unwrap();
        let pending_block = pending_block.await.unwrap();
        let state = state.await.unwrap();

        assert_eq!(state.accounts[&recipient].balance, U256::ONE);
        assert_eq!(state.block.unwrap().number, U256::ONE);
        assert_eq!(state.best_block_number, Some(1));

        assert_eq!(exit, InstrStop::Return);
        assert_eq!(output.len(), 64);
        let balance = U256::from_be_slice(&output[..32]);
        let block_number = U256::from_be_slice(&output[32..]);
        // The call requested block 0, so it sees block 0's balance and number.
        assert_eq!((balance, block_number), (U256::ZERO, U256::ZERO));

        assert_eq!(pending_block.block.header.number, api.backend.best_number() + 1);
        assert_eq!(pending_block.block.header.parent_hash, api.backend.best_hash());
        assert_eq!(pending_block.block.header.base_fee_per_gas, Some(875_175_000));
    }

    /// Reads the recipient balance at head block 0 while block 1, which funds it, is being mined.
    async fn read_head_balance_while_mining(config: NodeConfig) -> U256 {
        let (api, handle) = spawn(config.with_no_mining(true)).await;
        let sender = handle.dev_wallets().next().unwrap().address();
        let recipient = Address::repeat_byte(0x11);
        api.send_transaction(WithOtherFields::new(
            TransactionRequest::default().from(sender).to(recipient).value(U256::from(1)),
        ))
        .await
        .unwrap();

        // Pause mining after the next block's state is committed while it still holds the
        // database write lock and before it publishes the new head.
        let hook =
            MiningCommitHook { reached: Arc::new(Notify::new()), resume: Arc::new(Notify::new()) };
        *api.backend.mining_commit_hook.lock() = Some(hook.clone());
        let mining_api = api.clone();
        let mining = tokio::spawn(async move { mining_api.mine_one().await });
        hook.reached.notified().await;

        // The read names the current head, block 0, and queues behind the miner's write lock.
        let head = api.backend.best_number();
        assert_eq!(head, 0);
        let mut balance =
            Box::pin(api.backend.get_balance(recipient, Some(BlockRequest::Number(head))));
        assert!(futures::poll!(balance.as_mut()).is_pending());

        hook.resume.notify_one();
        mining.await.unwrap().unwrap();
        assert_eq!(api.backend.best_number(), 1);

        balance.await.unwrap()
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn head_number_read_waiting_on_mining_keeps_requested_state() {
        // The read must be answered from block 0, not from block 1 mined while it waited.
        assert_eq!(read_head_balance_while_mining(NodeConfig::test()).await, U256::ZERO);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn head_number_read_waiting_on_mining_without_history_reads_live_state() {
        // Without state history block 0's state is gone, so the read is served from the live state
        // instead of failing.
        let config = NodeConfig::test().set_pruned_history(Some(None));
        assert_eq!(read_head_balance_while_mining(config).await, U256::from(1));
    }

    struct CacheFlushingDb(BlockchainDb);

    impl Drop for CacheFlushingDb {
        fn drop(&mut self) {
            self.0.block_hashes().write().insert(U256::ONE, B256::repeat_byte(0x22));
            self.0.cache().flush();
        }
    }

    #[test]
    fn staged_fork_cache_lease_waits_for_last_owner() {
        let root = tempdir().unwrap();
        let block_cache_dir = root.path().join("1");
        let cache_path = block_cache_dir.join("storage.json");
        let sibling_cache_path = block_cache_dir.join("storage-sibling.json");
        let db = test_cache_db(cache_path.clone());
        std::fs::write(&sibling_cache_path, b"sibling").unwrap();
        let lease = StagedForkCacheLease::new(db.clone(), Some(cache_path.clone()));
        let last_user = lease.clone();

        lease.rollback().unwrap();
        assert!(!db.block_hashes().read().is_empty());
        drop(lease);
        assert!(!db.block_hashes().read().is_empty());

        drop(last_user);
        assert!(db.block_hashes().read().is_empty());
        assert!(!cache_path.exists());
        assert!(sibling_cache_path.exists());
    }

    #[tokio::test]
    async fn staged_fork_cache_lease_survives_task_cancellation() {
        let root = tempdir().unwrap();
        let block_cache_dir = root.path().join("1");
        let cache_path = block_cache_dir.join("storage.json");
        let cache_db = test_cache_db(cache_path.clone());
        let lease = StagedForkCacheLease::new(cache_db.clone(), Some(cache_path.clone()));
        let db = Arc::new(tokio::sync::RwLock::new(CacheFlushingDb(cache_db.clone())));
        let task_user = StagedForkDbUser { db: Some(Arc::clone(&db)), cache_lease: lease.clone() };
        drop(db);
        let task = tokio::spawn(async move {
            let _db = task_user.db().read().await;
            std::future::pending::<()>().await;
        });
        tokio::task::yield_now().await;

        // Precise closure capture must not detach the lease from the task's database handle.
        assert_eq!(Arc::strong_count(lease.0.as_ref().unwrap()), 2);
        lease.rollback().unwrap();
        drop(lease);

        task.abort();
        assert!(task.await.unwrap_err().is_cancelled());

        assert!(cache_db.block_hashes().read().is_empty());
        assert!(!cache_path.exists());
    }

    #[test]
    fn staged_fork_cache_lease_disarm_preserves_committed_cache() {
        let root = tempdir().unwrap();
        let block_cache_dir = root.path().join("1");
        let cache_path = block_cache_dir.join("storage.json");
        let db = test_cache_db(cache_path.clone());
        let lease = StagedForkCacheLease::new(db.clone(), Some(cache_path.clone()));

        lease.disarm();
        drop(lease);

        assert!(!db.block_hashes().read().is_empty());
        assert!(cache_path.exists());
    }

    #[test]
    fn fork_cache_namespace_preserves_sibling_endpoints() {
        let root = tempdir().unwrap();
        let target_file = "storage-target.json";
        let sibling_file = "storage-sibling.json";
        let regular_cache_entry = root.path().join("latest.json");
        std::fs::write(&regular_cache_entry, b"ordinary RPC cache entry").unwrap();
        for block in ["1", "2"] {
            let block_dir = root.path().join(block);
            std::fs::create_dir_all(&block_dir).unwrap();
            std::fs::write(block_dir.join(target_file), b"target").unwrap();
            std::fs::write(block_dir.join(sibling_file), b"sibling").unwrap();
        }
        let namespace = ForkCacheNamespace {
            chain_cache_dir: root.path().to_path_buf(),
            file_name: target_file.to_string(),
        };

        namespace.invalidate().unwrap();

        for block in ["1", "2"] {
            let block_dir = root.path().join(block);
            assert!(!block_dir.join(target_file).exists());
            assert!(block_dir.join(sibling_file).exists());
        }
        assert!(regular_cache_entry.exists());
    }

    #[test]
    fn startup_fork_cache_user_rolls_back_after_database_flush() {
        let root = tempdir().unwrap();
        let block_cache_dir = root.path().join("1");
        let cache_path = block_cache_dir.join("storage.json");
        let cache_db = test_cache_db(cache_path.clone());
        let user = StagedForkDbUser {
            db: Some(Arc::new(tokio::sync::RwLock::new(CacheFlushingDb(cache_db.clone())))),
            cache_lease: StagedForkCacheLease::new(cache_db.clone(), Some(cache_path.clone())),
        };

        drop(user);

        assert!(cache_db.block_hashes().read().is_empty());
        assert!(!cache_path.exists());
    }

    #[test]
    fn startup_fork_cache_user_preserves_cache_after_commit() {
        let root = tempdir().unwrap();
        let block_cache_dir = root.path().join("1");
        let cache_path = block_cache_dir.join("storage.json");
        let cache_db = test_cache_db(cache_path.clone());
        let user = StagedForkDbUser {
            db: Some(Arc::new(tokio::sync::RwLock::new(CacheFlushingDb(cache_db.clone())))),
            cache_lease: StagedForkCacheLease::new(cache_db.clone(), Some(cache_path.clone())),
        };
        user.cache_lease.disarm();

        drop(user);

        assert_eq!(cache_db.block_hashes().read().get(&U256::ONE), Some(&B256::repeat_byte(0x22)));
        assert!(cache_path.exists());
    }

    #[test]
    fn fork_cache_source_invalidates_only_same_url_authoritative_replacements() {
        let anonymous = test_endpoint_identity(None, None);
        let anonymous_source = ForkCacheSource {
            rpc_url: "http://localhost".to_string(),
            endpoint_identity: anonymous,
        };
        let mut changed_anonymous = anonymous;
        changed_anonymous.source_chain_id = 2;

        assert!(
            !anonymous_source
                .authoritative_identity_changed_at_same_url("http://localhost", changed_anonymous)
        );
        assert!(
            !anonymous_source
                .authoritative_identity_changed_at_same_url("http://mirror", anonymous)
        );

        let hardfork = Some(FoundryHardfork::Ethereum(EthereumHardfork::Prague));
        let authoritative = test_endpoint_identity(hardfork, Some(B256::repeat_byte(0x22)));
        let authoritative_source = ForkCacheSource {
            rpc_url: "http://localhost".to_string(),
            endpoint_identity: authoritative,
        };
        let replacement = test_endpoint_identity(hardfork, Some(B256::repeat_byte(0x33)));

        assert!(
            !authoritative_source
                .authoritative_identity_changed_at_same_url("http://localhost", authoritative)
        );
        assert!(
            authoritative_source
                .authoritative_identity_changed_at_same_url("http://localhost", replacement)
        );
        assert!(
            anonymous_source
                .authoritative_identity_changed_at_same_url("http://localhost", authoritative)
        );
        assert!(
            authoritative_source
                .authoritative_identity_changed_at_same_url("http://localhost", anonymous)
        );
    }

    #[tokio::test]
    async fn test_deterministic_block_mining() {
        // Test that mine_block produces deterministic block hashes with same initial conditions
        let genesis_timestamp = 1743944919u64;

        // Create two identical backends
        let config_a = NodeConfig::test().with_genesis_timestamp(genesis_timestamp.into());
        let config_b = NodeConfig::test().with_genesis_timestamp(genesis_timestamp.into());

        let (api_a, _handle_a) = spawn(config_a).await;
        let (api_b, _handle_b) = spawn(config_b).await;

        // Mine empty blocks (no transactions) on both backends
        let outcome_a_1 = api_a.backend.mine_block(vec![]).await.unwrap();
        let outcome_b_1 = api_b.backend.mine_block(vec![]).await.unwrap();

        // Both should mine the same block number
        assert_eq!(outcome_a_1.block_number, outcome_b_1.block_number);

        // Get the actual blocks to compare hashes
        let block_a_1 =
            api_a.block_by_number(outcome_a_1.block_number.into()).await.unwrap().unwrap();
        let block_b_1 =
            api_b.block_by_number(outcome_b_1.block_number.into()).await.unwrap().unwrap();

        // The block hashes should be identical
        assert_eq!(
            block_a_1.header.hash, block_b_1.header.hash,
            "Block hashes should be deterministic. Got {} vs {}",
            block_a_1.header.hash, block_b_1.header.hash
        );

        // Mine another block to ensure it remains deterministic
        let outcome_a_2 = api_a.backend.mine_block(vec![]).await.unwrap();
        let outcome_b_2 = api_b.backend.mine_block(vec![]).await.unwrap();

        let block_a_2 =
            api_a.block_by_number(outcome_a_2.block_number.into()).await.unwrap().unwrap();
        let block_b_2 =
            api_b.block_by_number(outcome_b_2.block_number.into()).await.unwrap().unwrap();

        assert_eq!(
            block_a_2.header.hash, block_b_2.header.hash,
            "Second block hashes should also be deterministic. Got {} vs {}",
            block_a_2.header.hash, block_b_2.header.hash
        );

        // Ensure the blocks are different (sanity check)
        assert_ne!(
            block_a_1.header.hash, block_a_2.header.hash,
            "Different blocks should have different hashes"
        );
    }

    #[cfg(feature = "monad")]
    #[tokio::test]
    async fn monad_load_state_rebuilds_participant_cache() {
        use alloy_network::TransactionBuilder as _;
        use alloy_provider::Provider as _;

        let config = || {
            NodeConfig::test_monad()
                .with_hardfork(Some(foundry_evm_hardforks::MonadHardfork::MonadNine.into()))
        };
        let (api, handle) = spawn(config()).await;
        let provider = handle.http_provider();
        let accounts = provider.get_accounts().await.unwrap();
        let sender = accounts[0];

        let receipt = provider
            .send_transaction(
                alloy_rpc_types::TransactionRequest::default()
                    .with_from(sender)
                    .with_to(accounts[1])
                    .with_value(U256::ONE)
                    .into(),
            )
            .await
            .unwrap()
            .get_receipt()
            .await
            .unwrap();
        let block_hash = receipt.block_hash.unwrap();
        let state = api.serialized_state(false).await.unwrap();

        let (loaded_api, _handle) = spawn(config()).await;
        loaded_api.backend.load_state(state).await.unwrap();

        let storage = loaded_api.backend.blockchain.storage.read();
        let participants = storage.monad_block_participants.get(&block_hash).unwrap();
        assert!(participants.contains(&sender));
    }

    #[cfg(feature = "monad")]
    #[tokio::test]
    async fn monad_load_state_restores_pruned_participant_cache() {
        use alloy_consensus::BlockHeader as _;
        use alloy_network::TransactionBuilder as _;
        use alloy_provider::Provider as _;

        let config = || {
            NodeConfig::test_monad()
                .with_hardfork(Some(foundry_evm_hardforks::MonadHardfork::MonadNine.into()))
                .with_transaction_block_keeper(Some(1usize))
        };
        let (api, handle) = spawn(config()).await;
        let provider = handle.http_provider();
        let accounts = provider.get_accounts().await.unwrap();
        let sender = accounts[0];

        let first_receipt = provider
            .send_transaction(
                alloy_rpc_types::TransactionRequest::default()
                    .with_from(sender)
                    .with_to(accounts[1])
                    .with_value(U256::ONE)
                    .into(),
            )
            .await
            .unwrap()
            .get_receipt()
            .await
            .unwrap();
        let second_receipt = provider
            .send_transaction(
                alloy_rpc_types::TransactionRequest::default()
                    .with_from(sender)
                    .with_to(accounts[1])
                    .with_value(U256::ONE)
                    .into(),
            )
            .await
            .unwrap()
            .get_receipt()
            .await
            .unwrap();
        let first_block_hash = first_receipt.block_hash.unwrap();
        let second_block_hash = second_receipt.block_hash.unwrap();

        {
            let storage = api.backend.blockchain.storage.read();
            let first_block = storage.blocks.get(&first_block_hash).unwrap();
            assert!(first_block.body.transactions.is_empty());
            assert_ne!(
                first_block.header.transactions_root(),
                alloy_consensus::constants::EMPTY_ROOT_HASH
            );
            assert!(storage.monad_block_participants[&first_block_hash].contains(&sender));
            assert!(!storage.blocks[&second_block_hash].body.transactions.is_empty());
        }

        let state = api.serialized_state(false).await.unwrap();
        assert!(state.monad_block_participants[&first_block_hash].contains(&sender));
        assert_eq!(state.monad_block_participants.len(), 2);
        assert!(state.monad_block_participants[&second_block_hash].contains(&sender));

        let (loaded_api, _handle) = spawn(config()).await;
        loaded_api.backend.load_state(state).await.unwrap();

        {
            let storage = loaded_api.backend.blockchain.storage.read();
            assert!(storage.monad_block_participants[&first_block_hash].contains(&sender));
            assert!(storage.monad_block_participants[&second_block_hash].contains(&sender));
        }

        let outcome = loaded_api.backend.mine_block(vec![]).await.unwrap();
        assert_eq!(outcome.block_number, 3);
    }

    #[cfg(feature = "monad")]
    #[tokio::test]
    async fn monad_load_state_rejection_is_atomic() {
        use alloy_consensus::BlockHeader as _;
        use alloy_network::TransactionBuilder as _;
        use alloy_provider::Provider as _;

        let config = || {
            NodeConfig::test_monad()
                .with_hardfork(Some(foundry_evm_hardforks::MonadHardfork::MonadNine.into()))
                .with_transaction_block_keeper(Some(1usize))
        };
        let (source_api, source_handle) = spawn(config()).await;
        let source_provider = source_handle.http_provider();
        let accounts = source_provider.get_accounts().await.unwrap();
        let sentinel = alloy_primitives::Address::repeat_byte(0x77);

        source_api.anvil_set_balance(sentinel, U256::from(123)).await.unwrap();
        for nonce in 0..2 {
            source_provider
                .send_transaction(
                    alloy_rpc_types::TransactionRequest::default()
                        .with_from(accounts[0])
                        .with_to(accounts[1])
                        .with_nonce(nonce)
                        .with_value(U256::ONE)
                        .into(),
                )
                .await
                .unwrap()
                .get_receipt()
                .await
                .unwrap();
        }

        let mut invalid_state = source_api.serialized_state(false).await.unwrap();
        let pruned_block_hash = invalid_state
            .blocks
            .iter()
            .find(|block| {
                block.transactions.is_empty()
                    && block.header.transactions_root()
                        != alloy_consensus::constants::EMPTY_ROOT_HASH
            })
            .unwrap()
            .header
            .hash_slow();
        assert!(invalid_state.monad_block_participants.remove(&pruned_block_hash).is_some());

        let (target_api, _handle) = spawn(config()).await;
        target_api.anvil_set_balance(sentinel, U256::from(7)).await.unwrap();
        target_api.mine_one().await.unwrap();
        let original_best_hash = target_api.backend.best_hash();
        let original_best_number = target_api.backend.best_number();
        let original_block_env = target_api.backend.evm_env.read().block_env.clone();
        let original_balance = target_api.backend.current_balance(sentinel).await.unwrap();

        let err = target_api.backend.load_state(invalid_state).await.unwrap_err();
        assert!(matches!(err, super::BlockchainError::DataUnavailable));
        assert_eq!(target_api.backend.best_hash(), original_best_hash);
        assert_eq!(target_api.backend.best_number(), original_best_number);
        assert_eq!(target_api.backend.evm_env.read().block_env, original_block_env);
        assert_eq!(target_api.backend.current_balance(sentinel).await.unwrap(), original_balance);

        let outcome = target_api.backend.mine_block(vec![]).await.unwrap();
        assert_eq!(outcome.block_number, original_best_number + 1);
    }

    #[tokio::test]
    async fn trace_decoder_follows_executed_hardfork_for_cross_namespace_override() {
        let (api, _) = spawn(
            NodeConfig::test_tempo()
                .with_hardfork(Some(FoundryHardfork::Ethereum(EthereumHardfork::Prague))),
        )
        .await;

        let decoder = api.backend.call_trace_decoder();
        assert_eq!(decoder.hardfork(), Some(FoundryHardfork::Tempo(api.backend.tempo_hardfork())));
        // The refresh compares the same coerced value, so repeated calls stay stable.
        assert!(Arc::ptr_eq(&decoder, &api.backend.call_trace_decoder()));
    }

    #[cfg(feature = "monad")]
    #[tokio::test]
    async fn monad_trace_decoder_follows_resolved_hardfork() {
        let (monad_eight, _) = spawn(
            NodeConfig::test_monad()
                .with_hardfork(Some(foundry_evm_hardforks::MonadHardfork::MonadEight.into())),
        )
        .await;
        let stale_monad_nine = foundry_evm_traces::CallTraceDecoderBuilder::new()
            .with_hardfork(Some(foundry_evm_hardforks::MonadHardfork::MonadNine.into()))
            .build();
        *monad_eight.backend.call_trace_decoder.write() = Arc::new(stale_monad_nine);

        let decoder = monad_eight.backend.call_trace_decoder();
        assert_eq!(
            decoder.hardfork(),
            Some(foundry_evm_hardforks::MonadHardfork::MonadEight.into())
        );
        assert!(
            !decoder.labels.contains_key(&monad_evm2::reserve_balance::RESERVE_BALANCE_ADDRESS)
        );

        let (monad_nine, _) = spawn(
            NodeConfig::test_monad()
                .with_hardfork(Some(foundry_evm_hardforks::MonadHardfork::MonadNine.into())),
        )
        .await;
        let stale_monad_eight = foundry_evm_traces::CallTraceDecoderBuilder::new()
            .with_hardfork(Some(foundry_evm_hardforks::MonadHardfork::MonadEight.into()))
            .build();
        *monad_nine.backend.call_trace_decoder.write() = Arc::new(stale_monad_eight);

        let decoder = monad_nine.backend.call_trace_decoder();
        assert_eq!(
            decoder.hardfork(),
            Some(foundry_evm_hardforks::MonadHardfork::MonadNine.into())
        );
        assert_eq!(
            decoder
                .labels
                .get(&monad_evm2::reserve_balance::RESERVE_BALANCE_ADDRESS)
                .map(String::as_str),
            Some("ReserveBalance")
        );
    }

    #[cfg(feature = "base")]
    #[tokio::test]
    async fn base_trace_decoder_follows_resolved_upgrade() {
        let (azul, _) =
            spawn(NodeConfig::test_base().with_hardfork(Some(BaseUpgrade::Azul.into()))).await;
        let stale_beryl =
            CallTraceDecoderBuilder::new().with_hardfork(Some(BaseUpgrade::Beryl.into())).build();
        *azul.backend.call_trace_decoder.write() = Arc::new(stale_beryl);

        let decoder = azul.backend.call_trace_decoder();
        assert_eq!(decoder.hardfork(), Some(BaseUpgrade::Azul.into()));
        assert!(!decoder.labels.values().any(|label| label == "B20Factory"));
        assert!(!decoder.labels.values().any(|label| label == "ActivationRegistry"));

        let (beryl, _) =
            spawn(NodeConfig::test_base().with_hardfork(Some(BaseUpgrade::Beryl.into()))).await;
        let stale_azul =
            CallTraceDecoderBuilder::new().with_hardfork(Some(BaseUpgrade::Azul.into())).build();
        *beryl.backend.call_trace_decoder.write() = Arc::new(stale_azul);

        let decoder = beryl.backend.call_trace_decoder();
        assert_eq!(decoder.hardfork(), Some(BaseUpgrade::Beryl.into()));
        assert!(decoder.labels.values().any(|label| label == "B20Factory"));
        assert!(decoder.labels.values().any(|label| label == "ActivationRegistry"));
    }

    #[tokio::test]
    async fn tempo_storage_preserves_database_errors() {
        let (api, _handle) = spawn(NodeConfig::test_tempo().with_no_mining(true)).await;
        let source = Arc::new(eyre::eyre!("Tempo storage callback failed"));
        let error = api
            .backend
            .with_tempo_storage(|| Err::<(), _>(DatabaseError::AnyRequest(Arc::clone(&source))))
            .await
            .unwrap_err();
        let DatabaseError::AnyRequest(error) = error else {
            panic!("expected the original AnyRequest error");
        };
        assert!(Arc::ptr_eq(&source, &error));
    }

    // A cached account that is known not to exist is absent from the trie, so it gets the same
    // exclusion proof as an uncached one and zero hashes.
    #[test]
    fn prove_account_treats_not_existing_as_absent() {
        let address = Address::random();
        let mut db = AddressMap::default();
        db.insert(Address::random(), DbAccount::default());
        let uncached = super::prove_account(&db, address, &[B256::ZERO]);

        let mut not_existing = DbAccount::new_not_existing();
        not_existing.storage.insert(U256::ZERO, U256::ONE);
        db.insert(address, not_existing);
        let proof = super::prove_account(&db, address, &[B256::ZERO]);

        assert_eq!(proof, uncached);
        assert_eq!((proof.code_hash, proof.storage_hash), (B256::ZERO, B256::ZERO));
        assert_eq!(proof.storage_proof[0].value, U256::ZERO);
        assert!(proof.storage_proof[0].proof.is_empty());
    }

    // A block replay does not use the records of the block that replaced the block in a reorg.
    #[tokio::test(flavor = "multi_thread")]
    async fn block_replay_rejects_records_of_replacement_block() {
        let (api, handle) = spawn(NodeConfig::test()).await;
        let provider = handle.http_provider();
        api.mine_one().await.unwrap();
        let snapshot = api.evm_snapshot().await.unwrap();
        let from = handle.dev_accounts().next().unwrap();
        let tx = TransactionRequest::default().from(from).to(Address::random()).value(U256::ONE);
        let receipt = provider
            .send_transaction(WithOtherFields::new(tx))
            .await
            .unwrap()
            .get_receipt()
            .await
            .unwrap();
        let block = api.backend.get_block(receipt.block_number.unwrap()).unwrap();
        assert_eq!(api.backend.parity_trace_block(&block).unwrap().len(), 1);

        // Mine the same transaction in a replacement block.
        let raw = api.raw_transaction(receipt.transaction_hash).await.unwrap().unwrap();
        assert!(api.evm_revert(snapshot).await.unwrap());
        api.evm_set_next_block_timestamp(block.header.timestamp + 1).unwrap();
        provider.send_raw_transaction(&raw).await.unwrap().get_receipt().await.unwrap();
        let mined = api.backend.mined_transaction(receipt.transaction_hash).unwrap();
        assert_ne!(mined.block_hash, block.header.hash_slow());

        let err = api.backend.parity_trace_block(&block).unwrap_err();
        assert!(matches!(err, BlockchainError::TransactionNotFound), "{err:?}");
    }
}
