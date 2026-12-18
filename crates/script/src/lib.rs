//! # foundry-script
//!
//! Smart contract scripting.

#![recursion_limit = "256"]
#![cfg_attr(not(test), warn(unused_crate_dependencies))]
#![cfg_attr(docsrs, feature(doc_cfg))]

#[macro_use]
extern crate foundry_common;

#[macro_use]
extern crate tracing;

use crate::{broadcast::BundledState, runner::ScriptRunner, simulate::PreSimulationState};
use alloy_dyn_abi::{DynSolType, JsonAbiExt, Specifier};
use alloy_eips::BlockId;
use alloy_json_abi::{Function, JsonAbi};
use alloy_network::{Network, TransactionBuilder};
use alloy_primitives::{
    Address, B256, Bytes, ChainId, Log, U256, hex,
    map::{AddressHashMap, HashMap},
};
use alloy_signer::Signer;
use build::PreprocessedState;
use clap::{Parser, ValueHint, builder::RangedU64ValueParser};
use dialoguer::Confirm;
use evm2::{EvmFeatures, interpreter::InstrStop};
use eyre::{ContextCompat, Result, WrapErr};
use forge_script_sequence::{AdditionalContract, NestedValue};
use forge_verify::{RetryArgs, VerifierArgs};
use foundry_cli::{
    json::{JsonEnvelope, JsonError, JsonMessage, print_json},
    opts::{BuildOpts, EvmArgs, GlobalArgs, TempoOpts, TracingArgs},
    utils::LoadConfig,
};
use foundry_common::{
    ContractsByArtifact, FoundryTransactionBuilder, SELECTOR_LEN, TransactionMaybeSigned,
    abi::{encode_function_args, get_func},
    compile::ContractSizeLimits,
    provider::{ProviderBuilder, RpcFailure},
    shell,
    tempo::configurable_account::{detect_configurable_account, linked_account},
};
use foundry_compilers::{ArtifactId, artifacts::output_selection::ContractOutputSelection};
use foundry_config::{
    Config, Eip1559FeeEstimatePreset, FoundryHardfork, RpcEndpoint, RpcEndpointUrl, figment,
    figment::{
        Metadata, Profile, Provider,
        value::{Dict, Map},
    },
};
use foundry_debugger::ensure_dump_dir;
use foundry_evm::{
    backend::{Backend, rpc_failure_in},
    core::{
        Breakpoints,
        evm::{
            EthEvmNetwork, EvmEnvFor, EvmFactoryFor, FoundryEvmNetwork, SpecFor, TempoEvmNetwork,
            TransactionRequestFor,
        },
    },
    executors::ExecutorBuilder,
    hardforks::ExecutionSpec,
    inspectors::{
        CheatsConfig,
        cheatcodes::{BroadcastableTransactions, Wallets, parse_json_as},
    },
    opts::{EvmOpts, ExecutionSpecContext, resolve_execution_spec},
    traces::{InternalTraceMode, TraceRequirements, Traces},
};
use foundry_evm_networks::{NetworkConfigs, NetworkVariant};
use foundry_wallets::{MultiWalletOpts, utils::maybe_get_keystore_path, wallet_multi::MultiWallet};
use serde::Serialize;
use std::path::PathBuf;
use tempo_alloy::TempoNetwork;

#[cfg(feature = "base")]
use foundry_evm::core::evm::BaseEvmNetwork;

#[cfg(feature = "monad")]
use foundry_evm::core::evm::MonadEvmNetwork;

#[cfg(feature = "optimism")]
use foundry_evm::core::evm::OpEvmNetwork;

mod broadcast;
mod build;
mod execute;
mod library_deployments;
mod multi_sequence;
mod owner_approvals;
mod progress;
mod providers;
mod receipts;
mod recovery;
mod runner;
mod sequence;
mod session;
mod simulate;
mod transaction;
mod verify;
mod wallet_session;

pub use wallet_session::ScriptWalletSessionArgs;

// Loads project's figment and merges the build cli arguments into it
foundry_config::merge_impl_figment_convert!(ScriptArgs, build, evm);

const DEFAULT_CONFIRMATIONS: u64 = 1;

/// Shared preparation stops before execution-family-specific on-chain simulation.
enum PreparedScript<FEN: FoundryEvmNetwork> {
    Resume(Box<BundledState<FEN>>),
    Simulate(Box<PreSimulationState<FEN>>),
}

/// CLI arguments for `forge script`.
#[derive(Clone, Debug, Default, Parser)]
pub struct ScriptArgs {
    // Include global options for users of this struct.
    #[command(flatten)]
    pub global: GlobalArgs,

    /// The contract you want to run. Either the file path or contract name.
    ///
    /// If multiple contracts exist in the same file you must specify the target contract with
    /// --target-contract.
    #[arg(value_hint = ValueHint::FilePath)]
    pub path: String,

    /// Arguments to pass to the script function.
    pub args: Vec<String>,

    /// JSON file with the script function arguments as an array, encoded against `--sig`.
    ///
    /// Structs are JSON objects keyed by field name.
    #[arg(long, value_name = "FILE", value_hint = ValueHint::FilePath, conflicts_with = "args")]
    pub args_json: Option<PathBuf>,

    /// The `--args-json` contents, read on the first script run so reruns reuse them.
    #[arg(skip)]
    args_json_value: Option<serde_json::Value>,

    /// The name of the contract you want to run.
    #[arg(long, visible_alias = "tc", value_name = "CONTRACT_NAME")]
    pub target_contract: Option<String>,

    /// The signature of the function you want to call in the contract, or raw calldata.
    #[arg(long, short, default_value = "run")]
    pub sig: String,

    /// Max priority fee per gas for EIP1559 transactions.
    #[arg(
        long,
        env = "ETH_PRIORITY_GAS_PRICE",
        value_parser = foundry_cli::utils::parse_ether_value,
        value_name = "PRICE"
    )]
    pub priority_gas_price: Option<U256>,

    /// Use legacy transactions instead of EIP1559 ones.
    ///
    /// This is auto-enabled for common networks without EIP1559.
    #[arg(long)]
    pub legacy: bool,

    /// How to estimate EIP-1559 fees: `low`, `market` (default), or `aggressive`.
    ///
    /// The preset sets the priority-fee percentile and the `maxFeePerGas` buffer
    /// (`low`: `base_fee * 1.5`, others: `* 2`); `low`'s tighter buffer is more
    /// likely to stall if the base fee rises. On Tempo only `aggressive` sends a
    /// tip. `--with-gas-price` sets `maxFeePerGas`; `--priority-gas-price` sets
    /// `maxPriorityFeePerGas` and replaces the estimated tip in `maxFeePerGas`.
    /// Ignored for `--legacy`.
    #[arg(long = "estimate", value_name = "PRESET")]
    pub eip1559_fee_estimate: Option<Eip1559FeeEstimatePreset>,

    /// Broadcasts the transactions.
    #[arg(long)]
    pub broadcast: bool,

    /// Batch all broadcast transactions into a single Tempo batch transaction.
    ///
    /// When enabled, all vm.broadcast() calls are collected and sent as a single
    /// atomic type 0x76 transaction instead of individual transactions.
    /// This provides atomicity (all-or-nothing execution) and gas savings.
    #[arg(long)]
    pub batch: bool,

    /// Tempo transaction options.
    #[command(flatten)]
    pub tempo: TempoOpts,

    /// Create a temporary Tempo wallet session, run this script with it, then revoke it.
    #[command(flatten)]
    pub wallet_session: ScriptWalletSessionArgs,

    /// Skips on-chain simulation.
    #[arg(long)]
    pub skip_simulation: bool,

    /// Uses only cached artifacts, and fails instead of compiling when a source needs compiling.
    #[arg(long, conflicts_with_all = ["force", "verify"])]
    pub no_compile: bool,

    /// Relative percentage to multiply gas estimates by.
    #[arg(long, short, default_value = "130")]
    pub gas_estimate_multiplier: u64,

    /// Override the sender's initial nonce for script execution and transaction generation.
    #[arg(
        long,
        value_name = "NONCE",
        value_parser = RangedU64ValueParser::<u64>::new().range(..u64::MAX),
    )]
    pub sender_nonce: Option<u64>,

    /// Send via `eth_sendTransaction` using the `--sender` argument as sender.
    #[arg(
        long,
        conflicts_with_all = &["private_key", "private_keys", "ledger", "trezor", "aws", "gcp", "turnkey", "browser"],
    )]
    pub unlocked: bool,

    /// Resumes submitting transactions that failed or timed-out previously.
    ///
    /// It DOES NOT simulate the script again and it expects nonces to have remained the same.
    ///
    /// Example: If transaction N has a nonce of 22, then the account should have a nonce of 22,
    /// otherwise it fails.
    #[arg(long)]
    pub resume: bool,

    /// Selects the interrupted delegated submission attempt to resolve.
    #[arg(long, requires = "resume")]
    pub resume_attempt: Option<B256>,

    /// Records a transaction hash discovered for an interrupted delegated submission.
    #[arg(
        long,
        requires_all = ["resume", "resume_attempt"],
        conflicts_with = "resume_retry"
    )]
    pub resume_tx_hash: Option<B256>,

    /// Retries an interrupted delegated submission proven not to have been submitted.
    #[arg(
        long,
        requires_all = ["resume", "resume_attempt"],
        conflicts_with = "resume_tx_hash"
    )]
    pub resume_retry: bool,

    /// An owner's approval of a Tempo configurable account transaction that awaits its owners.
    ///
    /// When the local owner keys of a configurable account sender do not reach its threshold,
    /// `--broadcast` saves its transactions unsigned and prints the digest of each. Owners sign
    /// the digests with `cast wallet sign --no-hash <DIGEST>` or with a passkey, and `--resume`
    /// sends the transactions once their approvals reach the threshold. Repeat for each approval,
    /// in any order. An owner who resumes with their own key, such as `--tempo.owner`,
    /// `--private-key` or a keystore, approves without this option. Takes a hex signature, a JSON
    /// signature, or a browser WebAuthn assertion, as `cast wallet assemble` does; a value naming
    /// a file is read from it.
    #[arg(
        long = "tempo.owner-signature",
        value_name = "SIGNATURE",
        requires = "resume",
        conflicts_with = "batch"
    )]
    pub tempo_owner_signatures: Vec<String>,

    /// Archives an unfinished previous broadcast of this script and broadcasts it anew.
    ///
    /// Without this flag, `--broadcast` refuses to replace a previous broadcast whose operations
    /// have not all mined or reverted. Finish that broadcast with `--resume` instead.
    #[arg(long, requires = "broadcast", conflicts_with = "resume")]
    pub start_fresh: bool,

    /// If present, --resume or --verify will be assumed to be a multi chain deployment.
    #[arg(long)]
    pub multi: bool,

    /// Open the script in the debugger.
    ///
    /// Takes precedence over broadcast.
    #[arg(long)]
    pub debug: bool,

    /// Writes a SolDB trace and source bundle to a directory.
    ///
    /// Read the bundle with SolDB tools, for example:
    /// `soldb profile --trace-file <PATH>/trace.json --contracts <PATH>/contracts.json`.
    #[arg(
        long,
        requires = "debug",
        value_hint = ValueHint::DirPath,
        value_name = "PATH"
    )]
    pub dump: Option<PathBuf>,

    /// Makes sure a transaction is sent,
    /// only after its previous one has been confirmed and succeeded.
    ///
    /// Transactions are prepared during local script execution, before broadcasting. This flag
    /// does not re-run the script or update transaction destinations and calldata derived from
    /// simulated return values.
    ///
    /// State changes or front-running can make those values stale, even with this flag.
    #[arg(long)]
    pub slow: bool,

    /// The number of confirmations to wait for after broadcasting.
    #[arg(
        long,
        default_value_t = DEFAULT_CONFIRMATIONS,
        value_parser = RangedU64ValueParser::<u64>::new().range(1..),
    )]
    pub confirmations: u64,

    /// Skips script confirmation prompts, including no-code targets and oversized contracts.
    #[arg(long)]
    pub non_interactive: bool,

    /// Disables the contract size limit during script execution.
    #[arg(long)]
    pub disable_code_size_limit: bool,

    #[command(flatten)]
    pub tracing: TracingArgs,

    /// The Etherscan (or equivalent) API key
    #[arg(long, env = "ETHERSCAN_API_KEY", value_name = "KEY")]
    pub etherscan_api_key: Option<String>,

    /// Verifies all the contracts found in the receipts of a script, if any.
    #[arg(long, requires = "broadcast")]
    pub verify: bool,

    /// Opt-in verification of contracts deployed by external factories using explorer source.
    #[arg(long, requires = "verify", conflicts_with_all = ["skip_simulation", "offline"])]
    pub verify_external: bool,

    /// Gas price for legacy transactions, or max fee per gas for EIP1559 transactions, either
    /// specified in wei, or as a string with a unit type.
    ///
    /// Examples: 1ether, 10gwei, 0.01ether
    #[arg(
        long,
        env = "ETH_GAS_PRICE",
        value_parser = foundry_cli::utils::parse_ether_value,
        value_name = "PRICE",
    )]
    pub with_gas_price: Option<U256>,

    /// Timeout to use for broadcasting transactions.
    #[arg(long, env = "ETH_TIMEOUT")]
    pub timeout: Option<u64>,

    #[command(flatten)]
    pub build: BuildOpts,

    #[command(flatten)]
    pub wallets: MultiWalletOpts,

    #[command(flatten)]
    pub evm: EvmArgs,

    #[command(flatten)]
    pub verifier: VerifierArgs,

    #[command(flatten)]
    pub retry: RetryArgs,
}

impl ScriptArgs {
    fn has_tempo_session(&self) -> Result<bool> {
        Ok(self.tempo.session_id()?.is_some())
    }

    /// Resolves evm_opts (including network inference from fork) using the loaded config.
    async fn resolved_evm_opts(
        &self,
        mut config: Config,
        mut evm_opts: EvmOpts,
    ) -> Result<(Config, EvmOpts)> {
        if self.tempo.is_tempo() || self.has_tempo_session()? {
            if evm_opts.networks.has_network_selection() {
                let network = evm_opts.networks.execution_network();
                eyre::ensure!(
                    network.is_tempo(),
                    "Tempo transaction options conflict with configured network `{}`",
                    evm_opts.networks.execution_profile_name()
                );
            }
            // If Tempo tx options or a session are set, select the Tempo network.
            evm_opts.networks = NetworkConfigs::with_tempo();
        }
        // The `--rpc-url` fork sends its `rpc_endpoints` entry's `auth`, as a broadcast to it does.
        // Its other settings stay off the options that cheatcode and multichain forks start from.
        if let Some(fork_url) = &evm_opts.fork_url
            && let Some(endpoint) = config.rpc_endpoints.resolve_by_url(fork_url)
        {
            evm_opts.apply_rpc_endpoint_auth(&endpoint);
        }
        // Discover endpoint source identity and exact hardfork even when execution network is
        // explicit. Without an explicit selection this also infers the execution network.
        evm_opts.infer_network_from_fork().await?;
        config.networks = evm_opts.networks;

        Ok((config, evm_opts))
    }

