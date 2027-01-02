//! # foundry-config
//!
//! Foundry configuration.

#![cfg_attr(not(test), warn(unused_crate_dependencies))]
#![cfg_attr(docsrs, feature(doc_cfg))]

#[macro_use]
extern crate tracing;

use crate::{
    cache::StorageCachingConfig, providers::relative_remapping_preserving_context_boundary,
};
use alloy_primitives::{Address, B256, U256, address, map::AddressHashMap};
use figment::Profile;
use filter::GlobMatcher;
use foundry_compilers::{
    artifacts::{
        BytecodeHash, EvmVersion, ModelCheckerSettings, OptimizerDetails, RevertStrings,
        output_selection::ContractOutputSelection, remappings::RelativeRemapping, serde_helpers,
    },
    utils::canonicalized,
};
use regex::Regex;
use serde::{Deserialize, Deserializer, Serialize, Serializer, de};
use std::{
    fs,
    path::{Path, PathBuf},
    str::FromStr,
};

#[cfg(doc)]
use figment::Provider;
#[cfg(doc)]
use providers::{FallbackProfileProvider, WarningsProvider};

mod macros;

pub mod utils;
pub use foundry_evm_hardforks::{
    ExecutionSpec, FoundryHardfork, FromEvmVersion, evm_spec_id, evm_spec_id_from_str,
};
pub use utils::*;

mod endpoints;
pub use endpoints::{
    ResolvedRpcEndpoint, ResolvedRpcEndpoints, RpcEndpoint, RpcEndpointUrl, RpcEndpoints,
    builtin_rpc_url,
};

mod etherscan;
pub use etherscan::{EtherscanConfigError, EtherscanConfigs, ResolvedEtherscanConfig};

pub mod resolve;
pub use resolve::UnresolvedEnvVarError;

pub mod cache;

pub mod fmt;
pub use fmt::FormatterConfig;

pub mod lint;
pub use lint::{LinterConfig, Severity as LintSeverity};

pub mod fs_permissions;
use fs_permissions::PathPermission;

pub use fs_permissions::FsPermissions;

pub mod error;

pub use error::SolidityErrorCode;

pub mod doc;
pub use doc::DocConfig;

pub mod filter;
pub use filter::SkipBuildFilters;

mod warning;
pub use warning::*;

pub mod fix;

// reexport so cli types can implement `figment::Provider` to easily merge compiler arguments
pub use alloy_chains::{Chain, NamedChain};
pub use figment;

pub mod providers;

pub use providers::Remappings;

mod fuzz;
pub use fuzz::{FuzzConfig, FuzzCorpusConfig, FuzzCorpusMutationWeights, FuzzDictionaryConfig};

mod invariant;
pub use invariant::{InvariantConfig, InvariantDepthMode, InvariantWorkers};

mod symbolic;
pub use symbolic::{
    SymbolicConfig, SymbolicExplorationOrder, SymbolicIntegerEncoding, SymbolicStorageLayout,
};

mod coverage;
pub use coverage::{CoverageConfig, CoverageReportKind, parse_lcov_version};

mod trace;
pub use trace::TracingConfig;

mod fee;
pub use fee::Eip1559FeeEstimatePreset;

pub mod mutation;
pub use mutation::{MutationConfig, MutatorType};

mod inline;
pub use inline::{InlineConfig, InlineConfigError, NatSpec};

pub mod soldeer;
use soldeer::{SoldeerConfig, SoldeerDependencyConfig};

mod vyper;
pub use vyper::VyperConfig;

mod bind_json;
use bind_json::BindJsonConfig;

mod compilation;
pub use compilation::{CompilationRestrictions, SettingsOverrides};

mod external_compiler;
pub use external_compiler::ExternalCompiler;

pub mod extend;

mod dirs;

mod load;
pub use load::{FigmentProviders, parse_with_profile};

mod project;
pub use project::{INTERNAL_CALL_OUTPUT, SolcReq};

mod rpc;

#[cfg(test)]
mod reference;
use extend::Extends;
use foundry_evm_networks::NetworkConfigs;

pub use semver;

