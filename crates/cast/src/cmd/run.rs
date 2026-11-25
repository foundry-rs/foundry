use super::{MAX_CONCURRENT_RPC_REQUESTS, fetch_code_via_rpc};
use crate::{
    debug::{ensure_remote_trace_context_unchanged, handle_traces, resolve_remote_trace_hardfork},
    evm_version::probe_evm_version,
    rpc_trace::{
        call_frame_to_arena, call_tracer_config, is_method_not_found_error, is_missing_state_error,
        is_missing_state_message,
    },
    traces::TraceKind,
    utils::{
        apply_chain_and_block_specific_env_changes_for_chain,
        apply_chain_specific_tx_replay_env_changes_for_chain, block_env_from_header,
    },
};
use alloy_consensus::{
    BlockHeader, EthereumTxEnvelope, Transaction, TxEip4844Variant,
    transaction::{Recovered, SignerRecoverable},
};
use alloy_eips::{BlockNumHash, eip7928::compute_block_access_list_hash};
use alloy_network::{
    AnyNetwork, AnyRpcBlock, AnyRpcTransaction, AnyTransactionReceipt, AnyTxEnvelope,
    BlockResponse, Network, ReceiptResponse, TransactionResponse, primitives::HeaderResponse,
};
use alloy_primitives::{
    Address, B256, Bytes, U256,
    map::{AddressHashMap, AddressSet, B256HashMap},
};
use alloy_provider::{Provider, ext::DebugApi};
use alloy_rpc_types::{
    BlockId, BlockTransactions,
    trace::geth::{CallFrame, GethDebugTracingOptions, GethTrace, PreStateConfig},
};
use alloy_transport::TransportError;
use clap::Parser;
use evm2::{
    EvmFeatures,
    evm::bal::{Bal, BlockAccessIndex},
};
use eyre::{Result, WrapErr};
use foundry_cli::{
    opts::{EtherscanOpts, RpcOpts, TracingArgs},
    utils::{TraceResult, init_progress},
};
use foundry_common::{
    SYSTEM_TRANSACTION_TYPE, is_known_system_transaction,
    provider::{ProviderBuilder, RetryProvider},
    shell,
};
use foundry_compilers::artifacts::EvmVersion;
use foundry_config::{
    Config, TracingConfig,
    figment::{
        self, Metadata, Profile,
        value::{Dict, Map},
    },
};
use foundry_evm::{
    core::evm::{
        EthEvmNetwork, EvmEnvFor, EvmFactoryFor, FoundryEvmFactory, FoundryEvmNetwork,
        FoundryTxConversion, TempoEvmNetwork, TxFor, TypesFor,
    },
    executors::{Executor, ExecutorBuilder, TracingExecutor},
    hardforks::FoundryHardfork,
    opts::{EvmOpts, ForkEndpointIdentity},
    traces::{InternalTraceMode, SparsedTraceArena, TraceContext, TraceRequirements},
};
use foundry_evm_networks::{NetworkConfigs, NetworkVariant, arbitrum};
use futures::{StreamExt, TryFutureExt, TryStreamExt};
use std::sync::Arc;

#[cfg(feature = "arc")]
use foundry_evm::core::evm::ArcEvmNetwork;
#[cfg(feature = "base")]
use foundry_evm::core::evm::BaseEvmNetwork;

#[cfg(feature = "monad")]
use foundry_common::MONAD_SYSTEM_ADDRESS;
#[cfg(feature = "monad")]
use foundry_evm::core::evm::{BlockContext, ChainFor, FoundryEvmExt, MonadEvmNetwork};

#[cfg(feature = "optimism")]
use foundry_evm::core::evm::OpEvmNetwork;

/// Points at the remote trace when a transaction cannot be replayed locally.
const REMOTE_TRACE_HINT: &str = "`--debug-trace-transaction` renders the node's own trace instead";

/// CLI arguments for `cast run`.
#[derive(Clone, Debug, Parser)]
pub struct RunArgs {
    /// The transaction hash.
    tx_hash: String,

    /// Opens the transaction in the debugger.
    #[arg(long, short)]
    debug: bool,

    /// Print out opcode traces.
    #[arg(long, short)]
    trace_printer: bool,

    /// Executes the transaction only with the state from the previous block.
    ///
    /// May result in different results than the live execution!
    #[arg(long)]
    quick: bool,

    /// Do not use the block access list (BAL) of the transaction's block.
    ///
    /// If the node serves an EIP-7928 block access list, cast reads the transaction's prestate
    /// from it instead of replaying the earlier transactions of the block. With this flag, the
    /// block is always replayed.
    #[arg(long)]
    no_bal: bool,

    /// Whether to attempt local replay of system transactions.
    ///
    /// Without this flag, ordinary block replay leaves out system transactions mined before the
    /// target and warns about each one. ArbOS internal transactions (type `0x6a`) are always left
    /// out without a warning. Replay support depends on the selected network. Canonical Monad
    /// system transactions are replayed regardless of this flag.
    #[arg(long, alias = "sys")]
    replay_system_txes: bool,

    /// Use debug_traceTransaction to fetch the prestate instead of replaying the block.
    ///
    /// This is significantly faster than replaying all previous transactions in the block, but
    /// requires the node to expose the `debug_` namespace (most public RPCs don't). If the call
    /// or response can't be used, cast silently falls back to the block access list, then to
    /// replaying the block.
    #[arg(long, default_value_t = false)]
    prestate_tracer: bool,

    /// Fetch the transaction's trace from the node via `debug_traceTransaction` (callTracer) and
    /// render it, instead of re-executing the transaction locally.
    ///
    /// This skips the block replay entirely, so it is fast and reflects exactly what happened
    /// on-chain, including chain-specific EVM behavior a local replay may not reproduce, but it
    /// requires the node to expose the `debug_` namespace. The result is a call-tree view:
    /// nested calls, value, gas, emitted logs and revert data. It does not provide the
    /// opcode-level detail of a local run, so the local-execution-only flags (`--debug`,
    /// `--decode-internal`, `--trace-printer`, `--quick`, `--no-bal`, `--prestate-tracer`,
    /// `--evm-version`, `--hardfork`) do not apply.
    #[arg(
        long,
        default_value_t = false,
        conflicts_with_all = ["debug", "decode_internal", "trace_printer", "quick", "no_bal", "prestate_tracer", "evm_version", "hardfork"]
    )]
    debug_trace_transaction: bool,

    #[command(flatten)]
    tracing: TracingArgs,

    /// Deprecated short alias for `--labels`.
    #[arg(short = 'l', value_name = "ADDRESS:LABEL", hide = true)]
    legacy_labels: Vec<String>,

    #[command(flatten)]
    etherscan: EtherscanOpts,

    #[command(flatten)]
    rpc: RpcOpts,

    /// The EVM version to use.
    ///
    /// Overrides the version specified in the config.
    #[arg(long)]
    evm_version: Option<EvmVersion>,

    /// The hardfork to replay the block with, instead of the one active at the block.
    ///
    /// Network-specific hardforks must be namespaced, for example `tempo:T5`.
    #[arg(long, value_name = "HARDFORK", conflicts_with = "evm_version")]
    hardfork: Option<FoundryHardfork>,

    /// Use current project artifacts for trace decoding.
    #[arg(long, visible_alias = "la")]
    pub with_local_artifacts: bool,

    /// Disable block gas limit check.
    ///
    /// Always implied: a mined transaction already passed its chain's own check.
    #[arg(long)]
    pub disable_block_gas_limit: bool,

    /// Enable the tx gas limit checks as imposed by Osaka (EIP-7825) and Amsterdam (EIP-8037).
    #[arg(long)]
    pub enable_tx_gas_limit: bool,
}

