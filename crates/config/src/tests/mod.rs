//! Config loading and serialization tests.

use super::*;
use crate::{
    cache::{CachedChains, CachedEndpoints},
    fmt::IndentStyle,
    providers::{DAPP_ENV_COMPAT, DappEnvCompatProvider, ProjectRootErrorProvider},
};
use figment::{
    Error, Figment, Metadata, Provider,
    error::Kind::InvalidType,
    providers::{Format, Serialized, Toml},
    value::{Dict, Map, Value},
};
use foundry_compilers::artifacts::{
    ModelCheckerEngine, ModelCheckerTarget, YulDetails, remappings::Remapping,
};
use semver::Version;
use similar_asserts::assert_eq;
use soldeer_core::remappings::RemappingsLocation;
use std::{collections::BTreeSet, io, num::NonZeroUsize};
use tempfile::tempdir;

mod compiler;
mod inheritance;
mod networks;
mod paths;
mod profiles;
mod rpc;
mod tracing;
mod warnings;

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
            Config { gas_limit: gas.into(), ..Config::default().normalized_optimizer_settings() }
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
                jail.create_file("foundry.toml", &format!("[profile.default]\n{key} = {value:?}"))?;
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

        let figment =
            Config::figment_with_root(jail.directory()).merge(("etherscan_api_key", "USER_KEY"));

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
        assert!(err.contains("expected a version string or a table with a `version` key"), "{err}");
        assert!(!err.contains("untagged enum"), "{err}");

        Ok(())
    });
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
    let figment =
        Figment::from(ProjectRootErrorProvider(io::Error::from(io::ErrorKind::PermissionDenied)))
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

#[test]
fn options_override_environment_variables() {
    for profile in ["default", "ci"] {
        figment::Jail::expect_with(|jail| {
            jail.create_file(
                "foundry.toml",
                "[profile.default]\noptimizer_runs = 1\ngas_limit = 1\n[profile.ci]\n",
            )?;
            jail.set_env("FOUNDRY_PROFILE", profile);
            jail.set_env("FOUNDRY_OPTIMIZER_RUNS", "2");
            jail.set_env("FOUNDRY_FUZZ_RUNS", "2");
            jail.set_env("FOUNDRY_ETHERSCAN_API_KEY", "env");
            jail.set_env("DAPP_TEST_GAS_LIMIT", "2");

            let values = |config: Config| {
                (
                    config.optimizer_runs,
                    config.fuzz.runs,
                    config.etherscan_api_key,
                    config.gas_limit.0,
                )
            };
            let config = Config::load().unwrap();
            assert_eq!(values(config), (Some(2), 2, Some("env".to_string()), 2));

            let option = |key: &str, value: Value| Serialized::default(key, value).profile(profile);
            let figment = Config::figment()
                .merge(option("optimizer_runs", 3.into()))
                .merge(option("fuzz.runs", 3.into()))
                .merge(option("etherscan_api_key", "option".into()))
                .merge(option("gas_limit", 3.into()));
            let config = Config::from_provider(figment).unwrap();
            assert_eq!(values(config), (Some(3), 3, Some("option".to_string()), 3));

            Ok(())
        });
    }
}

#[test]
fn option_env_fallbacks_rank_below_foundry_env() {
    figment::Jail::expect_with(|jail| {
        jail.set_env("ETH_RPC_URL", "http://fallback");
        jail.set_env("CHAIN", "mainnet");
        jail.set_env("VERIFIER_API_KEY", "fallback");
        let outranks = || {
            [
                Config::option_outranks_env(
                    "eth_rpc_url",
                    &"http://fallback".to_string(),
                    "ETH_RPC_URL",
                ),
                Config::option_outranks_env("chain_id", &Chain::mainnet(), "CHAIN"),
                Config::option_outranks_env(
                    "etherscan_api_key",
                    &"fallback".to_string(),
                    "VERIFIER_API_KEY",
                ),
            ]
        };
        assert_eq!(outranks(), [true; 3]);

        // This one isn't a `FOUNDRY_` variable either.
        jail.set_env("ETHERSCAN_API_KEY", "other");
        assert_eq!(outranks(), [true; 3]);

        jail.set_env("FOUNDRY_ETH_RPC_URL", "http://foundry");
        jail.set_env("FOUNDRY_CHAIN", "10");
        jail.set_env("FOUNDRY_ETHERSCAN_API_KEY", "foundry");
        assert_eq!(outranks(), [false; 3]);

        // Any other value was passed on the command line.
        assert!(Config::option_outranks_env(
            "eth_rpc_url",
            &"http://option".to_string(),
            "ETH_RPC_URL"
        ));
        assert!(Config::option_outranks_env("chain_id", &Chain::from_id(137), "CHAIN"));

        Ok(())
    });
}

#[test]
fn empty_foundry_solc_version_keeps_toml_solc() {
    assert_empty_solc_version_keeps_toml_solc("FOUNDRY_SOLC_VERSION");
}

#[test]
fn empty_dapp_solc_version_keeps_toml_solc() {
    assert_empty_solc_version_keeps_toml_solc("DAPP_SOLC_VERSION");
}

// Both variables are read directly, outside the prefixed environment providers.
fn assert_empty_solc_version_keeps_toml_solc(key: &str) {
    figment::Jail::expect_with(|jail| {
        jail.create_file("foundry.toml", "[profile.default]\nsolc = \"0.8.20\"\n")?;
        jail.set_env(key, "");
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