/// Foundry configuration
///
/// # Defaults
///
/// All configuration values have a default, documented in the [fields](#fields)
/// section below. [`Config::default()`] returns the default values for
/// the default profile while [`Config::with_root()`] returns the values based on the given
/// directory. [`Config::load()`] starts with the default profile and merges various providers into
/// the config, same for [`Config::load_with_root()`], but there the default values are determined
/// by [`Config::with_root()`]
///
/// # Provider Details
///
/// `Config` is a Figment [`Provider`] with the following characteristics:
///
///   * **Profile**
///
///     The profile is set to the value of the `profile` field.
///
///   * **Metadata**
///
///     This provider is named `Foundry Config`. It does not specify a
///     [`Source`](figment::Source) and uses default interpolation.
///
///   * **Data**
///
///     The data emitted by this provider are the keys and values corresponding
///     to the fields and values of the structure. The dictionary is emitted to
///     the "default" meta-profile.
///
/// Note that these behaviors differ from those of [`Config::figment()`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Config {
    /// The selected profile. **(default: _default_ `default`)**
    ///
    /// **Note:** This field is never serialized nor deserialized. When a
    /// `Config` is merged into a `Figment` as a `Provider`, this profile is
    /// selected on the `Figment`. When a `Config` is extracted, this field is
    /// set to the extracting Figment's selected `Profile`.
    #[serde(skip)]
    pub profile: Profile,
    /// The list of all profiles defined in the config.
    ///
    /// See `profile`.
    #[serde(skip)]
    pub profiles: Vec<Profile>,

    /// The root path where the config detection started from, [`Config::with_root`].
    // We're skipping serialization here, so it won't be included in the [`Config::to_string()`]
    // representation, but will be deserialized from the `Figment` so that forge commands can
    // override it.
    #[serde(default = "root_default", skip_serializing)]
    pub root: PathBuf,

    // Never serialized: inheritance is resolved by the TOML provider (providers/ext.rs) before
    // extraction, so this value is informational only.
    /// Base config file that the active profile inherits settings from.
    ///
    /// The value is either a path or a table with a `path` and a merge `strategy`:
    ///
    /// ```toml
    /// [profile.default]
    /// extends = "../shared/base.toml"
    ///
    /// [profile.ci]
    /// extends = { path = "../shared/base.toml", strategy = "replace-arrays" }
    /// ```
    ///
    /// The path is relative to the directory of the `foundry.toml` that declares it. Only the
    /// active profile's `extends` is used: the whole base file, including standalone sections such
    /// as `[fuzz]`, is loaded first and this file is merged on top of it. A profile without its
    /// own `extends` does not inherit from the base file. Strategies:
    ///
    /// - `extend-arrays` (the default): arrays from both files are concatenated, base entries
    ///   first; other values in this file replace those in the base file.
    /// - `replace-arrays`: arrays and all other values in this file replace those in the base
    ///   file.
    /// - `no-collision`: loading fails if the active profile sets a key that the same profile in
    ///   the base file also sets.
    ///
    /// The base file cannot use `extends` in the same profile, and a file cannot extend itself.
    /// `extends` takes a file path, not a profile name: every profile already inherits from
    /// `[profile.default]`.
    #[serde(default, skip_serializing)]
    pub extends: Option<Extends>,

    /// Directory containing the project's contract sources, relative to the project root.
    ///
    /// When `src` is not set and the `src` directory does not exist but `contracts` does, Foundry
    /// uses `contracts` (the Hardhat layout). Foundry also adds a `src/=src/` style remapping for
    /// this directory, so imports such as `import "src/Counter.sol";` resolve. The `--contracts`
    /// (`-C`) flag overrides this setting, and `--hardhat` sets it to `contracts`.
    pub src: PathBuf,
    /// Directory containing the project's test contracts, relative to the project root.
    ///
    /// Test files are compiled together with the sources. When the directory exists, Foundry adds
    /// a `test/=test/` style remapping for it, so imports such as `import "test/Utils.sol";`
    /// resolve.
    pub test: PathBuf,
    /// Directory containing the project's Solidity scripts, relative to the project root.
    ///
    /// Script files are compiled together with the sources. When the directory exists, Foundry
    /// adds a `script/=script/` style remapping for it, so imports such as
    /// `import "script/Base.s.sol";` resolve.
    pub script: PathBuf,
    /// Directory where compiled contract artifacts are written, relative to the project root.
    ///
    /// Each contract gets a JSON artifact such as `out/Counter.sol/Counter.json`, and build info
    /// files go to `<out>/build-info` unless `build_info_path` is set. When `out` is not set and
    /// the `out` directory does not exist but `artifacts` does, Foundry uses `artifacts`. The
    /// `--out` (`-o`) flag overrides this setting.
    pub out: PathBuf,
    /// Directories containing dependency libraries, relative to the project root.
    ///
    /// When `auto_detect_remappings` is enabled, these directories are scanned for remappings, and
    /// solc is always allowed to read files from them. `forge install` installs into the first
    /// entry that is not `node_modules` (or `lib` when there is none). When `libs` is not set,
    /// Foundry uses `lib`, `node_modules`, or both, depending on which of them exist. The
    /// `--lib-paths` flag overrides this setting, and `--hardhat` uses `node_modules`.
    pub libs: Vec<PathBuf>,
    /// Import remappings used to resolve Solidity imports.
    ///
    /// Each entry has the form `[<context>:]<name>=<target>`. An import path that starts with
    /// `<name>` has that prefix replaced with `<target>`, a path relative to the project root. The
    /// optional `<context>` limits the remapping to imports made by source units whose paths start
    /// with it.
    ///
    /// ```toml
    /// [profile.default]
    /// remappings = [
    ///     "@openzeppelin/=lib/openzeppelin-contracts/",
    ///     "lib/dep/:forge-std/=lib/dep/lib/forge-std/src/",
    /// ]
    /// ```
    ///
    /// With the first entry, `import "@openzeppelin/contracts/utils/Context.sol";` resolves to
    /// `lib/openzeppelin-contracts/contracts/utils/Context.sol`.
    ///
    /// These entries are merged with remappings from `remappings.txt` in the project root, the
    /// `FOUNDRY_REMAPPINGS` environment variable, `--remappings` on the command line, and those
    /// detected automatically (see `auto_detect_remappings`). For the same name, command-line
    /// remappings win over the environment, the environment over `remappings.txt`,
    /// `remappings.txt` over this key, and all of them over auto-detected ones, including inside
    /// dependencies. When two dependencies declare the same alias with different targets, each
    /// declaration applies only within its own dependency; see [Dependency remapping
    /// scope](https://www.getfoundry.sh/projects/dependencies#dependency-remapping-scope). Run
    /// `forge remappings` to print the final list.
    #[serde(serialize_with = "remappings_serde::serialize")]
    pub remappings: Vec<RelativeRemapping>,
    /// Whether to detect remappings automatically by scanning the `libs` directories.
    ///
    /// When enabled, Forge looks through each library directory for dependencies (including their
    /// own `foundry.toml` and `remappings.txt` files) and generates remappings for them, including
    /// contextual remappings for nested dependencies. Remappings you configure explicitly always
    /// take precedence over detected ones. Dependency declarations that conflict with root paths
    /// or other dependency mappings are scoped to their owner, with a configuration warning.
    /// Unique aliases remain global. Dependencies with source directories outside their package
    /// retain their existing declaration scope.
    ///
    /// When disabled, only the remappings from `remappings`, `remappings.txt`, the
    /// `FOUNDRY_REMAPPINGS` environment variable and `--remappings` are used.
    pub auto_detect_remappings: bool,
    /// Addresses of already deployed Solidity libraries to link against.
    ///
    /// Each entry has the form `<file>:<library>:<address>`:
    ///
    /// ```toml
    /// [profile.default]
    /// libraries = ["src/MyLibrary.sol:MyLibrary:0xfD88CeE74f7D78697775aBDAE53f9Da1559728E4"]
    /// ```
    ///
    /// Remappings apply to `<file>`. Contracts that call external functions of a listed library
    /// are linked to the given address instead of having Forge deploy the library. These addresses
    /// are also granted cheatcode access in tests and scripts (useful on forks), even when no
    /// contract references them.
    ///
    /// The `--libraries` flag and the `FOUNDRY_LIBRARIES` environment variable (a list, or a
    /// single comma-separated string) set the same value. While `allow_linked_libraries` is
    /// `false`, these addresses are withheld from solc; see that setting.
    pub libraries: Vec<String>,
    /// Whether to cache compiler output so that unchanged sources are not recompiled.
    ///
    /// The cache is stored in `cache_path`. When disabled, every build compiles and lints all
    /// sources. The `--no-cache` flag disables the cache for one run, and `force` (or `--force`)
    /// clears it before building. The compiler cache is also bypassed while `deny` is `warnings`
    /// or `notes`, so that warnings are reported on every build.
    pub cache: bool,
    /// Directory for the compiler cache and other project caches, relative to the project root.
    ///
    /// It holds the compiler cache file (`solidity-files-cache.json`), the last lint-on-build
    /// result (`lint-cache.json`), which `forge build` replays while the lint inputs are
    /// unchanged, the `forge coverage` and external compiler caches, and the sensitive parts of
    /// `forge script` broadcast logs, such as RPC URLs, which are kept out of `broadcast`.
    /// `test_failures_file` and `mutation_dir` default to paths under `cache` but are set
    /// separately, so changing `cache_path` does not move them. The `--cache-path` flag overrides
    /// this setting.
    pub cache_path: PathBuf,
    /// Whether to compile tests and scripts with dynamic test linking.
    ///
    /// Dynamic test linking rewrites eligible `new Contract(...)` expressions in test and script
    /// sources to `vm.deployCode` and `vm.getCode` calls. Tests that deploy a contract then don't
    /// depend on its bytecode at compile time, so changing a contract doesn't recompile every test
    /// that deploys it. Sources compiled with Solidity older than 0.6.9 are not rewritten.
    ///
    /// As a result, test and script artifacts no longer contain the `linkReferences` of libraries
    /// used by the contracts they deploy. Tools that link libraries from artifacts should read
    /// `linkReferences` from the deployed contract's own artifact, or disable this setting.
    /// Disable it as well for external tools that don't support the generated cheatcode calls.
    ///
    /// If a build with rewritten sources fails with an error the rewrite can cause (such as "stack
    /// too deep"), Forge warns and compiles again without it. `--no-dynamic-test-linking` disables
    /// it for one invocation; it cannot be combined with `--no-cache`. Mutation testing always
    /// enables it. It does not create Solidity library link references, so it works with
    /// `allow_linked_libraries = false`.
    pub dynamic_test_linking: bool,
    /// Whether compiled contracts may depend on externally linked Solidity libraries.
    ///
    /// Library functions declared `public` or `external` are called on a separately deployed
    /// library, while `internal` ones are compiled into their callers. When set to `false`,
    /// `forge build`, `forge test`, `forge script`, `forge create` and `forge coverage` fail if
    /// the creation or runtime bytecode of any compiled contract requires an external library. The
    /// check covers cached artifacts and the compilation used by mutation testing, and lists each
    /// contract with the library it links. To fix a violation, make the called library functions
    /// `internal`.
    ///
    /// Internal libraries, unused public library functions and dynamic test linking remain
    /// available. While disallowed, addresses configured in `libraries` are withheld from solc so
    /// that actual dependencies stay visible in its link references; an unused address alone does
    /// not fail the build.
    ///
    /// The policy applies only to the artifacts selected for compilation, not to arbitrary
    /// existing artifacts or code loaded at runtime through cheatcodes.
    /// `--disallow-linked-libraries` enforces it for one invocation and overrides both the profile
    /// and `FOUNDRY_ALLOW_LINKED_LIBRARIES`.
    pub allow_linked_libraries: bool,
    /// Directory where gas snapshots recorded by the snapshot cheatcodes are stored.
    ///
    /// `forge test` writes one `<group>.json` file per group recorded with cheatcodes such as
    /// `vm.startSnapshotGas`, `vm.snapshotGasLastFrame` and `vm.snapshotValue`; see
    /// `gas_snapshot_check` and `gas_snapshot_emit`. The path is relative to the project root.
    /// This is separate from the `.gas-snapshot` file written by `forge snapshot`.
    pub snapshots: PathBuf,
    /// Whether `forge test` fails when recorded gas snapshots differ from those stored in
    /// `snapshots`.
    ///
    /// After the tests run, each snapshot group is compared with its stored file; groups without a
    /// file are skipped. Changed values are printed and the command fails without writing new
    /// snapshots. The `--gas-snapshot-check` flag or the `FORGE_SNAPSHOT_CHECK` environment
    /// variable overrides this setting, so `--gas-snapshot-check=false` disables a check enabled
    /// here.
    pub gas_snapshot_check: bool,
    /// Whether `forge test` writes the gas snapshots recorded by cheatcodes to `snapshots`.
    ///
    /// Each group is written to `<snapshots>/<group>.json`, replacing its previous values. Nothing
    /// is written when `gas_snapshot_check` finds differences. The `--gas-snapshot-emit` flag or
    /// the `FORGE_SNAPSHOT_EMIT` environment variable overrides this setting.
    pub gas_snapshot_emit: bool,
    /// Directory where `forge script` writes broadcast transaction logs, relative to the project
    /// root.
    ///
    /// Each run is written to `<broadcast>/<script file>/<chain id>/<function>-latest.json`, with
    /// a timestamped `run-<timestamp>.json` copy, under an extra `dry-run` directory when the
    /// script is only simulated. Sensitive values such as RPC URLs are written to the same
    /// relative path under `cache_path` instead. Cheatcodes such as `vm.getBroadcast` and
    /// `vm.getDeployment` read the logs from this directory.
    pub broadcast: PathBuf,
    /// Additional directories that solc may read sources from, passed to `solc --allow-paths`.
    ///
    /// Paths are relative to the project root. The project root and `libs` are always allowed, so
    /// this is only needed for imports from outside the project, for example in workspaces managed
    /// by pnpm or similar tools. See
    /// <https://docs.soliditylang.org/en/latest/path-resolution.html#allowed-paths>.
    pub allow_paths: Vec<PathBuf>,
    /// Additional source directories for import resolution, passed to `solc --include-path`.
    ///
    /// Solc resolves imports against these directories in addition to its base path, which Foundry
    /// sets to the project root. Use them to import contracts whose location is not fixed relative
    /// to the project, such as packages installed by a package manager. Paths are relative to the
    /// project root. See [solc path
    /// resolution](https://docs.soliditylang.org/en/latest/path-resolution.html).
    pub include_paths: Vec<PathBuf>,
    /// Glob patterns of source files to leave out of the build.
    ///
    /// Each pattern is matched against the file's absolute path and its path relative to the
    /// project root, and also matches any file whose name contains the pattern, so `.t.sol` skips
    /// all tests. Skipped files produce no artifacts, though solc still compiles them when a built
    /// file imports them. `forge lint` ignores them too. The `--skip` flag of build commands adds
    /// patterns, with `test` and `script` as shortcuts for `.t.sol` and `.s.sol`.
    ///
    /// ```toml
    /// [profile.default]
    /// skip = ["test/invariant/**/*", "script/**/*"]
    /// ```
    pub skip: Vec<GlobMatcher>,
    /// Whether to delete all build artifacts and caches before compiling.
    ///
    /// This has the same effect as passing `--force` to every command. Before building, Forge
    /// removes the artifacts in `out`, the compiler cache, the coverage and external compiler
    /// caches, `test_failures_file`, `mutation_dir`, and the fuzz and invariant failure and corpus
    /// directories, then compiles everything from scratch.
    ///
    /// **Warning:** this also discards persisted fuzz failures and corpora on every run.
    pub force: bool,
    /// The EVM version to compile contracts for and, unless `hardfork` is set, to execute them
    /// with.
    ///
    /// The value is an Ethereum hardfork name: `homestead`, `tangerineWhistle`, `spuriousDragon`,
    /// `byzantium`, `constantinople`, `petersburg`, `istanbul`, `berlin`, `london`, `paris`,
    /// `shanghai`, `cancun`, `prague`, `osaka` or `amsterdam` (case-insensitive). It is passed to
    /// the compiler and, when `hardfork` is unset and a fork doesn't determine the hardfork,
    /// selects the EVM rules used by `forge test` and `forge script`.
    ///
    /// If the selected compiler version doesn't support the configured EVM version, the newest one
    /// it supports is used for compilation. Solc 0.9 and later reject EVM versions before
    /// `constantinople`, so those fail to compile. Pin the version if you rely on it for
    /// compatibility, since the default follows new hardforks:
    ///
    /// ```toml
    /// [profile.default]
    /// evm_version = "paris"
    /// ```
    ///
    /// `--evm-version` overrides it for one invocation.
    #[serde(with = "from_str_lowercase")]
    pub evm_version: EvmVersion,
    /// The EVM hardfork used to execute tests, scripts and other local EVM runs.
    ///
    /// Accepts a plain Ethereum hardfork name, such as `osaka` or `cancun`, or a hardfork
    /// namespaced by network, such as `optimism:holocene`, `base:Beryl` or `tempo:T6`. The
    /// namespaces are `ethereum` (`eth`), `optimism` (`op`), `base`, `tempo` (`t`), `monad` (`m`)
    /// and `arc`; the non-Ethereum namespaces other than `tempo` are only available in builds
    /// compiled with the matching network feature.
    ///
    /// A namespaced hardfork also selects the matching network. A hardfork that conflicts with an
    /// explicitly configured network, such as `hardfork = "shanghai"` with `network = "tempo"`, is
    /// rejected.
    ///
    /// When unset, execution follows `evm_version`, or the forked endpoint's own hardfork when
    /// forking. This setting only changes execution: contracts are still compiled for
    /// `evm_version`. The `--hardfork` flag overrides it.
    ///
    /// ```toml
    /// [profile.default]
    /// hardfork = "tempo:T6"
    /// ```
    ///
    /// For Tempo projects, prefer `network = "tempo"` or a live Tempo fork for current behavior,
    /// and pin a Tempo hardfork only when you need deterministic behavior at a specific activation
    /// point.
    pub hardfork: Option<FoundryHardfork>,
    /// The contracts to include in gas reports generated by `forge test --gas-report`.
    ///
    /// Entries are exact contract names, without the source path. `"*"`, or an empty list, reports
    /// every contract. A contract listed here is reported even if it also appears in
    /// `gas_reports_ignore`, and Forge prints a warning about the double listing.
    ///
    /// ```toml
    /// [profile.default]
    /// gas_reports = ["Counter", "Token"]
    /// ```
    pub gas_reports: Vec<String>,
    /// The contracts to leave out of gas reports.
    ///
    /// Entries are exact contract names, without the source path; patterns are not supported. A
    /// contract that is also listed in `gas_reports` is still reported, with a warning.
    ///
    /// ```toml
    /// [profile.default]
    /// gas_reports_ignore = ["CounterTest", "Deploy"]
    /// ```
    pub gas_reports_ignore: Vec<String>,
    /// Whether gas reports include calls to test functions, such as `setUp` and `test*`.
    ///
    /// By default, gas reports skip calls to functions Forge recognizes as test functions
    /// (`setUp`, `test*`, `invariant*`, `afterInvariant`, fixtures and similar), so they only show
    /// the functions under test. Enable this to report those calls too. Contracts are still
    /// selected by `gas_reports` and `gas_reports_ignore`.
    pub gas_reports_include_tests: bool,
    // For backwards compatibility this also accepts `solc_version` from the toml file, see
    // `BackwardsCompatTomlProvider`.
    // Avoid using this field directly; call the related `solc` methods instead.
    /// The Solidity compiler to use for the whole project, instead of detecting versions per file.
    ///
    /// The value can be:
    ///
    /// - an exact version, such as `"0.8.28"`, which is installed if it's missing (unless
    ///   `offline` is set, in which case the build fails);
    /// - `"solar:<version>"`, which pins an exact [Solar](https://github.com/paradigmxyz/solar)
    ///   release, 0.2.0 or later without pre-release or build metadata;
    /// - a path to a local compiler binary, or the name of an executable on `PATH`.
    ///
    /// ```toml
    /// [profile.default]
    /// solc = "0.8.28"
    /// # solc = "solar:0.3.0"
    /// # solc = "custom-solc"
    /// ```
    ///
    /// Version requirements such as `"^0.8.0"` are not supported. When set, version auto-detection
    /// is off and `auto_detect_solc` is ignored.
    ///
    /// A Solar release is used from `~/.foundry/solar/<version>`. If it's missing, Forge downloads
    /// it from the Solar GitHub release, checks it against the release's SHA-256 checksum file and
    /// the version it reports, and installs it there. Releases are published for macOS, x86_64
    /// Linux, aarch64 Linux with glibc, and x86_64 Windows; on other platforms, set `solc` to the
    /// path of a `solar` binary instead.
    ///
    /// The legacy key `solc_version` is still accepted and is used only when `solc` is not set.
    /// For profiles that `foundry.toml` defines, the `FOUNDRY_SOLC_VERSION` (or
    /// `DAPP_SOLC_VERSION`) environment variable overrides both. `--use` overrides it for one
    /// invocation (accepting the same values, plus a `solc:` prefix).
    #[doc(hidden)]
    pub solc: Option<SolcReq>,
    // Only `Config::is_auto_detect` reads this; `Config::solc_compiler` auto-detects whenever
    // `solc` is unset, regardless of this value.
    /// Whether to detect the Solidity compiler versions to use from each file's `pragma solidity`.
    ///
    /// With detection, Forge picks a compatible compiler version for each set of sources,
    /// installing it if needed (unless `offline` is set). Setting `solc` turns detection off and
    /// this key is then ignored.
    ///
    /// `--no-auto-detect` sets this key to `false` for one invocation. Setting it to `false`
    /// doesn't pin a compiler by itself: compilation still auto-detects when `solc` is unset, so
    /// set `solc` to use a single version.
    pub auto_detect_solc: bool,
    /// Whether to disallow network access for downloads and external lookups.
    ///
    /// When enabled:
    ///
    /// - missing solc versions and Solar releases are not installed; a build that needs one fails;
    /// - traces don't look up contract names on Etherscan or function signatures in online
    ///   signature databases;
    /// - `forge script` skips verifying external contracts, and `--verify-external` fails.
    ///
    /// With `auto_detect_solc` enabled, the required compiler versions are still detected, but
    /// only installed ones are used. `--offline` enables it for one invocation.
    pub offline: bool,
    /// Whether to enable the Solidity optimizer.
    ///
    /// When unset, the optimizer is enabled if `optimizer_runs` is set to a value greater than 0,
    /// and disabled otherwise. Setting it explicitly always wins over that inference.
    /// `optimizer_details` can switch individual optimizer components on or off independently of
    /// this setting.
    ///
    /// `--optimize` (or `--optimize=false`) overrides it for one invocation. `forge coverage`
    /// disables the optimizer unless `--ir-minimum` is used.
    pub optimizer: Option<bool>,
    /// How many times each opcode of the deployed code is expected to run over the contract's
    /// lifetime.
    ///
    /// This is a trade-off between code size (deployment cost) and execution cost after
    /// deployment. A value of `1` produces short but expensive code; larger values produce longer
    /// but more gas-efficient code. The maximum is `2**32-1`; larger values are rejected.
    ///
    /// It does not set how many times the optimizer runs: the optimizer always runs as many times
    /// as it can still improve the code.
    ///
    /// If `optimizer` is not set explicitly, a value greater than 0 enables the optimizer. When
    /// neither is set, 200 is used. `--optimizer-runs` overrides it for one invocation.
    pub optimizer_runs: Option<usize>,
    /// Switches individual Solidity optimizer components on or off.
    ///
    /// The table is passed to solc as `settings.optimizer.details` and uses solc's camelCase key
    /// names. Each key is a boolean; omitted keys keep solc's default:
    ///
    /// - `peephole`: the peephole optimizer.
    /// - `inliner`: the inliner (solc 0.8.5 or later).
    /// - `jumpdestRemover`: removes unused jump destinations.
    /// - `orderLiterals`: sometimes reorders literals in commutative operations.
    /// - `deduplicate`: removes duplicate code blocks.
    /// - `cse`: common subexpression elimination.
    /// - `constantOptimizer`: optimizes the representation of literal numbers and strings.
    /// - `yul`: the Yul optimizer, which mostly operates on ABI coder v2 code and inline assembly.
    /// - `simpleCounterForLoopUncheckedIncrement`: unchecked increments of simple loop counters.
    ///
    /// The `yulDetails` subtable tunes the Yul optimizer:
    ///
    /// - `stackAllocation`: improves the allocation of stack slots by freeing them up earlier.
    /// - `optimizerSteps`: the sequence of optimizer steps to apply.
    ///
    /// ```toml
    /// [profile.default.optimizer_details]
    /// constantOptimizer = true
    /// yul = true
    ///
    /// [profile.default.optimizer_details.yulDetails]
    /// stackAllocation = true
    /// optimizerSteps = "dhfoDgvulfnTUtnIf"
    /// ```
    ///
    /// The details apply even when `optimizer` is unset. If compiling with `via_ir` fails, try
    /// enabling `optimizer` and setting `optimizerSteps` to an empty string. See
    /// <https://docs.soliditylang.org/en/latest/using-the-compiler.html#input-description> for the
    /// defaults.
    pub optimizer_details: Option<OptimizerDetails>,
    /// Settings for the Solidity SMTChecker, a formal verification module built into solc.
    ///
    /// When set, the model checker runs during `forge build` and its findings are reported as
    /// compiler warnings. It is available in solc 0.8.7 or later on macOS and Linux, and needs the
    /// SMT solvers it uses (such as z3) to be installed.
    ///
    /// The table uses solc's keys:
    ///
    /// - `contracts`: the contracts to check, as a table from source path to contract names.
    ///   Without it every contract is checked, which can take a long time.
    /// - `engine`: `chc` (constrained Horn clauses, recommended), `bmc` (bounded model checker,
    ///   removed in solc 0.9), `all` (every available engine) or `none`. solc runs no engine
    ///   unless one is set.
    /// - `timeout`: the solver timeout per query, in milliseconds.
    /// - `targets`: what to check: `assert`, `underflow`, `overflow`, `divByZero`,
    ///   `constantCondition`, `popEmptyArray`, `outOfBounds` and `balance`. When omitted, Forge
    ///   checks only `assert`, unlike solc, which checks all targets. Forge drops
    ///   `constantCondition` for solc 0.9 and later, which removed it, and checks `assert` if no
    ///   other target is left.
    /// - `invariants`: invariants to report: `contract` and `reentrancy` (solc 0.8.10 or later).
    /// - `solvers`: `cvc4` (solc 0.8.26 or earlier), `eld` (solc 0.8.18 or later), `smtlib2` and
    ///   `z3`. Forge drops `cvc4` for solc 0.8.27 and later, which renamed it to `cvc5`.
    /// - `showUnproved`, `showUnsupported` and `showProvedSafe`: whether to report unproved
    ///   targets, unsupported language features and targets proved safe (the last two need solc
    ///   0.8.20).
    /// - `divModWithSlacks`: whether to encode division and modulo with slack variables.
    ///
    /// The `show*` and `divModWithSlacks` keys also accept snake_case names.
    ///
    /// ```toml
    /// [profile.default.model_checker]
    /// contracts = { "src/Contract.sol" = ["Contract"] }
    /// engine = "chc"
    /// timeout = 10000
    /// targets = ["assert"]
    /// ```
    ///
    /// See the [SMTChecker documentation](https://docs.soliditylang.org/en/latest/smtchecker.html).
    pub model_checker: Option<ModelCheckerSettings>,
    /// Default verbosity for test and script output, as if passed with `-v` flags.
    ///
    /// - `2` (`-vv`): logs emitted during tests are displayed.
    /// - `3` (`-vvv`): execution traces of failing tests are displayed.
    /// - `4` (`-vvvv`): execution traces of all tests, and setup traces of failing tests, are
    ///   displayed.
    /// - `5` (`-vvvvv`): execution and setup traces are always displayed, including storage
    ///   changes and backtraces with line numbers.
    ///
    /// `-v` flags on the command line replace this value. Trace rendering uses the higher of this
    /// value and `verbosity` in the `tracing` section.
    pub verbosity: u8,
    /// URL or alias of the RPC endpoint used for RPC calls and for the main fork in tests and
    /// scripts.
    ///
    /// Accepts an HTTP(S) or WebSocket URL, an IPC socket path, or an alias. An alias is resolved
    /// in this order: a key of `rpc_endpoints`, an endpoint known to MESC (queried under the
    /// `foundry` profile), then the built-in `tempo` and `moderato` aliases. Any other value is
    /// used as-is. `${VAR}` placeholders are only expanded through an `rpc_endpoints` alias, not
    /// in a URL written here directly.
    ///
    /// When set, `forge test` and `forge script` run against a fork of this endpoint, pinned to
    /// `fork_block_number` or to the latest block. Commands such as `cast` that need an endpoint
    /// fall back to `http://localhost:8545` when it is unset. The value also selects the
    /// `etherscan` entry of the same name when `etherscan_api_key` names none.
    ///
    /// The `--rpc-url` (`--fork-url`) flag overrides it. `cast` also reads the `ETH_RPC_URL`
    /// environment variable; `forge` does not, so exporting it does not fork every test run.
    ///
    /// ```toml
    /// [profile.default]
    /// eth_rpc_url = "mainnet"
    ///
    /// [rpc_endpoints]
    /// mainnet = "https://eth-mainnet.g.alchemy.com/v2/${ALCHEMY_KEY}"
    /// ```
    pub eth_rpc_url: Option<String>,
    /// Whether to accept invalid TLS certificates from the RPC endpoint.
    ///
    /// Applies to HTTP(S) transports, including fork providers. Enabling it disables certificate
    /// validation, so only use it for endpoints you trust, such as a local node with a self-signed
    /// certificate. The `-k`/`--insecure` flag enables it for a single run.
    pub eth_rpc_accept_invalid_certs: bool,
    /// Whether to disable automatic proxy detection for the RPC endpoint.
    ///
    /// When enabled, the `HTTP_PROXY`/`HTTPS_PROXY` environment variables and system proxy
    /// settings are ignored. This helps in sandboxed environments (such as the Cursor IDE sandbox
    /// or the macOS App Sandbox) where system proxy detection through SCDynamicStore crashes. The
    /// `--no-proxy` flag enables it for a single run.
    pub eth_rpc_no_proxy: bool,
    /// Hex-encoded JWT secret used to authenticate RPC calls.
    ///
    /// For each connection Foundry signs a fresh token with this secret (with an `iat` claim set
    /// to the current time) and sends it as an `Authorization: Bearer` header, as the Engine API
    /// of execution clients expects. An invalid hex secret makes the connection fail. It also
    /// applies to fork providers. The `cast` flag `--jwt-secret` (or the `ETH_RPC_JWT_SECRET`
    /// environment variable) overrides it.
    ///
    /// Avoid committing the secret; prefer setting it from the environment.
    pub eth_rpc_jwt: Option<String>,
    /// Timeout in seconds for each RPC request.
    ///
    /// The timeout runs from when a request starts connecting until its response body has been
    /// read. When unset, requests time out after 45 seconds. It also applies to fork providers.
    /// The `--rpc-timeout` flag or the `ETH_RPC_TIMEOUT` environment variable overrides it.
    pub eth_rpc_timeout: Option<u64>,
    /// Extra HTTP headers sent with every RPC request, each written as `name:value`.
    ///
    /// Each entry is split at its first `:`, and the name and value are trimmed; an entry without
    /// a `:` or with an invalid header name is an error. The headers also apply to forks, except a
    /// cheatcode fork whose `rpc_endpoints` entry sets `auth`, which sends only its
    /// `Authorization` header. The `cast` flag `--rpc-headers` (or the `ETH_RPC_HEADERS`
    /// environment variable, with comma-separated entries) overrides it.
    ///
    /// ```toml
    /// [profile.default]
    /// eth_rpc_headers = ["x-custom-header:value", "x-another-header:another-value"]
    /// ```
    pub eth_rpc_headers: Option<Vec<String>>,
    /// Whether to print the equivalent `curl` command for each RPC request instead of sending it.
    ///
    /// No request reaches the endpoint: Foundry prints the command, including headers and any JWT,
    /// and continues with a placeholder response, so output that depends on the response is not
    /// meaningful. It is not supported with multiple fork URLs. The `cast` flag `--curl` enables
    /// it for a single run.
    pub eth_rpc_curl: bool,
    /// Etherscan API key, or the name of an entry in the `etherscan` table.
    ///
    /// If the value names an `etherscan` entry, that entry is used. Otherwise Foundry uses the
    /// first `etherscan` entry whose chain matches the current chain, with this value replacing
    /// the entry's key, and with no matching entry it builds a config for the current chain from
    /// this key and the chain's known explorer URL. With Etherscan API V2, one Etherscan key works
    /// for every chain that Etherscan serves (such as BscScan, BaseScan or Polygonscan).
    ///
    /// The key is used for contract verification, fetching verified sources and identifying
    /// contracts in traces. The `--etherscan-api-key` flag and the `ETHERSCAN_API_KEY` environment
    /// variable (ignored when empty) override it. Avoid committing the key; prefer the environment
    /// or an `etherscan` entry with a `${VAR}` placeholder.
    pub etherscan_api_key: Option<String>,
    /// Named Etherscan (or compatible block explorer) configurations.
    ///
    /// Each key is an alias and each value is a table with:
    ///
    /// - `key` (required): the API key. May contain `${VAR}` placeholders, resolved from the
    ///   environment when the entry is used.
    /// - `chain`: the chain name or EIP-155 chain ID. When omitted, the alias itself is parsed as
    ///   a chain name, so `mainnet` or `optimism` need no `chain`.
    /// - `url`: the explorer API URL. May contain `${VAR}` placeholders. When omitted, the chain's
    ///   known Etherscan URL is used.
    ///
    /// Every entry needs a `url` or a chain (explicit or derived from the alias). Foundry picks
    /// the entry named by `etherscan_api_key` or by an `eth_rpc_url` alias, otherwise the first
    /// entry whose chain matches the current chain. An entry that cannot be resolved, such as one
    /// with an unset variable or an unknown chain, can make chain lookups fail, so keep every
    /// entry valid.
    ///
    /// The table can be written at the top level as `[etherscan]` or inside a profile.
    ///
    /// ```toml
    /// [etherscan]
    /// mainnet = { key = "${ETHERSCAN_API_KEY}" }
    /// mainnet2 = { key = "ABCDEFG", chain = "mainnet" }
    /// optimism = { key = "1234567" }
    /// unknown_chain = { key = "ABCDEFG", url = "https://api.example.com/api" }
    /// ```
    #[serde(default, skip_serializing_if = "EtherscanConfigs::is_empty")]
    pub etherscan: EtherscanConfigs,
    /// Solidity compiler warning codes to silence.
    ///
    /// Each entry is a numeric code or one of these names:
    ///
    /// - `license` (1878), `code-size` (5574), `init-code-size` (3860)
    /// - `func-mutability` (2018), `unused-var` (2072), `unused-param` (5667), `unused-return`
    ///   (9302)
    /// - `virtual-interfaces` (5815), `missing-receive-ether` (3628), `shadowing` (2519)
    /// - `same-varname` (8760), `unnamed-return` (6321), `unreachable` (5740)
    /// - `pragma-solidity` (3420), `constructor-visibility` (2462), `transient-storage` (2394)
    /// - `too-many-warnings` (4591), `transfer-deprecated` (9207)
    /// - `natspec-memory-safe-assembly-deprecated` (2424), `code-size-amsterdam` (5776)
    /// - `init-code-size-amsterdam` (7868)
    ///
    /// ```toml
    /// [profile.default]
    /// ignored_error_codes = ["license", "code-size", 2394]
    /// ```
    ///
    /// Only warnings are silenced; errors are always reported. Silenced warnings don't fail the
    /// build when `deny` is set. Setting this key replaces the default list. The SPDX license
    /// (1878) and contract size (5574) warnings are always silenced in test files.
    /// `--ignored-error-codes` replaces the list for one invocation. To silence codes only for
    /// some paths, use `ignored_error_codes_from`.
    pub ignored_error_codes: Vec<SolidityErrorCode>,
    /// Solidity compiler warning codes to silence only in files under given paths.
    ///
    /// Each entry is a pair of a path prefix, relative to the project root, and a list of codes
    /// (numbers or the names accepted by `ignored_error_codes`):
    ///
    /// ```toml
    /// [profile.default]
    /// ignored_error_codes_from = [
    ///     ["src/generated", [1878, 5574]],
    ///     ["test/legacy", ["unused-var"]],
    /// ]
    /// ```
    ///
    /// A warning is silenced when the file it points to starts with the prefix and its code is
    /// listed. Only warnings are silenced, and silenced warnings don't fail the build when `deny`
    /// is set.
    pub ignored_error_codes_from: Vec<(PathBuf, Vec<SolidityErrorCode>)>,
    /// Paths whose compiler warnings are silenced.
    ///
    /// Each entry is a file or directory path relative to the project root; a warning is silenced
    /// when the file it points to starts with one of them. This hides known warnings from vendored
    /// or generated code without affecting others:
    ///
    /// ```toml
    /// [profile.default]
    /// ignored_warnings_from = ["lib/legacy", "src/Generated.sol"]
    /// ```
    ///
    /// Only warnings are silenced; errors are always reported. Silenced warnings don't fail the
    /// build when `deny` is set. To silence only some codes, use `ignored_error_codes_from`.
    #[serde(rename = "ignored_warnings_from")]
    pub ignored_file_paths: Vec<PathBuf>,
    /// The lowest diagnostic level that makes a command fail.
    ///
    /// Valid values:
    ///
    /// - `never`: only errors fail; warnings and notes are reported.
    /// - `warnings`: warnings also fail.
    /// - `notes`: warnings and notes both fail.
    ///
    /// This applies to compiler warnings (except those silenced by `ignored_error_codes`,
    /// `ignored_error_codes_from` and `ignored_warnings_from`), and to lint warnings and notes in
    /// `forge lint` and the lint pass of `forge build`. Compiler notes never fail a build. While
    /// warnings are denied, a failing build writes no artifacts, and the compilation cache is not
    /// used, so warnings are reported on every build.
    ///
    /// Values are case-insensitive. For compatibility, `true` means `warnings` and `false` means
    /// `never`. `--deny` (`-D`) overrides it for one invocation.
    pub deny: DenyLevel,
    // Not serialized; `BackwardsCompatTomlProvider` moves it to `deny` when that key is unset.
    /// Whether to fail on warnings.
    ///
    /// `deny_warnings = true` is read as `deny = "warnings"` and `false` as `deny = "never"`,
    /// unless `deny` is also set in the same profile, in which case `deny` wins. The
    /// `--deny-warnings` flag is deprecated in the same way in favor of `--deny warnings`. In the
    /// environment, use `FOUNDRY_DENY=warnings`.
    #[serde(default, skip_serializing)]
    pub deny_warnings: bool,
    /// Only run test functions whose signature matches this regular expression.
    ///
    /// The pattern is searched for anywhere in the full function signature, such as
    /// `test_transfer(uint256)`; anchor it with `^` and `$` to match exactly. It applies to
    /// `forge test` and to the commands built on it, such as `forge coverage` and
    /// `forge snapshot`. The `--match-test` (`--mt`) flag replaces this value.
    ///
    /// ```toml
    /// [profile.default]
    /// match_test = "^test_transfer"
    /// ```
    #[serde(rename = "match_test")]
    pub test_pattern: Option<RegexWrapper>,
    /// Skip test functions whose signature matches this regular expression.
    ///
    /// The pattern is searched for anywhere in the full function signature, such as
    /// `test_transfer(uint256)`. It applies to `forge test` and to the commands built on it, such
    /// as `forge coverage` and `forge snapshot`. The `--no-match-test` (`--nmt`) flag replaces
    /// this value.
    #[serde(rename = "no_match_test")]
    pub test_pattern_inverse: Option<RegexWrapper>,
    /// Only run tests in contracts whose name matches this regular expression.
    ///
    /// The pattern is searched for anywhere in the contract name; anchor it with `^` and `$` to
    /// match exactly. It applies to `forge test` and to the commands built on it, such as
    /// `forge coverage` and `forge snapshot`. The `--match-contract` (`--mc`) flag replaces this
    /// value.
    #[serde(rename = "match_contract")]
    pub contract_pattern: Option<RegexWrapper>,
    /// Skip tests in contracts whose name matches this regular expression.
    ///
    /// The pattern is searched for anywhere in the contract name. It applies to `forge test` and
    /// to the commands built on it, such as `forge coverage` and `forge snapshot`. The
    /// `--no-match-contract` (`--nmc`) flag replaces this value.
    #[serde(rename = "no_match_contract")]
    pub contract_pattern_inverse: Option<RegexWrapper>,
    /// Only run tests in source files whose path matches this glob pattern.
    ///
    /// Paths are matched relative to the project root, such as `test/unit/Counter.t.sol`. A file
    /// also matches when its file name contains the pattern text. It applies to `forge test` and
    /// to the commands built on it, such as `forge coverage` and `forge snapshot`. The
    /// `--match-path` (`--mp`) flag replaces this value.
    ///
    /// ```toml
    /// [profile.default]
    /// match_path = "test/unit/*"
    /// ```
    #[serde(rename = "match_path", with = "from_opt_glob")]
    pub path_pattern: Option<globset::Glob>,
    /// Skip tests in source files whose path matches this glob pattern.
    ///
    /// Paths are matched relative to the project root, such as `test/fork/Counter.t.sol`. A file
    /// also matches when its file name contains the pattern text. It applies to `forge test` and
    /// to the commands built on it, such as `forge coverage` and `forge snapshot`. The
    /// `--no-match-path` (`--nmp`) flag replaces this value.
    #[serde(rename = "no_match_path", with = "from_opt_glob")]
    pub path_pattern_inverse: Option<globset::Glob>,
    /// Leave source files whose path matches this regular expression out of `forge coverage`
    /// reports.
    ///
    /// Paths are relative to the project root, and the pattern is searched for anywhere in the
    /// path. It only filters the report; it does not change which tests run. The
    /// `--no-match-coverage` (`--nmco`) flag replaces this value.
    ///
    /// ```toml
    /// [profile.default]
    /// no_match_coverage = "^(test|script)/"
    /// ```
    #[serde(rename = "no_match_coverage")]
    pub coverage_pattern_inverse: Option<RegexWrapper>,
    /// File where `forge test` records the tests that failed in the last run.
    ///
    /// `forge test --rerun` reads it to run only those tests again. It is rewritten after each run
    /// and removed when every test passes, by `forge clean`, and by `force`. The path is relative
    /// to the project root and does not follow `cache_path`.
    pub test_failures_file: PathBuf,
    // Not rebased by `canonic_at`; joined with `root` where it is used.
    /// Directory where mutation testing caches mutants and results, so interrupted runs can
    /// resume.
    ///
    /// `forge test --mutate` stores generated mutants and their results here, keyed by build and
    /// mutation settings. The path is relative to the project root and does not follow
    /// `cache_path`. `forge clean` and `force` delete it.
    pub mutation_dir: PathBuf,
    // Not read anywhere: the thread pool is sized from `GlobalArgs::threads` (`--threads`/`-j`).
    /// Number of threads for parallel work such as running tests; `0` uses all logical cores.
    ///
    /// **Note:** Forge currently sizes its thread pool only from the global `--threads` (`-j`,
    /// `--jobs`) flag, so this setting has no effect.
    pub threads: Option<usize>,
    /// Whether `forge test` shows live progress for the run and each test suite while tests
    /// execute.
    ///
    /// The `--show-progress` flag enables it for one run.
    pub show_progress: bool,
    /// Settings for fuzz tests, which run test functions that take parameters with generated
    /// inputs.
    ///
    /// Declare them in a `[profile.<name>.fuzz]` table, or in a standalone `[fuzz]` table that
    /// applies to every profile; a profile's own table takes precedence. Individual tests can
    /// override them with inline `forge-config` comments. Keys in the standalone `[fuzz]` table
    /// also apply to `[invariant]` unless the standalone `[invariant]` table sets them.
    pub fuzz: FuzzConfig,
    /// Settings for invariant tests, which check `invariant_*` functions after random call
    /// sequences.
    ///
    /// Declare them in a `[profile.<name>.invariant]` table, or in a standalone `[invariant]`
    /// table that applies to every profile; a profile's own table takes precedence. Individual
    /// tests can override them with inline `forge-config` comments.
    ///
    /// Any key set in the standalone `[fuzz]` table that the standalone `[invariant]` table
    /// doesn't set also applies to invariant tests, such as `runs`, `dictionary_weight`, the
    /// `include_*` keys and the `corpus_*` keys. Invariant tests have no seed of their own:
    /// they use `fuzz.seed`.
    pub invariant: InvariantConfig,
    /// Settings for symbolic testing, which explores test inputs with an SMT solver.
    ///
    /// Declare them in a `[profile.<name>.symbolic]` table, or in a standalone `[symbolic]` table
    /// that applies to every profile; a profile's own table takes precedence.
    pub symbolic: SymbolicConfig,
    /// Settings for `forge coverage`.
    ///
    /// Declare them in a `[profile.<name>.coverage]` table, or in a standalone `[coverage]` table
    /// that applies to every profile; a profile's own table takes precedence. Command-line flags
    /// take precedence over these values.
    pub coverage: CoverageConfig,
    /// Settings for mutation testing with `forge test --mutate`.
    ///
    /// Declare them in a `[profile.<name>.mutation]` table, or in a standalone `[mutation]` table
    /// that applies to every profile; a profile's own table takes precedence. Mutation results are
    /// cached in `mutation_dir`.
    pub mutation: MutationConfig,
    /// Settings for decoding and rendering execution traces in Forge and Cast.
    ///
    /// Declare them in a `[profile.<name>.tracing]` table, or in a standalone `[tracing]` table
    /// that applies to every profile; a profile's own table takes precedence. Command-line trace
    /// options override or extend them for one command.
    pub tracing: TracingConfig,
    /// Whether to allow the `vm.ffi` and `vm.tryFfi` cheatcodes to run external commands.
    ///
    /// **Warning:** enabling this lets tests and scripts run arbitrary programs on your machine
    /// with your user's permissions. Only enable it for code you trust, including its
    /// dependencies.
    ///
    /// Commands run from the project root, and `vm.ffi` returns their standard output, hex-decoded
    /// when it is valid hex. Enable it here, with inline config, or for one run with `--ffi`; the
    /// `FOUNDRY_FFI` and `DAPP_FFI` environment variables are ignored. Mutation testing refuses to
    /// run while it is enabled.
    pub ffi: bool,
    /// Whether to print `console.log` output while tests and scripts run instead of after they
    /// finish.
    ///
    /// Ignored when `--json`, or `--junit` for `forge test`, writes a report to stdout; logs are
    /// then captured into the report. Otherwise logs print live instead of being captured, so
    /// `forge test --json-file` does not include them. The `--live-logs` flag enables it for one
    /// run.
    pub live_logs: bool,
    /// Whether `vm.expectRevert` can be satisfied by a revert at the cheatcode's own call depth,
    /// such as one from an internal function.
    ///
    /// By default, `expectRevert` applies to the next external call, and expecting a revert from
    /// an internal function fails with
    /// `call didn't revert at a lower depth than cheatcode call depth`. Enabling this lets a
    /// revert at the same depth satisfy the expectation. It is often enabled for a single test
    /// with inline config: `/// forge-config: default.allow_internal_expect_revert = true`.
    pub allow_internal_expect_revert: bool,
    /// Whether to route salted `CREATE2` deployments through the CREATE2 deployer in tests and
    /// non-broadcasting scripts too.
    ///
    /// By default, Forge routes `new C{salt: s}()` through the `create2_deployer` contract only
    /// while a script broadcasts. With this enabled, the same routing applies in tests and
    /// simulations, so addresses match the ones a broadcast produces. Only deployments made
    /// directly by the test or script contract, or at the depth of an active prank or broadcast,
    /// are routed. The `--always-use-create-2-factory` flag enables it for one run.
    pub always_use_create_2_factory: bool,
    /// How to estimate EIP-1559 fees for the transactions Foundry sends.
    ///
    /// Used when `forge script` broadcasts and when `forge create`, `cast send` and `cast mktx`
    /// fill in fees. The preset picks the `eth_feeHistory` reward percentile for the priority fee
    /// and the base-fee multiplier for `maxFeePerGas`:
    ///
    /// - `low`: 10th-percentile priority fee and `base_fee * 1.5`. This lowers only the tip and
    ///   the fee cap, not the base fee actually paid, and the transaction may stall if the base
    ///   fee rises.
    /// - `market`: 20th-percentile priority fee and `base_fee * 2`, Foundry's historical behavior.
    /// - `aggressive`: 50th-percentile priority fee and `base_fee * 2`, a larger tip for faster
    ///   inclusion.
    ///
    /// On Tempo, `low` and `market` send no tip, and the base-fee buffer stops at the TIP-1067
    /// base-fee cap.
    ///
    /// Ignored for legacy transactions (`--legacy`). `--with-gas-price` sets `maxFeePerGas`;
    /// `--priority-gas-price` sets `maxPriorityFeePerGas` and replaces the estimated tip in
    /// `maxFeePerGas`. `forge script --estimate` overrides the preset.
    #[serde(default)]
    pub eip1559_fee_estimate: Eip1559FeeEstimatePreset,
    /// How many seconds `vm.prompt` and the related prompt cheatcodes wait for input before
    /// reverting.
    ///
    /// The timeout keeps unattended runs, such as CI, from hanging on a prompt.
    pub prompt_timeout: u64,
    /// The address that deploys test contracts and calls test functions, and the default script
    /// sender.
    ///
    /// In `forge test`, this address deploys each test contract and calls `setUp` and the test
    /// functions, so it is `msg.sender` for those calls; its balance is set to `initial_balance`.
    /// In `forge script`, it is the sender unless `--sender`, a private key, or a single
    /// configured wallet determines another. The `--sender` flag overrides it.
    pub sender: Address,
    // Parsed into EvmOpts::env.tx_origin (also from --tx-origin), but nothing reads it: local and
    // fork transaction requests take their caller, and therefore tx.origin, from EvmOpts::sender.
    /// The `tx.origin` value for EVM execution.
    ///
    /// Foundry currently does not apply this value: in tests and scripts, `tx.origin` is the
    /// account that sends each top-level call, which is `sender` unless a prank or broadcast
    /// changes it. Use `vm.prank(sender, origin)` or `vm.startPrank(sender, origin)` to set
    /// `tx.origin` for specific calls.
    pub tx_origin: Address,
    /// The balance, in wei, given to each test contract and to the accounts that deploy and call
    /// it.
    ///
    /// Forge tests on Tempo default to zero because Tempo has no native token. An explicit
    /// balance overrides this default. Scripts keep the configured balance.
    /// Forge sets it on the test contract before deployment, so it is available in the
    /// constructor, and then resets the test `sender` and Forge's internal caller and library
    /// deployer accounts to it. Write it as a decimal or hexadecimal string, such as
    /// `"0xffffffffffffffffffffffff"`; TOML integers are rejected. The `--initial-balance` flag
    /// overrides it.
    #[serde(deserialize_with = "crate::deserialize_u256")]
    pub initial_balance: U256,
    /// Fail Tempo tests that successfully use nonzero native value.
    ///
    /// `forge test` and `forge fuzz run` check `CALL`, `CALLCODE`, `CREATE`, `CREATE2` and
    /// `SELFDESTRUCT` to another account, ignoring rolled-back operations. Funding an account
    /// with `vm.deal` alone is allowed. Symbolic tests do not support this check, and tests on
    /// other networks ignore it. It applies to a whole run, so inline config cannot change it.
    /// Use `--tempo.deny-native-value=false` to disable it for a single run.
    #[serde(default)]
    pub deny_tempo_native_value: bool,
    /// The `block.number` value during local EVM execution.
    ///
    /// When forking, the fork block's number is used instead. The `--block-number` flag overrides
    /// it.
    #[serde(
        deserialize_with = "crate::deserialize_u64_to_u256",
        serialize_with = "crate::serialize_u64_or_u256"
    )]
    pub block_number: U256,
    /// Block number to pin the fork created from `eth_rpc_url` to.
    ///
    /// When unset, the fork starts at the endpoint's latest block. It has no effect without
    /// `eth_rpc_url`, and forks created by cheatcodes such as `vm.createFork` take their own block
    /// instead. A pinned block reuses its disk cache across runs and is never warmed by
    /// `fork_prefetch`. The `--fork-block-number` flag, which requires `--rpc-url`, overrides it.
    pub fork_block_number: Option<u64>,
    /// Whether to read fork state by block number instead of block hash.
    ///
    /// Use it when the RPC serves state by number but rejects block-hash selectors or cannot serve
    /// older state by hash. It does not restore historical state the RPC no longer has. It covers
    /// `forge test`, forks created or rolled to a block number by cheatcodes, and the state reads
    /// of `forge script`. It is a profile setting, not an `rpc_endpoints` option, so scope it to a
    /// named profile alongside that profile's `eth_rpc_url` when only one network needs it.
    ///
    /// Number-based reads cannot guarantee the same state if the remote chain reorganizes.
    /// Number-mode forks keep their state cache in memory and neither read nor write the disk
    /// cache. Forks created or rolled to a transaction hash, and `cast run`, still require
    /// hash-addressed state, and `vm.transact` rejects number-mode forks. `fork_block_number`
    /// alone selects the fork block without enabling this mode. The `--fork-state-by-number` flag
    /// enables it for a single run and takes precedence over configuration.
    ///
    /// ```toml
    /// [profile.default]
    /// fork_state_by_number = true
    /// ```
    #[serde(default)]
    pub fork_state_by_number: bool,
    /// The chain Foundry targets, as a chain name or EIP-155 chain ID.
    ///
    /// Accepts a name such as `"mainnet"` or `"sepolia"`, or a number such as `1`. It sets the
    /// `chainid` value during EVM execution: when unset, local execution uses 31337 and forks use
    /// the chain ID reported by the RPC, and when set it overrides the fork's chain ID. Commands
    /// also use it to choose the block explorer settings and API key from `[etherscan]`, and
    /// `cast` commands use it as the transaction chain. The `--chain` (`--chain-id`) flag
    /// overrides it.
    ///
    /// ```toml
    /// [profile.default]
    /// chain_id = "sepolia"
    /// ```
    #[serde(rename = "chain_id", alias = "chain")]
    pub chain: Option<Chain>,
    /// The gas limit for each top-level call in tests and scripts, also used as `block.gaslimit`.
    ///
    /// Forge gives every top-level call this much gas and sets `block.gaslimit` to the same value.
    /// When `block_gas_limit` is set, it replaces this value for both. Accepts an integer, a
    /// numeric string, or `"max"` for the largest 64-bit value. TOML integers are signed 64-bit,
    /// so write larger values as a string:
    ///
    /// ```toml
    /// [profile.default]
    /// gas_limit = "max"
    /// ```
    ///
    /// The CLI flag `--gas-limit` is an alias of `--block-gas-limit` and sets `block_gas_limit`,
    /// not this key.
    pub gas_limit: GasLimit,
    /// The maximum deployed contract size, in bytes, enforced during local execution (EIP-170).
    ///
    /// When unset, tests and simulations enforce no contract size limit, so oversized contracts
    /// still deploy. Setting it enforces this runtime code limit and an initcode limit of twice
    /// the value. `forge script` also uses it for its pre-broadcast size check, which otherwise
    /// uses the network's limit (24,576 bytes on Ethereum) and which `--disable-code-size-limit`
    /// skips. The `--code-size-limit` flag overrides it.
    ///
    /// ```toml
    /// [profile.default]
    /// code_size_limit = 49152
    /// ```
    pub code_size_limit: Option<usize>,
    // An Option so fork mode can tell whether to use the configured gas price (if set by the user)
    // or the remote client's gas price.
    /// The `tx.gasprice` value, in wei, during EVM execution.
    ///
    /// When unset, local execution uses 0 and forks use the RPC's current gas price. This only
    /// affects simulated execution; the price of broadcast transactions is set by fee estimation
    /// and flags such as `--with-gas-price`. The `--gas-price` flag overrides it.
    pub gas_price: Option<u64>,
    /// The `block.basefee` value, in wei, during local EVM execution.
    ///
    /// When forking, the fork block's base fee is used instead. The `--block-base-fee-per-gas`
    /// (`--base-fee`) flag overrides it.
    pub block_base_fee_per_gas: u64,
    /// The `block.coinbase` value during local EVM execution.
    ///
    /// When forking, the fork block's beneficiary is used instead. The `--block-coinbase` flag
    /// overrides it.
    pub block_coinbase: Address,
    /// The `block.timestamp` value, in seconds, during local EVM execution.
    ///
    /// When forking, the fork block's timestamp is used instead. The `--block-timestamp` flag
    /// overrides it.
    #[serde(
        deserialize_with = "crate::deserialize_u64_to_u256",
        serialize_with = "crate::serialize_u64_or_u256"
    )]
    pub block_timestamp: U256,
    /// The `block.difficulty` value during local EVM execution.
    ///
    /// Since the Merge (Paris), the `DIFFICULTY` opcode returns `block.prevrandao` instead, so
    /// this value only applies to pre-Paris EVM versions; set `block_prevrandao` otherwise. When
    /// forking, the fork block's difficulty is used instead. The `--block-difficulty` flag
    /// overrides it.
    pub block_difficulty: u64,
    /// The `block.prevrandao` value during local EVM execution, as a 32-byte hex string.
    ///
    /// Before the Merge, this field held the block's mix hash. When forking, the fork block's
    /// value is used instead. The `--block-prevrandao` flag overrides it.
    pub block_prevrandao: B256,
    /// The `block.gaslimit` value and per-call gas limit, overriding `gas_limit` when set.
    ///
    /// When unset, `gas_limit` is used for both. Accepts an integer, a numeric string, or `"max"`.
    /// The `--block-gas-limit` flag, also spelled `--gas-limit`, overrides it.
    pub block_gas_limit: Option<GasLimit>,
    /// The maximum memory, in bytes, that a single EVM execution may use.
    ///
    /// An execution that exceeds it halts with a `MemoryLimitOOG` error. The `--memory-limit` flag
    /// overrides it.
    pub memory_limit: u64,
    /// Additional compiler output to include in each contract's artifact.
    ///
    /// Values are solc output selectors, such as `devdoc`, `userdoc`, `storageLayout`,
    /// `transientStorageLayout`, `ir`, `irOptimized`, `irOptimizedAst`, `evm.assembly`,
    /// `evm.legacyAssembly`, `evm.gasEstimates` or `ewasm.wasm`. See the [Solidity compiler
    /// API](https://docs.soliditylang.org/en/latest/using-the-compiler.html#compiler-api) for the
    /// full list.
    ///
    /// Forge always requests what it needs, whatever this is set to: `abi`, the bytecode and
    /// deployed bytecode objects, source maps and link references, immutable references, method
    /// identifiers and `metadata`.
    ///
    /// ```toml
    /// [profile.default]
    /// extra_output = ["storageLayout", "devdoc"]
    /// ```
    ///
    /// `--extra-output` replaces it for one invocation. To write output to separate files instead,
    /// use `extra_output_files`.
    #[serde(default)]
    pub extra_output: Vec<ContractOutputSelection>,
    /// Compiler output to write as separate files next to each contract's artifact.
    ///
    /// Supported values and the files they produce:
    ///
    /// - `abi`: `<Contract>.abi.json`
    /// - `metadata`: `<Contract>.metadata.json`
    /// - `ir`: `<Contract>.ir`
    /// - `irOptimized`: `<Contract>.iropt`
    /// - `ewasm`: `<Contract>.ewasm`
    /// - `evm.assembly`: `<Contract>.asm`
    /// - `evm.legacyAssembly`: `<Contract>.legacyAssembly.json`
    /// - `evm.bytecode.object`: `<Contract>.bin`
    /// - `evm.deployedBytecode.object`: `<Contract>.deployed-bin`
    /// - `evm.bytecode.sourceMap`: `<Contract>.sourcemap`
    /// - `evm.bytecode.generatedSources`: `<Contract>.gensources`
    ///
    /// ```toml
    /// [profile.default]
    /// extra_output_files = ["metadata"]
    /// ```
    ///
    /// `extra_output = ["metadata"]` puts the metadata in the contract's JSON artifact, while
    /// `extra_output_files = ["metadata"]` writes it to its own file. See [Contract
    /// Metadata](https://docs.soliditylang.org/en/latest/metadata.html). `--extra-output-files`
    /// replaces it for one invocation.
    #[serde(default)]
    pub extra_output_files: Vec<ContractOutputSelection>,
    // Not read anywhere: `forge build` uses `BuildArgs::names` (the `--names` flag) directly.
    /// Whether `forge build` prints the names of the compiled contracts, grouped by compiler
    /// version.
    ///
    /// **Note:** `forge build` currently reads only its `--names` flag, so this setting has no
    /// effect.
    pub names: bool,
    // Not read anywhere: `forge build` uses `BuildArgs::sizes` (the `--sizes` flag) directly.
    /// Whether `forge build` prints the runtime and initcode sizes of the compiled contracts.
    ///
    /// With `--sizes`, the build also fails when a contract exceeds the runtime size limit
    /// (EIP-170, or `code_size_limit`) or the initcode size limit (EIP-3860, unless
    /// `--ignore-eip-3860` is passed).
    ///
    /// **Note:** `forge build` currently reads only its `--sizes` flag, so this setting has no
    /// effect.
    pub sizes: bool,
    /// Whether to compile through the Yul intermediate representation (IR) pipeline.
    ///
    /// The IR pipeline can optimize across functions and avoid some "stack too deep" errors, but
    /// compiles more slowly. It requires solc 0.7.5 or later and is ignored for older versions. It
    /// is also enabled when `via_ssa_cfg` is set.
    ///
    /// `--via-ir` enables it for one invocation. `forge coverage` disables it unless
    /// `--ir-minimum` is used. Per-file overrides are possible with `additional_compiler_profiles`
    /// and `compilation_restrictions`.
    pub via_ir: bool,
    /// Whether to generate code with solc's experimental SSA control-flow-graph backend.
    ///
    /// This sets `viaSSACFG` in the compiler settings and always enables `via_ir` as well. It
    /// requires solc 0.8.35 or later, where it is an experimental feature, so `experimental` must
    /// also be enabled; for older compilers it is ignored.
    ///
    /// ```toml
    /// [profile.default]
    /// experimental = true
    /// via_ssa_cfg = true
    /// ```
    ///
    /// `--via-ssa-cfg` enables it for one invocation.
    pub via_ssa_cfg: bool,
    /// Whether to enable solc's experimental mode, required for experimental compiler features.
    ///
    /// This sets `experimental` in the compiler's standard JSON settings. Solidity 0.8.35 and
    /// later require it for experimental features such as `via_ssa_cfg`; for older compilers it is
    /// ignored. `--experimental` enables it for one invocation.
    pub experimental: bool,
    /// Whether to include each source's AST as JSON in the compiler output and artifacts.
    ///
    /// The AST is also included when `build_info` is enabled. `--ast` enables it for one
    /// invocation.
    pub ast: bool,
    /// Which chains and RPC endpoints have their fork state cached on disk.
    ///
    /// Fork data (accounts, storage and block data) is cached per chain and block under
    /// `~/.foundry/cache/rpc/<chain>/<block>`, so later runs of the same fork block reuse it
    /// instead of fetching it again. A fork is cached only if both `chains` and `endpoints` match
    /// it. Local development chains (chain IDs 99, 1337 and 31337) are never cached.
    /// `no_storage_caching` disables caching regardless of this table. `path` stores the cache in
    /// another directory, such as one inside the project; `forge cache clean` only removes the
    /// cache in the default directory.
    ///
    /// ```toml
    /// [profile.default.rpc_storage_caching]
    /// chains = ["mainnet", "optimism"]
    /// endpoints = "remote"
    /// path = "fork-cache"
    /// ```
    pub rpc_storage_caching: StorageCachingConfig,
    /// Whether to disable on-disk caching of fork state entirely.
    ///
    /// When enabled, every account and storage slot is fetched from the endpoint and nothing is
    /// read from or written to the fork cache, overriding `rpc_storage_caching`. This also
    /// applies to forks created by cheatcodes, and stops `fork_prefetch` from warming a new fork
    /// block from an older cache. The `--no-storage-caching` flag enables it for a single run.
    pub no_storage_caching: bool,
    /// Whether to disable prewarming the fork cache from the parent block's access list (BAL) for
    /// forks created at a transaction hash.
    ///
    /// When a fork is created or rolled to a transaction, Foundry by default tries to fetch the
    /// EIP-7928 block access list of the parent block to prewarm the fork's cache. This is
    /// independent of disk storage caching, and the preceding transactions of the block are still
    /// replayed when prewarming is enabled. Disable it for endpoints that serve BALs slowly or
    /// incorrectly. The `--no-fork-bal` flag enables it for a single run.
    ///
    /// Each fork keeps the value set when it was created, including for later transaction-hash
    /// rolls. Contract-level inline configuration applies to forks created in `setUp`.
    /// Function-level inline configuration applies to forks created in that test, but does not
    /// change forks already created by `setUp`.
    #[serde(default)]
    pub no_fork_bal: bool,
    /// Whether to prefetch remote fork state before the EVM reads it.
    ///
    /// Prefetching works in two ways:
    ///
    /// - Each call into a contract on the fork is simulated on the endpoint with
    ///   `eth_createAccessList` while the EVM runs it. Foundry then fetches the storage slots in
    ///   the result in parallel batch requests, and the accounts in parallel separate requests. A
    ///   top-level call, such as a test function, sends the state that exists only locally, such
    ///   as the test contract and balances set with cheatcodes, as state overrides. A cold call
    ///   then costs a few round trips instead of one per slot. A call is simulated again on each
    ///   run until its access list holds at most two new keys or reads mostly hit the cache. An
    ///   endpoint without `eth_createAccessList` turns the simulations off, and one that rejects
    ///   state overrides turns them off for top-level calls. The first failed or slow (over 3
    ///   seconds) batch request, for example from a rate limit, stops prefetching on that fork.
    /// - A fork of the latest block whose storage cache is empty is warmed in the background with
    ///   the accounts and slots cached for the newest older block on the same chain, read again at
    ///   the new block. Such forks start cold on each new head, for example in CI, so this saves
    ///   the first reads. It needs storage caching, so it does not run with `no_storage_caching`,
    ///   for endpoints or chains that `rpc_storage_caching` excludes, with a pinned
    ///   `fork_block_number`, or with `fork_state_by_number`.
    ///
    /// Results do not change, because every value comes from the fork block. Keys the run does not
    /// read cost extra RPC requests, and the simulations and batch requests count against the
    /// endpoint's rate limit. The `--fork-prefetch` flag enables it for a single run.
    ///
    /// ```toml
    /// [profile.ci]
    /// fork_prefetch = true
    /// ```
    #[serde(default)]
    pub fork_prefetch: bool,
    /// Whether to disable client-side rate limiting of fork RPC requests.
    ///
    /// Fork providers normally throttle requests to an assumed budget of compute units per second
    /// (`compute_units_per_second`, falling back to 330, Alchemy's free tier). Enabling this
    /// removes the limit and overrides `compute_units_per_second`, including values set on
    /// `rpc_endpoints` entries. The `--no-rpc-rate-limit` (`--no-rate-limit`) flag enables it for
    /// a single run.
    pub no_rpc_rate_limit: bool,
    /// Named RPC endpoints that can be referenced by alias.
    ///
    /// Aliases work in `eth_rpc_url`, in `--rpc-url`/`--fork-url`, and in cheatcodes such as
    /// `vm.createFork`, `vm.createSelectFork`, `vm.rpcUrl` and `vm.rpcUrls`. The table can be
    /// written at the top level as `[rpc_endpoints]` or inside a profile.
    ///
    /// Each value is either a URL string or a table with:
    ///
    /// - `endpoint` (alias `url`): the endpoint URL.
    /// - `endpoints`: an array of URLs, instead of `endpoint`. `anvil --fork-url <alias>`
    ///   load-balances across all of them with failover; other users take the first.
    /// - `auth`: a value sent as the `Authorization` header, such as `"Bearer <token>"`, to forks
    ///   created by cheatcodes and to `chisel` forks.
    /// - `retries`: number of retries for forks created by cheatcodes, overriding
    ///   `--fork-retries`.
    /// - `retry_backoff`: initial retry backoff in milliseconds for forks created by cheatcodes,
    ///   overriding `--fork-retry-backoff`.
    /// - `compute_units_per_second`: assumed compute units per second for forks created by
    ///   cheatcodes, used only when the run sets none.
    ///
    /// Exactly one of `endpoint` and `endpoints` is required. URLs and `auth` may contain `${VAR}`
    /// placeholders, which are resolved from the environment when the endpoint is used, so an
    /// unset variable only fails where that endpoint is needed.
    ///
    /// ```toml
    /// [rpc_endpoints]
    /// optimism = "https://optimism.example.com/v2/${API_KEY}"
    /// mainnet = "${RPC_MAINNET}"
    /// fallback = { endpoints = ["${MAINNET_RPC_URL}", "${FALLBACK_RPC_URL}"], retries = 5 }
    /// private = { endpoint = "https://rpc.example.com", auth = "Bearer ${RPC_TOKEN}" }
    /// ```
    #[serde(default, skip_serializing_if = "RpcEndpoints::is_empty")]
    pub rpc_endpoints: RpcEndpoints,
    /// Whether to store the source code itself in the contract metadata instead of only
    /// references.
    ///
    /// When enabled, solc embeds the literal content of each source in the metadata instead of
    /// URLs to it, so the metadata is self-contained. `--use-literal-content` enables it for one
    /// invocation.
    pub use_literal_content: bool,
    /// The hash of the contract metadata that solc appends to the bytecode.
    ///
    /// Valid values:
    ///
    /// - `ipfs`: an IPFS hash of the metadata, as solc does by default.
    /// - `bzzr1`: a Swarm hash of the metadata.
    /// - `none`: no hash.
    ///
    /// The hash depends on source contents, source paths and compiler settings, so the same
    /// contract can produce different bytecode on different machines. Set `none` for bytecode that
    /// doesn't depend on these, for example for deterministic deployments. This keeps the CBOR
    /// metadata trailer; to omit it entirely, also set `cbor_metadata = false`, or pass
    /// `--no-metadata` to do both. See <https://docs.soliditylang.org/en/latest/metadata.html>.
    #[serde(with = "from_str_lowercase")]
    pub bytecode_hash: BytecodeHash,
    /// Whether to append the CBOR-encoded metadata trailer to the bytecode.
    ///
    /// The trailer holds the compiler version and the metadata hash chosen by `bytecode_hash`.
    /// Because the hash is part of the trailer, also set `bytecode_hash = "none"` when disabling
    /// it; `--no-metadata` does both. It requires solc 0.8.18 or later and is ignored for older
    /// versions.
    pub cbor_metadata: bool,
    /// How solc handles revert and require reason strings.
    ///
    /// Valid values:
    ///
    /// - `default`: keeps reason strings you write and doesn't add any generated by the compiler.
    /// - `strip`: removes all reason strings where possible (when they are literals), keeping side
    ///   effects.
    /// - `debug`: adds strings for compiler-generated internal reverts (implemented for ABI
    ///   encoders V1 and V2).
    /// - `verboseDebug`: also appends further information to reason strings you write (not yet
    ///   implemented by solc).
    ///
    /// When unset, nothing is passed to solc and its default applies. `--revert-strings` overrides
    /// it for one invocation.
    #[serde(with = "serde_helpers::display_from_str_opt")]
    pub revert_strings: Option<RevertStrings>,
    // Nothing reads this field; sparse output is selected from `skip` in
    // `create_project_with_compiler`.
    /// Has no effect; kept so that existing configuration files still load.
    ///
    /// Sparse output selection, which asks solc only for the output of the contracts a command
    /// needs, is applied automatically when `skip` patterns are set.
    pub sparse_mode: bool,
    /// Whether to write build info files containing the complete compiler input and output.
    ///
    /// A build info file is written for each compiler run to `build_info_path`, or
    /// `<out>/build-info` when that is unset. For compatibility with Hardhat-based tools the files
    /// always include the AST, which makes them large. The `--build-info` flag enables this for
    /// one run.
    pub build_info: bool,
    /// Directory where build info files are written when `build_info` is enabled.
    ///
    /// When unset, build info files go to `<out>/build-info`. Relative paths are resolved against
    /// the project root. Setting this path does not enable `build_info` on its own. The
    /// `--build-info-path` flag overrides it and requires `--build-info`.
    pub build_info_path: Option<PathBuf>,
    /// Whether build infos leave out the AST, set by [`Config::enable_debug_build_info`].
    #[serde(skip)]
    pub build_info_without_ast: bool,
    /// Settings for the Solidity formatter, `forge fmt`.
    ///
    /// Declare them in a `[profile.<name>.fmt]` table, or in a standalone `[fmt]` table that
    /// applies to every profile; a profile's own table takes precedence.
    pub fmt: FormatterConfig,
    /// Settings for the Solidity linter, `forge lint`, which also runs during `forge build`.
    ///
    /// Declare them in a `[profile.<name>.lint]` table, or in a standalone `[lint]` table that
    /// applies to every profile; a profile's own table takes precedence.
    pub lint: LinterConfig,
    /// Settings for the documentation generator, `forge doc`.
    ///
    /// Declare them in a `[profile.<name>.doc]` table, or in a standalone `[doc]` table that
    /// applies to every profile; a profile's own table takes precedence.
    pub doc: DocConfig,
    /// Settings for `forge bind-json`, which generates Solidity JSON bindings for project structs.
    ///
    /// Declare them in a `[profile.<name>.bind_json]` table, or in a standalone `[bind_json]`
    /// table that applies to every profile; a profile's own table takes precedence.
    pub bind_json: BindJsonConfig,
    /// Which paths cheatcodes that read or write files, such as `vm.readFile`, may access.
    ///
    /// Each entry grants an `access` level to a `path` and everything below it:
    ///
    /// - `path`: a file or directory, relative to the project root.
    /// - `access`: `read`, `write`, `read-write` (also `readwrite` or `true`), or `none` (or
    ///   `false`).
    ///
    /// Paths not covered by any entry cannot be accessed. When several entries cover a path, the
    /// entry with the longest path applies; entries for the same path combine, so `read` and
    /// `write` together grant both. Paths are normalized before the check, so `..` cannot escape
    /// an allowed directory. Cheatcodes can never modify the project's `foundry.toml`. Setting
    /// this key replaces the default, which only allows reading `out`.
    ///
    /// ```toml
    /// [profile.default]
    /// fs_permissions = [
    ///     { access = "read", path = "./out" },
    ///     { access = "read-write", path = "./tmp" },
    /// ]
    /// ```
    pub fs_permissions: FsPermissions,

    /// Whether to execute each top-level call made by a test or script as its own transaction.
    ///
    /// In isolation mode, every top-level external call runs as a separate transaction in a
    /// separate EVM context, which gives more precise gas accounting and per-call transaction
    /// state changes. A test function is therefore not equivalent to one transaction: repeated
    /// calls to the same contract can be charged as cold again. Disable it for tests that depend
    /// on warm accounts or storage carrying across calls.
    ///
    /// The `--isolate` and `--no-isolate` flags override it, and `forge test --gas-report` always
    /// enables isolation. Tests can read the resolved value with `vm.isIsolateMode()`.
    ///
    /// ```toml
    /// [profile.default]
    /// isolate = false
    /// ```
    pub isolate: bool,

    /// Whether to skip the check that a transaction's gas limit fits within the block gas limit.
    ///
    /// The `--disable-block-gas-limit` flag, also spelled `--no-block-gas-limit` or
    /// `--no-gas-limit`, enables it for one run.
    pub disable_block_gas_limit: bool,

    /// Whether to enforce the per-transaction gas limit caps introduced in Osaka (EIP-7825) and
    /// Amsterdam (EIP-8037).
    ///
    /// The caps are off by default, so tests and scripts can run calls that need more gas. Enable
    /// them to catch transactions that a chain enforcing the caps would reject. The
    /// `--enable-tx-gas-limit` (`--tx-gas-limit`) flag enables it for one run.
    pub enable_tx_gas_limit: bool,

    // Legacy alias kept for backwards compatibility. LegacyLabelsProvider and
    // normalize_legacy_labels_in_profile fold it into tracing.labels; read tracing.labels instead.
    /// Legacy location of `tracing.labels`.
    ///
    /// Address labels shown in traces. Foundry still reads a top-level `[labels]` table and a
    /// profile-level `labels` table, merges them into `tracing.labels`, where existing
    /// `tracing.labels` entries win for duplicate addresses, and prints a deprecation warning.
    ///
    /// ```toml
    /// [profile.default.tracing.labels]
    /// "0xd8dA6BF26964aF9D7eEd9e03E53415D37aA96045" = "vitalik.eth"
    /// ```
    #[serde(default, skip_serializing_if = "AddressHashMap::is_empty")]
    pub labels: AddressHashMap<String>,

    /// Whether to let `vm.getCode` and `vm.getDeployedCode` read artifacts the current build did
    /// not produce.
    ///
    /// By default these cheatcodes only accept artifacts from the current compilation, so they
    /// never return stale bytecode. When enabled, they can also load artifact files that were not
    /// recompiled or are only present in the cache or output directory.
    pub unchecked_cheatcode_artifacts: bool,

    /// Whether to decode the storage of contracts outside the local project in state diffs, using
    /// the verified source a block explorer has for them.
    ///
    /// When enabled, `vm.getStateDiff()` and `vm.getStateDiffJson()` label the storage slots of
    /// such contracts. For each one written to during recording, Forge fetches the verified source
    /// from the block explorer configured for the chain, compiles it for its storage layout, and
    /// decodes the slots with that layout. For a `delegatecall`, the layout of the implementation
    /// that executed the write is used. Sourcify is not consulted, since its responses lack the
    /// sources needed to compile.
    ///
    /// Lookups require an `[etherscan]` entry or `etherscan_api_key` for the forked chain, and are
    /// bounded by `tracing.external_identification_timeout`. Resolved layouts are cached under the
    /// block explorer cache directory, so later runs skip the fetch and the compile;
    /// `forge cache clean` removes them. `forge test --decode-external-storage` enables it for one
    /// run.
    pub decode_external_storage: bool,

    /// The salt used to deploy linked libraries with CREATE2.
    ///
    /// When Forge links external libraries through the CREATE2 deployer, each library is deployed
    /// at an address derived from `create2_deployer`, this salt and the library's bytecode.
    /// `forge script` does this when the deployer is available and skips libraries already
    /// deployed at the computed address; `forge test` does it when running without a fork and with
    /// the default deployer. Otherwise libraries are linked at CREATE addresses derived from the
    /// sender's nonces. Addresses configured in `libraries` are always used as given.
    ///
    /// **Warning:** changing the salt changes library addresses, which changes the bytecode of
    /// every contract that links to those libraries.
    pub create2_library_salt: B256,

    /// The address of the CREATE2 deployer contract used for salted deployments and library
    /// linking.
    ///
    /// Forge routes `new C{salt: s}()` through this contract while a script broadcasts, or in
    /// tests and simulations when `always_use_create_2_factory` is enabled, and uses it to deploy
    /// libraries with `create2_library_salt`. The address must hold the runtime bytecode of the
    /// deterministic deployment proxy
    /// (<https://github.com/Arachnid/deterministic-deployment-proxy>); Forge rejects automatic
    /// routing when it has no code or different code. For a factory with another interface, such
    /// as CreateX, call it explicitly instead. Local runs without a fork install the default
    /// deployer automatically, but not one at a custom address. The `--create2-deployer` flag
    /// overrides it.
    pub create2_deployer: Address,

    /// Settings for compiling Vyper sources.
    ///
    /// Declare them in a `[profile.<name>.vyper]` table, or in a standalone `[vyper]` table that
    /// applies to every profile; a profile's own table takes precedence.
    pub vyper: VyperConfig,

    /// External compiler adapters that build compiler-native EVM projects as part of the build.
    ///
    /// Adapters let Forge compile languages other than Solidity and Vyper through an executable
    /// that speaks Foundry's adapter protocol. Each entry configures one adapter:
    ///
    /// - `id` (required): a unique identifier that namespaces the adapter's artifacts and cache
    ///   entries; ASCII letters, digits, `.`, `-` and `_`, but not `.` or `..`.
    /// - `command` (required): the adapter executable, absolute or relative to the project root.
    ///   It is run directly, without a shell or `PATH` lookup.
    /// - `args`: arguments passed to the executable.
    /// - `roots` (required): the compiler-native project roots, relative to the project root.
    /// - `settings`: a table passed to the adapter as JSON, without interpretation.
    ///
    /// ```toml
    /// [[profile.default.external_compilers]]
    /// id = "contracts"
    /// command = "/opt/toolchains/fe-foundry-adapter"
    /// roots = ["contracts"]
    ///
    /// [profile.default.external_compilers.settings]
    /// compiler = "/opt/toolchains/fe"
    /// ```
    ///
    /// Artifacts are written under `<out>/.external/<id>/` and compile results are cached under
    /// `<cache_path>/external-compilers/`, so the contracts are available to `forge build`,
    /// `forge test`, `forge script`, `forge inspect` and other commands.
    ///
    /// **Warning:** a configured adapter runs with your privileges whenever Forge compiles. Forge
    /// clears its environment and starts it in the project root, but this is not a sandbox.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub external_compilers: Vec<ExternalCompiler>,

    // Soldeer reads the `[dependencies]` table from the config file itself; this field lets the
    // table round-trip through `Config` (e.g. `forge config`).
    /// Soldeer dependencies, declared in a top-level `[dependencies]` table.
    ///
    /// Each key is a dependency name and each value is either a version requirement string or a
    /// table with these fields:
    ///
    /// - `version` (required): the version requirement. Without an operator, an HTTP dependency's
    ///   version is pinned exactly.
    /// - `url`: the zip archive to download. Without `url` or `git`, the download URL is looked up
    ///   in the Soldeer registry by name and version.
    /// - `git`: a Git repository to clone instead; conflicts with `url`, and `version` may not
    ///   contain `=`.
    /// - `rev`, `branch` or `tag`: at most one, selecting the Git revision; ignored without `git`.
    ///   Without any of them, the default branch is used.
    /// - `project_root`: the path inside the archive or repository to the directory containing its
    ///   `foundry.toml` or `soldeer.toml`.
    ///
    /// ```toml
    /// [dependencies]
    /// forge-std = "1.9.7"
    /// my-lib = { version = "1.0.0", git = "https://github.com/example/lib.git", tag = "v1.0.0" }
    /// ```
    ///
    /// `forge soldeer install` installs them into the `dependencies` directory, and other
    /// `forge soldeer` commands update this table. See also the `soldeer` table.
    pub dependencies: Option<SoldeerDependencyConfig>,

    // Soldeer reads the `[soldeer]` table from the config file itself; this field lets the table
    // round-trip through `Config`.
    /// Settings for the Soldeer package manager, declared in a top-level `[soldeer]` table.
    ///
    /// - `remappings_generate`: whether Soldeer generates remappings for dependencies (on by
    ///   default); when off, remappings are left untouched.
    /// - `remappings_regenerate`: whether to regenerate all remappings each time, discarding
    ///   existing ones (off by default).
    /// - `remappings_version`: whether to append the version requirement to each remapping name,
    ///   as in `forge-std-1.9.7/` (on by default).
    /// - `remappings_prefix`: a prefix added to each remapping name, such as `@`.
    /// - `remappings_location`: `txt` (the default) writes `remappings.txt`; `config` writes the
    ///   `remappings` key of `foundry.toml`. Ignored when the Soldeer config is `soldeer.toml`.
    /// - `recursive_deps`: whether to also install the dependencies of dependencies, running
    ///   `soldeer install` for Soldeer projects and cloning submodules of Git dependencies (off by
    ///   default).
    ///
    /// ```toml
    /// [soldeer]
    /// remappings_prefix = "@"
    /// remappings_location = "config"
    /// ```
    pub soldeer: Option<SoldeerConfig>,

    /// Whether a failed `vm.assert*` cheatcode assertion reverts.
    ///
    /// When enabled, a failing assertion reverts and stops the test. When disabled, Forge logs the
    /// failure message, marks the test as failed, and lets execution continue. This only applies
    /// to assertions implemented as cheatcodes on the `Vm` contract, such as `vm.assertEq`; recent
    /// forge-std `assert*` helpers call these.
    pub assertions_revert: bool,

    /// Whether to also call the test contract's `failed()` function to decide whether a test
    /// failed.
    ///
    /// Older DSTest-style assertion libraries record failures in storage instead of reverting.
    /// When enabled, Forge calls `failed()` after a test that did not revert and treats `true` as
    /// a failure. Otherwise a test fails only by reverting or through a failed cheatcode
    /// assertion.
    pub legacy_assertions: bool,

    /// Extra command-line arguments to pass to the solc binary.
    ///
    /// The arguments are added to every compiler invocation, and changing them invalidates the
    /// build cache. Use them for compiler options Foundry doesn't expose as settings. When
    /// building with Solar, a `--threads`, `--jobs` or `-j` argument here replaces the thread
    /// count Forge would otherwise pass.
    ///
    /// ```toml
    /// [profile.default]
    /// extra_args = ["--some-solc-flag"]
    /// ```
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub extra_args: Vec<String>,

    /// Networks with enabled features.
    #[serde(flatten)]
    pub networks: NetworkConfigs,

    /// How many seconds to wait for a sent transaction's receipt before giving up.
    ///
    /// Used by `forge script` broadcasts, `forge create`, `cast send` and `cast safe`. Their
    /// `--timeout` flag, or the `ETH_TIMEOUT` environment variable, overrides it.
    pub transaction_timeout: u64,

    /// Warnings gathered when loading the Config. See [`WarningsProvider`] for more information.
    #[serde(rename = "__warnings", default, skip_serializing)]
    pub warnings: Vec<Warning>,

    /// Extra compiler settings profiles that sources can be compiled with besides the main
    /// settings.
    ///
    /// Each entry starts from the active profile's compiler settings and overrides only the fields
    /// it sets:
    ///
    /// - `name` (required): the profile's name, used in artifact names.
    /// - `via_ir`: whether to compile through the IR pipeline.
    /// - `evm_version`: the target EVM version, also applied to Vyper sources.
    /// - `optimizer`: whether to enable the optimizer.
    /// - `optimizer_runs`: the optimizer runs; a value above `0` also enables the optimizer unless
    ///   `optimizer` is set.
    /// - `bytecode_hash`: the metadata hash method: `ipfs`, `bzzr1` or `none`.
    ///
    /// For each source file Forge uses the first profile, starting with the main settings, that
    /// satisfies the `compilation_restrictions` of the file and of all its imports. A file
    /// compiled with several profiles gets one artifact per profile, such as `Counter.json` for
    /// the main settings and `Counter.via-ir.json` for a profile named `via-ir`.
    ///
    /// ```toml
    /// [profile.default]
    /// additional_compiler_profiles = [{ name = "via-ir", via_ir = true }]
    /// compilation_restrictions = [{ paths = "src/Heavy.sol", via_ir = true }]
    /// ```
    #[serde(default)]
    pub additional_compiler_profiles: Vec<SettingsOverrides>,

    /// Restrictions on the compiler settings that matching source files may be compiled with.
    ///
    /// A restriction applies to the files matched by `paths` and to every file that imports them.
    /// Forge compiles each file with the first settings profile (the main settings, then
    /// `additional_compiler_profiles` in order) that satisfies all restrictions that apply to it.
    /// Fields:
    ///
    /// - `paths` (required): a glob matched against source paths, absolute or relative to the
    ///   project root, such as `src/Counter.sol`, `src/{Counter,Factory}.sol` or `src/v1/**`.
    /// - `version`: a solc version requirement with an explicit operator, such as `=0.8.11`,
    ///   `>=0.8.11` or `>=0.8.11, <0.9.0`; bare versions such as `0.8.11` are rejected.
    /// - `compiler`: the compiler that builds the matched paths instead of the one set by `solc`
    ///   or `--use`: `solc` for a solc release selected by version, or any value `solc` takes,
    ///   such as `solar`, `solar:<version>` or a path. Unlike the other keys, it doesn't extend to
    ///   importing files: a file builds its imports with its own compiler.
    /// - `via_ir`: the required `via_ir` setting.
    /// - `bytecode_hash`: the required metadata hash method.
    /// - `optimizer_runs`, or a range with `min_optimizer_runs` and/or `max_optimizer_runs`.
    /// - `evm_version`, or a range with `min_evm_version` and/or `max_evm_version`.
    ///
    /// An exact value cannot be combined with a minimum or maximum for the same setting. When
    /// several entries match a file, their restrictions are merged; if they conflict, Forge warns
    /// and keeps the first.
    ///
    /// ```toml
    /// [profile.default]
    /// additional_compiler_profiles = [{ name = "via-ir", via_ir = true }]
    /// compilation_restrictions = [
    ///     { paths = "test/**", via_ir = false },
    ///     { paths = "src/Counter.sol", via_ir = true },
    /// ]
    /// ```
    ///
    /// Because restrictions extend to importing files, a test that imports a restricted contract
    /// must satisfy the same restrictions unless it deploys the contract without importing it, for
    /// example with `vm.deployCode`.
    #[serde(default)]
    pub compilation_restrictions: Vec<CompilationRestrictions>,

    /// Whether `forge script` guards against relying on the script contract's address and caller.
    ///
    /// When enabled, Forge reverts:
    ///
    /// - any use of `address(this)` inside the script contract, since script contracts are
    ///   ephemeral and their address should not be relied upon;
    /// - a read of `msg.sender` in the script's broadcasting frame when it differs from the
    ///   broadcast sender. Pass the deployer address explicitly, or set it with `--sender`.
    ///
    /// These are runtime opcode checks: they do not track values captured before broadcasting, and
    /// compiler optimizations can move a read out of the guarded frame. Disabling the protection
    /// does not make the addresses equal.
    pub script_execution_protection: bool,

    /// Whether inline config can only lower the runs, depth, and rejects of fuzz and invariant
    /// tests and change a few settings that steer them, and must leave every other setting as it
    /// is. Commands that run generated tests set it, so a test can neither widen its own access,
    /// write outside the project, nor run unbounded.
    #[doc(hidden)]
    #[serde(skip)]
    pub restrict_inline_config: bool,

    /// PRIVATE: This structure may grow, As such, constructing this structure should
    /// _always_ be done using a public constructor or update syntax:
    ///
    /// ```ignore
    /// use foundry_config::Config;
    ///
    /// let config = Config { src: "other".into(), ..Default::default() };
    /// ```
    #[doc(hidden)]
    #[serde(skip)]
    pub _non_exhaustive: (),
}

