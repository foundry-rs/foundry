//! # foundry-config
//!
//! Foundry configuration.

#![cfg_attr(not(test), warn(unused_crate_dependencies))]
#![cfg_attr(docsrs, feature(doc_cfg))]

#[macro_use]
extern crate tracing;

use crate::{
    cache::StorageCachingConfig,
    etherscan::{EtherscanEnvProvider, FoundryEtherscanEnvProvider},
};
use alloy_primitives::{Address, B256, U256, address, map::AddressHashMap};
use eyre::{ContextCompat, WrapErr};
use figment::{
    Error, Figment, Metadata, Profile, Provider,
    providers::{Env, Format, Serialized, Toml},
    value::{Dict, Map, Value},
};
use filter::GlobMatcher;
use foundry_compilers::{
    ArtifactOutput, ConfigurableArtifacts, Graph, Project, ProjectBuilder, ProjectPathsConfig,
    RestrictionsWithVersion, SVM_BUILD, VyperLanguage,
    artifacts::{
        BytecodeHash, Contract, DebuggingSettings, EvmVersion, Libraries, ModelCheckerSettings,
        ModelCheckerTarget, Optimizer, OptimizerDetails, RevertStrings, Settings, SettingsMetadata,
        Severity,
        output_selection::{
            BytecodeOutputSelection, ContractOutputSelection, DeployedBytecodeOutputSelection,
            EvmOutputSelection, OutputSelection,
        },
        remappings::{RelativeRemapping, Remapping},
        serde_helpers,
    },
    cache::SOLIDITY_FILES_CACHE_FILENAME,
    compilers::{
        Compiler,
        multi::{MultiCompiler, MultiCompilerSettings},
        solc::{Solc, SolcCompiler},
        vyper::{Vyper, VyperSettings},
    },
    error::SolcError,
    multi::{MultiCompilerLanguage, MultiCompilerParser, MultiCompilerRestrictions},
    solc::{CliSettings, SolcLanguage, SolcSettings},
    utils::canonicalize,
};
use regex::Regex;
use semver::{BuildMetadata, Version, VersionReq};
use serde::{Deserialize, Deserializer, Serialize, Serializer, de};
use std::{
    borrow::Cow,
    collections::{BTreeMap, HashSet},
    fs, io,
    path::{Component, Path, PathBuf},
    str::FromStr,
};

#[cfg(windows)]
use path_slash::PathBufExt as _;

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
use cache::{Cache, ChainCache};

pub mod fmt;
pub use fmt::FormatterConfig;

pub mod lint;
pub use lint::{LinterConfig, Severity as LintSeverity};

pub mod fs_permissions;
use fs_permissions::PathPermission;

pub use fs_permissions::FsPermissions;

pub mod error;
use error::ExtractConfigError;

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
use providers::*;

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

#[cfg(test)]
mod reference;
use extend::Extends;
use foundry_evm_networks::NetworkConfigs;

pub use semver;

#[cfg(not(test))]
static SELECTED_PROFILE: std::sync::OnceLock<Profile> = std::sync::OnceLock::new();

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
    /// that deploys it.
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
    /// namespaces are `ethereum` (`eth`), `optimism` (`op`), `base`, `tempo` (`t`) and `monad`
    /// (`m`); the non-Ethereum namespaces other than `tempo` are only available in builds compiled
    /// with the matching network feature.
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
    /// a `:` or with an invalid header name is an error. The headers also apply to forks. Where an
    /// `rpc_endpoints` entry's `auth` applies, it replaces their `Authorization` header. The
    /// `cast` flag `--rpc-headers` (or the `ETH_RPC_HEADERS` environment variable, with
    /// comma-separated entries) overrides it.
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
    /// Forge sets it on the test contract before deployment, so it is available in the
    /// constructor, and then resets the test `sender` and Forge's internal caller and library
    /// deployer accounts to it. Write it as a decimal or hexadecimal string, such as
    /// `"0xffffffffffffffffffffffff"`; TOML integers are rejected. The `--initial-balance` flag
    /// overrides it.
    #[serde(deserialize_with = "crate::deserialize_u256")]
    pub initial_balance: U256,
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
    ///   created by cheatcodes, to `chisel` forks, to `cast` and `forge verify-bytecode` requests,
    ///   and when `forge script` forks, simulates on, or broadcasts to the entry's endpoint, in
    ///   place of any `Authorization` header from `eth_rpc_headers` or `eth_rpc_jwt`.
    /// - `retries`: number of retries for forks created by cheatcodes, overriding
    ///   `--fork-retries`, and for the `cast`, `forge script` and `forge verify-bytecode` requests
    ///   that `auth` applies to.
    /// - `retry_backoff`: initial retry backoff in milliseconds for forks created by cheatcodes,
    ///   overriding `--fork-retry-backoff`, and for the `cast`, `forge script` and `forge
    ///   verify-bytecode` requests that `auth` applies to.
    /// - `compute_units_per_second`: assumed compute units per second for forks created by
    ///   cheatcodes, `cast`, `forge script` and `forge verify-bytecode`, used only when the run
    ///   sets none.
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
    ///   `>=0.8.11` or `>=0.8.11 <0.9.0`; bare versions such as `0.8.11` are rejected.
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

