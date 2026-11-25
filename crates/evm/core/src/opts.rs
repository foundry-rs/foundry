use crate::{
    constants::DEFAULT_CREATE2_DEPLOYER,
    evm::{
        EvmEnv, EvmEnvFor, EvmFactoryFor, FoundryEvmFactory, FoundryEvmNetwork, SpecFor, SpecOf,
        TransactionRequestFor, TypesFor, UNCAPPED_TX_GAS_LIMIT, enforced_tx_gas_limit_cap,
    },
    fork::{CreateFork, Fork},
    utils::{apply_chain_and_block_specific_env_changes_for_chain, block_env_from_header},
};
use alloy_consensus::BlockHeader;
use alloy_eips::BlockNumHash;
use alloy_network::{
    AnyNetwork, BlockResponse, Network, TransactionBuilder, primitives::HeaderResponse,
};
use alloy_primitives::{Address, B256, BlockNumber, Bytes, ChainId, U64, U256};
use alloy_provider::{Provider, RootProvider};
use alloy_rpc_client::RpcClient;
use alloy_rpc_types::{
    BlockNumberOrTag,
    anvil::{Metadata, NodeInfo},
};
use evm2::{EvmFeatures, Version, env::BlockEnv};
use eyre::{OptionExt, WrapErr};
use foundry_common::{
    ALCHEMY_FREE_TIER_CUPS, NON_ARCHIVE_NODE_WARNING,
    provider::{BlockNotFound, ProviderBuilder, is_rpc_method_not_found},
};
use foundry_compilers::artifacts::EvmVersion;
use foundry_config::{Chain, Config, ExecutionSpec, FoundryHardfork, GasLimit, evm_spec_id};
use foundry_evm_networks::{NetworkConfigs, NetworkVariant};
use serde::{Deserialize, Serialize};
use std::{
    fmt::Write,
    sync::{Arc, Once},
};
use url::Url;

/// EVM execution options, including the configured remote fork.
///
/// Fork handling separates two responsibilities. Endpoint discovery identifies and caches the
/// execution family without selecting a block. Exact resolution binds the configured source and
/// selector to a block number, hash, and endpoint context. Forge normally performs discovery
/// before resolution, while callers that already know the network can resolve directly.
///
/// Resolution revalidates the endpoint identity around its remote reads. A cached discovery that
/// found no Anvil identity has nothing to revalidate and is reused instead, so the chain ID and
/// the `anvil_nodeInfo` probe of such an endpoint are requested once, by discovery.
///
/// An implicit `latest` selector remains unchanged in these options; only the returned
/// [`Fork`] is pinned to the exact block observed during resolution.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct EvmOpts {
    /// The EVM environment configuration.
    #[serde(flatten)]
    pub env: Env,

    /// Fetch state over a remote instead of starting from empty state.
    #[serde(rename = "eth_rpc_url")]
    pub fork_url: Option<String>,

    /// Pins the block number for the state fork.
    pub fork_block_number: Option<u64>,

    /// Fetch fork state by block number for RPCs that cannot serve it by hash.
    #[serde(default)]
    pub fork_state_by_number: bool,

    /// The number of retries.
    pub fork_retries: Option<u32>,

    /// Initial retry backoff.
    pub fork_retry_backoff: Option<u64>,

    /// Headers to use with `fork_url`
    pub fork_headers: Option<Vec<String>>,

    /// JWT secret to use with the configured RPC endpoint.
    #[serde(rename = "eth_rpc_jwt")]
    pub rpc_jwt: Option<String>,

    /// Headers to use with the configured RPC endpoint.
    #[serde(rename = "eth_rpc_headers")]
    pub rpc_headers: Option<Vec<String>>,

    /// Request timeout to use with the configured RPC endpoint.
    #[serde(rename = "eth_rpc_timeout")]
    pub rpc_timeout: Option<u64>,

    /// Whether to accept invalid certificates from the configured RPC endpoint.
    #[serde(default, rename = "eth_rpc_accept_invalid_certs")]
    pub rpc_accept_invalid_certs: bool,

    /// Whether to disable automatic proxy detection for the configured RPC endpoint.
    #[serde(default, rename = "eth_rpc_no_proxy")]
    pub rpc_no_proxy: bool,

    /// The available compute units per second.
    ///
    /// See also <https://docs.alchemy.com/reference/compute-units#what-are-cups-compute-units-per-second>
    pub compute_units_per_second: Option<u64>,

    /// Disables RPC rate limiting entirely.
    pub no_rpc_rate_limit: bool,

    /// Disables storage caching entirely.
    pub no_storage_caching: bool,

    /// Disables parent-block BAL cache prewarming for transaction-hash forks.
    #[serde(default)]
    pub no_fork_bal: bool,

    /// Prefetches remote fork state before the EVM reads it, see `Config::fork_prefetch`.
    #[serde(default)]
    pub fork_prefetch: bool,

    /// The initial balance of each deployed test contract.
    pub initial_balance: U256,

    /// Whether the test runner should apply the selected network's default balance.
    #[serde(skip)]
    pub initial_balance_is_default: bool,

    /// Optional warning shared by all tests in a run that set a nonzero native balance.
    #[serde(skip)]
    pub deal_warning: Option<(&'static str, Arc<Once>)>,

    /// Fail tests that retain a successful call, creation or self-destruct with nonzero native
    /// value.
    #[serde(skip)]
    pub deny_native_value: bool,

    /// The address which will be executing all tests.
    pub sender: Address,

    /// Enables the FFI cheatcode.
    pub ffi: bool,

    /// Makes every cheatcode that opens a network connection fail. Only callers set it; config
    /// cannot.
    #[serde(skip)]
    pub no_network: bool,

    /// Use the create 2 factory in all cases including tests and non-broadcasting scripts.
    pub always_use_create_2_factory: bool,

    /// Verbosity mode of EVM output as number of occurrences.
    pub verbosity: u8,

    /// The memory limit per EVM execution in bytes.
    /// If this limit is exceeded, a `MemoryLimitOOG` result is thrown.
    pub memory_limit: u64,

    /// Whether to enable isolation of calls.
    pub isolate: bool,

    /// Whether to disable block gas limit checks.
    pub disable_block_gas_limit: bool,

    /// Whether to enable tx gas limit checks as imposed by Osaka (EIP-7825) and
    /// Amsterdam (EIP-8037).
    pub enable_tx_gas_limit: bool,

    #[serde(flatten)]
    /// Networks with enabled features.
    pub networks: NetworkConfigs,

    /// The CREATE2 deployer's address.
    pub create2_deployer: Address,

    /// Most recently discovered endpoint identity, cached for network dispatch and revalidation.
    ///
    /// An identity without Anvil metadata also stands in for later identity snapshots of the same
    /// endpoint.
    #[serde(skip)]
    pub fork_endpoint: Option<ForkEndpointIdentity>,

    /// Endpoint identity promoted to an invariant that later discovery must match.
    #[serde(skip)]
    pub expected_fork_endpoint: Option<ForkEndpointIdentity>,

    /// Whether the active network selection was inferred from the fork endpoint.
    #[serde(skip)]
    pub fork_network_is_inferred: bool,

    /// Whether `env.chain_id` was inferred from the fork endpoint.
    #[serde(skip)]
    pub fork_chain_id_is_inferred: bool,

    /// Whether `fork_block_number` was pinned from the fork endpoint's latest block.
    #[serde(skip)]
    pub fork_block_number_is_inferred: bool,
}

/// A snapshot of the execution and upstream-source identity exposed by an RPC endpoint.
///
/// This identity is independent of the block selector Forge resolves. In particular,
/// `source_fork_block_*` describes the upstream block from which an Anvil endpoint was itself
/// forked; the target block selected for local execution belongs to [`Fork`]. Equality
/// detects observable endpoint identity changes, including Anvil instance resets, and
/// execution-profile changes between related RPC reads.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ForkEndpointIdentity {
    /// RPC URL from which this identity was discovered.
    ///
    /// Request headers and JWT credentials are bound separately by [`Fork`].
    pub endpoint: String,
    /// Chain ID exposed through `eth_chainId`.
    pub execution_chain_id: ChainId,
    /// Underlying source chain ID, when the endpoint is itself a fork.
    pub source_chain_id: ChainId,
    /// EVM family exposed by the endpoint.
    pub network: NetworkVariant,
    /// Complete execution profile exposed by the endpoint.
    pub network_profile: NetworkConfigs,
    /// Raw hardfork name reported by an Anvil endpoint.
    pub reported_hardfork: Option<String>,
    /// Parsed hardfork exposed by an Anvil endpoint, when recognized.
    pub hardfork: Option<FoundryHardfork>,
    /// Anvil instance identifier used to detect resets during multi-call discovery.
    pub instance_id: Option<B256>,
    /// Block number from which an Anvil endpoint was forked.
    pub source_fork_block_number: Option<BlockNumber>,
    /// Block hash from which an Anvil endpoint was forked.
    pub source_fork_block_hash: Option<B256>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum EndpointHardforkPolicy {
    /// Permit an unrecognized hardfork during early network-family discovery.
    Optional,
    /// Require a recognized hardfork before constructing an execution environment.
    Required,
}

/// Best-effort Anvil detection that becomes strict after positive identification.
///
/// Before the first successful `anvil_nodeInfo` response, any probe failure means that the
/// optional capability is unavailable. Mandatory standard RPC reads still expose endpoint-wide
/// failures. Once a response or cached endpoint identity identifies Anvil, every later probe
/// failure is returned so it cannot hide an endpoint reset or execution-profile change.
///
/// The probe is not repeated for an endpoint whose cached discovery found no Anvil identity, see
/// [`EvmOpts::discovered_non_anvil_chain_id`].
#[derive(Clone, Copy, Debug, Default)]
struct AnvilNodeInfoProbe {
    identified: bool,
}

impl AnvilNodeInfoProbe {
    const fn new(identified: bool) -> Self {
        Self { identified }
    }

    async fn request<N: Network, P: Provider<N>>(
        &mut self,
        provider: &P,
    ) -> eyre::Result<Option<NodeInfo>> {
        match provider.raw_request::<_, NodeInfo>("anvil_nodeInfo".into(), ()).await {
            Ok(node_info) => {
                self.identified = true;
                Ok(Some(node_info))
            }
            Err(_) if !self.identified => Ok(None),
            Err(error) => Err(error).wrap_err("failed to determine network family from endpoint"),
        }
    }
}

fn endpoint_hardfork(
    network: NetworkVariant,
    hardfork: &str,
    policy: EndpointHardforkPolicy,
) -> eyre::Result<Option<FoundryHardfork>> {
    match network.parse_hardfork(hardfork) {
        Ok(hardfork) => Ok(Some(hardfork)),
        Err(_) if policy == EndpointHardforkPolicy::Optional => Ok(None),
        Err(error) => Err(eyre::Report::msg(error)).wrap_err_with(|| {
            format!("unsupported hardfork `{hardfork}` reported for `{network}`")
        }),
    }
}

/// Endpoint identity paired with the remote block number backing a fork.
///
/// [`Fork`] adds the exact block hash and configured RPC source. The remote
/// `block_number` may differ from a remapped EVM block number on L2s, and the source chain ID
/// remains distinct from a configured `CHAINID` opcode override.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, serde::Serialize)]
pub struct ForkContext {
    /// Chain ID exposed through `eth_chainId`.
    pub execution_chain_id: ChainId,
    /// Underlying source chain ID.
    pub source_chain_id: ChainId,
    /// Execution network exposed by the endpoint.
    pub network: NetworkVariant,
    /// Complete execution profile exposed by the endpoint.
    pub network_profile: NetworkConfigs,
    /// Actual block number fetched from the fork endpoint.
    pub block_number: BlockNumber,
    /// Exact hardfork reported by the fork endpoint, when available.
    pub hardfork: Option<FoundryHardfork>,
    /// Anvil instance identifier, when exposed by the endpoint.
    pub instance_id: Option<B256>,
    /// Block number from which the endpoint itself was forked.
    pub source_fork_block_number: Option<BlockNumber>,
    /// Block hash from which the endpoint itself was forked.
    pub source_fork_block_hash: Option<B256>,
}

impl ForkContext {
    /// Returns whether this block context belongs to `identity`.
    pub fn matches_identity(self, identity: &ForkEndpointIdentity) -> bool {
        self.execution_chain_id == identity.execution_chain_id
            && self.source_chain_id == identity.source_chain_id
            && self.network == identity.network
            && self.network_profile == identity.network_profile
            && self.hardfork == identity.hardfork
            && self.instance_id == identity.instance_id
            && self.source_fork_block_number == identity.source_fork_block_number
            && self.source_fork_block_hash == identity.source_fork_block_hash
    }

    /// Returns whether two block contexts belong to the same endpoint identity.
    pub(crate) fn has_same_endpoint_identity(self, other: Self) -> bool {
        self.execution_chain_id == other.execution_chain_id
            && self.source_chain_id == other.source_chain_id
            && self.network == other.network
            && self.network_profile == other.network_profile
            && self.hardfork == other.hardfork
            && self.instance_id == other.instance_id
            && self.source_fork_block_number == other.source_fork_block_number
            && self.source_fork_block_hash == other.source_fork_block_hash
    }

    /// Returns whether two contexts can reuse a backend pinned by block number.
    pub fn has_same_backend_target(self, other: Self) -> bool {
        self.has_same_endpoint_identity(other) && self.block_number == other.block_number
    }
}

impl Default for EvmOpts {
    fn default() -> Self {
        Self {
            env: Env::default(),
            fork_url: None,
            fork_block_number: None,
            fork_state_by_number: false,
            fork_retries: None,
            fork_retry_backoff: None,
            fork_headers: None,
            rpc_jwt: None,
            rpc_headers: None,
            rpc_timeout: None,
            rpc_accept_invalid_certs: false,
            rpc_no_proxy: false,
            compute_units_per_second: None,
            no_rpc_rate_limit: false,
            no_storage_caching: false,
            no_fork_bal: false,
            fork_prefetch: false,
            initial_balance: U256::default(),
            initial_balance_is_default: false,
            deal_warning: None,
            deny_native_value: false,
            sender: Address::default(),
            ffi: false,
            no_network: false,
            always_use_create_2_factory: false,
            verbosity: 0,
            memory_limit: 0,
            isolate: false,
            disable_block_gas_limit: false,
            enable_tx_gas_limit: false,
            networks: NetworkConfigs::default(),
            create2_deployer: DEFAULT_CREATE2_DEPLOYER,
            fork_endpoint: None,
            expected_fork_endpoint: None,
            fork_network_is_inferred: false,
            fork_chain_id_is_inferred: false,
            fork_block_number_is_inferred: false,
        }
    }
}