/// Target transaction resolved up front by [`RunArgs::fetch_target`], before any per-network
/// preparation.
struct TargetFetch {
    tx: AnyRpcTransaction,
    provider: RetryProvider,
}

/// Where the state right before the target transaction comes from.
///
/// `RunArgs::prepare` picks the first source that applies, in this order: `--quick`, a
/// prestate trace (`--prestate-tracer`), the block's access list, and finally replaying the
/// earlier transactions of the block.
enum PrestateSource {
    /// `--quick`: the target executes directly on the parent block's state.
    ParentState,
    /// The prestate returned by `debug_traceTransaction` was applied to the executor.
    PrestateTrace,
    /// The block access list of the target's block, from which the backend reads the writes of
    /// the earlier transactions.
    BlockAccessList(Arc<Bal>),
    /// The transactions before the target in its block are replayed.
    BlockReplay,
}

impl PrestateSource {
    /// Whether the transactions before the target are executed by a block replay.
    ///
    /// Only the ordinary path reads a block access list; other paths, such as Monad's, still
    /// replay the block prefix.
    const fn replays_prefix(&self) -> bool {
        matches!(self, Self::BlockAccessList(_) | Self::BlockReplay)
    }
}

/// Chain-specific gas limits for transactions replayed by `cast run`.
enum ReplayGasLimits {
    Unchanged,
    Nitro(B256HashMap<u64>),
}

/// State assembled by [`RunArgs::prepare`] and consumed by the network-specific `execute_*`
/// methods below.
struct PreparedRun<FEN: FoundryEvmNetwork> {
    args: RunArgs,
    config: Box<Config>,
    tracing: TracingConfig,
    tx: AnyRpcTransaction,
    block: Option<AnyRpcBlock>,
    evm_env: EvmEnvFor<FEN>,
    executor: TracingExecutor<FEN>,
    trace_context: TraceContext,
    /// Where the state right before the target transaction comes from.
    prestate: PrestateSource,
    replay_gas_limits: ReplayGasLimits,
    /// The target's receipt, which the replay is checked against.
    receipt: Option<AnyTransactionReceipt>,
    /// Provider of the Monad-specific `execute_monad` path.
    #[cfg(feature = "monad")]
    monad_provider: RetryProvider,
}

impl RunArgs {
    fn resolve_tracing(&self, config: &TracingConfig, verbosity: u8) -> TracingConfig {
        if self.debug_trace_transaction {
            self.tracing.resolve_call_tracer(config, verbosity)
        } else {
            self.tracing.resolve(config, verbosity)
        }
    }

    /// Applies the network and tracing options to `config` and returns the resolved tracing
    /// config.
    fn configure_tracing(&mut self, config: &mut Config, evm_opts: &EvmOpts) -> TracingConfig {
        config.networks = evm_opts.networks;
        self.tracing.labels.append(&mut self.legacy_labels);
        config.tracing = self.resolve_tracing(&config.tracing, shell::verbosity());
        config.tracing.clone()
    }

    /// Executes the transaction by replaying it
    ///
    /// This replays the entire block the transaction was mined in unless `quick` is set to true
    /// or the node serves a block access list for the block.
    ///
    /// Note: This executes the transaction(s) as is: Cheatcodes are disabled
    pub async fn run(self) -> Result<()> {
        let figment = self.rpc.clone().into_figment(self.with_local_artifacts).merge(&self);
        let (mut config, mut evm_opts) = super::load_cast_config_and_evm_opts(figment)?;
        if config.eth_rpc_url.is_none()
            && let Some(chain) = self.etherscan.chain
        {
            let alias = chain.to_string();
            if config.rpc_endpoints.contains_key(&alias) {
                config.eth_rpc_url = Some(alias);
            }
        }
        evm_opts.fork_url = Some(config.get_rpc_url_or_localhost_http()?.into_owned());

        // Auto-detect network from fork chain ID when not explicitly configured.
        evm_opts.infer_network_from_fork().await?;
        super::validate_hardfork_network(self.hardfork, evm_opts.networks)?;

        if self.debug_trace_transaction {
            return self.remote_trace(config, evm_opts).await;
        }

        self.replay(config, evm_opts).await.map_err(|err| {
            if err.chain().any(|cause| is_missing_state_message(&cause.to_string())) {
                err.wrap_err(
                    "the RPC endpoint does not have the historical state for the transaction's \
                     block; use an archive endpoint",
                )
            } else {
                err
            }
        })
    }

    /// Replays the transaction locally with the EVM of its network.
    async fn replay(self, config: Box<Config>, evm_opts: EvmOpts) -> Result<()> {
        match evm_opts.networks.execution_network() {
            NetworkVariant::Tempo => {
                self.run_with_evm(config, evm_opts, ExecutorBuilder::<TempoEvmNetwork>::new()).await
            }
            #[cfg(feature = "arc")]
            NetworkVariant::Arc => {
                self.run_with_evm(config, evm_opts, ExecutorBuilder::<ArcEvmNetwork>::new()).await
            }
            #[cfg(feature = "base")]
            NetworkVariant::Base => {
                self.run_with_evm(config, evm_opts, ExecutorBuilder::<BaseEvmNetwork>::new()).await
            }
            #[cfg(feature = "monad")]
            NetworkVariant::Monad => {
                let target = self.fetch_target(&config).await?;
                let mut run = self
                    .prepare::<MonadEvmNetwork>(
                        config,
                        evm_opts,
                        target,
                        ExecutorBuilder::<MonadEvmNetwork>::new(),
                    )
                    .await?;
                let result = run.execute_monad().await?;
                run.finish(result).await
            }
            #[cfg(feature = "optimism")]
            NetworkVariant::Optimism => {
                self.run_with_evm(config, evm_opts, ExecutorBuilder::<OpEvmNetwork>::new()).await
            }
            NetworkVariant::Ethereum => {
                self.run_with_evm(config, evm_opts, ExecutorBuilder::<EthEvmNetwork>::new()).await
            }
        }
    }