/// Diagnostic level (minimum) at which the process should finish with a non-zero exit.
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum, Default, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum DenyLevel {
    /// Always exit with zero code.
    #[default]
    Never,
    /// Exit with a non-zero code if any warnings are found.
    Warnings,
    /// Exit with a non-zero code if any notes or warnings are found.
    Notes,
}

// Custom deserialization to make `DenyLevel` parsing case-insensitive and backwards compatible with
// booleans.
impl<'de> Deserialize<'de> for DenyLevel {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct DenyLevelVisitor;

        impl<'de> de::Visitor<'de> for DenyLevelVisitor {
            type Value = DenyLevel;

            fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                formatter.write_str("one of the following strings: `never`, `warnings`, `notes`")
            }

            fn visit_bool<E>(self, value: bool) -> Result<Self::Value, E>
            where
                E: de::Error,
            {
                Ok(DenyLevel::from(value))
            }

            fn visit_str<E>(self, value: &str) -> Result<Self::Value, E>
            where
                E: de::Error,
            {
                DenyLevel::from_str(value).map_err(de::Error::custom)
            }
        }

        deserializer.deserialize_any(DenyLevelVisitor)
    }
}

impl FromStr for DenyLevel {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.to_lowercase().as_str() {
            "warnings" | "warning" | "w" => Ok(Self::Warnings),
            "notes" | "note" | "n" => Ok(Self::Notes),
            "never" | "false" | "f" => Ok(Self::Never),
            _ => Err(format!(
                "unknown variant: found `{s}`, expected one of `never`, `warnings`, `notes`"
            )),
        }
    }
}