impl EvmOpts {
    /// Clears state derived from a fork endpoint while preserving explicit configuration.
    fn clear_endpoint_derived_fork_state(&mut self) {
        if self.fork_block_number_is_inferred {
            self.fork_block_number = None;
            self.fork_block_number_is_inferred = false;
        }
        self.fork_endpoint = None;
        self.expected_fork_endpoint = None;
        if self.fork_network_is_inferred {
            self.networks = self.networks.with_rpc_profile(NetworkConfigs::default());
            self.fork_network_is_inferred = false;
        }
        if self.fork_chain_id_is_inferred {
            self.env.chain_id = None;
            self.fork_chain_id_is_inferred = false;
        }
    }

    /// Selects a new fork URL and clears endpoint-derived state from the previous source.
    pub fn set_fork_url(&mut self, fork_url: String) {
        if self.fork_url.as_ref() == Some(&fork_url) {
            return;
        }
        self.fork_url = Some(fork_url);
        self.clear_endpoint_derived_fork_state();
    }

    /// Invalidates endpoint-derived state when the effective RPC source changed since `fork` was
    /// resolved.
    ///
    /// The effective source consists of the URL, active headers, and JWT. Explicit block, network,
    /// and chain-ID selections are retained so the new source is resolved under the same user
    /// configuration.
    pub fn invalidate_fork_endpoint_if_source_changed(&mut self, fork: &Fork) -> bool {
        let matches = self.fork_url.as_deref().is_some_and(|fork_url| {
            fork.matches_source(fork_url, self.fork_source_headers(), self.rpc_jwt.as_deref())
        });
        if matches {
            return false;
        }
        self.clear_endpoint_derived_fork_state();
        true
    }

    /// Applies an explicit network override, replacing any endpoint-inferred selection.
    pub fn set_explicit_network(&mut self, network: NetworkVariant) {
        self.networks = network.into();
        self.fork_network_is_inferred = false;
    }

    /// Requires subsequent local fork construction to use this exact endpoint identity.
    pub fn expect_fork_endpoint(
        &mut self,
        identity: ForkEndpointIdentity,
        network_is_inferred: bool,
    ) {
        self.fork_endpoint = Some(identity.clone());
        self.expected_fork_endpoint = Some(identity);
        self.fork_network_is_inferred = network_is_inferred;
    }

    fn ensure_expected_fork_endpoint(&self, identity: &ForkEndpointIdentity) -> eyre::Result<()> {
        if let Some(expected) = &self.expected_fork_endpoint
            && expected != identity
        {
            eyre::bail!(
                "fork endpoint {} changed after its execution context was selected",
                fork_endpoint_description(&identity.endpoint)
            );
        }
        Ok(())
    }

    /// Rejects an inferred network whose endpoint now reports a different execution profile.
    fn ensure_inferred_execution_profile(
        &self,
        identity: &ForkEndpointIdentity,
    ) -> eyre::Result<()> {
        eyre::ensure!(
            !self.fork_network_is_inferred
                || self.networks.has_same_execution_profile(&identity.network_profile),
            "fork endpoint {} changed execution profile from `{}` to `{}`; rebuild the EVM for \
             the new network",
            fork_endpoint_description(&identity.endpoint),
            self.networks.execution_profile_name(),
            identity.network_profile.execution_profile_name()
        );
        Ok(())
    }

    pub(crate) fn chain_id_override(&self) -> Option<ChainId> {
        (!self.fork_chain_id_is_inferred).then_some(self.env.chain_id).flatten()
    }

    fn endpoint_network_fallback(&self) -> NetworkConfigs {
        if self.networks.has_network_selection() && !self.fork_network_is_inferred {
            self.networks
        } else {
            NetworkConfigs::default()
        }
    }

    fn anvil_node_info_probe(&self) -> AnvilNodeInfoProbe {
        let endpoint = self.fork_url.as_deref();
        let identified = [self.fork_endpoint.as_ref(), self.expected_fork_endpoint.as_ref()]
            .into_iter()
            .flatten()
            .any(|identity| {
                Some(identity.endpoint.as_str()) == endpoint && identity.reported_hardfork.is_some()
            });
        AnvilNodeInfoProbe::new(identified)
    }

    /// Returns the chain ID of the configured endpoint if its cached discovery found no Anvil
    /// identity.
    ///
    /// Without Anvil node info the identity is derived from the chain ID alone: there is no
    /// instance, hardfork, or upstream fork that a reset could change between two reads. Later
    /// snapshots of the same endpoint therefore reuse the discovered chain ID instead of
    /// requesting `eth_chainId` and probing `anvil_nodeInfo` again. An endpoint that
    /// `node_info_probe` or a cached identity identifies as Anvil is never reused and keeps its
    /// strict revalidation.
    fn discovered_non_anvil_chain_id(
        &self,
        node_info_probe: AnvilNodeInfoProbe,
    ) -> Option<ChainId> {
        if node_info_probe.identified {
            return None;
        }
        let endpoint = self.fork_url.as_deref()?;
        self.fork_endpoint
            .as_ref()
            .filter(|identity| identity.endpoint == endpoint)
            .map(|identity| identity.execution_chain_id)
    }

    pub(crate) fn fork_source_headers(&self) -> Option<&[String]> {
        self.fork_headers.as_deref().or(self.rpc_headers.as_deref())
    }

    #[cfg(test)]
    fn test_fork(&self, fork_url: &str, block: BlockNumHash, context: ForkContext) -> Fork {
        let mut fork = Fork::test(
            fork_url,
            self.fork_source_headers(),
            self.rpc_jwt.as_deref(),
            self.fork_block_number,
            block,
            context,
        );
        fork.state_by_number = self.fork_state_by_number;
        fork
    }

    /// Converts an implicit `latest` selector into a block-number selector in place.
    ///
    /// This only reads the endpoint's current block number; it does not resolve a block hash or
    /// endpoint identity and is therefore not a reorg-safe fork snapshot. Create a
    /// [`Backend`](crate::backend::Backend) when preflight and execution must share an exact
    /// identity.
    pub async fn pin_fork_block(&mut self) -> eyre::Result<Option<BlockNumber>> {
        if self.fork_block_number.is_none()
            && let Some(fork_url) = &self.fork_url
        {
            self.fork_block_number = Some(
                self.fork_provider_with_url::<AnyNetwork>(fork_url)?.get_block_number().await?,
            );
            self.fork_block_number_is_inferred = true;
        }
        Ok(self.fork_block_number)
    }

    /// Resolves the configured fork source and selector to an exact snapshot without changing
    /// `self`.
    ///
    /// Endpoint identity is read before and after the target block and the operation is retried if
    /// it changes. The result binds the configured RPC source, configured selector, exact block
    /// number and hash, and [`ForkContext`]. When the selector is implicit `latest`, only the
    /// returned [`Fork`] is pinned.
    pub(crate) async fn prepare_fork(&self) -> eyre::Result<Option<Fork>> {
        let Some(fork_url) = &self.fork_url else { return Ok(None) };
        let client = self.fork_rpc_client(fork_url)?;
        let provider = RootProvider::<AnyNetwork>::new(client.clone());
        let target = match self.fork_block_number {
            Some(block_number) => BlockNumberOrTag::Number(block_number),
            None => BlockNumberOrTag::Latest,
        };
        let mut node_info_probe = self.anvil_node_info_probe();
        let (block, _, context) =
            self.resolve_fork_block_with_context(&provider, target, &mut node_info_probe).await?;
        Ok(Some(Fork::new(self, client, block, context)))
    }

    /// Returns whether the configured CREATE2 deployer existed at the resolved fork block.
    pub(crate) async fn can_use_create2_deployer_at(
        &self,
        fork: Option<&Fork>,
    ) -> eyre::Result<bool> {
        let Some(_) = &self.fork_url else {
            eyre::ensure!(fork.is_none(), "resolved fork provided without a configured fork");
            return Ok(self.create2_deployer == DEFAULT_CREATE2_DEPLOYER);
        };
        let fork = fork.ok_or_else(|| eyre::eyre!("fork must be resolved"))?;
        let provider = self.provider_for_fork::<AnyNetwork>(fork)?;
        self.check_fork_endpoint(&provider, fork).await?;
        let code: Bytes = provider
            .raw_request("eth_getCode".into(), (self.create2_deployer, fork.state_block_id()))
            .await?;
        let available = !code.is_empty();
        self.check_fork_endpoint(&provider, fork).await?;
        Ok(available)
    }

    /// Returns a provider configured for an already resolved fork.
    pub(crate) fn provider_for_fork<N: Network>(
        &self,
        fork: &Fork,
    ) -> eyre::Result<RootProvider<N>> {
        eyre::ensure!(
            fork.matches_request(self),
            "resolved fork does not match the configured source and selector"
        );
        Ok(fork.provider())
    }

    pub(crate) async fn check_fork_endpoint<N: Network, P: Provider<N>>(
        &self,
        provider: &P,
        fork: &Fork,
    ) -> eyre::Result<()> {
        let mut node_info_probe = self.anvil_node_info_probe();
        node_info_probe.identified |= fork.context().hardfork.is_some();
        let identity = self
            .resolve_fork_endpoint_once(
                provider,
                &mut node_info_probe,
                EndpointHardforkPolicy::Required,
            )
            .await?;
        self.ensure_expected_fork_endpoint(&identity)?;
        self.ensure_inferred_execution_profile(&identity)?;
        eyre::ensure!(
            fork.context().matches_identity(&identity),
            "fork endpoint {} changed after its block and execution context were resolved",
            fork_endpoint_description(self.fork_url.as_deref().unwrap_or_default())
        );
        Ok(())
    }

    /// Returns an account nonce at the exact block and endpoint identity of `fork`.
    pub(crate) async fn transaction_count_at_fork(
        &self,
        account: Address,
        fork: &Fork,
    ) -> eyre::Result<u64> {
        let provider = self.provider_for_fork::<AnyNetwork>(fork)?;
        self.check_fork_endpoint(&provider, fork).await?;
        let nonce: U64 = provider
            .raw_request("eth_getTransactionCount".into(), (account, fork.state_block_id()))
            .await?;
        self.check_fork_endpoint(&provider, fork).await?;
        Ok(nonce.to())
    }

    /// Returns a `RootProvider` for the given fork URL configured with options in `self` and
    /// annotated `Network` type.
    pub fn fork_provider_with_url<N: Network>(
        &self,
        fork_url: &str,
    ) -> eyre::Result<RootProvider<N>> {
        Ok(RootProvider::new(self.fork_rpc_client(fork_url)?))
    }

    pub(crate) fn fork_rpc_client(&self, fork_url: &str) -> eyre::Result<RpcClient> {
        let mut builder = ProviderBuilder::<AnyNetwork>::new(fork_url)
            .maybe_max_retry(self.fork_retries)
            .maybe_initial_backoff(self.fork_retry_backoff)
            .maybe_headers(self.fork_headers.clone().or_else(|| self.rpc_headers.clone()))
            .compute_units_per_second(self.get_compute_units_per_second())
            .accept_invalid_certs(self.rpc_accept_invalid_certs)
            .no_proxy(self.rpc_no_proxy);
        if let Some(jwt) = &self.rpc_jwt {
            builder = builder.jwt(jwt);
        }
        if let Some(timeout) = self.rpc_timeout {
            builder = builder.timeout(std::time::Duration::from_secs(timeout));
        }
        builder.build_client()
    }

    /// Discovers and caches the network configuration and endpoint identity for a fork.
    ///
    /// This is the dispatch phase of fork setup: explicit network selections are preserved, while
    /// inferred chain and network settings are applied when no override exists. The method does not
    /// resolve or pin a fork block; block resolution happens during backend creation or through
    /// [`Self::env_with_fork_context`]. Repeated calls only inspect the endpoint again as
    /// described by [`Self::fork_endpoint_identity`].
    pub async fn infer_network_from_fork(&mut self) -> eyre::Result<()> {
        let previous_identity = self.fork_endpoint.clone();
        let Some(fork_url) = self.fork_url.clone() else {
            self.fork_endpoint = None;
            self.expected_fork_endpoint = None;
            if self.fork_network_is_inferred {
                self.networks = self.networks.with_rpc_profile(NetworkConfigs::default());
                self.fork_network_is_inferred = false;
            }
            if self.fork_chain_id_is_inferred {
                self.env.chain_id = None;
                self.fork_chain_id_is_inferred = false;
            }
            if self.fork_block_number_is_inferred {
                self.fork_block_number = None;
                self.fork_block_number_is_inferred = false;
            }
            return Ok(());
        };
        let explicit_network =
            self.networks.has_network_selection() && !self.fork_network_is_inferred;
        let identity = self.fork_endpoint_identity().await?;
        self.ensure_expected_fork_endpoint(&identity)?;
        if self.fork_network_is_inferred
            && previous_identity.as_ref().is_some_and(|previous| {
                previous.endpoint == fork_url
                    && previous.network_profile != identity.network_profile
            })
        {
            eyre::bail!(
                "fork endpoint {} changed execution profile from `{}` to `{}`; rebuild \
                 the EVM for the new network",
                fork_endpoint_description(&fork_url),
                self.networks.execution_profile_name(),
                identity.network_profile.execution_profile_name()
            );
        }

        if self.env.chain_id.is_none() || self.fork_chain_id_is_inferred {
            self.env.chain_id = Some(identity.execution_chain_id);
            self.fork_chain_id_is_inferred = true;
        }
        if !explicit_network {
            self.networks = self.networks.with_rpc_profile(identity.network_profile);
            self.fork_network_is_inferred = true;
        }
        debug_assert_eq!(identity.endpoint, fork_url);
        self.fork_endpoint = Some(identity);
        Ok(())
    }