    async fn run_with_evm<FEN: FoundryEvmNetwork>(
        self,
        config: Box<Config>,
        evm_opts: EvmOpts,
        executor_builder: ExecutorBuilder<FEN>,
    ) -> Result<()> {
        let target = self.fetch_target(&config).await?;
        let endpoint_is_anvil = evm_opts
            .fork_endpoint
            .as_ref()
            .is_some_and(|identity| identity.reported_hardfork.is_some());
        if let Some(chain) = target.tx.chain_id().map(alloy_chains::Chain::from_id)
            && chain.is_elastic()
            && !endpoint_is_anvil
        {
            eyre::bail!(
                "{chain} executes EraVM bytecode, which cannot be replayed locally; \
                 {REMOTE_TRACE_HINT}"
            );
        }
        if is_system_transaction(&target.tx) && !self.replay_system_txes {
            eyre::bail!(
                "{:?} is a system transaction.\nReplaying system transactions is currently not supported.",
                target.tx.tx_hash()
            );
        }
        let mut run = self.prepare::<FEN>(config, evm_opts, target, executor_builder).await?;
        let result = run.execute_ordinary()?;
        run.finish(result).await
    }

    /// `AnyNetwork` rather than `FEN::Network`: chains such as Arbitrum, Celo and the OP-stack
    /// forks Foundry does not route to a dedicated network put transaction types the strict
    /// Ethereum envelope cannot decode into every block, which would fail the full block fetch in
    /// `prepare` for the whole chain. Execution still uses `FEN`.
    async fn fetch_target(&self, config: &Config) -> Result<TargetFetch> {
        let compute_units_per_second = if self.rpc.common.no_rpc_rate_limit {
            Some(u64::MAX)
        } else {
            self.rpc.common.compute_units_per_second
        };
        let provider = ProviderBuilder::<AnyNetwork>::from_config(config)?
            .compute_units_per_second_opt(compute_units_per_second)
            .build()?;
        let tx_hash = self.tx_hash.parse().wrap_err("invalid tx hash")?;
        let tx = provider
            .get_transaction_by_hash(tx_hash)
            .await
            .wrap_err_with(|| format!("tx not found: {tx_hash:?}"))?
            .ok_or_else(|| eyre::eyre!("tx not found: {tx_hash:?}"))?;
        ensure_requested_transaction(tx_hash, &tx)?;
        Ok(TargetFetch { tx, provider })
    }

    /// Fetches the trace from the node via `debug_traceTransaction` (callTracer) instead of
    /// re-executing the transaction locally. The node already holds the transaction's exact
    /// pre-state and EVM rules, so this needs no block replay and no local executor; it also
    /// handles system transactions.
    async fn remote_trace(mut self, mut config: Box<Config>, evm_opts: EvmOpts) -> Result<()> {
        let TargetFetch { tx, provider } = self.fetch_target(&config).await?;
        let tx_hash = tx.tx_hash();
        let tracing = self.configure_tracing(&mut config, &evm_opts);
        let with_local_artifacts = self.with_local_artifacts;

        let endpoint_identity = evm_opts.fork_endpoint_identity().await?;
        let tx_inclusion = tx
            .block_hash_num()
            .ok_or_else(|| eyre::eyre!("tx may still be pending: {:?}", tx_hash))?;

        let frame = call_tracer_frame(
            provider
                .debug_trace_transaction(
                    tx_hash,
                    GethDebugTracingOptions::call_tracer(call_tracer_config()),
                )
                .await,
            "debug_traceTransaction",
            "drop `--debug-trace-transaction` to re-execute the transaction locally",
            "the transaction's block; use an archive endpoint",
        )?;

        let receipt = provider
            .get_transaction_receipt(tx_hash)
            .await?
            .ok_or_else(|| eyre::eyre!("tx receipt not found: {:?}", tx_hash))?;
        ensure_requested_receipt(tx_hash, &receipt)?;
        ensure_remote_transaction_inclusion(
            tx_hash,
            tx_inclusion,
            receipt.block_hash_num(),
            "transaction receipt",
        )?;

        let transaction_block = provider.get_block_by_hash(tx_inclusion.hash).await?;
        ensure_remote_transaction_inclusion(
            tx_hash,
            tx_inclusion,
            transaction_block.as_ref().map(|block| block.header().num_hash()),
            "block fetched by hash",
        )?;

        let root_create_address = Transaction::to(&tx)
            .is_none()
            .then(|| receipt.contract_address().unwrap_or_else(|| tx.from().create(tx.nonce())));
        let result = call_frame_trace_result(
            &frame,
            root_create_address,
            receipt.status(),
            receipt.gas_used(),
        );

        // Local-artifact labeling matches deployed runtime bytecode against the project
        // artifacts. There is no local executor on this path, so fetch the code over RPC for the
        // addresses in the trace, at the transaction's block. Skip the extra round-trips unless
        // local artifacts were requested.
        let contracts_bytecode = if with_local_artifacts {
            fetch_transaction_contracts_bytecode_via_rpc(
                &provider,
                &result,
                tx_hash,
                BlockId::hash(tx_inclusion.hash),
            )
            .await
        } else {
            Default::default()
        };

        let final_endpoint_identity = evm_opts.fork_endpoint_identity().await?;
        ensure_remote_trace_context_unchanged(&endpoint_identity, &final_endpoint_identity)?;

        let current_tx = provider.get_transaction_by_hash(tx_hash).await?;
        if let Some(current_tx) = &current_tx {
            ensure_requested_transaction(tx_hash, current_tx)?;
        }
        ensure_remote_transaction_inclusion(
            tx_hash,
            tx_inclusion,
            current_tx.and_then(|tx| tx.block_hash_num()),
            "transaction lookup",
        )?;
        let canonical_block = provider.get_block_by_number(tx_inclusion.number.into()).await?;
        ensure_remote_transaction_inclusion(
            tx_hash,
            tx_inclusion,
            canonical_block.as_ref().map(|block| block.header().num_hash()),
            "canonical block lookup",
        )?;
        handle_traces(
            result,
            &config,
            remote_trace_context(
                &config,
                &endpoint_identity,
                transaction_block.map(|block| block.header().timestamp()),
            ),
            &contracts_bytecode,
            &tracing,
            with_local_artifacts,
            false,
        )
        .await
    }