    async fn preprocess<FEN: FoundryEvmNetwork>(
        self,
        mut config: Config,
        mut evm_opts: EvmOpts,
        executor_builder: ExecutorBuilder<FEN>,
    ) -> Result<PreprocessedState<FEN>> {
        let args = self;
        let mut tempo = args.tempo.clone();

        let session_sender = if args.resume {
            None
        } else {
            // Initial scripts may only reveal multi-chain transactions during execution. Use the
            // session root as the script sender here and validate chain scope during broadcast.
            tempo.session_sender_for_multi_wallet(&args.wallets, args.evm.sender)?
        };

        // Resume reconciles durable submissions before loading interactive signers.
        let (script_wallets, browser_wallet) = if args.resume {
            (Wallets::new(MultiWallet::default(), args.evm.sender), None)
        } else {
            (
                Wallets::new(args.wallets.get_multi_wallet().await?, args.evm.sender),
                args.wallets.browser_signer::<FEN::Network>().await?,
            )
        };

        if let Some(sender) = session_sender {
            evm_opts.sender = sender;
        } else if !args.resume
            && args.evm.sender.is_none()
            && let Some(sender) = args.maybe_load_private_key()?
        {
            evm_opts.sender = sender;
        } else if !args.resume && args.evm.sender.is_none() {
            // If no sender was explicitly set via --sender, auto-detect it from available signers:
            // use the sole signer's address if there's exactly one, or fall back to the browser
            // wallet address if present.
            let mut addresses = script_wallets.addresses();
            if addresses.is_empty() && browser_wallet.is_none() {
                // A keystore without an `address` field, such as one written by `cast wallet`,
                // must be unlocked to find its address.
                addresses = script_wallets.signers().map_err(|err| {
                    eyre::eyre!("{err}").wrap_err(
                        "failed to unlock the wallet to find the script sender; pass `--sender`, \
                         or a keystore password file with `--password-file` or `ETH_PASSWORD`",
                    )
                })?;
            }
            if addresses.len() == 1 {
                evm_opts.sender = addresses[0];
            } else if let Some(signer) = browser_wallet.as_ref().map(|b| b.address()) {
                evm_opts.sender = signer
            }
        }

        // An explicit configurable account is the sender of a bare `vm.startBroadcast()`, as
        // `--sender` would make it; its owner keys must not broadcast in its place.
        if let Some(account) = args.tempo.configurable.account
            && !args.resume
        {
            if let Some(sender) = args.evm.sender {
                eyre::ensure!(
                    sender == account,
                    "--sender {sender} conflicts with --tempo.configurable-account {account}"
                );
            }
            evm_opts.sender = account;
            script_wallets.inner.lock().provided_sender = Some(account);
        } else if !args.resume
            && !args.batch
            && args.evm.sender.is_none()
            && !args.tempo.configurable.eoa
            && let Some((account, owner)) = args.linked_account_sender(&config, &evm_opts).await?
        {
            // `vm.startBroadcast()` without an address broadcasts from the provided sender, and
            // `vm.sign` without a signer signs with its owner key.
            evm_opts.sender = account;
            let mut wallets = script_wallets.inner.lock();
            wallets.provided_sender = Some(account);
            wallets.sender_owner = Some(owner);
        }

        tempo.resolve_expires();
        config.tracing = args.tracing.resolve(&config.tracing, evm_opts.verbosity);
        // `--json` keeps stdout for the result, so logs are captured into it.
        if shell::is_json() {
            config.live_logs = false;
        }
        // A cached run keeps the build it has: new outputs would make its sources stale.
        if config.tracing.decode_internal && !args.debug && !args.no_compile {
            config.enable_internal_call_artifacts();
        }
        if args.debug {
            if !config.extra_output.contains(&ContractOutputSelection::StorageLayout) {
                config.extra_output.push(ContractOutputSelection::StorageLayout);
            }
            // Full build infos keep the sources the compiler saw, which dynamic test linking
            // rewrites in scripts. Getting them evicts cache entries, which `--no-compile` must
            // not write.
            if !args.no_compile
                && let Err(error) = config.enable_debug_build_info()
            {
                let _ = sh_warn!(
                    "the debugger may show source files that differ from the compiled ones: {error:#}"
                );
            }
        }

        let script_config = ScriptConfig::new(
            config,
            evm_opts,
            executor_builder,
            args.batch,
            tempo,
            args.sender_nonce,
        )
        .await?;
        Ok(PreprocessedState { args, script_config, script_wallets, browser_wallet })
    }

    /// Executes the script.
    ///
    /// With `--json`, a failure ends stdout with a failure envelope whose code tells a revert, an
    /// RPC failure, a compiler failure, and any other failure apart.
    pub async fn run_script(self) -> Result<()> {
        let result = Box::pin(self.execute_script()).await;
        // The inner `forge script` of a wallet session reports its own failure.
        if shell::is_json()
            && let Err(err) = &result
            && !err.is::<wallet_session::InnerScriptFailed>()
        {
            let _ = print_json_failure(err);
        }
        result
    }

    #[allow(clippy::large_stack_frames)]
    async fn execute_script(self) -> Result<()> {
        trace!(target: "script", "executing script command");

        if self.tempo.sponsor_url.is_some() {
            eyre::bail!(
                "--sponsor-url is not supported by forge script; use --tempo.sponsor with \
                 --tempo.sponsor-signer or --tempo.sponsor-sig"
            );
        }
        self.tempo.ensure_browser_unsponsored(self.wallets.browser.browser)?;
        eyre::ensure!(
            self.tempo.configurable_access_key.is_none(),
            "--tempo.configurable-access-key is not supported by forge script; use cast send"
        );

        if let Some(dir) = &self.dump {
            ensure_dump_dir(dir)?;
        }

        if self.wallet_session.enabled {
            return self.run_wallet_session_wrapper();
        }

        let (mut config, evm_opts) =
            self.load_config_and_evm_opts().map_err(|err| coded(err, "config.error"))?;
        self.install_missing_dependencies(&mut config)?;
        let (config, evm_opts) = self.resolved_evm_opts(config, evm_opts).await?;

        let is_tempo = evm_opts.networks.is_tempo();

        if self.batch && !is_tempo {
            eyre::bail!("--batch mode is only supported on Tempo networks");
        }

        if self.unlocked && self.has_tempo_session()? {
            eyre::bail!("--tempo.session/TEMPO_SESSION_ID cannot be combined with --unlocked");
        }

        // Box each branch's future to keep its large async state off `run_script`'s future;
        // otherwise `run_command` trips `clippy::large_stack_frames` by a small margin.
        match evm_opts.networks.execution_network() {
            NetworkVariant::Tempo => {
                let batch = self.batch;
                Box::pin(async move {
                    let Some(bundled) = self
                        .prepare_bundled::<TempoEvmNetwork>(
                            config,
                            evm_opts,
                            ExecutorBuilder::<TempoEvmNetwork>::new(),
                        )
                        .await?
                    else {
                        return Ok(());
                    };
                    // batch mode owns its own pending recovery inside broadcast_batch(); running
                    // the generic wait_for_pending() first would race with that and could
                    // double-process an already-confirmed batch hash.
                    let bundled = if batch { bundled } else { bundled.wait_for_pending().await? };
                    let broadcasted = if batch {
                        bundled.broadcast_batch().await?
                    } else {
                        bundled.broadcast().await?
                    };
                    // Transactions saved for their owners are deployed and verified on resume.
                    if owner_approvals::awaits_approvals(&broadcasted.sequence) {
                        return Ok(());
                    }
                    broadcasted.print_deployed_contracts()?;
                    if broadcasted.args.verify {
                        broadcasted.verify().await?;
                    }
                    Ok(())
                })
                .await
            }
            #[cfg(feature = "base")]
            NetworkVariant::Base => {
                Box::pin(self.run_generic_script::<BaseEvmNetwork>(
                    config,
                    evm_opts,
                    ExecutorBuilder::<BaseEvmNetwork>::new(),
                ))
                .await
            }
            #[cfg(feature = "monad")]
            NetworkVariant::Monad => {
                Box::pin(async move {
                    let Some(prepared) = self
                        .prepare_script(config, evm_opts, ExecutorBuilder::<MonadEvmNetwork>::new())
                        .await?
                    else {
                        return Ok(());
                    };
                    let bundled = match prepared {
                        PreparedScript::Resume(bundled) => *bundled,
                        PreparedScript::Simulate(state) => {
                            state.fill_monad_metadata().await?.bundle().await?
                        }
                    };
                    let Some(bundled) = Self::finish_bundle(bundled).await? else { return Ok(()) };
                    Self::broadcast_bundle(bundled).await
                })
                .await
            }
            #[cfg(feature = "optimism")]
            NetworkVariant::Optimism => {
                Box::pin(self.run_generic_script::<OpEvmNetwork>(
                    config,
                    evm_opts,
                    ExecutorBuilder::<OpEvmNetwork>::new(),
                ))
                .await
            }
            NetworkVariant::Ethereum => {
                Box::pin(self.run_generic_script::<EthEvmNetwork>(
                    config,
                    evm_opts,
                    ExecutorBuilder::<EthEvmNetwork>::new(),
                ))
                .await
            }
        }
    }

    /// Prepares the bundled state (compile, simulate, bundle) and returns it
    /// for broadcasting, or returns `None` if there's nothing to broadcast
    /// (e.g., debug mode, no transactions, missing RPCs).
    #[allow(clippy::large_stack_frames)]
    async fn prepare_bundled<FEN: FoundryEvmNetwork>(
        self,
        config: Config,
        evm_opts: EvmOpts,
        executor_builder: ExecutorBuilder<FEN>,
    ) -> Result<Option<BundledState<FEN>>> {
        let Some(prepared) = self.prepare_script(config, evm_opts, executor_builder).await? else {
            return Ok(None);
        };
        let bundled = match prepared {
            PreparedScript::Resume(bundled) => *bundled,
            PreparedScript::Simulate(state) => {
                state.fill_ordinary_metadata().await?.bundle().await?
            }
        };
        Self::finish_bundle(bundled).await
    }

    /// Compiles and executes the local script, leaving on-chain simulation to its concrete owner.
    #[allow(clippy::large_stack_frames)]
    async fn prepare_script<FEN: FoundryEvmNetwork>(
        self,
        config: Config,
        evm_opts: EvmOpts,
        executor_builder: ExecutorBuilder<FEN>,
    ) -> Result<Option<PreparedScript<FEN>>> {
        let state = self.preprocess::<FEN>(config, evm_opts, executor_builder).await?;
        let create2_deployer = state.script_config.evm_opts.create2_deployer;
        let compiled = state.compile()?;

        // Move from `CompiledState` to `BundledState` either by resuming or executing and
        // simulating script.
        let prepared = if compiled.args.resume {
            PreparedScript::Resume(Box::new(compiled.resume().await?))
        } else {
            // Drive state machine to point at which we have everything needed for simulation.
            let pre_simulation = compiled
                .link()
                .await?
                .prepare_execution()
                .await?
                .execute()
                .await?
                .prepare_simulation()
                .await?
                .optimize_library_deployments()
                .await?;

            if pre_simulation.args.debug {
                return match pre_simulation.args.dump.clone() {
                    Some(path) => pre_simulation.dump_debugger(&path).map(|_| None),
                    None => pre_simulation.run_debugger().map(|_| None),
                };
            }

            if shell::is_json() {
                pre_simulation.show_json().await?;
            } else {
                pre_simulation.show_traces().await?;
            }

            // Ensure that we have transactions to simulate/broadcast, otherwise exit early to avoid
            // hard error.
            if pre_simulation
                .execution_result
                .transactions
                .as_ref()
                .is_none_or(|txs| txs.is_empty())
            {
                if pre_simulation.args.broadcast {
                    sh_warn!("No transactions to broadcast.")?;
                }

                return Ok(None);
            }

            // Check if there are any missing RPCs and exit early to avoid hard error.
            if pre_simulation.execution_artifacts.rpc_data.missing_rpc {
                if !shell::is_json() {
                    sh_println!("\nIf you wish to simulate on-chain transactions pass a RPC URL.")?;
                }

                return Ok(None);
            }

            let size_limits = pre_simulation.args.contract_size_limits::<FEN>(
                &pre_simulation.script_config.config,
                &pre_simulation.script_config.evm_opts,
                pre_simulation.script_config.hardfork,
            );
            pre_simulation.args.check_contract_sizes(
                size_limits,
                &pre_simulation.execution_result,
                &pre_simulation.build_data.known_contracts,
                create2_deployer,
            )?;

            PreparedScript::Simulate(Box::new(pre_simulation))
        };
        Ok(Some(prepared))
    }

    /// Performs the shared post-simulation output and verification preflight checks.
    async fn finish_bundle<FEN: FoundryEvmNetwork>(
        bundled: BundledState<FEN>,
    ) -> Result<Option<BundledState<FEN>>> {
        // Exit early in case user didn't provide any broadcast/verify related flags.
        if !bundled.args.should_broadcast() {
            if bundled.sequence.sequences().iter().any(|sequence| {
                sequence
                    .transactions
                    .iter()
                    .any(|tx| tx.tx().from() == Some(Config::DEFAULT_SENDER))
            }) {
                sh_warn!(
                    "Simulated with Foundry's default sender, so addresses and nonces may not match your deployer. Set your own --sender."
                )?;
            }
            if !shell::is_json() {
                if shell::verbosity() >= 4 {
                    sh_println!("\n=== Transactions that will be broadcast ===\n")?;
                    bundled.sequence.show_transactions()?;
                }

                sh_println!(
                    "\nSIMULATION COMPLETE. To broadcast these transactions, add --broadcast and wallet configuration(s) to the previous command. See forge script --help for more."
                )?;
            }
            return Ok(None);
        }

        // Exit early if something is wrong with verification options.
        if bundled.args.verify {
            bundled.verify_preflight_check().await?;
        }

        Ok(Some(bundled))
    }

    async fn run_generic_script<FEN: FoundryEvmNetwork>(
        self,
        config: Config,
        evm_opts: EvmOpts,
        executor_builder: ExecutorBuilder<FEN>,
    ) -> Result<()> {
        let Some(bundled) = self.prepare_bundled::<FEN>(config, evm_opts, executor_builder).await?
        else {
            return Ok(());
        };

        // Wait for pending txes and broadcast others.
        Self::broadcast_bundle(bundled).await
    }

