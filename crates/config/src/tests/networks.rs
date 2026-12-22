use super::*;
use foundry_evm_hardforks::{TempoHardfork, latest_active_tempo_hardfork};
use similar_asserts::assert_eq;

#[cfg(feature = "base")]
use foundry_evm_hardforks::BaseUpgrade;

#[test]
fn hardfork_overrides_spec_id() {
    let config =
        Config { hardfork: Some(FoundryHardfork::Tempo(TempoHardfork::T3)), ..Config::default() };

    assert_eq!(config.evm_spec_id::<TempoHardfork>(), TempoHardfork::T3);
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
        assert_eq!(config.initial_balance, U256::ZERO);

        jail.create_file(
            "foundry.toml",
            r#"
                [profile.default]
                network = "tempo"
                initial_balance = "0xffffffffffffffffffffffff"
            "#,
        )?;
        assert_eq!(Config::load().unwrap().initial_balance, Config::default().initial_balance);

        jail.set_env("FOUNDRY_INITIAL_BALANCE", "0x10");
        assert_eq!(Config::load().unwrap().initial_balance, U256::from(16));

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
        assert_eq!(config.hardfork.as_ref().and_then(FoundryHardfork::namespace), Some("monad"));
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