impl From<bool> for DenyLevel {
    fn from(deny: bool) -> Self {
        if deny { Self::Warnings } else { Self::Never }
    }
}

impl DenyLevel {
    /// Returns `true` if the deny level includes warnings.
    pub const fn warnings(&self) -> bool {
        match self {
            Self::Never => false,
            Self::Warnings | Self::Notes => true,
        }
    }

    /// Returns `true` if the deny level includes notes.
    pub const fn notes(&self) -> bool {
        match self {
            Self::Never | Self::Warnings => false,
            Self::Notes => true,
        }
    }

    /// Returns `true` if the deny level is set to never (only errors).
    pub const fn never(&self) -> bool {
        match self {
            Self::Never => true,
            Self::Warnings | Self::Notes => false,
        }
    }
}

/// Mapping of fallback standalone sections. See [`FallbackProfileProvider`].
pub const STANDALONE_FALLBACK_SECTIONS: &[(&str, &str)] = &[("invariant", "fuzz")];

/// Deprecated keys and their replacements.
///
/// See [Warning::DeprecatedKey]
pub const DEPRECATIONS: &[(&str, &str)] =
    &[("cancun", "evm_version = \"cancun\""), ("deny_warnings", "deny = \"warnings\"")];

impl Config {
    /// The default profile: "default"
    pub const DEFAULT_PROFILE: Profile = Profile::Default;