    /// Discovers a stable identity snapshot without selecting a fork block.
    ///
    /// Each attempt reads `eth_chainId` and the optional Anvil identity methods before and after,
    /// and returns only when both snapshots agree. Before Anvil is positively identified, a failed
    /// `anvil_nodeInfo` probe is treated as absence of optional Anvil identity information: the
    /// identity then depends on the chain ID alone and is returned from the first snapshot without
    /// a confirming one. Later probe failures are strict. This method does not mutate or cache the
    /// returned identity in `self`.
    pub async fn discover_fork_endpoint(&self) -> eyre::Result<ForkEndpointIdentity> {
        let fork_url = self.fork_url.as_deref().ok_or_eyre("fork URL is not configured")?;
        let provider = self.fork_provider_with_url::<AnyNetwork>(fork_url)?;
        let unknown_fallback = self.endpoint_network_fallback();
        let mut node_info_probe = self.anvil_node_info_probe();
        for _ in 0..3 {
            let before_chain_id = provider
                .get_chain_id()
                .await
                .wrap_err("failed to retrieve chain ID from fork endpoint")?;
            let Some(before_node_info) = node_info_probe.request(&provider).await? else {
                return Self::non_anvil_fork_endpoint_identity(
                    fork_url,
                    before_chain_id,
                    Some(unknown_fallback),
                );
            };
            let before = Self::resolve_fork_endpoint_identity(
                &provider,
                fork_url,
                before_chain_id,
                Some(before_node_info),
                Some(unknown_fallback),
                EndpointHardforkPolicy::Optional,
            )
            .await?;
            let after_chain_id = provider
                .get_chain_id()
                .await
                .wrap_err("failed to confirm chain ID from fork endpoint")?;
            let after_node_info = node_info_probe.request(&provider).await?;
            let after = Self::resolve_fork_endpoint_identity(
                &provider,
                fork_url,
                after_chain_id,
                after_node_info,
                Some(unknown_fallback),
                EndpointHardforkPolicy::Optional,
            )
            .await?;
            if before_chain_id == after_chain_id && before == after {
                return Ok(before);
            }
        }
        eyre::bail!(
            "fork endpoint {} changed while its identity was being resolved",
            fork_endpoint_description(fork_url)
        );
    }

    /// Reuses `execution_chain_id`, discovered by an earlier fork of the configured endpoint that
    /// found no Anvil node info, as this fork's cached identity.
    ///
    /// Identity checks of this fork then send no requests, as described by
    /// [`Self::discovered_non_anvil_chain_id`]. An identity that is already cached or expected is
    /// kept.
    pub(crate) fn reuse_non_anvil_endpoint(&mut self, execution_chain_id: ChainId) {
        if self.fork_endpoint.is_some() || self.expected_fork_endpoint.is_some() {
            return;
        }
        let Some(endpoint) = self.fork_url.as_deref() else { return };
        self.fork_endpoint = Self::non_anvil_fork_endpoint_identity(
            endpoint,
            execution_chain_id,
            Some(self.endpoint_network_fallback()),
        )
        .ok();
    }

    /// Returns the identity of the configured fork endpoint, inspecting it only when necessary.
    ///
    /// A cached discovery that found no Anvil identity is returned without new requests. Anvil
    /// endpoints and endpoints without a cached discovery are inspected through
    /// [`Self::discover_fork_endpoint`], so a reset or execution-profile change of an Anvil
    /// endpoint is still observed.
    pub async fn fork_endpoint_identity(&self) -> eyre::Result<ForkEndpointIdentity> {
        let fork_url = self.fork_url.as_deref().ok_or_eyre("fork URL is not configured")?;
        if let Some(execution_chain_id) =
            self.discovered_non_anvil_chain_id(self.anvil_node_info_probe())
        {
            return Self::non_anvil_fork_endpoint_identity(
                fork_url,
                execution_chain_id,
                Some(self.endpoint_network_fallback()),
            );
        }
        self.discover_fork_endpoint().await
    }

    /// Reads one endpoint identity snapshot without performing a stability check.
    ///
    /// The shared node-info probe starts permissive for endpoints that do not expose Anvil methods
    /// and becomes strict after Anvil is identified. Callers either bracket mutable remote reads
    /// with two snapshots or use this helper to revalidate an already resolved fork. No request is
    /// sent for an endpoint whose cached discovery found no Anvil identity.
    async fn resolve_fork_endpoint_once<N: Network, P: Provider<N>>(
        &self,
        provider: &P,
        node_info_probe: &mut AnvilNodeInfoProbe,
        hardfork_policy: EndpointHardforkPolicy,
    ) -> eyre::Result<ForkEndpointIdentity> {
        let fork_url = self.fork_url.as_deref().ok_or_eyre("fork URL is not configured")?;
        if let Some(execution_chain_id) = self.discovered_non_anvil_chain_id(*node_info_probe) {
            return Self::non_anvil_fork_endpoint_identity(
                fork_url,
                execution_chain_id,
                Some(self.endpoint_network_fallback()),
            );
        }
        let cached_anvil = self.fork_endpoint.as_ref().is_some_and(|identity| {
            identity.endpoint == fork_url && identity.reported_hardfork.is_some()
        });
        let (node_info, execution_chain_id) = if cached_anvil {
            // The cached identity makes the probe strict, so it returns node info or an error.
            let node_info = node_info_probe
                .request(provider)
                .await?
                .ok_or_eyre("cached Anvil fork endpoint returned no node info")?;
            let chain_id = node_info.environment.chain_id;
            (Some(node_info), chain_id)
        } else {
            // Neither answer depends on the other, so both requests share one round trip. A probe
            // error still wins over a chain ID error, so only the probe stops the pair early.
            let chain_id = async { eyre::Ok(provider.get_chain_id().await) };
            let (node_info, chain_id) =
                tokio::try_join!(node_info_probe.request(provider), chain_id)?;
            (node_info, chain_id.wrap_err("failed to retrieve chain ID from fork endpoint")?)
        };
        Self::resolve_fork_endpoint_identity(
            provider,
            fork_url,
            execution_chain_id,
            node_info,
            Some(self.endpoint_network_fallback()),
            hardfork_policy,
        )
        .await
    }

    /// Builds an identity from one observed chain ID and optional Anvil node-info response.
    ///
    /// Anvil metadata is consulted only after node info has positively identified the endpoint.
    async fn resolve_fork_endpoint_identity<N: Network, P: Provider<N>>(
        provider: &P,
        endpoint: &str,
        execution_chain_id: ChainId,
        node_info: Option<NodeInfo>,
        unknown_fallback: Option<NetworkConfigs>,
        hardfork_policy: EndpointHardforkPolicy,
    ) -> eyre::Result<ForkEndpointIdentity> {
        match node_info {
            Some(node_info) => {
                let (
                    source_chain_id,
                    instance_id,
                    source_fork_block_number,
                    source_fork_block_hash,
                ) = match provider.raw_request::<_, Metadata>("anvil_metadata".into(), ()).await {
                    Ok(metadata) => {
                        let forked_network = metadata.forked_network;
                        (
                            forked_network.map(|fork| fork.chain_id).unwrap_or(execution_chain_id),
                            Some(metadata.instance_id),
                            forked_network.map(|fork| fork.fork_block_number),
                            forked_network.map(|fork| fork.fork_block_hash),
                        )
                    }
                    Err(error) if is_rpc_method_not_found(&error) => {
                        (execution_chain_id, None, None, None)
                    }
                    Err(error) => {
                        return Err(error)
                            .wrap_err("failed to retrieve Anvil fork source identity");
                    }
                };
                let identity_chain_id =
                    if node_info.network.is_some() { execution_chain_id } else { source_chain_id };
                let network_profile = NetworkConfigs::from_rpc_identity_profile_with_fallback(
                    identity_chain_id,
                    Some(node_info.network.as_deref()),
                    unknown_fallback,
                )
                .map_err(eyre::Report::msg)?
                .ok_or_else(|| {
                    eyre::eyre!("Anvil metadata did not identify an execution profile")
                })?;
                let network = network_profile.execution_network();
                let hardfork = endpoint_hardfork(network, &node_info.hard_fork, hardfork_policy)?;

                Ok(ForkEndpointIdentity {
                    endpoint: endpoint.to_string(),
                    execution_chain_id,
                    source_chain_id,
                    network,
                    network_profile,
                    reported_hardfork: Some(node_info.hard_fork),
                    hardfork,
                    instance_id,
                    source_fork_block_number,
                    source_fork_block_hash,
                })
            }
            None => Self::non_anvil_fork_endpoint_identity(
                endpoint,
                execution_chain_id,
                unknown_fallback,
            ),
        }
    }

    /// Builds the identity of an endpoint that exposes no Anvil node info from its chain ID.
    fn non_anvil_fork_endpoint_identity(
        endpoint: &str,
        execution_chain_id: ChainId,
        unknown_fallback: Option<NetworkConfigs>,
    ) -> eyre::Result<ForkEndpointIdentity> {
        let network_profile = NetworkConfigs::from_rpc_identity_profile_with_fallback(
            execution_chain_id,
            None,
            unknown_fallback,
        )
        .map_err(eyre::Report::msg)?
        .ok_or_else(|| {
            eyre::eyre!(
                "cannot determine network family for unknown chain ID \
                 {execution_chain_id}: the fork endpoint does not expose `anvil_nodeInfo`"
            )
        })?;
        Ok(ForkEndpointIdentity {
            endpoint: endpoint.to_string(),
            execution_chain_id,
            source_chain_id: execution_chain_id,
            network: network_profile.execution_network(),
            network_profile,
            reported_hardfork: None,
            hardfork: None,
            instance_id: None,
            source_fork_block_number: None,
            source_fork_block_hash: None,
        })
    }

    /// Returns standalone execution environments and the remote source context, if any.
    ///
    /// The environment carries the network's default spec; resolve the execution spec with
    /// [`resolve_execution_spec`]. The request holds the transaction defaults: sender, gas price,
    /// gas limit and, when forking, the chain ID.
    ///
    /// Execution workflows with a backend use its selected block through `Backend::env`.
    pub async fn env_with_fork_context<FEN: FoundryEvmNetwork>(
        &self,
    ) -> eyre::Result<(EvmEnvFor<FEN>, TransactionRequestFor<FEN>, Option<ForkContext>)> {
        let Some(fork_url) = &self.fork_url else {
            return Ok((self.local_evm_env::<FEN>(), self.local_tx_request::<FEN>(), None));
        };
        let provider = self.fork_provider_with_url::<AnyNetwork>(fork_url)?;
        let target = self.fork_block_number.map_or(BlockNumberOrTag::Latest, Into::into);
        let mut node_info_probe = self.anvil_node_info_probe();
        for _ in 0..3 {
            let (block, _, context) = self
                .resolve_fork_block_with_context(&provider, target, &mut node_info_probe)
                .await?;
            let gas_price =
                option_try_or_else(self.env.gas_price.map(|value| value as u128), async || {
                    provider.get_gas_price().await
                })
                .await?;
            let identity = self
                .resolve_fork_endpoint_once(
                    &provider,
                    &mut node_info_probe,
                    EndpointHardforkPolicy::Required,
                )
                .await?;
            self.ensure_expected_fork_endpoint(&identity)?;
            if context.matches_identity(&identity) {
                let chain_id = self.chain_id_override().unwrap_or(context.execution_chain_id);
                let env = self.fork_env_from_block::<FEN, AnyNetwork>(
                    chain_id,
                    context.source_chain_id,
                    &block,
                );
                let tx = self.fork_tx_request::<FEN>(gas_price, chain_id);
                return Ok((env, tx, Some(context)));
            }
        }
        eyre::bail!(
            "fork endpoint {} changed while its EVM and transaction environments were being \
             resolved",
            fork_endpoint_description(fork_url)
        );
    }

    /// Returns the EVM environment and transaction defaults at an already resolved fork.
    pub(crate) async fn env_at_fork<FEN: FoundryEvmNetwork>(
        &self,
        fork: Option<&Fork>,
    ) -> eyre::Result<(EvmEnvFor<FEN>, TransactionRequestFor<FEN>)> {
        let Some(_) = &self.fork_url else {
            eyre::ensure!(fork.is_none(), "resolved fork provided without a configured fork");
            return Ok((self.local_evm_env::<FEN>(), self.local_tx_request::<FEN>()));
        };
        let fork = fork.ok_or_else(|| eyre::eyre!("fork must be resolved"))?;
        let provider = self.provider_for_fork::<AnyNetwork>(fork)?;
        self.check_fork_endpoint(&provider, fork).await?;
        let context = fork.context();
        let chain_id = self.chain_id_override().unwrap_or(context.execution_chain_id);
        let env = self.fork_env_from_block::<FEN, AnyNetwork>(
            chain_id,
            context.source_chain_id,
            &fork.block,
        );
        let gas_price =
            option_try_or_else(self.env.gas_price.map(|value| value as u128), async || {
                provider.get_gas_price().await
            })
            .await?;
        self.check_fork_endpoint(&provider, fork).await?;
        Ok((env, self.fork_tx_request::<FEN>(gas_price, chain_id)))
    }

    fn fork_env_error_context(&self) -> String {
        let mut message = "could not instantiate forked environment".to_string();
        if let Some(fork_url) = self.fork_url.as_deref()
            && let Ok(url) = Url::parse(fork_url)
            && let Some(host) = url.host()
        {
            write!(message, " with provider {host}").unwrap();
        }
        message
    }

    async fn resolve_fork_block_with_context<N: Network, P: Provider<N>>(
        &self,
        provider: &P,
        target: BlockNumberOrTag,
        node_info_probe: &mut AnvilNodeInfoProbe,
    ) -> eyre::Result<(N::BlockResponse, BlockNumHash, ForkContext)> {
        let endpoint = self.fork_url.as_deref().unwrap_or_default();
        let mut stable = None;
        for _ in 0..3 {
            let before = self
                .resolve_fork_endpoint_once(
                    provider,
                    node_info_probe,
                    EndpointHardforkPolicy::Required,
                )
                .await
                .wrap_err_with(|| self.fork_env_error_context())?;
            let block = provider
                .get_block_by_number(target)
                .await
                .wrap_err_with(|| self.fork_env_error_context())?;
            let after = self
                .resolve_fork_endpoint_once(
                    provider,
                    node_info_probe,
                    EndpointHardforkPolicy::Required,
                )
                .await
                .wrap_err_with(|| self.fork_env_error_context())?;
            if before == after {
                stable = Some((before, block));
                break;
            }
        }
        let (identity, block) = stable.ok_or_else(|| {
            eyre::eyre!(
                "fork endpoint {} changed while its block and execution context were being \
                 resolved",
                fork_endpoint_description(endpoint)
            )
        })?;
        self.ensure_expected_fork_endpoint(&identity)?;
        self.ensure_inferred_execution_profile(&identity)?;

        let Some(block) = block else {
            let block_number_message = match target {
                BlockNumberOrTag::Number(block_number) => {
                    format!("block number: {block_number}")
                }
                block_number => format!("{block_number} block"),
            };
            let latest_message = if let Ok(latest_block) = provider.get_block_number().await {
                if let Some(block_number) = self.fork_block_number
                    && block_number <= latest_block
                {
                    error!("{NON_ARCHIVE_NODE_WARNING}");
                }
                format!("; latest block number: {latest_block}")
            } else {
                Default::default()
            };
            return Err(BlockNotFound(format!(
                "failed to get {block_number_message}{latest_message}"
            ))
            .into());
        };
        let actual = BlockNumHash::new(block.header().number(), block.header().hash());

        let context = ForkContext {
            execution_chain_id: identity.execution_chain_id,
            source_chain_id: identity.source_chain_id,
            network: identity.network,
            network_profile: identity.network_profile,
            block_number: actual.number,
            hardfork: identity.hardfork,
            instance_id: identity.instance_id,
            source_fork_block_number: identity.source_fork_block_number,
            source_fork_block_hash: identity.source_fork_block_hash,
        };
        Ok((block, actual, context))
    }

