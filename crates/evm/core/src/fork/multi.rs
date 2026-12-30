//! Support for running multiple fork backends.
//!
//! The design is similar to the single `SharedBackend`, `BackendHandler` but supports multiple
//! concurrently active pairs at once.

use super::{BlobExcessGasAndPrice, BlockEnv, CreateFork, Fork, bal, source_id};
use crate::{evm::EthEvmNetwork, opts::ForkContext};
use alloy_eips::{BlockNumHash, eip7928::BlockAccessList};
use alloy_network::AnyNetwork;
use alloy_primitives::{B256, ChainId, map::HashMap};
use foundry_common::{provider::ProviderBuilder, sh_warn};
use foundry_evm_networks::{NetworkConfigs, NetworkVariant};
use foundry_fork_db::{
    BackendHandler, BlockchainDb, ForkBlock, SharedBackend,
    cache::{BlockchainDbMeta, JsonBlockCacheDB},
};
use futures::{
    FutureExt, StreamExt,
    channel::mpsc::{Receiver, Sender, channel},
    stream::Fuse,
    task::{Context, Poll},
};
use std::{
    collections::BTreeSet,
    fmt::{self, Write},
    fs,
    path::{Path, PathBuf},
    pin::Pin,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
        mpsc::{Sender as OneshotSender, channel as oneshot_channel},
    },
    time::Duration,
};

/// The _unique_ identifier for a specific fork, this could be the name of the network a custom
/// descriptive name.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct ForkId(pub String);

impl ForkId {
    /// Returns the identifier for a Fork from a URL and block number.
    pub fn new(url: &str, num: Option<u64>) -> Self {
        Self::new_with_context(url, num, None)
    }

    fn new_with_context(
        url: &str,
        num: Option<u64>,
        context: Option<&crate::opts::ForkContext>,
    ) -> Self {
        let mut id = url.to_string();
        if let Some(context) = context {
            write!(
                id,
                "#{}:{}:{}:{}:{:?}:{:?}:{:?}:{:?}",
                context.execution_chain_id,
                context.source_chain_id,
                context.network,
                context.network_profile.execution_profile_name(),
                context.hardfork,
                context.instance_id,
                context.source_fork_block_number,
                context.source_fork_block_hash
            )
            .unwrap();
        }
        id.push('@');
        match num {
            Some(n) => write!(id, "{n:#x}").unwrap(),
            None => id.push_str("latest"),
        }
        Self(id)
    }

    /// Returns the identifier for an exactly resolved fork.
    fn resolved(url: &str, fork: &Fork) -> Self {
        let mut id = Self::exact(url, fork, fork.block());
        if fork.state_by_number {
            id.0.push_str("#state-by-number");
        }
        id
    }

    /// Exact rolls always read state by hash, regardless of the parent fork's state mode.
    fn exact(url: &str, fork: &Fork, block: BlockNumHash) -> Self {
        let mut id = Self::new_with_context(url, Some(block.number), Some(&fork.context())).0;
        write!(id, "#{}:{}", block.hash, fork.source_id()).unwrap();
        Self(id)
    }

    /// Returns the identifier of the fork.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for ForkId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

impl<T: Into<String>> From<T> for ForkId {
    fn from(id: T) -> Self {
        Self(id.into())
    }
}

/// Backend and identity returned after creating or rolling a fork.
pub struct ForkResult {
    /// Identifier assigned to the fork.
    pub id: ForkId,
    /// Backend pinned to the resolved fork block.
    pub backend: SharedBackend<AnyNetwork, BlockEnv>,
    /// Exact source and block identity used to construct the backend.
    pub fork: Fork,
}

/// The Sender half of multi fork pair.
/// Can send requests to the `MultiForkHandler` to create forks.
#[derive(Clone, Debug)]
#[must_use]
pub struct MultiFork {
    /// Channel to send `Request`s to the handler.
    handler: Sender<Request>,
    /// Ensures that all rpc resources get flushed properly.
    _shutdown: Arc<ShutDownMultiFork>,
}

impl MultiFork {
    /// Creates a new pair and spawns the `MultiForkHandler` on a background thread.
    pub fn spawn() -> Self {
        Self::spawn_with_forks(HashMap::default(), None)
    }

    /// Starts an independent registry sharing the existing remote caches.
    pub(crate) fn scoped(&self) -> eyre::Result<Self> {
        let (sender, rx) = oneshot_channel();
        self.handler
            .clone()
            .try_send(Request::CloneForks(sender))
            .map_err(|e| eyre::eyre!("{e:?}"))?;
        Ok(Self::spawn_with_forks(rx.recv()?, Some(self._shutdown.clone())))
    }

    fn spawn_with_forks(
        forks: HashMap<ForkId, CreatedFork>,
        parent: Option<Arc<ShutDownMultiFork>>,
    ) -> Self {
        trace!(target: "fork::multi", "spawning multifork");
        let (mut fork, mut handler) = Self::new();
        handler.forks = forks;
        Arc::get_mut(&mut fork._shutdown).unwrap()._parent = parent;

        // Spawn a light-weight thread just for sending and receiving data from the remote
        // client(s).
        let fut = async move {
            // Flush cache every 60s, this ensures that long-running fork tests get their
            // cache flushed from time to time.
            // NOTE: we install the interval here because the `tokio::timer::Interval`
            // requires a rt.
            handler.set_flush_cache_interval(Duration::from_secs(60));
            handler.await
        };
        match tokio::runtime::Handle::try_current() {
            Ok(rt) => _ = rt.spawn(fut),
            Err(_) => {
                trace!(target: "fork::multi", "spawning multifork backend thread");
                _ = std::thread::Builder::new()
                    .name("multi-fork-backend".into())
                    .spawn(move || {
                        tokio::runtime::Builder::new_current_thread()
                            .enable_all()
                            .build()
                            .expect("failed to build tokio runtime")
                            .block_on(fut)
                    })
                    .expect("failed to spawn thread")
            }
        }

        trace!(target: "fork::multi", "spawned MultiForkHandler thread");
        fork
    }

    /// Creates a new pair multi fork pair.
    ///
    /// Use [`spawn`](Self::spawn) instead.
    #[doc(hidden)]
    pub fn new() -> (Self, MultiForkHandler) {
        let (handler, handler_rx) = channel(1);
        let _shutdown =
            Arc::new(ShutDownMultiFork { handler: Some(handler.clone()), _parent: None });
        (Self { handler, _shutdown }, MultiForkHandler::new(handler_rx))
    }

    /// Returns a fork backend.
    ///
    /// If no matching fork backend exists it will be created.
    pub fn create_fork(&self, fork: CreateFork) -> eyre::Result<ForkResult> {
        trace!("Creating new fork, url={}, block={:?}", fork.url, fork.evm_opts.fork_block_number);
        let (sender, rx) = oneshot_channel();
        let req = Request::CreateFork(Box::new(fork), sender);
        self.handler.clone().try_send(req).map_err(|e| eyre::eyre!("{:?}", e))?;
        rx.recv()?
    }

    /// Rolls the block of the fork.
    ///
    /// If no matching fork backend exists it will be created.
    pub fn roll_fork(&self, fork: ForkId, block: u64) -> eyre::Result<ForkResult> {
        trace!(?fork, ?block, "rolling fork");
        let (sender, rx) = oneshot_channel();
        let req = Request::RollFork(fork, block, sender);
        self.handler.clone().try_send(req).map_err(|e| eyre::eyre!("{:?}", e))?;
        rx.recv()?
    }

    /// Rolls to an exact parent block, optionally warming its cache before transaction replay.
    pub(crate) fn roll_fork_exact_with_bal(
        &self,
        fork: ForkId,
        block: BlockNumHash,
        prewarm_bal: bool,
    ) -> eyre::Result<ForkResult> {
        trace!(?fork, ?block, "rolling fork to exact block");
        let (sender, rx) = oneshot_channel();
        let req = Request::RollForkExact(fork, block, prewarm_bal, sender);
        self.handler.clone().try_send(req).map_err(|e| eyre::eyre!("{:?}", e))?;
        rx.recv()?
    }

    /// Returns the corresponding fork if it exists.
    ///
    /// Returns `None` if no matching fork backend is available.
    pub fn get_fork(
        &self,
        id: impl Into<ForkId>,
    ) -> eyre::Result<Option<SharedBackend<AnyNetwork, BlockEnv>>> {
        let id = id.into();
        trace!(?id, "get fork backend");
        let (sender, rx) = oneshot_channel();
        let req = Request::GetFork(id, sender);
        self.handler.clone().try_send(req).map_err(|e| eyre::eyre!("{:?}", e))?;
        Ok(rx.recv()?)
    }

