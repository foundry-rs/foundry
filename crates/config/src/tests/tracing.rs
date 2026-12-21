use super::*;
use similar_asserts::assert_eq;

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