    async fn prepare<FEN: FoundryEvmNetwork>(
        mut self,
        mut config: Box<Config>,
        evm_opts: EvmOpts,
        target: TargetFetch,
        executor_builder: ExecutorBuilder<FEN>,
    ) -> Result<PreparedRun<FEN>> {
        let TargetFetch { tx, provider } = target;
        let tx_hash = tx.tx_hash();
        let tracing = self.configure_tracing(&mut config, &evm_opts);

        let tx_block_number = tx
            .block_number()
            .ok_or_else(|| eyre::eyre!("tx may still be pending: {:?}", tx_hash))?;

        // we need to fork off the parent block
        config.fork_block_number = Some(tx_block_number - 1);

        let create2_deployer = evm_opts.create2_deployer;
        let fork_prefetch = evm_opts.fork_prefetch;
        let (block, receipt, mut fork) = tokio::try_join!(
            // fetch the block the transaction was mined in
            provider.get_block(tx_block_number.into()).full().into_future().map_err(Into::into),
            // The receipt only backs the check after the replay, so a failed lookup skips that
            // check instead of failing the run; a receipt for another transaction fails the run.
            async { Ok(provider.get_transaction_receipt(tx_hash).await.ok().flatten()) },
            TracingExecutor::<FEN>::get_fork(&mut config, evm_opts)
        )?;
        if let Some(receipt) = &receipt {
            ensure_requested_receipt(tx_hash, receipt)?;
        }
        let chain = fork.context().chain();
        let networks = fork.context().networks();

        let mut evm_version = self.evm_version;
        // Mined transactions already passed the block gas limit check their chain applies, and
        // some chains admit transactions whose gas limit exceeds it: BSC validator transactions
        // carry a gas limit of `i64::MAX`. Re-applying the check can only reject a transaction
        // the chain accepted.
        fork.evm_env.set_feature(EvmFeatures::BLOCK_GAS_LIMIT_CHECK, false);

        fork.evm_env.block.number = U256::from(tx_block_number);

        let mut parent_beacon_block_root = None;
        if let Some(block) = &block {
            fork.evm_env.block = block_env_from_header::<TypesFor<FEN>>(block.header());
            fork.pin_block_hardfork(block.header().timestamp(), block.header().mix_hash());
            parent_beacon_block_root = block.header().parent_beacon_block_root();

            // Unless explicitly configured, resolve the correct spec for the block using the same
            // approach as reth: walk known chain activation conditions to find the latest active
            // fork. For unknown chains, probe the node for the features it executes at the block,
            // falling back to a blob-gas heuristic if the node rejects the probe.
            if evm_version.is_none()
                && config.hardfork.is_none()
                && FoundryHardfork::from_chain_and_timestamp(chain.id(), block.header().timestamp())
                    .is_none()
            {
                let probed = probe_evm_version(&provider, BlockId::number(tx_block_number)).await;
                evm_version = probed.or_else(|| {
                    block.header().excess_blob_gas().is_some().then_some(EvmVersion::Cancun)
                });
            }
            apply_chain_and_block_specific_env_changes_for_chain::<AnyNetwork, _>(
                &mut fork.evm_env,
                block,
                chain.id(),
                config.networks,
            );
        }
        fork.resolve_spec(&config, evm_version);
        fork.extend_precompile_labels(&mut config);

        // Replays enforce the chain's contract size limits rather than Foundry's unlimited
        // default. Under EIP-8037 the EIP-7825 cap divides a transaction's gas into regular gas and
        // the state gas reservoir instead of limiting it, so the replay keeps the chain's cap to
        // divide it like the chain.
        let default_version =
            EvmFactoryFor::<FEN>::default().version(fork.evm_env.spec, fork.evm_env.chain_id());
        fork.evm_env.version.max_code_size = default_version.max_code_size;
        fork.evm_env.version.max_initcode_size = default_version.max_initcode_size;
        if fork.evm_env.version.feature(EvmFeatures::EIP8037) {
            fork.evm_env.version.tx_gas_limit_cap = default_version.tx_gas_limit_cap;
        }

        apply_chain_specific_tx_replay_env_changes_for_chain(&mut fork.evm_env, chain.id());

        let trace_context = fork.context();

        let mut executor = fork.into_executor(
            executor_builder,
            TraceRequirements::none(),
            create2_deployer,
            None,
        )?;
        executor.inspector_mut().fork_prefetch(fork_prefetch);
        // The fork is pinned to the parent block, but the replayed transactions execute in the
        // target's block, which block queries such as Arbitrum's `ArbSys.arbBlockNumber()` must
        // report.
        executor.backend_mut().set_fork_block_number_override(tx_block_number);

        let evm_env = *executor.evm_env();
        // EIP-6780 activates with Cancun in every network family.
        let is_cancun = evm_env.version.feature(EvmFeatures::EIP6780);

        if let Some(parent_beacon_block_root) =
            parent_beacon_block_root_for_network(networks, is_cancun, parent_beacon_block_root)
        {
            executor.apply_beacon_root(parent_beacon_block_root)?;
        }

        // Set the state to the moment right before the transaction.
        //
        // When `--prestate-tracer` is set, opportunistically try to fetch the prestate directly
        // via `debug_traceTransaction` (much faster than replaying the block). This requires the
        // `debug_` namespace, which most nodes don't expose, so it is opt-in and silently falls
        // back to the block access list, then to replaying previous transactions in the block,
        // if the call or parsing fails.
        let mut prestate =
            if self.quick { PrestateSource::ParentState } else { PrestateSource::BlockReplay };
        if matches!(prestate, PrestateSource::BlockReplay) && self.prestate_tracer {
            trace!(?tx_hash, "attempting to fetch prestate via debug_traceTransaction");
            match provider
                .debug_trace_transaction(
                    tx_hash,
                    GethDebugTracingOptions::prestate_tracer(PreStateConfig::default()),
                )
                .await
            {
                Ok(trace) => match trace.try_into_pre_state_frame() {
                    Ok(pre_state_frame) => {
                        executor.apply_prestate_trace(pre_state_frame.into_pre_state())?;
                        prestate = PrestateSource::PrestateTrace;
                        trace!("prestate trace applied successfully, skipping block replay");
                    }
                    Err(err) => {
                        trace!(%err, "failed to parse prestate trace response");
                    }
                },
                Err(err) => {
                    trace!(?err, "debug_traceTransaction failed, falling back to block replay");
                }
            }
        }

        // A block access list (BAL) records every state write of the block by transaction index,
        // so the target's prestate can be read from it instead of replaying the earlier
        // transactions. Before Cancun, SELFDESTRUCT wipes storage the list does not enumerate.
        // Explicit execution rules must replay the prefix: canonical writes may differ under
        // the requested EVM version or hardfork.
        if matches!(prestate, PrestateSource::BlockReplay)
            && !self.no_bal
            && self.evm_version.is_none()
            && config.hardfork.is_none()
            && is_cancun
            && let Some(block) = &block
            && let Some(bal) = fetch_block_access_list(&provider, block).await?
        {
            prestate = PrestateSource::BlockAccessList(bal);
        }

        let mut replay_tx_hashes = vec![tx_hash];
        if matches!(prestate, PrestateSource::BlockReplay)
            && let Some(block) = &block
        {
            replay_tx_hashes.extend(
                full_transactions(block)?
                    .iter()
                    .take_while(|tx| tx.tx_hash() != tx_hash)
                    .filter(|tx| {
                        !is_arbos_internal_transaction(tx)
                            && (!is_system_transaction(tx) || self.replay_system_txes)
                    })
                    .map(TransactionResponse::tx_hash),
            );
        }
        let replay_gas_limits =
            ReplayGasLimits::fetch(chain.id(), &provider, replay_tx_hashes).await?;

        Ok(PreparedRun {
            args: self,
            config,
            tracing,
            tx,
            block,
            evm_env,
            executor,
            trace_context,
            prestate,
            replay_gas_limits,
            receipt,
            #[cfg(feature = "monad")]
            monad_provider: provider,
        })
    }
}

/// Fetches the block access list of `block`, if the node serves one that matches the header.
async fn fetch_block_access_list(
    provider: &RetryProvider,
    block: &AnyRpcBlock,
) -> Result<Option<Arc<Bal>>> {
    let header = block.header();
    let bal = match provider.get_block_access_list(BlockId::hash(header.hash)).await {
        Ok(Some(bal)) => bal,
        Ok(None) => return Ok(None),
        Err(err) => {
            trace!(%err, "block access list unavailable, falling back to block replay");
            return Ok(None);
        }
    };
    if let Some(hash) = header.block_access_list_hash()
        && compute_block_access_list_hash(&bal) != hash
    {
        sh_warn!(
            "block access list of block {} does not match its header, replaying the block instead",
            header.number()
        )?;
        return Ok(None);
    }
    Ok(Some(Arc::new(Bal::try_from(bal).wrap_err("invalid block access list")?)))
}