    /// Returns the options used to create the corresponding fork if it exists.
    ///
    /// Returns `None` if no matching fork is available.
    pub fn get_fork_options(&self, id: impl Into<ForkId>) -> eyre::Result<Option<CreateFork>> {
        let (sender, rx) = oneshot_channel();
        let req = Request::GetForkOptions(id.into(), sender);
        self.handler.clone().try_send(req).map_err(|e| eyre::eyre!("{:?}", e))?;
        Ok(rx.recv()?)
    }
}

type CreateFuture = Pin<
    Box<
        dyn Future<
                Output = eyre::Result<(
                    ForkId,
                    CreateFork,
                    Fork,
                    BlockEnv,
                    Option<BlockAccessList>,
                    Option<ChainId>,
                )>,
            > + Send,
    >,
>;
type CreateSender = OneshotSender<eyre::Result<ForkResult>>;

/// Request that's send to the handler.
#[derive(Debug)]
enum Request {
    CloneForks(OneshotSender<HashMap<ForkId, CreatedFork>>),
    /// Creates a new ForkBackend.
    CreateFork(Box<CreateFork>, CreateSender),
    /// Returns the Fork backend for the `ForkId` if it exists.
    GetFork(ForkId, OneshotSender<Option<SharedBackend<AnyNetwork, BlockEnv>>>),
    /// Adjusts the block that's being forked, by creating a new fork at the new block.
    RollFork(ForkId, u64, CreateSender),
    /// Adjusts the fork to an already resolved exact block.
    RollForkExact(ForkId, BlockNumHash, bool, CreateSender),
    /// Shutdowns the entire `MultiForkHandler`, see `ShutDownMultiFork`
    ShutDown(OneshotSender<()>),
    /// Returns the options used to create the `ForkId` if it exists.
    GetForkOptions(ForkId, OneshotSender<Option<CreateFork>>),
}

enum ForkTask {
    /// Contains the future that will establish a new fork.
    Create {
        future: CreateFuture,
        id: ForkId,
        prewarm_bal: bool,
        no_fork_bal: bool,
        sender: CreateSender,
        additional_senders: Vec<CreateSender>,
    },
}

/// The type that manages connections in the background.
#[must_use = "futures do nothing unless polled"]
pub struct MultiForkHandler {
    /// Incoming requests from the `MultiFork`.
    incoming: Fuse<Receiver<Request>>,

    /// All active handlers.
    ///
    /// It's expected that this list will be rather small (<10).
    handlers: Vec<(ForkId, BackendHandler<AnyNetwork, BlockEnv>)>,

    // tasks currently in progress
    pending_tasks: Vec<ForkTask>,

    /// All _unique_ forkids mapped to their corresponding backend.
    ///
    /// Note: The backend can be shared by multiple ForkIds if the target the same provider and
    /// block number.
    forks: HashMap<ForkId, CreatedFork>,

    /// Optional periodic interval to flush rpc cache.
    flush_cache_interval: Option<tokio::time::Interval>,

    /// Prefetch workers of the backends created by this handler.
    prefetches: Vec<super::prefetch::Prefetch>,

    /// Chain IDs of fork sources that answered `anvil_nodeInfo` with method-not-found, keyed by
    /// the source's URL, headers and JWT.
    ///
    /// Such an identity is the chain ID alone, so later forks of the same source reuse it instead
    /// of probing `anvil_nodeInfo` and `eth_chainId` around each block request. Entries are never
    /// invalidated, so a URL that later serves another chain or an Anvil node keeps its first
    /// chain ID until the handler shuts down.
    non_anvil_sources: HashMap<B256, ChainId>,
}

impl MultiForkHandler {
    fn new(incoming: Receiver<Request>) -> Self {
        Self {
            incoming: incoming.fuse(),
            handlers: Default::default(),
            pending_tasks: Default::default(),
            forks: Default::default(),
            flush_cache_interval: None,
            prefetches: Default::default(),
            non_anvil_sources: Default::default(),
        }
    }

    /// Sets the interval after which all rpc caches should be flushed periodically.
    pub fn set_flush_cache_interval(&mut self, period: Duration) -> &mut Self {
        self.flush_cache_interval =
            Some(tokio::time::interval_at(tokio::time::Instant::now() + period, period));
        self
    }

    /// Returns the list of additional senders of a matching task for the given id, if any.
    fn find_in_progress_task(
        &mut self,
        id: &ForkId,
        prewarm_bal: bool,
        no_fork_bal: bool,
    ) -> Option<&mut Vec<CreateSender>> {
        for ForkTask::Create {
            id: in_progress,
            prewarm_bal: pending_prewarm,
            no_fork_bal: pending_opt_out,
            additional_senders,
            ..
        } in &mut self.pending_tasks
        {
            if in_progress == id
                && *pending_prewarm == prewarm_bal
                && *pending_opt_out == no_fork_bal
            {
                return Some(additional_senders);
            }
        }
        None
    }

    fn create_fork(&mut self, fork: CreateFork, sender: CreateSender) {
        self.create_fork_with_identity(fork, None, false, None, sender);
    }

    fn create_fork_with_identity(
        &mut self,
        fork: CreateFork,
        expected_identity: Option<ForkContext>,
        prewarm_bal: bool,
        exact_block: Option<(Fork, BlockNumHash)>,
        sender: CreateSender,
    ) {
        let no_fork_bal = fork.evm_opts.no_fork_bal;
        let prewarm_bal = prewarm_bal && !no_fork_bal;
        let resolved_id =
            exact_block.as_ref().map(|(parent, block)| ForkId::exact(&fork.url, parent, *block));
        trace!(?resolved_id, "creating fork");

        // Only deduplicate requests that already carry an exact identity. Unresolved requests at
        // the same URL and height can resolve to different blocks across a reorganization.
        if let Some(fork_id) = &resolved_id
            && let Some(in_progress) = self.find_in_progress_task(fork_id, prewarm_bal, no_fork_bal)
        {
            in_progress.push(sender);
            return;
        }

        let already_prewarmed = resolved_id
            .as_ref()
            .and_then(|id| self.forks.get(id))
            .is_some_and(|fork| fork.bal_prewarmed.load(Ordering::Relaxed));

        // Need to create a new fork.
        let task_id =
            resolved_id.unwrap_or_else(|| ForkId::new(&fork.url, fork.evm_opts.fork_block_number));
        let needs_bal = prewarm_bal && !already_prewarmed;
        let source = source_id(
            &fork.url,
            fork.evm_opts.fork_source_headers(),
            fork.evm_opts.rpc_jwt.as_deref(),
        );
        let non_anvil_chain_id = self.non_anvil_sources.get(&source).copied();
        let future = Box::pin(create_fork(
            fork,
            expected_identity,
            needs_bal,
            exact_block,
            non_anvil_chain_id,
        ));
        self.pending_tasks.push(ForkTask::Create {
            future,
            id: task_id,
            prewarm_bal,
            no_fork_bal,
            sender,
            additional_senders: Vec::new(),
        });
    }

    fn insert_new_fork(
        &mut self,
        fork_id: ForkId,
        fork: CreatedFork,
        sender: CreateSender,
        additional_senders: Vec<CreateSender>,
    ) {
        self.forks.insert(fork_id.clone(), fork.clone());
        let resolved = fork.fork.clone();
        let _ = sender.send(Ok(ForkResult {
            id: fork_id.clone(),
            backend: fork.backend.clone(),
            fork: resolved.clone(),
        }));

        // Notify all additional senders and track unique forkIds.
        for sender in additional_senders {
            let next_fork_id = fork.inc_senders(fork_id.clone());
            self.forks.insert(next_fork_id.clone(), fork.clone());
            let _ = sender.send(Ok(ForkResult {
                id: next_fork_id,
                backend: fork.backend.clone(),
                fork: resolved.clone(),
            }));
        }
    }

