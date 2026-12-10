//! The `forge verify-bytecode` command.
use crate::{
    etherscan::EtherscanVerificationProvider,
    utils::{
        BytecodeType, JsonResult, check_and_encode_args, check_explorer_args,
        load_fork_config_and_evm_opts, maybe_predeploy_contract, validate_encoded_constructor_args,
    },
    verify::VerifierArgs,
};
use alloy_consensus::Transaction as ConsensusTransaction;
use alloy_network::{AnyNetwork, AnyRpcBlock, AnyRpcTransaction, TransactionBuilder};
use alloy_primitives::{Address, B256, Bytes, TxKind, U256, hex};
use alloy_provider::{
    Provider,
    ext::TraceApi,
    network::{BlockResponse, ReceiptResponse, TransactionResponse, primitives::BlockTransactions},
};
use alloy_rpc_types::{
    BlockId, BlockNumberOrTag,
    trace::parity::{Action, CreateAction, CreateOutput, TraceOutput},
};
use clap::{Parser, ValueHint};
use evm2::evm::AccountInfo;
use eyre::{Context, OptionExt, Result};
use foundry_block_explorers::contract::Metadata;
use foundry_cli::{
    opts::EtherscanOpts,
    utils::{self, LoadConfig, read_constructor_args_file},
};
use foundry_common::{
    FoundryTransactionBuilder, SYSTEM_TRANSACTION_TYPE, is_known_system_sender,
    provider::RetryProvider, shell,
};
use foundry_compilers::info::ContractInfo;
use foundry_config::{Chain, Config, figment, impl_figment_convert};
use foundry_evm::{
    constants::DEFAULT_CREATE2_DEPLOYER,
    core::evm::{
        BlockContext, ChainFor, EthEvmNetwork, EvmEnvFor, EvmFactoryFor, FoundryEvmExt,
        FoundryEvmFactory, FoundryEvmNetwork, FoundryTxConversion, TempoEvmNetwork,
        TransactionRequestFor, TypesFor, eth_envelope_from_any_rpc,
    },
    executors::{Executor, ExecutorBuilder, TracingExecutor},
    opts::{EvmOpts, ForkEndpointIdentity},
    utils::apply_chain_specific_tx_replay_env_changes_for_chain,
};
use foundry_evm_networks::NetworkVariant;
use std::path::PathBuf;

#[cfg(feature = "base")]
use foundry_evm::core::evm::BaseEvmNetwork;

#[cfg(feature = "monad")]
use foundry_evm::core::evm::MonadEvmNetwork;

#[cfg(feature = "optimism")]
use foundry_evm::core::evm::OpEvmNetwork;

impl_figment_convert!(VerifyBytecodeArgs);

/// CLI arguments for `forge verify-bytecode`.
#[derive(Clone, Debug, Parser)]
pub struct VerifyBytecodeArgs {
    /// The address of the contract to verify.
    pub address: Address,

    /// The contract identifier in the form `<path>:<contractname>`.
    pub contract: ContractInfo,

    /// The block at which the bytecode should be verified.
    #[arg(long, value_name = "BLOCK")]
    pub block: Option<BlockId>,

    /// The constructor args to generate the creation code.
    #[arg(
        long,
        num_args(1..),
        conflicts_with_all = &["constructor_args_path", "encoded_constructor_args"],
        value_name = "ARGS",
    )]
    pub constructor_args: Option<Vec<String>>,

    /// The ABI-encoded constructor arguments.
    #[arg(
        long,
        conflicts_with_all = &["constructor_args_path", "constructor_args"],
        value_name = "HEX",
    )]
    pub encoded_constructor_args: Option<String>,

    /// The path to a file containing the constructor arguments.
    #[arg(
        long,
        value_hint = ValueHint::FilePath,
        value_name = "PATH",
        conflicts_with_all = &["constructor_args", "encoded_constructor_args"]
    )]
    pub constructor_args_path: Option<PathBuf>,

    /// The rpc url to use for verification.
    #[arg(short = 'r', long, value_name = "RPC_URL", env = "ETH_RPC_URL")]
    pub rpc_url: Option<String>,

    /// Specify the network for correct encoding.
    #[arg(long, short, num_args = 1, value_name = "NETWORK")]
    pub network: Option<NetworkVariant>,

    /// Etherscan options.
    #[command(flatten)]
    pub etherscan: EtherscanOpts,

    /// Verifier options.
    #[command(flatten)]
    pub verifier: VerifierArgs,

    /// Set pre-linked libraries.
    #[arg(long, help_heading = "Linker options")]
    pub libraries: Vec<String>,

    /// The project's root path.
    ///
    /// By default root of the Git repository, if in one,
    /// or the current working directory.
    #[arg(long, value_hint = ValueHint::DirPath, value_name = "PATH")]
    pub root: Option<PathBuf>,

    /// Ignore verification for creation or runtime bytecode.
    #[arg(long, value_name = "BYTECODE_TYPE")]
    pub ignore: Option<BytecodeType>,
}

impl figment::Provider for VerifyBytecodeArgs {
    fn metadata(&self) -> figment::Metadata {
        figment::Metadata::named("Verify Bytecode Provider")
    }

    fn data(
        &self,
    ) -> Result<figment::value::Map<figment::Profile, figment::value::Dict>, figment::Error> {
        let mut dict = self.etherscan.dict();

        if let Some(api_key) = &self.verifier.verifier_api_key {
            dict.insert("etherscan_api_key".into(), api_key.as_str().into());
        }

        if let Some(block) = &self.block {
            dict.insert("block".into(), figment::value::Value::serialize(block)?);
        }
        if let Some(rpc_url) = &self.rpc_url {
            dict.insert("eth_rpc_url".into(), rpc_url.clone().into());
        }

        Ok(figment::value::Map::from([(Config::selected_profile(), dict)]))
    }
}

impl VerifyBytecodeArgs {
    async fn resolve_evm_opts(config: &Config) -> Result<EvmOpts> {
        let (_, mut evm_opts) = load_fork_config_and_evm_opts(config)?;
        evm_opts.networks = config.networks;
        if evm_opts.fork_url.is_none() {
            evm_opts.fork_url = Some(config.get_rpc_url_or_localhost_http()?.into_owned());
        }
        evm_opts.infer_network_from_fork().await?;
        Ok(evm_opts)
    }