/// The compiler outputs that internal call decoding reads: the `functionDebugData` of the creation
/// and the runtime code.
pub const INTERNAL_CALL_OUTPUT: [ContractOutputSelection; 2] = [
    ContractOutputSelection::Evm(EvmOutputSelection::ByteCode(
        BytecodeOutputSelection::FunctionDebugData,
    )),
    ContractOutputSelection::Evm(EvmOutputSelection::DeployedByteCode(
        DeployedBytecodeOutputSelection::FunctionDebugData,
    )),
];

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
    pub(crate) const FOUNDRY_ENV_IGNORED: &'static [&'static str] =
        &["PROFILE", "REMAPPINGS", "LIBRARIES", "FFI", "FS_PERMISSIONS", "ENV_FILE"];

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

    /// Loads the `Config` from the current directory.
    ///
    /// See [`figment`](Self::figment) for more details.
    pub fn load() -> Result<Self, ExtractConfigError> {
        Self::from_provider(Self::figment())
    }

    /// Loads the `Config` with the given `providers` preset.
    ///
    /// See [`figment`](Self::figment) for more details.
    pub fn load_with_providers(providers: FigmentProviders) -> Result<Self, ExtractConfigError> {
        Self::from_provider(Self::default().to_figment(providers))
    }

    /// Loads the `Config` from the given root directory.
    ///
    /// See [`figment_with_root`](Self::figment_with_root) for more details.
    #[track_caller]
    pub fn load_with_root(root: impl AsRef<Path>) -> Result<Self, ExtractConfigError> {
        Self::from_provider(Self::figment_with_root(root.as_ref()))
    }

    /// Loads the configuration of the dependency at the given root directory, allowing profile
    /// fallback.
    ///
    /// Environment variables other than `FOUNDRY_PROFILE`, including `FOUNDRY_CONFIG`, do not
    /// apply; see [`FigmentProviders::Dependency`]. Unlike
    /// [`load_with_root`](Self::load_with_root), if the selected profile (via
    /// `FOUNDRY_PROFILE`) does not exist in the config, this falls back to the default profile
    /// instead of returning an error, since dependencies may not define all profiles the main
    /// project uses.
    #[track_caller]
    pub fn load_dependency_with_root(root: impl AsRef<Path>) -> Result<Self, ExtractConfigError> {
        let figment = Self::with_root(root.as_ref()).to_figment(FigmentProviders::Dependency);
        Self::from_figment_fallback(figment)
    }

    /// Attempts to extract a `Config` from `provider`, returning the result.
    ///
    /// # Example
    ///
    /// ```rust
    /// use figment::providers::{Env, Format, Toml};
    /// use foundry_config::Config;
    ///
    /// // Use foundry's default `Figment`, but allow values from `other.toml`
    /// // to supersede its values.
    /// let figment = Config::figment().merge(Toml::file("other.toml").nested());
    ///
    /// let config = Config::from_provider(figment);
    /// ```
    #[doc(alias = "try_from")]
    pub fn from_provider<T: Provider>(provider: T) -> Result<Self, ExtractConfigError> {
        trace!("load config with provider: {:?}", provider.metadata());
        Self::from_figment(Figment::from(provider.legacy_labels()))
    }

    /// Applies an inline provider on top of the current config without reloading external
    /// providers such as `foundry.toml`, env vars, or remappings.
    pub fn merge_inline_provider<T: Provider>(&self, provider: T) -> Result<Self, Error> {
        self.merge_inline_figment(Figment::from(provider.legacy_labels()))
    }

    fn merge_inline_figment(&self, provider: Figment) -> Result<Self, Error> {
        let provider = provider.select(self.profile.clone());
        let invariant_corpus_random_sequence_weight_configured =
            self.invariant.corpus_random_sequence_weight_configured
                || provider.contains("invariant.corpus_random_sequence_weight")
                || provider
                    .extract_inner::<bool>("invariant.corpus_random_sequence_weight_configured")
                    .unwrap_or(false);
        let invariant_workers_configured = self.invariant.workers_configured
            || provider.contains("invariant.workers")
            || provider.extract_inner::<bool>("invariant.workers_configured").unwrap_or(false)
            || provider.extract_inner::<InvariantWorkers>("invariant.workers").is_ok();
        let figment = self.to_figment(FigmentProviders::None).merge(provider);
        let mut config = figment.extract::<Self>()?;
        config.profile = self.profile.clone();
        config.profiles = self.profiles.clone();
        // The project root anchors `fs_permissions` and the `foundry.toml` write guard, so inline
        // config must not be able to move it.
        config.root = self.root.clone();
        config.invariant.corpus_random_sequence_weight_configured =
            invariant_corpus_random_sequence_weight_configured;
        config.invariant.workers_configured = invariant_workers_configured;
        config.restrict_inline_config = self.restrict_inline_config;
        config.normalize_hardfork_settings()?;
        if self.restrict_inline_config
            && let Some(change) = self.restricted_inline_change(&config)
        {
            return Err(Error::from(format!("inline config cannot {change} in generated tests")));
        }

        Ok(config)
    }

    /// Returns what a restricted inline config changed that it must not: a raised bound on the work
    /// of a test, or any setting outside a few that only steer the fuzzer and invariant runs. An
    /// allowlist, so a new setting, such as a path that Forge writes to, stays fixed.
    fn restricted_inline_change(&self, inline: &Self) -> Option<String> {
        let (fuzz, invariant) = (&inline.fuzz, &inline.invariant);
        // The fuzzer takes no limit on rejects for zero.
        let rejects = |rejects: u32| if rejects == 0 { u32::MAX } else { rejects };
        let caps_raised = |base: &FuzzDictionaryConfig, inline: &FuzzDictionaryConfig| {
            inline.max_fuzz_dictionary_addresses > base.max_fuzz_dictionary_addresses
                || inline.max_fuzz_dictionary_values > base.max_fuzz_dictionary_values
                || inline.max_fuzz_dictionary_literals > base.max_fuzz_dictionary_literals
        };
        let raised = [
            ("fuzz.runs", fuzz.runs > self.fuzz.runs),
            (
                "fuzz.max_test_rejects",
                rejects(fuzz.max_test_rejects) > rejects(self.fuzz.max_test_rejects),
            ),
            ("fuzz.dictionary", caps_raised(&self.fuzz.dictionary, &fuzz.dictionary)),
            (
                "invariant.dictionary",
                caps_raised(&self.invariant.dictionary, &invariant.dictionary),
            ),
            ("invariant.runs", invariant.runs > self.invariant.runs),
            ("invariant.depth", invariant.depth > self.invariant.depth),
            ("invariant.min_depth", invariant.min_depth > self.invariant.min_depth),
            (
                "invariant.shrink_run_limit",
                invariant.shrink_run_limit > self.invariant.shrink_run_limit,
            ),
            (
                "invariant.max_assume_rejects",
                invariant.max_assume_rejects > self.invariant.max_assume_rejects,
            ),
        ];
        if let Some((key, _)) = raised.into_iter().find(|(_, raised)| *raised) {
            return Some(format!("raise `{key}`"));
        }
        let mut allowed = inline.clone();
        allowed.fuzz.runs = self.fuzz.runs;
        allowed.fuzz.max_test_rejects = self.fuzz.max_test_rejects;
        allowed.fuzz.dictionary = self.fuzz.dictionary;
        allowed.fuzz.show_logs = self.fuzz.show_logs;
        allowed.invariant.runs = self.invariant.runs;
        allowed.invariant.depth = self.invariant.depth;
        allowed.invariant.min_depth = self.invariant.min_depth;
        allowed.invariant.depth_mode = self.invariant.depth_mode;
        allowed.invariant.shrink_run_limit = self.invariant.shrink_run_limit;
        allowed.invariant.max_assume_rejects = self.invariant.max_assume_rejects;
        allowed.invariant.call_override = self.invariant.call_override;
        allowed.invariant.dictionary = self.invariant.dictionary;
        allowed.invariant.max_time_delay = self.invariant.max_time_delay;
        allowed.invariant.max_block_delay = self.invariant.max_block_delay;
        allowed.invariant.check_interval = self.invariant.check_interval;
        allowed.invariant.call_gas_limit = self.invariant.call_gas_limit;
        allowed.invariant.max_gas_price = self.invariant.max_gas_price;
        allowed.invariant.gas_starvation_weight = self.invariant.gas_starvation_weight;
        allowed.invariant.show_metrics = self.invariant.show_metrics;
        allowed.invariant.show_solidity = self.invariant.show_solidity;
        allowed.allow_internal_expect_revert = self.allow_internal_expect_revert;
        fn changed_key(base: &serde_json::Value, other: &serde_json::Value) -> Option<String> {
            match (base, other) {
                (serde_json::Value::Object(base), serde_json::Value::Object(other)) => {
                    base.keys().chain(other.keys()).find_map(|key| {
                        let null = serde_json::Value::Null;
                        let (a, b) =
                            (base.get(key).unwrap_or(&null), other.get(key).unwrap_or(&null));
                        changed_key(a, b).map(|rest| {
                            if rest.is_empty() { key.clone() } else { format!("{key}.{rest}") }
                        })
                    })
                }
                _ => (base != other).then(String::new),
            }
        }
        let (Ok(base), Ok(allowed)) = (serde_json::to_value(self), serde_json::to_value(&allowed))
        else {
            return Some("change settings that do not serialize".to_string());
        };
        Some(format!("change `{}`", changed_key(&base, &allowed)?))
    }

    #[doc(hidden)]
    #[deprecated(note = "use `Config::from_provider` instead")]
    pub fn try_from<T: Provider>(provider: T) -> Result<Self, ExtractConfigError> {
        Self::from_provider(provider)
    }

    fn from_figment(figment: Figment) -> Result<Self, ExtractConfigError> {
        Self::from_figment_inner(figment, true)
    }

    /// Same as `from_figment` but allows unknown profiles, falling back to default profile.
    /// Used when loading nested lib configs that may not define all profiles.
    fn from_figment_fallback(figment: Figment) -> Result<Self, ExtractConfigError> {
        Self::from_figment_inner(figment, false)
    }

    fn from_figment_inner(
        figment: Figment,
        strict_profile: bool,
    ) -> Result<Self, ExtractConfigError> {
        let invariant_corpus_random_sequence_weight_configured = figment
            .extract_inner::<bool>("invariant.corpus_random_sequence_weight_configured")
            .unwrap_or_else(|_| {
                figment_value_is_configured(&figment, "invariant.corpus_random_sequence_weight")
            });
        let invariant_workers_configured = figment
            .extract_inner::<bool>("invariant.workers_configured")
            .unwrap_or_else(|_| figment_value_is_configured(&figment, "invariant.workers"));
        let mut config = figment.extract::<Self>().map_err(ExtractConfigError::new)?;
        config.invariant.corpus_random_sequence_weight_configured =
            invariant_corpus_random_sequence_weight_configured;
        config.invariant.workers_configured = invariant_workers_configured;
        let selected_profile = figment.profile().clone();

        // The `"profile"` profile contains all the profiles as keys.
        fn add_profile(profiles: &mut Vec<Profile>, profile: &Profile) {
            if !profiles.contains(profile) {
                profiles.push(profile.clone());
            }
        }
        let figment = figment.select(Self::PROFILE_SECTION);
        if let Ok(data) = figment.data()
            && let Some(profiles) = data.get(&Profile::new(Self::PROFILE_SECTION))
        {
            for profile in profiles.keys() {
                add_profile(&mut config.profiles, &Profile::new(profile));
            }
        }
        add_profile(&mut config.profiles, &Self::DEFAULT_PROFILE);

        // Check if the selected profile exists.
        if config.profiles.contains(&selected_profile) {
            config.profile = selected_profile;
        } else {
            // Fall back to the default profile. In strict mode (top-level loads), emit a warning
            // so users are informed when an unknown profile (e.g. via `FOUNDRY_PROFILE`) is
            // selected; the silent fallback is reserved for nested lib configs.
            if strict_profile {
                config
                    .warnings
                    .push(Warning::UnknownProfile { profile: selected_profile.to_string() });
            }
            config.profile = Self::DEFAULT_PROFILE;
        }

        config.normalize_optimizer_settings();
        config.normalize_hardfork_settings().map_err(ExtractConfigError::new)?;

        // Validate optimizer_runs does not exceed u32::MAX (Solidity compiler limit)
        if let Some(runs) = config.optimizer_runs
            && runs > u32::MAX as usize
        {
            return Err(ExtractConfigError::new(Error::from(format!(
                "`optimizer_runs` value {} exceeds maximum allowed value of {}",
                runs,
                u32::MAX
            ))));
        }

        Ok(config)
    }

    fn normalize_hardfork_settings(&mut self) -> Result<(), Error> {
        self.networks.validate()?;
        let Some(hardfork) = self.hardfork else { return Ok(()) };
        self.networks = self.networks.normalize_for_hardfork(hardfork)?;
        Ok(())
    }

    fn uses_default_src(&self) -> bool {
        self.src == Path::new(Self::DEFAULT_SRC)
    }

    /// Returns the populated [Figment] using the requested [FigmentProviders] preset.
    ///
    /// This will merge various providers, such as env,toml,remappings into the figment if
    /// requested.
    pub fn to_figment(&self, providers: FigmentProviders) -> Figment {
        // Note that `Figment::from` here is a method on `Figment` rather than the `From` impl below

        if providers.is_none() {
            return Figment::from(self);
        }

        let root = self.root.as_path();
        let profile = Self::selected_profile();
        let figment = Figment::default()
            .merge(DappHardhatDirProvider { root, detect_src: self.uses_default_src() });
        let mut figment = self.merge_toml_files(figment, &profile, !providers.is_dependency());

        // merge environment variables
        if !providers.is_dependency() {
            figment = figment
                .merge(
                    Env::prefixed("DAPP_")
                        .ignore(Self::DAPP_ENV_IGNORED)
                        .ignore_empty(true)
                        .global()
                        .legacy_labels(),
                )
                .merge(
                    Env::prefixed("DAPP_TEST_")
                        .ignore(Self::DAPP_TEST_ENV_IGNORED)
                        .ignore_empty(true)
                        .global()
                        .legacy_labels(),
                )
                .merge(DappEnvCompatProvider)
                .merge(EtherscanEnvProvider::default())
                .merge(
                    Env::prefixed("FOUNDRY_")
                        .ignore(Self::FOUNDRY_ENV_IGNORED)
                        .ignore_empty(true)
                        // `FOUNDRY_CHAIN` is an alias, so `FOUNDRY_CHAIN_ID` takes precedence.
                        .filter(|key| {
                            // `FoundryEtherscanEnvProvider` routes this one by its value.
                            key != "ETHERSCAN_API_KEY"
                                && (key != "CHAIN"
                                    || Env::var("FOUNDRY_CHAIN_ID")
                                        .is_none_or(|value| value.is_empty()))
                        })
                        .map(|key| Self::foundry_env_key(key.as_str()).into())
                        .global()
                        .legacy_labels(),
                )
                .merge(FoundryEtherscanEnvProvider)
                .select(profile.clone());
        }

        // only resolve remappings if all providers are requested
        if providers.is_all() {
            // we try to merge remappings after we've merged all other providers, this prevents
            // redundant fs lookups to determine the default remappings that are eventually updated
            // by other providers, like the toml file
            let remappings = RemappingsProvider {
                auto_detect_remappings: figment
                    .extract_inner::<bool>("auto_detect_remappings")
                    .unwrap_or(true),
                lib_paths: figment
                    .extract_inner::<Vec<PathBuf>>("libs")
                    .map(Cow::Owned)
                    .unwrap_or_else(|_| Cow::Borrowed(&self.libs)),
                root,
                remappings: figment.extract_inner::<Vec<Remapping>>("remappings"),
                project_paths: [("src", &self.src), ("test", &self.test), ("script", &self.script)]
                    .into_iter()
                    .map(|(key, default)| {
                        figment.extract_inner::<PathBuf>(key).unwrap_or_else(|_| default.clone())
                    })
                    .collect(),
                include_paths: figment
                    .extract_inner::<Vec<PathBuf>>("include_paths")
                    .unwrap_or_else(|_| self.include_paths.clone()),
                warnings: match figment.extract_inner::<Vec<Warning>>("__warnings") {
                    Err(error) if error.missing() => Ok(Vec::new()),
                    warnings => warnings,
                },
            };
            figment = figment.merge(remappings);
        }

        let invariant_corpus_random_sequence_weight_configured = self
            .invariant
            .corpus_random_sequence_weight_configured
            || figment
                .extract_inner::<bool>("invariant.corpus_random_sequence_weight_configured")
                .unwrap_or_else(|_| {
                    figment_value_is_configured(&figment, "invariant.corpus_random_sequence_weight")
                });
        let invariant_workers_configured = self.invariant.workers_configured
            || figment.extract_inner::<bool>("invariant.workers_configured").unwrap_or_else(|_| {
                figment.extract_inner::<InvariantWorkers>("invariant.workers").is_ok()
            });

        // normalize defaults
        figment = self.normalize_defaults(figment);
        if invariant_corpus_random_sequence_weight_configured {
            figment = figment.merge(("invariant.corpus_random_sequence_weight_configured", true));
        }
        if invariant_workers_configured {
            figment = figment.merge(("invariant.workers_configured", true));
        }

        Figment::from(self).merge(figment).select(profile)
    }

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
        let root = canonic(root);

        fn p(root: &Path, rem: &Path) -> PathBuf {
            canonic(root.join(rem))
        }

        self.src = p(&root, &self.src);
        self.test = p(&root, &self.test);
        self.script = p(&root, &self.script);
        self.out = p(&root, &self.out);
        self.broadcast = p(&root, &self.broadcast);
        self.cache_path = p(&root, &self.cache_path);
        self.snapshots = p(&root, &self.snapshots);
        self.test_failures_file = p(&root, &self.test_failures_file);

        if let Some(build_info_path) = self.build_info_path {
            self.build_info_path = Some(p(&root, &build_info_path));
        }
        if let Some(path) = self.rpc_storage_caching.path {
            self.rpc_storage_caching.path = Some(p(&root, &path));
        }

        self.libs = self.libs.into_iter().map(|lib| p(&root, &lib)).collect();

        self.remappings = self
            .remappings
            .into_iter()
            .map(|r| relative_remapping_preserving_context_boundary(r.into(), &root))
            .collect();

        self.allow_paths = self.allow_paths.into_iter().map(|allow| p(&root, &allow)).collect();

        self.include_paths = self.include_paths.into_iter().map(|allow| p(&root, &allow)).collect();

        self.fs_permissions.join_all(&root);

        if let Some(model_checker) = &mut self.model_checker {
            model_checker.contracts = std::mem::take(&mut model_checker.contracts)
                .into_iter()
                .map(|(path, contracts)| {
                    (format!("{}", p(&root, path.as_ref()).display()), contracts)
                })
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

    /// Serves as the entrypoint for obtaining the project.
    ///
    /// Returns the `Project` configured with all `solc` and path related values.
    ///
    /// *Note*: this also _cleans_ [`Project::cleanup`] the workspace if `force` is set to true.
    ///
    /// # Example
    ///
    /// ```
    /// use foundry_config::Config;
    /// let config = Config::load_with_root(".")?.sanitized();
    /// let project = config.project()?;
    /// # Ok::<_, eyre::Error>(())
    /// ```
    pub fn project(&self) -> Result<Project<MultiCompiler>, SolcError> {
        self.create_project(self.cache, false)
    }

    /// Same as [`Self::project()`] but sets configures the project to not emit artifacts and ignore
    /// cache.
    pub fn ephemeral_project(&self) -> Result<Project<MultiCompiler>, SolcError> {
        self.create_project(false, true)
    }

    /// A cached, in-memory project that does not request any artifacts.
    ///
    /// Use this when you just want the source graph or the Solar compiler context.
    pub fn solar_project(&self) -> Result<Project<MultiCompiler>, SolcError> {
        let ui_testing = std::env::var_os("FOUNDRY_LINT_UI_TESTING").is_some();
        let mut project = self.create_project(self.cache && !ui_testing, false)?;
        project.update_output_selection(|selection| {
            // We have to request something to populate `contracts` in the output and thus
            // artifacts.
            *selection = OutputSelection::common_output_selection(["abi".into()]);
        });
        Ok(project)
    }

    /// Builds mapping with additional settings profiles.
    fn additional_settings(
        &self,
        base: &MultiCompilerSettings,
    ) -> BTreeMap<String, MultiCompilerSettings> {
        let mut map = BTreeMap::new();

        for profile in &self.additional_compiler_profiles {
            let mut settings = base.clone();
            profile.apply(&mut settings);
            map.insert(profile.name.clone(), settings);
        }

        map
    }

    /// Resolves globs and builds a mapping from individual source files to their restrictions
    #[expect(clippy::disallowed_macros)]
    fn restrictions(
        &self,
        paths: &ProjectPathsConfig,
    ) -> Result<BTreeMap<PathBuf, RestrictionsWithVersion<MultiCompilerRestrictions>>, SolcError>
    {
        let mut map: BTreeMap<PathBuf, RestrictionsWithVersion<MultiCompilerRestrictions>> =
            BTreeMap::new();
        if self.compilation_restrictions.is_empty() {
            return Ok(BTreeMap::new());
        }

        let graph = Graph::<MultiCompilerParser>::resolve(paths)?;
        let (sources, _) = graph.into_sources();

        for res in &self.compilation_restrictions {
            let compiler = res.compiler.as_ref().map(restriction_build).transpose()?;
            // A version names the solc release with exactly that version.
            let exact = match &res.compiler {
                Some(SolcReq::Version(version)) => {
                    Some(VersionReq::parse(&format!("={version}")).map_err(SolcError::msg)?)
                }
                _ => None,
            };
            for source in
                sources.keys().filter(|path| res.paths.is_match_with_root(path, &paths.root))
            {
                let mut res: RestrictionsWithVersion<_> =
                    res.clone().try_into().map_err(SolcError::msg)?;
                res.compiler.clone_from(&compiler);
                if let Some(exact) = &exact {
                    res.version
                        .get_or_insert_default()
                        .comparators
                        .extend(exact.comparators.clone());
                }
                if let Some(value) = map.remove(source.as_path()) {
                    if let Some(merged) = value.clone().merge(res) {
                        map.insert(source.clone(), merged);
                    } else {
                        // `sh_warn!` is a circular dependency, preventing us from using it here.
                        eprintln!(
                            "{}",
                            yansi::Paint::yellow(&format!(
                                "Failed to merge compilation restrictions for {}",
                                source.display()
                            ))
                        );
                        map.insert(source.clone(), value);
                    }
                } else {
                    map.insert(source.clone(), res);
                }
            }
        }

        // Without a configured compiler the project already builds with solc releases, so a
        // restriction to them needs no tag to tell its builds apart. Conflicting restrictions
        // were detected above, so dropping it doesn't lose the choice.
        if self.solc.is_none() {
            for res in map.values_mut() {
                if res.compiler.as_ref().is_some_and(|build| build.as_str() == SVM_BUILD) {
                    res.compiler = None;
                }
            }
        }

        Ok(map)
    }

    /// Creates a [`Project`] with the given `cached` and `no_artifacts` flags.
    ///
    /// Prefer using [`Self::project`] or [`Self::ephemeral_project`] instead.
    pub fn create_project(&self, cached: bool, no_artifacts: bool) -> Result<Project, SolcError> {
        let project =
            self.create_project_with_compiler(|| self.compiler(), cached, no_artifacts)?;

        if self.force {
            // Warnings are intentionally dropped here because `sh_warn!` is a circular
            // dependency. Callers that need warnings should call `cleanup()` directly.
            let _ = self.cleanup(&project);
        }

        Ok(project)
    }

    /// Creates a project using the supplied compiler constructor after validating its settings.
    ///
    /// Unlike [`Self::create_project`], this does not clean cached artifacts when `force` is set.
    /// Use this to inspect the source graph with compiler metadata supplied by the caller.
    pub fn create_project_with_compiler<C>(
        &self,
        compiler: impl FnOnce() -> Result<C, SolcError>,
        cached: bool,
        no_artifacts: bool,
    ) -> Result<Project<C>, SolcError>
    where
        C: Compiler<
                Settings = MultiCompilerSettings,
                Language = MultiCompilerLanguage,
                CompilerContract = Contract,
            >,
    {
        let settings = self.compiler_settings()?;
        let paths = self.project_paths();

        // Strip "./" prefix for consistent path matching
        let parse_path = |path: &PathBuf| path.strip_prefix("./").unwrap_or(path).to_path_buf();

        // Solar warns on every build that its code generation is experimental. Configuring Solar
        // already chose that, so the notice is not a project warning, including under `deny`. A
        // Solar pin counts before its first install, since the compiler is resolved after
        // this.
        let solar_codes = self.uses_solar().then_some(2264);

        let mut builder = ProjectBuilder::<C>::default()
            .artifacts(self.configured_artifacts_handler())
            .additional_settings(self.additional_settings(&settings))
            .restrictions(self.restrictions(&paths)?)
            .settings(settings)
            .paths(paths)
            .ignore_error_codes(
                self.ignored_error_codes.iter().copied().map(Into::into).chain(solar_codes),
            )
            .ignore_error_codes_from(self.ignored_error_codes_from.iter().map(|(path, codes)| {
                (parse_path(path), codes.iter().copied().map(Into::into).collect())
            }))
            .ignore_paths(self.ignored_file_paths.iter().map(parse_path).collect())
            .set_compiler_severity_filter(if self.deny.warnings() {
                Severity::Warning
            } else {
                Severity::Error
            })
            .set_offline(self.offline)
            .set_cached(cached && !self.deny.warnings())
            .set_build_info(!no_artifacts && self.build_info)
            .set_no_artifacts(no_artifacts);

        if !self.skip.is_empty() {
            let filter = SkipBuildFilters::new(self.skip.clone(), self.root.clone());
            builder = builder.sparse_output(filter);
        }

        let project = builder.build(compiler()?)?;

        // `ProjectBuilder` slashes paths on Windows. Re-encode a contextual remapping's trailing
        // directory boundary with the native separator so a later `Remapping::to_string` does not
        // discard it while converting the context back to slash-separated solc syntax.
        #[cfg(windows)]
        let mut project = project;
        #[cfg(windows)]
        for remapping in &mut project.paths.remappings {
            if let Some(context) = &mut remapping.context
                && context.ends_with('/')
            {
                context.pop();
                context.push(std::path::MAIN_SEPARATOR);
            }
        }

        Ok(project)
    }

    /// Disables optimizations and enables viaIR with minimum optimization if `ir_minimum` is true.
    pub fn disable_optimizations(&self, project: &mut Project, ir_minimum: bool) {
        if ir_minimum {
            // Enable viaIR with minimum optimization: https://github.com/ethereum/solidity/issues/12533#issuecomment-1013073350
            // And also in new releases of Solidity: https://github.com/ethereum/solidity/issues/13972#issuecomment-1628632202
            project.settings.solc.settings = std::mem::take(&mut project.settings.solc.settings)
                .with_via_ir_minimum_optimization();

            // Sanitize settings for solc 0.8.4 if version cannot be detected: https://github.com/foundry-rs/foundry/issues/9322
            // But keep the EVM version: https://github.com/ethereum/solidity/issues/15775
            let evm_version = project.settings.solc.evm_version;
            let version = self.solc_version().unwrap_or_else(|| Version::new(0, 8, 4));
            project.settings.solc.settings.sanitize(&version, SolcLanguage::Solidity);
            project.settings.solc.evm_version = evm_version;
        } else {
            project.settings.solc.optimizer.disable();
            project.settings.solc.optimizer.runs = None;
            project.settings.solc.optimizer.details = None;
            project.settings.solc.via_ir = None;
        }
    }

    /// Cleans the project.
    ///
    /// Returns a list of warning messages for any non-fatal cleanup failures. Cleanup is
    /// best-effort: all steps are attempted even if some fail.
    pub fn cleanup<C: Compiler, T: ArtifactOutput<CompilerContract = C::CompilerContract>>(
        &self,
        project: &Project<C, T>,
    ) -> Result<Vec<String>, SolcError> {
        let mut warnings = Vec::new();

        if let Some(coverage_cache) = self.coverage_cache_path()
            && coverage_cache.exists()
        {
            let result = Self::lock_coverage_cache(&coverage_cache)
                .and_then(|_lock| fs::remove_dir_all(&coverage_cache));
            if let Err(err) = result
                && err.kind() != io::ErrorKind::NotFound
            {
                warnings.push(format!(
                    "failed to remove coverage cache {}: {err}",
                    coverage_cache.display()
                ));
            }
        }

        let external_cache = self.root.join(&self.cache_path).join("external-compilers");
        if let Err(err) = fs::remove_dir_all(&external_cache)
            && err.kind() != io::ErrorKind::NotFound
        {
            warnings.push(format!(
                "failed to remove external compiler cache {}: {err}",
                external_cache.display()
            ));
        }

        // Remove the lint result cache first, so that the cleanup below can remove the then empty
        // cache directory.
        let lint_cache = self.lint_cache_path();
        let removed_lint_cache = match fs::remove_file(&lint_cache) {
            Ok(()) => true,
            Err(err) => {
                if err.kind() != io::ErrorKind::NotFound {
                    warnings.push(format!(
                        "failed to remove lint cache {}: {err}",
                        lint_cache.display()
                    ));
                }
                false
            }
        };

        if let Err(err) = project.cleanup() {
            warnings.push(format!("failed to clean project artifacts: {err}"));
        }

        // The cleanup above removes the cache directory only when the compiler cache exists, so
        // also remove it when the lint result was its only file.
        if removed_lint_cache
            && let Some(cache_dir) = lint_cache.parent()
            && cache_dir != self.root
            && cache_dir.read_dir().is_ok_and(|mut entries| entries.next().is_none())
            && let Err(err) = fs::remove_dir(cache_dir)
        {
            warnings
                .push(format!("failed to remove cache directory {}: {err}", cache_dir.display()));
        }

        // Remove last test run failures file.
        if let Err(err) = fs::remove_file(&self.test_failures_file)
            && err.kind() != io::ErrorKind::NotFound
        {
            warnings.push(format!(
                "failed to remove test failures file {}: {err}",
                self.test_failures_file.display()
            ));
        }

        // Remove mutation test cache directory
        let _ = fs::remove_dir_all(project.root().join(&self.mutation_dir));

        // Remove fuzz and invariant cache directories.
        let mut remove_test_dir = |test_dir: &Option<PathBuf>| {
            if let Some(test_dir) = test_dir {
                let path = project.root().join(test_dir);
                if let Err(err) = fs::remove_dir_all(&path)
                    && err.kind() != io::ErrorKind::NotFound
                {
                    warnings.push(format!(
                        "failed to remove test cache directory {}: {err}",
                        path.display()
                    ));
                }
            }
        };
        remove_test_dir(&self.fuzz.failure_persist_dir);
        remove_test_dir(&self.fuzz.corpus.corpus_dir);
        remove_test_dir(&self.fuzz.corpus.frontier_dir);
        remove_test_dir(&self.invariant.corpus.corpus_dir);
        remove_test_dir(&self.invariant.failure_persist_dir);

        Ok(warnings)
    }

    /// Marks directories owned by the coverage compiler cache.
    pub const COVERAGE_CACHE_MARKER: &str = ".foundry-coverage-cache";

    /// Returns the coverage cache directory when it does not overlap project data.
    pub fn coverage_cache_path(&self) -> Option<PathBuf> {
        // Resolve existing ancestors so symlinks and parent components cannot make cleanup
        // target a protected directory. Unresolvable paths disable this optional cache.
        let resolve = |path: PathBuf| {
            let existing = path.ancestors().find(|path| path.exists())?;
            let suffix = path.strip_prefix(existing).ok()?;
            if suffix.components().any(|part| !matches!(part, Component::Normal(_))) {
                return None;
            }
            let path = canonicalize(existing).ok()?.join(suffix);
            #[cfg(windows)]
            let path = PathBuf::from(path.to_slash_lossy().as_ref());
            Some(path)
        };
        let root = resolve(self.root.clone())?;
        let cache = resolve(self.root.join(&self.cache_path).join("coverage"))?;
        if root.starts_with(&cache) {
            return None;
        }
        for path in [&self.src, &self.test, &self.script, &self.out]
            .into_iter()
            .chain(&self.libs)
            .chain(&self.build_info_path)
        {
            let path = resolve(self.root.join(path))?;
            if path.starts_with(&cache) || cache.starts_with(path) {
                return None;
            }
        }
        if cache.exists() && !cache.join(Self::COVERAGE_CACHE_MARKER).is_file() {
            return None;
        }
        Some(cache)
    }

    /// Returns the file that stores the last lint-on-build result.
    pub fn lint_cache_path(&self) -> PathBuf {
        self.root.join(&self.cache_path).join("lint-cache.json")
    }

    /// Locks the coverage cache for loading, publishing, or cleanup without waiting.
    ///
    /// Keep the lock file outside the cache directory and never remove it: all operations must
    /// lock the same file even when cleanup removes the directory.
    pub fn lock_coverage_cache(path: &Path) -> io::Result<fs::File> {
        let lock = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(path.with_extension("lock"))?;
        lock.try_lock()?;
        Ok(lock)
    }

    /// Ensures that the configured version is installed if explicitly set
    ///
    /// If `solc` is [`SolcReq::Version`] then this will download and install the solc version if
    /// it's missing, unless the `offline` flag is enabled, in which case an error is thrown.
    ///
    /// If `solc` is [`SolcReq::Solar`] then this will download and install the Solar release if
    /// it's missing, unless the `offline` flag is enabled, in which case an error is thrown.
    ///
    /// If `solc` is [`SolcReq::Local`] then this will ensure that the path exists.
    fn ensure_solc(&self) -> Result<Option<Solc>, SolcError> {
        self.ensure_solc_req(self.solc.as_ref())
    }

    /// Ensures that `solc` is installed, as [`Self::ensure_solc`] does for the configured one.
    fn ensure_solc_req(&self, solc: Option<&SolcReq>) -> Result<Option<Solc>, SolcError> {
        if let Some(solc) = solc {
            let solc = match solc {
                SolcReq::Version(version) => {
                    if let Some(solc) = Solc::find_svm_installed_version(version)? {
                        solc
                    } else {
                        if self.offline {
                            return Err(SolcError::msg(format!(
                                "can't install missing solc {version} in offline mode"
                            )));
                        }
                        Solc::blocking_install(version)?
                    }
                }
                SolcReq::Solar(version) => {
                    if let Some(solar) = Solc::find_installed_solar(version) {
                        solar
                    } else {
                        if self.offline {
                            return Err(SolcError::msg(format!(
                                "can't install missing solar {version} in offline mode"
                            )));
                        }
                        Solc::blocking_install_solar(version)?
                    }
                }
                SolcReq::Local(solc) => Solc::new(resolve_solc_path(solc)?)?,
            };
            return Ok(Some(solc));
        }

        Ok(None)
    }

    /// Returns the Spec derived from the configured [EvmVersion]
    pub fn evm_spec_id<SPEC: FromEvmVersion>(&self) -> SPEC {
        self.hardfork.map(Into::into).unwrap_or_else(|| evm_spec_id(self.evm_version))
    }

    /// Returns whether the compiler version should be auto-detected
    ///
    /// Returns `false` if `solc_version` is explicitly set, otherwise returns the value of
    /// `auto_detect_solc`
    pub const fn is_auto_detect(&self) -> bool {
        if self.solc.is_some() {
            return false;
        }
        self.auto_detect_solc
    }

    /// Whether caching should be enabled for the given chain id
    pub fn enable_caching(&self, endpoint: &str, chain_id: impl Into<u64>) -> bool {
        !self.no_storage_caching
            && self.rpc_storage_caching.enable_for_chain_id(chain_id.into())
            && self.rpc_storage_caching.enable_for_endpoint(endpoint)
    }

    /// Returns the `ProjectPathsConfig` sub set of the config.
    ///
    /// **NOTE**: this uses the paths as they are and does __not__ modify them, see
    /// `[Self::sanitized]`
    ///
    /// # Example
    ///
    /// ```
    /// use foundry_compilers::solc::Solc;
    /// use foundry_config::Config;
    /// let config = Config::load_with_root(".")?.sanitized();
    /// let paths = config.project_paths::<Solc>();
    /// # Ok::<_, eyre::Error>(())
    /// ```
    pub fn project_paths<L>(&self) -> ProjectPathsConfig<L> {
        let mut builder = ProjectPathsConfig::builder()
            .cache(self.cache_path.join(SOLIDITY_FILES_CACHE_FILENAME))
            .sources(&self.src)
            .tests(&self.test)
            .scripts(&self.script)
            .artifacts(&self.out)
            .libs(self.libs.iter())
            .remappings(self.project_remappings())
            .allowed_path(&self.root)
            .allowed_paths(&self.libs)
            .allowed_paths(&self.allow_paths)
            .include_paths(&self.include_paths);

        if let Some(build_info_path) = &self.build_info_path {
            builder = builder.build_infos(build_info_path);
        }

        builder.build_with_root(&self.root)
    }

    /// Returns configuration for a compiler to use when setting up a [Project].
    pub fn solc_compiler(&self) -> Result<SolcCompiler, SolcError> {
        if let Some(mut solc) = self.ensure_solc()? {
            self.forward_solar_threads(&mut solc);
            Ok(SolcCompiler::Specific(solc))
        } else {
            Ok(SolcCompiler::AutoDetect)
        }
    }

    /// Runs Solar with as many threads as the global thread pool, so `-j` reaches it and it
    /// otherwise uses every core instead of its own default. The count is passed on the compiler
    /// instance rather than in the settings, so it does not change the build cache. A thread
    /// count already set in `extra_args` wins.
    fn forward_solar_threads(&self, solc: &mut Solc) {
        if solc.solar_version().is_none() {
            return;
        }
        let is_threads_arg = |arg: &str| {
            arg.starts_with("--threads") || arg.starts_with("--jobs") || arg.starts_with("-j")
        };
        if solc.extra_args.iter().chain(&self.extra_args).any(|arg| is_threads_arg(arg)) {
            return;
        }
        solc.extra_args.push(format!("--threads={}", rayon::current_num_threads()));
    }

    /// Returns the compiler a restriction names, or `None` for solc releases.
    fn restriction_solc(&self, solc: &SolcReq) -> Result<Option<Solc>, SolcError> {
        if restriction_selects_solc_releases(solc) {
            return Ok(None);
        }
        let Some(mut solc) = self.ensure_solc_req(Some(solc))? else { return Ok(None) };
        self.forward_solar_threads(&mut solc);
        Ok(Some(solc))
    }

    /// Returns whether the configured compiler is Solar, either a Solar pin or an executable that
    /// reports a Solar version.
    pub fn is_solar(&self) -> bool {
        self.solc.as_ref().is_some_and(SolcReq::is_solar)
    }

    /// Returns whether Solar builds any source, as the configured compiler or as the compiler of
    /// a restriction.
    pub fn uses_solar(&self) -> bool {
        self.is_solar()
            || self
                .compilation_restrictions
                .iter()
                .filter_map(|restriction| restriction.compiler.as_ref())
                .any(SolcReq::is_solar)
    }

    /// Returns the solc version, if any.
    pub fn solc_version(&self) -> Option<Version> {
        self.solc.as_ref().and_then(|solc| solc.try_version().ok())
    }

    /// Returns configured [Vyper] compiler.
    pub fn vyper_compiler(&self) -> Result<Option<Vyper>, SolcError> {
        // Only instantiate Vyper if there are any Vyper files in the project.
        if !self.project_paths::<VyperLanguage>().has_input_files() {
            return Ok(None);
        }
        let vyper = if let Some(path) = &self.vyper.path {
            Some(Vyper::new(path)?)
        } else {
            Vyper::new("vyper").ok()
        };
        Ok(vyper)
    }

    /// Returns configuration for a compiler to use when setting up a [Project].
    pub fn compiler(&self) -> Result<MultiCompiler, SolcError> {
        let restricted_solc = self
            .compilation_restrictions
            .iter()
            .filter_map(|restriction| restriction.compiler.as_ref())
            .filter_map(|solc| self.restriction_solc(solc).transpose())
            .collect::<Result<_, _>>()?;
        Ok(MultiCompiler {
            solc: Some(self.solc_compiler()?),
            vyper: self.vyper_compiler()?,
            restricted_solc,
        })
    }

    /// Returns configured [MultiCompilerSettings].
    pub fn compiler_settings(&self) -> Result<MultiCompilerSettings, SolcError> {
        Ok(MultiCompilerSettings { solc: self.solc_settings()?, vyper: self.vyper_settings()? })
    }

    /// Returns all configured remappings.
    pub fn get_all_remappings(&self) -> impl Iterator<Item = Remapping> + '_ {
        self.remappings.iter().map(|m| m.clone().into())
    }

    /// Returns project remappings with absolute aliases for relative external filesystem contexts.
    fn project_remappings(&self) -> Vec<Remapping> {
        let remappings = self.get_all_remappings().collect::<Vec<_>>();
        let mut adjusted = Vec::with_capacity(remappings.len());

        // External source unit names remain absolute in the compiler input, while configured
        // contexts are root-relative. Preserve the configured order and add an equivalent absolute
        // context immediately after each relative form so both the project resolver and compiler
        // select the same mapping.
        for remapping in &remappings {
            adjusted.push(remapping.clone());

            let Some(context) = remapping.context.as_deref() else { continue };
            if Path::new(context).is_absolute() {
                continue;
            }
            let Ok(context_path) = foundry_compilers::utils::normalize_solidity_import_path(
                &self.root,
                Path::new(context),
            ) else {
                continue;
            };
            // `normalize_solidity_import_path` returns a slash path on Windows. Convert it back to
            // a native path before it enters `ProjectBuilder`, which performs the one canonical
            // slash conversion for compiler source-unit names.
            #[cfg(windows)]
            let context_path = PathBuf::from_slash(context_path.to_string_lossy());
            if context_path.starts_with(&self.root) {
                continue;
            }
            let mut context_path = context_path.display().to_string();
            if context.ends_with(['/', '\\']) && !context_path.ends_with(['/', '\\']) {
                context_path.push(std::path::MAIN_SEPARATOR);
            }

            let mut absolute = remapping.clone();
            absolute.context = Some(context_path);
            if !remappings.contains(&absolute) && !adjusted.contains(&absolute) {
                adjusted.push(absolute);
            }
        }
        adjusted
    }

    /// Returns the configured rpc jwt secret
    ///
    /// Returns:
    ///    - The jwt secret, if configured
    ///
    /// # Example
    ///
    /// ```
    /// use foundry_config::Config;
    /// # fn t() {
    /// let config = Config::with_root("./");
    /// let rpc_jwt = config.get_rpc_jwt_secret().unwrap().unwrap();
    /// # }
    /// ```
    pub fn get_rpc_jwt_secret(&self) -> Result<Option<Cow<'_, str>>, UnresolvedEnvVarError> {
        Ok(self.eth_rpc_jwt.as_ref().map(|jwt| Cow::Borrowed(jwt.as_str())))
    }

    /// Returns the headers for requests to `url`: `eth_rpc_headers`, with the `auth` of the
    /// `rpc_endpoints` entry that `url` belongs to as their `Authorization` header.
    ///
    /// An `auth` with an unresolved environment variable is ignored.
    pub fn get_rpc_headers(&self, url: &str) -> Option<Vec<String>> {
        self.rpc_endpoints
            .resolve_by_url(url)
            .and_then(|endpoint| {
                endpoint
                    .headers_with_auth(self.eth_rpc_headers.as_deref().unwrap_or_default())
                    .ok()
                    .flatten()
            })
            .or_else(|| self.eth_rpc_headers.clone())
    }

    /// Returns the configured rpc url
    ///
    /// Returns:
    ///    - the matching, resolved url of  `rpc_endpoints` if `eth_rpc_url` is an alias
    ///    - the `eth_rpc_url` as-is if it isn't an alias
    ///
    /// # Example
    ///
    /// ```
    /// use foundry_config::Config;
    /// # fn t() {
    /// let config = Config::with_root("./");
    /// let rpc_url = config.get_rpc_url().unwrap().unwrap();
    /// # }
    /// ```
    pub fn get_rpc_url(&self) -> Option<Result<Cow<'_, str>, UnresolvedEnvVarError>> {
        let maybe_alias = self.eth_rpc_url.as_deref()?;
        Some(self.get_rpc_url_with_alias(maybe_alias).unwrap_or(Ok(Cow::Borrowed(maybe_alias))))
    }

    /// Resolves the given alias to a matching rpc url
    ///
    /// # Returns
    ///
    /// In order of resolution:
    ///
    /// - the matching, resolved url of `rpc_endpoints` if `maybe_alias` is an alias
    /// - a mesc resolved url if `maybe_alias` is a known alias in mesc
    /// - `None` otherwise
    ///
    /// # Note on mesc
    ///
    /// The endpoint is queried for in mesc under the `foundry` profile, allowing users to customize
    /// endpoints for Foundry specifically.
    ///
    /// # Example
    ///
    /// ```
    /// use foundry_config::Config;
    /// # fn t() {
    /// let config = Config::with_root("./");
    /// let rpc_url = config.get_rpc_url_with_alias("mainnet").unwrap().unwrap();
    /// # }
    /// ```
    pub fn get_rpc_url_with_alias(
        &self,
        maybe_alias: &str,
    ) -> Option<Result<Cow<'_, str>, UnresolvedEnvVarError>> {
        if let Some(endpoint) = self.rpc_endpoints.get(maybe_alias) {
            return Some(endpoint.clone().resolve().url().map(Cow::Owned));
        }

        if let Some(mesc_url) = self.get_rpc_url_from_mesc(maybe_alias) {
            return Some(Ok(Cow::Owned(mesc_url)));
        }

        if let Some(builtin) = crate::endpoints::builtin_rpc_url(maybe_alias) {
            return Some(Ok(Cow::Borrowed(builtin)));
        }

        None
    }

    /// Attempts to resolve the URL for the given alias from [`mesc`](https://github.com/paradigmxyz/mesc)
    pub fn get_rpc_url_from_mesc(&self, maybe_alias: &str) -> Option<String> {
        // Note: mesc requires a MESC_PATH in the env, which the user can configure and is expected
        // to be part of the shell profile, default is ~/mesc.json
        let mesc_config = mesc::load::load_config_data()
            .inspect_err(|err| debug!(%err, "failed to load mesc config"))
            .ok()?;

        if let Ok(Some(endpoint)) =
            mesc::query::get_endpoint_by_query(&mesc_config, maybe_alias, Some("foundry"))
        {
            return Some(endpoint.url);
        }

        if maybe_alias.chars().all(|c| c.is_numeric()) {
            // try to lookup the mesc network by chain id if alias is numeric
            // This only succeeds if the chain id has a default:
            // "network_defaults": {
            //    "50104": "sophon_50104"
            // }
            if let Ok(Some(endpoint)) =
                mesc::query::get_endpoint_by_network(&mesc_config, maybe_alias, Some("foundry"))
            {
                return Some(endpoint.url);
            }
        }

        None
    }

    /// Returns the configured rpc, or the fallback url
    ///
    /// # Example
    ///
    /// ```
    /// use foundry_config::Config;
    /// # fn t() {
    /// let config = Config::with_root("./");
    /// let rpc_url = config.get_rpc_url_or("http://localhost:8545").unwrap();
    /// # }
    /// ```
    pub fn get_rpc_url_or<'a>(
        &'a self,
        fallback: impl Into<Cow<'a, str>>,
    ) -> Result<Cow<'a, str>, UnresolvedEnvVarError> {
        self.get_rpc_url().unwrap_or_else(|| Ok(fallback.into()))
    }

    /// Returns the configured rpc or `"http://localhost:8545"` if no `eth_rpc_url` is set
    ///
    /// # Example
    ///
    /// ```
    /// use foundry_config::Config;
    /// # fn t() {
    /// let config = Config::with_root("./");
    /// let rpc_url = config.get_rpc_url_or_localhost_http().unwrap();
    /// # }
    /// ```
    pub fn get_rpc_url_or_localhost_http(&self) -> Result<Cow<'_, str>, UnresolvedEnvVarError> {
        self.get_rpc_url_or("http://localhost:8545")
    }

    /// Returns the `EtherscanConfig` to use, if any
    ///
    /// Returns
    ///  - the matching `ResolvedEtherscanConfig` of the `etherscan` table if `etherscan_api_key` is
    ///    an alias
    ///  - the matching `ResolvedEtherscanConfig` of the `etherscan` table if a `chain` is
    ///    configured. an alias
    ///  - the Mainnet  `ResolvedEtherscanConfig` if `etherscan_api_key` is set, `None` otherwise
    ///
    /// # Example
    ///
    /// ```
    /// use foundry_config::Config;
    /// # fn t() {
    /// let config = Config::with_root("./");
    /// let etherscan_config = config.get_etherscan_config().unwrap().unwrap();
    /// let client = etherscan_config.into_client().unwrap();
    /// # }
    /// ```
    pub fn get_etherscan_config(
        &self,
    ) -> Option<Result<ResolvedEtherscanConfig, EtherscanConfigError>> {
        self.get_etherscan_config_with_chain(None).transpose()
    }

    /// Same as [`Self::get_etherscan_config()`] but optionally updates the config with the given
    /// `chain`, and `etherscan_api_key`
    ///
    /// If not matching alias was found, then this will try to find the first entry in the table
    /// with a matching chain id. If an etherscan_api_key is already set it will take precedence
    /// over the chain's entry in the table.
    pub fn get_etherscan_config_with_chain(
        &self,
        chain: Option<Chain>,
    ) -> Result<Option<ResolvedEtherscanConfig>, EtherscanConfigError> {
        self.etherscan.resolve_for(
            self.etherscan_alias(),
            self.etherscan_api_key.as_deref(),
            chain.or(self.chain),
        )
    }

    /// The `[etherscan]` entry to prefer over matching on chain id, if it names one.
    pub fn etherscan_alias(&self) -> Option<&str> {
        self.etherscan_api_key.as_deref().or(self.eth_rpc_url.as_deref())
    }

    /// Helper function to just get the API key
    ///
    /// Optionally updates the config with the given `chain`.
    ///
    /// See also [Self::get_etherscan_config_with_chain]
    #[expect(clippy::disallowed_macros)]
    pub fn get_etherscan_api_key(&self, chain: Option<Chain>) -> Option<String> {
        self.get_etherscan_config_with_chain(chain)
            .map_err(|e| {
                // `sh_warn!` is a circular dependency, preventing us from using it here.
                eprintln!(
                    "{}: failed getting etherscan config: {e}",
                    yansi::Paint::yellow("Warning"),
                );
            })
            .ok()
            .flatten()
            .map(|c| c.key)
    }

    /// Returns the remapping for the project's _src_ directory
    ///
    /// **Note:** this will add an additional `<src>/=<src path>` remapping here so imports that
    /// look like `import {Foo} from "src/Foo.sol";` are properly resolved.
    ///
    /// This is due the fact that `solc`'s VFS resolves [direct imports](https://docs.soliditylang.org/en/develop/path-resolution.html#direct-imports) that start with the source directory's name.
    pub fn get_source_dir_remapping(&self) -> Option<Remapping> {
        get_dir_remapping(&self.src)
    }

    /// Returns the remapping for the project's _test_ directory, but only if it exists
    pub fn get_test_dir_remapping(&self) -> Option<Remapping> {
        if self.root.join(&self.test).exists() { get_dir_remapping(&self.test) } else { None }
    }

    /// Returns the remapping for the project's _script_ directory, but only if it exists
    pub fn get_script_dir_remapping(&self) -> Option<Remapping> {
        if self.root.join(&self.script).exists() { get_dir_remapping(&self.script) } else { None }
    }

    /// Returns the `Optimizer` based on the configured settings
    ///
    /// Note: optimizer details can be set independently of `enabled`
    /// See also: <https://github.com/foundry-rs/foundry/issues/7689>
    /// and  <https://github.com/ethereum/solidity/blob/bbb7f58be026fdc51b0b4694a6f25c22a1425586/docs/using-the-compiler.rst?plain=1#L293-L294>
    pub fn optimizer(&self) -> Optimizer {
        Optimizer {
            enabled: self.optimizer,
            runs: self.optimizer_runs,
            // we always set the details because `enabled` is effectively a specific details profile
            // that can still be modified
            details: self.optimizer_details.clone(),
        }
    }

    /// returns the [`foundry_compilers::ConfigurableArtifacts`] for this config, that includes the
    /// `extra_output` fields
    pub fn configured_artifacts_handler(&self) -> ConfigurableArtifacts {
        let mut extra_output = self.extra_output.clone();

        // Sourcify verification requires solc metadata output. Since, it doesn't
        // affect the UX & performance of the compiler, output the metadata files
        // by default.
        // For more info see: <https://github.com/foundry-rs/foundry/issues/2795>
        // Metadata is not emitted as separate file because this breaks typechain support: <https://github.com/foundry-rs/foundry/issues/2969>
        if !extra_output.contains(&ContractOutputSelection::Metadata) {
            extra_output.push(ContractOutputSelection::Metadata);
        }

        ConfigurableArtifacts::new(extra_output, self.extra_output_files.iter().copied())
    }

    /// Parses all libraries in the form of
    /// `<file>:<lib>:<addr>`
    pub fn parsed_libraries(&self) -> Result<Libraries, SolcError> {
        Libraries::parse(&self.libraries)
    }

    /// Returns all configured libraries with applied remappings.
    pub fn libraries_with_remappings(&self) -> Result<Libraries, SolcError> {
        let paths: ProjectPathsConfig = self.project_paths();
        Ok(self.parsed_libraries()?.apply(|libs| paths.apply_lib_remappings(libs)))
    }

    /// Returns the configured `solc` `Settings` that includes:
    /// - all libraries
    /// - the optimizer (including details, if configured)
    /// - evm version
    pub fn solc_settings(&self) -> Result<SolcSettings, SolcError> {
        // By default if no targets are specifically selected the model checker uses all targets.
        // This might be too much here, so only enable assertion checks.
        // If users wish to enable all options they need to do so explicitly.
        let mut model_checker = self.model_checker.clone();
        if let Some(model_checker_settings) = &mut model_checker
            && model_checker_settings.targets.is_none()
        {
            model_checker_settings.targets = Some(vec![ModelCheckerTarget::Assert]);
        }

        // Keep configured addresses out of solc's input when linking is forbidden. Otherwise
        // solc consumes the link references, making actual dependencies invisible to the check.
        let mut libraries = self.libraries_with_remappings()?;
        if !self.allow_linked_libraries {
            libraries.libs.clear();
        }

        let mut settings = Settings {
            libraries,
            optimizer: self.optimizer(),
            evm_version: Some(self.evm_version),
            metadata: Some(SettingsMetadata {
                use_literal_content: Some(self.use_literal_content),
                bytecode_hash: Some(self.bytecode_hash),
                cbor_metadata: Some(self.cbor_metadata),
            }),
            debug: self.revert_strings.map(|revert_strings| DebuggingSettings {
                revert_strings: Some(revert_strings),
                // Not used.
                debug_info: Vec::new(),
            }),
            model_checker,
            // via_ssa_cfg implies via_ir only when via_ir is omitted, so we need to set both flags
            // to true if via_ssa_cfg is enabled.
            via_ir: Some(self.via_ir || self.via_ssa_cfg),
            via_ssa_cfg: Some(self.via_ssa_cfg),
            experimental: Some(self.experimental),
            // Not used.
            solar: None,
            // Not used.
            stop_after: None,
            // Set in project paths.
            remappings: Vec::new(),
            // Set with `with_extra_output` below.
            output_selection: Default::default(),
        }
        .with_extra_output(self.configured_artifacts_handler().output_selection());

        // We're keeping AST in `--build-info` for backwards compatibility with HardHat.
        if self.ast || (self.build_info && !self.build_info_without_ast) {
            settings = settings.with_ast();
        }

        let cli_settings =
            CliSettings { extra_args: self.extra_args.clone(), ..Default::default() };

        Ok(SolcSettings { settings, cli_settings })
    }

    /// Requests what internal call decoding reads from the artifacts: the `functionDebugData` of
    /// the creation and the runtime code, which lists the functions.
    ///
    /// The tables are small, but they change the compiler output selection, so the first run
    /// that needs them compiles the files it runs again.
    pub fn enable_internal_call_artifacts(&mut self) {
        for selection in INTERNAL_CALL_OUTPUT {
            if !self.extra_output.contains(&selection) {
                self.extra_output.push(selection);
            }
        }
    }

    /// Enables build infos for a debug run, which reads the compiled sources from them. Unless
    /// build infos were already enabled, they leave out the AST, which debug runs do not use.
    ///
    /// The compiler cache does not track build infos, so a cached build keeps the ones it wrote
    /// without the compiler input. Dynamic test linking rewrites test and script sources, which
    /// only the input holds, so the cache entries of the tests and scripts that such a build info
    /// built are removed then, and the next build compiles those files again. Other sources
    /// compile as they are on disk.
    pub fn enable_debug_build_info(&mut self) -> eyre::Result<()> {
        if self.build_info {
            return Ok(());
        }
        self.build_info = true;
        self.build_info_without_ast = true;
        if !self.dynamic_test_linking {
            return Ok(());
        }
        let paths = self.project_paths::<MultiCompilerLanguage>();
        let without_input = fs::read_dir(&paths.build_infos)
            .into_iter()
            .flatten()
            .flatten()
            .map(|entry| entry.path())
            .filter(|path| {
                path.extension().is_some_and(|extension| extension == "json")
                    && matches!(read_build_info_input::<Present>(path), Ok(None))
            })
            .filter_map(|path| Some(path.file_stem()?.to_str()?.to_string()))
            .collect::<HashSet<_>>();
        if without_input.is_empty() || !paths.cache.exists() {
            return Ok(());
        }
        let mut cache = serde_json::from_slice::<serde_json::Value>(&fs::read(&paths.cache)?)?;
        let Some(files) = cache.get_mut("files").and_then(|files| files.as_object_mut()) else {
            return Ok(());
        };
        fn values(value: &serde_json::Value) -> impl Iterator<Item = &serde_json::Value> {
            value.as_object().into_iter().flat_map(|map| map.values())
        }
        let len = files.len();
        files.retain(|file, entry| {
            let file = self.root.join(file);
            // Artifacts are keyed by contract, compiler version, and profile.
            !((file.starts_with(&self.test) || file.starts_with(&self.script))
                && values(&entry["artifacts"]).flat_map(values).flat_map(values).any(|artifact| {
                    artifact["build_id"].as_str().is_some_and(|id| without_input.contains(id))
                }))
        });
        if files.len() == len {
            return Ok(());
        }
        // A new file replaces the cache at once, so an interrupted write leaves no partial cache.
        let temp = paths.cache.with_extension("json.tmp");
        fs::write(&temp, serde_json::to_vec(&cache)?)
            .and_then(|()| fs::rename(&temp, &paths.cache))
            .wrap_err_with(|| format!("failed to write {}", paths.cache.display()))
    }

    /// Returns the configured [VyperSettings] that includes:
    /// - evm version
    pub fn vyper_settings(&self) -> Result<VyperSettings, SolcError> {
        // Let `opt_level` override `optimize` so child profiles can switch away from an
        // inherited optimization mode without sending both mutually exclusive settings to Vyper.
        let optimize = if self.vyper.opt_level.is_some() { None } else { self.vyper.optimize };

        Ok(VyperSettings {
            evm_version: Some(self.evm_version),
            optimize,
            opt_level: self.vyper.opt_level,
            bytecode_metadata: None,
            // TODO: We don't yet have a way to deserialize other outputs correctly, so request only
            // those for now. It should be enough to run tests and deploy contracts.
            output_selection: OutputSelection::common_output_selection([
                "abi".to_string(),
                "evm.bytecode".to_string(),
                "evm.deployedBytecode".to_string(),
            ]),
            search_paths: None,
            experimental_codegen: self.vyper.experimental_codegen,
            debug: self.vyper.debug,
            enable_decimals: self.vyper.enable_decimals,
            venom_experimental: self.vyper.venom_experimental,
            venom: self.vyper.venom.clone(),
        })
    }

    /// Returns the default figment
    ///
    /// The default figment reads from the following sources, in ascending
    /// priority order:
    ///
    ///   1. [`Config::default()`] (see [defaults](#defaults))
    ///   2. `foundry.toml` _or_ filename in `FOUNDRY_CONFIG` environment variable
    ///   3. `FOUNDRY_` prefixed environment variables
    ///
    /// The profile selected is the value set in the `FOUNDRY_PROFILE`
    /// environment variable. If it is not set, it defaults to `default`.
    ///
    /// # Example
    ///
    /// ```rust
    /// use foundry_config::Config;
    /// use serde::Deserialize;
    ///
    /// let my_config = Config::figment().extract::<Config>();
    /// ```
    pub fn figment() -> Figment {
        Self::default().into()
    }

    /// Returns the default figment enhanced with additional context extracted from the provided
    /// root, like remappings and directories.
    ///
    /// # Example
    ///
    /// ```rust
    /// use foundry_config::Config;
    /// use serde::Deserialize;
    ///
    /// let my_config = Config::figment_with_root(".").extract::<Config>();
    /// ```
    pub fn figment_with_root(root: impl AsRef<Path>) -> Figment {
        Self::with_root(root.as_ref()).into()
    }

    /// Returns the figment of the project that contains the current directory, with `providers`.
    ///
    /// If the project root cannot be determined, for example because the current directory cannot
    /// be read, extracting from the returned figment fails with that error.
    pub fn current_project_figment(providers: FigmentProviders) -> Figment {
        match find_project_root(None) {
            Ok(root) => Self::with_root(&root).to_figment(providers),
            Err(err) => Figment::from(ProjectRootErrorProvider(err)),
        }
    }

    #[doc(hidden)]
    #[track_caller]
    pub fn figment_with_root_opt(root: Option<&Path>) -> Figment {
        let root = match root {
            Some(root) => root,
            None => &find_project_root(None).expect("could not determine project root"),
        };
        Self::figment_with_root(root)
    }

    /// Creates a new Config that adds additional context extracted from the provided root.
    ///
    /// # Example
    ///
    /// ```rust
    /// use foundry_config::Config;
    /// let my_config = Config::with_root(".");
    /// ```
    pub fn with_root(root: impl AsRef<Path>) -> Self {
        Self::_with_root(root.as_ref())
    }

    fn _with_root(root: &Path) -> Self {
        // Autodetect the source, artifact and library directories from `root`.
        let paths = ProjectPathsConfig::builder()
            // The builder autodetects remappings too, which is a separate and far more expensive
            // scan: it recursively walks every directory under every library path. Only the
            // directories are read below, so opt out of it.
            .remappings(Vec::new())
            .build_with_root::<()>(root);
        let artifacts: PathBuf = paths.artifacts.file_name().unwrap().into();
        let mut config = Self::default();
        if config.uses_default_src() {
            config.src = paths.sources.file_name().unwrap().into();
        }
        config.root = paths.root;
        config.out = artifacts.clone();
        config.libs =
            paths.libraries.into_iter().map(|lib| lib.file_name().unwrap().into()).collect();
        config.fs_permissions = FsPermissions::new([PathPermission::read(artifacts)]);
        config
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

    /// Returns the selected profile.
    ///
    /// If the `FOUNDRY_PROFILE` env variable is not set, this returns the `DEFAULT_PROFILE`.
    pub fn selected_profile() -> Profile {
        // Can't cache in tests because the env var can change.
        #[cfg(test)]
        {
            Self::force_selected_profile()
        }
        #[cfg(not(test))]
        {
            SELECTED_PROFILE.get_or_init(Self::force_selected_profile).clone()
        }
    }

    /// Sets the selected profile before it is initialized.
    ///
    /// Returns the previously selected profile if it was already initialized to a different value.
    pub fn try_set_selected_profile(profile: Profile) -> Result<(), Profile> {
        #[cfg(test)]
        {
            let _ = profile;
            Ok(())
        }
        #[cfg(not(test))]
        {
            match SELECTED_PROFILE.set(profile) {
                Ok(()) => Ok(()),
                Err(profile) if SELECTED_PROFILE.get() == Some(&profile) => Ok(()),
                Err(_) => Err(SELECTED_PROFILE.get().expect("profile initialized").clone()),
            }
        }
    }

    fn force_selected_profile() -> Profile {
        Profile::from_env_or("FOUNDRY_PROFILE", Self::DEFAULT_PROFILE)
    }

    /// Returns the path to foundry's global TOML file: `~/.foundry/foundry.toml`.
    pub fn foundry_dir_toml() -> Option<PathBuf> {
        Self::foundry_dir().map(|p| p.join(Self::FILE_NAME))
    }

    /// Returns the path to foundry's config dir: `~/.foundry/`.
    pub fn foundry_dir() -> Option<PathBuf> {
        dirs::home_dir().map(|p| p.join(Self::FOUNDRY_DIR_NAME))
    }

    /// Returns the path to foundry's cache dir: `~/.foundry/cache`.
    pub fn foundry_cache_dir() -> Option<PathBuf> {
        Self::foundry_dir().map(|p| p.join("cache"))
    }

    /// Returns the path to foundry rpc cache dir: `~/.foundry/cache/rpc`.
    pub fn foundry_rpc_cache_dir() -> Option<PathBuf> {
        Some(Self::foundry_cache_dir()?.join("rpc"))
    }
    /// Returns the path to foundry chain's cache dir: `~/.foundry/cache/rpc/<chain>`
    pub fn foundry_chain_cache_dir(chain_id: impl Into<Chain>) -> Option<PathBuf> {
        Some(Self::foundry_rpc_cache_dir()?.join(chain_id.into().to_string()))
    }

    /// Returns the path to foundry's etherscan cache dir: `~/.foundry/cache/etherscan`.
    pub fn foundry_etherscan_cache_dir() -> Option<PathBuf> {
        Some(Self::foundry_cache_dir()?.join("etherscan"))
    }

    /// Returns the path to foundry's keystores dir: `~/.foundry/keystores`.
    pub fn foundry_keystores_dir() -> Option<PathBuf> {
        Some(Self::foundry_dir()?.join("keystores"))
    }

    /// Returns the path to foundry's etherscan cache dir for `chain_id`:
    /// `~/.foundry/cache/etherscan/<chain>`
    pub fn foundry_etherscan_chain_cache_dir(chain_id: impl Into<Chain>) -> Option<PathBuf> {
        Some(Self::foundry_etherscan_cache_dir()?.join(chain_id.into().to_string()))
    }

    /// Returns the path to the cache dir of the `block` on the `chain`:
    /// `~/.foundry/cache/rpc/<chain>/<block>`
    pub fn foundry_block_cache_dir(chain_id: impl Into<Chain>, block: u64) -> Option<PathBuf> {
        Some(Self::foundry_chain_cache_dir(chain_id)?.join(format!("{block}")))
    }

    /// Returns the path to the cache file of the `block` on the `chain`:
    /// `~/.foundry/cache/rpc/<chain>/<block>/storage.json`
    pub fn foundry_block_cache_file(chain_id: impl Into<Chain>, block: u64) -> Option<PathBuf> {
        Some(Self::foundry_block_cache_dir(chain_id, block)?.join("storage.json"))
    }

    /// Returns the path to `foundry`'s data directory inside the user's data directory.
    ///
    /// | Platform | Value                                         | Example                                          |
    /// | -------  | --------------------------------------------- | ------------------------------------------------ |
    /// | Linux    | `$XDG_CONFIG_HOME` or `$HOME`/.config/foundry | /home/alice/.config/foundry                      |
    /// | macOS    | `$HOME`/Library/Application Support/foundry   | /Users/Alice/Library/Application Support/foundry |
    /// | Windows  | `{FOLDERID_RoamingAppData}/foundry`           | C:\Users\Alice\AppData\Roaming/foundry           |
    pub fn data_dir() -> eyre::Result<PathBuf> {
        let path = dirs::data_dir().wrap_err("Failed to find data directory")?.join("foundry");
        std::fs::create_dir_all(&path).wrap_err("Failed to create module directory")?;
        Ok(path)
    }

    /// Returns the path to the `foundry.toml` file, the file is searched for in
    /// the current working directory and all parent directories until the root,
    /// and the first hit is used.
    ///
    /// If this search comes up empty, then it checks if a global `foundry.toml` exists at
    /// `~/.foundry/foundry.toml`, see [`Self::foundry_dir_toml`].
    pub fn find_config_file() -> Option<PathBuf> {
        fn find(path: &Path) -> Option<PathBuf> {
            if path.is_absolute() {
                return path.is_file().then(|| path.to_path_buf());
            }
            let cwd = std::env::current_dir().ok()?;
            let mut cwd = cwd.as_path();
            loop {
                let file_path = cwd.join(path);
                if file_path.is_file() {
                    return Some(file_path);
                }
                cwd = cwd.parent()?;
            }
        }
        find(Env::var_or("FOUNDRY_CONFIG", Self::FILE_NAME).as_ref())
            .or_else(|| Self::foundry_dir_toml().filter(|p| p.exists()))
    }

    /// Clears the foundry cache.
    ///
    /// Returns warnings for any non-fatal deletion failures.
    pub fn clean_foundry_cache() -> eyre::Result<Vec<String>> {
        if let Some(cache_dir) = Self::foundry_cache_dir() {
            let path = cache_dir.as_path();
            if let Err(err) = fs::remove_dir_all(path)
                && err.kind() != io::ErrorKind::NotFound
            {
                return Ok(vec![format!(
                    "failed to remove foundry cache at {}: {err}",
                    path.display()
                )]);
            }
        } else {
            eyre::bail!("failed to get foundry_cache_dir");
        }

        Ok(vec![])
    }

    /// Clears the foundry cache for `chain`.
    ///
    /// Returns warnings for any non-fatal deletion failures.
    pub fn clean_foundry_chain_cache(chain: Chain) -> eyre::Result<Vec<String>> {
        if let Some(cache_dir) = Self::foundry_chain_cache_dir(chain) {
            let path = cache_dir.as_path();
            if let Err(err) = fs::remove_dir_all(path)
                && err.kind() != io::ErrorKind::NotFound
            {
                return Ok(vec![format!(
                    "failed to remove foundry cache for chain {chain} at {}: {err}",
                    path.display()
                )]);
            }
        } else {
            eyre::bail!("failed to get foundry_chain_cache_dir");
        }

        Ok(vec![])
    }

    /// Clears the foundry cache for `chain` and `block`.
    ///
    /// Returns warnings for any non-fatal deletion failures.
    pub fn clean_foundry_block_cache(chain: Chain, block: u64) -> eyre::Result<Vec<String>> {
        if let Some(cache_dir) = Self::foundry_block_cache_dir(chain, block) {
            let path = cache_dir.as_path();
            if let Err(err) = fs::remove_dir_all(path)
                && err.kind() != io::ErrorKind::NotFound
            {
                return Ok(vec![format!(
                    "failed to remove foundry cache for chain {chain} block {block} at {}: {err}",
                    path.display()
                )]);
            }
        } else {
            eyre::bail!("failed to get foundry_block_cache_dir");
        }

        Ok(vec![])
    }

    /// Clears the foundry etherscan cache.
    ///
    /// Returns warnings for any non-fatal deletion failures.
    pub fn clean_foundry_etherscan_cache() -> eyre::Result<Vec<String>> {
        if let Some(cache_dir) = Self::foundry_etherscan_cache_dir() {
            let path = cache_dir.as_path();
            if let Err(err) = fs::remove_dir_all(path)
                && err.kind() != io::ErrorKind::NotFound
            {
                return Ok(vec![format!(
                    "failed to remove foundry etherscan cache at {}: {err}",
                    path.display()
                )]);
            }
        } else {
            eyre::bail!("failed to get foundry_etherscan_cache_dir");
        }

        Ok(vec![])
    }

    /// Clears the foundry etherscan cache for `chain`.
    ///
    /// Returns warnings for any non-fatal deletion failures.
    pub fn clean_foundry_etherscan_chain_cache(chain: Chain) -> eyre::Result<Vec<String>> {
        if let Some(cache_dir) = Self::foundry_etherscan_chain_cache_dir(chain) {
            let path = cache_dir.as_path();
            if let Err(err) = fs::remove_dir_all(path)
                && err.kind() != io::ErrorKind::NotFound
            {
                return Ok(vec![format!(
                    "failed to remove foundry etherscan cache for chain {chain} at {}: {err}",
                    path.display()
                )]);
            }
        } else {
            eyre::bail!("failed to get foundry_etherscan_cache_dir for chain: {}", chain);
        }

        Ok(vec![])
    }

    /// List the data in the foundry cache.
    pub fn list_foundry_cache() -> eyre::Result<Cache> {
        if let Some(cache_dir) = Self::foundry_rpc_cache_dir() {
            let mut cache = Cache { chains: vec![] };
            let Some(entries) = Self::ignore_not_found(cache_dir.read_dir())? else {
                return Ok(cache);
            };
            for entry in entries {
                let Some(entry) = Self::ignore_not_found(entry)? else {
                    continue;
                };
                let Some(metadata) = Self::ignore_not_found(fs::metadata(entry.path()))? else {
                    continue;
                };
                if !metadata.is_dir() {
                    continue;
                }
                if let Ok(chain) = Chain::from_str(&entry.file_name().to_string_lossy()) {
                    cache.chains.push(Self::list_foundry_chain_cache(chain)?);
                }
            }
            Ok(cache)
        } else {
            eyre::bail!("failed to get foundry_cache_dir");
        }
    }

    /// List the cached data for `chain`.
    pub fn list_foundry_chain_cache(chain: Chain) -> eyre::Result<ChainCache> {
        let block_explorer_data_size = match Self::foundry_etherscan_chain_cache_dir(chain) {
            Some(cache_dir) => Self::get_cached_block_explorer_data(&cache_dir)?,
            None => {
                warn!("failed to access foundry_etherscan_chain_cache_dir");
                0
            }
        };

        if let Some(cache_dir) = Self::foundry_chain_cache_dir(chain) {
            let blocks = Self::get_cached_blocks(&cache_dir)?;
            Ok(ChainCache {
                name: chain.to_string(),
                blocks,
                block_explorer: block_explorer_data_size,
            })
        } else {
            eyre::bail!("failed to get foundry_chain_cache_dir");
        }
    }

    /// The path provided to this function should point to a cached chain folder.
    fn get_cached_blocks(chain_path: &Path) -> eyre::Result<Vec<(String, u64)>> {
        let mut blocks = vec![];
        let Some(entries) = Self::ignore_not_found(chain_path.read_dir())? else {
            return Ok(blocks);
        };
        for block in entries {
            let Some(block) = Self::ignore_not_found(block)? else {
                continue;
            };
            if let Some(block) = Self::get_cached_block(block)? {
                blocks.push(block);
            }
        }
        Ok(blocks)
    }

    fn get_cached_block(block: fs::DirEntry) -> eyre::Result<Option<(String, u64)>> {
        let file_name = block.file_name();
        let path = block.path();
        let Some(metadata) = Self::ignore_not_found(fs::symlink_metadata(&path))? else {
            return Ok(None);
        };
        let size = if metadata.is_dir() {
            let Some(cache_files) = Self::ignore_not_found(path.read_dir())? else {
                return Ok(None);
            };
            let mut size = 0;
            for cache_file in cache_files {
                let Some(cache_file) = Self::ignore_not_found(cache_file)? else {
                    continue;
                };
                size += Self::get_cache_file_size(cache_file)?.unwrap_or_default();
            }
            if size == 0 {
                return Ok(None);
            }
            size
        } else if metadata.is_file() && file_name.to_string_lossy().chars().all(char::is_numeric) {
            metadata.len()
        } else {
            return Ok(None);
        };
        Ok(Some((file_name.to_string_lossy().into_owned(), size)))
    }

    fn get_cache_file_size(cache_file: fs::DirEntry) -> eyre::Result<Option<u64>> {
        let Some(metadata) = Self::ignore_not_found(fs::symlink_metadata(cache_file.path()))?
        else {
            return Ok(None);
        };
        let cache_file_name = cache_file.file_name();
        let cache_file_name = cache_file_name.to_string_lossy();
        if !metadata.is_file()
            || (cache_file_name != "storage.json"
                && !cache_file_name
                    .strip_prefix("storage-")
                    .and_then(|name| name.strip_suffix(".json"))
                    .is_some_and(|hash| {
                        hash.len() == 64 && hash.bytes().all(|b| b.is_ascii_hexdigit())
                    }))
        {
            return Ok(None);
        }
        Ok(Some(metadata.len()))
    }

    /// The path provided to this function should point to the etherscan cache for a chain.
    fn get_cached_block_explorer_data(chain_path: &Path) -> eyre::Result<u64> {
        let Some(entries) = Self::ignore_not_found(fs::read_dir(chain_path))? else {
            return Ok(0);
        };
        Self::get_cached_dir_size(entries)
    }

    fn get_cached_dir_size(entries: fs::ReadDir) -> eyre::Result<u64> {
        let mut size = 0;
        for entry in entries {
            let Some(entry) = Self::ignore_not_found(entry)? else {
                continue;
            };
            size += Self::get_cached_entry_size(entry)?.unwrap_or_default();
        }
        Ok(size)
    }

    fn get_cached_entry_size(entry: fs::DirEntry) -> eyre::Result<Option<u64>> {
        let path = entry.path();
        let Some(metadata) = Self::ignore_not_found(fs::symlink_metadata(&path))? else {
            return Ok(None);
        };
        if metadata.is_dir() {
            let Some(entries) = Self::ignore_not_found(fs::read_dir(&path))? else {
                return Ok(None);
            };
            Ok(Some(Self::get_cached_dir_size(entries)?))
        } else {
            Ok(Some(metadata.len()))
        }
    }

    /// Treats cache entries removed during enumeration as absent.
    fn ignore_not_found<T>(result: io::Result<T>) -> eyre::Result<Option<T>> {
        match result {
            Ok(value) => Ok(Some(value)),
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(err) => Err(err.into()),
        }
    }

    /// Returns whether config overrides can exclude tests from the default suite.
    pub fn has_test_selection_override(&self) -> bool {
        if !self.skip.is_empty()
            && ["FOUNDRY_SKIP", "DAPP_TEST_SKIP", "DAPP_SKIP"]
                .iter()
                .any(|key| Env::var(key).is_some_and(|value| !value.is_empty()))
        {
            return true;
        }
        if self.profile == Self::DEFAULT_PROFILE
            && ["FOUNDRY_TEST", "DAPP_TEST_TEST", "DAPP_TEST"]
                .iter()
                .all(|key| Env::var(key).is_none())
        {
            return false;
        }

        let defaults = self.merge_toml_files(Figment::new(), &Self::DEFAULT_PROFILE, true);
        if self.profile != Self::DEFAULT_PROFILE && !self.skip.is_empty() {
            let default_skip =
                defaults.extract_inner::<Vec<GlobMatcher>>("skip").unwrap_or_default();
            if self.skip.iter().any(|pattern| !default_skip.contains(pattern)) {
                return true;
            }
        }
        let default_test =
            defaults.extract_inner::<PathBuf>("test").unwrap_or_else(|_| Self::DEFAULT_TEST.into());
        let default_test = canonic(self.root.join(default_test));
        let test = canonic(self.root.join(&self.test));
        !default_test.starts_with(test)
    }

    fn merge_toml_files(&self, mut figment: Figment, profile: &Profile, use_env: bool) -> Figment {
        let merge = |figment, env, path| {
            let provider = TomlFileProvider::new(env, path, profile.clone());
            Self::merge_toml_provider(figment, provider, profile.clone(), use_env)
        };
        if let Some(global_toml) = Self::foundry_dir_toml().filter(|p| p.exists()) {
            figment = merge(figment, None, global_toml);
        }
        merge(figment, use_env.then_some("FOUNDRY_CONFIG"), self.get_config_path())
    }

    /// Merges `toml_provider` for `profile` into `figment`.
    ///
    /// If `solc_env` is set, `FOUNDRY_SOLC_VERSION` and `DAPP_SOLC_VERSION` override its `solc`.
    fn merge_toml_provider(
        mut figment: Figment,
        toml_provider: impl Provider,
        profile: Profile,
        solc_env: bool,
    ) -> Figment {
        figment = figment.select(profile.clone());

        // add warnings
        figment = {
            let warnings = WarningsProvider::for_figment(&toml_provider, &figment);
            figment.merge(warnings)
        };

        // use [profile.<profile>] as [<profile>]
        let mut profiles = vec![Self::DEFAULT_PROFILE];
        if profile != Self::DEFAULT_PROFILE {
            profiles.push(profile.clone());
        }
        // Apply key fixes before selecting profiles, while standalone sections and profile names
        // are still distinguishable.
        let provider =
            BackwardsCompatTomlProvider { provider: ForcedSnakeCaseData(toml_provider), solc_env };
        let provider = &provider.strict_select(profiles);
        // Config files must not move the project root. Only profile merges drop `root`, since
        // standalone sections may use it as a key, e.g. an `[rpc_endpoints]` alias.
        let profile_provider = &IgnoreRootProvider(provider);

        // merge the default profile as a base
        if profile != Self::DEFAULT_PROFILE {
            figment =
                figment.merge(profile_provider.rename(Self::DEFAULT_PROFILE, profile.clone()));
        }
        // merge special keys into config
        for standalone_key in Self::STANDALONE_SECTIONS {
            if let Some((_, fallback)) =
                STANDALONE_FALLBACK_SECTIONS.iter().find(|(key, _)| standalone_key == key)
            {
                figment = figment.merge(
                    provider
                        .fallback(standalone_key, fallback)
                        .wrap(profile.clone(), standalone_key),
                );
            } else {
                figment = figment.merge(provider.wrap(profile.clone(), standalone_key));
            }
        }
        // merge the profile
        figment = figment.merge(profile_provider);
        figment
    }

    /// Check if any defaults need to be normalized.
    ///
    /// This normalizes the default `evm_version` if a `solc` was provided in the config.
    ///
    /// See also <https://github.com/foundry-rs/foundry/issues/7014>
    fn normalize_defaults(&self, mut figment: Figment) -> Figment {
        if figment.contains("evm_version") {
            return figment;
        }

        // Normalize `evm_version` based on the provided solc version. Local compiler paths are
        // never executed while loading config.
        if let Ok(SolcReq::Version(version)) = figment.extract_inner::<SolcReq>("solc")
            && let Some(version) = self.evm_version.normalize_version_solc(&version)
        {
            let profile = figment.profile().clone();
            figment = figment.merge(Serialized::default("evm_version", version).profile(profile));
        }

        // Normalize `deny` based on the provided `deny_warnings` value.
        if figment.extract_inner::<bool>("deny_warnings").unwrap_or(false)
            && figment.extract_inner("deny") == Ok(DenyLevel::Never)
        {
            figment = figment.merge(("deny", DenyLevel::Warnings));
        }

        figment
    }
}

