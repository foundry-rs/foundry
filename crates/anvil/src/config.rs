use crate::{
    FeeManager, PrecompileFactory,
    eth::{
        backend::{
            db::{BlockchainDb, BlockchainDbMeta, Db, SerializableState, SharedBackend},
            env::{
                BlobExcessGasAndPrice, BlockEnv, CfgEnv, EvmEnv, SpecId,
                apply_chain_and_block_specific_env_changes_for_chain, block_env_from_header,
            },
            fork::{
                ClientFork, ClientForkConfig, ForkEndpointIdentity, ensure_fork_network_supported,
            },
            genesis::GenesisConfig,
            mem::fork_db::ForkedDatabase,
            tempo::TempoFunding,
            tempo_consensus::TempoConsensus,
            time::{ClockSource, SystemClock},
        },
        fees::{INITIAL_BASE_FEE, INITIAL_GAS_PRICE},
        miner::INSTANT_COALESCE_WINDOW,
        pool::transactions::TransactionOrder,
    },
    mem::{self, in_memory_db::StateRootDb},
};
use alloy_chains::{Chain, NamedChain};
use alloy_consensus::BlockHeader;
use alloy_eips::{BlockId, eip1559::BaseFeeParams, eip7840::BlobParams};
use alloy_genesis::Genesis;
use alloy_network::{AnyNetwork, AnyRpcBlock, BlockResponse, TransactionResponse};
use alloy_primitives::{
    Address, B256, BlockNumber, TxHash, U64, U256, hex, keccak256, map::HashMap, utils::Unit,
};
use alloy_provider::Provider;
use alloy_rpc_types::anvil::{Metadata, NodeInfo};
use alloy_signer::Signer;
use alloy_signer_local::{
    MnemonicBuilder, PrivateKeySigner,
    coins_bip39::{English, Mnemonic},
};
use alloy_transport::TransportError;
use anvil_core::types::NodeBlobParams;
use anvil_server::ServerConfig;
use eyre::{Context, Result};
use foundry_common::{
    ALCHEMY_FREE_TIER_CUPS, NON_ARCHIVE_NODE_WARNING, REQUEST_TIMEOUT,
    provider::{ProviderBuilder, RetryProvider, is_rpc_method_not_found, redact_url},
};
use foundry_config::Config;
use foundry_evm_core::{
    backend::account_fetch_policy_for_source, utils::get_blob_params_by_hardfork,
};
use foundry_evm_hardforks::{EthereumHardfork, FoundryHardfork};
use foundry_evm_networks::{NetworkConfigs, NetworkVariant, arbitrum};
use foundry_evm_traces::{CallTraceDecoderBuilder, identifier::SignaturesIdentifier};
use foundry_fork_db::ForkBlock;
use parking_lot::RwLock;
use rand_08::{Rng, thread_rng};
use serde_json::{Value, json};
use std::{
    fmt::Write as FmtWrite,
    net::{IpAddr, Ipv4Addr},
    num::NonZeroU64,
    path::PathBuf,
    sync::Arc,
    time::Duration,
};
use tempo_contracts::precompiles::DECIMALS as TIP20_DECIMALS;
use tempo_hardfork::{
    TempoHardfork,
    constants::gas::{TEMPO_T0_BASE_FEE, TEMPO_T1_BASE_FEE},
};
use tempo_precompiles::TIP_FEE_MANAGER_ADDRESS;
use tokio::sync::RwLock as TokioRwLock;
use yansi::Paint;

pub use foundry_common::version::SHORT_VERSION as VERSION_MESSAGE;

/// Default port the rpc will open
pub const NODE_PORT: u16 = 8545;
/// Default chain id of the node
pub const CHAIN_ID: u64 = 31337;
/// The default gas limit for all transactions
pub const DEFAULT_GAS_LIMIT: u64 = 30_000_000;

/// The block gas limit of Tempo's mainnet, Moderato and localnet genesis.
pub const TEMPO_GAS_LIMIT: u64 = 500_000_000;
/// The default number of slots in an epoch used for safe/finalized block tags.
pub const DEFAULT_SLOTS_IN_AN_EPOCH: u64 = 32;
/// Default mnemonic for dev accounts
pub const DEFAULT_MNEMONIC: &str = "test test test test test test test test test test test junk";
/// Default number of block heights in a Tempo consensus epoch.
pub const DEFAULT_TEMPO_EPOCH_LENGTH: NonZeroU64 = NonZeroU64::new(21_600).unwrap();

/// Resolves source-chain upgrades without changing another execution family's historical lookup.
pub(crate) fn source_hardfork(
    _execution_network: NetworkVariant,
    chain_id: u64,
    timestamp: u64,
) -> Option<FoundryHardfork> {
    #[cfg(feature = "base")]
    if _execution_network.is_base() {
        return _execution_network.historical_hardfork(chain_id, timestamp);
    }
    #[cfg(feature = "optimism")]
    if _execution_network.is_optimism()
        && let Some(hardfork) = _execution_network.historical_hardfork(chain_id, timestamp)
    {
        return Some(hardfork);
    }
    #[cfg(feature = "base")]
    if matches!(NamedChain::try_from(chain_id), Ok(NamedChain::Base | NamedChain::BaseSepolia)) {
        #[cfg(feature = "optimism")]
        return foundry_evm_hardforks::OpHardfork::from_chain_and_timestamp(
            Chain::from_id(chain_id),
            timestamp,
        )
        .map(FoundryHardfork::Optimism);
        #[cfg(not(feature = "optimism"))]
        return None;
    }
    FoundryHardfork::from_chain_and_timestamp(chain_id, timestamp)
}

#[derive(Clone, Copy, Debug)]
struct ForkOverrides {
    gas_limit: Option<u64>,
    gas_price: Option<u128>,
    base_fee: Option<u64>,
}

struct StableForkSnapshot {
    endpoint_identity: ForkEndpointIdentity,
    state_is_mutable: bool,
    tempo_epoch_length: Option<NonZeroU64>,
    block_number: u64,
    transaction_replay: Option<ForkTransactionReplay>,
    block: Option<AnyRpcBlock>,
    gas_price: u128,
}

/// Keep optional identity probes from delaying startup on RPCs that stall on unknown methods.
const FORK_IDENTITY_PROBE_TIMEOUT: Duration = Duration::from_millis(500);

/// Best-effort Anvil detection that becomes strict after positive identification.
///
/// Before the first successful `anvil_nodeInfo` response, any probe failure means that the
/// optional capability is unavailable. Mandatory standard RPC reads still expose endpoint-wide
/// failures. Once a response or cached endpoint identity identifies Anvil, every later probe
/// RPC failure is returned so it cannot hide an endpoint reset or execution-profile change.
/// Probe timeouts always mean that the optional capability is unavailable.
#[derive(Clone, Copy, Debug, Default)]
struct AnvilNodeInfoProbe {
    identified: bool,
    skip: bool,
    /// A failed probe could not distinguish an unsupported method from a mutable Anvil source.
    inconclusive: bool,
}

impl AnvilNodeInfoProbe {
    const fn new(identified: bool, skip: bool) -> Self {
        Self { identified, skip, inconclusive: false }
    }

    async fn request(
        &mut self,
        provider: &RetryProvider,
    ) -> Result<Option<(NodeInfo, Option<BlobParams>)>> {
        if self.skip {
            return Ok(None);
        }
        let Ok(response) = tokio::time::timeout(
            FORK_IDENTITY_PROBE_TIMEOUT,
            provider.raw_request::<_, Value>("anvil_nodeInfo".into(), ()),
        )
        .await
        else {
            self.inconclusive = true;
            return Ok(None);
        };
        let response = response.and_then(|value| {
            decode_node_info(value).map_err(|err| TransportError::deser_err(err, "anvil_nodeInfo"))
        });
        match response {
            Ok(node_info) => {
                self.identified = true;
                Ok(Some(node_info))
            }
            Err(error) if !self.identified => {
                self.inconclusive |= !is_rpc_method_not_found(&error);
                Ok(None)
            }
            Err(error) => {
                Err(error).wrap_err("failed to determine network family from fork endpoint")
            }
        }
    }
}

/// Decodes an `anvil_nodeInfo` response and the blob params that newer Anvil versions add to it.
///
/// `WithOtherFields<NodeInfo>` cannot decode it: serde's flatten buffer rejects the `u128` retry
/// backoff that fork endpoints report.
fn decode_node_info(mut value: Value) -> serde_json::Result<(NodeInfo, Option<BlobParams>)> {
    let blob_params = value
        .as_object_mut()
        .and_then(|fields| fields.remove("blobParams"))
        .map(serde_json::from_value::<NodeBlobParams>)
        .transpose()?
        .map(BlobParams::from);
    Ok((serde_json::from_value(value)?, blob_params))
}

/// One-shot source data for a transaction-hash fork replay.
#[derive(Clone, Debug)]
pub(crate) struct ForkTransactionReplay {
    pub(crate) source_block: AnyRpcBlock,
    pub(crate) target_index: usize,
}

/// The default IPC endpoint
pub const DEFAULT_IPC_ENDPOINT: &str =
    if cfg!(unix) { "/tmp/anvil.ipc" } else { r"\\.\pipe\anvil.ipc" };

