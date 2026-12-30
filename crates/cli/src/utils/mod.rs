use crate::lockfile::relative_path;
use alloy_json_abi::JsonAbi;
use alloy_primitives::{Address, U256, init_keccak_cache, map::HashMap};
use alloy_provider::{
    Network, Provider, RootProvider, network::AnyNetwork, transport::TransportError,
};
use eyre::{ContextCompat, Result, WrapErr};
use foundry_common::{
    FoundryTransactionBuilder,
    fs::{canonicalize_path, normalize_path},
    provider::ProviderBuilder,
    shell,
    tempo::{active_tempo_hardfork, estimate_sponsored_gas},
};
use foundry_config::{Chain, Config};
use foundry_evm::hardforks::{FoundryHardfork, TempoHardfork};
use foundry_evm_networks::NetworkVariant;
use itertools::Itertools;
use path_slash::PathExt;
use regex::Regex;
use serde::de::DeserializeOwned;
use std::{
    collections::{BTreeMap, BTreeSet},
    ffi::{OsStr, OsString},
    path::{Path, PathBuf},
    process::{Command, Output, Stdio},
    str::FromStr,
    sync::{LazyLock, OnceLock},
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tracing_subscriber::{EnvFilter, prelude::*, reload};

mod cmd;
pub use cmd::*;

mod suggestions;
pub use suggestions::*;

mod abi;
pub use abi::*;

mod allocator;
pub use allocator::*;

mod tempo;
pub use tempo::*;

// reexport all `foundry_config::utils`
#[doc(hidden)]
pub use foundry_config::utils::*;

/// Deterministic fuzzer seed used for gas snapshots and coverage reports.
///
/// The keccak256 hash of "foundry rulez"
pub const STATIC_FUZZ_SEED: [u8; 32] = [
    0x01, 0x00, 0xfa, 0x69, 0xa5, 0xf1, 0x71, 0x0a, 0x95, 0xcd, 0xef, 0x94, 0x88, 0x9b, 0x02, 0x84,
    0x5d, 0x64, 0x0b, 0x19, 0xad, 0xf0, 0xe3, 0x57, 0xb8, 0xd4, 0xbe, 0x7d, 0x49, 0xee, 0x70, 0xe6,
];

/// Number of entries of the process-wide keccak256 cache, which take 128 bytes each.
///
/// Test suites run slower with a larger cache, such as the default of 16 MiB.
const KECCAK_CACHE_ENTRIES: usize = 1 << 14;

/// Applies an optional percentage multiplier to a gas estimate for a transaction on `chain_id`.
///
/// The margin never raises the gas limit above the chain's per-transaction cap, such as
/// EIP-7825's on Ethereum or Tempo's, so an estimate the chain accepts stays sendable. It never
/// lowers the estimate itself either. A chain whose hardfork schedule this build does not know
/// takes the cap of `hardfork`, the hardfork its node reports or the transaction was simulated
/// under, if any.
pub fn apply_gas_estimate_multiplier(
    estimate: u64,
    multiplier: Option<u64>,
    chain_id: Option<u64>,
    hardfork: Option<FoundryHardfork>,
) -> Result<u64> {
    let cap = chain_id.and_then(|chain_id| {
        foundry_evm::core::evm::tx_gas_limit_cap(chain_id, unix_timestamp(), hardfork)
    });
    apply_capped_gas_estimate_multiplier(estimate, multiplier, cap)
}

fn apply_capped_gas_estimate_multiplier(
    estimate: u64,
    multiplier: Option<u64>,
    cap: Option<u64>,
) -> Result<u64> {
    let Some(multiplier) = multiplier else { return Ok(estimate) };
    let mut adjusted = u128::from(estimate) * u128::from(multiplier) / 100;
    if let Some(cap) = cap {
        adjusted = adjusted.min(u128::from(cap)).max(u128::from(estimate));
    }
    adjusted.try_into().map_err(|_| eyre::eyre!("multiplied gas estimate exceeds u64"))
}

/// Returns the hardfork the node behind `provider` reports, for [`apply_gas_estimate_multiplier`]
/// to cap the margin of `multiplier` with on `chain_id`.
///
/// Queries the node only when the multiplier changes the estimate and this build knows no
/// hardfork schedule for the chain, such as a local or development Tempo node. Only Tempo nodes
/// report their hardfork, so this returns `None` for other chains. `resolved` is a hardfork the
/// caller already read from the node, such as [`estimate_sponsored_gas`]'s, which is used
/// without querying again.
pub async fn gas_cap_hardfork<N: Network, P: Provider<N>>(
    provider: &P,
    chain_id: Option<u64>,
    multiplier: Option<u64>,
    resolved: Option<TempoHardfork>,
) -> Option<FoundryHardfork> {
    let chain_id = chain_id?;
    if matches!(multiplier, None | Some(100))
        || FoundryHardfork::from_chain_and_timestamp(chain_id, unix_timestamp()).is_some()
    {
        return None;
    }
    if let Some(resolved) = resolved {
        return Some(resolved.into());
    }
    active_tempo_hardfork(provider).await.ok().map(Into::into)
}

/// Estimates the gas of `request` and returns it with the hardfork that caps its margin, see
/// [`gas_cap_hardfork`], for [`apply_gas_estimate_multiplier`].
///
/// A transaction a Tempo fee payer signs afterwards, when `sponsored`, is estimated for the fee
/// token `sponsor` pays with, when known, see [`estimate_sponsored_gas`]. Otherwise the estimate
/// and the hardfork are read concurrently, and a failed estimate returns without the hardfork.
pub async fn estimate_gas_and_cap_hardfork<N: Network, P: Provider<N>>(
    provider: &P,
    request: N::TransactionRequest,
    chain_id: Option<u64>,
    multiplier: Option<u64>,
    sponsored: bool,
    sponsor: Option<Address>,
) -> Result<(u64, Option<FoundryHardfork>), TransportError>
where
    N::TransactionRequest: FoundryTransactionBuilder<N>,
{
    if sponsored {
        // The sponsored estimate reads the hardfork, which the cap reuses.
        let (estimated, resolved) =
            estimate_sponsored_gas(provider, request, sponsor, None).await?;
        Ok((estimated, gas_cap_hardfork(provider, chain_id, multiplier, resolved).await))
    } else {
        let estimate = async { provider.estimate_gas(request).await };
        let cap_hardfork =
            async { Ok(gas_cap_hardfork(provider, chain_id, multiplier, None).await) };
        tokio::try_join!(estimate, cap_hardfork)
    }
}

fn unix_timestamp() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(u64::MAX, |d| d.as_secs())
}

/// Regex used to parse `git submodule status` output.
pub static SUBMODULE_STATUS_REGEX: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[\s+-]?([a-f0-9]+)\s+([^\s]+)(?:\s+\([^)]+\))?$").unwrap());

/// Handle to reload the tracing `EnvFilter` at runtime.
static FILTER_RELOAD_HANDLE: OnceLock<reload::Handle<EnvFilter, tracing_subscriber::Registry>> =
    OnceLock::new();

/// Useful extensions to [`std::path::Path`].
pub trait FoundryPathExt {
    /// Returns true if the [`Path`] ends with `.t.sol`
    fn is_sol_test(&self) -> bool;

    /// Returns true if the  [`Path`] has a `sol` extension
    fn is_sol(&self) -> bool;

    /// Returns true if the  [`Path`] has a `yul` extension
    fn is_yul(&self) -> bool;
}

impl<T: AsRef<Path>> FoundryPathExt for T {
    fn is_sol_test(&self) -> bool {
        self.as_ref()
            .file_name()
            .and_then(|s| s.to_str())
            .map(|s| s.ends_with(".t.sol"))
            .unwrap_or_default()
    }

    fn is_sol(&self) -> bool {
        self.as_ref().extension() == Some(std::ffi::OsStr::new("sol"))
    }

    fn is_yul(&self) -> bool {
        self.as_ref().extension() == Some(std::ffi::OsStr::new("yul"))
    }
}

/// Initializes a tracing Subscriber for logging.
///
/// The `EnvFilter` is wrapped in a [`reload::Layer`] so it can be reconfigured at runtime via
/// [`update_tracing_filter`].
pub fn subscriber() {
    let (filter_layer, reload_handle) = reload::Layer::new(env_filter());
    let registry = tracing_subscriber::Registry::default().with(filter_layer);
    #[cfg(feature = "tracy")]
    let registry = registry.with(tracing_tracy::TracyLayer::default());
    registry.with(tracing_subscriber::fmt::layer().with_writer(std::io::stderr)).init();
    let _ = FILTER_RELOAD_HANDLE.set(reload_handle);
}

/// Replaces the active tracing `EnvFilter` at runtime.
///
/// `directives` is parsed as an [`EnvFilter`] (e.g. `"info"`, `"debug,hyper=off"`).
/// This is a no-op if [`subscriber`] has not been called yet.
pub fn update_tracing_filter(directives: &str) {
    let Some(handle) = FILTER_RELOAD_HANDLE.get() else {
        return;
    };
    let Ok(new_filter) = directives.parse::<EnvFilter>() else {
        return;
    };
    let _ = handle.reload(new_filter);
}

fn env_filter() -> EnvFilter {
    const DEFAULT_DIRECTIVES: &[&str] = &include!("./default_directives.txt");
    let mut filter = EnvFilter::from_default_env();
    for &directive in DEFAULT_DIRECTIVES {
        filter = filter.add_directive(directive.parse().unwrap());
    }
    filter
}

/// Returns a [`RootProvider`] instantiated using [Config]'s RPC settings.
pub fn get_provider(config: &Config) -> Result<RootProvider<AnyNetwork>> {
    get_provider_builder(config)?.build()
}