    /// The hardhat profile: "hardhat"
    pub const HARDHAT_PROFILE: Profile = Profile::const_new("hardhat");

    /// TOML section for profiles
    pub const PROFILE_SECTION: &'static str = "profile";

    /// External config sections, ignored from warnings.
    pub const EXTERNAL_SECTION: &'static str = "external";

    /// Standalone sections in the config which get integrated into the selected profile
    pub const STANDALONE_SECTIONS: &'static [&'static str] = &[
        "rpc_endpoints",
        "etherscan",
        "fmt",
        "lint",
        "doc",
        "fuzz",
        "invariant",
        "symbolic",
        "coverage",
        "mutation",
        "tracing",
        "labels",
        "dependencies",
        "soldeer",
        "vyper",
        "bind_json",
    ];

    /// Keys that `FOUNDRY_` prefixed environment variables don't set directly.
    ///
    /// `FOUNDRY_SYMBOLIC` sets the `--symbolic` flag of `forge test`, not the section of that name.
    pub(crate) const FOUNDRY_ENV_IGNORED: &'static [&'static str] =
        &["PROFILE", "REMAPPINGS", "LIBRARIES", "FFI", "FS_PERMISSIONS", "ENV_FILE", "SYMBOLIC"];

    /// Keys that `DAPP_` prefixed environment variables don't set directly.
    pub(crate) const DAPP_ENV_IGNORED: &'static [&'static str] =
        &["REMAPPINGS", "LIBRARIES", "FFI", "FS_PERMISSIONS"];

    /// Keys that `DAPP_TEST_` prefixed environment variables don't set directly.
    pub(crate) const DAPP_TEST_ENV_IGNORED: &'static [&'static str] =
        &["CACHE", "FUZZ_RUNS", "DEPTH", "FFI", "FS_PERMISSIONS"];

    /// Top-level keys whose names start with a standalone section's name.
    const FOUNDRY_ENV_TOP_LEVEL: &'static [&'static str] = &["ETHERSCAN_API_KEY", "MUTATION_DIR"];

    /// Maps the name of a `FOUNDRY_` environment variable, without its prefix, to the config key
    /// it sets: a variable that starts with a standalone section's name sets a key in that section,
    /// unless it names a top-level key.
    pub(crate) fn foundry_env_key(key: &str) -> String {
        if !Self::FOUNDRY_ENV_TOP_LEVEL.iter().any(|k| key.eq_ignore_ascii_case(k))
            && Self::STANDALONE_SECTIONS
                .iter()
                .any(|section| key.starts_with(&format!("{}_", section.to_ascii_uppercase())))
        {
            key.replacen('_', ".", 1)
        } else if key.eq_ignore_ascii_case("CHAIN") {
            // `chain` is an alias of `chain_id`, so both must not reach serde.
            "CHAIN_ID".to_string()
        } else {
            key.to_string()
        }
    }

    pub(crate) fn is_standalone_section<T: ?Sized + PartialEq<str>>(section: &T) -> bool {
        section == Self::PROFILE_SECTION
            || section == Self::EXTERNAL_SECTION
            || Self::STANDALONE_SECTIONS.iter().any(|s| section == *s)
    }

    /// File name of config toml file
    pub const FILE_NAME: &'static str = "foundry.toml";

    const DEFAULT_SRC: &'static str = "src";
    const DEFAULT_TEST: &'static str = "test";

    /// Initial balance before applying test network defaults.
    pub const DEFAULT_INITIAL_BALANCE: U256 =
        alloy_primitives::uint!(0xffffffffffffffffffffffff_U256);

    /// The name of the directory foundry reserves for itself under the user's home directory: `~`
    pub const FOUNDRY_DIR_NAME: &'static str = ".foundry";

    /// Default address for tx.origin
    ///
    /// `0x1804c8AB1F12E6bbf3894d4083f33e07309d1f38`
    pub const DEFAULT_SENDER: Address = address!("0x1804c8AB1F12E6bbf3894d4083f33e07309d1f38");

    /// Default salt for create2 library deployments
    pub const DEFAULT_CREATE2_LIBRARY_SALT: B256 = B256::ZERO;

    /// Default create2 deployer
    pub const DEFAULT_CREATE2_DEPLOYER: Address =
        address!("0x4e59b44847b379578588920ca78fbf26c0b4956c");

    /// The config supports relative paths and tracks the root path separately see
    /// `Config::with_root`
    ///
    /// This joins all relative paths with the current root and attempts to make them canonic
    #[must_use]
    pub fn canonic(self) -> Self {
        let root = self.root.clone();
        self.canonic_at(root)
    }

    /// Joins all relative paths with the given root so that paths that are defined as:
    ///
    /// ```toml
    /// [profile.default]
    /// src = "src"
    /// out = "./out"
    /// libs = ["lib", "/var/lib"]
    /// ```
    ///
    /// Will be made canonic with the given root:
    ///
    /// ```toml
    /// [profile.default]
    /// src = "<root>/src"
    /// out = "<root>/out"
    /// libs = ["<root>/lib", "/var/lib"]
    /// ```
    #[must_use]
    pub fn canonic_at(mut self, root: impl Into<PathBuf>) -> Self {
        let root = canonicalized(root);
        let resolve = |path: PathBuf| canonicalized(root.join(path));
        self.src = resolve(self.src);
        self.test = resolve(self.test);
        self.script = resolve(self.script);
        self.out = resolve(self.out);
        self.broadcast = resolve(self.broadcast);
        self.cache_path = resolve(self.cache_path);
        self.snapshots = resolve(self.snapshots);
        self.test_failures_file = resolve(self.test_failures_file);
        self.build_info_path = self.build_info_path.map(resolve);
        self.rpc_storage_caching.path = self.rpc_storage_caching.path.map(resolve);
        self.libs = self.libs.into_iter().map(resolve).collect();

        self.remappings = self
            .remappings
            .into_iter()
            .map(|r| relative_remapping_preserving_context_boundary(r.into(), &root))
            .collect();

        self.allow_paths = self.allow_paths.into_iter().map(resolve).collect();
        self.include_paths = self.include_paths.into_iter().map(resolve).collect();

        self.fs_permissions.join_all(&root);

        if let Some(model_checker) = &mut self.model_checker {
            model_checker.contracts = std::mem::take(&mut model_checker.contracts)
                .into_iter()
                .map(|(path, contracts)| (resolve(path.into()).display().to_string(), contracts))
                .collect();
        }

        self
    }

    /// Normalizes the evm version if a [SolcReq] is set
    pub fn normalized_evm_version(mut self) -> Self {
        self.normalize_evm_version();
        self
    }

    /// Normalizes optimizer settings.
    /// See <https://github.com/foundry-rs/foundry/issues/9665>
    pub const fn normalized_optimizer_settings(mut self) -> Self {
        self.normalize_optimizer_settings();
        self
    }

    /// Normalizes the evm version if a [SolcReq] is set to a valid version.
    pub fn normalize_evm_version(&mut self) {
        self.evm_version = self.get_normalized_evm_version();
    }

    /// Normalizes optimizer settings:
    /// - with default settings, optimizer is set to false and optimizer runs to 200
    /// - if optimizer is set and optimizer runs not specified, then optimizer runs is set to 200
    /// - enable optimizer if not explicitly set and optimizer runs set to a value greater than 0
    pub const fn normalize_optimizer_settings(&mut self) {
        match (self.optimizer, self.optimizer_runs) {
            // Default: set the optimizer to false and optimizer runs to 200.
            (None, None) => {
                self.optimizer = Some(false);
                self.optimizer_runs = Some(200);
            }
            // Set the optimizer runs to 200 if the `optimizer` config set.
            (Some(_), None) => self.optimizer_runs = Some(200),
            // Enables optimizer if the `optimizer_runs` has been set with a value greater than 0.
            (None, Some(runs)) => self.optimizer = Some(runs > 0),
            _ => {}
        }
    }

    /// Returns the normalized [EvmVersion] for the current solc version, or the configured one.
    ///
    /// Only a pinned solc version is used; a local compiler path is never executed.
    pub fn get_normalized_evm_version(&self) -> EvmVersion {
        if let Some(SolcReq::Version(version)) = &self.solc
            && let Some(evm_version) = self.evm_version.normalize_version_solc(version)
        {
            return evm_version;
        }
        self.evm_version
    }

    /// Returns a sanitized version of the Config where are paths are set correctly and potential
    /// duplicates are resolved
    ///
    /// See [`Self::canonic`]
    #[must_use]
    pub fn sanitized(self) -> Self {
        let mut config = self.canonic();

        config.sanitize_remappings();

        config.libs.sort_unstable();
        config.libs.dedup();

        config
    }

    /// Cleans up any duplicate `Remapping` and sorts them
    ///
    /// On windows this will convert any `\` in the remapping path into a `/`
    #[allow(clippy::missing_const_for_fn)]
    pub fn sanitize_remappings(&mut self) {
        #[cfg(target_os = "windows")]
        {
            // force `/` in remappings on windows
            use path_slash::PathBufExt;
            self.remappings.iter_mut().for_each(|r| {
                r.path.path = r.path.path.to_slash_lossy().into_owned().into();
            });
        }
    }

    /// Returns the directory in which dependencies should be installed
    ///
    /// Returns the first dir from `libs` that is not `node_modules` or `lib` if `libs` is empty
    pub fn install_lib_dir(&self) -> &Path {
        self.libs
            .iter()
            .find(|p| !p.ends_with("node_modules"))
            .map(|p| p.as_path())
            .unwrap_or_else(|| Path::new("lib"))
    }

    /// Returns the default config but with hardhat paths
    pub fn hardhat() -> Self {
        Self {
            src: "contracts".into(),
            out: "artifacts".into(),
            libs: vec!["node_modules".into()],
            ..Self::default()
        }
    }

    /// Extracts a basic subset of the config, used for initialisations.
    ///
    /// # Example
    ///
    /// ```rust
    /// use foundry_config::Config;
    /// let my_config = Config::with_root(".").into_basic();
    /// ```
    pub fn into_basic(self) -> BasicConfig {
        BasicConfig {
            profile: self.profile,
            src: self.src,
            out: self.out,
            libs: self.libs,
            remappings: self.remappings,
            network: self.networks.resolved_network().map(|network| network.name().to_string()),
        }
    }

    /// Updates the `foundry.toml` file for the given `root` based on the provided closure.
    ///
    /// **Note:** the closure will only be invoked if the `foundry.toml` file exists, See
    /// [Self::get_config_path()] and if the closure returns `true`.
    pub fn update_at<F>(root: &Path, f: F) -> eyre::Result<()>
    where
        F: FnOnce(&Self, &mut toml_edit::DocumentMut) -> bool,
    {
        let config = Self::load_with_root(root)?.sanitized();
        config.update(|doc| f(&config, doc))
    }

    /// Updates the `foundry.toml` file this `Config` ias based on with the provided closure.
    ///
    /// **Note:** the closure will only be invoked if the `foundry.toml` file exists, See
    /// [Self::get_config_path()] and if the closure returns `true`
    pub fn update<F>(&self, f: F) -> eyre::Result<()>
    where
        F: FnOnce(&mut toml_edit::DocumentMut) -> bool,
    {
        let file_path = self.get_config_path();
        if !file_path.exists() {
            return Ok(());
        }
        let contents = fs::read_to_string(&file_path)?;
        let mut doc = contents.parse::<toml_edit::DocumentMut>()?;
        if f(&mut doc) {
            fs::write(file_path, doc.to_string())?;
        }
        Ok(())
    }

    /// Sets the `libs` entry inside a `foundry.toml` file but only if it exists
    ///
    /// # Errors
    ///
    /// An error if the `foundry.toml` could not be parsed.
    pub fn update_libs(&self) -> eyre::Result<()> {
        self.update(|doc| {
            let profile = self.profile.as_str().as_str();
            let root = &self.root;
            let libs: toml_edit::Value = self
                .libs
                .iter()
                .map(|path| {
                    let path = path.strip_prefix(root).unwrap_or(path);
                    toml_edit::Value::from(&*path.to_string_lossy())
                })
                .collect();
            let libs = toml_edit::value(libs);
            doc[Self::PROFILE_SECTION][profile]["libs"] = libs;
            true
        })
    }

    /// Serialize the config type as a String of TOML.
    ///
    /// This serializes to a table with the name of the profile
    ///
    /// ```toml
    /// [profile.default]
    /// src = "src"
    /// out = "out"
    /// libs = ["lib"]
    /// # ...
    /// ```
    pub fn to_string_pretty(&self) -> Result<String, toml::ser::Error> {
        // serializing to value first to prevent `ValueAfterTable` errors
        let mut value = toml::Value::try_from(self)?;
        // Config map always gets serialized as a table
        let value_table = value.as_table_mut().unwrap();
        // remove standalone sections from inner table
        let standalone_sections = Self::STANDALONE_SECTIONS
            .iter()
            .filter_map(|section| {
                value_table.remove(*section).map(|value| (section.to_string(), value))
            })
            .collect::<Vec<_>>();
        // wrap inner table in [profile.<profile>]
        let mut wrapping_table = [(
            Self::PROFILE_SECTION.into(),
            toml::Value::Table([(self.profile.to_string(), value)].into_iter().collect()),
        )]
        .into_iter()
        .collect::<toml::map::Map<_, _>>();
        // insert standalone sections
        for (section, value) in standalone_sections {
            wrapping_table.insert(section, value);
        }
        // stringify
        toml::to_string_pretty(&toml::Value::Table(wrapping_table))
    }

    /// Returns the path to the `foundry.toml` of this `Config`.
    pub fn get_config_path(&self) -> PathBuf {
        self.root.join(Self::FILE_NAME)
    }
}