    async fn broadcast_bundle<FEN: FoundryEvmNetwork>(bundled: BundledState<FEN>) -> Result<()> {
        let broadcasted = bundled.wait_for_pending().await?.broadcast().await?;
        broadcasted.print_deployed_contracts()?;

        if broadcasted.args.verify {
            broadcasted.verify().await?;
        }

        Ok(())
    }

    /// Returns the Tempo configurable account linked to the keystore of the detected sender, and
    /// its owner key. The account becomes the script sender when the RPC is a Tempo chain where
    /// T14 is active.
    async fn linked_account_sender(
        &self,
        config: &Config,
        evm_opts: &EvmOpts,
    ) -> Result<Option<(Address, Address)>> {
        let Some(fork_url) = evm_opts.fork_url.as_deref() else { return Ok(None) };
        if !evm_opts.networks.is_tempo() {
            return Ok(None);
        }
        let paths = match (&self.wallets.keystore_paths, &self.wallets.keystore_account_names) {
            (Some(paths), _) => paths.iter().map(PathBuf::from).collect(),
            (None, Some(names)) => {
                let mut paths = Vec::with_capacity(names.len());
                for name in names {
                    paths.extend(maybe_get_keystore_path(None, Some(name))?);
                }
                paths
            }
            (None, None) => Vec::new(),
        };
        for path in paths {
            if let Some((account, owner)) = linked_account(&path)?
                && owner == evm_opts.sender
            {
                let provider =
                    ProviderBuilder::<TempoNetwork>::from_config_with_url(config, fork_url)?
                        .build()?;
                // Before T14 the linked account does not exist yet, and the key sends as before.
                let config = detect_configurable_account(
                    &provider,
                    account,
                    &[owner],
                    None,
                    false,
                    BlockId::latest(),
                )
                .await
                .wrap_err_with(|| {
                    format!(
                        "could not check the configurable account {account} linked to the \
                             keystore; pass --sender {owner} or --tempo.eoa to send from the key"
                    )
                })?;
                return Ok(config.map(|_| (account, owner)));
            }
        }
        Ok(None)
    }

    /// In case the user has loaded *only* one private-key or a single remote signer (e.g.,
    /// Turnkey), we can assume that they're using it as the `--sender`.
    fn maybe_load_private_key(&self) -> Result<Option<Address>> {
        if let Some(turnkey_address) = self.wallets.turnkey_address() {
            return Ok(Some(turnkey_address));
        }

        let maybe_sender = self
            .wallets
            .private_keys()?
            .filter(|pks| pks.len() == 1)
            .map(|pks| pks.first().unwrap().address());
        Ok(maybe_sender)
    }

    /// Returns the Function and calldata based on the signature
    ///
    /// If the `sig` is a valid human-readable function we find the corresponding function in the
    /// `abi` If the `sig` is valid hex, we assume it's calldata and try to find the
    /// corresponding function by matching the selector, first 4 bytes in the calldata.
    ///
    /// Note: We assume that the `sig` is already stripped of its prefix, See [`ScriptArgs`]
    fn get_method_and_calldata(&mut self, abi: &JsonAbi) -> Result<(Function, Bytes)> {
        // Hex shorter than a selector cannot be calldata, so it is treated as a function name.
        if let Ok(decoded) = hex::decode(&self.sig)
            && let Some(selector) = decoded.get(..SELECTOR_LEN)
        {
            let func =
                abi.functions().find(|func| selector == &func.selector()[..]).ok_or_else(|| {
                    eyre::eyre!(
                        "Function selector `{}` not found in the ABI",
                        hex::encode(selector)
                    )
                })?;
            eyre::ensure!(self.args_json.is_none(), "--args-json cannot be used with raw calldata");
            eyre::ensure!(
                self.args.is_empty(),
                "Arguments cannot be used with raw calldata. Use a function signature to encode arguments, or provide the complete calldata without arguments."
            );
            return Ok((func.clone(), decoded.into()));
        }

        let func = if self.sig.contains('(') {
            let func = get_func(&self.sig)?;
            abi.functions().find(|&abi_func| abi_func.selector() == func.selector()).wrap_err_with(
                || format!("Function `{}` is not implemented in your script.", self.sig),
            )?
        } else {
            let mut matching_functions = abi.functions().filter(|func| func.name == self.sig);
            match (matching_functions.next(), matching_functions.next()) {
                (None, _) => {
                    eyre::bail!("Function `{}` not found in the ABI", self.sig);
                }
                (Some(func), None) => func,
                _ => {
                    eyre::bail!(
                        "Multiple functions with the same name `{}` found in the ABI",
                        self.sig
                    );
                }
            }
        };
        if self.args_json_value.is_none()
            && let Some(path) = &self.args_json
        {
            self.args_json_value = Some(foundry_common::fs::read_json_file(path)?);
        }
        let data = if let Some(json) = &self.args_json_value {
            let serde_json::Value::Array(values) = json else {
                eyre::bail!("--args-json must contain a JSON array of arguments");
            };
            eyre::ensure!(
                values.len() == func.inputs.len(),
                "--args-json has {} arguments, but `{}` takes {}",
                values.len(),
                func.signature(),
                func.inputs.len()
            );
            let values = func
                .inputs
                .iter()
                .zip(values)
                .enumerate()
                .map(|(i, (param, value))| {
                    let ty = param.resolve()?;
                    let name =
                        if param.name.is_empty() { i.to_string() } else { param.name.clone() };
                    // `parse_json_as` would encode `null` as the string "null".
                    eyre::ensure!(
                        !contains_json_null(value, &ty),
                        "argument `{name}` {ty}: JSON null is not supported"
                    );
                    parse_json_as(value, &ty)
                        .map_err(|e| eyre::eyre!("argument `{name}` {ty}: {e}"))
                })
                .collect::<Result<Vec<_>>>()?;
            func.abi_encode_input(&values)?
        } else {
            encode_function_args(func, &self.args)?
        };

        Ok((func.clone(), data.into()))
    }

    /// Checks if the transaction is a deployment with a size above the active EVM specification's
    /// contract size limit or the specified `code_size_limit`.
    ///
    /// If `self.broadcast` is enabled, it asks confirmation of the user. Otherwise, it just warns
    /// the user.
    fn check_contract_sizes<N: Network>(
        &self,
        size_limits: ContractSizeLimits,
        result: &ScriptResult<N>,
        known_contracts: &ContractsByArtifact,
        create2_deployer: Address,
    ) -> Result<()> {
        // If disable-code-size-limit flag is enabled then skip the size check
        if self.disable_code_size_limit {
            return Ok(());
        }

        // (name, &init, &deployed)[]
        let mut bytecodes: Vec<(String, &[u8], &[u8])> = vec![];

        // From artifacts
        for (artifact, contract) in known_contracts.iter() {
            let Some(bytecode) = contract.bytecode() else { continue };
            let Some(deployed_bytecode) = contract.deployed_bytecode() else { continue };
            bytecodes.push((artifact.name.clone(), bytecode, deployed_bytecode));
        }

        // From traces
        let create_nodes = result.traces.iter().flat_map(|(_, traces)| {
            traces.nodes().iter().filter(|node| node.trace.kind.is_any_create())
        });
        let mut unknown_c = 0usize;
        for node in create_nodes {
            let init_code = &node.trace.data;
            let deployed_code = &node.trace.output;
            if !bytecodes.iter().any(|(_, b, _)| *b == init_code.as_ref()) {
                bytecodes.push((format!("Unknown{unknown_c}"), init_code, deployed_code));
                unknown_c += 1;
            }
        }

        let mut prompt_user = false;
        let max_size = size_limits.runtime;

        for (data, to) in result.transactions.iter().flat_map(|txes| {
            txes.iter().filter_map(|tx| {
                tx.transaction
                    .input()
                    .filter(|data| data.len() > max_size)
                    .map(|data| (data, tx.transaction.to()))
            })
        }) {
            // Find if it's a CREATE or CREATE2. Otherwise, skip transaction.
            let offset = match to {
                None => 0,
                // Size of the salt prefix.
                Some(to) if to == create2_deployer => 32,
                Some(_) => continue,
            };

            // Find artifact with a deployment code same as the data.
            if let Some((name, _, deployed_code)) =
                bytecodes.iter().find(|(_, init_code, _)| *init_code == &data[offset..])
            {
                let deployment_size = deployed_code.len();

                if deployment_size > max_size {
                    prompt_user = self.should_broadcast();
                    sh_err!(
                        "`{name}` is above the contract size limit ({deployment_size} > {max_size})."
                    )?;
                }
            }
        }

        // Only prompt if we're broadcasting and we've not disabled interactivity.
        if prompt_user && !self.non_interactive {
            if !dialoguer::console::Term::stderr().is_term() {
                eyre::bail!(
                    "contract above the code size limit requires confirmation; pass --non-interactive to continue without confirmation"
                );
            }
            if !Confirm::new().with_prompt("Do you wish to continue?").interact()? {
                eyre::bail!("User canceled the script.");
            }
        }

        Ok(())
    }

    fn contract_size_limits<FEN: FoundryEvmNetwork>(
        &self,
        config: &Config,
        evm_opts: &EvmOpts,
        hardfork: Option<FoundryHardfork>,
    ) -> ContractSizeLimits {
        self.evm
            .env
            .code_size_limit
            .or(evm_opts.env.code_size_limit)
            .or(config.code_size_limit)
            .map(ContractSizeLimits::with_runtime_limit)
            .or_else(|| {
                evm_opts
                    .networks
                    .contract_size_limits()
                    .map(|limits| ContractSizeLimits::new(limits.runtime, limits.initcode))
            })
            .unwrap_or_else(|| {
                let spec_id = hardfork
                    .and_then(SpecFor::<FEN>::from_foundry_hardfork)
                    .unwrap_or_else(|| config.evm_spec_id());
                ContractSizeLimits::for_spec_id(spec_id.into())
            })
    }

    /// We only broadcast transactions if --broadcast, --resume, or --verify was passed.
    const fn should_broadcast(&self) -> bool {
        self.broadcast || self.resume || self.verify
    }
}

impl Provider for ScriptArgs {
    fn metadata(&self) -> Metadata {
        Metadata::named("Script Args Provider")
    }

    fn data(&self) -> Result<Map<Profile, Dict>, figment::Error> {
        let mut dict = Dict::default();

        if let Some(etherscan_api_key) =
            self.etherscan_api_key.as_ref().filter(|s| !s.trim().is_empty())
        {
            dict.insert(
                "etherscan_api_key".to_string(),
                figment::value::Value::from(etherscan_api_key.clone()),
            );
        }

        if let Some(timeout) = self.timeout {
            dict.insert("transaction_timeout".to_string(), timeout.into());
        }

        if let Some(preset) = self.eip1559_fee_estimate {
            dict.insert(
                "eip1559_fee_estimate".to_string(),
                figment::value::Value::from(preset.to_string()),
            );
        }

        Ok(Map::from([(Config::selected_profile(), dict)]))
    }
}

#[derive(Serialize, Clone)]
#[serde(bound = "")]
pub struct ScriptResult<N: Network> {
    pub success: bool,
    #[serde(rename = "raw_logs")]
    pub logs: Vec<Log>,
    pub traces: Traces,
    pub gas_used: u64,
    pub labeled_addresses: AddressHashMap<String>,
    #[serde(skip)]
    pub debug_bytecodes: AddressHashMap<Bytes>,
    #[serde(skip)]
    pub transactions: Option<BroadcastableTransactions<N>>,
    pub returned: Bytes,
    #[serde(skip)]
    pub exit_reason: Option<InstrStop>,
    pub address: Option<Address>,
    #[serde(skip)]
    pub breakpoints: Breakpoints,
    /// Labels by the chain ID of the RPC fork active when they were set.
    #[serde(skip)]
    pub chain_labels: HashMap<(u64, Address), String>,
    /// How the RPC request failed when a cheatcode error that failure caused is the revert data.
    #[serde(skip)]
    pub rpc_failure: Option<RpcFailure>,
}

impl<N: Network> Default for ScriptResult<N> {
    fn default() -> Self {
        Self {
            success: Default::default(),
            logs: Default::default(),
            traces: Default::default(),
            gas_used: Default::default(),
            labeled_addresses: Default::default(),
            debug_bytecodes: Default::default(),
            transactions: Default::default(),
            returned: Default::default(),
            exit_reason: Default::default(),
            address: Default::default(),
            breakpoints: Default::default(),
            chain_labels: Default::default(),
            rpc_failure: Default::default(),
        }
    }
}

impl<N: Network> ScriptResult<N> {
    pub fn get_created_contracts(
        &self,
        known_contracts: &ContractsByArtifact,
    ) -> Vec<AdditionalContract> {
        self.traces
            .iter()
            .flat_map(|(_, traces)| {
                let nodes = traces.nodes();
                nodes.iter().filter_map(|node| {
                    if !node.trace.kind.is_any_create() || !node.trace.success {
                        return None;
                    }

                    let mut creator_code_addresses = Vec::new();
                    let mut parent = node.parent;
                    while let Some(parent_idx) = parent {
                        let ancestor = &nodes[parent_idx];
                        if !ancestor.trace.success {
                            return None;
                        }
                        if !ancestor.trace.kind.is_any_create()
                            && !creator_code_addresses.contains(&ancestor.trace.address)
                        {
                            creator_code_addresses.push(ancestor.trace.address);
                        }
                        parent = ancestor.parent;
                    }

                    let init_code = node.trace.data.clone();
                    let artifact = known_contracts.find_by_creation_code_prefix(init_code.as_ref());
                    let contract_name = artifact
                        .or_else(|| known_contracts.find_by_creation_code(init_code.as_ref()))
                        .map(|(id, _)| id.name.clone());
                    let exact_artifact_match = artifact.is_some_and(|(id, _)| {
                        !id.source.extension().is_some_and(|ext| ext == "vy")
                    });
                    Some(AdditionalContract {
                        call_kind: node.trace.kind,
                        address: node.trace.address,
                        contract_name,
                        exact_artifact_match,
                        init_code,
                        creator_code_addresses,
                        label: None,
                    })
                })
            })
            .collect()
    }
}

#[derive(Serialize)]
#[serde(bound = "N::TransactionRequest: Serialize, N::TxEnvelope: Serialize")]
struct JsonResult<'a, N: Network> {
    logs: Vec<String>,
    returns: &'a HashMap<String, NestedValue>,
    #[serde(flatten)]
    result: &'a ScriptResult<N>,
    /// Transactions the script recorded for broadcast, before on-chain simulation.
    broadcastable_transactions: Vec<&'a TransactionMaybeSigned<N>>,
}