impl From<Config> for Figment {
    fn from(c: Config) -> Self {
        (&c).into()
    }
}
impl From<&Config> for Figment {
    fn from(c: &Config) -> Self {
        c.to_figment(FigmentProviders::All)
    }
}

/// Determines what providers should be used when loading the [`Figment`] for a [`Config`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum FigmentProviders {
    /// Include all providers.
    #[default]
    All,
    /// Only include necessary providers that are useful for cast commands.
    ///
    /// This will exclude more expensive providers such as remappings.
    Cast,
    /// Only include necessary providers that are useful for anvil.
    ///
    /// This will exclude more expensive providers such as remappings.
    Anvil,
    /// Only include the providers that describe a dependency's own configuration.
    ///
    /// This reads the `foundry.toml` in the dependency's root and the global `foundry.toml`. It
    /// excludes remappings and environment variables other than `FOUNDRY_PROFILE`, including
    /// `FOUNDRY_CONFIG`, since those configure the top-level project.
    Dependency,
    /// Don't include any providers.
    None,
}

impl FigmentProviders {
    /// Returns true if all providers should be included.
    pub const fn is_all(&self) -> bool {
        matches!(self, Self::All)
    }

    /// Returns true if this is the cast preset.
    pub const fn is_cast(&self) -> bool {
        matches!(self, Self::Cast)
    }

    /// Returns true if this is the anvil preset.
    pub const fn is_anvil(&self) -> bool {
        matches!(self, Self::Anvil)
    }

    /// Returns true if this is the dependency preset.
    pub const fn is_dependency(&self) -> bool {
        matches!(self, Self::Dependency)
    }

    /// Returns true if no providers should be included.
    pub const fn is_none(&self) -> bool {
        matches!(self, Self::None)
    }
}