    /// Returns the environment of a fork at `block`, with the network's default spec.
    pub(crate) fn fork_env_from_block<FEN: FoundryEvmNetwork, N: Network>(
        &self,
        chain_id: ChainId,
        source_chain_id: ChainId,
        block: &N::BlockResponse,
    ) -> EvmEnvFor<FEN> {
        let spec = SpecFor::<FEN>::default();
        let mut evm_env = EvmEnv::new(
            spec,
            self.version(EvmFactoryFor::<FEN>::default().version(spec, chain_id)),
            block_env_from_header::<TypesFor<FEN>>(block.header()),
        );
        apply_chain_and_block_specific_env_changes_for_chain::<N, _>(
            &mut evm_env,
            block,
            source_chain_id,
            self.networks,
        );
        evm_env
    }

    /// Returns the environment configured with only local settings, with the network's default
    /// spec.
    pub fn local_evm_env<FEN: FoundryEvmNetwork>(&self) -> EvmEnvFor<FEN> {
        let spec = SpecFor::<FEN>::default();
        let chain_id = self.env.chain_id.unwrap_or(foundry_common::DEV_CHAIN_ID);
        let block = BlockEnv::<TypesFor<FEN>> {
            number: self.env.block_number,
            beneficiary: self.env.block_coinbase,
            timestamp: self.env.block_timestamp,
            difficulty: U256::from(self.env.block_difficulty),
            prevrandao: self.env.block_prevrandao.into(),
            basefee: U256::from(self.env.block_base_fee_per_gas),
            gas_limit: U256::from(self.gas_limit()),
            ..Default::default()
        };
        EvmEnv::new(
            spec,
            self.version(EvmFactoryFor::<FEN>::default().version(spec, chain_id)),
            block,
        )
    }

    /// Returns the transaction defaults with gas price and chain ID from a stable fork snapshot.
    fn fork_tx_request<FEN: FoundryEvmNetwork>(
        &self,
        gas_price: u128,
        chain_id: ChainId,
    ) -> TransactionRequestFor<FEN> {
        let mut tx = TransactionRequestFor::<FEN>::default();
        tx.set_from(self.sender);
        tx.set_chain_id(chain_id);
        tx.set_gas_price(gas_price);
        tx.set_gas_limit(self.gas_limit());
        tx
    }

    /// Returns the transaction defaults configured from local settings only.
    pub fn local_tx_request<FEN: FoundryEvmNetwork>(&self) -> TransactionRequestFor<FEN> {
        let mut tx = TransactionRequestFor::<FEN>::default();
        tx.set_from(self.sender);
        tx.set_gas_price(self.env.gas_price.unwrap_or_default().into());
        tx.set_gas_limit(self.gas_limit());
        tx
    }

    /// Applies Foundry's execution policy to a network's default runtime `version`.
    pub fn version(&self, mut version: Version) -> Version {
        version.memory_limit = self.memory_limit;
        version.max_code_size = self.env.code_size_limit.unwrap_or(usize::MAX);
        version.max_initcode_size = version.max_code_size.saturating_mul(2);
        // EIP-3607 rejects transactions from senders with deployed code.
        // If EIP-3607 is enabled it can cause issues during fuzz/invariant tests if the caller
        // is a contract. So we disable the check by default.
        version.features.remove(EvmFeatures::EIP3607 | EvmFeatures::NONCE_CHECK);
        version.features.set(EvmFeatures::BLOCK_GAS_LIMIT_CHECK, !self.disable_block_gas_limit);
        // By default do not enforce transaction gas limits imposed by Osaka (EIP-7825) and
        // Amsterdam (EIP-8037).
        // Users can opt-in to enable these limits by setting `enable_tx_gas_limit` to true.
        if self.enable_tx_gas_limit {
            version.tx_gas_limit_cap = enforced_tx_gas_limit_cap(&version);
        } else {
            version.tx_gas_limit_cap = u64::MAX;
            version.tx_total_gas_cap = u64::MAX;
        }
        version
    }

    /// Helper function that returns the [CreateFork] to use, if any.
    ///
    /// storage caching for the [CreateFork] will be enabled if
    ///   - `fork_url` is present
    ///   - `fork_block_number` is present
    ///   - `StorageCachingConfig` allows the `fork_url` + source chain ID pair
    ///   - storage is allowed (`no_storage_caching = false`)
    ///
    /// If all these criteria are met, then storage caching is enabled and storage info will be
    /// written to `<Config::foundry_cache_dir()>/<str(chainid)>/<block>/storage-<source>.json`,
    /// one file per endpoint.
    ///
    /// for `mainnet` and `--fork-block-number 14435000` on mac the corresponding storage cache will
    /// be at `~/.foundry/cache/mainnet/14435000/storage-<source>.json`.
    /// `fork_block_number` is the actual block number to pin the fork to. This must be the
    /// real chain block number, not a remapped value. On some L2s (e.g., Arbitrum)
    /// `block_env.number` is remapped to the L1 block number, so callers must pass the
    /// block number in the context returned by [`EvmOpts::env_with_fork_context`] instead.
    ///
    /// RPC storage caching uses the source chain ID of the discovered fork endpoint. Discover the
    /// endpoint first, for example with [`EvmOpts::infer_network_from_fork`]. Without it,
    /// `chain_id` decides caching.
    pub fn get_fork(
        &self,
        config: &Config,
        chain_id: u64,
        fork_block_number: Option<BlockNumber>,
    ) -> Option<CreateFork> {
        let url = self.fork_url.clone()?;
        let source_chain_id =
            self.fork_endpoint.as_ref().map_or(chain_id, |identity| identity.source_chain_id);
        let enable_caching = config.enable_caching(&url, source_chain_id);

        // A supplied RPC block number is part of this creation request.
        let mut evm_opts = self.clone();
        if evm_opts.fork_block_number.is_none() {
            evm_opts.fork_block_number = fork_block_number;
            evm_opts.fork_block_number_is_inferred = fork_block_number.is_some();
        }

        Some(CreateFork {
            url,
            enable_caching,
            cache_dir: config.rpc_storage_caching.path.clone(),
            evm_opts,
        })
    }

    /// Returns the gas limit to use
    pub fn gas_limit(&self) -> u64 {
        let gas_limit = self.env.block_gas_limit.unwrap_or(self.env.gas_limit).0;
        // Keep a "max" gas limit valid under specs without a cap when caps are enforced.
        if self.enable_tx_gas_limit { gas_limit.min(UNCAPPED_TX_GAS_LIMIT) } else { gas_limit }
    }

    /// Returns the available compute units per second, which will be
    /// - u64::MAX, if `no_rpc_rate_limit` if set (as rate limiting is disabled)
    /// - the assigned compute units, if `compute_units_per_second` is set
    /// - ALCHEMY_FREE_TIER_CUPS (330) otherwise
    const fn get_compute_units_per_second(&self) -> u64 {
        if self.no_rpc_rate_limit {
            u64::MAX
        } else if let Some(cups) = self.compute_units_per_second {
            cups
        } else {
            ALCHEMY_FREE_TIER_CUPS
        }
    }

    /// Returns the chain ID from the RPC, if any.
    pub async fn get_remote_chain_id(&self) -> Option<Chain> {
        if let Some(url) = &self.fork_url
            && let Ok(provider) = self.fork_provider_with_url::<AnyNetwork>(url)
        {
            trace!(?url, "retrieving chain via eth_chainId");

            if let Ok(id) = provider.get_chain_id().await {
                return Some(Chain::from(id));
            }
        }

        None
    }
}

/// Describes how an execution spec should use a source chain's hardfork schedule.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExecutionSpecContext {
    /// Local execution without a fork.
    Local,
    /// Local execution backed by a fork.
    Fork {
        /// Underlying source chain ID.
        source_chain_id: ChainId,
        /// Exact hardfork reported by the endpoint.
        endpoint_hardfork: Option<FoundryHardfork>,
    },
    /// Local script execution backed by a fork whose transactions are sent to the source chain.
    Script {
        /// Underlying source chain ID.
        source_chain_id: ChainId,
        /// Exact hardfork reported by the endpoint.
        endpoint_hardfork: Option<FoundryHardfork>,
    },
    /// Historical execution whose semantics must match the source block.
    Historical {
        /// Underlying source chain ID.
        source_chain_id: ChainId,
        /// Exact hardfork reported by the endpoint.
        endpoint_hardfork: Option<FoundryHardfork>,
    },
}

impl ExecutionSpecContext {
    /// Returns a local fork execution context.
    pub const fn fork(
        source_chain_id: ChainId,
        endpoint_hardfork: Option<FoundryHardfork>,
    ) -> Self {
        Self::Fork { source_chain_id, endpoint_hardfork }
    }

    /// Returns the context for an optional local fork source.
    pub const fn local_or_fork(
        source_chain_id: Option<ChainId>,
        endpoint_hardfork: Option<FoundryHardfork>,
    ) -> Self {
        if let Some(source_chain_id) = source_chain_id {
            Self::Fork { source_chain_id, endpoint_hardfork }
        } else {
            Self::Local
        }
    }

    /// Returns the context for script execution with an optional fork source.
    pub const fn local_or_script(
        source_chain_id: Option<ChainId>,
        endpoint_hardfork: Option<FoundryHardfork>,
    ) -> Self {
        if let Some(source_chain_id) = source_chain_id {
            Self::Script { source_chain_id, endpoint_hardfork }
        } else {
            Self::Local
        }
    }

    /// Returns a historical execution context.
    pub const fn historical(
        source_chain_id: ChainId,
        endpoint_hardfork: Option<FoundryHardfork>,
    ) -> Self {
        Self::Historical { source_chain_id, endpoint_hardfork }
    }

    fn hardfork<SPEC: ExecutionSpec>(
        self,
        timestamp: u64,
        configured: SPEC,
    ) -> Option<FoundryHardfork> {
        match self {
            Self::Local => None,
            Self::Fork { source_chain_id, endpoint_hardfork } => {
                SPEC::fork_hardfork(source_chain_id, timestamp, endpoint_hardfork)
            }
            Self::Script { source_chain_id, endpoint_hardfork } => SPEC::script_fork_hardfork(
                source_chain_id,
                timestamp,
                endpoint_hardfork,
                configured,
            ),
            Self::Historical { source_chain_id, endpoint_hardfork } => endpoint_hardfork
                .filter(|&hardfork| SPEC::from_foundry_hardfork(hardfork).is_some())
                .or_else(|| SPEC::historical_hardfork(source_chain_id, timestamp)),
        }
    }
}

/// Resolves and applies the execution spec for an EVM environment.
///
/// A direct caller override takes precedence over a configured namespaced hardfork, followed by
/// exact endpoint metadata and the hardfork selected from the source schedule. Local Ethereum
/// forks retain Foundry's configured EVM version unless a script's source chain is ahead of it,
/// namespaced local networks follow their source identity, and historical execution always
/// follows the source block's identity.
///
/// Changing the spec keeps Foundry's execution policy (see
/// [`FoundryEvmFactory::env_with_spec`]).
///
/// Returns the exact namespaced hardfork, when applicable, so execution and trace decoding can use
/// the same hardfork.
pub fn resolve_execution_spec<F: FoundryEvmFactory>(
    evm_version: EvmVersion,
    configured_hardfork: Option<FoundryHardfork>,
    evm_env: &mut EvmEnv<F::Types>,
    context: ExecutionSpecContext,
    explicit_spec: Option<SpecOf<F>>,
) -> Option<FoundryHardfork> {
    let configured_spec = evm_spec_id::<SpecOf<F>>(evm_version);
    let (spec, hardfork) = if let Some(spec) = explicit_spec {
        (spec, spec.reported_hardfork())
    } else if let Some((hardfork, spec)) = configured_hardfork
        .filter(|&hardfork| SpecOf::<F>::from_foundry_hardfork(hardfork).is_some())
        .or_else(|| context.hardfork(evm_env.block.timestamp.saturating_to(), configured_spec))
        .and_then(|hardfork| {
            SpecOf::<F>::from_foundry_hardfork(hardfork).map(|spec| (hardfork, spec))
        })
    {
        (spec, Some(hardfork))
    } else {
        (configured_spec, configured_spec.reported_hardfork())
    };
    *evm_env = F::default().env_with_spec(*evm_env, spec);
    hardfork
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Env {
    /// The block gas limit.
    pub gas_limit: GasLimit,

    /// The `CHAINID` opcode value.
    pub chain_id: Option<u64>,

    /// the tx.gasprice value during EVM execution
    ///
    /// This is an Option, so we can determine in fork mode whether to use the config's gas price
    /// (if set by user) or the remote client's gas price.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gas_price: Option<u64>,

    /// the base fee in a block
    pub block_base_fee_per_gas: u64,

    /// the tx.origin value during EVM execution
    pub tx_origin: Address,

    /// the block.coinbase value during EVM execution
    pub block_coinbase: Address,

    /// the block.timestamp value during EVM execution
    #[serde(
        deserialize_with = "foundry_config::deserialize_u64_to_u256",
        serialize_with = "foundry_config::serialize_u64_or_u256"
    )]
    pub block_timestamp: U256,

    /// the block.number value during EVM execution"
    #[serde(
        deserialize_with = "foundry_config::deserialize_u64_to_u256",
        serialize_with = "foundry_config::serialize_u64_or_u256"
    )]
    pub block_number: U256,

    /// the block.difficulty value during EVM execution
    pub block_difficulty: u64,

    /// Previous block beacon chain random value. Before merge this field is used for mix_hash
    pub block_prevrandao: B256,

    /// the block.gaslimit value during EVM execution
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub block_gas_limit: Option<GasLimit>,

    /// EIP-170: Contract code size limit in bytes. Useful to increase this because of tests.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code_size_limit: Option<usize>,
}

fn fork_endpoint_description(endpoint: &str) -> String {
    Url::parse(endpoint)
        .ok()
        .and_then(|url| url.host_str().map(|host| format!("provider {host}")))
        .unwrap_or_else(|| "configured provider".to_string())
}