#[derive(Clone, Debug)]
pub struct ScriptConfig<FEN: FoundryEvmNetwork> {
    pub config: Config,
    pub evm_opts: EvmOpts,
    /// Executor construction selected by concrete network dispatch.
    pub executor_builder: ExecutorBuilder<FEN>,
    /// Exact network hardfork selected for script execution.
    pub hardfork: Option<FoundryHardfork>,
    /// Source chain used for trace decoding and external identifiers.
    pub source_chain_id: Option<u64>,
    pub sender_nonce: u64,
    sender_nonce_override: Option<u64>,
    /// Pristine backend shared by preflight and cloned for each execution.
    backend: Backend<FEN>,
    /// Whether to batch all broadcast transactions into a single Tempo batch transaction.
    pub batch: bool,
    /// Tempo transaction options applied to broadcast transactions.
    pub tempo: TempoOpts,
}

impl<FEN: FoundryEvmNetwork> ScriptConfig<FEN> {
    pub(crate) async fn new(
        mut config: Config,
        mut evm_opts: EvmOpts,
        executor_builder: ExecutorBuilder<FEN>,
        batch: bool,
        tempo: TempoOpts,
        sender_nonce_override: Option<u64>,
    ) -> Result<Self> {
        // Linking and execution share the backend created here, before any preflight reads.
        prepare_script_source(&mut config, &mut evm_opts, None).await?;
        let backend = Backend::spawn_source(
            evm_opts.get_fork(&config, evm_opts.env.chain_id.unwrap_or_default(), None),
            evm_opts.local_evm_env::<FEN>(),
        )?;
        let sender_nonce = if let Some(sender_nonce) = sender_nonce_override {
            sender_nonce
        } else if evm_opts.fork_url.is_some() {
            backend.transaction_count(evm_opts.sender).await?
        } else {
            // dapptools compatibility
            1
        };

        Ok(Self {
            config,
            evm_opts,
            executor_builder,
            hardfork: None,
            source_chain_id: None,
            sender_nonce,
            sender_nonce_override,
            backend,
            batch,
            tempo,
        })
    }

    pub async fn update_sender(&mut self, sender: Address) -> Result<()> {
        self.sender_nonce = if let Some(sender_nonce) = self.sender_nonce_override {
            sender_nonce
        } else if self.evm_opts.fork_url.is_some() {
            self.backend.transaction_count(sender).await?
        } else {
            // dapptools compatibility
            1
        };
        self.evm_opts.sender = sender;
        Ok(())
    }

    async fn select_rpc(&mut self, fork_url: String) -> Result<()> {
        self.set_fork_url(fork_url);
        self.select_backend().await
    }

    /// Selects `fork_url` with the settings of its `rpc_endpoints` entry, as a fork cheatcode
    /// does.
    ///
    /// Callers select an RPC on a clone of the script's configuration, so one entry's settings do
    /// not carry over to another RPC. A URL without an entry drops the `--rpc-url` entry's `auth`.
    fn set_fork_url(&mut self, fork_url: String) {
        let endpoint =
            self.config.rpc_endpoints.resolve_by_url(&fork_url).unwrap_or_else(|| {
                RpcEndpoint::new(RpcEndpointUrl::Url(fork_url.clone())).resolve()
            });
        self.evm_opts.apply_rpc_endpoint(&endpoint);
        self.evm_opts.set_fork_url(fork_url);
    }

    async fn select_backend(&mut self) -> Result<()> {
        if self.evm_opts.fork_url.is_none() {
            if self.backend.fork().is_some() {
                self.backend.replace_fork(None, self.evm_opts.local_evm_env::<FEN>())?;
            }
            return Ok(());
        }
        if !self.prepare_requested_source().await? {
            return Ok(());
        }
        self.backend.replace_fork(
            self.evm_opts.get_fork(
                &self.config,
                self.evm_opts.env.chain_id.unwrap_or_default(),
                None,
            ),
            self.evm_opts.local_evm_env::<FEN>(),
        )
    }

    /// Prepares the requested RPC source. Returns `false` if the backend already serves it.
    async fn prepare_requested_source(&mut self) -> Result<bool> {
        if let Some(fork) = self.backend.fork() {
            if fork.matches_request(&self.evm_opts) {
                return Ok(false);
            }
            self.evm_opts.invalidate_fork_endpoint_if_source_changed(&fork);
        }
        let active_networks = self.config.networks;
        prepare_script_source(&mut self.config, &mut self.evm_opts, Some(active_networks)).await?;
        Ok(true)
    }

    /// Resolves the execution spec for `fork_url` without a backend for that RPC.
    ///
    /// Trace decoders only need the source chain and hardfork, so they do not open a fork cache.
    async fn resolve_rpc_execution_spec(&mut self, fork_url: String) -> Result<()> {
        self.set_fork_url(fork_url);
        if !self.prepare_requested_source().await? {
            self.resolve_execution_env().await?;
            return Ok(());
        }
        let (mut evm_env, _, fork_context) = self.evm_opts.env_with_fork_context::<FEN>().await?;
        let fork = fork_context.map(|context| (context.source_chain_id, context.hardfork));
        self.apply_execution_spec(&mut evm_env, fork);
        Ok(())
    }

    pub(crate) async fn update_tempo_session_sender(
        &mut self,
        wallets: &MultiWalletOpts,
        expected_sender: Option<Address>,
    ) -> Result<()> {
        if let Some(sender) =
            self.tempo.session_sender_for_multi_wallet(wallets, expected_sender)?
        {
            self.update_sender(sender).await?;
        }
        Ok(())
    }

    async fn get_runner_with_cheatcodes(
        &mut self,
        known_contracts: ContractsByArtifact,
        script_wallets: Wallets,
        debug: bool,
        target: ArtifactId,
        restricted: bool,
    ) -> Result<ScriptRunner<FEN>> {
        let mut runner = self
            ._get_runner(Some((known_contracts, script_wallets, target)), debug, restricted)
            .await?;

        // Script execution is synthetic. Keep the Tempo transaction context, but do not charge
        // protocol fees for deploying or calling the local script contract.
        if self.evm_opts.networks.is_tempo() {
            runner.executor.evm_env_mut().set_feature(EvmFeatures::FEE_CHARGE, false);
        }

        Ok(runner)
    }

    async fn _get_runner(
        &mut self,
        cheats_data: Option<(ContractsByArtifact, Wallets, ArtifactId)>,
        debug: bool,
        restricted: bool,
    ) -> Result<ScriptRunner<FEN>> {
        trace!("preparing script runner");
        let (evm_env, mut tx) = self.resolve_execution_env().await?;
        let db = self.backend.clone();

        // We need to enable tracing to decode contract names: local or external.
        let mut builder = self
            .executor_builder
            .clone()
            .inspectors(|stack| {
                stack
                    .logs(self.config.live_logs)
                    .trace_requirements(script_trace_requirements(&self.config, debug))
                    .create2_deployer(self.evm_opts.create2_deployer)
                    .fork_prefetch(self.evm_opts.fork_prefetch)
            })
            .gas_limit(self.evm_opts.gas_limit())
            .legacy_assertions(self.config.legacy_assertions);

        if let Some((known_contracts, script_wallets, target)) = cheats_data {
            builder = builder.inspectors(|stack| {
                let mut cheats_config = CheatsConfig::new(
                    &self.config,
                    self.evm_opts.clone(),
                    Some(known_contracts),
                    Some(target),
                    self.batch,
                );
                if restricted {
                    cheats_config.blocked_cheatcodes =
                        library_deployments::rerun_unsafe_cheatcode_selectors();
                }
                stack
                    .cheatcodes(cheats_config.into())
                    .wallets(script_wallets)
                    .enable_isolation(self.evm_opts.isolate)
            });
        }

        // Propagate fee token to the transaction environment so that internal EVM calls
        // (e.g. script deployment, setUp) use the correct fee token for Tempo networks.
        if let Some(fee_token) = self.tempo.fee_token {
            tx.set_fee_token(fee_token);
            // A fee token makes calls Tempo AA transactions, which are priced with EIP-1559 fees.
            tx.set_max_fee_per_gas(0);
            tx.set_max_priority_fee_per_gas(0);
        }

        let mut runner = ScriptRunner::new(
            builder.build(evm_env, tx, db, self.evm_opts.networks),
            self.evm_opts.clone(),
        )
        .with_debug_bytecodes(debug);

        if self.sender_nonce_override.is_some() {
            runner.executor.set_nonce(self.evm_opts.sender, self.sender_nonce)?;
        }

        Ok(runner)
    }

    /// Builds the execution environment and spec from the selected backend.
    async fn resolve_execution_env(
        &mut self,
    ) -> Result<(EvmEnvFor<FEN>, TransactionRequestFor<FEN>)> {
        let (mut evm_env, tx) = self.backend.env(&self.evm_opts).await?;
        let fork =
            self.backend.fork().map(|fork| (fork.context().source_chain_id, fork.exact_hardfork()));
        self.apply_execution_spec(&mut evm_env, fork);
        Ok((evm_env, tx))
    }

    /// Records the source chain and resolves the execution spec for a fork's source chain ID and
    /// exact hardfork.
    fn apply_execution_spec(
        &mut self,
        evm_env: &mut EvmEnvFor<FEN>,
        fork: Option<(ChainId, Option<FoundryHardfork>)>,
    ) {
        let fork_chain_id = fork.map(|(chain_id, _)| chain_id);
        let fork_hardfork = fork.and_then(|(_, hardfork)| hardfork);
        self.source_chain_id = fork_chain_id;
        self.hardfork = resolve_execution_spec::<EvmFactoryFor<FEN>>(
            self.config.evm_version,
            self.config.hardfork,
            evm_env,
            ExecutionSpecContext::local_or_script(fork_chain_id, fork_hardfork),
            None,
        );
    }
}

async fn prepare_script_source(
    config: &mut Config,
    evm_opts: &mut EvmOpts,
    active_networks: Option<NetworkConfigs>,
) -> Result<()> {
    if evm_opts.fork_url.is_none() {
        return Ok(());
    }
    if evm_opts.fork_endpoint.is_none() {
        evm_opts.infer_network_from_fork().await?;
    }
    if let Some(active_networks) = active_networks
        && !active_networks.supports_fork_source(&evm_opts.networks)
    {
        eyre::bail!(
            "fork network `{}` is incompatible with the active EVM",
            evm_opts.networks.execution_network()
        );
    }
    config.networks = evm_opts.networks;
    if let Some(identity) = evm_opts.fork_endpoint.clone() {
        let network_is_inferred = evm_opts.fork_network_is_inferred;
        evm_opts.expect_fork_endpoint(identity, network_is_inferred);
    }
    Ok(())
}

fn script_trace_requirements(config: &Config, debug: bool) -> TraceRequirements {
    TraceRequirements::none()
        .with_calls(true)
        .with_debug_recording(debug)
        .with_verbosity(config.tracing.verbosity)
        .with_decode_internal(if config.tracing.decode_internal {
            InternalTraceMode::Full
        } else {
            InternalTraceMode::None
        })
        .with_state_diff_all_steps(shell::is_json())
}

/// Returns the error of a script call that failed, coded as an RPC failure when a cheatcode's
/// failed RPC request caused the revert, and as `script.error` when the call halted.
fn revert_error(
    message: String,
    data: &Bytes,
    reason: &str,
    exit_reason: Option<InstrStop>,
    rpc_failure: Option<&RpcFailure>,
) -> eyre::Report {
    let (code, mut details) = match rpc_failure {
        Some(rpc) => (rpc.kind(), serde_json::json!(rpc)),
        None if exit_reason == Some(InstrStop::Revert) => ("script.revert", serde_json::json!({})),
        None => return json_failure(JsonMessage::error("script.error", message)).into(),
    };
    details["data"] = data.to_string().into();
    details["reason"] = reason.into();
    json_failure(JsonMessage::error(code, message).with_details(details)).into()
}

/// Returns a failure that `--json` reports as `error`.
fn json_failure(error: JsonMessage) -> JsonError {
    JsonError { data: serde_json::Value::Null, errors: vec![error] }
}

/// Returns `err` coded as `code` for `--json`, keeping its causes and its text.
fn coded(err: eyre::Report, code: &str) -> eyre::Report {
    // The handler drops the repeated top message when it prints the causes.
    let message = err.chain().next().unwrap().to_string();
    err.wrap_err(json_failure(JsonMessage::error(code, message)))
}