    fn on_request(&mut self, req: Request) {
        match req {
            Request::CloneForks(sender) => {
                let _ = sender.send(self.forks.clone());
            }
            Request::CreateFork(fork, sender) => self.create_fork(*fork, sender),
            Request::GetFork(fork_id, sender) => {
                let fork = self.forks.get(&fork_id).map(|f| f.backend.clone());
                let _ = sender.send(fork);
            }
            Request::RollFork(fork_id, block, sender) => {
                if let Some(fork) = self.forks.get(&fork_id) {
                    trace!(target: "fork::multi", "rolling {} to {}", fork_id, block);
                    let expected_identity = Some(fork.fork.context());
                    let mut opts = fork.opts.clone();
                    opts.evm_opts.fork_block_number = Some(block);
                    opts.evm_opts.fork_block_number_is_inferred = false;
                    self.create_fork_with_identity(opts, expected_identity, false, None, sender)
                } else {
                    let _ =
                        sender.send(Err(eyre::eyre!("No matching fork exists for {}", fork_id)));
                }
            }
            Request::RollForkExact(fork_id, block, prewarm_bal, sender) => {
                if let Some(fork) = self.forks.get(&fork_id) {
                    trace!(target: "fork::multi", "rolling {} to exact block {:?}", fork_id, block);
                    let mut opts = fork.opts.clone();
                    opts.evm_opts.fork_block_number = Some(block.number);
                    opts.evm_opts.fork_state_by_number = false;
                    opts.evm_opts.fork_block_number_is_inferred = false;
                    self.create_fork_with_identity(
                        opts,
                        None,
                        prewarm_bal,
                        Some((fork.fork.clone(), block)),
                        sender,
                    )
                } else {
                    let _ =
                        sender.send(Err(eyre::eyre!("No matching fork exists for {}", fork_id)));
                }
            }
            Request::ShutDown(sender) => {
                trace!(target: "fork::multi", "received shutdown signal");
                // We're emptying all fork backends, this way we ensure all caches get flushed.
                self.forks.clear();
                self.handlers.clear();
                // Reads fail once the handlers are gone, so the workers exit promptly, and the
                // last of them flushes the cache before the shutdown completes.
                for prefetch in self.prefetches.drain(..) {
                    prefetch.stop();
                }
                let _ = sender.send(());
            }
            Request::GetForkOptions(fork_id, sender) => {
                let fork = self.forks.get(&fork_id).map(|f| f.opts.clone());
                let _ = sender.send(fork);
            }
        }
    }
}

// Drives all handler to completion.
// This future will finish once all underlying BackendHandler are completed.
impl Future for MultiForkHandler {
    type Output = ();

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.get_mut();

        // Receive new requests.
        loop {
            match this.incoming.poll_next_unpin(cx) {
                Poll::Ready(Some(req)) => this.on_request(req),
                Poll::Ready(None) => {
                    // Channel closed, but we still need to drive the fork handlers to completion.
                    trace!(target: "fork::multi", "request channel closed");
                    break;
                }
                Poll::Pending => break,
            }
        }

        // Advance all tasks.
        for n in (0..this.pending_tasks.len()).rev() {
            let task = this.pending_tasks.swap_remove(n);
            match task {
                ForkTask::Create {
                    mut future,
                    id,
                    prewarm_bal,
                    no_fork_bal,
                    sender,
                    additional_senders,
                } => {
                    if let Poll::Ready(resp) = future.poll_unpin(cx) {
                        let resp = resp.and_then(|created| {
                            let (fork_id, opts, resolved, block_env, mut bal, non_anvil) = created;
                            if let Some(chain_id) = non_anvil {
                                this.non_anvil_sources.insert(resolved.source_id(), chain_id);
                            }
                            let (fork_id, fork) = if let Some(mut cached) =
                                this.forks.get(&fork_id).cloned()
                            {
                                if bal.is_some()
                                    && resolved.fingerprint() != cached.fork.fingerprint()
                                {
                                    debug!(target: "backend::fork", "ignoring fork BAL for a different cache identity");
                                    bal = None;
                                }
                                // Share the remote cache, RPC client, and block while retaining
                                // this consumer's selector, execution environment, and BAL
                                // policy. The fork ID includes the block hash, so the cached
                                // block is the same block.
                                cached.opts = opts;
                                cached.fork = Fork {
                                    client: cached.fork.client,
                                    block: cached.fork.block,
                                    ..resolved
                                };
                                (cached.inc_senders(fork_id), cached)
                            } else {
                                // Only a new backend loads the disk cache.
                                let (backend, handler) =
                                    create_backend(&opts, &resolved, &block_env)?;
                                // Only a fork of `latest` starts cold on each new head; rolls and
                                // pinned blocks do not prefetch. Prefetching reads older cache
                                // files, so it follows the disk caching settings.
                                let evm_opts = &opts.evm_opts;
                                if evm_opts.fork_prefetch
                                    && opts.enable_caching
                                    && !resolved.state_by_number
                                    && (evm_opts.fork_block_number.is_none()
                                        || evm_opts.fork_block_number_is_inferred)
                                {
                                    this.prefetches.extend(super::prefetch::spawn(
                                        &resolved,
                                        &backend,
                                        opts.chain_cache_dir(resolved.context().source_chain_id),
                                    ));
                                }
                                this.handlers.push((fork_id.clone(), handler));
                                (fork_id, CreatedFork::new(opts, resolved, backend))
                            };
                            Ok((fork_id, fork, bal))
                        });
                        match resp {
                            Ok((fork_id, fork, bal)) => {
                                // Apply only after choosing the backend, including an existing
                                // cache.
                                if let Some(bal) = bal {
                                    bal::cache_bal(&fork.backend.data(), bal);
                                    fork.bal_prewarmed.store(true, Ordering::Relaxed);
                                }
                                this.insert_new_fork(fork_id, fork, sender, additional_senders);
                            }
                            Err(err) => {
                                for sender in additional_senders {
                                    let _ = sender.send(Err(eyre::eyre!("{err}")));
                                }
                                // The first requester gets the error itself, so callers can
                                // tell why the RPC failed. Wrapping it in its full text keeps
                                // the printed error unchanged.
                                let message = err.to_string();
                                let _ = sender.send(Err(err.wrap_err(message)));
                            }
                        }
                    } else {
                        this.pending_tasks.push(ForkTask::Create {
                            future,
                            id,
                            prewarm_bal,
                            no_fork_bal,
                            sender,
                            additional_senders,
                        });
                    }
                }
            }
        }

        // Advance all handlers.
        for n in (0..this.handlers.len()).rev() {
            let (id, mut handler) = this.handlers.swap_remove(n);
            match handler.poll_unpin(cx) {
                Poll::Ready(_) => {
                    trace!(target: "fork::multi", "fork {:?} completed", id);
                }
                Poll::Pending => {
                    this.handlers.push((id, handler));
                }
            }
        }

        if this.handlers.is_empty() && this.incoming.is_done() {
            trace!(target: "fork::multi", "completed");
            return Poll::Ready(());
        }

        // Periodically flush cached RPC state.
        if this
            .flush_cache_interval
            .as_mut()
            .map(|interval| interval.poll_tick(cx).is_ready())
            .unwrap_or_default()
            && !this.forks.is_empty()
        {
            trace!(target: "fork::multi", "tick flushing caches");
            // Only the registry owning a handler flushes its cache, once per backend.
            let forks = this
                .handlers
                .iter()
                .filter_map(|(id, _)| this.forks.get(id))
                .map(|fork| fork.backend.clone())
                .collect::<Vec<_>>();
            // Flush this on new thread to not block here.
            std::thread::Builder::new()
                .name("flusher".into())
                .spawn(move || {
                    for fork in forks {
                        fork.flush_cache();
                    }
                })
                .expect("failed to spawn thread");
        }

        Poll::Pending
    }
}

/// Tracks the created Fork
#[derive(Debug, Clone)]
struct CreatedFork {
    /// How the fork was initially created.
    opts: CreateFork,
    /// The immutable remote fork owned by this backend.
    fork: Fork,
    /// Copy of the sender.
    backend: SharedBackend<AnyNetwork, BlockEnv>,
    /// How many consumers there are, since a `SharedBacked` can be used by multiple
    /// consumers.
    num_senders: Arc<AtomicUsize>,
    /// Whether this exact shared backend has successfully received a validated parent BAL.
    bal_prewarmed: Arc<AtomicBool>,
}

impl CreatedFork {
    pub fn new(opts: CreateFork, fork: Fork, backend: SharedBackend<AnyNetwork, BlockEnv>) -> Self {
        Self {
            opts,
            fork,
            backend,
            num_senders: Arc::new(AtomicUsize::new(1)),
            bal_prewarmed: Arc::default(),
        }
    }