/// Returns a [ProviderBuilder] instantiated using [Config] values.
///
/// Defaults to `http://localhost:8545` and `Mainnet`.
pub fn get_provider_builder(config: &Config) -> Result<ProviderBuilder> {
    ProviderBuilder::from_config(config)
}

pub async fn get_chain<N, P>(chain: Option<Chain>, provider: P) -> Result<Chain>
where
    N: Network,
    P: Provider<N>,
{
    match chain {
        Some(chain) => Ok(chain),
        None => Ok(Chain::from_id(provider.get_chain_id().await?)),
    }
}

/// Validates a Tempo transaction requirement against an explicit execution family.
pub fn validate_tempo_network(config: &Config, requires_tempo: bool) -> Result<()> {
    if requires_tempo && config.networks.has_network_selection() {
        let network = config.networks.execution_network();
        eyre::ensure!(
            network.is_tempo(),
            "Tempo transaction options conflict with configured network `{}`",
            config.networks.execution_profile_name()
        );
    }
    Ok(())
}

/// Resolves the RPC request family before typed transaction construction, with the chain when it
/// is configured or was read from the RPC to select the family.
pub async fn resolve_transaction_network_and_chain(
    config: &Config,
    requires_tempo: bool,
) -> Result<(NetworkVariant, Option<Chain>)> {
    validate_tempo_network(config, requires_tempo)?;
    if requires_tempo {
        return Ok((NetworkVariant::Tempo, config.chain));
    }
    if config.networks.has_network_selection() {
        return Ok((config.networks.execution_network(), config.chain));
    }
    if let Some(chain) = config.chain {
        return Ok((chain.id().into(), Some(chain)));
    }
    if config.eth_rpc_curl {
        return Ok((NetworkVariant::Ethereum, None));
    }

    let chain = Chain::from_id(get_provider(config)?.get_chain_id().await?);
    Ok((chain.id().into(), Some(chain)))
}

/// Parses an ether value from a string.
///
/// The amount can be tagged with a unit, e.g. "1ether".
///
/// If the string represents an untagged amount (e.g. "100") then
/// it is interpreted as wei.
pub fn parse_ether_value(value: &str) -> Result<U256> {
    Ok(if value.starts_with("0x") || value.starts_with("0X") {
        parse_uint(value)?
    } else {
        alloy_dyn_abi::DynSolType::coerce_str(&alloy_dyn_abi::DynSolType::Uint(256), value)?
            .as_uint()
            .wrap_err("Could not parse ether value from string")?
            .0
    })
}

/// Parses a `ruint` integer such as [`U256`], rejecting input without digits instead of reading it
/// as zero.
pub fn parse_uint<T>(s: &str) -> Result<T>
where
    T: FromStr,
    T::Err: std::error::Error + Send + Sync + 'static,
{
    eyre::ensure!(!is_empty_number(s), "cannot parse integer from empty string");
    Ok(s.parse()?)
}

/// Parses a `T` from a string using [`serde_json::from_str`].
pub fn parse_json<T: DeserializeOwned>(value: &str) -> serde_json::Result<T> {
    serde_json::from_str(value)
}

/// Parses a `Duration` from a &str
pub fn parse_delay(delay: &str) -> Result<Duration> {
    let delay = if delay.ends_with("ms") {
        let d: u64 = delay.trim_end_matches("ms").parse()?;
        Duration::from_millis(d)
    } else {
        let d: f64 = delay.parse()?;
        let delay = (d * 1000.0).round();
        if delay.is_infinite() || delay.is_nan() || delay.is_sign_negative() {
            eyre::bail!("delay must be finite and non-negative");
        }

        Duration::from_millis(delay as u64)
    };
    Ok(delay)
}

/// Returns the current time as a [`Duration`] since the Unix epoch.
pub fn now() -> Duration {
    SystemTime::now().duration_since(UNIX_EPOCH).expect("time went backwards")
}

/// Common setup for all CLI tools. Does not include [tracing subscriber](subscriber).
pub fn common_setup() -> Result<Vec<String>> {
    // This only has an effect before the first hash is computed.
    let _ = init_keccak_cache(KECCAK_CACHE_ENTRIES);
    install_crypto_provider();
    crate::handler::install();
    let warnings = load_dotenv()?;
    if std::env::var_os("RUST_MIN_STACK").is_none() {
        unsafe {
            std::env::set_var("RUST_MIN_STACK", "8388608");
        }
    }
    enable_paint();
    Ok(warnings)
}

/// Loads the file selected by `FOUNDRY_ENV_FILE`, or the project and working directory
/// `.env` files. Relative paths resolve from the working directory. Errors are fatal for
/// explicitly selected files and returned as warnings for discovered files.
pub fn load_dotenv() -> Result<Vec<String>> {
    let mut paths = Vec::new();
    let selected = std::env::var_os("FOUNDRY_ENV_FILE").filter(|path| !path.is_empty());
    if let Some(path) = &selected {
        paths.push(PathBuf::from(path));
    } else if let (Ok(cwd), Ok(project_root)) = (std::env::current_dir(), find_project_root(None)) {
        let project_env = project_root.join(".env");
        if project_env.is_file() {
            paths.push(project_env);
        }
        if cwd != project_root {
            // prj root and cwd can be identical
            let cwd_env = cwd.join(".env");
            if cwd_env.is_file() {
                paths.push(cwd_env);
            }
        }
    }

    let mut warnings = Vec::new();
    for path in paths {
        if let Err(err) = dotenvy::from_path(&path) {
            // Parse errors contain the source line, which may include secrets.
            let reason = match err {
                dotenvy::Error::LineParse(..) => {
                    "invalid syntax; remaining variables were not loaded".to_string()
                }
                _ => err.to_string(),
            };
            if selected.is_some() {
                eyre::bail!("Failed to load FOUNDRY_ENV_FILE {}: {reason}", path.display());
            }
            warnings.push(format!("Failed to load {}: {}", path.display(), reason));
        }
    }
    Ok(warnings)
}

/// Sets the default [`yansi`] color output condition.
pub fn enable_paint() {
    let enable = yansi::Condition::os_support() && yansi::Condition::tty_and_color_live();
    yansi::whenever(yansi::Condition::cached(enable));
}

/// Installs aws-lc-rs as the process-wide rustls crypto provider.
///
/// This should be called high in the main fn.
pub fn install_crypto_provider() {
    rustls::crypto::aws_lc_rs::default_provider()
        .install_default()
        .expect("Failed to install default rustls crypto provider");
}

/// Fetches the ABI of a contract from Etherscan.
///
/// If `follow_proxy` is set and Etherscan reports the contract as a proxy, the ABI of its
/// implementation is appended after the proxy's own. Failing to fetch the implementation only
/// produces a warning.
pub async fn fetch_abi_from_etherscan(
    address: Address,
    config: &foundry_config::Config,
    follow_proxy: bool,
) -> Result<Vec<(JsonAbi, String)>> {
    let chain = config.chain.unwrap_or_default();
    let client = config
        .get_etherscan_config_with_chain(Some(chain))?
        .ok_or_else(|| eyre::eyre!("No Etherscan API key configured for chain {chain}"))?
        .into_client_with_no_proxy(config.eth_rpc_no_proxy)?;
    let fetch_abis = async |address| -> Result<_> {
        let source = client.contract_source_code(address).await?;
        let implementation = source
            .items
            .first()
            .filter(|item| item.proxy != 0)
            .and_then(|item| item.implementation);
        let abis = source
            .abis()?
            .into_iter()
            .zip(source.items.into_iter().map(|item| item.contract_name))
            .collect::<Vec<_>>();
        Ok((abis, implementation))
    };
    let (mut abis, implementation) = fetch_abis(address).await?;
    if follow_proxy && let Some(implementation) = implementation {
        sh_status!(
            "Contract at {address} is a proxy, fetching implementation at {implementation}..."
        )?;
        match fetch_abis(implementation).await {
            Ok((implementation, _)) => abis.extend(implementation),
            Err(err) => sh_warn!("Could not fetch implementation ABI: {err}")?,
        }
    }
    Ok(abis)
}

/// Useful extensions to [`std::process::Command`].
pub trait CommandUtils {
    /// Returns the command's output if execution is successful, otherwise, throws an error.
    fn exec(&mut self) -> Result<Output>;

    /// Runs the command and returns its output whatever the exit status. Unlike
    /// [`Command::output`], the error names the program when it cannot be started.
    fn spawn_output(&mut self) -> Result<Output>;

    /// Returns the command's stdout if execution is successful, otherwise, throws an error.
    fn get_stdout_lossy(&mut self) -> Result<String>;
}

impl CommandUtils for Command {
    #[track_caller]
    fn exec(&mut self) -> Result<Output> {
        trace!(command=?self, "executing");

        let output = self.spawn_output()?;

        trace!(code=?output.status.code(), ?output);

        if output.status.success() {
            Ok(output)
        } else {
            let stdout = String::from_utf8_lossy(&output.stdout);
            let stdout = stdout.trim();
            let stderr = String::from_utf8_lossy(&output.stderr);
            let stderr = stderr.trim();
            let msg = if stdout.is_empty() {
                stderr.to_string()
            } else if stderr.is_empty() {
                stdout.to_string()
            } else {
                format!("stdout:\n{stdout}\n\nstderr:\n{stderr}")
            };

            let mut name = self.get_program().to_string_lossy();
            if let Some(arg) = self.get_args().next() {
                let arg = arg.to_string_lossy();
                if !arg.starts_with('-') {
                    let name = name.to_mut();
                    name.push(' ');
                    name.push_str(&arg);
                }
            }

            let mut err = match output.status.code() {
                Some(code) => format!("{name} exited with code {code}"),
                None => format!("{name} terminated by a signal"),
            };
            if !msg.is_empty() {
                err.push(':');
                err.push(if msg.lines().count() == 1 { ' ' } else { '\n' });
                err.push_str(&msg);
            }
            Err(eyre::eyre!(err))
        }
    }