impl<FEN: FoundryEvmNetwork> PreparedRun<FEN> {
    fn transaction(&self, tx: &AnyRpcTransaction) -> Result<Recovered<TxFor<FEN>>> {
        match self.replay_gas_limits.apply(tx)? {
            Some(tx) => TypesFor::<FEN>::tx_from_any_rpc(&tx),
            None => TypesFor::<FEN>::tx_from_any_rpc(tx),
        }
    }

    /// Prepares the executor for the target transaction: enables tracing and, when the sender
    /// was forged, disables the balance check.
    fn prepare_target(&mut self) {
        self.executor.set_trace_requirements(trace_requirements(self.args.debug, &self.tracing));
        self.executor.set_trace_printer(self.args.trace_printer);

        let sender_is_forged = match &*self.tx.inner.inner {
            AnyTxEnvelope::Ethereum(inner) => {
                inner.recover_signer().is_ok_and(|signer| signer != self.tx.from())
            }
            AnyTxEnvelope::Unknown(_) => true,
        };
        if sender_is_forged {
            self.evm_env.set_feature(EvmFeatures::BALANCE_CHECK, false);
        }
    }

    /// Returns the index of the target transaction in its block.
    fn target_index(&self) -> Result<usize> {
        let Some(block) = &self.block else { return Ok(0) };
        full_transactions(block)?
            .iter()
            .position(|candidate| candidate.tx_hash() == self.tx.tx_hash())
            .ok_or_else(|| {
                eyre::eyre!("transaction {:?} is missing from its block", self.tx.tx_hash())
            })
    }

    /// Calls `f` for every transaction mined before the target, unless the block replay was
    /// skipped (`--quick` or an applied prestate trace).
    fn for_each_prefix_transaction(
        &self,
        target_index: usize,
        mut f: impl FnMut(usize, &AnyRpcTransaction) -> Result<()>,
    ) -> Result<()> {
        if !self.prestate.replays_prefix() {
            return Ok(());
        }
        sh_status!("Executing previous transactions from the block.")?;
        let Some(block) = &self.block else { return Ok(()) };
        let txs = full_transactions(block)?;
        let pb = init_progress(txs.len() as u64, "tx");
        for (index, tx) in txs.iter().take(target_index).enumerate() {
            if let Some(to) = Transaction::to(tx) {
                trace!(tx=?tx.tx_hash(), ?to, "preparing previous call transaction");
            } else {
                trace!(tx=?tx.tx_hash(), "preparing previous create transaction");
            }
            f(index, tx)?;
            pb.set_position((index + 1) as u64);
        }
        Ok(())
    }

    fn trace_kind(&self) -> TraceKind {
        if let Some(to) = Transaction::to(&self.tx) {
            trace!(tx=?self.tx.tx_hash(), ?to, "executing call transaction");
            TraceKind::Execution
        } else {
            trace!(tx=?self.tx.tx_hash(), "executing create transaction");
            TraceKind::Deployment
        }
    }

    fn execute_ordinary(&mut self) -> Result<TraceResult> {
        // Decode the target transaction before replaying the block: an envelope this build
        // can't decode should fail fast.
        let target = self.transaction(&self.tx).wrap_err_with(|| {
            format!(
                "cannot replay transaction {:?} locally; {REMOTE_TRACE_HINT}",
                self.tx.tx_hash()
            )
        })?;
        let target_index = self.target_index()?;
        self.prepare_target();

        let mut replay = Vec::new();
        if let PrestateSource::BlockAccessList(bal) = &self.prestate {
            let bal = Arc::clone(bal);
            // Index 0 holds the pre-block system writes and transaction `i` is index `i + 1`, so
            // reads positioned at the target's own index see exactly the earlier writes.
            trace!("reading prestate from block access list, skipping block replay");
            self.executor
                .backend_mut()
                .set_bal(bal, BlockAccessIndex::new(target_index as u64 + 1));
        } else {
            let block_number = self.evm_env.block.number;
            let replay_system_txes = self.args.replay_system_txes;
            let mut skipped_system_txes = Vec::new();
            self.for_each_prefix_transaction(target_index, |_, tx| {
                // ArbOS internal transactions open every Arbitrum block, Orbit chains included,
                // and also report batch postings mid-block. They update ArbOS bookkeeping, which
                // the replay cannot execute, so they are left out without a warning.
                if is_arbos_internal_transaction(tx) {
                    return Ok(());
                }
                if !is_system_transaction(tx) || replay_system_txes {
                    let replayed = self.transaction(tx).wrap_err_with(|| {
                        format!(
                            "Failed to prepare transaction: {:?} in block {}; `--quick` skips the \
                             transactions before the target, and {REMOTE_TRACE_HINT}",
                            tx.tx_hash(),
                            block_number
                        )
                    })?;
                    replay.push((tx.tx_hash(), replayed));
                } else {
                    skipped_system_txes.push(tx.tx_hash());
                }
                Ok(())
            })?;
            if !skipped_system_txes.is_empty() {
                sh_warn!(
                    "the replay skips system transactions before the target, so their state \
                     changes are missing: {skipped_system_txes:?}; `--replay-system-txes` \
                     attempts local replay where supported; {REMOTE_TRACE_HINT}"
                )?;
            }
        }
        let result = self.executor.transact_with_block_replay(
            self.evm_env,
            &target,
            Transaction::kind(&self.tx),
            &replay,
        )?;
        let trace_kind = self.trace_kind();
        trace!(tx_hash=?self.tx.tx_hash(), "completed execution");
        Ok(TraceResult::from_raw(result, trace_kind))
    }

    async fn finish(self, result: TraceResult) -> Result<()> {
        let contracts_bytecode = fetch_contracts_bytecode_from_trace(&self.executor, &result);
        let (success, gas_used) = (result.success, result.gas_used);
        handle_traces(
            result,
            &self.config,
            self.trace_context,
            &contracts_bytecode,
            &self.tracing,
            self.args.with_local_artifacts,
            self.args.debug,
        )
        .await?;
        self.warn_on_receipt_mismatch(success, gas_used)
    }