    /// Increment senders and return unique identifier of the fork.
    fn inc_senders(&self, fork_id: ForkId) -> ForkId {
        format!(
            "{}-{}",
            fork_id.as_str(),
            self.num_senders.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        )
        .into()
    }
}

/// A type that's used to signaling the `MultiForkHandler` when it's time to shut down.
///
/// This is essentially a sync on drop, so that the `MultiForkHandler` can flush all rpc cashes.
///
/// This type intentionally does not implement `Clone` since it's intended that there's only once
/// instance.
#[derive(Debug)]
struct ShutDownMultiFork {
    handler: Option<Sender<Request>>,
    // Keep shared backend handlers alive until this registry has shut down.
    _parent: Option<Arc<Self>>,
}

impl Drop for ShutDownMultiFork {
    fn drop(&mut self) {
        trace!(target: "fork::multi", "initiating shutdown");
        let (sender, rx) = oneshot_channel();
        let req = Request::ShutDown(sender);
        if let Some(mut handler) = self.handler.take()
            && handler.try_send(req).is_ok()
        {
            let _ = rx.recv();
            trace!(target: "fork::cache", "multifork backend shutdown");
        }
    }
}

/// Creates a new fork.
///
/// This resolves the fork block and environment through the endpoint. The handler creates the
/// backend with [`create_backend`] only if no backend exists for the fork ID.
async fn create_fork(
    mut fork: CreateFork,
    expected_identity: Option<ForkContext>,
    prewarm_bal: bool,
    exact_block: Option<(Fork, BlockNumHash)>,
    non_anvil_chain_id: Option<ChainId>,
) -> eyre::Result<(ForkId, CreateFork, Fork, BlockEnv, Option<BlockAccessList>, Option<ChainId>)> {
    // Ensure evm_opts reflects the fork URL (may differ from the resolved CreateFork url when
    // created via cheatcodes, where evm_opts is cloned from the base config).
    let execution_networks = fork.evm_opts.networks;
    let require_endpoint_family_match =
        fork.evm_opts.fork_network_is_inferred || !execution_networks.has_network_selection();
    let targets_new_endpoint =
        fork.evm_opts.fork_url.as_ref().is_some_and(|endpoint| endpoint != &fork.url)
            || fork
                .evm_opts
                .fork_endpoint
                .as_ref()
                .is_some_and(|identity| identity.endpoint != fork.url);
    if targets_new_endpoint {
        // The EVM implementation is already fixed, so use its family as the fallback for a custom
        // endpoint without metadata. Clear identity and chain values inferred from the old URL;
        // authoritative metadata from the new endpoint is still checked below.
        fork.evm_opts.fork_endpoint = None;
        fork.evm_opts.expected_fork_endpoint = None;
        fork.evm_opts.fork_network_is_inferred = false;
        if fork.evm_opts.fork_chain_id_is_inferred {
            fork.evm_opts.env.chain_id = None;
            fork.evm_opts.fork_chain_id_is_inferred = false;
        }
        if fork.evm_opts.fork_block_number_is_inferred {
            fork.evm_opts.fork_block_number = None;
            fork.evm_opts.fork_block_number_is_inferred = false;
        }
    }
    fork.evm_opts.fork_url = Some(fork.url.clone());
    if let Some(chain_id) = non_anvil_chain_id {
        fork.evm_opts.reuse_non_anvil_endpoint(chain_id);
    }

    // Initialise the fork environment.
    // Here we use [`AnyNetwork`] to maximize compatibility with custom chains, aligned with
    // `EvmOpts::env` impl.
    let resolved = if let Some((parent, block)) = exact_block {
        let provider = parent.provider::<AnyNetwork>();
        fork.evm_opts.check_fork_endpoint(&provider, &parent).await?;
        let fork_state = parent.at_block(block).await?;
        fork.evm_opts.check_fork_endpoint(&provider, &fork_state).await?;
        fork_state
    } else {
        fork.evm_opts.prepare_fork().await?.expect("fork URL is configured")
    };
    let any_provider = resolved.provider::<AnyNetwork>();
    let fork_context = resolved.context();
    let evm_env = fork.evm_opts.fork_env_from_block::<EthEvmNetwork, AnyNetwork>(
        fork.evm_opts.chain_id_override().unwrap_or(fork_context.execution_chain_id),
        fork_context.source_chain_id,
        &resolved.block,
    );
    // An endpoint without Anvil node info takes an explicitly selected network as its profile, so
    // its recognized chain ID decides the family it belongs to. Fork contexts require a recognized
    // hardfork, so a reported hardfork means node info reported the family.
    let chain = fork_context.source_chain_id;
    let source = match NetworkVariant::from_known_chain_id(chain) {
        Ok(Some(network)) if fork_context.hardfork.is_none() => {
            NetworkConfigs::default().with_rpc_identity(network, chain)
        }
        _ => fork_context.network_profile,
    };
    // Warn once per source chain and family pair.
    static WARNED: Mutex<BTreeSet<(u64, &str, &str)>> = Mutex::new(BTreeSet::new());
    let (fork_family, selected) =
        (source.execution_profile_name(), execution_networks.execution_profile_name());
    if !execution_networks.supports_fork_source(&source) {
        eyre::ensure!(
            !require_endpoint_family_match,
            "cannot create a `{fork_family}` fork with an EVM instantiated for `{selected}`; run the script with --rpc-url pointing to the forked chain to select its EVM"
        );
        // An explicit network selection is kept even when the fork belongs to another family, so
        // warn instead of failing.
        if WARNED.lock().unwrap().insert((chain, fork_family, selected)) {
            let _ = sh_warn!(
                "fork of chain {chain} belongs to `{fork_family}`, but the selected network is `{selected}`, so the fork runs with `{selected}` rules"
            );
        }
    } else if !execution_networks.has_network_selection()
        && source.execution_family_name() != execution_networks.execution_family_name()
        && {
            let available = execution_networks.precompiles(None);
            let available = available.values().collect::<BTreeSet<_>>();
            source
                .precompiles(fork_context.hardfork)
                .values()
                .any(|address| !available.contains(address))
        }
        && WARNED.lock().unwrap().insert((chain, fork_family, selected))
    {
        // Without a network selection the EVM keeps its default family, which can read the fork's
        // state but lacks some of its network's precompiles.
        // Families are what `--network` selects, so the advice names a valid selector.
        let (fork_family, selected) =
            (source.execution_family_name(), execution_networks.execution_family_name());
        let _ = sh_warn!(
            "fork of chain {chain} belongs to `{fork_family}`, but the selected network is `{selected}`, so some `{fork_family}` precompiles are unavailable. Set `network = \"{fork_family}\"` in foundry.toml or pass `--network {fork_family}`"
        );
    }
    if let Some(expected) = expected_identity {
        eyre::ensure!(
            fork_context.has_same_endpoint_identity(expected),
            "fork endpoint identity changed while the fork was being rolled"
        );
    }
    let bal = if prewarm_bal {
        bal::prepare(&any_provider, &resolved, &resolved.block).await
    } else {
        None
    };
    // A fork that reused a cached identity skipped the probes. Otherwise a failed `anvil_nodeInfo`
    // probe also resolves without Anvil identity, so only a source that answers it with
    // method-not-found is cached as non-Anvil. A prepared BAL already proved that.
    let confirmed_non_anvil = (fork.evm_opts.fork_endpoint.is_none()
        && fork_context.hardfork.is_none()
        && (bal.is_some() || bal::immutable_source(&any_provider).await))
        .then_some(fork_context.execution_chain_id);
    let fork_id = ForkId::resolved(&fork.url, &resolved);

    let block_env = cache_block_env(&evm_env.block, resolved.block.header.excess_blob_gas);
    Ok((fork_id, fork, resolved, block_env, bal, confirmed_non_anvil))
}