    fn spawn_output(&mut self) -> Result<Output> {
        self.output().wrap_err_with(|| {
            let program = self.get_program().to_string_lossy();
            if let Some(dir) = self.get_current_dir() {
                format!("could not run `{program}` in {}", dir.display())
            } else {
                format!("could not run `{program}`")
            }
        })
    }

    #[track_caller]
    fn get_stdout_lossy(&mut self) -> Result<String> {
        let output = self.exec()?;
        let stdout = String::from_utf8_lossy(&output.stdout);
        Ok(stdout.trim().into())
    }
}

#[derive(Clone, Copy, Debug)]
pub struct Git<'a> {
    pub root: &'a Path,
    pub quiet: bool,
    pub shallow: bool,
}

impl<'a> Git<'a> {
    pub fn new(root: &'a Path) -> Self {
        Self { root, quiet: shell::is_quiet(), shallow: false }
    }

    pub fn from_config(config: &'a Config) -> Self {
        Self::new(config.root.as_path())
    }

    pub fn root_of(relative_to: &Path) -> Result<PathBuf> {
        let output = Self::cmd_no_root()
            .current_dir(relative_to)
            .args(["rev-parse", "--show-toplevel"])
            .get_stdout_lossy()?;
        Ok(PathBuf::from(output))
    }

    pub fn clone(
        shallow: bool,
        from: impl AsRef<OsStr>,
        to: Option<impl AsRef<OsStr>>,
    ) -> Result<()> {
        Self::cmd_no_root()
            .stderr(Stdio::inherit())
            .args(["clone", "--recurse-submodules"])
            .args(shallow.then_some("--depth=1"))
            .args(shallow.then_some("--shallow-submodules"))
            .arg(from)
            .args(to)
            .exec()
            .map(drop)
    }

    pub fn fetch(
        self,
        shallow: bool,
        remote: impl AsRef<OsStr>,
        branch: Option<impl AsRef<OsStr>>,
    ) -> Result<()> {
        self.cmd()
            .stderr(Stdio::inherit())
            .arg("fetch")
            .args(shallow.then_some("--no-tags"))
            .args(shallow.then_some("--depth=1"))
            .arg(remote)
            .args(branch)
            .exec()
            .map(drop)
    }