    async fn ensure_endpoint_identity_unchanged(
        config: &Config,
        expected: Option<&ForkEndpointIdentity>,
    ) -> Result<()> {
        let Some(expected) = expected else { return Ok(()) };
        let current = Self::resolve_evm_opts(config).await?.fork_endpoint.ok_or_else(|| {
            eyre::eyre!("RPC endpoint identity disappeared while verify-bytecode was running")
        })?;
        Self::validate_endpoint_identity(expected, &current)
    }

    fn validate_endpoint_identity(
        expected: &ForkEndpointIdentity,
        current: &ForkEndpointIdentity,
    ) -> Result<()> {
        if current != expected {
            eyre::bail!(
                "RPC endpoint identity changed while verify-bytecode was running; retry against \
                 a stable endpoint"
            );
        }
        Ok(())
    }

    fn apply_endpoint_expectation(
        evm_opts: &mut EvmOpts,
        endpoint_identity: Option<&ForkEndpointIdentity>,
        network_was_inferred: bool,
    ) {
        if let Some(identity) = endpoint_identity {
            evm_opts.expect_fork_endpoint(identity.clone(), network_was_inferred);
        }
    }

    fn explorer_chain(
        configured: Option<Chain>,
        endpoint_identity: Option<&ForkEndpointIdentity>,
    ) -> Option<Chain> {
        configured.or_else(|| endpoint_identity.map(|identity| identity.source_chain_id.into()))
    }

    /// Run the `verify-bytecode` command to verify the bytecode onchain against the locally built
    /// bytecode.
    pub async fn run(mut self) -> Result<()> {
        let mut config = self.load_config_with_dependencies()?;
        config.libraries.append(&mut self.libraries);

        if let Some(network) = self.network {
            config.networks = network.into();
        }
        let evm_opts = Self::resolve_evm_opts(&config).await?;
        let network_was_inferred = evm_opts.fork_network_is_inferred;
        let endpoint_identity = evm_opts.fork_endpoint;
        config.networks = evm_opts.networks;

        match config.networks.execution_network() {
            NetworkVariant::Ethereum => {
                self.run_with_network::<EthEvmNetwork>(
                    config,
                    endpoint_identity,
                    network_was_inferred,
                    ExecutorBuilder::<EthEvmNetwork>::new(),
                )
                .await
            }
            #[cfg(feature = "base")]
            NetworkVariant::Base => {
                self.run_with_network::<BaseEvmNetwork>(
                    config,
                    endpoint_identity,
                    network_was_inferred,
                    ExecutorBuilder::<BaseEvmNetwork>::new(),
                )
                .await
            }
            #[cfg(feature = "optimism")]
            NetworkVariant::Optimism => {
                self.run_with_network::<OpEvmNetwork>(
                    config,
                    endpoint_identity,
                    network_was_inferred,
                    ExecutorBuilder::<OpEvmNetwork>::new(),
                )
                .await
            }
            NetworkVariant::Tempo => {
                self.run_with_network::<TempoEvmNetwork>(
                    config,
                    endpoint_identity,
                    network_was_inferred,
                    ExecutorBuilder::<TempoEvmNetwork>::new(),
                )
                .await
            }
            #[cfg(feature = "monad")]
            NetworkVariant::Monad => {
                let Some(mut verification) = self
                    .prepare_runtime_verification::<MonadEvmNetwork>(
                        config,
                        endpoint_identity,
                        network_was_inferred,
                        ExecutorBuilder::<MonadEvmNetwork>::new(),
                    )
                    .await?
                else {
                    return Ok(());
                };
                let source_chain_id = verification.source_chain_id();
                let context = replay_monad_block_transactions(
                    &verification.config,
                    verification.block.as_ref(),
                    verification.simulation_block,
                    verification.transaction.tx_hash(),
                    &mut verification.executor,
                    &verification.evm_env,
                    source_chain_id,
                )
                .await?;
                verification.finish(context).await
            }
        }
    }

    /// Runs verification for networks whose replay does not require block ancestry.
    async fn run_with_network<FEN: FoundryEvmNetwork>(
        self,
        config: Config,
        endpoint_identity: Option<ForkEndpointIdentity>,
        network_was_inferred: bool,
        executor_builder: ExecutorBuilder<FEN>,
    ) -> Result<()> {
        let Some(mut verification) = self
            .prepare_runtime_verification::<FEN>(
                config,
                endpoint_identity,
                network_was_inferred,
                executor_builder,
            )
            .await?
        else {
            return Ok(());
        };
        let source_chain_id = verification.source_chain_id();
        let context = replay_block_transactions(
            verification.block.as_ref(),
            verification.transaction.tx_hash(),
            &mut verification.executor,
            &verification.evm_env,
            source_chain_id,
            None,
        )?;
        verification.finish(context).await
    }

