use super::*;
use crate::etherscan::EtherscanApiKey;
use similar_asserts::assert_eq;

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
            assert_eq!(Config::load().unwrap().solc, Some(SolcReq::Version(Version::new(0, 6, 6))),);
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
        jail.set_env("FOUNDRY_SYMBOLIC_UNBOUNDED", "true");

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
        assert!(config.symbolic.unbounded);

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
        let config = Config::load().expect("hyphenated profile with nested sections should work");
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
        assert_eq!(config.coverage.skip_files, vec!["test/**".to_string(), "lib/**".to_string()]);
        assert!(config.coverage.exclude_tests);
        Ok(())
    });
}