/// Creates the backend of a resolved fork.
///
/// This loads the disk cache of the fork block, so it only runs for a new fork ID.
fn create_backend(
    fork: &CreateFork,
    resolved: &Fork,
    block_env: &BlockEnv,
) -> eyre::Result<(SharedBackend<AnyNetwork, BlockEnv>, BackendHandler<AnyNetwork, BlockEnv>)> {
    let fork_context = resolved.context();
    let number = resolved.number();
    let account_fetch_policy = crate::backend::account_fetch_policy_for_source(
        fork_context.source_chain_id,
        fork_context.network_profile,
    );
    let meta = BlockchainDbMeta::new(block_env.clone(), fork.url.clone())
        .with_fork_identity(resolved.hash(), resolved.source_id())
        .with_account_fetch_policy(account_fetch_policy);

    // Determine the cache path if caching is enabled.
    // Number-addressed state can follow a replacement block, so keep it in memory only.
    let cache_path = if fork.enable_caching && !resolved.state_by_number {
        fork.chain_cache_dir(fork_context.source_chain_id)
            .map(|dir| block_cache_file(&dir, number, resolved.source_id()))
    } else {
        None
    };

    let provider = resolved.provider::<AnyNetwork>();
    let db = BlockchainDb::new(meta, cache_path);
    let anchor = ForkBlock::with_rpc_number(
        block_env.number.saturating_to(),
        resolved.number(),
        resolved.hash(),
    );
    let (backend, handler) = if resolved.state_by_number {
        SharedBackend::new_with_anchor_by_number(provider, db, anchor)?
    } else {
        SharedBackend::new_with_anchor(provider, db, anchor)?
    };
    if ProviderBuilder::<AnyNetwork>::new(&fork.url).is_http() {
        backend.enable_account_batching()?;
    }
    Ok((backend, handler))
}

/// Returns the name of a block's cache file for the endpoint identified by `source_id`.
pub(super) fn cache_file_name(source_id: B256) -> String {
    format!("storage-{source_id:x}.json")
}

/// Returns the cache file of a block in a chain cache directory, `<block>/storage-<source>.json`,
/// so each endpoint keeps its own state of the block, as anvil does.
///
/// Returns a cache file an earlier version kept at `<block>` when it cannot be moved, such as in a
/// read-only cache, and holds this endpoint's state.
fn block_cache_file(chain_dir: &Path, number: u64, source_id: B256) -> PathBuf {
    let dir = chain_dir.join(number.to_string());
    if dir.is_file() {
        migrate_legacy_cache_file(&dir);
        if dir.is_file() && legacy_source_id(&dir) == Some(source_id) {
            return dir;
        }
    }
    dir.join(cache_file_name(source_id))
}

/// Returns the endpoint a cache file records.
fn legacy_source_id(path: &Path) -> Option<B256> {
    JsonBlockCacheDB::<BlockEnv>::load(path).ok()?.meta().read().source_id
}

/// Moves the cache file an earlier version kept where a block's folder goes into that folder,
/// named after the endpoint it records. Removes it when it records none or cannot be moved.
fn migrate_legacy_cache_file(dir: &Path) {
    // A unique name keeps concurrent migrations apart. Another process may have moved the file
    // and created the folder since it was checked, so put a folder back.
    let tmp = dir.with_extension(format!("{:x}.legacy", B256::random()));
    if fs::rename(dir, &tmp).is_err() {
        return;
    }
    if !tmp.is_file() {
        let _ = fs::rename(&tmp, dir);
        return;
    }
    if let Some(source_id) = legacy_source_id(&tmp)
        && fs::create_dir_all(dir).is_ok()
        && fs::rename(&tmp, dir.join(cache_file_name(source_id))).is_ok()
    {
        return;
    }
    let _ = fs::remove_file(&tmp);
}