    async fn prepare_runtime_verification<FEN>(
        mut self,
        config: Config,
        endpoint_identity: Option<ForkEndpointIdentity>,
        network_was_inferred: bool,
        executor_builder: ExecutorBuilder<FEN>,
    ) -> Result<Option<RuntimeVerification<FEN>>>
    where
        FEN: FoundryEvmNetwork,
    {
        // Setup
        // `AnyNetwork` rather than `FEN::Network`: chains such as Arbitrum and Celo put
        // transaction types the strict Ethereum envelope cannot decode into every block, which
        // would fail the full block fetches below for the whole chain. Execution still uses `FEN`.
        let provider = utils::get_provider(&config)?;

        // If chain is not set, we try to get it from the RPC.
        // If RPC is not set, the default chain is used.
        let chain = match (
            Self::explorer_chain(config.chain, endpoint_identity.as_ref()),
            config.get_rpc_url(),
        ) {
            (Some(chain), _) => chain,
            (None, Some(_)) => utils::get_chain::<AnyNetwork, _>(None, &provider).await?,
            (None, None) => Default::default(),
        };

        // Set Etherscan options.
        self.etherscan.chain = Some(chain);
        self.etherscan.key = config.get_etherscan_config_with_chain(Some(chain))?.map(|c| c.key);

        // Whether a block explorer is configured for this chain. Client setup errors are only
        // treated as "no explorer available" when no usable verifier, verifier URL, or resolved
        // API key is configured.
        let has_explorer_config = self.verifier.verifier.is_some()
            || self.verifier.verifier_url.is_some()
            || self.verifier.verifier_api_key.is_some()
            || self.etherscan.key.is_some();

        // Etherscan client. May be unavailable (e.g. unknown chain, missing configuration), in
        // which case verification proceeds with local data only.
        let etherscan = match EtherscanVerificationProvider.client(
            &self.etherscan,
            &self.verifier,
            &config,
        ) {
            Ok(client) => Some(client),
            Err(err) => {
                if has_explorer_config {
                    return Err(err);
                }
                if !shell::is_json() {
                    sh_warn!(
                        "Failed to create a block explorer client: {err}. Continuing with the local project configuration."
                    )?;
                }
                None
            }
        };

        // Get the bytecode at the address, bailing if it doesn't exist.
        let code = provider.get_code_at(self.address).await?;
        Self::ensure_endpoint_identity_unchanged(&config, endpoint_identity.as_ref()).await?;
        if code.is_empty() {
            eyre::bail!("No bytecode found at address {}", self.address);
        }

        if !shell::is_json() {
            sh_status!(
                "Verifying bytecode for contract {} at address {}",
                self.contract.name,
                self.address
            )?;
        }

        let mut json_results: Vec<JsonResult> = vec![];

        // Get creation tx hash. An unavailable explorer (missing API key, unsupported chain,
        // unverified contract, etc.) must not prevent verification against a local build: fall
        // back to verifying the runtime bytecode only.
        // See <https://github.com/foundry-rs/foundry/issues/13479>.
        let (creation_data, maybe_predeploy) = match &etherscan {
            Some(etherscan) => {
                let creation_data = etherscan.contract_creation_data(self.address).await;

                // Check if contract is a predeploy
                match maybe_predeploy_contract(creation_data) {
                    Ok(res) => res,
                    Err(err) => {
                        if has_explorer_config {
                            return Err(err);
                        }
                        if !shell::is_json() {
                            sh_warn!(
                                "Failed to fetch creation data from the block explorer: {err}"
                            )?;
                        }
                        (None, false)
                    }
                }
            }
            None => (None, false),
        };

        trace!(maybe_predeploy = ?maybe_predeploy);

        // Get the constructor args using `source_code` endpoint.
        let source_code = match &etherscan {
            Some(etherscan) => match etherscan.contract_source_code(self.address).await {
                Ok(source_code) => {
                    if let Some(metadata) = source_code.items.first() {
                        // Check if the contract name matches.
                        if metadata.contract_name != self.contract.name {
                            eyre::bail!("Contract name mismatch");
                        }
                        Some(source_code)
                    } else {
                        if !shell::is_json() {
                            sh_warn!(
                                "Block explorer returned no source metadata. Continuing with the local project configuration; compiler settings mismatches will not be reported."
                            )?;
                        }
                        None
                    }
                }
                Err(err) => {
                    if has_explorer_config {
                        return Err(err.into());
                    }
                    if !shell::is_json() {
                        sh_warn!(
                            "Failed to fetch contract source code from the block explorer: {err}. Continuing with the local project configuration; compiler settings mismatches will not be reported."
                        )?;
                    }
                    None
                }
            },
            None => None,
        };

        // Obtain Etherscan compilation metadata.
        let etherscan_metadata = source_code.as_ref().and_then(|source| source.items.first());

        // Obtain local artifact
        let artifact = crate::utils::build_project(&self, &config)?;

        // Get local bytecode (creation code)
        let local_bytecode = artifact
            .bytecode
            .as_ref()
            .and_then(|b| b.to_owned().into_bytes())
            .ok_or_eyre("Unlinked bytecode is not supported for verification")?;

        // Get and encode user provided constructor args
        let provided_constructor_args = if let Some(encoded) = &self.encoded_constructor_args {
            Some(validate_encoded_constructor_args(&artifact, hex::decode(encoded)?)?)
        } else {
            if let Some(path) = self.constructor_args_path.clone() {
                // Read from file.
                Some(read_constructor_args_file(path)?)
            } else {
                self.constructor_args.clone()
            }
            .map(|args| check_and_encode_args(&artifact, args))
            .transpose()?
        };

        let args_from_user = provided_constructor_args.is_some();
        let mut constructor_args = if let Some(provided) = provided_constructor_args {
            provided.into()
        } else if let Some(source_code) = &source_code {
            // If no constructor args were provided, try to retrieve them from the explorer.
            check_explorer_args(source_code)?
        } else {
            Bytes::new()
        };

        // This fails only when the contract expects constructor args but NONE were provided OR
        // retrieved from explorer (in case of predeploys).
        crate::utils::check_args_len(&artifact, &constructor_args)?;

        // Without creation data (predeploys, or the explorer being unavailable), the creation
        // code cannot be verified. Verify the runtime bytecode instead by deploying the local
        // creation code and comparing the resulting runtime code with the onchain one.
        if creation_data.is_none() {
            if !shell::is_json() {
                if maybe_predeploy {
                    sh_warn!(
                        "Attempting to verify predeployed contract at {:?}. Ignoring creation code verification.",
                        self.address
                    )?;
                } else {
                    sh_warn!("Creation data is unavailable. Ignoring creation code verification.")?;
                }
            }

            // Without creation data there is nothing else to verify when the runtime bytecode is
            // ignored.
            if self.ignore.is_some_and(|b| b.is_runtime()) {
                if shell::is_json() {
                    sh_println!("{}", serde_json::to_string(&json_results)?)?;
                }
                return Ok(None);
            }

            let deploy_block = if maybe_predeploy {
                // Deploy at genesis
                0_u64
            } else {
                match self.block {
                    Some(BlockId::Number(BlockNumberOrTag::Number(block))) => block,
                    Some(_) => {
                        eyre::bail!("Invalid block number");
                    }
                    None => provider.get_block_number().await?,
                }
            };

            // Append constructor args to the local_bytecode.
            trace!(%constructor_args);
            let mut local_bytecode_vec = local_bytecode.to_vec();
            local_bytecode_vec.extend_from_slice(&constructor_args);

            let deploy_block_info = provider.get_block(deploy_block.into()).full().await?;
            let (mut fork_config, mut evm_opts) = load_fork_config_and_evm_opts(&config)?;
            Self::apply_endpoint_expectation(
                &mut evm_opts,
                endpoint_identity.as_ref(),
                network_was_inferred,
            );
            let (evm_env, mut executor) = crate::utils::get_tracing_executor::<FEN>(
                &mut fork_config,
                deploy_block,
                deploy_block,
                deploy_block_info.as_ref(),
                evm_opts,
                executor_builder.clone(),
            )
            .await?;
            Self::ensure_endpoint_identity_unchanged(&config, endpoint_identity.as_ref()).await?;

            // Setup the genesis deployment.
            let deployer = Address::with_last_byte(0x1);
            let mut tx = TransactionRequestFor::<FEN>::default();
            tx.set_from(deployer);
            tx.set_kind(TxKind::Create);
            tx.set_input(Bytes::from(local_bytecode_vec));
            tx.set_nonce(0);
            tx.set_chain_id(evm_env.chain_id());
            tx.set_gas_limit(evm_env.block.gas_limit.saturating_to());
            tx.set_gas_price(evm_env.block.basefee.saturating_to());

            // Seed deployer account with funds
            let account_info =
                AccountInfo::default().with_balance(U256::from(100 * 10_u128.pow(18)));
            executor.backend_mut().insert_account_info(deployer, account_info);

            let fork_address = if maybe_predeploy || deploy_block == 0 {
                crate::utils::deploy_contract::<FEN>(&mut executor, &evm_env, tx, None)?
            } else {
                executor.deploy_with_env(evm_env, tx, None)?.address
            };

            // Compare runtime bytecode. The onchain code is read at `deploy_block` to stay
            // anchored to the same height as the local fork. Predeploys keep reading at the
            // latest block: their code is stable and genesis state often isn't served by RPCs.
            let (deployed_bytecode, onchain_runtime_code) = crate::utils::get_runtime_codes::<FEN>(
                &mut executor,
                &provider,
                self.address,
                fork_address,
                (!maybe_predeploy).then_some(deploy_block),
            )
            .await?;
            Self::ensure_endpoint_identity_unchanged(&config, endpoint_identity.as_ref()).await?;

            let match_type = crate::utils::match_bytecodes(
                deployed_bytecode.original_byte_slice(),
                &onchain_runtime_code,
                &constructor_args,
                true,
                config.bytecode_hash,
            );

            crate::utils::print_result(
                match_type,
                BytecodeType::Runtime,
                &mut json_results,
                etherscan_metadata,
                &config,
            );

            if shell::is_json() {
                sh_println!("{}", serde_json::to_string(&json_results)?)?;
            }

            return Ok(None);
        }

        // We can unwrap directly as maybe_predeploy is false
        let creation_data = creation_data.unwrap();
        // Get transaction and receipt.
        trace!(creation_tx_hash = ?creation_data.transaction_hash);
        let transaction = provider
            .get_transaction_by_hash(creation_data.transaction_hash)
            .await
            .or_else(|e| {
                eyre::bail!("Couldn't fetch transaction from RPC: {:?}", e);
            })?
            .ok_or_else(|| {
                eyre::eyre!("Transaction not found for hash {}", creation_data.transaction_hash)
            })?;
        let receipt = provider
            .get_transaction_receipt(creation_data.transaction_hash)
            .await
            .or_else(|e| {
                eyre::bail!("Couldn't fetch transaction receipt from RPC: {:?}", e);
            })?;
        let receipt = if let Some(receipt) = receipt {
            receipt
        } else {
            eyre::bail!(
                "Receipt not found for transaction hash {}",
                creation_data.transaction_hash
            );
        };

        let creation_block = transaction.block_number();

        // Extract creation code from creation tx input.
        let maybe_creation_code = if receipt.to().is_none()
            && receipt.contract_address() == Some(self.address)
        {
            transaction.input().clone()
        } else if receipt.to() == Some(DEFAULT_CREATE2_DEPLOYER) {
            Bytes::copy_from_slice(&transaction.input()[32..])
        } else {
            // Try to get creation bytecode from tx trace.
            let traces = provider
                .trace_transaction(creation_data.transaction_hash)
                .await
                .unwrap_or_default();

            let creation_bytecode =
                traces.iter().find_map(|trace| match (&trace.trace.result, &trace.trace.action) {
                    (
                        Some(TraceOutput::Create(CreateOutput { address, .. })),
                        Action::Create(CreateAction { init, .. }),
                    ) if *address == self.address => Some(init.clone()),
                    _ => None,
                });

            creation_bytecode.ok_or_else(|| {
                eyre::eyre!(
                    "Could not extract the creation code for contract at address {}",
                    self.address
                )
            })?
        };
        Self::ensure_endpoint_identity_unchanged(&config, endpoint_identity.as_ref()).await?;

        // In some cases, Etherscan will return incorrect constructor arguments. If this
        // happens, try extracting arguments ourselves. Never replace user-provided arguments.
        if !args_from_user && !maybe_creation_code.ends_with(&constructor_args) {
            trace!("mismatch of constructor args with etherscan");
            if maybe_creation_code.len() >= local_bytecode.len() {
                // If local bytecode is longer than on-chain one, this is probably not a match.
                constructor_args = maybe_creation_code.slice(local_bytecode.len()..);
                trace!(
                    target: "forge::verify",
                    "setting constructor args to latest {} bytes of bytecode",
                    constructor_args.len()
                );
            }
        }

        // Append constructor args to the local_bytecode.
        trace!(%constructor_args);
        let mut local_bytecode_vec = local_bytecode.to_vec();
        local_bytecode_vec.extend_from_slice(&constructor_args);

        // A suffix check alone is insufficient for dynamic ABI values: one valid encoding can
        // be a suffix of a different valid encoding. Always compare the complete creation code
        // when arguments came from the user, even if creation output is ignored.
        let creation_match_type = crate::utils::match_bytecodes(
            local_bytecode_vec.as_slice(),
            &maybe_creation_code,
            &constructor_args,
            false,
            config.bytecode_hash,
        );
        if args_from_user
            && creation_match_type.is_none()
            && self.ignore.is_none_or(|b| !b.is_creation())
        {
            let message =
                "Provided constructor args could not be validated against deployment creation code";
            if shell::is_json() {
                json_results.push(JsonResult {
                    bytecode_type: BytecodeType::Creation,
                    match_type: None,
                    message: Some(message.to_string()),
                });
                if self.ignore.is_none_or(|b| !b.is_runtime()) {
                    json_results.push(JsonResult {
                        bytecode_type: BytecodeType::Runtime,
                        match_type: None,
                        message: Some(message.to_string()),
                    });
                }
                sh_println!("{}", serde_json::to_string(&json_results)?)?;
            } else {
                sh_warn!("{message}")?;
                crate::utils::print_result(
                    None,
                    BytecodeType::Creation,
                    &mut json_results,
                    etherscan_metadata,
                    &config,
                );
                if self.ignore.is_none_or(|b| !b.is_runtime()) {
                    crate::utils::print_result(
                        None,
                        BytecodeType::Runtime,
                        &mut json_results,
                        etherscan_metadata,
                        &config,
                    );
                }
            }
            return Ok(None);
        }

        trace!(ignore = ?self.ignore);
        // Check if `--ignore` is set to `creation`.
        if self.ignore.is_none_or(|b| !b.is_creation()) {
            // Compare creation code with locally built bytecode and `maybe_creation_code`.
            crate::utils::print_result(
                creation_match_type,
                BytecodeType::Creation,
                &mut json_results,
                etherscan_metadata,
                &config,
            );

            // If the creation code does not match, the runtime also won't match. Hence return.
            if creation_match_type.is_none() {
                crate::utils::print_result(
                    None,
                    BytecodeType::Runtime,
                    &mut json_results,
                    etherscan_metadata,
                    &config,
                );
                if shell::is_json() {
                    sh_println!("{}", serde_json::to_string(&json_results)?)?;
                }
                return Ok(None);
            }
        }

        if self.ignore.is_none_or(|b| !b.is_runtime()) {
            // Runtime verification can only re-deploy local bytecode for direct `CREATE` and the
            // default `CREATE2` deployer, so skip custom factory deployments.
            if let TxKind::Call(to) = ConsensusTransaction::kind(&transaction)
                && to != DEFAULT_CREATE2_DEPLOYER
            {
                let message = format!(
                    "Runtime bytecode verification is not supported for this contract: its \
                     creation transaction calls custom factory {to}. forge can only verify \
                     runtime bytecode for direct CREATE transactions and calls to the default \
                     CREATE2 deployer; skipping runtime bytecode verification."
                );
                if shell::is_json() {
                    json_results.push(JsonResult {
                        bytecode_type: BytecodeType::Runtime,
                        match_type: None,
                        message: Some(message),
                    });
                    sh_println!("{}", serde_json::to_string(&json_results)?)?;
                } else {
                    sh_warn!("{message}")?;
                }
                return Ok(None);
            }

            // Get contract creation block.
            let simulation_block = match self.block {
                Some(BlockId::Number(BlockNumberOrTag::Number(block))) => block,
                Some(_) => {
                    eyre::bail!("Invalid block number");
                }
                None => creation_block.ok_or_else(|| {
                    eyre::eyre!(
                        "Failed to get block number of the contract creation tx, specify using the \
                         --block flag"
                    )
                })?,
            };

            // Fork the chain immediately before `simulation_block`, then execute with the target
            // block's environment and effective runtime hardfork.
            let block = provider.get_block(simulation_block.into()).full().await?;
            let (mut fork_config, mut evm_opts) = load_fork_config_and_evm_opts(&config)?;
            Self::apply_endpoint_expectation(
                &mut evm_opts,
                endpoint_identity.as_ref(),
                network_was_inferred,
            );
            let (mut evm_env, executor) = crate::utils::get_tracing_executor::<FEN>(
                &mut fork_config,
                simulation_block - 1, // env.fork_block_number
                simulation_block,
                block.as_ref(),
                evm_opts,
                executor_builder,
            )
            .await?;
            Self::ensure_endpoint_identity_unchanged(&config, endpoint_identity.as_ref()).await?;

            apply_chain_specific_tx_replay_env_changes_for_chain(&mut evm_env, chain.id());
            return Ok(Some(RuntimeVerification {
                address: self.address,
                config,
                endpoint_identity,
                provider,
                executor,
                evm_env,
                block,
                simulation_block,
                transaction,
                local_bytecode_vec,
                constructor_args,
                json_results,
                etherscan_metadata: source_code.and_then(|source| source.items.into_iter().next()),
            }));
        }
        if shell::is_json() {
            sh_println!("{}", serde_json::to_string(&json_results)?)?;
        }
        Ok(None)
    }
}

