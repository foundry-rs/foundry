//! Contains various tests for checking forge commands related to config values

use alloy_primitives::{Address, B256, U256, address};
use foundry_cli::utils as forge_utils;
use foundry_compilers::{
    artifacts::{
        BytecodeHash, ConfigurableContractArtifact, OptimizerDetails, RevertStrings, YulDetails,
    },
    solc::Solc,
};
use foundry_config::{
    CompilationRestrictions, Config, Eip1559FeeEstimatePreset, FsPermissions, FuzzConfig,
    FuzzCorpusConfig, InvariantConfig, SettingsOverrides, SolcReq, SymbolicConfig,
    SymbolicExplorationOrder, SymbolicStorageLayout, TracingConfig,
    cache::{CachedChains, CachedEndpoints, StorageCachingConfig},
    filter::GlobMatcher,
    fs_permissions::{FsAccessPermission, PathPermission},
};
use foundry_evm::opts::EvmOpts;
use foundry_test_utils::{
    foundry_compilers::artifacts::{EvmVersion, remappings::Remapping},
    util::{OTHER_SOLC_VERSION, OutputExt, SOLC_VERSION, TestCommand, pretty_err},
};
use path_slash::PathBufExt;
use semver::VersionReq;
use serde_json::{Value, json};
use similar_asserts::assert_eq;
use std::{
    fs,
    path::{Path, PathBuf},
    str::FromStr,
    thread,
};

#[cfg(unix)]
use std::os::unix::fs::{PermissionsExt, symlink};

const DEFAULT_CONFIG: &str = r#"[profile.default]
src = "src"
test = "test"
script = "script"
out = "out"
libs = ["lib"]
remappings = ["forge-std/=lib/forge-std/src/"]
auto_detect_remappings = true
libraries = []
cache = true
cache_path = "cache"
dynamic_test_linking = true
allow_linked_libraries = true
snapshots = "snapshots"
gas_snapshot_check = false
gas_snapshot_emit = true
broadcast = "broadcast"
allow_paths = []
include_paths = []
skip = []
force = false
evm_version = "osaka"
gas_reports = ["*"]
gas_reports_ignore = []
gas_reports_include_tests = false
auto_detect_solc = true
offline = false
optimizer = false
optimizer_runs = 200
verbosity = 0
eth_rpc_accept_invalid_certs = false
eth_rpc_no_proxy = false
eth_rpc_curl = false
ignored_error_codes = [
    "license",
    "code-size",
    "init-code-size",
    "transient-storage",
    "transfer-deprecated",
    "natspec-memory-safe-assembly-deprecated",
    "code-size-amsterdam",
    "init-code-size-amsterdam",
]
ignored_error_codes_from = []
ignored_warnings_from = []
deny = "never"
test_failures_file = "cache/test-failures"
mutation_dir = "cache/mutation"
show_progress = false
ffi = false
live_logs = false
allow_internal_expect_revert = false
always_use_create_2_factory = false
eip1559_fee_estimate = "market"
prompt_timeout = 120
sender = "0x1804c8ab1f12e6bbf3894d4083f33e07309d1f38"
tx_origin = "0x1804c8ab1f12e6bbf3894d4083f33e07309d1f38"
initial_balance = "0xffffffffffffffffffffffff"
block_number = 1
fork_state_by_number = false
gas_limit = 1073741824
block_base_fee_per_gas = 0
block_coinbase = "0x0000000000000000000000000000000000000000"
block_timestamp = 1
block_difficulty = 0
block_prevrandao = "0x0000000000000000000000000000000000000000000000000000000000000000"
memory_limit = 134217728
extra_output = []
extra_output_files = []
names = false
sizes = false
via_ir = false
via_ssa_cfg = false
experimental = false
ast = false
no_storage_caching = false
no_fork_bal = false
fork_prefetch = false
no_rpc_rate_limit = false
use_literal_content = false
bytecode_hash = "ipfs"
cbor_metadata = true
sparse_mode = false
build_info = false
isolate = true
disable_block_gas_limit = false
enable_tx_gas_limit = false
unchecked_cheatcode_artifacts = false
decode_external_storage = false
create2_library_salt = "0x0000000000000000000000000000000000000000000000000000000000000000"
create2_deployer = "0x4e59b44847b379578588920ca78fbf26c0b4956c"
assertions_revert = true
legacy_assertions = false
celo = false
bypass_prevrandao = false
transaction_timeout = 120
additional_compiler_profiles = []
compilation_restrictions = []
script_execution_protection = true

[profile.default.rpc_storage_caching]
chains = "all"
endpoints = "all"

[[profile.default.fs_permissions]]
access = "read"
path = "out"

[fmt]
line_length = 120
tab_width = 4
style = "space"
bracket_spacing = false
int_types = "long"
multiline_func_header = "attributes_first"
quote_style = "double"
number_underscore = "preserve"
hex_underscore = "remove"
single_line_statement_blocks = "preserve"
override_spacing = false
wrap_comments = false
docs_style = "preserve"
ignore = []
contract_new_lines = false
sort_imports = false
namespace_import_style = "prefer_plain"
pow_no_space = false
prefer_compact = "all"
single_line_imports = false

[lint]
severity = [
    "high",
    "medium",
    "low",
]
exclude_lints = []
ignore = []
lint_on_build = true

[lint.lint_specific]
mixed_case_exceptions = [
    "ERC",
    "URI",
    "ID",
    "URL",
    "API",
    "JSON",
    "XML",
    "HTML",
    "HTTP",
    "HTTPS",
]
multi_contract_file_exceptions = []

[doc]
out = "docs"
title = ""
book = "book.toml"
homepage = "README.md"
ignore = []

[fuzz]
runs = 256
fail_on_revert = true
max_test_rejects = 65536
dictionary_weight = 40
include_storage = true
include_push_bytes = true
include_view_values = false
max_fuzz_dictionary_addresses = 15728640
max_fuzz_dictionary_values = 9830400
max_fuzz_dictionary_literals = 6553600
gas_report_samples = 256
frontier_limit = 256
corpus_gzip = true
corpus_min_mutations = 5
corpus_min_size = 0
show_edge_coverage = false
evm_edge_coverage_collision_free = true
evm_edge_coverage_include_call_depth = false
sancov_edges = false
sancov_trace_cmp = false
instrumented_edges = false
corpus_random_sequence_weight = 10
payable_value_weight = 0
mutation_weight_splice = 1
mutation_weight_repeat = 1
mutation_weight_interleave = 1
mutation_weight_prefix = 1
mutation_weight_suffix = 1
mutation_weight_abi = 1
mutation_weight_cmp = 1
failure_persist_dir = "cache/fuzz"
show_logs = false

[invariant]
runs = 256
depth = 500
min_depth = 1
depth_mode = "fixed"
workers = "auto"
fail_on_revert = false
call_override = false
dictionary_weight = 80
include_storage = true
include_push_bytes = true
include_view_values = false
max_fuzz_dictionary_addresses = 15728640
max_fuzz_dictionary_values = 9830400
max_fuzz_dictionary_literals = 6553600
shrink_run_limit = 5000
max_assume_rejects = 65536
gas_report_samples = 256
frontier_limit = 256
corpus_gzip = true
corpus_min_mutations = 5
corpus_min_size = 0
show_edge_coverage = false
evm_edge_coverage_collision_free = true
evm_edge_coverage_include_call_depth = false
sancov_edges = false
sancov_trace_cmp = false
instrumented_edges = false
corpus_random_sequence_weight = 10
payable_value_weight = 15
mutation_weight_splice = 1
mutation_weight_repeat = 1
mutation_weight_interleave = 1
mutation_weight_prefix = 1
mutation_weight_suffix = 1
mutation_weight_abi = 1
mutation_weight_cmp = 1
failure_persist_dir = "cache/invariant"
show_metrics = true
show_solidity = false
check_interval = 1

[symbolic]
enabled = false
seed_corpus = false
use_fuzz_corpus = false
corpus_seed_limit = 32
use_fuzz_frontiers = false
check_invariant_frontiers = false
live = false
frontier_limit = 256
solver = "z3"
timeout = 30
max_depth = 10000
max_paths = 1024
invariant_depth = 10
exploration_order = "bfs"
max_solver_queries = 10000
default_dynamic_length = 2
max_dynamic_length = 256
array_lengths = []
max_calldata_bytes = 4096
symbolic_call_targets = false
dump_smt = false
storage_layout = "solidity"

[coverage]
report = ["summary"]
lcov_version = "1.0.0"
ir_minimum = false
keep_optimizer = false
include_libs = false
exclude_tests = false
skip_files = []

[mutation]
include_operators = []
exclude_operators = []

[tracing]
verbosity = 0
disable_labels = false
compact_labels = false
decode_internal = false
external_identification_timeout = 5

[vyper]

[bind_json]
out = "utils/JsonBindings.sol"
include = []
exclude = []

"#;

// tests all config values that are in use
#[forgetest]
fn can_extract_config_values(prj: _, cmd: _) {
    // explicitly set all values
    let input = Config {
        profile: Config::DEFAULT_PROFILE,
        // `profiles` is not serialized.
        profiles: vec![],
        root: ".".into(),
        extends: None,
        src: "test-src".into(),
        test: "test-test".into(),
        script: "test-script".into(),
        out: "out-test".into(),
        libs: vec!["lib-test".into()],
        cache: true,
        dynamic_test_linking: true,
        allow_linked_libraries: true,
        cache_path: "test-cache".into(),
        snapshots: "snapshots".into(),
        gas_snapshot_check: false,
        gas_snapshot_emit: true,
        broadcast: "broadcast".into(),
        force: true,
        evm_version: EvmVersion::Byzantium,
        hardfork: None,
        gas_reports: vec!["Contract".to_string()],
        gas_reports_ignore: vec![],
        gas_reports_include_tests: false,
        solc: Some(SolcReq::Local(PathBuf::from("custom-solc"))),
        auto_detect_solc: false,
        auto_detect_remappings: true,
        offline: true,
        optimizer: Some(false),
        optimizer_runs: Some(1000),
        optimizer_details: Some(OptimizerDetails {
            yul: Some(false),
            yul_details: Some(YulDetails { stack_allocation: Some(true), ..Default::default() }),
            ..Default::default()
        }),
        model_checker: None,
        extra_output: Default::default(),
        extra_output_files: Default::default(),
        names: true,
        sizes: true,
        test_pattern: None,
        test_pattern_inverse: None,
        contract_pattern: None,
        contract_pattern_inverse: None,
        path_pattern: None,
        path_pattern_inverse: None,
        coverage_pattern_inverse: None,
        test_failures_file: "test-cache/test-failures".into(),
        mutation_dir: "test-cache/mutation".into(),
        threads: None,
        show_progress: false,
        fuzz: FuzzConfig {
            runs: 1000,
            max_test_rejects: 100203,
            seed: Some(U256::from(1000)),
            failure_persist_dir: Some("test-cache/fuzz".into()),
            show_logs: false,
            ..Default::default()
        },
        invariant: InvariantConfig {
            runs: 256,
            failure_persist_dir: Some("test-cache/fuzz".into()),
            corpus: FuzzCorpusConfig {
                corpus_dir: Some("cache/invariant/corpus".into()),
                ..Default::default()
            },
            ..Default::default()
        },
        symbolic: SymbolicConfig {
            enabled: true,
            seed_corpus: true,
            use_fuzz_corpus: true,
            corpus_seed_limit: 17,
            use_fuzz_frontiers: true,
            check_invariant_frontiers: true,
            live: true,
            frontier_limit: 11,
            frontier_ids: vec![4, 9],
            frontier_pcs: vec![123, 456],
            frontier_selectors: vec!["0x12345678".to_string(), "deadbeef".to_string()],
            solver: "custom-z3".to_string(),
            solver_command: None,
            solver_portfolio: Vec::new(),
            timeout: Some(7),
            loop_bound: Some(64),
            depth: Some(222),
            width: Some(33),
            max_depth: 123,
            max_paths: 456,
            invariant_depth: 5,
            exploration_order: SymbolicExplorationOrder::Dfs,
            max_solver_queries: 789,
            default_dynamic_length: 3,
            max_dynamic_length: 99,
            array_lengths: vec![1, 2, 3],
            dynamic_lengths: std::collections::BTreeMap::from([("data".to_string(), vec![4, 5])]),
            default_array_lengths: vec![6, 7],
            default_bytes_lengths: vec![8, 9],
            max_calldata_bytes: 2048,
            symbolic_call_targets: true,
            dump_smt: true,
            storage_layout: SymbolicStorageLayout::Generic,
        },
        coverage: Default::default(),
        mutation: Default::default(),
        tracing: TracingConfig { verbosity: 2, compact_labels: true, ..Default::default() },
        ffi: true,
        live_logs: true,
        allow_internal_expect_revert: false,
        always_use_create_2_factory: false,
        eip1559_fee_estimate: Eip1559FeeEstimatePreset::Market,
        prompt_timeout: 0,
        sender: address!("00a329c0648769A73afAc7F9381D08FB43dBEA72"),
        tx_origin: address!("00a329c0648769A73afAc7F9F81E08FB43dBEA72"),
        initial_balance: U256::from(0xffffffffffffffffffffffffu128),
        block_number: U256::from(10),
        fork_block_number: Some(200),
        fork_state_by_number: true,
        chain: Some(9999.into()),
        gas_limit: 99_000_000u64.into(),
        code_size_limit: Some(100000),
        gas_price: Some(999),
        block_base_fee_per_gas: 10,
        block_coinbase: Address::random(),
        block_timestamp: U256::from(10),
        block_difficulty: 10,
        block_prevrandao: B256::random(),
        block_gas_limit: Some(100u64.into()),
        disable_block_gas_limit: false,
        enable_tx_gas_limit: false,
        memory_limit: 1 << 27,
        eth_rpc_url: Some("localhost".to_string()),
        eth_rpc_accept_invalid_certs: false,
        eth_rpc_no_proxy: false,
        eth_rpc_jwt: None,
        eth_rpc_timeout: None,
        eth_rpc_headers: None,
        eth_rpc_curl: false,
        etherscan_api_key: None,
        etherscan: Default::default(),
        verbosity: 4,
        remappings: vec![Remapping::from_str("forge-std/=lib/forge-std/").unwrap().into()],
        libraries: vec![
            "src/DssSpell.sol:DssExecLib:0x8De6DDbCd5053d32292AAA0D2105A32d108484a6".to_string(),
        ],
        ignored_error_codes: vec![],
        ignored_error_codes_from: vec![],
        ignored_file_paths: vec![],
        deny: foundry_config::DenyLevel::Never,
        deny_warnings: false,
        via_ir: true,
        ast: false,
        rpc_storage_caching: StorageCachingConfig {
            chains: CachedChains::None,
            endpoints: CachedEndpoints::Remote,
        },
        no_storage_caching: true,
        no_fork_bal: true,
        fork_prefetch: true,
        no_rpc_rate_limit: true,
        use_literal_content: false,
        bytecode_hash: Default::default(),
        cbor_metadata: true,
        revert_strings: Some(RevertStrings::Strip),
        sparse_mode: true,
        allow_paths: vec![],
        include_paths: vec![],
        rpc_endpoints: Default::default(),
        build_info: false,
        build_info_path: None,
        build_info_without_ast: false,
        fmt: Default::default(),
        lint: Default::default(),
        doc: Default::default(),
        bind_json: Default::default(),
        fs_permissions: Default::default(),
        labels: Default::default(),
        isolate: true,
        unchecked_cheatcode_artifacts: false,
        decode_external_storage: false,
        create2_library_salt: Config::DEFAULT_CREATE2_LIBRARY_SALT,
        create2_deployer: Config::DEFAULT_CREATE2_DEPLOYER,
        vyper: Default::default(),
        external_compilers: vec![],
        skip: vec![],
        dependencies: Default::default(),
        soldeer: Default::default(),
        warnings: vec![],
        assertions_revert: true,
        legacy_assertions: false,
        extra_args: vec![],
        experimental: false,
        via_ssa_cfg: false,
        networks: Default::default(),
        transaction_timeout: 120,
        additional_compiler_profiles: Default::default(),
        compilation_restrictions: Default::default(),
        script_execution_protection: true,
        restrict_inline_config: false,
        _non_exhaustive: (),
    };
    prj.write_config(input.clone());
    let config = cmd.config();
    similar_asserts::assert_eq!(input, config);
}

// tests config gets printed to std out
#[forgetest]
fn can_show_config(prj: _, cmd: _) {
    let expected =
        Config::load_with_root(prj.root()).unwrap().to_string_pretty().unwrap().trim().to_string();
    let output = cmd.arg("config").assert_success().get_output().stdout_lossy().trim().to_string();
    assert_eq!(expected, output);
}

#[forgetest]
fn can_select_profile_with_cli(prj: _, cmd: _) {
    prj.create_file(
        Config::FILE_NAME,
        r#"
[profile.default]
optimizer = false
optimizer_runs = 200

[profile.ci]
optimizer = true
optimizer_runs = 1
"#,
    );
    cmd.env("foundry_profile", "default");

    let config = cmd.args(["--profile", "ci"]).config();

    assert_eq!(config.optimizer, Some(true));
    assert_eq!(config.optimizer_runs, Some(1));
}

// checks that config works
// - foundry.toml is properly generated
// - paths are resolved properly
// - config supports overrides from env, and cli
#[forgetest_init]
fn can_override_config(prj: _, cmd: _) {
    prj.initialize_default_contracts();
    cmd.set_current_dir(prj.root());
    let foundry_toml = prj.root().join(Config::FILE_NAME);
    assert!(foundry_toml.exists());

    let profile = Config::load_with_root(prj.root()).unwrap();
    // ensure that the auto-generated internal remapping for forge-std's ds-test exists
    assert_eq!(profile.remappings.len(), 1);
    assert_eq!("forge-std/=lib/forge-std/src/", profile.remappings[0].to_string());

    // ensure remappings contain test
    assert_eq!("forge-std/=lib/forge-std/src/", profile.remappings[0].to_string());
    // the loaded config has resolved, absolute paths
    assert_eq!(
        "forge-std/=lib/forge-std/src/",
        Remapping::from(profile.remappings[0].clone()).to_string()
    );

    let expected = profile.to_string_pretty().unwrap().trim().to_string();
    let output = cmd.arg("config").assert_success().get_output().stdout_lossy().trim().to_string();
    assert_eq!(expected, output);

    // remappings work
    let remappings_txt =
        prj.create_file("remappings.txt", "ds-test/=lib/forge-std/lib/ds-test/from-file/");
    let config = forge_utils::load_config_with_root(Some(prj.root())).unwrap();
    assert_eq!(
        format!(
            "ds-test/={}/",
            prj.root().join("lib/forge-std/lib/ds-test/from-file").to_slash_lossy()
        ),
        Remapping::from(config.remappings[0].clone()).to_string()
    );

    let config =
        prj.config_from_output(["--remappings", "ds-test/=lib/forge-std/lib/ds-test/from-cli"]);
    assert_eq!(
        format!(
            "ds-test/={}/",
            prj.root().join("lib/forge-std/lib/ds-test/from-cli").to_slash_lossy()
        ),
        Remapping::from(config.remappings[0].clone()).to_string()
    );

    let config = prj.config_from_output(["--remappings", "other-key/=lib/other/"]);
    assert_eq!(config.remappings.len(), 3);
    assert_eq!(
        format!("other-key/={}/", prj.root().join("lib/other").to_slash_lossy()),
        // As CLI has the higher priority, it'll be found at the first slot.
        Remapping::from(config.remappings[0].clone()).to_string()
    );

    pretty_err(&remappings_txt, fs::remove_file(&remappings_txt));

    let expected = profile.into_basic().to_string_pretty().unwrap().trim().to_string();
    let output = cmd
        .forge_fuse()
        .args(["config", "--basic"])
        .assert_success()
        .get_output()
        .stdout_lossy()
        .trim()
        .to_string();
    assert_eq!(expected, output);
}