fn figment_value_is_configured(figment: &Figment, key: &str) -> bool {
    figment.find_metadata(key).is_some_and(|metadata| metadata.name.as_ref() != "Foundry Config")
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

/// Parses a config profile
///
/// All `Profile` date is ignored by serde, however the `Config::to_string_pretty` includes it and
/// returns a toml table like
///
/// ```toml
/// #[profile.default]
/// src = "..."
/// ```
/// This ignores the `#[profile.default]` part in the toml
pub fn parse_with_profile<T: serde::de::DeserializeOwned>(
    s: &str,
) -> Result<Option<(Profile, T)>, Error> {
    let figment = Config::merge_toml_provider(
        Figment::new(),
        Toml::string(s).nested(),
        Config::DEFAULT_PROFILE,
        true,
    );
    if figment.profiles().any(|p| p == Config::DEFAULT_PROFILE) {
        Ok(Some((Config::DEFAULT_PROFILE, figment.select(Config::DEFAULT_PROFILE).extract()?)))
    } else {
        Ok(None)
    }
}

impl Provider for Config {
    fn metadata(&self) -> Metadata {
        Metadata::named("Foundry Config")
    }

    #[track_caller]
    fn data(&self) -> Result<Map<Profile, Dict>, figment::Error> {
        let mut data = Serialized::defaults(self).data()?;
        let root = Value::serialize(&self.root)?;
        let labels = Value::serialize(&self.labels)?;
        if let Some(entry) = data.get_mut(&Self::DEFAULT_PROFILE) {
            entry.insert("root".to_string(), root.clone());
            entry.insert("labels".to_string(), labels.clone());
            normalize_legacy_labels_in_profile(entry);
        }
        if let Some(entry) = data.get_mut(&self.profile) {
            entry.insert("root".to_string(), root);
            entry.insert("labels".to_string(), labels);
            normalize_legacy_labels_in_profile(entry);
        }
        Ok(data)
    }

    fn profile(&self) -> Option<Profile> {
        Some(self.profile.clone())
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
            initial_balance: U256::from((1u128 << 96) - 1),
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

/// Variants for selecting the [`Solc`] instance
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum SolcReq {
    /// Requires a specific solc version, that's either already installed (via `svm`) or will be
    /// auto installed (via `svm`)
    Version(Version),
    /// Requires an exact Solar release, written as `solar:<version>`.
    ///
    /// Uses the release installed in `~/.foundry/solar/<version>`, and otherwise downloads and
    /// verifies it.
    Solar(
        #[serde(
            serialize_with = "serialize_solar_req",
            deserialize_with = "deserialize_solar_req"
        )]
        Version,
    ),
    /// Path to an existing local solc installation, or an executable name on `PATH`.
    Local(PathBuf),
}

fn serialize_solar_req<S: Serializer>(version: &Version, serializer: S) -> Result<S::Ok, S::Error> {
    serializer.collect_str(&format_args!("solar:{version}"))
}

fn deserialize_solar_req<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Version, D::Error> {
    let req = String::deserialize(deserializer)?;
    parse_solar_pin(&req).ok_or_else(|| de::Error::custom("not a Solar pin"))
}

/// Parses `solar:<version>`, which must name a downloadable release that reports its Solar
/// version, so 0.2.0 or later without pre-release or build metadata.
fn parse_solar_pin(req: &str) -> Option<Version> {
    let version = Version::parse(req.strip_prefix("solar:")?).ok()?;
    (version >= Version::new(0, 2, 0) && version.pre.is_empty() && version.build.is_empty())
        .then_some(version)
}

/// Returns whether a restriction's `compiler` selects solc releases: `solc` or a version.
fn restriction_selects_solc_releases(solc: &SolcReq) -> bool {
    matches!(solc, SolcReq::Version(_)) || *solc == SolcReq::Local("solc".into())
}

/// Returns what identifies the compiler a restriction names, without installing it: the end of
/// the build metadata of its versions, or [`SVM_BUILD`] for solc releases.
fn restriction_build(solc: &SolcReq) -> Result<BuildMetadata, SolcError> {
    let build = match solc {
        _ if restriction_selects_solc_releases(solc) => SVM_BUILD.to_string(),
        SolcReq::Solar(version) => format!("solar.{version}"),
        SolcReq::Version(_) | SolcReq::Local(_) => solc.try_version()?.build.to_string(),
    };
    if let SolcReq::Local(path) = solc
        && build.is_empty()
    {
        return Err(SolcError::msg(format!(
            "compiler {} in `compilation_restrictions` must report build metadata, which tells \
             it apart from solc releases",
            path.display()
        )));
    }
    BuildMetadata::new(&build).map_err(SolcError::msg)
}

fn resolve_solc_path(solc: &Path) -> Result<PathBuf, SolcError> {
    if solc.is_file() {
        Ok(solc.to_path_buf())
    } else if solc.to_str().is_some_and(|solc| solc.starts_with("solar:")) {
        Err(SolcError::msg(format!(
            "invalid Solar pin {solc:?}, expected `solar:<version>` naming a release 0.2.0 or \
             later, without pre-release or build metadata"
        )))
    } else {
        which::which(solc).map_err(|_| SolcError::msg(format!("`solc` {solc:?} does not exist")))
    }
}

impl SolcReq {
    /// Tries to get the solc version from the `SolcReq`
    ///
    /// If the `SolcReq` is a `Version` it will return the version, if it's a path to a binary it
    /// will try to get the version from the binary. A Solar pin returns the version of the
    /// installed release, and never downloads it.
    pub fn try_version(&self) -> Result<Version, SolcError> {
        match self {
            Self::Version(version) => Ok(version.clone()),
            Self::Solar(version) => Solc::find_installed_solar(version)
                .map(|solar| solar.version)
                .ok_or_else(|| SolcError::msg(format!("solar {version} is not installed"))),
            Self::Local(path) => Solc::new(resolve_solc_path(path)?).map(|solc| solc.version),
        }
    }

    /// Returns whether this is Solar, either a Solar pin or an executable that reports a Solar
    /// version.
    pub fn is_solar(&self) -> bool {
        matches!(self, Self::Solar(_))
            || self.try_version().is_ok_and(|version| version.build.as_str().contains("solar"))
    }
}

impl<T: AsRef<str>> From<T> for SolcReq {
    fn from(s: T) -> Self {
        let s = s.as_ref();
        if let Ok(v) = Version::from_str(s) {
            Self::Version(v)
        } else if let Some(v) = parse_solar_pin(s) {
            Self::Solar(v)
        } else {
            Self::Local(s.into())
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

fn canonic(path: impl Into<PathBuf>) -> PathBuf {
    let path = path.into();
    foundry_compilers::utils::canonicalize(&path).unwrap_or(path)
}

fn root_default() -> PathBuf {
    ".".into()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        cache::{CachedChains, CachedEndpoints},
        endpoints::RpcEndpointType,
        etherscan::{EtherscanApiKey, ResolvedEtherscanConfigs},
        fmt::IndentStyle,
    };
    use NamedChain::Moonbeam;
    use endpoints::{RpcAuth, RpcEndpointConfig};
    use figment::error::Kind::InvalidType;
    use foundry_compilers::artifacts::{
        ModelCheckerEngine, YulDetails,
        vyper::{VyperOptimizationLevel, VyperOptimizationMode, VyperVenomSettings},
    };
    use foundry_evm_hardforks::{TempoHardfork, latest_active_tempo_hardfork};
    use similar_asserts::assert_eq;
    use soldeer_core::remappings::RemappingsLocation;
    use std::{
        collections::BTreeSet,
        fs::File,
        io::{self, Write},
        num::NonZeroUsize,
    };
    use tempfile::tempdir;

    #[cfg(feature = "base")]
    use foundry_evm_hardforks::BaseUpgrade;

    // Helper function to clear `__warnings` in config, since it will be populated during loading
    // from file, causing testing problem when comparing to those created from `default()`, etc.
    fn clear_warning(config: &mut Config) {
        config.warnings = vec![];
    }

    fn mark_serialized_invariant_provenance(config: &mut Config) {
        config.invariant.corpus_random_sequence_weight_configured = true;
        config.invariant.workers_configured = true;
    }

    #[test]
    fn project_remappings_alias_relative_filesystem_contexts_in_place() {
        let root = tempdir().unwrap();
        let project = root.path().join("project");
        fs::create_dir(&project).unwrap();
        let internal_dependency = project.join("dependency");
        fs::create_dir(&internal_dependency).unwrap();
        let dependency = root.path().join("dependency");
        let absolute_dependency = root.path().join("absolute-dependency");
        fs::create_dir(&dependency).unwrap();
        fs::create_dir(&absolute_dependency).unwrap();

        let global_before = Remapping {
            context: None,
            name: "global-before/".into(),
            path: "lib/global-before/".into(),
        };
        let relative = Remapping {
            context: Some(format!("../dependency{}", std::path::MAIN_SEPARATOR)),
            name: "relative/".into(),
            path: "lib/relative/".into(),
        };
        let absolute = Remapping {
            context: Some(format!(
                "{}{}",
                absolute_dependency.display(),
                std::path::MAIN_SEPARATOR
            )),
            name: "absolute/".into(),
            path: "lib/absolute/".into(),
        };
        let missing = Remapping {
            context: Some(format!("missing{}", std::path::MAIN_SEPARATOR)),
            name: "missing/".into(),
            path: "lib/missing/".into(),
        };
        let global_after = Remapping {
            context: None,
            name: "global-after/".into(),
            path: "lib/global-after/".into(),
        };
        let internal = Remapping {
            context: Some(format!("dependency{}", std::path::MAIN_SEPARATOR)),
            name: "internal/".into(),
            path: "lib/internal/".into(),
        };
        let mut config = Config::with_root(&project);
        config.remappings = [
            global_before.clone(),
            internal.clone(),
            relative.clone(),
            absolute.clone(),
            missing.clone(),
            global_after.clone(),
        ]
        .map(Into::into)
        .into();

        let mut absolute_alias = relative.clone();
        let absolute_context = config.root.parent().unwrap().join("dependency");
        #[cfg(windows)]
        let absolute_context = PathBuf::from_slash(absolute_context.to_string_lossy());
        let mut absolute_context = absolute_context.display().to_string();
        absolute_context.push(std::path::MAIN_SEPARATOR);
        absolute_alias.context = Some(absolute_context);
        assert_eq!(
            config.project_remappings(),
            vec![
                global_before,
                internal,
                relative,
                absolute_alias,
                absolute,
                missing,
                global_after
            ]
        );
    }

    #[test]
    fn default_sender() {
        assert_eq!(Config::DEFAULT_SENDER, address!("0x1804c8AB1F12E6bbf3894d4083f33e07309d1f38"));
    }

    #[test]
    fn test_caching() {
        let mut config = Config::default();
        let chain_id = NamedChain::Mainnet;
        let url = "https://eth-mainnet.alchemyapi";
        assert!(config.enable_caching(url, chain_id));

        config.no_storage_caching = true;
        assert!(!config.enable_caching(url, chain_id));

        config.no_storage_caching = false;
        assert!(!config.enable_caching(url, NamedChain::Dev));
    }

    #[test]
    fn test_fork_state_by_number_config() {
        figment::Jail::expect_with(|jail| {
            assert!(!Config::load().unwrap().fork_state_by_number);
            jail.create_file(
                "foundry.toml",
                r"
                [profile.default]
                fork_state_by_number = true
                no_storage_caching = true

                [profile.ci]
                fork_state_by_number = false
                ",
            )?;
            let config = Config::load().unwrap();
            assert!(config.fork_state_by_number);
            assert!(config.no_storage_caching);

            jail.set_env("FOUNDRY_PROFILE", "ci");
            let config = Config::load().unwrap();
            assert!(!config.fork_state_by_number);
            assert!(config.no_storage_caching);
            Ok(())
        });
    }

    #[test]
    fn test_fork_state_by_number_environment() {
        figment::Jail::expect_with(|jail| {
            jail.create_file("foundry.toml", "[profile.default]\nfork_state_by_number = true\n")?;
            jail.set_env("FOUNDRY_FORK_STATE_BY_NUMBER", "false");
            assert!(!Config::load().unwrap().fork_state_by_number);
            jail.create_file("foundry.toml", "[profile.default]\nfork_state_by_number = false\n")?;
            jail.set_env("FOUNDRY_FORK_STATE_BY_NUMBER", "true");
            assert!(Config::load().unwrap().fork_state_by_number);
            jail.set_env("FOUNDRY_FORK_STATE_BY_NUMBER", "invalid");
            assert!(Config::load().is_err());
            Ok(())
        });
    }

    #[test]
    fn test_chain_alias() {
        figment::Jail::expect_with(|jail| {
            jail.create_file("foundry.toml", "[profile.default]\nchain = 1\n")?;
            let config = Config::load().unwrap();
            assert_eq!(config.chain, Some(Chain::mainnet()));
            assert_eq!(config.warnings, vec![]);

            jail.create_file(
                "foundry.toml",
                "[profile.default]\nchain_id = 1\n\n[profile.ci]\nchain = 5\n",
            )?;
            jail.set_env("FOUNDRY_PROFILE", "ci");
            assert_eq!(Config::load().unwrap().chain, Some(Chain::goerli()));

            jail.set_env("FOUNDRY_CHAIN", "10");
            assert_eq!(Config::load().unwrap().chain, Some(Chain::optimism_mainnet()));
            jail.set_env("FOUNDRY_CHAIN_ID", "");
            assert_eq!(Config::load().unwrap().chain, Some(Chain::optimism_mainnet()));
            jail.set_env("FOUNDRY_CHAIN_ID", "137");
            assert_eq!(Config::load().unwrap().chain, Some(Chain::from_id(137)));

            jail.clear_env();
            jail.set_env("foundry_chain", "10");
            assert_eq!(Config::load().unwrap().chain, Some(Chain::optimism_mainnet()));

            jail.clear_env();
            jail.create_file("base.toml", "[profile.default]\nchain = 1\n")?;
            jail.create_file(
                "foundry.toml",
                "[profile.default]\nextends = { path = \"base.toml\", strategy = \"no-collision\" }\nchain-id = 10\n",
            )?;
            assert!(Config::load().unwrap_err().to_string().contains("Key collision"));

            jail.create_file("base.toml", "[profile.default]\nchain_id = 1\n")?;
            jail.create_file(
                "foundry.toml",
                "[profile.default]\nextends = { path = \"base.toml\", strategy = \"replace-arrays\" }\nchain = 5\n",
            )?;
            assert_eq!(Config::load().unwrap().chain, Some(Chain::goerli()));

            jail.create_file("base.toml", "[profile.default]\nchain = 1\n")?;
            jail.create_file(
                "foundry.toml",
                "[profile.default]\nextends = { path = \"base.toml\", strategy = \"replace-arrays\" }\nchain-id = 10\n",
            )?;
            assert_eq!(Config::load().unwrap().chain, Some(Chain::optimism_mainnet()));
            Ok(())
        });
    }

    #[test]
    fn test_fork_bal_config() {
        figment::Jail::expect_with(|jail| {
            assert!(!Config::load().unwrap().no_fork_bal);
            jail.create_file(
                "foundry.toml",
                r"
                [profile.default]
                no_fork_bal = true
                no_storage_caching = true

                [profile.ci]
                no_fork_bal = false
                ",
            )?;
            let config = Config::load().unwrap();
            assert!(config.no_fork_bal);
            assert!(config.no_storage_caching);

            jail.set_env("FOUNDRY_PROFILE", "ci");
            let config = Config::load().unwrap();
            assert!(!config.no_fork_bal);
            assert!(config.no_storage_caching);
            Ok(())
        });
    }

    #[test]
    fn test_fork_prefetch_config() {
        figment::Jail::expect_with(|jail| {
            assert!(!Config::load().unwrap().fork_prefetch);
            jail.create_file(
                "foundry.toml",
                r"
                [profile.default]
                fork_prefetch = true

                [profile.ci]
                fork_prefetch = false
                ",
            )?;
            assert!(Config::load().unwrap().fork_prefetch);
            jail.set_env("FOUNDRY_PROFILE", "ci");
            assert!(!Config::load().unwrap().fork_prefetch);
            jail.set_env("FOUNDRY_FORK_PREFETCH", "true");
            assert!(Config::load().unwrap().fork_prefetch);
            jail.set_env("FOUNDRY_FORK_PREFETCH", "invalid");
            assert!(Config::load().is_err());
            Ok(())
        });
    }

    #[test]
    fn test_fork_bal_environment() {
        figment::Jail::expect_with(|jail| {
            jail.create_file("foundry.toml", "[profile.default]\nno_fork_bal = true\n")?;
            jail.set_env("FOUNDRY_NO_FORK_BAL", "false");
            assert!(!Config::load().unwrap().no_fork_bal);
            jail.create_file("foundry.toml", "[profile.default]\nno_fork_bal = false\n")?;
            jail.set_env("FOUNDRY_NO_FORK_BAL", "true");
            assert!(Config::load().unwrap().no_fork_bal);
            jail.set_env("FOUNDRY_NO_FORK_BAL", "invalid");
            assert!(Config::load().is_err());
            Ok(())
        });
    }

    #[test]
    fn test_install_dir() {
        figment::Jail::expect_with(|jail| {
            let config = Config::load().unwrap();
            assert_eq!(config.install_lib_dir(), PathBuf::from("lib"));
            jail.create_file(
                "foundry.toml",
                r"
                [profile.default]
                libs = ['node_modules', 'lib']
            ",
            )?;
            let config = Config::load().unwrap();
            assert_eq!(config.install_lib_dir(), PathBuf::from("lib"));

            jail.create_file(
                "foundry.toml",
                r"
                [profile.default]
                libs = ['custom', 'node_modules', 'lib']
            ",
            )?;
            let config = Config::load().unwrap();
            assert_eq!(config.install_lib_dir(), PathBuf::from("custom"));

            Ok(())
        });
    }

    #[test]
    fn test_figment_is_default() {
        figment::Jail::expect_with(|_| {
            let mut default: Config = Config::figment().extract()?;
            let default2 = Config::default();
            default.profile = default2.profile.clone();
            default.profiles = default2.profiles.clone();
            assert_eq!(default, default2);
            Ok(())
        });
    }

    #[test]
    fn figment_profiles() {
        figment::Jail::expect_with(|jail| {
            jail.create_file(
                "foundry.toml",
                r"
                [foo.baz]
                libs = ['node_modules', 'lib']

                [profile.default]
                libs = ['node_modules', 'lib']

                [profile.ci]
                libs = ['node_modules', 'lib']

                [profile.local]
                libs = ['node_modules', 'lib']
            ",
            )?;

            let config = crate::Config::load().unwrap();
            let expected: &[figment::Profile] = &["ci".into(), "default".into(), "local".into()];
            assert_eq!(config.profiles, expected);

            Ok(())
        });
    }

    #[test]
    fn test_default_round_trip() {
        figment::Jail::expect_with(|_| {
            let original = Config::figment();
            let roundtrip = Figment::from(Config::from_provider(&original).unwrap());
            for figment in &[original, roundtrip] {
                let config = Config::from_provider(figment).unwrap();
                assert_eq!(config, Config::default().normalized_optimizer_settings());
            }
            Ok(())
        });
    }

    #[test]
    fn ffi_env_disallowed() {
        figment::Jail::expect_with(|jail| {
            jail.set_env("FOUNDRY_FFI", "true");
            jail.set_env("FFI", "true");
            jail.set_env("DAPP_FFI", "true");
            let config = Config::load().unwrap();
            assert!(!config.ffi);

            Ok(())
        });
    }

    #[test]
    fn test_profile_env() {
        figment::Jail::expect_with(|jail| {
            jail.set_env("FOUNDRY_PROFILE", "default");
            let figment = Config::figment();
            assert_eq!(figment.profile(), "default");

            jail.set_env("FOUNDRY_PROFILE", "hardhat");
            let figment: Figment = Config::hardhat().into();
            assert_eq!(figment.profile(), "hardhat");

            jail.create_file(
                "foundry.toml",
                r"
                [profile.default]
                libs = ['lib']
                [profile.local]
                libs = ['modules']
            ",
            )?;
            jail.set_env("FOUNDRY_PROFILE", "local");
            let config = Config::load().unwrap();
            assert_eq!(config.libs, vec![PathBuf::from("modules")]);

            Ok(())
        });
    }

    #[test]
    fn test_default_test_path() {
        figment::Jail::expect_with(|_| {
            let config = Config::default();
            let paths_config = config.project_paths::<Solc>();
            assert_eq!(paths_config.tests, PathBuf::from(r"test"));
            Ok(())
        });
    }

    #[test]
    fn test_custom_src_skips_directory_auto_detection() {
        figment::Jail::expect_with(|jail| {
            fs::create_dir(jail.directory().join("contracts")).unwrap();

            let config = Config { root: jail.directory().into(), ..Default::default() };
            let figment: Figment = config.into();
            let config = figment.extract::<Config>().unwrap();
            assert_eq!(config.src, PathBuf::from("contracts"));

            let config = Config {
                root: jail.directory().into(),
                src: "custom-src".into(),
                ..Default::default()
            };
            let figment: Figment = config.into();
            let config = figment.extract::<Config>().unwrap();
            assert_eq!(config.src, PathBuf::from("custom-src"));

            Ok(())
        });
    }

    #[test]
    fn test_default_libs() {
        figment::Jail::expect_with(|jail| {
            let config = Config::load().unwrap();
            assert_eq!(config.libs, vec![PathBuf::from("lib")]);

            fs::create_dir_all(jail.directory().join("node_modules")).unwrap();
            let config = Config::load().unwrap();
            assert_eq!(config.libs, vec![PathBuf::from("node_modules")]);

            fs::create_dir_all(jail.directory().join("lib")).unwrap();
            let config = Config::load().unwrap();
            assert_eq!(config.libs, vec![PathBuf::from("lib"), PathBuf::from("node_modules")]);

            Ok(())
        });
    }

    #[test]
    fn test_inheritance_from_default_test_path() {
        figment::Jail::expect_with(|jail| {
            jail.create_file(
                "foundry.toml",
                r#"
                [profile.default]
                test = "defaulttest"
                src  = "defaultsrc"
                libs = ['lib', 'node_modules']

                [profile.custom]
                src = "customsrc"
            "#,
            )?;

            let config = Config::load().unwrap();
            assert_eq!(config.src, PathBuf::from("defaultsrc"));
            assert_eq!(config.libs, vec![PathBuf::from("lib"), PathBuf::from("node_modules")]);

            jail.set_env("FOUNDRY_PROFILE", "custom");
            let config = Config::load().unwrap();
            assert_eq!(config.src, PathBuf::from("customsrc"));
            assert_eq!(config.test, PathBuf::from("defaulttest"));
            assert_eq!(config.libs, vec![PathBuf::from("lib"), PathBuf::from("node_modules")]);

            Ok(())
        });
    }

    #[test]
    fn test_custom_test_path() {
        figment::Jail::expect_with(|jail| {
            jail.create_file(
                "foundry.toml",
                r#"
                [profile.default]
                test = "mytest"
            "#,
            )?;

            let config = Config::load().unwrap();
            let paths_config = config.project_paths::<Solc>();
            assert_eq!(paths_config.tests, PathBuf::from(r"mytest"));
            Ok(())
        });
    }

    #[test]
    fn test_remappings() {
        figment::Jail::expect_with(|jail| {
            jail.create_file(
                "foundry.toml",
                r#"
                [profile.default]
                src = "some-source"
                out = "some-out"
                cache = true
            "#,
            )?;
            let config = Config::load().unwrap();
            assert!(config.remappings.is_empty());

            jail.create_file(
                "remappings.txt",
                r"
                file-ds-test/=lib/ds-test/
                file-other/=lib/other/
            ",
            )?;

            let config = Config::load().unwrap();
            assert_eq!(
                config.remappings,
                vec![
                    Remapping::from_str("file-ds-test/=lib/ds-test/").unwrap().into(),
                    Remapping::from_str("file-other/=lib/other/").unwrap().into(),
                ],
            );

            jail.set_env("DAPP_REMAPPINGS", "ds-test=lib/ds-test/\nother/=lib/other/");
            let config = Config::load().unwrap();

            assert_eq!(
                config.remappings,
                vec![
                    // From environment (should have precedence over remapping.txt)
                    Remapping::from_str("ds-test=lib/ds-test/").unwrap().into(),
                    Remapping::from_str("other/=lib/other/").unwrap().into(),
                    // From remapping.txt (should have less precedence than remapping.txt)
                    Remapping::from_str("file-ds-test/=lib/ds-test/").unwrap().into(),
                    Remapping::from_str("file-other/=lib/other/").unwrap().into(),
                ],
            );

            Ok(())
        });
    }

    #[test]
    fn test_remappings_override() {
        figment::Jail::expect_with(|jail| {
            jail.create_file(
                "foundry.toml",
                r#"
                [profile.default]
                src = "some-source"
                out = "some-out"
                cache = true
            "#,
            )?;
            let config = Config::load().unwrap();
            assert!(config.remappings.is_empty());

            jail.create_file(
                "remappings.txt",
                r"
                ds-test/=lib/ds-test/
                other/=lib/other/
            ",
            )?;

            let config = Config::load().unwrap();
            assert_eq!(
                config.remappings,
                vec![
                    Remapping::from_str("ds-test/=lib/ds-test/").unwrap().into(),
                    Remapping::from_str("other/=lib/other/").unwrap().into(),
                ],
            );

            jail.set_env("DAPP_REMAPPINGS", "ds-test/=lib/ds-test/src/\nenv-lib/=lib/env-lib/");
            let config = Config::load().unwrap();

            // Remappings should now be:
            // - ds-test from environment (lib/ds-test/src/)
            // - other from remappings.txt (lib/other/)
            // - env-lib from environment (lib/env-lib/)
            assert_eq!(
                config.remappings,
                vec![
                    Remapping::from_str("ds-test/=lib/ds-test/src/").unwrap().into(),
                    Remapping::from_str("env-lib/=lib/env-lib/").unwrap().into(),
                    Remapping::from_str("other/=lib/other/").unwrap().into(),
                ],
            );

            // contains additional remapping to the source dir
            assert_eq!(
                config.get_all_remappings().collect::<Vec<_>>(),
                vec![
                    Remapping::from_str("ds-test/=lib/ds-test/src/").unwrap(),
                    Remapping::from_str("env-lib/=lib/env-lib/").unwrap(),
                    Remapping::from_str("other/=lib/other/").unwrap(),
                ],
            );

            Ok(())
        });
    }

    #[test]
    fn test_can_update_libs() {
        figment::Jail::expect_with(|jail| {
            jail.create_file(
                "foundry.toml",
                r#"
                [profile.default]
                libs = ["node_modules"]
            "#,
            )?;

            let mut config = Config::load().unwrap();
            config.libs.push("libs".into());
            config.update_libs().unwrap();

            let config = Config::load().unwrap();
            assert_eq!(config.libs, vec![PathBuf::from("node_modules"), PathBuf::from("libs"),]);
            Ok(())
        });
    }

    #[test]
    fn test_large_gas_limit() {
        figment::Jail::expect_with(|jail| {
            let gas = u64::MAX;
            jail.create_file(
                "foundry.toml",
                &format!(
                    r#"
                [profile.default]
                gas_limit = "{gas}"
            "#
                ),
            )?;

            let config = Config::load().unwrap();
            assert_eq!(
                config,
                Config {
                    gas_limit: gas.into(),
                    ..Config::default().normalized_optimizer_settings()
                }
            );

            Ok(())
        });
    }

    #[test]
    #[should_panic]
    fn test_toml_file_parse_failure() {
        figment::Jail::expect_with(|jail| {
            jail.create_file(
                "foundry.toml",
                r#"
                [profile.default]
                eth_rpc_url = "https://example.com/
            "#,
            )?;

            let _config = Config::load().unwrap();

            Ok(())
        });
    }

    #[test]
    #[should_panic]
    fn test_toml_file_non_existing_config_var_failure() {
        figment::Jail::expect_with(|jail| {
            jail.set_env("FOUNDRY_CONFIG", "this config does not exist");

            let _config = Config::load().unwrap();

            Ok(())
        });
    }

    #[test]
    fn test_resolve_etherscan_with_chain() {
        figment::Jail::expect_with(|jail| {
            let env_key = "__BSC_ETHERSCAN_API_KEY";
            let env_value = "env value";
            jail.create_file(
                "foundry.toml",
                r#"
                [profile.default]

                [etherscan]
                bsc = { key = "${__BSC_ETHERSCAN_API_KEY}", url = "https://api.bscscan.com/api" }
            "#,
            )?;

            let config = Config::load().unwrap();
            assert!(
                config
                    .get_etherscan_config_with_chain(Some(NamedChain::BinanceSmartChain.into()))
                    .is_err()
            );

            unsafe {
                std::env::set_var(env_key, env_value);
            }

            assert_eq!(
                config
                    .get_etherscan_config_with_chain(Some(NamedChain::BinanceSmartChain.into()))
                    .unwrap()
                    .unwrap()
                    .key,
                env_value
            );

            let mut with_key = config;
            with_key.etherscan_api_key = Some("via etherscan_api_key".to_string());

            assert_eq!(
                with_key
                    .get_etherscan_config_with_chain(Some(NamedChain::BinanceSmartChain.into()))
                    .unwrap()
                    .unwrap()
                    .key,
                "via etherscan_api_key"
            );

            unsafe {
                std::env::remove_var(env_key);
            }
            Ok(())
        });
    }

    #[test]
    fn test_resolve_etherscan() {
        figment::Jail::expect_with(|jail| {
            jail.create_file(
                "foundry.toml",
                r#"
                [profile.default]

                [etherscan]
                mainnet = { key = "FX42Z3BBJJEWXWGYV2X1CIPRSCN" }
                moonbeam = { key = "${_CONFIG_ETHERSCAN_MOONBEAM}" }
            "#,
            )?;

            let config = Config::load().unwrap();

            assert!(config.etherscan.clone().resolved().has_unresolved());

            jail.set_env("_CONFIG_ETHERSCAN_MOONBEAM", "123456789");

            let configs = config.etherscan.resolved();
            assert!(!configs.has_unresolved());

            let mb_urls = Moonbeam.etherscan_urls().unwrap();
            let mainnet_urls = NamedChain::Mainnet.etherscan_urls().unwrap();
            assert_eq!(
                configs,
                ResolvedEtherscanConfigs::new([
                    (
                        "mainnet",
                        ResolvedEtherscanConfig {
                            api_url: mainnet_urls.0.to_string(),
                            chain: Some(NamedChain::Mainnet.into()),
                            browser_url: Some(mainnet_urls.1.to_string()),
                            key: "FX42Z3BBJJEWXWGYV2X1CIPRSCN".to_string(),
                        }
                    ),
                    (
                        "moonbeam",
                        ResolvedEtherscanConfig {
                            api_url: mb_urls.0.to_string(),
                            chain: Some(Moonbeam.into()),
                            browser_url: Some(mb_urls.1.to_string()),
                            key: "123456789".to_string(),
                        }
                    ),
                ])
            );

            Ok(())
        });
    }

    #[test]
    fn test_resolve_etherscan_with_versions() {
        figment::Jail::expect_with(|jail| {
            jail.create_file(
                "foundry.toml",
                r#"
                [profile.default]

                [etherscan]
                mainnet = { key = "FX42Z3BBJJEWXWGYV2X1CIPRSCN", api_version = "v2" }
                moonbeam = { key = "${_CONFIG_ETHERSCAN_MOONBEAM}", api_version = "v1" }
            "#,
            )?;

            let config = Config::load().unwrap();

            assert!(config.etherscan.clone().resolved().has_unresolved());

            jail.set_env("_CONFIG_ETHERSCAN_MOONBEAM", "123456789");

            let configs = config.etherscan.resolved();
            assert!(!configs.has_unresolved());

            let mb_urls = Moonbeam.etherscan_urls().unwrap();
            let mainnet_urls = NamedChain::Mainnet.etherscan_urls().unwrap();
            assert_eq!(
                configs,
                ResolvedEtherscanConfigs::new([
                    (
                        "mainnet",
                        ResolvedEtherscanConfig {
                            api_url: mainnet_urls.0.to_string(),
                            chain: Some(NamedChain::Mainnet.into()),
                            browser_url: Some(mainnet_urls.1.to_string()),
                            key: "FX42Z3BBJJEWXWGYV2X1CIPRSCN".to_string(),
                        }
                    ),
                    (
                        "moonbeam",
                        ResolvedEtherscanConfig {
                            api_url: mb_urls.0.to_string(),
                            chain: Some(Moonbeam.into()),
                            browser_url: Some(mb_urls.1.to_string()),
                            key: "123456789".to_string(),
                        }
                    ),
                ])
            );

            Ok(())
        });
    }

    #[test]
    fn test_resolve_etherscan_chain_id() {
        figment::Jail::expect_with(|jail| {
            jail.create_file(
                "foundry.toml",
                r#"
                [profile.default]
                chain_id = "sepolia"

                [etherscan]
                sepolia = { key = "FX42Z3BBJJEWXWGYV2X1CIPRSCN" }
            "#,
            )?;

            let config = Config::load().unwrap();
            let etherscan = config.get_etherscan_config().unwrap().unwrap();
            assert_eq!(etherscan.chain, Some(NamedChain::Sepolia.into()));
            assert_eq!(etherscan.key, "FX42Z3BBJJEWXWGYV2X1CIPRSCN");

            Ok(())
        });
    }

    // any invalid entry invalidates whole [etherscan] sections
    #[test]
    fn test_resolve_etherscan_with_invalid_name() {
        figment::Jail::expect_with(|jail| {
            jail.create_file(
                "foundry.toml",
                r#"
                [etherscan]
                mainnet = { key = "FX42Z3BBJJEWXWGYV2X1CIPRSCN" }
                an_invalid_name = { key = "FX42Z3BBJJEWXWGYV2X1CIPRSCN" }
            "#,
            )?;

            let config = Config::load().unwrap();
            let etherscan_config = config.get_etherscan_config();
            assert!(etherscan_config.is_none());

            Ok(())
        });
    }

    #[test]
    fn test_resolve_rpc_url() {
        figment::Jail::expect_with(|jail| {
            jail.create_file(
                "foundry.toml",
                r#"
                [profile.default]
                [rpc_endpoints]
                optimism = "https://example.com/"
                mainnet = "${_CONFIG_MAINNET}"
            "#,
            )?;
            jail.set_env("_CONFIG_MAINNET", "https://eth-mainnet.alchemyapi.io/v2/123455");

            let mut config = Config::load().unwrap();
            assert_eq!("http://localhost:8545", config.get_rpc_url_or_localhost_http().unwrap());

            config.eth_rpc_url = Some("mainnet".to_string());
            assert_eq!(
                "https://eth-mainnet.alchemyapi.io/v2/123455",
                config.get_rpc_url_or_localhost_http().unwrap()
            );

            config.eth_rpc_url = Some("optimism".to_string());
            assert_eq!("https://example.com/", config.get_rpc_url_or_localhost_http().unwrap());

            Ok(())
        })
    }

    #[test]
    fn test_resolve_rpc_url_if_etherscan_set() {
        figment::Jail::expect_with(|jail| {
            jail.create_file(
                "foundry.toml",
                r#"
                [profile.default]
                etherscan_api_key = "dummy"
                [rpc_endpoints]
                optimism = "https://example.com/"
            "#,
            )?;

            let config = Config::load().unwrap();
            assert_eq!("http://localhost:8545", config.get_rpc_url_or_localhost_http().unwrap());

            Ok(())
        })
    }

    #[test]
    fn test_resolve_rpc_url_alias() {
        figment::Jail::expect_with(|jail| {
            jail.create_file(
                "foundry.toml",
                r#"
                [profile.default]
                [rpc_endpoints]
                polygonAmoy = "https://polygon-amoy.g.alchemy.com/v2/${_RESOLVE_RPC_ALIAS}"
            "#,
            )?;
            let mut config = Config::load().unwrap();
            config.eth_rpc_url = Some("polygonAmoy".to_string());
            assert!(config.get_rpc_url().unwrap().is_err());

            jail.set_env("_RESOLVE_RPC_ALIAS", "123455");

            let mut config = Config::load().unwrap();
            config.eth_rpc_url = Some("polygonAmoy".to_string());
            assert_eq!(
                "https://polygon-amoy.g.alchemy.com/v2/123455",
                config.get_rpc_url().unwrap().unwrap()
            );

            Ok(())
        })
    }

    #[test]
    fn test_resolve_rpc_aliases() {
        figment::Jail::expect_with(|jail| {
            jail.create_file(
                "foundry.toml",
                r#"
               [profile.default]
               [etherscan]
               arbitrum_alias = { key = "${TEST_RESOLVE_RPC_ALIAS_ARBISCAN}" }
               [rpc_endpoints]
               arbitrum_alias = "https://arb-mainnet.g.alchemy.com/v2/${TEST_RESOLVE_RPC_ALIAS_ARB_ONE}"
            "#,
            )?;

            jail.set_env("TEST_RESOLVE_RPC_ALIAS_ARB_ONE", "123455");
            jail.set_env("TEST_RESOLVE_RPC_ALIAS_ARBISCAN", "123455");

            let config = Config::load().unwrap();

            let config = config.get_etherscan_config_with_chain(Some(NamedChain::Arbitrum.into()));
            assert!(config.is_err());
            assert_eq!(
                config.unwrap_err().to_string(),
                "At least one of `url` or `chain` must be present for Etherscan config with unknown alias `arbitrum_alias`"
            );

            Ok(())
        });
    }

    #[test]
    fn test_resolve_rpc_config() {
        figment::Jail::expect_with(|jail| {
            jail.create_file(
                "foundry.toml",
                r#"
                [rpc_endpoints]
                optimism = "https://example.com/"
                mainnet = { endpoint = "${_CONFIG_MAINNET}", retries = 3, retry_backoff = 1000, compute_units_per_second = 1000 }
            "#,
            )?;
            jail.set_env("_CONFIG_MAINNET", "https://eth-mainnet.alchemyapi.io/v2/123455");

            let config = Config::load().unwrap();
            assert_eq!(
                RpcEndpoints::new([
                    (
                        "optimism",
                        RpcEndpointType::String(RpcEndpointUrl::Url(
                            "https://example.com/".to_string()
                        ))
                    ),
                    (
                        "mainnet",
                        RpcEndpointType::Config(RpcEndpoint {
                            endpoint: RpcEndpointUrl::Env("${_CONFIG_MAINNET}".to_string()),
                            extra_endpoints: vec![],
                            config: RpcEndpointConfig {
                                retries: Some(3),
                                retry_backoff: Some(1000),
                                compute_units_per_second: Some(1000),
                            },
                            auth: None,
                        })
                    ),
                ]),
                config.rpc_endpoints
            );

            let resolved = config.rpc_endpoints.resolved();
            assert_eq!(
                RpcEndpoints::new([
                    (
                        "optimism",
                        RpcEndpointType::String(RpcEndpointUrl::Url(
                            "https://example.com/".to_string()
                        ))
                    ),
                    (
                        "mainnet",
                        RpcEndpointType::Config(RpcEndpoint {
                            endpoint: RpcEndpointUrl::Env("${_CONFIG_MAINNET}".to_string()),
                            extra_endpoints: vec![],
                            config: RpcEndpointConfig {
                                retries: Some(3),
                                retry_backoff: Some(1000),
                                compute_units_per_second: Some(1000),
                            },
                            auth: None,
                        })
                    ),
                ])
                .resolved(),
                resolved
            );
            Ok(())
        })
    }

    #[test]
    fn test_resolve_auth() {
        figment::Jail::expect_with(|jail| {
            jail.create_file(
                "foundry.toml",
                r#"
                [profile.default]
                eth_rpc_url = "optimism"
                [rpc_endpoints]
                optimism = "https://example.com/"
                mainnet = { endpoint = "${_CONFIG_MAINNET}", retries = 3, retry_backoff = 1000, compute_units_per_second = 1000, auth = "Bearer ${_CONFIG_AUTH}" }
            "#,
            )?;

            let config = Config::load().unwrap();

            jail.set_env("_CONFIG_AUTH", "123456");
            jail.set_env("_CONFIG_MAINNET", "https://eth-mainnet.alchemyapi.io/v2/123455");

            assert_eq!(
                RpcEndpoints::new([
                    (
                        "optimism",
                        RpcEndpointType::String(RpcEndpointUrl::Url(
                            "https://example.com/".to_string()
                        ))
                    ),
                    (
                        "mainnet",
                        RpcEndpointType::Config(RpcEndpoint {
                            endpoint: RpcEndpointUrl::Env("${_CONFIG_MAINNET}".to_string()),
                            extra_endpoints: vec![],
                            config: RpcEndpointConfig {
                                retries: Some(3),
                                retry_backoff: Some(1000),
                                compute_units_per_second: Some(1000)
                            },
                            auth: Some(RpcAuth::Env("Bearer ${_CONFIG_AUTH}".to_string())),
                        })
                    ),
                ]),
                config.rpc_endpoints
            );
            let resolved = config.rpc_endpoints.resolved();
            assert_eq!(
                RpcEndpoints::new([
                    (
                        "optimism",
                        RpcEndpointType::String(RpcEndpointUrl::Url(
                            "https://example.com/".to_string()
                        ))
                    ),
                    (
                        "mainnet",
                        RpcEndpointType::Config(RpcEndpoint {
                            endpoint: RpcEndpointUrl::Url(
                                "https://eth-mainnet.alchemyapi.io/v2/123455".to_string()
                            ),
                            extra_endpoints: vec![],
                            config: RpcEndpointConfig {
                                retries: Some(3),
                                retry_backoff: Some(1000),
                                compute_units_per_second: Some(1000)
                            },
                            auth: Some(RpcAuth::Raw("Bearer 123456".to_string())),
                        })
                    ),
                ])
                .resolved(),
                resolved
            );

            Ok(())
        });
    }

    #[test]
    fn test_resolve_endpoints() {
        figment::Jail::expect_with(|jail| {
            jail.create_file(
                "foundry.toml",
                r#"
                [profile.default]
                eth_rpc_url = "optimism"
                [rpc_endpoints]
                optimism = "https://example.com/"
                mainnet = "${_CONFIG_MAINNET}"
                mainnet_2 = "https://eth-mainnet.alchemyapi.io/v2/${_CONFIG_API_KEY1}"
                mainnet_3 = "https://eth-mainnet.alchemyapi.io/v2/${_CONFIG_API_KEY1}/${_CONFIG_API_KEY2}"
            "#,
            )?;

            let config = Config::load().unwrap();

            assert_eq!(config.get_rpc_url().unwrap().unwrap(), "https://example.com/");

            assert!(config.rpc_endpoints.clone().resolved().has_unresolved());

            jail.set_env("_CONFIG_MAINNET", "https://eth-mainnet.alchemyapi.io/v2/123455");
            jail.set_env("_CONFIG_API_KEY1", "123456");
            jail.set_env("_CONFIG_API_KEY2", "98765");

            let endpoints = config.rpc_endpoints.resolved();

            assert!(!endpoints.has_unresolved());

            assert_eq!(
                endpoints,
                RpcEndpoints::new([
                    ("optimism", RpcEndpointUrl::Url("https://example.com/".to_string())),
                    (
                        "mainnet",
                        RpcEndpointUrl::Url(
                            "https://eth-mainnet.alchemyapi.io/v2/123455".to_string()
                        )
                    ),
                    (
                        "mainnet_2",
                        RpcEndpointUrl::Url(
                            "https://eth-mainnet.alchemyapi.io/v2/123456".to_string()
                        )
                    ),
                    (
                        "mainnet_3",
                        RpcEndpointUrl::Url(
                            "https://eth-mainnet.alchemyapi.io/v2/123456/98765".to_string()
                        )
                    ),
                ])
                .resolved()
            );

            Ok(())
        });
    }

    #[test]
    fn test_extract_etherscan_config() {
        figment::Jail::expect_with(|jail| {
            jail.create_file(
                "foundry.toml",
                r#"
                [profile.default]
                etherscan_api_key = "optimism"

                [etherscan]
                optimism = { key = "https://etherscan-optimism.com/" }
                amoy = { key = "https://etherscan-amoy.com/" }
            "#,
            )?;

            let mut config = Config::load().unwrap();

            let optimism = config.get_etherscan_api_key(Some(NamedChain::Optimism.into()));
            assert_eq!(optimism, Some("https://etherscan-optimism.com/".to_string()));

            config.etherscan_api_key = Some("amoy".to_string());

            let amoy = config.get_etherscan_api_key(Some(NamedChain::PolygonAmoy.into()));
            assert_eq!(amoy, Some("https://etherscan-amoy.com/".to_string()));

            Ok(())
        });
    }

    #[test]
    fn test_extract_etherscan_config_by_chain() {
        figment::Jail::expect_with(|jail| {
            jail.create_file(
                "foundry.toml",
                r#"
                [profile.default]

                [etherscan]
                amoy = { key = "https://etherscan-amoy.com/", chain = 80002 }
            "#,
            )?;

            let config = Config::load().unwrap();

            let amoy = config
                .get_etherscan_config_with_chain(Some(NamedChain::PolygonAmoy.into()))
                .unwrap()
                .unwrap();
            assert_eq!(amoy.key, "https://etherscan-amoy.com/".to_string());

            Ok(())
        });
    }

    #[test]
    fn test_extract_etherscan_config_by_chain_with_url() {
        figment::Jail::expect_with(|jail| {
            jail.create_file(
                "foundry.toml",
                r#"
                [profile.default]

                [etherscan]
                amoy = { key = "https://etherscan-amoy.com/", chain = 80002 , url =  "https://verifier-url.com/"}
            "#,
            )?;

            let config = Config::load().unwrap();

            let amoy = config
                .get_etherscan_config_with_chain(Some(NamedChain::PolygonAmoy.into()))
                .unwrap()
                .unwrap();
            assert_eq!(amoy.key, "https://etherscan-amoy.com/".to_string());
            assert_eq!(amoy.api_url, "https://verifier-url.com/".to_string());

            Ok(())
        });
    }

    #[test]
    fn test_extract_etherscan_config_by_chain_and_alias() {
        figment::Jail::expect_with(|jail| {
            jail.create_file(
                "foundry.toml",
                r#"
                [profile.default]
                eth_rpc_url = "amoy"

                [etherscan]
                amoy = { key = "https://etherscan-amoy.com/" }

                [rpc_endpoints]
                amoy = "https://polygon-amoy.g.alchemy.com/v2/amoy"
            "#,
            )?;

            let config = Config::load().unwrap();

            let amoy = config.get_etherscan_config_with_chain(None).unwrap().unwrap();
            assert_eq!(amoy.key, "https://etherscan-amoy.com/".to_string());

            let amoy_rpc = config.get_rpc_url().unwrap().unwrap();
            assert_eq!(amoy_rpc, "https://polygon-amoy.g.alchemy.com/v2/amoy");
            Ok(())
        });
    }

    #[test]
    fn test_toml_file() {
        figment::Jail::expect_with(|jail| {
            jail.create_file(
                "foundry.toml",
                r#"
                [profile.default]
                src = "some-source"
                out = "some-out"
                cache = true
                eth_rpc_url = "https://example.com/"
                verbosity = 3
                remappings = ["ds-test=lib/ds-test/"]
                via_ir = true
                rpc_storage_caching = { chains = [1, "optimism", 999999], endpoints = "all"}
                use_literal_content = false
                bytecode_hash = "ipfs"
                cbor_metadata = true
                revert_strings = "strip"
                allow_paths = ["allow", "paths"]
                build_info_path = "build-info"
                always_use_create_2_factory = true

                [rpc_endpoints]
                optimism = "https://example.com/"
                mainnet = "${RPC_MAINNET}"
                mainnet_2 = "https://eth-mainnet.alchemyapi.io/v2/${API_KEY}"
                mainnet_3 = "https://eth-mainnet.alchemyapi.io/v2/${API_KEY}/${ANOTHER_KEY}"
            "#,
            )?;

            let config = Config::load().unwrap();
            assert_eq!(
                config,
                Config {
                    src: "some-source".into(),
                    out: "some-out".into(),
                    cache: true,
                    eth_rpc_url: Some("https://example.com/".to_string()),
                    remappings: vec![Remapping::from_str("ds-test=lib/ds-test/").unwrap().into()],
                    verbosity: 3,
                    via_ir: true,
                    rpc_storage_caching: StorageCachingConfig {
                        chains: CachedChains::Chains(vec![
                            Chain::mainnet(),
                            Chain::optimism_mainnet(),
                            Chain::from_id(999999)
                        ]),
                        endpoints: CachedEndpoints::All,
                        path: None,
                    },
                    use_literal_content: false,
                    bytecode_hash: BytecodeHash::Ipfs,
                    cbor_metadata: true,
                    revert_strings: Some(RevertStrings::Strip),
                    allow_paths: vec![PathBuf::from("allow"), PathBuf::from("paths")],
                    rpc_endpoints: RpcEndpoints::new([
                        ("optimism", RpcEndpointUrl::Url("https://example.com/".to_string())),
                        ("mainnet", RpcEndpointUrl::Env("${RPC_MAINNET}".to_string())),
                        (
                            "mainnet_2",
                            RpcEndpointUrl::Env(
                                "https://eth-mainnet.alchemyapi.io/v2/${API_KEY}".to_string()
                            )
                        ),
                        (
                            "mainnet_3",
                            RpcEndpointUrl::Env(
                                "https://eth-mainnet.alchemyapi.io/v2/${API_KEY}/${ANOTHER_KEY}"
                                    .to_string()
                            )
                        ),
                    ]),
                    build_info_path: Some("build-info".into()),
                    always_use_create_2_factory: true,
                    ..Config::default().normalized_optimizer_settings()
                }
            );

            Ok(())
        });
    }

    #[test]
    fn test_load_remappings() {
        figment::Jail::expect_with(|jail| {
            jail.create_file(
                "foundry.toml",
                r"
                [profile.default]
                remappings = ['nested/=lib/nested/']
            ",
            )?;

            let config = Config::load_with_root(jail.directory()).unwrap();
            assert_eq!(
                config.remappings,
                vec![Remapping::from_str("nested/=lib/nested/").unwrap().into()]
            );

            Ok(())
        });
    }

    #[test]
    fn test_load_full_toml() {
        figment::Jail::expect_with(|jail| {
            jail.create_file(
                "foundry.toml",
                r#"
                [profile.default]
                auto_detect_solc = true
                block_base_fee_per_gas = 0
                block_coinbase = '0x0000000000000000000000000000000000000000'
                block_difficulty = 0
                block_prevrandao = '0x0000000000000000000000000000000000000000000000000000000000000000'
                block_number = 1
                fork_state_by_number = false
                block_timestamp = 1
                use_literal_content = false
                bytecode_hash = 'ipfs'
                cbor_metadata = true
                cache = true
                cache_path = 'cache'
                evm_version = 'london'
                extra_output = []
                extra_output_files = []
                always_use_create_2_factory = false
                ffi = false
                force = false
                gas_limit = 9223372036854775807
                gas_price = 0
                gas_reports = ['*']
                ignored_error_codes = [1878]
                ignored_warnings_from = ["something"]
                deny = "never"
                initial_balance = '0xffffffffffffffffffffffff'
                libraries = []
                libs = ['lib']
                memory_limit = 134217728
                names = false
                no_storage_caching = false
                no_fork_bal = false
                fork_prefetch = false
                no_rpc_rate_limit = false
                offline = false
                optimizer = true
                optimizer_runs = 200
                out = 'out'
                remappings = ['nested/=lib/nested/']
                sender = '0x1804c8AB1F12E6bbf3894d4083f33e07309d1f38'
                sizes = false
                sparse_mode = false
                src = 'src'
                test = 'test'
                tx_origin = '0x1804c8AB1F12E6bbf3894d4083f33e07309d1f38'
                verbosity = 0
                via_ir = false

                [profile.default.rpc_storage_caching]
                chains = 'all'
                endpoints = 'all'

                [rpc_endpoints]
                optimism = "https://example.com/"
                mainnet = "${RPC_MAINNET}"
                mainnet_2 = "https://eth-mainnet.alchemyapi.io/v2/${API_KEY}"

                [fuzz]
                runs = 256
                seed = '0x3e8'
                max_test_rejects = 65536

                [invariant]
                runs = 256
                depth = 500
                workers = 1
                fail_on_revert = false
                call_override = false
                shrink_run_limit = 5000
            "#,
            )?;

            let config = Config::load_with_root(jail.directory()).unwrap();

            assert_eq!(config.ignored_file_paths, vec![PathBuf::from("something")]);
            assert_eq!(config.fuzz.seed, Some(U256::from(1000)));
            assert_eq!(
                config.remappings,
                vec![Remapping::from_str("nested/=lib/nested/").unwrap().into()]
            );

            assert_eq!(
                config.rpc_endpoints,
                RpcEndpoints::new([
                    ("optimism", RpcEndpointUrl::Url("https://example.com/".to_string())),
                    ("mainnet", RpcEndpointUrl::Env("${RPC_MAINNET}".to_string())),
                    (
                        "mainnet_2",
                        RpcEndpointUrl::Env(
                            "https://eth-mainnet.alchemyapi.io/v2/${API_KEY}".to_string()
                        )
                    ),
                ]),
            );

            Ok(())
        });
    }

    #[test]
    fn test_solc_req() {
        figment::Jail::expect_with(|jail| {
            jail.create_file(
                "foundry.toml",
                r#"
                [profile.default]
                solc_version = "0.8.12"
            "#,
            )?;

            let config = Config::load().unwrap();
            assert_eq!(config.solc, Some(SolcReq::Version(Version::new(0, 8, 12))));

            jail.create_file(
                "foundry.toml",
                r#"
                [profile.default]
                solc = "0.8.12"
            "#,
            )?;

            let config = Config::load().unwrap();
            assert_eq!(config.solc, Some(SolcReq::Version(Version::new(0, 8, 12))));

            jail.create_file(
                "foundry.toml",
                r#"
                [profile.default]
                solc = "path/to/local/solc"
            "#,
            )?;

            let config = Config::load().unwrap();
            assert_eq!(config.solc, Some(SolcReq::Local("path/to/local/solc".into())));

            // A Solar pin survives a round trip, while bare `solar` and malformed pins stay
            // executable names.
            for (solc, expected) in [
                ("solar:0.3.0", SolcReq::Solar(Version::new(0, 3, 0))),
                ("solar:0.3.0-dev", SolcReq::Local("solar:0.3.0-dev".into())),
                ("solar:0.1.8", SolcReq::Local("solar:0.1.8".into())),
                ("solar", SolcReq::Local("solar".into())),
                ("solar:0.3", SolcReq::Local("solar:0.3".into())),
            ] {
                jail.create_file("foundry.toml", &format!("[profile.default]\nsolc = {solc:?}"))?;
                let config = Config::load().unwrap();
                assert_eq!(config.solc, Some(expected.clone()));
                assert_eq!(SolcReq::from(solc), expected);
                assert_eq!(Config::from_provider(&config).unwrap().solc, Some(expected));
            }
            jail.set_env("FOUNDRY_SOLC_VERSION", "solar:0.3.0");
            let config = Config::load().unwrap();
            assert_eq!(config.solc, Some(SolcReq::Solar(Version::new(0, 3, 0))));

            jail.set_env("FOUNDRY_SOLC_VERSION", "0.6.6");
            let config = Config::load().unwrap();
            assert_eq!(config.solc, Some(SolcReq::Version(Version::new(0, 6, 6))));
            Ok(())
        });
    }

    #[test]
    fn test_solc_env_preserves_standalone_sections() {
        for env in ["FOUNDRY_SOLC_VERSION", "DAPP_SOLC_VERSION"] {
            figment::Jail::expect_with(|jail| {
                jail.create_file(
                    "foundry.toml",
                    r#"
                    [profile.default]
                    solc_version = "0.8.12"

                    [profile.ci]
                    solc = "0.8.20"

                    [etherscan]
                    mainnet = { key = "test-key" }

                    [labels]
                    0x0000000000000000000000000000000000000001 = "test-label"

                    [rpc_endpoints]
                    mainnet = "https://example.com"
                "#,
                )?;

                for (profile, version) in [("default", 12), ("ci", 20)] {
                    jail.clear_env();
                    jail.set_env("FOUNDRY_PROFILE", profile);
                    let config = Config::load().unwrap();
                    assert_eq!(config.solc, Some(SolcReq::Version(Version::new(0, 8, version))));

                    jail.set_env(env, "0.6.6");
                    let overridden = Config::load().unwrap();
                    assert_eq!(overridden.solc, Some(SolcReq::Version(Version::new(0, 6, 6))));
                    assert_eq!(overridden.rpc_endpoints, config.rpc_endpoints);
                    assert_eq!(overridden.etherscan, config.etherscan);
                    assert_eq!(overridden.labels, config.labels);
                    assert_eq!(overridden.tracing.labels, config.tracing.labels);
                }

                jail.set_env("DAPP_SOLC_VERSION", "0.7.6");
                jail.set_env("FOUNDRY_SOLC_VERSION", "0.6.6");
                assert_eq!(
                    Config::load().unwrap().solc,
                    Some(SolcReq::Version(Version::new(0, 6, 6))),
                );
                Ok(())
            });
        }
    }

    #[test]
    fn test_legacy_keys_in_standalone_named_profiles() {
        for profile in ["coverage", "fuzz", "lint", "symbolic"] {
            figment::Jail::expect_with(|jail| {
                jail.create_file(
                    "foundry.toml",
                    &format!(
                        r#"
                        [profile.default]
                        solc = "0.8.12"

                        [profile.{profile}]
                        solc_version = "0.8.20"
                        deny_warnings = true
                        labels = {{ "0x0000000000000000000000000000000000000001" = "test-label" }}
                    "#,
                    ),
                )?;
                jail.set_env("FOUNDRY_PROFILE", profile);
                let config = Config::load().unwrap();
                assert_eq!(config.solc, Some(SolcReq::Version(Version::new(0, 8, 20))));
                assert_eq!(config.deny, DenyLevel::Warnings);
                assert_eq!(config.tracing.labels, config.labels);
                assert_eq!(config.labels.len(), 1);

                for env in ["FOUNDRY_SOLC_VERSION", "DAPP_SOLC_VERSION"] {
                    jail.set_env(env, "0.6.6");
                    let overridden = Config::load().unwrap();
                    assert_eq!(overridden.solc, Some(SolcReq::Version(Version::new(0, 6, 6))));
                    jail.clear_env();
                    jail.set_env("FOUNDRY_PROFILE", profile);
                }
                Ok(())
            });
        }
    }

    #[test]
    fn test_legacy_keys_preserve_rpc_aliases() {
        figment::Jail::expect_with(|jail| {
            jail.create_file(
                "foundry.toml",
                r#"
                [rpc_endpoints]
                solc_version = "https://compiler.example.com"
                deny_warnings = "https://warnings.example.com"
            "#,
            )?;

            let config = Config::load().unwrap();
            assert_eq!(
                config.rpc_endpoints,
                RpcEndpoints::new([
                    ("solc_version", RpcEndpointUrl::Url("https://compiler.example.com".into())),
                    ("deny_warnings", RpcEndpointUrl::Url("https://warnings.example.com".into())),
                ]),
            );
            Ok(())
        });
    }

    // ensures the newer `solc` takes precedence over `solc_version`
    #[test]
    fn test_backwards_solc_version() {
        figment::Jail::expect_with(|jail| {
            jail.create_file(
                "foundry.toml",
                r#"
                [default]
                solc = "0.8.12"
                solc_version = "0.8.20"
            "#,
            )?;

            let config = Config::load().unwrap();
            assert_eq!(config.solc, Some(SolcReq::Version(Version::new(0, 8, 12))));

            Ok(())
        });

        figment::Jail::expect_with(|jail| {
            jail.create_file(
                "foundry.toml",
                r#"
                [default]
                solc_version = "0.8.20"
            "#,
            )?;

            let config = Config::load().unwrap();
            assert_eq!(config.solc, Some(SolcReq::Version(Version::new(0, 8, 20))));

            Ok(())
        });
    }

    #[test]
    fn test_toml_casing_file() {
        figment::Jail::expect_with(|jail| {
            jail.create_file(
                "foundry.toml",
                r#"
                [profile.default]
                src = "some-source"
                out = "some-out"
                cache = true
                eth-rpc-url = "https://example.com/"
                evm-version = "berlin"
                auto-detect-solc = false
            "#,
            )?;

            let config = Config::load().unwrap();
            assert_eq!(
                config,
                Config {
                    src: "some-source".into(),
                    out: "some-out".into(),
                    cache: true,
                    eth_rpc_url: Some("https://example.com/".to_string()),
                    auto_detect_solc: false,
                    evm_version: EvmVersion::Berlin,
                    ..Config::default().normalized_optimizer_settings()
                }
            );

            Ok(())
        });
    }

    #[test]
    fn test_output_selection() {
        figment::Jail::expect_with(|jail| {
            jail.create_file(
                "foundry.toml",
                r#"
                [profile.default]
                extra_output = ["metadata", "ir-optimized"]
                extra_output_files = ["metadata"]
            "#,
            )?;

            let config = Config::load().unwrap();

            assert_eq!(
                config.extra_output,
                vec![ContractOutputSelection::Metadata, ContractOutputSelection::IrOptimized]
            );
            assert_eq!(config.extra_output_files, vec![ContractOutputSelection::Metadata]);

            Ok(())
        });
    }

    #[test]
    fn test_precedence() {
        figment::Jail::expect_with(|jail| {
            jail.create_file(
                "foundry.toml",
                r#"
                [profile.default]
                src = "mysrc"
                out = "myout"
                verbosity = 3
            "#,
            )?;

            let config = Config::load().unwrap();
            assert_eq!(
                config,
                Config {
                    src: "mysrc".into(),
                    out: "myout".into(),
                    verbosity: 3,
                    ..Config::default().normalized_optimizer_settings()
                }
            );

            jail.set_env("FOUNDRY_SRC", r"other-src");
            let config = Config::load().unwrap();
            assert_eq!(
                config,
                Config {
                    src: "other-src".into(),
                    out: "myout".into(),
                    verbosity: 3,
                    ..Config::default().normalized_optimizer_settings()
                }
            );

            jail.set_env("FOUNDRY_PROFILE", "foo");
            let val: Result<String, _> = Config::figment().extract_inner("profile");
            assert!(val.is_err());

            Ok(())
        });
    }

    #[test]
    fn test_extract_basic() {
        figment::Jail::expect_with(|jail| {
            jail.create_file(
                "foundry.toml",
                r#"
                [profile.default]
                src = "mysrc"
                out = "myout"
                verbosity = 3
                evm_version = 'berlin'

                [profile.other]
                src = "other-src"
            "#,
            )?;
            let loaded = Config::load().unwrap();
            assert_eq!(loaded.evm_version, EvmVersion::Berlin);
            let base = loaded.into_basic();
            let default = Config::default();
            assert_eq!(
                base,
                BasicConfig {
                    profile: Config::DEFAULT_PROFILE,
                    src: "mysrc".into(),
                    out: "myout".into(),
                    libs: default.libs.clone(),
                    remappings: default.remappings.clone(),
                    network: None,
                }
            );
            jail.set_env("FOUNDRY_PROFILE", r"other");
            let base = Config::figment().extract::<BasicConfig>().unwrap();
            assert_eq!(
                base,
                BasicConfig {
                    profile: Config::DEFAULT_PROFILE,
                    src: "other-src".into(),
                    out: "myout".into(),
                    libs: default.libs.clone(),
                    remappings: default.remappings,
                    network: None,
                }
            );
            Ok(())
        });
    }

    #[test]
    #[should_panic]
    fn test_parse_invalid_fuzz_weight() {
        figment::Jail::expect_with(|jail| {
            jail.create_file(
                "foundry.toml",
                r"
                [fuzz]
                dictionary_weight = 101
            ",
            )?;
            let _config = Config::load().unwrap();
            Ok(())
        });
    }

    #[test]
    fn test_fallback_provider() {
        figment::Jail::expect_with(|jail| {
            jail.create_file(
                "foundry.toml",
                r"
                [fuzz]
                runs = 1
                include_storage = false
                dictionary_weight = 99

                [invariant]
                runs = 420

                [profile.ci.fuzz]
                dictionary_weight = 5

                [profile.ci.invariant]
                runs = 400
            ",
            )?;

            let invariant_default = InvariantConfig::default();
            let config = Config::load().unwrap();

            assert_ne!(config.invariant.runs, config.fuzz.runs);
            assert_eq!(config.invariant.runs, 420);

            assert_ne!(
                config.fuzz.dictionary.include_storage,
                invariant_default.dictionary.include_storage
            );
            assert_eq!(
                config.invariant.dictionary.include_storage,
                config.fuzz.dictionary.include_storage
            );

            assert_ne!(
                config.fuzz.dictionary.dictionary_weight,
                invariant_default.dictionary.dictionary_weight
            );
            assert_eq!(
                config.invariant.dictionary.dictionary_weight,
                config.fuzz.dictionary.dictionary_weight
            );

            jail.set_env("FOUNDRY_PROFILE", "ci");
            let ci_config = Config::load().unwrap();
            assert_eq!(ci_config.fuzz.runs, 1);
            assert_eq!(ci_config.invariant.runs, 400);
            assert_eq!(ci_config.fuzz.dictionary.dictionary_weight, 5);
            assert_eq!(
                ci_config.invariant.dictionary.dictionary_weight,
                config.fuzz.dictionary.dictionary_weight
            );

            Ok(())
        })
    }

    #[test]
    fn test_standalone_profile_sections() {
        figment::Jail::expect_with(|jail| {
            jail.create_file(
                "foundry.toml",
                r#"
                [fuzz]
                runs = 100

                [invariant]
                runs = 120

                [symbolic]
                enabled = true
                max_paths = 12
                storage_layout = "generic"

                [profile.ci.fuzz]
                runs = 420

                [profile.ci.invariant]
                runs = 500

                [profile.ci.symbolic]
                max_paths = 34
                dump_smt = true
            "#,
            )?;

            let config = Config::load().unwrap();
            assert_eq!(config.fuzz.runs, 100);
            assert_eq!(config.invariant.runs, 120);
            assert!(config.symbolic.enabled);
            assert_eq!(config.symbolic.max_paths, 12);
            assert_eq!(config.symbolic.storage_layout, SymbolicStorageLayout::Generic);
            assert!(!config.symbolic.dump_smt);

            jail.set_env("FOUNDRY_PROFILE", "ci");
            let config = Config::load().unwrap();
            assert_eq!(config.fuzz.runs, 420);
            assert_eq!(config.invariant.runs, 500);
            assert!(config.symbolic.enabled);
            assert_eq!(config.symbolic.max_paths, 34);
            assert_eq!(config.symbolic.storage_layout, SymbolicStorageLayout::Generic);
            assert!(config.symbolic.dump_smt);

            Ok(())
        });
    }

    #[test]
    fn rejects_numbers_without_digits() {
        let keys = [
            "initial_balance",
            "block_number",
            "block_timestamp",
            "fuzz.seed",
            "fuzz.dictionary_weight",
        ];
        let expected = "cannot parse integer from empty string";
        for key in keys {
            // An empty env var is ignored, so only the other values reach the deserializer there.
            for value in ["", "0x", "0X", "0b", "0x_", "_"] {
                figment::Jail::expect_with(|jail| {
                    jail.create_file(
                        "foundry.toml",
                        &format!("[profile.default]\n{key} = {value:?}"),
                    )?;
                    let err = Config::load().unwrap_err().to_string();
                    assert!(err.contains(expected), "{key} = {value:?}: {err}");
                    if !value.is_empty() {
                        jail.create_file("foundry.toml", "")?;
                        jail.set_env(
                            format!("FOUNDRY_{}", key.replace('.', "_").to_uppercase()),
                            value,
                        );
                        let err = Config::load().unwrap_err().to_string();
                        assert!(err.contains(expected), "env {key} = {value:?}: {err}");
                    }
                    Ok(())
                });
            }
        }

        figment::Jail::expect_with(|jail| {
            jail.create_file(
                "foundry.toml",
                r#"
                [profile.default]
                initial_balance = "1_000"
                block_number = 16
                block_timestamp = "0x10"

                [profile.default.fuzz]
                seed = "0xffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff"
                dictionary_weight = 10
            "#,
            )?;
            let config = Config::load().unwrap();
            assert_eq!(config.initial_balance, U256::from(1000));
            assert_eq!(config.block_number, U256::from(16));
            assert_eq!(config.block_timestamp, U256::from(16));
            assert_eq!(config.fuzz.seed, Some(U256::MAX));
            assert_eq!(config.fuzz.dictionary.dictionary_weight, 10);

            jail.set_env("FOUNDRY_INITIAL_BALANCE", "0x10");
            jail.set_env("FOUNDRY_BLOCK_NUMBER", "1_0");
            jail.set_env("FOUNDRY_FUZZ_SEED", "0");
            jail.set_env("FOUNDRY_FUZZ_DICTIONARY_WEIGHT", "0x20");
            let config = Config::load().unwrap();
            assert_eq!(config.initial_balance, U256::from(16));
            assert_eq!(config.block_number, U256::from(10));
            assert_eq!(config.fuzz.seed, Some(U256::ZERO));
            assert_eq!(config.fuzz.dictionary.dictionary_weight, 32);
            Ok(())
        });
    }

    #[test]
    fn can_handle_deviating_dapp_aliases() {
        figment::Jail::expect_with(|jail| {
            let addr = Address::ZERO;
            jail.set_env("DAPP_TEST_NUMBER", 1337);
            jail.set_env("DAPP_TEST_ADDRESS", format!("{addr:?}"));
            jail.set_env("DAPP_TEST_FUZZ_RUNS", 420);
            jail.set_env("DAPP_TEST_DEPTH", 20);
            jail.set_env("DAPP_FORK_BLOCK", 100);
            jail.set_env("DAPP_BUILD_OPTIMIZE_RUNS", 999);
            jail.set_env("DAPP_BUILD_OPTIMIZE", 0);

            let config = Config::load().unwrap();

            assert_eq!(config.block_number, U256::from(1337));
            assert_eq!(config.sender, addr);
            assert_eq!(config.fuzz.runs, 420);
            assert_eq!(config.invariant.depth, 20);
            assert_eq!(config.fork_block_number, Some(100));
            assert_eq!(config.optimizer_runs, Some(999));
            assert!(!config.optimizer.unwrap());

            Ok(())
        });
    }

    #[test]
    fn dapp_env_compat_table_matches_provider() {
        let value = |var: &str| match var {
            "DAPP_TEST_ADDRESS" => format!("{:?}", Address::ZERO),
            "DAPP_LIBRARIES" | "FOUNDRY_LIBRARIES" => "src/A.sol:A:0x0".to_string(),
            "DAPP_BUILD_OPTIMIZE" => "1".to_string(),
            _ => "7".to_string(),
        };
        let keys = |dict: &Dict| {
            let mut keys = BTreeSet::new();
            for (key, value) in dict {
                match value.as_dict() {
                    Some(inner) => keys.extend(inner.keys().map(|k| format!("{key}.{k}"))),
                    None => {
                        keys.insert(key.clone());
                    }
                }
            }
            keys
        };
        for (var, _) in DAPP_ENV_COMPAT {
            figment::Jail::expect_with(|jail| {
                jail.set_env(var, value(var));
                let data = DappEnvCompatProvider.data().unwrap();
                let set = keys(&data[&Config::selected_profile()]);
                let documented = DAPP_ENV_COMPAT
                    .iter()
                    .filter(|(v, _)| v == var)
                    .map(|(_, key)| key.to_string())
                    .collect::<BTreeSet<_>>();
                assert_eq!(set, documented, "{var}");
                Ok(())
            });
        }
    }

    #[test]
    fn can_parse_libraries() {
        figment::Jail::expect_with(|jail| {
            jail.set_env(
                "DAPP_LIBRARIES",
                "[src/DssSpell.sol:DssExecLib:0x8De6DDbCd5053d32292AAA0D2105A32d108484a6]",
            );
            let config = Config::load().unwrap();
            assert_eq!(
                config.libraries,
                vec![
                    "src/DssSpell.sol:DssExecLib:0x8De6DDbCd5053d32292AAA0D2105A32d108484a6"
                        .to_string()
                ]
            );

            jail.set_env(
                "DAPP_LIBRARIES",
                "src/DssSpell.sol:DssExecLib:0x8De6DDbCd5053d32292AAA0D2105A32d108484a6",
            );
            let config = Config::load().unwrap();
            assert_eq!(
                config.libraries,
                vec![
                    "src/DssSpell.sol:DssExecLib:0x8De6DDbCd5053d32292AAA0D2105A32d108484a6"
                        .to_string(),
                ]
            );

            jail.set_env(
                "DAPP_LIBRARIES",
                "src/DssSpell.sol:DssExecLib:0x8De6DDbCd5053d32292AAA0D2105A32d108484a6,src/DssSpell.sol:DssExecLib:0x8De6DDbCd5053d32292AAA0D2105A32d108484a6",
            );
            let config = Config::load().unwrap();
            assert_eq!(
                config.libraries,
                vec![
                    "src/DssSpell.sol:DssExecLib:0x8De6DDbCd5053d32292AAA0D2105A32d108484a6"
                        .to_string(),
                    "src/DssSpell.sol:DssExecLib:0x8De6DDbCd5053d32292AAA0D2105A32d108484a6"
                        .to_string()
                ]
            );

            Ok(())
        });
    }

    #[test]
    fn can_parse_libraries_with_whitespace() {
        figment::Jail::expect_with(|jail| {
            jail.set_env(
                "FOUNDRY_LIBRARIES",
                " [src/A.sol:A:0x1111111111111111111111111111111111111111, src/B.sol:B:0x2222222222222222222222222222222222222222,]\n",
            );
            let config = Config::load().unwrap();

            similar_asserts::assert_eq!(
                config.parsed_libraries().unwrap().libs,
                BTreeMap::from([
                    (
                        PathBuf::from("src/A.sol"),
                        BTreeMap::from([(
                            "A".to_string(),
                            "0x1111111111111111111111111111111111111111".to_string(),
                        )]),
                    ),
                    (
                        PathBuf::from("src/B.sol"),
                        BTreeMap::from([(
                            "B".to_string(),
                            "0x2222222222222222222222222222222222222222".to_string(),
                        )]),
                    ),
                ])
            );

            Ok(())
        });
    }

    #[test]
    fn can_parse_empty_libraries() {
        for env_var in ["DAPP_LIBRARIES", "FOUNDRY_LIBRARIES"] {
            for value in ["", "[]", "[ ]", "[\t\n]", " [,]\n"] {
                figment::Jail::expect_with(|jail| {
                    jail.create_file(
                        "foundry.toml",
                        r#"
                        [profile.default]
                        libraries = ["src/A.sol:A:0x1111111111111111111111111111111111111111"]
                        "#,
                    )?;
                    assert_eq!(Config::load().unwrap().libraries.len(), 1);

                    jail.set_env(env_var, value);
                    let config = Config::load().unwrap();
                    assert!(config.libraries.is_empty(), "{env_var}={value:?}");
                    assert!(config.parsed_libraries().unwrap().libs.is_empty());

                    Ok(())
                });
            }
        }
    }

    #[test]
    fn test_parse_many_libraries() {
        figment::Jail::expect_with(|jail| {
            jail.create_file(
                "foundry.toml",
                r"
                [profile.default]
               libraries= [
                        './src/SizeAuctionDiscount.sol:Chainlink:0xffedba5e171c4f15abaaabc86e8bd01f9b54dae5',
                        './src/SizeAuction.sol:ChainlinkTWAP:0xffedba5e171c4f15abaaabc86e8bd01f9b54dae5',
                        './src/SizeAuction.sol:Math:0x902f6cf364b8d9470d5793a9b2b2e86bddd21e0c',
                        './src/test/ChainlinkTWAP.t.sol:ChainlinkTWAP:0xffedba5e171c4f15abaaabc86e8bd01f9b54dae5',
                        './src/SizeAuctionDiscount.sol:Math:0x902f6cf364b8d9470d5793a9b2b2e86bddd21e0c',
                    ]
            ",
            )?;
            let config = Config::load().unwrap();

            let libs = config.parsed_libraries().unwrap().libs;

            similar_asserts::assert_eq!(
                libs,
                BTreeMap::from([
                    (
                        PathBuf::from("./src/SizeAuctionDiscount.sol"),
                        BTreeMap::from([
                            (
                                "Chainlink".to_string(),
                                "0xffedba5e171c4f15abaaabc86e8bd01f9b54dae5".to_string()
                            ),
                            (
                                "Math".to_string(),
                                "0x902f6cf364b8d9470d5793a9b2b2e86bddd21e0c".to_string()
                            )
                        ])
                    ),
                    (
                        PathBuf::from("./src/SizeAuction.sol"),
                        BTreeMap::from([
                            (
                                "ChainlinkTWAP".to_string(),
                                "0xffedba5e171c4f15abaaabc86e8bd01f9b54dae5".to_string()
                            ),
                            (
                                "Math".to_string(),
                                "0x902f6cf364b8d9470d5793a9b2b2e86bddd21e0c".to_string()
                            )
                        ])
                    ),
                    (
                        PathBuf::from("./src/test/ChainlinkTWAP.t.sol"),
                        BTreeMap::from([(
                            "ChainlinkTWAP".to_string(),
                            "0xffedba5e171c4f15abaaabc86e8bd01f9b54dae5".to_string()
                        )])
                    ),
                ])
            );

            Ok(())
        });
    }

    #[test]
    fn config_roundtrip() {
        figment::Jail::expect_with(|jail| {
            let default = Config::default().normalized_optimizer_settings();
            let basic = default.clone().into_basic();
            jail.create_file("foundry.toml", &basic.to_string_pretty().unwrap())?;

            let mut other = Config::load().unwrap();
            clear_warning(&mut other);
            assert_eq!(default, other);

            let other = other.into_basic();
            assert_eq!(basic, other);

            jail.create_file("foundry.toml", &default.to_string_pretty().unwrap())?;
            let mut other = Config::load().unwrap();
            clear_warning(&mut other);
            let mut serialized_default = default;
            mark_serialized_invariant_provenance(&mut serialized_default);
            assert_eq!(serialized_default, other);

            Ok(())
        });
    }

    #[test]
    fn config_serialization_preserves_context_directory_boundary() {
        let remapping = "lib/outer/:inner/=lib/outer/lib/inner/";
        let config = Config {
            remappings: vec![Remapping::from_str(remapping).unwrap().into()],
            ..Default::default()
        };

        let serialized = toml::Value::try_from(&config).unwrap();
        assert_eq!(serialized["remappings"][0].as_str(), Some(remapping));

        let serialized = toml::Value::try_from(config.into_basic()).unwrap();
        assert_eq!(serialized["remappings"][0].as_str(), Some(remapping));
    }

    #[cfg(windows)]
    #[test]
    fn config_serialization_preserves_verbatim_unc_context() {
        let remapping = r"\\?\UNC\server\share\project\:inner/=lib/inner/";
        let expected = r"\\?\UNC\server\share/project/:inner/=lib/inner/";
        let config = Config {
            remappings: vec![Remapping::from_str(remapping).unwrap().into()],
            ..Default::default()
        };

        let serialized = toml::Value::try_from(&config).unwrap();
        assert_eq!(serialized["remappings"][0].as_str(), Some(expected));

        let serialized = toml::Value::try_from(config.into_basic()).unwrap();
        assert_eq!(serialized["remappings"][0].as_str(), Some(expected));
    }

    #[test]
    fn test_fs_permissions() {
        figment::Jail::expect_with(|jail| {
            jail.create_file(
                "foundry.toml",
                r#"
                [profile.default]
                fs_permissions = [{ access = "read-write", path = "./"}]
            "#,
            )?;
            let loaded = Config::load().unwrap();

            assert_eq!(
                loaded.fs_permissions,
                FsPermissions::new(vec![PathPermission::read_write("./")])
            );

            jail.create_file(
                "foundry.toml",
                r#"
                [profile.default]
                fs_permissions = [{ access = "none", path = "./"}]
            "#,
            )?;
            let loaded = Config::load().unwrap();
            assert_eq!(loaded.fs_permissions, FsPermissions::new(vec![PathPermission::none("./")]));

            Ok(())
        });
    }

    #[test]
    fn test_optimizer_settings_basic() {
        figment::Jail::expect_with(|jail| {
            jail.create_file(
                "foundry.toml",
                r"
                [profile.default]
                optimizer = true

                [profile.default.optimizer_details]
                yul = false

                [profile.default.optimizer_details.yulDetails]
                stackAllocation = true
            ",
            )?;
            let mut loaded = Config::load().unwrap();
            clear_warning(&mut loaded);
            assert_eq!(
                loaded.optimizer_details,
                Some(OptimizerDetails {
                    yul: Some(false),
                    yul_details: Some(YulDetails {
                        stack_allocation: Some(true),
                        ..Default::default()
                    }),
                    ..Default::default()
                })
            );

            let s = loaded.to_string_pretty().unwrap();
            jail.create_file("foundry.toml", &s)?;
            mark_serialized_invariant_provenance(&mut loaded);

            let mut reloaded = Config::load().unwrap();
            clear_warning(&mut reloaded);
            assert_eq!(loaded, reloaded);

            Ok(())
        });
    }

    #[test]
    fn test_model_checker_settings_basic() {
        figment::Jail::expect_with(|jail| {
            jail.create_file(
                "foundry.toml",
                r"
                [profile.default]

                [profile.default.model_checker]
                contracts = { 'a.sol' = [ 'A1', 'A2' ], 'b.sol' = [ 'B1', 'B2' ] }
                engine = 'chc'
                targets = [ 'assert', 'outOfBounds' ]
                timeout = 10000
            ",
            )?;
            let mut loaded = Config::load().unwrap();
            clear_warning(&mut loaded);
            assert_eq!(
                loaded.model_checker,
                Some(ModelCheckerSettings {
                    contracts: BTreeMap::from([
                        ("a.sol".to_string(), vec!["A1".to_string(), "A2".to_string()]),
                        ("b.sol".to_string(), vec!["B1".to_string(), "B2".to_string()]),
                    ]),
                    engine: Some(ModelCheckerEngine::CHC),
                    targets: Some(vec![
                        ModelCheckerTarget::Assert,
                        ModelCheckerTarget::OutOfBounds
                    ]),
                    timeout: Some(10000),
                    invariants: None,
                    show_unproved: None,
                    div_mod_with_slacks: None,
                    solvers: None,
                    show_unsupported: None,
                    show_proved_safe: None,
                })
            );

            let s = loaded.to_string_pretty().unwrap();
            jail.create_file("foundry.toml", &s)?;
            mark_serialized_invariant_provenance(&mut loaded);

            let mut reloaded = Config::load().unwrap();
            clear_warning(&mut reloaded);
            assert_eq!(loaded, reloaded);

            Ok(())
        });
    }

    #[test]
    fn test_model_checker_settings_with_bool_flags() {
        figment::Jail::expect_with(|jail| {
            jail.create_file(
                "foundry.toml",
                r"
                [profile.default]

                [profile.default.model_checker]
                engine = 'chc'
                show_unproved = true
                show_unsupported = true
                show_proved_safe = false
                div_mod_with_slacks = true
            ",
            )?;
            let mut loaded = Config::load().unwrap();
            clear_warning(&mut loaded);

            let mc = loaded.model_checker.as_ref().unwrap();
            assert_eq!(mc.show_unproved, Some(true));
            assert_eq!(mc.show_unsupported, Some(true));
            assert_eq!(mc.show_proved_safe, Some(false));
            assert_eq!(mc.div_mod_with_slacks, Some(true));

            // Test round-trip: serialize and reload
            let s = loaded.to_string_pretty().unwrap();
            jail.create_file("foundry.toml", &s)?;

            let mut reloaded = Config::load().unwrap();
            clear_warning(&mut reloaded);

            let mc_reloaded = reloaded.model_checker.as_ref().unwrap();
            assert_eq!(mc_reloaded.show_unproved, Some(true));
            assert_eq!(mc_reloaded.show_unsupported, Some(true));
            assert_eq!(mc_reloaded.show_proved_safe, Some(false));
            assert_eq!(mc_reloaded.div_mod_with_slacks, Some(true));

            Ok(())
        });
    }

    #[test]
    fn test_model_checker_settings_relative_paths() {
        figment::Jail::expect_with(|jail| {
            jail.create_file(
                "foundry.toml",
                r"
                [profile.default]

                [profile.default.model_checker]
                contracts = { 'a.sol' = [ 'A1', 'A2' ], 'b.sol' = [ 'B1', 'B2' ] }
                engine = 'chc'
                targets = [ 'assert', 'outOfBounds' ]
                timeout = 10000
            ",
            )?;
            let loaded = Config::load().unwrap().sanitized();

            // NOTE(onbjerg): We have to canonicalize the path here using dunce because figment will
            // canonicalize the jail path using the standard library. The standard library *always*
            // transforms Windows paths to some weird extended format, which none of our code base
            // does.
            let dir = foundry_compilers::utils::canonicalize(jail.directory())
                .expect("Could not canonicalize jail path");
            assert_eq!(
                loaded.model_checker,
                Some(ModelCheckerSettings {
                    contracts: BTreeMap::from([
                        (
                            format!("{}", dir.join("a.sol").display()),
                            vec!["A1".to_string(), "A2".to_string()]
                        ),
                        (
                            format!("{}", dir.join("b.sol").display()),
                            vec!["B1".to_string(), "B2".to_string()]
                        ),
                    ]),
                    engine: Some(ModelCheckerEngine::CHC),
                    targets: Some(vec![
                        ModelCheckerTarget::Assert,
                        ModelCheckerTarget::OutOfBounds
                    ]),
                    timeout: Some(10000),
                    invariants: None,
                    show_unproved: None,
                    div_mod_with_slacks: None,
                    solvers: None,
                    show_unsupported: None,
                    show_proved_safe: None,
                })
            );

            Ok(())
        });
    }

    #[test]
    fn test_fmt_config() {
        figment::Jail::expect_with(|jail| {
            jail.create_file(
                "foundry.toml",
                r#"
                [fmt]
                line_length = 100
                tab_width = 2
                bracket_spacing = true
                style = "space"
            "#,
            )?;
            let loaded = Config::load().unwrap().sanitized();
            assert_eq!(
                loaded.fmt,
                FormatterConfig {
                    line_length: 100,
                    tab_width: 2,
                    bracket_spacing: true,
                    style: IndentStyle::Space,
                    ..Default::default()
                }
            );

            Ok(())
        });
    }

    #[test]
    fn test_lint_config() {
        figment::Jail::expect_with(|jail| {
            jail.create_file(
                "foundry.toml",
                r"
                [lint]
                severity = ['high', 'medium']
                exclude_lints = ['incorrect-shift']
                ",
            )?;
            let loaded = Config::load().unwrap().sanitized();
            assert_eq!(
                loaded.lint,
                LinterConfig {
                    severity: vec![LintSeverity::High, LintSeverity::Med],
                    exclude_lints: vec!["incorrect-shift".into()],
                    ..Default::default()
                }
            );

            Ok(())
        });
    }

    #[test]
    fn test_invariant_config() {
        figment::Jail::expect_with(|jail| {
            jail.create_file(
                "foundry.toml",
                r#"
                [invariant]
                runs = 512
                depth = 10
                min_depth = 2
                depth_mode = "random"
                workers = 4
                corpus_random_sequence_weight = 30
                payable_value_weight = 12
                mutation_weight_cmp = 7
            "#,
            )?;

            let loaded = Config::load().unwrap().sanitized();
            assert_eq!(
                loaded.invariant,
                InvariantConfig {
                    runs: 512,
                    depth: 10,
                    min_depth: 2,
                    depth_mode: InvariantDepthMode::Random,
                    workers: InvariantWorkers::Fixed(NonZeroUsize::new(4).unwrap()),
                    corpus: FuzzCorpusConfig {
                        corpus_random_sequence_weight: 30,
                        payable_value_weight: 12,
                        mutation_weights: FuzzCorpusMutationWeights {
                            mutation_weight_cmp: 7,
                            ..Default::default()
                        },
                        ..Default::default()
                    },
                    corpus_random_sequence_weight_configured: true,
                    workers_configured: true,
                    failure_persist_dir: Some(PathBuf::from("cache/invariant")),
                    ..Default::default()
                }
            );
            assert!(loaded.invariant.corpus_random_sequence_weight_configured);

            Ok(())
        });
    }

    #[test]
    fn test_invariant_corpus_random_sequence_weight_provenance() {
        figment::Jail::expect_with(|jail| {
            jail.create_file(
                "foundry.toml",
                r#"
                [invariant]
                depth = 10
            "#,
            )?;

            let loaded = Config::load().unwrap();
            assert_eq!(
                loaded.invariant.corpus.corpus_random_sequence_weight,
                FuzzCorpusConfig::DEFAULT_CORPUS_RANDOM_SEQUENCE_WEIGHT
            );
            assert!(!loaded.invariant.corpus_random_sequence_weight_configured);
            assert!(!loaded.invariant.workers_configured);

            jail.create_file(
                "foundry.toml",
                r#"
                [invariant]
                corpus_random_sequence_weight = 10
                workers = 4
            "#,
            )?;

            let loaded = Config::load().unwrap();
            assert_eq!(
                loaded.invariant.corpus.corpus_random_sequence_weight,
                FuzzCorpusConfig::DEFAULT_CORPUS_RANDOM_SEQUENCE_WEIGHT
            );
            assert!(loaded.invariant.corpus_random_sequence_weight_configured);
            assert_eq!(
                loaded.invariant.workers,
                InvariantWorkers::Fixed(NonZeroUsize::new(4).unwrap())
            );
            assert!(loaded.invariant.workers_configured);

            Ok(())
        });
    }

    #[test]
    fn test_fuzz_corpus_random_sequence_weight_fallback_does_not_mark_invariant_configured() {
        figment::Jail::expect_with(|jail| {
            jail.create_file(
                "foundry.toml",
                r#"
                [fuzz]
                corpus_random_sequence_weight = 10
            "#,
            )?;

            let loaded = Config::load().unwrap();
            assert_eq!(
                loaded.invariant.corpus.corpus_random_sequence_weight,
                FuzzCorpusConfig::DEFAULT_CORPUS_RANDOM_SEQUENCE_WEIGHT
            );
            assert!(!loaded.invariant.corpus_random_sequence_weight_configured);

            Ok(())
        });
    }

    #[test]
    fn test_standalone_sections_env() {
        figment::Jail::expect_with(|jail| {
            jail.create_file(
                "foundry.toml",
                r#"
                [fuzz]
                runs = 100

                [invariant]
                depth = 1

                [etherscan]
                mainnet = { key = "K", chain = 1 }
            "#,
            )?;

            // An empty case variant listed first is ignored and must not affect routing.
            jail.set_env("foundry_etherscan_api_key", "");
            jail.set_env("FOUNDRY_ETHERSCAN_API_KEY", "ABC");
            jail.set_env("FOUNDRY_MUTATION_DIR", "out/mutation");
            jail.set_env("FOUNDRY_MUTATION_TIMEOUT", "11");
            jail.set_env("FOUNDRY_FMT_LINE_LENGTH", "95");
            jail.set_env("FOUNDRY_FUZZ_DICTIONARY_WEIGHT", "99");
            jail.set_env("FOUNDRY_FUZZ_MAX_FUZZ_DICTIONARY_VALUES", "max");
            jail.set_env("FOUNDRY_INVARIANT_DEPTH", "5");
            jail.set_env("FOUNDRY_INVARIANT_MIN_DEPTH", "2");
            jail.set_env("FOUNDRY_INVARIANT_DEPTH_MODE", "random");
            jail.set_env("FOUNDRY_INVARIANT_WORKERS", "3");
            jail.set_env("FOUNDRY_INVARIANT_CORPUS_RANDOM_SEQUENCE_WEIGHT", "30");
            jail.set_env("FOUNDRY_INVARIANT_PAYABLE_VALUE_WEIGHT", "12");
            jail.set_env("FOUNDRY_INVARIANT_MUTATION_WEIGHT_CMP", "7");
            jail.set_env("FOUNDRY_SYMBOLIC_MAX_PATHS", "64");
            jail.set_env("FOUNDRY_SYMBOLIC_DUMP_SMT", "true");

            let config = Config::load().unwrap();
            assert_eq!(config.etherscan_api_key.as_deref(), Some("ABC"));
            assert_eq!(config.etherscan.len(), 1);
            assert_eq!(config.mutation_dir, PathBuf::from("out/mutation"));
            assert_eq!(config.mutation.timeout, Some(11));
            assert_eq!(config.fmt.line_length, 95);
            assert_eq!(config.fuzz.dictionary.dictionary_weight, 99);
            assert_eq!(config.fuzz.dictionary.max_fuzz_dictionary_values, usize::MAX);
            assert_eq!(config.invariant.depth, 5);
            assert_eq!(config.invariant.min_depth, 2);
            assert_eq!(config.invariant.depth_mode, InvariantDepthMode::Random);
            assert_eq!(
                config.invariant.workers,
                InvariantWorkers::Fixed(NonZeroUsize::new(3).unwrap())
            );
            assert_eq!(config.invariant.corpus.corpus_random_sequence_weight, 30);
            assert!(config.invariant.corpus_random_sequence_weight_configured);
            assert_eq!(config.invariant.corpus.payable_value_weight, 12);
            assert_eq!(config.invariant.corpus.mutation_weights.mutation_weight_cmp, 7);
            assert_eq!(config.symbolic.max_paths, 64);
            assert!(config.symbolic.dump_smt);

            // Case variants of the variable merge their tables field by field. Windows treats
            // them as one variable, so it sets the whole table at once.
            if cfg!(windows) {
                jail.set_env("FOUNDRY_ETHERSCAN_API_KEY", "{key=\"T\",chain=10}");
            } else {
                jail.set_env("FOUNDRY_ETHERSCAN_API_KEY", "{key=\"T\"}");
                jail.set_env("FOUNDRY_ETHERSCAN_api_key", "{chain=10}");
            }
            let config = Config::load().unwrap();
            assert_eq!(config.etherscan_api_key, None);
            assert_eq!(config.etherscan["api_key"].key, EtherscanApiKey::Key("T".to_string()));
            assert_eq!(config.etherscan["api_key"].chain, Some(Chain::optimism_mainnet()));
            assert_eq!(config.etherscan.len(), 2);

            Ok(())
        });
    }

    #[test]
    fn foundry_env_key_keeps_top_level_keys() {
        let data = Config::default().data().unwrap();
        for key in data[&Config::DEFAULT_PROFILE].keys() {
            let mapped = Config::foundry_env_key(&key.to_uppercase());
            assert!(!mapped.contains('.'), "FOUNDRY_{} maps to `{mapped}`", key.to_uppercase());
        }
    }

    #[test]
    fn test_invariant_workers_env_accepts_auto() {
        figment::Jail::expect_with(|jail| {
            jail.create_file(
                "foundry.toml",
                r"
                [invariant]
                workers = 3
            ",
            )?;

            jail.set_env("FOUNDRY_INVARIANT_WORKERS", "auto");

            let config = Config::load().unwrap();
            assert_eq!(config.invariant.workers, InvariantWorkers::Auto);

            Ok(())
        });
    }

    #[test]
    fn test_parse_with_profile() {
        let foundry_str = r"
            [profile.default]
            src = 'src'
            out = 'out'
            libs = ['lib']

            # See more config options https://github.com/foundry-rs/foundry/blob/master/crates/config/README.md#all-options
        ";
        assert_eq!(
            parse_with_profile::<BasicConfig>(foundry_str).unwrap().unwrap(),
            (
                Config::DEFAULT_PROFILE,
                BasicConfig {
                    profile: Config::DEFAULT_PROFILE,
                    src: "src".into(),
                    out: "out".into(),
                    libs: vec!["lib".into()],
                    remappings: vec![],
                    network: None,
                }
            )
        );
    }

    #[test]
    fn test_implicit_profile_loads() {
        figment::Jail::expect_with(|jail| {
            jail.create_file(
                "foundry.toml",
                r"
                [default]
                src = 'my-src'
                out = 'my-out'
            ",
            )?;
            let loaded = Config::load().unwrap().sanitized();
            assert_eq!(loaded.src.file_name().unwrap(), "my-src");
            assert_eq!(loaded.out.file_name().unwrap(), "my-out");
            assert_eq!(
                loaded.warnings,
                vec![Warning::UnknownSection {
                    unknown_section: Profile::new("default"),
                    source: Some("foundry.toml".into())
                }]
            );

            Ok(())
        });
    }

    #[test]
    fn hardfork_overrides_spec_id() {
        let config = Config {
            hardfork: Some(FoundryHardfork::Tempo(TempoHardfork::T3)),
            ..Config::default()
        };

        assert_eq!(config.evm_spec_id::<TempoHardfork>(), TempoHardfork::T3);
    }

    #[test]
    fn solc_settings_include_experimental_setting() {
        let config = Config { experimental: true, ..Config::default() };
        let settings = config.solc_settings().unwrap();
        assert_eq!(settings.settings.experimental, Some(true));
        assert!(settings.cli_settings.extra_args.is_empty());

        let config = Config {
            experimental: false,
            extra_args: vec!["--experimental".to_string()],
            ..Config::default()
        };
        let settings = config.solc_settings().unwrap();
        assert_eq!(settings.settings.experimental, Some(false));
        assert_eq!(settings.cli_settings.extra_args, vec!["--experimental".to_string()]);
    }

    #[test]
    fn solc_settings_include_via_ssa_cfg_setting() {
        let config = Config { via_ssa_cfg: true, ..Config::default() };
        let settings = config.solc_settings().unwrap();
        assert_eq!(settings.settings.via_ssa_cfg, Some(true));
        assert!(settings.cli_settings.extra_args.is_empty());

        let config = Config {
            via_ssa_cfg: false,
            extra_args: vec!["--via-ssa-cfg".to_string()],
            ..Config::default()
        };
        let settings = config.solc_settings().unwrap();
        assert_eq!(settings.settings.via_ssa_cfg, Some(false));
        assert_eq!(settings.cli_settings.extra_args, vec!["--via-ssa-cfg".to_string()]);
    }

    #[test]
    fn debug_build_info_leaves_out_the_ast_unless_build_info_is_on() {
        let requests_ast = |config: &Config| {
            config.solc_settings().unwrap().settings.output_selection.as_ref()["*"]
                .get("")
                .is_some_and(|outputs| outputs.contains(&"ast".to_string()))
        };

        let mut config = Config::default();
        config.enable_debug_build_info().unwrap();
        assert!(config.build_info);
        assert!(!requests_ast(&config));

        let mut config = Config { build_info: true, ..Config::default() };
        config.enable_debug_build_info().unwrap();
        assert!(requests_ast(&config));
    }

    #[test]
    fn internal_call_artifacts_request_both_function_tables_only() {
        let requested = |config: &Config| {
            let settings = config.solc_settings().unwrap().settings;
            let outputs = &settings.output_selection.as_ref()["*"];
            (
                outputs.contains_key(""),
                outputs["*"].iter().any(|output| output == "evm.bytecode.functionDebugData"),
                outputs["*"]
                    .iter()
                    .any(|output| output == "evm.deployedBytecode.functionDebugData"),
            )
        };

        let mut config = Config::default();
        assert_eq!(requested(&config), (false, false, false));
        config.enable_internal_call_artifacts();
        config.enable_internal_call_artifacts();
        assert_eq!(requested(&config), (false, true, true));
        assert_eq!(config.extra_output.len(), 2);
    }

    #[test]
    fn tempo_network_defaults_to_latest_tempo_hardfork() {
        figment::Jail::expect_with(|jail| {
            jail.create_file(
                "foundry.toml",
                r#"
                [profile.default]
                network = "tempo"
            "#,
            )?;

            let config = Config::load().unwrap();
            assert!(config.networks.is_tempo());
            assert_eq!(config.evm_spec_id::<TempoHardfork>(), latest_active_tempo_hardfork());

            Ok(())
        });
    }

    #[test]
    fn tempo_hardfork_infers_tempo_network() {
        figment::Jail::expect_with(|jail| {
            jail.create_file(
                "foundry.toml",
                r#"
                [profile.default]
                hardfork = "tempo:T3"
            "#,
            )?;

            let config = Config::load().unwrap();
            assert_eq!(config.hardfork, Some(FoundryHardfork::Tempo(TempoHardfork::T3)));
            assert!(config.networks.is_tempo());

            Ok(())
        });
    }

    #[cfg(feature = "base")]
    #[test]
    fn base_upgrade_infers_base_network() {
        figment::Jail::expect_with(|jail| {
            jail.create_file(
                "foundry.toml",
                r#"
                [profile.default]
                hardfork = "base:Beryl"
            "#,
            )?;

            let config = Config::load().unwrap();
            assert_eq!(config.hardfork, Some(FoundryHardfork::Base(BaseUpgrade::Beryl)));
            assert!(config.networks.is_base());

            Ok(())
        });
    }

    #[test]
    #[cfg(feature = "monad")]
    fn namespaced_hardfork_infers_monad_network() {
        figment::Jail::expect_with(|jail| {
            jail.create_file(
                "foundry.toml",
                r#"
                [profile.default]
                hardfork = "monad:MonadNine"
            "#,
            )?;

            let config = Config::load().unwrap();
            assert_eq!(
                config.hardfork,
                Some(FoundryHardfork::Monad(foundry_evm_hardforks::MonadHardfork::MonadNine))
            );
            assert_eq!(
                config.evm_spec_id::<foundry_evm_hardforks::MonadHardfork>(),
                foundry_evm_hardforks::MonadHardfork::MonadNine
            );
            assert_eq!(
                config.hardfork.as_ref().and_then(FoundryHardfork::namespace),
                Some("monad")
            );
            assert_eq!(
                config.hardfork.as_ref().map(FoundryHardfork::name).as_deref(),
                Some("MonadNine")
            );
            assert!(config.networks.is_monad());

            Ok(())
        });
    }

    #[test]
    #[cfg(feature = "monad")]
    fn network_selectors_reject_profile_merged_hybrid() {
        figment::Jail::expect_with(|jail| {
            jail.create_file(
                "foundry.toml",
                r#"
                [profile.default]
                monad = true

                [profile.ci]
                celo = true
            "#,
            )?;
            jail.set_env("FOUNDRY_PROFILE", "ci");

            let err = Config::load().unwrap_err().to_string();
            assert!(err.contains(
                "network selectors `celo = true` and `monad = true` conflict; select only one \
                 network"
            ));

            Ok(())
        });
    }

    #[test]
    #[cfg(feature = "monad")]
    fn network_selectors_reject_canonical_environment_conflict() {
        figment::Jail::expect_with(|jail| {
            jail.create_file(
                "foundry.toml",
                r#"
                [profile.default]
                tempo = true
            "#,
            )?;
            jail.set_env("FOUNDRY_NETWORK", "monad");

            let err = Config::load().unwrap_err().to_string();
            assert!(err.contains(
                "network selectors `network = \"monad\"` and `tempo = true` conflict; select only \
                 one network"
            ));

            Ok(())
        });
    }

    #[test]
    #[cfg(feature = "monad")]
    fn matching_canonical_and_legacy_network_selectors_remain_valid() {
        figment::Jail::expect_with(|jail| {
            jail.create_file(
                "foundry.toml",
                r#"
                [profile.default]
                network = "monad"
                monad = true
            "#,
            )?;

            let config = Config::load().unwrap();
            assert!(config.networks.is_monad());
            assert_eq!(
                config.networks.resolved_network(),
                Some(foundry_evm_networks::NetworkVariant::Monad)
            );

            Ok(())
        });
    }

    #[test]
    fn celo_network_accepts_ethereum_hardfork() {
        figment::Jail::expect_with(|jail| {
            jail.create_file(
                "foundry.toml",
                r#"
                [profile.default]
                celo = true
                hardfork = "prague"
            "#,
            )?;

            let config = Config::load().unwrap();
            assert!(config.networks.is_celo());
            assert_eq!(
                config.hardfork,
                Some(FoundryHardfork::Ethereum(foundry_evm_hardforks::EthereumHardfork::Prague))
            );

            Ok(())
        });
    }

    #[test]
    fn hardfork_rejects_conflicting_network() {
        figment::Jail::expect_with(|jail| {
            jail.create_file(
                "foundry.toml",
                r#"
                [profile.default]
                tempo = true
                hardfork = "shanghai"
            "#,
            )?;

            let err = Config::load().unwrap_err();
            assert!(
                err.to_string()
                    .to_lowercase()
                    .contains("hardfork `shanghai` conflicts with network config `tempo`")
            );

            Ok(())
        });
    }

    #[test]
    fn test_etherscan_api_key() {
        figment::Jail::expect_with(|jail| {
            jail.create_file(
                "foundry.toml",
                r"
                [default]
            ",
            )?;
            jail.set_env("ETHERSCAN_API_KEY", "");
            let loaded = Config::load().unwrap().sanitized();
            assert!(loaded.etherscan_api_key.is_none());

            jail.set_env("ETHERSCAN_API_KEY", "DUMMY");
            let loaded = Config::load().unwrap().sanitized();
            assert_eq!(loaded.etherscan_api_key, Some("DUMMY".into()));

            Ok(())
        });
    }

    #[test]
    fn test_etherscan_api_key_figment() {
        figment::Jail::expect_with(|jail| {
            jail.create_file(
                "foundry.toml",
                r"
                [default]
                etherscan_api_key = 'DUMMY'
            ",
            )?;
            jail.set_env("ETHERSCAN_API_KEY", "ETHER");

            let figment = Config::figment_with_root(jail.directory())
                .merge(("etherscan_api_key", "USER_KEY"));

            let loaded = Config::from_provider(figment).unwrap();
            assert_eq!(loaded.etherscan_api_key, Some("USER_KEY".into()));

            Ok(())
        });
    }

    #[test]
    fn test_normalize_defaults() {
        figment::Jail::expect_with(|jail| {
            jail.create_file(
                "foundry.toml",
                r"
                [default]
                solc = '0.8.13'
            ",
            )?;

            let loaded = Config::load().unwrap().sanitized();
            assert_eq!(loaded.evm_version, EvmVersion::London);

            let figment = Config::figment_with_root(jail.directory()).merge(
                Serialized::default("evm_version", EvmVersion::Amsterdam)
                    .profile(Config::selected_profile()),
            );
            let loaded = Config::from_provider(figment).unwrap().sanitized();
            assert_eq!(loaded.evm_version, EvmVersion::Amsterdam);
            Ok(())
        });
    }

    // a test to print the config, mainly used to update the example config in the README
    #[expect(clippy::disallowed_macros)]
    #[test]
    #[ignore]
    fn print_config() {
        let config = Config {
            optimizer_details: Some(OptimizerDetails {
                peephole: None,
                inliner: None,
                jumpdest_remover: None,
                order_literals: None,
                deduplicate: None,
                cse: None,
                constant_optimizer: Some(true),
                yul: Some(true),
                yul_details: Some(YulDetails {
                    stack_allocation: None,
                    optimizer_steps: Some("dhfoDgvulfnTUtnIf".to_string()),
                }),
                simple_counter_for_loop_unchecked_increment: None,
            }),
            ..Default::default()
        };
        println!("{}", config.to_string_pretty().unwrap());
    }

    #[test]
    fn can_use_impl_figment_macro() {
        #[derive(Default, Serialize)]
        struct MyArgs {
            #[serde(skip_serializing_if = "Option::is_none")]
            root: Option<PathBuf>,
        }
        impl_figment_convert!(MyArgs);

        impl Provider for MyArgs {
            fn metadata(&self) -> Metadata {
                Metadata::default()
            }

            fn data(&self) -> Result<Map<Profile, Dict>, Error> {
                let value = Value::serialize(self)?;
                let error = InvalidType(value.to_actual(), "map".into());
                let dict = value.into_dict().ok_or(error)?;
                Ok(Map::from([(Config::selected_profile(), dict)]))
            }
        }

        let _figment: Figment = From::from(&MyArgs::default());

        #[derive(Default)]
        struct Outer {
            start: MyArgs,
            other: MyArgs,
            another: MyArgs,
        }
        impl_figment_convert!(Outer, start, other, another);

        let _figment: Figment = From::from(&Outer::default());
    }

    #[test]
    fn list_cached_blocks() -> eyre::Result<()> {
        fn fake_block_cache(chain_path: &Path, block_number: &str, size_bytes: usize) {
            let block_path = chain_path.join(block_number);
            fs::create_dir(block_path.as_path()).unwrap();
            let file_path = block_path.join("storage.json");
            let mut file = File::create(file_path).unwrap();
            writeln!(file, "{}", vec![' '; size_bytes - 1].iter().collect::<String>()).unwrap();
        }

        fn fake_endpoint_block_cache(
            chain_path: &Path,
            block_number: &str,
            endpoint: &str,
            size_bytes: usize,
        ) {
            let block_path = chain_path.join(block_number);
            let file_path = block_path.join(format!("storage-{endpoint}.json"));
            let mut file = File::create(file_path).unwrap();
            writeln!(file, "{}", vec![' '; size_bytes - 1].iter().collect::<String>()).unwrap();
        }

        fn fake_block_cache_block_path_as_file(
            chain_path: &Path,
            block_number: &str,
            size_bytes: usize,
        ) {
            let block_path = chain_path.join(block_number);
            let mut file = File::create(block_path).unwrap();
            writeln!(file, "{}", vec![' '; size_bytes - 1].iter().collect::<String>()).unwrap();
        }

        let chain_dir = tempdir()?;

        fake_block_cache(chain_dir.path(), "1", 100);
        fake_endpoint_block_cache(
            chain_dir.path(),
            "1",
            "0000000000000000000000000000000000000000000000000000000000000000",
            50,
        );
        fake_endpoint_block_cache(chain_dir.path(), "1", "backup", 75);
        fake_block_cache(chain_dir.path(), "2", 500);
        fake_block_cache_block_path_as_file(chain_dir.path(), "3", 900);
        // Pollution file that should not show up in the cached block
        let mut pol_file = File::create(chain_dir.path().join("pol.txt")).unwrap();
        writeln!(pol_file, "{}", [' '; 10].iter().collect::<String>()).unwrap();

        let result = Config::get_cached_blocks(chain_dir.path())?;

        assert_eq!(result.len(), 3);
        let block1 = &result.iter().find(|x| x.0 == "1").unwrap();
        let block2 = &result.iter().find(|x| x.0 == "2").unwrap();
        let block3 = &result.iter().find(|x| x.0 == "3").unwrap();

        assert_eq!(block1.0, "1");
        assert_eq!(block1.1, 150);
        assert_eq!(block2.0, "2");
        assert_eq!(block2.1, 500);
        assert_eq!(block3.0, "3");
        assert_eq!(block3.1, 900);

        chain_dir.close()?;
        Ok(())
    }

    #[test]
    fn list_cached_blocks_ignores_removed_entries() -> eyre::Result<()> {
        let chain_dir = tempdir()?;
        let block_path = chain_dir.path().join("1");
        fs::create_dir(&block_path)?;
        File::create(block_path.join("storage.json"))?;

        let block = fs::read_dir(chain_dir.path())?.next().unwrap()?;
        let cache_file = fs::read_dir(&block_path)?.next().unwrap()?;
        fs::remove_dir_all(block_path)?;

        assert!(Config::get_cached_block(block)?.is_none());
        assert!(Config::get_cache_file_size(cache_file)?.is_none());
        Ok(())
    }

    #[test]
    fn ignore_not_found_propagates_other_errors() {
        assert!(
            Config::ignore_not_found::<()>(Err(io::Error::from(io::ErrorKind::NotFound)))
                .unwrap()
                .is_none()
        );

        let err =
            Config::ignore_not_found::<()>(Err(io::Error::from(io::ErrorKind::PermissionDenied)))
                .unwrap_err();
        assert_eq!(
            err.downcast_ref::<io::Error>().unwrap().kind(),
            io::ErrorKind::PermissionDenied
        );
    }

    #[test]
    fn cache_listing_propagates_not_a_directory() -> eyre::Result<()> {
        let cache_file = tempfile::NamedTempFile::new()?;

        let err = Config::get_cached_blocks(cache_file.path()).unwrap_err();
        assert_eq!(err.downcast_ref::<io::Error>().unwrap().kind(), io::ErrorKind::NotADirectory);

        let err = Config::get_cached_block_explorer_data(cache_file.path()).unwrap_err();
        assert_eq!(err.downcast_ref::<io::Error>().unwrap().kind(), io::ErrorKind::NotADirectory);
        Ok(())
    }

    #[test]
    fn list_cached_blocks_uses_replaced_entry_type() -> eyre::Result<()> {
        let chain_dir = tempdir()?;
        let block_path = chain_dir.path().join("1");
        File::create(&block_path)?;
        let block = fs::read_dir(chain_dir.path())?.next().unwrap()?;

        fs::remove_file(&block_path)?;
        fs::create_dir(&block_path)?;
        fs::write(block_path.join("storage.json"), [0; 10])?;

        assert_eq!(Config::get_cached_block(block)?, Some(("1".to_string(), 10)));
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn list_cached_blocks_ignores_symlinks() -> eyre::Result<()> {
        let chain_dir = tempdir()?;
        let target_dir = tempdir()?;
        fs::write(target_dir.path().join("storage.json"), [0; 10])?;
        std::os::unix::fs::symlink(target_dir.path(), chain_dir.path().join("1"))?;

        let block_path = chain_dir.path().join("2");
        fs::create_dir(&block_path)?;
        let target_file = tempfile::NamedTempFile::new()?;
        fs::write(target_file.path(), [0; 10])?;
        std::os::unix::fs::symlink(target_file.path(), block_path.join("storage.json"))?;

        assert!(Config::get_cached_blocks(chain_dir.path())?.is_empty());
        Ok(())
    }

    #[test]
    fn list_etherscan_cache_ignores_removed_entries() -> eyre::Result<()> {
        let cache_dir = tempdir()?;
        let sources_path = cache_dir.path().join("sources");
        fs::create_dir(&sources_path)?;
        File::create(sources_path.join("metadata.json"))?;

        let sources = fs::read_dir(cache_dir.path())?.next().unwrap()?;
        let metadata = fs::read_dir(&sources_path)?.next().unwrap()?;
        fs::remove_dir_all(sources_path)?;

        assert!(Config::get_cached_entry_size(sources)?.is_none());
        assert!(Config::get_cached_entry_size(metadata)?.is_none());
        Ok(())
    }

    #[test]
    fn list_etherscan_cache() -> eyre::Result<()> {
        fn fake_etherscan_cache(chain_path: &Path, address: &str, size_bytes: usize) {
            let metadata_path = chain_path.join("sources");
            let abi_path = chain_path.join("abi");
            let _ = fs::create_dir(metadata_path.as_path());
            let _ = fs::create_dir(abi_path.as_path());

            let metadata_file_path = metadata_path.join(address);
            let mut metadata_file = File::create(metadata_file_path).unwrap();
            writeln!(metadata_file, "{}", vec![' '; size_bytes / 2 - 1].iter().collect::<String>())
                .unwrap();

            let abi_file_path = abi_path.join(address);
            let mut abi_file = File::create(abi_file_path).unwrap();
            writeln!(abi_file, "{}", vec![' '; size_bytes / 2 - 1].iter().collect::<String>())
                .unwrap();
        }

        let chain_dir = tempdir()?;

        fake_etherscan_cache(chain_dir.path(), "1", 100);
        fake_etherscan_cache(chain_dir.path(), "2", 500);

        let result = Config::get_cached_block_explorer_data(chain_dir.path())?;

        assert_eq!(result, 600);

        chain_dir.close()?;
        Ok(())
    }

    #[test]
    fn test_parse_error_codes() {
        figment::Jail::expect_with(|jail| {
            jail.create_file(
                "foundry.toml",
                r#"
                [default]
                ignored_error_codes = ["license", "unreachable", 1337]
            "#,
            )?;

            let config = Config::load().unwrap();
            assert_eq!(
                config.ignored_error_codes,
                vec![
                    SolidityErrorCode::SpdxLicenseNotProvided,
                    SolidityErrorCode::Unreachable,
                    SolidityErrorCode::Other(1337)
                ]
            );

            Ok(())
        });
    }

    #[test]
    fn test_parse_file_paths() {
        figment::Jail::expect_with(|jail| {
            jail.create_file(
                "foundry.toml",
                r#"
                [default]
                ignored_warnings_from = ["something"]
            "#,
            )?;

            let config = Config::load().unwrap();
            assert_eq!(config.ignored_file_paths, vec![Path::new("something").to_path_buf()]);

            Ok(())
        });
    }

    #[test]
    fn test_parse_optimizer_settings() {
        figment::Jail::expect_with(|jail| {
            jail.create_file(
                "foundry.toml",
                r"
                [default]
                [profile.default.optimizer_details]
            ",
            )?;

            let config = Config::load().unwrap();
            assert_eq!(config.optimizer_details, Some(OptimizerDetails::default()));

            Ok(())
        });
    }

    #[test]
    fn test_parse_labels() {
        figment::Jail::expect_with(|jail| {
            jail.create_file(
                "foundry.toml",
                r#"
                [labels]
                0x1F98431c8aD98523631AE4a59f267346ea31F984 = "Uniswap V3: Factory"
                0xC36442b4a4522E871399CD717aBDD847Ab11FE88 = "Uniswap V3: Positions NFT"
            "#,
            )?;

            let config = Config::load().unwrap();
            assert_eq!(
                config.labels,
                AddressHashMap::from_iter(vec![
                    (
                        address!("0x1F98431c8aD98523631AE4a59f267346ea31F984"),
                        "Uniswap V3: Factory".to_string()
                    ),
                    (
                        address!("0xC36442b4a4522E871399CD717aBDD847Ab11FE88"),
                        "Uniswap V3: Positions NFT".to_string()
                    ),
                ])
            );
            assert_eq!(config.tracing.labels, config.labels);
            assert_eq!(
                config.warnings,
                vec![Warning::DeprecatedKey {
                    old: "[labels]".to_string(),
                    new: "[tracing.labels]".to_string(),
                }]
            );

            Ok(())
        });
    }

    #[test]
    fn test_parse_deprecated_profile_labels() {
        figment::Jail::expect_with(|jail| {
            jail.create_file(
                "foundry.toml",
                r#"
                [profile.default.labels]
                0x0000000000000000000000000000000000000001 = "Alice"
            "#,
            )?;

            let config = Config::load().unwrap();
            let labels =
                AddressHashMap::from_iter(vec![(Address::with_last_byte(1), "Alice".to_string())]);
            assert_eq!(config.labels, labels);
            assert_eq!(config.tracing.labels, labels);
            assert_eq!(
                config.warnings,
                vec![Warning::DeprecatedKey {
                    old: "labels".to_string(),
                    new: "tracing.labels".to_string(),
                }]
            );

            Ok(())
        });
    }

    #[test]
    fn test_deprecated_env_labels_use_tracing_section() {
        figment::Jail::expect_with(|jail| {
            jail.set_env(
                "FOUNDRY_LABELS",
                r#"{ "0x0000000000000000000000000000000000000001" = "Alice" }"#,
            );
            jail.set_env(
                "FOUNDRY_TRACING_LABELS",
                r#"{ "0x0000000000000000000000000000000000000001" = "Bob" }"#,
            );

            let config = Config::load().unwrap();
            assert_eq!(
                config.labels,
                AddressHashMap::from_iter([(Address::with_last_byte(1), "Alice".to_string(),)])
            );
            assert_eq!(
                config.tracing.labels,
                AddressHashMap::from_iter([(Address::with_last_byte(1), "Bob".to_string(),)])
            );

            Ok(())
        });
    }

    #[test]
    fn test_deprecated_labels_warn_for_inactive_profiles() {
        figment::Jail::expect_with(|jail| {
            jail.create_file(
                "foundry.toml",
                r#"
                [profile.ci.labels]
                0x0000000000000000000000000000000000000001 = "Alice"
            "#,
            )?;

            let config = Config::load().unwrap();
            assert_eq!(
                config.warnings,
                vec![Warning::DeprecatedKey {
                    old: "labels".to_string(),
                    new: "tracing.labels".to_string(),
                }]
            );

            Ok(())
        });
    }

    #[test]
    fn test_tracing_serialization_keeps_global_verbosity() {
        let address = Address::with_last_byte(1);
        let labels = AddressHashMap::from_iter([(address, "Alice".to_string())]);
        let config = Config {
            tracing: TracingConfig { verbosity: 4, labels: labels.clone(), ..Default::default() },
            ..Default::default()
        };

        let serialized = toml::Value::try_from(&config).unwrap();
        let table = serialized.as_table().unwrap();
        assert_eq!(table["verbosity"].as_integer(), Some(0));
        assert!(!table.contains_key("labels"));
        assert_eq!(table["tracing"]["verbosity"].as_integer(), Some(4));

        let provided = Figment::from(&config).extract::<Config>().unwrap();
        assert_eq!(provided.verbosity, 0);
        assert!(provided.labels.is_empty());
        assert_eq!(provided.tracing.labels, labels);

        let merged = config.merge_inline_provider(("ffi", true)).unwrap();
        assert_eq!(merged.tracing.verbosity, 4);
        assert_eq!(merged.tracing.labels, config.tracing.labels);
    }

    #[test]
    fn test_legacy_programmatic_labels_survive_serialization() {
        let address = Address::with_last_byte(1);
        let labels = AddressHashMap::from_iter([(address, "Alice".to_string())]);
        let config = Config { labels: labels.clone(), ..Default::default() };

        let serialized = toml::Value::try_from(&config).unwrap();
        assert_eq!(
            serialized["labels"].as_table().unwrap().values().next().and_then(|v| v.as_str()),
            Some("Alice")
        );

        let provided = Config::from_provider(&config).unwrap();
        assert_eq!(provided.labels, labels);
        assert_eq!(provided.tracing.labels, labels);

        let merged = config.merge_inline_provider(("ffi", true)).unwrap();
        assert_eq!(merged.labels, labels);
        assert_eq!(merged.tracing.labels, labels);
    }

    #[test]
    fn test_parse_tracing_section() {
        figment::Jail::expect_with(|jail| {
            jail.create_file(
                "foundry.toml",
                r#"
                [profile.default]
                verbosity = 2

                [tracing]
                verbosity = 4
                disable_labels = true
                compact_labels = true
                trace_depth = 3
                decode_internal = true
                external_identification_timeout = 9

                [tracing.labels]
                0x0000000000000000000000000000000000000002 = "Bob"
            "#,
            )?;

            let config = Config::load().unwrap();
            assert_eq!(config.verbosity, 2);
            assert_eq!(config.tracing.verbosity, 4);
            assert!(config.tracing.disable_labels);
            assert_eq!(config.tracing.trace_depth, Some(3));
            assert!(config.tracing.decode_internal);
            assert!(config.tracing.compact_labels);
            assert_eq!(config.tracing.external_identification_timeout, 9);
            let labels =
                AddressHashMap::from_iter(vec![(Address::with_last_byte(2), "Bob".to_string())]);
            assert!(config.labels.is_empty());
            assert_eq!(config.tracing.labels, labels);
            assert!(config.warnings.is_empty());

            let serialized = config.to_string_pretty().unwrap();
            assert!(!serialized.contains("[labels]"));
            assert!(serialized.contains("[tracing.labels]"));

            jail.create_file("foundry.toml", &serialized)?;
            let reloaded = Config::load().unwrap();
            assert!(reloaded.labels.is_empty());
            assert_eq!(reloaded.tracing.labels, labels);
            assert!(reloaded.warnings.is_empty());

            Ok(())
        });
    }

    #[test]
    fn test_external_identification_timeout_env() {
        figment::Jail::expect_with(|jail| {
            jail.set_env("FOUNDRY_TRACING_EXTERNAL_IDENTIFICATION_TIMEOUT", "0");

            let config = Config::load().unwrap();

            assert_eq!(config.tracing.external_identification_timeout, 0);
            Ok(())
        });
    }

    #[test]
    fn test_global_and_tracing_verbosity_are_independent() {
        figment::Jail::expect_with(|jail| {
            jail.create_file(
                "foundry.toml",
                r#"
                [profile.default]
                verbosity = 4

                [tracing]
                disable_labels = true
            "#,
            )?;

            let config = Config::load().unwrap();
            assert_eq!(config.verbosity, 4);
            assert_eq!(config.tracing.verbosity, 0);
            assert!(config.tracing.disable_labels);
            assert_eq!(config.tracing.external_identification_timeout, 5);

            Ok(())
        });
    }

    #[test]
    fn test_label_aliases_preserve_provider_precedence() {
        let address = Address::with_last_byte(1);
        let labels = |label: &str| AddressHashMap::from_iter([(address, label.to_string())]);
        let provider = |global: &str, local: &str| {
            let figment = Config::merge_toml_provider(
                Figment::from(Config::default()),
                Toml::string(global).nested(),
                Config::DEFAULT_PROFILE,
                true,
            );
            Config::merge_toml_provider(
                figment,
                Toml::string(local).nested(),
                Config::DEFAULT_PROFILE,
                true,
            )
        };

        let config = Config::from_provider(provider(
            r#"[tracing.labels]
            0x0000000000000000000000000000000000000001 = "global""#,
            r#"[labels]
            0x0000000000000000000000000000000000000001 = "local""#,
        ))
        .unwrap();
        assert_eq!(config.tracing.labels, labels("local"));

        let config = Config::from_provider(provider(
            r#"[labels]
            0x0000000000000000000000000000000000000001 = "global""#,
            r#"[tracing.labels]
            0x0000000000000000000000000000000000000001 = "local""#,
        ))
        .unwrap();
        assert_eq!(config.tracing.labels, labels("local"));
    }

    #[test]
    fn test_malformed_tracing_labels_are_not_replaced() {
        let provider = Toml::string(
            r#"
            [profile.default.labels]
            0x0000000000000000000000000000000000000001 = "legacy"

            [profile.default.tracing]
            labels = "invalid"
            "#,
        )
        .nested();

        assert!(Config::from_provider(provider).is_err());
    }

    #[test]
    fn test_parse_vyper() {
        figment::Jail::expect_with(|jail| {
            jail.create_file(
                "foundry.toml",
                r#"
                [vyper]
                optimize = "O1"
                path = "/path/to/vyper"
                experimental_codegen = true
                venom_experimental = false
                debug = true
                enable_decimals = true

                [vyper.venom]
                disable_inlining = true
                disable_cse = true
                disable_sccp = false
                disable_load_elimination = true
                disable_dead_store_elimination = false
                disable_algebraic_optimization = true
                disable_branch_optimization = false
                disable_assert_elimination = true
                disable_mem2var = false
                disable_simplify_cfg = true
                disable_remove_unused_variables = false
                inline_threshold = 15
            "#,
            )?;

            let config = Config::load().unwrap();
            assert_eq!(
                config.vyper,
                VyperConfig {
                    optimize: Some(VyperOptimizationMode::O1),
                    opt_level: None,
                    path: Some("/path/to/vyper".into()),
                    experimental_codegen: Some(true),
                    venom_experimental: Some(false),
                    debug: Some(true),
                    enable_decimals: Some(true),
                    venom: Some(VyperVenomSettings {
                        disable_inlining: Some(true),
                        disable_cse: Some(true),
                        disable_sccp: Some(false),
                        disable_load_elimination: Some(true),
                        disable_dead_store_elimination: Some(false),
                        disable_algebraic_optimization: Some(true),
                        disable_branch_optimization: Some(false),
                        disable_assert_elimination: Some(true),
                        disable_mem2var: Some(false),
                        disable_simplify_cfg: Some(true),
                        disable_remove_unused_variables: Some(false),
                        inline_threshold: Some(15),
                    }),
                }
            );

            Ok(())
        });
    }

    #[test]
    fn test_vyper_settings_include_extended_config() {
        let config = Config {
            vyper: VyperConfig {
                opt_level: Some(VyperOptimizationLevel::O3),
                experimental_codegen: Some(true),
                venom_experimental: Some(false),
                debug: Some(true),
                enable_decimals: Some(true),
                venom: Some(VyperVenomSettings {
                    disable_cse: Some(true),
                    inline_threshold: Some(15),
                    ..Default::default()
                }),
                ..Default::default()
            },
            ..Config::default().normalized_optimizer_settings()
        };

        let settings = config.vyper_settings().unwrap();
        assert_eq!(settings.optimize, None);
        assert_eq!(settings.opt_level, Some(VyperOptimizationLevel::O3));
        assert_eq!(settings.experimental_codegen, Some(true));
        assert_eq!(settings.venom_experimental, Some(false));
        assert_eq!(settings.debug, Some(true));
        assert_eq!(settings.enable_decimals, Some(true));
        assert_eq!(
            settings.venom,
            Some(VyperVenomSettings {
                disable_cse: Some(true),
                inline_threshold: Some(15),
                ..Default::default()
            })
        );
    }

    #[test]
    fn vyper_opt_level_overrides_optimize() {
        let config = Config {
            vyper: VyperConfig {
                optimize: Some(VyperOptimizationMode::Gas),
                opt_level: Some(VyperOptimizationLevel::O3),
                ..Default::default()
            },
            ..Config::default().normalized_optimizer_settings()
        };

        let settings = config.vyper_settings().unwrap();
        assert_eq!(settings.optimize, None);
        assert_eq!(settings.opt_level, Some(VyperOptimizationLevel::O3));
    }

    #[test]
    fn test_parse_soldeer() {
        figment::Jail::expect_with(|jail| {
            jail.create_file(
                "foundry.toml",
                r#"
                [soldeer]
                remappings_generate = true
                remappings_regenerate = false
                remappings_version = true
                remappings_prefix = "@"
                remappings_location = "txt"
                recursive_deps = true
            "#,
            )?;

            let config = Config::load().unwrap();

            assert_eq!(
                config.soldeer,
                Some(SoldeerConfig {
                    remappings_generate: true,
                    remappings_regenerate: false,
                    remappings_version: true,
                    remappings_prefix: "@".to_string(),
                    remappings_location: RemappingsLocation::Txt,
                    recursive_deps: true,
                })
            );

            Ok(())
        });
    }

    #[test]
    fn test_parse_soldeer_dependencies() {
        use crate::soldeer::{MapDependency, SoldeerDependencyValue};

        figment::Jail::expect_with(|jail| {
            jail.create_file(
                "foundry.toml",
                r#"
                [dependencies]
                forge-std = "1.9.7"
                my-lib = { version = "1.0.0", git = "https://github.com/example/lib.git", tag = "v1.0.0" }
            "#,
            )?;

            let deps = Config::load().unwrap().dependencies.unwrap().0;
            assert_eq!(deps["forge-std"], SoldeerDependencyValue::Str("1.9.7".to_string()));
            assert_eq!(
                deps["my-lib"],
                SoldeerDependencyValue::Map(MapDependency {
                    version: "1.0.0".to_string(),
                    url: None,
                    git: Some("https://github.com/example/lib.git".to_string()),
                    rev: None,
                    branch: None,
                    tag: Some("v1.0.0".to_string()),
                    project_root: None,
                })
            );

            Ok(())
        });
    }

    // <https://github.com/foundry-rs/foundry/issues/18929>
    #[test]
    fn test_soldeer_dependency_error_names_the_problem() {
        figment::Jail::expect_with(|jail| {
            // A table without `version`.
            jail.create_file(
                "foundry.toml",
                r#"
                [dependencies]
                forge-std = { git = "https://github.com/foundry-rs/forge-std.git", tag = "v1.9.7" }
            "#,
            )?;
            let err = Config::load().unwrap_err().to_string();
            assert!(err.contains("missing field `version`"), "{err}");
            assert!(err.contains("dependencies.forge-std"), "{err}");
            assert!(!err.contains("untagged enum"), "{err}");

            // Neither a string nor a table.
            jail.create_file(
                "foundry.toml",
                r#"
                [dependencies]
                forge-std = 197
            "#,
            )?;
            let err = Config::load().unwrap_err().to_string();
            assert!(
                err.contains("expected a version string or a table with a `version` key"),
                "{err}"
            );
            assert!(!err.contains("untagged enum"), "{err}");

            Ok(())
        });
    }

    // <https://github.com/foundry-rs/foundry/issues/10926>
    #[test]
    fn test_resolve_mesc_by_chain_id() {
        let s = r#"{
    "mesc_version": "0.2.1",
    "default_endpoint": null,
    "endpoints": {
        "sophon_50104": {
            "name": "sophon_50104",
            "url": "https://rpc.sophon.xyz",
            "chain_id": "50104",
            "endpoint_metadata": {}
        }
    },
    "network_defaults": {
    },
    "network_names": {},
    "profiles": {
        "foundry": {
            "name": "foundry",
            "default_endpoint": "local_ethereum",
            "network_defaults": {
                "50104": "sophon_50104"
            },
            "profile_metadata": {},
            "use_mesc": true
        }
    },
    "global_metadata": {}
}"#;

        let config = serde_json::from_str(s).unwrap();
        let endpoint = mesc::query::get_endpoint_by_network(&config, "50104", Some("foundry"))
            .unwrap()
            .unwrap();
        assert_eq!(endpoint.url, "https://rpc.sophon.xyz");

        let s = r#"{
    "mesc_version": "0.2.1",
    "default_endpoint": null,
    "endpoints": {
        "sophon_50104": {
            "name": "sophon_50104",
            "url": "https://rpc.sophon.xyz",
            "chain_id": "50104",
            "endpoint_metadata": {}
        }
    },
    "network_defaults": {
        "50104": "sophon_50104"
    },
    "network_names": {},
    "profiles": {},
    "global_metadata": {}
}"#;

        let config = serde_json::from_str(s).unwrap();
        let endpoint = mesc::query::get_endpoint_by_network(&config, "50104", Some("foundry"))
            .unwrap()
            .unwrap();
        assert_eq!(endpoint.url, "https://rpc.sophon.xyz");
    }

    #[test]
    fn test_get_etherscan_config_with_unknown_chain() {
        figment::Jail::expect_with(|jail| {
            jail.create_file(
                "foundry.toml",
                r#"
                [etherscan]
                mainnet = { chain = 3658348, key = "api-key"}
            "#,
            )?;
            let config = Config::load().unwrap();
            let unknown_chain = Chain::from_id(3658348);
            let result = config.get_etherscan_config_with_chain(Some(unknown_chain));
            assert!(result.is_err());
            let error_msg = result.unwrap_err().to_string();
            assert!(error_msg.contains("No known Etherscan API URL for chain `3658348`"));
            assert!(error_msg.contains("Specify a `url`"));
            assert!(error_msg.contains("Verify the chain `3658348` is correct"));

            Ok(())
        });
    }

    #[test]
    fn test_get_etherscan_config_with_existing_chain_and_url() {
        figment::Jail::expect_with(|jail| {
            jail.create_file(
                "foundry.toml",
                r#"
                [etherscan]
                mainnet = { chain = 1, key = "api-key" }
            "#,
            )?;
            let config = Config::load().unwrap();
            let unknown_chain = Chain::from_id(1);
            let result = config.get_etherscan_config_with_chain(Some(unknown_chain));
            assert!(result.is_ok());
            Ok(())
        });
    }

    #[test]
    fn test_can_inherit_a_base_toml() {
        figment::Jail::expect_with(|jail| {
            // Create base config file with optimizer_runs = 800
            jail.create_file(
                "base-config.toml",
                r#"
                    [profile.default]
                    optimizer_runs = 800

                    [invariant]
                    runs = 1000

                    [rpc_endpoints]
                    mainnet = "https://example.com"
                    optimism = "https://example-2.com/"
                    "#,
            )?;

            // Create local config that inherits from base-config.toml
            jail.create_file(
                "foundry.toml",
                r#"
                    [profile.default]
                    extends = "base-config.toml"

                    [invariant]
                    runs = 333
                    depth = 15

                    [rpc_endpoints]
                    mainnet = "https://test.xyz/rpc"
                    "#,
            )?;

            let config = Config::load().unwrap();
            assert_eq!(config.extends, Some(Extends::Path("base-config.toml".to_string())));

            // optimizer_runs should be inherited from base-config.toml
            assert_eq!(config.optimizer_runs, Some(800));

            // invariant settings should be overridden by local config
            assert_eq!(config.invariant.runs, 333);
            assert_eq!(config.invariant.depth, 15);

            // rpc_endpoints.mainnet should be overridden by local config
            // optimism should be inherited from base config
            let endpoints = config.rpc_endpoints.resolved();
            assert!(
                endpoints.get("mainnet").unwrap().url().unwrap().contains("https://test.xyz/rpc")
            );
            assert!(endpoints.get("optimism").unwrap().url().unwrap().contains("example-2.com"));

            Ok(())
        });
    }

    #[test]
    fn inherited_symbolic_sections_preserve_source_precedence() {
        figment::Jail::expect_with(|jail| {
            jail.create_file(
                "base.toml",
                r#"
                    [profile.default.symbolic]
                    max_paths = 10
                    depth = 100
                "#,
            )?;
            jail.create_file(
                "foundry.toml",
                r#"
                    [profile.default]
                    extends = "base.toml"

                    [symbolic]
                    max_paths = 20
                "#,
            )?;

            let config = Config::load().unwrap();
            assert_eq!(config.symbolic.max_paths, 20);
            assert_eq!(config.symbolic.depth, Some(100));

            jail.create_file(
                "base.toml",
                r#"
                    [symbolic]
                    max_paths = 30
                    depth = 200
                "#,
            )?;
            jail.create_file(
                "foundry.toml",
                r#"
                    [profile.default]
                    extends = "base.toml"

                    [profile.default.symbolic]
                    max_paths = 40
                "#,
            )?;

            let config = Config::load().unwrap();
            assert_eq!(config.symbolic.max_paths, 40);
            assert_eq!(config.symbolic.depth, Some(200));

            Ok(())
        });
    }

    #[test]
    fn inherited_symbolic_sections_detect_effective_collisions() {
        figment::Jail::expect_with(|jail| {
            jail.create_file(
                "base.toml",
                r#"
                    [profile.default.symbolic]
                    max_paths = 10
                "#,
            )?;
            jail.create_file(
                "foundry.toml",
                r#"
                    [profile.default]
                    extends = { path = "base.toml", strategy = "no-collision" }

                    [symbolic]
                    max_paths = 20
                "#,
            )?;

            let err = Config::load().unwrap_err().to_string();
            assert!(err.contains("Key collision detected"), "unexpected error: {err}");
            assert!(err.contains("symbolic"), "unexpected error: {err}");

            Ok(())
        });
    }

    #[test]
    fn inherited_label_aliases_preserve_source_precedence() {
        figment::Jail::expect_with(|jail| {
            let address = Address::with_last_byte(1);

            jail.create_file(
                "base.toml",
                r#"
                    [profile.default.tracing.labels]
                    0x0000000000000000000000000000000000000001 = "base"
                "#,
            )?;
            jail.create_file(
                "foundry.toml",
                r#"
                    [profile.default]
                    extends = "base.toml"

                    [profile.default.labels]
                    0x0000000000000000000000000000000000000001 = "local"
                "#,
            )?;

            let config = Config::load().unwrap();
            assert_eq!(config.tracing.labels.get(&address).map(String::as_str), Some("local"));

            jail.create_file(
                "base.toml",
                r#"
                    [profile.default.labels]
                    0x0000000000000000000000000000000000000001 = "base"
                "#,
            )?;
            jail.create_file(
                "foundry.toml",
                r#"
                    [profile.default]
                    extends = "base.toml"

                    [profile.default.tracing.labels]
                    0x0000000000000000000000000000000000000001 = "local"
                "#,
            )?;

            let config = Config::load().unwrap();
            assert_eq!(config.tracing.labels.get(&address).map(String::as_str), Some("local"));

            jail.create_file(
                "base.toml",
                r#"
                    [profile.default.tracing.labels]
                    0x0000000000000000000000000000000000000001 = "base"
                "#,
            )?;
            jail.create_file(
                "foundry.toml",
                r#"
                    [profile.default]
                    extends = "base.toml"

                    [labels]
                    0x0000000000000000000000000000000000000001 = "local"
                "#,
            )?;

            let config = Config::load().unwrap();
            assert_eq!(config.tracing.labels.get(&address).map(String::as_str), Some("local"));
            assert_eq!(
                config.warnings,
                vec![Warning::DeprecatedKey {
                    old: "[labels]".to_string(),
                    new: "[tracing.labels]".to_string(),
                }]
            );

            jail.create_file(
                "base.toml",
                r#"
                    [labels]
                    0x0000000000000000000000000000000000000001 = "base"
                "#,
            )?;
            jail.create_file(
                "foundry.toml",
                r#"
                    [profile.default]
                    extends = "base.toml"

                    [profile.default.tracing.labels]
                    0x0000000000000000000000000000000000000001 = "local"
                "#,
            )?;

            let config = Config::load().unwrap();
            assert_eq!(config.tracing.labels.get(&address).map(String::as_str), Some("local"));

            Ok(())
        });
    }

    #[test]
    fn inherited_label_aliases_detect_effective_collisions() {
        figment::Jail::expect_with(|jail| {
            jail.create_file(
                "base.toml",
                r#"
                    [profile.default.tracing.labels]
                    0x0000000000000000000000000000000000000001 = "base"
                "#,
            )?;
            jail.create_file(
                "foundry.toml",
                r#"
                    [profile.default]
                    extends = { path = "base.toml", strategy = "no-collision" }

                    [labels]
                    0x0000000000000000000000000000000000000001 = "local"
                "#,
            )?;

            let err = Config::load().unwrap_err().to_string();
            assert_eq!(
                err,
                "failed to extract foundry config:\n\
                 foundry config error: Key collision detected in profile 'default' when extending \
                 'base.toml'. Conflicting keys: [\"tracing\"]. Remove them from one file, or set \
                 `strategy` in `extends` to \"extend-arrays\" (the default) or \"replace-arrays\".\n"
            );

            Ok(())
        });
    }

    #[test]
    fn inherited_fuzz_section_remains_invariant_fallback() {
        figment::Jail::expect_with(|jail| {
            jail.create_file(
                "base.toml",
                r#"
                    [fuzz]
                    include_storage = false
                    dictionary_weight = 99
                "#,
            )?;
            jail.create_file(
                "foundry.toml",
                r#"
                    [profile.default]
                    extends = "base.toml"

                    [invariant]
                    runs = 420
                "#,
            )?;

            let config = Config::load().unwrap();
            assert_eq!(config.invariant.runs, 420);
            assert!(!config.invariant.dictionary.include_storage);
            assert_eq!(config.invariant.dictionary.dictionary_weight, 99);

            Ok(())
        });
    }

    #[test]
    fn test_inheritance_validation() {
        figment::Jail::expect_with(|jail| {
            // Test 1: Base file with 'extends' should fail
            jail.create_file(
                "base-with-inherit.toml",
                r#"
                    [profile.default]
                    extends = "another.toml"
                    optimizer_runs = 800
                    "#,
            )?;

            jail.create_file(
                "foundry.toml",
                r#"
                    [profile.default]
                    extends = "base-with-inherit.toml"
                    "#,
            )?;

            // Should fail because base file has 'extends'
            let result = Config::load();
            assert!(result.is_err());
            assert!(result.unwrap_err().to_string().contains("Nested inheritance is not allowed"));

            // Test 2: Circular reference should fail
            jail.create_file(
                "foundry.toml",
                r#"
                    [profile.default]
                    extends = "foundry.toml"
                    "#,
            )?;

            let result = Config::load();
            assert!(result.is_err());
            assert!(result.unwrap_err().to_string().contains("cannot inherit from itself"));

            // Test 3: Non-existent base file should fail
            jail.create_file(
                "foundry.toml",
                r#"
                    [profile.default]
                    extends = "non-existent.toml"
                    "#,
            )?;

            let result = Config::load();
            assert!(result.is_err());
            let err_msg = result.unwrap_err().to_string();
            assert!(
                err_msg.contains("does not exist")
                    || err_msg.contains("Failed to resolve inherited config path"),
                "Error message: {err_msg}"
            );

            Ok(())
        });
    }

    #[test]
    fn test_inheritance_from_profile_name_hints_at_default() {
        figment::Jail::expect_with(|jail| {
            jail.create_file(
                "foundry.toml",
                r#"
                    [profile.default]
                    optimizer_runs = 200

                    [profile.ci]
                    extends = "default"
                    "#,
            )?;
            jail.set_env("FOUNDRY_PROFILE", "ci");

            let err_msg = Config::load().unwrap_err().to_string();
            assert!(
                err_msg.contains("every profile already inherits from `[profile.default]`"),
                "Error message: {err_msg}"
            );

            Ok(())
        });
    }

    #[test]
    fn test_complex_inheritance_merging() {
        figment::Jail::expect_with(|jail| {
            // Create a comprehensive base config
            jail.create_file(
                "base.toml",
                r#"
                    [profile.default]
                    optimizer = true
                    optimizer_runs = 1000
                    via_ir = false
                    solc = "0.8.19"

                    [invariant]
                    runs = 500
                    depth = 100

                    [fuzz]
                    runs = 256
                    seed = "0x123"

                    [rpc_endpoints]
                    mainnet = "https://base-mainnet.com"
                    optimism = "https://base-optimism.com"
                    arbitrum = "https://base-arbitrum.com"
                    "#,
            )?;

            // Create local config that overrides some values
            jail.create_file(
                "foundry.toml",
                r#"
                    [profile.default]
                    extends = "base.toml"
                    optimizer_runs = 200  # Override
                    via_ir = true        # Override
                    # optimizer and solc are inherited

                    [invariant]
                    runs = 333  # Override
                    # depth is inherited

                    # fuzz section is fully inherited

                    [rpc_endpoints]
                    mainnet = "https://local-mainnet.com"  # Override
                    # optimism and arbitrum are inherited
                    polygon = "https://local-polygon.com"  # New
                    "#,
            )?;

            let config = Config::load().unwrap();

            // Check profile.default values
            assert_eq!(config.optimizer, Some(true));
            assert_eq!(config.optimizer_runs, Some(200));
            assert_eq!(config.via_ir, true);
            assert_eq!(config.solc, Some(SolcReq::Version(Version::new(0, 8, 19))));

            // Check invariant section
            assert_eq!(config.invariant.runs, 333);
            assert_eq!(config.invariant.depth, 100);

            // Check fuzz section (fully inherited)
            assert_eq!(config.fuzz.runs, 256);
            assert_eq!(config.fuzz.seed, Some(U256::from(0x123)));

            // Check rpc_endpoints
            let endpoints = config.rpc_endpoints.resolved();
            assert!(endpoints.get("mainnet").unwrap().url().unwrap().contains("local-mainnet"));
            assert!(endpoints.get("optimism").unwrap().url().unwrap().contains("base-optimism"));
            assert!(endpoints.get("arbitrum").unwrap().url().unwrap().contains("base-arbitrum"));
            assert!(endpoints.get("polygon").unwrap().url().unwrap().contains("local-polygon"));

            Ok(())
        });
    }

    #[test]
    fn test_inheritance_with_different_profiles() {
        figment::Jail::expect_with(|jail| {
            // Create base config with multiple profiles
            jail.create_file(
                "base.toml",
                r#"
                    [profile.default]
                    optimizer = true
                    optimizer_runs = 200

                    [profile.ci]
                    optimizer = true
                    optimizer_runs = 10000
                    via_ir = true

                    [profile.dev]
                    optimizer = false
                    "#,
            )?;

            // Local config inherits from base - only for default profile
            jail.create_file(
                "foundry.toml",
                r#"
                    [profile.default]
                    extends = "base.toml"
                    verbosity = 3

                    [profile.ci]
                    optimizer_runs = 5000  # This doesn't inherit from base.toml's ci profile
                    "#,
            )?;

            // Test default profile
            let config = Config::load().unwrap();
            assert_eq!(config.optimizer, Some(true));
            assert_eq!(config.optimizer_runs, Some(200));
            assert_eq!(config.verbosity, 3);

            // Test CI profile (NO 'extends', so doesn't inherit from base)
            jail.set_env("FOUNDRY_PROFILE", "ci");
            let config = Config::load().unwrap();
            assert_eq!(config.optimizer_runs, Some(5000));
            assert_eq!(config.optimizer, Some(true));
            // via_ir is not set in local ci profile and there's no 'extends', so default
            assert_eq!(config.via_ir, false);

            Ok(())
        });
    }

    #[test]
    fn test_inheritance_with_env_vars() {
        figment::Jail::expect_with(|jail| {
            jail.create_file(
                "base.toml",
                r#"
                    [profile.default]
                    optimizer_runs = 500
                    sender = "0x0000000000000000000000000000000000000001"
                    verbosity = 1
                    "#,
            )?;

            jail.create_file(
                "foundry.toml",
                r#"
                    [profile.default]
                    extends = "base.toml"
                    verbosity = 2
                    "#,
            )?;

            // Environment variables should override both base and local values
            jail.set_env("FOUNDRY_OPTIMIZER_RUNS", "999");
            jail.set_env("FOUNDRY_VERBOSITY", "4");

            let config = Config::load().unwrap();
            assert_eq!(config.optimizer_runs, Some(999));
            assert_eq!(config.verbosity, 4);
            assert_eq!(config.sender, Address::with_last_byte(1));

            Ok(())
        });
    }

    #[test]
    fn test_inheritance_with_subdirectories() {
        figment::Jail::expect_with(|jail| {
            // Create base config in a subdirectory
            jail.create_dir("configs")?;
            jail.create_file(
                "configs/base.toml",
                r#"
                    [profile.default]
                    optimizer_runs = 800
                    src = "contracts"
                    "#,
            )?;

            // Reference it with relative path
            jail.create_file(
                "foundry.toml",
                r#"
                    [profile.default]
                    extends = "configs/base.toml"
                    test = "tests"
                    "#,
            )?;

            let config = Config::load().unwrap();
            assert_eq!(config.optimizer_runs, Some(800));
            assert_eq!(config.src, PathBuf::from("contracts"));
            assert_eq!(config.test, PathBuf::from("tests"));

            // Test with parent directory reference
            jail.create_dir("project")?;
            jail.create_file(
                "shared-base.toml",
                r#"
                    [profile.default]
                    optimizer_runs = 1500
                    "#,
            )?;

            jail.create_file(
                "project/foundry.toml",
                r#"
                    [profile.default]
                    extends = "../shared-base.toml"
                    "#,
            )?;

            std::env::set_current_dir(jail.directory().join("project")).unwrap();
            let config = Config::load().unwrap();
            assert_eq!(config.optimizer_runs, Some(1500));

            Ok(())
        });
    }

    #[test]
    fn test_inheritance_with_empty_files() {
        figment::Jail::expect_with(|jail| {
            // Empty base file
            jail.create_file(
                "base.toml",
                r#"
                    [profile.default]
                    "#,
            )?;

            jail.create_file(
                "foundry.toml",
                r#"
                    [profile.default]
                    extends = "base.toml"
                    optimizer_runs = 300
                    "#,
            )?;

            let config = Config::load().unwrap();
            assert_eq!(config.optimizer_runs, Some(300));

            // Empty local file (only 'extends')
            jail.create_file(
                "base2.toml",
                r#"
                    [profile.default]
                    optimizer_runs = 400
                    via_ir = true
                    "#,
            )?;

            jail.create_file(
                "foundry.toml",
                r#"
                    [profile.default]
                    extends = "base2.toml"
                    "#,
            )?;

            let config = Config::load().unwrap();
            assert_eq!(config.optimizer_runs, Some(400));
            assert!(config.via_ir);

            Ok(())
        });
    }

    #[test]
    fn test_inheritance_array_and_table_merging() {
        figment::Jail::expect_with(|jail| {
            jail.create_file(
                "base.toml",
                r#"
                    [profile.default]
                    libs = ["lib", "node_modules"]
                    ignored_error_codes = [5667, 1878]
                    extra_output = ["metadata", "ir"]

                    [profile.default.model_checker]
                    engine = "chc"
                    timeout = 10000
                    targets = ["assert"]

                    [profile.default.optimizer_details]
                    peephole = true
                    inliner = true
                    "#,
            )?;

            jail.create_file(
                "foundry.toml",
                r#"
                    [profile.default]
                    extends = "base.toml"
                    libs = ["custom-lib"]  # Concatenates with base array
                    ignored_error_codes = [2018]  # Concatenates with base array

                    [profile.default.model_checker]
                    timeout = 5000  # Overrides base value
                    # engine and targets are inherited

                    [profile.default.optimizer_details]
                    jumpdest_remover = true  # Adds new field
                    # peephole and inliner are inherited
                    "#,
            )?;

            let config = Config::load().unwrap();

            // Arrays are now concatenated with admerge (base + local)
            assert_eq!(
                config.libs,
                vec![
                    PathBuf::from("lib"),
                    PathBuf::from("node_modules"),
                    PathBuf::from("custom-lib")
                ]
            );
            assert_eq!(
                config.ignored_error_codes,
                vec![
                    SolidityErrorCode::UnusedFunctionParameter, // 5667 from base.toml
                    SolidityErrorCode::SpdxLicenseNotProvided,  // 1878 from base.toml
                    SolidityErrorCode::FunctionStateMutabilityCanBeRestricted  // 2018 from local
                ]
            );

            // Tables are deep-merged
            assert_eq!(config.model_checker.as_ref().unwrap().timeout, Some(5000));
            assert_eq!(
                config.model_checker.as_ref().unwrap().engine,
                Some(ModelCheckerEngine::CHC)
            );
            assert_eq!(
                config.model_checker.as_ref().unwrap().targets,
                Some(vec![ModelCheckerTarget::Assert])
            );

            // optimizer_details table is actually merged, not replaced
            assert_eq!(config.optimizer_details.as_ref().unwrap().peephole, Some(true));
            assert_eq!(config.optimizer_details.as_ref().unwrap().inliner, Some(true));
            assert_eq!(config.optimizer_details.as_ref().unwrap().jumpdest_remover, None);

            Ok(())
        });
    }

    #[test]
    fn test_inheritance_with_special_sections() {
        figment::Jail::expect_with(|jail| {
            jail.create_file(
                "base.toml",
                r#"
                    [profile.default]
                    # Base file should not have 'extends' to avoid nested inheritance

                    [labels]
                    "0x0000000000000000000000000000000000000001" = "Alice"
                    "0x0000000000000000000000000000000000000002" = "Bob"

                    [[profile.default.fs_permissions]]
                    access = "read"
                    path = "./src"

                    [[profile.default.fs_permissions]]
                    access = "read-write"
                    path = "./cache"
                    "#,
            )?;

            jail.create_file(
                "foundry.toml",
                r#"
                    [profile.default]
                    extends = "base.toml"

                    [labels]
                    "0x0000000000000000000000000000000000000002" = "Bob Updated"
                    "0x0000000000000000000000000000000000000003" = "Charlie"

                    [[profile.default.fs_permissions]]
                    access = "read"
                    path = "./test"
                    "#,
            )?;

            let config = Config::load().unwrap();

            // Labels should be merged
            assert_eq!(config.labels.get(&Address::with_last_byte(1)), Some(&"Alice".to_string()));
            assert_eq!(
                config.labels.get(&Address::with_last_byte(2)),
                Some(&"Bob Updated".to_string())
            );
            assert_eq!(
                config.labels.get(&Address::with_last_byte(3)),
                Some(&"Charlie".to_string())
            );

            // fs_permissions array is now concatenated with addmerge (base + local)
            assert_eq!(config.fs_permissions.permissions.len(), 3); // 2 from base + 1 from local
            // Check that all permissions are present
            assert!(
                config
                    .fs_permissions
                    .permissions
                    .iter()
                    .any(|p| p.path.to_str().unwrap() == "./src")
            );
            assert!(
                config
                    .fs_permissions
                    .permissions
                    .iter()
                    .any(|p| p.path.to_str().unwrap() == "./cache")
            );
            assert!(
                config
                    .fs_permissions
                    .permissions
                    .iter()
                    .any(|p| p.path.to_str().unwrap() == "./test")
            );

            Ok(())
        });
    }

    #[test]
    fn test_inheritance_with_compilation_settings() {
        figment::Jail::expect_with(|jail| {
            jail.create_file(
                "base.toml",
                r#"
                    [profile.default]
                    solc = "0.8.19"
                    evm_version = "paris"
                    via_ir = false
                    optimizer = true
                    optimizer_runs = 200

                    [profile.default.optimizer_details]
                    peephole = true
                    inliner = false
                    jumpdest_remover = true
                    order_literals = false
                    deduplicate = true
                    cse = true
                    constant_optimizer = true
                    yul = true

                    [profile.default.optimizer_details.yul_details]
                    stack_allocation = true
                    optimizer_steps = "dhfoDgvulfnTUtnIf"
                    "#,
            )?;

            jail.create_file(
                "foundry.toml",
                r#"
                    [profile.default]
                    extends = "base.toml"
                    evm_version = "shanghai"  # Override
                    optimizer_runs = 1000  # Override

                    [profile.default.optimizer_details]
                    inliner = true  # Override
                    # Rest inherited
                    "#,
            )?;

            let config = Config::load().unwrap();

            // Check compilation settings
            assert_eq!(config.solc, Some(SolcReq::Version(Version::new(0, 8, 19))));
            assert_eq!(config.evm_version, EvmVersion::Shanghai);
            assert_eq!(config.via_ir, false);
            assert_eq!(config.optimizer, Some(true));
            assert_eq!(config.optimizer_runs, Some(1000));

            // Check optimizer details - the table is actually merged
            let details = config.optimizer_details.as_ref().unwrap();
            assert_eq!(details.peephole, Some(true));
            assert_eq!(details.inliner, Some(true));
            assert_eq!(details.jumpdest_remover, None);
            assert_eq!(details.order_literals, None);
            assert_eq!(details.deduplicate, Some(true));
            assert_eq!(details.cse, Some(true));
            assert_eq!(details.constant_optimizer, None);
            assert_eq!(details.yul, Some(true));

            // Check yul details - inherited from base
            if let Some(yul_details) = details.yul_details.as_ref() {
                assert_eq!(yul_details.stack_allocation, Some(true));
                assert_eq!(yul_details.optimizer_steps, Some("dhfoDgvulfnTUtnIf".to_string()));
            }

            Ok(())
        });
    }

    #[test]
    fn test_inheritance_with_remappings() {
        figment::Jail::expect_with(|jail| {
            jail.create_file(
                "base.toml",
                r#"
                    [profile.default]
                    remappings = [
                        "forge-std/=lib/forge-std/src/",
                        "@openzeppelin/=lib/openzeppelin-contracts/",
                        "ds-test/=lib/ds-test/src/"
                    ]
                    auto_detect_remappings = false
                    "#,
            )?;

            jail.create_file(
                "foundry.toml",
                r#"
                    [profile.default]
                    extends = "base.toml"
                    remappings = [
                        "@custom/=lib/custom/",
                        "ds-test/=lib/forge-std/lib/ds-test/src/"  # Note: This will be added alongside base remappings
                    ]
                    "#,
            )?;

            let config = Config::load().unwrap();

            // Remappings array is now concatenated with admerge (base + local)
            assert!(config.remappings.iter().any(|r| r.to_string().contains("@custom/")));
            assert!(config.remappings.iter().any(|r| r.to_string().contains("ds-test/")));
            assert!(config.remappings.iter().any(|r| r.to_string().contains("forge-std/")));
            assert!(config.remappings.iter().any(|r| r.to_string().contains("@openzeppelin/")));

            // auto_detect_remappings should be inherited
            assert!(!config.auto_detect_remappings);

            Ok(())
        });
    }

    #[test]
    fn test_inheritance_with_multiple_profiles_and_single_file() {
        figment::Jail::expect_with(|jail| {
            // Create base config with prod and test profiles
            jail.create_file(
                "base.toml",
                r#"
                    [profile.prod]
                    optimizer = true
                    optimizer_runs = 10000
                    via_ir = true

                    [profile.test]
                    optimizer = false

                    [profile.test.fuzz]
                    runs = 100
                    "#,
            )?;

            // Local config inherits from base for prod profile
            jail.create_file(
                "foundry.toml",
                r#"
                    [profile.prod]
                    extends = "base.toml"
                    evm_version = "shanghai"  # Additional setting

                    [profile.test]
                    extends = "base.toml"

                    [profile.test.fuzz]
                    runs = 500  # Override
                    "#,
            )?;

            // Test prod profile
            jail.set_env("FOUNDRY_PROFILE", "prod");
            let config = Config::load().unwrap();
            assert_eq!(config.optimizer, Some(true));
            assert_eq!(config.optimizer_runs, Some(10000));
            assert_eq!(config.via_ir, true);
            assert_eq!(config.evm_version, EvmVersion::Shanghai);

            // Test test profile
            jail.set_env("FOUNDRY_PROFILE", "test");
            let config = Config::load().unwrap();
            assert_eq!(config.optimizer, Some(false));
            assert_eq!(config.fuzz.runs, 500);

            Ok(())
        });
    }

    #[test]
    fn test_inheritance_with_multiple_profiles_and_files() {
        figment::Jail::expect_with(|jail| {
            jail.create_file(
                "prod.toml",
                r#"
                    [profile.prod]
                    optimizer = true
                    optimizer_runs = 20000
                    gas_limit = 50000000
                    "#,
            )?;
            jail.create_file(
                "dev.toml",
                r#"
                    [profile.dev]
                    optimizer = true
                    optimizer_runs = 333
                    gas_limit = 555555
                    "#,
            )?;

            // Local config with only both profiles
            jail.create_file(
                "foundry.toml",
                r#"
                    [profile.dev]
                    extends = "dev.toml"
                    sender = "0x0000000000000000000000000000000000000001"

                    [profile.prod]
                    extends = "prod.toml"
                    sender = "0x0000000000000000000000000000000000000002"
                    "#,
            )?;

            // Test that prod profile correctly inherits even without a default profile
            jail.set_env("FOUNDRY_PROFILE", "dev");
            let config = Config::load().unwrap();
            assert_eq!(config.optimizer, Some(true));
            assert_eq!(config.optimizer_runs, Some(333));
            assert_eq!(config.gas_limit, 555555.into());
            assert_eq!(config.sender, Address::with_last_byte(1));

            // Test that prod profile correctly inherits even without a default profile
            jail.set_env("FOUNDRY_PROFILE", "prod");
            let config = Config::load().unwrap();
            assert_eq!(config.optimizer, Some(true));
            assert_eq!(config.optimizer_runs, Some(20000));
            assert_eq!(config.gas_limit, 50000000.into());
            assert_eq!(config.sender, Address::with_last_byte(2));

            Ok(())
        });
    }

    #[test]
    fn test_extends_strategy_extend_arrays() {
        figment::Jail::expect_with(|jail| {
            // Create base config with arrays
            jail.create_file(
                "base.toml",
                r#"
                    [profile.default]
                    libs = ["lib", "node_modules"]
                    ignored_error_codes = [5667, 1878]
                    optimizer_runs = 200
                    "#,
            )?;

            // Local config extends with extend-arrays strategy (concatenates arrays)
            jail.create_file(
                "foundry.toml",
                r#"
                    [profile.default]
                    extends = "base.toml"
                    libs = ["mylib", "customlib"]
                    ignored_error_codes = [1234]
                    optimizer_runs = 500
                    "#,
            )?;

            let config = Config::load().unwrap();

            // Arrays should be concatenated (base + local)
            assert_eq!(config.libs.len(), 4);
            assert!(config.libs.iter().any(|l| l.to_str() == Some("lib")));
            assert!(config.libs.iter().any(|l| l.to_str() == Some("node_modules")));
            assert!(config.libs.iter().any(|l| l.to_str() == Some("mylib")));
            assert!(config.libs.iter().any(|l| l.to_str() == Some("customlib")));

            assert_eq!(config.ignored_error_codes.len(), 3);
            assert!(
                config.ignored_error_codes.contains(&SolidityErrorCode::UnusedFunctionParameter)
            ); // 5667
            assert!(
                config.ignored_error_codes.contains(&SolidityErrorCode::SpdxLicenseNotProvided)
            ); // 1878
            assert!(config.ignored_error_codes.contains(&SolidityErrorCode::from(1234u64))); // 1234 - generic

            // Non-array values should be replaced
            assert_eq!(config.optimizer_runs, Some(500));

            Ok(())
        });
    }

    #[test]
    fn test_extends_strategy_replace_arrays() {
        figment::Jail::expect_with(|jail| {
            // Create base config with arrays
            jail.create_file(
                "base.toml",
                r#"
                    [profile.default]
                    libs = ["lib", "node_modules"]
                    ignored_error_codes = [5667, 1878]
                    optimizer_runs = 200
                    "#,
            )?;

            // Local config extends with replace-arrays strategy (replaces arrays entirely)
            jail.create_file(
                "foundry.toml",
                r#"
                    [profile.default]
                    extends = { path = "base.toml", strategy = "replace-arrays" }
                    libs = ["mylib", "customlib"]
                    ignored_error_codes = [1234]
                    optimizer_runs = 500
                    "#,
            )?;

            let config = Config::load().unwrap();

            // Arrays should be replaced entirely (only local values)
            assert_eq!(config.libs.len(), 2);
            assert!(config.libs.iter().any(|l| l.to_str() == Some("mylib")));
            assert!(config.libs.iter().any(|l| l.to_str() == Some("customlib")));
            assert!(!config.libs.iter().any(|l| l.to_str() == Some("lib")));
            assert!(!config.libs.iter().any(|l| l.to_str() == Some("node_modules")));

            assert_eq!(config.ignored_error_codes.len(), 1);
            assert!(config.ignored_error_codes.contains(&SolidityErrorCode::from(1234u64))); // 1234
            assert!(
                !config.ignored_error_codes.contains(&SolidityErrorCode::UnusedFunctionParameter)
            ); // 5667

            // Non-array values should be replaced
            assert_eq!(config.optimizer_runs, Some(500));

            Ok(())
        });
    }

    #[test]
    fn test_extends_strategy_no_collision_success() {
        figment::Jail::expect_with(|jail| {
            // Create base config
            jail.create_file(
                "base.toml",
                r#"
                    [profile.default]
                    optimizer = true
                    optimizer_runs = 200
                    src = "src"
                    "#,
            )?;

            // Local config extends with no-collision strategy and no conflicts
            jail.create_file(
                "foundry.toml",
                r#"
                    [profile.default]
                    extends = { path = "base.toml", strategy = "no-collision" }
                    test = "tests"
                    libs = ["lib"]
                    "#,
            )?;

            let config = Config::load().unwrap();

            // Values from base should be present
            assert_eq!(config.optimizer, Some(true));
            assert_eq!(config.optimizer_runs, Some(200));
            assert_eq!(config.src, PathBuf::from("src"));

            // Values from local should be present
            assert_eq!(config.test, PathBuf::from("tests"));
            assert_eq!(config.libs.len(), 1);
            assert!(config.libs.iter().any(|l| l.to_str() == Some("lib")));

            Ok(())
        });
    }

    #[test]
    fn test_extends_strategy_no_collision_error() {
        figment::Jail::expect_with(|jail| {
            // Create base config
            jail.create_file(
                "base.toml",
                r#"
                    [profile.default]
                    optimizer = true
                    optimizer_runs = 200
                    libs = ["lib", "node_modules"]
                    "#,
            )?;

            // Local config extends with no-collision strategy but has conflicts
            jail.create_file(
                "foundry.toml",
                r#"
                    [profile.default]
                    extends = { path = "base.toml", strategy = "no-collision" }
                    optimizer_runs = 500
                    libs = ["mylib"]
                    "#,
            )?;

            // Loading should fail due to key collision
            let result = Config::load();

            if let Ok(config) = result {
                panic!(
                    "Expected error but got config with optimizer_runs: {:?}, libs: {:?}",
                    config.optimizer_runs, config.libs
                );
            }

            let err = result.unwrap_err();
            let err_str = err.to_string();
            assert!(
                err_str.contains("Key collision detected") || err_str.contains("collision"),
                "Error message doesn't mention collision: {err_str}"
            );

            Ok(())
        });
    }

    #[test]
    fn test_extends_both_syntaxes() {
        figment::Jail::expect_with(|jail| {
            // Create base config
            jail.create_file(
                "base.toml",
                r#"
                    [profile.default]
                    libs = ["lib"]
                    optimizer = true
                    "#,
            )?;

            // Test 1: Simple string syntax (should use default extend-arrays)
            jail.create_file(
                "foundry_string.toml",
                r#"
                    [profile.default]
                    extends = "base.toml"
                    libs = ["custom"]
                    "#,
            )?;

            // Test 2: Object syntax with explicit strategy
            jail.create_file(
                "foundry_object.toml",
                r#"
                    [profile.default]
                    extends = { path = "base.toml", strategy = "replace-arrays" }
                    libs = ["custom"]
                    "#,
            )?;

            // Test string syntax (default extend-arrays)
            jail.set_env("FOUNDRY_CONFIG", "foundry_string.toml");
            let config = Config::load().unwrap();
            assert_eq!(config.libs.len(), 2); // Should concatenate
            assert!(config.libs.iter().any(|l| l.to_str() == Some("lib")));
            assert!(config.libs.iter().any(|l| l.to_str() == Some("custom")));

            // Test object syntax (replace-arrays)
            jail.set_env("FOUNDRY_CONFIG", "foundry_object.toml");
            let config = Config::load().unwrap();
            assert_eq!(config.libs.len(), 1); // Should replace
            assert!(config.libs.iter().any(|l| l.to_str() == Some("custom")));
            assert!(!config.libs.iter().any(|l| l.to_str() == Some("lib")));

            Ok(())
        });
    }

    #[test]
    fn test_extends_strategy_default_is_extend_arrays() {
        figment::Jail::expect_with(|jail| {
            // Create base config
            jail.create_file(
                "base.toml",
                r#"
                    [profile.default]
                    libs = ["lib", "node_modules"]
                    optimizer = true
                    "#,
            )?;

            // Local config extends without specifying strategy (should default to extend-arrays)
            jail.create_file(
                "foundry.toml",
                r#"
                    [profile.default]
                    extends = "base.toml"
                    libs = ["custom"]
                    optimizer = false
                    "#,
            )?;

            // Should work with default extend-arrays strategy
            let config = Config::load().unwrap();

            // Arrays should be concatenated by default
            assert_eq!(config.libs.len(), 3);
            assert!(config.libs.iter().any(|l| l.to_str() == Some("lib")));
            assert!(config.libs.iter().any(|l| l.to_str() == Some("node_modules")));
            assert!(config.libs.iter().any(|l| l.to_str() == Some("custom")));

            // Non-array values should be replaced
            assert_eq!(config.optimizer, Some(false));

            Ok(())
        });
    }

    #[test]
    fn test_deprecated_deny_warnings_is_handled() {
        figment::Jail::expect_with(|jail| {
            jail.create_file(
                "foundry.toml",
                r#"
                [profile.default]
                deny_warnings = true
                "#,
            )?;
            let config = Config::load().unwrap();

            // Assert that the deprecated flag is correctly interpreted
            assert_eq!(config.deny, DenyLevel::Warnings);
            Ok(())
        });
    }

    #[test]
    fn warns_on_deprecated_keys_in_inactive_profiles() {
        figment::Jail::expect_with(|jail| {
            jail.create_file(
                "foundry.toml",
                r#"
                [profile.default]
                src = "src"

                [profile.ci]
                deny_warnings = true
                "#,
            )?;

            let cfg = Config::load().unwrap();
            assert!(
                cfg.warnings.iter().any(|w| matches!(
                    w,
                    crate::Warning::DeprecatedKey { old, new }
                    if old == "deny_warnings" && new == "deny = \"warnings\""
                )),
                "Expected deprecated key warning for inactive profile, got: {:?}",
                cfg.warnings
            );
            Ok(())
        });
    }

    #[test]
    fn warns_on_deprecated_profile_names() {
        figment::Jail::expect_with(|jail| {
            jail.create_file(
                "foundry.toml",
                r#"
                [profile.cancun]
                "#,
            )?;

            let cfg = Config::load().unwrap();
            assert!(
                cfg.warnings.iter().any(|w| matches!(
                    w,
                    crate::Warning::DeprecatedKey { old, new }
                    if old == "cancun" && new == "evm_version = \"cancun\""
                )),
                "Expected deprecated profile-name warning, got: {:?}",
                cfg.warnings
            );
            Ok(())
        });
    }

    #[test]
    fn warns_on_unknown_keys_in_profile() {
        figment::Jail::expect_with(|jail| {
            jail.create_file(
                "foundry.toml",
                r#"
                [profile.default]
                unknown_key_xyz = 123
                "#,
            )?;

            let cfg = Config::load().unwrap();
            assert!(cfg.warnings.iter().any(
                |w| matches!(w, crate::Warning::UnknownKey { key, .. } if key == "unknown_key_xyz")
            ));
            Ok(())
        });
    }

    #[test]
    fn warns_on_unknown_keys_in_endpoint_entries() {
        figment::Jail::expect_with(|jail| {
            jail.create_file(
                "foundry.toml",
                r#"
                [profile.default.rpc_endpoints]
                local = { endpoint = "http://localhost:8545", retriez = 3 }

                [rpc_endpoints]
                mainnet = "https://eth.example"
                sepolia = { url = "https://sepolia.example", retries = 2, auth = "token" }
                optimism = { endpoints = ["https://op.example"], compute_units_per_second = 10 }
                base = { endpoint = "https://base.example", timeout = 5 }

                [etherscan]
                mainnet = { key = "KEY", chainId = 1 }
                sepolia = { key = "KEY", chain = 11155111, url = "https://api.example" }
                "#,
            )?;

            let cfg = Config::load().unwrap();
            let unknown: Vec<_> = cfg
                .warnings
                .iter()
                .filter_map(|w| match w {
                    crate::Warning::UnknownSectionKey { key, section, .. } => {
                        Some((key.as_str(), section.as_str()))
                    }
                    _ => None,
                })
                .collect();
            assert_eq!(
                unknown,
                [
                    ("retriez", "rpc_endpoints.local"),
                    ("timeout", "rpc_endpoints.base"),
                    ("chainId", "etherscan.mainnet"),
                ],
                "{:?}",
                cfg.warnings
            );
            Ok(())
        });
    }

    #[test]
    fn no_unknown_key_warning_for_network_field() {
        // Regression test: `network` is a flattened `Option` field of `NetworkConfigs`. It must
        // not trigger an unknown-key warning, regardless of whether it is set.
        figment::Jail::expect_with(|jail| {
            jail.create_file(
                "foundry.toml",
                r#"
                [profile.default]
                network = "tempo"
                "#,
            )?;

            let cfg = Config::load().unwrap();
            assert!(
                !cfg.warnings.iter().any(
                    |w| matches!(w, crate::Warning::UnknownKey { key, .. } if key == "network")
                ),
                "did not expect UnknownKey warning for `network`, got: {:?}",
                cfg.warnings
            );
            Ok(())
        });
    }

    #[test]
    fn no_unknown_key_warning_for_legacy_tempo_alias() {
        // Regression test: the legacy `tempo = true` alias must keep working without warnings.
        figment::Jail::expect_with(|jail| {
            jail.create_file(
                "foundry.toml",
                r#"
                [profile.default]
                tempo = true
                "#,
            )?;

            let cfg = Config::load().unwrap();
            assert!(
                !cfg.warnings
                    .iter()
                    .any(|w| matches!(w, crate::Warning::UnknownKey { key, .. } if key == "tempo")),
                "did not expect UnknownKey warning for `tempo`, got: {:?}",
                cfg.warnings
            );
            Ok(())
        });
    }

    #[test]
    #[cfg(feature = "monad")]
    fn no_unknown_key_warning_for_legacy_monad_alias() {
        figment::Jail::expect_with(|jail| {
            jail.create_file(
                "foundry.toml",
                r#"
                [profile.default]
                monad = true
                "#,
            )?;

            let cfg = Config::load().unwrap();
            assert!(
                !cfg.warnings
                    .iter()
                    .any(|w| matches!(w, crate::Warning::UnknownKey { key, .. } if key == "monad")),
                "did not expect UnknownKey warning for `monad`, got: {:?}",
                cfg.warnings
            );
            Ok(())
        });
    }

    #[test]
    #[cfg(not(feature = "monad"))]
    fn warns_for_monad_alias_without_monad_support() {
        figment::Jail::expect_with(|jail| {
            jail.create_file(
                "foundry.toml",
                r#"
                [profile.default]
                monad = true
                "#,
            )?;

            let cfg = Config::load().unwrap();
            assert!(
                cfg.warnings
                    .iter()
                    .any(|w| matches!(w, crate::Warning::UnknownKey { key, .. } if key == "monad")),
                "expected UnknownKey warning for `monad`, got: {:?}",
                cfg.warnings
            );
            Ok(())
        });
    }

    #[test]
    fn fails_on_ambiguous_version_in_compilation_restrictions() {
        figment::Jail::expect_with(|jail| {
            jail.create_file(
                "foundry.toml",
                r#"
                [profile.default]
                src = "src"

                [[profile.default.compilation_restrictions]]
                paths = "src/*.sol"
                version = "0.8.11"
                "#,
            )?;

            let err = Config::load().expect_err("expected bare version to fail");
            let err_msg = err.to_string();
            assert!(
                err_msg.contains("Invalid version format '0.8.11'")
                    && err_msg.contains("Bare version numbers are ambiguous"),
                "Expected error about ambiguous version, got: {err_msg}"
            );

            Ok(())
        });
    }

    #[test]
    fn accepts_explicit_version_requirements() {
        figment::Jail::expect_with(|jail| {
            jail.create_file(
                "foundry.toml",
                r#"
                [profile.default]
                src = "src"

                [[profile.default.compilation_restrictions]]
                paths = "src/*.sol"
                version = "=0.8.11"

                [[profile.default.compilation_restrictions]]
                paths = "test/*.sol"
                version = ">=0.8.11"
                "#,
            )?;

            let config = Config::load().expect("should accept explicit version requirements");
            assert_eq!(config.compilation_restrictions.len(), 2);

            Ok(())
        });
    }

    // `compiler` takes `solc` or any value `solc` takes, and round-trips.
    #[test]
    fn parses_compiler_in_compilation_restrictions() {
        figment::Jail::expect_with(|jail| {
            jail.create_file(
                "foundry.toml",
                r#"
                [profile.default]
                compilation_restrictions = [
                    { paths = "src/Old.sol", compiler = "solc", version = "=0.7.6" },
                    { paths = "test/**", compiler = "solar:0.3.0" },
                ]
                "#,
            )?;
            let config = Config::load().unwrap();
            assert!(config.warnings.is_empty(), "{:?}", config.warnings);
            let compilers = config
                .compilation_restrictions
                .iter()
                .map(|restriction| restriction.compiler.clone())
                .collect::<Vec<_>>();
            assert_eq!(
                compilers,
                [Some(SolcReq::Local("solc".into())), Some(SolcReq::Solar(Version::new(0, 3, 0)))]
            );
            let reloaded = Config::from_provider(
                Config::figment().merge(Toml::string(&config.to_string_pretty().unwrap())),
            )
            .unwrap();
            assert_eq!(reloaded.compilation_restrictions, config.compilation_restrictions);

            Ok(())
        });
    }

    #[test]
    fn warns_on_unknown_keys_in_all_config_sections() {
        figment::Jail::expect_with(|jail| {
            jail.create_file(
                "foundry.toml",
                r#"
                [profile.default]
                src = "src"
                unknown_profile_key = "should_warn"

                # Standalone sections with unknown keys
                [fmt]
                line_length = 120
                unknown_fmt_key = "should_warn"

                [lint]
                severity = ["high"]
                unknown_lint_key = "should_warn"

                [doc]
                out = "docs"
                unknown_doc_key = "should_warn"

                [fuzz]
                runs = 256
                unknown_fuzz_key = "should_warn"

                [invariant]
                runs = 256
                unknown_invariant_key = "should_warn"

                [symbolic]
                enabled = true
                depth = 128
                unknown_symbolic_key = "should_warn"

                [mutation]
                unknown_mutation_key = "should_warn"

                [vyper]
                unknown_vyper_key = "should_warn"

                [bind_json]
                out = "bindings.sol"
                unknown_bind_json_key = "should_warn"

                # Nested profile sections with unknown keys
                [profile.default.fmt]
                line_length = 100
                unknown_nested_fmt_key = "should_warn"

                [profile.default.lint]
                severity = ["low"]
                unknown_nested_lint_key = "should_warn"

                [profile.default.doc]
                out = "documentation"
                unknown_nested_doc_key = "should_warn"

                [profile.default.fuzz]
                runs = 512
                unknown_nested_fuzz_key = "should_warn"

                [profile.default.invariant]
                runs = 512
                unknown_nested_invariant_key = "should_warn"

                [profile.default.symbolic]
                max_paths = 512
                unknown_nested_symbolic_key = "should_warn"

                [profile.default.mutation]
                unknown_nested_mutation_key = "should_warn"

                [profile.default.vyper]
                unknown_nested_vyper_key = "should_warn"

                [profile.default.bind_json]
                out = "nested_bindings.sol"
                unknown_nested_bind_json_key = "should_warn"

                # Array sections with unknown keys
                [[profile.default.compilation_restrictions]]
                paths = "src/*.sol"
                unknown_compilation_key = "should_warn"

                [[profile.default.additional_compiler_profiles]]
                name = "via-ir"
                via_ir = true
                unknown_compiler_profile_key = "should_warn"
                "#,
            )?;

            let cfg = Config::load().unwrap();

            // Expected warnings for profile-level unknown key
            assert!(
                cfg.warnings.iter().any(|w| matches!(
                    w,
                    crate::Warning::UnknownKey { key, .. } if key == "unknown_profile_key"
                )),
                "Expected warning for 'unknown_profile_key' in profile, got: {:?}",
                cfg.warnings
            );

            // Expected warnings for standalone sections
            let standalone_expected = [
                ("unknown_fmt_key", "fmt"),
                ("unknown_lint_key", "lint"),
                ("unknown_doc_key", "doc"),
                ("unknown_fuzz_key", "fuzz"),
                ("unknown_invariant_key", "invariant"),
                ("unknown_symbolic_key", "symbolic"),
                ("unknown_mutation_key", "mutation"),
                ("unknown_vyper_key", "vyper"),
                ("unknown_bind_json_key", "bind_json"),
            ];

            for (expected_key, expected_section) in standalone_expected {
                assert!(
                    cfg.warnings.iter().any(|w| matches!(
                        w,
                        crate::Warning::UnknownSectionKey { key, section, .. }
                        if key == expected_key && section == expected_section
                    )),
                    "Expected warning for '{}' in standalone section '{}', got: {:?}",
                    expected_key,
                    expected_section,
                    cfg.warnings
                );
            }

            // Expected warnings for nested profile sections
            let nested_expected = [
                ("unknown_nested_fmt_key", "fmt"),
                ("unknown_nested_lint_key", "lint"),
                ("unknown_nested_doc_key", "doc"),
                ("unknown_nested_fuzz_key", "fuzz"),
                ("unknown_nested_invariant_key", "invariant"),
                ("unknown_nested_symbolic_key", "symbolic"),
                ("unknown_nested_mutation_key", "mutation"),
                ("unknown_nested_vyper_key", "vyper"),
                ("unknown_nested_bind_json_key", "bind_json"),
            ];

            for (expected_key, expected_section) in nested_expected {
                assert!(
                    cfg.warnings.iter().any(|w| matches!(
                        w,
                        crate::Warning::UnknownSectionKey { key, section, .. }
                        if key == expected_key && section == expected_section
                    )),
                    "Expected warning for '{}' in nested section '{}', got: {:?}",
                    expected_key,
                    expected_section,
                    cfg.warnings
                );
            }

            // Expected warnings for array item sections
            let array_expected = [
                ("unknown_compilation_key", "compilation_restrictions"),
                ("unknown_compiler_profile_key", "additional_compiler_profiles"),
            ];

            for (expected_key, expected_section) in array_expected {
                assert!(
                    cfg.warnings.iter().any(|w| matches!(
                        w,
                        crate::Warning::UnknownSectionKey { key, section, .. }
                        if key == expected_key && section == expected_section
                    )),
                    "Expected warning for '{}' in array section '{}', got: {:?}",
                    expected_key,
                    expected_section,
                    cfg.warnings
                );
            }

            // Verify total count of unknown key warnings
            let unknown_key_warnings: Vec<_> = cfg
                .warnings
                .iter()
                .filter(|w| {
                    matches!(w, crate::Warning::UnknownKey { .. })
                        || matches!(w, crate::Warning::UnknownSectionKey { .. })
                })
                .collect();

            // 1 profile key + 9 standalone + 9 nested + 2 array = 21 total
            assert_eq!(
                unknown_key_warnings.len(),
                21,
                "Expected 21 unknown key warnings (1 profile + 9 standalone + 9 nested + 2 array), got {}: {:?}",
                unknown_key_warnings.len(),
                unknown_key_warnings
            );

            Ok(())
        });
    }

    #[test]
    fn warns_on_unknown_keys_in_extended_config() {
        figment::Jail::expect_with(|jail| {
            // Create base config with unknown keys
            jail.create_file(
                "base.toml",
                r#"
                [profile.default]
                optimizer_runs = 800
                unknown_base_profile_key = "should_warn"

                [lint]
                severity = ["high"]
                unknown_base_lint_key = "should_warn"

                [fmt]
                line_length = 100
                unknown_base_fmt_key = "should_warn"
                "#,
            )?;

            // Create local config that extends base with its own unknown keys
            jail.create_file(
                "foundry.toml",
                r#"
                [profile.default]
                extends = "base.toml"
                src = "src"
                unknown_local_profile_key = "should_warn"

                [lint]
                unknown_local_lint_key = "should_warn"

                [fuzz]
                runs = 512
                unknown_local_fuzz_key = "should_warn"

                [[profile.default.compilation_restrictions]]
                paths = "src/*.sol"
                unknown_local_restriction_key = "should_warn"
                "#,
            )?;

            let cfg = Config::load().unwrap();

            // Verify base config values are inherited
            assert_eq!(cfg.optimizer_runs, Some(800));

            // Unknown keys from both base and local configs should be detected.
            // Note: Due to how figment merges configs before validation, the source
            // will show the local config file for all warnings. This is a known
            // limitation - proper source attribution for extended configs would
            // require validating each file before the merge.

            // Verify all expected unknown keys are detected
            let expected_unknown_keys = ["unknown_base_profile_key", "unknown_local_profile_key"];
            for expected_key in expected_unknown_keys {
                assert!(
                    cfg.warnings.iter().any(|w| matches!(
                        w,
                        crate::Warning::UnknownKey { key, .. } if key == expected_key
                    )),
                    "Expected warning for '{}', got: {:?}",
                    expected_key,
                    cfg.warnings
                );
            }

            let expected_section_keys = [
                ("unknown_base_lint_key", "lint"),
                ("unknown_base_fmt_key", "fmt"),
                ("unknown_local_lint_key", "lint"),
                ("unknown_local_fuzz_key", "fuzz"),
                ("unknown_local_restriction_key", "compilation_restrictions"),
            ];
            for (expected_key, expected_section) in expected_section_keys {
                assert!(
                    cfg.warnings.iter().any(|w| matches!(
                        w,
                        crate::Warning::UnknownSectionKey { key, section, .. }
                        if key == expected_key && section == expected_section
                    )),
                    "Expected warning for '{}' in section '{}', got: {:?}",
                    expected_key,
                    expected_section,
                    cfg.warnings
                );
            }

            // Verify total: 2 profile keys + 5 section keys = 7 warnings
            let unknown_warnings: Vec<_> = cfg
                .warnings
                .iter()
                .filter(|w| {
                    matches!(w, crate::Warning::UnknownKey { .. })
                        || matches!(w, crate::Warning::UnknownSectionKey { .. })
                })
                .collect();
            assert_eq!(
                unknown_warnings.len(),
                7,
                "Expected 7 unknown key warnings, got {}: {:?}",
                unknown_warnings.len(),
                unknown_warnings
            );

            Ok(())
        });
    }

    // Test for issue #12844: FOUNDRY_PROFILE=nonexistent should warn and fall back to default.
    #[test]
    fn warns_on_unknown_profile() {
        figment::Jail::expect_with(|jail| {
            jail.create_file(
                "foundry.toml",
                r#"
                [profile.default]
                src = "src"
                "#,
            )?;

            jail.set_env("FOUNDRY_PROFILE", "nonexistent");
            let cfg = Config::load().expect("expected unknown profile to fall back to default");
            assert_eq!(cfg.profile, Config::DEFAULT_PROFILE);
            assert!(
                cfg.warnings.iter().any(|w| matches!(
                    w,
                    crate::Warning::UnknownProfile { profile } if profile == "nonexistent"
                )),
                "Expected UnknownProfile warning, got: {:?}",
                cfg.warnings
            );

            Ok(())
        });
    }

    // Test for issue #13316: vyper config keys should not trigger unknown key warnings
    #[test]
    fn no_false_warnings_for_vyper_config_keys() {
        figment::Jail::expect_with(|jail| {
            jail.create_file(
                "foundry.toml",
                r#"
                [profile.default]
                src = "src"

                [vyper]
                optimize = "O1"
                path = "/usr/bin/vyper"
                experimental_codegen = true
                venom_experimental = false
                debug = true
                enable_decimals = true

                [vyper.venom]
                disable_cse = true
                inline_threshold = 15
                "#,
            )?;

            let cfg = Config::load().unwrap();
            // None of the valid vyper keys should trigger warnings
            let vyper_warnings: Vec<_> = cfg
                .warnings
                .iter()
                .filter(|w| {
                    matches!(
                        w,
                        crate::Warning::UnknownSectionKey { section, .. } if section == "vyper"
                    )
                })
                .collect();

            assert!(
                vyper_warnings.is_empty(),
                "Valid vyper keys should not trigger warnings, got: {vyper_warnings:?}"
            );

            Ok(())
        });
    }

    // Test for issue #13316: vyper config in profile should not trigger false warnings
    #[test]
    fn no_false_warnings_for_nested_vyper_config_keys() {
        figment::Jail::expect_with(|jail| {
            jail.create_file(
                "foundry.toml",
                r#"
                [profile.default]
                src = "src"

                [profile.default.vyper]
                opt_level = "s"
                path = "/opt/vyper/bin/vyper"
                experimental_codegen = false
                debug = true
                enable_decimals = true
                venom = { disable_sccp = true, disable_mem2var = false }
                "#,
            )?;

            let cfg = Config::load().unwrap();
            // None of the valid vyper keys should trigger warnings
            let vyper_warnings: Vec<_> = cfg
                .warnings
                .iter()
                .filter(|w| {
                    matches!(
                        w,
                        crate::Warning::UnknownSectionKey { section, .. } if section == "vyper"
                    )
                })
                .collect();

            assert!(
                vyper_warnings.is_empty(),
                "Valid nested vyper keys should not trigger warnings, got: {vyper_warnings:?}"
            );

            Ok(())
        });
    }

    // Test for issue #13316: inline vyper config format should not trigger false warnings
    // This matches the exact format used in https://github.com/pcaversaccio/snekmate
    #[test]
    fn no_false_warnings_for_inline_vyper_config() {
        figment::Jail::expect_with(|jail| {
            jail.create_file(
                "foundry.toml",
                r#"
                [profile.default]
                src = "src"
                vyper = { optimize = "gas", debug = true }

                [profile.default-venom]
                vyper = { opt_level = "O2", experimental_codegen = true, venom = { disable_cse = true } }

                [profile.ci-venom]
                vyper = { venom_experimental = true, enable_decimals = true }
                "#,
            )?;

            let cfg = Config::load().unwrap();
            let vyper_warnings: Vec<_> = cfg
                .warnings
                .iter()
                .filter(|w| {
                    matches!(
                        w,
                        crate::Warning::UnknownSectionKey { section, .. } if section == "vyper"
                    )
                })
                .collect();

            assert!(
                vyper_warnings.is_empty(),
                "Valid inline vyper config should not trigger warnings, got: {vyper_warnings:?}"
            );

            Ok(())
        });
    }

    // Test for issue #13316: unknown vyper keys should still warn
    #[test]
    fn warns_on_unknown_vyper_keys() {
        figment::Jail::expect_with(|jail| {
            jail.create_file(
                "foundry.toml",
                r#"
                [profile.default]
                src = "src"

                [vyper]
                optimize = "gas"
                unknown_vyper_option = true
                "#,
            )?;

            let cfg = Config::load().unwrap();
            assert!(
                cfg.warnings.iter().any(|w| matches!(
                    w,
                    crate::Warning::UnknownSectionKey { key, section, .. }
                    if key == "unknown_vyper_option" && section == "vyper"
                )),
                "Unknown vyper key should trigger warning, got: {:?}",
                cfg.warnings
            );

            Ok(())
        });
    }

    #[test]
    fn warns_on_unknown_soldeer_keys() {
        figment::Jail::expect_with(|jail| {
            jail.create_file(
                "foundry.toml",
                r#"
                [profile.default]
                src = "src"

                [soldeer]
                remappings_generate = true
                remappings_regenerate = false
                remappings_version = true
                remappings_prefix = "@"
                remappings_location = "config"
                recursive_deps = true
                remapings_version = false
                "#,
            )?;

            let cfg = Config::load().unwrap();
            let soldeer_warnings = cfg
                .warnings
                .iter()
                .filter_map(|w| match w {
                    crate::Warning::UnknownSectionKey { key, section, .. }
                        if section == "soldeer" =>
                    {
                        Some(key.as_str())
                    }
                    _ => None,
                })
                .collect::<Vec<_>>();
            assert_eq!(soldeer_warnings, ["remapings_version"], "got: {:?}", cfg.warnings);

            Ok(())
        });
    }

    // Test for issue #12844: known profile should work
    #[test]
    fn succeeds_on_known_profile() {
        figment::Jail::expect_with(|jail| {
            jail.create_file(
                "foundry.toml",
                r#"
                [profile.default]
                src = "src"

                [profile.ci]
                src = "src"
                fuzz = { runs = 10000 }
                "#,
            )?;

            jail.set_env("FOUNDRY_PROFILE", "ci");
            let config = Config::load().expect("known profile should work");
            assert_eq!(config.profile.as_str(), "ci");
            assert_eq!(config.fuzz.runs, 10000);

            Ok(())
        });
    }

    // Test for issue #12963: nested lib configs should fallback to default profile
    // when they don't define the requested profile
    #[test]
    fn nested_lib_config_falls_back_to_default_profile() {
        figment::Jail::expect_with(|jail| {
            // Create a lib directory with only default profile
            let lib_path = jail.directory().join("lib/mylib");
            std::fs::create_dir_all(&lib_path).unwrap();
            jail.create_file(
                "lib/mylib/foundry.toml",
                r#"
                [profile.default]
                src = "contracts"
                "#,
            )?;

            // Set a profile that doesn't exist in the lib
            jail.set_env("FOUNDRY_PROFILE", "ci");

            // load_dependency_with_root should succeed and fall back to default
            let config = Config::load_dependency_with_root(&lib_path)
                .expect("lib config should load with fallback");
            assert_eq!(config.profile, Config::DEFAULT_PROFILE);
            assert_eq!(config.src.as_os_str(), "contracts");

            Ok(())
        });
    }

    // Test for issue #12963: nested lib configs should use requested profile if it exists
    #[test]
    fn nested_lib_config_uses_profile_if_exists() {
        figment::Jail::expect_with(|jail| {
            // Create a lib directory with both default and ci profiles
            let lib_path = jail.directory().join("lib/mylib");
            std::fs::create_dir_all(&lib_path).unwrap();
            jail.create_file(
                "lib/mylib/foundry.toml",
                r#"
                [profile.default]
                src = "contracts"

                [profile.ci]
                src = "contracts"
                fuzz = { runs = 5000 }
                "#,
            )?;

            // Set a profile that exists in the lib
            jail.set_env("FOUNDRY_PROFILE", "ci");

            // load_dependency_with_root should use the ci profile
            let config = Config::load_dependency_with_root(&lib_path)
                .expect("lib config should load with profile");
            assert_eq!(config.profile.as_str(), "ci");
            assert_eq!(config.fuzz.runs, 5000);

            Ok(())
        });
    }

    // Test for issue #13170: profile names with hyphens should work correctly
    #[test]
    fn succeeds_on_hyphenated_profile_name() {
        figment::Jail::expect_with(|jail| {
            jail.create_file(
                "foundry.toml",
                r#"
                [profile.default]
                src = "src"

                [profile.ci-venom]
                src = "src"
                fuzz = { runs = 7500 }

                [profile.default-venom]
                src = "src"
                fuzz = { runs = 8000 }
                "#,
            )?;

            // Test ci-venom profile
            jail.set_env("FOUNDRY_PROFILE", "ci-venom");
            let config = Config::load().expect("hyphenated profile should work");
            assert_eq!(config.profile.as_str(), "ci-venom");
            assert_eq!(config.fuzz.runs, 7500);

            // Test default-venom profile
            jail.set_env("FOUNDRY_PROFILE", "default-venom");
            let config = Config::load().expect("hyphenated profile should work");
            assert_eq!(config.profile.as_str(), "default-venom");
            assert_eq!(config.fuzz.runs, 8000);

            // Verify the profiles list contains hyphenated names
            assert!(
                config.profiles.iter().any(|p| p.as_str() == "ci-venom"),
                "profiles should contain 'ci-venom', got: {:?}",
                config.profiles
            );
            assert!(
                config.profiles.iter().any(|p| p.as_str() == "default-venom"),
                "profiles should contain 'default-venom', got: {:?}",
                config.profiles
            );

            Ok(())
        });
    }

    #[test]
    fn standalone_section_name_can_be_used_as_profile_name() {
        figment::Jail::expect_with(|jail| {
            jail.create_file(
                "foundry.toml",
                r#"
                [profile.symbolic]
                eth-rpc-url = "https://example.com/"
                "#,
            )?;
            jail.set_env("FOUNDRY_PROFILE", "symbolic");

            let config = Config::load().unwrap();
            assert_eq!(config.profile.as_str(), "symbolic");
            assert_eq!(config.eth_rpc_url.as_deref(), Some("https://example.com/"));

            Ok(())
        });
    }

    // Test for issue #13170: hyphenated profile with nested config keys
    #[test]
    fn hyphenated_profile_with_nested_sections() {
        figment::Jail::expect_with(|jail| {
            jail.create_file(
                "foundry.toml",
                r#"
                [profile.default]
                src = "src"

                [profile.ci-venom]
                src = "src"
                optimizer_runs = 500

                [profile.ci-venom.fuzz]
                runs = 10000
                max_test_rejects = 350000

                [profile.ci-venom.invariant]
                runs = 375
                depth = 500
                "#,
            )?;

            jail.set_env("FOUNDRY_PROFILE", "ci-venom");
            let config =
                Config::load().expect("hyphenated profile with nested sections should work");
            assert_eq!(config.profile.as_str(), "ci-venom");
            assert_eq!(config.optimizer_runs, Some(500));
            assert_eq!(config.fuzz.runs, 10000);
            assert_eq!(config.fuzz.max_test_rejects, 350000);
            assert_eq!(config.invariant.runs, 375);
            assert_eq!(config.invariant.depth, 500);

            Ok(())
        });
    }

    #[test]
    fn coverage_section_in_profile() {
        figment::Jail::expect_with(|jail| {
            jail.create_file(
                "foundry.toml",
                r#"
                [profile.default.coverage]
                report = ["summary", "lcov"]
                lcov_version = "2.2.0"
                ir_minimum = true
                keep_optimizer = true
                report_file = "out/lcov.info"
                include_libs = true
                exclude_tests = true
                skip_files = ["test/**", "src/mocks/**"]
                "#,
            )?;
            let config = Config::load_with_root(jail.directory()).unwrap();
            assert_eq!(
                config.coverage.report,
                vec![CoverageReportKind::Summary, CoverageReportKind::Lcov]
            );
            assert_eq!(config.coverage.lcov_version, semver::Version::new(2, 2, 0));
            assert!(config.coverage.ir_minimum);
            assert!(config.coverage.keep_optimizer);
            assert_eq!(
                config.coverage.report_file.as_deref(),
                Some(std::path::Path::new("out/lcov.info"))
            );
            assert!(config.coverage.include_libs);
            assert!(config.coverage.exclude_tests);
            assert_eq!(
                config.coverage.skip_files,
                vec!["test/**".to_string(), "src/mocks/**".to_string()]
            );
            Ok(())
        });
    }

    #[test]
    fn coverage_standalone_section_falls_back_to_default_profile() {
        figment::Jail::expect_with(|jail| {
            // Standalone `[coverage]` should populate the active profile,
            // matching how `[fuzz]` / `[invariant]` work.
            jail.create_file(
                "foundry.toml",
                r#"
                [coverage]
                skip_files = ["script/**"]
                exclude_tests = true
                "#,
            )?;
            let config = Config::load_with_root(jail.directory()).unwrap();
            assert_eq!(config.coverage.skip_files, vec!["script/**".to_string()]);
            assert!(config.coverage.exclude_tests);
            // Untouched fields keep their defaults.
            assert_eq!(config.coverage.report, vec![CoverageReportKind::Summary]);
            assert_eq!(config.coverage.lcov_version, semver::Version::new(1, 0, 0));
            Ok(())
        });
    }

    #[test]
    fn coverage_per_profile_overrides_default() {
        figment::Jail::expect_with(|jail| {
            jail.create_file(
                "foundry.toml",
                r#"
                [profile.default.coverage]
                skip_files = ["script/**"]

                [profile.ci.coverage]
                skip_files = ["test/**", "lib/**"]
                exclude_tests = true
                "#,
            )?;

            // Default profile sees the default-profile coverage block.
            let config = Config::load_with_root(jail.directory()).unwrap();
            assert_eq!(config.coverage.skip_files, vec!["script/**".to_string()]);
            assert!(!config.coverage.exclude_tests);

            // CI profile sees its own override.
            jail.set_env("FOUNDRY_PROFILE", "ci");
            let config = Config::load_with_root(jail.directory()).unwrap();
            assert_eq!(
                config.coverage.skip_files,
                vec!["test/**".to_string(), "lib/**".to_string()]
            );
            assert!(config.coverage.exclude_tests);
            Ok(())
        });
    }

    #[test]
    fn coverage_cache_protects_project_paths() {
        let directory = tempdir().unwrap();
        let root = directory.path().join("coverage");
        fs::create_dir(&root).unwrap();
        let mut config = Config::with_root(&root);
        config.cache_path = "..".into();
        assert!(config.coverage_cache_path().is_none());
        config.cache_path = "src".into();
        assert!(config.coverage_cache_path().is_none());
        config.cache_path = "cache".into();
        let cache = config.coverage_cache_path().unwrap();
        fs::create_dir_all(&cache).unwrap();
        fs::write(cache.join("user-data"), "preserve").unwrap();
        assert!(config.coverage_cache_path().is_none());
        fs::write(cache.join(Config::COVERAGE_CACHE_MARKER), "").unwrap();
        assert_eq!(config.coverage_cache_path(), Some(cache));
    }

    #[cfg(windows)]
    #[test]
    fn coverage_cache_uses_compiler_paths() {
        let directory = tempdir().unwrap();
        let mut config = Config::with_root(directory.path());
        config.cache_path = "custom-cache".into();
        config.out = "custom-out".into();
        let cache = config.coverage_cache_path().unwrap();
        fs::create_dir_all(&cache).unwrap();
        assert_eq!(cache.as_os_str(), canonicalize(&cache).unwrap().as_os_str());
        fs::write(cache.join(Config::COVERAGE_CACHE_MARKER), "").unwrap();
        assert_eq!(config.coverage_cache_path(), Some(cache));
    }

    #[cfg(unix)]
    #[test]
    fn coverage_cache_rejects_symlink_overlap() {
        let directory = tempdir().unwrap();
        let root = directory.path();
        fs::create_dir(root.join("src")).unwrap();
        std::os::unix::fs::symlink(root.join("src"), root.join("cache")).unwrap();
        let config = Config::with_root(root);
        assert!(config.coverage_cache_path().is_none());
    }

    #[test]
    fn toml_root_does_not_override_project_root() {
        figment::Jail::expect_with(|jail| {
            jail.create_file(
                "foundry.toml",
                r#"
                [profile.default]
                root = "/elsewhere"

                [profile.ci]
                root = "/elsewhere-ci"

                [profile.fmt]

                [profile.root]

                [fmt]
                root = "/elsewhere-fmt"

                [rpc_endpoints]
                root = "https://example.com"
                "#,
            )?;
            let expected = Config::with_root(jail.directory()).root;

            let config = Config::load_with_root(jail.directory()).unwrap();
            assert_eq!(config.root, expected);
            assert!(
                config
                    .warnings
                    .iter()
                    .any(|w| matches!(w, crate::Warning::UnknownKey { key, .. } if key == "root"))
            );
            assert!(config.rpc_endpoints.contains_key("root"));
            assert!(config.profiles.contains(&Profile::new("root")));

            for profile in ["ci", "fmt"] {
                jail.set_env("FOUNDRY_PROFILE", profile);
                let config = Config::load_with_root(jail.directory()).unwrap();
                assert_eq!(config.root, expected);
            }
            Ok(())
        });
    }

    #[test]
    fn supplied_compiler_project_preserves_artifacts_and_compilation_settings() {
        let directory = tempdir().unwrap();
        let mut config = Config::with_root(directory.path()).sanitized();
        config.solc = Some(SolcReq::Local(config.root.join("missing-solc")));
        config.force = true;
        config
            .additional_compiler_profiles
            .push(toml::from_str("name = 'via-ir'\nvia_ir = true").unwrap());
        config
            .compilation_restrictions
            .push(toml::from_str("paths = 'src/**'\nversion = '=0.8.21'\nvia_ir = true").unwrap());
        fs::create_dir_all(&config.src).unwrap();
        fs::write(config.src.join("Foo.sol"), "pragma solidity ^0.8.0; contract Foo {}").unwrap();
        fs::create_dir_all(&config.out).unwrap();
        fs::create_dir_all(&config.cache_path).unwrap();
        let artifact = config.out.join("Foo.json");
        let cache = config.cache_path.join(SOLIDITY_FILES_CACHE_FILENAME);
        fs::write(&artifact, "existing artifact").unwrap();
        fs::write(&cache, "existing cache").unwrap();

        let compiler = MultiCompiler::new(None, None).unwrap();
        let project = config.create_project_with_compiler(|| Ok(compiler), true, true).unwrap();

        assert!(project.compiler.solc.is_none());
        assert!(project.compiler.vyper.is_none());
        assert!(project.cached);
        assert!(project.no_artifacts);
        assert_eq!(project.paths.artifacts, config.out);
        assert_eq!(project.settings.solc.via_ir, Some(false));
        assert_eq!(project.additional_settings["via-ir"].solc.via_ir, Some(true));
        let restriction = &project.restrictions[&config.src.join("Foo.sol")];
        assert_eq!(restriction.version, Some("=0.8.21".parse().unwrap()));
        assert_eq!(restriction.restrictions.solc.via_ir, Some(true));
        assert_eq!(fs::read_to_string(artifact).unwrap(), "existing artifact");
        assert_eq!(fs::read_to_string(cache).unwrap(), "existing cache");
    }

    #[test]
    fn restricted_inline_config_only_lowers_limits() {
        let base = Config::default();
        let change = |edit: fn(&mut Config)| {
            let mut inline = base.clone();
            edit(&mut inline);
            base.restricted_inline_change(&inline)
        };
        assert_eq!(change(|c| c.fuzz.max_test_rejects = 1), None);
        // Zero takes no limit on rejects.
        assert_eq!(
            change(|c| c.fuzz.max_test_rejects = 0),
            Some("raise `fuzz.max_test_rejects`".into())
        );
        assert_eq!(change(|c| c.fuzz.dictionary.dictionary_weight = 0), None);
        assert_eq!(change(|c| c.fuzz.dictionary.max_fuzz_dictionary_values = 1), None);
        assert_eq!(
            change(|c| c.fuzz.dictionary.max_fuzz_dictionary_values = usize::MAX),
            Some("raise `fuzz.dictionary`".into())
        );
        assert_eq!(
            change(|c| c.invariant.dictionary.max_fuzz_dictionary_literals = usize::MAX),
            Some("raise `invariant.dictionary`".into())
        );
        assert_eq!(
            change(|c| c.fuzz.fail_on_revert = !c.fuzz.fail_on_revert),
            Some("change `fuzz.fail_on_revert`".into())
        );
        assert_eq!(
            change(|c| c.invariant.fail_on_revert = !c.invariant.fail_on_revert),
            Some("change `invariant.fail_on_revert`".into())
        );
    }

    #[test]
    fn linked_library_policy_settings() {
        figment::Jail::expect_with(|jail| {
            jail.create_file(
                "foundry.toml",
                r#"
                [profile.default]
                libraries = ["src/Lib.sol:Lib:0x0000000000000000000000000000000000000001"]
                [profile.ci]
                allow_linked_libraries = false
            "#,
            )?;
            let config = Config::load_with_root(jail.directory()).unwrap();
            assert!(config.allow_linked_libraries);
            assert!(!config.solc_settings().unwrap().settings.libraries.libs.is_empty());

            jail.set_env("FOUNDRY_PROFILE", "ci");
            let config = Config::load_with_root(jail.directory()).unwrap();
            assert!(!config.allow_linked_libraries);
            assert!(config.dynamic_test_linking);
            assert!(!config.libraries_with_remappings().unwrap().libs.is_empty());
            assert!(config.solc_settings().unwrap().settings.libraries.libs.is_empty());
            let roundtrip = Config::from_provider(&config).unwrap();
            assert!(!roundtrip.allow_linked_libraries);

            jail.set_env("FOUNDRY_ALLOW_LINKED_LIBRARIES", "true");
            let config = Config::load_with_root(jail.directory()).unwrap();
            assert!(config.allow_linked_libraries);
            assert!(!config.solc_settings().unwrap().settings.libraries.libs.is_empty());
            Ok(())
        });
    }

    #[test]
    fn project_root_error_fails_extraction_after_merges() {
        let figment = Figment::from(ProjectRootErrorProvider(io::Error::from(
            io::ErrorKind::PermissionDenied,
        )))
        .merge(("eth_rpc_url", "http://localhost:8545"));
        let err = Config::from_provider(figment).unwrap_err();
        assert_eq!(
            err.to_string(),
            "failed to extract foundry config:\nfoundry config error: could not determine project root: permission denied\n"
        );
    }

    // Empty `FOUNDRY_*` values must not override `foundry.toml` (issue #18153).
    #[test]
    fn empty_foundry_env_does_not_override_toml() {
        figment::Jail::expect_with(|jail| {
            jail.create_file(
                "foundry.toml",
                r#"
                [profile.default]
                optimizer = true
                optimizer_runs = 999
                evm_version = "cancun"
                src = "contracts"
                "#,
            )?;

            // A set-but-empty numeric var used to fall back to the 200 default.
            jail.set_env("FOUNDRY_OPTIMIZER_RUNS", "");
            let config = Config::load().unwrap();
            assert_eq!(config.optimizer, Some(true));
            assert_eq!(config.optimizer_runs, Some(999));

            // A set-but-empty string var used to extract as a unit and fail the load.
            jail.set_env("FOUNDRY_EVM_VERSION", "");
            jail.set_env("FOUNDRY_SRC", "");
            let config = Config::load().unwrap();
            assert_eq!(config.optimizer_runs, Some(999));
            assert_eq!(config.evm_version, EvmVersion::Cancun);
            assert_eq!(config.src, PathBuf::from("contracts"));

            Ok(())
        });
    }

    // Empty `FOUNDRY_SOLC_VERSION` is read directly and must not replace toml `solc`.
    #[test]
    fn empty_foundry_solc_version_keeps_toml_solc() {
        figment::Jail::expect_with(|jail| {
            jail.create_file(
                "foundry.toml",
                r#"
                [profile.default]
                solc = "0.8.20"
                "#,
            )?;

            jail.set_env("FOUNDRY_SOLC_VERSION", "");
            let config = Config::load().unwrap();
            assert_eq!(config.solc, Some(SolcReq::Version(Version::new(0, 8, 20))));

            Ok(())
        });
    }

    // Empty `DAPP_SOLC_VERSION` is read directly and must not replace toml `solc`.
    #[test]
    fn empty_dapp_solc_version_keeps_toml_solc() {
        figment::Jail::expect_with(|jail| {
            jail.create_file(
                "foundry.toml",
                r#"
                [profile.default]
                solc = "0.8.20"
                "#,
            )?;

            jail.set_env("DAPP_SOLC_VERSION", "");
            let config = Config::load().unwrap();
            assert_eq!(config.solc, Some(SolcReq::Version(Version::new(0, 8, 20))));

            Ok(())
        });
    }

    // Empty values parsed from direct `DAPP_*` reads must not fail the load or override toml.
    #[test]
    fn empty_dapp_parsed_env_does_not_fail_load() {
        figment::Jail::expect_with(|jail| {
            jail.create_file(
                "foundry.toml",
                r#"
                [profile.default]
                optimizer = true
                optimizer_runs = 999
                block_number = 1
                block_timestamp = 2
                fork_block_number = 100
                sender = "0x0000000000000000000000000000000000000001"
                libraries = ["src/Lib.sol:Lib:0x0000000000000000000000000000000000000002"]

                [fuzz]
                runs = 64

                [invariant]
                depth = 15
                "#,
            )?;

            let sender = address!("0x0000000000000000000000000000000000000001");
            let libraries =
                vec!["src/Lib.sol:Lib:0x0000000000000000000000000000000000000002".to_string()];

            let baseline = Config::load().unwrap();
            assert_eq!(baseline.optimizer, Some(true));
            assert_eq!(baseline.optimizer_runs, Some(999));
            assert_eq!(baseline.block_number, U256::from(1));
            assert_eq!(baseline.block_timestamp, U256::from(2));
            assert_eq!(baseline.fork_block_number, Some(100));
            assert_eq!(baseline.sender, sender);
            assert_eq!(baseline.fuzz.runs, 64);
            assert_eq!(baseline.invariant.depth, 15);
            assert_eq!(baseline.libraries, libraries);

            // Report every empty var in one run so a parse failure does not hide the rest.
            let mut failures = Vec::new();
            for env in [
                "DAPP_BUILD_OPTIMIZE_RUNS",
                "DAPP_BUILD_OPTIMIZE",
                "DAPP_TEST_NUMBER",
                "DAPP_TEST_ADDRESS",
                "DAPP_FORK_BLOCK",
                "DAPP_TEST_TIMESTAMP",
                "DAPP_TEST_FUZZ_RUNS",
                "DAPP_TEST_DEPTH",
            ] {
                jail.clear_env();
                jail.set_env(env, "");
                match Config::load() {
                    Err(err) => failures.push(format!("{env}: {err}")),
                    Ok(config) => {
                        let mut mismatched = Vec::new();
                        if config.optimizer != Some(true) {
                            mismatched.push(format!("optimizer={:?}", config.optimizer));
                        }
                        if config.optimizer_runs != Some(999) {
                            mismatched.push(format!("optimizer_runs={:?}", config.optimizer_runs));
                        }
                        if config.block_number != U256::from(1) {
                            mismatched.push(format!("block_number={}", config.block_number));
                        }
                        if config.block_timestamp != U256::from(2) {
                            mismatched.push(format!("block_timestamp={}", config.block_timestamp));
                        }
                        if config.fork_block_number != Some(100) {
                            mismatched
                                .push(format!("fork_block_number={:?}", config.fork_block_number));
                        }
                        if config.sender != sender {
                            mismatched.push(format!("sender={:?}", config.sender));
                        }
                        if config.fuzz.runs != 64 {
                            mismatched.push(format!("fuzz.runs={}", config.fuzz.runs));
                        }
                        if config.invariant.depth != 15 {
                            mismatched.push(format!("invariant.depth={}", config.invariant.depth));
                        }
                        if config.libraries != libraries {
                            mismatched.push(format!("libraries={:?}", config.libraries));
                        }
                        if !mismatched.is_empty() {
                            failures.push(format!("{env}: {}", mismatched.join(", ")));
                        }
                    }
                }
            }
            assert!(failures.is_empty(), "empty env overrode config:\n{}", failures.join("\n"));

            Ok(())
        });
    }

    #[test]
    fn rpc_storage_caching_path_is_resolved_against_root() {
        figment::Jail::expect_with(|jail| {
            jail.create_file(
                "foundry.toml",
                r#"
                [profile.default]
                rpc_storage_caching = { chains = "all", endpoints = "all", path = "cache/rpc" }
            "#,
            )?;
            let loaded = Config::load().unwrap().sanitized();

            let dir = foundry_compilers::utils::canonicalize(jail.directory())
                .expect("Could not canonicalize jail path");
            assert_eq!(loaded.rpc_storage_caching.path, Some(dir.join("cache/rpc")));
            assert_eq!(loaded.warnings, vec![]);

            Ok(())
        });
    }
}