/// Prepared runtime verification, before replaying the creation block's prefix.
struct RuntimeVerification<FEN: FoundryEvmNetwork> {
    address: Address,
    config: Config,
    endpoint_identity: Option<ForkEndpointIdentity>,
    provider: RetryProvider,
    executor: TracingExecutor<FEN>,
    evm_env: EvmEnvFor<FEN>,
    block: Option<AnyRpcBlock>,
    simulation_block: u64,
    transaction: AnyRpcTransaction,
    local_bytecode_vec: Vec<u8>,
    constructor_args: Bytes,
    json_results: Vec<JsonResult>,
    etherscan_metadata: Option<Metadata>,
}

impl<FEN: FoundryEvmNetwork> RuntimeVerification<FEN> {
    /// Chain the RPC endpoint serves, used to classify system senders during replay.
    ///
    /// The execution environment carries the configured chain, which can differ from the
    /// endpoint's chain when it is overridden.
    fn source_chain_id(&self) -> u64 {
        self.endpoint_identity
            .as_ref()
            .map_or_else(|| self.evm_env.chain_id(), |identity| identity.source_chain_id)
    }

    /// Deploys the local creation code in place of the creation transaction's, executing it with
    /// `ext` or extension state prepared for it, and compares the runtime code.
    async fn finish(self, ext: Option<ChainFor<FEN>>) -> Result<()> {
        let Self {
            address,
            config,
            endpoint_identity,
            provider,
            mut executor,
            evm_env,
            simulation_block,
            transaction,
            local_bytecode_vec,
            constructor_args,
            mut json_results,
            etherscan_metadata,
            ..
        } = self;
        // Keep the network-native transaction and replace only its sender and input.
        let mut tx: TransactionRequestFor<FEN> =
            TypesFor::<FEN>::envelope_from_any_rpc(&transaction)?.into();
        // The request conversion drops CREATE's kind. Restore it only for transactions with an
        // Ethereum envelope, including Celo CIP-64 transactions, preserving native batches.
        if let Ok(envelope) = eth_envelope_from_any_rpc(&transaction, "Ethereum") {
            tx.set_kind(ConsensusTransaction::kind(&envelope));
        }
        tx.set_from(TransactionResponse::from(&transaction));

        // Replace the `input` with local creation code in the creation tx, which is the first call
        // of a Tempo AA transaction.
        let (kind, input) = crate::utils::creation_call::<FEN>(&tx);
        if let TxKind::Call(to) = kind {
            if to == DEFAULT_CREATE2_DEPLOYER {
                let mut input = input[..32].to_vec(); // Salt
                input.extend_from_slice(&local_bytecode_vec);
                tx.set_first_call_input(Bytes::from(input));

                // Deploy default CREATE2 deployer
                executor.deploy_create2_deployer()?;
            }
        } else {
            tx.set_first_call_input(Bytes::from(local_bytecode_vec));
        }

        let fork_address = crate::utils::deploy_contract::<FEN>(&mut executor, &evm_env, tx, ext)?;

        // State committed using deploy_with_env, now get the runtime bytecode from the db.
        let (fork_runtime_code, onchain_runtime_code) = crate::utils::get_runtime_codes::<FEN>(
            &mut executor,
            &provider,
            address,
            fork_address,
            Some(simulation_block),
        )
        .await?;
        VerifyBytecodeArgs::ensure_endpoint_identity_unchanged(&config, endpoint_identity.as_ref())
            .await?;

        // Compare the onchain runtime bytecode with the runtime code from the fork.
        let match_type = crate::utils::match_bytecodes(
            fork_runtime_code.original_byte_slice(),
            &onchain_runtime_code,
            &constructor_args,
            true,
            config.bytecode_hash,
        );

        crate::utils::print_result(
            match_type,
            BytecodeType::Runtime,
            &mut json_results,
            etherscan_metadata.as_ref(),
            &config,
        );
        if shell::is_json() {
            sh_println!("{}", serde_json::to_string(&json_results)?)?;
        }
        Ok(())
    }
}

