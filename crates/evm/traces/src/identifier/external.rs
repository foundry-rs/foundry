use super::{IdentifiedAddress, TraceIdentifier};
use crate::{
    CallTraceNode,
    debug::{ContractSources, lower_sources},
};
use alloy_json_abi::JsonAbi;
use alloy_primitives::{
    Address,
    map::{AddressMap, AddressSet, Entry, HashMap, HashSet},
};
use eyre::WrapErr;
use foundry_block_explorers::{contract::Metadata, errors::EtherscanError};
use foundry_common::compile::etherscan_project;
use foundry_config::{Chain, Config, EtherscanConfigs, NamedChain, ResolvedEtherscanConfig};
use foundry_evm_core::constants::{CHEATCODE_ADDRESS, HARDHAT_CONSOLE_ADDRESS};
use futures::{
    future::{Either, join_all, select},
    stream::{FuturesUnordered, Stream, StreamExt},
    task::{Context, Poll},
};
use serde::Deserialize;
use std::{
    borrow::Cow,
    pin::{Pin, pin},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

/// A trace identifier that tries to identify addresses using Etherscan.
pub struct ExternalIdentifier {
    fetchers: Vec<Arc<dyn ExternalFetcherT>>,
    /// Cached contracts.
    contracts: HashMap<Address, (FetcherKind, Option<Metadata>)>,
    /// Remaining time external identification may block trace rendering.
    remaining_budget: Duration,
    clock: Arc<dyn Clock>,
}

/// The [`Config`] settings an [`ExternalIdentifier`] is built from, detached from the config
/// itself.
///
/// Lets a consumer that keeps only a snapshot of the config — the cheatcode config — build an
/// identifier for a chain it doesn't learn until runtime, when a test selects a fork.
#[derive(Clone, Debug, Default)]
pub struct ExternalIdentifierConfig {
    /// Whether network access is disabled altogether.
    offline: bool,
    /// How long identification may block, in seconds. Zero disables it.
    timeout: u64,
    /// Whether to skip system proxy lookups when building the explorer client.
    no_proxy: bool,
    /// The `[etherscan]` table, and the settings that pick an entry out of it.
    etherscan: EtherscanConfigs,
    etherscan_alias: Option<String>,
    etherscan_api_key: Option<String>,
    /// The configured chain, used when the caller doesn't name one.
    chain: Option<Chain>,
}

impl ExternalIdentifierConfig {
    /// Takes the settings an [`ExternalIdentifier`] needs out of `config`.
    pub fn new(config: &Config) -> Self {
        Self {
            offline: config.offline,
            timeout: config.tracing.external_identification_timeout,
            no_proxy: config.eth_rpc_no_proxy,
            etherscan: config.etherscan.clone(),
            etherscan_alias: config.etherscan_alias().map(str::to_string),
            etherscan_api_key: config.etherscan_api_key.clone(),
            chain: config.chain,
        }
    }

    /// Builds an identifier that looks contracts up on `chain`.
    ///
    /// Returns `None` when there is nothing to look them up with: identification is off, or
    /// neither Sourcify nor a block explorer is usable.
    pub fn identifier(&self, chain: Option<Chain>) -> Option<ExternalIdentifier> {
        self.identifier_with(
            chain,
            self.etherscan_alias.as_deref(),
            self.etherscan_api_key.as_deref(),
            true,
        )
    }

    /// Builds an identifier for compiling storage layouts on exactly `chain`.
    ///
    /// Storage layouts are cached by chain, so an alias for another chain must not override the
    /// chain that executed the recorded storage access. Sourcify is omitted because its compact
    /// response does not contain the verified sources required for compilation.
    pub fn storage_identifier(&self, chain: Chain) -> Option<ExternalIdentifier> {
        self.identifier_with(Some(chain), None, self.literal_api_key(), false)
    }

    fn identifier_with(
        &self,
        chain: Option<Chain>,
        etherscan_alias: Option<&str>,
        etherscan_api_key: Option<&str>,
        sourcify: bool,
    ) -> Option<ExternalIdentifier> {
        if self.offline || self.timeout == 0 {
            return None;
        }

        let (chain, etherscan) = self.resolve_explorer(chain, etherscan_alias, etherscan_api_key);

        let mut fetchers = Vec::<Arc<dyn ExternalFetcherT>>::new();
        // Sourcify never indexes local development chains.
        if sourcify
            && let Some(chain) = chain
            && !matches!(chain.named(), Some(NamedChain::AnvilHardhat | NamedChain::Dev))
        {
            debug!(target: "evm::traces::external", ?chain, "using sourcify identifier");
            fetchers.push(Arc::new(SourcifyFetcher::new(chain)));
        }
        if let Some(config) = etherscan {
            debug!(target: "evm::traces::external", chain=?config.chain, url=?config.api_url, "using etherscan identifier");
            match config.into_client_with_no_proxy(self.no_proxy) {
                Ok(client) => {
                    fetchers.push(Arc::new(EtherscanFetcher::new(client)));
                }
                Err(err) => {
                    warn!(target: "evm::traces::external", ?err, "failed to create etherscan client");
                }
            }
        }
        if fetchers.is_empty() {
            debug!(target: "evm::traces::external", "no fetchers enabled");
            return None;
        }

        Some(ExternalIdentifier {
            fetchers,
            contracts: Default::default(),
            remaining_budget: Duration::from_secs(self.timeout),
            clock: Arc::new(TokioClock),
        })
    }

    /// Picks the explorer config and the chain to look contracts up on.
    fn resolve_explorer(
        &self,
        chain: Option<Chain>,
        etherscan_alias: Option<&str>,
        etherscan_api_key: Option<&str>,
    ) -> (Option<Chain>, Option<ResolvedEtherscanConfig>) {
        let mut resolved =
            self.etherscan.resolve_for(etherscan_alias, etherscan_api_key, chain.or(self.chain));
        // Only an alias can resolve to a chain other than the requested one. An alias pinned to
        // another chain must not redirect lookups away from the traced chain.
        if let Some(chain) = chain
            && let Ok(Some(config)) = &resolved
            && config.chain.is_some_and(|c| c != chain)
        {
            resolved = self.etherscan.resolve_for(None, self.literal_api_key(), Some(chain));
        }
        match resolved {
            Ok(Some(config)) => (chain.or(config.chain), Some(config)),
            Ok(None) => {
                warn!(target: "evm::traces::external", "etherscan config not found");
                (chain, None)
            }
            Err(err) => {
                warn!(target: "evm::traces::external", ?err, "failed to get etherscan config");
                (chain, None)
            }
        }
    }

    /// Maximum time a storage-layout lookup may block.
    pub const fn storage_timeout(&self) -> Duration {
        Duration::from_secs(self.timeout)
    }

    /// Returns `etherscan_api_key` unless it names an `[etherscan]` entry.
    ///
    /// `etherscan_api_key` also accepts a table alias. An alias name must not be sent as the
    /// literal API key when the alias itself is not used.
    fn literal_api_key(&self) -> Option<&str> {
        self.etherscan_api_key.as_deref().filter(|key| !self.etherscan.contains_key(*key))
    }
}

impl ExternalIdentifier {
    /// Creates a new external identifier with the given client.
    pub fn new(config: &Config, chain: Option<Chain>) -> eyre::Result<Option<Self>> {
        Ok(ExternalIdentifierConfig::new(config).identifier(chain))
    }

    /// Goes over the list of contracts we have pulled from the traces, clones their source from
    /// Etherscan and compiles them locally, for usage in the debugger.
    pub async fn get_compiled_contracts(&self) -> eyre::Result<ContractSources> {
        // Collect contract info upfront so we can reference it in error messages
        let contracts_info: Vec<_> = self
            .contracts
            .iter()
            // filter out vyper files and contracts without metadata
            .filter_map(|(addr, (_, metadata))| {
                metadata.as_ref().filter(|metadata| !metadata.is_vyper()).map(|m| (*addr, m))
            })
            .collect();

        let outputs_fut = contracts_info
            .iter()
            .map(|(addr, metadata)| async move {
                sh_println!("Compiling: {} {addr}", metadata.contract_name)?;
                let root = tempfile::tempdir()?;
                let root_path = root.path();
                let project = etherscan_project(metadata, root_path)?;
                let output = project.compile()?;
                if output.has_compiler_errors() {
                    eyre::bail!("{output}");
                }

                Ok((project, output, root))
            })
            .collect::<Vec<_>>();

        // poll all the futures concurrently
        let outputs = join_all(outputs_fut).await;

        let mut sources: ContractSources = Default::default();

        // construct the map
        for ((addr, metadata), res) in contracts_info.iter().zip(outputs) {
            let name = &metadata.contract_name;
            let (project, mut output, _root) =
                res.wrap_err_with(|| format!("Failed to compile contract {name} at {addr}"))?;
            lower_sources(&mut output);
            sources
                .insert(&output, project.root(), None)
                .wrap_err_with(|| format!("Failed to insert contract {name} at {addr}"))?;
        }

        Ok(sources)
    }

    fn identify_from_metadata(
        &self,
        address: Address,
        metadata: &Metadata,
    ) -> IdentifiedAddress<'static> {
        let label = metadata.contract_name.clone();
        let abi = metadata.abi().ok().map(Cow::Owned);
        IdentifiedAddress {
            address,
            label: Some(label.clone()),
            contract: Some(label),
            abi,
            constructor_args_offset: None,
            artifact_id: None,
        }
    }

    fn cache_fetched(&mut self, address: Address, value: (FetcherKind, Option<Metadata>)) {
        match self.contracts.entry(address) {
            Entry::Occupied(mut occupied_entry) => {
                let old = occupied_entry.get();
                // Only override when the new result is strictly better:
                // - new has metadata and old doesn't, OR
                // - both have metadata but new is from Etherscan and old is not.
                // Never downgrade a successful lookup to None.
                let should_replace = match (&old.1, &value.1) {
                    (None, Some(_)) => true,
                    (Some(_), None) => false,
                    _ => {
                        matches!(value.0, FetcherKind::Etherscan)
                            && !matches!(old.0, FetcherKind::Etherscan)
                    }
                };
                if should_replace {
                    occupied_entry.insert(value);
                }
            }
            Entry::Vacant(vacant_entry) => {
                vacant_entry.insert(value);
            }
        }
    }

    async fn fetch_addresses_async(&mut self, addresses: &[Address]) {
        self.fetch_addresses_with_timeout(addresses, self.remaining_budget).await;
    }

    async fn fetch_addresses_with_timeout(&mut self, addresses: &[Address], timeout: Duration) {
        let timeout = timeout.min(self.remaining_budget);
        if addresses.is_empty() || timeout.is_zero() {
            return;
        }

        let clock = Arc::clone(&self.clock);
        let fetchers = self
            .fetchers
            .clone()
            .into_iter()
            .map(|fetcher| ExternalFetcher::new(fetcher, addresses, Arc::clone(&clock)));
        let started = clock.now();
        let deadline = clock.sleep(timeout);
        let timed_out = {
            let fetch = pin!(async {
                let mut fetched = futures::stream::select_all(fetchers);
                while let Some((address, value)) = fetched.next().await {
                    self.cache_fetched(address, value);
                }
            });
            matches!(select(fetch, deadline).await, Either::Right(_))
        };
        self.remaining_budget = self.remaining_budget.saturating_sub(clock.now() - started);
        if timed_out && self.remaining_budget.is_zero() {
            warn!(target: "evm::traces::external", "external identification timed out; disabling it for the remainder of this session");
        }
    }

    /// Fetches all verified ABIs and whether each proxy chain was fully resolved.
    pub async fn get_abis(
        &mut self,
        addresses: &[Address],
    ) -> Vec<(Address, eyre::Result<(Vec<JsonAbi>, bool)>)> {
        const MAX_PROXY_DEPTH: usize = 16;

        struct Chain {
            current: Option<Address>,
            visited: HashSet<Address>,
            abis: Vec<JsonAbi>,
            complete: bool,
        }

        let mut chains = addresses
            .iter()
            .map(|&address| Chain {
                current: Some(address),
                visited: HashSet::default(),
                abis: Vec::new(),
                complete: true,
            })
            .collect::<Vec<_>>();

        for _ in 0..MAX_PROXY_DEPTH {
            let to_fetch = chains
                .iter()
                .filter_map(|chain| chain.current)
                .filter(|address| !self.contracts.contains_key(address))
                .collect::<HashSet<_>>()
                .into_iter()
                .collect::<Vec<_>>();
            self.fetch_addresses_async(&to_fetch).await;

            let mut has_next = false;
            for chain in &mut chains {
                let Some(current) = chain.current else { continue };
                if !chain.visited.insert(current) {
                    chain.current = None;
                    chain.complete = false;
                    continue;
                }
                let Some((_, Some(metadata))) = self.contracts.get(&current) else {
                    chain.current = None;
                    chain.complete = false;
                    continue;
                };
                if let Ok(abi) = metadata.abi() {
                    chain.abis.push(abi);
                } else {
                    chain.complete = false;
                }
                chain.current = (metadata.proxy != 0).then_some(metadata.implementation).flatten();
                if metadata.proxy != 0 && chain.current.is_none() {
                    chain.complete = false;
                }
                has_next |= chain.current.is_some();
            }
            if !has_next {
                break;
            }
        }

        chains
            .into_iter()
            .zip(addresses.iter().copied())
            .map(|(mut chain, address)| {
                chain.complete &= chain.current.is_none();
                let result = if chain.abis.is_empty() {
                    Err(eyre::eyre!("external ABI lookup failed"))
                } else {
                    Ok((chain.abis.into_iter().rev().collect(), chain.complete))
                };
                (address, result)
            })
            .collect()
    }

    /// Fetches metadata for the exact addresses supplied, without following explorer proxy hints.
    ///
    /// Storage decoding uses the implementation address recorded by the EVM, which is authoritative
    /// for historical forks and proxies that upgrade over time.
    pub async fn get_metadata(
        &mut self,
        addresses: &[Address],
        timeout: Duration,
    ) -> AddressMap<Option<Metadata>> {
        let to_fetch = addresses
            .iter()
            .copied()
            .filter(|address| !self.contracts.contains_key(address))
            .collect::<Vec<_>>();
        self.fetch_addresses_with_timeout(&to_fetch, timeout).await;
        addresses
            .iter()
            .filter_map(|address| {
                self.contracts.get(address).map(|(_, metadata)| (*address, metadata.clone()))
            })
            .collect()
    }
}