    pub const fn root(self, root: &Path) -> Git<'_> {
        Git { root, ..self }
    }

    pub const fn quiet(self, quiet: bool) -> Self {
        Self { quiet, ..self }
    }

    /// True to perform shallow clones
    pub const fn shallow(self, shallow: bool) -> Self {
        Self { shallow, ..self }
    }

    pub fn checkout(self, recursive: bool, tag: impl AsRef<OsStr>) -> Result<()> {
        let tag = tag.as_ref();
        validate_checkout_ref(tag)?;
        self.cmd()
            .arg("checkout")
            .args(recursive.then_some("--recurse-submodules"))
            .arg(tag)
            .arg("--")
            .exec()
            .map(drop)
    }

    /// Returns the current HEAD commit hash of the current branch.
    pub fn head(self) -> Result<String> {
        self.cmd().args(["rev-parse", "HEAD"]).get_stdout_lossy()
    }

    pub fn checkout_at(self, tag: impl AsRef<OsStr>, at: &Path) -> Result<()> {
        let tag = tag.as_ref();
        validate_checkout_ref(tag)?;
        self.cmd_at(at).arg("checkout").arg(tag).arg("--").exec().map(drop)
    }

    pub fn init(self) -> Result<()> {
        self.cmd().arg("init").exec().map(drop)
    }

    pub fn current_rev_branch(self, at: &Path) -> Result<(String, String)> {
        let rev = self.cmd_at(at).args(["rev-parse", "HEAD"]).get_stdout_lossy()?;
        let branch =
            self.cmd_at(at).args(["rev-parse", "--abbrev-ref", "HEAD"]).get_stdout_lossy()?;
        Ok((rev, branch))
    }

    #[expect(clippy::should_implement_trait)] // this is not std::ops::Add clippy
    pub fn add<I, S>(self, paths: I) -> Result<()>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        self.cmd().arg("add").args(paths).exec().map(drop)
    }

    pub fn add_literal(self, path: &Path) -> Result<()> {
        self.cmd().args(["--literal-pathspecs", "add", "--"]).arg(path).exec().map(drop)
    }

    pub fn reset(self, hard: bool, tree: impl AsRef<OsStr>) -> Result<()> {
        self.cmd().arg("reset").args(hard.then_some("--hard")).arg(tree).exec().map(drop)
    }

    pub fn commit_tree(
        self,
        tree: impl AsRef<OsStr>,
        msg: Option<impl AsRef<OsStr>>,
    ) -> Result<String> {
        self.cmd()
            .arg("commit-tree")
            .arg(tree)
            .args(msg.as_ref().is_some().then_some("-m"))
            .args(msg)
            .get_stdout_lossy()
    }

    pub fn rm<I, S>(self, force: bool, paths: I) -> Result<()>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        self.cmd().arg("rm").args(force.then_some("--force")).args(paths).exec().map(drop)
    }

    pub fn remove_index_path(self, path: &Path) -> Result<()> {
        self.cmd()
            .args(["--literal-pathspecs", "rm", "--cached", "--force", "--"])
            .arg(path)
            .exec()
            .map(drop)
    }

    pub fn commit(self, msg: &str) -> Result<()> {
        let output = self
            .cmd()
            .args(["commit", "-m", msg])
            .args(cfg!(any(test, debug_assertions)).then_some("--no-gpg-sign"))
            .spawn_output()?;
        if !output.status.success() {
            let stdout = String::from_utf8_lossy(&output.stdout);
            let stderr = String::from_utf8_lossy(&output.stderr);
            // ignore "nothing to commit" error
            let msg = "nothing to commit, working tree clean";
            if !(stdout.contains(msg) || stderr.contains(msg)) {
                return Err(eyre::eyre!(
                    "failed to commit (code={:?}, stdout={:?}, stderr={:?})",
                    output.status.code(),
                    stdout.trim(),
                    stderr.trim()
                ));
            }
        }
        Ok(())
    }

    pub fn is_in_repo(self) -> Result<bool> {
        self.cmd()
            .args(["rev-parse", "--is-inside-work-tree"])
            .spawn_output()
            .map(|output| output.status.success())
    }

    pub fn is_repo_root(self) -> Result<bool> {
        self.cmd().args(["rev-parse", "--show-cdup"]).get_stdout_lossy().map(|s| s.is_empty())
    }

    pub fn is_clean(self) -> Result<bool> {
        self.cmd().args(["status", "--porcelain"]).exec().map(|out| out.stdout.is_empty())
    }

    pub fn is_path_clean(self, path: &Path) -> Result<bool> {
        self.cmd()
            .args(["--literal-pathspecs", "status", "--porcelain", "--"])
            .arg(path)
            .exec()
            .map(|out| out.stdout.is_empty())
    }

    pub fn has_branch(self, branch: impl AsRef<OsStr>, at: &Path) -> Result<bool> {
        self.cmd_at(at)
            .args(["branch", "--list", "--no-color"])
            .arg(branch)
            .get_stdout_lossy()
            .map(|stdout| !stdout.is_empty())
    }

    pub fn has_tag(self, tag: impl AsRef<OsStr>, at: &Path) -> Result<bool> {
        self.cmd_at(at)
            .args(["tag", "--list"])
            .arg(tag)
            .get_stdout_lossy()
            .map(|stdout| !stdout.is_empty())
    }

    pub fn has_rev(self, rev: impl AsRef<OsStr>, at: &Path) -> Result<bool> {
        self.cmd_at(at)
            .args(["cat-file", "-t"])
            .arg(rev)
            .get_stdout_lossy()
            .map(|stdout| &stdout == "commit")
    }

    pub fn get_rev(self, tag_or_branch: impl AsRef<OsStr>, at: &Path) -> Result<String> {
        self.cmd_at(at).args(["rev-list", "-n", "1"]).arg(tag_or_branch).get_stdout_lossy()
    }

    pub fn ensure_clean(self) -> Result<()> {
        if self.is_clean()? {
            Ok(())
        } else {
            Err(eyre::eyre!(
                "\
The target directory is a part of or on its own an already initialized git repository,
and it requires clean working and staging areas, including no untracked files.

Check the current git repository's status with `git status`.
Then, you can track files with `git add ...` and then commit them with `git commit`,
ignore them in the `.gitignore` file."
            ))
        }
    }

    pub fn commit_hash(self, short: bool, revision: &str) -> Result<String> {
        self.cmd()
            .arg("rev-parse")
            .args(short.then_some("--short"))
            .arg(revision)
            .get_stdout_lossy()
    }

    pub fn tag(self) -> Result<String> {
        self.cmd().arg("tag").get_stdout_lossy()
    }

    /// Returns the tag the commit first appeared in.
    ///
    /// E.g Take rev = `abc1234`. This commit can be found in multiple releases (tags).
    /// Consider releases: `v0.1.0`, `v0.2.0`, `v0.3.0` in chronological order, `rev` first appeared
    /// in `v0.2.0`.
    ///
    /// Hence, `tag_for_commit("abc1234")` will return `v0.2.0`.
    pub fn tag_for_commit(self, rev: &str, at: &Path) -> Result<Option<String>> {
        self.cmd_at(at)
            .args(["tag", "--contains"])
            .arg(rev)
            .get_stdout_lossy()
            .map(|stdout| stdout.lines().next().map(str::to_string))
    }

    /// Returns a list of tuples of submodule paths and their respective branches.
    ///
    /// This function reads the `.gitmodules` file and returns the paths of all submodules that have
    /// a branch. The paths are relative to the Git::root_of(git.root) and not lib/ directory.
    ///
    /// `at` is the dir in which the `.gitmodules` file is located, this is the git root.
    /// `lib` is name of the directory where the submodules are located.
    pub fn read_submodules_with_branch(
        self,
        at: &Path,
        lib: &OsStr,
    ) -> Result<HashMap<PathBuf, String>> {
        // Let Git decode config quoting, escapes, whitespace, and comments.
        let gitmodules = self
            .cmd_at(at)
            .args(["config", "--null", "--list", "--file", ".gitmodules"])
            .get_stdout_lossy()?;
        let entries = gitmodules
            .split_terminator('\0')
            .filter_map(|entry| entry.split_once('\n'))
            .collect::<Vec<_>>();
        // Resolve paths using Git's last-value semantics, but retain branch record order so
        // the last branch wins when different submodule paths normalize to the same path.
        let values = entries.iter().copied().collect::<HashMap<_, _>>();

        let paths = entries
            .iter()
            .filter_map(|(key, branch)| {
                let name = key.strip_prefix("submodule.")?.strip_suffix(".branch")?;
                let path = PathBuf::from(*values.get(format!("submodule.{name}.path").as_str())?);
                trace!(path = %path.display(), "unstripped path");

                // Keep only the components that come after the lib directory.
                // This needs to be done because the lockfile uses paths relative foundry project
                // root whereas .gitmodules use paths relative to the git root which may not be the
                // project root. e.g monorepo.
                // Hence, if path is lib/solady, then `lib/solady` is kept. if path is
                // packages/contract-bedrock/lib/solady, then `lib/solady` is kept.
                let lib_pos = path.components().find_position(|c| c.as_os_str() == lib);
                let path = path
                    .components()
                    .skip(lib_pos.map(|(i, _)| i).unwrap_or(0))
                    .collect::<PathBuf>();

                Some((path, (*branch).to_string()))
            })
            .collect::<HashMap<_, _>>();

        Ok(paths)
    }

    pub fn has_missing_dependencies<I, S>(self, paths: I) -> Result<bool>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        let paths = paths.into_iter().map(|path| path.as_ref().to_owned()).collect::<Vec<_>>();
        if self.submodules_initialized(&paths).unwrap_or(false) {
            return Ok(false);
        }

        self.cmd()
            .args(["submodule", "status"])
            .args(&paths)
            .get_stdout_lossy()
            .map(|stdout| stdout.lines().any(|line| line.starts_with('-')))
    }

    /// Returns true if all submodules matching `paths` have initialized worktrees.
    fn submodules_initialized(self, paths: &[OsString]) -> Result<bool> {
        // Let Git resolve relative roots.
        if !self.root.is_absolute() {
            return Ok(false);
        }
        let Some(root) = find_git_root(self.root)? else {
            return Ok(true);
        };
        let root = root.as_path();
        if paths.iter().any(|path| {
            Path::new(path)
                .components()
                .any(|component| matches!(component, std::path::Component::ParentDir))
        }) {
            return Ok(false);
        }
        let relative_root = self.root.strip_prefix(root).unwrap_or_else(|_| Path::new(""));
        let gitmodules = root.join(".gitmodules");
        if !gitmodules.is_file() {
            // Removing .gitmodules does not remove gitlinks from the index. Let Git handle
            // any remaining submodules, including those without a .gitmodules mapping.
            return Ok(!self.has_gitlinks(paths)?);
        }

        let output = Command::new("git")
            .args(["config", "--null", "--file"])
            .arg(gitmodules)
            .args(["--get-regexp", r"^submodule\..*\.path$"])
            .get_stdout_lossy()?;

        for entry in output.split_terminator('\0') {
            let (_, path) = entry
                .split_once('\n')
                .ok_or_else(|| eyre::eyre!("invalid submodule path config"))?;
            let path = Path::new(path);
            let matches = paths.is_empty()
                || paths.iter().any(|prefix| {
                    let prefix = Path::new(prefix);
                    if prefix.is_absolute() {
                        prefix.strip_prefix(root).is_ok_and(|prefix| path.starts_with(prefix))
                    } else {
                        path.starts_with(relative_root.join(prefix))
                    }
                });
            if matches && !root.join(path).join(".git").exists() {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// Returns true if the index contains submodules in `paths`, or anywhere if `paths` is empty.
    ///
    /// Unlike `git submodule status`, a shell script that starts many processes, this only reads
    /// the index.
    fn has_gitlinks(self, paths: &[OsString]) -> Result<bool> {
        let mut cmd = self.cmd();
        cmd.args(["ls-files", "--stage", "-z", "--"]);
        if paths.is_empty() {
            // Without a path, Git only lists files below the current directory.
            cmd.arg(":/");
        }
        let files = cmd.args(paths).get_stdout_lossy()?;
        Ok(files.split_terminator('\0').any(|file| file.starts_with("160000 ")))
    }

    /// Returns true if the given path has submodules by checking `git submodule status`
    pub fn has_submodules<I, S>(self, paths: I) -> Result<bool>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        self.cmd()
            .args(["submodule", "status"])
            .args(paths)
            .get_stdout_lossy()
            .map(|stdout| stdout.trim().lines().next().is_some())
    }

    pub fn submodule_add(
        self,
        force: bool,
        url: impl AsRef<OsStr>,
        path: impl AsRef<OsStr>,
    ) -> Result<()> {
        self.cmd()
            .arg("--literal-pathspecs")
            .stderr(self.stderr())
            .args(["submodule", "add"])
            .args(self.shallow.then_some("--depth=1"))
            .args(force.then_some("--force"))
            .arg(url)
            .arg(path)
            .exec()
            .map(drop)
    }

    pub fn submodule_update<I, S>(
        self,
        force: bool,
        remote: bool,
        no_fetch: bool,
        recursive: bool,
        paths: I,
    ) -> Result<()>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        self.cmd()
            .arg("--literal-pathspecs")
            .stderr(self.stderr())
            .args(["submodule", "update", "--progress", "--init"])
            // Clone new submodules in parallel since cloning waits on the network;
            // `git config --global submodule.fetchJobs 1` keeps git's own behavior.
            .args((!self.has_fetch_jobs_config()).then_some("--jobs=8"))
            .args(self.shallow.then_some("--depth=1"))
            .args(force.then_some("--force"))
            .args(remote.then_some("--remote"))
            .args(no_fetch.then_some("--no-fetch"))
            .args(recursive.then_some("--recursive"))
            .arg("--")
            .args(paths)
            .exec()
            .map(drop)
    }

    /// Returns whether the user configured `submodule.fetchJobs`, which `--jobs` would override.
    fn has_fetch_jobs_config(self) -> bool {
        self.cmd().args(["config", "--get", "submodule.fetchJobs"]).exec().is_ok()
    }

    pub fn submodule_foreach(self, recursive: bool, cmd: impl AsRef<OsStr>) -> Result<()> {
        self.cmd()
            .stderr(self.stderr())
            .args(["submodule", "foreach"])
            .args(recursive.then_some("--recursive"))
            .arg(cmd)
            .exec()
            .map(drop)
    }

    /// If the status is prefix with `-`, the submodule is not initialized.
    ///
    /// Ref: <https://git-scm.com/docs/git-submodule#Documentation/git-submodule.txt-status--cached--recursive--ltpathgt82308203>
    pub fn submodules_uninitialized(self) -> Result<bool> {
        // keep behavior consistent with `has_missing_dependencies`, but avoid duplicating the
        // "submodule status has '-' prefix" logic.
        self.has_missing_dependencies(std::iter::empty::<&OsStr>())
    }

    /// Initializes the git submodules.
    pub fn submodule_init(self) -> Result<()> {
        self.cmd().stderr(self.stderr()).args(["submodule", "init"]).exec().map(drop)
    }

    pub fn submodules(&self) -> Result<Submodules> {
        self.cmd().args(["submodule", "status"]).get_stdout_lossy().map(|stdout| stdout.parse())?
    }

    /// Returns all submodules of the enclosing repository, with paths relative to this Git root.
    ///
    /// Submodules outside of this Git root have paths that start with `..`.
    pub fn submodules_in_repo(&self) -> Result<Vec<SubmoduleCheckout>> {
        let repo_root = Self::root_of(self.root)?;
        let root = canonicalize_path(self.root)?;
        let prefix = root.strip_prefix(&repo_root).map_err(|_| {
            eyre::eyre!("Project root is not contained in Git root {}", repo_root.display())
        })?;
        self.submodules_in_worktree(&relative_path(&repo_root, &root), &repo_root, prefix)
    }

    /// Returns submodules at or below `path`, with paths relative to this Git root, using mappings
    /// from the enclosing worktree.
    pub fn submodules_in_worktree(
        &self,
        path: &Path,
        worktree_root: &Path,
        worktree_prefix: &Path,
    ) -> Result<Vec<SubmoduleCheckout>> {
        let pathspec = if path.as_os_str().is_empty() { Path::new(".") } else { path };
        let output = self
            .cmd()
            .args(["--literal-pathspecs", "ls-files", "--stage", "-z", "--"])
            .arg(pathspec)
            .exec()?;
        let (_, mappings) = self.submodule_mappings_at(worktree_root)?;
        let mut gitlinks = BTreeMap::new();
        for entry in output.stdout.split(|byte| *byte == 0).filter(|entry| !entry.is_empty()) {
            let Some(separator) = entry.iter().position(|byte| *byte == b'\t') else {
                return Err(eyre::eyre!("invalid index entry"));
            };
            let mut fields = std::str::from_utf8(&entry[..separator])?.split_ascii_whitespace();
            let Some(mode) = fields.next() else {
                return Err(eyre::eyre!("invalid index entry"));
            };
            let Some(rev) = fields.next() else {
                return Err(eyre::eyre!("invalid index entry"));
            };
            let Some(stage) = fields.next() else {
                return Err(eyre::eyre!("invalid index entry"));
            };
            if fields.next().is_some() {
                return Err(eyre::eyre!("invalid index entry"));
            }
            if mode != "160000" {
                continue;
            }

            let submodule_path = PathBuf::from(std::str::from_utf8(&entry[separator + 1..])?);
            let worktree_path = normalize_path(&worktree_prefix.join(&submodule_path));
            if !mappings.contains(&worktree_path) {
                gitlinks.insert(
                    submodule_path.clone(),
                    SubmoduleCheckout {
                        status: SubmoduleCheckoutStatus::MissingMapping,
                        rev: rev.to_string(),
                        path: submodule_path,
                    },
                );
                continue;
            }
            if stage != "0" {
                gitlinks.insert(
                    submodule_path.clone(),
                    SubmoduleCheckout {
                        status: SubmoduleCheckoutStatus::Conflicted,
                        rev: rev.to_string(),
                        path: submodule_path,
                    },
                );
                continue;
            }

            let status = self
                .cmd()
                .args(["--literal-pathspecs", "submodule", "status", "--"])
                .arg(&submodule_path)
                .get_stdout_lossy()?;
            let (status, rev) = match status.as_bytes().first() {
                Some(b'-') => (SubmoduleCheckoutStatus::Uninitialized, &status[1..]),
                Some(b'+') => (SubmoduleCheckoutStatus::Modified, &status[1..]),
                Some(b'U') => (SubmoduleCheckoutStatus::Conflicted, &status[1..]),
                Some(_) => (SubmoduleCheckoutStatus::Current, status.as_str()),
                None => return Err(eyre::eyre!("missing submodule status")),
            };
            let rev = rev
                .split_ascii_whitespace()
                .next()
                .ok_or_else(|| eyre::eyre!("invalid submodule status"))?;
            gitlinks.insert(
                submodule_path.clone(),
                SubmoduleCheckout { status, rev: rev.to_string(), path: submodule_path },
            );
        }
        Ok(gitlinks.into_values().collect())
    }

    pub fn submodule_sync(self) -> Result<()> {
        self.cmd().stderr(self.stderr()).args(["submodule", "sync"]).exec().map(drop)
    }

    /// Get the URL of a submodule from git config
    pub fn submodule_url(self, path: &Path) -> Result<Option<String>> {
        self.cmd()
            .args(["config", "--get", &format!("submodule.{}.url", path.to_slash_lossy())])
            .get_stdout_lossy()
            .map(|url| Some(url.trim().to_string()))
    }

    /// Returns whether `.gitmodules` contains the default section name or an exact path mapping.
    pub fn has_submodule_mapping(self, path: &Path) -> Result<bool> {
        let (names, paths) = self.submodule_mappings()?;
        Ok(names.contains(path) || paths.contains(path))
    }

    fn submodule_mappings(self) -> Result<(BTreeSet<PathBuf>, BTreeSet<PathBuf>)> {
        self.submodule_mappings_at(self.root)
    }

    fn submodule_mappings_at(self, root: &Path) -> Result<(BTreeSet<PathBuf>, BTreeSet<PathBuf>)> {
        let gitmodules = root.join(".gitmodules");
        if !gitmodules.exists() {
            return Ok(Default::default());
        }

        let output = self
            .cmd()
            .args(["config", "--null", "--file"])
            .arg(gitmodules)
            .args(["--get-regexp", r"^submodule\..*"])
            .spawn_output()?;
        match output.status.code() {
            Some(0) => {
                let mut names = BTreeSet::new();
                let mut paths = BTreeSet::new();
                for entry in
                    output.stdout.split(|byte| *byte == 0).filter(|entry| !entry.is_empty())
                {
                    let Some(separator) = entry.iter().position(|byte| *byte == b'\n') else {
                        return Err(eyre::eyre!("invalid submodule mapping entry"));
                    };
                    let key = std::str::from_utf8(&entry[..separator])?;
                    let value = std::str::from_utf8(&entry[separator + 1..])?;
                    let Some(key) = key.strip_prefix("submodule.") else { continue };
                    let Some((name, field)) = key.rsplit_once('.') else { continue };
                    names.insert(PathBuf::from(name));
                    if field == "path" {
                        paths.insert(PathBuf::from(value));
                    }
                }
                Ok((names, paths))
            }
            Some(1) => Ok(Default::default()),
            _ => Err(eyre::eyre!(
                "failed to inspect .gitmodules: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            )),
        }
    }

    /// Returns whether the index contains a submodule at the given path.
    pub fn is_gitlink(self, path: &Path) -> Result<bool> {
        self.cmd().args(["ls-files", "--stage", "-z", "--"]).arg(path).exec().map(|output| {
            let expected_path = path.to_slash_lossy();
            output.stdout.split(|byte| *byte == 0).any(|entry| {
                entry.starts_with(b"160000 ")
                    && entry
                        .iter()
                        .position(|byte| *byte == b'\t')
                        .and_then(|separator| entry.get(separator + 1..))
                        == Some(expected_path.as_bytes())
            })
        })
    }

    /// Returns whether the index contains any entry at or below the given path.
    pub fn has_index_entries(self, path: &Path) -> Result<bool> {
        self.cmd()
            .args(["--literal-pathspecs", "ls-files", "--stage", "-z", "--"])
            .arg(path)
            .exec()
            .map(|output| !output.stdout.is_empty())
    }

    /// Returns whether a regular stage-0 index entry has no flags and matches the worktree.
    pub fn is_normal_tracked_file(self, path: &Path) -> Result<bool> {
        let output = self
            .cmd()
            .args(["--literal-pathspecs", "ls-files", "--stage", "-v", "-z", "--"])
            .arg(path)
            .exec()?;
        let mut entries = output.stdout.split(|byte| *byte == 0).filter(|entry| !entry.is_empty());
        let Some(entry) = entries.next() else { return Ok(false) };
        if entries.next().is_some() {
            return Ok(false);
        }
        let Some(separator) = entry.iter().position(|byte| *byte == b'\t') else {
            return Err(eyre::eyre!("invalid index entry"));
        };
        if entry.get(separator + 1..) != Some(path.to_slash_lossy().as_bytes()) {
            return Ok(false);
        }
        let mut fields = std::str::from_utf8(&entry[..separator])?.split_ascii_whitespace();
        if fields.next() != Some("H") || !matches!(fields.next(), Some("100644" | "100755")) {
            return Ok(false);
        }
        let Some(index_hash) = fields.next() else { return Ok(false) };
        if fields.next() != Some("0") || fields.next().is_some() {
            return Ok(false);
        }
        let worktree_hash = self.cmd().args(["hash-object", "--"]).arg(path).get_stdout_lossy()?;
        Ok(worktree_hash.trim() == index_hash)
    }

    /// Returns whether local config contains values for the given submodule.
    pub fn has_submodule_config(self, path: &Path) -> Result<bool> {
        let pattern = format!(r"^submodule\.{}\.", regex::escape(&path.to_slash_lossy()));
        let output =
            self.cmd().args(["config", "--local", "--get-regexp", &pattern]).spawn_output()?;
        match output.status.code() {
            Some(0) => Ok(true),
            Some(1) => Ok(false),
            _ => Err(eyre::eyre!(
                "failed to inspect submodule config: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            )),
        }
    }

    /// Removes all local config values for the given submodule.
    pub fn remove_submodule_config(self, path: &Path) -> Result<()> {
        if self.has_submodule_config(path)? {
            let section = format!("submodule.{}", path.to_slash_lossy());
            self.cmd().args(["config", "--local", "--remove-section", &section]).exec()?;
        }
        Ok(())
    }

    /// Returns the absolute path to the repository's Git directory.
    pub fn absolute_git_dir(self) -> Result<PathBuf> {
        self.cmd().args(["rev-parse", "--absolute-git-dir"]).get_stdout_lossy().map(PathBuf::from)
    }

    /// Returns the absolute path to a file or directory in Git's metadata.
    pub fn git_path(self, path: &Path) -> Result<PathBuf> {
        let git_path = self.cmd().args(["rev-parse", "--git-path"]).arg(path).get_stdout_lossy()?;
        Ok(self.root.join(git_path))
    }

    /// Returns the fetch URL of the given remote, or `None` if it doesn't exist.
    pub fn remote_url(self, name: &str) -> Option<String> {
        self.cmd().args(["remote", "get-url", name]).get_stdout_lossy().ok()
    }

    /// Returns the path relative to the repository root for a `path` relative to this Git root.
    ///
    /// `.gitmodules` and Git's metadata identify submodules by this path.
    pub fn path_in_repo(self, path: &Path) -> Result<PathBuf> {
        let repo_root = Self::root_of(self.root)?;
        let path = normalize_path(&canonicalize_path(self.root)?.join(path));
        path.strip_prefix(&repo_root).map(Path::to_path_buf).wrap_err_with(|| {
            format!("{} is not contained in Git root {}", path.display(), repo_root.display())
        })
    }

    /// Sets the branch for a submodule.
    pub fn set_submodule_branch(self, rel_path: &Path, branch: &str) -> Result<()> {
        // Unlike other submodule commands, `set-branch` does not resolve paths relative to the
        // current directory.
        let path = self.path_in_repo(rel_path)?;
        self.cmd_at(&Self::root_of(self.root)?)
            .args(["submodule", "set-branch", "-b", branch])
            .arg(path.to_slash_lossy().as_ref())
            .exec()
            .map(drop)
    }

    /// Returns remote branch names as a newline-separated string.
    pub fn remote_branches(self) -> Result<String> {
        self.cmd().args(["branch", "-r", "--no-color", "--no-column"]).get_stdout_lossy()
    }

    /// Fetches a branch from origin and checks out a local tracking branch at the given path.
    pub fn fetch_and_checkout_branch(self, at: &Path, branch: &str) -> Result<()> {
        self.cmd_at(at).args(["fetch", "--", "origin", branch]).exec().map_err(|e| {
            eyre::eyre!(
                "Could not fetch latest changes for branch {branch} in submodule at {}: {e}",
                at.display()
            )
        })?;
        self.cmd_at(at)
            .args(["checkout", "-B", branch, &format!("origin/{branch}")])
            .exec()
            .map_err(|e| {
                eyre::eyre!(
                    "Could not checkout and track origin/{branch} for submodule at {}: {e}",
                    at.display()
                )
            })?;
        Ok(())
    }

    /// Checks out a branch without fetching or resetting an existing local branch.
    pub fn checkout_branch(self, recursive: bool, branch: &str) -> Result<()> {
        validate_checkout_ref(branch.as_ref())?;
        if self.has_branch(branch, self.root)? {
            return self.checkout(recursive, branch);
        }
        self.cmd()
            .arg("checkout")
            .args(recursive.then_some("--recurse-submodules"))
            .args(["-b", branch, &format!("refs/remotes/origin/{branch}"), "--"])
            .exec()
            .map(drop)
    }

    fn cmd(self) -> Command {
        let mut cmd = Self::cmd_no_root();
        cmd.current_dir(self.root);
        cmd
    }

    fn cmd_at(self, path: &Path) -> Command {
        let mut cmd = Self::cmd_no_root();
        cmd.current_dir(path);
        cmd
    }

    fn cmd_no_root() -> Command {
        let mut cmd = Command::new("git");
        cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
        cmd
    }

    // don't set this in cmd() because it's not wanted for all commands
    fn stderr(self) -> Stdio {
        if self.quiet { Stdio::piped() } else { Stdio::inherit() }
    }
}

fn validate_checkout_ref(reference: &OsStr) -> Result<()> {
    if reference.is_empty() || reference.as_encoded_bytes().starts_with(b"-") {
        eyre::bail!("Git checkout reference must not be empty or start with `-`");
    }
    Ok(())
}

/// Deserialized `git submodule status lib/dep` output.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq, Eq)]
pub struct Submodule {
    /// Current commit hash the submodule is checked out at.
    rev: String,
    /// Relative path to the submodule.
    path: PathBuf,
}

impl Submodule {
    pub const fn new(rev: String, path: PathBuf) -> Self {
        Self { rev, path }
    }

    pub fn rev(&self) -> &str {
        &self.rev
    }

    pub const fn path(&self) -> &PathBuf {
        &self.path
    }
}

/// A submodule checkout inspected without changing its worktree or index.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SubmoduleCheckout {
    status: SubmoduleCheckoutStatus,
    rev: String,
    path: PathBuf,
}

impl SubmoduleCheckout {
    pub const fn status(&self) -> SubmoduleCheckoutStatus {
        self.status
    }

    pub fn rev(&self) -> &str {
        &self.rev
    }

    pub const fn path(&self) -> &PathBuf {
        &self.path
    }
}

/// State of an inspected submodule checkout.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SubmoduleCheckoutStatus {
    /// The checkout matches the commit recorded by the superproject.
    Current,
    /// The submodule has not been initialized.
    Uninitialized,
    /// The checkout differs from the commit recorded by the superproject.
    Modified,
    /// The submodule has merge conflicts.
    Conflicted,
    /// The index contains a gitlink without a corresponding `.gitmodules` mapping.
    MissingMapping,
}

impl FromStr for Submodule {
    type Err = eyre::Report;

    fn from_str(s: &str) -> Result<Self> {
        let caps = SUBMODULE_STATUS_REGEX
            .captures(s)
            .ok_or_else(|| eyre::eyre!("Invalid submodule status format"))?;

        Ok(Self {
            rev: caps.get(1).unwrap().as_str().to_string(),
            path: PathBuf::from(caps.get(2).unwrap().as_str()),
        })
    }
}

/// Deserialized `git submodule status` output.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Submodules(pub Vec<Submodule>);

impl Submodules {
    pub const fn len(&self) -> usize {
        self.0.len()
    }

    pub const fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

impl FromStr for Submodules {
    type Err = eyre::Report;

    fn from_str(s: &str) -> Result<Self> {
        let subs = s.lines().map(str::parse).collect::<Result<Vec<Submodule>>>()?;
        Ok(Self(subs))
    }
}

impl<'a> IntoIterator for &'a Submodules {
    type Item = &'a Submodule;
    type IntoIter = std::slice::Iter<'a, Submodule>;

    fn into_iter(self) -> Self::IntoIter {
        self.0.iter()
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use alloy_primitives::U64;
    use alloy_provider::ProviderBuilder;
    use alloy_transport::mock::Asserter;
    use foundry_common::fs;
    use std::{env, fs::File, io::Write};
    use tempfile::tempdir;

    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn applies_gas_estimate_multiplier() {
        assert_eq!(apply_gas_estimate_multiplier(21_000, None, None, None).unwrap(), 21_000);
        assert_eq!(apply_gas_estimate_multiplier(21_000, Some(150), None, None).unwrap(), 31_500);
        assert_eq!(
            apply_gas_estimate_multiplier(21_000, Some(1_000_000_000_000_000), None, None).unwrap(),
            210_000_000_000_000_000
        );
        assert!(apply_gas_estimate_multiplier(u64::MAX, Some(101), None, None).is_err());
    }

    #[test]
    fn caps_gas_estimate_multiplier() {
        let cap = Some(30_000_000);
        assert_eq!(
            apply_capped_gas_estimate_multiplier(20_000_000, Some(130), cap).unwrap(),
            26_000_000
        );
        assert_eq!(
            apply_capped_gas_estimate_multiplier(25_000_000, Some(130), cap).unwrap(),
            30_000_000
        );
        // An estimate above the cap is kept as it is, for the node to reject with its reason.
        assert_eq!(
            apply_capped_gas_estimate_multiplier(31_000_000, Some(130), cap).unwrap(),
            31_000_000
        );
        assert_eq!(
            apply_capped_gas_estimate_multiplier(u64::MAX, Some(101), cap).unwrap(),
            u64::MAX
        );
        assert_eq!(
            apply_capped_gas_estimate_multiplier(25_000_000, None, cap).unwrap(),
            25_000_000
        );

        // Tempo mainnet and Moderato cap transactions at 30M, Ethereum mainnet at 2^24.
        assert_eq!(
            apply_gas_estimate_multiplier(25_000_000, Some(130), Some(4217), None).unwrap(),
            30_000_000
        );
        assert_eq!(
            apply_gas_estimate_multiplier(25_000_000, Some(130), Some(42431), None).unwrap(),
            30_000_000
        );
        assert_eq!(
            apply_gas_estimate_multiplier(15_000_000, Some(130), Some(1), None).unwrap(),
            1 << 24
        );
        // Arbitrum keeps the whole margin, since its own cap does not count L1 data gas.
        assert_eq!(
            apply_gas_estimate_multiplier(15_000_000, Some(130), Some(42161), None).unwrap(),
            19_500_000
        );
        // Chains without a known cap keep the whole margin.
        assert_eq!(
            apply_gas_estimate_multiplier(25_000_000, Some(130), Some(31337), None).unwrap(),
            32_500_000
        );

        // A chain without a known schedule takes the cap of the hardfork its node reports, and a
        // known schedule wins over a reported hardfork.
        let tempo = |hardfork: TempoHardfork| Some(FoundryHardfork::from(hardfork));
        let apply = |estimate, chain_id, hardfork| {
            apply_gas_estimate_multiplier(estimate, Some(130), Some(chain_id), hardfork).unwrap()
        };
        assert_eq!(apply(25_000_000, 31337, tempo(TempoHardfork::T1A)), 30_000_000);
        assert_eq!(apply(15_000_000, 31337, tempo(TempoHardfork::T1)), 1 << 24);
        assert_eq!(apply(15_000_000, 42431, tempo(TempoHardfork::T1)), 19_500_000);
    }

    #[tokio::test]
    async fn gas_cap_hardfork_queries_only_unscheduled_chains_with_a_margin() {
        let asserter = Asserter::new();
        asserter.push_success(&serde_json::json!({ "active": "T1A", "schedule": [] }));
        let provider =
            ProviderBuilder::<_, _, AnyNetwork>::default().connect_mocked_client(asserter.clone());

        // Neither a known schedule, a multiplier that leaves the estimate unchanged, nor a hardfork
        // the caller already read consumes the queued response.
        assert_eq!(gas_cap_hardfork(&provider, Some(4217), Some(130), None).await, None);
        assert_eq!(gas_cap_hardfork(&provider, Some(31337), None, None).await, None);
        assert_eq!(gas_cap_hardfork(&provider, Some(31337), Some(100), None).await, None);
        assert_eq!(gas_cap_hardfork(&provider, None, Some(130), None).await, None);
        assert_eq!(
            gas_cap_hardfork(&provider, Some(31337), Some(130), Some(TempoHardfork::T1)).await,
            Some(TempoHardfork::T1.into())
        );
        assert_eq!(
            gas_cap_hardfork(&provider, Some(31337), Some(130), None).await,
            Some(TempoHardfork::T1A.into())
        );
        assert!(asserter.read_q().is_empty());
    }

    #[test]
    fn checkout_does_not_parse_revision_as_option() {
        let tmp = tempdir().unwrap();
        let git = Git::new(tmp.path());
        git.init().unwrap();
        fs::write(tmp.path().join("file"), "clean\n").unwrap();
        git.add(["file"]).unwrap();
        git.commit("initial").unwrap();
        fs::write(tmp.path().join("file"), "dirty\n").unwrap();

        assert!(git.checkout_at("-f", tmp.path()).is_err());
        assert!(git.checkout_branch(false, "-f").is_err());
        assert_eq!(fs::read_to_string(tmp.path().join("file")).unwrap(), "dirty\n");
    }

    #[cfg(unix)]
    #[test]
    fn fetch_does_not_parse_branch_as_option() {
        let remote = tempdir().unwrap();
        let remote_git = Git::new(remote.path());
        remote_git.init().unwrap();
        fs::write(remote.path().join("file"), "content\n").unwrap();
        remote_git.add(["file"]).unwrap();
        remote_git.commit("initial").unwrap();

        let tmp = tempdir().unwrap();
        Git::clone(false, remote.path(), Some(tmp.path())).unwrap();

        let marker = tmp.path().join("upload-pack-ran");
        let upload_pack = tmp.path().join("upload-pack");
        fs::write(
            &upload_pack,
            format!("#!/bin/sh\ntouch '{}'\nexec git-upload-pack \"$@\"\n", marker.display()),
        )
        .unwrap();
        let mut permissions = std::fs::metadata(&upload_pack).unwrap().permissions();
        permissions.set_mode(0o755);
        std::fs::set_permissions(&upload_pack, permissions).unwrap();

        let branch = format!("--upload-pack={}", upload_pack.display());
        assert!(Git::new(tmp.path()).fetch_and_checkout_branch(tmp.path(), &branch).is_err());
        assert!(!marker.exists());
    }

    #[test]
    fn parse_submodule_status() {
        let s = "+8829465a08cac423dcf59852f21e448449c1a1a8 lib/openzeppelin-contracts (v4.8.0-791-g8829465a)";
        let sub = Submodule::from_str(s).unwrap();
        assert_eq!(sub.rev(), "8829465a08cac423dcf59852f21e448449c1a1a8");
        assert_eq!(sub.path(), Path::new("lib/openzeppelin-contracts"));

        let s = "-8829465a08cac423dcf59852f21e448449c1a1a8 lib/openzeppelin-contracts";
        let sub = Submodule::from_str(s).unwrap();
        assert_eq!(sub.rev(), "8829465a08cac423dcf59852f21e448449c1a1a8");
        assert_eq!(sub.path(), Path::new("lib/openzeppelin-contracts"));

        let s = "8829465a08cac423dcf59852f21e448449c1a1a8 lib/openzeppelin-contracts";
        let sub = Submodule::from_str(s).unwrap();
        assert_eq!(sub.rev(), "8829465a08cac423dcf59852f21e448449c1a1a8");
        assert_eq!(sub.path(), Path::new("lib/openzeppelin-contracts"));
    }

    #[test]
    fn parse_multiline_submodule_status() {
        let s = r#"+d3db4ef90a72b7d24aa5a2e5c649593eaef7801d lib/forge-std (v1.9.4-6-gd3db4ef)
+8829465a08cac423dcf59852f21e448449c1a1a8 lib/openzeppelin-contracts (v4.8.0-791-g8829465a)
"#;
        let subs = Submodules::from_str(s).unwrap().0;
        assert_eq!(subs.len(), 2);
        assert_eq!(subs[0].rev(), "d3db4ef90a72b7d24aa5a2e5c649593eaef7801d");
        assert_eq!(subs[0].path(), Path::new("lib/forge-std"));
        assert_eq!(subs[1].rev(), "8829465a08cac423dcf59852f21e448449c1a1a8");
        assert_eq!(subs[1].path(), Path::new("lib/openzeppelin-contracts"));
    }

    #[test]
    fn deserialize_submodule() {
        let submodule: Submodule =
            parse_json(r#"{"rev":"8829465a08cac423dcf59852f21e448449c1a1a8","path":"lib/dep"}"#)
                .unwrap();
        assert_eq!(submodule.rev(), "8829465a08cac423dcf59852f21e448449c1a1a8");
        assert_eq!(submodule.path(), Path::new("lib/dep"));
        assert_eq!(
            serde_json::to_value(submodule).unwrap(),
            serde_json::json!({
                "rev": "8829465a08cac423dcf59852f21e448449c1a1a8",
                "path": "lib/dep",
            })
        );
    }

    #[test]
    fn skips_submodule_status_if_dependencies_are_initialized() {
        let tmp = tempdir().unwrap();
        let root = tmp.path();
        std::fs::create_dir(root.join(".git")).unwrap();
        std::fs::write(
            root.join(".gitmodules"),
            r#"[submodule "lib/forge-std"]
	path = lib/forge-std
	url = https://github.com/foundry-rs/forge-std
"#,
        )
        .unwrap();
        std::fs::create_dir_all(root.join("lib/forge-std/.git")).unwrap();

        let git = Git::new(root);
        assert!(git.submodules_initialized(&["lib".into()]).unwrap());
        assert!(git.submodules_initialized(&[root.join("lib").into()]).unwrap());

        let nested = root.join("packages/contracts");
        std::fs::create_dir_all(&nested).unwrap();
        assert!(!Git::new(&nested).submodules_initialized(&["../../lib".into()]).unwrap());

        // The fast path succeeds even though this is not a real Git repository.
        assert!(!git.has_missing_dependencies(["lib"]).unwrap());

        std::fs::remove_dir(root.join("lib/forge-std/.git")).unwrap();
        assert!(!git.submodules_initialized(&["lib".into()]).unwrap());
    }

    #[test]
    fn foundry_path_ext_works() {
        let p = Path::new("contracts/MyTest.t.sol");
        assert!(p.is_sol_test());
        assert!(p.is_sol());
        let p = Path::new("contracts/Greeter.sol");
        assert!(!p.is_sol_test());
    }

    #[test]
    fn parse_ether_value_accepts_hex_prefixed_wei() {
        assert_eq!(parse_ether_value("0x10").unwrap(), U256::from(16));
        assert_eq!(parse_ether_value("0X10").unwrap(), U256::from(16));
        assert_eq!(parse_ether_value("0x12").unwrap(), U256::from(0x12));
        assert_eq!(parse_ether_value("0xff").unwrap(), U256::from(0xff));
        assert_eq!(parse_ether_value("100").unwrap(), U256::from(100));
        assert_eq!(parse_ether_value("1ether").unwrap(), U256::from(1000000000000000000u128));
    }

    #[test]
    fn parse_uint_rejects_empty_digits() {
        for s in ["", "_", "0x", "0X", "0x_", "0b", "0o"] {
            let err = parse_uint::<U256>(s).unwrap_err().to_string();
            assert_eq!(err, "cannot parse integer from empty string", "{s:?}");
            assert!(parse_uint::<U64>(s).is_err(), "{s:?}");
            assert!(parse_ether_value(s).is_err(), "{s:?}");
        }
        for (s, n) in [("0", 0), ("1_000", 1000), ("0x0", 0), ("0X10", 16), ("0b11", 3)] {
            assert_eq!(parse_uint::<U256>(s).unwrap(), U256::from(n), "{s:?}");
        }
        assert!(parse_uint::<U256>("1e18").is_err());
        assert_eq!(parse_ether_value("1gwei").unwrap(), U256::from(1_000_000_000));
    }

    // loads .env from cwd and project dir, See [`find_project_root()`]
    #[test]
    fn can_load_dotenv() {
        let temp = tempdir().unwrap();
        Git::new(temp.path()).init().unwrap();
        let cwd_env = temp.path().join(".env");
        fs::create_file(temp.path().join("foundry.toml")).unwrap();
        let nested = temp.path().join("nested");
        fs::create_dir(&nested).unwrap();

        let mut cwd_file = File::create(cwd_env).unwrap();
        let mut prj_file = File::create(nested.join(".env")).unwrap();

        cwd_file.write_all(b"TESTCWDKEY=cwd_val\nBROWSER=./project-browser").unwrap();
        cwd_file.sync_all().unwrap();

        prj_file.write_all(b"TESTPRJKEY=prj_val\nBROWSER=./nested-browser").unwrap();
        prj_file.sync_all().unwrap();

        let browser = env::var_os("BROWSER");
        let selected = env::var_os("FOUNDRY_ENV_FILE");
        unsafe {
            env::remove_var("BROWSER");
            env::remove_var("FOUNDRY_ENV_FILE");
        }
        let cwd = env::current_dir().unwrap();
        env::set_current_dir(&nested).unwrap();
        let result = load_dotenv();
        env::set_current_dir(cwd).unwrap();

        let loaded_browser = env::var_os("BROWSER");
        unsafe {
            if let Some(selected) = selected {
                env::set_var("FOUNDRY_ENV_FILE", selected);
            }
            if let Some(browser) = browser {
                env::set_var("BROWSER", browser);
            } else {
                env::remove_var("BROWSER");
            }
        }

        assert!(result.unwrap().is_empty());
        assert_eq!(env::var("TESTCWDKEY").unwrap(), "cwd_val");
        assert_eq!(env::var("TESTPRJKEY").unwrap(), "prj_val");
        assert_eq!(loaded_browser.as_deref(), Some(OsStr::new("./project-browser")));
    }

    #[test]
    fn test_read_gitmodules() {
        let tmp = tempdir().unwrap();
        let read = |contents: &str| {
            fs::write(tmp.path().join(".gitmodules"), contents).unwrap();
            Git::new(tmp.path()).read_submodules_with_branch(tmp.path(), OsStr::new("lib")).unwrap()
        };
        let gitmodules = r#"
        [submodule "lib/solady"]
        path = lib/solady
        url = ""
        branch = v0.1.0
        [submodule "lib/openzeppelin-contracts"]
        path = lib/openzeppelin-contracts
        url = ""
        branch = v4.8.0-791-g8829465a
        [submodule "lib/forge-std"]
        path = lib/forge-std
        url = ""
"#;

        let paths = read(gitmodules);

        assert_eq!(paths.get(Path::new("lib/solady")).unwrap(), "v0.1.0");
        assert_eq!(
            paths.get(Path::new("lib/openzeppelin-contracts")).unwrap(),
            "v4.8.0-791-g8829465a"
        );

        let no_branch_gitmodules = r#"
        [submodule "lib/solady"]
        path = lib/solady
        url = ""
        [submodule "lib/openzeppelin-contracts"]
        path = lib/openzeppelin-contracts
        url = ""
        [submodule "lib/forge-std"]
        path = lib/forge-std
        url = ""
"#;
        let paths = read(no_branch_gitmodules);

        assert!(paths.is_empty());

        let branch_in_between = r#"
        [submodule "lib/solady"]
        path = lib/solady
        url = ""
        [submodule "lib/openzeppelin-contracts"]
        path = lib/openzeppelin-contracts
        url = ""
        branch = v4.8.0-791-g8829465a
        [submodule "lib/forge-std"]
        path = lib/forge-std
        url = ""
        "#;

        let paths = read(branch_in_between);

        assert_eq!(paths.len(), 1);
        assert_eq!(
            paths.get(Path::new("lib/openzeppelin-contracts")).unwrap(),
            "v4.8.0-791-g8829465a"
        );

        let quoted = r#"
        [submodule "named-dependency"]
        path = "packages/contracts/lib/dependency"
        branch="v1" # Git config quotes are not part of the branch name.
        [submodule "escaped"]
        path = lib/escaped
        branch = "feature/\"quoted\""
        [submodule "untracked"]
        path = lib/untracked
        "#;
        assert_eq!(
            read(quoted),
            HashMap::from_iter([
                (PathBuf::from("lib/dependency"), "v1".to_string()),
                (PathBuf::from("lib/escaped"), "feature/\"quoted\"".to_string()),
            ])
        );

        let collision = r#"
        [submodule "nested"]
        path = packages/other/lib/dep
        branch = develop
        [submodule "root"]
        path = lib/dep
        branch = stable
        "#;
        assert_eq!(
            read(collision),
            HashMap::from_iter([(PathBuf::from("lib/dep"), "stable".to_string())])
        );

        let duplicate_keys = r#"
        [submodule "dep"]
        path = lib/old
        branch = develop
        [submodule "dep"]
        branch = "stable"
        path = "packages/other/lib/dep"
        "#;
        assert_eq!(
            read(duplicate_keys),
            HashMap::from_iter([(PathBuf::from("lib/dep"), "stable".to_string())])
        );
    }

    #[test]
    fn skips_submodule_status_outside_repository() {
        let tmp = tempdir().unwrap();
        let root = tmp.path().join("nested/project");
        fs::create_dir_all(&root).unwrap();
        let git = Git::new(&root);
        assert!(git.submodules_initialized(&["lib".into()]).unwrap());
        assert!(!git.has_missing_dependencies(["lib"]).unwrap());
    }

    #[test]
    fn skips_submodule_status_without_submodules() {
        let tmp = tempdir().unwrap();
        let git = Git::new(tmp.path());
        git.init().unwrap();
        fs::write(tmp.path().join("tracked"), "tracked file").unwrap();
        git.add(["tracked"]).unwrap();

        assert!(git.submodules_initialized(&["lib".into()]).unwrap());
        assert!(!git.has_missing_dependencies(["lib"]).unwrap());

        let nested = tmp.path().join("packages/contracts");
        fs::create_dir_all(&nested).unwrap();
        let git = git.root(&nested);
        assert!(git.submodules_initialized(&["lib".into()]).unwrap());
        assert!(!git.has_missing_dependencies(["lib"]).unwrap());
    }

    #[test]
    fn detects_missing_dependencies_with_deleted_gitmodules() {
        let tmp = tempdir().unwrap();
        let git = Git::new(tmp.path());
        git.init().unwrap();
        let gitmodules = tmp.path().join(".gitmodules");
        fs::write(&gitmodules, "[submodule \"lib/dep\"]\n\tpath = lib/dep\n\turl = ../dep\n")
            .unwrap();
        git.add([".gitmodules"]).unwrap();
        git.cmd()
            .args([
                "update-index",
                "--add",
                "--cacheinfo",
                "160000,1111111111111111111111111111111111111111,lib/dep",
            ])
            .exec()
            .unwrap();
        assert!(git.has_missing_dependencies(["lib"]).unwrap());

        fs::remove_file(gitmodules).unwrap();
        assert!(!git.submodules_initialized(&["lib".into()]).unwrap());
        assert!(git.has_missing_dependencies(["lib"]).unwrap());

        let nested = tmp.path().join("nested");
        fs::create_dir(&nested).unwrap();
        assert!(!git.root(&nested).submodules_initialized(&[]).unwrap());
        assert!(git.root(&nested).submodules_uninitialized().unwrap());

        git.cmd().args(["rm", "--cached", ".gitmodules"]).exec().unwrap();
        assert!(!git.submodules_initialized(&["lib".into()]).unwrap());
        assert!(git.has_missing_dependencies(["lib"]).is_err());
    }

    #[test]
    fn skips_submodule_status_in_worktree_without_submodules() {
        let tmp = tempdir().unwrap();
        let root = tmp.path().join("main");
        fs::create_dir(&root).unwrap();
        let git = Git::new(&root);
        git.init().unwrap();
        git.cmd()
            .args([
                "-c",
                "user.name=Foundry",
                "-c",
                "user.email=foundry@example.com",
                "commit",
                "--no-gpg-sign",
                "--allow-empty",
                "-m",
                "test: initialize worktree fixture",
            ])
            .exec()
            .unwrap();
        let worktree = tmp.path().join("worktree");
        git.cmd().args(["worktree", "add", "--detach"]).arg(&worktree).exec().unwrap();

        assert!(worktree.join(".git").is_file());
        let git = git.root(&worktree);
        assert!(git.submodules_initialized(&["lib".into()]).unwrap());
        assert!(!git.has_missing_dependencies(["lib"]).unwrap());
    }

    #[test]
    fn sets_submodule_branch_with_native_path() {
        let tmp = tempdir().unwrap();
        let git = Git::new(tmp.path());
        git.init().unwrap();
        fs::write(
            tmp.path().join(".gitmodules"),
            "[submodule \"lib/dep\"]\npath = lib/dep\nurl = https://example.invalid/dep\n",
        )
        .unwrap();

        git.set_submodule_branch(&Path::new("lib").join("dep"), "feature/v1").unwrap();

        assert_eq!(
            git.read_submodules_with_branch(tmp.path(), OsStr::new("lib")).unwrap(),
            HashMap::from_iter([(PathBuf::from("lib/dep"), "feature/v1".to_string())])
        );
    }

    #[test]
    fn spawn_output_names_the_program() {
        let dir = tempdir().unwrap();
        let program = dir.path().join("missing-program");
        let err = Command::new(&program).spawn_output().unwrap_err();
        assert_eq!(err.to_string(), format!("could not run `{}`", program.display()));
        assert_eq!(
            err.downcast_ref::<std::io::Error>().unwrap().kind(),
            std::io::ErrorKind::NotFound
        );
    }

    #[test]
    fn spawn_output_preserves_working_directory_errors() {
        let dir = tempdir().unwrap();
        let missing = dir.path().join("missing");
        let file = dir.path().join("file");
        fs::write(&file, "not a directory").unwrap();

        for cwd in [&missing, &file] {
            let mut command = Command::new("git");
            command.current_dir(cwd);
            let original = command.output().unwrap_err();
            let err = command.spawn_output().unwrap_err();
            assert_eq!(err.to_string(), format!("could not run `git` in {}", cwd.display()));
            assert_eq!(err.downcast_ref::<std::io::Error>().unwrap().kind(), original.kind());
        }
    }

    #[cfg(unix)]
    #[test]
    fn spawn_output_preserves_executable_errors() {
        let dir = tempdir().unwrap();
        let program = dir.path().join("program");
        let interpreter = dir.path().join("missing-interpreter");
        fs::write(&program, format!("#!{}\n", interpreter.display())).unwrap();

        for (mode, kind) in
            [(0o755, std::io::ErrorKind::NotFound), (0o644, std::io::ErrorKind::PermissionDenied)]
        {
            let mut permissions = std::fs::metadata(&program).unwrap().permissions();
            permissions.set_mode(mode);
            std::fs::set_permissions(&program, permissions).unwrap();
            let err = Command::new(&program).spawn_output().unwrap_err();
            assert_eq!(err.to_string(), format!("could not run `{}`", program.display()));
            assert_eq!(err.downcast_ref::<std::io::Error>().unwrap().kind(), kind);
        }
    }
}