/// Replays the transactions preceding `target_hash` in `block` and returns the extension state
/// prepared for the target, positioned in `context` when the network's execution depends on the
/// block position.
///
/// System transactions are skipped, except canonical protocol transactions of the network, such as
/// Monad's staking syscalls, which replay.
fn replay_block_transactions<FEN: FoundryEvmNetwork>(
    block: Option<&AnyRpcBlock>,
    target_hash: B256,
    executor: &mut Executor<FEN>,
    evm_env: &EvmEnvFor<FEN>,
    source_chain_id: u64,
    context: Option<&BlockContext<FEN>>,
) -> Result<Option<ChainFor<FEN>>> {
    let Some(block) = block else { return Ok(None) };
    let BlockTransactions::Full(txs) = block.transactions() else {
        return Err(eyre::eyre!("Could not get block txs"));
    };
    let target_index = txs
        .iter()
        .position(|tx| tx.tx_hash() == target_hash)
        .ok_or_else(|| eyre::eyre!("transaction {target_hash:?} is missing from its block"))?;
    let ext_at = |index| {
        context.map(|context| {
            let mut ext = EvmFactoryFor::<FEN>::default().evm_ext(evm_env);
            context.prepare(&mut ext, index);
            ext
        })
    };

    for (index, tx) in txs[..target_index].iter().enumerate() {
        trace!("replay tx::: {}", tx.tx_hash());
        if tx.transaction_type() == Some(SYSTEM_TRANSACTION_TYPE) {
            continue;
        }
        let replayed = if is_known_system_sender(tx.from(), Some(source_chain_id)) {
            // Only canonical protocol transactions replay; other system envelopes have no native
            // representation.
            match TypesFor::<FEN>::tx_from_any_rpc(tx) {
                Ok(replayed) if ChainFor::<FEN>::is_protocol_transaction(&replayed) => replayed,
                _ => continue,
            }
        } else {
            TypesFor::<FEN>::tx_from_any_rpc(tx)?
        };
        let ext = ext_at(index).map(|mut ext| {
            // The canonical block is trusted history, so its protocol transactions replay.
            ext.set_protocol_replay(ChainFor::<FEN>::is_protocol_transaction(&replayed));
            ext
        });

        // Transact creations too: batched transactions can mix a creation with calls, so their
        // result need not be a deployment. Reverted transactions are committed and replay
        // continues.
        executor.transact_tx(*evm_env, &replayed, ext).wrap_err_with(|| {
            format!(
                "Failed to execute transaction: {:?} in block {}",
                tx.tx_hash(),
                evm_env.block.number
            )
        })?;
    }

    Ok(ext_at(target_index))
}