impl TraceIdentifier for ExternalIdentifier {
    fn identify_addresses(&mut self, nodes: &[&CallTraceNode]) -> Vec<IdentifiedAddress<'_>> {
        if nodes.is_empty() {
            return Vec::new();
        }

        trace!(target: "evm::traces::external", "identify {} addresses", nodes.len());

        let mut identities = Vec::new();
        let mut to_fetch = AddressSet::default();

        // Check cache first.
        for &node in nodes {
            let address = node.trace.address;
            // Foundry-only addresses that are never deployed contracts on a real chain.
            if matches!(address, CHEATCODE_ADDRESS | HARDHAT_CONSOLE_ADDRESS) {
                continue;
            }
            if let Some((_, metadata)) = self.contracts.get(&address) {
                if let Some(metadata) = metadata {
                    identities.push(self.identify_from_metadata(address, metadata));
                } else {
                    // Do nothing. We know that this contract was not verified.
                }
            } else {
                to_fetch.insert(address);
            }
        }

        if to_fetch.is_empty() {
            return identities;
        }
        if self.remaining_budget.is_zero() {
            return identities;
        }
        trace!(target: "evm::traces::external", "fetching {} addresses", to_fetch.len());

        let to_fetch = to_fetch.into_iter().collect::<Vec<_>>();
        foundry_common::block_on(self.fetch_addresses_async(&to_fetch));

