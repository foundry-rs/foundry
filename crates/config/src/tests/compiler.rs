use super::*;
use foundry_compilers::{
    artifacts::vyper::{VyperOptimizationLevel, VyperOptimizationMode, VyperVenomSettings},
    cache::SOLIDITY_FILES_CACHE_FILENAME,
    compilers::multi::MultiCompiler,
};
use similar_asserts::assert_eq;
use std::collections::BTreeMap;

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
                targets: Some(vec![ModelCheckerTarget::Assert, ModelCheckerTarget::OutOfBounds]),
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
                targets: Some(vec![ModelCheckerTarget::Assert, ModelCheckerTarget::OutOfBounds]),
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
            outputs["*"].iter().any(|output| output == "evm.deployedBytecode.functionDebugData"),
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
fn restrictions_cover_inputs_and_imports() {
    let directory = tempdir().unwrap();
    let mut config = Config::with_root(directory.path()).sanitized();
    config.remappings = vec![Remapping::from_str("@test/=test/../test/").unwrap().into()];
    let lib = config.root.join("lib/dep");
    for (file, source) in [
        (config.src.join("Foo.sol"), "import '../lib/dep/Used.sol';"),
        (config.test.join("Foo.t.sol"), "import '../src/Foo.sol'; import '@test/Util.sol';"),
        (config.test.join("Util.sol"), "contract Util {}"),
        (lib.join("Used.sol"), "contract Used {}"),
        (lib.join("Unused.sol"), "contract Unused {}"),
    ] {
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(file, source).unwrap();
    }
    let foo = config.src.join("Foo.sol");
    let used = lib.join("Used.sol");
    // The remapping makes the import another source than the input file.
    let imported = config.root.join("test/../test/Util.sol");
    let [test, util] = ["Foo.t.sol", "Util.sol"].map(|file| config.test.join(file));
    let compiler = MultiCompiler::new(None, None).unwrap();

    for (globs, expected) in [
        (&["src/**"][..], &[&foo][..]),
        (&["src/Foo.sol", "./src/F*.sol"], &[&foo]),
        (&["lib/**"], &[&used]),
        (&["src/**", "lib/**"], &[&used, &foo]),
        // A file name matches in every directory.
        (&["Used.sol"], &[&used]),
        (&["src/Missing.sol"], &[]),
        (&["test/**"], &[&imported, &test, &util]),
    ] {
        config.compilation_restrictions = globs
            .iter()
            .map(|glob| toml::from_str(&format!("paths = '{glob}'\nvia_ir = true")).unwrap())
            .collect();
        let project =
            config.create_project_with_compiler(|| Ok(compiler.clone()), false, true).unwrap();
        assert!(project.restrictions.keys().eq(expected.iter().copied()), "{globs:?}");
    }
}