async fn option_try_or_else<T, E>(
    option: Option<T>,
    f: impl AsyncFnOnce() -> Result<T, E>,
) -> Result<T, E> {
    if let Some(value) = option { Ok(value) } else { f().await }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::evm::EthEvmNetwork;
    use alloy_chains::NamedChain;
    use alloy_eips::eip7825::MAX_TX_GAS_LIMIT_OSAKA;
    use alloy_primitives::bytes;
    use alloy_rpc_types::TransactionRequest;
    use alloy_serde::WithOtherFields;
    use evm2::SpecId;
    use foundry_evm_hardforks::EthereumHardfork;
    use foundry_test_utils::rpc::{
        spawn_rpc_proxy_internal_error_after, spawn_rpc_proxy_method_not_found_before,
        spawn_rpc_proxy_recording_method, spawn_rpc_proxy_rejecting_method_after,
    };

    #[cfg(feature = "base")]
    use foundry_evm_hardforks::BaseUpgrade;

    #[cfg(feature = "monad")]
    use crate::evm::MonadEvmNetwork;
    #[cfg(feature = "optimism")]
    use crate::evm::OpEvmNetwork;
    #[cfg(feature = "optimism")]
    use op_evm2::OpSpecId;

    fn resolved_context(block_number: BlockNumber) -> ForkContext {
        ForkContext {
            execution_chain_id: 1,
            source_chain_id: 1,
            network: NetworkVariant::Ethereum,
            network_profile: NetworkConfigs::default(),
            block_number,
            hardfork: None,
            instance_id: None,
            source_fork_block_number: None,
            source_fork_block_hash: None,
        }
    }

    #[test]
    fn fork_endpoint_description_redacts_credentials_and_paths() {
        let endpoint = "https://user:secret@example.com/v2/private-api-key?token=another-secret";
        let description = fork_endpoint_description(endpoint);

        assert_eq!(description, "provider example.com");
        assert!(!description.contains("secret"));
        assert!(!description.contains("private-api-key"));
    }

    #[test]
    fn endpoint_network_fallback_preserves_explicit_selection() {
        let default = EvmOpts::default().endpoint_network_fallback();
        assert!(!default.has_network_selection());

        let explicit = EvmOpts { networks: NetworkConfigs::with_ethereum(), ..Default::default() }
            .endpoint_network_fallback();
        assert!(explicit.has_network_selection());
        assert_eq!(explicit.execution_network(), NetworkVariant::Ethereum);
    }

    #[test]
    fn backend_target_matches_number_pinned_fork_identity() {
        let context = ForkContext {
            execution_chain_id: 1,
            source_chain_id: 1,
            network: NetworkVariant::Ethereum,
            network_profile: NetworkConfigs::default(),
            block_number: 10,
            hardfork: None,
            instance_id: None,
            source_fork_block_number: None,
            source_fork_block_hash: None,
        };

        let mut different_number = context;
        different_number.block_number += 1;
        assert!(!context.has_same_backend_target(different_number));

        let mut different_profile = context;
        different_profile.network_profile = NetworkConfigs::with_celo();
        assert!(!context.has_same_backend_target(different_profile));

        let mut different_hardfork = context;
        different_hardfork.hardfork =
            Some(FoundryHardfork::Ethereum(foundry_evm_hardforks::EthereumHardfork::Prague));
        assert!(!context.has_same_backend_target(different_hardfork));

        let mut different_instance = context;
        different_instance.instance_id = Some(B256::with_last_byte(3));
        assert!(!context.has_same_backend_target(different_instance));
    }

    #[tokio::test]
    async fn expected_fork_endpoint_requires_exact_identity() {
        let identity = ForkEndpointIdentity {
            endpoint: "http://localhost:8545".to_string(),
            execution_chain_id: 1,
            source_chain_id: 1,
            network: NetworkVariant::Ethereum,
            network_profile: NetworkConfigs::default(),
            reported_hardfork: Some("Prague".to_string()),
            hardfork: Some(FoundryHardfork::Ethereum(
                foundry_evm_hardforks::EthereumHardfork::Prague,
            )),
            instance_id: Some(B256::with_last_byte(1)),
            source_fork_block_number: None,
            source_fork_block_hash: None,
        };
        let mut evm_opts = EvmOpts::default();
        evm_opts.expect_fork_endpoint(identity.clone(), true);

        assert!(evm_opts.ensure_expected_fork_endpoint(&identity).is_ok());
        assert_eq!(evm_opts.fork_endpoint, Some(identity.clone()));
        assert_eq!(evm_opts.expected_fork_endpoint, Some(identity.clone()));
        assert!(evm_opts.fork_network_is_inferred);

        let mut changed_instance = identity.clone();
        changed_instance.instance_id = Some(B256::with_last_byte(2));
        assert!(evm_opts.ensure_expected_fork_endpoint(&changed_instance).is_err());

        let mut changed_unknown_hardfork = identity;
        changed_unknown_hardfork.reported_hardfork = Some("Future".to_string());
        changed_unknown_hardfork.hardfork = None;
        assert!(evm_opts.ensure_expected_fork_endpoint(&changed_unknown_hardfork).is_err());

        evm_opts.infer_network_from_fork().await.unwrap();
        assert_eq!(evm_opts.fork_endpoint, None);
        assert_eq!(evm_opts.expected_fork_endpoint, None);
    }

    #[test]
    fn fork_expected_anvil_identity_seeds_strict_node_info_probe() {
        let authoritative = ForkEndpointIdentity {
            endpoint: "http://localhost:8545".to_string(),
            execution_chain_id: 1,
            source_chain_id: 1,
            network: NetworkVariant::Ethereum,
            network_profile: NetworkConfigs::default(),
            reported_hardfork: Some("Prague".to_string()),
            hardfork: Some(FoundryHardfork::Ethereum(
                foundry_evm_hardforks::EthereumHardfork::Prague,
            )),
            instance_id: Some(B256::with_last_byte(1)),
            source_fork_block_number: None,
            source_fork_block_hash: None,
        };
        let mut anonymous = authoritative.clone();
        anonymous.reported_hardfork = None;
        anonymous.hardfork = None;
        anonymous.instance_id = None;
        let mut evm_opts = EvmOpts {
            fork_url: Some(authoritative.endpoint.clone()),
            fork_endpoint: Some(anonymous),
            expected_fork_endpoint: Some(authoritative),
            ..Default::default()
        };

        assert!(evm_opts.anvil_node_info_probe().identified);

        evm_opts.fork_url = Some("http://localhost:9545".to_string());
        assert!(!evm_opts.anvil_node_info_probe().identified);
    }

    #[test]
    fn selecting_new_fork_url_clears_only_endpoint_derived_state() {
        let identity = ForkEndpointIdentity {
            endpoint: "http://localhost:8545".to_string(),
            execution_chain_id: 42,
            source_chain_id: 42,
            network: NetworkVariant::Ethereum,
            network_profile: NetworkConfigs::with_celo(),
            reported_hardfork: None,
            hardfork: None,
            instance_id: None,
            source_fork_block_number: None,
            source_fork_block_hash: None,
        };
        let mut inferred = EvmOpts {
            fork_url: Some(identity.endpoint.clone()),
            fork_block_number: Some(123),
            fork_endpoint: Some(identity.clone()),
            expected_fork_endpoint: Some(identity.clone()),
            networks: identity.network_profile,
            fork_network_is_inferred: true,
            fork_chain_id_is_inferred: true,
            fork_block_number_is_inferred: true,
            ..Default::default()
        };
        inferred.env.chain_id = Some(identity.execution_chain_id);

        inferred.set_fork_url("http://localhost:9545".to_string());

        assert_eq!(inferred.fork_url.as_deref(), Some("http://localhost:9545"));
        assert_eq!(inferred.fork_block_number, None);
        assert_eq!(inferred.fork_endpoint, None);
        assert_eq!(inferred.expected_fork_endpoint, None);
        assert_eq!(inferred.networks, NetworkConfigs::default());
        assert_eq!(inferred.env.chain_id, None);
        assert!(!inferred.fork_network_is_inferred);
        assert!(!inferred.fork_chain_id_is_inferred);
        assert!(!inferred.fork_block_number_is_inferred);

        let mut explicit = EvmOpts {
            fork_url: Some(identity.endpoint.clone()),
            fork_block_number: Some(123),
            fork_endpoint: Some(identity.clone()),
            expected_fork_endpoint: Some(identity),
            networks: NetworkConfigs::with_celo(),
            ..Default::default()
        };
        explicit.env.chain_id = Some(42);

        explicit.set_fork_url("http://localhost:9545".to_string());

        assert_eq!(explicit.networks, NetworkConfigs::with_celo());
        assert_eq!(explicit.env.chain_id, Some(42));
        assert_eq!(explicit.fork_block_number, Some(123));
        assert_eq!(explicit.fork_endpoint, None);
        assert_eq!(explicit.expected_fork_endpoint, None);
        assert!(!explicit.fork_block_number_is_inferred);
    }

    #[test]
    fn changed_fork_auth_clears_only_endpoint_derived_state() {
        let endpoint = "http://localhost:8545";
        let identity = ForkEndpointIdentity {
            endpoint: endpoint.to_string(),
            execution_chain_id: 42,
            source_chain_id: 42,
            network: NetworkVariant::Ethereum,
            network_profile: NetworkConfigs::with_celo(),
            reported_hardfork: None,
            hardfork: None,
            instance_id: Some(B256::with_last_byte(1)),
            source_fork_block_number: None,
            source_fork_block_hash: None,
        };
        let context = ForkContext {
            execution_chain_id: identity.execution_chain_id,
            source_chain_id: identity.source_chain_id,
            network: identity.network,
            network_profile: identity.network_profile,
            block_number: 123,
            hardfork: identity.hardfork,
            instance_id: identity.instance_id,
            source_fork_block_number: identity.source_fork_block_number,
            source_fork_block_hash: identity.source_fork_block_hash,
        };
        let mut evm_opts = EvmOpts {
            fork_url: Some(endpoint.to_string()),
            fork_block_number: Some(123),
            fork_headers: Some(vec!["Authorization: first".to_string()]),
            rpc_jwt: Some("first-jwt".to_string()),
            fork_endpoint: Some(identity.clone()),
            expected_fork_endpoint: Some(identity),
            networks: NetworkConfigs::with_celo(),
            ..Default::default()
        };
        evm_opts.env.chain_id = Some(42);
        let fork = evm_opts.test_fork(
            endpoint,
            BlockNumHash::new(context.block_number, B256::with_last_byte(2)),
            context,
        );

        evm_opts.fork_headers = Some(vec!["Authorization: second".to_string()]);
        evm_opts.rpc_jwt = Some("second-jwt".to_string());

        assert!(evm_opts.invalidate_fork_endpoint_if_source_changed(&fork));
        assert_eq!(evm_opts.fork_endpoint, None);
        assert_eq!(evm_opts.expected_fork_endpoint, None);
        assert_eq!(evm_opts.fork_block_number, Some(123));
        assert_eq!(evm_opts.networks, NetworkConfigs::with_celo());
        assert_eq!(evm_opts.env.chain_id, Some(42));
    }

    #[test]
    fn changed_fork_selector_preserves_endpoint_identity() {
        let endpoint = "http://localhost:8545";
        let identity = ForkEndpointIdentity {
            endpoint: endpoint.to_string(),
            execution_chain_id: 1,
            source_chain_id: 1,
            network: NetworkVariant::Ethereum,
            network_profile: NetworkConfigs::default(),
            reported_hardfork: None,
            hardfork: None,
            instance_id: Some(B256::with_last_byte(1)),
            source_fork_block_number: None,
            source_fork_block_hash: None,
        };
        let mut evm_opts = EvmOpts {
            fork_url: Some(endpoint.to_string()),
            fork_headers: Some(vec!["x-source: stable".to_string()]),
            rpc_jwt: Some("stable-jwt".to_string()),
            fork_endpoint: Some(identity.clone()),
            expected_fork_endpoint: Some(identity.clone()),
            ..Default::default()
        };
        let fork = evm_opts.test_fork(
            endpoint,
            BlockNumHash::new(1, B256::with_last_byte(2)),
            resolved_context(1),
        );

        evm_opts.fork_block_number = Some(1);

        assert!(!evm_opts.invalidate_fork_endpoint_if_source_changed(&fork));
        assert_eq!(evm_opts.fork_endpoint, Some(identity.clone()));
        assert_eq!(evm_opts.expected_fork_endpoint, Some(identity));
    }

    #[test]
    fn selecting_same_fork_url_preserves_pinned_state() {
        let mut evm_opts = EvmOpts {
            fork_url: Some("http://localhost:8545".to_string()),
            fork_block_number: Some(123),
            networks: NetworkConfigs::with_celo(),
            fork_network_is_inferred: true,
            fork_chain_id_is_inferred: true,
            fork_block_number_is_inferred: true,
            ..Default::default()
        };
        evm_opts.env.chain_id = Some(42);

        evm_opts.set_fork_url("http://localhost:8545".to_string());

        assert_eq!(evm_opts.fork_block_number, Some(123));
        assert_eq!(evm_opts.networks, NetworkConfigs::with_celo());
        assert_eq!(evm_opts.env.chain_id, Some(42));
        assert!(evm_opts.fork_network_is_inferred);
        assert!(evm_opts.fork_chain_id_is_inferred);
        assert!(evm_opts.fork_block_number_is_inferred);
    }

    /// Returns a local environment of `FEN` on `chain_id` at `timestamp`.
    fn env_at<FEN: FoundryEvmNetwork>(chain_id: u64, timestamp: u64) -> EvmEnvFor<FEN> {
        let mut env = EvmOpts::default().local_evm_env::<FEN>();
        env.set_chain_id(chain_id);
        env.block.timestamp = U256::from(timestamp);
        env
    }

    /// Returns the spec of `FEN` for `hardfork`.
    fn spec_of<FEN: FoundryEvmNetwork>(hardfork: FoundryHardfork) -> SpecFor<FEN> {
        SpecFor::<FEN>::from_foundry_hardfork(hardfork).unwrap()
    }

    #[test]
    #[cfg(feature = "arc")]
    fn resolve_execution_spec_follows_arc_mainnet_zero8_activation() {
        use crate::evm::ArcEvmNetwork;
        use foundry_evm_hardforks::ArcHardfork;

        let config = Config::default();
        for (timestamp, hardfork) in
            [(1_789_052_399, ArcHardfork::Zero6), (1_789_052_400, ArcHardfork::Zero8)]
        {
            let mut env = env_at::<ArcEvmNetwork>(5_042, timestamp);
            assert_eq!(
                resolve_execution_spec::<EvmFactoryFor<ArcEvmNetwork>>(
                    config.evm_version,
                    config.hardfork,
                    &mut env,
                    ExecutionSpecContext::fork(5_042, None),
                    None,
                ),
                Some(FoundryHardfork::Arc(hardfork))
            );
            assert_eq!(env.spec, spec_of::<ArcEvmNetwork>(FoundryHardfork::Arc(hardfork)));
        }
    }

    #[cfg(feature = "monad")]
    fn monad_env(timestamp: u64) -> EvmEnvFor<MonadEvmNetwork> {
        env_at::<MonadEvmNetwork>(NamedChain::Monad as u64, timestamp)
    }

    #[cfg(feature = "monad")]
    fn monad_spec(hardfork: foundry_evm_hardforks::MonadHardfork) -> SpecFor<MonadEvmNetwork> {
        spec_of::<MonadEvmNetwork>(FoundryHardfork::Monad(hardfork))
    }

    #[test]
    #[cfg(feature = "monad")]
    fn resolve_execution_spec_uses_monad_ten_activation_timestamp() {
        let config = Config::default();
        let activation =
            foundry_evm_hardforks::MonadHardfork::MonadTen.mainnet_activation_timestamp().unwrap();

        let mut before = monad_env(activation - 1);
        assert_eq!(
            resolve_execution_spec::<EvmFactoryFor<MonadEvmNetwork>>(
                config.evm_version,
                config.hardfork,
                &mut before,
                ExecutionSpecContext::fork(NamedChain::Monad as u64, None),
                None,
            ),
            Some(FoundryHardfork::Monad(foundry_evm_hardforks::MonadHardfork::MonadNine))
        );
        assert_eq!(before.spec, monad_spec(foundry_evm_hardforks::MonadHardfork::MonadNine));

        let mut after = monad_env(activation);
        assert_eq!(
            resolve_execution_spec::<EvmFactoryFor<MonadEvmNetwork>>(
                config.evm_version,
                config.hardfork,
                &mut after,
                ExecutionSpecContext::fork(NamedChain::Monad as u64, None),
                None,
            ),
            Some(FoundryHardfork::Monad(foundry_evm_hardforks::MonadHardfork::MonadTen))
        );
        assert_eq!(after.spec, monad_spec(foundry_evm_hardforks::MonadHardfork::MonadTen));
    }

    #[test]
    #[cfg(feature = "monad")]
    fn resolve_execution_spec_prefers_exact_endpoint_hardfork() {
        let config = Config::default();
        let activation =
            foundry_evm_hardforks::MonadHardfork::MonadNine.mainnet_activation_timestamp().unwrap();
        let mut env = monad_env(activation);
        let endpoint_hardfork =
            FoundryHardfork::Monad(foundry_evm_hardforks::MonadHardfork::MonadEight);

        assert_eq!(
            resolve_execution_spec::<EvmFactoryFor<MonadEvmNetwork>>(
                config.evm_version,
                config.hardfork,
                &mut env,
                ExecutionSpecContext::fork(NamedChain::Monad as u64, Some(endpoint_hardfork),),
                None,
            ),
            Some(endpoint_hardfork)
        );
        assert_eq!(env.spec, monad_spec(foundry_evm_hardforks::MonadHardfork::MonadEight));
    }

    #[test]
    #[cfg(feature = "monad")]
    fn resolve_execution_spec_ignores_schedule_for_local_env() {
        let config = Config::default();
        let activation =
            foundry_evm_hardforks::MonadHardfork::MonadTen.mainnet_activation_timestamp().unwrap();
        let mut env = monad_env(activation - 1);

        assert_eq!(
            resolve_execution_spec::<EvmFactoryFor<MonadEvmNetwork>>(
                config.evm_version,
                config.hardfork,
                &mut env,
                ExecutionSpecContext::Local,
                None,
            ),
            Some(FoundryHardfork::Monad(foundry_evm_hardforks::MonadHardfork::MonadTen))
        );
        assert_eq!(env.spec, monad_spec(foundry_evm_hardforks::MonadHardfork::MonadTen));
    }

    #[test]
    fn resolve_execution_spec_preserves_ethereum_config_for_local_forks() {
        let config = Config::default();
        let mut env = env_at::<EthEvmNetwork>(NamedChain::Mainnet as u64, 1_500_000_000);
        env.spec = evm2::SpecId::LONDON;

        assert_eq!(
            resolve_execution_spec::<EvmFactoryFor<EthEvmNetwork>>(
                config.evm_version,
                config.hardfork,
                &mut env,
                ExecutionSpecContext::fork(NamedChain::Mainnet as u64, None),
                None,
            ),
            None
        );
        assert_eq!(env.spec, config.evm_spec_id::<evm2::SpecId>());

        let endpoint_hardfork =
            FoundryHardfork::Ethereum(foundry_evm_hardforks::EthereumHardfork::Frontier);
        assert_eq!(
            resolve_execution_spec::<EvmFactoryFor<EthEvmNetwork>>(
                config.evm_version,
                config.hardfork,
                &mut env,
                ExecutionSpecContext::fork(NamedChain::Mainnet as u64, Some(endpoint_hardfork),),
                None,
            ),
            None
        );
        assert_eq!(env.spec, config.evm_spec_id::<evm2::SpecId>());
    }

    #[test]
    fn resolve_execution_spec_follows_ethereum_chain_ahead_for_scripts() {
        let amsterdam = EthereumHardfork::Amsterdam.sepolia_activation_timestamp().unwrap();
        let sepolia = NamedChain::Sepolia as u64;
        let resolve = |timestamp: u64, context| {
            let mut env = env_at::<EthEvmNetwork>(sepolia, timestamp);
            env.spec = evm2::SpecId::LONDON;
            let resolved = resolve_execution_spec::<EvmFactoryFor<EthEvmNetwork>>(
                EvmVersion::Prague,
                None,
                &mut env,
                context,
                None,
            );
            (resolved, env.spec)
        };
        let ethereum = |hardfork| Some(FoundryHardfork::Ethereum(hardfork));

        // The source schedule applies once the chain is ahead of `evm_version`.
        assert_eq!(
            resolve(amsterdam, ExecutionSpecContext::local_or_script(Some(sepolia), None)),
            (ethereum(EthereumHardfork::Amsterdam), evm2::SpecId::AMSTERDAM)
        );
        assert_eq!(
            resolve(amsterdam - 1, ExecutionSpecContext::local_or_script(Some(sepolia), None)).1,
            evm2::SpecId::OSAKA
        );
        // Anvil reports its hardfork for chains without a known schedule.
        assert_eq!(
            resolve(
                amsterdam,
                ExecutionSpecContext::local_or_script(
                    Some(NamedChain::Dev as u64),
                    ethereum(EthereumHardfork::Amsterdam)
                )
            ),
            (ethereum(EthereumHardfork::Amsterdam), evm2::SpecId::AMSTERDAM)
        );
        // An endpoint that is not ahead keeps `evm_version` instead of the source schedule.
        assert_eq!(
            resolve(
                amsterdam,
                ExecutionSpecContext::local_or_script(
                    Some(sepolia),
                    ethereum(EthereumHardfork::Prague)
                )
            ),
            (None, evm2::SpecId::PRAGUE)
        );
    }

    #[test]
    fn resolve_execution_spec_uses_ethereum_schedule_for_historical_execution() {
        let config = Config::default();
        let timestamp = 1_500_000_000u64;
        let expected =
            FoundryHardfork::from_chain_and_timestamp(NamedChain::Mainnet as u64, timestamp)
                .unwrap();
        let mut env = env_at::<EthEvmNetwork>(NamedChain::Mainnet as u64, timestamp);
        env.spec = evm2::SpecId::LONDON;

        assert_eq!(
            resolve_execution_spec::<EvmFactoryFor<EthEvmNetwork>>(
                config.evm_version,
                config.hardfork,
                &mut env,
                ExecutionSpecContext::historical(NamedChain::Mainnet as u64, None),
                None,
            ),
            Some(expected)
        );
        assert_eq!(env.spec, spec_of::<EthEvmNetwork>(expected));
    }

    #[test]
    #[cfg(feature = "optimism")]
    fn resolve_execution_spec_uses_optimism_schedule_for_local_forks() {
        let config =
            Config { hardfork: Some("ethereum:london".parse().unwrap()), ..Default::default() };
        let chain_id = NamedChain::Optimism as u64;
        let timestamp = u64::MAX;
        let expected = FoundryHardfork::from_chain_and_timestamp(chain_id, timestamp).unwrap();
        let mut env = env_at::<OpEvmNetwork>(chain_id, timestamp);

        assert_eq!(
            resolve_execution_spec::<EvmFactoryFor<OpEvmNetwork>>(
                config.evm_version,
                config.hardfork,
                &mut env,
                ExecutionSpecContext::fork(chain_id, Some("tempo:T3".parse().unwrap())),
                None,
            ),
            Some(expected)
        );
        assert_eq!(env.spec, spec_of::<OpEvmNetwork>(expected));
    }

    #[test]
    #[cfg(all(feature = "optimism", not(feature = "base")))]
    fn resolve_execution_spec_preserves_config_for_base_op_fallback() {
        let config = Config { evm_version: EvmVersion::Osaka, ..Default::default() };
        let mut env = env_at::<OpEvmNetwork>(NamedChain::Base as u64, u64::MAX);

        assert_eq!(
            resolve_execution_spec::<EvmFactoryFor<OpEvmNetwork>>(
                config.evm_version,
                config.hardfork,
                &mut env,
                ExecutionSpecContext::fork(NamedChain::Base as u64, None),
                None,
            ),
            None
        );
        assert_eq!(env.spec, op_evm2::OpSpecId::KARST);
    }

    #[test]
    #[cfg(feature = "monad")]
    fn resolve_execution_spec_honors_explicit_precedence() {
        let activation =
            foundry_evm_hardforks::MonadHardfork::MonadNine.mainnet_activation_timestamp().unwrap();
        let mut configured = Config {
            hardfork: Some(FoundryHardfork::Monad(foundry_evm_hardforks::MonadHardfork::MonadNine)),
            ..Default::default()
        };
        let mut env = monad_env(activation - 1);

        assert_eq!(
            resolve_execution_spec::<EvmFactoryFor<MonadEvmNetwork>>(
                configured.evm_version,
                configured.hardfork,
                &mut env,
                ExecutionSpecContext::fork(NamedChain::Monad as u64, None),
                None,
            ),
            configured.hardfork
        );
        assert_eq!(env.spec, monad_spec(foundry_evm_hardforks::MonadHardfork::MonadNine));

        configured.hardfork = None;
        assert_eq!(
            resolve_execution_spec::<EvmFactoryFor<MonadEvmNetwork>>(
                configured.evm_version,
                configured.hardfork,
                &mut env,
                ExecutionSpecContext::fork(NamedChain::Monad as u64, None),
                Some(monad_spec(foundry_evm_hardforks::MonadHardfork::MonadEight)),
            ),
            Some(FoundryHardfork::Monad(foundry_evm_hardforks::MonadHardfork::MonadEight))
        );
        assert_eq!(env.spec, monad_spec(foundry_evm_hardforks::MonadHardfork::MonadEight));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn infer_network_preserves_explicit_ethereum() {
        let networks = NetworkConfigs::with_ethereum();
        let mut evm_opts = EvmOpts {
            fork_url: Some("http://127.0.0.1:1".to_string()),
            networks,
            ..Default::default()
        };

        let error = evm_opts.infer_network_from_fork().await.unwrap_err();

        assert!(error.to_string().contains("failed to retrieve chain ID"));
        assert_eq!(evm_opts.networks, networks);
        assert_eq!(evm_opts.env.chain_id, None);
    }

    #[tokio::test]
    async fn clearing_fork_restores_inferred_network_defaults() {
        let mut profiles = vec![NetworkConfigs::with_celo(), NetworkConfigs::with_tempo()];
        #[cfg(feature = "optimism")]
        profiles.push(NetworkConfigs::with_optimism());
        #[cfg(feature = "monad")]
        profiles.push(NetworkConfigs::with_monad());
        #[cfg(feature = "base")]
        profiles.push(NetworkConfigs::with_base());

        for networks in profiles {
            let mut evm_opts = EvmOpts {
                networks,
                fork_endpoint: Some(ForkEndpointIdentity {
                    endpoint: "http://localhost:8545".to_string(),
                    execution_chain_id: 1,
                    source_chain_id: 1,
                    network: networks.execution_network(),
                    network_profile: networks,
                    reported_hardfork: None,
                    hardfork: None,
                    instance_id: None,
                    source_fork_block_number: None,
                    source_fork_block_hash: None,
                }),
                fork_block_number: Some(123),
                fork_network_is_inferred: true,
                fork_chain_id_is_inferred: true,
                fork_block_number_is_inferred: true,
                ..Default::default()
            };
            evm_opts.env.chain_id = Some(1);

            evm_opts.infer_network_from_fork().await.unwrap();

            assert_eq!(evm_opts.networks, NetworkConfigs::default());
            assert_eq!(evm_opts.fork_endpoint, None);
            assert!(!evm_opts.fork_network_is_inferred);
            assert_eq!(evm_opts.env.chain_id, None);
            assert!(!evm_opts.fork_chain_id_is_inferred);
            assert_eq!(evm_opts.fork_block_number, None);
            assert!(!evm_opts.fork_block_number_is_inferred);
        }
    }

    #[tokio::test]
    #[cfg(feature = "base")]
    async fn base_endpoint_identity_uses_generic_chain_profile() {
        let endpoint = "http://127.0.0.1:1";
        let provider = EvmOpts::default().fork_provider_with_url::<AnyNetwork>(endpoint).unwrap();

        let identity = EvmOpts::resolve_fork_endpoint_identity(
            &provider,
            endpoint,
            NamedChain::Base as u64,
            None,
            None,
            EndpointHardforkPolicy::Optional,
        )
        .await
        .unwrap();

        assert_eq!(identity.execution_chain_id, NamedChain::Base as u64);
        assert_eq!(identity.source_chain_id, NamedChain::Base as u64);
        assert_eq!(identity.network, NetworkVariant::Base);
        assert!(identity.network_profile.is_base());
        assert_eq!(identity.reported_hardfork, None);
        assert_eq!(identity.hardfork, None);
    }

    #[tokio::test]
    async fn fork_remote_chain_id_does_not_guess_from_url() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        drop(listener);
        let evm_opts = EvmOpts {
            fork_url: Some(format!("http://{address}/arb-mainnet")),
            fork_retries: Some(0),
            ..Default::default()
        };
        assert_eq!(evm_opts.get_remote_chain_id().await, None);
    }

    #[test]
    fn known_network_variant_does_not_guess_unknown_chain() {
        assert_eq!(NetworkVariant::from_known_chain_id(98_765_432).unwrap(), None);
    }

    #[test]
    #[cfg(feature = "monad")]
    fn known_network_variant_classifies_monad() {
        assert_eq!(
            NetworkVariant::from_known_chain_id(NamedChain::Monad as u64).unwrap(),
            Some(NetworkVariant::Monad)
        );
    }

    #[test]
    #[cfg(not(feature = "monad"))]
    fn known_network_variant_rejects_disabled_monad() {
        assert_eq!(
            NetworkVariant::from_known_chain_id(NamedChain::Monad as u64).unwrap_err(),
            "network family `monad` is not enabled in this build"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn infer_network_tempo_propagates_unavailable_rpc() {
        let config = Config::figment();
        let mut evm_opts = config.extract::<EvmOpts>().unwrap();
        evm_opts.fork_url = Some("http://127.0.0.1:1".to_string());
        evm_opts.networks = NetworkConfigs::with_tempo();

        let error = evm_opts.infer_network_from_fork().await.unwrap_err();

        assert!(error.to_string().contains("failed to retrieve chain ID"));
        assert!(evm_opts.networks.is_tempo());
    }

    #[tokio::test]
    async fn create2_deployer_availability_requires_resolved_fork_block() {
        let evm_opts =
            EvmOpts { fork_url: Some("http://127.0.0.1:1".to_string()), ..Default::default() };

        let err = evm_opts.can_use_create2_deployer_at(None).await.unwrap_err();
        assert!(err.to_string().contains("fork must be resolved"));
    }

    #[test]
    fn resolved_fork_matches_source_headers_and_selector() {
        let headers = vec!["Authorization: one".to_string()];
        let fork = Fork::test(
            "http://127.0.0.1:1",
            Some(&headers),
            None,
            None,
            BlockNumHash::new(1, B256::ZERO),
            resolved_context(1),
        );
        let mut evm_opts = EvmOpts {
            fork_url: Some("http://127.0.0.1:1".to_string()),
            fork_headers: Some(headers),
            rpc_headers: Some(vec!["x-fallback: ignored".to_string()]),
            ..Default::default()
        };

        assert!(fork.matches_request(&evm_opts));
        let debug = format!("{fork:?}");
        assert!(!debug.contains("127.0.0.1"));
        assert!(!debug.contains("Authorization"));
        assert!(!debug.contains("one"));

        evm_opts.fork_headers = Some(vec!["Authorization: two".to_string()]);
        assert!(!fork.matches_request(&evm_opts));

        evm_opts.fork_headers = Some(vec!["Authorization: one".to_string()]);
        evm_opts.fork_block_number = Some(1);
        assert!(!fork.matches_request(&evm_opts));

        evm_opts.fork_block_number = None;
        evm_opts.fork_url = Some("http://127.0.0.1:2".to_string());
        assert!(!fork.matches_request(&evm_opts));

        let fork = Fork::test(
            "http://127.0.0.1:1",
            None,
            None,
            None,
            BlockNumHash::new(1, B256::ZERO),
            resolved_context(1),
        );
        evm_opts.fork_url = Some("http://127.0.0.1:1".to_string());
        evm_opts.fork_headers = Some(Vec::new());
        evm_opts.rpc_headers = None;
        assert!(fork.matches_request(&evm_opts));

        let rpc_headers = vec!["Authorization: fallback".to_string()];
        let fork = Fork::test(
            "http://127.0.0.1:1",
            Some(&rpc_headers),
            Some("secret-jwt"),
            None,
            BlockNumHash::new(1, B256::ZERO),
            resolved_context(1),
        );
        evm_opts.fork_headers = None;
        evm_opts.rpc_headers = Some(rpc_headers);
        evm_opts.rpc_jwt = Some("secret-jwt".to_string());
        assert!(fork.matches_request(&evm_opts));
        assert!(!format!("{fork:?}").contains("secret-jwt"));

        evm_opts.rpc_jwt = Some("different-jwt".to_string());
        assert!(!fork.matches_request(&evm_opts));
    }

    #[test]
    #[cfg(feature = "monad")]
    fn unknown_endpoint_hardfork_is_optional_only_for_remote_execution() {
        assert_eq!(NetworkVariant::from_node_info_name("monad").unwrap(), NetworkVariant::Monad);
        assert_eq!(
            endpoint_hardfork(
                NetworkVariant::Monad,
                "MonadFuture",
                EndpointHardforkPolicy::Optional
            )
            .unwrap(),
            None
        );

        let error = endpoint_hardfork(
            NetworkVariant::Monad,
            "MonadFuture",
            EndpointHardforkPolicy::Required,
        )
        .unwrap_err();
        assert!(
            error.to_string().contains("unsupported hardfork `MonadFuture` reported for `monad`")
        );
        assert_eq!(
            endpoint_hardfork(NetworkVariant::Monad, "MonadNine", EndpointHardforkPolicy::Required)
                .unwrap(),
            Some(FoundryHardfork::Monad(foundry_evm_hardforks::MonadHardfork::MonadNine))
        );
    }

    #[test]
    #[cfg(feature = "base")]
    fn unknown_base_endpoint_hardfork_is_optional_only_for_remote_execution() {
        assert_eq!(NetworkVariant::from_node_info_name("base").unwrap(), NetworkVariant::Base);
        assert_eq!(
            endpoint_hardfork(NetworkVariant::Base, "BaseFuture", EndpointHardforkPolicy::Optional)
                .unwrap(),
            None
        );

        let error =
            endpoint_hardfork(NetworkVariant::Base, "BaseFuture", EndpointHardforkPolicy::Required)
                .unwrap_err();
        assert!(
            error.to_string().contains("unsupported hardfork `BaseFuture` reported for `base`")
        );
        assert_eq!(
            endpoint_hardfork(NetworkVariant::Base, "Beryl", EndpointHardforkPolicy::Required)
                .unwrap(),
            Some(FoundryHardfork::Base(BaseUpgrade::Beryl))
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    #[cfg(feature = "monad")]
    async fn infer_network_monad_propagates_unavailable_rpc() {
        let config = Config::figment();
        let mut evm_opts = config.extract::<EvmOpts>().unwrap();
        evm_opts.fork_url = Some("http://127.0.0.1:1".to_string());
        evm_opts.networks = NetworkConfigs::with_monad();

        let error = evm_opts.infer_network_from_fork().await.unwrap_err();

        assert!(error.to_string().contains("failed to retrieve chain ID"));
        assert!(evm_opts.networks.is_monad());
    }

    #[tokio::test(flavor = "multi_thread")]
    #[cfg(feature = "base")]
    async fn infer_network_base_propagates_unavailable_rpc() {
        let mut evm_opts = EvmOpts {
            fork_url: Some("http://127.0.0.1:1".to_string()),
            networks: NetworkConfigs::with_base(),
            ..Default::default()
        };

        let error = evm_opts.infer_network_from_fork().await.unwrap_err();

        assert!(error.to_string().contains("failed to retrieve chain ID"));
        assert!(evm_opts.networks.is_base());
        assert_eq!(evm_opts.fork_endpoint, None);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn flaky_infer_network_tempo_moderato_rpc() {
        let config = Config::figment();
        let mut evm_opts = config.extract::<EvmOpts>().unwrap();
        evm_opts.fork_url = Some("https://rpc.moderato.tempo.xyz".to_string());
        assert_eq!(evm_opts.networks, NetworkConfigs::default());

        evm_opts.infer_network_from_fork().await.unwrap();

        // Tempo Moderato has a known Tempo chain ID -> should be inferred via with_chain_id.
        assert!(evm_opts.networks.is_tempo(), "should detect tempo from Moderato chain ID");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn get_fork_pins_block_number_from_env() {
        let endpoint = foundry_test_utils::rpc::next_http_rpc_endpoint();

        let config = Config::figment();
        let mut evm_opts = config.extract::<EvmOpts>().unwrap();
        evm_opts.fork_url = Some(endpoint.clone());
        // Explicitly leave fork_block_number as None to simulate --fork-url without --block-number
        assert!(evm_opts.fork_block_number.is_none());

        // Fetch the environment (this resolves "latest" to an actual block number)
        let (evm_env, _, fork) = evm_opts.env_with_fork_context::<EthEvmNetwork>().await.unwrap();
        let fork_block = fork.as_ref().map(|context| context.block_number);
        assert!(fork_block.is_some(), "should have resolved a fork block number");
        let resolved_block = fork_block.unwrap();
        assert!(resolved_block > 0, "should have resolved to a real block number");

        // Create the fork - this should pin the block number
        let fork = evm_opts.get_fork(&Config::default(), evm_env.chain_id(), fork_block).unwrap();

        // The fork's evm_opts should now have fork_block_number set to the resolved block
        assert_eq!(
            fork.evm_opts.fork_block_number,
            Some(resolved_block),
            "get_fork should pin fork_block_number to the block from env"
        );
        assert!(fork.evm_opts.fork_block_number_is_inferred);
    }

    // Regression test for https://github.com/foundry-rs/foundry/issues/13576
    // On Arbitrum, `block_env.number` is remapped to the L1 block number by
    // `apply_chain_and_block_specific_env_changes_for_chain`. The fork block number returned
    // by `env_with_fork_context()` must be the actual L2 block number, not the remapped L1 value.
    #[tokio::test(flavor = "multi_thread")]
    async fn flaky_get_fork_uses_l2_block_number_on_arbitrum() {
        let endpoint =
            foundry_test_utils::rpc::next_rpc_endpoint(foundry_config::NamedChain::Arbitrum);

        let config = Config::figment();
        let mut evm_opts = config.extract::<EvmOpts>().unwrap();
        evm_opts.fork_url = Some(endpoint.clone());
        assert!(evm_opts.fork_block_number.is_none());

        let (evm_env, _, fork) = evm_opts.env_with_fork_context::<EthEvmNetwork>().await.unwrap();
        let fork_block = fork
            .as_ref()
            .map(|context| context.block_number)
            .expect("should have resolved a fork block number");

        // On Arbitrum, block_env.number is the L1 block number (much smaller).
        // The fork_block should be the actual L2 block number (much larger).
        let block_env_number: u64 = evm_env.block.number.to();
        assert!(
            fork_block > block_env_number,
            "fork_block ({fork_block}) should be the L2 block, which is larger than \
             block_env.number ({block_env_number}) which is the L1 block on Arbitrum"
        );

        // Verify get_fork pins to the correct L2 block number
        let fork =
            evm_opts.get_fork(&Config::default(), evm_env.chain_id(), Some(fork_block)).unwrap();
        assert_eq!(
            fork.evm_opts.fork_block_number,
            Some(fork_block),
            "get_fork should pin to the L2 block number, not the L1 block number"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn get_fork_preserves_explicit_block_number() {
        let endpoint = foundry_test_utils::rpc::next_http_rpc_endpoint();

        let config = Config::figment();
        let mut evm_opts = config.extract::<EvmOpts>().unwrap();
        evm_opts.fork_url = Some(endpoint.clone());
        // Set an explicit block number
        evm_opts.fork_block_number = Some(12345678);

        let (evm_env, _, fork) = evm_opts.env_with_fork_context::<EthEvmNetwork>().await.unwrap();
        let fork_block = fork.as_ref().map(|context| context.block_number);

        let fork = evm_opts.get_fork(&Config::default(), evm_env.chain_id(), fork_block).unwrap();

        // Should preserve the explicit block number, not override it
        assert_eq!(
            fork.evm_opts.fork_block_number,
            Some(12345678),
            "get_fork should preserve explicitly set fork_block_number"
        );
        assert!(!fork.evm_opts.fork_block_number_is_inferred);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn fork_preflight_reads_send_hash_objects_without_canonical_flag() {
        let (_api, handle) = anvil::spawn(anvil::NodeConfig::test()).await;
        let (endpoint, code_requests) =
            spawn_rpc_proxy_recording_method(handle.http_endpoint(), "eth_getCode").await;
        let (endpoint, nonce_requests) =
            spawn_rpc_proxy_recording_method(endpoint, "eth_getTransactionCount").await;
        let evm_opts = EvmOpts { fork_url: Some(endpoint), ..Default::default() };
        let fork = evm_opts.prepare_fork().await.unwrap().unwrap();
        let sender = handle.dev_accounts().next().unwrap();

        evm_opts.can_use_create2_deployer_at(Some(&fork)).await.unwrap();
        assert_eq!(evm_opts.transaction_count_at_fork(sender, &fork).await.unwrap(), 0);

        let expected = serde_json::json!({ "blockHash": fork.hash() });
        for requests in [code_requests, nonce_requests] {
            let requests = requests.lock().unwrap();
            assert!(!requests.is_empty());
            assert!(requests.iter().all(|params| params[1] == expected), "{requests:?}");
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn create2_deployer_preflight_uses_exact_fork_hash() {
        let (_api, handle) = anvil::spawn(anvil::NodeConfig::test()).await;
        let provider = handle.http_provider();
        let sender = handle.dev_accounts().next().unwrap();

        let init_code = bytes!("6001600c60003960016000f300");
        let receipt = provider
            .send_transaction(WithOtherFields::new(
                TransactionRequest::default().from(sender).with_deploy_code(init_code),
            ))
            .await
            .unwrap()
            .get_receipt()
            .await
            .unwrap();
        let deployer = receipt.contract_address.unwrap();
        let block_number = receipt.block_number.unwrap();

        let evm_opts = EvmOpts {
            fork_url: Some(handle.http_endpoint()),
            fork_block_number: Some(block_number),
            create2_deployer: deployer,
            ..Default::default()
        };
        let fork = evm_opts.prepare_fork().await.unwrap();
        let fork = fork.unwrap();
        assert!(evm_opts.can_use_create2_deployer_at(Some(&fork)).await.unwrap());

        provider
            .raw_request::<_, ()>("anvil_reorg".into(), (1_u64, Vec::<serde_json::Value>::new()))
            .await
            .unwrap();
        let replacement = provider.get_block_by_number(block_number.into()).await.unwrap().unwrap();
        assert_ne!(replacement.header().hash(), fork.hash());
        assert!(
            provider.get_code_at(deployer).number(block_number).await.unwrap().is_empty(),
            "the replacement block must not contain the deployer"
        );

        assert!(
            !matches!(evm_opts.can_use_create2_deployer_at(Some(&fork)).await, Ok(false)),
            "the exact lookup fell back to the replacement block"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn expected_fork_endpoint_detects_same_url_reset() {
        let (api, handle) = anvil::spawn(anvil::NodeConfig::test()).await;
        let mut evm_opts = EvmOpts { fork_url: Some(handle.http_endpoint()), ..Default::default() };
        evm_opts.infer_network_from_fork().await.unwrap();
        let identity = evm_opts.fork_endpoint.clone().unwrap();
        let original_instance = identity.instance_id;
        let network_is_inferred = evm_opts.fork_network_is_inferred;
        evm_opts.expect_fork_endpoint(identity, network_is_inferred);

        api.anvil_reset(None).await.unwrap();

        assert_ne!(api.instance_id(), original_instance.unwrap());
        let error = evm_opts.env_with_fork_context::<EthEvmNetwork>().await.unwrap_err();
        assert!(
            error.to_string().contains("changed after its execution context was selected"),
            "{error}"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn fork_backend_rejects_changed_selected_endpoint() {
        let (api, handle) = anvil::spawn(anvil::NodeConfig::test()).await;
        let mut opts = EvmOpts { fork_url: Some(handle.http_endpoint()), ..Default::default() };
        opts.infer_network_from_fork().await.unwrap();
        opts.expect_fork_endpoint(
            opts.fork_endpoint.clone().unwrap(),
            opts.fork_network_is_inferred,
        );
        let request = opts.get_fork(&Config::default(), 31337, None);
        api.anvil_reset(None).await.unwrap();
        let error = crate::backend::Backend::<EthEvmNetwork>::spawn(
            request,
            opts.local_evm_env::<EthEvmNetwork>(),
        )
        .unwrap_err();
        assert!(
            error.to_string().contains("changed after its execution context was selected"),
            "{error}"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn fork_network_detects_ethereum_anvil() {
        let (_api, handle) = anvil::spawn(anvil::NodeConfig::test()).await;
        let evm_opts = EvmOpts { fork_url: Some(handle.http_endpoint()), ..Default::default() };

        let identity = evm_opts.discover_fork_endpoint().await.unwrap();
        assert_eq!(
            (identity.execution_chain_id, identity.network),
            (NamedChain::AnvilHardhat as u64, NetworkVariant::Ethereum)
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn fork_network_uses_anvil_metadata_for_unknown_chain() {
        let chain_id = 98_765_432;
        let (_api, handle) =
            anvil::spawn(anvil::NodeConfig::test().with_chain_id(Some(chain_id))).await;
        let evm_opts = EvmOpts { fork_url: Some(handle.http_endpoint()), ..Default::default() };

        let identity = evm_opts.discover_fork_endpoint().await.unwrap();
        assert_eq!(
            (identity.execution_chain_id, identity.network),
            (chain_id, NetworkVariant::Ethereum)
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn fork_non_anvil_node_info_rpc_error_is_optional() {
        let (_api, handle) =
            anvil::spawn(anvil::NodeConfig::test().with_chain_id(Some(NamedChain::Mainnet as u64)))
                .await;
        let fork_url =
            spawn_rpc_proxy_internal_error_after(handle.http_endpoint(), "anvil_nodeInfo", 0).await;
        let mut evm_opts = EvmOpts { fork_url: Some(fork_url), ..Default::default() };

        evm_opts.infer_network_from_fork().await.unwrap();

        assert_eq!(evm_opts.networks, NetworkConfigs::default());
        assert_eq!(evm_opts.env.chain_id, Some(NamedChain::Mainnet as u64));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn fork_node_info_failure_is_strict_after_anvil_is_identified() {
        let (_api, handle) = anvil::spawn(anvil::NodeConfig::test()).await;
        let fork_url =
            spawn_rpc_proxy_rejecting_method_after(handle.http_endpoint(), "anvil_nodeInfo", 1)
                .await;
        let evm_opts = EvmOpts { fork_url: Some(fork_url), ..Default::default() };

        let error = evm_opts.discover_fork_endpoint().await.unwrap_err();

        assert!(
            error.to_string().contains("failed to determine network family from endpoint"),
            "{error}"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn fork_node_info_probe_becomes_strict_after_initial_failure() {
        let (_api, handle) = anvil::spawn(anvil::NodeConfig::test()).await;
        let fork_url =
            spawn_rpc_proxy_method_not_found_before(handle.http_endpoint(), "anvil_nodeInfo", 1)
                .await;
        let evm_opts = EvmOpts { fork_url: Some(fork_url), ..Default::default() };

        let fork = evm_opts.prepare_fork().await.unwrap().unwrap();

        assert!(fork.context().hardfork.is_some());
        assert!(fork.context().instance_id.is_some());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn fork_cached_anvil_identity_keeps_node_info_probe_strict() {
        let (_api, handle) = anvil::spawn(anvil::NodeConfig::test()).await;
        let fork_url =
            spawn_rpc_proxy_rejecting_method_after(handle.http_endpoint(), "anvil_nodeInfo", 2)
                .await;
        let mut evm_opts = EvmOpts { fork_url: Some(fork_url), ..Default::default() };
        evm_opts.infer_network_from_fork().await.unwrap();
        assert!(evm_opts.fork_endpoint.as_ref().unwrap().reported_hardfork.is_some());

        let error = evm_opts.discover_fork_endpoint().await.unwrap_err();

        assert!(
            error.to_string().contains("failed to determine network family from endpoint"),
            "{error}"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn fork_non_anvil_discovery_is_reused_by_resolution() {
        let (_api, handle) =
            anvil::spawn(anvil::NodeConfig::test().with_chain_id(Some(NamedChain::Mainnet as u64)))
                .await;
        let endpoint = spawn_rpc_proxy_method_not_found_before(
            handle.http_endpoint(),
            "anvil_nodeInfo",
            usize::MAX,
        )
        .await;
        let (endpoint, chain_ids) = spawn_rpc_proxy_recording_method(endpoint, "eth_chainId").await;
        let (endpoint, node_infos) =
            spawn_rpc_proxy_recording_method(endpoint, "anvil_nodeInfo").await;
        let (endpoint, blocks) =
            spawn_rpc_proxy_recording_method(endpoint, "eth_getBlockByNumber").await;
        let (endpoint, hashes) =
            spawn_rpc_proxy_recording_method(endpoint, "eth_getBlockByHash").await;
        let probes = || (chain_ids.lock().unwrap().len(), node_infos.lock().unwrap().len());
        let mut evm_opts = EvmOpts { fork_url: Some(endpoint), ..Default::default() };

        evm_opts.infer_network_from_fork().await.unwrap();
        assert_eq!(probes(), (1, 1));
        assert_eq!(evm_opts.fork_endpoint.as_ref().unwrap().reported_hardfork, None);

        evm_opts.infer_network_from_fork().await.unwrap();
        let backend = crate::backend::Backend::<EthEvmNetwork>::spawn(
            evm_opts.get_fork(&Config::default(), NamedChain::Mainnet as u64, None),
            evm_opts.local_evm_env::<EthEvmNetwork>(),
        )
        .unwrap();
        backend.env(&evm_opts).await.unwrap();
        backend.env(&evm_opts).await.unwrap();
        backend.can_use_create2_deployer(evm_opts.create2_deployer).await.unwrap();
        backend.transaction_count(evm_opts.sender).await.unwrap();
        assert_eq!(probes(), (1, 1));
        assert_eq!(blocks.lock().unwrap().len(), 1);
        assert!(hashes.lock().unwrap().is_empty());
        assert_eq!(evm_opts.fork_block_number, None);

        // Explicit discovery always inspects the endpoint.
        evm_opts.discover_fork_endpoint().await.unwrap();
        assert_eq!(probes(), (2, 2));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn infer_network_default_and_custom_anvil_selects_ethereum() {
        for chain_id in [NamedChain::Mainnet as u64, NamedChain::AnvilHardhat as u64, 98_765_432] {
            let (_api, handle) =
                anvil::spawn(anvil::NodeConfig::test().with_chain_id(Some(chain_id))).await;

            let config = Config::figment();
            let mut evm_opts = config.extract::<EvmOpts>().unwrap();
            evm_opts.fork_url = Some(handle.http_endpoint());
            assert_eq!(evm_opts.networks, NetworkConfigs::default());

            evm_opts.infer_network_from_fork().await.unwrap();

            assert_eq!(evm_opts.env.chain_id, Some(chain_id));
            assert!(!evm_opts.networks.is_tempo());
            #[cfg(feature = "optimism")]
            assert!(!evm_opts.networks.is_optimism());
            #[cfg(feature = "base")]
            assert!(!evm_opts.networks.is_base());
            assert!(!evm_opts.networks.is_celo());
            assert_eq!(evm_opts.networks, NetworkConfigs::default());
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn infer_network_tempo_anvil_via_node_info() {
        let (_api, handle) = anvil::spawn(anvil::NodeConfig::test_tempo()).await;

        let config = Config::figment();
        let mut evm_opts = config.extract::<EvmOpts>().unwrap();
        evm_opts.fork_url = Some(handle.http_endpoint());
        // Networks not set -> should query anvil_nodeInfo to discover tempo.
        assert_eq!(evm_opts.networks, NetworkConfigs::default());

        evm_opts.infer_network_from_fork().await.unwrap();

        assert!(evm_opts.networks.is_tempo(), "should detect tempo via anvil_nodeInfo");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn prepared_fork_preserves_inferred_execution_profile_guard() {
        let (_api, handle) = anvil::spawn(anvil::NodeConfig::test()).await;
        let mut opts = EvmOpts { fork_url: Some(handle.http_endpoint()), ..Default::default() };
        let fork = opts.prepare_fork().await.unwrap().unwrap();
        opts.networks = NetworkConfigs::with_tempo();
        opts.fork_network_is_inferred = true;
        let error = opts.env_at_fork::<EthEvmNetwork>(Some(&fork)).await.unwrap_err();
        assert!(error.to_string().contains("changed execution profile"), "{error}");
        opts.fork_network_is_inferred = false;
        opts.env_at_fork::<EthEvmNetwork>(Some(&fork)).await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn prepared_fork_reconnects_after_runtime_shutdown() {
        let (_api, handle) = anvil::spawn(anvil::NodeConfig::test()).await;
        for endpoint in [handle.http_endpoint(), handle.ws_endpoint()] {
            tokio::task::spawn_blocking(move || {
                let opts = EvmOpts { fork_url: Some(endpoint), ..Default::default() };
                let runtime =
                    || tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
                let fork = runtime().block_on(opts.prepare_fork()).unwrap().unwrap();
                let (env, _) =
                    runtime().block_on(opts.env_at_fork::<EthEvmNetwork>(Some(&fork))).unwrap();
                assert_eq!(env.block.number, U256::from(fork.number()));
            })
            .await
            .unwrap();
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn resolved_fork_environment_retains_exact_block() {
        let (api, handle) = anvil::spawn(anvil::NodeConfig::test()).await;
        let evm_opts = EvmOpts { fork_url: Some(handle.http_endpoint()), ..Default::default() };
        let fork = evm_opts.prepare_fork().await.unwrap().unwrap();
        let provider = handle.http_provider();

        api.anvil_mine(Some(U256::ONE), None).await.unwrap();
        assert!(provider.get_block_number().await.unwrap() > fork.number());

        let (evm_env, _) = evm_opts.env_at_fork::<EthEvmNetwork>(Some(&fork)).await.unwrap();
        let block = &fork.block;

        assert_eq!(block.header().hash(), fork.hash());
        assert_eq!(block.header().number(), fork.number());
        assert_eq!(evm_env.block.number, U256::from(fork.number()));
        assert_eq!(evm_env.block.timestamp, U256::from(block.header().timestamp()));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn resolved_fork_detects_same_url_reset_without_cached_expectation() {
        let (api, handle) = anvil::spawn(anvil::NodeConfig::test()).await;
        let evm_opts = EvmOpts { fork_url: Some(handle.http_endpoint()), ..Default::default() };
        let fork = evm_opts.prepare_fork().await.unwrap().unwrap();
        let original_instance = fork.context().instance_id;

        api.anvil_reset(None).await.unwrap();

        assert_ne!(api.instance_id(), original_instance.unwrap());
        let error = evm_opts.env_at_fork::<EthEvmNetwork>(Some(&fork)).await.unwrap_err();
        assert!(
            error
                .to_string()
                .contains("changed after its block and execution context were resolved"),
            "{error}"
        );
    }

    /// Returns the EIP-7825 cap of `opts`' local environment after each spec change in `specs`.
    fn tx_gas_limit_caps<FEN: FoundryEvmNetwork>(
        opts: &EvmOpts,
        specs: impl IntoIterator<Item = SpecFor<FEN>>,
    ) -> Vec<u64> {
        let mut env = opts.local_evm_env::<FEN>();
        specs
            .into_iter()
            .map(|spec| {
                env = EvmFactoryFor::<FEN>::default().env_with_spec(env, spec);
                env.version.tx_gas_limit_cap
            })
            .collect()
    }

    #[test]
    fn enforced_tx_gas_limit_cap_follows_spec_changes() {
        let specs = [SpecId::PRAGUE, SpecId::OSAKA, SpecId::CANCUN, SpecId::AMSTERDAM];
        let mut opts = EvmOpts::default();
        assert_eq!(tx_gas_limit_caps::<EthEvmNetwork>(&opts, specs), [u64::MAX; 4]);

        opts.enable_tx_gas_limit = true;
        assert_eq!(
            tx_gas_limit_caps::<EthEvmNetwork>(&opts, specs),
            [
                UNCAPPED_TX_GAS_LIMIT,
                MAX_TX_GAS_LIMIT_OSAKA,
                UNCAPPED_TX_GAS_LIMIT,
                MAX_TX_GAS_LIMIT_OSAKA
            ]
        );

        // A "max" gas limit stays valid under specs without a cap.
        opts.env.gas_limit = u64::MAX.into();
        assert_eq!(opts.gas_limit(), UNCAPPED_TX_GAS_LIMIT);
    }

    #[test]
    #[cfg(feature = "optimism")]
    fn enforced_tx_gas_limit_cap_applies_to_karst() {
        // The default OP spec, which the environment is built with, has no cap.
        let specs = [OpSpecId::KARST, OpSpecId::JOVIAN, OpSpecId::KARST];
        let mut opts = EvmOpts::default();
        assert_eq!(tx_gas_limit_caps::<OpEvmNetwork>(&opts, specs), [u64::MAX; 3]);

        opts.enable_tx_gas_limit = true;
        assert_eq!(
            tx_gas_limit_caps::<OpEvmNetwork>(&opts, specs),
            [MAX_TX_GAS_LIMIT_OSAKA, UNCAPPED_TX_GAS_LIMIT, MAX_TX_GAS_LIMIT_OSAKA]
        );

        // Lifting the cap of such an environment, as `cast call --trace` does, still holds.
        let mut env = opts.local_evm_env::<OpEvmNetwork>();
        env.version.tx_gas_limit_cap = u64::MAX;
        let env = EvmFactoryFor::<OpEvmNetwork>::default().env_with_spec(env, specs[0]);
        assert_eq!(env.version.tx_gas_limit_cap, u64::MAX);
    }
}
