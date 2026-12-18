use super::*;
use crate::{
    NamedChain::Moonbeam,
    endpoints::{RpcAuth, RpcEndpointConfig, RpcEndpointType},
    etherscan::ResolvedEtherscanConfigs,
};
use similar_asserts::assert_eq;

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
                    RpcEndpointUrl::Url("https://eth-mainnet.alchemyapi.io/v2/123455".to_string())
                ),
                (
                    "mainnet_2",
                    RpcEndpointUrl::Url("https://eth-mainnet.alchemyapi.io/v2/123456".to_string())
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
    let endpoint =
        mesc::query::get_endpoint_by_network(&config, "50104", Some("foundry")).unwrap().unwrap();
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
    let endpoint =
        mesc::query::get_endpoint_by_network(&config, "50104", Some("foundry")).unwrap().unwrap();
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
