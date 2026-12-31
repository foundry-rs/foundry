use super::*;
use similar_asserts::assert_eq;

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
            !cfg.warnings
                .iter()
                .any(|w| matches!(w, crate::Warning::UnknownKey { key, .. } if key == "network")),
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

// The error for an invalid requirement must only recommend requirements that parse.
#[test]
fn recommends_valid_version_requirements() {
    let parse = |version: &str| {
        serde_json::from_value::<CompilationRestrictions>(
            serde_json::json!({ "paths": "src/*.sol", "version": version }),
        )
    };

    let err = parse(">=0.8.11 <0.9.0").unwrap_err().to_string();
    let (_, examples) = err.split_once("Examples: ").unwrap();
    let examples = examples.split('\'').skip(1).step_by(2).collect::<Vec<_>>();
    assert_eq!(examples.len(), 3);
    for example in examples {
        parse(example).unwrap();
    }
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

fn assert_unknown_keys(warnings: &[Warning], profile_keys: &[&str], section_keys: &[(&str, &str)]) {
    let mut profiles = Vec::new();
    let mut sections = Vec::new();
    for warning in warnings {
        match warning {
            Warning::UnknownKey { key, .. } => profiles.push(key.as_str()),
            Warning::UnknownSectionKey { key, section, .. } => {
                sections.push((key.as_str(), section.as_str()))
            }
            _ => {}
        }
    }
    profiles.sort_unstable();
    sections.sort_unstable();
    assert_eq!(profiles, profile_keys);
    assert_eq!(sections, section_keys);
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

        assert_unknown_keys(
            &cfg.warnings,
            &["unknown_profile_key"],
            &[
                ("unknown_bind_json_key", "bind_json"),
                ("unknown_compilation_key", "compilation_restrictions"),
                ("unknown_compiler_profile_key", "additional_compiler_profiles"),
                ("unknown_doc_key", "doc"),
                ("unknown_fmt_key", "fmt"),
                ("unknown_fuzz_key", "fuzz"),
                ("unknown_invariant_key", "invariant"),
                ("unknown_lint_key", "lint"),
                ("unknown_mutation_key", "mutation"),
                ("unknown_nested_bind_json_key", "bind_json"),
                ("unknown_nested_doc_key", "doc"),
                ("unknown_nested_fmt_key", "fmt"),
                ("unknown_nested_fuzz_key", "fuzz"),
                ("unknown_nested_invariant_key", "invariant"),
                ("unknown_nested_lint_key", "lint"),
                ("unknown_nested_mutation_key", "mutation"),
                ("unknown_nested_symbolic_key", "symbolic"),
                ("unknown_nested_vyper_key", "vyper"),
                ("unknown_symbolic_key", "symbolic"),
                ("unknown_vyper_key", "vyper"),
            ],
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

        // Figment merges before validation, so both files' warnings name the local source.
        assert_unknown_keys(
            &cfg.warnings,
            &["unknown_base_profile_key", "unknown_local_profile_key"],
            &[
                ("unknown_base_fmt_key", "fmt"),
                ("unknown_base_lint_key", "lint"),
                ("unknown_local_fuzz_key", "fuzz"),
                ("unknown_local_lint_key", "lint"),
                ("unknown_local_restriction_key", "compilation_restrictions"),
            ],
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
                crate::Warning::UnknownSectionKey { key, section, .. } if section == "soldeer" => {
                    Some(key.as_str())
                }
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(soldeer_warnings, ["remapings_version"], "got: {:?}", cfg.warnings);

        Ok(())
    });
}