/// Wrapper type for [`regex::Regex`] that implements [`PartialEq`] and [`serde`] traits.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(transparent)]
pub struct RegexWrapper {
    #[serde(with = "serde_regex")]
    inner: regex::Regex,
}

impl std::ops::Deref for RegexWrapper {
    type Target = regex::Regex;

    fn deref(&self) -> &Self::Target {
        &self.inner
    }
}

impl std::cmp::PartialEq for RegexWrapper {
    fn eq(&self, other: &Self) -> bool {
        self.as_str() == other.as_str()
    }
}

impl Eq for RegexWrapper {}

impl From<RegexWrapper> for regex::Regex {
    fn from(wrapper: RegexWrapper) -> Self {
        wrapper.inner
    }
}

impl From<regex::Regex> for RegexWrapper {
    fn from(re: Regex) -> Self {
        Self { inner: re }
    }
}

mod serde_regex {
    use regex::Regex;
    use serde::{Deserialize, Deserializer, Serializer};

    pub(crate) fn serialize<S>(value: &Regex, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.serialize_str(value.as_str())
    }

    pub(crate) fn deserialize<'de, D>(deserializer: D) -> Result<Regex, D::Error>
    where
        D: Deserializer<'de>,
    {
        let s = String::deserialize(deserializer)?;
        Regex::new(&s).map_err(serde::de::Error::custom)
    }
}