/// Returns the block environment recorded in the fork cache's metadata.
///
/// The disk cache keeps the block environment layout written before evm2, so existing caches stay
/// valid.
/// `excess_blob_gas` is the fork header's, which evm2 only keeps as the blob base fee.
fn cache_block_env(block: &evm2::env::BlockEnv, excess_blob_gas: Option<u64>) -> BlockEnv {
    let mut env = BlockEnv {
        number: block.number,
        beneficiary: block.beneficiary,
        timestamp: block.timestamp,
        gas_limit: block.gas_limit.saturating_to(),
        basefee: block.basefee.saturating_to(),
        difficulty: block.difficulty,
        prevrandao: Some(block.prevrandao.into()),
        slot_num: block.slot_num.saturating_to(),
        ..Default::default()
    };
    if let Some(excess_blob_gas) = excess_blob_gas {
        env.blob_excess_gas_and_price = Some(BlobExcessGasAndPrice {
            excess_blob_gas,
            blob_gasprice: block.blob_basefee.saturating_to(),
        });
    }
    env
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::opts::EvmOpts;
    use alloy_chains::NamedChain;
    use alloy_eips::{
        eip7691::BLOB_GASPRICE_UPDATE_FRACTION_PECTRA,
        eip7928::{AccountChanges, BlockAccessIndex, SlotChanges, StorageChange},
    };
    use alloy_network::{AnyHeader, AnyRpcBlock, AnyRpcHeader, TransactionBuilder};
    use alloy_primitives::{Address, U256, bytes};
    use alloy_provider::{Provider, ProviderBuilder, mock::Asserter};
    use alloy_rpc_types::{Block, TransactionRequest};
    use alloy_serde::WithOtherFields;
    use foundry_common::provider::get_http_provider;
    use foundry_config::{Config, cache::StorageCachingConfig};
    use foundry_fork_db::AccountFetchPolicy;
    use foundry_test_utils::rpc::{
        spawn_rpc_proxy_method_error_after_when_enabled, spawn_rpc_proxy_method_not_found_before,
        spawn_rpc_proxy_recording_method,
    };
    use futures::{channel::oneshot, task::noop_waker_ref};
    use std::sync::mpsc::{Receiver as OneshotReceiver, TryRecvError};

    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;

    fn context(block_number: u64) -> ForkContext {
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
    fn resolved_fork_ids_include_hash_and_source_identity() {
        let url = "http://localhost:8545";
        let first = Fork::test(
            url,
            None,
            None,
            Some(1),
            BlockNumHash::new(1, B256::with_last_byte(1)),
            context(1),
        );
        let replacement = Fork::test(
            url,
            None,
            None,
            Some(1),
            BlockNumHash::new(1, B256::with_last_byte(2)),
            context(1),
        );
        let authenticated = Fork::test(
            url,
            Some(&["Authorization: secret".to_string()]),
            None,
            Some(1),
            BlockNumHash::new(1, B256::with_last_byte(1)),
            context(1),
        );

        assert_ne!(ForkId::resolved(url, &first), ForkId::resolved(url, &replacement));
        assert_ne!(ForkId::resolved(url, &first), ForkId::resolved(url, &authenticated));
        let mut numbered = first.clone();
        numbered.state_by_number = true;
        assert_ne!(ForkId::resolved(url, &first), ForkId::resolved(url, &numbered));
        assert_eq!(ForkId::resolved(url, &first), ForkId::exact(url, &numbered, first.block()));
    }

    #[test]
    fn account_fetch_policy_follows_source_identity() {
        assert_eq!(
            crate::backend::account_fetch_policy_for_source(
                NamedChain::Tempo as u64,
                NetworkConfigs::with_ethereum(),
            ),
            AccountFetchPolicy::RequireAccountInfoWithExtension,
        );
        assert_eq!(
            crate::backend::account_fetch_policy_for_source(
                NamedChain::Mainnet as u64,
                NetworkConfigs::with_tempo(),
            ),
            AccountFetchPolicy::Auto,
        );
        assert_eq!(
            crate::backend::account_fetch_policy_for_source(123_456, NetworkConfigs::with_tempo(),),
            AccountFetchPolicy::RequireAccountInfoWithExtension,
        );
        // Local development chain IDs do not identify a family; the endpoint profile does.
        for chain in [NamedChain::Dev, NamedChain::AnvilHardhat] {
            assert_eq!(
                crate::backend::account_fetch_policy_for_source(
                    chain as u64,
                    NetworkConfigs::with_tempo(),
                ),
                AccountFetchPolicy::RequireAccountInfoWithExtension,
            );
            assert_eq!(
                crate::backend::account_fetch_policy_for_source(
                    chain as u64,
                    NetworkConfigs::with_ethereum(),
                ),
                AccountFetchPolicy::Auto,
            );
        }
    }

    #[test]
    fn fork_bal_pending_requests_preserve_opt_out() {
        let url = "http://localhost:8545";
        let resolved = Fork::test(
            url,
            None,
            None,
            Some(1),
            BlockNumHash::new(1, B256::with_last_byte(1)),
            context(1),
        );
        let (_, receiver) = channel(1);
        let mut handler = MultiForkHandler::new(receiver);
        let mut fork = CreateFork {
            enable_caching: false,
            cache_dir: None,
            url: url.to_string(),
            evm_opts: Default::default(),
        };
        let (sender, _) = oneshot_channel();
        handler.create_fork_with_identity(
            fork.clone(),
            None,
            false,
            Some((resolved.clone(), resolved.block())),
            sender,
        );
        fork.evm_opts.no_fork_bal = true;
        let (sender, _) = oneshot_channel();
        handler.create_fork_with_identity(
            fork.clone(),
            None,
            false,
            Some((resolved.clone(), resolved.block())),
            sender,
        );
        assert_eq!(handler.pending_tasks.len(), 2, "each fork must retain its opt-out policy");
        let (sender, _) = oneshot_channel();
        handler.create_fork_with_identity(
            fork.clone(),
            None,
            false,
            Some((resolved.clone(), resolved.block())),
            sender,
        );
        assert_eq!(handler.pending_tasks.len(), 2, "identical policies can share creation");
        fork.evm_opts.no_fork_bal = false;
        let (sender, _) = oneshot_channel();
        handler.create_fork_with_identity(
            fork.clone(),
            None,
            true,
            Some((resolved.clone(), resolved.block())),
            sender,
        );
        assert_eq!(handler.pending_tasks.len(), 3, "prewarming must not join ordinary creation");
        let (sender, _) = oneshot_channel();
        handler.create_fork_with_identity(
            fork,
            None,
            true,
            Some((resolved.clone(), resolved.block())),
            sender,
        );
        assert_eq!(handler.pending_tasks.len(), 3, "matching prewarm requests can share creation");
    }

    #[test]
    fn fork_bal_fills_selected_cache_for_equivalent_profiles() {
        let url = "http://localhost:8545";
        let block = BlockNumHash::new(1, B256::with_last_byte(1));
        let address = Address::with_last_byte(1);
        let create = |resolved: Fork| {
            let provider = ProviderBuilder::<_, _, AnyNetwork>::default()
                .connect_mocked_client(Asserter::new());
            let meta = BlockchainDbMeta::new(BlockEnv::default(), url.to_string())
                .with_fork_identity(resolved.hash(), resolved.source_id());
            let (backend, handler) = SharedBackend::new_with_anchor(
                provider,
                BlockchainDb::new(meta, None),
                ForkBlock::with_rpc_number(1, 1, resolved.hash()),
            )
            .unwrap();
            let opts = CreateFork {
                enable_caching: false,
                cache_dir: None,
                url: url.to_string(),
                evm_opts: Default::default(),
            };
            (CreatedFork::new(opts, resolved, backend), handler)
        };

        for profile in [NetworkConfigs::default(), NetworkConfigs::with_ethereum()] {
            let cached = Fork::test(url, None, None, None, block, context(1));
            let candidate = Fork::test(
                url,
                None,
                None,
                Some(1),
                block,
                ForkContext { network_profile: profile, ..context(1) },
            );
            let id = ForkId::resolved(url, &candidate);
            assert_eq!(id, ForkId::resolved(url, &cached));
            assert_eq!(candidate.fingerprint(), cached.fingerprint());
            let (cached, cached_handler) = create(cached);
            let cached_db = cached.backend.data();
            let bal = vec![AccountChanges::new(address).with_storage_change(SlotChanges::new(
                U256::ONE,
                vec![StorageChange::new(BlockAccessIndex::new(1), U256::from(42))],
            ))];
            let future = futures::future::ready(Ok((
                id.clone(),
                cached.opts.clone(),
                candidate,
                BlockEnv::default(),
                Some(bal),
                None,
            )));
            let (_incoming, receiver) = channel(1);
            let mut manager = MultiForkHandler::new(receiver);
            manager.forks.insert(id.clone(), cached);
            manager.handlers.push((id.clone(), cached_handler));
            let (sender, receiver) = oneshot_channel();
            manager.pending_tasks.push(ForkTask::Create {
                future: Box::pin(future),
                id: id.clone(),
                prewarm_bal: true,
                no_fork_bal: false,
                sender,
                additional_senders: Vec::new(),
            });

            assert!(manager.poll_unpin(&mut Context::from_waker(noop_waker_ref())).is_pending());
            let result = receiver.try_recv().unwrap().unwrap();
            assert!(Arc::ptr_eq(&result.backend.data(), &cached_db));
            // Reusing the cached backend creates no second backend.
            assert_eq!(manager.handlers.len(), 1);
            assert_eq!(
                cached_db
                    .storage
                    .read()
                    .get(&address)
                    .and_then(|slots| slots.get(&U256::ONE))
                    .copied(),
                Some(U256::from(42)),
            );
            assert!(manager.forks[&id].bal_prewarmed.load(Ordering::Relaxed));
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn fork_state_by_number_does_not_load_or_overwrite_hash_cache() {
        let chain_id = u64::from_be_bytes(B256::random()[..8].try_into().unwrap());
        let (_api, handle) = anvil::spawn(
            anvil::NodeConfig::test().with_chain_id(Some(chain_id)).with_no_mining(true),
        )
        .await;
        let opts = EvmOpts {
            fork_url: Some(handle.http_endpoint()),
            fork_block_number: Some(0),
            ..Default::default()
        };
        let resolved = opts.prepare_fork().await.unwrap().unwrap();
        let (env, _) = opts.env_at_fork::<EthEvmNetwork>(Some(&resolved)).await.unwrap();
        let dir = Config::foundry_block_cache_dir(chain_id, resolved.number()).unwrap();
        assert!(!dir.exists());
        let path = dir.join(cache_file_name(resolved.source_id()));
        let meta = BlockchainDbMeta::new(
            cache_block_env(&env.block, resolved.block.header.excess_blob_gas),
            handle.http_endpoint(),
        )
        .with_fork_identity(resolved.hash(), resolved.source_id());
        let cached = BlockchainDb::new(meta.clone(), Some(path.clone()));
        let address = Address::with_last_byte(0x42);
        cached.storage().write().entry(address).or_default().insert(U256::ZERO, U256::from(42));
        cached.cache().flush();
        assert!(path.exists());

        for state_by_number in [true, false] {
            let fork = CreateFork {
                url: handle.http_endpoint(),
                enable_caching: true,
                cache_dir: None,
                evm_opts: EvmOpts { fork_state_by_number: state_by_number, ..opts.clone() },
            };
            let (_, fork, fork_state, block_env, ..) =
                create_fork(fork, None, false, None, None).await.unwrap();
            let (backend, handler) = create_backend(&fork, &fork_state, &block_env).unwrap();
            assert_eq!(backend.data().storage.read().contains_key(&address), !state_by_number);
            if state_by_number {
                backend
                    .data()
                    .storage
                    .write()
                    .entry(address)
                    .or_default()
                    .insert(U256::ZERO, U256::from(99));
            }
            backend.flush_cache();
            drop(backend);
            drop(handler);
            let reloaded = BlockchainDb::new(meta.clone(), Some(path.clone()));
            assert_eq!(reloaded.storage().read()[&address][&U256::ZERO], U256::from(42));
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn fork_cache_dir_replaces_default_cache_location() {
        let chain_id = u64::from_be_bytes(B256::random()[..8].try_into().unwrap());
        let (_api, handle) = anvil::spawn(
            anvil::NodeConfig::test().with_chain_id(Some(chain_id)).with_no_mining(true),
        )
        .await;
        let cache_dir = std::env::temp_dir().join(format!("foundry-rpc-cache-{chain_id}"));
        let config = Config {
            rpc_storage_caching: StorageCachingConfig {
                path: Some(cache_dir.clone()),
                ..Default::default()
            },
            ..Default::default()
        };
        let evm_opts = EvmOpts {
            fork_url: Some(handle.http_endpoint()),
            fork_block_number: Some(0),
            ..Default::default()
        };
        let fork = evm_opts.get_fork(&config, chain_id, None).unwrap();
        let (_, fork, fork_state, block_env, ..) =
            create_fork(fork, None, false, None, None).await.unwrap();
        let (backend, handler) = create_backend(&fork, &fork_state, &block_env).unwrap();
        backend
            .data()
            .storage
            .write()
            .entry(Address::with_last_byte(0x42))
            .or_default()
            .insert(U256::ZERO, U256::from(42));
        backend.flush_cache();
        drop(backend);
        drop(handler);

        assert!(cache_dir.join(chain_id.to_string()).join("0").exists());
        assert!(!Config::foundry_block_cache_dir(chain_id, 0).unwrap().exists());
        std::fs::remove_dir_all(cache_dir).unwrap();
    }

    async fn complete_fork(
        manager: &mut MultiForkHandler,
        receiver: OneshotReceiver<eyre::Result<ForkResult>>,
    ) -> ForkResult {
        tokio::time::timeout(
            Duration::from_secs(10),
            futures::future::poll_fn(|cx| {
                assert!(manager.poll_unpin(cx).is_pending());
                match receiver.try_recv() {
                    Ok(result) => Poll::Ready(result),
                    Err(TryRecvError::Empty) => Poll::Pending,
                    Err(error) => panic!("fork response channel closed: {error}"),
                }
            }),
        )
        .await
        .unwrap()
        .unwrap()
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn fork_bal_reuses_prewarmed_cache_only_for_equivalent_identities() {
        let (api, handle) = anvil::spawn(
            anvil::NodeConfig::test()
                .with_chain_id(Some(1u64))
                .with_hardfork(Some(anvil::EthereumHardfork::Amsterdam.into()))
                .with_genesis_timestamp(Some(1_800_000_000u64))
                .with_no_mining(true),
        )
        .await;
        let address = Address::with_last_byte(0x42);
        api.anvil_set_code(address, bytes!("602a60015500")).await.unwrap();
        api.send_transaction(WithOtherFields::new(
            TransactionRequest::default()
                .with_from(handle.dev_accounts().next().unwrap())
                .with_to(address)
                .with_nonce(0)
                // Enough for the EIP-8037 state gas of creating slot one.
                .with_gas_limit(1_000_000)
                .with_gas_price(2_000_000_000),
        ))
        .await
        .unwrap();
        api.mine_one().await.unwrap();
        let block = handle.http_provider().get_block_by_number(1.into()).await.unwrap().unwrap();
        let block = BlockNumHash::new(1, block.header.hash);
        // Expose native BALs through an endpoint without mutable Anvil identity.
        let endpoint = spawn_rpc_proxy_method_not_found_before(
            handle.http_endpoint(),
            "anvil_nodeInfo",
            usize::MAX,
        )
        .await;
        let (endpoint, bal_requests) =
            spawn_rpc_proxy_recording_method(endpoint, "eth_getBlockAccessList").await;
        let (endpoint, probes) = spawn_rpc_proxy_recording_method(endpoint, "anvil_nodeInfo").await;
        let (_incoming, receiver) = channel(1);
        let mut manager = MultiForkHandler::new(receiver);
        let mut first = None;
        let mut probe_counts = Vec::new();
        let other_headers = ["X-Test-Source: other".to_string()];

        for (profile, headers) in [
            (NetworkConfigs::default(), None),
            (NetworkConfigs::with_ethereum(), None),
            (NetworkConfigs::default(), None),
            (NetworkConfigs::default(), Some(other_headers.as_slice())),
        ] {
            let evm_opts = EvmOpts {
                fork_url: Some(endpoint.clone()),
                fork_block_number: Some(1),
                fork_headers: headers.map(<[_]>::to_vec),
                networks: profile,
                ..Default::default()
            };
            let resolved = evm_opts.prepare_fork().await.unwrap().unwrap();
            assert_eq!(resolved.block(), block);
            let fingerprint = resolved.fingerprint();
            let fork = CreateFork {
                enable_caching: false,
                cache_dir: None,
                url: endpoint.clone(),
                evm_opts,
            };
            let before = probes.lock().unwrap().len();
            let (sender, receiver) = oneshot_channel();
            manager.create_fork_with_identity(
                fork,
                None,
                true,
                Some((resolved.clone(), resolved.block())),
                sender,
            );
            let result = tokio::time::timeout(
                Duration::from_secs(10),
                futures::future::poll_fn(|cx| {
                    assert!(manager.poll_unpin(cx).is_pending());
                    match receiver.try_recv() {
                        Ok(result) => Poll::Ready(result),
                        Err(std::sync::mpsc::TryRecvError::Empty) => Poll::Pending,
                        Err(error) => panic!("fork response channel closed: {error}"),
                    }
                }),
            )
            .await
            .unwrap()
            .unwrap();

            let db = result.backend.data();
            assert_eq!(
                Arc::ptr_eq(first.get_or_insert_with(|| db.clone()), &db),
                headers.is_none(),
            );
            assert_eq!(result.fork.fingerprint(), fingerprint);
            assert_eq!(db.storage.read()[&address][&U256::ONE], U256::from(42));
            assert!(manager.forks[&result.id].bal_prewarmed.load(Ordering::Relaxed));
            assert_eq!(bal_requests.lock().unwrap().len(), if headers.is_some() { 2 } else { 1 });
            probe_counts.push(probes.lock().unwrap().len() - before);
        }

        // A new source is probed around the exact block and twice by BAL preparation, which also
        // confirms it lacks Anvil node info. Later forks of that source reuse its identity.
        assert_eq!(probe_counts, [4, 0, 0, 4]);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn fork_reuses_only_confirmed_non_anvil_source_identity() {
        let (_api, handle) =
            anvil::spawn(anvil::NodeConfig::test().with_chain_id(Some(1u64))).await;
        let without_node_info = spawn_rpc_proxy_method_not_found_before(
            handle.http_endpoint(),
            "anvil_nodeInfo",
            usize::MAX,
        )
        .await;
        let (failing_node_info, node_info_fails) = spawn_rpc_proxy_method_error_after_when_enabled(
            handle.http_endpoint(),
            "anvil_nodeInfo",
            0,
            -32603,
            "internal error",
        )
        .await;
        let (_incoming, receiver) = channel(1);
        let mut manager = MultiForkHandler::new(receiver);

        // Each fork reports whether it identified Anvil and its `anvil_nodeInfo` and
        // `eth_chainId` requests.
        for (upstream, expected) in [
            (failing_node_info, [(false, [3, 2]), (true, [2, 2])]),
            (without_node_info, [(false, [3, 2]), (false, [0, 0])]),
            (handle.http_endpoint(), [(true, [2, 2]), (true, [2, 2])]),
        ] {
            let (endpoint, node_info) =
                spawn_rpc_proxy_recording_method(upstream, "anvil_nodeInfo").await;
            let (endpoint, chain_ids) =
                spawn_rpc_proxy_recording_method(endpoint, "eth_chainId").await;
            let mut forks = Vec::new();
            for _ in 0..2 {
                let before =
                    [&node_info, &chain_ids].map(|requests| requests.lock().unwrap().len());
                let fork = CreateFork {
                    enable_caching: false,
                    cache_dir: None,
                    url: endpoint.clone(),
                    evm_opts: EvmOpts { fork_url: Some(endpoint.clone()), ..Default::default() },
                };
                let (sender, receiver) = oneshot_channel();
                manager.create_fork(fork, sender);
                let result = complete_fork(&mut manager, receiver).await;
                let after = [&node_info, &chain_ids].map(|requests| requests.lock().unwrap().len());
                forks.push((
                    result.fork.context().hardfork.is_some(),
                    [after[0] - before[0], after[1] - before[1]],
                ));
                // Only the first fork of the failing source sees the error.
                node_info_fails.store(false, Ordering::SeqCst);
            }
            assert_eq!(forks, expected);
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn fork_bal_shared_backend_preserves_opposite_policies_on_roll() {
        let (api, handle) = anvil::spawn(
            anvil::NodeConfig::test()
                .with_chain_id(Some(1u64))
                .with_hardfork(Some(anvil::EthereumHardfork::Amsterdam.into()))
                .with_genesis_timestamp(Some(1_800_000_000u64))
                .with_no_mining(true),
        )
        .await;
        let mut blocks = Vec::new();
        for number in 1..=3 {
            api.mine_one().await.unwrap();
            let block =
                handle.http_provider().get_block_by_number(number.into()).await.unwrap().unwrap();
            blocks.push(BlockNumHash::new(number, block.header.hash));
        }
        // Expose native BALs through an endpoint without mutable Anvil identity.
        let endpoint = spawn_rpc_proxy_method_not_found_before(
            handle.http_endpoint(),
            "anvil_nodeInfo",
            usize::MAX,
        )
        .await;
        let (endpoint, bal_requests) =
            spawn_rpc_proxy_recording_method(endpoint, "eth_getBlockAccessList").await;
        let resolved = EvmOpts {
            fork_url: Some(endpoint.clone()),
            fork_block_number: Some(1),
            ..Default::default()
        }
        .prepare_fork()
        .await
        .unwrap()
        .unwrap();
        assert_eq!(resolved.block(), blocks[0]);

        for disabled_first in [false, true] {
            let (_incoming, receiver) = channel(1);
            let mut manager = MultiForkHandler::new(receiver);
            bal_requests.lock().unwrap().clear();
            let mut requests = [false, true].map(|no_fork_bal| {
                let fork = CreateFork {
                    enable_caching: false,
                    cache_dir: None,
                    url: endpoint.clone(),
                    evm_opts: EvmOpts {
                        fork_url: Some(endpoint.clone()),
                        fork_block_number: Some(1),
                        no_fork_bal,
                        ..Default::default()
                    },
                };
                let (sender, receiver) = oneshot_channel();
                manager.create_fork(fork, sender);
                let ForkTask::Create { future, .. } = manager.pending_tasks.last_mut().unwrap();
                let original = std::mem::replace(future, Box::pin(futures::future::pending()));
                let (release, gate) = oneshot::channel();
                // Run real creation, but explicitly control which result reaches backend reuse.
                *future = Box::pin(async move {
                    let result = original.await;
                    gate.await.unwrap();
                    result
                });
                (no_fork_bal, release, receiver)
            });
            assert_eq!(manager.pending_tasks.len(), 2);
            if disabled_first {
                requests.reverse();
            }
            let [
                (first_policy, first_gate, first_receiver),
                (second_policy, second_gate, second_receiver),
            ] = requests;
            first_gate.send(()).unwrap();
            let first = complete_fork(&mut manager, first_receiver).await;
            assert!(matches!(second_receiver.try_recv(), Err(TryRecvError::Empty)));
            assert_eq!(manager.pending_tasks.len(), 1);
            second_gate.send(()).unwrap();
            let second = complete_fork(&mut manager, second_receiver).await;

            assert_ne!(first.id, second.id);
            assert!(Arc::ptr_eq(&first.backend.data(), &second.backend.data()));
            assert!(Arc::ptr_eq(first.fork.client.inner(), second.fork.client.inner()));
            assert!(Arc::ptr_eq(&first.fork.block, &second.fork.block));
            assert_eq!(manager.forks[&first.id].opts.evm_opts.no_fork_bal, first_policy);
            assert_eq!(manager.forks[&second.id].opts.evm_opts.no_fork_bal, second_policy);
            assert!(bal_requests.lock().unwrap().is_empty());

            // Each roll targets a cold block so shared prewarming cannot mask a lost policy.
            for (no_fork_bal, fork, block) in
                [(first_policy, first, blocks[1]), (second_policy, second, blocks[2])]
            {
                bal_requests.lock().unwrap().clear();
                let (sender, receiver) = oneshot_channel();
                manager.on_request(Request::RollForkExact(fork.id, block, true, sender));
                let rolled = complete_fork(&mut manager, receiver).await;
                assert_eq!(rolled.fork.block(), block);
                assert_eq!(manager.forks[&rolled.id].opts.evm_opts.no_fork_bal, no_fork_bal);
                assert_eq!(
                    manager.forks[&rolled.id].bal_prewarmed.load(Ordering::Relaxed),
                    !no_fork_bal,
                );
                let expected =
                    if no_fork_bal { vec![] } else { vec![serde_json::json!([block.hash])] };
                assert_eq!(*bal_requests.lock().unwrap(), expected);
            }
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn can_read_write_cache() {
        let endpoint = &*foundry_test_utils::rpc::next_http_rpc_endpoint();
        let provider = get_http_provider(endpoint);

        let block_num = provider.get_block_number().await.unwrap();

        let mut evm_opts = Config::figment().extract::<EvmOpts>().unwrap();
        evm_opts.fork_url = Some(endpoint.to_string());
        evm_opts.fork_block_number = Some(block_num);

        let backend = crate::backend::Backend::<EthEvmNetwork>::spawn(
            evm_opts.get_fork(&Config::default(), NamedChain::Mainnet as u64, None),
            evm_opts.local_evm_env::<EthEvmNetwork>(),
        )
        .unwrap();
        let fork = backend.fork().unwrap();
        let fork_hash = fork.hash();
        let source_id = fork.source_id();
        let (evm_env, _) = backend.env(&evm_opts).await.unwrap();

        // some rng contract from etherscan.
        let address = alloy_primitives::address!("0x63091244180ae240c87d1f528f5f269134cb07b3");

        let num_slots = 5;
        let _account = backend.basic(address);
        for idx in 0..num_slots {
            let _ = backend.storage(address, U256::from(idx));
        }
        drop(backend);

        let block_env = cache_block_env(&evm_env.block, fork.block.header.excess_blob_gas);
        let meta = BlockchainDbMeta::new(block_env, endpoint.to_string())
            .with_fork_identity(fork_hash, source_id);

        let db = BlockchainDb::new(
            meta,
            Some(
                Config::foundry_block_cache_dir(NamedChain::Mainnet, block_num)
                    .unwrap()
                    .join(cache_file_name(source_id)),
            ),
        );
        assert!(db.accounts().read().contains_key(&address));
        assert!(db.storage().read().contains_key(&address));
        assert_eq!(db.storage().read().get(&address).unwrap().len(), num_slots as usize);
    }

    #[test]
    fn cache_block_env_records_blob_excess_gas() {
        let fork_block = |excess_blob_gas| {
            // A mainnet block after Prague and before Osaka.
            let header =
                AnyHeader { timestamp: 1_750_000_000, excess_blob_gas, ..Default::default() };
            AnyRpcBlock::new(
                Block::new(AnyRpcHeader::from_sealed(header.seal(B256::ZERO)), Default::default())
                    .into(),
            )
        };
        let cache_env = |block: &AnyRpcBlock| {
            let env =
                EvmOpts::default().fork_env_from_block::<EthEvmNetwork, AnyNetwork>(1, 1, block);
            cache_block_env(&env.block, block.header.excess_blob_gas)
        };

        // The cache records the blob price for the header's excess blob gas.
        let mut expected = BlockEnv::default();
        expected
            .set_blob_excess_gas_and_price(62_652_416, BLOB_GASPRICE_UPDATE_FRACTION_PECTRA as u64);
        assert_eq!(
            cache_env(&fork_block(Some(62_652_416))).blob_excess_gas_and_price,
            expected.blob_excess_gas_and_price
        );
        assert_eq!(
            cache_env(&fork_block(None)).blob_excess_gas_and_price,
            BlockEnv::default().blob_excess_gas_and_price
        );
    }

    #[test]
    fn block_cache_file_moves_legacy_file_under_its_endpoint() {
        let chain_dir =
            std::env::temp_dir().join(format!("foundry-block-cache-{}", B256::random()));
        let (own, other) = (B256::with_last_byte(1), B256::with_last_byte(2));
        let meta = BlockchainDbMeta::new(BlockEnv::default(), "http://other".to_string())
            .with_fork_identity(B256::ZERO, other);
        BlockchainDb::new(meta, Some(chain_dir.join("7"))).cache().flush();
        std::fs::write(chain_dir.join("8"), b"no endpoint").unwrap();

        // A legacy file keeps the state of the endpoint it was fetched from.
        let file = block_cache_file(&chain_dir, 7, own);
        assert_eq!(file, chain_dir.join("7").join(cache_file_name(own)));
        assert!(!file.exists());
        assert!(chain_dir.join("7").join(cache_file_name(other)).is_file());

        // A legacy file that records no endpoint cannot match any, so it goes.
        block_cache_file(&chain_dir, 8, own);
        assert_eq!(std::fs::read_dir(&chain_dir).unwrap().count(), 1);
        std::fs::remove_dir_all(chain_dir).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn block_cache_file_reads_legacy_file_in_read_only_cache() {
        let chain_dir =
            std::env::temp_dir().join(format!("foundry-block-cache-{}", B256::random()));
        let source = B256::with_last_byte(1);
        let meta = BlockchainDbMeta::new(BlockEnv::default(), "http://node".to_string())
            .with_fork_identity(B256::ZERO, source);
        BlockchainDb::new(meta, Some(chain_dir.join("7"))).cache().flush();
        std::fs::set_permissions(&chain_dir, std::fs::Permissions::from_mode(0o555)).unwrap();

        // Only this endpoint's state is read from the file that stays in place.
        let file = block_cache_file(&chain_dir, 7, source);
        let other = block_cache_file(&chain_dir, 7, B256::with_last_byte(2));
        std::fs::set_permissions(&chain_dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::remove_dir_all(&chain_dir).unwrap();
        assert_eq!(file, chain_dir.join("7"));
        assert_eq!(other, chain_dir.join("7").join(cache_file_name(B256::with_last_byte(2))));
    }
}