/// Returns a new report with `message`, keeping the `--json` code of `cause`.
fn flattened(message: String, cause: &(dyn std::error::Error + 'static)) -> eyre::Report {
    match rpc_failure_in(cause) {
        Some(rpc) => json_failure(
            JsonMessage::error(rpc.kind(), message).with_details(serde_json::json!(rpc)),
        )
        .into(),
        None => eyre::eyre!(message),
    }
}

/// Joins the errors of several sequences into one with all their messages, keeping the `--json`
/// code of the first that is not an RPC failure, since a revert does not call for a retry, or else
/// of the first.
fn joined(mut errors: Vec<eyre::Report>) -> eyre::Report {
    let message = errors.iter().map(ToString::to_string).collect::<Vec<_>>().join("\n");
    let is_rpc_failure = |err: &eyre::Report| match err.downcast_ref::<JsonError>() {
        Some(json) => json.errors[0].code.starts_with("rpc."),
        None => rpc_failure_in(err.as_ref()).is_some(),
    };
    let index = errors.iter().position(|err| !is_rpc_failure(err)).unwrap_or(0);
    errors.swap_remove(index).wrap_err(message)
}

/// Prints the `--json` failure envelope of `err`, whose message is the text of the whole error.
fn print_json_failure(err: &eyre::Report) -> Result<()> {
    let message = err.to_string();
    if let Some(json) = err.downcast_ref::<JsonError>() {
        let mut errors = json.errors.clone();
        errors[0].message = message;
        return print_json(&JsonEnvelope::failure_with_data(&json.data, errors));
    }
    let error = match rpc_failure_in(err.as_ref()) {
        Some(rpc) => JsonMessage::error(rpc.kind(), message).with_details(serde_json::json!(rpc)),
        None => JsonMessage::error("script.error", message),
    };
    print_json(&JsonEnvelope::<()>::error(error))
}

/// Returns whether `value` has a JSON `null` where it would be parsed as `ty`.
fn contains_json_null(value: &serde_json::Value, ty: &DynSolType) -> bool {
    match (value, ty) {
        (serde_json::Value::Null, _) => true,
        (
            serde_json::Value::Array(values),
            DynSolType::Array(ty) | DynSolType::FixedArray(ty, _),
        ) => values.iter().any(|value| contains_json_null(value, ty)),
        (serde_json::Value::Array(values), DynSolType::Tuple(types)) => {
            values.iter().zip(types).any(|(value, ty)| contains_json_null(value, ty))
        }
        (serde_json::Value::Object(map), ty) => {
            ty.as_custom_struct().is_some_and(|(_, fields, types)| {
                fields.iter().zip(types).any(|(field, ty)| {
                    map.get(field).is_some_and(|value| contains_json_null(value, ty))
                })
            })
        }
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::execute::RpcData;
    use alloy_chains::NamedChain;
    use alloy_network::Ethereum;
    use alloy_primitives::address;
    use alloy_provider::Provider as _;
    use alloy_rpc_types::TransactionRequest;
    use alloy_signer::SignerSync as _;
    use anvil::{NodeConfig, spawn};
    use axum::{Router, http::StatusCode, response::IntoResponse, routing::post};
    use foundry_cli::opts::TEMPO_SESSION_ID_ENV;
    use foundry_common::tempo::{
        GeneratedSessionKey, SessionAuthorizationRequest, SessionEntry, TEMPO_HOME_ENV,
        upsert_session_entry,
    };
    use foundry_config::UnresolvedEnvVarError;
    use foundry_evm::traces::{
        CallKind, CallTrace, CallTraceArena, CallTraceNode, SparsedTraceArena, TraceKind,
    };
    use reqwest::header::{AUTHORIZATION, CONTENT_TYPE, HeaderMap};
    use semver::Version;
    use std::{fs, num::NonZeroU64, sync::LazyLock};
    use tempfile::tempdir;
    use tokio::sync::{Mutex, MutexGuard};

    const SESSION_PRIVATE_KEY: &str =
        "0x59c6995e998f97a5a004497e5da3b5d2b2b66a87f064d39c44da0b6d6e4f8ff0";
    const SESSION_ROOT_PRIVATE_KEY: &str =
        "0xac0974bec39a17e36ba4a6b4d238ff944bacb478cbed5efcae784d7bf4f2ff80";
    const SESSION_ID_HEX: &str =
        "0x1111111111111111111111111111111111111111111111111111111111111111";
    const SESSION_ROOT_ADDRESS: &str = "0xf39Fd6e51aad88F6F4ce6aB8827279cffFb92266";
    static TEMPO_HOME_LOCK: LazyLock<Mutex<()>> = LazyLock::new(|| Mutex::new(()));

    fn assert_missing_orphaned_block(error: &eyre::Report) {
        let message = format!("{error:#}").to_ascii_lowercase();
        assert!(
            message.contains("failed to get block hash")
                || message.contains("not found")
                || message.contains("unknown block"),
            "unexpected orphaned block lookup error: {error:#}"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn script_fork_context_is_re_resolved_for_a_new_rpc() {
        let (api_a, handle_a) = spawn(NodeConfig::test()).await;
        let (api_b, handle_b) = spawn(NodeConfig::test()).await;
        api_a.anvil_mine(Some(U256::ONE), None).await.unwrap();
        api_b.anvil_mine(Some(U256::from(3)), None).await.unwrap();

        let evm_opts = EvmOpts {
            fork_url: Some(handle_a.http_endpoint()),
            sender: handle_a.dev_accounts().next().unwrap(),
            ..Default::default()
        };
        let mut config = ScriptConfig::<EthEvmNetwork>::new(
            Config::default(),
            evm_opts,
            ExecutorBuilder::<EthEvmNetwork>::new(),
            false,
            TempoOpts::default(),
            None,
        )
        .await
        .unwrap();
        let first = config.backend.fork().unwrap();
        assert_eq!(first.number(), 1);
        assert_eq!(config.evm_opts.fork_block_number, None);
        assert!(first.matches_request(&config.evm_opts));

        config._get_runner(None, false, false).await.unwrap();

        config.select_rpc(handle_b.http_endpoint()).await.unwrap();
        let second = config.backend.fork().unwrap();

        assert_eq!(second.number(), 3);
        assert_eq!(config.evm_opts.fork_block_number, None);
        assert!(second.matches_request(&config.evm_opts));
        assert_ne!(first, second);
    }

    #[cfg(feature = "monad")]
    #[tokio::test(flavor = "multi_thread")]
    async fn script_explicit_network_is_preserved_for_a_new_rpc() {
        let (api_a, handle_a) = spawn(NodeConfig::test_monad()).await;
        let (api_b, handle_b) = spawn(NodeConfig::test_monad()).await;
        api_a.anvil_mine(Some(U256::ONE), None).await.unwrap();
        api_b.anvil_mine(Some(U256::from(3)), None).await.unwrap();

        let evm_opts = EvmOpts {
            fork_url: Some(handle_a.http_endpoint()),
            sender: handle_a.dev_accounts().next().unwrap(),
            networks: NetworkConfigs::with_ethereum(),
            ..Default::default()
        };
        let mut config = ScriptConfig::<EthEvmNetwork>::new(
            Config::default(),
            evm_opts,
            ExecutorBuilder::<EthEvmNetwork>::new(),
            false,
            TempoOpts::default(),
            None,
        )
        .await
        .unwrap();
        assert_eq!(config.evm_opts.networks, NetworkConfigs::with_ethereum());

        config.select_rpc(handle_b.http_endpoint()).await.unwrap();
        let second = config.backend.fork().unwrap();

        assert_eq!(second.number(), 3);
        assert_eq!(second.context().network_profile, NetworkConfigs::with_monad());
        assert_eq!(config.evm_opts.networks, NetworkConfigs::with_ethereum());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn script_explicit_fork_block_is_preserved_for_a_new_rpc() {
        let (api_a, handle_a) = spawn(NodeConfig::test()).await;
        let (api_b, handle_b) = spawn(NodeConfig::test()).await;
        api_a.anvil_mine(Some(U256::from(2)), None).await.unwrap();
        api_b.anvil_mine(Some(U256::from(4)), None).await.unwrap();

        let evm_opts = EvmOpts {
            fork_url: Some(handle_a.http_endpoint()),
            fork_block_number: Some(1),
            sender: handle_a.dev_accounts().next().unwrap(),
            ..Default::default()
        };
        let mut config = ScriptConfig::<EthEvmNetwork>::new(
            Config::default(),
            evm_opts,
            ExecutorBuilder::<EthEvmNetwork>::new(),
            false,
            TempoOpts::default(),
            None,
        )
        .await
        .unwrap();
        config._get_runner(None, false, false).await.unwrap();

        config.select_rpc(handle_b.http_endpoint()).await.unwrap();
        let context = config.backend.fork().unwrap();

        assert_eq!(context.number(), 1);
        assert_eq!(config.evm_opts.fork_block_number, Some(1));
        assert!(context.matches_request(&config.evm_opts));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn script_explicit_fork_block_can_equal_previous_latest() {
        let (api_a, handle_a) = spawn(NodeConfig::test()).await;
        let (api_b, handle_b) = spawn(NodeConfig::test()).await;
        api_a.anvil_mine(Some(U256::ONE), None).await.unwrap();
        api_b.anvil_mine(Some(U256::ONE), None).await.unwrap();

        let evm_opts = EvmOpts {
            fork_url: Some(handle_a.http_endpoint()),
            sender: handle_a.dev_accounts().next().unwrap(),
            ..Default::default()
        };
        let mut config = ScriptConfig::<EthEvmNetwork>::new(
            Config::default(),
            evm_opts,
            ExecutorBuilder::<EthEvmNetwork>::new(),
            false,
            TempoOpts::default(),
            None,
        )
        .await
        .unwrap();
        let latest = config.backend.fork().unwrap();
        assert_eq!(config.evm_opts.fork_block_number, None);
        config._get_runner(None, false, false).await.unwrap();

        config.select_rpc(handle_b.http_endpoint()).await.unwrap();
        config.evm_opts.fork_block_number = Some(1);
        config.select_backend().await.unwrap();
        let explicit = config.backend.fork().unwrap();

        assert_eq!(explicit.number(), 1);
        assert_eq!(config.evm_opts.fork_block_number, Some(1));
        assert!(explicit.matches_request(&config.evm_opts));
        assert_ne!(latest, explicit);

        config._get_runner(None, false, false).await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn script_fork_cache_distinguishes_same_height_contexts() {
        let (api_a, handle_a) = spawn(NodeConfig::test()).await;
        let (api_b, handle_b) = spawn(NodeConfig::test()).await;
        let state_address = address!("0000000000000000000000000000000000001337");
        let balance_a = U256::ONE;
        let balance_b = U256::from(2);
        api_a.anvil_set_balance(state_address, balance_a).await.unwrap();
        api_b.anvil_set_balance(state_address, balance_b).await.unwrap();
        let original_prevrandao = B256::with_last_byte(0x42);
        api_a.anvil_set_next_block_prevrandao(original_prevrandao).await.unwrap();
        api_a.anvil_mine(Some(U256::ONE), None).await.unwrap();
        api_b.anvil_mine(Some(U256::ONE), None).await.unwrap();
        let url_a = handle_a.http_endpoint();
        let url_b = handle_b.http_endpoint();
        let sender = handle_a.dev_accounts().next().unwrap();

        let evm_opts = EvmOpts { fork_url: Some(url_a.clone()), sender, ..Default::default() };
        let mut config = ScriptConfig::<EthEvmNetwork>::new(
            Config::default(),
            evm_opts,
            ExecutorBuilder::<EthEvmNetwork>::new(),
            false,
            TempoOpts::default(),
            None,
        )
        .await
        .unwrap();
        let mut runner_a = config._get_runner(None, false, false).await.unwrap();
        assert_eq!(runner_a.executor.get_balance(state_address).unwrap(), balance_a);
        let first_a = config.backend.fork().unwrap();
        let cache_a = runner_a.executor.backend().active_fork_info().unwrap().id.clone();
        runner_a.executor.set_balance(state_address, U256::from(3)).unwrap();

        config.select_rpc(url_b.clone()).await.unwrap();
        let runner_b = config._get_runner(None, false, false).await.unwrap();
        assert_eq!(runner_b.executor.get_balance(state_address).unwrap(), balance_b);
        let context_b = config.backend.fork().unwrap().clone();
        assert_eq!(context_b.number(), 1);

        config.select_rpc(url_a.clone()).await.unwrap();
        let reused_a = config._get_runner(None, false, false).await.unwrap();
        assert_eq!(reused_a.executor.get_balance(state_address).unwrap(), balance_a);
        // A reused fork shares the creating fork's RPC cache under a suffixed ID.
        let reused_id = &reused_a.executor.backend().active_fork_info().unwrap().id;
        assert!(
            reused_id.0 == cache_a.0 || reused_id.0.starts_with(&format!("{}-", cache_a.0)),
            "{reused_id:?} does not reuse {cache_a:?}"
        );
        config.select_rpc(url_b.clone()).await.unwrap();

        let provider_a = handle_a.http_provider();
        provider_a
            .raw_request::<_, ()>("anvil_reorg".into(), (1_u64, Vec::<serde_json::Value>::new()))
            .await
            .unwrap();
        let replacement = provider_a.get_block_by_number(1.into()).await.unwrap().unwrap();
        assert_eq!(replacement.header.number, first_a.number());
        assert_ne!(replacement.header.hash, first_a.hash());
        assert_ne!(replacement.header.mix_hash, Some(original_prevrandao));

        config.select_rpc(url_a.clone()).await.unwrap();
        let second_a = config.backend.fork().unwrap();
        assert_eq!(second_a.number(), first_a.number());
        assert_eq!(second_a.hash(), replacement.header.hash);
        assert_ne!(second_a.hash(), first_a.hash());

        let runner = config._get_runner(None, false, false).await.unwrap();
        assert_eq!(runner.executor.get_balance(state_address).unwrap(), balance_a);
        assert_eq!(
            runner.executor.evm_env().block.prevrandao,
            U256::from_be_bytes(replacement.header.mix_hash.unwrap().0)
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn script_same_endpoint_keeps_backend_block() {
        let (api, handle) = spawn(NodeConfig::test()).await;
        api.anvil_mine(Some(U256::ONE), None).await.unwrap();
        let url = handle.http_endpoint();
        let evm_opts = EvmOpts {
            fork_url: Some(url.clone()),
            sender: handle.dev_accounts().next().unwrap(),
            ..Default::default()
        };
        let mut config = ScriptConfig::<EthEvmNetwork>::new(
            Config::default(),
            evm_opts,
            ExecutorBuilder::<EthEvmNetwork>::new(),
            false,
            TempoOpts::default(),
            None,
        )
        .await
        .unwrap();
        let resolved = config.backend.fork().unwrap();
        config._get_runner(None, false, false).await.unwrap();

        api.anvil_mine(Some(U256::ONE), None).await.unwrap();
        config.select_rpc(url.clone()).await.unwrap();
        let runner = config._get_runner(None, false, false).await.unwrap();

        assert_eq!(config.backend.fork().as_ref(), Some(&resolved));
        assert_eq!(runner.executor.evm_env().block.number, U256::ONE);
        assert_eq!(config.evm_opts.fork_block_number, None);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn script_fork_changed_headers_replace_cached_backend() {
        let (api, handle) = spawn(NodeConfig::test()).await;
        api.anvil_mine(Some(U256::ONE), None).await.unwrap();
        let url = handle.http_endpoint();
        let evm_opts = EvmOpts {
            fork_url: Some(url.clone()),
            sender: handle.dev_accounts().next().unwrap(),
            ..Default::default()
        };
        let mut config = ScriptConfig::<EthEvmNetwork>::new(
            Config::default(),
            evm_opts,
            ExecutorBuilder::<EthEvmNetwork>::new(),
            false,
            TempoOpts::default(),
            None,
        )
        .await
        .unwrap();
        config._get_runner(None, false, false).await.unwrap();
        let without_headers = config.backend.fork().unwrap().clone();

        config.evm_opts.fork_headers = Some(vec!["x-foundry-test: resolved-fork".to_string()]);
        config.select_backend().await.unwrap();
        let with_headers = config.backend.fork().unwrap();
        config._get_runner(None, false, false).await.unwrap();

        assert_ne!(without_headers, with_headers);
        assert!(with_headers.matches_request(&config.evm_opts));
    }

    async fn assert_same_url_fork_auth_change_re_resolves(
        configure_initial: impl FnOnce(&mut EvmOpts),
        configure_changed: impl FnOnce(&mut EvmOpts),
    ) {
        let (api, handle) = spawn(NodeConfig::test()).await;
        let mut evm_opts = EvmOpts {
            fork_url: Some(handle.http_endpoint()),
            fork_block_number: Some(0),
            networks: NetworkConfigs::with_ethereum(),
            ..Default::default()
        };
        evm_opts.env.chain_id = Some(42);
        configure_initial(&mut evm_opts);

        let mut config = ScriptConfig::<EthEvmNetwork>::new(
            Config::default(),
            evm_opts,
            ExecutorBuilder::<EthEvmNetwork>::new(),
            false,
            TempoOpts::default(),
            None,
        )
        .await
        .unwrap();
        config._get_runner(None, false, false).await.unwrap();
        let first = config.backend.fork().unwrap().clone();
        let first_instance = first.context().instance_id.unwrap();

        api.anvil_reset(None).await.unwrap();
        assert_ne!(api.instance_id(), first_instance);
        configure_changed(&mut config.evm_opts);

        config.select_backend().await.unwrap();
        let second = config.backend.fork().unwrap();
        assert_ne!(second.context().instance_id, Some(first_instance));
        assert_ne!(second, first);
        assert_eq!(config.evm_opts.fork_block_number, Some(0));
        assert_eq!(config.evm_opts.networks, NetworkConfigs::with_ethereum());
        assert_eq!(config.evm_opts.env.chain_id, Some(42));

        config._get_runner(None, false, false).await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn script_same_url_rpc_headers_change_adopts_new_fork_identity() {
        assert_same_url_fork_auth_change_re_resolves(
            |evm_opts| evm_opts.rpc_headers = Some(vec!["x-fork-source: first".to_string()]),
            |evm_opts| evm_opts.rpc_headers = Some(vec!["x-fork-source: second".to_string()]),
        )
        .await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn script_same_url_jwt_change_adopts_new_fork_identity() {
        const FIRST_JWT: &str = "5c43996d0d150a81f06ae452fce38120d97a4156650aec7487b3384bfe32edae";
        const SECOND_JWT: &str = "cabee703106087906e50f3e75a6ddbab60809f980511d1d1548d449d52220795";

        assert_same_url_fork_auth_change_re_resolves(
            |evm_opts| evm_opts.rpc_jwt = Some(FIRST_JWT.to_string()),
            |evm_opts| evm_opts.rpc_jwt = Some(SECOND_JWT.to_string()),
        )
        .await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn script_rpc_forks_use_rpc_endpoint_auth() {
        let (_api, handle) = spawn(NodeConfig::test()).await;
        let upstream = handle.http_endpoint();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/", listener.local_addr().unwrap());
        let router = Router::new().route(
            "/",
            post(move |headers: HeaderMap, body: String| {
                let upstream = upstream.clone();
                async move {
                    if headers.get(AUTHORIZATION).is_none_or(|auth| auth != "Bearer token") {
                        return StatusCode::UNAUTHORIZED.into_response();
                    }
                    let response = reqwest::Client::builder()
                        .no_proxy()
                        .build()
                        .unwrap()
                        .post(upstream)
                        .header(CONTENT_TYPE, "application/json")
                        .body(body)
                        .send()
                        .await
                        .unwrap();
                    ([(CONTENT_TYPE, "application/json")], response.text().await.unwrap())
                        .into_response()
                }
            }),
        );
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let config = Config {
            rpc_endpoints: serde_json::from_value(serde_json::json!({
                "private": { "endpoint": url, "auth": "Bearer token" },
            }))
            .unwrap(),
            ..Default::default()
        };
        // `--rpc-url` reaches the entry's endpoint before the script runs.
        let (main_config, main_opts) = ScriptArgs::default()
            .resolved_evm_opts(
                config.clone(),
                EvmOpts { fork_url: Some(url.clone()), ..Default::default() },
            )
            .await
            .unwrap();
        let main = ScriptConfig::<EthEvmNetwork>::new(
            main_config,
            main_opts,
            ExecutorBuilder::<EthEvmNetwork>::new(),
            false,
            TempoOpts::default(),
            None,
        )
        .await
        .unwrap();
        // Another RPC without an entry does not receive the entry's `auth`.
        let mut other = main.clone();
        other.select_rpc(handle.http_endpoint()).await.unwrap();
        assert_eq!(other.evm_opts.fork_headers, None);
        let config = ScriptConfig::<EthEvmNetwork>::new(
            config,
            EvmOpts::default(),
            ExecutorBuilder::<EthEvmNetwork>::new(),
            false,
            TempoOpts::default(),
            None,
        )
        .await
        .unwrap();

        // On-chain simulation forks each RPC, and `--skip-simulation` still resolves its spec.
        config.clone().select_rpc(url.clone()).await.unwrap();
        config.clone().resolve_rpc_execution_spec(url.clone()).await.unwrap();

        // The chain ID that transactions are bundled with comes from the same backend.
        let mut rpc_data = RpcData {
            total_rpcs: std::iter::once(url.clone()).collect(),
            missing_rpc: false,
            chain_ids: Default::default(),
            hardforks: Default::default(),
        };
        rpc_data.check_shanghai_support(&main.config).await.unwrap();
        assert_eq!(rpc_data.chain_ids.get(&url), Some(&31337));

        server.abort();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn script_runner_env_preserves_prepared_fork_after_reorg() {
        let (api, handle) = spawn(NodeConfig::test()).await;
        let prevrandao = B256::with_last_byte(0x42);
        api.anvil_set_next_block_prevrandao(prevrandao).await.unwrap();
        api.anvil_mine(Some(U256::ONE), None).await.unwrap();

        let evm_opts = EvmOpts {
            fork_url: Some(handle.http_endpoint()),
            sender: handle.dev_accounts().next().unwrap(),
            ..Default::default()
        };
        let mut config = ScriptConfig::<EthEvmNetwork>::new(
            Config::default(),
            evm_opts,
            ExecutorBuilder::<EthEvmNetwork>::new(),
            false,
            TempoOpts::default(),
            None,
        )
        .await
        .unwrap();
        assert!(
            config
                .backend
                .can_use_create2_deployer(config.evm_opts.create2_deployer)
                .await
                .unwrap()
        );
        config._get_runner(None, false, false).await.unwrap();

        let provider = handle.http_provider();
        let pinned = config.backend.fork().unwrap();
        provider
            .raw_request::<_, ()>("anvil_reorg".into(), (1_u64, Vec::<serde_json::Value>::new()))
            .await
            .unwrap();
        let replacement = provider.get_block_by_number(1.into()).await.unwrap().unwrap();
        assert_ne!(replacement.header.hash, pinned.hash());
        assert_ne!(replacement.header.mix_hash, Some(prevrandao));

        // Reusing the prepared environment must not adopt the replacement block header.
        config.select_rpc(handle.http_endpoint()).await.unwrap();
        match config._get_runner(None, false, false).await {
            Ok(runner) => {
                assert_eq!(
                    runner.executor.evm_env().block.prevrandao,
                    U256::from_be_bytes(prevrandao.0)
                );
            }
            Err(error) => assert_missing_orphaned_block(&error),
        }
        assert_eq!(config.backend.fork().as_ref(), Some(&pinned));
    }

    #[test]
    fn script_trace_requirements_honor_tracing_verbosity() {
        let mut config = Config::default();
        config.tracing.verbosity = 5;

        let tracing = script_trace_requirements(&config, false).into_config().unwrap();
        assert!(tracing.record_state_diff);
    }

    #[test]
    fn created_contracts_include_successful_creator_code_ancestry() {
        let root = Address::repeat_byte(0x11);
        let implementation = Address::repeat_byte(0x22);
        let helper = Address::repeat_byte(0x33);
        let created = Address::repeat_byte(0x44);
        let init_code = Bytes::from_static(&[0x60, 0x00]);
        let mut arena = CallTraceArena::default();
        arena.nodes_mut()[0].trace =
            CallTrace { success: true, address: root, kind: CallKind::Call, ..Default::default() };
        arena.nodes_mut().extend([
            CallTraceNode {
                parent: Some(0),
                idx: 1,
                trace: CallTrace {
                    success: true,
                    address: implementation,
                    kind: CallKind::DelegateCall,
                    ..Default::default()
                },
                ..Default::default()
            },
            CallTraceNode {
                parent: Some(1),
                idx: 2,
                trace: CallTrace {
                    success: true,
                    address: helper,
                    kind: CallKind::Call,
                    ..Default::default()
                },
                ..Default::default()
            },
            CallTraceNode {
                parent: Some(2),
                idx: 3,
                trace: CallTrace {
                    success: true,
                    address: created,
                    kind: CallKind::Create2,
                    data: init_code.clone(),
                    ..Default::default()
                },
                ..Default::default()
            },
        ]);
        let result = ScriptResult::<Ethereum> {
            traces: vec![(
                TraceKind::Execution,
                SparsedTraceArena {
                    arena,
                    ignored: Default::default(),
                    diagnostics: Default::default(),
                    transient_storage: Default::default(),
                    debug_steps: None,
                },
            )],
            ..Default::default()
        };

        let contracts = result.get_created_contracts(&ContractsByArtifact::default());
        assert_eq!(contracts.len(), 1);
        assert_eq!(contracts[0].address, created);
        assert_eq!(contracts[0].init_code, init_code);
        assert_eq!(contracts[0].creator_code_addresses, [helper, implementation, root]);
    }

    #[test]
    fn created_contracts_exclude_creations_rolled_back_by_an_ancestor() {
        let mut arena = CallTraceArena::default();
        arena.nodes_mut()[0].trace = CallTrace { success: true, ..Default::default() };
        arena.nodes_mut().extend([
            CallTraceNode {
                parent: Some(0),
                idx: 1,
                trace: CallTrace { success: false, kind: CallKind::Call, ..Default::default() },
                ..Default::default()
            },
            CallTraceNode {
                parent: Some(1),
                idx: 2,
                trace: CallTrace {
                    success: true,
                    kind: CallKind::Create,
                    data: Bytes::from_static(&[0x60, 0x00]),
                    ..Default::default()
                },
                ..Default::default()
            },
        ]);
        let result = ScriptResult::<Ethereum> {
            traces: vec![(
                TraceKind::Execution,
                SparsedTraceArena {
                    arena,
                    ignored: Default::default(),
                    diagnostics: Default::default(),
                    transient_storage: Default::default(),
                    debug_steps: None,
                },
            )],
            ..Default::default()
        };

        assert!(result.get_created_contracts(&ContractsByArtifact::default()).is_empty());
    }

    fn active_session_entry(
        session_id: B256,
        root_account: Address,
        chain_id: u64,
    ) -> SessionEntry {
        let foundry_wallets::WalletSigner::Local(root) =
            foundry_wallets::utils::create_private_key_signer(SESSION_ROOT_PRIVATE_KEY).unwrap()
        else {
            unreachable!("a raw private key always creates a local signer")
        };
        assert_eq!(root.address(), root_account);
        let key = GeneratedSessionKey::from_private_key(SESSION_PRIVATE_KEY).unwrap();
        let prepared = SessionAuthorizationRequest {
            session_id,
            root_account,
            chain_id,
            key_address: key.address(),
            expiry: NonZeroU64::new(u64::MAX).unwrap(),
            scope: vec![tempo_primitives::transaction::CallScope {
                target: Address::repeat_byte(0xaa),
                selector_rules: vec![],
            }],
            spend_limits: vec![],
        }
        .prepare(0)
        .unwrap();
        let signature = root.sign_hash_sync(&prepared.authorization.signature_hash()).unwrap();
        let authorization = prepared
            .authorization
            .clone()
            .into_signed(tempo_primitives::transaction::PrimitiveSignature::Secp256k1(signature));
        prepared.into_active_entry(key, &authorization).unwrap()
    }

    struct TempoHomeGuard {
        _guard: MutexGuard<'static, ()>,
    }

    impl TempoHomeGuard {
        async fn set(path: &std::path::Path) -> Self {
            let guard = TEMPO_HOME_LOCK.lock().await;
            // SAFETY: test-only environment override for Tempo local state.
            unsafe {
                std::env::remove_var(TEMPO_SESSION_ID_ENV);
                std::env::set_var(TEMPO_HOME_ENV, path);
            }
            Self { _guard: guard }
        }
    }

    impl Drop for TempoHomeGuard {
        fn drop(&mut self) {
            // SAFETY: restore process environment after the critical section.
            unsafe {
                std::env::remove_var(TEMPO_HOME_ENV);
                std::env::remove_var(TEMPO_SESSION_ID_ENV);
            }
        }
    }

    fn session_root() -> Address {
        SESSION_ROOT_ADDRESS.parse().unwrap()
    }

    #[test]
    fn can_parse_sig() {
        let sig = "0x522bb704000000000000000000000000f39fd6e51aad88f6f4ce6ab8827279cfFFb92266";
        let args = ScriptArgs::parse_from(["foundry-cli", "Contract.sol", "--sig", sig]);
        assert_eq!(args.sig, sig);
    }

    // `--resume` with available signers never runs the script, so parsing must not need the file.
    #[test]
    fn args_json_is_not_read_at_parse_time() {
        let args = ScriptArgs::try_parse_from([
            "foundry-cli",
            "Contract.sol",
            "--args-json",
            "missing.json",
            "--resume",
        ])
        .unwrap();
        assert_eq!(args.args_json, Some(PathBuf::from("missing.json")));
    }

    #[test]
    fn short_hex_sig_is_resolved_as_function_name() {
        let abi = JsonAbi::parse(["function fade()", "function run()"]).unwrap();
        let method = |sig: &str| {
            ScriptArgs::parse_from(["foundry-cli", "Contract.sol", "--sig", sig])
                .get_method_and_calldata(&abi)
        };

        let fade = abi.function("fade").unwrap()[0].clone();
        let (func, calldata) = method("fade").unwrap();
        assert_eq!(func, fade);
        assert_eq!(calldata, Bytes::from(fade.selector()));

        for sig in ["", "0x12"] {
            assert_eq!(
                method(sig).unwrap_err().to_string(),
                format!("Function `{sig}` not found in the ABI")
            );
        }

        // Hex with a full selector is still raw calldata.
        let run = abi.function("run").unwrap()[0].clone();
        let (func, calldata) = method(&hex::encode(run.selector())).unwrap();
        assert_eq!(func, run);
        assert_eq!(calldata, Bytes::from(run.selector()));
    }

    #[test]
    fn parses_confirmations() {
        let args = ScriptArgs::parse_from(["foundry-cli", "Contract.sol"]);
        assert_eq!(args.confirmations, DEFAULT_CONFIRMATIONS);

        let args = ScriptArgs::parse_from(["foundry-cli", "Contract.sol", "--confirmations", "6"]);
        assert_eq!(args.confirmations, 6);

        let err =
            ScriptArgs::try_parse_from(["foundry-cli", "Contract.sol", "--confirmations", "0"])
                .unwrap_err();
        assert_eq!(err.kind(), clap::error::ErrorKind::ValueValidation);
    }

    #[test]
    fn verify_external_requires_verify() {
        let err = ScriptArgs::try_parse_from(["foundry-cli", "Contract.sol", "--verify-external"])
            .unwrap_err();
        assert_eq!(err.kind(), clap::error::ErrorKind::MissingRequiredArgument);

        let args = ScriptArgs::try_parse_from([
            "foundry-cli",
            "Contract.sol",
            "--broadcast",
            "--verify",
            "--verify-external",
        ])
        .unwrap();
        assert!(args.verify_external);
    }

    #[test]
    fn verify_external_requires_simulation_and_online_mode() {
        for conflicting_arg in ["--skip-simulation", "--offline"] {
            let err = ScriptArgs::try_parse_from([
                "foundry-cli",
                "Contract.sol",
                "--broadcast",
                "--verify",
                "--verify-external",
                conflicting_arg,
            ])
            .unwrap_err();
            assert_eq!(err.kind(), clap::error::ErrorKind::ArgumentConflict);
        }
    }

    #[test]
    fn rejects_max_sender_nonce() {
        let max_valid_nonce = (u64::MAX - 1).to_string();
        let args = ScriptArgs::try_parse_from([
            "foundry-cli",
            "Contract.sol",
            "--sender-nonce",
            &max_valid_nonce,
        ])
        .unwrap();
        assert_eq!(args.sender_nonce, Some(u64::MAX - 1));

        let max_nonce = u64::MAX.to_string();
        let err = ScriptArgs::try_parse_from([
            "foundry-cli",
            "Contract.sol",
            "--sender-nonce",
            &max_nonce,
        ])
        .unwrap_err();
        assert_eq!(err.kind(), clap::error::ErrorKind::ValueValidation);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn update_sender_fork_does_not_read_nonce_from_replacement_block() {
        let (_api, handle) = spawn(NodeConfig::test()).await;
        let accounts = handle.dev_wallets().collect::<Vec<_>>();
        let original_sender = accounts[0].address();
        let replacement_sender = accounts[1].address();
        let provider = handle.http_provider();
        let tx = TransactionRequest::default()
            .from(replacement_sender)
            .to(original_sender)
            .value(U256::ONE);
        provider.send_transaction(tx.into()).await.unwrap().get_receipt().await.unwrap();

        let evm_opts = EvmOpts {
            fork_url: Some(handle.http_endpoint()),
            sender: original_sender,
            ..Default::default()
        };
        let mut config = ScriptConfig::<EthEvmNetwork>::new(
            Config::default(),
            evm_opts,
            ExecutorBuilder::<EthEvmNetwork>::new(),
            false,
            TempoOpts::default(),
            None,
        )
        .await
        .unwrap();
        let resolved = config.backend.fork().unwrap();
        assert_eq!(config.evm_opts.fork_block_number, None);
        assert_eq!(config.sender_nonce, 0);

        provider
            .raw_request::<_, ()>("anvil_reorg".into(), (1_u64, Vec::<serde_json::Value>::new()))
            .await
            .unwrap();
        assert_eq!(provider.get_transaction_count(replacement_sender).number(1).await.unwrap(), 0);

        match config.update_sender(replacement_sender).await {
            Ok(()) => assert_eq!(config.sender_nonce, 1),
            Err(error) => assert_missing_orphaned_block(&error),
        }
        assert_eq!(config.backend.fork().as_ref(), Some(&resolved));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn sender_nonce_override_does_not_refresh_fork() {
        let (_api, handle) = spawn(NodeConfig::test()).await;
        let sender = handle.dev_accounts().next().unwrap();
        let evm_opts =
            EvmOpts { fork_url: Some(handle.http_endpoint()), sender, ..Default::default() };
        let mut config = ScriptConfig::<EthEvmNetwork>::new(
            Config::default(),
            evm_opts,
            ExecutorBuilder::<EthEvmNetwork>::new(),
            false,
            TempoOpts::default(),
            Some(7),
        )
        .await
        .unwrap();

        config.evm_opts.set_fork_url("http://127.0.0.1:1".to_string());
        config.update_sender(Address::with_last_byte(0x42)).await.unwrap();
        assert_eq!(config.sender_nonce, 7);
    }

    #[tokio::test(flavor = "multi_thread")]
    #[cfg(feature = "monad")]
    async fn script_runner_preserves_nested_fork_source_chain() {
        let (_origin_api, origin_handle) = spawn(
            NodeConfig::test_monad()
                .with_chain_id(Some(NamedChain::MonadTestnet as u64))
                .with_hardfork(Some(foundry_evm::hardforks::MonadHardfork::MonadNine.into())),
        )
        .await;
        let (_fork_api, fork_handle) = spawn(
            NodeConfig::test_monad()
                .with_chain_id(Some(NamedChain::Mainnet as u64))
                .with_no_storage_caching(true)
                .with_eth_rpc_url(Some(origin_handle.http_endpoint()))
                .with_fork_block_number(Some(0u64)),
        )
        .await;
        let mut evm_opts =
            EvmOpts { fork_url: Some(fork_handle.http_endpoint()), ..Default::default() };
        evm_opts.infer_network_from_fork().await.unwrap();
        let config = Config { networks: evm_opts.networks, ..Default::default() };
        let mut script = ScriptConfig::<MonadEvmNetwork>::new(
            config,
            evm_opts,
            ExecutorBuilder::<MonadEvmNetwork>::new(),
            false,
            TempoOpts::default(),
            None,
        )
        .await
        .unwrap();

        let _runner = script._get_runner(None, false, false).await.unwrap();

        assert_eq!(script.source_chain_id, Some(NamedChain::MonadTestnet as u64));
        assert_eq!(
            script.hardfork,
            Some(FoundryHardfork::Monad(foundry_evm::hardforks::MonadHardfork::MonadNine))
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn tempo_runner_fee_charge_matches_execution_context() {
        let (_api, handle) = spawn(NodeConfig::test_tempo()).await;
        let networks = NetworkConfigs::with_tempo();
        let evm_opts = EvmOpts {
            fork_url: Some(handle.http_endpoint()),
            sender: handle.dev_accounts().next().unwrap(),
            networks,
            ..Default::default()
        };
        let config = Config { networks, ..Default::default() };
        let mut script = ScriptConfig::<TempoEvmNetwork>::new(
            config,
            evm_opts,
            ExecutorBuilder::<TempoEvmNetwork>::new(),
            false,
            TempoOpts::default(),
            None,
        )
        .await
        .unwrap();

        let rpc_runner = script._get_runner(None, false, false).await.unwrap();
        assert!(rpc_runner.executor.evm_env().version.feature(EvmFeatures::FEE_CHARGE));

        let target = ArtifactId {
            path: PathBuf::from("Script.json"),
            name: "Script".to_string(),
            source: PathBuf::from("Script.sol"),
            version: Version::new(0, 8, 30),
            build_id: String::new(),
            profile: "default".to_string(),
        };
        let synthetic_runner = script
            .get_runner_with_cheatcodes(
                ContractsByArtifact::default(),
                Wallets::new(Default::default(), None),
                false,
                target,
                false,
            )
            .await
            .unwrap();
        assert!(!synthetic_runner.executor.evm_env().version.feature(EvmFeatures::FEE_CHARGE));
    }

    #[test]
    fn can_parse_shared_tempo_opts() {
        let args = ScriptArgs::parse_from([
            "foundry-cli",
            "Contract.sol",
            "--tempo.fee-token",
            "1",
            "--tempo.expires",
            "10",
        ]);

        assert_eq!(
            args.tempo.fee_token,
            Some(address!("0x20C0000000000000000000000000000000000001"))
        );
        assert_eq!(args.tempo.expires, Some(10));
    }

    #[test]
    fn can_parse_sponsor_tempo_opts() {
        let args = ScriptArgs::parse_from([
            "foundry-cli",
            "Contract.sol",
            "--tempo.sponsor",
            SESSION_ROOT_ADDRESS,
            "--tempo.sponsor-signer",
            "env://TEMPO_SPONSOR_PK",
        ]);

        assert_eq!(args.tempo.sponsor, Some(session_root()));
        assert_eq!(args.tempo.sponsor_signer.as_deref(), Some("env://TEMPO_SPONSOR_PK"));
    }

    #[test]
    fn can_parse_full_tempo_opts() {
        let args =
            ScriptArgs::parse_from(["foundry-cli", "Contract.sol", "--tempo.nonce-key", "1"]);

        assert_eq!(args.tempo.nonce_key, Some(U256::ONE));
    }

    #[test]
    fn can_parse_tempo_session_opt() {
        let args = ScriptArgs::parse_from([
            "foundry-cli",
            "Contract.sol",
            "--tempo.session",
            SESSION_ID_HEX,
        ]);

        assert_eq!(args.tempo.session, Some(B256::repeat_byte(0x11)),);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn tempo_session_sets_script_sender_to_root_account() {
        let temp = tempdir().unwrap();
        let session_id = B256::repeat_byte(0x22);
        let root = session_root();
        let chain_id = foundry_common::DEV_CHAIN_ID;

        let _guard = TempoHomeGuard::set(temp.path()).await;
        upsert_session_entry(active_session_entry(session_id, root, chain_id)).unwrap();

        let args = ScriptArgs::parse_from([
            "foundry-cli",
            "Contract.sol",
            "--tempo.session",
            &format!("{session_id:?}"),
        ]);
        let evm_opts = EvmOpts {
            networks: NetworkConfigs::with_tempo(),
            env: foundry_evm::opts::Env { chain_id: Some(chain_id), ..Default::default() },
            ..Default::default()
        };

        let state = args
            .preprocess::<TempoEvmNetwork>(
                Config::default(),
                evm_opts,
                ExecutorBuilder::<TempoEvmNetwork>::new(),
            )
            .await
            .unwrap();
        assert_eq!(state.script_config.evm_opts.sender, root);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn tempo_session_resume_multi_defers_session_sender_until_reexecution() {
        let temp = tempdir().unwrap();
        let session_id = B256::repeat_byte(0x55);
        let root = session_root();
        let chain_id = 4217;

        let _guard = TempoHomeGuard::set(temp.path()).await;
        upsert_session_entry(active_session_entry(session_id, root, chain_id)).unwrap();

        let args = ScriptArgs::parse_from([
            "foundry-cli",
            "Contract.sol",
            "--resume",
            "--multi",
            "--tempo.session",
            &format!("{session_id:?}"),
        ]);
        let evm_opts = EvmOpts { networks: NetworkConfigs::with_tempo(), ..Default::default() };

        let state = args
            .preprocess::<TempoEvmNetwork>(
                Config::default(),
                evm_opts,
                ExecutorBuilder::<TempoEvmNetwork>::new(),
            )
            .await
            .unwrap();
        assert_ne!(state.script_config.evm_opts.sender, root);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn tempo_session_resume_defers_session_sender_until_reexecution() {
        let temp = tempdir().unwrap();
        let session_id = B256::repeat_byte(0x77);
        let root = session_root();
        let chain_id = 4217;

        let _guard = TempoHomeGuard::set(temp.path()).await;
        upsert_session_entry(active_session_entry(session_id, root, chain_id)).unwrap();

        let args = ScriptArgs::parse_from([
            "foundry-cli",
            "Contract.sol",
            "--resume",
            "--tempo.session",
            &format!("{session_id:?}"),
        ]);
        let evm_opts = EvmOpts { networks: NetworkConfigs::with_tempo(), ..Default::default() };

        let state = args
            .preprocess::<TempoEvmNetwork>(
                Config::default(),
                evm_opts,
                ExecutorBuilder::<TempoEvmNetwork>::new(),
            )
            .await
            .unwrap();
        assert_ne!(state.script_config.evm_opts.sender, root);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn tempo_session_non_resume_multi_sets_sender_without_chain_validation() {
        let temp = tempdir().unwrap();
        let session_id = B256::repeat_byte(0x66);
        let root = session_root();
        let chain_id = 4217;

        let _guard = TempoHomeGuard::set(temp.path()).await;
        upsert_session_entry(active_session_entry(session_id, root, chain_id)).unwrap();

        let args = ScriptArgs::parse_from([
            "foundry-cli",
            "Contract.sol",
            "--multi",
            "--tempo.session",
            &format!("{session_id:?}"),
        ]);
        let evm_opts = EvmOpts { networks: NetworkConfigs::with_tempo(), ..Default::default() };

        let state = args
            .preprocess::<TempoEvmNetwork>(
                Config::default(),
                evm_opts,
                ExecutorBuilder::<TempoEvmNetwork>::new(),
            )
            .await
            .unwrap();
        assert_eq!(state.script_config.evm_opts.sender, root);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn tempo_session_initial_broadcast_sets_sender_without_chain_validation() {
        let temp = tempdir().unwrap();
        let session_id = B256::repeat_byte(0x88);
        let root = session_root();
        let chain_id = 4217;

        let _guard = TempoHomeGuard::set(temp.path()).await;
        upsert_session_entry(active_session_entry(session_id, root, chain_id)).unwrap();

        let args = ScriptArgs::parse_from([
            "foundry-cli",
            "Contract.sol",
            "--broadcast",
            "--tempo.session",
            &format!("{session_id:?}"),
        ]);
        let evm_opts = EvmOpts { networks: NetworkConfigs::with_tempo(), ..Default::default() };

        let state = args
            .preprocess::<TempoEvmNetwork>(
                Config::default(),
                evm_opts,
                ExecutorBuilder::<TempoEvmNetwork>::new(),
            )
            .await
            .unwrap();
        assert_eq!(state.script_config.evm_opts.sender, root);
    }

    #[tokio::test]
    async fn tempo_options_preserve_explicit_script_network() {
        let temp = tempdir().unwrap();
        let _guard = TempoHomeGuard::set(temp.path()).await;
        for options in [
            vec!["--tempo.fee-token", "0x20c0000000000000000000000000000000000000"],
            vec![
                "--tempo.session",
                "0x4444444444444444444444444444444444444444444444444444444444444444",
            ],
        ] {
            let args =
                ScriptArgs::parse_from(["foundry-cli", "Contract.sol"].into_iter().chain(options));
            for (networks, name) in [
                (NetworkConfigs::with_ethereum(), "ethereum"),
                (NetworkConfigs::with_celo(), "celo"),
                #[cfg(feature = "base")]
                (NetworkConfigs::with_base(), "base"),
            ] {
                let evm_opts = EvmOpts { networks, ..Default::default() };
                let err = args.resolved_evm_opts(Config::default(), evm_opts).await.unwrap_err();
                assert_eq!(
                    err.to_string(),
                    format!("Tempo transaction options conflict with configured network `{name}`")
                );
            }
        }
    }

    #[tokio::test]
    async fn tempo_session_env_selects_tempo_network() {
        let temp = tempdir().unwrap();
        let _guard = TempoHomeGuard::set(temp.path()).await;
        let session_id = B256::repeat_byte(0x44);
        // SAFETY: serialized by TempoHomeGuard.
        unsafe { std::env::set_var(TEMPO_SESSION_ID_ENV, format!("{session_id:?}")) };

        let args = ScriptArgs::parse_from(["foundry-cli", "Contract.sol"]);
        let (config, evm_opts) = args.load_config_and_evm_opts().unwrap();
        let (_, evm_opts) = args.resolved_evm_opts(config, evm_opts).await.unwrap();

        assert!(evm_opts.networks.is_tempo());
    }

    #[tokio::test]
    async fn tempo_session_rejects_explicit_script_wallet_signer() {
        let temp = tempdir().unwrap();
        let session_id = B256::repeat_byte(0x33);
        let root = session_root();
        let chain_id = foundry_common::DEV_CHAIN_ID;

        let _guard = TempoHomeGuard::set(temp.path()).await;
        upsert_session_entry(active_session_entry(session_id, root, chain_id)).unwrap();

        let args = ScriptArgs::parse_from([
            "foundry-cli",
            "Contract.sol",
            "--tempo.session",
            &format!("{session_id:?}"),
            "--private-key",
            SESSION_PRIVATE_KEY,
        ]);
        let evm_opts = EvmOpts {
            networks: NetworkConfigs::with_tempo(),
            env: foundry_evm::opts::Env { chain_id: Some(chain_id), ..Default::default() },
            ..Default::default()
        };

        let Err(err) = args
            .preprocess::<TempoEvmNetwork>(
                Config::default(),
                evm_opts,
                ExecutorBuilder::<TempoEvmNetwork>::new(),
            )
            .await
        else {
            panic!("expected --tempo.session with --private-key to fail")
        };
        assert!(err.to_string().contains("explicit wallet signer"), "{err}");
    }

    #[test]
    fn can_parse_unlocked() {
        let args = ScriptArgs::parse_from([
            "foundry-cli",
            "Contract.sol",
            "--sender",
            "0x4e59b44847b379578588920ca78fbf26c0b4956c",
            "--unlocked",
        ]);
        assert!(args.unlocked);

        let key = U256::ZERO;
        let args = ScriptArgs::try_parse_from([
            "foundry-cli",
            "Contract.sol",
            "--sender",
            "0x4e59b44847b379578588920ca78fbf26c0b4956c",
            "--unlocked",
            "--private-key",
            &key.to_string(),
        ]);
        assert!(args.is_err());
    }

    #[test]
    fn can_merge_script_config() {
        let args = ScriptArgs::parse_from([
            "foundry-cli",
            "Contract.sol",
            "--etherscan-api-key",
            "goerli",
        ]);
        let config = args.load_config().unwrap();
        assert_eq!(config.etherscan_api_key, Some("goerli".to_string()));
    }

    #[test]
    fn can_disable_code_size_limit() {
        let args =
            ScriptArgs::parse_from(["foundry-cli", "Contract.sol", "--disable-code-size-limit"]);
        assert!(args.disable_code_size_limit);

        let result = ScriptResult::<Ethereum>::default();
        let contracts = ContractsByArtifact::default();
        let create = Address::ZERO;
        assert!(
            args.check_contract_sizes(ContractSizeLimits::default(), &result, &contracts, create)
                .is_ok()
        );
    }

    #[test]
    fn can_parse_verifier_url() {
        let args = ScriptArgs::parse_from([
            "foundry-cli",
            "script",
            "script/Test.s.sol:TestScript",
            "--fork-url",
            "http://localhost:8545",
            "--verifier-url",
            "http://localhost:3000/api/verify",
            "--etherscan-api-key",
            "blacksmith",
            "--broadcast",
            "--verify",
            "-vvvvv",
        ]);
        assert_eq!(
            args.verifier.verifier_url,
            Some("http://localhost:3000/api/verify".to_string())
        );
    }

    #[test]
    fn can_extract_code_size_limit() {
        let args = ScriptArgs::parse_from([
            "foundry-cli",
            "script",
            "script/Test.s.sol:TestScript",
            "--fork-url",
            "http://localhost:8545",
            "--broadcast",
            "--code-size-limit",
            "50000",
        ]);
        assert_eq!(args.evm.env.code_size_limit, Some(50000));
    }

    /// `--code-size-limit` on the CLI should be used by `check_contract_sizes`, not silently
    /// ignored in favour of the foundry.toml value (which defaults to None → EIP-170's 24576).
    #[test]
    fn cli_code_size_limit_is_honoured_by_check() {
        let args = ScriptArgs::parse_from([
            "foundry-cli",
            "script",
            "script/Test.s.sol:TestScript",
            "--code-size-limit",
            "2147483647",
        ]);
        // The CLI flag must land in evm_opts so that the size_limits computation in run() picks
        // it up via `.evm_opts.env.code_size_limit.or(config.code_size_limit)`.
        assert_eq!(args.evm.env.code_size_limit, Some(2147483647));
    }

    #[test]
    #[cfg(feature = "monad")]
    fn contract_size_limits_use_resolved_monad_network() {
        let args =
            ScriptArgs::parse_from(["foundry-cli", "script", "script/Test.s.sol:TestScript"]);
        let evm_opts = EvmOpts { networks: NetworkConfigs::with_monad(), ..Default::default() };

        let limits =
            args.contract_size_limits::<MonadEvmNetwork>(&Config::default(), &evm_opts, None);

        assert!(limits.runtime > ContractSizeLimits::default().runtime);
        assert!(limits.initcode > ContractSizeLimits::default().initcode);
    }

    #[test]
    #[cfg(feature = "monad")]
    fn contract_size_limits_prefer_cli_then_config_over_network() {
        let args = ScriptArgs::parse_from([
            "foundry-cli",
            "script",
            "script/Test.s.sol:TestScript",
            "--code-size-limit",
            "64",
        ]);
        let mut config = Config { code_size_limit: Some(128), ..Default::default() };
        let evm_opts = EvmOpts { networks: NetworkConfigs::with_monad(), ..Default::default() };
        assert_eq!(
            args.contract_size_limits::<MonadEvmNetwork>(&config, &evm_opts, None),
            ContractSizeLimits::with_runtime_limit(64)
        );

        let args =
            ScriptArgs::parse_from(["foundry-cli", "script", "script/Test.s.sol:TestScript"]);
        config.code_size_limit = Some(128);
        assert_eq!(
            args.contract_size_limits::<MonadEvmNetwork>(&config, &evm_opts, None),
            ContractSizeLimits::with_runtime_limit(128)
        );
    }

    #[test]
    fn can_extract_script_etherscan_key() {
        let temp = tempdir().unwrap();
        let root = temp.path();

        let config = r#"
                [profile.default]
                etherscan_api_key = "amoy"

                [etherscan]
                amoy = { key = "https://etherscan-amoy.com/" }
            "#;

        let toml_file = root.join(Config::FILE_NAME);
        fs::write(toml_file, config).unwrap();
        let args = ScriptArgs::parse_from([
            "foundry-cli",
            "Contract.sol",
            "--etherscan-api-key",
            "amoy",
            "--root",
            root.as_os_str().to_str().unwrap(),
        ]);

        let config = args.load_config().unwrap();
        let amoy = config.get_etherscan_api_key(Some(NamedChain::PolygonAmoy.into()));
        assert_eq!(amoy, Some("https://etherscan-amoy.com/".to_string()));
    }

    #[test]
    fn can_extract_script_rpc_alias() {
        let temp = tempdir().unwrap();
        let root = temp.path();

        let config = r#"
                [profile.default]

                [rpc_endpoints]
                polygonAmoy = "https://polygon-amoy.g.alchemy.com/v2/${_CAN_EXTRACT_RPC_ALIAS}"
            "#;

        let toml_file = root.join(Config::FILE_NAME);
        fs::write(toml_file, config).unwrap();
        let args = ScriptArgs::parse_from([
            "foundry-cli",
            "DeployV1",
            "--rpc-url",
            "polygonAmoy",
            "--root",
            root.as_os_str().to_str().unwrap(),
        ]);

        let err = args.load_config_and_evm_opts().unwrap_err();

        assert!(err.downcast::<UnresolvedEnvVarError>().is_ok());

        unsafe {
            std::env::set_var("_CAN_EXTRACT_RPC_ALIAS", "123456");
        }
        let (config, evm_opts) = args.load_config_and_evm_opts().unwrap();
        assert_eq!(config.eth_rpc_url, Some("polygonAmoy".to_string()));
        assert_eq!(
            evm_opts.fork_url,
            Some("https://polygon-amoy.g.alchemy.com/v2/123456".to_string())
        );
    }

    #[test]
    fn can_extract_script_rpc_and_etherscan_alias() {
        let temp = tempdir().unwrap();
        let root = temp.path();

        let config = r#"
            [profile.default]

            [rpc_endpoints]
            amoy = "https://polygon-amoy.g.alchemy.com/v2/${_EXTRACT_RPC_ALIAS}"

            [etherscan]
            amoy = { key = "${_ETHERSCAN_API_KEY}", chain = 80002, url = "https://amoy.polygonscan.com/" }
        "#;

        let toml_file = root.join(Config::FILE_NAME);
        fs::write(toml_file, config).unwrap();
        let args = ScriptArgs::parse_from([
            "foundry-cli",
            "DeployV1",
            "--rpc-url",
            "amoy",
            "--etherscan-api-key",
            "amoy",
            "--root",
            root.as_os_str().to_str().unwrap(),
        ]);
        let err = args.load_config_and_evm_opts().unwrap_err();

        assert!(err.downcast::<UnresolvedEnvVarError>().is_ok());

        unsafe {
            std::env::set_var("_EXTRACT_RPC_ALIAS", "123456");
        }
        unsafe {
            std::env::set_var("_ETHERSCAN_API_KEY", "etherscan_api_key");
        }
        let (config, evm_opts) = args.load_config_and_evm_opts().unwrap();
        assert_eq!(config.eth_rpc_url, Some("amoy".to_string()));
        assert_eq!(
            evm_opts.fork_url,
            Some("https://polygon-amoy.g.alchemy.com/v2/123456".to_string())
        );
        let etherscan = config.get_etherscan_api_key(Some(80002u64.into()));
        assert_eq!(etherscan, Some("etherscan_api_key".to_string()));
        let etherscan = config.get_etherscan_api_key(None);
        assert_eq!(etherscan, Some("etherscan_api_key".to_string()));
    }

    #[test]
    fn can_extract_script_rpc_and_sole_etherscan_alias() {
        let temp = tempdir().unwrap();
        let root = temp.path();

        let config = r#"
                [profile.default]

               [rpc_endpoints]
                amoy = "https://polygon-amoy.g.alchemy.com/v2/${_SOLE_EXTRACT_RPC_ALIAS}"

                [etherscan]
                amoy = { key = "${_SOLE_ETHERSCAN_API_KEY}" }
            "#;

        let toml_file = root.join(Config::FILE_NAME);
        fs::write(toml_file, config).unwrap();
        let args = ScriptArgs::parse_from([
            "foundry-cli",
            "DeployV1",
            "--rpc-url",
            "amoy",
            "--root",
            root.as_os_str().to_str().unwrap(),
        ]);
        let err = args.load_config_and_evm_opts().unwrap_err();

        assert!(err.downcast::<UnresolvedEnvVarError>().is_ok());

        unsafe {
            std::env::set_var("_SOLE_EXTRACT_RPC_ALIAS", "123456");
        }
        unsafe {
            std::env::set_var("_SOLE_ETHERSCAN_API_KEY", "etherscan_api_key");
        }
        let (config, evm_opts) = args.load_config_and_evm_opts().unwrap();
        assert_eq!(
            evm_opts.fork_url,
            Some("https://polygon-amoy.g.alchemy.com/v2/123456".to_string())
        );
        let etherscan = config.get_etherscan_api_key(Some(80002u64.into()));
        assert_eq!(etherscan, Some("etherscan_api_key".to_string()));
        let etherscan = config.get_etherscan_api_key(None);
        assert_eq!(etherscan, Some("etherscan_api_key".to_string()));
    }

    // <https://github.com/foundry-rs/foundry/issues/5923>
    #[test]
    fn test_5923() {
        let args =
            ScriptArgs::parse_from(["foundry-cli", "DeployV1", "--priority-gas-price", "100"]);
        assert!(args.priority_gas_price.is_some());
    }

    #[test]
    fn test_eip1559_fee_estimate() {
        // Defaults to unset (config provides `market`).
        let args = ScriptArgs::parse_from(["foundry-cli", "DeployV1"]);
        assert!(args.eip1559_fee_estimate.is_none());

        let args = ScriptArgs::parse_from(["foundry-cli", "DeployV1", "--estimate", "aggressive"]);
        assert_eq!(args.eip1559_fee_estimate, Some(Eip1559FeeEstimatePreset::Aggressive));
    }

    // <https://github.com/foundry-rs/foundry/issues/5910>
    #[test]
    fn test_5910() {
        let args = ScriptArgs::parse_from([
            "foundry-cli",
            "--broadcast",
            "--with-gas-price",
            "0",
            "SolveTutorial",
        ]);
        assert!(args.with_gas_price.unwrap().is_zero());
    }

    #[test]
    fn test_priority_gas_price_cannot_exceed_gas_price() {
        let args = ScriptArgs::parse_from([
            "foundry-cli",
            "--broadcast",
            "--with-gas-price",
            "100",
            "--priority-gas-price",
            "200",
            "Script",
        ]);
        // priority (200) > max_fee (100) — broadcast should reject this at runtime
        assert!(args.priority_gas_price.unwrap() > args.with_gas_price.unwrap());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn explicit_sender_takes_precedence_over_sole_private_key() {
        let temp = tempdir().unwrap();
        let _guard = TempoHomeGuard::set(temp.path()).await;

        let private_key = "0xac0974bec39a17e36ba4a6b4d238ff944bacb478cbed5efcae784d7bf4f2ff80";
        let key_address = address!("0xf39Fd6e51aad88F6F4ce6aB8827279cffFb92266");
        let sender = address!("0x70997970C51812dc3A010C7d01b50e0d17dc79C8");

        let args = ScriptArgs::parse_from([
            "foundry-cli",
            "Contract.sol",
            "--private-key",
            private_key,
            "--sender",
            &sender.to_string(),
        ]);
        let state = args
            .preprocess::<EthEvmNetwork>(
                Config::default(),
                EvmOpts { sender, ..Default::default() },
                ExecutorBuilder::<EthEvmNetwork>::new(),
            )
            .await
            .unwrap();
        assert_eq!(state.script_config.evm_opts.sender, sender);

        let args =
            ScriptArgs::parse_from(["foundry-cli", "Contract.sol", "--private-key", private_key]);
        let state = args
            .preprocess::<EthEvmNetwork>(
                Config::default(),
                EvmOpts::default(),
                ExecutorBuilder::<EthEvmNetwork>::new(),
            )
            .await
            .unwrap();
        assert_eq!(state.script_config.evm_opts.sender, key_address);
    }

    #[test]
    fn joined_codes_a_revert_before_an_rpc_failure() {
        let rpc = || eyre::Report::from(json_failure(JsonMessage::error("rpc.error", "receipt")));
        let err = joined(vec![rpc(), eyre::eyre!("Transaction Failure: 0x01")]);
        assert_eq!(err.to_string(), "receipt\nTransaction Failure: 0x01");
        assert!(err.downcast_ref::<JsonError>().is_none());

        let err = joined(vec![rpc(), rpc()]);
        assert_eq!(err.downcast_ref::<JsonError>().unwrap().errors[0].code, "rpc.error");
    }
}