    /// Warns when the replay does not reproduce the target's receipt.
    ///
    /// A replay diverges when the chain applies rules the local EVM does not model or the replay
    /// starts from different state, and the trace alone gives no sign of it.
    fn warn_on_receipt_mismatch(&self, success: bool, gas_used: u64) -> Result<()> {
        let Some(receipt) = &self.receipt else { return Ok(()) };
        let outcome = |success: bool| if success { "succeeded" } else { "reverted" };
        let mut differences = Vec::new();
        if receipt.status() != success {
            differences.push(format!(
                "it {} on-chain but {} in the replay",
                outcome(receipt.status()),
                outcome(success)
            ));
        }
        if let Some(expected) = self.expected_replay_gas(receipt)
            && expected != gas_used
        {
            differences
                .push(format!("it used {expected} gas on-chain but {gas_used} in the replay"));
        }
        if differences.is_empty() {
            return Ok(());
        }
        let hint = if self.args.quick {
            "`--quick` skips the transactions before it in the block, which can change the result; \
             run without it to replay them first"
        } else {
            "The chain may apply rules the replay does not model; `--debug-trace-transaction` \
             shows the node's own trace if it exposes the `debug` namespace"
        };
        sh_warn!(
            "the replay does not match the transaction's receipt: {}. {hint}.",
            differences.join(", and ")
        )
    }

    /// Returns the gas the replay should report for `receipt`, or `None` if the receipt does not
    /// record the gas the transaction executed.
    fn expected_replay_gas(&self, receipt: &AnyTransactionReceipt) -> Option<u64> {
        // Monad charges the full gas limit and reports it as the gas used.
        if self.trace_context.networks().is_monad() {
            return None;
        }
        let gas_used = receipt.gas_used();
        if arbitrum::is_arbitrum_chain(self.trace_context.chain().id()) {
            // Nitro folds the L1 posting cost into the receipt's gas used.
            let l1_gas_used =
                parse_nitro_l1_gas_used(receipt.other_fields().get("gasUsedForL1")).ok()?;
            return gas_used.checked_sub(l1_gas_used);
        }
        Some(gas_used)
    }
}

#[cfg(feature = "monad")]
impl PreparedRun<MonadEvmNetwork> {
    async fn execute_monad(&mut self) -> Result<TraceResult> {
        // Monad protocol system transactions replay as the protocol system calls they are; the
        // replay rejects a non-canonical envelope from the system sender.
        if self.tx.from() != MONAD_SYSTEM_ADDRESS
            && is_system_transaction(&self.tx)
            && !self.args.replay_system_txes
        {
            eyre::bail!(
                "{:?} is a system transaction.\nReplaying system transactions is currently not supported.",
                self.tx.tx_hash()
            );
        }
        let block = self.block.as_ref().ok_or_else(|| {
            eyre::eyre!(
                "block {} is required to reconstruct transaction context",
                self.evm_env.block.number
            )
        })?;
        let block_context = BlockContext::<MonadEvmNetwork>::fetch(&self.monad_provider, block)
            .await
            .wrap_err_with(|| {
                format!(
                    "cannot replay transaction {:?} locally; {REMOTE_TRACE_HINT}",
                    self.tx.tx_hash()
                )
            })?;
        // Decode the target transaction before replaying the block: an envelope this build
        // can't decode should fail fast, not after paying for the entire prior-transaction
        // replay.
        let target = self.transaction(&self.tx)?;
        let target_index = self.target_index()?;
        self.prepare_target();

        let mut replay = Vec::new();
        let replay_system_txes = self.args.replay_system_txes;
        self.for_each_prefix_transaction(target_index, |_, tx| {
            // Canonical protocol transactions always replay; other system transactions only
            // with `--replay-system-txes`.
            let replayed = self.transaction(tx)?;
            if !is_system_transaction(tx)
                || replay_system_txes
                || ChainFor::<MonadEvmNetwork>::is_protocol_transaction(&replayed)
            {
                replay.push((tx.tx_hash(), replayed));
            }
            Ok(())
        })?;
        // The replay records each prefix transaction into the context, so it starts at the
        // beginning of the block; without a prefix, the target takes its own position.
        let position = if replay.is_empty() { target_index } else { 0 };
        let result = self.executor.transact_with_monad_block_replay(
            self.evm_env,
            &target,
            Transaction::kind(&self.tx),
            &replay,
            block_context.before_transaction(position)?,
        )?;
        Ok(TraceResult::from_raw(result, self.trace_kind()))
    }
}

fn is_system_transaction(tx: &AnyRpcTransaction) -> bool {
    is_known_system_transaction(tx) || tx.transaction_type() == Some(SYSTEM_TRANSACTION_TYPE)
}

fn is_arbos_internal_transaction(tx: &AnyRpcTransaction) -> bool {
    tx.transaction_type() == Some(arbitrum::ARBITRUM_INTERNAL_TX_TYPE)
}

fn full_transactions(block: &AnyRpcBlock) -> Result<&[AnyRpcTransaction]> {
    let BlockTransactions::Full(txs) = block.transactions() else {
        eyre::bail!("Could not get block txs");
    };
    Ok(txs)
}

impl ReplayGasLimits {
    async fn fetch(chain_id: u64, provider: &RetryProvider, tx_hashes: Vec<B256>) -> Result<Self> {
        if !foundry_evm_networks::arbitrum::is_arbitrum_chain(chain_id) {
            return Ok(Self::Unchanged);
        }

        let gas_used = futures::stream::iter(tx_hashes)
            .map(|tx_hash| fetch_nitro_l1_gas_used(provider, tx_hash))
            .buffer_unordered(MAX_CONCURRENT_RPC_REQUESTS)
            .try_collect()
            .await?;
        Ok(Self::Nitro(gas_used))
    }

    /// Returns `tx` with its replay gas limit, or `None` if it replays unchanged.
    fn apply(&self, tx: &AnyRpcTransaction) -> Result<Option<AnyRpcTransaction>> {
        let Self::Nitro(l1_gas_used) = self else { return Ok(None) };
        let tx_hash = tx.tx_hash();
        let l1_gas_used = l1_gas_used
            .get(&tx_hash)
            .ok_or_else(|| eyre::eyre!("receipt not found for Nitro transaction {tx_hash:?}"))?;
        let gas_limit = nitro_execution_gas_limit(tx_hash, tx.gas_limit(), *l1_gas_used)?;
        let ty = alloy_eips::Typed2718::ty(&*tx.inner.inner);
        let mut tx = tx.clone();
        // The envelope keeps its signature and hash: the sender is taken from the RPC response.
        let AnyTxEnvelope::Ethereum(envelope) = tx.inner.inner.inner_mut() else {
            eyre::bail!(
                "cannot set the Nitro execution gas limit of transaction {tx_hash:?} of \
                 unsupported type {ty:#04x}"
            );
        };
        match envelope {
            EthereumTxEnvelope::Legacy(tx) => tx.tx_mut().gas_limit = gas_limit,
            EthereumTxEnvelope::Eip2930(tx) => tx.tx_mut().gas_limit = gas_limit,
            EthereumTxEnvelope::Eip1559(tx) => tx.tx_mut().gas_limit = gas_limit,
            EthereumTxEnvelope::Eip7702(tx) => tx.tx_mut().gas_limit = gas_limit,
            EthereumTxEnvelope::Eip4844(tx) => match tx.tx_mut() {
                TxEip4844Variant::TxEip4844(tx) => tx.gas_limit = gas_limit,
                TxEip4844Variant::TxEip4844WithSidecar(tx) => tx.tx.gas_limit = gas_limit,
            },
        }
        Ok(Some(tx))
    }
}