        for address in to_fetch {
            if let Some((_, Some(metadata))) = self.contracts.get(&address) {
                identities.push(self.identify_from_metadata(address, metadata));
            }
        }
        trace!(target: "evm::traces::external", "identified {} addresses", identities.len());
        identities
    }
}

type FetchFuture =
    Pin<Box<dyn Future<Output = (Address, Result<Option<Metadata>, EtherscanError>)>>>;

/// Maximum number of times a single address is retried after a rate limit or a transient
/// Cloudflare block before we give up on it. Bounded so a persistent block can't loop forever.
const MAX_TRANSIENT_RETRIES: u32 = 5;

type Sleep = Pin<Box<dyn Future<Output = ()> + Send>>;

/// The source of time for the identification budget and the rate limit backoff.
///
/// Tests replace it to drive time by hand.
trait Clock: Send + Sync {
    fn now(&self) -> Instant;
    fn sleep(&self, duration: Duration) -> Sleep;
}

/// The [`Clock`] backed by tokio's timers.
struct TokioClock;

impl Clock for TokioClock {
    fn now(&self) -> Instant {
        Instant::now()
    }

    fn sleep(&self, duration: Duration) -> Sleep {
        Box::pin(tokio::time::sleep(duration))
    }
}

/// A rate limit aware fetcher.
///
/// Fetches information about multiple addresses concurrently, while respecting rate limits.
struct ExternalFetcher {
    /// The fetcher
    fetcher: Arc<dyn ExternalFetcherT>,
    /// The time we wait if we hit the rate limit
    timeout: Duration,
    /// The backoff we are currently waiting for before making a new request
    backoff: Option<Sleep>,
    clock: Arc<dyn Clock>,
    /// The maximum amount of requests to send concurrently
    concurrency: usize,
    /// The addresses we have yet to make requests for
    queue: Vec<Address>,
    /// The in progress requests
    in_progress: FuturesUnordered<FetchFuture>,
    /// Per-address retry counter for rate limits and transient Cloudflare blocks.
    attempts: HashMap<Address, u32>,
}

impl ExternalFetcher {
    fn new(
        fetcher: Arc<dyn ExternalFetcherT>,
        to_fetch: &[Address],
        clock: Arc<dyn Clock>,
    ) -> Self {
        Self {
            timeout: fetcher.timeout(),
            backoff: None,
            clock,
            concurrency: fetcher.concurrency(),
            fetcher,
            queue: to_fetch.to_vec(),
            in_progress: FuturesUnordered::new(),
            attempts: HashMap::default(),
        }
    }

    fn queue_next_reqs(&mut self) {
        while self.in_progress.len() < self.concurrency {
            let Some(addr) = self.queue.pop() else { break };
            let fetcher = Arc::clone(&self.fetcher);
            self.in_progress.push(Box::pin(async move {
                trace!(target: "evm::traces::external", ?addr, "fetching info");
                let res = fetcher.fetch(addr).await;
                (addr, res)
            }));
        }
    }

    /// Requeues `addr` after a backoff, unless it already used all of its retries.
    ///
    /// Returns `false` when the address is dropped. A dropped address is not cached, so a
    /// transient failure does not become an "unverified" result.
    fn retry(&mut self, addr: Address) -> bool {
        let attempts = self.attempts.entry(addr).or_default();
        *attempts += 1;
        if *attempts > MAX_TRANSIENT_RETRIES {
            return false;
        }
        self.backoff = Some(self.clock.sleep(self.timeout));
        self.queue.push(addr);
        true
    }
}

impl Stream for ExternalFetcher {
    type Item = (Address, (FetcherKind, Option<Metadata>));

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let pin = self.get_mut();

        let _guard =
            info_span!("evm::traces::external", kind=?pin.fetcher.kind(), "ExternalFetcher")
                .entered();

        if pin.fetcher.invalid_api_key().load(Ordering::Relaxed) {
            return Poll::Ready(None);
        }