/// Ser/de `globset::Glob` explicitly to handle `Option<Glob>` properly
pub(crate) mod from_opt_glob {
    use serde::{Deserialize, Deserializer, Serializer};

    pub fn serialize<S>(value: &Option<globset::Glob>, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        match value {
            Some(glob) => serializer.serialize_str(glob.glob()),
            None => serializer.serialize_none(),
        }
    }

    pub fn deserialize<'de, D>(deserializer: D) -> Result<Option<globset::Glob>, D::Error>
    where
        D: Deserializer<'de>,
    {
        Option::<String>::deserialize(deserializer)?
            .map(|s| globset::Glob::new(&s).map_err(serde::de::Error::custom))
            .transpose()
    }
}

impl Default for Config {
    fn default() -> Self {
        Self {
            profile: Self::DEFAULT_PROFILE,
            profiles: vec![Self::DEFAULT_PROFILE],
            fs_permissions: FsPermissions::new([PathPermission::read("out")]),
            isolate: true,
            root: root_default(),
            extends: None,
            src: Self::DEFAULT_SRC.into(),
            test: Self::DEFAULT_TEST.into(),
            script: "script".into(),
            out: "out".into(),
            libs: vec!["lib".into()],
            cache: true,
            dynamic_test_linking: true,
            allow_linked_libraries: true,
            cache_path: "cache".into(),
            broadcast: "broadcast".into(),
            snapshots: "snapshots".into(),
            gas_snapshot_check: false,
            gas_snapshot_emit: true,
            allow_paths: vec![],
            include_paths: vec![],
            force: false,
            evm_version: EvmVersion::Osaka,
            hardfork: None,
            gas_reports: vec!["*".to_string()],
            gas_reports_ignore: vec![],
            gas_reports_include_tests: false,
            solc: None,
            vyper: Default::default(),
            external_compilers: Default::default(),
            auto_detect_solc: true,
            offline: false,
            optimizer: None,
            optimizer_runs: None,
            optimizer_details: None,
            model_checker: None,
            extra_output: Default::default(),
            extra_output_files: Default::default(),
            names: false,
            sizes: false,
            test_pattern: None,
            test_pattern_inverse: None,
            contract_pattern: None,
            contract_pattern_inverse: None,
            path_pattern: None,
            path_pattern_inverse: None,
            coverage_pattern_inverse: None,
            test_failures_file: "cache/test-failures".into(),
            mutation_dir: "cache/mutation".into(),
            threads: None,
            show_progress: false,
            fuzz: FuzzConfig::new("cache/fuzz".into()),
            invariant: InvariantConfig::new("cache/invariant".into()),
            symbolic: SymbolicConfig::default(),
            coverage: CoverageConfig::default(),
            mutation: MutationConfig::default(),
            tracing: TracingConfig::default(),
            always_use_create_2_factory: false,
            eip1559_fee_estimate: Eip1559FeeEstimatePreset::default(),
            ffi: false,
            live_logs: false,
            allow_internal_expect_revert: false,
            prompt_timeout: 120,
            sender: Self::DEFAULT_SENDER,
            tx_origin: Self::DEFAULT_SENDER,
            initial_balance: Self::DEFAULT_INITIAL_BALANCE,
            deny_tempo_native_value: false,
            block_number: U256::ONE,
            fork_block_number: None,
            fork_state_by_number: false,
            chain: None,
            gas_limit: (1u64 << 30).into(), // ~1B
            code_size_limit: None,
            gas_price: None,
            block_base_fee_per_gas: 0,
            block_coinbase: Address::ZERO,
            block_timestamp: U256::ONE,
            block_difficulty: 0,
            block_prevrandao: Default::default(),
            block_gas_limit: None,
            disable_block_gas_limit: false,
            enable_tx_gas_limit: false,
            memory_limit: 1 << 27, // 2**27 = 128MiB = 134_217_728 bytes
            eth_rpc_url: None,
            eth_rpc_accept_invalid_certs: false,
            eth_rpc_no_proxy: false,
            eth_rpc_jwt: None,
            eth_rpc_timeout: None,
            eth_rpc_headers: None,
            eth_rpc_curl: false,
            etherscan_api_key: None,
            verbosity: 0,
            remappings: vec![],
            auto_detect_remappings: true,
            libraries: vec![],
            ignored_error_codes: vec![
                SolidityErrorCode::SpdxLicenseNotProvided,
                SolidityErrorCode::ContractExceeds24576Bytes,
                SolidityErrorCode::ContractInitCodeSizeExceeds49152Bytes,
                SolidityErrorCode::TransientStorageUsed,
                SolidityErrorCode::TransferDeprecated,
                SolidityErrorCode::NatspecMemorySafeAssemblyDeprecated,
                SolidityErrorCode::ContractExceeds65536Bytes,
                SolidityErrorCode::ContractInitCodeSizeExceeds131072Bytes,
            ],
            ignored_error_codes_from: vec![],
            ignored_file_paths: vec![],
            deny: DenyLevel::Never,
            deny_warnings: false,
            via_ir: false,
            via_ssa_cfg: false,
            experimental: false,
            ast: false,
            rpc_storage_caching: Default::default(),
            rpc_endpoints: Default::default(),
            etherscan: Default::default(),
            no_storage_caching: false,
            no_fork_bal: false,
            fork_prefetch: false,
            no_rpc_rate_limit: false,
            use_literal_content: false,
            bytecode_hash: BytecodeHash::Ipfs,
            cbor_metadata: true,
            revert_strings: None,
            sparse_mode: false,
            build_info: false,
            build_info_path: None,
            build_info_without_ast: false,
            fmt: Default::default(),
            lint: Default::default(),
            doc: Default::default(),
            bind_json: Default::default(),
            labels: Default::default(),
            unchecked_cheatcode_artifacts: false,
            decode_external_storage: false,
            create2_library_salt: Self::DEFAULT_CREATE2_LIBRARY_SALT,
            create2_deployer: Self::DEFAULT_CREATE2_DEPLOYER,
            skip: vec![],
            dependencies: Default::default(),
            soldeer: Default::default(),
            assertions_revert: true,
            legacy_assertions: false,
            warnings: vec![],
            extra_args: vec![],
            networks: Default::default(),
            transaction_timeout: 120,
            additional_compiler_profiles: Default::default(),
            restrict_inline_config: false,
            compilation_restrictions: Default::default(),
            script_execution_protection: true,
            _non_exhaustive: (),
        }
    }
}