async fn fetch_nitro_l1_gas_used(provider: &RetryProvider, tx_hash: B256) -> Result<(B256, u64)> {
    let receipt = provider
        .get_transaction_receipt(tx_hash)
        .await?
        .ok_or_else(|| eyre::eyre!("receipt not found for Nitro transaction {tx_hash:?}"))?;
    ensure_requested_receipt(tx_hash, &receipt)?;
    let l1_gas_used = parse_nitro_l1_gas_used(receipt.other_fields().get("gasUsedForL1"))
        .wrap_err_with(|| format!("invalid Nitro poster gas for transaction {tx_hash:?}"))?;
    Ok((tx_hash, l1_gas_used))
}

fn parse_nitro_l1_gas_used(field: Option<&serde_json::Value>) -> Result<u64> {
    let field = field.ok_or_else(|| eyre::eyre!("missing `gasUsedForL1` receipt field"))?;
    let value = serde_json::from_value::<U256>(field.clone())
        .wrap_err("malformed `gasUsedForL1` receipt field")?;
    value.try_into().map_err(|_| eyre::eyre!("`gasUsedForL1` value {value} exceeds u64::MAX"))
}

fn nitro_execution_gas_limit(tx_hash: B256, gas_limit: u64, l1_gas_used: u64) -> Result<u64> {
    gas_limit.checked_sub(l1_gas_used).ok_or_else(|| {
        eyre::eyre!(
            "Nitro poster gas {l1_gas_used} exceeds gas limit {gas_limit} for transaction {tx_hash:?}"
        )
    })
}

/// Returns the trace requirements of a locally traced call or transaction.
pub(super) fn trace_requirements(debug: bool, tracing: &TracingConfig) -> TraceRequirements {
    TraceRequirements::none()
        .with_calls(true)
        .with_debug_recording(debug)
        .with_decode_internal(if tracing.decode_internal {
            InternalTraceMode::Full
        } else {
            InternalTraceMode::None
        })
        .with_state_changes(tracing.verbosity > 4)
        .with_state_diff_all_steps(shell::is_json())
}

/// Returns the trace result of a `callTracer` frame the node executed.
pub(super) fn call_frame_trace_result(
    frame: &CallFrame,
    root_create_address: Option<Address>,
    success: bool,
    gas_used: u64,
) -> TraceResult {
    let arena = SparsedTraceArena {
        arena: call_frame_to_arena(frame, root_create_address),
        ignored: Default::default(),
        diagnostics: Default::default(),
        transient_storage: Default::default(),
        debug_steps: None,
    };
    TraceResult { success, traces: Some(vec![(TraceKind::Execution, arena)]), gas_used }
}

/// Returns the context to decode a trace the remote node executed at a block with
/// `block_timestamp`. The node's reported family is authoritative for decoding even when the
/// caller selected a compatible local EVM implementation.
pub(super) fn remote_trace_context(
    config: &Config,
    endpoint: &ForkEndpointIdentity,
    block_timestamp: Option<u64>,
) -> TraceContext {
    let context = TraceContext::new(
        alloy_chains::Chain::from_id(endpoint.source_chain_id),
        endpoint.network_profile,
        resolve_remote_trace_hardfork(config.hardfork, endpoint, block_timestamp),
    );
    context.with_hardfork(context.decoding_hardfork(config))
}

/// Extracts the `callTracer` frame from a `debug_trace*` response.
///
/// Two RPC rejections deserve an actionable hint instead of the raw transport error, and they
/// need different fixes: a disabled `debug` namespace, and missing historical state, hit
/// whenever a full node has pruned the traced block.
pub(super) fn call_tracer_frame(
    response: Result<GethTrace, TransportError>,
    method: &str,
    local_hint: &str,
    missing_state_hint: &str,
) -> Result<CallFrame> {
    let trace = response.map_err(|err| -> eyre::Report {
        if is_method_not_found_error(&err) {
            eyre::eyre!(
                "the RPC endpoint does not support `{method}` (method not found); use a node with the `debug` namespace enabled (e.g. a local anvil/reth or an archive endpoint), or {local_hint}"
            )
        } else if is_missing_state_error(&err) {
            eyre::eyre!(
                "the RPC endpoint does not have the historical state for {missing_state_hint}"
            )
        } else {
            err.into()
        }
    })?;
    let GethTrace::CallTracer(frame) = trace else {
        eyre::bail!(
            "`{method}` did not return a callTracer frame; the RPC endpoint may not support the `callTracer`"
        );
    };
    Ok(frame)
}

fn ensure_remote_transaction_inclusion(
    tx_hash: B256,
    expected: BlockNumHash,
    actual: Option<BlockNumHash>,
    source: &str,
) -> Result<()> {
    let Some(actual) = actual else {
        eyre::bail!(
            "transaction {tx_hash} changed inclusion while collecting its remote trace: {source} no longer reports it as mined; retry the command"
        );
    };
    if actual != expected {
        eyre::bail!(
            "transaction {tx_hash} changed inclusion while collecting its remote trace: expected block {} at {}, but {source} reported block {} at {}; retry the command",
            expected.hash,
            expected.number,
            actual.hash,
            actual.number,
        );
    }

    Ok(())
}

/// Ensures the RPC answered `eth_getTransactionByHash` with the requested transaction.
fn ensure_requested_transaction(requested: B256, tx: &AnyRpcTransaction) -> Result<()> {
    let returned = tx.tx_hash();
    eyre::ensure!(
        returned == requested,
        "RPC returned transaction {returned:?} for requested {requested:?}"
    );
    Ok(())
}

/// Ensures the RPC answered `eth_getTransactionReceipt` with the requested transaction's receipt.
fn ensure_requested_receipt(requested: B256, receipt: &AnyTransactionReceipt) -> Result<()> {
    let returned = receipt.transaction_hash();
    eyre::ensure!(
        returned == requested,
        "RPC returned the receipt of transaction {returned:?} for requested {requested:?}"
    );
    Ok(())
}

const fn parent_beacon_block_root_for_network(
    networks: NetworkConfigs,
    is_cancun: bool,
    parent_beacon_block_root: Option<B256>,
) -> Option<B256> {
    if networks.is_monad() || !is_cancun {
        return None;
    }

    // Chains that run a Cancun or later EVM without Ethereum's beacon chain, such as Polygon and
    // Scroll, never populate this header field and never deploy the EIP-4788 contract, so there
    // is no root to apply. Requiring one makes their blocks unreplayable.
    parent_beacon_block_root
}

pub fn fetch_contracts_bytecode_from_trace<FEN: FoundryEvmNetwork>(
    executor: &Executor<FEN>,
    result: &TraceResult,
) -> AddressHashMap<Bytes> {
    trace_addresses(result)
        .filter_map(|addr| {
            // All relevant bytecodes should already be cached in the executor.
            let code = executor
                .backend()
                .basic(addr)
                .inspect_err(|e| _ = sh_warn!("Failed to fetch code for {addr}: {e}"))
                .ok()??
                .code?
                .original_bytes();
            (!code.is_empty()).then_some((addr, code))
        })
        .collect()
}