const BANNER: &str = r"
                             _   _
                            (_) | |
      __ _   _ __   __   __  _  | |
     / _` | | '_ \  \ \ / / | | | |
    | (_| | | | | |  \ V /  | | | |
     \__,_| |_| |_|   \_/   |_| |_|
";

/// Configurations of the EVM node
#[derive(Clone, Debug)]
pub struct NodeConfig {
    /// Chain ID of the EVM chain
    pub chain_id: Option<u64>,
    /// Default gas limit for all txs
    pub gas_limit: Option<u64>,
    /// Reject transactions from senders with deployed code under EIP-3607.
    pub enable_eip3607: bool,
    /// If set to `true`, disables the block gas limit
    pub disable_block_gas_limit: bool,
    /// If set to `true`, enables the tx gas limit as imposed by Osaka (EIP-7825). From Amsterdam,
    /// the cap always applies to regular gas only (EIP-8037).
    pub enable_tx_gas_limit: bool,
    /// Default gas price for all txs
    pub gas_price: Option<u128>,
    /// Default base fee
    pub base_fee: Option<u64>,
    /// If set to `true`, disables the enforcement of a minimum suggested priority fee
    pub disable_min_priority_fee: bool,
    /// Default blob excess gas and price
    pub blob_excess_gas_and_price: Option<BlobExcessGasAndPrice>,
    /// The hardfork to force, or `None` to infer it from chain activation data.
    pub hardfork: Option<FoundryHardfork>,
    /// Signer accounts that will be initialised with `genesis_balance` in the genesis block
    pub genesis_accounts: Vec<PrivateKeySigner>,
    /// Native token balance of every genesis account in the genesis block
    pub genesis_balance: U256,
    /// Wall clock for genesis and subsequent block timestamps.
    pub clock: Arc<dyn ClockSource>,
    /// Genesis block timestamp
    pub genesis_timestamp: Option<u64>,
    /// Genesis block number
    pub genesis_block_number: Option<u64>,
    /// Signer accounts that can sign messages/transactions from the EVM node
    pub signer_accounts: Vec<PrivateKeySigner>,
    /// Configured block time for the EVM chain. Use `None` for instant/auto mining.
    pub block_time: Option<Duration>,
    /// Window for grouping ready transactions in auto mining; zero disables coalescing.
    pub transaction_coalescing_window: Duration,
    /// Disable auto and interval mining mode and use `MiningMode::None` instead.
    pub no_mining: bool,
    /// Enables auto and interval mining mode
    pub mixed_mining: bool,
    /// Allows blocks without an explicit timestamp to share their parent's timestamp.
    pub allow_equal_timestamps: bool,
    /// port to use for the server
    pub port: u16,
    /// maximum number of transactions in a block
    pub max_transactions: usize,
    /// Fork URLs for RPC calls. The first entry is the primary endpoint.
    /// When multiple URLs are provided, requests are distributed using
    /// round-robin load balancing with failover to the next endpoint.
    pub fork_urls: Vec<String>,
    /// pins the block number or transaction hash for the state fork
    pub fork_choice: Option<ForkChoice>,
    /// headers to use with fork RPC endpoints
    pub fork_headers: Vec<String>,
    /// Fork URLs configured at startup. Unlike `fork_urls`, these do not change when the fork is
    /// switched over RPC, so only their origins receive `fork_headers` and use MPP.
    pub trusted_fork_urls: Vec<String>,
    /// specifies chain id for cache to skip fetching from remote in offline-start mode
    pub fork_chain_id: Option<U256>,
    /// Skip `anvil_nodeInfo` / `anvil_metadata` probes against the fork URL.
    pub no_fork_node_info: bool,
    /// Disables opportunistic BAL post-state prefill of the remote fork cache.
    pub no_bal: bool,
    /// Prefetches the state of calls and transactions with an upstream `eth_createAccessList`.
    pub fork_prefetch: bool,
    /// Address fork state reads by block number instead of by block hash.
    pub fork_state_by_number: bool,
    /// Chain ID discovered from the active fork source.
    pub fork_source_chain_id: Option<u64>,
    /// Chain ID exposed by the active fork endpoint.
    pub fork_execution_chain_id: Option<u64>,
    /// Whether the active fork endpoint has positively identified itself as Anvil.
    pub(crate) fork_endpoint_is_anvil: bool,
    /// Network family most recently inferred from a fork endpoint.
    inferred_fork_network: Option<NetworkVariant>,
    /// Network configuration replaced by chain-ID inference, if any.
    chain_id_network_base: Option<NetworkConfigs>,
    /// User-provided gas settings captured before fork-derived values are materialized.
    fork_overrides: Option<ForkOverrides>,
    /// The generator used to generate the dev accounts
    pub account_generator: Option<AccountGenerator>,
    /// whether to enable tracing
    pub enable_tracing: bool,
    /// Explicitly disables the use of RPC caching.
    pub no_storage_caching: bool,
    /// How to configure the server
    pub server_config: ServerConfig,
    /// The host the server will listen on
    pub host: Vec<IpAddr>,
    /// How transactions are sorted in the mempool
    pub transaction_order: TransactionOrder,
    /// Filename to write anvil output as json
    pub config_out: Option<PathBuf>,
    /// The genesis to use to initialize the node
    pub genesis: Option<Genesis>,
    /// Timeout in for requests sent to remote JSON-RPC server in forking mode
    pub fork_request_timeout: Duration,
    /// Number of request retries for spurious networks
    pub fork_request_retries: u32,
    /// The initial retry backoff
    pub fork_retry_backoff: Duration,
    /// available CUPS
    pub compute_units_per_second: u64,
    /// The ipc path
    pub ipc_path: Option<Option<String>>,
    /// Enable printing of `console.log` invocations.
    pub print_logs: bool,
    /// Enable printing of traces.
    pub print_traces: bool,
    /// Enable auto impersonation of accounts on startup
    pub enable_auto_impersonate: bool,
    /// Configure the code size limit
    pub code_size_limit: Option<usize>,
    /// Configures how to remove historic state.
    ///
    /// If set to `Some(num)` keep latest num state in memory only.
    pub prune_history: PruneStateHistoryConfig,
    /// Max number of older states to keep, beyond the most recent ones.
    pub max_persisted_states: Option<usize>,
    /// The initial state to apply and consume during startup.
    pub init_state: Option<SerializableState>,
    /// max number of blocks with transactions in memory
    pub transaction_block_keeper: Option<usize>,
    /// Disable the default CREATE2 deployer
    pub disable_default_create2_deployer: bool,
    /// Disable pool balance checks
    pub disable_pool_balance_checks: bool,
    /// Slots in an epoch
    pub slots_in_an_epoch: u64,
    /// The memory limit per EVM execution in bytes.
    pub memory_limit: Option<u64>,
    /// Factory used by `anvil` to extend the EVM's precompiles.
    pub precompile_factory: Option<Arc<dyn PrecompileFactory>>,
    /// Networks to enable features for.
    pub networks: NetworkConfigs,
    /// Overrides the Base activation-registry administrator.
    #[cfg(feature = "base")]
    pub base_activation_admin: Option<Address>,
    /// The account used to sponsor Tempo fee-payer requests.
    ///
    /// Must be an unlocked signer account. Defaults to the last dev account on Tempo networks.
    pub tempo_fee_payer: Option<Address>,
    /// Explicit Tempo consensus epoch length; otherwise inferred from the fork source or
    /// defaulted.
    pub tempo_epoch_length: Option<NonZeroU64>,
    /// Optional development consensus seed; otherwise derived from the account mnemonic.
    pub tempo_consensus_seed: Option<B256>,
    /// Do not print log messages.
    pub silent: bool,
    /// The verbosity level (number of `-v` flags), which controls the scope of the node logs.
    ///
    /// See [`RPC_LOG_MIN_VERBOSITY`](crate::logging::RPC_LOG_MIN_VERBOSITY).
    pub verbosity: u8,
    /// The path where persisted states are cached (used with `max_persisted_states`).
    /// This does not affect the fork RPC cache location.
    pub cache_path: Option<PathBuf>,
    /// Accounts to fund with specific balances on startup (address -> balance in wei).
    pub funded_accounts: HashMap<Address, U256>,
}

impl NodeConfig {
    fn as_string(&self, fork: Option<&ClientFork>, tempo: Option<&TempoFunding>) -> String {
        let mut s: String = String::new();
        let _ = write!(s, "\n{}", BANNER.green());
        let _ = write!(s, "\n    {VERSION_MESSAGE}");
        let _ = write!(s, "\n    {}", "https://github.com/foundry-rs/foundry".green());

        let _ = write!(
            s,
            r#"

Available Accounts
==================
"#
        );
        if self.networks.is_tempo() {
            write_tempo_accounts(&mut s, &self.genesis_accounts, tempo);
        } else {
            let balance = alloy_primitives::utils::format_ether(self.genesis_balance);
            for (idx, wallet) in self.genesis_accounts.iter().enumerate() {
                write!(s, "\n({idx}) {} ({balance} ETH)", wallet.address()).unwrap();
            }
        }

        let _ = write!(
            s,
            r#"

Private Keys
==================
"#
        );

        for (idx, wallet) in self.genesis_accounts.iter().enumerate() {
            let hex = hex::encode(wallet.credential().to_bytes());
            let _ = write!(s, "\n({idx}) 0x{hex}");
        }

        if let Some(generator) = &self.account_generator {
            let _ = write!(
                s,
                r#"

Wallet
==================
Mnemonic:          {}
Derivation path:   {}
"#,
                generator.phrase,
                generator.get_derivation_path()
            );
        }

        if let Some(fee_payer) = self.tempo_fee_payer_address() {
            let _ = write!(
                s,
                r#"

Tempo Fee Payer
==================
{fee_payer}
"#
            );
        }

        if let Some(fork) = fork {
            let _ = write!(
                s,
                r#"

Fork
==================
Endpoint:       {}
Block number:   {}
Block hash:     {:?}
Chain ID:       {}
"#,
                fork.eth_rpc_url().as_deref().map(redact_url).unwrap_or_else(|| "none".to_string()),
                fork.block_number(),
                fork.block_hash(),
                fork.execution_chain_id()
            );
            if fork.chain_id() != fork.execution_chain_id() {
                let _ = writeln!(s, "Source chain ID: {}", fork.chain_id());
            }

            if self.fork_urls.len() > 1 {
                let _ = writeln!(s, "Endpoints:      {}", self.fork_urls.len());
                for (i, url) in self.fork_urls.iter().enumerate() {
                    let _ = writeln!(s, "  ({i}) {}", redact_url(url));
                }
            }

            if let Some(tx_hash) = fork.transaction_hash() {
                let _ = writeln!(s, "Transaction hash: {tx_hash}");
            }
        } else {
            let _ = write!(
                s,
                r#"

Chain ID
==================

{}
"#,
                self.get_chain_id().green()
            );
        }

        let mut section = |title: &str, value: String| {
            let _ = write!(s, "\n{title}\n==================\n\n{}\n", value.green());
        };
        if SpecId::from(self.get_hardfork()).enables(SpecId::LONDON) {
            section("Base Fee", self.get_base_fee().to_string());
        } else {
            section("Gas Price", self.get_gas_price().to_string());
        }
        let gas_limit = if self.disable_block_gas_limit {
            "Disabled".to_string()
        } else {
            self.gas_limit.map(|l| l.to_string()).unwrap_or_else(|| {
                if self.fork_choice.is_some() {
                    "Forked".to_string()
                } else {
                    self.gas_limit().to_string()
                }
            })
        };
        section("Gas Limit", gas_limit);
        section("Genesis Timestamp", self.get_genesis_timestamp().to_string());
        section("Genesis Number", self.get_genesis_number().to_string());

        s
    }

    fn as_json(&self, fork: Option<&ClientFork>) -> Value {
        let mut wallet_description = HashMap::new();
        let mut available_accounts = Vec::with_capacity(self.genesis_accounts.len());
        let mut private_keys = Vec::with_capacity(self.genesis_accounts.len());

        for wallet in &self.genesis_accounts {
            available_accounts.push(format!("{:?}", wallet.address()));
            private_keys.push(hex::encode_prefixed(wallet.credential().to_bytes()));
        }

        if let Some(generator) = &self.account_generator {
            let phrase = generator.phrase.clone();
            let derivation_path = generator.get_derivation_path().to_string();

            wallet_description.insert("derivation_path".to_string(), derivation_path);
            wallet_description.insert("mnemonic".to_string(), phrase);
        };

        // If we have a disabled flag we should max out the limit.
        let gas_limit = if self.disable_block_gas_limit { Some(u64::MAX) } else { self.gas_limit }
            .map(|limit| limit.to_string());

        if let Some(fork) = fork {
            json!({
              "available_accounts": available_accounts,
              "private_keys": private_keys,
              "endpoint": fork.eth_rpc_url().as_deref().map(redact_url).unwrap_or_default(),
              "block_number": fork.block_number(),
              "block_hash": fork.block_hash(),
              "chain_id": fork.execution_chain_id(),
              "source_chain_id": fork.chain_id(),
              "wallet": wallet_description,
              "base_fee": format!("{}", self.get_base_fee()),
              "gas_price": format!("{}", self.get_gas_price()),
              "gas_limit": gas_limit,
            })
        } else {
            json!({
              "available_accounts": available_accounts,
              "private_keys": private_keys,
              "wallet": wallet_description,
              "base_fee": format!("{}", self.get_base_fee()),
              "gas_price": format!("{}", self.get_gas_price()),
              "gas_limit": gas_limit,
              "genesis_timestamp": format!("{}", self.get_genesis_timestamp()),
            })
        }
    }
}

impl NodeConfig {
    /// Returns a new config intended to be used in tests, which does not print and binds to a
    /// random, free port by setting it to `0`
    #[doc(hidden)]
    pub fn test() -> Self {
        Self { enable_tracing: true, port: 0, silent: true, ..Default::default() }
    }

    /// Returns a test config with Tempo network enabled.
    #[doc(hidden)]
    pub fn test_tempo() -> Self {
        Self { networks: NetworkConfigs::with_tempo(), ..Self::test() }
    }

    /// Returns a test config with Monad network enabled.
    #[cfg(feature = "monad")]
    #[doc(hidden)]
    pub fn test_monad() -> Self {
        Self { networks: NetworkConfigs::with_monad(), ..Self::test() }
    }

    /// Returns a test config with Arc network enabled.
    #[cfg(feature = "arc")]
    #[doc(hidden)]
    pub fn test_arc() -> Self {
        Self { networks: NetworkConfigs::with_arc(), ..Self::test() }
    }

    /// Returns a test config with Base network enabled.
    #[cfg(feature = "base")]
    #[doc(hidden)]
    pub fn test_base() -> Self {
        Self::test()
            .with_networks(NetworkConfigs::with_base())
            .with_chain_id(Some(NamedChain::Base as u64))
    }

    /// Returns a new config which does not initialize any accounts on node startup.
    pub fn empty_state() -> Self {
        Self {
            genesis_accounts: vec![],
            signer_accounts: vec![],
            disable_default_create2_deployer: true,
            ..Default::default()
        }
    }
}

impl Default for NodeConfig {
    fn default() -> Self {
        // generate some random wallets
        let genesis_accounts = AccountGenerator::new(10)
            .phrase(DEFAULT_MNEMONIC)
            .generate()
            .expect("Invalid mnemonic.");
        Self {
            chain_id: None,
            gas_limit: None,
            enable_eip3607: false,
            disable_block_gas_limit: false,
            enable_tx_gas_limit: false,
            gas_price: None,
            hardfork: None,
            signer_accounts: genesis_accounts.clone(),
            clock: Arc::new(SystemClock),
            genesis_timestamp: None,
            genesis_block_number: None,
            genesis_accounts,
            // 100ETH default balance
            genesis_balance: Unit::ETHER.wei().saturating_mul(U256::from(100u64)),
            block_time: None,
            transaction_coalescing_window: INSTANT_COALESCE_WINDOW,
            no_mining: false,
            mixed_mining: false,
            allow_equal_timestamps: false,
            port: NODE_PORT,
            max_transactions: 1_000,
            fork_urls: vec![],
            fork_choice: None,
            account_generator: None,
            base_fee: None,
            disable_min_priority_fee: false,
            blob_excess_gas_and_price: None,
            enable_tracing: true,
            print_logs: true,
            print_traces: false,
            enable_auto_impersonate: false,
            no_storage_caching: false,
            server_config: Default::default(),
            host: vec![IpAddr::V4(Ipv4Addr::LOCALHOST)],
            transaction_order: Default::default(),
            config_out: None,
            genesis: None,
            fork_request_timeout: REQUEST_TIMEOUT,
            fork_headers: vec![],
            trusted_fork_urls: vec![],
            fork_request_retries: 5,
            fork_retry_backoff: Duration::from_millis(1_000),
            fork_chain_id: None,
            no_fork_node_info: false,
            no_bal: false,
            fork_prefetch: false,
            fork_state_by_number: false,
            fork_source_chain_id: None,
            fork_execution_chain_id: None,
            fork_endpoint_is_anvil: false,
            inferred_fork_network: None,
            chain_id_network_base: None,
            fork_overrides: None,
            // alchemy max cpus <https://docs.alchemy.com/reference/compute-units#what-are-cups-compute-units-per-second>
            compute_units_per_second: ALCHEMY_FREE_TIER_CUPS,
            ipc_path: None,
            code_size_limit: None,
            prune_history: Default::default(),
            max_persisted_states: None,
            init_state: None,
            transaction_block_keeper: None,
            disable_default_create2_deployer: false,
            disable_pool_balance_checks: false,
            slots_in_an_epoch: DEFAULT_SLOTS_IN_AN_EPOCH,
            memory_limit: None,
            precompile_factory: None,
            networks: Default::default(),
            #[cfg(feature = "base")]
            base_activation_admin: None,
            tempo_fee_payer: None,
            tempo_epoch_length: None,
            tempo_consensus_seed: None,
            silent: false,
            verbosity: 0,
            cache_path: None,
            funded_accounts: HashMap::default(),
        }
    }
}

impl NodeConfig {
    /// Applies Tempo's safe default beneficiary for forked nodes while preserving
    /// explicit coinbase selections.
    pub(crate) fn apply_tempo_fork_beneficiary_default(&self, evm_env: &mut EvmEnv) {
        if self.networks.is_tempo()
            && !self.fork_urls.is_empty()
            && evm_env.block_env.beneficiary.is_zero()
        {
            // Tempo mainnet maps the zero validator token to a DONOTUSE sentinel.
            // Forked transactions with the default zero beneficiary can therefore
            // fail fee collection before producing a receipt. Use the same neutral
            // fee-recipient sentinel as Tempo's simulation path so validator token
            // lookup falls back to the default PathUSD token unless the user has
            // explicitly supplied a non-zero coinbase.
            evm_env.block_env.beneficiary = TIP_FEE_MANAGER_ADDRESS;
        }
    }

    /// Sets the execution spec of `hardfork` and its transaction gas limit cap.
    ///
    /// The EIP-7825 cap is lifted unless `enable_tx_gas_limit` is set, except under EIP-8037, where
    /// the cap divides a transaction's gas into regular gas and the state gas reservoir instead of
    /// limiting it. Tempo always applies its own cap, 30M from T1A, which decides whether a
    /// deployment fits. Arbitrum chains keep the cap lifted, because Arbitrum caps L2 execution
    /// gas, which excludes the L1 gas that a transaction's gas limit includes.
    pub(crate) fn set_cfg_spec(&self, cfg: &mut CfgEnv, hardfork: FoundryHardfork) {
        let spec = SpecId::from(hardfork);
        cfg.spec = spec;
        let is_amsterdam = spec >= SpecId::AMSTERDAM;
        cfg.tx_gas_limit_cap = if self.networks.is_tempo() {
            TempoHardfork::from(hardfork).tx_gas_limit_cap()
        } else {
            let lifted =
                !self.enable_tx_gas_limit || arbitrum::is_arbitrum_chain(self.protocol_chain_id());
            (lifted && !is_amsterdam).then_some(u64::MAX)
        };
    }

    /// Returns the memory limit of the node
    #[must_use]
    pub const fn with_memory_limit(mut self, mems_value: Option<u64>) -> Self {
        self.memory_limit = mems_value;
        self
    }

    /// Returns the base fee to use.
    ///
    /// In Tempo mode, uses the hardfork-specific base fee (10 gwei pre-T1, 20 gwei T1+).
    pub fn get_base_fee(&self) -> u64 {
        let default = if self.networks.is_tempo() {
            tempo_default_base_fee(TempoHardfork::from(self.get_hardfork()))
        } else {
            INITIAL_BASE_FEE
        };
        self.base_fee
            .or_else(|| self.genesis.as_ref().and_then(|g| g.base_fee_per_gas.map(|g| g as u64)))
            .unwrap_or(default)
    }

    /// Returns the gas price to use.
    ///
    /// In Tempo mode, defaults to the hardfork-specific base fee.
    pub fn get_gas_price(&self) -> u128 {
        let default = if self.networks.is_tempo() {
            tempo_default_base_fee(TempoHardfork::from(self.get_hardfork())) as u128
        } else {
            INITIAL_GAS_PRICE
        };
        self.gas_price.unwrap_or(default)
    }

    pub fn get_blob_excess_gas_and_price(&self) -> BlobExcessGasAndPrice {
        self.blob_excess_gas_and_price.unwrap_or_else(|| {
            let excess_blob_gas =
                self.genesis.as_ref().and_then(|g| g.excess_blob_gas).unwrap_or(0);
            BlobExcessGasAndPrice::new(
                excess_blob_gas,
                self.get_blob_params().update_fraction as u64,
            )
        })
    }

    /// Returns the [`BlobParams`] that should be used.
    pub fn get_blob_params(&self) -> BlobParams {
        self.genesis_blob_params()
            .unwrap_or_else(|| get_blob_params_by_hardfork(self.get_hardfork()))
    }

    /// Returns the `genesis.json` `blobSchedule` entry for the hardfork its schedule activates.
    pub(crate) fn genesis_blob_params(&self) -> Option<BlobParams> {
        let hardfork = self.genesis_config_hardfork()?;
        let genesis = self.genesis.as_ref()?;
        if genesis.config.blob_schedule.is_empty() || hardfork < EthereumHardfork::Cancun {
            return None;
        }
        let params = genesis.config.blob_schedule_blob_params();
        Some(match hardfork {
            EthereumHardfork::Cancun => params.cancun,
            EthereumHardfork::Prague => params.prague,
            _ => params
                .active_scheduled_params_at_timestamp(genesis.timestamp)
                .copied()
                .unwrap_or(params.osaka),
        })
    }

    /// Returns the hardfork to use
    pub fn get_hardfork(&self) -> FoundryHardfork {
        if let Some(hardfork) = self.hardfork {
            return hardfork;
        }
        if let Some(hardfork) = self.genesis_config_hardfork() {
            return hardfork.into();
        }
        self.networks
            .execution_network()
            .hardfork_at(self.protocol_chain_id(), self.get_genesis_timestamp())
    }

    /// Returns the latest hardfork that the `genesis.json` fork schedule activates at genesis.
    ///
    /// Only applies to Ethereum chains without `--hardfork`, and only when the schedule activates
    /// London or later, so partial configs that stop earlier keep the default hardfork. Forks
    /// prefer the source chain's hardfork. Uses the genesis block number and timestamp, like the
    /// genesis header.
    fn genesis_config_hardfork(&self) -> Option<EthereumHardfork> {
        let genesis = self.genesis.as_ref()?;
        let config = &genesis.config;
        let block = genesis.number.unwrap_or_default();
        let timestamp = genesis.timestamp;
        if self.hardfork.is_some()
            || !self.networks.execution_network().is_ethereum()
            || !config.is_london_active_at_block(block)
        {
            return None;
        }
        let time_forks = [
            (config.amsterdam_time, EthereumHardfork::Amsterdam),
            (config.bpo5_time, EthereumHardfork::Bpo5),
            (config.bpo4_time, EthereumHardfork::Bpo4),
            (config.bpo3_time, EthereumHardfork::Bpo3),
            (config.bpo2_time, EthereumHardfork::Bpo2),
            (config.bpo1_time, EthereumHardfork::Bpo1),
            (config.osaka_time, EthereumHardfork::Osaka),
            (config.prague_time, EthereumHardfork::Prague),
            (config.cancun_time, EthereumHardfork::Cancun),
            (config.shanghai_time, EthereumHardfork::Shanghai),
        ];
        let hardfork = if let Some((_, hardfork)) =
            time_forks.into_iter().find(|(time, _)| time.is_some_and(|time| time <= timestamp))
        {
            hardfork
        } else if config.terminal_total_difficulty.is_some_and(|ttd| {
            ttd <= genesis.difficulty
                || config.terminal_total_difficulty_passed
                || config.merge_netsplit_block.is_some_and(|merge| merge <= block)
        }) {
            EthereumHardfork::Paris
        } else if config.is_gray_glacier_active_at_block(block) {
            EthereumHardfork::GrayGlacier
        } else if config.is_arrow_glacier_active_at_block(block) {
            EthereumHardfork::ArrowGlacier
        } else {
            EthereumHardfork::London
        };
        Some(hardfork)
    }

    /// Sets a custom code size limit
    #[must_use]
    pub const fn with_code_size_limit(mut self, code_size_limit: Option<usize>) -> Self {
        self.code_size_limit = code_size_limit;
        self
    }
    /// Disables  code size limit
    #[must_use]
    pub const fn disable_code_size_limit(mut self, disable_code_size_limit: bool) -> Self {
        if disable_code_size_limit {
            self.code_size_limit = Some(usize::MAX);
        }
        self
    }

    /// Sets the init state if any
    #[must_use]
    pub fn with_init_state(mut self, init_state: Option<SerializableState>) -> Self {
        self.init_state = init_state;
        self
    }

    /// Loads the init state from a file if it exists
    #[must_use]
    #[cfg(feature = "cmd")]
    pub fn with_init_state_path(mut self, path: impl AsRef<std::path::Path>) -> Self {
        self.init_state = crate::cmd::StateFile::parse_path(path).ok().and_then(|file| file.state);
        self
    }

    /// Sets the chain ID
    #[must_use]
    pub fn with_chain_id<U: Into<u64>>(mut self, chain_id: Option<U>) -> Self {
        self.set_chain_id(chain_id);
        self
    }

    /// Returns the chain ID to use
    pub fn get_chain_id(&self) -> u64 {
        self.chain_id
            .or(self.fork_execution_chain_id)
            .or_else(|| self.genesis.as_ref().map(|g| g.config.chain_id))
            .unwrap_or(CHAIN_ID)
    }

    /// Returns the chain ID that defines protocol behavior.
    fn protocol_chain_id(&self) -> u64 {
        self.fork_source_chain_id.unwrap_or_else(|| self.get_chain_id())
    }

    /// Sets the chain id and updates all wallets
    pub fn set_chain_id(&mut self, chain_id: Option<impl Into<u64>>) {
        if let Some(base) = self.chain_id_network_base.take() {
            self.networks = base;
        }
        self.chain_id = chain_id.map(Into::into);
        let chain_id = self.get_chain_id();
        let base = self.networks;
        let inferred = base.with_chain_id(chain_id);
        if !base.has_network_selection() && inferred.has_network_selection() {
            self.chain_id_network_base = Some(base);
        }
        self.networks = inferred;
        self.update_wallet_chain_id(chain_id);
    }

    pub(crate) fn update_wallet_chain_id(&mut self, chain_id: u64) {
        for wallet in self.genesis_accounts.iter_mut().chain(&mut self.signer_accounts) {
            *wallet = wallet.clone().with_chain_id(Some(chain_id));
        }
    }

    /// Sets the gas limit
    #[must_use]
    pub const fn with_gas_limit(mut self, gas_limit: Option<u64>) -> Self {
        self.gas_limit = gas_limit;
        self
    }

    /// Enables EIP-3607 sender validation. Explicit impersonation disables it node-wide.
    #[must_use]
    pub const fn with_eip3607(mut self, enabled: bool) -> Self {
        self.enable_eip3607 = enabled;
        self
    }

    /// Disable block gas limit check
    ///
    /// If set to `true` block gas limit will not be enforced
    #[must_use]
    pub const fn disable_block_gas_limit(mut self, disable_block_gas_limit: bool) -> Self {
        self.disable_block_gas_limit = disable_block_gas_limit;
        self
    }

    /// Enable tx gas limit check
    ///
    /// If set to `true`, enables the tx gas limit as imposed by Osaka (EIP-7825)
    #[must_use]
    pub const fn enable_tx_gas_limit(mut self, enable_tx_gas_limit: bool) -> Self {
        self.enable_tx_gas_limit = enable_tx_gas_limit;
        self
    }

    /// Sets the gas price
    #[must_use]
    pub const fn with_gas_price(mut self, gas_price: Option<u128>) -> Self {
        self.gas_price = gas_price;
        self
    }

    /// Sets prune history status.
    #[must_use]
    pub fn set_pruned_history(mut self, prune_history: Option<Option<usize>>) -> Self {
        self.prune_history = PruneStateHistoryConfig::from_args(prune_history);
        self
    }

    /// Sets max number of older states to keep, beyond the most recent ones.
    #[must_use]
    pub fn with_max_persisted_states<U: Into<usize>>(
        mut self,
        max_persisted_states: Option<U>,
    ) -> Self {
        self.max_persisted_states = max_persisted_states.map(Into::into);
        self
    }

    /// Sets the max number of transactions in a block
    #[must_use]
    pub const fn with_max_transactions(mut self, max_transactions: Option<usize>) -> Self {
        if let Some(max_transactions) = max_transactions {
            self.max_transactions = max_transactions;
        }
        self
    }

    /// Sets max number of blocks with transactions to keep in memory
    #[must_use]
    pub fn with_transaction_block_keeper<U: Into<usize>>(
        mut self,
        transaction_block_keeper: Option<U>,
    ) -> Self {
        self.transaction_block_keeper = transaction_block_keeper.map(Into::into);
        self
    }

    /// Sets the base fee
    #[must_use]
    pub const fn with_base_fee(mut self, base_fee: Option<u64>) -> Self {
        self.base_fee = base_fee;
        self
    }

    /// Disable the enforcement of a minimum suggested priority fee
    #[must_use]
    pub const fn disable_min_priority_fee(mut self, disable_min_priority_fee: bool) -> Self {
        self.disable_min_priority_fee = disable_min_priority_fee;
        self
    }

    /// Sets the init genesis (genesis.json)
    #[must_use]
    pub fn with_genesis(mut self, genesis: Option<Genesis>) -> Self {
        self.genesis = genesis;
        self
    }

    /// Sets the wall clock for genesis and subsequent block timestamps.
    #[must_use]
    pub fn with_clock(mut self, clock: impl ClockSource + 'static) -> Self {
        self.clock = Arc::new(clock);
        self
    }

    /// Returns the genesis timestamp to use
    pub fn get_genesis_timestamp(&self) -> u64 {
        self.genesis_timestamp
            .or_else(|| self.genesis.as_ref().map(|g| g.timestamp))
            .unwrap_or_else(|| self.clock.duration_since_unix_epoch().as_secs())
    }

    /// Sets the genesis timestamp
    #[must_use]
    pub fn with_genesis_timestamp<U: Into<u64>>(mut self, timestamp: Option<U>) -> Self {
        if let Some(timestamp) = timestamp {
            self.genesis_timestamp = Some(timestamp.into());
        }
        self
    }

    /// Sets the genesis number
    #[must_use]
    pub fn with_genesis_block_number<U: Into<u64>>(mut self, number: Option<U>) -> Self {
        if let Some(number) = number {
            self.genesis_block_number = Some(number.into());
        }
        self
    }

    /// Returns the genesis number
    pub fn get_genesis_number(&self) -> u64 {
        self.genesis_block_number
            .or_else(|| self.genesis.as_ref().and_then(|g| g.number))
            .unwrap_or(0)
    }

    /// Sets the hardfork
    #[must_use]
    pub const fn with_hardfork(mut self, hardfork: Option<FoundryHardfork>) -> Self {
        self.hardfork = hardfork;
        self
    }

    /// Sets the genesis accounts
    #[must_use]
    pub fn with_genesis_accounts(mut self, accounts: Vec<PrivateKeySigner>) -> Self {
        self.genesis_accounts = accounts;
        self
    }

    /// Sets the signer accounts
    #[must_use]
    pub fn with_signer_accounts(mut self, accounts: Vec<PrivateKeySigner>) -> Self {
        self.signer_accounts = accounts;
        self
    }

    /// Sets both the genesis accounts and the signer accounts
    /// so that `genesis_accounts == accounts`
    pub fn with_account_generator(mut self, generator: AccountGenerator) -> eyre::Result<Self> {
        let accounts = generator.generate()?;
        self.account_generator = Some(generator);
        Ok(self.with_signer_accounts(accounts.clone()).with_genesis_accounts(accounts))
    }

    /// Sets the balance of the genesis accounts in the genesis block
    #[must_use]
    pub fn with_genesis_balance<U: Into<U256>>(mut self, balance: U) -> Self {
        self.genesis_balance = balance.into();
        self
    }

    /// Sets the block time to automine blocks
    #[must_use]
    pub fn with_blocktime<D: Into<Duration>>(mut self, block_time: Option<D>) -> Self {
        self.block_time = block_time.map(Into::into);
        self
    }

    #[must_use]
    pub fn with_mixed_mining<D: Into<Duration>>(
        mut self,
        mixed_mining: bool,
        block_time: Option<D>,
    ) -> Self {
        self.block_time = block_time.map(Into::into);
        self.mixed_mining = mixed_mining;
        self
    }

    /// Allows blocks without an explicit timestamp to share their parent's timestamp.
    #[must_use]
    pub const fn with_allow_equal_timestamps(mut self, allow: bool) -> Self {
        self.allow_equal_timestamps = allow;
        self
    }

    /// Sets the auto-mining coalescing window. Zero disables the delay.
    #[must_use]
    pub const fn with_transaction_coalescing_window(mut self, window: Duration) -> Self {
        self.transaction_coalescing_window = window;
        self
    }

    /// If set to `true` auto mining will be disabled
    #[must_use]
    pub const fn with_no_mining(mut self, no_mining: bool) -> Self {
        self.no_mining = no_mining;
        self
    }

    /// Sets the slots in an epoch
    #[must_use]
    pub const fn with_slots_in_an_epoch(mut self, slots_in_an_epoch: u64) -> Self {
        self.slots_in_an_epoch = slots_in_an_epoch;
        self
    }

    /// Sets the port to use
    #[must_use]
    pub const fn with_port(mut self, port: u16) -> Self {
        self.port = port;
        self
    }

    /// Sets the ipc path to use
    ///
    /// Note: this is a double Option for
    ///     - `None` -> no ipc
    ///     - `Some(None)` -> use default path
    ///     - `Some(Some(path))` -> use custom path
    #[must_use]
    pub fn with_ipc(mut self, ipc_path: Option<Option<String>>) -> Self {
        self.ipc_path = ipc_path;
        self
    }

    /// Sets the file path to write the Anvil node's config info to.
    #[must_use]
    pub fn set_config_out(mut self, config_out: Option<PathBuf>) -> Self {
        self.config_out = config_out;
        self
    }

    #[must_use]
    pub const fn with_no_storage_caching(mut self, no_storage_caching: bool) -> Self {
        self.no_storage_caching = no_storage_caching;
        self
    }

    /// Sets the `eth_rpc_url` to use when forking (single endpoint convenience).
    #[must_use]
    pub fn with_eth_rpc_url<U: Into<String>>(self, eth_rpc_url: Option<U>) -> Self {
        match eth_rpc_url {
            Some(url) => self.with_fork_urls(vec![url.into()]),
            None => self,
        }
    }

    /// Sets the fork URLs for load-balanced multi-endpoint forking.
    #[must_use]
    pub fn with_fork_urls(mut self, fork_urls: Vec<String>) -> Self {
        if self.fork_urls != fork_urls {
            self.fork_endpoint_is_anvil = false;
        }
        self.trusted_fork_urls = fork_urls.clone();
        self.fork_urls = fork_urls;
        self
    }

    /// Sets the `fork_choice` to use to fork off from based on a block number
    #[must_use]
    pub fn with_fork_block_number<U: Into<u64>>(self, fork_block_number: Option<U>) -> Self {
        self.with_fork_choice(fork_block_number.map(Into::into))
    }

    /// Sets the `fork_choice` to use to fork off from based on a transaction hash
    #[must_use]
    pub fn with_fork_transaction_hash<U: Into<TxHash>>(
        self,
        fork_transaction_hash: Option<U>,
    ) -> Self {
        self.with_fork_choice(fork_transaction_hash.map(Into::into))
    }

    /// Sets the `fork_choice` to use to fork off from
    #[must_use]
    pub fn with_fork_choice<U: Into<ForkChoice>>(mut self, fork_choice: Option<U>) -> Self {
        self.fork_choice = fork_choice.map(Into::into);
        self
    }

    /// Sets whether fork state reads are addressed by block number instead of by block hash.
    #[must_use]
    pub const fn with_fork_state_by_number(mut self, fork_state_by_number: bool) -> Self {
        self.fork_state_by_number = fork_state_by_number;
        self
    }

    /// Disables opportunistic BAL post-state prefill of the remote fork cache.
    #[must_use]
    pub const fn with_no_bal(mut self, no_bal: bool) -> Self {
        self.no_bal = no_bal;
        self
    }

    /// Sets whether calls and transactions prefetch their fork state with an upstream
    /// `eth_createAccessList`.
    #[must_use]
    pub const fn with_fork_prefetch(mut self, fork_prefetch: bool) -> Self {
        self.fork_prefetch = fork_prefetch;
        self
    }

    /// Sets the `fork_chain_id` to use to fork off local cache from
    #[must_use]
    pub const fn with_fork_chain_id(mut self, fork_chain_id: Option<U256>) -> Self {
        self.fork_chain_id = fork_chain_id;
        self
    }

    /// Skip `anvil_nodeInfo` / `anvil_metadata` probes against the fork URL.
    #[must_use]
    pub const fn with_no_fork_node_info(mut self, no_fork_node_info: bool) -> Self {
        self.no_fork_node_info = no_fork_node_info;
        self
    }

    const fn node_info_probe(&self, identified: bool) -> AnvilNodeInfoProbe {
        AnvilNodeInfoProbe::new(identified, self.no_fork_node_info)
    }

    /// Sets the `fork_headers` to use with fork RPC endpoints
    #[must_use]
    pub fn with_fork_headers(mut self, headers: Vec<String>) -> Self {
        self.fork_headers = headers;
        self
    }

    /// Sets the `fork_request_timeout` to use for requests
    #[must_use]
    pub const fn fork_request_timeout(mut self, fork_request_timeout: Option<Duration>) -> Self {
        if let Some(fork_request_timeout) = fork_request_timeout {
            self.fork_request_timeout = fork_request_timeout;
        }
        self
    }

    /// Sets the `fork_request_retries` to use for spurious networks
    #[must_use]
    pub const fn fork_request_retries(mut self, fork_request_retries: Option<u32>) -> Self {
        if let Some(fork_request_retries) = fork_request_retries {
            self.fork_request_retries = fork_request_retries;
        }
        self
    }

    /// Sets the initial `fork_retry_backoff` for rate limits
    #[must_use]
    pub const fn fork_retry_backoff(mut self, fork_retry_backoff: Option<Duration>) -> Self {
        if let Some(fork_retry_backoff) = fork_retry_backoff {
            self.fork_retry_backoff = fork_retry_backoff;
        }
        self
    }

    /// Sets the number of assumed available compute units per second
    ///
    /// See also, <https://docs.alchemy.com/reference/compute-units#what-are-cups-compute-units-per-second>
    #[must_use]
    pub const fn fork_compute_units_per_second(
        mut self,
        compute_units_per_second: Option<u64>,
    ) -> Self {
        if let Some(compute_units_per_second) = compute_units_per_second {
            self.compute_units_per_second = compute_units_per_second;
        }
        self
    }

    /// Sets whether to enable tracing
    #[must_use]
    pub const fn with_tracing(mut self, enable_tracing: bool) -> Self {
        self.enable_tracing = enable_tracing;
        self
    }

    /// Sets whether to print `console.log` invocations to stdout.
    #[must_use]
    pub const fn with_print_logs(mut self, print_logs: bool) -> Self {
        self.print_logs = print_logs;
        self
    }

    /// Sets whether to print traces to stdout.
    #[must_use]
    pub const fn with_print_traces(mut self, print_traces: bool) -> Self {
        self.print_traces = print_traces;
        self
    }

    /// Sets whether to enable autoImpersonate
    #[must_use]
    pub const fn with_auto_impersonate(mut self, enable_auto_impersonate: bool) -> Self {
        self.enable_auto_impersonate = enable_auto_impersonate;
        self
    }

    #[must_use]
    pub fn with_server_config(mut self, config: ServerConfig) -> Self {
        self.server_config = config;
        self
    }

    /// Sets the host the server will listen on
    #[must_use]
    pub fn with_host(mut self, host: Vec<IpAddr>) -> Self {
        self.host = if host.is_empty() { vec![IpAddr::V4(Ipv4Addr::LOCALHOST)] } else { host };
        self
    }

    #[must_use]
    pub const fn with_transaction_order(mut self, transaction_order: TransactionOrder) -> Self {
        self.transaction_order = transaction_order;
        self
    }

    /// Returns the ipc path for the ipc endpoint if any
    pub fn get_ipc_path(&self) -> Option<String> {
        self.ipc_path.clone().map(|path| path.unwrap_or_else(|| DEFAULT_IPC_ENDPOINT.to_string()))
    }

    /// Prints the config info
    pub fn print(&self, fork: Option<&ClientFork>) -> Result<()> {
        self.print_with_tempo(fork, None)
    }

    /// Prints the config info, with what Tempo initialization funded, if known.
    pub(crate) fn print_with_tempo(
        &self,
        fork: Option<&ClientFork>,
        tempo: Option<&TempoFunding>,
    ) -> Result<()> {
        if let Some(path) = &self.config_out {
            let value = self.as_json(fork);
            foundry_common::fs::write_sensitive_json_file(path, &value)
                .wrap_err("failed writing JSON")?;
        }
        if !self.silent {
            sh_println!("{}", self.as_string(fork, tempo))?;
            if self.networks.is_celo() {
                foundry_common::sh_warn!(
                    "CIP-64 uses native fee accounting; feeCurrency is preserved but token fees are not charged"
                )?;
            }
        }
        Ok(())
    }

    /// Returns the endpoint-specific path where the cache file should be stored.
    ///
    /// See also [`Config::foundry_block_cache_file`].
    pub fn block_cache_path(&self, block: u64) -> Option<PathBuf> {
        self.block_cache_path_for_rpc(self.protocol_chain_id(), block, self.fork_urls.first()?)
    }

    fn block_cache_path_for_rpc(
        &self,
        source_chain_id: u64,
        block: u64,
        rpc_url: &str,
    ) -> Option<PathBuf> {
        if self.no_storage_caching || self.fork_urls.is_empty() {
            return None;
        }

        let rpc_url_hash = hex::encode(keccak256(rpc_url));
        Some(
            Config::foundry_block_cache_file(source_chain_id, block)?
                .with_file_name(format!("storage-{rpc_url_hash}.json")),
        )
    }

    /// Sets whether to disable the default create2 deployer
    #[must_use]
    pub const fn with_disable_default_create2_deployer(mut self, yes: bool) -> Self {
        self.disable_default_create2_deployer = yes;
        self
    }

    /// Sets whether to disable pool balance checks
    #[must_use]
    pub const fn with_disable_pool_balance_checks(mut self, yes: bool) -> Self {
        self.disable_pool_balance_checks = yes;
        self
    }

    /// Injects precompiles to `anvil`'s EVM.
    #[must_use]
    pub fn with_precompile_factory(mut self, factory: impl PrecompileFactory + 'static) -> Self {
        self.precompile_factory = Some(Arc::new(factory));
        self
    }

    /// Enable features for provided networks.
    #[must_use]
    pub const fn with_networks(mut self, networks: NetworkConfigs) -> Self {
        self.networks = networks;
        self.inferred_fork_network = None;
        self.chain_id_network_base = None;
        self
    }

    /// Enable Tempo network features.
    #[must_use]
    pub fn with_tempo(self) -> Self {
        self.with_networks(NetworkConfigs::with_tempo())
    }

    /// Sets the account used to sponsor Tempo fee-payer requests.
    #[must_use]
    pub const fn with_tempo_fee_payer(mut self, fee_payer: Option<Address>) -> Self {
        self.tempo_fee_payer = fee_payer;
        self
    }

    /// Sets the number of block heights in a Tempo consensus epoch.
    ///
    /// `None` infers the length from the fork source, falling back to 21600.
    #[must_use]
    pub const fn with_tempo_epoch_length(mut self, epoch_length: Option<NonZeroU64>) -> Self {
        self.tempo_epoch_length = epoch_length;
        self
    }

    /// Returns the Tempo epoch length to use: explicit, else the fork source's, else the default.
    pub(crate) fn effective_tempo_epoch_length(&self, source: Option<NonZeroU64>) -> NonZeroU64 {
        self.tempo_epoch_length.or(source).unwrap_or(DEFAULT_TEMPO_EPOCH_LENGTH)
    }

    /// Overrides the development consensus seed on Tempo networks.
    #[must_use]
    pub const fn with_tempo_consensus_seed(mut self, seed: Option<B256>) -> Self {
        self.tempo_consensus_seed = seed;
        self
    }

    /// Returns the explicit seed or derives it from the effective dev-account mnemonic.
    pub fn tempo_consensus_seed(&self) -> B256 {
        self.tempo_consensus_seed.unwrap_or_else(|| {
            let mnemonic = self
                .account_generator
                .as_ref()
                .map_or(DEFAULT_MNEMONIC, |generator| generator.phrase.as_str());
            TempoConsensus::default_seed(mnemonic)
        })
    }

    /// Returns the effective account used to sponsor Tempo fee-payer requests.
    ///
    /// Defaults to the last dev account so it rarely collides with the sender accounts commonly
    /// used in tests, mirroring the dedicated sponsor account of hosted fee payer services.
    /// Returns `None` on non-Tempo networks.
    pub fn tempo_fee_payer_address(&self) -> Option<Address> {
        if !self.networks.is_tempo() {
            return None;
        }
        self.tempo_fee_payer.or_else(|| self.genesis_accounts.last().map(|wallet| wallet.address()))
    }

    /// Enable Monad network features.
    #[cfg(feature = "monad")]
    #[must_use]
    pub fn with_monad(self) -> Self {
        self.with_networks(NetworkConfigs::with_monad())
    }

    /// Enable Arc network features.
    #[cfg(feature = "arc")]
    #[must_use]
    pub fn with_arc(mut self) -> Self {
        self.networks = NetworkConfigs::with_arc();
        self.inferred_fork_network = None;
        self.chain_id_network_base = None;
        self
    }

    /// Enable Base network features.
    #[cfg(feature = "base")]
    #[must_use]
    pub fn with_base(self) -> Self {
        self.with_networks(NetworkConfigs::with_base())
    }

    /// Sets the Base activation-registry administrator override.
    #[cfg(feature = "base")]
    #[must_use]
    pub const fn with_base_activation_admin(mut self, admin: Option<Address>) -> Self {
        self.base_activation_admin = admin;
        self
    }

    /// Enable Optimism network features.
    #[cfg(feature = "optimism")]
    #[must_use]
    pub fn with_optimism(self) -> Self {
        self.with_networks(NetworkConfigs::with_optimism())
    }

    /// Makes the node silent to not emit anything on stdout
    #[must_use]
    pub const fn silent(self) -> Self {
        self.set_silent(true)
    }

    #[must_use]
    pub const fn set_silent(mut self, silent: bool) -> Self {
        self.silent = silent;
        self
    }

    /// Sets the verbosity level (number of `-v` flags), which controls the scope of the node logs
    #[must_use]
    pub const fn with_verbosity(mut self, verbosity: u8) -> Self {
        self.verbosity = verbosity;
        self
    }

    /// Sets the path where persisted states are cached (used with `max_persisted_states`).
    ///
    /// Note: This does not control the fork RPC cache location, which uses endpoint-specific files
    /// under `~/.foundry/cache/rpc/<chain>/<block>/`.
    #[must_use]
    pub fn with_cache_path(mut self, cache_path: Option<PathBuf>) -> Self {
        self.cache_path = cache_path;
        self
    }

    /// Sets accounts to fund with custom balances on startup.
    #[must_use]
    pub fn with_funded_accounts(mut self, accounts: HashMap<Address, U256>) -> Self {
        self.funded_accounts = accounts;
        self
    }

    /// Configures everything related to env, backend and database and returns the
    /// [Backend](mem::Backend)
    ///
    /// *Note*: only memory based backend for now
    pub(crate) async fn setup<N>(
        &mut self,
    ) -> Result<(mem::Backend<N>, Option<ForkTransactionReplay>)>
    where
        N: alloy_network::Network<
                TxEnvelope = foundry_primitives::FoundryTxEnvelope,
                ReceiptEnvelope = foundry_primitives::FoundryReceiptEnvelope,
            >,
    {
        // configure the revm environment

        let mut cfg = CfgEnv::default();
        self.set_cfg_spec(&mut cfg, self.get_hardfork());
        cfg.max_blobs_per_tx =
            self.genesis_blob_params().map(|params| params.max_blobs_per_tx as usize);

        cfg.chain_id = self.get_chain_id();
        cfg.limit_contract_code_size = self.code_size_limit;
        // EIP-3607 rejects transactions from senders with deployed code.
        // If EIP-3607 is enabled it can cause issues during fuzz/invariant tests if the
        // caller is a contract. So we disable the check by default.
        cfg.disable_eip3607 = !self.enable_eip3607;
        cfg.disable_block_gas_limit = self.disable_block_gas_limit;

        if let Some(value) = self.memory_limit {
            cfg.memory_limit = value;
        }

        let spec_id = cfg.spec;
        let mut evm_env = EvmEnv::new(
            cfg,
            BlockEnv {
                gas_limit: self.gas_limit(),
                basefee: self.get_base_fee(),
                ..Default::default()
            },
        );

        self.apply_tempo_fork_beneficiary_default(&mut evm_env);

        let genesis_timestamp = self.get_genesis_timestamp();
        let base_fee_params: BaseFeeParams = self.networks.base_fee_params(genesis_timestamp);

        // On Tempo, the base fee follows the chain's hardfork rules instead of EIP-1559.
        let tempo_hardfork =
            self.networks.is_tempo().then(|| TempoHardfork::from(self.get_hardfork()));

        let fees = FeeManager::new(
            spec_id,
            self.get_base_fee(),
            !self.disable_min_priority_fee,
            self.get_gas_price(),
            self.get_blob_excess_gas_and_price(),
            self.get_blob_params(),
            base_fee_params,
            tempo_hardfork,
        );
        #[cfg(feature = "optimism")]
        if self.networks.is_optimism() {
            fees.set_optimism_hardfork(self.get_hardfork().into());
        }

        let (db, fork, fork_transaction_replay) =
            if let Some(eth_rpc_url) = self.fork_urls.first().cloned() {
                let (db, config, replay) = self
                    .setup_fork_db_config_with_replay(eth_rpc_url, &mut evm_env, &fees, None)
                    .await?;
                if !self.no_bal && !self.no_fork_node_info {
                    config.prefill_cache(db.inner()).await;
                }
                let db: Arc<TokioRwLock<Box<dyn Db>>> = Arc::new(TokioRwLock::new(Box::new(db)));
                let fork = ClientFork::new(config, Arc::clone(&db));
                (db, Some(fork), replay)
            } else {
                let track_history = self.prune_history.is_state_history_supported();
                let db: Arc<TokioRwLock<Box<dyn Db>>> =
                    Arc::new(TokioRwLock::new(Box::new(StateRootDb::new(track_history))));
                (db, None, None)
            };

        // if provided use all settings of `genesis.json`
        if let Some(ref genesis) = self.genesis {
            // --chain-id flag gets precedence over the genesis.json chain id
            // <https://github.com/foundry-rs/foundry/issues/10059>
            if self.chain_id.is_none() && fork.is_none() {
                evm_env.cfg_env.chain_id = genesis.config.chain_id;
            }
            evm_env.block_env.timestamp = U256::from(genesis.timestamp);
            if let Some(base_fee) = genesis.base_fee_per_gas {
                evm_env.block_env.basefee = base_fee.try_into()?;
            }
            if let Some(number) = genesis.number {
                evm_env.block_env.number = U256::from(number);
            }
            evm_env.block_env.beneficiary = genesis.coinbase;
        }

        // Fork setup initializes its own timestamp. For a local chain, keep the initial EVM and
        // genesis block on the same resolved timestamp, so that calls against the latest block
        // observe the genesis time, and timestamp-activated precompiles and validity windows
        // behave the same before and after the first mined block.
        if fork.is_none() {
            evm_env.block_env.timestamp = U256::from(genesis_timestamp);
        }

        self.apply_tempo_fork_beneficiary_default(&mut evm_env);

        // Tempo has sub-second blocks, so consecutive blocks may share a whole-second timestamp.
        self.allow_equal_timestamps |= self.networks.is_tempo();

        let genesis = GenesisConfig {
            number: self.get_genesis_number(),
            timestamp: genesis_timestamp,
            balance: self.genesis_balance,
            accounts: self.genesis_accounts.iter().map(|acc| acc.address()).collect(),
            genesis_init: self.genesis.clone(),
        };

        let active_hardfork = fork
            .as_ref()
            .and_then(|fork| fork.config.read().hardfork)
            .unwrap_or_else(|| self.get_hardfork());
        let mut decoder_builder = CallTraceDecoderBuilder::new()
            .with_networks(self.networks)
            .with_hardfork(Some(self.networks.executed_hardfork(active_hardfork)));
        if self.print_traces {
            // if traces should get printed we configure the decoder with the signatures cache
            if let Ok(identifier) = SignaturesIdentifier::new(false) {
                debug!(target: "node", "using signature identifier");
                decoder_builder = decoder_builder.with_signature_identifier(identifier);
            }
        }

        // only memory based backend for now
        let backend = mem::Backend::with_genesis(
            db,
            Arc::new(RwLock::new(evm_env)),
            self.networks,
            genesis,
            fees,
            Arc::new(RwLock::new(fork)),
            self.print_logs,
            self.print_traces,
            Arc::new(decoder_builder.build()),
            self.prune_history,
            self.max_persisted_states,
            self.transaction_block_keeper,
            self.block_time,
            self.cache_path.clone(),
            Arc::new(TokioRwLock::new(self.clone())),
        )
        .await?;

        if let Some(fork) = backend.get_fork() {
            let config = fork.config.read().clone();
            if !self
                .fork_urls_match_context(
                    &config.fork_urls,
                    config.endpoint_identity,
                    config.block_number,
                    config.block_hash,
                )
                .await?
            {
                eyre::bail!("fork endpoint changed while Anvil was being initialized");
            }
        }
        Ok((backend, fork_transaction_replay))
    }

    pub(crate) fn fork_provider(&self, eth_rpc_url: &str) -> Result<RetryProvider> {
        self.fork_provider_builder(eth_rpc_url)
            .build()
            .wrap_err("failed to establish provider to fork url")
    }

    /// Returns the fork provider builder for `eth_rpc_url`, which only sends `fork_headers` and
    /// `MPP_API_KEY`, and only pays MPP challenges, when the URL is trusted.
    fn fork_provider_builder(&self, eth_rpc_url: &str) -> ProviderBuilder {
        let trusted = self.is_trusted_fork_url(eth_rpc_url);
        ProviderBuilder::new(eth_rpc_url)
            .timeout(self.fork_request_timeout)
            .initial_backoff(self.fork_retry_backoff.as_millis() as u64)
            .compute_units_per_second(self.compute_units_per_second)
            .max_retry(self.fork_request_retries)
            .headers(if trusted { self.fork_headers.clone() } else { Vec::new() })
            .no_mpp(!trusted)
    }

    /// Returns whether `url` shares an origin with a configured fork URL. Fork headers,
    /// `MPP_API_KEY` and MPP payments are only used with such URLs, so a URL chosen over RPC cannot
    /// receive them.
    fn is_trusted_fork_url(&self, url: &str) -> bool {
        // Compare the endpoints the provider actually connects to.
        let origin =
            |url: &str| ProviderBuilder::<AnyNetwork>::new(url).url().map(|url| url.origin());
        let target = origin(url);
        self.trusted_fork_urls.iter().any(|fork_url| {
            fork_url == url || matches!((origin(fork_url), &target), (Some(a), Some(b)) if a == *b)
        })
    }

    /// Warns when `fork_headers` will not be sent to `url` because it is not a trusted fork URL.
    pub(crate) fn warn_if_fork_headers_withheld(&self, url: &str) {
        if !self.silent && !self.fork_headers.is_empty() && !self.is_trusted_fork_url(url) {
            let _ = foundry_common::sh_warn!(
                "not sending fork headers to {}: its origin differs from the configured fork URL",
                redact_url(url)
            );
        }
    }

    /// Identifies the source of a fork cache by its URLs and the credentials sent to them, so
    /// caches filled with different credentials are not shared.
    pub(crate) fn fork_source_id(&self, eth_rpc_url: &str) -> B256 {
        let trusted = self.is_trusted_fork_url(eth_rpc_url);
        let headers = if trusted { self.fork_headers.as_slice() } else { &[] };
        let mut encoded = Vec::new();
        for parts in [self.fork_urls.as_slice(), headers] {
            encoded.extend_from_slice(&(parts.len() as u64).to_be_bytes());
            for part in parts {
                encoded.extend_from_slice(&(part.len() as u64).to_be_bytes());
                encoded.extend_from_slice(part.as_bytes());
            }
        }
        // Untrusted URLs do not use MPP either. Only they are marked, so trusted
        // sources keep their existing cache identity.
        if !trusted {
            encoded.push(0);
        }
        keccak256(encoded)
    }

    async fn fork_endpoint_identity(
        &self,
        provider: &RetryProvider,
        fallback_execution_chain_id: u64,
        source_chain_id_override: Option<u64>,
        node_info_probe: &mut AnvilNodeInfoProbe,
    ) -> Result<ForkEndpointIdentity> {
        let Some((node_info, blob_params)) = node_info_probe.request(provider).await? else {
            let source_chain_id = source_chain_id_override.unwrap_or(fallback_execution_chain_id);
            let explicit_fallback = self.has_explicit_network_selection().then_some(self.networks);
            let network_profile = NetworkConfigs::from_rpc_identity_profile_with_fallback(
                source_chain_id,
                None,
                explicit_fallback,
            )
            .map_err(eyre::Report::msg)?;
            return Ok(ForkEndpointIdentity {
                execution_chain_id: fallback_execution_chain_id,
                source_chain_id,
                network: network_profile.map(|profile| profile.execution_network()),
                network_profile,
                hardfork: None,
                blob_params: None,
                instance_id: None,
                source_fork_block_number: None,
                source_fork_block_hash: None,
            });
        };

        let (
            execution_chain_id,
            source_chain_id,
            instance_id,
            source_fork_block_number,
            source_fork_block_hash,
        ) = match tokio::time::timeout(
            FORK_IDENTITY_PROBE_TIMEOUT,
            provider.raw_request::<_, Metadata>("anvil_metadata".into(), ()),
        )
        .await
        {
            Ok(Ok(metadata)) => (
                metadata.chain_id,
                source_chain_id_override.unwrap_or_else(|| {
                    metadata.forked_network.map(|fork| fork.chain_id).unwrap_or(metadata.chain_id)
                }),
                Some(metadata.instance_id),
                metadata.forked_network.map(|fork| fork.fork_block_number),
                metadata.forked_network.map(|fork| fork.fork_block_hash),
            ),
            response => {
                if let Ok(Err(error)) = response
                    && !is_rpc_method_not_found(&error)
                {
                    return Err(error).wrap_err("failed to retrieve Anvil fork source identity");
                }
                (
                    fallback_execution_chain_id,
                    source_chain_id_override.unwrap_or(fallback_execution_chain_id),
                    None,
                    None,
                    None,
                )
            }
        };
        let identity_chain_id =
            if node_info.network.is_some() { execution_chain_id } else { source_chain_id };
        let explicit_fallback = self.has_explicit_network_selection().then_some(self.networks);
        let network_profile = NetworkConfigs::from_rpc_identity_profile_with_fallback(
            identity_chain_id,
            Some(node_info.network.as_deref()),
            explicit_fallback,
        )
        .map_err(eyre::Report::msg)?
        .ok_or_else(|| eyre::eyre!("Anvil metadata did not identify an execution profile"))?;
        let network = network_profile.execution_network();
        let hardfork = network
            .parse_hardfork(&node_info.hard_fork)
            .map_err(eyre::Report::msg)
            .wrap_err_with(|| {
                format!("unsupported hardfork `{}` reported for `{network}`", node_info.hard_fork)
            })?;

        Ok(ForkEndpointIdentity {
            execution_chain_id,
            source_chain_id,
            network: Some(network),
            network_profile: Some(network_profile),
            hardfork: Some(hardfork),
            blob_params,
            instance_id,
            source_fork_block_number,
            source_fork_block_hash,
        })
    }

    async fn resolved_fork_endpoint_identity(
        &self,
        provider: &RetryProvider,
        node_info_probe: &mut AnvilNodeInfoProbe,
    ) -> Result<ForkEndpointIdentity> {
        let identity = if let Some(chain_id) = self.fork_chain_id {
            let chain_id = chain_id.to();
            // `fork_chain_id` avoids depending on `eth_chainId`, but an online Anvil endpoint can
            // still expose authoritative family, hardfork, and instance metadata. Probe it so
            // mirror validation and reset staging cannot mistake this node for its own upstream.
            self.fork_endpoint_identity(provider, chain_id, Some(chain_id), node_info_probe).await
        } else {
            let execution_chain_id =
                provider.get_chain_id().await.wrap_err("failed to fetch network chain ID")?;
            self.fork_endpoint_identity(provider, execution_chain_id, None, node_info_probe).await
        }?;
        ensure_fork_network_supported(identity.source_chain_id)?;
        Ok(identity)
    }

    /// Reads the fork source's Tempo epoch length without making metadata RPC support mandatory.
    ///
    /// Skipped when an explicit epoch length or an explicit non-Tempo network is configured.
    /// Timeouts and native endpoints that reject `debug_chainConfig` mean the length is unknown;
    /// identified Anvil sources only treat method-not-found as unknown. A present invalid
    /// `epochLength` is rejected.
    async fn fork_tempo_epoch_length(
        &self,
        provider: &RetryProvider,
        identity: ForkEndpointIdentity,
    ) -> Result<Option<NonZeroU64>> {
        if self.tempo_epoch_length.is_some()
            || identity.network != Some(NetworkVariant::Tempo)
            || (self.has_explicit_network_selection() && !self.networks.is_tempo())
        {
            return Ok(None);
        }
        let anvil = identity.is_authoritative();
        let method = if anvil { "anvil_tempoConsensusIdentity" } else { "debug_chainConfig" };
        let Ok(response) = tokio::time::timeout(
            FORK_IDENTITY_PROBE_TIMEOUT,
            provider.raw_request::<_, Value>(method.into(), ()),
        )
        .await
        else {
            return Ok(None);
        };
        let value = match response {
            Ok(value) => value,
            Err(error) if anvil && !is_rpc_method_not_found(&error) => {
                return Err(error)
                    .wrap_err_with(|| format!("failed to read Tempo epoch length from {method}"));
            }
            Err(_) => return Ok(None),
        };
        value
            .get("epochLength")
            .cloned()
            .map(alloy_serde::quantity::deserialize)
            .transpose()
            .wrap_err_with(|| {
                format!(
                    "invalid Tempo epoch configuration from {method}; epochLength must be a nonzero u64"
                )
            })
    }

    /// Resolves a replacement endpoint for the active fork and the Tempo epoch length it reports.
    pub(crate) async fn replacement_fork_provider(
        &self,
        eth_rpc_url: &str,
        expected: ForkEndpointIdentity,
        block_number: u64,
        block_hash: B256,
        serving_instance_id: B256,
    ) -> Result<(Arc<RetryProvider>, ForkEndpointIdentity, Option<NonZeroU64>)> {
        let provider = Arc::new(self.fork_provider(eth_rpc_url)?);
        let mut node_info_probe = self.node_info_probe(false);
        for _ in 0..3 {
            let before =
                self.resolved_fork_endpoint_identity(&provider, &mut node_info_probe).await?;
            eyre::ensure!(
                before.instance_id != Some(serving_instance_id),
                "cannot set Anvil's fork provider to its own RPC endpoint"
            );
            let block = provider
                .get_block(BlockId::number(block_number))
                .await
                .wrap_err("failed to confirm active fork block on replacement endpoint")?;
            let tempo_epoch_length = self.fork_tempo_epoch_length(&provider, before).await?;
            let after =
                self.resolved_fork_endpoint_identity(&provider, &mut node_info_probe).await?;
            if before != after {
                continue;
            }
            if !before.context_eq(expected) {
                eyre::bail!("replacement fork endpoint has an incompatible execution context");
            }
            let actual_hash = block.map(|block| block.header.hash);
            if actual_hash != Some(block_hash) {
                eyre::bail!(
                    "replacement fork endpoint does not contain active fork block {block_number} with hash {block_hash}"
                );
            }
            return Ok((provider, before, tempo_epoch_length));
        }
        eyre::bail!(
            "fork endpoint changed while its identity and active fork block were being resolved"
        );
    }

    async fn stable_fork_snapshot(
        &self,
        provider: &Arc<RetryProvider>,
        fork_overrides: ForkOverrides,
    ) -> Result<StableForkSnapshot> {
        let mut node_info_probe = self.node_info_probe(self.fork_endpoint_is_anvil);
        for _ in 0..3 {
            let before =
                self.resolved_fork_endpoint_identity(provider, &mut node_info_probe).await?;
            let (block_number, transaction_replay) = if let Some(fork_choice) = &self.fork_choice {
                derive_block_and_replay(fork_choice, provider).await.wrap_err(
                    "failed to derive fork block and transaction replay from fork choice",
                )?
            } else {
                (
                    find_latest_fork_block(provider)
                        .await
                        .wrap_err("failed to get fork block number")?,
                    None,
                )
            };
            // The gas price falls back to a default, so only a block error stops the pair early.
            let (block, gas_price) = tokio::try_join!(
                async {
                    provider
                        .get_block(BlockId::number(block_number))
                        .await
                        .wrap_err("failed to get fork block")
                },
                async {
                    Ok(match fork_overrides.gas_price {
                        Some(gas_price) => gas_price,
                        None => provider.get_gas_price().await.unwrap_or(INITIAL_GAS_PRICE),
                    })
                },
            )?;
            let tempo_epoch_length = self.fork_tempo_epoch_length(provider, before).await?;
            let after =
                self.resolved_fork_endpoint_identity(provider, &mut node_info_probe).await?;
            if before == after {
                return Ok(StableForkSnapshot {
                    endpoint_identity: before,
                    state_is_mutable: node_info_probe.identified || node_info_probe.inconclusive,
                    tempo_epoch_length,
                    block_number,
                    transaction_replay,
                    block,
                    gas_price,
                });
            }
        }
        eyre::bail!(
            "fork endpoint changed while its identity and block context were being resolved"
        );
    }

    pub(crate) async fn fork_context_matches(
        &self,
        eth_rpc_url: &str,
        expected: ForkEndpointIdentity,
        block_number: u64,
        block_hash: B256,
    ) -> Result<bool> {
        let provider = self.fork_provider(eth_rpc_url)?;
        let mut node_info_probe = self.node_info_probe(expected.is_authoritative());
        for _ in 0..3 {
            let before =
                self.resolved_fork_endpoint_identity(&provider, &mut node_info_probe).await?;
            let block = provider
                .get_block(BlockId::number(block_number))
                .await
                .wrap_err("failed to confirm fork block context")?;
            let after =
                self.resolved_fork_endpoint_identity(&provider, &mut node_info_probe).await?;
            if before != after {
                continue;
            }
            if before.source_chain_id != expected.source_chain_id {
                eyre::bail!(
                    "fork endpoints must use the same chain ID: expected {}, got {} from {}",
                    expected.source_chain_id,
                    before.source_chain_id,
                    redact_url(eth_rpc_url)
                );
            }
            return Ok(
                before == expected && block.is_some_and(|block| block.header.hash == block_hash)
            );
        }
        Ok(false)
    }

    pub(crate) async fn fork_urls_match_context(
        &self,
        fork_urls: &[String],
        expected: ForkEndpointIdentity,
        block_number: u64,
        block_hash: B256,
    ) -> Result<bool> {
        for eth_rpc_url in Self::fork_urls_requiring_revalidation(fork_urls, expected) {
            if !self.fork_context_matches(eth_rpc_url, expected, block_number, block_hash).await? {
                return Ok(false);
            }
        }
        Ok(true)
    }

    const fn fork_urls_requiring_revalidation(
        fork_urls: &[String],
        endpoint_identity: ForkEndpointIdentity,
    ) -> &[String] {
        if endpoint_identity.is_authoritative() || fork_urls.len() > 1 { fork_urls } else { &[] }
    }

    pub(crate) fn has_explicit_network_selection(&self) -> bool {
        let effective_network =
            self.networks.resolved_network().unwrap_or(NetworkVariant::Ethereum);
        self.networks.has_network_selection()
            && self.chain_id_network_base.is_none()
            && self.inferred_fork_network != Some(effective_network)
    }

    const fn requires_primary_fork_revalidation(
        &self,
        endpoint_identity: ForkEndpointIdentity,
    ) -> bool {
        endpoint_identity.is_authoritative() || self.fork_urls.len() > 1
    }

    /// Configures a replacement fork while preserving the already-instantiated execution profile.
    pub(crate) async fn setup_fork_db_config_for_reset(
        &mut self,
        eth_rpc_url: String,
        evm_env: &mut EvmEnv,
        fees: &FeeManager,
        execution_profile: NetworkConfigs,
    ) -> Result<(ForkedDatabase<AnyNetwork>, ClientForkConfig)> {
        let (db, config, replay) = self
            .setup_fork_db_config_with_replay(eth_rpc_url, evm_env, fees, Some(execution_profile))
            .await?;
        eyre::ensure!(replay.is_none(), "transaction-hash fork replay requires full node startup");
        Ok((db, config))
    }

    pub(crate) async fn setup_fork_db_config_with_replay(
        &mut self,
        eth_rpc_url: String,
        evm_env: &mut EvmEnv,
        fees: &FeeManager,
        fixed_execution_profile: Option<NetworkConfigs>,
    ) -> Result<(ForkedDatabase<AnyNetwork>, ClientForkConfig, Option<ForkTransactionReplay>)> {
        debug!(target: "node", eth_rpc_url=%redact_url(&eth_rpc_url), "setting up fork db");
        if self.fork_chain_id.is_some() {
            eyre::ensure!(
                self.fork_urls.len() == 1,
                "multiple fork URLs cannot be validated with --fork-chain-id; remove \
                 --fork-chain-id to validate every endpoint"
            );
        }
        let fork_overrides = *self.fork_overrides.get_or_insert(ForkOverrides {
            gas_limit: self.gas_limit,
            gas_price: self.gas_price,
            base_fee: self.base_fee,
        });

        // Always bootstrap with the primary URL only to avoid race conditions
        // where discovery calls (get_chain_id, find_latest_fork_block, get_block)
        // hit different endpoints that may be at different chain tips.
        let provider = Arc::new(self.fork_provider(&eth_rpc_url)?);

        // Resolve identity, block, and fee data as one stable snapshot. An upstream Anvil can
        // reset between any two RPC calls, so verify the endpoint identity on both sides.
        let StableForkSnapshot {
            endpoint_identity: fork_identity,
            state_is_mutable,
            mut tempo_epoch_length,
            block_number: fork_block_number,
            transaction_replay: fork_transaction_replay,
            block,
            gas_price,
        } = self.stable_fork_snapshot(&provider, fork_overrides).await?;
        self.fork_endpoint_is_anvil = fork_identity.is_authoritative();

        let target_network = fork_identity.network.unwrap_or(NetworkVariant::Ethereum);
        let target_profile = fork_identity.network_profile.unwrap_or_default();
        if let Some(execution_profile) = fixed_execution_profile {
            if !self.has_explicit_network_selection() {
                eyre::ensure!(
                    execution_profile.supports_fork_source(&target_profile),
                    "cannot reset Anvil across network families ({} -> {}); start a new instance \
                     with matching network configuration",
                    execution_profile.execution_profile_name(),
                    target_profile.execution_profile_name()
                );
            }
            self.networks = execution_profile;
        } else if self.inferred_fork_network.is_some() {
            eyre::ensure!(
                self.networks.supports_fork_source(&target_profile),
                "cannot reset Anvil across network families ({} -> {}); start a new instance \
                 with matching network configuration",
                self.networks.execution_profile_name(),
                target_profile.execution_profile_name()
            );
        }
        let source_chain_id = fork_identity.source_chain_id;
        self.fork_source_chain_id = Some(source_chain_id);
        self.fork_execution_chain_id = Some(fork_identity.execution_chain_id);
        if fixed_execution_profile.is_none() && !self.has_explicit_network_selection() {
            self.networks = self.networks.with_rpc_profile(target_profile);
            self.inferred_fork_network = Some(target_network);
            self.chain_id_network_base = None;
        }

        let Some(block) = block else {
            if let Ok(latest_block) = provider.get_block_number().await {
                let mut message = format!(
                    "Failed to get block for block number: {fork_block_number}\n\
latest block number: {latest_block}"
                );
                // If the `eth_getBlockByNumber` call succeeds, but returns null instead of
                // the block, and the block number is less than equal the latest block, then
                // the user is forking from a non-archive node with an older block number.
                if fork_block_number <= latest_block {
                    message.push_str(&format!("\n{NON_ARCHIVE_NODE_WARNING}"));
                }
                eyre::bail!("{message}");
            }
            eyre::bail!("failed to get block for block number: {fork_block_number}");
        };

        if let Some(replay) = &fork_transaction_replay {
            let source_header = replay.source_block.header();
            eyre::ensure!(
                block.header.hash == source_header.parent_hash,
                "fork transaction block {} at {} has parent {}, but fetched fork block at {} has \
                 hash {}",
                source_header.hash,
                source_header.number,
                source_header.parent_hash,
                block.header.number,
                block.header.hash
            );
            eyre::ensure!(
                block.header.number.checked_add(1) == Some(source_header.number),
                "fork transaction block {} has number {}, but fetched parent {} has number {}",
                source_header.hash,
                source_header.number,
                block.header.hash,
                block.header.number
            );
        }

        let gas_limit = self.fork_gas_limit_with_override(&block, fork_overrides.gas_limit);
        self.gas_limit = Some(gas_limit);

        // Cache identity must describe the remote fork block, not local execution overrides that
        // can change after mining (for example, the locally advanced base fee).
        let cache_block_env = block_env_from_header(&block.header);

        evm_env.block_env = BlockEnv {
            gas_limit,
            // Preserve configured local overrides while replacing fork-derived block values.
            beneficiary: evm_env.block_env.beneficiary,
            basefee: fork_overrides
                .base_fee
                .or_else(|| block.header.base_fee_per_gas())
                .unwrap_or_default(),
            ..block_env_from_header(&block.header)
        };

        let override_chain_id = self.chain_id;
        let execution_chain_id = override_chain_id.unwrap_or(fork_identity.execution_chain_id);
        if override_chain_id.is_none() {
            // Sign locally produced transactions for the chain ID exposed by the endpoint
            // without turning the inferred value into an explicit execution override.
            self.update_wallet_chain_id(fork_identity.execution_chain_id);
        }
        evm_env.cfg_env.chain_id = execution_chain_id;

        // Resolve the fork block's hardfork without materializing it into `self.hardfork`.
        // That field represents the user's explicit override; keeping inference on the fork
        // config lets a later reset re-resolve timestamp-based activations.
        let effective_network =
            self.networks.resolved_network().unwrap_or(NetworkVariant::Ethereum);
        let endpoint_hardfork = fork_identity
            .hardfork
            .filter(|hardfork| hardfork.namespace() == effective_network.hardfork_namespace());
        let inferred_hardfork = endpoint_hardfork.or_else(|| {
            let timestamp = block.header.timestamp();
            effective_network.historical_hardfork(source_chain_id, timestamp).map(|hardfork| {
                arbitrum::block_hardfork(source_chain_id, timestamp, block.header.mix_hash())
                    .unwrap_or(hardfork)
            })
        });
        let source_protocol_hardfork = fork_identity.hardfork.or_else(|| {
            source_hardfork(effective_network, source_chain_id, block.header.timestamp())
        });
        let source_may_omit_blob_fields = source_protocol_hardfork
            .map_or(self.hardfork.is_some(), |hardfork| SpecId::from(hardfork) < SpecId::CANCUN);
        let fork_hardfork = self.hardfork.or(inferred_hardfork);
        // The genesis schedule describes the local chain, not the forked one.
        let effective_hardfork = fork_hardfork.unwrap_or_else(|| {
            self.networks
                .execution_network()
                .hardfork_at(self.protocol_chain_id(), self.get_genesis_timestamp())
        });
        let effective_spec = SpecId::from(effective_hardfork);
        self.set_cfg_spec(&mut evm_env.cfg_env, effective_hardfork);
        fees.set_execution_rules(
            effective_spec,
            self.networks.base_fee_params(block.header.timestamp()),
            self.networks.is_tempo().then(|| TempoHardfork::from(effective_hardfork)),
        );
        #[cfg(feature = "optimism")]
        if self.networks.is_optimism() {
            fees.set_optimism_base_fee_rules(block.header.extra_data());
        }

        // if not set explicitly we use the base fee of the latest block
        self.base_fee = fork_overrides.base_fee.or_else(|| block.header.base_fee_per_gas());
        if let Some(base_fee) = fork_overrides.base_fee {
            fees.set_base_fee(base_fee);
        } else if let Some(base_fee) = block.header.base_fee_per_gas() {
            // This is the base fee of the current block, but we need the base fee of the next
            // block.
            fees.set_base_fee(base_fee);
            let next_block_base_fee = fees.get_next_block_base_fee_from_header(&block.header);
            fees.set_base_fee(next_block_base_fee);
        } else {
            fees.set_base_fee(self.get_base_fee());
        }

        // Blob rules and fee state belong to the selected fork context even when the target block
        // predates Cancun. Always replace both so a reset cannot retain the previous fork's
        // schedule or excess gas. The source headers' excess blob gas was produced under the source
        // chain's rules, so prefer its public schedule. For chains without one, use the blob params
        // an Anvil endpoint reports: it can be a fork that executes a different hardfork than the
        // blob schedule it inherited, so its hardfork is only a fallback for older versions.
        let source_blob_params =
            source_hardfork(effective_network, source_chain_id, block.header.timestamp())
                .map(get_blob_params_by_hardfork);
        let blob_params = source_blob_params.or(fork_identity.blob_params).unwrap_or_else(|| {
            get_blob_params_by_hardfork(fork_identity.hardfork.unwrap_or(effective_hardfork))
        });
        fees.set_blob_params(blob_params);
        // An Anvil endpoint's reported params can come from a custom genesis blob schedule, so
        // execution takes their per-transaction limit too, until Osaka fixes that limit.
        // Otherwise the spec's default applies.
        evm_env.cfg_env.max_blobs_per_tx = source_blob_params
            .is_none()
            .then_some(fork_identity.blob_params)
            .flatten()
            .filter(|_| effective_spec < SpecId::OSAKA)
            .map(|params| params.max_blobs_per_tx as usize);
        let blob_update_fraction = blob_params.update_fraction as u64;
        let blob_excess_gas = block.header.excess_blob_gas().or_else(|| {
            // Pre-Cancun headers, Polygon Bor headers, Arbitrum Nitro headers, and Scroll l2geth
            // headers omit the blob fields. REVM still requires a valid blob environment when
            // executing with the Cancun spec; zero is the neutral excess-gas value. On Nitro and
            // Scroll this makes `BLOBBASEFEE` return `1` and `BLOBHASH` return zero, although both
            // chains reject these opcodes; matching that requires chain-specific EVM handling.
            (effective_spec >= SpecId::CANCUN
                && (((source_may_omit_blob_fields
                    || matches!(
                        Chain::from_id(source_chain_id).named(),
                        Some(NamedChain::Scroll | NamedChain::ScrollSepolia)
                    ))
                    && block.header.blob_gas_used().is_none())
                    || Chain::from_id(source_chain_id).is_polygon()
                    || Chain::from_id(source_chain_id).is_arbitrum()))
            .then_some(0)
        });
        evm_env.block_env.blob_excess_gas_and_price =
            blob_excess_gas.map(|excess| BlobExcessGasAndPrice::new(excess, blob_update_fraction));
        let next_block_blob_excess_gas = blob_excess_gas.map_or(0, |excess| {
            self.networks.next_block_blob_excess_gas(
                blob_params,
                excess,
                block.header.blob_gas_used().unwrap_or_default(),
                block.header.base_fee_per_gas().unwrap_or_default(),
            )
        });
        fees.set_blob_excess_gas_and_price(BlobExcessGasAndPrice::new(
            next_block_blob_excess_gas,
            blob_update_fraction,
        ));

        // Use the gas price captured in the stable endpoint snapshot.
        self.gas_price = Some(gas_price);
        fees.set_gas_price(gas_price);

        let block_hash = block.header.hash;

        // Apply changes such as difficulty -> prevrandao for the remote source chain.
        apply_chain_and_block_specific_env_changes_for_chain::<AnyNetwork>(
            evm_env,
            &block,
            source_chain_id,
            self.networks,
        );

        for mirror_url in self.fork_urls.iter().skip(1) {
            if !self
                .fork_context_matches(mirror_url, fork_identity, fork_block_number, block_hash)
                .await?
            {
                eyre::bail!(
                    "fork fallback endpoint `{}` does not expose the primary endpoint's execution \
                     and block context",
                    redact_url(mirror_url)
                );
            }
            let provider = self.fork_provider(mirror_url)?;
            let mirror_epoch_length =
                self.fork_tempo_epoch_length(&provider, fork_identity).await?;
            if let Some((expected, actual)) = tempo_epoch_length.zip(mirror_epoch_length)
                && expected != actual
            {
                eyre::bail!(
                    "fork fallback endpoint `{}` reports Tempo epoch length {actual}, expected \
                     {expected}",
                    redact_url(mirror_url)
                );
            }
            tempo_epoch_length = tempo_epoch_length.or(mirror_epoch_length);
        }
        if self.requires_primary_fork_revalidation(fork_identity)
            && !self
                .fork_context_matches(&eth_rpc_url, fork_identity, fork_block_number, block_hash)
                .await?
        {
            eyre::bail!("primary fork endpoint changed while its context was being validated");
        }

        let source_id = self.fork_source_id(&eth_rpc_url);
        let account_fetch_policy = account_fetch_policy_for_source(source_chain_id, target_profile);
        let meta = BlockchainDbMeta::new(cache_block_env, eth_rpc_url.clone())
            .with_fork_identity(block_hash, source_id)
            .with_account_fetch_policy(account_fetch_policy);
        let cache_path =
            self.block_cache_path_for_rpc(source_chain_id, fork_block_number, &eth_rpc_url);
        let block_chain_db = BlockchainDb::new(meta, cache_path);

        let fork_provider = || {
            if self.fork_urls.len() <= 1 {
                return self.fork_provider(&eth_rpc_url);
            }
            self.fork_provider_builder(&eth_rpc_url)
                .build_fallback(self.fork_urls.clone())
                .wrap_err("failed to establish round-robin provider to fork urls")
        };
        // After bootstrap, rebuild the provider with round-robin if multiple URLs are
        // configured. This ensures bootstrap used only the primary endpoint for consistency,
        // while ongoing requests are distributed across all endpoints.
        let provider = if self.fork_urls.len() > 1 {
            let urls = self.fork_urls.iter().map(|url| redact_url(url)).collect::<Vec<_>>();
            debug!(target: "node", ?urls, "using multi-endpoint round-robin provider");
            Arc::new(fork_provider()?)
        } else {
            provider
        };

        // This will spawn the background thread that will use the provider to fetch
        // blockchain data from the other client
        let anchor = ForkBlock::with_rpc_number(
            evm_env.block_env.number.saturating_to(),
            fork_block_number,
            block_hash,
        );
        // Keep the worker's connections on its runtime, independent of foreground RPC requests.
        let backend_provider = fork_provider()?;
        let (backend, handler) = if self.fork_state_by_number {
            SharedBackend::new_with_anchor_by_number(
                backend_provider,
                block_chain_db.clone(),
                anchor,
            )?
        } else {
            SharedBackend::new_with_anchor(backend_provider, block_chain_db.clone(), anchor)?
        };
        if std::iter::once(&eth_rpc_url)
            .chain(&self.fork_urls)
            .all(|url| ProviderBuilder::<AnyNetwork>::new(url).is_http())
        {
            backend.enable_account_batching()?;
        }
        // The handler gets its own thread and runtime: `SharedBackend` reads block the calling
        // thread via `block_in_place`, so under enough concurrent reads they can occupy every
        // thread of the node's runtime and leave none to poll the handler they wait on.
        std::thread::Builder::new().name("fork-backend".into()).spawn(move || {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("failed to build fork backend runtime")
                .block_on(handler)
        })?;

        let config = ClientForkConfig {
            fork_urls: self.fork_urls.clone(),
            block_number: fork_block_number,
            evm_block_number: evm_env.block_env.number.saturating_to(),
            block_hash,
            state_by_number: self.fork_state_by_number,
            transaction_hash: self.fork_choice.and_then(|fc| fc.transaction_hash()),
            provider,
            chain_id: source_chain_id,
            execution_chain_id,
            override_chain_id,
            fork_chain_id: self.fork_chain_id.map(|chain_id| chain_id.to()),
            hardfork: Some(effective_hardfork),
            endpoint_identity: fork_identity,
            state_is_mutable,
            tempo_epoch_length,
            timestamp: block.header.timestamp(),
            timestamp_millis_part: block
                .other
                .get_deserialized::<U64>("timestampMillisPart")
                .and_then(Result::ok)
                .map_or(0, |millis| millis.to()),
            base_fee: block.header.base_fee_per_gas().map(|g| g as u128),
            timeout: self.fork_request_timeout,
            retries: self.fork_request_retries,
            backoff: self.fork_retry_backoff,
            compute_units_per_second: self.compute_units_per_second,
            headers: self.fork_headers.clone(),
            total_difficulty: block.header.total_difficulty.unwrap_or_default(),
            blob_gas_used: block.header.blob_gas_used().map(|g| g as u128),
            blob_excess_gas_and_price: evm_env.block_env.blob_excess_gas_and_price,
        };

        debug!(target: "node", fork_number=config.block_number, fork_hash=%config.block_hash, "set up fork db");

        let mut db = ForkedDatabase::new(
            backend,
            block_chain_db,
            self.prune_history.is_state_history_supported(),
        )
        .with_call_prefetch(self.fork_prefetch);

        // need to insert the forked block's hash
        db.insert_block_hash(U256::from(config.block_number), config.block_hash);

        Ok((db, config, fork_transaction_replay))
    }

    /// we only use the gas limit value of the block if it is non-zero and the block gas
    /// limit is enabled, since there are networks where this is not used and is always
    /// `0x0` which would inevitably result in `OutOfGas` errors as soon as the evm is about to record gas, See also <https://github.com/foundry-rs/foundry/issues/3247>
    fn fork_gas_limit_with_override<B: BlockResponse<Header: BlockHeader>>(
        &self,
        block: &B,
        gas_limit: Option<u64>,
    ) -> u64 {
        if self.disable_block_gas_limit {
            return u64::MAX;
        }
        gas_limit
            .or_else(|| Some(block.header().gas_limit()).filter(|&limit| limit > 0))
            .unwrap_or(u64::MAX)
    }

    /// Restores user-provided gas settings after leaving fork mode.
    pub(crate) const fn restore_fork_overrides(&mut self) {
        if let Some(overrides) = self.fork_overrides {
            self.gas_limit = overrides.gas_limit;
            self.gas_price = overrides.gas_price;
            self.base_fee = overrides.base_fee;
        }
    }

    /// Returns the block gas limit set by `--gas-limit` or `--disable-block-gas-limit`, if any.
    ///
    /// A fork replaces `gas_limit` with the fork block's limit, so the user's value is read from
    /// the fork overrides once a fork was set up.
    pub(crate) fn gas_limit_override(&self) -> Option<u64> {
        if self.disable_block_gas_limit {
            return Some(u64::MAX);
        }
        self.fork_overrides.map_or(self.gas_limit, |overrides| overrides.gas_limit)
    }

    /// Returns the gas limit for a non forked anvil instance
    ///
    /// Checks the config for the `disable_block_gas_limit` flag, then `--gas-limit`, then the
    /// genesis gas limit.
    pub(crate) fn gas_limit(&self) -> u64 {
        if self.disable_block_gas_limit {
            return u64::MAX;
        }

        self.gas_limit
            .or_else(|| self.genesis.as_ref().map(|g| g.gas_limit).filter(|&l| l > 0))
            .unwrap_or_else(|| self.default_gas_limit())
    }

    /// Returns the block gas limit of a non-forked node without `--gas-limit`.
    const fn default_gas_limit(&self) -> u64 {
        if self.networks.is_tempo() { TEMPO_GAS_LIMIT } else { DEFAULT_GAS_LIMIT }
    }
}

pub(crate) const fn tempo_default_base_fee(hardfork: TempoHardfork) -> u64 {
    if hardfork.is_t1() { TEMPO_T1_BASE_FEE } else { TEMPO_T0_BASE_FEE }
}

/// If the fork choice is a block number, simply return it with an empty list of transactions.
/// If the fork choice is a transaction hash, determine the block that the transaction was mined in,
/// and return the block number before the fork block along with all transactions in the fork block
/// that are before (and including) the fork transaction.
async fn derive_block_and_replay(
    fork_choice: &ForkChoice,
    provider: &Arc<RetryProvider>,
) -> eyre::Result<(BlockNumber, Option<ForkTransactionReplay>)> {
    match fork_choice {
        ForkChoice::Block(block_number) => {
            let block_number = *block_number;
            if block_number >= 0 {
                return Ok((block_number as u64, None));
            }
            // subtract from latest block number
            let latest = provider.get_block_number().await?;

            Ok((block_number.saturating_add(latest as i128) as u64, None))
        }
        ForkChoice::Transaction(transaction_hash) => {
            // Determine the block that this transaction was mined in
            let transaction = provider
                .get_transaction_by_hash(transaction_hash.0.into())
                .await?
                .ok_or_else(|| eyre::eyre!("fork transaction {transaction_hash} was not found"))?;
            let transaction_block_number = transaction.block_number().ok_or_else(|| {
                eyre::eyre!("fork transaction {transaction_hash} is not mined (no block number)")
            })?;
            let transaction_block_hash = transaction.block_hash().ok_or_else(|| {
                eyre::eyre!("fork transaction {transaction_hash} is not mined (no block hash)")
            })?;

            // Get the block pertaining to the fork transaction.
            let transaction_block =
                provider.get_block_by_hash(transaction_block_hash).full().await?.ok_or_else(
                    || {
                        eyre::eyre!(
                            "failed to get fork block {transaction_block_hash} for transaction \
                         {transaction_hash}"
                        )
                    },
                )?;
            let replay = validate_fork_transaction_replay(
                *transaction_hash,
                &transaction,
                transaction_block_hash,
                transaction_block_number,
                transaction_block,
            )?;
            Ok((transaction_block_number.saturating_sub(1), Some(replay)))
        }
    }
}

fn validate_fork_transaction_replay(
    transaction_hash: TxHash,
    transaction: &alloy_network::AnyRpcTransaction,
    transaction_block_hash: B256,
    transaction_block_number: BlockNumber,
    source_block: AnyRpcBlock,
) -> eyre::Result<ForkTransactionReplay> {
    let source_hash = source_block.header.hash;
    let source_number = source_block.header.number;

    eyre::ensure!(
        source_hash == transaction_block_hash,
        "fork transaction {transaction_hash} reports block {transaction_block_hash}, but fetched \
         block hash is {source_hash}"
    );
    eyre::ensure!(
        source_number == transaction_block_number,
        "fork transaction {transaction_hash} reports block number {transaction_block_number}, but \
         fetched block {source_hash} has number {source_number}"
    );
    eyre::ensure!(
        source_number > 0,
        "fork transaction {transaction_hash} is in genesis block {source_hash}, which has no parent"
    );

    let transactions = source_block.transactions.as_transactions().ok_or_else(|| {
        eyre::eyre!("fork block {source_hash} at {source_number} did not include full transactions")
    })?;
    let mut matches =
        transactions.iter().enumerate().filter(|(_, tx)| tx.tx_hash() == transaction_hash);
    let target_index = matches.next().map(|(index, _)| index).ok_or_else(|| {
        eyre::eyre!(
            "fork transaction {transaction_hash} is absent from block {source_hash} at \
             {source_number}"
        )
    })?;
    eyre::ensure!(
        matches.next().is_none(),
        "fork transaction {transaction_hash} occurs more than once in block {source_hash} at \
         {source_number}"
    );
    if let Some(reported_index) = transaction.transaction_index() {
        eyre::ensure!(
            reported_index == target_index as u64,
            "fork transaction {transaction_hash} reports index {reported_index}, but occurs at \
             index {target_index} in block {source_hash}"
        );
    }

    Ok(ForkTransactionReplay { source_block, target_index })
}

/// Fork delimiter used to specify which block or transaction to fork from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ForkChoice {
    /// Block number to fork from.
    ///
    /// If negative, the given value is subtracted from the `latest` block number.
    Block(i128),
    /// Transaction hash to fork from.
    Transaction(TxHash),
}

impl ForkChoice {
    /// Returns the block number to fork from
    pub const fn block_number(&self) -> Option<i128> {
        match self {
            Self::Block(block_number) => Some(*block_number),
            Self::Transaction(_) => None,
        }
    }

    /// Returns the transaction hash to fork from
    pub const fn transaction_hash(&self) -> Option<TxHash> {
        match self {
            Self::Block(_) => None,
            Self::Transaction(transaction_hash) => Some(*transaction_hash),
        }
    }
}

/// Convert a transaction hash into a ForkChoice
impl From<TxHash> for ForkChoice {
    fn from(tx_hash: TxHash) -> Self {
        Self::Transaction(tx_hash)
    }
}

/// Convert a decimal block number into a ForkChoice
impl From<u64> for ForkChoice {
    fn from(block: u64) -> Self {
        Self::Block(block as i128)
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PruneStateHistoryConfig {
    pub enabled: bool,
    pub max_memory_history: Option<usize>,
}

impl PruneStateHistoryConfig {
    /// Returns `true` if writing state history is supported
    pub const fn is_state_history_supported(&self) -> bool {
        !self.enabled || matches!(self.max_memory_history, Some(limit) if limit > 0)
    }

    /// Returns true if this setting was enabled.
    pub const fn is_config_enabled(&self) -> bool {
        self.enabled
    }

    pub fn from_args(val: Option<Option<usize>>) -> Self {
        val.map(|max_memory_history| Self {
            enabled: true,
            max_memory_history: max_memory_history.filter(|limit| *limit > 0),
        })
        .unwrap_or_default()
    }
}

/// Can create dev accounts
#[derive(Clone, Debug)]
pub struct AccountGenerator {
    chain_id: u64,
    amount: usize,
    phrase: String,
    derivation_path: Option<String>,
}

impl AccountGenerator {
    pub fn new(amount: usize) -> Self {
        Self {
            chain_id: CHAIN_ID,
            amount,
            phrase: Mnemonic::<English>::new_from_entropy(thread_rng().r#gen::<[u8; 16]>().into())
                .to_phrase()
                .to_string(),
            derivation_path: None,
        }
    }

    #[must_use]
    pub fn phrase(mut self, phrase: impl Into<String>) -> Self {
        self.phrase = phrase.into();
        self
    }

    #[must_use]
    pub fn chain_id(mut self, chain_id: impl Into<u64>) -> Self {
        self.chain_id = chain_id.into();
        self
    }

    #[must_use]
    pub fn derivation_path(mut self, derivation_path: impl Into<String>) -> Self {
        let mut derivation_path = derivation_path.into();
        if !derivation_path.ends_with('/') {
            derivation_path.push('/');
        }
        self.derivation_path = Some(derivation_path);
        self
    }

    fn get_derivation_path(&self) -> &str {
        self.derivation_path.as_deref().unwrap_or("m/44'/60'/0'/0/")
    }
}

impl AccountGenerator {
    pub fn generate(&self) -> eyre::Result<Vec<PrivateKeySigner>> {
        let path = foundry_common::wallet::derive_key_path_checked(self.get_derivation_path(), 0)
            .map_err(|e| eyre::eyre!(e))?;
        if self.amount == 0 {
            return Ok(Vec::new());
        }

        // Alloy drops the final index to derive the shared parent.
        let parent = MnemonicBuilder::<English>::default()
            .phrase(self.phrase.as_str())
            .derivation_path(path)?
            .build_parent_key()?;

        let limit = foundry_common::wallet::BIP32_HARDEN;
        eyre::ensure!(
            self.amount <= limit as usize,
            "BIP32 index {limit} already sets harden bit (must be < {limit})"
        );
        let mut wallets = Vec::with_capacity(self.amount);
        for wallet in parent.into_iter().take(self.amount) {
            wallets.push(wallet?.with_chain_id(Some(self.chain_id)));
        }
        Ok(wallets)
    }
}

/// Returns the path to anvil dir `~/.foundry/anvil`
pub fn anvil_dir() -> Option<PathBuf> {
    Config::foundry_dir().map(|p| p.join("anvil"))
}

/// Returns the root path to anvil's temporary storage `~/.foundry/anvil/`
pub fn anvil_tmp_dir() -> Option<PathBuf> {
    anvil_dir().map(|p| p.join("tmp"))
}

/// Finds the latest appropriate block to fork
///
/// This fetches the "latest" block and checks whether the `Block` is fully populated (`hash` field
/// is present). This prevents edge cases where anvil forks the "latest" block but `eth_getBlockByNumber` still returns a pending block, <https://github.com/foundry-rs/foundry/issues/2036>
async fn find_latest_fork_block<P: Provider<AnyNetwork>>(
    provider: P,
) -> Result<u64, TransportError> {
    let mut num = provider.get_block_number().await?;

    // walk back from the head of the chain, but at most 2 blocks, which should be more than enough
    // leeway
    for _ in 0..2 {
        if let Some(block) = provider.get_block(num.into()).await?
            && !block.header.hash.is_zero()
        {
            break;
        }
        // block not actually finalized, so we try the block before
        num = num.saturating_sub(1)
    }

    Ok(num)
}

/// Writes the Tempo dev accounts with what initialization funded: each stored fee token
/// preference and the TIP-20 amounts minted. Facts initialization did not record are omitted.
fn write_tempo_accounts(
    s: &mut String,
    accounts: &[PrivateKeySigner],
    funding: Option<&TempoFunding>,
) {
    let records = funding.map(|funding| funding.accounts.as_slice()).unwrap_or_default();
    let label = |token: &Address| {
        funding
            .and_then(|funding| funding.symbols.iter().find(|(address, _)| address == token))
            .map_or_else(|| token.to_string(), |(address, symbol)| format!("{symbol} ({address})"))
    };
    for (idx, wallet) in accounts.iter().enumerate() {
        let _ = write!(s, "\n({idx}) {}", wallet.address());
        if let Some((Some(token), _)) = records.get(idx) {
            let _ = write!(s, " (fee token preference: {})", label(token));
        }
    }

    let minted = |minted: &[(Address, U256)]| {
        minted
            .iter()
            .map(|(token, amount)| {
                let amount = alloy_primitives::utils::format_units(*amount, TIP20_DECIMALS)
                    .unwrap_or_else(|_| amount.to_string());
                format!("{amount} {}", label(token))
            })
            .collect::<Vec<_>>()
    };
    if records.iter().all(|(_, tokens)| tokens.is_empty()) {
        return;
    }
    let _ = write!(s, "\n\nTIP-20 Minted At Startup\n==================\n");
    if let Some((_, first)) = records.first()
        && records.len() == accounts.len()
        && records.iter().all(|(_, tokens)| tokens == first)
    {
        let _ = write!(s, "\nEach account:");
        for line in minted(first) {
            let _ = write!(s, "\n  {line}");
        }
    } else {
        for (idx, (_, tokens)) in records.iter().enumerate() {
            if !tokens.is_empty() {
                let _ = write!(s, "\n({idx}) {}", minted(tokens).join(", "));
            }
        }
    }
    let _ = write!(s, "\n\nFund other accounts with `tempo_fundAddress` or `anvil_dealTIP20`.");
}

#[cfg(test)]
mod tests {
    use super::*;
    use foundry_evm_hardforks::latest_active_tempo_hardfork;
    use foundry_test_utils::{assert_data_eq, str};
    use tempo_precompiles::{tip_fee_manager::TipFeeManager, tip20::TIP20Token};

    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;

    #[cfg(feature = "base")]
    use foundry_evm_hardforks::BaseUpgrade;

    #[cfg(feature = "optimism")]
    use foundry_evm_hardforks::OpHardfork;

    #[cfg(feature = "base")]
    #[tokio::test(flavor = "multi_thread")]
    async fn base_chain_inference_uses_native_base_forks() {
        for chain_id in [8453u64, 84532] {
            let (origin_api, origin) = crate::spawn(
                NodeConfig::test()
                    .with_chain_id(Some(chain_id))
                    .with_genesis_timestamp(Some(1_710_374_401u64)),
            )
            .await;
            assert!(origin_api.backend.is_base());
            assert_eq!(origin_api.backend.hardfork(), BaseUpgrade::Ecotone.into());

            let anonymous_url = foundry_test_utils::rpc::spawn_rpc_proxy_rejecting_method_after(
                origin.http_endpoint(),
                "anvil_nodeInfo",
                0,
            )
            .await;
            for endpoint in [origin.http_endpoint(), anonymous_url] {
                let (api, _handle) =
                    crate::spawn(NodeConfig::test().with_eth_rpc_url(Some(endpoint))).await;
                assert!(api.backend.is_base());
                assert_eq!(api.backend.hardfork(), BaseUpgrade::Ecotone.into());
                let fork = api.backend.get_fork().unwrap();
                assert_eq!(
                    fork.config.read().endpoint_identity.network,
                    Some(NetworkVariant::Base)
                );
            }
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn fork_output_redacts_endpoint_credentials() {
        let (_api, source) = crate::spawn(NodeConfig::test()).await;
        let fork_url = source.http_endpoint().replacen("http://", "http://user:password@", 1)
            + "/?api_key=secret";
        let mut config = NodeConfig::test().with_eth_rpc_url(Some(fork_url.clone()));
        let (api, _handle) = crate::spawn(config.clone()).await;
        config.fork_urls.push("https://mirror.example/private-api-key?token=secret".to_string());

        let fork = api.backend.get_fork().unwrap();
        let node_info = api.anvil_node_info().await.unwrap();
        let output = config.as_string(Some(&fork), None);
        let temp = tempfile::tempdir().unwrap();
        let config_out = temp.path().join("config.json");
        config.config_out = Some(config_out.clone());
        config.print(Some(&fork)).unwrap();
        let json = serde_json::from_slice::<Value>(&std::fs::read(config_out).unwrap()).unwrap();

        assert!(output.contains(&redact_url(&fork_url)));
        assert!(output.contains("https://mirror.example/"));
        assert!(!output.contains("user"));
        assert!(!output.contains("password"));
        assert!(!output.contains("private-api-key"));
        assert!(!output.contains("secret"));
        assert_eq!(json["endpoint"], redact_url(&fork_url));
        assert_eq!(node_info.fork_config.fork_url, Some(redact_url(&fork_url)));
        assert!(!json.to_string().contains("password"));
        assert!(!json.to_string().contains("secret"));
    }

    #[test]
    fn fork_source_identity_includes_all_urls_and_headers() {
        let urls = vec!["http://primary".to_string(), "http://fallback".to_string()];
        let headers = vec!["Authorization: secret".to_string()];
        let config = |urls: Vec<String>, headers: Vec<String>| {
            NodeConfig::default().with_fork_urls(urls).with_fork_headers(headers)
        };
        let identity = config(urls.clone(), headers.clone()).fork_source_id(&urls[0]);

        assert_ne!(identity, config(urls[..1].to_vec(), headers.clone()).fork_source_id(&urls[0]));
        assert_ne!(identity, config(urls.clone(), vec![]).fork_source_id(&urls[0]));
        assert_ne!(
            identity,
            config(vec![urls[1].clone(), urls[0].clone()], headers.clone())
                .fork_source_id(&urls[1])
        );

        // A URL switched to over RPC receives no credentials, so it must not share the cache of
        // the same URL configured at startup, with or without headers.
        let other = "http://other".to_string();
        let mut switched = config(urls, headers.clone());
        switched.fork_urls = vec![other.clone()];
        let switched = switched.fork_source_id(&other);
        assert_ne!(switched, config(vec![other.clone()], headers).fork_source_id(&other));
        assert_ne!(switched, config(vec![other.clone()], vec![]).fork_source_id(&other));
    }

    #[test]
    fn test_prune_history() {
        let config = PruneStateHistoryConfig::default();
        assert!(config.is_state_history_supported());
        let config = PruneStateHistoryConfig::from_args(Some(None));
        assert!(!config.is_state_history_supported());
        let config = PruneStateHistoryConfig::from_args(Some(Some(0)));
        assert!(config.is_config_enabled());
        assert!(!config.is_state_history_supported());
        let config = PruneStateHistoryConfig::from_args(Some(Some(10)));
        assert!(config.is_state_history_supported());
    }

    #[test]
    fn fork_cache_path_can_use_source_chain() {
        let rpc_url = "http://localhost:8545";
        let mut config = NodeConfig::test()
            .with_eth_rpc_url(Some(rpc_url.to_string()))
            .with_chain_id(Some(1u64));
        let block = 42;
        config.fork_source_chain_id = Some(143);
        let expected = Config::foundry_block_cache_file(143, block)
            .map(|path| path.with_file_name(format!("storage-{:x}.json", keccak256(rpc_url))));

        assert_eq!(config.block_cache_path(block), expected);
        assert_ne!(
            config.block_cache_path_for_rpc(143, block, rpc_url),
            config.block_cache_path_for_rpc(143, block, "http://localhost:8546")
        );
    }

    #[test]
    fn fork_execution_and_source_chain_ids_remain_distinct() {
        let mut config = NodeConfig::test();
        config.fork_execution_chain_id = Some(1);
        config.fork_source_chain_id = Some(143);

        assert_eq!(config.get_chain_id(), 1);
        assert_eq!(config.protocol_chain_id(), 143);
    }

    #[test]
    fn fork_chain_id_is_only_an_offline_discovery_hint() {
        let mut config = NodeConfig::test()
            .with_chain_id(Some(31_337u64))
            .with_fork_chain_id(Some(U256::from(143)));

        assert_eq!(config.protocol_chain_id(), 31_337);

        config.fork_source_chain_id = Some(143);
        assert_eq!(config.protocol_chain_id(), 143);

        config.fork_source_chain_id = None;
        assert_eq!(config.protocol_chain_id(), 31_337);
    }

    #[test]
    fn fork_endpoint_revalidation_requires_authority_or_fallbacks() {
        let anonymous = ForkEndpointIdentity {
            execution_chain_id: 1,
            source_chain_id: 1,
            network: Some(NetworkVariant::Ethereum),
            network_profile: Some(NetworkConfigs::default()),
            hardfork: None,
            blob_params: None,
            instance_id: None,
            source_fork_block_number: None,
            source_fork_block_hash: None,
        };
        let mut config =
            NodeConfig::test().with_eth_rpc_url(Some("http://localhost:8545".to_string()));

        assert!(!anonymous.is_authoritative());
        assert!(!config.requires_primary_fork_revalidation(anonymous));

        config.fork_urls.push("http://localhost:8546".to_string());
        assert!(config.requires_primary_fork_revalidation(anonymous));
        assert_eq!(
            NodeConfig::fork_urls_requiring_revalidation(&config.fork_urls, anonymous),
            config.fork_urls
        );

        config.fork_urls.pop();
        let authoritative =
            ForkEndpointIdentity { hardfork: Some(EthereumHardfork::Prague.into()), ..anonymous };
        assert!(authoritative.is_authoritative());
        assert!(config.requires_primary_fork_revalidation(authoritative));
        assert_eq!(
            NodeConfig::fork_urls_requiring_revalidation(&config.fork_urls, authoritative),
            config.fork_urls
        );
    }

    #[tokio::test]
    async fn fork_authoritative_identity_keeps_node_info_probe_strict() {
        let (_api, origin) =
            crate::spawn(NodeConfig::test().with_chain_id(Some(NamedChain::Mainnet as u64))).await;
        let fork_url = foundry_test_utils::rpc::spawn_rpc_proxy_rejecting_method_after(
            origin.http_endpoint(),
            "anvil_nodeInfo",
            0,
        )
        .await;
        let expected = ForkEndpointIdentity {
            execution_chain_id: NamedChain::Mainnet as u64,
            source_chain_id: NamedChain::Mainnet as u64,
            network: Some(NetworkVariant::Ethereum),
            network_profile: Some(NetworkConfigs::default()),
            hardfork: Some(EthereumHardfork::Prague.into()),
            blob_params: None,
            instance_id: Some(B256::with_last_byte(1)),
            source_fork_block_number: None,
            source_fork_block_hash: None,
        };

        let error = NodeConfig::test()
            .fork_context_matches(&fork_url, expected, 0, B256::ZERO)
            .await
            .unwrap_err();

        assert!(
            error.to_string().contains("failed to determine network family from fork endpoint"),
            "{error}"
        );
    }

    #[cfg(feature = "optimism")]
    #[test]
    fn set_chain_id_updates_network_config() {
        let mut config = NodeConfig::test();
        config.set_chain_id(Some(10u64));

        assert!(config.networks.is_optimism());
    }

    #[test]
    fn chain_id_network_inference_is_replaceable_and_clearable() {
        let mut config = NodeConfig::test();
        config.set_chain_id(Some(4217u64));
        assert!(config.networks.is_tempo());

        config.set_chain_id(Some(NamedChain::Celo as u64));
        assert!(config.networks.is_celo());
        assert!(!config.networks.is_tempo());

        config.set_chain_id(Some(1u64));
        assert!(!config.networks.has_network_selection());

        config.set_chain_id(Some(4217u64));
        config.set_chain_id(None::<u64>);
        assert!(!config.networks.has_network_selection());
    }

    #[test]
    fn chain_id_preserves_explicit_network_selection() {
        let mut config = NodeConfig::test_tempo();
        config.set_chain_id(Some(NamedChain::Celo as u64));

        assert!(config.networks.is_tempo());
        assert!(!config.networks.is_celo());
    }

    #[test]
    fn get_hardfork_on_tempo_never_returns_non_tempo_variant() {
        // Post-Shanghai timestamp on Ethereum mainnet.
        let shanghai_ts = 1_681_338_455u64;

        let config = NodeConfig::test_tempo()
            .with_chain_id(Some(1u64))
            .with_genesis_timestamp(Some(shanghai_ts));

        assert!(config.networks.is_tempo());
        assert!(matches!(config.get_hardfork(), FoundryHardfork::Tempo(_)));
    }

    #[test]
    fn get_hardfork_on_ethereum_uses_genesis_timestamp() {
        let timestamp = EthereumHardfork::Shanghai.mainnet_activation_timestamp().unwrap();
        let config =
            NodeConfig::test().with_chain_id(Some(1u64)).with_genesis_timestamp(Some(timestamp));

        assert_eq!(config.get_hardfork(), FoundryHardfork::Ethereum(EthereumHardfork::Shanghai));
    }

    #[test]
    #[cfg(feature = "optimism")]
    fn get_hardfork_on_optimism_uses_genesis_timestamp() {
        // OP Mainnet Canyon activation timestamp.
        let timestamp = 1_704_992_401u64;
        let config = NodeConfig::test()
            .with_optimism()
            .with_chain_id(Some(10u64))
            .with_genesis_timestamp(Some(timestamp));

        assert_eq!(config.get_hardfork(), FoundryHardfork::Optimism(OpHardfork::Canyon));
    }

    #[test]
    fn get_hardfork_on_local_tempo_defaults_to_latest_active() {
        let config = NodeConfig::test_tempo();

        assert_eq!(config.get_hardfork(), FoundryHardfork::Tempo(latest_active_tempo_hardfork()));
    }

    #[test]
    #[cfg(feature = "base")]
    fn test_base_config_uses_base_network_and_chain_id() {
        let config = NodeConfig::test_base();

        assert!(config.networks.is_base());
        assert_eq!(config.get_chain_id(), NamedChain::Base as u64);
    }

    #[test]
    #[cfg(feature = "base")]
    fn get_hardfork_on_base_fork_uses_source_chain_timestamp_mapping() {
        let mut config = NodeConfig::test_base()
            .with_chain_id(Some(1u64))
            .with_genesis_timestamp(Some(u64::MAX));
        config.fork_source_chain_id = Some(NamedChain::Base as u64);

        assert_eq!(config.get_chain_id(), 1);
        assert_eq!(config.get_hardfork(), FoundryHardfork::Base(BaseUpgrade::Denim));
    }

    #[test]
    #[cfg(feature = "monad")]
    fn get_hardfork_on_monad_fork_uses_source_chain_timestamp_mapping() {
        let mut config = NodeConfig::test_monad()
            .with_chain_id(Some(1u64))
            .with_genesis_timestamp(Some(1_763_648_999u64));
        config.fork_source_chain_id = Some(143);

        assert_eq!(config.get_chain_id(), 1);
        assert_eq!(
            config.get_hardfork(),
            FoundryHardfork::Monad(foundry_evm_hardforks::MonadHardfork::MonadEight)
        );
    }

    #[test]
    fn account_generator_matches_individual_derivations() {
        let path = "m/44'/60'/1'/1";
        let generator =
            AccountGenerator::new(2).phrase(DEFAULT_MNEMONIC).derivation_path(path).chain_id(1u64);
        let expected = [0, 1].map(|idx| {
            MnemonicBuilder::<English>::default()
                .phrase(DEFAULT_MNEMONIC)
                .derivation_path(format!("{path}/{idx}"))
                .unwrap()
                .build()
                .unwrap()
                .with_chain_id(Some(1))
        });
        assert_eq!(generator.generate().unwrap(), expected);
    }

    #[test]
    fn account_generator_skips_mnemonic_for_zero_accounts() {
        assert!(AccountGenerator::new(0).phrase("invalid").generate().unwrap().is_empty());
    }

    #[test]
    fn account_generator_rejects_harden_bit_overflow_path() {
        let err = AccountGenerator::new(1)
            .phrase("test test test test test test test test test test test junk")
            .derivation_path("m/44'/60'/0'/0/2147483648'")
            .generate()
            .unwrap_err()
            .to_string();
        assert!(err.contains("harden bit"), "{err}");

        assert!(
            AccountGenerator::new(1)
                .phrase("test test test test test test test test test test test junk")
                .derivation_path("m/44'/60'/0'/0")
                .generate()
                .is_ok()
        );
    }

    #[cfg(unix)]
    #[test]
    fn config_out_has_owner_only_permissions() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        let config = NodeConfig::test().set_config_out(Some(path.clone()));

        config.print(None).unwrap();

        let mode = std::fs::metadata(path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }

    #[test]
    fn tempo_consensus_configuration_defaults_and_overrides() {
        let config = NodeConfig::default();
        assert_eq!(config.tempo_epoch_length, None);
        assert_eq!(config.effective_tempo_epoch_length(None), DEFAULT_TEMPO_EPOCH_LENGTH);
        assert_eq!(
            config.effective_tempo_epoch_length(NonZeroU64::new(3)),
            NonZeroU64::new(3).unwrap()
        );
        assert_eq!(config.tempo_consensus_seed(), TempoConsensus::default_seed(DEFAULT_MNEMONIC));
        let mnemonic = "abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon about";
        let config =
            config.with_account_generator(AccountGenerator::new(1).phrase(mnemonic)).unwrap();
        assert_eq!(config.tempo_consensus_seed(), TempoConsensus::default_seed(mnemonic));
        let seed = B256::repeat_byte(7);
        let config = config
            .with_tempo_epoch_length(Some(NonZeroU64::MIN))
            .with_tempo_consensus_seed(Some(seed));
        assert_eq!(config.effective_tempo_epoch_length(NonZeroU64::new(3)), NonZeroU64::MIN);
        assert_eq!(config.tempo_consensus_seed(), seed);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn tempo_banner_reports_startup_funding_from_state() {
        let config = NodeConfig::test_tempo();
        let (api, _handle) = crate::spawn(config.clone()).await;
        let funding = api.backend.tempo_startup_funding().unwrap();
        assert_eq!(funding.accounts.len(), config.genesis_accounts.len());

        // The record matches the state initialization wrote.
        let db = api.backend.get_db().read().await;
        for (wallet, (preference, minted)) in config.genesis_accounts.iter().zip(&funding.accounts)
        {
            let account = wallet.address();
            let slot = TipFeeManager::new().user_tokens[account].slot();
            let stored =
                Address::from_word(db.storage_ref(TIP_FEE_MANAGER_ADDRESS, slot).unwrap().into());
            assert_eq!(*preference, Some(stored));
            assert!(!minted.is_empty());
            for (token, amount) in minted {
                let slot = TIP20Token::from_address_unchecked(*token).balances[account].slot();
                assert_eq!(db.storage_ref(*token, slot).unwrap(), *amount);
            }
        }
        drop(db);

        // The banner shows the record; four accounts cover every default preference.
        let accounts = &config.genesis_accounts[..4];
        let funding = TempoFunding { accounts: funding.accounts[..4].to_vec(), ..funding.clone() };
        let mut output = String::new();
        write_tempo_accounts(&mut output, accounts, Some(&funding));
        assert_data_eq!(
            output,
            str![[r#"

(0) 0xf39Fd6e51aad88F6F4ce6aB8827279cffFb92266 (fee token preference: AlphaUSD (0x20C0000000000000000000000000000000000001))
(1) 0x70997970C51812dc3A010C7d01b50e0d17dc79C8 (fee token preference: BetaUSD (0x20C0000000000000000000000000000000000002))
(2) 0x3C44CdDdB6a900fa2b585dd299e03d12FA4293BC (fee token preference: ThetaUSD (0x20C0000000000000000000000000000000000003))
(3) 0x90F79bf6EB2c4f870365E785982E1f101E93b906 (fee token preference: PathUSD (0x20C0000000000000000000000000000000000000))

TIP-20 Minted At Startup
==================

Each account:
  18446744073709.551615 PathUSD (0x20C0000000000000000000000000000000000000)
  18446744073709.551615 AlphaUSD (0x20C0000000000000000000000000000000000001)
  18446744073709.551615 BetaUSD (0x20C0000000000000000000000000000000000002)
  18446744073709.551615 ThetaUSD (0x20C0000000000000000000000000000000000003)
  18446744073709.551615 OUSD (0x20c0000000000000000000006a37DA5C996874BE)

Fund other accounts with `tempo_fundAddress` or `anvil_dealTIP20`.
"#]]
        );

        // Without a record, as after loading state, accounts are listed without funding facts.
        let mut output = String::new();
        write_tempo_accounts(&mut output, accounts, None);
        assert_data_eq!(
            output,
            str![[r#"

(0) 0xf39Fd6e51aad88F6F4ce6aB8827279cffFb92266
(1) 0x70997970C51812dc3A010C7d01b50e0d17dc79C8
(2) 0x3C44CdDdB6a900fa2b585dd299e03d12FA4293BC
(3) 0x90F79bf6EB2c4f870365E785982E1f101E93b906
"#]]
        );
    }
}