/// Wrapper for the config's `gas_limit` value necessary because toml-rs can't handle larger number
/// because integers are stored signed: <https://github.com/alexcrichton/toml-rs/issues/256>
///
/// Due to this limitation this type will be serialized/deserialized as String if it's larger than
/// `i64`
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize)]
pub struct GasLimit(#[serde(deserialize_with = "crate::deserialize_u64_or_max")] pub u64);

impl From<u64> for GasLimit {
    fn from(gas: u64) -> Self {
        Self(gas)
    }
}

impl From<GasLimit> for u64 {
    fn from(gas: GasLimit) -> Self {
        gas.0
    }
}

impl Serialize for GasLimit {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        if self.0 == u64::MAX {
            serializer.serialize_str("max")
        } else if self.0 > i64::MAX as u64 {
            serializer.collect_str(&self.0)
        } else {
            serializer.serialize_u64(self.0)
        }
    }
}

/// A subset of the foundry `Config`
/// used to initialize a `foundry.toml` file
///
/// # Example
///
/// ```rust
/// use foundry_config::{BasicConfig, Config};
/// use serde::Deserialize;
///
/// let my_config = Config::figment().extract::<BasicConfig>();
/// ```
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BasicConfig {
    /// the profile tag: `[profile.default]`
    #[serde(skip)]
    pub profile: Profile,
    /// path of the source contracts dir, like `src` or `contracts`
    pub src: PathBuf,
    /// path to where artifacts shut be written to
    pub out: PathBuf,
    /// all library folders to include, `lib`, `node_modules`
    pub libs: Vec<PathBuf>,
    /// `Remappings` to use for this repo
    #[serde(
        default,
        skip_serializing_if = "Vec::is_empty",
        serialize_with = "remappings_serde::serialize"
    )]
    pub remappings: Vec<RelativeRemapping>,
    /// The explicitly selected network (e.g. `"ethereum"`, `"monad"`, or `"tempo"`).
    #[serde(skip)]
    pub network: Option<String>,
}

impl BasicConfig {
    /// Serialize the config as a String of TOML.
    ///
    /// This serializes to a table with the name of the profile
    pub fn to_string_pretty(&self) -> Result<String, toml::ser::Error> {
        let mut profile_body = toml::Value::try_from(self)?;
        if let Some(ref network) = self.network
            && let toml::Value::Table(ref mut table) = profile_body
        {
            table.insert("network".to_string(), toml::Value::String(network.clone()));
        }

        let mut profile_section = toml::value::Table::new();
        profile_section.insert(self.profile.to_string(), profile_body);

        let mut document = toml::value::Table::new();
        document.insert("profile".to_string(), toml::Value::Table(profile_section));

        if self.network.as_deref() == Some("tempo") {
            let mut endpoints = toml::value::Table::new();
            endpoints.insert(
                "tempo".to_string(),
                toml::Value::String(crate::endpoints::TEMPO_RPC_URL.to_string()),
            );
            endpoints.insert(
                "moderato".to_string(),
                toml::Value::String(crate::endpoints::MODERATO_RPC_URL.to_string()),
            );
            document.insert("rpc_endpoints".to_string(), toml::Value::Table(endpoints));
        }

        let mut body = toml::to_string_pretty(&toml::Value::Table(document))?;
        body.push_str(
            "\n# See more config options https://github.com/foundry-rs/foundry/blob/master/crates/config/README.md#all-options\n",
        );
        Ok(body)
    }
}

mod remappings_serde {
    use foundry_compilers::artifacts::remappings::RelativeRemapping;
    use serde::{Serialize, Serializer};

    #[cfg(windows)]
    use path_slash::PathExt as _;
    #[cfg(windows)]
    use std::path::Path;

    #[cfg(windows)]
    fn slash_context(context: &str) -> String {
        let has_trailing_separator =
            context.as_bytes().last().is_some_and(|c| *c == b'/' || *c == b'\\');
        let mut context = Path::new(context).to_slash_lossy().into_owned();
        if has_trailing_separator && !context.ends_with('/') {
            context.push('/');
        }
        context
    }

    pub fn serialize<S>(remappings: &[RelativeRemapping], serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        remappings
            .iter()
            .map(|remapping| {
                let Some(context) = &remapping.context else { return remapping.to_string() };
                let mut remapping = remapping.clone();
                remapping.context = None;
                #[cfg(windows)]
                let context = slash_context(context);
                #[cfg(not(windows))]
                let context = context.as_str();
                format!("{context}:{remapping}")
            })
            .collect::<Vec<_>>()
            .serialize(serializer)
    }
}

pub(crate) mod from_str_lowercase {
    use serde::{Deserialize, Deserializer, Serializer};
    use std::str::FromStr;

    pub fn serialize<T, S>(value: &T, serializer: S) -> Result<S::Ok, S::Error>
    where
        T: std::fmt::Display,
        S: Serializer,
    {
        serializer.collect_str(&value.to_string().to_lowercase())
    }

    pub fn deserialize<'de, T, D>(deserializer: D) -> Result<T, D::Error>
    where
        D: Deserializer<'de>,
        T: FromStr,
        T::Err: std::fmt::Display,
    {
        String::deserialize(deserializer)?.to_lowercase().parse().map_err(serde::de::Error::custom)
    }
}

fn root_default() -> PathBuf {
    ".".into()
}

#[cfg(test)]
mod tests;