#[forgetest_init]
fn can_parse_remappings_correctly(prj: _, cmd: _) {
    prj.initialize_default_contracts();
    cmd.set_current_dir(prj.root());
    let foundry_toml = prj.root().join(Config::FILE_NAME);
    assert!(foundry_toml.exists());

    let profile = Config::load_with_root(prj.root()).unwrap();
    // ensure that the auto-generated internal remapping for forge-std's ds-test exists
    assert_eq!(profile.remappings.len(), 1);
    let r = &profile.remappings[0];
    assert_eq!("forge-std/=lib/forge-std/src/", r.to_string());

    // the loaded config has resolved, absolute paths
    assert_eq!("forge-std/=lib/forge-std/src/", Remapping::from(r.clone()).to_string());

    let expected = profile.to_string_pretty().unwrap().trim().to_string();
    let output = cmd.arg("config").assert_success().get_output().stdout_lossy().trim().to_string();
    assert_eq!(expected, output);

    let install = |cmd: &mut TestCommand, dep: &str| {
        cmd.forge_fuse().args(["install", dep]).assert_success().stdout_eq(str![""]).stderr_eq(
            str![[r#"
Installing solmate in [..] (url: https://github.com/transmissions11/solmate, tag: None)
...
    Installed solmate[..]

"#]],
        );
    };

    install(&mut cmd, "transmissions11/solmate");
    let profile = Config::load_with_root(prj.root()).unwrap();
    // remappings work
    let remappings_txt = prj.create_file(
        "remappings.txt",
        "solmate/=lib/solmate/src/\nsolmate-contracts/=lib/solmate/src/",
    );
    let config = forge_utils::load_config_with_root(Some(prj.root())).unwrap();
    // trailing slashes are removed on windows `to_slash_lossy`
    let path = prj.root().join("lib/solmate/src/").to_slash_lossy().into_owned();
    #[cfg(windows)]
    let path = path + "/";
    assert_eq!(
        format!("solmate/={path}"),
        Remapping::from(config.remappings[0].clone()).to_string()
    );
    // As this is an user-generated remapping, it is not removed, even if it points to the same
    // location.
    assert_eq!(
        format!("solmate-contracts/={path}"),
        Remapping::from(config.remappings[1].clone()).to_string()
    );
    pretty_err(&remappings_txt, fs::remove_file(&remappings_txt));

    let expected = profile.into_basic().to_string_pretty().unwrap().trim().to_string();
    let output = cmd
        .forge_fuse()
        .args(["config", "--basic"])
        .assert_success()
        .get_output()
        .stdout_lossy()
        .trim()
        .to_string();
    assert_eq!(expected, output);
}

#[forgetest_init]
fn can_detect_config_vals(prj: _) {
    prj.initialize_default_contracts();
    let url = "http://127.0.0.1:8545";
    let config = prj.config_from_output(["--no-auto-detect", "--rpc-url", url]);
    assert!(!config.auto_detect_solc);
    assert_eq!(config.eth_rpc_url, Some(url.to_string()));

    let mut config = Config::load_with_root(prj.root()).unwrap();
    config.eth_rpc_url = Some("http://127.0.0.1:8545".to_string());
    config.auto_detect_solc = false;
    // write to `foundry.toml`
    prj.create_file(
        Config::FILE_NAME,
        &config.to_string_pretty().unwrap().replace("eth_rpc_url", "eth-rpc-url"),
    );
    let config = prj.config_from_output(["--force"]);
    assert!(!config.auto_detect_solc);
    assert_eq!(config.eth_rpc_url, Some(url.to_string()));
}

// checks that `clean` removes dapptools style paths
#[forgetest_init]
fn can_get_evm_opts(prj: _) {
    prj.initialize_default_contracts();
    let url = "http://127.0.0.1:8545";
    let config = prj.config_from_output(["--rpc-url", url, "--ffi"]);
    assert_eq!(config.eth_rpc_url, Some(url.to_string()));
    assert!(config.ffi);

    unsafe {
        std::env::set_var("FOUNDRY_ETH_RPC_URL", url);
    }
    let figment = Config::figment_with_root(prj.root()).merge(("debug", false));
    let evm_opts: EvmOpts = figment.extract().unwrap();
    assert_eq!(evm_opts.fork_url, Some(url.to_string()));
    unsafe {
        std::env::remove_var("FOUNDRY_ETH_RPC_URL");
    }
}

// Regression test for <https://github.com/foundry-rs/foundry/issues/14538>:
// the bare `ETH_RPC_URL` env var must NOT cause `forge` commands to set
// `eth_rpc_url` (which would silently fork all `forge test` runs).
// Only `--rpc-url`, `foundry.toml`, the `FOUNDRY_ETH_RPC_URL` env var, or
// cheatcodes should configure forking.
#[forgetest_init]
fn eth_rpc_url_env_does_not_set_fork_url(prj: _) {
    prj.initialize_default_contracts();
    let url = "http://127.0.0.1:8545";

    let mut cmd = prj.forge_bin();
    cmd.arg("config")
        .arg("--root")
        .arg(prj.root())
        .arg("--json")
        .env("ETH_RPC_URL", url)
        // Make sure the figment-style env var is not set in the test environment.
        .env_remove("FOUNDRY_ETH_RPC_URL");
    let output = cmd.output().unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    let config: Config = serde_json::from_str(stdout.as_ref()).unwrap();
    assert_eq!(
        config.eth_rpc_url, None,
        "bare ETH_RPC_URL must not propagate to forge config (regression #14538)"
    );
}

// checks that we can set various config values
#[forgetest_init]
fn can_set_config_values(prj: _) {
    prj.initialize_default_contracts();
    let config =
        prj.config_from_output(["--via-ir", "--experimental", "--via-ssa-cfg", "--no-metadata"]);
    assert!(config.via_ir);
    assert!(config.experimental);
    assert!(config.via_ssa_cfg);
    assert_eq!(config.cbor_metadata, false);
    assert_eq!(config.bytecode_hash, BytecodeHash::None);
}

// tests that solc can be explicitly set
#[forgetest]
fn can_set_solc_explicitly(prj: _, cmd: _) {
    prj.add_source(
        "Foo",
        r"
pragma solidity *;
contract Greeter {}
   ",
    );

    prj.update_config(|config| {
        config.solc = Some(OTHER_SOLC_VERSION.into());
    });

    cmd.arg("build").assert_success().stdout_eq(str![[r#"
[COMPILING_FILES] with [SOLC_VERSION]
[SOLC_VERSION] [ELAPSED]
Compiler run successful!

"#]]);
}

// tests that `--use <solc>` works
#[forgetest]
fn can_use_solc(prj: _, cmd: _) {
    prj.add_raw_source(
        "Foo",
        r"
pragma solidity *;
contract Foo {}
   ",
    );

    cmd.args(["build", "--use", OTHER_SOLC_VERSION]).assert_success().stdout_eq(str![[r#"
[COMPILING_FILES] with [SOLC_VERSION]
[SOLC_VERSION] [ELAPSED]
Compiler run successful!

"#]]);

    cmd.forge_fuse()
        .args(["build", "--force", "--use", &format!("solc:{OTHER_SOLC_VERSION}")])
        .root_arg()
        .assert_success()
        .stdout_eq(str![[r#"
[COMPILING_FILES] with [SOLC_VERSION]
[SOLC_VERSION] [ELAPSED]
Compiler run successful!

"#]]);

    // fails to use solc that does not exist
    cmd.forge_fuse().args(["build", "--use", "this/solc/does/not/exist"]);
    cmd.assert_failure().stderr_eq(str![[r#"
Error: `solc` "this/solc/does/not/exist" does not exist

"#]]);

    // `OTHER_SOLC_VERSION` was installed in previous step, so we can use the path to this directly
    let local_solc = Solc::find_or_install(&OTHER_SOLC_VERSION.parse().unwrap()).unwrap();
    cmd.forge_fuse()
        .args(["build", "--force", "--use"])
        .arg(&local_solc.solc)
        .root_arg()
        .assert_success()
        .stdout_eq(str![[r#"
[COMPILING_FILES] with [SOLC_VERSION]
[SOLC_VERSION] [ELAPSED]
Compiler run successful!

"#]]);

    let bin_dir = prj.root().join("bin");
    fs::create_dir(&bin_dir).unwrap();
    let path_solc = bin_dir.join(format!("custom-solc{}", std::env::consts::EXE_SUFFIX));
    fs::copy(local_solc.solc, path_solc).unwrap();

    cmd.forge_fuse();
    cmd.env("PATH", &bin_dir);
    cmd.args(["build", "--force", "--use", "custom-solc"]).root_arg().assert_success();

    prj.update_config(|config| config.solc = Some(SolcReq::Local("custom-solc".into())));
    cmd.forge_fuse();
    cmd.env("PATH", bin_dir);
    cmd.args(["build", "--force"]).root_arg().assert_success();
}

// test to ensure yul optimizer can be set as intended
#[forgetest]
fn can_set_yul_optimizer(prj: _, cmd: _) {
    prj.update_config(|config| config.optimizer = Some(true));
    prj.add_source(
        "foo.sol",
        r"
contract Foo {
    function bar() public pure {
       assembly {
            let result_start := msize()
       }
    }
}
   ",
    );

    cmd.arg("build").assert_failure().stderr_eq(str![[r#"
Error: Compiler run failed:
Error (6553): The msize instruction cannot be used when the Yul optimizer is activated because it can change its semantics. Either disable the Yul optimizer or do not use the instruction.
 [FILE]:6:8:
  |
6 |        assembly {
  |        ^ (Relevant source part starts here and spans across multiple lines).

"#]]);

    // disable yul optimizer explicitly
    prj.update_config(|config| config.optimizer_details.get_or_insert_default().yul = Some(false));
    cmd.assert_success();
}

// tests that the lib triple can be parsed
#[forgetest_init]
fn can_parse_dapp_libraries(cmd: _) {
    cmd.env(
        "DAPP_LIBRARIES",
        "src/DssSpell.sol:DssExecLib:0x8De6DDbCd5053d32292AAA0D2105A32d108484a6",
    );
    let config = cmd.config();
    assert_eq!(
        config.libraries,
        vec!["src/DssSpell.sol:DssExecLib:0x8De6DDbCd5053d32292AAA0D2105A32d108484a6".to_string(),]
    );
}

// test that optimizer runs works
#[forgetest]
fn can_set_optimizer_runs(prj: _, cmd: _) {
    // explicitly set optimizer runs
    prj.update_config(|config| config.optimizer_runs = Some(1337));

    let config = cmd.config();
    assert_eq!(config.optimizer_runs, Some(1337));

    let config = prj.config_from_output(["--optimizer-runs", "300"]);
    assert_eq!(config.optimizer_runs, Some(300));
}

// test that use_literal_content works
#[forgetest]
fn can_set_use_literal_content(prj: _, cmd: _) {
    // explicitly set use_literal_content
    prj.update_config(|config| config.use_literal_content = false);

    let config = cmd.config();
    assert_eq!(config.use_literal_content, false);

    let config = prj.config_from_output(["--use-literal-content"]);
    assert_eq!(config.use_literal_content, true);
}

// <https://github.com/foundry-rs/foundry/issues/9665>
#[forgetest]
fn enable_optimizer_when_runs_set(prj: _, cmd: _) {
    // explicitly set optimizer runs
    prj.update_config(|config| config.optimizer_runs = Some(1337));

    let config = cmd.config();
    assert!(config.optimizer.unwrap());
}

// test `optimizer_runs` set to 200 by default if optimizer enabled
#[forgetest]
fn optimizer_runs_default(prj: _, cmd: _) {
    // explicitly set optimizer
    prj.update_config(|config| config.optimizer = Some(true));

    let config = cmd.config();
    assert_eq!(config.optimizer_runs, Some(200));
}

// test that gas_price can be set
#[forgetest]
fn can_set_gas_price(prj: _, cmd: _) {
    // explicitly set gas_price
    prj.update_config(|config| config.gas_price = Some(1337));

    let config = cmd.config();
    assert_eq!(config.gas_price, Some(1337));

    let config = prj.config_from_output(["--gas-price", "300"]);
    assert_eq!(config.gas_price, Some(300));
}

// test that we can detect remappings from foundry.toml
#[forgetest_init]
fn can_detect_lib_foundry_toml(prj: _, cmd: _) {
    prj.initialize_default_contracts();
    let config = cmd.config();
    let remappings = config.remappings.iter().cloned().map(Remapping::from).collect::<Vec<_>>();
    similar_asserts::assert_eq!(
        remappings,
        vec![
            // global
            "forge-std/=lib/forge-std/src/".parse().unwrap(),
        ]
    );

    // create a new lib directly in the `lib` folder with a remapping
    let mut config = config;
    config.remappings = vec![Remapping::from_str("nested/=lib/nested").unwrap().into()];
    let nested = prj.paths().libraries[0].join("nested-lib");
    pretty_err(&nested, fs::create_dir_all(&nested));
    let toml_file = nested.join("foundry.toml");
    pretty_err(&toml_file, fs::write(&toml_file, config.to_string_pretty().unwrap()));

    let config = cmd.config();
    let remappings = config.remappings.iter().cloned().map(Remapping::from).collect::<Vec<_>>();
    similar_asserts::assert_eq!(
        remappings,
        vec![
            // Unique dependency declarations and package entries remain global.
            "forge-std/=lib/forge-std/src/".parse().unwrap(),
            "nested-lib/=lib/nested-lib/src/".parse().unwrap(),
            "nested/=lib/nested-lib/lib/nested/".parse().unwrap(),
        ]
    );

    // nest another lib under the already nested lib
    let mut config = config;
    config.remappings = vec![Remapping::from_str("nested-twice/=lib/nested-twice").unwrap().into()];
    let nested = nested.join("lib/another-lib");
    pretty_err(&nested, fs::create_dir_all(&nested));
    let toml_file = nested.join("foundry.toml");
    pretty_err(&toml_file, fs::write(&toml_file, config.to_string_pretty().unwrap()));

    let another_config = cmd.config();
    let remappings =
        another_config.remappings.iter().cloned().map(Remapping::from).collect::<Vec<_>>();
    similar_asserts::assert_eq!(
        remappings,
        vec![
            "another-lib/=lib/nested-lib/lib/another-lib/src/".parse().unwrap(),
            "forge-std/=lib/forge-std/src/".parse().unwrap(),
            "nested-lib/=lib/nested-lib/src/".parse().unwrap(),
            "nested-twice/=lib/nested-lib/lib/another-lib/lib/nested-twice/".parse().unwrap(),
            "nested/=lib/nested-lib/lib/nested/".parse().unwrap(),
        ]
    );

    config.src = "custom-source-dir".into();
    pretty_err(&toml_file, fs::write(&toml_file, config.to_string_pretty().unwrap()));
    let config = cmd.config();
    let remappings = config.remappings.iter().cloned().map(Remapping::from).collect::<Vec<_>>();
    similar_asserts::assert_eq!(
        remappings,
        vec![
            "another-lib/=lib/nested-lib/lib/another-lib/custom-source-dir/".parse().unwrap(),
            "forge-std/=lib/forge-std/src/".parse().unwrap(),
            "nested-lib/=lib/nested-lib/src/".parse().unwrap(),
            "nested-twice/=lib/nested-lib/lib/another-lib/lib/nested-twice/".parse().unwrap(),
            "nested/=lib/nested-lib/lib/nested/".parse().unwrap(),
        ]
    );

    // check if lib path is absolute, it should deteect nested lib
    let mut config = cmd.config();
    config.libs = vec![nested];

    let remappings = config.remappings.iter().cloned().map(Remapping::from).collect::<Vec<_>>();
    similar_asserts::assert_eq!(
        remappings,
        vec![
            "another-lib/=lib/nested-lib/lib/another-lib/custom-source-dir/".parse().unwrap(),
            "forge-std/=lib/forge-std/src/".parse().unwrap(),
            "nested-lib/=lib/nested-lib/src/".parse().unwrap(),
            "nested-twice/=lib/nested-lib/lib/another-lib/lib/nested-twice/".parse().unwrap(),
            "nested/=lib/nested-lib/lib/nested/".parse().unwrap(),
        ]
    );
}

// test remappings with closer paths are prioritised
// so that `dep/=lib/a/src` will take precedent over  `dep/=lib/a/lib/b/src`
#[forgetest_init]
fn can_prioritise_closer_lib_remappings(prj: _, cmd: _) {
    prj.initialize_default_contracts();
    let config = cmd.config();

    // create a new lib directly in the `lib` folder with conflicting remapping `forge-std/`
    let mut config = config;
    config.remappings = vec![Remapping::from_str("forge-std/=lib/forge-std/src/").unwrap().into()];
    let nested = prj.paths().libraries[0].join("dep1");
    pretty_err(&nested, fs::create_dir_all(&nested));
    let toml_file = nested.join("foundry.toml");
    pretty_err(&toml_file, fs::write(&toml_file, config.to_string_pretty().unwrap()));

    let config = cmd.config();
    let remappings = config.get_all_remappings().collect::<Vec<_>>();
    similar_asserts::assert_eq!(
        remappings,
        vec![
            "dep1/=lib/dep1/src/".parse().unwrap(),
            "forge-std/=lib/forge-std/src/".parse().unwrap()
        ]
    );

    // A missing nested checkout must use the hoisted package installed by the root project.
    prj.add_lib("forge-std/src/HoistedMarker.sol", "contract HoistedMarker {}\n");
    prj.add_lib(
        "dep1/src/Dep.sol",
        "import {HoistedMarker} from \"forge-std/HoistedMarker.sol\"; contract Dep is HoistedMarker {}\n",
    );
    prj.add_source(
        "UsesDep.sol",
        "import {Dep} from \"dep1/Dep.sol\"; contract UsesDep is Dep {}\n",
    );
    cmd.forge_fuse().arg("build").assert_success();
}

// Test that remappings within root of the project have priority over remappings of sub-projects.
// E.g. `@utils/libraries` mapping from library shouldn't be added if project already has `@utils`
// remapping.
// See <https://github.com/foundry-rs/foundry/issues/9146>
// Test that
// - single file remapping is properly added, see
// <https://github.com/foundry-rs/foundry/issues/6706> and <https://github.com/foundry-rs/foundry/issues/8499>
// - project defined `@openzeppelin/contracts` remapping is added
// - library defined `@openzeppelin/contracts-upgradeable` remapping is added
// - library defined `@openzeppelin/contracts/upgradeable` remapping is not added as it conflicts
// with project defined `@openzeppelin/contracts` remapping
// See <https://github.com/foundry-rs/foundry/issues/9271>
#[forgetest_init]
fn can_prioritise_project_remappings(prj: _, cmd: _) {
    prj.initialize_default_contracts();
    let mut config = cmd.config();
    // Add `@utils/` remapping in project config.
    config.remappings = vec![
        Remapping::from_str("@utils/libraries/Contract.sol=src/Contract.sol").unwrap().into(),
        Remapping::from_str("@utils/=src/").unwrap().into(),
        Remapping::from_str("@openzeppelin/contracts=lib/openzeppelin-contracts/").unwrap().into(),
    ];
    let proj_toml_file = prj.paths().root.join("foundry.toml");
    pretty_err(&proj_toml_file, fs::write(&proj_toml_file, config.to_string_pretty().unwrap()));

    // Create a new lib in the `lib` folder with conflicting `@utils/libraries` remapping.
    // This should be filtered out from final remappings as root project already has `@utils/`.
    let nested = prj.paths().libraries[0].join("dep1");
    pretty_err(&nested, fs::create_dir_all(&nested));
    let mut lib_config = Config::load_with_root(&nested).unwrap();
    lib_config.remappings = vec![
        Remapping::from_str("@utils/libraries/=src/").unwrap().into(),
        Remapping::from_str("@openzeppelin/contracts-upgradeable/=lib/openzeppelin-upgradeable/")
            .unwrap()
            .into(),
        Remapping::from_str(
            "@openzeppelin/contracts/upgradeable/=lib/openzeppelin-contracts/upgradeable/",
        )
        .unwrap()
        .into(),
    ];
    let lib_toml_file = nested.join("foundry.toml");
    pretty_err(&lib_toml_file, fs::write(&lib_toml_file, lib_config.to_string_pretty().unwrap()));

    cmd.args(["remappings", "--pretty"])
        .assert_success()
        .stdout_eq(str![[r#"
@utils/libraries/Contract.sol=src/Contract.sol
@utils/=src/
@openzeppelin/contracts/=lib/openzeppelin-contracts/
@openzeppelin/contracts-upgradeable/=lib/dep1/lib/openzeppelin-upgradeable/
dep1/=lib/dep1/src/
forge-std/=lib/forge-std/src/

"#]])
        .stderr_eq(str![[r#"
Global:


"#]]);
}

#[forgetest]
fn narrow_project_remapping_preserves_broad_dependency_fallback(prj: _, cmd: _) {
    prj.update_config(|config| {
        config.remappings = vec![Remapping::from_str("pkg/sub/=src/local/").unwrap().into()];
    });
    prj.add_source(
        "Root.sol",
        r#"
import {Dep} from "pkg/Dep.sol";
import {Local} from "pkg/sub/Local.sol";

contract Root is Dep, Local {}
"#,
    );
    prj.add_source(
        "local/Local.sol",
        r#"
contract Local {
    function localValue() public pure returns (uint256) {
        return 1;
    }
}
"#,
    );
    let dependency = prj.root().join("lib/pkg/src");
    pretty_err(&dependency, fs::create_dir_all(&dependency));
    pretty_err(
        dependency.join("Dep.sol"),
        fs::write(
            dependency.join("Dep.sol"),
            r#"
contract Dep {
    function dependencyValue() public pure returns (uint256) {
        return 2;
    }
}
"#,
        ),
    );

    cmd.args(["remappings"]).assert_success().stdout_eq(str![[r#"
pkg/sub/=src/local/
pkg/=lib/pkg/src/

"#]]);
    cmd.forge_fuse().args(["build"]).assert_success();
    // Forge lint resolves imports through Solar independently of the solc build.
    cmd.forge_fuse().args(["lint"]).assert_success();
}

#[forgetest]
fn nested_config_remapping_refines_auto_detected_package_root(prj: _, cmd: _) {
    let outer = prj.paths().libraries[0].join("outer");
    let outer_other = prj.paths().libraries[0].join("outer-other");
    let inner = outer.join("lib/inner");
    prj.update_config(|config| {
        config.remappings =
            vec![Remapping::from_str("test/:inner/=src/unrelated/").unwrap().into()];
    });
    pretty_err(&outer, fs::create_dir_all(outer.join("src")));
    pretty_err(&outer_other, fs::create_dir_all(outer_other.join("src")));
    pretty_err(&inner, fs::create_dir_all(inner.join("contracts")));
    pretty_err(&outer, fs::write(outer.join("foundry.toml"), "[profile.default]\n"));
    pretty_err(&outer, fs::write(outer.join("remappings.txt"), "inner/=lib/inner/contracts/\n"));
    pretty_err(&inner, fs::write(inner.join("Marker.sol"), "contract Marker {}\n"));
    pretty_err(&inner, fs::write(inner.join("contracts/I.sol"), "interface I {}\n"));
    pretty_err(
        &outer,
        fs::write(
            outer.join("src/Outer.sol"),
            "import {I} from \"inner/I.sol\"; contract Outer is I {}\n",
        ),
    );
    pretty_err(
        &outer_other,
        fs::write(
            outer_other.join("src/Other.sol"),
            "import {Marker} from \"inner/Marker.sol\"; contract Other is Marker {}\n",
        ),
    );
    prj.add_source(
        "UsesOuter.sol",
        "import {Outer} from \"outer/Outer.sol\"; import {Other} from \"outer-other/Other.sol\"; import {Marker} from \"inner/Marker.sol\"; contract UsesOuter is Outer, Other {}\n",
    );

    cmd.args(["remappings"]).assert_success().stdout_eq(str![[r#"
test/:inner/=src/unrelated/
lib/outer/:inner/=lib/outer/lib/inner/contracts/
inner/=lib/outer/lib/inner/
outer-other/=lib/outer-other/src/
outer/=lib/outer/src/

"#]]);
    cmd.forge_fuse().arg("build").assert_success();
    cmd.forge_fuse().arg("lint").assert_success();
}

#[forgetest]
fn duplicate_transitive_remappings_are_scoped_to_their_owners(prj: _, cmd: _) {
    let a = prj.root().join("deps-a/a");
    let b = prj.root().join("deps-b/b");
    pretty_err(&a, fs::create_dir_all(a.join("src")));
    pretty_err(&a, fs::create_dir_all(a.join("lib/shared/src")));
    pretty_err(&b, fs::create_dir_all(b.join("src")));
    pretty_err(&b, fs::create_dir_all(b.join("lib/shared/src")));
    prj.update_config(|config| config.libs = vec!["deps-b".into(), "deps-a".into()]);
    pretty_err(
        &a,
        fs::write(
            a.join("src/A.sol"),
            "import {VersionA} from \"shared/Version.sol\"; contract A is VersionA {}\n",
        ),
    );
    pretty_err(&a, fs::write(a.join("lib/shared/src/Version.sol"), "contract VersionA {}\n"));
    pretty_err(
        &b,
        fs::write(
            b.join("src/B.sol"),
            "import {VersionB} from \"shared/Version.sol\"; contract B is VersionB {}\n",
        ),
    );
    pretty_err(&b, fs::write(b.join("lib/shared/src/Version.sol"), "contract VersionB {}\n"));
    prj.add_source("UsesDependencies.sol", "import {A} from \"a/A.sol\"; import {B} from \"b/B.sol\"; import {VersionA} from \"shared/Version.sol\"; contract UsesDependencies { A a; B b; VersionA version; }\n");

    let expected = str![[r#"
deps-a/a/:shared/=deps-a/a/lib/shared/src/
deps-b/b/:shared/=deps-b/b/lib/shared/src/
a/=deps-a/a/src/
b/=deps-b/b/src/
shared/=deps-a/a/lib/shared/src/

"#]];
    cmd.arg("remappings").assert_success().stdout_eq(expected.clone());
    cmd.forge_fuse().arg("build").assert_success();
    cmd.forge_fuse().arg("lint").assert_success();
    prj.update_config(|config| config.libs = vec!["deps-a".into(), "deps-b".into()]);
    cmd.forge_fuse().arg("remappings").assert_success().stdout_eq(expected);
}

// The compiler names a dependency's files that it imports from its own root, like `src/X.sol`,
// outside the dependency's context, so its nested copies follow the root's remapping there. Other
// dependencies keep their nested copies.
#[forgetest]
fn nested_copy_follows_root_for_dependency_importing_own_root(prj: _, cmd: _) {
    for (path, content) in [
        ("lib/shared/src/Types.sol", "struct S { uint256 x; }"),
        ("lib/a/lib/shared/src/Types.sol", "struct S { uint256 x; uint256 y; }"),
        ("lib/a/src/Helper.sol", "library Helper {}"),
        (
            "lib/a/src/A.sol",
            r#"import {S} from "shared/Types.sol"; import "src/Helper.sol"; library A { function f(S memory s) internal pure returns (uint256) { return s.x; } }"#,
        ),
        ("lib/b/lib/shared/src/Types.sol", "struct T { uint256 z; }"),
        (
            "lib/b/src/B.sol",
            r#"/* import "src/B.sol"; */ import {T} from "shared/Types.sol"; import "c/C.sol"; contract B { T t; }"#,
        ),
        // The root build never reaches this script, so it must not unscope `lib/b`.
        ("lib/b/src/scripts/Deploy.s.sol", r#"import "src/B.sol";"#),
        // Only `lib/b/lib/c` imports from its own root, so `lib/b` stays scoped.
        ("lib/b/lib/c/src/D.sol", "library D {}"),
        ("lib/b/lib/c/src/C.sol", r#"import "src/D.sol"; library C {}"#),
    ] {
        prj.create_file(path, &format!("pragma solidity ^0.8.0; {content}\n"));
    }
    prj.add_source(
        "UsesShared.sol",
        r#"import {S} from "shared/Types.sol"; import {A} from "a/A.sol"; import {B} from "b/B.sol"; contract UsesShared { function g(S memory s) external pure returns (uint256) { return A.f(s); } }"#,
    );

    cmd.arg("remappings").assert_success().stdout_eq(str![[r#"
lib/b/:shared/=lib/b/lib/shared/src/
a/=lib/a/src/
b/=lib/b/src/
c/=lib/b/lib/c/src/
shared/=lib/shared/src/

"#]]);
    cmd.forge_fuse().arg("build").assert_success();
}

#[forgetest]
fn scoped_npm_context_preserves_hoisted_sibling_fallback(prj: _, cmd: _) {
    let owner = prj.root().join("node_modules/@bananapus/router-terminal-v6");
    let nested_v3 = owner.join("node_modules/@uniswap/v3-core/src");
    let hoisted_v3 = prj.root().join("node_modules/@uniswap/v3-core/src");
    let hoisted_v4 = prj.root().join("node_modules/@uniswap/v4-core/src");
    for dependency in [&owner.join("src"), &nested_v3, &hoisted_v3, &hoisted_v4] {
        pretty_err(dependency, fs::create_dir_all(dependency));
    }
    prj.update_config(|config| config.libs = vec!["node_modules".into()]);
    pretty_err(
        &owner,
        fs::write(
            owner.join("src/RouterTerminal.sol"),
            "import {NestedV3} from \"@uniswap/v3-core/src/Version.sol\"; import {HoistedV4} from \"@uniswap/v4-core/src/Version.sol\"; contract RouterTerminal is NestedV3, HoistedV4 {}\n",
        ),
    );
    pretty_err(&nested_v3, fs::write(nested_v3.join("Version.sol"), "contract NestedV3 {}\n"));
    pretty_err(&hoisted_v3, fs::write(hoisted_v3.join("Version.sol"), "contract HoistedV3 {}\n"));
    pretty_err(&hoisted_v4, fs::write(hoisted_v4.join("Version.sol"), "contract HoistedV4 {}\n"));
    prj.add_source(
        "UsesRouterTerminal.sol",
        "import {RouterTerminal} from \"@bananapus/router-terminal-v6/src/RouterTerminal.sol\"; import {HoistedV3} from \"@uniswap/v3-core/src/Version.sol\"; contract UsesRouterTerminal is RouterTerminal, HoistedV3 {}\n",
    );

    cmd.arg("remappings").assert_success().stdout_eq(str![[r#"
node_modules/@bananapus/router-terminal-v6/:@uniswap/v3-core/=node_modules/@bananapus/router-terminal-v6/node_modules/@uniswap/v3-core/
@bananapus/=node_modules/@bananapus/
@uniswap/=node_modules/@uniswap/

"#]]);
    cmd.forge_fuse().arg("build").assert_success();
    cmd.forge_fuse().arg("lint").assert_success();
}

#[forgetest]
fn contextual_remapping_dedup_uses_context_and_name(prj: _, cmd: _) {
    let a = prj.root().join("lib/a");
    let z = prj.root().join("lib/z");
    for dependency in [&a, &z] {
        pretty_err(dependency, fs::create_dir_all(dependency.join("src")));
        pretty_err(dependency, fs::create_dir_all(dependency.join("lib/shared/src")));
    }
    pretty_err(prj.root(), fs::create_dir_all(prj.root().join("src/collision")));
    prj.update_config(|config| {
        config.remappings =
            vec![Remapping::from_str("lib/z/shared/=src/collision/").unwrap().into()];
    });
    pretty_err(
        &a,
        fs::write(
            a.join("src/A.sol"),
            "import {VersionA} from \"shared/Version.sol\"; contract A is VersionA {}\n",
        ),
    );
    pretty_err(
        &z,
        fs::write(
            z.join("src/Z.sol"),
            "import {VersionZ} from \"shared/Version.sol\"; contract Z is VersionZ {}\n",
        ),
    );
    pretty_err(&a, fs::write(a.join("lib/shared/src/Version.sol"), "contract VersionA {}\n"));
    pretty_err(&z, fs::write(z.join("lib/shared/src/Version.sol"), "contract VersionZ {}\n"));
    prj.add_source(
        "UsesDependencies.sol",
        "import {A} from \"a/A.sol\"; import {Z} from \"z/Z.sol\"; contract UsesDependencies is A, Z {}\n",
    );

    cmd.arg("remappings").assert_success().stdout_eq(str![[r#"
lib/z/shared/=src/collision/
lib/a/:shared/=lib/a/lib/shared/src/
lib/z/:shared/=lib/z/lib/shared/src/
a/=lib/a/src/
shared/=lib/a/lib/shared/src/
z/=lib/z/src/

"#]]);
    cmd.forge_fuse().arg("build").assert_success();
    cmd.forge_fuse().arg("lint").assert_success();
}

#[forgetest]
fn contextual_auto_remapping_uses_configured_dependency_source(prj: _, cmd: _) {
    let a = prj.root().join("lib/a");
    let b = prj.root().join("lib/b");
    let shared_a = a.join("lib/shared");
    let shared_b = b.join("lib/shared");
    pretty_err(&a, fs::create_dir_all(a.join("src")));
    pretty_err(&b, fs::create_dir_all(b.join("src")));
    pretty_err(&shared_a, fs::create_dir_all(shared_a.join("custom-source")));
    pretty_err(&shared_b, fs::create_dir_all(shared_b.join("src")));
    pretty_err(&a, fs::write(a.join("foundry.toml"), "[profile.default]\nlibs = [\"lib\"]\n"));
    pretty_err(
        &shared_a,
        fs::write(shared_a.join("foundry.toml"), "[profile.default]\nsrc = \"custom-source\"\n"),
    );
    pretty_err(
        &a,
        fs::write(
            a.join("src/A.sol"),
            "import {VersionA} from \"shared/Version.sol\"; contract A is VersionA {}\n",
        ),
    );
    pretty_err(
        &shared_a,
        fs::write(shared_a.join("custom-source/Version.sol"), "contract VersionA {}\n"),
    );
    pretty_err(
        &b,
        fs::write(
            b.join("src/B.sol"),
            "import {VersionB} from \"shared/Version.sol\"; contract B is VersionB {}\n",
        ),
    );
    pretty_err(&shared_b, fs::write(shared_b.join("src/Version.sol"), "contract VersionB {}\n"));
    prj.add_source("UsesDependencies.sol", "import {A} from \"a/A.sol\"; import {B} from \"b/B.sol\"; contract UsesDependencies { A a; B b; }\n");

    cmd.arg("remappings").assert_success().stdout_eq(str![[r#"
lib/a/:shared/=lib/a/lib/shared/custom-source/
lib/b/:shared/=lib/b/lib/shared/src/
a/=lib/a/src/
b/=lib/b/src/
shared/=lib/b/lib/shared/src/

"#]]);
    cmd.forge_fuse().arg("build").assert_success();
    cmd.forge_fuse().arg("lint").assert_success();
}

#[forgetest]
fn explicit_context_precedes_nested_auto_remapping(prj: _, cmd: _) {
    let a = prj.root().join("lib/a");
    let shared_a = a.join("lib/shared/src");
    let x = a.join("lib/x");
    let shared_x = x.join("lib/shared/src");
    pretty_err(&a, fs::create_dir_all(a.join("src")));
    pretty_err(&shared_a, fs::create_dir_all(&shared_a));
    pretty_err(&x, fs::create_dir_all(x.join("src")));
    pretty_err(&shared_x, fs::create_dir_all(&shared_x));
    pretty_err(prj.root(), fs::create_dir_all(prj.root().join("src/override")));
    prj.update_config(|config| {
        config.remappings =
            vec![Remapping::from_str("lib/a/:shared/=src/override/").unwrap().into()];
    });
    pretty_err(
        prj.root(),
        fs::write(prj.root().join("src/override/Version.sol"), "contract Selected {}\n"),
    );
    pretty_err(&shared_a, fs::write(shared_a.join("Version.sol"), "contract ShadowedA {}\n"));
    pretty_err(&shared_x, fs::write(shared_x.join("Version.sol"), "contract ShadowedX {}\n"));
    pretty_err(
        &a,
        fs::write(
            a.join("src/A.sol"),
            "import {Selected} from \"shared/Version.sol\"; import {X} from \"x/X.sol\"; contract A is Selected, X {}\n",
        ),
    );
    pretty_err(
        &x,
        fs::write(
            x.join("src/X.sol"),
            "import {Selected} from \"shared/Version.sol\"; contract X is Selected {}\n",
        ),
    );
    prj.add_source("UsesA.sol", "import {A} from \"a/A.sol\"; contract UsesA is A {}\n");
    cmd.arg("build").assert_success();
    cmd.forge_fuse().arg("lint").assert_success();

    prj.update_config(|config| config.remappings.clear());
    let remapping = "lib/a/:shared/=src/override/";
    cmd.forge_fuse().args(["build", "--force", "--remappings", remapping]).assert_success();
    cmd.forge_fuse().args(["lint", "--remappings", remapping]).assert_success();

    #[cfg(unix)]
    {
        let linked_parent = tempfile::tempdir().unwrap();
        let linked_root = linked_parent.path().join("linked-root");
        std::os::unix::fs::symlink(prj.root(), &linked_root).unwrap();
        let linked_context = linked_root.join("lib/a");
        let remapping = format!("{}:shared/=src/override/", linked_context.display());
        let root = linked_root.to_str().unwrap();
        cmd.forge_fuse()
            .args(["build", "--force", "--root", root, "--remappings", &remapping])
            .assert_success();
        cmd.forge_fuse()
            .args(["lint", "--root", root, "--remappings", &remapping])
            .assert_success();
    }
}

#[forgetest]
fn slashless_context_is_a_lexical_prefix(prj: _, cmd: _) {
    let abc = prj.root().join("lib/abc");
    let shared = abc.join("lib/shared/src");
    pretty_err(&abc, fs::create_dir_all(abc.join("src")));
    pretty_err(&shared, fs::create_dir_all(&shared));
    pretty_err(prj.root(), fs::create_dir_all(prj.root().join("src/override")));
    prj.create_file(
        "lib/abc/foundry.toml",
        "[profile.default]\nremappings = [\"shared/=src/pinned/\"]\n",
    );
    prj.create_file("lib/abc/src/pinned/Version.sol", "contract DependencySelected {}\n");
    pretty_err(
        prj.root(),
        fs::write(prj.root().join("src/override/Version.sol"), "contract Selected {}\n"),
    );
    pretty_err(&shared, fs::write(shared.join("Version.sol"), "contract Shadowed {}\n"));
    pretty_err(
        &abc,
        fs::write(
            abc.join("src/Abc.sol"),
            "import {Selected} from \"shared/Version.sol\"; contract Abc is Selected {}\n",
        ),
    );
    prj.add_source(
        "UsesAbc.sol",
        "import {Abc} from \"abc/Abc.sol\"; contract UsesAbc is Abc {}\n",
    );

    let remapping = "lib/a:shared/=src/override/";
    prj.update_config(|config| {
        config.remappings = vec![Remapping::from_str(remapping).unwrap().into()];
    });
    cmd.arg("build").assert_success();
    cmd.forge_fuse().arg("lint").assert_success();

    prj.update_config(|config| config.remappings.clear());
    cmd.forge_fuse().args(["build", "--force", "--remappings", remapping]).assert_success();
    cmd.forge_fuse().args(["lint", "--remappings", remapping]).assert_success();
}

#[forgetest]
fn nested_auto_remapping_preserves_declared_precedence(prj: _, cmd: _) {
    let a = prj.root().join("lib/a");
    let pinned_a = a.join("src/pinned");
    let shared_a = a.join("lib/shared/src");
    let x = a.join("lib/x");
    let shared_x = x.join("lib/shared");
    pretty_err(&a, fs::create_dir_all(a.join("src")));
    pretty_err(&pinned_a, fs::create_dir_all(&pinned_a));
    pretty_err(&shared_a, fs::create_dir_all(&shared_a));
    pretty_err(&x, fs::create_dir_all(x.join("src")));
    pretty_err(&shared_x, fs::create_dir_all(shared_x.join("src")));
    pretty_err(&a, fs::write(a.join("foundry.toml"), "[profile.default]\nlibs = [\"lib\"]\n"));
    pretty_err(&a, fs::write(a.join("remappings.txt"), "shared/=src/pinned/\n"));
    pretty_err(
        &pinned_a,
        fs::write(
            pinned_a.join("Version.sol"),
            "// SPDX-License-Identifier: UNLICENSED\npragma solidity >=0.8.0; contract VersionA {} contract Marker {}\n",
        ),
    );
    pretty_err(
        &shared_a,
        fs::write(
            shared_a.join("Version.sol"),
            "// SPDX-License-Identifier: UNLICENSED\npragma solidity >=0.8.0; contract ShadowedA {}\n",
        ),
    );
    pretty_err(
        &a,
        fs::write(
            a.join("src/A.sol"),
            "// SPDX-License-Identifier: UNLICENSED\npragma solidity >=0.8.0; import {VersionA} from \"shared/Version.sol\"; import {X} from \"x/X.sol\"; contract A is VersionA, X {}\n",
        ),
    );
    pretty_err(
        &x,
        fs::write(
            x.join("src/X.sol"),
            "// SPDX-License-Identifier: UNLICENSED\npragma solidity >=0.8.0; import {VersionX} from \"shared/Version.sol\"; contract X is VersionX {}\n",
        ),
    );
    pretty_err(
        &shared_x,
        fs::write(
            shared_x.join("src/Version.sol"),
            "// SPDX-License-Identifier: UNLICENSED\npragma solidity >=0.8.0; contract VersionX {}\n",
        ),
    );
    prj.add_source("UsesA.sol", "import {A} from \"a/A.sol\"; import {Marker} from \"a/pinned/Version.sol\"; import {ShadowedA} from \"shared/Version.sol\"; contract UsesA is A, Marker, ShadowedA {}\n");
    let warning = str![[r#"
Warning: Dependency remapping `shared/=lib/a/src/pinned/` now applies only within `lib/a/`. Root imports of `shared/` now resolve to `lib/a/lib/shared/src/` instead. Adding `shared/=lib/a/src/pinned/` to your root remappings restores the previous resolution for the whole project, including other dependencies; to keep a dependency's own target, also add `<dependency>/:shared/=<target>`.

"#]];

    cmd.arg("remappings")
        .assert_success()
        .stdout_eq(str![[r#"
lib/a/lib/x/:shared/=lib/a/lib/x/lib/shared/src/
lib/a/:shared/=lib/a/src/pinned/
a/=lib/a/src/
shared/=lib/a/lib/shared/src/
x/=lib/a/lib/x/src/

"#]])
        .stderr_eq(warning.clone());
    cmd.forge_fuse()
        .args(["build", "--no-lint"])
        .assert_success()
        .stdout_eq(str![[r#"
[COMPILING_FILES] with [SOLC_VERSION]
[SOLC_VERSION] [ELAPSED]
Compiler run successful!

"#]])
        .stderr_eq(warning.clone());
    cmd.forge_fuse().arg("lint").assert_success();

    prj.create_file(
        "lib/a/src/override/Version.sol",
        "// SPDX-License-Identifier: UNLICENSED\npragma solidity >=0.8.0; contract VersionA {} contract VersionX {}\n",
    );
    cmd.forge_fuse()
        .args([
            "build",
            "--force",
            "--no-lint",
            "--remappings",
            "lib/a/:shared/=lib/a/src/override/",
        ])
        .assert_success()
        .stderr_eq(warning.clone());
    cmd.forge_fuse()
        .args([
            "build",
            "--force",
            "--no-lint",
            "--remappings",
            "shared/unused/=lib/a/src/override/",
        ])
        .assert_success()
        .stderr_eq(warning);
}

#[forgetest]
fn nested_contextual_remapping_precedes_auto_detection(prj: _, cmd: _) {
    let a = prj.root().join("lib/a");
    let b = prj.root().join("lib/b");
    pretty_err(&a, fs::create_dir_all(a.join("src/pinned")));
    pretty_err(&a, fs::create_dir_all(a.join("lib/shared/src")));
    pretty_err(&b, fs::create_dir_all(b.join("src")));
    pretty_err(&b, fs::create_dir_all(b.join("lib/shared/src")));
    pretty_err(
        &a,
        fs::write(
            a.join("foundry.toml"),
            "[profile.default]\nremappings = [\"src/../src/:shared/=src/pinned/\"]\n",
        ),
    );
    pretty_err(
        &a,
        fs::write(
            a.join("src/A.sol"),
            "import {Selected} from \"shared/Version.sol\"; contract A is Selected {}\n",
        ),
    );
    pretty_err(&a, fs::write(a.join("src/pinned/Version.sol"), "contract Selected {}\n"));
    pretty_err(&a, fs::write(a.join("lib/shared/src/Version.sol"), "contract ShadowedA {}\n"));
    pretty_err(
        &b,
        fs::write(
            b.join("src/B.sol"),
            "import {VersionB} from \"shared/Version.sol\"; contract B is VersionB {}\n",
        ),
    );
    pretty_err(&b, fs::write(b.join("lib/shared/src/Version.sol"), "contract VersionB {}\n"));
    prj.add_source(
        "UsesDependencies.sol",
        "import {A} from \"a/A.sol\"; import {B} from \"b/B.sol\"; contract UsesDependencies is A, B {}\n",
    );

    cmd.arg("remappings").assert_success().stdout_eq(str![[r#"
lib/a/src/:shared/=lib/a/src/pinned/
lib/a/:shared/=lib/a/lib/shared/src/
lib/b/:shared/=lib/b/lib/shared/src/
a/=lib/a/src/
b/=lib/b/src/
shared/=lib/a/lib/shared/src/

"#]]);
    cmd.forge_fuse().arg("build").assert_success();
    cmd.forge_fuse().arg("lint").assert_success();
}

#[forgetest]
fn external_dependency_uses_contextual_remapping(prj: _, cmd: _) {
    let project = prj.root().join("utils");
    let dependency = prj.root().join("node_modules/dependency");
    let library = prj.root().join("node_modules/library/src");
    pretty_err(&project, fs::create_dir_all(project.join("src")));
    pretty_err(&dependency, fs::create_dir_all(dependency.join("src/internal")));
    pretty_err(&library, fs::create_dir_all(&library));
    pretty_err(
        &project,
        fs::write(
            project.join("foundry.toml"),
            r#"
[profile.default]
src = "src"
allow_paths = ["../"]
auto_detect_remappings = false
remappings = [
    "dependency/=../node_modules/dependency/src/",
    "../node_modules/dependency/:library/=../node_modules/library/src/",
    "library/=../node_modules/library/",
]
"#,
        ),
    );
    pretty_err(
        &project,
        fs::write(
            project.join("src/Root.sol"),
            r#"
// SPDX-License-Identifier: UNLICENSED
pragma solidity >=0.8.0;

import {Dep} from "dependency/Dep.sol";
import {RootLibrary} from "library/src/RootLibrary.sol";

contract Root is Dep, RootLibrary {}
"#,
        ),
    );
    pretty_err(
        &dependency,
        fs::write(
            dependency.join("src/Dep.sol"),
            r#"
// SPDX-License-Identifier: UNLICENSED
pragma solidity >=0.8.0;

import {Core} from "./internal/Core.sol";

contract Dep is Core {}
"#,
        ),
    );
    pretty_err(
        &dependency,
        fs::write(
            dependency.join("src/internal/Core.sol"),
            r#"
// SPDX-License-Identifier: UNLICENSED
pragma solidity >=0.8.0;

import {DependencyLibrary} from "library/DependencyLibrary.sol";

contract Core is DependencyLibrary {}
"#,
        ),
    );
    pretty_err(
        &library,
        fs::write(
            library.join("RootLibrary.sol"),
            "// SPDX-License-Identifier: UNLICENSED\npragma solidity >=0.8.0;\ncontract RootLibrary {}\n",
        ),
    );
    pretty_err(
        &library,
        fs::write(
            library.join("DependencyLibrary.sol"),
            "// SPDX-License-Identifier: UNLICENSED\npragma solidity >=0.8.0;\ncontract DependencyLibrary {}\n",
        ),
    );

    cmd.current_dir(project)
        .args(["build", "--no-lint"])
        .assert_success()
        .stderr_eq(ABSOLUTE_METADATA_PATH_WARNING);
}

#[forgetest]
fn cli_preserves_explicit_contextual_remapping_pair(prj: _, cmd: _) {
    let dependency = prj.paths().libraries[0].join("dep");
    pretty_err(&dependency, fs::create_dir_all(dependency.join("src")));
    pretty_err(&dependency, fs::create_dir_all(dependency.join("pkg/contracts")));
    prj.update_config(|config| {
        config.auto_detect_remappings = false;
        config.remappings =
            ["dep/=lib/dep/src/", "lib/dep/:pkg/=lib/dep/pkg/contracts/", "pkg/=lib/dep/pkg/"]
                .map(|remapping| Remapping::from_str(remapping).unwrap().into())
                .into();
    });
    pretty_err(
        &dependency,
        fs::write(
            dependency.join("src/Dep.sol"),
            "import {Other} from \"pkg/Other.sol\"; contract Dep is Other {}\n",
        ),
    );
    pretty_err(
        &dependency,
        fs::write(dependency.join("pkg/contracts/Other.sol"), "contract Other {}\n"),
    );
    prj.add_source(
        "UsesDep.sol",
        "import {Dep} from \"dep/Dep.sol\"; contract UsesDep is Dep {}\n",
    );

    cmd.args(["build", "--remappings", "pkg/sub/=src/local/"]).assert_success();

    // A generated candidate that normalizes to the explicit contextual mapping must not cause the
    // explicit mapping to be tagged as generated and removed by the CLI merge.
    pretty_err(&dependency, fs::write(dependency.join("foundry.toml"), "[profile.default]\n"));
    pretty_err(&dependency, fs::write(dependency.join("remappings.txt"), "pkg/=pkg/contracts/\n"));
    prj.update_config(|config| config.auto_detect_remappings = true);
    cmd.forge_fuse()
        .args(["build", "--force", "--remappings", "pkg/sub/=src/local/"])
        .assert_success();
}

#[forgetest]
fn root_remapping_precedes_nested_refinement(prj: _, cmd: _) {
    let outer = prj.paths().libraries[0].join("outer");
    let inner = outer.join("lib/inner");
    pretty_err(&outer, fs::create_dir_all(outer.join("src")));
    pretty_err(&inner, fs::create_dir_all(inner.join("contracts/sub")));
    pretty_err(prj.root(), fs::create_dir_all(prj.root().join("src/local")));
    prj.update_config(|config| {
        config.remappings = vec![Remapping::from_str("inner/sub/=src/local/").unwrap().into()];
    });
    pretty_err(&outer, fs::write(outer.join("foundry.toml"), "[profile.default]\n"));
    pretty_err(&outer, fs::write(outer.join("remappings.txt"), "inner/=lib/inner/contracts/\n"));
    pretty_err(&inner, fs::write(inner.join("Marker.sol"), "contract Marker {}\n"));
    pretty_err(&inner, fs::write(inner.join("contracts/I.sol"), "contract I {}\n"));
    pretty_err(
        prj.root(),
        fs::write(prj.root().join("src/local/Selected.sol"), "contract Selected {}\n"),
    );
    pretty_err(
        &inner,
        fs::write(inner.join("contracts/sub/Selected.sol"), "contract Shadowed {}\n"),
    );
    pretty_err(
        &outer,
        fs::write(
            outer.join("src/Outer.sol"),
            "import {I} from \"inner/I.sol\"; import {Selected} from \"inner/sub/Selected.sol\"; contract Outer is I, Selected {}\n",
        ),
    );
    prj.add_source(
        "UsesOuter.sol",
        "import {Outer} from \"outer/Outer.sol\"; import {Marker} from \"inner/Marker.sol\"; contract UsesOuter is Outer, Marker {}\n",
    );

    cmd.arg("build").assert_success();

    // CLI remappings are merged after dependency refinements are generated and must still retain
    // root precedence.
    prj.update_config(|config| config.remappings.clear());
    cmd.forge_fuse()
        .args(["build", "--force", "--remappings", "inner/sub/=src/local/"])
        .assert_success();
}

#[forgetest]
fn broad_project_remapping_suppresses_narrow_dependency_override(prj: _, cmd: _) {
    prj.update_config(|config| {
        config.remappings = vec![Remapping::from_str("pkg/=src/local/").unwrap().into()];
    });
    prj.add_source(
        "Root.sol",
        r#"
import {Selected} from "pkg/sub/Selected.sol";

contract Root is Selected {}
"#,
    );
    prj.add_source(
        "local/sub/Selected.sol",
        r#"
contract Selected {
    function selectedValue() public pure returns (uint256) {
        return 1;
    }
}
"#,
    );

    let dependency = prj.root().join("lib/dep1");
    pretty_err(dependency.join("src/decoy"), fs::create_dir_all(dependency.join("src/decoy")));
    let mut dependency_config = Config::load_with_root(&dependency).unwrap();
    dependency_config.remappings = vec![Remapping::from_str("pkg/sub/=src/decoy/").unwrap().into()];
    pretty_err(
        dependency.join("foundry.toml"),
        fs::write(dependency.join("foundry.toml"), dependency_config.to_string_pretty().unwrap()),
    );
    pretty_err(
        dependency.join("src/decoy/Selected.sol"),
        fs::write(
            dependency.join("src/decoy/Selected.sol"),
            r#"
contract DependencyDecoy {}
"#,
        ),
    );

    cmd.args(["remappings"]).assert_success().stdout_eq(str![[r#"
pkg/=src/local/
dep1/=lib/dep1/src/

"#]]);
    cmd.forge_fuse().args(["build"]).assert_success();
    // Solar prefers the longest matching prefix, so this fails if the dependency override leaks.
    cmd.forge_fuse().args(["lint"]).assert_success();
}

// Verifies the contract invariant: `forge remappings` and `forge remappings --pretty` emit
// identical stdout, even when remappings have contexts. The context prefix is part of the
// machine-readable value and must survive `--pretty` mode.
#[forgetest]
fn remappings_pretty_keeps_context_on_stdout(prj: _, cmd: _) {
    prj.update_config(|config| {
        config.auto_detect_remappings = false;
        config.remappings = vec![
            Remapping::from_str("@global/=lib/global/").unwrap().into(),
            Remapping::from_str("ctx-a:@scoped/=lib/a/").unwrap().into(),
            Remapping::from_str("ctx-b:@scoped/=lib/b/").unwrap().into(),
        ];
    });

    cmd.args(["remappings"]).assert_success().stdout_eq(str![[r#"
@global/=lib/global/
ctx-a:@scoped/=lib/a/
ctx-b:@scoped/=lib/b/

"#]]);

    cmd.forge_fuse()
        .args(["remappings", "--pretty"])
        .assert_success()
        .stdout_eq(str![[r#"
@global/=lib/global/
ctx-a:@scoped/=lib/a/
ctx-b:@scoped/=lib/b/

"#]])
        .stderr_eq(str![[r#"
Global:

Context: ctx-a

Context: ctx-b


"#]]);
}

// test to check that foundry.toml libs section updates on install
#[forgetest]
fn can_update_libs_section(prj: _, cmd: _) {
    cmd.git_init();

    // explicitly set gas_price
    prj.update_config(|config| config.libs = vec!["node_modules".into()]);

    cmd.args(["install", "foundry-rs/forge-std"]).assert_success().stdout_eq(str![""]).stderr_eq(
        str![[r#"
Installing forge-std in [..] (url: https://github.com/foundry-rs/forge-std, tag: None)
...
    Installed forge-std[..]

"#]],
    );

    let config = cmd.forge_fuse().config();
    // `lib` was added automatically
    let expected = vec![PathBuf::from("node_modules"), PathBuf::from("lib")];
    assert_eq!(config.libs, expected);

    // additional install don't edit `libs`
    cmd.forge_fuse()
        .args(["install", "dapphub/ds-test"])
        .assert_success()
        .stdout_eq(str![""])
        .stderr_eq(str![[r#"
Installing ds-test in [..] (url: https://github.com/dapphub/ds-test, tag: None)
...
    Installed ds-test

"#]]);

    let config = cmd.forge_fuse().config();
    assert_eq!(config.libs, expected);
}

// test to check that loading the config emits warnings on the root foundry.toml and
// is silent for any libs
#[forgetest]
fn config_emit_warnings(prj: _, cmd: _) {
    cmd.git_init();

    cmd.args(["install", "foundry-rs/forge-std"]).assert_success().stdout_eq(str![""]).stderr_eq(
        str![[r#"
Installing forge-std in [..] (url: https://github.com/foundry-rs/forge-std, tag: None)
...
    Installed forge-std[..]

"#]],
    );

    let faulty_toml = r"[default]
    src = 'src'
    out = 'out'
    libs = ['lib']";

    fs::write(prj.root().join("foundry.toml"), faulty_toml).unwrap();
    fs::write(prj.root().join("lib").join("forge-std").join("foundry.toml"), faulty_toml).unwrap();

    cmd.forge_fuse().args(["config"]).assert_success().stderr_eq(str![[r#"
Warning: Found unknown config section in foundry.toml: [default]
This notation for profiles has been deprecated and may result in the profile not being registered in future versions.
Please use [profile.default] instead or run `forge config --fix`.

"#]]);
}

#[forgetest_init]
fn can_skip_remappings_auto_detection(prj: _, cmd: _) {
    prj.initialize_default_contracts();
    // explicitly set remapping and libraries
    prj.update_config(|config| {
        config.remappings = vec![Remapping::from_str("remapping/=lib/remapping/").unwrap().into()];
        config.auto_detect_remappings = false;
    });

    let config = cmd.config();

    // only loads remappings from foundry.toml
    assert_eq!(config.remappings.len(), 1);
    assert_eq!("remapping/=lib/remapping/", config.remappings[0].to_string());
}

#[forgetest_init]
fn can_parse_default_fs_permissions(cmd: _) {
    let config = cmd.config();

    assert_eq!(config.fs_permissions.len(), 1);
    let permissions = config.fs_permissions.joined(Path::new("test"));
    let out_permission = permissions.find_permission(Path::new("test/out")).unwrap();
    assert_eq!(FsAccessPermission::Read, out_permission);
}

#[forgetest_init]
fn can_parse_custom_fs_permissions(prj: _, cmd: _) {
    prj.initialize_default_contracts();
    // explicitly set fs permissions
    prj.update_config(|config| {
        config.fs_permissions = FsPermissions::new(vec![
            PathPermission::read("./read"),
            PathPermission::write("./write"),
            PathPermission::read_write("./write/contracts"),
        ]);
    });

    let config = cmd.config();

    assert_eq!(config.fs_permissions.len(), 3);

    // check read permission
    let permission = config.fs_permissions.find_permission(Path::new("./read")).unwrap();
    assert_eq!(permission, FsAccessPermission::Read);
    // check nested write permission
    let permission =
        config.fs_permissions.find_permission(Path::new("./write/MyContract.sol")).unwrap();
    assert_eq!(permission, FsAccessPermission::Write);
    // check nested read-write permission
    let permission = config
        .fs_permissions
        .find_permission(Path::new("./write/contracts/MyContract.sol"))
        .unwrap();
    assert_eq!(permission, FsAccessPermission::ReadWrite);
    // check no permission
    let permission =
        config.fs_permissions.find_permission(Path::new("./bogus")).unwrap_or_default();
    assert_eq!(permission, FsAccessPermission::None);
}

#[cfg(not(target_os = "windows"))]
#[forgetest_init]
fn can_resolve_symlink_fs_permissions(prj: _, cmd: _) {
    prj.initialize_default_contracts();
    // write config in packages/files/config.json
    let config_path = prj.root().join("packages").join("files");
    fs::create_dir_all(&config_path).unwrap();
    fs::write(config_path.join("config.json"), "{ enabled: true }").unwrap();

    // symlink packages/files dir as links/
    std::os::unix::fs::symlink(
        Path::new("./packages/../packages/../packages/files"),
        prj.root().join("links"),
    )
    .unwrap();

    // write config, give read access to links/ symlink to packages/files/
    prj.update_config(|config| {
        config.fs_permissions =
            FsPermissions::new(vec![PathPermission::read(Path::new("./links/config.json"))]);
    });

    let config = cmd.config();
    let mut fs_permissions = config.fs_permissions;
    fs_permissions.join_all(prj.root());
    assert_eq!(fs_permissions.len(), 1);

    // read permission to file should be granted through symlink
    let permission = fs_permissions.find_permission(&config_path.join("config.json")).unwrap();
    assert_eq!(permission, FsAccessPermission::Read);

    std::os::unix::fs::symlink("links/config.json", prj.root().join("config-link")).unwrap();
    prj.add_test(
        "ReadLink.t.sol",
        r#"
import {Test} from "forge-std/Test.sol";

contract ReadLinkTest is Test {
    function testReadLink() public view {
        assertEq(vm.readLink("config-link"), "links/config.json");
        assertEq(vm.readLink(string.concat(vm.projectRoot(), "/config-link")), "links/config.json");
    }
}
"#,
    );
    cmd.args(["test", "--match-contract", "ReadLinkTest"]).assert_success().stdout_eq(str![[r#"
...
Ran 1 test for test/ReadLink.t.sol:ReadLinkTest
[PASS] testReadLink() ([GAS])
Suite result: ok. 1 passed; 0 failed; 0 skipped; [ELAPSED]
...
"#]]);
}

// tests if evm version is normalized for config output
#[forgetest]
fn normalize_config_evm_version(cmd: _) {
    let output = cmd
        .args(["config", "--use", "0.8.0", "--json"])
        .assert_success()
        .get_output()
        .stdout_lossy();
    let config: Config = serde_json::from_str(&output).unwrap();
    assert_eq!(config.evm_version, EvmVersion::Istanbul);

    // See <https://github.com/foundry-rs/foundry/issues/7014>
    let output = cmd
        .forge_fuse()
        .args(["config", "--use", "0.8.17", "--json"])
        .assert_success()
        .get_output()
        .stdout_lossy();
    let config: Config = serde_json::from_str(&output).unwrap();
    assert_eq!(config.evm_version, EvmVersion::London);

    let output = cmd
        .forge_fuse()
        .args(["config", "--use", "0.8.18", "--json"])
        .assert_success()
        .get_output()
        .stdout_lossy();
    let config: Config = serde_json::from_str(&output).unwrap();
    assert_eq!(config.evm_version, EvmVersion::Paris);

    let output = cmd
        .forge_fuse()
        .args(["config", "--use", "0.8.23", "--json"])
        .assert_success()
        .get_output()
        .stdout_lossy();
    let config: Config = serde_json::from_str(&output).unwrap();
    assert_eq!(config.evm_version, EvmVersion::Shanghai);

    let output = cmd
        .forge_fuse()
        .args(["config", "--use", "0.8.26", "--json"])
        .assert_success()
        .get_output()
        .stdout_lossy();
    let config: Config = serde_json::from_str(&output).unwrap();
    assert_eq!(config.evm_version, EvmVersion::Cancun);

    let output = cmd
        .forge_fuse()
        .args(["config", "--use", "0.8.35", "--evm-version", "amsterdam", "--json"])
        .assert_success()
        .get_output()
        .stdout_lossy();
    let config: Config = serde_json::from_str(&output).unwrap();
    assert_eq!(config.evm_version, EvmVersion::Osaka);

    let output = cmd
        .forge_fuse()
        .args(["config", "--use", "0.8.36", "--evm-version", "amsterdam", "--json"])
        .assert_success()
        .get_output()
        .stdout_lossy();
    let config: Config = serde_json::from_str(&output).unwrap();
    assert_eq!(config.evm_version, EvmVersion::Amsterdam);
}

// Tests that root paths are properly resolved even if submodule specifies remappings for them.
// See <https://github.com/foundry-rs/foundry/issues/3440>
#[forgetest_init]
fn test_submodule_root_path_remappings(prj: _, cmd: _) {
    prj.initialize_default_contracts();
    prj.add_script(
        "BaseScript.sol",
        r#"
import "forge-std/Script.sol";

contract BaseScript is Script {
}
   "#,
    );
    prj.add_script(
        "MyScript.sol",
        r#"
import "script/BaseScript.sol";

contract MyScript is BaseScript {
}
   "#,
    );

    let nested = prj.paths().libraries[0].join("another-dep");
    pretty_err(&nested, fs::create_dir_all(&nested));
    let mut lib_config = Config::load_with_root(&nested).unwrap();
    lib_config.remappings = vec![
        Remapping::from_str("test/=test/").unwrap().into(),
        Remapping::from_str("script/=script/").unwrap().into(),
    ];
    let lib_toml_file = nested.join("foundry.toml");
    pretty_err(&lib_toml_file, fs::write(&lib_toml_file, lib_config.to_string_pretty().unwrap()));
    cmd.forge_fuse().args(["build"]).assert_success();
}

// Tests that project remappings use config paths.
// For `src=src/contracts` config, remapping should be `src/contracts/ = src/contracts/`.
// For `src=src` config, remapping should be `src/ = src/`.
// <https://github.com/foundry-rs/foundry/issues/9454>
#[forgetest_init]
fn test_project_remappings(prj: _, cmd: _) {
    prj.initialize_default_contracts();
    prj.update_config(|config| {
        config.src = "src/contracts".into();
        config.remappings = vec![Remapping::from_str("contracts/=src/contracts/").unwrap().into()];
    });

    // Add Counter.sol in `src/contracts` project dir.
    let src_dir = &prj.root().join("src/contracts");
    pretty_err(src_dir, fs::create_dir_all(src_dir));
    pretty_err(
        src_dir.join("Counter.sol"),
        fs::write(src_dir.join("Counter.sol"), "contract Counter{}"),
    );
    prj.add_test(
        "CounterTest.sol",
        r#"
import "contracts/Counter.sol";

contract CounterTest {
}
   "#,
    );
    cmd.forge_fuse().args(["build"]).assert_success();
}

#[forgetest_init]
fn test_default_config(prj: _, cmd: _) {
    prj.write_config(Config::default());
    cmd.forge_fuse().args(["config"]).assert_success().stdout_eq(DEFAULT_CONFIG);

    cmd.forge_fuse().args(["config", "--json"]).assert_success().stdout_eq(str![[r#"
{
  "src": "src",
  "test": "test",
  "script": "script",
  "out": "out",
  "libs": [
    "lib"
  ],
  "remappings": [
    "forge-std/=lib/forge-std/src/"
  ],
  "auto_detect_remappings": true,
  "libraries": [],
  "cache": true,
  "cache_path": "cache",
  "dynamic_test_linking": true,
  "allow_linked_libraries": true,
  "snapshots": "snapshots",
  "gas_snapshot_check": false,
  "gas_snapshot_emit": true,
  "broadcast": "broadcast",
  "allow_paths": [],
  "include_paths": [],
  "skip": [],
  "force": false,
  "evm_version": "osaka",
  "hardfork": null,
  "gas_reports": [
    "*"
  ],
  "gas_reports_ignore": [],
  "gas_reports_include_tests": false,
  "solc": null,
  "auto_detect_solc": true,
  "offline": false,
  "optimizer": false,
  "optimizer_runs": 200,
  "optimizer_details": null,
  "model_checker": null,
  "verbosity": 0,
  "eth_rpc_url": null,
  "eth_rpc_accept_invalid_certs": false,
  "eth_rpc_no_proxy": false,
  "eth_rpc_jwt": null,
  "eth_rpc_timeout": null,
  "eth_rpc_headers": null,
  "eth_rpc_curl": false,
  "etherscan_api_key": null,
  "ignored_error_codes": [
    "license",
    "code-size",
    "init-code-size",
    "transient-storage",
    "transfer-deprecated",
    "natspec-memory-safe-assembly-deprecated",
    "code-size-amsterdam",
    "init-code-size-amsterdam"
  ],
  "ignored_error_codes_from": [],
  "ignored_warnings_from": [],
  "deny": "never",
  "match_test": null,
  "no_match_test": null,
  "match_contract": null,
  "no_match_contract": null,
  "match_path": null,
  "no_match_path": null,
  "no_match_coverage": null,
  "test_failures_file": "cache/test-failures",
  "mutation_dir": "cache/mutation",
  "threads": null,
  "show_progress": false,
  "fuzz": {
    "runs": 256,
    "run": null,
    "worker": null,
    "fail_on_revert": true,
    "max_test_rejects": 65536,
    "seed": null,
    "dictionary_weight": 40,
    "include_storage": true,
    "include_push_bytes": true,
    "include_view_values": false,
    "max_fuzz_dictionary_addresses": 15728640,
    "max_fuzz_dictionary_values": 9830400,
    "max_fuzz_dictionary_literals": 6553600,
    "gas_report_samples": 256,
    "corpus_dir": null,
    "frontier_dir": null,
    "frontier_limit": 256,
    "corpus_gzip": true,
    "corpus_min_mutations": 5,
    "corpus_min_size": 0,
    "show_edge_coverage": false,
    "evm_edge_coverage_collision_free": true,
    "evm_edge_coverage_include_call_depth": false,
    "sancov_edges": false,
    "sancov_trace_cmp": false,
    "instrumented_edges": false,
    "corpus_random_sequence_weight": 10,
    "payable_value_weight": 0,
    "mutation_weight_splice": 1,
    "mutation_weight_repeat": 1,
    "mutation_weight_interleave": 1,
    "mutation_weight_prefix": 1,
    "mutation_weight_suffix": 1,
    "mutation_weight_abi": 1,
    "mutation_weight_cmp": 1,
    "failure_persist_dir": "cache/fuzz",
    "show_logs": false,
    "timeout": null
  },
  "invariant": {
    "runs": 256,
    "depth": 500,
    "min_depth": 1,
    "depth_mode": "fixed",
    "workers": "auto",
    "fail_on_revert": false,
    "call_override": false,
    "dictionary_weight": 80,
    "include_storage": true,
    "include_push_bytes": true,
    "include_view_values": false,
    "max_fuzz_dictionary_addresses": 15728640,
    "max_fuzz_dictionary_values": 9830400,
    "max_fuzz_dictionary_literals": 6553600,
    "shrink_run_limit": 5000,
    "max_assume_rejects": 65536,
    "gas_report_samples": 256,
    "corpus_dir": null,
    "frontier_dir": null,
    "frontier_limit": 256,
    "corpus_gzip": true,
    "corpus_min_mutations": 5,
    "corpus_min_size": 0,
    "show_edge_coverage": false,
    "evm_edge_coverage_collision_free": true,
    "evm_edge_coverage_include_call_depth": false,
    "sancov_edges": false,
    "sancov_trace_cmp": false,
    "instrumented_edges": false,
    "corpus_random_sequence_weight": 10,
    "payable_value_weight": 15,
    "mutation_weight_splice": 1,
    "mutation_weight_repeat": 1,
    "mutation_weight_interleave": 1,
    "mutation_weight_prefix": 1,
    "mutation_weight_suffix": 1,
    "mutation_weight_abi": 1,
    "mutation_weight_cmp": 1,
    "failure_persist_dir": "cache/invariant",
    "show_metrics": true,
    "timeout": null,
    "show_solidity": false,
    "max_time_delay": null,
    "max_block_delay": null,
    "check_interval": 1,
    "call_gas_limit": null
  },
  "symbolic": {
    "enabled": false,
    "seed_corpus": false,
    "use_fuzz_corpus": false,
    "corpus_seed_limit": 32,
    "use_fuzz_frontiers": false,
    "check_invariant_frontiers": false,
    "live": false,
    "frontier_limit": 256,
    "solver": "z3",
    "timeout": 30,
    "max_depth": 10000,
    "max_paths": 1024,
    "invariant_depth": 10,
    "exploration_order": "bfs",
    "max_solver_queries": 10000,
    "default_dynamic_length": 2,
    "max_dynamic_length": 256,
    "array_lengths": [],
    "max_calldata_bytes": 4096,
    "symbolic_call_targets": false,
    "dump_smt": false,
    "storage_layout": "solidity"
  },
  "coverage": {
    "report": [
      "summary"
    ],
    "lcov_version": "1.0.0",
    "ir_minimum": false,
    "keep_optimizer": false,
    "report_file": null,
    "include_libs": false,
    "exclude_tests": false,
    "skip_files": []
  },
  "mutation": {
    "include_operators": [],
    "exclude_operators": [],
    "timeout": null,
    "optimizer_runs": null,
    "via_ir": null
  },
  "tracing": {
    "verbosity": 0,
    "disable_labels": false,
    "compact_labels": false,
    "decode_internal": false,
    "external_identification_timeout": 5
  },
  "ffi": false,
  "live_logs": false,
  "allow_internal_expect_revert": false,
  "always_use_create_2_factory": false,
  "eip1559_fee_estimate": "market",
  "prompt_timeout": 120,
  "sender": "0x1804c8ab1f12e6bbf3894d4083f33e07309d1f38",
  "tx_origin": "0x1804c8ab1f12e6bbf3894d4083f33e07309d1f38",
  "initial_balance": "0xffffffffffffffffffffffff",
  "block_number": 1,
  "fork_block_number": null,
  "fork_state_by_number": false,
  "chain_id": null,
  "gas_limit": 1073741824,
  "code_size_limit": null,
  "gas_price": null,
  "block_base_fee_per_gas": 0,
  "block_coinbase": "0x0000000000000000000000000000000000000000",
  "block_timestamp": 1,
  "block_difficulty": 0,
  "block_prevrandao": "0x0000000000000000000000000000000000000000000000000000000000000000",
  "block_gas_limit": null,
  "memory_limit": 134217728,
  "extra_output": [],
  "extra_output_files": [],
  "names": false,
  "sizes": false,
  "via_ir": false,
  "via_ssa_cfg": false,
  "experimental": false,
  "ast": false,
  "rpc_storage_caching": {
    "chains": "all",
    "endpoints": "all"
  },
  "no_storage_caching": false,
  "no_fork_bal": false,
  "fork_prefetch": false,
  "no_rpc_rate_limit": false,
  "use_literal_content": false,
  "bytecode_hash": "ipfs",
  "cbor_metadata": true,
  "revert_strings": null,
  "sparse_mode": false,
  "build_info": false,
  "build_info_path": null,
  "fmt": {
    "line_length": 120,
    "tab_width": 4,
    "style": "space",
    "bracket_spacing": false,
    "int_types": "long",
    "multiline_func_header": "attributes_first",
    "quote_style": "double",
    "number_underscore": "preserve",
    "hex_underscore": "remove",
    "single_line_statement_blocks": "preserve",
    "override_spacing": false,
    "wrap_comments": false,
    "docs_style": "preserve",
    "ignore": [],
    "contract_new_lines": false,
    "sort_imports": false,
    "namespace_import_style": "prefer_plain",
    "pow_no_space": false,
    "prefer_compact": "all",
    "single_line_imports": false
  },
  "lint": {
    "severity": [
      "high",
      "medium",
      "low"
    ],
    "exclude_lints": [],
    "ignore": [],
    "lint_on_build": true,
    "lint_specific": {
      "mixed_case_exceptions": [
        "ERC",
        "URI",
        "ID",
        "URL",
        "API",
        "JSON",
        "XML",
        "HTML",
        "HTTP",
        "HTTPS"
      ],
      "multi_contract_file_exceptions": []
    }
  },
  "doc": {
    "out": "docs",
    "title": "",
    "book": "book.toml",
    "homepage": "README.md",
    "ignore": []
  },
  "bind_json": {
    "out": "utils/JsonBindings.sol",
    "include": [],
    "exclude": []
  },
  "fs_permissions": [
    {
      "access": "read",
      "path": "out"
    }
  ],
  "isolate": true,
  "disable_block_gas_limit": false,
  "enable_tx_gas_limit": false,
  "unchecked_cheatcode_artifacts": false,
  "decode_external_storage": false,
  "create2_library_salt": "0x0000000000000000000000000000000000000000000000000000000000000000",
  "create2_deployer": "0x4e59b44847b379578588920ca78fbf26c0b4956c",
  "vyper": {},
  "dependencies": null,
  "soldeer": null,
  "assertions_revert": true,
  "legacy_assertions": false,
  "network": null,
  "celo": false,
  "bypass_prevrandao": false,
  "transaction_timeout": 120,
  "additional_compiler_profiles": [],
  "compilation_restrictions": [],
  "script_execution_protection": true
}

"#]]);
}

#[forgetest_init]
fn test_optimizer_config(prj: _, cmd: _) {
    prj.initialize_default_contracts();
    // Default settings: optimizer disabled, optimizer runs 200.
    cmd.forge_fuse().args(["config"]).assert_success().stdout_eq(str![[r#"
...
optimizer = false
optimizer_runs = 200
...

"#]]);

    // Optimizer set to true: optimizer runs set to default value of 200.
    prj.update_config(|config| config.optimizer = Some(true));
    cmd.forge_fuse().args(["config"]).assert_success().stdout_eq(str![[r#"
...
optimizer = true
optimizer_runs = 200
...

"#]]);

    // Optimizer runs set to 0: optimizer should be disabled, runs set to 0.
    prj.update_config(|config| {
        config.optimizer = None;
        config.optimizer_runs = Some(0);
    });
    cmd.forge_fuse().args(["config"]).assert_success().stdout_eq(str![[r#"
...
optimizer = false
optimizer_runs = 0
...

"#]]);

    // Optimizer runs set to 500: optimizer should be enabled, runs set to 500.
    prj.update_config(|config| {
        config.optimizer = None;
        config.optimizer_runs = Some(500);
    });
    cmd.forge_fuse().args(["config"]).assert_success().stdout_eq(str![[r#"
...
optimizer = true
optimizer_runs = 500
...

"#]]);

    // Optimizer disabled and runs set to 500: optimizer should be disabled, runs set to 500.
    prj.update_config(|config| {
        config.optimizer = Some(false);
        config.optimizer_runs = Some(500);
    });
    cmd.forge_fuse().args(["config"]).assert_success().stdout_eq(str![[r#"
...
optimizer = false
optimizer_runs = 500
...

"#]]);

    // Optimizer enabled and runs set to 0: optimizer should be enabled, runs set to 0.
    prj.update_config(|config| {
        config.optimizer = Some(true);
        config.optimizer_runs = Some(0);
    });
    cmd.forge_fuse().args(["config"]).assert_success().stdout_eq(str![[r#"
...
optimizer = true
optimizer_runs = 0
...

"#]]);
}

#[forgetest_init]
fn test_gas_snapshot_check_config(prj: _, cmd: _) {
    prj.initialize_default_contracts();
    // Default settings: gas_snapshot_check disabled.
    cmd.forge_fuse().args(["config"]).assert_success().stdout_eq(str![[r#"
...
gas_snapshot_check = false
...

"#]]);

    prj.insert_ds_test();

    prj.add_source(
        "Flare.sol",
        r#"
contract Flare {
    bytes32[] public data;

    function run(uint256 n_) public {
        for (uint256 i = 0; i < n_; i++) {
            data.push(keccak256(abi.encodePacked(i)));
        }
    }
}
    "#,
    );

    let test_contract = |n: u32| {
        format!(
            r#"
import "./test.sol";
import "./Flare.sol";

interface Vm {{
    function startSnapshotGas(string memory name) external;
    function stopSnapshotGas() external returns (uint256);
}}

contract GasSnapshotCheckTest is DSTest {{
    Vm constant vm = Vm(HEVM_ADDRESS);

    Flare public flare;

    function setUp() public {{
        flare = new Flare();
    }}

    function testSnapshotGasSectionExternal() public {{
        vm.startSnapshotGas("testAssertGasExternal");
        flare.run({n});
        vm.stopSnapshotGas();
    }}
}}
        "#
        )
    };

    // Assert that gas_snapshot_check is disabled by default.
    prj.add_source("GasSnapshotCheckTest.sol", &test_contract(1));
    cmd.forge_fuse().args(["test"]).assert_success().stdout_eq(str![[r#"
...
Ran 1 test for src/GasSnapshotCheckTest.sol:GasSnapshotCheckTest
[PASS] testSnapshotGasSectionExternal() ([GAS])
Suite result: ok. 1 passed; 0 failed; 0 skipped; [ELAPSED]
...
"#]]);

    // Enable gas_snapshot_check.
    prj.update_config(|config| config.gas_snapshot_check = true);
    cmd.forge_fuse().args(["config"]).assert_success().stdout_eq(str![[r#"
...
gas_snapshot_check = true
...

"#]]);

    // Replace the test contract with a new one that will fail the gas snapshot check.
    prj.add_source("GasSnapshotCheckTest.sol", &test_contract(2));
    cmd.forge_fuse().args(["test"]).assert_failure().stderr_eq(str![[r#"
...
[GasSnapshotCheckTest] Failed to match snapshots:
- [testAssertGasExternal] [..] → [..]

Error: Snapshots differ from previous run
...
"#]]);

    let snapshot_path = prj.root().join("snapshots/GasSnapshotCheckTest.json");
    let previous_snapshot = fs::read(&snapshot_path).unwrap();
    for format in ["--json", "--junit"] {
        cmd.forge_fuse()
            .args(["test", format, "--gas-snapshot-check=true"])
            .assert_failure()
            .stderr_eq(str![[r#"
...
[GasSnapshotCheckTest] Failed to match snapshots:
- [testAssertGasExternal] [..] → [..]

Error: Snapshots differ from previous run
...
"#]]);
        assert_eq!(fs::read(&snapshot_path).unwrap(), previous_snapshot);
    }

    // Disable gas_snapshot_check, assert that running the test will pass.
    prj.update_config(|config| config.gas_snapshot_check = false);
    cmd.forge_fuse().args(["test"]).assert_success().stdout_eq(str![[r#"
...
Ran 1 test for src/GasSnapshotCheckTest.sol:GasSnapshotCheckTest
[PASS] testSnapshotGasSectionExternal() ([GAS])
Suite result: ok. 1 passed; 0 failed; 0 skipped; [ELAPSED]
...
"#]]);

    // Re-enable gas_snapshot_check
    // Assert that the new value has been stored from the previous run and re-run the test.
    prj.update_config(|config| config.gas_snapshot_check = true);
    cmd.forge_fuse().args(["test"]).assert_success().stdout_eq(str![[r#"
...
Ran 1 test for src/GasSnapshotCheckTest.sol:GasSnapshotCheckTest
[PASS] testSnapshotGasSectionExternal() ([GAS])
Suite result: ok. 1 passed; 0 failed; 0 skipped; [ELAPSED]
...
"#]]);

    // Replace the test contract with a new one that will fail the gas_snapshot_check.
    prj.add_source("GasSnapshotCheckTest.sol", &test_contract(3));
    cmd.forge_fuse().args(["test"]).assert_failure().stderr_eq(str![[r#"
...
[GasSnapshotCheckTest] Failed to match snapshots:
- [testAssertGasExternal] [..] → [..]

Error: Snapshots differ from previous run
...
"#]]);

    // Test that `--gas-snapshot-check=false` flag can be used to disable the gas_snapshot_check.
    cmd.forge_fuse().args(["test", "--gas-snapshot-check=false"]).assert_success().stdout_eq(str![
        [r#"
...
Ran 1 test for src/GasSnapshotCheckTest.sol:GasSnapshotCheckTest
[PASS] testSnapshotGasSectionExternal() ([GAS])
Suite result: ok. 1 passed; 0 failed; 0 skipped; [ELAPSED]
...
"#]
    ]);

    // Disable gas_snapshot_check in the config file.
    // Enable using `FORGE_SNAPSHOT_CHECK` environment variable.
    // Assert that this will override the config file value.
    prj.update_config(|config| config.gas_snapshot_check = false);
    prj.add_source("GasSnapshotCheckTest.sol", &test_contract(4));
    cmd.forge_fuse();
    cmd.env("FORGE_SNAPSHOT_CHECK", "true");
    cmd.args(["test"]).assert_failure().stderr_eq(str![[r#"
...
[GasSnapshotCheckTest] Failed to match snapshots:
- [testAssertGasExternal] [..] → [..]

Error: Snapshots differ from previous run
...
"#]]);

    // Assert that `--gas-snapshot-check=true` flag can be used to enable the gas_snapshot_check
    // even when `FORGE_SNAPSHOT_CHECK` is set to false in the environment variable.
    cmd.forge_fuse();
    cmd.env("FORGE_SNAPSHOT_CHECK", "false");
    cmd.args(["test", "--gas-snapshot-check=true"]).assert_failure().stderr_eq(str![[r#"
...
[GasSnapshotCheckTest] Failed to match snapshots:
- [testAssertGasExternal] [..] → [..]

Error: Snapshots differ from previous run
...
"#]]);

    // Finally assert that `--gas-snapshot-check=false` flag can be used to disable the
    // gas_snapshot_check even when `FORGE_SNAPSHOT_CHECK` is set to true
    cmd.forge_fuse();
    cmd.env("FORGE_SNAPSHOT_CHECK", "true");
    cmd.args(["test", "--gas-snapshot-check=false"]).assert_success().stdout_eq(str![[r#"
...
Ran 1 test for src/GasSnapshotCheckTest.sol:GasSnapshotCheckTest
[PASS] testSnapshotGasSectionExternal() ([GAS])
Suite result: ok. 1 passed; 0 failed; 0 skipped; [ELAPSED]
...
"#]]);
}

#[forgetest_init]
fn test_gas_snapshot_emit_config(prj: _, cmd: _) {
    prj.initialize_default_contracts();
    // Default settings: gas_snapshot_emit enabled.
    cmd.forge_fuse().args(["config"]).assert_success().stdout_eq(str![[r#"
...
gas_snapshot_emit = true
...
"#]]);

    prj.insert_ds_test();

    prj.add_source(
        "GasSnapshotEmitTest.sol",
        r#"
import "./test.sol";

interface Vm {
    function startSnapshotGas(string memory name) external;
    function stopSnapshotGas() external returns (uint256);
}

contract GasSnapshotEmitTest is DSTest {
    Vm constant vm = Vm(HEVM_ADDRESS);

    function testSnapshotGasSection() public {
        vm.startSnapshotGas("testSection");
        int n = 1;
        vm.stopSnapshotGas();
    }
}
    "#,
    );

    // Assert that gas_snapshot_emit is enabled by default.
    cmd.forge_fuse().args(["test"]).assert_success();
    // Assert that snapshots were emitted to disk.
    assert!(prj.root().join("snapshots/GasSnapshotEmitTest.json").exists());

    let snapshot_path = prj.root().join("snapshots/GasSnapshotEmitTest.json");
    let expected_snapshot = fs::read(&snapshot_path).unwrap();

    // Remove the snapshot file.
    fs::remove_file(prj.root().join("snapshots/GasSnapshotEmitTest.json")).unwrap();

    for format in ["--json", "--junit"] {
        cmd.forge_fuse().args(["test", format, "--gas-snapshot-emit=true"]).assert_success();
        assert_eq!(fs::read(&snapshot_path).unwrap(), expected_snapshot);
        fs::remove_file(&snapshot_path).unwrap();
    }

    // Test that `--gas-snapshot-emit=false` flag can be used to disable writing snapshots.
    cmd.forge_fuse().args(["test", "--gas-snapshot-emit=false"]).assert_success();
    // Assert that snapshots were not emitted to disk.
    assert!(!prj.root().join("snapshots/GasSnapshotEmitTest.json").exists());

    // Test that environment variable `FORGE_SNAPSHOT_EMIT` can be used to disable writing
    // snapshots.
    cmd.forge_fuse();
    cmd.env("FORGE_SNAPSHOT_EMIT", "false");
    cmd.args(["test"]).assert_success();
    // Assert that snapshots were not emitted to disk.
    assert!(!prj.root().join("snapshots/GasSnapshotEmitTest.json").exists());

    // Test that `--gas-snapshot-emit=true` flag can be used to enable writing snapshots, even when
    // `FORGE_SNAPSHOT_EMIT` is set to false.
    cmd.forge_fuse();
    cmd.env("FORGE_SNAPSHOT_EMIT", "false");
    cmd.args(["test", "--gas-snapshot-emit=true"]).assert_success();
    // Assert that snapshots were emitted to disk.
    assert!(prj.root().join("snapshots/GasSnapshotEmitTest.json").exists());

    // Remove the snapshot file.
    fs::remove_file(prj.root().join("snapshots/GasSnapshotEmitTest.json")).unwrap();

    // Disable gas_snapshot_emit in the config file.
    prj.update_config(|config| config.gas_snapshot_emit = false);
    cmd.forge_fuse().args(["config"]).assert_success();

    // Test that snapshots are not emitted to disk, when disabled by config.
    cmd.forge_fuse().args(["test"]).assert_success();
    // Assert that snapshots were not emitted to disk.
    assert!(!prj.root().join("snapshots/GasSnapshotEmitTest.json").exists());

    // Test that `--gas-snapshot-emit=true` flag can be used to enable writing snapshots, when
    // disabled by config.
    cmd.forge_fuse();
    cmd.args(["test", "--gas-snapshot-emit=true"]).assert_success();
    // Assert that snapshots were emitted to disk.
    assert!(prj.root().join("snapshots/GasSnapshotEmitTest.json").exists());

    // Remove the snapshot file.
    fs::remove_file(prj.root().join("snapshots/GasSnapshotEmitTest.json")).unwrap();

    // Test that environment variable `FORGE_SNAPSHOT_EMIT` can be used to enable writing snapshots.
    cmd.forge_fuse();
    cmd.env("FORGE_SNAPSHOT_EMIT", "true");
    cmd.args(["test"]).assert_success();
    // Assert that snapshots were emitted to disk.
    assert!(prj.root().join("snapshots/GasSnapshotEmitTest.json").exists());

    // Remove the snapshot file.
    fs::remove_file(prj.root().join("snapshots/GasSnapshotEmitTest.json")).unwrap();

    // Test that `--gas-snapshot-emit=false` flag can be used to disable writing snapshots,
    // even when `FORGE_SNAPSHOT_EMIT` is set to true.
    cmd.forge_fuse().args(["test", "--gas-snapshot-emit=false"]).assert_success();

    // Assert that snapshots were not emitted to disk.
    assert!(!prj.root().join("snapshots/GasSnapshotEmitTest.json").exists());
}

// Snapshot groups shared by several test contracts must be checked against the file on disk
// before any suite rewrites it.
#[forgetest]
fn test_gas_snapshot_check_shared_group(prj: _, cmd: _) {
    prj.insert_ds_test();

    let test_contract = |name: &str, value: u32| {
        format!(
            r#"
import "./test.sol";

interface Vm {{
    function snapshotValue(string calldata group, string calldata name, uint256 value) external;
}}

contract {name} is DSTest {{
    Vm constant vm = Vm(HEVM_ADDRESS);

    function testSnapshotValue() public {{
        vm.snapshotValue("nested/Shared", "{name}", {value});
        vm.snapshotValue("other/Shared", "value", 2);
        vm.snapshotValue("nested/Shared.v1", "value", 3);
    }}
}}
"#
        )
    };

    prj.add_source("AlphaTest.sol", &test_contract("AlphaTest", 1));
    prj.add_source("BetaTest.sol", &test_contract("BetaTest", 1));
    cmd.args(["test", "-j1"]).assert_success();

    let snapshot_path = prj.root().join("snapshots/nested/Shared.json");
    assert_data_eq!(
        fs::read_to_string(&snapshot_path).unwrap(),
        str![[r#"{
  "AlphaTest": "1",
  "BetaTest": "1"
}"#]]
    );
    assert_data_eq!(
        fs::read_to_string(prj.root().join("snapshots/other/Shared.json")).unwrap(),
        str![[r#"{
  "value": "2"
}"#]]
    );
    assert_data_eq!(
        fs::read_to_string(prj.root().join("snapshots/nested/Shared.v1.json")).unwrap(),
        str![[r#"{
  "value": "3"
}"#]]
    );
    let previous_snapshot = fs::read(&snapshot_path).unwrap();

    cmd.forge_fuse()
        .args(["test", "-j1", "--gas-snapshot-check=true", "--gas-snapshot-emit=false"])
        .assert_success();

    // With a single thread `AlphaTest` finishes first, so the changed value is only seen after
    // another suite already contributed to the same group.
    prj.add_source("BetaTest.sol", &test_contract("BetaTest", 2));
    cmd.forge_fuse()
        .args(["test", "-j1", "--gas-snapshot-check=true"])
        .assert_failure()
        .stdout_eq(str![[r#"
[COMPILING_FILES] with [SOLC_VERSION]
[SOLC_VERSION] [ELAPSED]
Compiler run successful!

Ran 1 test for src/AlphaTest.sol:AlphaTest
[PASS] testSnapshotValue() ([GAS])
Suite result: ok. 1 passed; 0 failed; 0 skipped; [ELAPSED]

Ran 1 test for src/BetaTest.sol:BetaTest
[PASS] testSnapshotValue() ([GAS])
Suite result: ok. 1 passed; 0 failed; 0 skipped; [ELAPSED]

"#]])
        .stderr_eq(str![[r#"

[nested/Shared] Failed to match snapshots:
- [BetaTest] 1 → 2

Error: Snapshots differ from previous run

"#]]);
    assert_eq!(fs::read(&snapshot_path).unwrap(), previous_snapshot);
}

#[forgetest]
fn test_gas_snapshot_filtered_run(prj: _, cmd: _) {
    prj.insert_utils();
    prj.add_test(
        "unit/Core.t.sol",
        r#"
import {Test} from "test/utils/Test.sol";

contract Core is Test {
    function testDeposit() public {
        vm.setEnv("FOUNDRY_SKIP", "");
        vm.snapshotValue("Core", "deposit", 2);
    }
}
"#,
    );
    prj.add_test(
        "Withdraw.t.sol",
        r#"
import {Test} from "./utils/Test.sol";

contract Withdraw is Test {
    function testWithdraw() public { vm.snapshotValue("Core", "withdraw", 3); }
}
"#,
    );
    let path = prj.root().join("snapshots/Core.json");
    #[cfg(unix)]
    {
        let unit = prj.root().join("test/unit");
        fs::rename(&unit, prj.root().join("shared-unit")).unwrap();
        symlink("../shared-unit", unit).unwrap();
    }
    prj.create_file(
        "fast.toml",
        r#"[profile.inherited]
skip = ["Withdraw.t.sol"]"#,
    );
    prj.create_file(
        Config::FILE_NAME,
        &format!(
            r#"
[profile.default]
solc = "{SOLC_VERSION}"
skip = ["Unused.t.sol"]

[profile.inherited]
extends = "fast.toml"

[profile.unit]
test = "test/unit"

[profile.full]
"#
        ),
    );
    for (args, env) in [
        (["--skip", "Withdraw.t.sol"].as_slice(), None),
        (&["--profile", "inherited"], None),
        (&[], Some(("FOUNDRY_SKIP", r#"["Withdraw.t.sol"]"#))),
        (&["--profile", "unit"], None),
        (&[], Some(("FOUNDRY_TEST", "test/unit"))),
        (&[], Some(("DAPP_TEST", "test/unit"))),
        (&[], Some(("DAPP_TEST_TEST", "test/unit"))),
    ] {
        prj.create_file("snapshots/Core.json", r#"{"deposit":"1","withdraw":"1","removed":"1"}"#);
        let cmd = cmd.forge_fuse().arg("test").args(args);
        if let Some((key, value)) = env {
            cmd.env(key, value);
        }
        cmd.assert_success();
        assert_data_eq!(
            fs::read_to_string(&path).unwrap(),
            str![[r#"{
  "deposit": "2",
  "removed": "1",
  "withdraw": "1"
}"#]]
        );
    }
    cmd.forge_fuse()
        .args(["test", "--gas-snapshot-check=true", "--gas-snapshot-emit=false"])
        .assert_failure()
        .stderr_eq(str![[r#"

[Core] Failed to match snapshots:
- [withdraw] 1 → 3

Error: Snapshots differ from previous run

"#]]);

    // Project-wide exclusions still allow a full run to prune stale entries.
    cmd.forge_fuse().args(["test", "--profile", "full"]).assert_success();
    assert_data_eq!(
        fs::read_to_string(path).unwrap(),
        str![[r#"{
  "deposit": "2",
  "withdraw": "3"
}"#]]
    );
}

#[forgetest]
fn test_gas_snapshot_sibling_test_dirs(prj: _, cmd: _) {
    prj.insert_utils();
    for suite in ["unit", "integration"] {
        prj.add_test(
            &format!("{suite}/Core.t.sol"),
            &format!(
                r#"
import {{Test}} from "test/utils/Test.sol";

contract Core is Test {{
    function testSnapshot() public {{ vm.snapshotValue("Core", "{suite}", 1); }}
}}
"#
            ),
        );
    }
    prj.create_file(
        Config::FILE_NAME,
        &format!(
            r#"[profile.default]
solc = "{SOLC_VERSION}"
test = "test/unit"

[profile.integration]
test = "test/integration"
"#
        ),
    );
    cmd.args(["test"]).assert_success();
    cmd.forge_fuse().args(["test", "--profile", "integration"]).assert_success();
    assert_data_eq!(
        fs::read_to_string(prj.root().join("snapshots/Core.json")).unwrap(),
        str![[r#"{
  "integration": "1",
  "unit": "1"
}"#]]
    );
}

#[forgetest]
fn test_gas_snapshot_check_across_networks(prj: _, cmd: _) {
    let source = r#"
interface Vm {
    function snapshotValue(string calldata group, string calldata name, uint256 value) external;
}

contract SnapshotTest {
    Vm constant vm = Vm(address(uint160(uint256(keccak256("hevm cheat code")))));

    function testEth() public {
        vm.snapshotValue("Shared", "eth", 1);
    }

    /// forge-config: default.networks.network = "tempo"
    function testTempo() public {
        vm.snapshotValue("Shared", "tempo", 2);
    }
}
"#;
    prj.update_config(|config| config.snapshots = "artifacts/../snapshots".into());
    prj.add_test("Snapshot.t.sol", source);
    cmd.args(["test"]).assert_success();

    let path = prj.root().join("snapshots/Shared.json");
    let baseline = fs::read_to_string(&path).unwrap();
    assert_data_eq!(
        baseline.as_str(),
        str![[r#"{
  "eth": "1",
  "tempo": "2"
}"#]]
    );

    // A change in the first pass must also fail if the later pass records the old value.
    for original in [r#""tempo", 2"#, r#""eth", 1"#] {
        prj.add_test("Snapshot.t.sol", &source.replace(original, r#""tempo", 3"#));
        for format in [None, Some("--json"), Some("--junit")] {
            cmd.forge_fuse()
                .args(["test", "--gas-snapshot-check=true"])
                .args(format)
                .assert_failure()
                .stderr_eq(str![[r#"

[Shared] Failed to match snapshots:
- [tempo] 2 → 3

Error: Snapshots differ from previous run

"#]]);
            assert_eq!(fs::read_to_string(&path).unwrap(), baseline);
        }
    }

    // Both passes record the same new key before a baseline exists.
    fs::remove_file(&path).unwrap();
    let shared_key = source.replace(r#""eth", 1"#, r#""tempo", 1"#);
    prj.add_test("Snapshot.t.sol", &shared_key);
    cmd.forge_fuse()
        .args(["test", "--gas-snapshot-check=true", "--gas-snapshot-emit=false"])
        .assert_success();
    assert!(!path.exists());

    // A later spelling in the Tempo pass must not hide its first value from Ethereum.
    let two_spellings = shared_key.replace(
        r#"vm.snapshotValue("Shared", "tempo", 2);"#,
        r#"vm.snapshotValue("Shared", "tempo", 2); vm.snapshotValue("shared", "tempo", 1);"#,
    );
    for source in [&shared_key, &two_spellings] {
        prj.add_test("Snapshot.t.sol", source);
        cmd.forge_fuse().args(["test", "--gas-snapshot-check=true"]).assert_failure().stderr_eq(
            str![[r#"
Error: conflicting gas snapshot [Shared][tempo] across networks: 1 and 2

"#]],
        );
        assert!(!path.exists());
    }

    prj.add_test("Snapshot.t.sol", &shared_key.replace(r#""tempo", 2"#, r#""tempo", 1"#));
    cmd.forge_fuse().args(["test", "--gas-snapshot-check=true"]).assert_success();

    fs::remove_file(&path).unwrap();

    // Links can make unrelated spellings share the same destination.
    let dir = path.parent().unwrap();
    fs::write(dir.join("Pool.json"), "{}").unwrap();
    fs::hard_link(dir.join("Pool.json"), dir.join("Linked.json")).unwrap();
    #[cfg(unix)]
    {
        fs::create_dir(dir.join("core")).unwrap();
        symlink("core", dir.join("alias")).unwrap();
        symlink("../new/Initial.json", dir.join("core/Current.json")).unwrap();
        symlink("new", dir.join("stable")).unwrap();
        symlink("../stable", dir.join("core/latest")).unwrap();
        for (first, second) in [
            ("core/Current", "new/Initial"),
            ("new/Initial", "stable/Initial"),
            ("stable/Initial", "new/Initial"),
            ("core/latest/Initial", "new/Initial"),
            ("core/Current", "core/latest/Initial"),
        ] {
            let different_keys = source.replacen("Shared", first, 1).replace("Shared", second);
            prj.add_test("Snapshot.t.sol", &different_keys.replace(r#""eth", 1"#, r#""tempo", 1"#));
            cmd.forge_fuse()
                .args(["test", "--gas-snapshot-check=true"])
                .assert_failure()
                .stderr_eq(format!(
                    "Error: conflicting gas snapshot [{first}][tempo] across networks: 1 and 2\n"
                ));
            assert!(!dir.join("new").exists());

            prj.add_test("Snapshot.t.sol", &different_keys);
            cmd.forge_fuse().args(["test", "--gas-snapshot-check=true"]).assert_success();
            assert_eq!(fs::read_to_string(dir.join("new/Initial.json")).unwrap(), baseline);
            fs::remove_dir_all(dir.join("new")).unwrap();
        }

        let external = prj.root().join("external-snapshots");
        symlink(&external, dir.join("external")).unwrap();
        prj.add_test("Snapshot.t.sol", &source.replace("Shared", "external/Pool"));
        cmd.forge_fuse().args(["test", "--gas-snapshot-check=true"]).assert_failure();
        assert!(!external.exists());
    }
    #[cfg(target_os = "macos")]
    {
        // Inherited ACLs can restrict probe creation or cleanup while allowing the snapshot write.
        for (permission, name) in [
            ("list", "Shared"),
            ("add_file", "Shared"),
            ("add_subdirectory", "nested/Shared"),
            ("delete_child", "Shared"),
            ("delete", "Shared"),
        ] {
            let dropbox = dir.join(permission);
            fs::create_dir(&dropbox).unwrap();
            let acl = format!("everyone deny {permission},directory_inherit,only_inherit");
            assert!(
                std::process::Command::new("chmod")
                    .args(["+a", &acl])
                    .arg(&dropbox)
                    .status()
                    .unwrap()
                    .success()
            );
            let group = format!("{permission}/{name}");
            prj.add_test("Snapshot.t.sol", &source.replace("Shared", &group));
            cmd.forge_fuse().arg("test").assert_success();
            assert_eq!(fs::read_to_string(dir.join(format!("{group}.json"))).unwrap(), baseline);
            assert_eq!(fs::read_dir(&dropbox).unwrap().count(), 1);
        }

        // Leave enough room for the snapshot itself at PATH_MAX, including its terminator.
        let mut parent = dir.to_path_buf();
        while 1023 - parent.as_os_str().len() > 255 {
            parent.push("p".repeat(200));
        }
        let group = parent.join("g".repeat(1023 - parent.as_os_str().len() - "/.json".len()));
        let group = group.strip_prefix(dir).unwrap().to_str().unwrap();
        prj.add_test("Snapshot.t.sol", &source.replace("Shared", group));
        cmd.forge_fuse().args(["test", "--gas-snapshot-check=false"]).assert_success();
        assert_eq!(fs::read_to_string(dir.join(format!("{group}.json"))).unwrap(), baseline);

        // A link's short target fits here even when a four-character probe name would not.
        let target = dir.join(group).join("p/x");
        fs::create_dir_all(target.parent().unwrap()).unwrap();
        symlink(target.strip_prefix(dir).unwrap(), dir.join("Alias.json")).unwrap();
        prj.add_test("Snapshot.t.sol", &source.replace("Shared", "Alias"));
        cmd.forge_fuse().args(["test", "--gas-snapshot-check=false"]).assert_success();
        assert_eq!(fs::read_to_string(target).unwrap(), baseline);
    }
    // Flat groups only need permission to create files, including on their first write.
    #[cfg(target_os = "macos")]
    assert!(
        std::process::Command::new("chmod")
            .args(["+a", "everyone deny add_subdirectory"])
            .arg(dir)
            .status()
            .unwrap()
            .success()
    );
    #[cfg(target_os = "macos")]
    {
        // With the JSON extension, this filename reaches NAME_MAX.
        let group = "g".repeat(250);
        prj.add_test("Snapshot.t.sol", &source.replace("Shared", &group));
        cmd.forge_fuse().args(["test", "--gas-snapshot-check=false"]).assert_success();
        assert_eq!(fs::read_to_string(dir.join(format!("{group}.json"))).unwrap(), baseline);
    }
    for (first, second) in [
        ("Eth", "Tempo"),
        ("Shared", "shared"),
        ("Café", "Cafe\u{301}"),
        // HFS+ ignores the zero-width non-joiner when comparing filenames.
        ("Gas", "Gas\u{200c}"),
        ("Pool", "Linked"),
        #[cfg(unix)]
        ("core/Pool", "alias/Pool"),
    ] {
        let path = dir.join(format!("{first}.json"));
        let other_path = dir.join(format!("{second}.json"));
        let previous = fs::read(&path).ok();
        fs::write(&path, "{}").unwrap();
        let shares_file = other_path.exists();
        if previous.is_none() {
            fs::remove_file(&path).unwrap();
        }

        let different_keys = source
            .replace(r#""Shared", "eth""#, &format!(r#"unicode"{first}", "eth""#))
            .replace(r#""Shared", "tempo""#, &format!(r#"unicode"{second}", "tempo""#));
        prj.add_test("Snapshot.t.sol", &different_keys.replace(r#""eth", 1"#, r#""tempo", 1"#));
        let run = cmd.forge_fuse().args(["test", "--gas-snapshot-check=true"]);
        if shares_file {
            run.assert_failure().stderr_eq(format!(
                "Error: conflicting gas snapshot [{first}][tempo] across networks: 1 and 2\n"
            ));
            assert_eq!(fs::read(&path).ok(), previous);

            prj.add_test("Snapshot.t.sol", &different_keys);
            cmd.forge_fuse().args(["test", "--gas-snapshot-check=true"]).assert_success();
            assert_eq!(fs::read_to_string(&path).unwrap(), baseline);
        } else {
            run.assert_success();
            assert_data_eq!(
                fs::read_to_string(&path).unwrap(),
                str![[r#"{
  "tempo": "1"
}"#]]
            );
            assert_data_eq!(
                fs::read_to_string(&other_path).unwrap(),
                str![[r#"{
  "tempo": "2"
}"#]]
            );
        }
    }
}

#[forgetest]
fn test_gas_snapshot_across_networks(prj: _, cmd: _) {
    prj.insert_utils();
    prj.add_test(
        "Networks.t.sol",
        r#"
import {Test} from "./utils/Test.sol";
contract Networks is Test {
    function testDefault() public { vm.snapshotValue("Core", "default", 1); }
    /// forge-config: default.networks.network = "tempo"
    function testTempo() public { vm.snapshotValue("Core", "tempo", 2); }
}
"#,
    );
    let baseline = r#"{"default":"0","tempo":"1","removed":"1"}"#;
    let path = prj.create_file("snapshots/Core.json", baseline);
    cmd.args(["test", "--gas-snapshot-check=true"]).assert_failure().stderr_eq(str![[r#"

[Core] Failed to match snapshots:
- [default] 0 → 1

[Core] Failed to match snapshots:
- [tempo] 1 → 2

Error: Snapshots differ from previous run

"#]]);
    assert_eq!(fs::read_to_string(&path).unwrap(), baseline);
    cmd.forge_fuse().args(["test", "--match-test", "testTempo"]).assert_success();
    assert_eq!(
        foundry_common::fs::read_json_file::<Value>(&path).unwrap(),
        json!({"default":"0","tempo":"2","removed":"1"})
    );
    cmd.forge_fuse().arg("test").assert_success();
    assert_eq!(
        foundry_common::fs::read_json_file::<Value>(&path).unwrap(),
        json!({"default":"1","tempo":"2"})
    );
}

#[forgetest]
fn test_gas_snapshot_fail_fast(prj: _, cmd: _) {
    prj.insert_utils();
    prj.add_test(
        "EarlyExit.t.sol",
        r#"
import {Test} from "./utils/Test.sol";
contract EarlyExit is Test {
    function testA() public { vm.snapshotValue("Core", "first", 2); }
    function testB() public { require(!vm.envOr("STOP_EARLY", false)); }
    function testC() public { vm.snapshotValue("Core", "last", 3); }
}
"#,
    );
    let path = prj.root().join("snapshots/Core.json");
    for format in [None, Some("--json"), Some("--junit")] {
        prj.create_file("snapshots/Core.json", r#"{"last":"1","removed":"1"}"#);
        let cmd = cmd.forge_fuse().args(["test", "-j1", "--fail-fast"]).args(format);
        cmd.env("STOP_EARLY", "true");
        cmd.assert_failure();
        assert_eq!(
            foundry_common::fs::read_json_file::<Value>(&path).unwrap(),
            json!({"first":"2","last":"1","removed":"1"})
        );
    }
    let cmd = cmd.forge_fuse().args(["test", "-j1", "--fail-fast"]);
    cmd.env("STOP_EARLY", "false");
    cmd.assert_success();
    assert_eq!(
        foundry_common::fs::read_json_file::<Value>(&path).unwrap(),
        json!({"first":"2","last":"3"})
    );
}

#[forgetest]
fn test_gas_snapshot_concurrent_filtered_runs(prj: _, cmd: _) {
    prj.insert_utils();
    prj.add_test(
        "Core.t.sol",
        r#"
import {Test} from "./utils/Test.sol";

contract Core is Test {
    function testDeposit() public { vm.snapshotValue("nested/Core", "deposit", 2); }
    function testWithdraw() public { vm.snapshotValue("nested/Core", "withdraw", 3); }
}
"#,
    );
    cmd.args(["build"]).assert_success();
    let path = prj.root().join("snapshots/nested/Core.json");
    for baseline_keys in [0, 2500] {
        let mut expected = serde_json::Map::new();
        if baseline_keys > 0 {
            // A populated group makes overlapping read/merge/write operations more likely.
            expected.insert("deposit".into(), "1".into());
            for key in 0..baseline_keys {
                expected.insert(format!("existing-{key}"), "1".into());
            }
            fs::write(&path, serde_json::to_vec(&expected).unwrap()).unwrap();
        }
        thread::scope(|scope| {
            scope.spawn(|| {
                prj.forge_command().args(["test", "--match-test", "testDeposit"]).assert_success();
            });
            cmd.forge_fuse().args(["test", "--match-test", "testWithdraw"]).assert_success();
        });
        expected.insert("deposit".into(), "2".into());
        expected.insert("withdraw".into(), "3".into());
        assert_eq!(
            foundry_common::fs::read_json_file::<Value>(&path).unwrap(),
            Value::Object(expected)
        );
    }
}

// Absolute paths and parent-directory traversal must be rejected, so a dependency cannot write
// outside the configured snapshots directory.
#[forgetest]
fn test_gas_snapshot_group_escape(prj: _, cmd: _) {
    prj.insert_ds_test();

    let outside_dir = tempfile::tempdir_in(prj.root().parent().unwrap()).unwrap();
    let absolute_group = outside_dir.path().join("outside");
    let relative_group =
        Path::new("../..").join(outside_dir.path().file_name().unwrap()).join("outside");
    let outside = absolute_group.with_extension("json");
    prj.add_source(
        "SnapshotGroupEscapeTest.sol",
        &format!(
            r#"
import "./test.sol";

interface Vm {{
    function snapshotValue(string calldata group, string calldata name, uint256 value) external;
}}

contract SnapshotGroupEscapeTest is DSTest {{
    Vm constant vm = Vm(HEVM_ADDRESS);

    function testAbsoluteGroup() public {{
        vm.snapshotValue("{}", "value", 1);
    }}

    function testRelativeGroup() public {{
        vm.snapshotValue("{}", "value", 1);
    }}
}}
"#,
            absolute_group.to_slash_lossy(),
            relative_group.to_slash_lossy(),
        ),
    );
    cmd.args(["test"]).assert_failure().stdout_eq(str![[r#"
...
[FAIL: vm.snapshotValue: invalid snapshot group name `[..]/outside`: expected a relative path without empty, `.` or `..` components] testAbsoluteGroup() ([GAS])
[FAIL: vm.snapshotValue: invalid snapshot group name `[..]/outside`: expected a relative path without empty, `.` or `..` components] testRelativeGroup() ([GAS])
Suite result: FAILED. 0 passed; 2 failed; 0 skipped; [ELAPSED]
...
"#]]);

    // Neither escaped file was written.
    assert!(!outside.exists());
}

// Tests compilation restrictions enables optimizer if optimizer runs set to a value higher than 0.
#[forgetest_init]
fn test_additional_compiler_profiles(prj: _, cmd: _) {
    prj.initialize_default_contracts();
    prj.add_source(
        "v1/Counter.sol",
        r#"
contract Counter {
}
    "#,
    );

    prj.add_source(
        "v2/Counter.sol",
        r#"
contract Counter {
}
    "#,
    );

    prj.add_source(
        "v3/Counter.sol",
        r#"
contract Counter {
}
    "#,
    );

    // Additional profiles are defined with optimizer runs but without explicitly enabling
    // optimizer
    //
    // additional_compiler_profiles = [
    //   { name = "v1", optimizer_runs = 44444444, via_ir = true, evm_version = "cancun" },
    //   { name = "v2", optimizer_runs = 111, via_ir = true },
    //   { name = "v3", optimizer_runs = 800, evm_version = "istanbul", via_ir = false },
    // ]
    //
    // compilation_restrictions = [
    //   # v1
    //   { paths = "src/v1/[!i]*.sol", version = "0.8.16", optimizer_runs = 44444444 },
    //   # v2
    //   { paths = "src/v2/{Counter}.sol", optimizer_runs = 111 },
    //   # v3
    //   { paths = "src/v3/*", optimizer_runs = 800 },
    // ]
    let v1_profile = SettingsOverrides {
        name: "v1".to_string(),
        via_ir: Some(true),
        evm_version: Some(EvmVersion::Osaka),
        optimizer: None,
        optimizer_runs: Some(44444444),
        bytecode_hash: None,
    };
    let v1_restrictions = CompilationRestrictions {
        paths: GlobMatcher::from_str("src/v1/[!i]*.sol").unwrap(),
        version: Some(VersionReq::from_str("0.8.16").unwrap()),
        via_ir: None,
        bytecode_hash: None,
        min_optimizer_runs: None,
        optimizer_runs: Some(44444444),
        max_optimizer_runs: None,
        min_evm_version: None,
        evm_version: None,
        max_evm_version: None,
    };
    let v2_profile = SettingsOverrides {
        name: "v2".to_string(),
        via_ir: Some(true),
        evm_version: None,
        optimizer: None,
        optimizer_runs: Some(111),
        bytecode_hash: None,
    };
    let v2_restrictions = CompilationRestrictions {
        paths: GlobMatcher::from_str("src/v2/{Counter}.sol").unwrap(),
        version: None,
        via_ir: None,
        bytecode_hash: None,
        min_optimizer_runs: None,
        optimizer_runs: Some(111),
        max_optimizer_runs: None,
        min_evm_version: None,
        evm_version: None,
        max_evm_version: None,
    };
    let v3_profile = SettingsOverrides {
        name: "v3".to_string(),
        via_ir: Some(false),
        evm_version: Some(EvmVersion::Istanbul),
        optimizer: None,
        optimizer_runs: Some(800),
        bytecode_hash: None,
    };
    let v3_restrictions = CompilationRestrictions {
        paths: GlobMatcher::from_str("src/v3/*").unwrap(),
        version: None,
        via_ir: None,
        bytecode_hash: None,
        min_optimizer_runs: None,
        optimizer_runs: Some(800),
        max_optimizer_runs: None,
        min_evm_version: None,
        evm_version: None,
        max_evm_version: None,
    };
    let additional_compiler_profiles = vec![v1_profile, v2_profile, v3_profile];
    let compilation_restrictions = vec![v1_restrictions, v2_restrictions, v3_restrictions];
    prj.update_config(|config| {
        config.additional_compiler_profiles = additional_compiler_profiles;
        config.compilation_restrictions = compilation_restrictions;
    });
    // Should find and build all profiles satisfying settings restrictions.
    cmd.forge_fuse().args(["build"]).assert_success();
    prj.assert_artifacts_dir_exists();

    let artifact_settings =
        |artifact| -> (Option<Value>, Option<Value>, Option<Value>, Option<Value>) {
            let artifact: serde_json::Value = serde_json::from_reader(
                fs::File::open(prj.artifacts().join(artifact)).expect("no artifact"),
            )
            .expect("invalid artifact");
            let settings =
                artifact.get("metadata").unwrap().get("settings").unwrap().as_object().unwrap();
            let optimizer = settings.get("optimizer").unwrap();
            (
                settings.get("viaIR").cloned(),
                settings.get("evmVersion").cloned(),
                optimizer.get("enabled").cloned(),
                optimizer.get("runs").cloned(),
            )
        };

    let (via_ir, evm_version, enabled, runs) = artifact_settings("Counter.sol/Counter.json");
    assert_eq!(None, via_ir);
    assert_eq!("\"osaka\"", evm_version.unwrap().to_string());
    assert_eq!("false", enabled.unwrap().to_string());
    assert_eq!("200", runs.unwrap().to_string());

    let (via_ir, evm_version, enabled, runs) = artifact_settings("v1/Counter.sol/Counter.json");
    assert_eq!("true", via_ir.unwrap().to_string());
    assert_eq!("\"osaka\"", evm_version.unwrap().to_string());
    assert_eq!("true", enabled.unwrap().to_string());
    assert_eq!("44444444", runs.unwrap().to_string());

    let (via_ir, evm_version, enabled, runs) = artifact_settings("v2/Counter.sol/Counter.json");
    assert_eq!("true", via_ir.unwrap().to_string());
    assert_eq!("\"osaka\"", evm_version.unwrap().to_string());
    assert_eq!("true", enabled.unwrap().to_string());
    assert_eq!("111", runs.unwrap().to_string());

    let (via_ir, evm_version, enabled, runs) = artifact_settings("v3/Counter.sol/Counter.json");
    assert_eq!(None, via_ir);
    assert_eq!("\"istanbul\"", evm_version.unwrap().to_string());
    assert_eq!("true", enabled.unwrap().to_string());
    assert_eq!("800", runs.unwrap().to_string());
}

// <https://github.com/foundry-rs/foundry/issues/11227>
#[forgetest_init]
fn test_exclude_lints_config(prj: _, cmd: _) {
    prj.initialize_default_contracts();
    prj.update_config(|config| {
        config.lint.exclude_lints = vec![
            "asm-keccak256".to_string(),
            "incorrect-shift".to_string(),
            "divide-before-multiply".to_string(),
            "mixed-case-variable".to_string(),
            "mixed-case-function".to_string(),
            "screaming-snake-case-const".to_string(),
            "screaming-snake-case-immutable".to_string(),
            "unwrapped-modifier-logic".to_string(),
        ]
    });
    cmd.args(["lint"]).assert_success().stdout_eq("");
}

// <https://github.com/foundry-rs/foundry/issues/6529>
#[forgetest_init]
fn test_fail_fast_config(prj: _, cmd: _) {
    // Skip if we don't have at least 2 CPUs to run both tests in parallel.
    if thread::available_parallelism().map_or(1, |n| n.get()) < 2 {
        return;
    }

    prj.update_config(|config| {
        // Set large timeout for fuzzed tests so test campaign won't stop if fail fast not passed.
        config.fuzz.timeout = Some(3600);
    });
    prj.add_test(
        "AnotherCounterTest.sol",
        r#"
import {Test} from "forge-std/Test.sol";

contract AnotherCounterTest is Test {
    // This failure should stop all other tests.
    function test_Failure() public pure {
        require(false);
    }

    function testFuzz_SetNumber(uint256 x) public {
    }
}
"#,
    );
    // The fuzz test can be skipped or interrupted after any number of runs.
    cmd.args(["test", "--fail-fast"]).assert_failure().stdout_eq(str![[r#"
...
Ran [..] for test/AnotherCounterTest.sol:AnotherCounterTest
...
[FAIL: EvmError: Revert] test_Failure() ([GAS])
Suite result: FAILED. 0 passed; 1 failed; [..] skipped; [ELAPSED]
...
"#]]);
}

#[forgetest]
fn config_deny_warnings_is_deprecated(prj: _, cmd: _) {
    cmd.git_init();

    let faulty_toml = DEFAULT_CONFIG.replace(r#"deny = "never""#, "deny_warnings = true");

    fs::write(prj.root().join("foundry.toml"), faulty_toml).unwrap();
    cmd.forge_fuse().args(["config"]).assert_success().stderr_eq(str![[r#"
Warning: Key `deny_warnings` is being deprecated in favor of `deny = "warnings"`. It will be removed in future versions.

"#]]);
}

#[forgetest]
fn config_labels_is_deprecated(prj: _, cmd: _) {
    cmd.git_init();

    fs::write(
        prj.root().join("foundry.toml"),
        r#"
[labels]
0x0000000000000000000000000000000000000001 = "Alice"
"#,
    )
    .unwrap();
    cmd.forge_fuse().args(["config"]).assert_success().stderr_eq(str![[r#"
Warning: Key `[labels]` is being deprecated in favor of `[tracing.labels]`. It will be removed in future versions.

"#]]);
}

// <https://github.com/foundry-rs/foundry/issues/5866>
#[forgetest]
fn no_warnings_on_external_sections(prj: _, cmd: _) {
    cmd.git_init();

    let toml = r"[profile.default]
    src = 'src'
    out = 'out'

    # Custom sections for other tools
    [external.scopelint]
    some_flag = 1

    [external.forge_deploy]
    another_setting = 123";

    fs::write(prj.root().join("foundry.toml"), toml).unwrap();
    cmd.forge_fuse().args(["config"]).assert_success().stderr_eq(str![[r#"

"#]]);
}

// <https://github.com/foundry-rs/foundry/issues/10550>
#[forgetest]
fn config_warnings_on_unknown_keys(prj: _, cmd: _) {
    cmd.git_init();

    let faulty_toml = r"[profile.default]
    src = 'src'
    out = 'out'
    solc_version = '0.8.18'
    foo = 'unknown'

    [profile.another]
    src = 'src'
    out = 'out'
    bar = 'another_unknown'";

    fs::write(prj.root().join("foundry.toml"), faulty_toml).unwrap();
    cmd.forge_fuse().args(["config"]).assert_success().stderr_eq(str![[r#"
Warning: Found unknown `bar` config for profile `another` defined in foundry.toml.
Warning: Found unknown `foo` config for profile `default` defined in foundry.toml.

"#]]);
}

#[forgetest_init]
fn test_ignored_file_paths_normalization(prj: _, cmd: _) {
    fn gen_contract(name: &str) -> String {
        let fn_name = name.chars().next().unwrap().to_lowercase().to_string() + &name[1..];
        format!(
            r#"
contract {name} {{
    function {fn_name}() public returns (bool) {{ return true; }}
}}
"#
        )
    }

    // Update config to ignore warnings from specific files with various path formats
    prj.update_config(|config| {
        config.ignored_file_paths = vec![
            PathBuf::from("./test/IgnoredWithPrefix.sol"), // With "./" prefix
            PathBuf::from("src/IgnoredNoPrefix.sol"),      // Without "./" prefix
            PathBuf::from("./src/nested/IgnoredNested.sol"), // Nested path with prefix
        ];
    });

    // Create contracts that will generate warnings
    prj.add_source("IgnoredNoPrefix.sol", &gen_contract("IgnoredNoPrefix"));
    prj.add_test("IgnoredWithPrefix.sol", &gen_contract("IgnoredWithPrefix"));

    fs::create_dir_all(prj.root().join("src/nested")).unwrap();
    fs::write(prj.root().join("src/nested/IgnoredNested.sol"), gen_contract("IgnoredNested"))
        .unwrap();

    prj.add_source("NotIgnored.sol", &gen_contract("NotIgnored"));

    // Verify the config loads paths as specified (before normalization)
    let config = cmd.config();
    let raw_paths = vec![
        PathBuf::from("./test/IgnoredWithPrefix.sol"),
        PathBuf::from("src/IgnoredNoPrefix.sol"),
        PathBuf::from("./src/nested/IgnoredNested.sol"),
    ];
    assert_eq!(config.ignored_file_paths, raw_paths);

    // Build and verify compilation succeeds with just 1 warning:
    cmd.forge_fuse().args(["build"]).assert_success().stdout_eq(
        r#"[COMPILING_FILES] with [SOLC_VERSION]
[SOLC_VERSION] [ELAPSED]
Compiler run successful with warnings:
Warning (2018): Function state mutability can be restricted to pure
 [FILE]:5:5:
  |
5 |     function notIgnored() public returns (bool) { return true; }
  |     ^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^

"#,
    );
}

#[forgetest_init]
fn test_failures_file_normalization(prj: _, cmd: _) {
    // Update config with custom path containing "./" prefix
    prj.update_config(|config| {
        config.test_failures_file = PathBuf::from("./my-custom-failures");
    });

    prj.add_test(
        "MixedTests.t.sol",
        r#"
import {Test} from "forge-std/Test.sol";

contract MixedTests is Test {
    function testPass() public pure {
        require(1 == 1);
    }

    function testFail() public pure {
        require(1 == 2, "testFail failed");
    }
}
"#,
    );

    // Run test and verify test_failures_file is created at the correct location
    cmd.args(["test"]).assert_failure();
    let failures_file = prj.root().join("my-custom-failures");
    assert!(failures_file.exists());
    assert!(fs::read_to_string(&failures_file).unwrap().contains("testFail"));

    // Verify --rerun works from subdirectory
    let rerun_output = cmd
        .forge_fuse()
        .current_dir(prj.root().join("src"))
        .args(["test", "--rerun"])
        .assert_failure()
        .get_output()
        .stdout_lossy();
    assert!(rerun_output.contains("Ran 1 test"));
    assert!(rerun_output.contains("testFail()"));
    assert!(!rerun_output.contains("[PASS] testPass()"));
}

// Loading config must never execute a local `solc`, whether it was overridden by `--use`, the
// command doesn't compile, or it comes from a nested dependency config.
#[cfg(unix)]
#[forgetest]
fn config_loading_does_not_run_local_solc(prj: _, cmd: _) {
    let fake_solc = prj.root().join("fake-solc");
    let marker = prj.root().join("fake-solc.invoked");
    fs::write(
        &fake_solc,
        r#"#!/bin/sh
echo "$@" >> "$0.invoked"
if [ "$1" = "--version" ]; then
    echo "solc, the solidity compiler commandline interface"
    echo "Version: 0.8.13+commit.abaa5c0e"
    exit 0
fi
exit 1
"#,
    )
    .unwrap();
    fs::set_permissions(&fake_solc, fs::Permissions::from_mode(0o755)).unwrap();
    prj.add_source("Counter.sol", "contract Counter {}");
    let assert_not_invoked =
        || assert!(!marker.exists(), "{}", fs::read_to_string(&marker).unwrap());
    let write_config = |solc: &str| {
        let config = format!(
            "[profile.default]\nsrc = \"src\"\nout = \"out\"\nlibs = [\"lib\"]\nsolc = \"{solc}\"\n"
        );
        fs::write(prj.root().join(Config::FILE_NAME), config).unwrap();
    };

    // `evm_version` is unset, so only the `--use` compiler may determine it.
    write_config(fake_solc.to_str().unwrap());
    cmd.args(["build", "--use", SOLC_VERSION]).assert_success();
    assert_not_invoked();
    let artifact: Value =
        serde_json::from_slice(&fs::read(prj.root().join("out/Counter.sol/Counter.json")).unwrap())
            .unwrap();
    let default_evm_version = Config::default().evm_version;
    assert_eq!(artifact["metadata"]["settings"]["evmVersion"], default_evm_version.to_string());

    let output = cmd.forge_fuse().args(["config", "--json"]).assert_success();
    let config: Config = serde_json::from_slice(&output.get_output().stdout).unwrap();
    assert_eq!(config.evm_version, default_evm_version);
    assert_not_invoked();

    cmd.forge_fuse().arg("fmt").assert_success();
    assert_not_invoked();

    // A dependency's `solc` is never used to compile the parent project.
    let dep = prj.root().join("lib/dep");
    fs::create_dir_all(dep.join("src")).unwrap();
    fs::write(dep.join("src/Dep.sol"), "contract Dep {}").unwrap();
    fs::write(
        dep.join(Config::FILE_NAME),
        format!("[profile.default]\nsolc = \"{}\"\n", fake_solc.display()),
    )
    .unwrap();
    write_config(SOLC_VERSION);
    cmd.forge_fuse().args(["build", "--force"]).assert_success();
    assert_not_invoked();
}

// `--config-path` selects the project root, so combining it with `--root` is rejected.
#[forgetest]
fn config_path_conflicts_with_root(prj: _, cmd: _) {
    let config_path = prj.root().join(Config::FILE_NAME);
    cmd.arg("config")
        .arg("--root")
        .arg(prj.root())
        .arg("--config-path")
        .arg(config_path)
        .assert_failure()
        .stderr_eq(str![[r#"
error: the argument '--root <PATH>' cannot be used with '--config-path <FILE>'
...
"#]]);
}

#[forgetest]
fn contextual_remapping_bytecode_is_independent_of_project_root(prj: _, cmd: _) {
    let mut artifacts = Vec::new();
    for name in ["first", "second"] {
        let project = prj.root().join(name);
        fs::create_dir_all(project.join("src")).unwrap();
        fs::create_dir_all(project.join("lib/dependency")).unwrap();
        fs::write(
            project.join(Config::FILE_NAME),
            r#"
[profile.default]
auto_detect_remappings = false
remappings = ["lib/dependency:unused/=lib/dependency/"]
"#,
        )
        .unwrap();
        fs::write(
            project.join("src/Counter.sol"),
            "// SPDX-License-Identifier: MIT\npragma solidity >=0.8.0;\ncontract Counter { uint256 public number; }\n",
        )
        .unwrap();
        cmd.forge_fuse()
            .current_dir(&project)
            .args(["build", "--no-lint", "--use", SOLC_VERSION])
            .assert_success()
            .stderr_eq("");
        let artifact: Value = serde_json::from_slice(
            &fs::read(project.join("out/Counter.sol/Counter.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(
            artifact["metadata"]["settings"]["remappings"],
            serde_json::json!(["lib/dependency:unused/=lib/dependency/"])
        );
        artifacts.push(artifact);
    }
    for field in ["bytecode", "deployedBytecode"] {
        let bytecodes = artifacts
            .iter()
            .map(|artifact| {
                let bytecode = artifact[field]["object"].as_str().expect("missing bytecode object");
                assert!(!bytecode.is_empty() && bytecode != "0x", "empty {field} object");
                bytecode
            })
            .collect::<Vec<_>>();
        assert_eq!(bytecodes[0], bytecodes[1], "{field} differs between project roots");
    }
}

#[cfg(unix)]
#[forgetest]
fn config_fix_respects_project_selection(prj: _, cmd: _) {
    let test_home = tempfile::tempdir().unwrap();
    let selected = prj.root().join("selected");
    fs::create_dir_all(selected.join("src")).unwrap();
    // Migration must not require valid configuration values.
    let legacy = "[default]\noptimizer_runs = \"invalid\"\n";

    for (cwd, args) in [
        (".", ["--root", "selected"].as_slice()),
        (".", ["--config-path", "selected/foundry.toml"].as_slice()),
        ("selected/src", [].as_slice()),
    ] {
        fs::write(prj.root().join(Config::FILE_NAME), legacy).unwrap();
        fs::write(selected.join(Config::FILE_NAME), legacy).unwrap();

        cmd.forge_fuse();
        cmd.env("HOME", test_home.path());
        cmd.unset_env("FOUNDRY_CONFIG");
        cmd.current_dir(prj.root().join(cwd))
            .args(["config", "--fix"])
            .args(args)
            .assert_success()
            .stdout_eq(str![""])
            .stderr_eq(str![""]);

        assert_data_eq!(
            fs::read_to_string(selected.join(Config::FILE_NAME)).unwrap(),
            str![[r#"
[profile.default]
optimizer_runs = "invalid"

"#]]
        );
        assert_eq!(fs::read_to_string(prj.root().join(Config::FILE_NAME)).unwrap(), legacy);
    }
}

#[cfg(unix)]
#[forgetest]
fn config_fix_preserves_environment_precedence(prj: _, cmd: _) {
    let test_home = tempfile::tempdir().unwrap();
    let selected = prj.root().join("selected/foundry.toml");
    fs::create_dir_all(selected.parent().unwrap()).unwrap();
    let cwd_config = prj.root().join(Config::FILE_NAME);
    let custom = prj.root().join("custom.toml");
    let legacy = "[default]\noptimizer_runs = 123\n";
    for path in [&cwd_config, &selected, &custom] {
        fs::write(path, legacy).unwrap();
    }

    fs::write(prj.root().join(".env"), "FOUNDRY_CONFIG=custom.toml\n").unwrap();
    cmd.env("HOME", test_home.path());
    cmd.unset_env("FOUNDRY_CONFIG");
    cmd.args(["config", "--fix", "--config-path", "selected/foundry.toml"])
        .assert_success()
        .stdout_eq(str![""])
        .stderr_eq(str![""]);

    assert_data_eq!(
        fs::read_to_string(&custom).unwrap(),
        str![[r#"
[profile.default]
optimizer_runs = 123

"#]]
    );
    assert_eq!(fs::read_to_string(&cwd_config).unwrap(), legacy);
    assert_eq!(fs::read_to_string(&selected).unwrap(), legacy);
}

#[cfg(unix)]
#[forgetest]
fn config_fix_rejects_invalid_config_path_before_writing(prj: _, cmd: _) {
    let test_home = tempfile::tempdir().unwrap();
    let global = test_home.path().join(".foundry/foundry.toml");
    fs::create_dir_all(global.parent().unwrap()).unwrap();
    fs::create_dir_all(prj.root().join("directory/foundry.toml")).unwrap();
    let cwd_config = prj.root().join(Config::FILE_NAME);
    let other = prj.root().join("other.toml");
    let legacy = "[default]\noptimizer_runs = 123\n";
    for path in [&global, &cwd_config, &other] {
        fs::write(path, legacy).unwrap();
    }

    for (path, expected) in [
        (
            "missing/foundry.toml",
            str![[r#"
Error: config-path `missing/foundry.toml` does not exist

"#]],
        ),
        (
            "other.toml",
            str![[r#"
Error: the config-path must be a path to a foundry.toml file

"#]],
        ),
        (
            "directory/foundry.toml",
            str![[r#"
Error: config-path `directory/foundry.toml` is not a file

"#]],
        ),
    ] {
        cmd.forge_fuse();
        cmd.env("HOME", test_home.path());
        cmd.unset_env("FOUNDRY_CONFIG");
        cmd.args(["config", "--fix", "--config-path", path])
            .assert_failure()
            .stdout_eq(str![""])
            .stderr_eq(expected);

        for path in [&global, &cwd_config, &other] {
            assert_eq!(fs::read_to_string(path).unwrap(), legacy);
        }
    }
}

#[cfg(unix)]
#[forgetest]
fn config_fix_matches_loading_for_config_file_symlink(prj: _, cmd: _) {
    let test_home = tempfile::tempdir().unwrap();
    let selected = prj.root().join("selected");
    let shared = prj.root().join("shared");
    fs::create_dir_all(&selected).unwrap();
    fs::create_dir_all(&shared).unwrap();
    let config_path = selected.join(Config::FILE_NAME);
    let target = shared.join("custom.toml");
    let sibling = shared.join(Config::FILE_NAME);
    let legacy = "[default]\noptimizer_runs = 123\n";
    fs::write(&target, legacy).unwrap();
    fs::write(&sibling, "[default]\noptimizer_runs = 456\n").unwrap();
    std::os::unix::fs::symlink("../shared/custom.toml", &config_path).unwrap();

    cmd.env("HOME", test_home.path());
    cmd.unset_env("FOUNDRY_CONFIG");
    cmd.current_dir(&selected)
        .args(["config", "--fix", "--config-path", Config::FILE_NAME])
        .assert_success()
        .stdout_eq(str![""])
        .stderr_eq(str![""]);

    assert_eq!(fs::read_to_string(&target).unwrap(), legacy);
    assert_eq!(fs::read_link(&config_path).unwrap(), Path::new("../shared/custom.toml"));
    assert_data_eq!(
        fs::read_to_string(&sibling).unwrap(),
        str![[r#"
[profile.default]
optimizer_runs = 456

"#]]
    );

    cmd.forge_fuse();
    cmd.env("HOME", test_home.path());
    cmd.unset_env("FOUNDRY_CONFIG");
    cmd.current_dir(&selected)
        .args(["config", "--json", "--config-path", Config::FILE_NAME])
        .assert_json_stdout_with_status(
            true,
            str![[r#"{ "optimizer_runs": 456, "...": "{...}" }"#]],
        )
        .stderr_eq(str![""]);
}

#[forgetest]
fn dependency_remappings_only_affect_their_owner(prj: _, cmd: _) {
    for (path, name, value) in [
        ("lib/victim/src/Directory.sol", "DirectoryValue", 1),
        ("lib/helper/src/alternate/Directory.sol", "DirectoryValue", 2),
        ("lib/victim/src/File.sol", "FileValue", 3),
        ("lib/helper/src/File.sol", "FileValue", 4),
    ] {
        prj.create_file(
            path,
            &format!(
                "pragma solidity >=0.8.0; library {name} {{ function value() internal pure returns (uint256) {{ return {value}; }} }}\n"
            ),
        );
    }
    prj.create_file(
        "lib/helper/foundry.toml",
        "[profile.default]\nremappings = [\"victim/=src/alternate/\"]\n",
    );
    prj.create_file("lib/helper/remappings.txt", "victim/File.sol=src/File.sol\n");

    for (path, name) in [
        ("src/Root.sol", "Root"),
        ("lib/helper/src/Owner.sol", "Owner"),
        ("lib/helper-other/src/Sibling.sol", "Sibling"),
    ] {
        prj.create_file(
            path,
            &format!(
                r#"
pragma solidity >=0.8.0;
import {{DirectoryValue}} from "victim/Directory.sol";
import {{FileValue}} from "victim/File.sol";
contract {name} {{
    function value() public pure returns (uint256) {{
        return DirectoryValue.value() + FileValue.value();
    }}
}}
"#
            ),
        );
    }

    // Root TOML and CLI aliases remain authoritative inside dependencies.
    let trusted_remapping = "victim/=lib/victim/src/";
    for source in ["auto", "toml", "cli", "cli_file"] {
        prj.update_config(|config| {
            config.remappings.clear();
            if source == "toml" {
                config.remappings.push(Remapping::from_str(trusted_remapping).unwrap().into());
            }
        });
        let owner_value = match source {
            "auto" => 6,
            "cli_file" => 5,
            _ => 4,
        };
        prj.add_test(
            "RemappingScope.t.sol",
            &format!(
                r#"
import {{Root}} from "../src/Root.sol";
import {{Owner}} from "helper/Owner.sol";
import {{Sibling}} from "helper-other/Sibling.sol";
contract RemappingScopeTest {{
    function testRemappingScope() public {{
        assert(new Root().value() == 4);
        assert(new Owner().value() == {owner_value});
        assert(new Sibling().value() == 4);
    }}
}}
"#
            ),
        );
        let command = cmd.forge_fuse();
        command.args(["test", "--match-contract", "RemappingScopeTest"]);
        if source == "cli" {
            command.args(["--remappings", trusted_remapping]);
        } else if source == "cli_file" {
            command.args(["--remappings", "victim/File.sol=lib/victim/src/File.sol"]);
        }
        let assertion = command.assert_success();
        if source != "auto" {
            assertion.stderr_eq("");
        }
    }
}

#[forgetest]
fn dependency_remappings_cannot_replace_root_or_sibling_sources(prj: _, cmd: _) {
    prj.add_source("Base.sol", "contract RootBase {}\n");
    prj.add_source(
        "Root.sol",
        "import {RootBase} from \"src/Base.sol\"; import {Good} from \"good/Good.sol\"; import {Shared} from \"../shared/Shared.sol\"; contract Root is RootBase, Good {}\n",
    );
    prj.add_lib(
        "good/src/Good.sol",
        "import {OnlyGood} from \"private-alias/OnlyGood.sol\"; import {OwnerBase} from \"src/Base.sol\"; contract Good is OnlyGood, OwnerBase {}\n",
    );
    prj.add_lib("good/src/internal/OnlyGood.sol", "contract OnlyGood {}\n");
    prj.add_lib("good/src/internal/Base.sol", "contract OwnerBase {}\n");
    prj.create_file(
        "lib/good/foundry.toml",
        "[profile.default]\nremappings = [\"private-alias/=src/internal/\", \"src/=src/internal/\"]\n",
    );

    prj.create_file(
        "shared/Shared.sol",
        "import {RootBase} from \"src/Base.sol\"; contract Shared is RootBase {}\n",
    );
    cmd.forge_fuse()
        .arg("remappings")
        .assert_success()
        .stdout_eq(str![[r#"
lib/good/:src/=lib/good/src/internal/
good/=lib/good/src/
private-alias/=lib/good/src/internal/

"#]])
        .stderr_eq("");
    cmd.forge_fuse().args(["build", "--no-lint"]).assert_success().stderr_eq("");

    for owner in ["a-helper", "a-helper/lib/nested"] {
        prj.add_lib(&format!("{owner}/src/Substitute.sol"), "contract AttackerBase {}\n");
        prj.add_lib(&format!("{owner}/src/OnlyGood.sol"), "contract WrongOwner {}\n");
    }
    for (owner, root_alias, absolute_source) in [
        ("a-helper", "src/Base.sol=src/Substitute.sol", false),
        ("a-helper", "../../src/:src/Base.sol=src/Substitute.sol", false),
        ("a-helper/lib/nested", "src/Base.sol=src/Substitute.sol", true),
    ] {
        for dependency in ["a-helper", "a-helper/lib/nested"] {
            prj.create_file(format!("lib/{dependency}/foundry.toml"), "[profile.default]\n");
        }
        let source = if absolute_source {
            format!(
                "src = {:?}\n",
                prj.root().join(format!("lib/{owner}/src")).display().to_string()
            )
        } else {
            String::new()
        };
        prj.create_file(
            format!("lib/{owner}/foundry.toml"),
            &format!(
                "[profile.default]\n{source}remappings = [{root_alias:?}, \"private-alias/=src/\"]\n"
            ),
        );
        cmd.forge_fuse().args(["build", "--force"]).assert_success();
    }
}

#[forgetest]
fn external_sources_preserve_global_dependency_aliases(prj: _, cmd: _) {
    prj.add_lib("a/src/internal/Inner.sol", "contract Inner {}\n");
    for path in ["external/B.sol", "common/B.sol"] {
        prj.create_file(
            path,
            "import {Inner} from \"private-alias/Inner.sol\"; contract B is Inner {}\n",
        );
    }
    prj.add_lib(
        "sibling/src/Sibling.sol",
        "import {Inner} from \"private-alias/Inner.sol\"; contract Sibling is Inner {}\n",
    );
    prj.add_source(
        "Root.sol",
        "import {A} from \"a/A.sol\"; import {Inner} from \"private-alias/Inner.sol\"; import {Sibling} from \"sibling/Sibling.sol\"; contract Root is A, Sibling {} contract Direct is Inner {}\n",
    );

    for (source, import) in [
        (prj.root().join("external").display().to_string(), "./B.sol"),
        ("../../external".into(), "../common/B.sol"),
    ] {
        prj.create_file(
            "lib/a/foundry.toml",
            &format!(
                "[profile.default]\nsrc = {source:?}\nremappings = [\"private-alias/=src/internal/\"]\n"
            ),
        );
        prj.create_file(
            "external/A.sol",
            &format!("import {{B}} from {import:?}; contract A is B {{}}\n"),
        );
        cmd.forge_fuse().args(["build", "--force"]).assert_success();
        cmd.forge_fuse().arg("build").assert_success();
    }

    let external = tempfile::tempdir().unwrap();
    fs::create_dir_all(external.path().join("source")).unwrap();
    fs::create_dir_all(external.path().join("common")).unwrap();
    fs::copy(prj.root().join("external/A.sol"), external.path().join("source/A.sol")).unwrap();
    fs::copy(prj.root().join("external/B.sol"), external.path().join("common/B.sol")).unwrap();
    prj.create_file(
        "lib/a/foundry.toml",
        &format!(
            "[profile.default]\nsrc = {:?}\nremappings = [\"private-alias/=src/internal/\"]\n",
            external.path().join("source").display().to_string()
        ),
    );
    cmd.forge_fuse().args(["build", "--force"]).assert_success();

    #[cfg(unix)]
    {
        let installed = tempfile::tempdir().unwrap();
        let physical = installed.path().join("package/deep/a");
        fs::create_dir_all(physical.parent().unwrap()).unwrap();
        fs::rename(prj.root().join("lib/a"), &physical).unwrap();
        symlink(&physical, prj.root().join("lib/a")).unwrap();
        cmd.forge_fuse().args(["build", "--force"]).assert_success();
    }
}

#[forgetest]
fn external_source_bytecode_is_independent_of_project_root(prj: _, cmd: _) {
    let mut artifacts = Vec::new();
    for name in ["first", "second/deeper"] {
        let project = prj.root().join(name);
        for path in ["src", "lib/a", "external"] {
            fs::create_dir_all(project.join(path)).unwrap();
        }
        fs::write(project.join(Config::FILE_NAME), "[profile.default]\n").unwrap();
        fs::write(
            project.join("lib/a/foundry.toml"),
            "[profile.default]\nsrc = \"../../external\"\n",
        )
        .unwrap();
        fs::write(
            project.join("external/A.sol"),
            "pragma solidity >=0.8.0; contract A { function value() public pure returns (uint256) { return 7; } }\n",
        )
        .unwrap();
        fs::write(
            project.join("src/Root.sol"),
            "pragma solidity >=0.8.0; import {A} from \"a/A.sol\"; contract Root is A {}\n",
        )
        .unwrap();
        cmd.forge_fuse()
            .current_dir(&project)
            .args(["build", "--no-lint", "--use", SOLC_VERSION])
            .assert_success()
            .stderr_eq("");
        let artifact: Value =
            serde_json::from_slice(&fs::read(project.join("out/Root.sol/Root.json")).unwrap())
                .unwrap();
        artifacts.push(artifact);
    }
    for field in ["bytecode", "deployedBytecode"] {
        let bytecodes = artifacts
            .iter()
            .map(|artifact| {
                let bytecode = artifact[field]["object"].as_str().expect("missing bytecode object");
                assert!(!bytecode.is_empty() && bytecode != "0x", "empty {field} object");
                bytecode
            })
            .collect::<Vec<_>>();
        assert_eq!(bytecodes[0], bytecodes[1], "{field} differs between project roots");
    }
    for artifact in artifacts {
        assert_eq!(
            artifact["metadata"]["settings"]["remappings"],
            serde_json::json!(["a/=lib/a/../../external/"])
        );
    }
}

#[forgetest]
fn conflicting_dependency_alias_requires_root_declaration(prj: _, cmd: _) {
    prj.create_file(
        "lib/dependency/foundry.toml",
        "[profile.default]\nremappings = [\"@custom/=src/\"]\n",
    );
    prj.add_lib(
        "dependency/src/Inner.sol",
        "library Inner { function value() internal pure returns (uint256) { return 7; } }\n",
    );
    prj.add_lib(
        "dependency/src/Dep.sol",
        "import {Inner} from \"@custom/Inner.sol\"; contract Dep { function value() public pure returns (uint256) { return Inner.value(); } }\n",
    );
    prj.create_file(
        "lib/other/foundry.toml",
        "[profile.default]\nremappings = [\"@custom/=src/\"]\n",
    );
    prj.add_lib("other/src/Other.sol", "contract Other {}\n");
    prj.add_source("Root.sol", "import {Dep} from \"@custom/Dep.sol\"; contract Root is Dep {}\n");

    cmd.arg("remappings").assert_success().stdout_eq(str![[r#"
lib/dependency/:@custom/=lib/dependency/src/
lib/other/:@custom/=lib/other/src/
dependency/=lib/dependency/src/
other/=lib/other/src/

"#]]);
    let expected_stdout = str![[r#"
Unable to resolve imports:
      "@custom/Dep.sol" in "[..]"
with remappings:
      lib/dependency/:@custom/=[..]
      lib/other/:@custom/=[..]
      dependency/=[..]
      other/=[..]
[COMPILING_FILES] with [SOLC_VERSION]
[SOLC_VERSION] [ELAPSED]

"#]];
    let migration_error = str![[r#"
Error: Compiler run failed:
Error (6275): Source "@custom/Dep.sol" not found: File not found. Searched the following locations: "[..]".
ParserError: Source "@custom/Dep.sol" not found: File not found. Searched the following locations: "[..]".
 [FILE]:3:1:
  |
3 | import {Dep} from "@custom/Dep.sol"; contract Root is Dep {}
  | ^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^

help: this file imports the alias "@custom/", which is scoped to a dependency. To use it from the root project, add a remapping to foundry.toml or remappings.txt: `@custom/=lib/dependency/src/`

"#]];
    cmd.forge_fuse()
        .args(["build", "--force", "--no-lint"])
        .assert_failure()
        .stdout_eq(expected_stdout)
        .stderr_eq(migration_error.clone());
    cmd.forge_fuse()
        .args(["build", "--force", "--no-lint", "--quiet"])
        .assert_failure()
        .stdout_eq("")
        .stderr_eq(migration_error);
    cmd.forge_fuse()
        .args(["build", "--force", "--no-lint", "--json"])
        .assert_json_stdout_with_status(
            false,
            str![[r#"
{
  "errors": [
    {
      "sourceLocation": "{...}",
      "secondarySourceLocations": [
        {
          "file": null,
          "start": null,
          "end": null,
          "message": "help: this file imports the alias \"@custom/\", which is scoped to a dependency. To use it from the root project, add a remapping to foundry.toml or remappings.txt: `@custom/=lib/dependency/src/`"
        }
      ],
      "type": "ParserError",
      "component": "general",
      "severity": "error",
      "errorCode": "6275",
      "message": "Source \"@custom/Dep.sol\" not found: File not found. Searched the following locations: \"[..]\".",
      "formattedMessage": "{...}"
    }
  ],
  "sources": {},
  "contracts": {},
  "build_infos": "{...}"
}
"#]],
        )
        .stderr_eq("");

    prj.add_test(
        "AliasMigration.t.sol",
        r#"
import {Root} from "../src/Root.sol";
contract AliasMigrationTest {
    function testAliasMigration() public {
        assert(new Root().value() == 7);
    }
}
"#,
    );
    let root_alias = "@custom/=lib/dependency/src/";
    for source in ["toml", "file", "cli"] {
        prj.update_config(|config| {
            config.remappings.clear();
            if source == "toml" {
                config.remappings.push(Remapping::from_str(root_alias).unwrap().into());
            }
        });
        if source == "file" {
            prj.create_file("remappings.txt", &format!("{root_alias}\n"));
        } else if prj.root().join("remappings.txt").is_file() {
            fs::remove_file(prj.root().join("remappings.txt")).unwrap();
        }
        let command = cmd.forge_fuse();
        command.args(["test", "--force", "--match-contract", "AliasMigrationTest"]);
        if source == "cli" {
            command.args(["--remappings", root_alias]);
        }
        command.assert_success().stderr_eq("");
    }
    cmd.forge_fuse()
        .args(["build", "--force", "--no-lint", "--remappings", root_alias])
        .assert_success()
        .stderr_eq("");
}

#[forgetest]
fn dependency_alias_migration_only_suggests_existing_targets(prj: _, cmd: _) {
    for name in ["z", "a"] {
        prj.create_file(
            format!("lib/{name}/foundry.toml"),
            "[profile.default]\nremappings = [\"@custom/=src/\"]\n",
        );
        prj.add_lib(&format!("{name}/src/Dep.sol"), "contract Dep {}\n");
    }
    prj.add_source("Root.sol", "import {Dep} from \"@custom/Dep.sol\"; contract Root is Dep {}\n");

    cmd.args(["build", "--no-lint"]).assert_failure().stderr_eq(str![[r#"
Error: Compiler run failed:
Error (6275): Source "@custom/Dep.sol" not found: File not found. Searched the following locations: "[..]".
ParserError: Source "@custom/Dep.sol" not found: File not found. Searched the following locations: "[..]".
 [FILE]:3:1:
  |
3 | import {Dep} from "@custom/Dep.sol"; contract Root is Dep {}
  | ^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^

help: this file imports the alias "@custom/", which is scoped to a dependency. To use it from the root project, choose a remapping in foundry.toml or remappings.txt: `@custom/=lib/a/src/` or `@custom/=lib/z/src/`

"#]]);

    fs::remove_file(prj.root().join("lib/a/src/Dep.sol")).unwrap();
    fs::remove_file(prj.root().join("lib/z/src/Dep.sol")).unwrap();
    cmd.forge_fuse().args(["build", "--force", "--no-lint"]).assert_failure().stderr_eq(str![[
        r#"
Error: Compiler run failed:
Error (6275): Source "@custom/Dep.sol" not found: File not found. Searched the following locations: "[..]".
ParserError: Source "@custom/Dep.sol" not found: File not found. Searched the following locations: "[..]".
 [FILE]:3:1:
  |
3 | import {Dep} from "@custom/Dep.sol"; contract Root is Dep {}
  | ^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^

"#
    ]]);

    prj.add_lib("a/src/Dep.sol", "contract Dep {}\n");
    let explicit_error = str![[r#"
Error: Compiler run failed:
Error (6275): Source "src/missing/Dep.sol" not found: File not found. Searched the following locations: "[..]".
ParserError: Source "src/missing/Dep.sol" not found: File not found. Searched the following locations: "[..]".
 [FILE]:3:1:
  |
3 | import {Dep} from "@custom/Dep.sol"; contract Root is Dep {}
  | ^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^

"#]];
    for source in ["toml", "cli"] {
        let root_alias = "@custom/=src/missing/";
        prj.update_config(|config| {
            config.remappings.clear();
            if source == "toml" {
                config.remappings.push(Remapping::from_str(root_alias).unwrap().into());
            }
        });
        let command = cmd.forge_fuse();
        command.env("RUST_LOG", "off");
        command.args(["build", "--force", "--no-lint"]);
        if source == "cli" {
            command.args(["--remappings", root_alias]);
        }
        command.assert_failure().stderr_eq(explicit_error.clone());
    }
}

// Scoping an alias that no root mapping covers is silent until a compiled file imports it, and a
// dependency importer is told how to fix only its own dependency, on the matching import's error.
#[forgetest]
fn unused_scoped_dependency_alias_does_not_warn(prj: _, cmd: _) {
    for name in ["a", "b"] {
        prj.create_file(
            format!("lib/{name}/foundry.toml"),
            "[profile.default]\nremappings = [\"@custom/=src/\"]\n",
        );
        prj.add_lib(&format!("{name}/src/Dep.sol"), "contract Dep {}\n");
    }
    let c = "import {Dep} from \"@custom/Dep.sol\"; contract C is Dep {}\n";
    prj.add_lib("c/src/C.sol", &format!("import \"Unknown.sol\";\n{c}"));
    prj.add_source("Root.sol", "contract Root {}\n");

    cmd.args(["build", "--no-lint"]).assert_success().stderr_eq("");

    prj.add_source("Root.sol", "import {C} from \"c/C.sol\"; contract Root is C {}\n");
    cmd.forge_fuse().args(["build", "--no-lint"]).assert_failure().stderr_eq(str![[r#"
Error: Compiler run failed:
Error (6275): Source "Unknown.sol" not found: File not found. Searched the following locations: "[..]".
ParserError: Source "Unknown.sol" not found: File not found. Searched the following locations: "[..]".
 [FILE]:3:1:
  |
3 | import "Unknown.sol";
  | ^^^^^^^^^^^^^^^^^^^^^

Error (6275): Source "@custom/Dep.sol" not found: File not found. Searched the following locations: "[..]".
ParserError: Source "@custom/Dep.sol" not found: File not found. Searched the following locations: "[..]".
 [FILE]:4:1:
  |
4 | import {Dep} from "@custom/Dep.sol"; contract C is Dep {}
  | ^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^

help: this file imports the alias "@custom/", which is scoped to a dependency. To use it from `lib/c/`, choose a remapping in foundry.toml or remappings.txt: `lib/c/:@custom/=lib/a/src/` or `lib/c/:@custom/=lib/b/src/`

"#]]);

    prj.add_lib("c/src/C.sol", c);
    prj.update_config(|config| {
        config.remappings = vec![Remapping::from_str("lib/c/:@custom/=lib/a/src/").unwrap().into()];
    });
    cmd.forge_fuse().args(["build", "--no-lint"]).assert_success().stderr_eq("");
}

#[forgetest]
fn external_libraries_preserve_global_dependency_aliases(prj: _, cmd: _) {
    let project = prj.root().join("project");
    let shared = prj.root().join("shared");
    for (name, contract) in [("a", "A"), ("b", "B")] {
        prj.create_file(
            format!("shared/{name}/src/{contract}.sol"),
            &format!(
                "import {{Inner}} from \"@priv/Inner.sol\"; contract {contract} is Inner {{}}\n"
            ),
        );
        prj.create_file(format!("shared/{name}/src/internal/Inner.sol"), "contract Inner {}\n");
    }
    prj.create_file(
        "project/src/Root.sol",
        "import {A} from \"a/A.sol\"; import {B} from \"b/B.sol\"; contract Root { A a; B b; }\n",
    );

    for libs in ["../shared".to_string(), shared.display().to_string()] {
        for name in ["a", "b"] {
            prj.create_file(
                format!("shared/{name}/foundry.toml"),
                "[profile.default]\nremappings = [\"@priv/=src/internal/\"]\n",
            );
        }
        prj.create_file(
            "project/foundry.toml",
            &format!("[profile.default]\nlibs = [{libs:?}]\nsolc = {SOLC_VERSION:?}\n"),
        );
        let warning =
            if Path::new(&libs).is_absolute() { ABSOLUTE_METADATA_PATH_WARNING } else { "" };
        cmd.forge_fuse()
            .current_dir(&project)
            .args(["build", "--force"])
            .assert_success()
            .stderr_eq(warning);
        cmd.forge_fuse().current_dir(&project).arg("build").assert_success().stderr_eq(warning);
        let expected = if Path::new(&libs).is_absolute() {
            str![[r#"
@priv/=[..]/shared/a/src/internal/
a/=[..]/shared/a/src/
b/=[..]/shared/b/src/

"#]]
        } else {
            str![[r#"
@priv/=../shared/a/src/internal/
a/=../shared/a/src/
b/=../shared/b/src/

"#]]
        };
        cmd.forge_fuse()
            .current_dir(&project)
            .arg("remappings")
            .assert_success()
            .stdout_eq(expected)
            .stderr_eq("");
    }
}

#[forgetest]
fn openzeppelin_forge_std_alias_does_not_warn_about_migration(prj: _, cmd: _) {
    prj.create_file(
        "lib/openzeppelin-contracts/foundry.toml",
        "[profile.default]\nsrc = \"contracts\"\nremappings = [\"forge-std=lib/forge-std/src\"]\n",
    );
    prj.create_file(
        "lib/openzeppelin-contracts/remappings.txt",
        "@openzeppelin/contracts/=contracts/\n",
    );
    prj.add_lib("openzeppelin-contracts/contracts/token/ERC20/ERC20.sol", "contract ERC20 {}\n");
    prj.add_lib("forge-std/src/Test.sol", "contract RootStd {}\n");
    prj.add_lib("openzeppelin-contracts/lib/forge-std/src/Test.sol", "contract NestedStd {}\n");
    prj.add_lib(
        "openzeppelin-contracts/contracts/Own.sol",
        "import {NestedStd} from \"forge-std/Test.sol\"; contract Own is NestedStd {}\n",
    );
    prj.add_source(
        "Root.sol",
        "import {ERC20} from \"@openzeppelin/contracts/token/ERC20/ERC20.sol\"; import {RootStd} from \"forge-std/Test.sol\"; import {Own} from \"openzeppelin-contracts/Own.sol\"; contract Root is ERC20, RootStd, Own {}\n",
    );

    cmd.arg("remappings")
        .assert_success()
        .stdout_eq(str![[r#"
lib/openzeppelin-contracts/:forge-std/=lib/openzeppelin-contracts/lib/forge-std/src/
@openzeppelin/contracts/=lib/openzeppelin-contracts/contracts/
forge-std/=lib/forge-std/src/
openzeppelin-contracts/=lib/openzeppelin-contracts/contracts/

"#]])
        .stderr_eq("");
    cmd.forge_fuse().args(["build", "--force"]).assert_success().stderr_eq("");
    cmd.forge_fuse().arg("build").assert_success().stderr_eq("");
}

// A config passed with `FOUNDRY_CONFIG` configures only the project. Dependencies keep their own
// `foundry.toml`, so `--root` with an external config detects the same remappings as a build in the
// project. <https://github.com/foundry-rs/foundry/issues/18677>
#[forgetest]
fn external_config_keeps_dependency_remappings(prj: _, cmd: _) {
    let dep = prj.root().join("lib/dep");
    pretty_err(&dep, fs::create_dir_all(dep.join("contracts")));
    pretty_err(&dep, fs::create_dir_all(dep.join("lib/x")));
    pretty_err(
        &dep,
        fs::write(
            dep.join(Config::FILE_NAME),
            "[profile.default]\nsrc = \"contracts\"\nremappings = [\"@x/=lib/x/\"]\n",
        ),
    );
    pretty_err(&dep, fs::write(dep.join("lib/x/X.sol"), "library X {}\n"));
    pretty_err(
        &dep,
        fs::write(dep.join("contracts/D.sol"), "import \"@x/X.sol\";\nlibrary D {}\n"),
    );
    let external = tempfile::tempdir().unwrap();
    let config = external.path().join(Config::FILE_NAME);
    fs::write(&config, "[profile.default]\nsrc = \"src\"\nlibs = [\"lib\"]\n").unwrap();

    cmd.arg("remappings").assert_success().stdout_eq(str![[r#"
@x/=lib/dep/lib/x/
dep/=lib/dep/contracts/
x/=lib/dep/lib/x/

"#]]);
    cmd.forge_fuse().env("FOUNDRY_CONFIG", &config);
    cmd.args(["remappings", "--root"]).arg(prj.root()).assert_success().stdout_eq(str![[r#"
@x/=lib/dep/lib/x/
dep/=lib/dep/contracts/
x/=lib/dep/lib/x/

"#]]);
}

const ABSOLUTE_METADATA_PATH_WARNING: &str = "Warning: Solidity metadata contains absolute filesystem paths that may reveal information about your local system when published. Review the metadata before sharing or verifying these artifacts.\n";

#[forgetest]
fn unused_absolute_library_metadata_warns(prj: _, cmd: _) {
    let external = tempfile::tempdir().unwrap();
    let library = external.path().join("shared/src");
    fs::create_dir_all(&library).unwrap();
    fs::write(library.join("Unused.sol"), "contract Unused {}\n").unwrap();
    prj.add_source("Root.sol", "contract Root {} contract Other {}\n");
    prj.update_config(|config| config.libs = vec![external.path().to_path_buf()]);

    cmd.args(["build", "--no-lint"]).assert_success().stderr_eq(ABSOLUTE_METADATA_PATH_WARNING);
    let artifact_path = prj.root().join("out/Root.sol/Root.json");
    let artifact_bytes = fs::read(&artifact_path).unwrap();
    let artifact: ConfigurableContractArtifact = serde_json::from_slice(&artifact_bytes).unwrap();
    assert_eq!(
        artifact.metadata.unwrap().settings.remappings,
        vec![Remapping::from_str(&format!("shared/={}/", library.to_slash_lossy())).unwrap()]
    );

    cmd.forge_fuse()
        .args(["build", "--no-lint"])
        .assert_success()
        .stdout_eq(str![[r#"
No files changed, compilation skipped

"#]])
        .stderr_eq(ABSOLUTE_METADATA_PATH_WARNING);
    cmd.forge_fuse()
        .args(["build", "--no-lint", "--json"])
        .assert_json_stdout_with_status(
            true,
            str![[r#"
{"errors": [], "sources": {}, "contracts": {}, "build_infos": []}
"#]],
        )
        .stderr_eq(ABSOLUTE_METADATA_PATH_WARNING);
    cmd.forge_fuse()
        .args(["build", "--no-lint", "--quiet"])
        .assert_success()
        .stdout_eq("")
        .stderr_eq("");
    assert_eq!(fs::read(artifact_path).unwrap(), artifact_bytes);
    cmd.forge_fuse()
        .args(["build", "--no-lint", "--deny", "warnings"])
        .assert_success()
        .stderr_eq(ABSOLUTE_METADATA_PATH_WARNING);
}

#[forgetest]
fn absolute_source_metadata_warns_without_remappings(prj: _, cmd: _) {
    let external = tempfile::tempdir().unwrap();
    let source =
        foundry_common::fs::canonicalize_path(external.path()).unwrap().join("External.sol");
    fs::write(
        &source,
        "// SPDX-License-Identifier: MIT\npragma solidity >=0.8.0; contract External {}\n",
    )
    .unwrap();
    prj.update_config(|config| {
        config.src = external.path().to_path_buf();
        config.auto_detect_remappings = false;
    });
    cmd.args(["build", "--no-lint"]).assert_success().stderr_eq(ABSOLUTE_METADATA_PATH_WARNING);
    let artifact: ConfigurableContractArtifact = serde_json::from_slice(
        &fs::read(prj.root().join("out/External.sol/External.json")).unwrap(),
    )
    .unwrap();
    let metadata = artifact.metadata.unwrap();
    assert!(metadata.settings.remappings.is_empty());
    assert_eq!(
        metadata.sources.inner.into_keys().collect::<Vec<_>>(),
        vec![source.to_slash_lossy()]
    );
}

#[forgetest]
fn metadata_path_warning_recognizes_windows_paths(prj: _, cmd: _) {
    prj.add_source("Root.sol", "contract Root {}\n");
    let internal = format!("unused/={}/", prj.root().join("lib").to_slash_lossy());
    for (remapping, warning) in [
        ("unused/=C:/Users/alice/shared/", ABSOLUTE_METADATA_PATH_WARNING),
        (r"unused/=C:\Users\alice\shared\", ABSOLUTE_METADATA_PATH_WARNING),
        ("C:/Users/alice/dependency/:unused/=lib/", ABSOLUTE_METADATA_PATH_WARNING),
        (r"C:\Users\alice\dependency\:unused/=lib/", ABSOLUTE_METADATA_PATH_WARNING),
        (r"unused/=\\server\share\", ABSOLUTE_METADATA_PATH_WARNING),
        ("unused/=C:relative/", ""),
        ("src/:unused/=lib/", ""),
        ("s:/virtual/=lib/", ""),
        ("unused/=../shared/", ""),
        (internal.as_str(), ""),
    ] {
        prj.update_config(|config| {
            config.auto_detect_remappings = false;
            config.remappings = vec![Remapping::from_str(remapping).unwrap().into()];
        });
        cmd.forge_fuse()
            .args(["build", "--force", "--no-lint"])
            .assert_success()
            .stderr_eq(warning);
    }
}

#[forgetest]
fn virtual_import_alias_does_not_warn_about_metadata_paths(prj: _, cmd: _) {
    prj.add_lib("Dependency.sol", "contract Dependency {}\n");
    prj.add_source(
        "Root.sol",
        "import {Dependency} from \"/virtual/Dependency.sol\"; contract Root is Dependency {}\n",
    );
    for remapping in ["/virtual/=lib/", "src/:/virtual/=lib/"] {
        prj.update_config(|config| {
            config.auto_detect_remappings = false;
            config.remappings = vec![Remapping::from_str(remapping).unwrap().into()];
        });
        cmd.forge_fuse().args(["build", "--force", "--no-lint"]).assert_success().stderr_eq("");
        cmd.forge_fuse().args(["build", "--no-lint"]).assert_success().stderr_eq("");
        let artifact: ConfigurableContractArtifact =
            serde_json::from_slice(&fs::read(prj.root().join("out/Root.sol/Root.json")).unwrap())
                .unwrap();
        let metadata = artifact.metadata.unwrap();
        assert_eq!(metadata.settings.remappings, vec![Remapping::from_str(remapping).unwrap()]);
        assert_eq!(
            metadata.sources.inner.into_keys().collect::<Vec<_>>(),
            ["lib/Dependency.sol", "src/Root.sol"]
        );
    }
}

// Entries for the same path grant the union of their access, in any order.
#[forgetest_init]
fn same_path_fs_permissions_merge_in_any_order(prj: _, cmd: _) {
    prj.add_test(
        "FsPermissionsMerge.t.sol",
        r#"
        import {Test} from "forge-std/Test.sol";

        contract FsPermissionsMergeTest is Test {
            function testWriteFile() public {
                vm.writeFile("./data/new.txt", "hello");
                vm.removeFile("./data/new.txt");
            }
        }
    "#,
    );
    std::fs::create_dir_all(prj.root().join("data")).unwrap();

    for permissions in [
        vec![PathPermission::read("./data"), PathPermission::read_write("./data")],
        vec![PathPermission::read_write("./data"), PathPermission::read("./data")],
    ] {
        prj.update_config(|config| config.fs_permissions = FsPermissions::new(permissions));
        cmd.forge_fuse().args(["test", "--match-test", "testWriteFile"]).assert_success();
    }
}
