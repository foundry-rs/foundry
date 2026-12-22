//! Zone contracts that Anvil installs for the active Tempo hardfork.

use super::*;
use tempo_contracts::{
    precompiles::{
        INITIAL_FACTORY_OWNER, ITIP20, IZoneFactory, InitialZoneFactoryAccount,
        ZONE_FACTORY_ADDRESS, initial_zone_factory_config, initial_zone_factory_state,
        t13_zone_factory_state, t14_zone_factory_state, t15_zone_factory_state,
    },
    zones::{ZoneDepositAddress, ZonePortal},
};

#[tokio::test(flavor = "multi_thread")]
async fn test_dev_account_creates_zone_and_deposits() {
    let (_api, handle) =
        spawn(NodeConfig::test_tempo().with_hardfork(Some(TempoHardfork::T15.into()))).await;
    let provider = handle.http_provider();
    let owner = handle.dev_accounts().next().unwrap();
    let factory = IZoneFactory::new(ZONE_FACTORY_ADDRESS, &provider);
    assert_eq!(factory.owner().call().await.unwrap(), owner);

    let portal = create_zone(&provider, owner).await;
    assert_eq!(factory.nextZoneId().call().await.unwrap(), 2);
    let zone = ZonePortal::new(portal, &provider);
    assert_eq!(zone.zoneId().call().await.unwrap(), 1);
    assert!(!zone.paused().call().await.unwrap());
    assert!(zone.isTokenEnabled(PATH_USD).call().await.unwrap());
    assert!(!zone.isTokenEnabled(ALPHA_USD).call().await.unwrap());

    deposit(&provider, handle.dev_accounts().nth(1).unwrap(), portal).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn test_zone_contracts_follow_hardfork() {
    for (hardfork, accounts) in [
        (TempoHardfork::T10, initial_zone_factory_state as fn(Address) -> _),
        (TempoHardfork::T12, initial_zone_factory_state),
        (TempoHardfork::T13, t13_zone_factory_state),
        (TempoHardfork::T14, t14_zone_factory_state),
        (TempoHardfork::T15, t15_zone_factory_state),
    ] {
        let (_api, handle) =
            spawn(NodeConfig::test_tempo().with_hardfork(Some(hardfork.into()))).await;
        let provider = handle.http_provider();
        let owner = handle.dev_accounts().next().unwrap();
        for InitialZoneFactoryAccount { address, code, storage } in accounts(owner) {
            assert_eq!(provider.get_code_at(address).await.unwrap(), code, "{hardfork} {address}");
            if let Some((slot, value)) = storage {
                assert_eq!(provider.get_storage_at(address, slot).await.unwrap(), value);
            }
        }
    }

    let (_api, handle) =
        spawn(NodeConfig::test_tempo().with_hardfork(Some(TempoHardfork::T9.into()))).await;
    let provider = handle.http_provider();
    for InitialZoneFactoryAccount { address, .. } in initial_zone_factory_state(Address::ZERO) {
        assert!(provider.get_code_at(address).await.unwrap().is_empty(), "{address}");
        assert_eq!(provider.get_storage_at(address, U256::ZERO).await.unwrap(), U256::ZERO);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn test_genesis_keeps_own_zone_factory() {
    let config = NodeConfig::test_tempo().with_hardfork(Some(TempoHardfork::T15.into()));
    let owner = config.genesis_accounts[1].address();
    let mut genesis = Genesis::default();
    genesis.alloc.extend(t14_zone_factory_state(owner).map(|account| {
        let storage = account.storage.into_iter().map(|(slot, value)| (slot.into(), value.into()));
        let info = GenesisAccount::default()
            .with_code(Some(account.code))
            .with_storage(Some(storage.collect()));
        (account.address, info)
    }));

    let (api, handle) = spawn(config.with_genesis(Some(genesis))).await;
    let provider = handle.http_provider();
    for reset in [false, true] {
        if reset {
            api.anvil_reset(None).await.unwrap();
        }
        for InitialZoneFactoryAccount { address, code, .. } in t15_zone_factory_state(owner) {
            assert_eq!(provider.get_code_at(address).await.unwrap(), code, "{address}");
        }
        assert_eq!(
            provider.get_storage_at(ZONE_FACTORY_ADDRESS, U256::ZERO).await.unwrap(),
            initial_zone_factory_config(owner)
        );
        create_zone(&provider, owner).await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn test_fork_upgrades_zone_runtimes_and_keeps_zones() {
    let (_api, origin) =
        spawn(NodeConfig::test_tempo().with_hardfork(Some(TempoHardfork::T14.into()))).await;
    let provider = origin.http_provider();
    let dev = origin.dev_accounts().next().unwrap();
    let portal = create_zone(&provider, dev).await;
    let owner = Address::random();
    let receipt = IZoneFactory::new(ZONE_FACTORY_ADDRESS, &provider)
        .transferOwnership(owner)
        .from(dev)
        .send()
        .await
        .unwrap()
        .get_receipt()
        .await
        .unwrap();
    assert!(receipt.status());

    let (api, handle) = spawn(
        NodeConfig::test_tempo()
            .with_eth_rpc_url(Some(origin.http_endpoint()))
            .with_hardfork(Some(TempoHardfork::T15.into())),
    )
    .await;
    let provider = handle.http_provider();
    let factory = IZoneFactory::new(ZONE_FACTORY_ADDRESS, &provider);
    for reset in [false, true] {
        if reset {
            api.anvil_reset(Some(Forking {
                json_rpc_url: Some(origin.http_endpoint()),
                block_number: None,
            }))
            .await
            .unwrap();
        }
        for InitialZoneFactoryAccount { address, code, .. } in t15_zone_factory_state(owner) {
            assert_eq!(provider.get_code_at(address).await.unwrap(), code, "{address}");
        }
        assert_eq!(factory.owner().call().await.unwrap(), owner);
        assert_eq!(factory.nextZoneId().call().await.unwrap(), 2);
        deposit(&provider, dev, portal).await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn test_fork_without_hardfork_keeps_zone_contracts() {
    let (_api, origin) =
        spawn(NodeConfig::test_tempo().with_hardfork(Some(TempoHardfork::T15.into()))).await;
    let owner = origin.dev_accounts().next().unwrap();
    let (_api, handle) =
        spawn(NodeConfig::test_tempo().with_eth_rpc_url(Some(origin.http_endpoint()))).await;
    let provider = handle.http_provider();
    for InitialZoneFactoryAccount { address, code, .. } in t15_zone_factory_state(owner) {
        assert_eq!(provider.get_code_at(address).await.unwrap(), code, "{address}");
    }
    assert_eq!(
        provider.get_storage_at(ZONE_FACTORY_ADDRESS, U256::ZERO).await.unwrap(),
        initial_zone_factory_config(owner)
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn test_fork_keeps_later_zone_runtimes() {
    let (_api, origin) =
        spawn(NodeConfig::test_tempo().with_hardfork(Some(TempoHardfork::T15.into()))).await;
    let (_api, handle) = spawn(
        NodeConfig::test_tempo()
            .with_eth_rpc_url(Some(origin.http_endpoint()))
            .with_hardfork(Some(TempoHardfork::T14.into())),
    )
    .await;
    let provider = handle.http_provider();
    let [_factory, portal, ..] = t15_zone_factory_state(Address::ZERO);
    assert_eq!(provider.get_code_at(portal.address).await.unwrap(), portal.code);
}

#[tokio::test(flavor = "multi_thread")]
async fn test_fork_before_zones_installs_them() {
    let (_api, origin) =
        spawn(NodeConfig::test_tempo().with_hardfork(Some(TempoHardfork::T9.into()))).await;
    let (_api, handle) = spawn(
        NodeConfig::test_tempo()
            .with_eth_rpc_url(Some(origin.http_endpoint()))
            .with_hardfork(Some(TempoHardfork::T15.into())),
    )
    .await;
    let provider = handle.http_provider();
    for InitialZoneFactoryAccount { address, code, .. } in
        t15_zone_factory_state(INITIAL_FACTORY_OWNER)
    {
        assert_eq!(provider.get_code_at(address).await.unwrap(), code, "{address}");
    }
    assert_eq!(
        provider.get_storage_at(ZONE_FACTORY_ADDRESS, U256::ZERO).await.unwrap(),
        initial_zone_factory_config(INITIAL_FACTORY_OWNER)
    );
}

/// Creates zone 1, an open PathUSD zone run by `owner`, and returns its portal.
async fn create_zone(provider: &RetryProvider, owner: Address) -> Address {
    let factory = IZoneFactory::new(ZONE_FACTORY_ADDRESS, provider);
    let receipt = factory
        .createZone(IZoneFactory::CreateZoneParams {
            initialToken: PATH_USD,
            accessMode: false,
            gatewayMode: false,
            allowedAccounts: vec![],
            zoneGateways: vec![],
            admin: owner,
            sequencers: vec![owner],
            threshold: 1,
            rpcUrl: String::new(),
        })
        .from(owner)
        .send()
        .await
        .unwrap()
        .get_receipt()
        .await
        .unwrap();
    assert!(receipt.status());
    factory.zones(1).call().await.unwrap().portal
}

/// Transfers PathUSD to a TIP-1094 deposit address of zone 1, which queues a deposit in `portal`.
async fn deposit(provider: &RetryProvider, from: Address, portal: Address) {
    let amount = U256::from(1_000_000);
    let destination =
        ZoneDepositAddress { zone_id: 1, version: 1, ciphertext: Default::default() }.encode();
    let token = ITIP20::new(PATH_USD, provider);
    let receipt = token
        .transfer(destination, amount)
        .from(from)
        .send()
        .await
        .unwrap()
        .get_receipt()
        .await
        .unwrap();
    assert!(receipt.status());
    assert_eq!(token.balanceOf(portal).call().await.unwrap(), amount);
    assert_eq!(ZonePortal::new(portal, provider).depositCount().call().await.unwrap(), 1);
}