/// Replays Monad transactions preceding `target_hash` with their ancestry context.
#[cfg(feature = "monad")]
async fn replay_monad_block_transactions(
    config: &Config,
    block: Option<&AnyRpcBlock>,
    block_number: u64,
    target_hash: B256,
    executor: &mut Executor<MonadEvmNetwork>,
    evm_env: &EvmEnvFor<MonadEvmNetwork>,
    source_chain_id: u64,
) -> Result<Option<ChainFor<MonadEvmNetwork>>> {
    let block = block.ok_or_else(|| {
        eyre::eyre!("block {block_number} is required to reconstruct transaction context")
    })?;
    let context = monad_block_context(config, block).await?;
    replay_block_transactions(
        Some(block),
        target_hash,
        executor,
        evm_env,
        source_chain_id,
        Some(&context),
    )
}

/// Fetches the block context Monad needs to reconstruct replay ordering.
#[cfg(feature = "monad")]
async fn monad_block_context(
    config: &Config,
    block: &AnyRpcBlock,
) -> Result<BlockContext<MonadEvmNetwork>> {
    let provider = utils::get_provider(config)?;
    BlockContext::<MonadEvmNetwork>::fetch(&provider, block).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy_network::{AnyHeader, AnyRpcHeader};
    use foundry_evm::core::backend::Backend;
    use foundry_evm_networks::NetworkConfigs;
    use foundry_test_utils::rpc::{
        spawn_rpc_proxy_canned_method, spawn_rpc_proxy_method_not_found_before,
    };
    use std::sync::atomic::Ordering;

    fn replay_block(transactions: Vec<AnyRpcTransaction>) -> AnyRpcBlock {
        AnyRpcBlock::new(
            alloy_rpc_types::Block::new(
                AnyRpcHeader::from_sealed(AnyHeader::default().seal(B256::ZERO)),
                BlockTransactions::Full(transactions),
            )
            .into(),
        )
    }

    fn replay_transaction(
        caller: Address,
        nonce: u64,
        hash: B256,
        transaction_type: u8,
    ) -> AnyRpcTransaction {
        serde_json::from_value(serde_json::json!({
            "type": format!("0x{transaction_type:x}"),
            "hash": hash, "nonce": format!("0x{nonce:x}"),
            "from": caller, "to": Address::with_last_byte(0x43),
            "value": "0x7", "gas": "0x5208", "gasPrice": "0x0", "input": "0x",
            "v": "0x1b", "r": "0x1", "s": "0x1"
        }))
        .unwrap()
    }

    #[test]
    fn replay_prefix_excludes_target_and_skips_system_envelopes() {
        let caller = Address::with_last_byte(0x42);
        let recipient = Address::with_last_byte(0x43);
        let target = B256::with_last_byte(2);
        let mut env = EvmOpts::default().local_evm_env::<EthEvmNetwork>();
        env.block.gas_limit = U256::from(30_000_000);
        let mut executor = ExecutorBuilder::<EthEvmNetwork>::new().build(
            env,
            Default::default(),
            Backend::spawn(None, env).unwrap(),
            Default::default(),
        );
        executor.backend_mut().insert_account_info(
            caller,
            AccountInfo { balance: U256::from(100), ..Default::default() },
        );
        let block = replay_block(vec![
            // Unsupported envelopes from known system senders must be skipped before conversion.
            replay_transaction(foundry_common::MONAD_SYSTEM_ADDRESS, 0, B256::ZERO, u8::MAX),
            // System transaction types must also be skipped for otherwise ordinary senders.
            replay_transaction(caller, 0, B256::with_last_byte(4), SYSTEM_TRANSACTION_TYPE),
            replay_transaction(caller, 0, B256::with_last_byte(1), 0),
            replay_transaction(caller, 1, target, 0),
            replay_transaction(caller, 2, B256::with_last_byte(3), 0),
        ]);

        replay_block_transactions(Some(&block), target, &mut executor, &env, env.chain_id(), None)
            .unwrap();

        assert_eq!(executor.get_balance(recipient).unwrap(), U256::from(7));
        assert_eq!(executor.get_nonce(caller).unwrap(), 1);
    }

    #[test]
    fn replay_classifies_system_senders_by_source_chain() {
        // A HyperEVM spot token credit sender, with an envelope the replay cannot convert.
        let sender = alloy_primitives::address!("0x20000000000000000000000000000000000000c8");
        let caller = Address::with_last_byte(0x42);
        let target = B256::with_last_byte(2);
        // The execution environment keeps the configured chain, not the endpoint's.
        let mut env = EvmOpts::default().local_evm_env::<EthEvmNetwork>();
        env.block.gas_limit = U256::from(30_000_000);
        assert!(!foundry_common::is_hyperliquid_chain(env.chain_id()));
        let block = replay_block(vec![
            replay_transaction(sender, 0, B256::with_last_byte(1), u8::MAX),
            replay_transaction(caller, 0, target, 0),
        ]);
        let executor = || {
            ExecutorBuilder::<EthEvmNetwork>::new().build(
                env,
                Default::default(),
                Backend::spawn(None, env).unwrap(),
                Default::default(),
            )
        };

        // Served by HyperEVM: the credit is a system transaction and is skipped.
        replay_block_transactions(Some(&block), target, &mut executor(), &env, 999, None).unwrap();
        // Classified by the configured chain instead, the same sender is an ordinary account.
        assert!(
            replay_block_transactions(
                Some(&block),
                target,
                &mut executor(),
                &env,
                env.chain_id(),
                None
            )
            .is_err()
        );
    }

    #[test]
    fn replay_missing_target_does_not_execute_prefix() {
        let caller = Address::with_last_byte(0x42);
        let mut env = EvmOpts::default().local_evm_env::<EthEvmNetwork>();
        env.block.gas_limit = U256::from(30_000_000);
        let mut executor = ExecutorBuilder::<EthEvmNetwork>::new().build(
            env,
            Default::default(),
            Backend::spawn(None, env).unwrap(),
            Default::default(),
        );
        executor.backend_mut().insert_account_info(
            caller,
            AccountInfo { balance: U256::from(100), ..Default::default() },
        );
        let block = replay_block(vec![replay_transaction(caller, 0, B256::ZERO, 0)]);

        let error = replay_block_transactions(
            Some(&block),
            B256::with_last_byte(1),
            &mut executor,
            &env,
            env.chain_id(),
            None,
        )
        .unwrap_err();

        assert!(error.to_string().contains("missing from its block"), "{error:?}");
        assert_eq!(executor.get_nonce(caller).unwrap(), 0);
        assert_eq!(executor.get_balance(caller).unwrap(), U256::from(100));
    }

    #[test]
    #[cfg(feature = "monad")]
    fn monad_replay_prefix_replays_canonical_protocol_envelopes() {
        let system = foundry_common::MONAD_SYSTEM_ADDRESS;
        let staking = alloy_primitives::address!("0x0000000000000000000000000000000000001000");
        let target = B256::with_last_byte(3);
        let env = EvmOpts::default().local_evm_env::<MonadEvmNetwork>();
        let mut executor = ExecutorBuilder::<MonadEvmNetwork>::new().build(
            env,
            Default::default(),
            Backend::spawn(None, env).unwrap(),
            Default::default(),
        );
        // Historical staking state is funded; EIP-161 prunes a touched empty account's storage.
        executor.set_balance(staking, U256::ONE).unwrap();
        let system_transaction = |nonce: u64, hash: B256, gas: u64| -> AnyRpcTransaction {
            serde_json::from_value(serde_json::json!({
                "type": "0x0",
                "hash": hash, "nonce": format!("0x{nonce:x}"),
                "from": system, "to": staking,
                "value": "0x0", "gas": format!("0x{gas:x}"), "gasPrice": "0x0",
                "input": hex::encode_prefixed(&alloy_primitives::keccak256("syscallSnapshot()")[..4]),
                "v": "0x1b", "r": "0x1", "s": "0x1"
            }))
            .unwrap()
        };
        let block = replay_block(vec![
            // A gas-paying envelope from the system sender is not a protocol system call.
            system_transaction(0, B256::with_last_byte(1), 100_000),
            system_transaction(0, B256::with_last_byte(2), 0),
            system_transaction(1, target, 0),
        ]);
        let context = BlockContext::new(Vec::new(), Vec::new(), Vec::new());

        replay_block_transactions(
            Some(&block),
            target,
            &mut executor,
            &env,
            env.chain_id(),
            Some(&context),
        )
        .unwrap();

        // Only the canonical snapshot ran: it advanced the protocol nonce and entered the epoch
        // boundary.
        assert_eq!(executor.get_nonce(system).unwrap(), 1);
        assert_eq!(executor.get_balance(staking).unwrap(), U256::ONE);
        assert_eq!(executor.backend().storage(staking, U256::from(2)).unwrap(), U256::ONE << 248);
    }

    #[test]
    fn can_parse_tempo_network() {
        let args = VerifyBytecodeArgs::parse_from([
            "foundry-cli",
            "0x0000000000000000000000000000000000000000",
            "src/Counter.sol:Counter",
            "--network",
            "tempo",
        ]);

        assert_eq!(args.network, Some(NetworkVariant::Tempo));
    }

    #[test]
    #[cfg(feature = "monad")]
    fn can_parse_monad_network() {
        let args = VerifyBytecodeArgs::parse_from([
            "foundry-cli",
            "0x0000000000000000000000000000000000000000",
            "src/Counter.sol:Counter",
            "--network",
            "monad",
        ]);

        assert_eq!(args.network, Some(NetworkVariant::Monad));
    }

    #[tokio::test]
    async fn fork_resolution_preserves_configured_profiles_and_revalidates() {
        for networks in [
            NetworkConfigs::default(),
            NetworkConfigs::with_ethereum(),
            NetworkConfigs::with_celo(),
            NetworkConfigs::with_tempo(),
            #[cfg(feature = "base")]
            NetworkConfigs::with_base(),
            #[cfg(feature = "monad")]
            NetworkConfigs::with_monad(),
            #[cfg(feature = "optimism")]
            NetworkConfigs::with_optimism(),
        ] {
            let (endpoint, chain_requests) = spawn_rpc_proxy_canned_method(
                String::new(),
                "eth_chainId",
                serde_json::json!("0x7a69"),
            )
            .await;
            let endpoint =
                spawn_rpc_proxy_method_not_found_before(endpoint, "anvil_nodeInfo", usize::MAX)
                    .await;
            let config = Config { eth_rpc_url: Some(endpoint), networks, ..Default::default() };
            let opts = VerifyBytecodeArgs::resolve_evm_opts(&config).await.unwrap();
            assert_eq!(opts.networks.execution_network(), networks.execution_network());
            assert_eq!(opts.networks.is_celo(), networks.is_celo());
            assert_eq!(opts.fork_network_is_inferred, !networks.has_network_selection());
            assert_eq!(opts.fork_endpoint.as_ref().unwrap().source_chain_id, 31337);
            assert_eq!(chain_requests.load(Ordering::Relaxed), 1);

            let config = Config { networks: opts.networks, ..config };

            VerifyBytecodeArgs::ensure_endpoint_identity_unchanged(
                &config,
                opts.fork_endpoint.as_ref(),
            )
            .await
            .unwrap();
            assert_eq!(chain_requests.load(Ordering::Relaxed), 2);
        }
    }

    #[test]
    fn verify_bytecode_requires_stable_endpoint_identity() {
        let expected = ForkEndpointIdentity {
            endpoint: "http://localhost:8545".to_string(),
            execution_chain_id: 1,
            source_chain_id: 1,
            network: NetworkVariant::Ethereum,
            network_profile: Default::default(),
            reported_hardfork: Some("FutureA".to_string()),
            hardfork: None,
            instance_id: Some(B256::with_last_byte(1)),
            source_fork_block_number: None,
            source_fork_block_hash: None,
        };

        assert!(VerifyBytecodeArgs::validate_endpoint_identity(&expected, &expected).is_ok());

        let mut reset = expected.clone();
        reset.instance_id = Some(B256::with_last_byte(2));
        assert!(VerifyBytecodeArgs::validate_endpoint_identity(&expected, &reset).is_err());

        let mut changed_hardfork = expected.clone();
        changed_hardfork.reported_hardfork = Some("FutureB".to_string());
        assert!(
            VerifyBytecodeArgs::validate_endpoint_identity(&expected, &changed_hardfork).is_err()
        );

        let mut evm_opts = EvmOpts::default();
        VerifyBytecodeArgs::apply_endpoint_expectation(&mut evm_opts, Some(&expected), true);
        assert_eq!(evm_opts.expected_fork_endpoint, Some(expected));
        assert!(evm_opts.fork_network_is_inferred);
    }

    #[test]
    #[cfg(feature = "monad")]
    fn nested_endpoint_separates_execution_family_from_explorer_chain() {
        let identity = ForkEndpointIdentity {
            endpoint: "http://localhost:8545".to_string(),
            execution_chain_id: 1,
            source_chain_id: 143,
            network: NetworkVariant::Monad,
            network_profile: NetworkVariant::Monad.into(),
            reported_hardfork: None,
            hardfork: None,
            instance_id: None,
            source_fork_block_number: Some(123),
            source_fork_block_hash: None,
        };

        assert_eq!(VerifyBytecodeArgs::explorer_chain(None, Some(&identity)).unwrap().id(), 143);
        assert_eq!(
            VerifyBytecodeArgs::explorer_chain(Some(Chain::from_id(1)), Some(&identity))
                .unwrap()
                .id(),
            1
        );
    }
}