        loop {
            if let Some(mut backoff) = pin.backoff.take()
                && backoff.as_mut().poll(cx).is_pending()
            {
                pin.backoff = Some(backoff);
                return Poll::Pending;
            }

            pin.queue_next_reqs();

            let mut made_progress_this_iter = false;
            match pin.in_progress.poll_next_unpin(cx) {
                Poll::Pending => {}
                Poll::Ready(None) => return Poll::Ready(None),
                Poll::Ready(Some((addr, res))) => {
                    made_progress_this_iter = true;
                    match res {
                        Ok(metadata) => {
                            return Poll::Ready(Some((addr, (pin.fetcher.kind(), metadata))));
                        }
                        Err(EtherscanError::ContractCodeNotVerified(_)) => {
                            return Poll::Ready(Some((addr, (pin.fetcher.kind(), None))));
                        }
                        Err(EtherscanError::RateLimitExceeded) => {
                            if pin.retry(addr) {
                                warn!(target: "evm::traces::external", "rate limit exceeded, backing off");
                            } else {
                                warn!(target: "evm::traces::external", "rate limit exceeded, giving up on address");
                            }
                        }
                        Err(EtherscanError::InvalidApiKey) => {
                            warn!(target: "evm::traces::external", "invalid api key");
                            // mark key as invalid
                            pin.fetcher.invalid_api_key().store(true, Ordering::Relaxed);
                            return Poll::Ready(None);
                        }
                        Err(EtherscanError::ChainNotSupported(chain)) => {
                            warn!(target: "evm::traces::external", %chain, "chain not supported");
                            // No address on this chain can resolve, so stop using the fetcher.
                            pin.fetcher.invalid_api_key().store(true, Ordering::Relaxed);
                            return Poll::Ready(None);
                        }
                        Err(EtherscanError::BlockedByCloudflare) => {
                            // A Cloudflare block is transient rate limiting (often triggered
                            // by request bursts), not a permanent failure like an invalid key.
                            // Back off and retry the address a bounded number of times instead
                            // of aborting the whole stream, which would abandon every still-
                            // queued address and leave traces only partially decoded (#9880).
                            if pin.retry(addr) {
                                warn!(target: "evm::traces::external", "blocked by cloudflare, backing off");
                            } else {
                                warn!(target: "evm::traces::external", "blocked by cloudflare, giving up on address");
                                // No conclusion: do not turn a transient outage into a cached
                                // "unverified" result.
                            }
                        }
                        Err(err) => {
                            warn!(target: "evm::traces::external", ?err, "could not get info");
                            // Only ContractCodeNotVerified is a conclusive negative result.
                        }
                    }
                }
            }

            if !made_progress_this_iter {
                return Poll::Pending;
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FetcherKind {
    Etherscan,
    Sourcify,
}

#[async_trait::async_trait]
trait ExternalFetcherT: Send + Sync {
    fn kind(&self) -> FetcherKind;
    fn timeout(&self) -> Duration;
    fn concurrency(&self) -> usize;
    fn invalid_api_key(&self) -> &AtomicBool;
    async fn fetch(&self, address: Address) -> Result<Option<Metadata>, EtherscanError>;
}

struct EtherscanFetcher {
    client: foundry_block_explorers::Client,
    invalid_api_key: AtomicBool,
}

impl EtherscanFetcher {
    const fn new(client: foundry_block_explorers::Client) -> Self {
        Self { client, invalid_api_key: AtomicBool::new(false) }
    }
}

#[async_trait::async_trait]
impl ExternalFetcherT for EtherscanFetcher {
    fn kind(&self) -> FetcherKind {
        FetcherKind::Etherscan
    }

    fn timeout(&self) -> Duration {
        Duration::from_secs(1)
    }

    fn concurrency(&self) -> usize {
        5
    }

    fn invalid_api_key(&self) -> &AtomicBool {
        &self.invalid_api_key
    }

    async fn fetch(&self, address: Address) -> Result<Option<Metadata>, EtherscanError> {
        self.client.contract_source_code(address).await.map(|mut metadata| metadata.items.pop())
    }
}

struct SourcifyFetcher {
    client: reqwest::Client,
    chain: Chain,
    url: String,
    invalid_api_key: AtomicBool,
}

impl SourcifyFetcher {
    fn new(chain: Chain) -> Self {
        Self {
            client: reqwest::Client::builder()
                .user_agent(foundry_common::DEFAULT_USER_AGENT)
                .build()
                .expect("Client::builder() with static config cannot fail"),
            chain,
            url: format!("https://sourcify.dev/server/v2/contract/{}", chain.id()),
            invalid_api_key: AtomicBool::new(false),
        }
    }
}

#[async_trait::async_trait]
impl ExternalFetcherT for SourcifyFetcher {
    fn kind(&self) -> FetcherKind {
        FetcherKind::Sourcify
    }

    fn timeout(&self) -> Duration {
        Duration::from_secs(1)
    }

    fn concurrency(&self) -> usize {
        5
    }

    fn invalid_api_key(&self) -> &AtomicBool {
        &self.invalid_api_key
    }

    async fn fetch(&self, address: Address) -> Result<Option<Metadata>, EtherscanError> {
        let url = format!("{url}/{address}?fields=abi,compilation", url = self.url);
        let response = self
            .client
            .get(url)
            .send()
            .await
            .map_err(|e| EtherscanError::Unknown(e.to_string()))?;
        let code = response.status();
        match code.as_u16() {
            // Not verified.
            404 => return Err(EtherscanError::ContractCodeNotVerified(address)),
            // Too many requests.
            429 => return Err(EtherscanError::RateLimitExceeded),
            // Bad request. Only a recognized error code is final; anything else is not cached.
            400 => {
                let error = response
                    .json::<SourcifyError>()
                    .await
                    .map_err(|e| EtherscanError::Unknown(e.to_string()))?;
                return Err(match error.custom_code.as_str() {
                    "unsupported_chain" => EtherscanError::ChainNotSupported(self.chain),
                    "invalid_parameter" => EtherscanError::ContractCodeNotVerified(address),
                    _ => EtherscanError::Unknown(format!("{error:#?}")),
                });
            }
            // An error body would parse as metadata, because every metadata field is optional.
            _ if !code.is_success() => {
                return Err(EtherscanError::Unknown(format!("Sourcify returned {code}")));
            }
            _ => {}
        }
        let metadata = response
            .json::<SourcifyMetadata>()
            .await
            .map_err(|e| EtherscanError::Unknown(e.to_string()))?;
        trace!(target: "evm::traces::external", "Sourcify response for {address}: {metadata:#?}");
        Ok(Some(metadata.into()))
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
#[expect(dead_code)] // Used in Debug.
struct SourcifyError {
    custom_code: String,
    message: String,
    error_id: String,
}

/// Sourcify API response for `/v2/contract/{chainId}/{address}`.
///
/// Deserialize this directly from JSON. `RawValue` does not work inside untagged enums or
/// flattened structs.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
struct SourcifyMetadata {
    #[serde(default)]
    abi: Option<Box<serde_json::value::RawValue>>,
    #[serde(default)]
    compilation: Option<Compilation>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Compilation {
    #[serde(default)]
    compiler_version: String,
    #[serde(default)]
    language: Option<String>,
    #[serde(default)]
    name: String,
}

impl From<SourcifyMetadata> for Metadata {
    fn from(metadata: SourcifyMetadata) -> Self {
        let SourcifyMetadata { abi, compilation } = metadata;
        let (contract_name, compiler_version) = compilation
            .map(|c| {
                let compiler_version = if c
                    .language
                    .as_deref()
                    .is_some_and(|language| language.eq_ignore_ascii_case("vyper"))
                {
                    match c.compiler_version.split_at_checked(6) {
                        Some(("vyper:", _)) => c.compiler_version,
                        Some((prefix, rest)) if prefix.eq_ignore_ascii_case("vyper:") => {
                            format!("vyper:{rest}")
                        }
                        _ => format!("vyper:{}", c.compiler_version),
                    }
                } else {
                    c.compiler_version
                };
                (c.name, compiler_version)
            })
            .unwrap_or_default();
        // Defaulted fields may be fetched from sourcify but we don't make use of them.
        Self {
            source_code: foundry_block_explorers::contract::SourceCodeMetadata::Sources(
                Default::default(),
            ),
            abi: Box::<str>::from(abi.unwrap_or_default()).into(),
            contract_name,
            compiler_version,
            optimization_used: 0,
            runs: 0,
            constructor_arguments: Default::default(),
            evm_version: String::new(),
            library: String::new(),
            license_type: String::new(),
            proxy: 0,
            implementation: None,
            swarm_source: String::new(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::task::ArcWake;
    use std::{
        collections::HashSet as StdHashSet,
        future::pending,
        io::{Read, Write},
        net::TcpListener,
        sync::{
            Mutex,
            atomic::{AtomicUsize, Ordering as AtomicOrdering},
        },
        task::Waker,
    };

    /// A [`Clock`] that moves only when [`ManualClock::run`] has nothing else to do, then jumps to
    /// the earliest pending sleep.
    struct ManualClock {
        start: Instant,
        state: Arc<Mutex<ClockState>>,
    }

    #[derive(Default)]
    struct ClockState {
        elapsed: Duration,
        sleepers: Vec<(Duration, Waker)>,
    }

    struct ManualSleep {
        state: Arc<Mutex<ClockState>>,
        deadline: Duration,
    }

    struct WakeFlag(AtomicBool);

    impl ArcWake for WakeFlag {
        fn wake_by_ref(arc_self: &Arc<Self>) {
            arc_self.0.store(true, AtomicOrdering::Relaxed);
        }
    }

    impl ManualClock {
        fn new() -> Arc<Self> {
            Arc::new(Self { start: Instant::now(), state: Default::default() })
        }

        /// Polls `fut` to completion, jumping to the earliest pending sleep whenever nothing else
        /// can progress.
        fn run<F: Future>(&self, fut: F) -> F::Output {
            let mut fut = pin!(fut);
            let woken = Arc::new(WakeFlag(AtomicBool::new(false)));
            let waker = futures::task::waker(Arc::clone(&woken));
            let mut cx = Context::from_waker(&waker);
            loop {
                woken.0.store(false, AtomicOrdering::Relaxed);
                if let Poll::Ready(output) = fut.as_mut().poll(&mut cx) {
                    return output;
                }
                if woken.0.load(AtomicOrdering::Relaxed) {
                    continue;
                }
                let mut state = self.state.lock().unwrap();
                let next = state.sleepers.iter().map(|(deadline, _)| *deadline).min();
                state.elapsed = state.elapsed.max(next.expect("pending without a sleep"));
                for (_, waker) in state.sleepers.drain(..) {
                    waker.wake();
                }
            }
        }
    }

    impl Clock for ManualClock {
        fn now(&self) -> Instant {
            self.start + self.state.lock().unwrap().elapsed
        }

        fn sleep(&self, duration: Duration) -> Sleep {
            let deadline = self.state.lock().unwrap().elapsed + duration;
            Box::pin(ManualSleep { state: Arc::clone(&self.state), deadline })
        }
    }

    impl Future for ManualSleep {
        type Output = ();

        fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
            let mut state = self.state.lock().unwrap();
            if state.elapsed >= self.deadline {
                return Poll::Ready(());
            }
            state.sleepers.push((self.deadline, cx.waker().clone()));
            Poll::Pending
        }
    }

    struct TestFetcher {
        kind: FetcherKind,
        delay: Option<Duration>,
        clock: Arc<dyn Clock>,
        contract_name: Option<&'static str>,
        calls: Arc<AtomicUsize>,
        invalid: AtomicBool,
    }

    #[async_trait::async_trait]
    impl ExternalFetcherT for TestFetcher {
        fn kind(&self) -> FetcherKind {
            self.kind
        }

        fn timeout(&self) -> Duration {
            Duration::from_millis(1)
        }

        fn concurrency(&self) -> usize {
            1
        }

        fn invalid_api_key(&self) -> &AtomicBool {
            &self.invalid
        }

        async fn fetch(&self, _address: Address) -> Result<Option<Metadata>, EtherscanError> {
            self.calls.fetch_add(1, AtomicOrdering::Relaxed);
            let Some(delay) = self.delay else { return pending().await };
            if !delay.is_zero() {
                self.clock.sleep(delay).await;
            }
            Ok(self.contract_name.map(metadata))
        }
    }

    struct RateLimitedFetcher {
        calls: Arc<AtomicUsize>,
        invalid: AtomicBool,
    }

    #[async_trait::async_trait]
    impl ExternalFetcherT for RateLimitedFetcher {
        fn kind(&self) -> FetcherKind {
            FetcherKind::Sourcify
        }

        fn timeout(&self) -> Duration {
            Duration::from_millis(5)
        }

        fn concurrency(&self) -> usize {
            1
        }

        fn invalid_api_key(&self) -> &AtomicBool {
            &self.invalid
        }

        async fn fetch(&self, _address: Address) -> Result<Option<Metadata>, EtherscanError> {
            self.calls.fetch_add(1, AtomicOrdering::Relaxed);
            Err(EtherscanError::RateLimitExceeded)
        }
    }

    struct ErrorFetcher {
        calls: Arc<AtomicUsize>,
        invalid: AtomicBool,
    }

    #[async_trait::async_trait]
    impl ExternalFetcherT for ErrorFetcher {
        fn kind(&self) -> FetcherKind {
            FetcherKind::Etherscan
        }

        fn timeout(&self) -> Duration {
            Duration::ZERO
        }

        fn concurrency(&self) -> usize {
            1
        }

        fn invalid_api_key(&self) -> &AtomicBool {
            &self.invalid
        }

        async fn fetch(&self, _address: Address) -> Result<Option<Metadata>, EtherscanError> {
            self.calls.fetch_add(1, AtomicOrdering::Relaxed);
            Err(EtherscanError::Unknown("temporary explorer failure".to_string()))
        }
    }

    fn metadata(contract_name: &str) -> Metadata {
        SourcifyMetadata {
            abi: None,
            compilation: Some(Compilation {
                compiler_version: String::new(),
                language: None,
                name: contract_name.to_string(),
            }),
        }
        .into()
    }

    fn test_identifier(
        fetchers: Vec<Arc<dyn ExternalFetcherT>>,
        remaining_budget: Duration,
    ) -> ExternalIdentifier {
        test_identifier_with_clock(fetchers, remaining_budget, Arc::new(TokioClock))
    }

    fn test_identifier_with_clock(
        fetchers: Vec<Arc<dyn ExternalFetcherT>>,
        remaining_budget: Duration,
        clock: Arc<dyn Clock>,
    ) -> ExternalIdentifier {
        ExternalIdentifier { fetchers, contracts: Default::default(), remaining_budget, clock }
    }

    #[test]
    fn zero_timeout_disables_external_identification() {
        let mut config = Config::default();
        config.tracing.external_identification_timeout = 0;

        assert!(ExternalIdentifier::new(&config, Some(Chain::mainnet())).unwrap().is_none());
    }

    #[test]
    fn alias_for_another_chain_does_not_redirect_lookups() {
        let config = ExternalIdentifierConfig {
            timeout: 1,
            etherscan: serde_json::from_value(serde_json::json!({
                "mainnet": { "key": "key" }
            }))
            .unwrap(),
            etherscan_alias: Some("mainnet".to_string()),
            etherscan_api_key: Some("mainnet".to_string()),
            ..Default::default()
        };

        assert!(config.storage_identifier(Chain::from(8453)).is_none());

        let kinds = |identifier: ExternalIdentifier| {
            identifier.fetchers.iter().map(|fetcher| fetcher.kind()).collect::<Vec<_>>()
        };
        assert_eq!(
            kinds(config.identifier(Some(Chain::from(8453))).unwrap()),
            [FetcherKind::Sourcify]
        );
        assert_eq!(
            kinds(config.identifier(Some(Chain::mainnet())).unwrap()),
            [FetcherKind::Sourcify, FetcherKind::Etherscan]
        );

        // The traced chain's own entry is used instead of the foreign alias.
        let config = ExternalIdentifierConfig {
            etherscan: serde_json::from_value(serde_json::json!({
                "mainnet": { "key": "key" },
                "base": { "key": "key" }
            }))
            .unwrap(),
            ..config
        };
        let (chain, etherscan) =
            config.resolve_explorer(Some(Chain::from(8453)), Some("mainnet"), Some("mainnet"));
        assert_eq!(chain, Some(Chain::from(8453)));
        assert_eq!(etherscan.unwrap().chain, Some(Chain::from(8453)));

        // A chainless alias keeps its explorer URL without clearing the traced chain.
        let config = ExternalIdentifierConfig {
            etherscan: serde_json::from_value(serde_json::json!({
                "custom": { "key": "key", "url": "https://explorer.invalid/api" }
            }))
            .unwrap(),
            etherscan_alias: Some("custom".to_string()),
            etherscan_api_key: Some("custom".to_string()),
            ..config
        };
        assert_eq!(
            kinds(config.identifier(Some(Chain::from(8453))).unwrap()),
            [FetcherKind::Sourcify, FetcherKind::Etherscan]
        );
    }

    /// Fetcher that returns a transient Cloudflare block the first time it sees an address, then
    /// succeeds. Mirrors Etherscan/Cloudflare throttling a burst of concurrent requests.
    struct FlakyCloudflareFetcher {
        seen: Mutex<StdHashSet<Address>>,
        invalid: AtomicBool,
    }

    #[async_trait::async_trait]
    impl ExternalFetcherT for FlakyCloudflareFetcher {
        fn kind(&self) -> FetcherKind {
            FetcherKind::Etherscan
        }
        fn timeout(&self) -> Duration {
            Duration::from_millis(1)
        }
        fn concurrency(&self) -> usize {
            1
        }
        fn invalid_api_key(&self) -> &AtomicBool {
            &self.invalid
        }
        async fn fetch(&self, address: Address) -> Result<Option<Metadata>, EtherscanError> {
            let first_time = self.seen.lock().unwrap().insert(address);
            if first_time { Err(EtherscanError::BlockedByCloudflare) } else { Ok(None) }
        }
    }

    /// Regression test for #9880: a transient Cloudflare block on one address must not abandon the
    /// rest of the queue. Before the fix the fetcher returned `Poll::Ready(None)` on the first
    /// block, ending the stream and leaving later addresses unidentified (partial trace decoding).
    #[tokio::test]
    async fn cloudflare_block_retries_instead_of_abandoning_queue() {
        let addrs: Vec<Address> = (1u8..=4).map(Address::with_last_byte).collect();
        let fetcher: Arc<dyn ExternalFetcherT> = Arc::new(FlakyCloudflareFetcher {
            seen: Mutex::new(StdHashSet::new()),
            invalid: AtomicBool::new(false),
        });

        let collected: Vec<_> =
            ExternalFetcher::new(fetcher, &addrs, Arc::new(TokioClock)).collect().await;

        let got: StdHashSet<Address> = collected.into_iter().map(|(addr, _)| addr).collect();
        let want: StdHashSet<Address> = addrs.into_iter().collect();
        assert_eq!(got, want, "every address must be yielded despite a transient cloudflare block");
    }

    #[test]
    fn timeout_keeps_partial_results_and_opens_circuit() {
        let clock = ManualClock::new();
        let successful_calls = Arc::new(AtomicUsize::new(0));
        let stalled_calls = Arc::new(AtomicUsize::new(0));
        let fetchers: Vec<Arc<dyn ExternalFetcherT>> = vec![
            Arc::new(TestFetcher {
                kind: FetcherKind::Sourcify,
                delay: Some(Duration::ZERO),
                clock: clock.clone(),
                contract_name: Some("PartialResult"),
                calls: Arc::clone(&successful_calls),
                invalid: AtomicBool::new(false),
            }),
            Arc::new(TestFetcher {
                kind: FetcherKind::Etherscan,
                delay: None,
                clock: clock.clone(),
                contract_name: None,
                calls: Arc::clone(&stalled_calls),
                invalid: AtomicBool::new(false),
            }),
        ];
        let mut identifier =
            test_identifier_with_clock(fetchers, Duration::from_millis(20), clock.clone());
        let address = Address::with_last_byte(1);

        clock.run(identifier.fetch_addresses_async(&[address]));

        assert!(identifier.remaining_budget.is_zero());
        assert_eq!(
            identifier.contracts[&address].1.as_ref().unwrap().contract_name,
            "PartialResult"
        );
        assert_eq!(successful_calls.load(AtomicOrdering::Relaxed), 1);
        assert_eq!(stalled_calls.load(AtomicOrdering::Relaxed), 1);

        clock.run(identifier.fetch_addresses_async(&[Address::with_last_byte(2)]));
        assert_eq!(successful_calls.load(AtomicOrdering::Relaxed), 1);
        assert_eq!(stalled_calls.load(AtomicOrdering::Relaxed), 1);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn timeout_returns_partial_identity() {
        let fetchers: Vec<Arc<dyn ExternalFetcherT>> = vec![
            Arc::new(TestFetcher {
                kind: FetcherKind::Sourcify,
                delay: Some(Duration::ZERO),
                clock: Arc::new(TokioClock),
                contract_name: Some("PartialResult"),
                calls: Arc::new(AtomicUsize::new(0)),
                invalid: AtomicBool::new(false),
            }),
            Arc::new(TestFetcher {
                kind: FetcherKind::Etherscan,
                delay: None,
                clock: Arc::new(TokioClock),
                contract_name: None,
                calls: Arc::new(AtomicUsize::new(0)),
                invalid: AtomicBool::new(false),
            }),
        ];
        let mut identifier = test_identifier(fetchers, Duration::from_millis(20));
        let mut node = CallTraceNode::default();
        node.trace.address = Address::with_last_byte(1);

        let identities = identifier.identify_addresses(&[&node]);

        assert_eq!(identities.len(), 1);
        assert_eq!(identities[0].label.as_deref(), Some("PartialResult"));
    }

    #[test]
    fn timeout_budget_is_cumulative_across_fetches() {
        let clock = ManualClock::new();
        let calls = Arc::new(AtomicUsize::new(0));
        let fetcher: Arc<dyn ExternalFetcherT> = Arc::new(TestFetcher {
            kind: FetcherKind::Sourcify,
            delay: Some(Duration::from_millis(20)),
            clock: clock.clone(),
            contract_name: Some("FirstResult"),
            calls: Arc::clone(&calls),
            invalid: AtomicBool::new(false),
        });
        let mut identifier =
            test_identifier_with_clock(vec![fetcher], Duration::from_millis(30), clock.clone());
        let first = Address::with_last_byte(1);
        let second = Address::with_last_byte(2);

        clock.run(identifier.fetch_addresses_async(&[first]));
        assert!(identifier.contracts[&first].1.is_some());
        assert_eq!(identifier.remaining_budget, Duration::from_millis(10));

        clock.run(identifier.fetch_addresses_async(&[second]));
        assert!(identifier.remaining_budget.is_zero());
        assert!(!identifier.contracts.contains_key(&second));
        assert_eq!(calls.load(AtomicOrdering::Relaxed), 2);
    }

    #[test]
    fn metadata_requests_preserve_cumulative_budget() {
        let clock = ManualClock::new();
        let calls = Arc::new(AtomicUsize::new(0));
        let fetcher: Arc<dyn ExternalFetcherT> = Arc::new(TestFetcher {
            kind: FetcherKind::Etherscan,
            delay: None,
            clock: clock.clone(),
            contract_name: None,
            calls: Arc::clone(&calls),
            invalid: AtomicBool::new(false),
        });
        let mut identifier =
            test_identifier_with_clock(vec![fetcher], Duration::from_millis(30), clock.clone());
        let address = Address::with_last_byte(1);

        assert!(
            clock.run(identifier.get_metadata(&[address], Duration::from_millis(10))).is_empty()
        );
        assert_eq!(identifier.remaining_budget, Duration::from_millis(20));
        assert!(clock.run(identifier.get_metadata(&[address], Duration::from_secs(1))).is_empty());
        assert!(identifier.remaining_budget.is_zero());
        assert!(clock.run(identifier.get_metadata(&[address], Duration::from_secs(1))).is_empty());
        assert_eq!(calls.load(AtomicOrdering::Relaxed), 2);
    }

    #[test]
    fn rate_limit_retries_cannot_escape_timeout_budget() {
        let clock = ManualClock::new();
        let calls = Arc::new(AtomicUsize::new(0));
        let fetcher: Arc<dyn ExternalFetcherT> = Arc::new(RateLimitedFetcher {
            calls: Arc::clone(&calls),
            invalid: AtomicBool::new(false),
        });
        let mut identifier =
            test_identifier_with_clock(vec![fetcher], Duration::from_millis(20), clock.clone());

        clock.run(identifier.fetch_addresses_async(&[Address::with_last_byte(1)]));

        assert!(identifier.remaining_budget.is_zero());
        assert!(calls.load(AtomicOrdering::Relaxed) > 1);
    }

    #[test]
    fn rate_limit_retries_are_bounded() {
        let clock = ManualClock::new();
        let calls = Arc::new(AtomicUsize::new(0));
        let fetcher: Arc<dyn ExternalFetcherT> = Arc::new(RateLimitedFetcher {
            calls: Arc::clone(&calls),
            invalid: AtomicBool::new(false),
        });

        let fetched = clock.run(
            ExternalFetcher::new(fetcher, &[Address::with_last_byte(1)], clock.clone())
                .collect::<Vec<_>>(),
        );

        assert!(fetched.is_empty());
        assert_eq!(calls.load(AtomicOrdering::Relaxed), MAX_TRANSIENT_RETRIES as usize + 1);
    }

    struct UnsupportedChainFetcher {
        calls: Arc<AtomicUsize>,
        invalid: AtomicBool,
    }

    #[async_trait::async_trait]
    impl ExternalFetcherT for UnsupportedChainFetcher {
        fn kind(&self) -> FetcherKind {
            FetcherKind::Sourcify
        }

        fn timeout(&self) -> Duration {
            Duration::ZERO
        }

        fn concurrency(&self) -> usize {
            1
        }

        fn invalid_api_key(&self) -> &AtomicBool {
            &self.invalid
        }

        async fn fetch(&self, _address: Address) -> Result<Option<Metadata>, EtherscanError> {
            self.calls.fetch_add(1, AtomicOrdering::Relaxed);
            Err(EtherscanError::ChainNotSupported(Chain::from_id(12345)))
        }
    }

    #[tokio::test]
    async fn unsupported_chain_disables_fetcher() {
        let calls = Arc::new(AtomicUsize::new(0));
        let mut identifier = test_identifier(
            vec![Arc::new(UnsupportedChainFetcher {
                calls: Arc::clone(&calls),
                invalid: AtomicBool::new(false),
            })],
            Duration::from_secs(1),
        );

        identifier
            .fetch_addresses_async(&[Address::with_last_byte(1), Address::with_last_byte(2)])
            .await;
        identifier.fetch_addresses_async(&[Address::with_last_byte(3)]).await;

        assert_eq!(calls.load(AtomicOrdering::Relaxed), 1);
    }

    #[test]
    fn sourcify_skips_local_chains() {
        let config = ExternalIdentifierConfig { timeout: 1, ..Default::default() };

        assert!(config.identifier(Some(Chain::from_id(31337))).is_none());
        assert!(config.identifier(Some(Chain::dev())).is_none());
        assert!(config.identifier(Some(Chain::mainnet())).is_some());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn foundry_addresses_are_not_fetched() {
        let calls = Arc::new(AtomicUsize::new(0));
        let mut identifier = test_identifier(
            vec![Arc::new(TestFetcher {
                kind: FetcherKind::Sourcify,
                delay: Some(Duration::ZERO),
                clock: Arc::new(TokioClock),
                contract_name: None,
                calls: Arc::clone(&calls),
                invalid: AtomicBool::new(false),
            })],
            Duration::from_secs(1),
        );
        let nodes = [CHEATCODE_ADDRESS, HARDHAT_CONSOLE_ADDRESS].map(|address| {
            let mut node = CallTraceNode::default();
            node.trace.address = address;
            node
        });

        assert!(identifier.identify_addresses(&[&nodes[0], &nodes[1]]).is_empty());
        assert_eq!(calls.load(AtomicOrdering::Relaxed), 0);
    }

    /// Serves one HTTP response with `status` and `body`, then returns the Sourcify result.
    async fn sourcify_response(
        status: &'static str,
        body: &'static str,
    ) -> Result<Option<Metadata>, EtherscanError> {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let _ = stream.read(&mut [0; 4096]);
            let response = format!(
                "HTTP/1.1 {status}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            );
            stream.write_all(response.as_bytes()).unwrap();
        });
        let mut fetcher = SourcifyFetcher::new(Chain::mainnet());
        fetcher.url = format!("http://{addr}");
        fetcher.fetch(Address::with_last_byte(1)).await
    }

    async fn sourcify_bad_request(body: &'static str) -> EtherscanError {
        sourcify_response("400 Bad Request", body).await.unwrap_err()
    }

    #[tokio::test]
    async fn sourcify_bad_request_is_final_only_when_recognized() {
        let error =
            sourcify_bad_request(r#"{"customCode":"unsupported_chain","message":"","errorId":""}"#)
                .await;
        assert!(matches!(error, EtherscanError::ChainNotSupported(_)));

        let error =
            sourcify_bad_request(r#"{"customCode":"invalid_parameter","message":"","errorId":""}"#)
                .await;
        assert!(matches!(error, EtherscanError::ContractCodeNotVerified(_)));

        let error =
            sourcify_bad_request(r#"{"customCode":"other","message":"","errorId":""}"#).await;
        assert!(matches!(error, EtherscanError::Unknown(_)));

        let error = sourcify_bad_request("<html>bad request</html>").await;
        assert!(matches!(error, EtherscanError::Unknown(_)));
    }

    #[tokio::test]
    async fn sourcify_metadata_includes_name_and_abi() {
        let metadata = sourcify_response(
            "200 OK",
            r#"{"abi":[{"name":"deposit","type":"function","inputs":[],"outputs":[],"stateMutability":"payable"}],"compilation":{"compilerVersion":"0.4.19+commit.c4cbbb05","name":"WETH9"},"match":"match"}"#,
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(metadata.contract_name, "WETH9");
        assert_eq!(metadata.compiler_version, "0.4.19+commit.c4cbbb05");
        assert!(metadata.abi().unwrap().functions.contains_key("deposit"));

        let metadata = sourcify_response(
            "200 OK",
            r#"{"abi":null,"compilation":{"compilerVersion":"0.8.35+commit.47b9dedd","name":"BeaconRootsPredeploy"},"match":"match"}"#,
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(metadata.contract_name, "BeaconRootsPredeploy");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn sourcify_vyper_metadata_is_skipped_by_get_compiled_contracts() {
        let metadata = sourcify_response(
            "200 OK",
            r#"{"abi":null,"compilation":{"language":"Vyper","compilerVersion":"0.2.4+commit.7949850","name":"Vyper_contract"},"match":"match"}"#,
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(metadata.compiler_version().unwrap().to_string(), "0.2.4+commit.7949850");
        let mut identifier = test_identifier(Vec::new(), Duration::from_secs(1));
        identifier
            .cache_fetched(Address::with_last_byte(1), (FetcherKind::Sourcify, Some(metadata)));

        let sources = identifier.get_compiled_contracts().await.unwrap();
        assert!(sources.sources_by_id.is_empty());
    }

    #[test]
    fn sourcify_language_normalizes_vyper_compiler_version() {
        let cases = [
            (Some("Vyper"), "0.2.4+commit.7949850", "vyper:0.2.4+commit.7949850", true),
            (Some("vyper"), "vyper:0.3.10", "vyper:0.3.10", true),
            (Some("VYPER"), "Vyper:0.3.10", "vyper:0.3.10", true),
            (Some("Vyper"), "", "vyper:", true),
            (Some("Solidity"), "0.8.26+commit.8a97fa7a", "0.8.26+commit.8a97fa7a", false),
            (None, "0.4.19+commit.c4cbbb05", "0.4.19+commit.c4cbbb05", false),
            (None, "vyper:0.2.4", "vyper:0.2.4", true),
        ];

        for (language, version, expected_version, expected_vyper) in cases {
            let body = serde_json::json!({
                "compilation": { "language": language, "compilerVersion": version }
            });
            let metadata =
                Metadata::from(serde_json::from_value::<SourcifyMetadata>(body).unwrap());
            assert_eq!(metadata.compiler_version, expected_version);
            assert_eq!(metadata.is_vyper(), expected_vyper);
        }

        let missing_lang = Metadata::from(
            serde_json::from_str::<SourcifyMetadata>(
                r#"{"compilation":{"compilerVersion":"0.4.19+commit.c4cbbb05"}}"#,
            )
            .unwrap(),
        );
        assert_eq!(missing_lang.compiler_version, "0.4.19+commit.c4cbbb05");
        assert!(!missing_lang.is_vyper());
    }

    #[tokio::test]
    async fn sourcify_server_error_is_not_metadata() {
        let error = sourcify_response(
            "500 Internal Server Error",
            r#"{"customCode":"internal_error","message":"","errorId":""}"#,
        )
        .await
        .unwrap_err();
        assert!(matches!(error, EtherscanError::Unknown(_)));
    }

    #[tokio::test]
    async fn transient_errors_are_not_cached_as_unverified() {
        let calls = Arc::new(AtomicUsize::new(0));
        let mut identifier = test_identifier(
            vec![Arc::new(ErrorFetcher {
                calls: Arc::clone(&calls),
                invalid: AtomicBool::new(false),
            })],
            Duration::from_secs(1),
        );
        let address = Address::with_last_byte(1);

        assert!(identifier.get_metadata(&[address], Duration::from_secs(1)).await.is_empty());
        assert!(identifier.get_metadata(&[address], Duration::from_secs(1)).await.is_empty());
        assert_eq!(calls.load(AtomicOrdering::Relaxed), 2);
    }

    #[test]
    fn etherscan_metadata_takes_precedence() {
        let address = Address::with_last_byte(1);
        let mut identifier = test_identifier(Vec::new(), Duration::ZERO);

        identifier
            .cache_fetched(address, (FetcherKind::Sourcify, Some(metadata("SourcifyResult"))));
        identifier.cache_fetched(address, (FetcherKind::Etherscan, None));
        assert_eq!(
            identifier.contracts[&address].1.as_ref().unwrap().contract_name,
            "SourcifyResult"
        );

        identifier
            .cache_fetched(address, (FetcherKind::Etherscan, Some(metadata("EtherscanResult"))));
        assert_eq!(
            identifier.contracts[&address].1.as_ref().unwrap().contract_name,
            "EtherscanResult"
        );
    }

    #[tokio::test]
    async fn proxy_metadata_preserves_address_identity_and_all_abis() {
        let proxy = Address::with_last_byte(1);
        let implementation_address = Address::with_last_byte(2);
        let mut proxy_metadata = metadata("Proxy");
        proxy_metadata.abi =
            r#"[{"anonymous":false,"inputs":[],"name":"ProxyEvent","type":"event"}]"#.to_string();
        proxy_metadata.proxy = 1;
        proxy_metadata.implementation = Some(implementation_address);
        let mut implementation = metadata("Implementation");
        implementation.abi =
            r#"[{"anonymous":false,"inputs":[],"name":"ImplementationEvent","type":"event"}]"#
                .to_string();
        let mut identifier = test_identifier(Vec::new(), Duration::from_secs(1));
        let identity = identifier.identify_from_metadata(proxy, &proxy_metadata);
        assert_eq!(identity.contract.as_deref(), Some("Proxy"));
        identifier.cache_fetched(proxy, (FetcherKind::Etherscan, Some(proxy_metadata)));
        identifier
            .cache_fetched(implementation_address, (FetcherKind::Etherscan, Some(implementation)));

        let mut results = identifier.get_abis(&[proxy]).await;
        let (result_address, result) = results.pop().unwrap();
        let (abis, complete) = result.unwrap();
        let event_names =
            abis.into_iter().map(|abi| abi.events.into_keys().next().unwrap()).collect::<Vec<_>>();

        assert_eq!(result_address, proxy);
        assert!(complete);
        assert_eq!(event_names, ["ImplementationEvent", "ProxyEvent"]);

        identifier.contracts.remove(&implementation_address);
        let (_, result) = identifier.get_abis(&[proxy]).await.pop().unwrap();
        let (abis, complete) = result.unwrap();
        assert_eq!(abis.len(), 1);
        assert!(!complete);
    }

    #[tokio::test]
    async fn storage_metadata_does_not_follow_explorer_proxy_hints() {
        let proxy = Address::with_last_byte(1);
        let implementation_address = Address::with_last_byte(2);
        let mut proxy_metadata = metadata("Proxy");
        proxy_metadata.proxy = 1;
        proxy_metadata.implementation = Some(implementation_address);
        let mut identifier = test_identifier(Vec::new(), Duration::from_secs(1));
        identifier.cache_fetched(proxy, (FetcherKind::Etherscan, Some(proxy_metadata)));
        identifier.cache_fetched(
            implementation_address,
            (FetcherKind::Etherscan, Some(metadata("CurrentImplementation"))),
        );

        let result = identifier.get_metadata(&[proxy], Duration::from_secs(1)).await;

        assert_eq!(result[&proxy].as_ref().unwrap().contract_name, "Proxy");
        assert_eq!(result.len(), 1);
    }
}