/// Fetches bytecode for a mined transaction at its exact transaction index.
///
/// The prestate tracer provides the code that existed immediately before the transaction, which
/// avoids reading end-of-block state for contracts changed or removed by later transactions. Any
/// address absent from the prestate (for example, a contract created by this transaction) falls
/// back to `eth_getCode` at the transaction's block.
async fn fetch_transaction_contracts_bytecode_via_rpc<N: Network, P: Provider<N>>(
    provider: &P,
    result: &TraceResult,
    tx_hash: B256,
    block: BlockId,
) -> AddressHashMap<Bytes> {
    let mut contracts_bytecode = AddressHashMap::default();
    let prestate_config = PreStateConfig { disable_storage: Some(true), ..Default::default() };
    match provider
        .debug_trace_transaction(tx_hash, GethDebugTracingOptions::prestate_tracer(prestate_config))
        .await
    {
        Ok(trace) => match trace.try_into_pre_state_frame() {
            Ok(prestate) => {
                for (&address, account) in prestate.pre_state() {
                    if let Some(code) = account.code.clone().filter(|code| !code.is_empty()) {
                        contracts_bytecode.insert(address, code);
                    }
                }
            }
            Err(err) => {
                let _ = sh_warn!("Failed to parse transaction prestate for local artifacts: {err}");
            }
        },
        Err(err) => {
            let _ = sh_warn!("Failed to fetch transaction prestate for local artifacts: {err}");
        }
    }

    let missing_addresses = trace_addresses(result)
        .filter(|address| !contracts_bytecode.contains_key(address))
        .collect::<Vec<_>>();
    contracts_bytecode.extend(fetch_code_via_rpc(provider, missing_addresses, block).await);
    contracts_bytecode
}

/// Returns the distinct non-zero addresses and callers seen in the traces of `result`.
pub(super) fn trace_addresses(result: &TraceResult) -> impl Iterator<Item = Address> {
    let mut addresses = AddressSet::default();
    for (_, trace) in result.traces.iter().flatten() {
        for node in trace.arena.nodes() {
            addresses.extend(
                [node.trace.address, node.trace.caller].into_iter().filter(|a| !a.is_zero()),
            );
        }
    }
    addresses.into_iter()
}

impl figment::Provider for RunArgs {
    fn metadata(&self) -> Metadata {
        Metadata::named("RunArgs")
    }

    fn data(&self) -> Result<Map<Profile, Dict>, figment::Error> {
        let mut map = Map::new();

        if let Some(api_key) = &self.etherscan.key
            && Config::option_outranks_env("etherscan_api_key", api_key, "ETHERSCAN_API_KEY")
        {
            map.insert("etherscan_api_key".into(), api_key.as_str().into());
        }

        if let Some(evm_version) = self.evm_version {
            map.insert("evm_version".into(), figment::value::Value::serialize(evm_version)?);
        }

        if let Some(hardfork) = self.hardfork {
            map.insert("hardfork".into(), figment::value::Value::serialize(hardfork)?);
        }

        if self.enable_tx_gas_limit {
            map.insert("enable_tx_gas_limit".into(), true.into());
        }

        Ok(Map::from([(Config::selected_profile(), map)]))
    }
}

#[cfg(test)]
mod tests {

    use super::*;

    #[test]
    fn http_wrapped_method_not_found_has_trace_guidance() {
        let error = alloy_transport::TransportErrorKind::http_error(
            403,
            r#"{"jsonrpc":"2.0","error":{"code":-32601,"message":"method disabled"}}"#.into(),
        );
        let error = call_tracer_frame(
            Err(error),
            "debug_traceTransaction",
            "replay locally",
            "this transaction",
        )
        .unwrap_err();
        assert_eq!(
            error.to_string(),
            "the RPC endpoint does not support `debug_traceTransaction` (method not found); use a node with the `debug` namespace enabled (e.g. a local anvil/reth or an archive endpoint), or replay locally"
        );
    }

    #[test]
    fn parses_legacy_short_label_alias() {
        let address = Address::with_last_byte(1);
        let label = format!("{address}:alice");
        let args = RunArgs::parse_from(["cast run", "0x00", "-l", &label]);

        assert_eq!(args.legacy_labels, vec![label]);
    }

    #[test]
    fn debug_trace_transaction_accepts_label_and_render_flags() {
        let args = RunArgs::try_parse_from([
            "foundry-cli",
            "--debug-trace-transaction",
            "0x0000000000000000000000000000000000000000000000000000000000000000",
            "--label",
            "0xd8dA6BF26964aF9D7eEd9e03E53415D37aA96045:vitalik.eth",
            "--disable-labels",
            "--trace-depth",
            "2",
            "--with-local-artifacts",
        ]);
        assert!(args.is_ok(), "--debug-trace-transaction must accept label/rendering flags");
    }

    #[test]
    fn parent_beacon_block_root_is_applied_only_when_the_header_has_one() {
        let networks = NetworkConfigs::default();
        let root = Some(B256::repeat_byte(0x42));
        // Polygon and Scroll run a Cancun or later EVM without populating the header field.
        for (networks, is_cancun, root, expected) in [
            (networks, true, None, None),
            (networks, true, root, root),
            (networks, false, root, None),
            (networks, false, None, None),
            #[cfg(feature = "monad")]
            (NetworkConfigs::with_monad(), true, root, None),
            #[cfg(feature = "monad")]
            (NetworkConfigs::with_monad(), true, None, None),
        ] {
            assert_eq!(parent_beacon_block_root_for_network(networks, is_cancun, root), expected);
        }
    }

    #[test]
    fn debug_trace_transaction_ignores_configured_internal_decoding() {
        let args = RunArgs::parse_from(["cast run", "0x00", "--debug-trace-transaction"]);
        let config = TracingConfig { decode_internal: true, ..Default::default() };

        assert!(!args.resolve_tracing(&config, 0).decode_internal);
    }

    #[test]
    fn parses_nitro_l1_gas_used() {
        let field = serde_json::json!("0x26ed52");

        assert_eq!(parse_nitro_l1_gas_used(Some(&field)).unwrap(), 2_551_122);
        assert_eq!(nitro_execution_gas_limit(B256::ZERO, 2_733_748, 2_551_122).unwrap(), 182_626);
    }

    #[test]
    fn rejects_invalid_nitro_gas() {
        assert_eq!(
            parse_nitro_l1_gas_used(None).unwrap_err().to_string(),
            "missing `gasUsedForL1` receipt field"
        );

        let field = serde_json::json!("invalid");
        assert_eq!(
            parse_nitro_l1_gas_used(Some(&field)).unwrap_err().to_string(),
            "malformed `gasUsedForL1` receipt field"
        );

        let field = serde_json::json!("0x10000000000000000");
        assert_eq!(
            parse_nitro_l1_gas_used(Some(&field)).unwrap_err().to_string(),
            "`gasUsedForL1` value 18446744073709551616 exceeds u64::MAX"
        );

        let tx_hash = B256::repeat_byte(0x42);
        assert_eq!(
            nitro_execution_gas_limit(tx_hash, 100, 101).unwrap_err().to_string(),
            format!("Nitro poster gas 101 exceeds gas limit 100 for transaction {tx_hash:?}")
        );
    }
}
