//! tests for custom anvil endpoints

use crate::{
    abi::{self, BUSD, Greeter, Multicall},
    fork::fork_config,
    utils::http_provider_with_signer,
};
use alloy_chains::NamedChain;
use alloy_consensus::{SignableTransaction, TxEip1559};
use alloy_eips::{eip2718::Decodable2718, eip4788::BEACON_ROOTS_ADDRESS};
use alloy_genesis::{ChainConfig, Genesis};
use alloy_network::{
    AnyNetwork, EthereumWallet, ReceiptResponse, TransactionBuilder, TxSignerSync,
};
use alloy_primitives::{
    Address, B256, Bytes, TxKind, U256, address, b256, bytes, fixed_bytes, keccak256,
};
use alloy_provider::{Provider, ext::TxPoolApi};
use alloy_rpc_types::{
    BlockId, BlockNumberOrTag, TransactionRequest,
    anvil::{
        ForkedNetwork, Forking, Metadata, MineOptions, NodeEnvironment, NodeForkConfig, NodeInfo,
    },
    trace::parity::TraceType,
};
use alloy_serde::WithOtherFields;
use anvil::{
    NodeConfig,
    eth::{
        api::CLIENT_VERSION, error::BlockchainError, fees::INITIAL_BASE_FEE,
        pool::transactions::PoolTransaction,
    },
    spawn,
};
use anvil_core::{
    eth::{EthRequest, transaction::PendingTransaction},
    types::{ReorgOptions, TransactionData},
};
use anvil_rpc::error::RpcError;
use foundry_common::{
    provider::redact_url,
    version::{COMMIT_SHA, SEMVER_VERSION},
};
use foundry_evm_hardforks::EthereumHardfork;
use foundry_evm_networks::NetworkConfigs;
use foundry_primitives::{FoundryTxEnvelope, FoundryTxReceipt};
use futures::{FutureExt, StreamExt};
use tempo_hardfork::TempoHardfork;

use std::{
    str::FromStr,
    sync::Arc,
    time::{Duration, SystemTime},
};

#[tokio::test(flavor = "multi_thread")]
async fn fork_resets_allow_celo_as_a_non_monad_source() {
    let (_ethereum_api, ethereum_origin) = spawn(NodeConfig::test()).await;
    let (_celo_api, celo_origin) = spawn(
        NodeConfig::test()
            .with_chain_id(Some(NamedChain::Celo as u64))
            .with_networks(NetworkConfigs::with_celo()),
    )
    .await;

    let (ethereum_fork, _) = spawn(
        NodeConfig::test()
            .with_no_storage_caching(true)
            .with_eth_rpc_url(Some(ethereum_origin.http_endpoint()))
            .with_fork_block_number(Some(0u64)),
    )
    .await;
    ethereum_fork
        .anvil_reset(Some(Forking {
            json_rpc_url: Some(celo_origin.http_endpoint()),
            block_number: Some(0),
        }))
        .await
        .unwrap();
    let node_info = ethereum_fork.anvil_node_info().await.unwrap();
    assert_eq!(node_info.network.as_deref(), Some("ethereum"));
    assert_eq!(node_info.fork_config.fork_url, Some(redact_url(&celo_origin.http_endpoint())));

    let (celo_fork, _) = spawn(
        NodeConfig::test()
            .with_no_storage_caching(true)
            .with_eth_rpc_url(Some(celo_origin.http_endpoint()))
            .with_fork_block_number(Some(0u64)),
    )
    .await;
    celo_fork
        .anvil_reset(Some(Forking {
            json_rpc_url: Some(ethereum_origin.http_endpoint()),
            block_number: Some(0),
        }))
        .await
        .unwrap();
    let node_info = celo_fork.anvil_node_info().await.unwrap();
    assert_eq!(node_info.network.as_deref(), Some("celo"));
    assert_eq!(node_info.fork_config.fork_url, Some(redact_url(&ethereum_origin.http_endpoint())));
}

#[tokio::test(flavor = "multi_thread")]
async fn nested_custom_chain_celo_fork_preserves_execution_profile() {
    let custom_chain_id = 98_765_432u64;
    let (origin_api, origin) = spawn(
        NodeConfig::test()
            .with_chain_id(Some(custom_chain_id))
            .with_networks(NetworkConfigs::with_celo()),
    )
    .await;
    assert_eq!(origin_api.anvil_node_info().await.unwrap().network.as_deref(), Some("celo"));

    let (nested_api, _) = spawn(
        NodeConfig::test()
            .with_no_storage_caching(true)
            .with_eth_rpc_url(Some(origin.http_endpoint()))
            .with_fork_block_number(Some(0u64)),
    )
    .await;

    assert_eq!(nested_api.anvil_node_info().await.unwrap().network.as_deref(), Some("celo"));
    assert_eq!(
        nested_api.config().unwrap().current.precompiles.get("celo transfer"),
        Some(&Address::with_last_byte(0xfd))
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn fork_fee_rules_follow_exact_endpoint_hardfork() {
    let (_origin_api, origin_handle) =
        spawn(NodeConfig::test().with_hardfork(Some(EthereumHardfork::Berlin.into()))).await;
    let (fork_api, _) = spawn(
        NodeConfig::test()
            .with_no_storage_caching(true)
            .with_base_fee(Some(INITIAL_BASE_FEE))
            .with_eth_rpc_url(Some(origin_handle.http_endpoint()))
            .with_fork_block_number(Some(0u64)),
    )
    .await;

    let info = fork_api.anvil_node_info().await.unwrap();
    assert_eq!(info.hard_fork, "Berlin");
    assert_eq!(info.environment.base_fee, 0);
    assert_eq!(fork_api.base_fee().unwrap(), None);
}

#[tokio::test(flavor = "multi_thread")]
async fn can_set_gas_price() {
    let (api, handle) =
        spawn(NodeConfig::test().with_hardfork(Some(EthereumHardfork::Berlin.into()))).await;
    let provider = handle.http_provider();

    let gas_price = U256::from(1337);
    api.anvil_set_min_gas_price(gas_price).await.unwrap();
    assert_eq!(gas_price.to::<u128>(), provider.get_gas_price().await.unwrap());
}

#[tokio::test(flavor = "multi_thread")]
async fn can_set_block_gas_limit() {
    let (api, _) =
        spawn(NodeConfig::test().with_hardfork(Some(EthereumHardfork::Berlin.into()))).await;

    let block_gas_limit = U256::from(1337);
    assert!(api.evm_set_block_gas_limit(block_gas_limit).unwrap());
    // Mine a new block, and check the new block gas limit
    api.mine_one().await.unwrap();
    let latest_block = api.block_by_number(BlockNumberOrTag::Latest).await.unwrap().unwrap();
    assert_eq!(block_gas_limit.to::<u64>(), latest_block.header.gas_limit);
}

// Ref <https://github.com/foundry-rs/foundry/issues/2341>
#[tokio::test(flavor = "multi_thread")]
async fn can_set_storage() {
    let (api, _handle) = spawn(NodeConfig::test()).await;
    let s = r#"{"jsonrpc": "2.0", "method": "hardhat_setStorageAt", "id": 1, "params": ["0xe9e7CEA3DedcA5984780Bafc599bD69ADd087D56", "0xa6eef7e35abe7026729641147f7915573c7e97b47efa546f5f6e3230263bcb49", "0x0000000000000000000000000000000000000000000000000000000000003039"]}"#;
    let req = serde_json::from_str::<EthRequest>(s).unwrap();
    let EthRequest::SetStorageAt(addr, slot, val) = req.clone() else { unreachable!() };

    api.execute(req).await;

    let storage_value = api.storage_at(addr, slot, None).await.unwrap();
    assert_eq!(val, storage_value);
}

#[tokio::test(flavor = "multi_thread")]
async fn can_impersonate_account() {
    let (api, handle) = spawn(NodeConfig::test()).await;

    let provider = handle.http_provider();

    let impersonate = Address::random();
    let to = Address::random();
    let val = U256::from(1337);
    let funding = U256::from(1e18 as u64);
    // fund the impersonated account
    api.anvil_set_balance(impersonate, funding).await.unwrap();

    let balance = api.balance(impersonate, None).await.unwrap();
    assert_eq!(balance, funding);

    let tx = TransactionRequest::default().with_from(impersonate).with_to(to).with_value(val);
    let tx = WithOtherFields::new(tx);

    let res = provider.send_transaction(tx.clone()).await;
    res.unwrap_err();

    api.anvil_impersonate_account(impersonate).await.unwrap();
    assert!(api.accounts().unwrap().contains(&impersonate));

    let res = provider.send_transaction(tx.clone()).await.unwrap().get_receipt().await.unwrap();
    assert_eq!(res.from, impersonate);

    let nonce = provider.get_transaction_count(impersonate).await.unwrap();
    assert_eq!(nonce, 1);

    let balance = provider.get_balance(to).await.unwrap();
    assert_eq!(balance, val);

    api.anvil_stop_impersonating_account(impersonate).await.unwrap();
    let res = provider.send_transaction(tx).await;
    res.unwrap_err();
}

#[tokio::test(flavor = "multi_thread")]
async fn can_auto_impersonate_account() {
    let (api, handle) = spawn(NodeConfig::test()).await;

    let provider = handle.http_provider();

    let impersonate = Address::random();
    let to = Address::random();
    let val = U256::from(1337);
    let funding = U256::from(1e18 as u64);
    // fund the impersonated account
    api.anvil_set_balance(impersonate, funding).await.unwrap();

    let balance = api.balance(impersonate, None).await.unwrap();
    assert_eq!(balance, funding);

    let tx = TransactionRequest::default().with_from(impersonate).with_to(to).with_value(val);
    let tx = WithOtherFields::new(tx);

    let res = provider.send_transaction(tx.clone()).await;
    res.unwrap_err();

    api.anvil_auto_impersonate_account(true).await.unwrap();

    let res = provider.send_transaction(tx.clone()).await.unwrap().get_receipt().await.unwrap();
    assert_eq!(res.from, impersonate);

    let nonce = provider.get_transaction_count(impersonate).await.unwrap();
    assert_eq!(nonce, 1);

    let balance = provider.get_balance(to).await.unwrap();
    assert_eq!(balance, val);

    api.anvil_auto_impersonate_account(false).await.unwrap();
    let res = provider.send_transaction(tx).await;
    res.unwrap_err();

    // explicitly impersonated accounts get returned by `eth_accounts`
    api.anvil_impersonate_account(impersonate).await.unwrap();
    assert!(api.accounts().unwrap().contains(&impersonate));
}

#[tokio::test(flavor = "multi_thread")]
async fn can_impersonate_contract() {
    let (api, handle) = spawn(NodeConfig::test()).await;

    let provider = handle.http_provider();

    let greeter_contract = Greeter::deploy(&provider, "Hello World!".to_string()).await.unwrap();
    let impersonate = greeter_contract.address().to_owned();

    let to = Address::random();
    let val = U256::from(1337);

    // // fund the impersonated account
    api.anvil_set_balance(impersonate, U256::from(1e18 as u64)).await.unwrap();

    let tx = TransactionRequest::default().with_from(impersonate).to(to).with_value(val);
    let tx = WithOtherFields::new(tx);

    let res = provider.send_transaction(tx.clone()).await;
    res.unwrap_err();

    let greeting = greeter_contract.greet().call().await.unwrap();
    assert_eq!("Hello World!", greeting);

    api.anvil_impersonate_account(impersonate).await.unwrap();

    let res = provider.send_transaction(tx.clone()).await.unwrap().get_receipt().await.unwrap();
    assert_eq!(res.from, impersonate);

    let balance = provider.get_balance(to).await.unwrap();
    assert_eq!(balance, val);

    api.anvil_stop_impersonating_account(impersonate).await.unwrap();
    let res = provider.send_transaction(tx).await;
    res.unwrap_err();

    let greeting = greeter_contract.greet().call().await.unwrap();
    assert_eq!("Hello World!", greeting);
}

#[tokio::test(flavor = "multi_thread")]
async fn can_impersonate_gnosis_safe() {
    let (api, handle) = spawn(fork_config()).await;
    let provider = handle.http_provider();

    // <https://help.safe.global/en/articles/40824-i-don-t-remember-my-safe-address-where-can-i-find-it>
    let safe = address!("0xA063Cb7CFd8E57c30c788A0572CBbf2129ae56B6");

    let code = provider.get_code_at(safe).await.unwrap();
    assert!(!code.is_empty());

    api.anvil_impersonate_account(safe).await.unwrap();

    let code = provider.get_code_at(safe).await.unwrap();
    assert!(!code.is_empty());

    let balance = U256::from(1e18 as u64);
    // fund the impersonated account
    api.anvil_set_balance(safe, balance).await.unwrap();

    let on_chain_balance = provider.get_balance(safe).await.unwrap();
    assert_eq!(on_chain_balance, balance);

    api.anvil_stop_impersonating_account(safe).await.unwrap();

    let code = provider.get_code_at(safe).await.unwrap();
    // code is added back after stop impersonating
    assert!(!code.is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn can_impersonate_multiple_accounts() {
    let (api, handle) = spawn(NodeConfig::test()).await;
    let provider = handle.http_provider();

    let impersonate0 = Address::random();
    let impersonate1 = Address::random();
    let to = Address::random();

    let val = U256::from(1337);
    let funding = U256::from(1e18 as u64);
    // fund the impersonated accounts
    api.anvil_set_balance(impersonate0, funding).await.unwrap();
    api.anvil_set_balance(impersonate1, funding).await.unwrap();

    let tx = TransactionRequest::default().with_from(impersonate0).to(to).with_value(val);
    let tx = WithOtherFields::new(tx);

    api.anvil_impersonate_account(impersonate0).await.unwrap();
    api.anvil_impersonate_account(impersonate1).await.unwrap();

    let res0 = provider.send_transaction(tx.clone()).await.unwrap().get_receipt().await.unwrap();
    assert_eq!(res0.from, impersonate0);

    let nonce = provider.get_transaction_count(impersonate0).await.unwrap();
    assert_eq!(nonce, 1);

    let receipt = provider.get_transaction_receipt(res0.transaction_hash).await.unwrap().unwrap();
    assert_eq!(res0.inner, receipt.inner);

    let res1 = provider
        .send_transaction(tx.with_from(impersonate1))
        .await
        .unwrap()
        .get_receipt()
        .await
        .unwrap();

    assert_eq!(res1.from, impersonate1);

    let nonce = provider.get_transaction_count(impersonate1).await.unwrap();
    assert_eq!(nonce, 1);

    let receipt = provider.get_transaction_receipt(res1.transaction_hash).await.unwrap().unwrap();
    assert_eq!(res1.inner, receipt.inner);

    assert_ne!(res0.inner, res1.inner);
}

#[tokio::test(flavor = "multi_thread")]
async fn can_mine_manually() {
    let (api, handle) = spawn(NodeConfig::test()).await;
    let provider = handle.http_provider();

    let start_num = provider.get_block_number().await.unwrap();

    for (idx, _) in std::iter::repeat_n((), 10).enumerate() {
        api.evm_mine(None).await.unwrap();
        let num = provider.get_block_number().await.unwrap();
        assert_eq!(num, start_num + idx as u64 + 1);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn get_last_block_wall_time_updates_after_mining() {
    let before_spawn =
        SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).unwrap().as_millis() as u64;
    let (api, handle) = spawn(NodeConfig::test()).await;
    let provider = handle.http_provider();
    let genesis_wall_time: u64 =
        provider.raw_request("anvil_getLastBlockWallTime".into(), ()).await.unwrap();
    let after_spawn =
        SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).unwrap().as_millis() as u64;
    assert!((before_spawn..=after_spawn).contains(&genesis_wall_time));

    api.evm_set_time(api.backend.time().current_call_timestamp() + 60).unwrap();
    let unchanged_wall_time: u64 =
        provider.raw_request("anvil_getLastBlockWallTime".into(), ()).await.unwrap();
    assert_eq!(unchanged_wall_time, genesis_wall_time);

    tokio::time::sleep(Duration::from_millis(2)).await;
    let before_mining =
        SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).unwrap().as_millis() as u64;
    api.mine_one().await.unwrap();

    let block_wall_time: u64 =
        provider.raw_request("anvil_getLastBlockWallTime".into(), ()).await.unwrap();
    let after_mining =
        SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).unwrap().as_millis() as u64;
    assert!((before_mining..=after_mining).contains(&block_wall_time));
}

#[tokio::test(flavor = "multi_thread")]
async fn test_set_next_timestamp() {
    let (api, handle) = spawn(NodeConfig::test()).await;
    let provider = handle.http_provider();

    let now = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).unwrap();

    let next_timestamp = now + Duration::from_secs(60);

    // mock timestamp
    api.evm_set_next_block_timestamp(next_timestamp.as_secs()).unwrap();

    api.evm_mine(None).await.unwrap();

    let block = provider.get_block(BlockId::default()).await.unwrap().unwrap();

    assert_eq!(block.header.number, 1);
    assert_eq!(block.header.timestamp, next_timestamp.as_secs());

    api.evm_mine(None).await.unwrap();

    let next = provider.get_block(BlockId::default()).await.unwrap().unwrap();
    assert_eq!(next.header.number, 2);

    assert!(next.header.timestamp >= block.header.timestamp);
}

#[tokio::test(flavor = "multi_thread")]
async fn test_evm_set_time() {
    let (api, handle) = spawn(NodeConfig::test()).await;
    let provider = handle.http_provider();

    let now = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).unwrap();

    let timestamp = now + Duration::from_secs(120);

    // mock timestamp
    api.evm_set_time(timestamp.as_secs()).unwrap();

    // mine a block
    api.evm_mine(None).await.unwrap();
    let block = provider.get_block(BlockId::default()).await.unwrap().unwrap();

    assert!(block.header.timestamp >= timestamp.as_secs());

    api.evm_mine(None).await.unwrap();
    let next = provider.get_block(BlockId::default()).await.unwrap().unwrap();

    assert!(next.header.timestamp >= block.header.timestamp);
}

#[tokio::test(flavor = "multi_thread")]
async fn test_evm_set_time_in_past() {
    let (api, handle) = spawn(NodeConfig::test()).await;
    let provider = handle.http_provider();

    let now = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).unwrap();

    let timestamp = now - Duration::from_secs(120);

    // mock timestamp
    api.evm_set_time(timestamp.as_secs()).unwrap();

    // mine a block
    api.evm_mine(None).await.unwrap();
    let block = provider.get_block(BlockId::default()).await.unwrap().unwrap();

    assert!(block.header.timestamp >= timestamp.as_secs());
    assert!(block.header.timestamp < now.as_secs());
}

#[tokio::test(flavor = "multi_thread")]
async fn test_timestamp_interval() {
    let (api, handle) = spawn(NodeConfig::test()).await;
    let provider = handle.http_provider();

    api.evm_mine(None).await.unwrap();
    let interval = 10;

    for _ in 0..5 {
        let block = provider.get_block(BlockId::default()).await.unwrap().unwrap();

        // mock timestamp
        api.evm_set_block_timestamp_interval(interval).unwrap();
        api.evm_mine(None).await.unwrap();

        let new_block = provider.get_block(BlockId::default()).await.unwrap().unwrap();

        assert_eq!(new_block.header.timestamp, block.header.timestamp + interval);
    }

    let block = provider.get_block(BlockId::default()).await.unwrap().unwrap();

    let next_timestamp = block.header.timestamp + 50;
    api.evm_set_next_block_timestamp(next_timestamp).unwrap();

    api.evm_mine(None).await.unwrap();
    let block = provider.get_block(BlockId::default()).await.unwrap().unwrap();
    assert_eq!(block.header.timestamp, next_timestamp);

    api.evm_mine(None).await.unwrap();

    let block = provider.get_block(BlockId::default()).await.unwrap().unwrap();
    // interval also works after setting the next timestamp manually
    assert_eq!(block.header.timestamp, next_timestamp + interval);

    assert!(api.evm_remove_block_timestamp_interval().unwrap());

    api.evm_mine(None).await.unwrap();
    let new_block = provider.get_block(BlockId::default()).await.unwrap().unwrap();

    // offset is applied correctly after resetting the interval
    assert!(new_block.header.timestamp > block.header.timestamp);

    api.evm_mine(None).await.unwrap();
    let another_block = provider.get_block(BlockId::default()).await.unwrap().unwrap();
    // check interval is disabled
    assert!(another_block.header.timestamp - new_block.header.timestamp < interval);
}

// <https://github.com/foundry-rs/foundry/issues/2341>
#[tokio::test(flavor = "multi_thread")]
async fn test_can_set_storage_bsc_fork() {
    let (api, handle) =
        spawn(NodeConfig::test().with_eth_rpc_url(Some("https://bsc-dataseed.binance.org/"))).await;
    let provider = handle.http_provider();

    let busd_addr = address!("0xe9e7CEA3DedcA5984780Bafc599bD69ADd087D56");
    let idx = U256::from_str("0xa6eef7e35abe7026729641147f7915573c7e97b47efa546f5f6e3230263bcb49")
        .unwrap();
    let value = fixed_bytes!("0000000000000000000000000000000000000000000000000000000000003039");

    api.anvil_set_storage_at(busd_addr, idx, value).await.unwrap();
    let storage = api.storage_at(busd_addr, idx, None).await.unwrap();
    assert_eq!(storage, value);

    let busd_contract = BUSD::new(busd_addr, &provider);

    let balance = busd_contract.balanceOf(Address::ZERO).call().await.unwrap();
    assert_eq!(balance, U256::from(12345u64));
}

// Storage set on an empty account survives until the account is created.
#[tokio::test(flavor = "multi_thread")]
async fn test_set_storage_on_empty_account_kept_until_creation() {
    // Shanghai still deletes accounts on `SELFDESTRUCT`.
    let (api, handle) =
        spawn(NodeConfig::test().with_hardfork(Some(EthereumHardfork::Shanghai.into()))).await;
    let provider = handle.http_provider();
    let from = handle.dev_accounts().next().unwrap();
    let one = B256::with_last_byte(1);
    let send = async |tx: TransactionRequest| {
        let tx = WithOtherFields::new(tx.from(from));
        let receipt = provider.send_transaction(tx).await.unwrap().get_receipt().await.unwrap();
        assert!(receipt.status());
    };

    // A value transfer keeps the storage.
    let funded = Address::random();
    api.anvil_set_storage_at(funded, U256::ZERO, one).await.unwrap();
    send(TransactionRequest::default().to(funded).value(U256::ONE)).await;
    assert_eq!(api.storage_at(funded, U256::ZERO, None).await.unwrap(), one);

    // A contract created at a funded address discards its storage. The factory deploys its
    // calldata with `CREATE2` and salt zero, and the init code deploys `STOP`.
    let factory = Address::random();
    api.anvil_set_code(factory, bytes!("365f5f375f365f5ff500")).await.unwrap();
    let init_code = bytes!("6001600c60003960016000f300");
    let created = factory.create2(B256::ZERO, keccak256(&init_code));
    api.anvil_set_storage_at(created, U256::ZERO, one).await.unwrap();
    api.anvil_set_balance(created, U256::ONE).await.unwrap();
    send(TransactionRequest::default().to(factory).input(init_code.into()).gas_limit(100_000))
        .await;
    assert_eq!(api.get_code(created, None).await.unwrap(), bytes!("00"));
    assert_eq!(api.storage_at(created, U256::ZERO, None).await.unwrap(), B256::ZERO);

    // A contract created and destroyed in the same transaction also discards the storage. The
    // init code runs `SELFDESTRUCT(CALLER)`.
    let init_code = bytes!("33ff");
    let destroyed = factory.create2(B256::ZERO, keccak256(&init_code));
    api.anvil_set_storage_at(destroyed, U256::ZERO, one).await.unwrap();
    send(TransactionRequest::default().to(factory).input(init_code.into()).gas_limit(100_000))
        .await;
    assert_eq!(api.get_code(destroyed, None).await.unwrap(), bytes!(""));
    assert_eq!(api.storage_at(destroyed, U256::ZERO, None).await.unwrap(), B256::ZERO);

    // A contract created in one transaction and destroyed by a later one in the same block also
    // discards the storage. The init code deploys `SELFDESTRUCT(CALLER)`.
    let init_code = bytes!("6002600c60003960026000f333ff");
    let destroyed = factory.create2(B256::ZERO, keccak256(&init_code));
    api.anvil_set_storage_at(destroyed, U256::ZERO, one).await.unwrap();
    api.anvil_set_auto_mine(false).await.unwrap();
    let nonce = provider.get_transaction_count(from).await.unwrap();
    let create = TransactionRequest::default().to(factory).input(init_code.into()).nonce(nonce);
    let destroy = TransactionRequest::default().to(destroyed).nonce(nonce + 1);
    let mut receipts = Vec::new();
    for tx in [create, destroy] {
        let tx = WithOtherFields::new(tx.from(from).gas_limit(100_000));
        receipts.push(provider.send_transaction(tx).await.unwrap());
    }
    api.mine_one().await.unwrap();
    for receipt in receipts {
        let receipt = receipt.get_receipt().await.unwrap();
        assert!(receipt.status());
        assert_eq!(receipt.block_number, Some(api.backend.best_number()));
    }
    api.anvil_set_auto_mine(true).await.unwrap();
    assert_eq!(api.get_code(destroyed, None).await.unwrap(), bytes!(""));
    assert_eq!(api.storage_at(destroyed, U256::ZERO, None).await.unwrap(), B256::ZERO);

    // A value transfer revives a deleted account without its storage. `SELFDESTRUCT(CALLER)`
    // deletes the account.
    let deleted = Address::random();
    api.anvil_set_code(deleted, bytes!("33ff")).await.unwrap();
    api.anvil_set_storage_at(deleted, U256::ZERO, one).await.unwrap();
    send(TransactionRequest::default().to(deleted)).await;
    send(TransactionRequest::default().to(deleted).value(U256::ONE)).await;
    assert_eq!(api.balance(deleted, None).await.unwrap(), U256::ONE);
    assert_eq!(api.storage_at(deleted, U256::ZERO, None).await.unwrap(), B256::ZERO);
}

#[tokio::test(flavor = "multi_thread")]
async fn can_get_node_info() {
    let (api, handle) = spawn(NodeConfig::test()).await;

    let node_info = api.anvil_node_info().await.unwrap();

    let provider = handle.http_provider();

    let block_number = provider.get_block_number().await.unwrap();
    let block = provider.get_block(BlockId::from(block_number)).await.unwrap().unwrap();
    let hard_fork = NodeConfig::test().get_hardfork().name();

    let expected_node_info = NodeInfo {
        current_block_number: 0_u64,
        current_block_timestamp: block.header.timestamp,
        current_block_hash: block.header.hash,
        hard_fork,
        transaction_order: "fees".to_owned(),
        environment: NodeEnvironment {
            base_fee: U256::from_str("0x3b9aca00").unwrap().to(),
            chain_id: 0x7a69,
            gas_limit: U256::from_str("0x1c9c380").unwrap().to(),
            gas_price: U256::from_str("0x77359400").unwrap().to(),
        },
        fork_config: NodeForkConfig {
            fork_url: None,
            fork_block_number: None,
            fork_retry_backoff: None,
        },
        network: Some("ethereum".to_string()),
    };

    assert_eq!(node_info.inner, expected_node_info);
}

#[tokio::test(flavor = "multi_thread")]
async fn can_get_metadata() {
    let (api, handle) = spawn(NodeConfig::test()).await;

    let metadata = api.anvil_metadata().await.unwrap();

    let provider = handle.http_provider();

    let block_number = provider.get_block_number().await.unwrap();
    let chain_id = provider.get_chain_id().await.unwrap();
    let block = provider.get_block(BlockId::from(block_number)).await.unwrap().unwrap();

    let expected_metadata = Metadata {
        latest_block_hash: block.header.hash,
        latest_block_number: block_number,
        chain_id,
        client_version: CLIENT_VERSION.to_string(),
        client_semver: Some(SEMVER_VERSION.to_string()),
        client_commit_sha: Some(COMMIT_SHA.to_string()),
        instance_id: api.instance_id(),
        forked_network: None,
        snapshots: Default::default(),
    };

    assert_eq!(metadata, expected_metadata);
}

#[tokio::test(flavor = "multi_thread")]
async fn can_get_metadata_on_fork() {
    let (api, handle) =
        spawn(NodeConfig::test().with_eth_rpc_url(Some("https://bsc-dataseed.binance.org/"))).await;
    let provider = handle.http_provider();

    let metadata = api.anvil_metadata().await.unwrap();

    let block_number = provider.get_block_number().await.unwrap();
    let chain_id = provider.get_chain_id().await.unwrap();
    let block = provider.get_block(BlockId::from(block_number)).await.unwrap().unwrap();

    let expected_metadata = Metadata {
        latest_block_hash: block.header.hash,
        latest_block_number: block_number,
        chain_id,
        client_version: CLIENT_VERSION.to_string(),
        client_semver: Some(SEMVER_VERSION.to_string()),
        client_commit_sha: Some(COMMIT_SHA.to_string()),
        instance_id: api.instance_id(),
        forked_network: Some(ForkedNetwork {
            chain_id,
            fork_block_number: block_number,
            fork_block_hash: block.header.hash,
        }),
        snapshots: Default::default(),
    };

    assert_eq!(metadata, expected_metadata);
}

#[tokio::test(flavor = "multi_thread")]
async fn metadata_changes_on_reset() {
    let (api, _) =
        spawn(NodeConfig::test().with_eth_rpc_url(Some("https://bsc-dataseed.binance.org/"))).await;

    let metadata = api.anvil_metadata().await.unwrap();
    let instance_id = metadata.instance_id;

    api.anvil_reset(Some(Forking { json_rpc_url: None, block_number: None })).await.unwrap();

    let new_metadata = api.anvil_metadata().await.unwrap();
    let new_instance_id = new_metadata.instance_id;

    assert_ne!(instance_id, new_instance_id);
}

#[tokio::test(flavor = "multi_thread")]
async fn test_get_transaction_receipt() {
    let (api, handle) = spawn(NodeConfig::test()).await;
    let provider = handle.http_provider();

    // set the base fee
    let new_base_fee = U256::from(1000);
    api.anvil_set_next_block_base_fee_per_gas(new_base_fee).await.unwrap();

    // send a EIP-1559 transaction
    let to = Address::random();
    let val = U256::from(1337);
    let tx = TransactionRequest::default().with_to(to).with_value(val);
    let tx = WithOtherFields::new(tx);

    let receipt = provider.send_transaction(tx.clone()).await.unwrap().get_receipt().await.unwrap();

    // the block should have the new base fee
    let block = provider.get_block(BlockId::default()).await.unwrap().unwrap();
    assert_eq!(block.header.base_fee_per_gas.unwrap(), new_base_fee.to::<u64>());

    // mine blocks
    api.evm_mine(None).await.unwrap();

    // the transaction receipt should have the original effective gas price
    let new_receipt = provider.get_transaction_receipt(receipt.transaction_hash).await.unwrap();
    assert_eq!(receipt.effective_gas_price, new_receipt.unwrap().effective_gas_price);
}

// test can set chain id
#[tokio::test(flavor = "multi_thread")]
async fn test_set_chain_id() {
    let (api, handle) = spawn(NodeConfig::test()).await;
    let provider = handle.http_provider();
    let chain_id = provider.get_chain_id().await.unwrap();
    assert_eq!(chain_id, 31337);

    let chain_id = 1234;
    api.anvil_set_chain_id(chain_id).await.unwrap();

    let chain_id = provider.get_chain_id().await.unwrap();
    assert_eq!(chain_id, 1234);

    let from = handle.dev_accounts().next().unwrap();
    let receipt = provider
        .send_transaction(WithOtherFields::new(
            TransactionRequest::default().from(from).to(Address::random()).value(U256::ONE),
        ))
        .await
        .unwrap()
        .get_receipt()
        .await
        .unwrap();
    assert!(receipt.status());
}

// <https://github.com/foundry-rs/foundry/issues/6096>
#[tokio::test(flavor = "multi_thread")]
async fn test_fork_revert_next_block_timestamp() {
    let (api, _handle) = spawn(fork_config()).await;

    // Mine a new block, and check the new block gas limit
    api.mine_one().await.unwrap();
    let latest_block = api.block_by_number(BlockNumberOrTag::Latest).await.unwrap().unwrap();

    let state_snapshot = api.evm_snapshot().await.unwrap();
    api.mine_one().await.unwrap();
    api.evm_revert(state_snapshot).await.unwrap();
    let block = api.block_by_number(BlockNumberOrTag::Latest).await.unwrap().unwrap();
    assert_eq!(block, latest_block);

    api.mine_one().await.unwrap();
    let block = api.block_by_number(BlockNumberOrTag::Latest).await.unwrap().unwrap();
    assert!(block.header.timestamp >= latest_block.header.timestamp);
}

#[tokio::test(flavor = "multi_thread")]
async fn test_revert_invalidates_newer_snapshots() {
    let (api, _handle) = spawn(NodeConfig::test()).await;
    let initial_block = api.block_by_number(BlockNumberOrTag::Latest).await.unwrap().unwrap();

    let first_snapshot = api.evm_snapshot().await.unwrap();
    api.mine_one().await.unwrap();
    let second_snapshot = api.evm_snapshot().await.unwrap();

    assert!(api.evm_revert(first_snapshot).await.unwrap());
    assert!(!api.evm_revert(second_snapshot).await.unwrap());

    let latest_block = api.block_by_number(BlockNumberOrTag::Latest).await.unwrap().unwrap();
    assert_eq!(latest_block, initial_block);
}

#[tokio::test(flavor = "multi_thread")]
async fn test_revert_restores_time_offset() {
    let (api, _handle) = spawn(NodeConfig::test()).await;
    let initial = api.block_by_number(BlockNumberOrTag::Latest).await.unwrap().unwrap();

    api.evm_increase_time(U256::from(100)).await.unwrap();
    let snapshot = api.evm_snapshot().await.unwrap();
    api.evm_increase_time(U256::from(200)).await.unwrap();
    assert!(api.evm_revert(snapshot).await.unwrap());
    api.mine_one().await.unwrap();

    let block = api.block_by_number(BlockNumberOrTag::Latest).await.unwrap().unwrap();
    assert!(block.header.timestamp >= initial.header.timestamp + 100);
    assert!(block.header.timestamp < initial.header.timestamp + 200);
}

#[tokio::test(flavor = "multi_thread")]
async fn test_revert_restores_next_block_timestamp() {
    let (api, _handle) = spawn(NodeConfig::test()).await;
    let initial = api.block_by_number(BlockNumberOrTag::Latest).await.unwrap().unwrap();
    let next_timestamp = initial.header.timestamp + 1_000;

    api.evm_set_next_block_timestamp(next_timestamp).unwrap();
    let snapshot = api.evm_snapshot().await.unwrap();
    api.mine_one().await.unwrap();
    assert!(api.evm_revert(snapshot).await.unwrap());
    api.mine_one().await.unwrap();

    let block = api.block_by_number(BlockNumberOrTag::Latest).await.unwrap().unwrap();
    assert_eq!(block.header.timestamp, next_timestamp);
}

#[tokio::test(flavor = "multi_thread")]
async fn test_revert_restores_next_block_base_fee() {
    let (api, _handle) = spawn(NodeConfig::test()).await;
    let base_fee = api.base_fee().unwrap();
    let state_snapshot = api.evm_snapshot().await.unwrap();

    api.mine_one().await.unwrap();
    let first_block = api.block_by_number(BlockNumberOrTag::Latest).await.unwrap().unwrap();
    assert_ne!(api.base_fee().unwrap(), base_fee);
    api.evm_revert(state_snapshot).await.unwrap();
    assert_eq!(api.base_fee().unwrap(), base_fee);

    api.mine_one().await.unwrap();
    let remined_block = api.block_by_number(BlockNumberOrTag::Latest).await.unwrap().unwrap();
    assert_eq!(remined_block.header.base_fee_per_gas, first_block.header.base_fee_per_gas);
}

// Tests that `anvil_setNextBlockPrevRandao` overrides the `prevrandao` (block header `mixHash`) of
// the next mined block, and that the override is one-shot: subsequent blocks fall back to anvil's
// default per-block `prevrandao` derivation.
#[tokio::test(flavor = "multi_thread")]
async fn test_set_next_block_prevrandao() {
    let (api, _handle) = spawn(NodeConfig::test()).await;

    let prevrandao = b256!("0x1234567890abcdef1234567890abcdef1234567890abcdef1234567890abcdef");

    api.anvil_set_next_block_prevrandao(prevrandao).await.unwrap();
    api.mine_one().await.unwrap();

    let block = api.block_by_number(BlockNumberOrTag::Latest).await.unwrap().unwrap();
    assert_eq!(block.header.mix_hash, Some(prevrandao));

    // the override only applies to a single block: the next block uses the default derivation
    api.mine_one().await.unwrap();
    let next = api.block_by_number(BlockNumberOrTag::Latest).await.unwrap().unwrap();
    assert_ne!(next.header.mix_hash, Some(prevrandao));
}

// Tests that the `prevrandao` set via `anvil_setNextBlockPrevRandao` is observed by the EVM: the
// `PREVRANDAO` opcode (exposed through `Multicall::getCurrentBlockDifficulty`) returns the manually
// set value for the overridden block.
#[tokio::test(flavor = "multi_thread")]
async fn test_set_next_block_prevrandao_evm() {
    let (api, handle) = spawn(NodeConfig::test()).await;
    let provider = handle.http_provider();

    // deploying the contract auto-mines a block
    let multicall = Multicall::deploy(&provider).await.unwrap();

    let prevrandao = b256!("0x00000000000000000000000000000000000000000000000000000000deadbeef");
    api.anvil_set_next_block_prevrandao(prevrandao).await.unwrap();
    api.mine_one().await.unwrap();

    // post-merge the `PREVRANDAO` opcode (0x44) returns the current block's `prevrandao`
    let difficulty = multicall.getCurrentBlockDifficulty().call().await.unwrap();
    assert_eq!(difficulty, Into::<U256>::into(prevrandao));

    let block = api.block_by_number(BlockNumberOrTag::Latest).await.unwrap().unwrap();
    assert_eq!(block.header.mix_hash, Some(prevrandao));
}

// Tests that a `prevrandao` override set via `anvil_setNextBlockPrevRandao` but not yet mined is
// dropped by `anvil_reset`, so the pending value cannot leak into a block mined after the reset.
#[tokio::test(flavor = "multi_thread")]
async fn test_set_next_block_prevrandao_cleared_on_reset() {
    let (api, _handle) = spawn(NodeConfig::test()).await;

    let prevrandao = b256!("0x1234567890abcdef1234567890abcdef1234567890abcdef1234567890abcdef");

    api.anvil_set_next_block_prevrandao(prevrandao).await.unwrap();
    // resetting must drop the pending override before it is consumed by a block
    api.anvil_reset(None).await.unwrap();
    api.mine_one().await.unwrap();

    let block = api.block_by_number(BlockNumberOrTag::Latest).await.unwrap().unwrap();
    assert_ne!(block.header.mix_hash, Some(prevrandao));
}

// Tests that `anvil_reset` without an explicit genesis timestamp resumes at the wall clock instead
// of lagging behind it by the uptime before the reset.
#[tokio::test(flavor = "multi_thread")]
async fn test_reset_with_implicit_genesis_follows_wall_clock() {
    let (api, _handle) = spawn(NodeConfig::test()).await;
    let genesis = api.block_by_number(BlockNumberOrTag::Earliest).await.unwrap().unwrap();

    tokio::time::sleep(Duration::from_secs(2)).await;
    api.anvil_reset(None).await.unwrap();
    let now = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).unwrap().as_secs();
    api.mine_one().await.unwrap();

    let reset_genesis = api.block_by_number(BlockNumberOrTag::Earliest).await.unwrap().unwrap();
    assert_eq!(reset_genesis.header.hash, genesis.header.hash);
    let block = api.block_by_number(BlockNumberOrTag::Latest).await.unwrap().unwrap();
    assert!(
        block.header.timestamp >= now,
        "block {} behind wall clock {now}",
        block.header.timestamp
    );

    // An explicit genesis timestamp keeps restarting there.
    let (api, _handle) = spawn(NodeConfig::test().with_genesis_timestamp(Some(now - 3600))).await;
    api.anvil_reset(None).await.unwrap();
    api.mine_one().await.unwrap();
    let block = api.block_by_number(BlockNumberOrTag::Latest).await.unwrap().unwrap();
    assert!(
        block.header.timestamp < now - 3000,
        "block {} jumped to wall clock",
        block.header.timestamp
    );
}

// Tests that a `prevrandao` override set via `anvil_setNextBlockPrevRandao` but not yet mined is
// dropped by `evm_revert`, so the pending value cannot leak into a block mined after the revert.
#[tokio::test(flavor = "multi_thread")]
async fn test_set_next_block_prevrandao_cleared_on_revert() {
    let (api, _handle) = spawn(NodeConfig::test()).await;

    let prevrandao = b256!("0x1234567890abcdef1234567890abcdef1234567890abcdef1234567890abcdef");

    let state_snapshot = api.evm_snapshot().await.unwrap();
    api.anvil_set_next_block_prevrandao(prevrandao).await.unwrap();
    // reverting must drop the pending override before it is consumed by a block
    api.evm_revert(state_snapshot).await.unwrap();
    api.mine_one().await.unwrap();

    let block = api.block_by_number(BlockNumberOrTag::Latest).await.unwrap().unwrap();
    assert_ne!(block.header.mix_hash, Some(prevrandao));
}

#[tokio::test(flavor = "multi_thread")]
async fn test_set_next_block_prevrandao_restored_on_revert() {
    let (api, _handle) = spawn(NodeConfig::test()).await;
    let prevrandao = b256!("0x1234567890abcdef1234567890abcdef1234567890abcdef1234567890abcdef");

    api.anvil_set_next_block_prevrandao(prevrandao).await.unwrap();
    let state_snapshot = api.evm_snapshot().await.unwrap();
    api.mine_one().await.unwrap();
    assert!(api.evm_revert(state_snapshot).await.unwrap());
    api.mine_one().await.unwrap();

    let block = api.block_by_number(BlockNumberOrTag::Latest).await.unwrap().unwrap();
    assert_eq!(block.header.mix_hash, Some(prevrandao));
}

// Tests that `anvil_setNextBlockParentBeaconBlockRoot` sets the parent beacon block root of the
// next mined block only, and that the EIP-4788 contract stores it for that block's timestamp.
#[tokio::test(flavor = "multi_thread")]
async fn test_set_next_block_parent_beacon_block_root() {
    let (api, handle) = spawn(NodeConfig::test()).await;
    let provider = handle.http_provider();

    let root = b256!("0x1234567890abcdef1234567890abcdef1234567890abcdef1234567890abcdef");
    api.anvil_set_next_block_parent_beacon_block_root(root).await.unwrap();
    api.mine_one().await.unwrap();

    let block = api.block_by_number(BlockNumberOrTag::Latest).await.unwrap().unwrap();
    assert_eq!(block.header.parent_beacon_block_root, Some(root));
    let stored = provider
        .call(WithOtherFields::new(
            TransactionRequest::default()
                .to(BEACON_ROOTS_ADDRESS)
                .input(U256::from(block.header.timestamp).to_be_bytes::<32>().to_vec().into()),
        ))
        .block(BlockId::latest())
        .await
        .unwrap();
    assert_eq!(stored, Bytes::from(root.0));

    api.mine_one().await.unwrap();
    let next = api.block_by_number(BlockNumberOrTag::Latest).await.unwrap().unwrap();
    assert_eq!(next.header.parent_beacon_block_root, Some(B256::ZERO));
}

// Tests that the pending block sees a parent beacon block root override without consuming it, so
// pending calls observe the root the next mined block will use.
#[tokio::test(flavor = "multi_thread")]
async fn test_set_next_block_parent_beacon_block_root_pending() {
    let (api, handle) = spawn(NodeConfig::test()).await;
    let provider = handle.http_provider();

    let root = b256!("0x1234567890abcdef1234567890abcdef1234567890abcdef1234567890abcdef");
    api.anvil_set_next_block_parent_beacon_block_root(root).await.unwrap();
    // Pin the next timestamp: the pending block and the pending call each read it, and the
    // EIP-4788 contract stores the root under it.
    let latest = api.block_by_number(BlockNumberOrTag::Latest).await.unwrap().unwrap();
    api.evm_set_next_block_timestamp(latest.header.timestamp + 100).unwrap();

    let pending = api.block_by_number(BlockNumberOrTag::Pending).await.unwrap().unwrap();
    assert_eq!(pending.header.parent_beacon_block_root, Some(root));
    let stored = provider
        .call(WithOtherFields::new(
            TransactionRequest::default()
                .to(BEACON_ROOTS_ADDRESS)
                .input(U256::from(pending.header.timestamp).to_be_bytes::<32>().to_vec().into()),
        ))
        .block(BlockId::pending())
        .await
        .unwrap();
    assert_eq!(stored, Bytes::from(root.0));

    api.mine_one().await.unwrap();
    let block = api.block_by_number(BlockNumberOrTag::Latest).await.unwrap().unwrap();
    assert_eq!(block.header.parent_beacon_block_root, Some(root));
}

// Tests that a parent beacon block root override is dropped by `evm_revert` when set after the
// snapshot and by `anvil_reset`, and restored by `evm_revert` when set before the snapshot.
#[tokio::test(flavor = "multi_thread")]
async fn test_set_next_block_parent_beacon_block_root_reset_and_revert() {
    let (api, _handle) = spawn(NodeConfig::test()).await;
    let root = b256!("0x1234567890abcdef1234567890abcdef1234567890abcdef1234567890abcdef");
    let mined_root = async || {
        let block = api.block_by_number(BlockNumberOrTag::Latest).await.unwrap().unwrap();
        block.header.parent_beacon_block_root
    };

    let snapshot = api.evm_snapshot().await.unwrap();
    api.anvil_set_next_block_parent_beacon_block_root(root).await.unwrap();
    assert!(api.evm_revert(snapshot).await.unwrap());
    api.mine_one().await.unwrap();
    assert_eq!(mined_root().await, Some(B256::ZERO));

    api.anvil_set_next_block_parent_beacon_block_root(root).await.unwrap();
    let snapshot = api.evm_snapshot().await.unwrap();
    api.mine_one().await.unwrap();
    assert!(api.evm_revert(snapshot).await.unwrap());
    api.mine_one().await.unwrap();
    assert_eq!(mined_root().await, Some(root));

    api.anvil_set_next_block_parent_beacon_block_root(root).await.unwrap();
    api.anvil_reset(None).await.unwrap();
    api.mine_one().await.unwrap();
    assert_eq!(mined_root().await, Some(B256::ZERO));
}

// Tests that blocks before Cancun have no parent beacon block root to override.
#[tokio::test(flavor = "multi_thread")]
async fn test_set_next_block_parent_beacon_block_root_pre_cancun() {
    let config = NodeConfig::test().with_hardfork(Some(EthereumHardfork::Shanghai.into()));
    let (api, _handle) = spawn(config).await;
    let root = b256!("0x1234567890abcdef1234567890abcdef1234567890abcdef1234567890abcdef");
    api.anvil_set_next_block_parent_beacon_block_root(root).await.unwrap();
    api.mine_one().await.unwrap();

    let block = api.block_by_number(BlockNumberOrTag::Latest).await.unwrap().unwrap();
    assert_eq!(block.header.parent_beacon_block_root, None);
}

// test that after a snapshot revert, the env block is reset
// to its correct value (block number, etc.)
#[tokio::test(flavor = "multi_thread")]
async fn test_fork_revert_call_latest_block_timestamp() {
    let (api, handle) = spawn(fork_config()).await;
    let provider = handle.http_provider();

    // Mine a new block, and check the new block gas limit
    api.mine_one().await.unwrap();
    let latest_block = api.block_by_number(BlockNumberOrTag::Latest).await.unwrap().unwrap();

    let state_snapshot = api.evm_snapshot().await.unwrap();
    api.mine_one().await.unwrap();
    api.evm_revert(state_snapshot).await.unwrap();

    let multicall_contract =
        Multicall::new(address!("0xeefba1e63905ef1d7acba5a8513c70307c1ce441"), &provider);

    let timestamp = multicall_contract.getCurrentBlockTimestamp().call().await.unwrap();
    assert_eq!(timestamp, U256::from(latest_block.header.timestamp));

    let difficulty = multicall_contract.getCurrentBlockDifficulty().call().await.unwrap();
    assert_eq!(difficulty, latest_block.header.difficulty);

    let gaslimit = multicall_contract.getCurrentBlockGasLimit().call().await.unwrap();
    assert_eq!(gaslimit, U256::from(latest_block.header.gas_limit));

    let coinbase = multicall_contract.getCurrentBlockCoinbase().call().await.unwrap();
    assert_eq!(coinbase, latest_block.header.beneficiary);
}

#[tokio::test(flavor = "multi_thread")]
async fn can_remove_pool_transactions() {
    let (api, handle) =
        spawn(NodeConfig::test().with_blocktime(Some(Duration::from_secs(5)))).await;

    let wallet = handle.dev_wallets().next().unwrap();
    let signer: EthereumWallet = wallet.clone().into();
    let from = wallet.address();

    let provider = http_provider_with_signer(&handle.http_endpoint(), signer);

    let sender = Address::random();
    let to = Address::random();
    let val = U256::from(1337);
    let tx = TransactionRequest::default().with_from(sender).with_to(to).with_value(val);
    let tx = WithOtherFields::new(tx);

    provider.send_transaction(tx.with_from(from)).await.unwrap().register().await.unwrap();

    let initial_txs = provider.txpool_inspect().await.unwrap();
    assert_eq!(initial_txs.pending.len(), 1);

    api.anvil_remove_pool_transactions(wallet.address()).await.unwrap();

    let final_txs = provider.txpool_inspect().await.unwrap();
    assert_eq!(final_txs.pending.len(), 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn flaky_test_reorg() {
    let (api, handle) = spawn(NodeConfig::test()).await;
    let provider = handle.http_provider();

    let accounts = handle.dev_wallets().collect::<Vec<_>>();

    // Populate with deterministic block boundaries: disable automine, batch 2 txs, mine.
    api.anvil_set_auto_mine(false).await.unwrap();
    for i in 0..10 {
        let tx = TransactionRequest::default()
            .to(accounts[0].address())
            .value(U256::from(i))
            .from(accounts[1].address());
        let tx = WithOtherFields::new(tx);
        api.send_transaction(tx).await.unwrap();

        let tx = TransactionRequest::default()
            .to(accounts[1].address())
            .value(U256::from(i))
            .from(accounts[2].address());
        let tx = WithOtherFields::new(tx);
        api.send_transaction(tx).await.unwrap();

        api.evm_mine(None).await.unwrap();
    }
    api.anvil_set_auto_mine(true).await.unwrap();

    // Define transactions
    let mut txs = vec![];
    for i in 0..3 {
        let from = accounts[i].address();
        let to = accounts[i + 1].address();
        for j in 0..5 {
            let tx = TransactionRequest::default().from(from).to(to).value(U256::from(j));
            txs.push((TransactionData::JSON(tx.into()), i as u64));
        }
    }

    let prev_height = provider.get_block_number().await.unwrap();
    let depth = 7u64;
    api.anvil_reorg(ReorgOptions { depth, tx_block_pairs: txs }).await.unwrap();

    let reorged_height = provider.get_block_number().await.unwrap();
    assert_eq!(reorged_height, prev_height);

    // The 3 reorged blocks (one per `tx_block_pairs` group) should each hold 5 txs.
    let first_reorged = prev_height - depth + 1;
    for num in first_reorged..first_reorged + 3 {
        let block = provider.get_block_by_number(num.into()).full().await.unwrap();
        let block = block.unwrap();
        assert_eq!(block.transactions.len(), 5);
    }

    // Verify that historic blocks below the reorged range are still accessible
    for num in (0..first_reorged).rev() {
        let block = provider.get_block_by_number(num.into()).full().await.unwrap();
        assert!(block.is_some(), "Historic block {num} should be accessible after reorg");
    }

    // Send a few more transaction to verify the chain can still progress
    for i in 0..3 {
        let tx = TransactionRequest::default()
            .to(accounts[0].address())
            .value(U256::from(i))
            .from(accounts[1].address());
        let tx = WithOtherFields::new(tx);
        api.send_transaction(tx).await.unwrap();
    }

    // Test reverting code
    let greeter = abi::Greeter::deploy(provider.clone(), "Reorg".to_string()).await.unwrap();
    api.anvil_reorg(ReorgOptions { depth: 5, tx_block_pairs: vec![] }).await.unwrap();
    let code = api.get_code(*greeter.address(), Some(BlockId::latest())).await.unwrap();
    assert_eq!(code, Bytes::default());

    // Test reverting contract storage
    let storage =
        abi::SimpleStorage::deploy(provider.clone(), "initial value".to_string()).await.unwrap();
    api.evm_mine(Some(MineOptions::Options { timestamp: None, blocks: Some(5) })).await.unwrap();
    let _ = storage
        .setValue("ReorgMe".to_string())
        .from(accounts[0].address())
        .send()
        .await
        .unwrap()
        .get_receipt()
        .await
        .unwrap();
    let height = provider.get_block_number().await.unwrap();
    let hashes = || async {
        let mut hashes = vec![];
        for number in height - 2..=height {
            hashes.push(provider.get_block(number.into()).await.unwrap().unwrap().header.hash);
        }
        hashes
    };
    let before = hashes().await;
    api.anvil_reorg(ReorgOptions { depth: 3, tx_block_pairs: vec![] }).await.unwrap();
    let value = storage.getValue().call().await.unwrap();
    assert_eq!("initial value".to_string(), value);
    // Replacement blocks differ from the replaced ones, also when both are empty, and a second
    // reorg over the same heights differs from the first.
    let first_reorg = hashes().await;
    assert!(before.iter().zip(&first_reorg).all(|(old, new)| old != new));
    api.anvil_reorg(ReorgOptions { depth: 3, tx_block_pairs: vec![] }).await.unwrap();
    let second_reorg = hashes().await;
    assert!(first_reorg.iter().zip(&second_reorg).all(|(old, new)| old != new));
    let block = provider.get_block(height.into()).await.unwrap().unwrap();
    assert_eq!(block.header.parent_hash, second_reorg[1]);

    api.mine_one().await.unwrap();
    api.mine_one().await.unwrap();

    // Test raw transaction data
    let mut tx = TxEip1559 {
        chain_id: api.chain_id(),
        to: TxKind::Call(accounts[1].address()),
        value: U256::from(100),
        max_priority_fee_per_gas: 1000000000000,
        max_fee_per_gas: 10000000000000,
        gas_limit: 21000,
        ..Default::default()
    };
    let signature = accounts[5].sign_transaction_sync(&mut tx).unwrap();
    let tx = tx.into_signed(signature);
    let mut encoded = vec![];
    tx.eip2718_encode(&mut encoded);

    let pre_bal = provider.get_balance(accounts[5].address()).await.unwrap();
    api.anvil_reorg(ReorgOptions {
        depth: 1,
        tx_block_pairs: vec![(TransactionData::Raw(encoded.into()), 0)],
    })
    .await
    .unwrap();
    let post_bal = provider.get_balance(accounts[5].address()).await.unwrap();
    assert_ne!(pre_bal, post_bal);

    // Test reorg depth exceeding current height
    let res = api.anvil_reorg(ReorgOptions { depth: 100, tx_block_pairs: vec![] }).await;
    assert!(res.is_err());

    // Test reorg tx pairs exceeds chain length
    let res = api
        .anvil_reorg(ReorgOptions {
            depth: 1,
            tx_block_pairs: vec![(TransactionData::JSON(TransactionRequest::default().into()), 10)],
        })
        .await;
    assert!(res.is_err());
}

#[tokio::test(flavor = "multi_thread")]
async fn can_replay_arbitrum_transaction_with_priority_fee_above_max_fee() {
    let (api, handle) =
        spawn(NodeConfig::test().with_chain_id(Some(NamedChain::Arbitrum as u64))).await;
    let provider = handle.http_provider();
    let accounts = handle.dev_wallets().collect::<Vec<_>>();
    api.mine_one().await.unwrap();

    let recipient = accounts[1].address();
    let value = U256::from(100);
    let mut tx = TxEip1559 {
        chain_id: api.chain_id(),
        to: TxKind::Call(recipient),
        value,
        max_priority_fee_per_gas: 3_000_000_000,
        max_fee_per_gas: 2_000_000_000,
        gas_limit: 21_000,
        ..Default::default()
    };
    let signature = accounts[0].sign_transaction_sync(&mut tx).unwrap();
    let tx = tx.into_signed(signature);
    let tx_hash = *tx.hash();
    let mut encoded = vec![];
    tx.eip2718_encode(&mut encoded);

    let balance_before = provider.get_balance(recipient).await.unwrap();
    api.anvil_reorg(ReorgOptions {
        depth: 1,
        tx_block_pairs: vec![(TransactionData::Raw(encoded.into()), 0)],
    })
    .await
    .unwrap();
    let balance_after = provider.get_balance(recipient).await.unwrap();

    assert_eq!(balance_after, balance_before + value);

    let trace = api
        .trace_replay_transaction(tx_hash, [TraceType::Trace].into_iter().collect())
        .await
        .unwrap()
        .unwrap();
    assert!(!trace.full_trace.trace.is_empty());

    let mut tx = TxEip1559 {
        chain_id: api.chain_id(),
        nonce: 1,
        to: TxKind::Call(recipient),
        max_priority_fee_per_gas: 3_000_000_000,
        max_fee_per_gas: 2_000_000_000,
        gas_limit: 21_000,
        ..Default::default()
    };
    let signature = accounts[0].sign_transaction_sync(&mut tx).unwrap();
    let tx = tx.into_signed(signature);
    let mut encoded = vec![];
    tx.eip2718_encode(&mut encoded);

    let err = provider.send_raw_transaction(&encoded).await.unwrap_err();
    assert!(err.to_string().contains("max priority fee per gas higher than max fee per gas"));

    let pending =
        PendingTransaction::new(FoundryTxEnvelope::decode_2718(&mut encoded.as_slice()).unwrap())
            .unwrap();
    let ordinary_hash = *pending.hash();
    let ordinary = Arc::new(PoolTransaction::new(pending));

    let mut tx = TxEip1559 {
        chain_id: api.chain_id(),
        to: TxKind::Call(accounts[2].address()),
        value: U256::ONE,
        max_priority_fee_per_gas: 3_000_000_000,
        max_fee_per_gas: 2_000_000_000,
        gas_limit: 21_000,
        ..Default::default()
    };
    let signature = accounts[1].sign_transaction_sync(&mut tx).unwrap();
    let tx = tx.into_signed(signature);
    let replay_hash = *tx.hash();
    let mut encoded = vec![];
    tx.eip2718_encode(&mut encoded);
    let pending =
        PendingTransaction::new(FoundryTxEnvelope::decode_2718(&mut encoded.as_slice()).unwrap())
            .unwrap();

    let replay = Arc::new(PoolTransaction::new(pending).with_replay());
    let outcome = api.backend.mine_block(vec![replay, ordinary]).await.unwrap();
    assert_eq!(outcome.included.len(), 1);
    assert_eq!(outcome.included[0].hash(), replay_hash);
    assert_eq!(outcome.invalid.len(), 1);
    assert_eq!(outcome.invalid[0].hash(), ordinary_hash);
}

#[derive(Clone, Copy)]
enum FinalizationFailure {
    RevertingSystemCall,
    MalformedDeposit,
}

async fn assert_failed_mining_is_atomic(failure: FinalizationFailure) {
    let config = NodeConfig::test()
        .with_hardfork(Some(EthereumHardfork::Prague.into()))
        .with_base_fee(Some(0));
    let clean_config = config.clone();
    let (api, handle) = spawn(config).await;
    let provider = handle.http_provider();
    let accounts = handle.dev_wallets().collect::<Vec<_>>();
    let sender = accounts[0].address();
    let contract = match failure {
        FinalizationFailure::RevertingSystemCall => {
            address!("0x1000000000000000000000000000000000000000")
        }
        FinalizationFailure::MalformedDeposit => {
            address!("0x00000000219ab540356cbb839cbe05303d7705fa")
        }
    };
    api.anvil_set_auto_mine(false).await.unwrap();
    api.anvil_set_code(contract, Bytes::from_static(&[0x60, 0x01, 0x5f, 0x55, 0x00]))
        .await
        .unwrap();

    match failure {
        FinalizationFailure::RevertingSystemCall => {
            api.anvil_set_code(
                address!("0x00000961ef480eb55e80d19ad83579a64c007002"),
                Bytes::from_static(&[0x5f, 0x5f, 0xfd]),
            )
            .await
            .unwrap();
        }
        FinalizationFailure::MalformedDeposit => {
            let mut code = vec![0x60, 0x01, 0x5f, 0x55, 0x7f];
            code.extend_from_slice(
                keccak256(b"DepositEvent(bytes,bytes,bytes,bytes,bytes)").as_slice(),
            );
            code.extend_from_slice(&[0x5f, 0x5f, 0xa1, 0x00]);
            api.anvil_set_code(contract, code.into()).await.unwrap();
        }
    }

    let genesis = api.block_by_number(BlockNumberOrTag::Latest).await.unwrap().unwrap();
    let best_hash = api.backend.best_hash();
    let base_fee = api.base_fee().unwrap();
    let blob_fee = api.excess_blob_gas_and_price().unwrap();
    let balance = provider.get_balance(sender).await.unwrap();
    let nonce = provider.get_transaction_count(sender).await.unwrap();
    let storage = provider.get_storage_at(contract, U256::ZERO).await.unwrap();
    let mut notifications = api.new_block_notifications();
    let request =
        TransactionRequest::default().from(sender).to(contract).gas_price(0).gas_limit(100_000);
    api.send_transaction(WithOtherFields::new(request.clone())).await.unwrap();

    let error = api.mine_one().await.unwrap_err();
    let message = error.to_string();
    match failure {
        FinalizationFailure::RevertingSystemCall => {
            assert!(message.contains("execution reverted"), "{message}");
        }
        FinalizationFailure::MalformedDeposit => {
            assert!(message.contains("deposit") || message.contains("decode"), "{message}");
        }
    }

    let latest = api.block_by_number(BlockNumberOrTag::Latest).await.unwrap().unwrap();
    assert_eq!(api.backend.best_number(), 0);
    assert_eq!(api.backend.best_hash(), best_hash);
    assert_eq!(latest.header.hash, genesis.header.hash);
    assert_eq!(latest.header.state_root, genesis.header.state_root);
    assert_eq!(api.base_fee().unwrap(), base_fee);
    assert_eq!(api.excess_blob_gas_and_price().unwrap(), blob_fee);
    assert_eq!(provider.get_balance(sender).await.unwrap(), balance);
    assert_eq!(provider.get_transaction_count(sender).await.unwrap(), nonce);
    assert_eq!(provider.get_storage_at(contract, U256::ZERO).await.unwrap(), storage);
    assert_eq!(api.txpool_status().await.unwrap().pending, 1);
    assert!(notifications.next().now_or_never().is_none());

    // A successful retry must produce the same root as a node that never executed the failed
    // candidate, proving recovery publication matches a clean execution.
    let valid_code = Bytes::from_static(&[0x60, 0x01, 0x5f, 0x55, 0x00]);
    api.anvil_set_code(contract, valid_code.clone()).await.unwrap();
    if matches!(failure, FinalizationFailure::RevertingSystemCall) {
        api.anvil_set_code(address!("0x00000961ef480eb55e80d19ad83579a64c007002"), Bytes::new())
            .await
            .unwrap();
    }

    let (clean_api, _clean_handle) = spawn(clean_config).await;
    clean_api.anvil_set_auto_mine(false).await.unwrap();
    clean_api.anvil_set_code(contract, valid_code).await.unwrap();
    if matches!(failure, FinalizationFailure::RevertingSystemCall) {
        let withdrawals = address!("0x00000961ef480eb55e80d19ad83579a64c007002");
        clean_api
            .anvil_set_code(withdrawals, Bytes::from_static(&[0x5f, 0x5f, 0xfd]))
            .await
            .unwrap();
        clean_api.anvil_set_code(withdrawals, Bytes::new()).await.unwrap();
    }
    clean_api.send_transaction(WithOtherFields::new(request)).await.unwrap();

    api.mine_one().await.unwrap();
    clean_api.mine_one().await.unwrap();
    let recovered = api.block_by_number(BlockNumberOrTag::Latest).await.unwrap().unwrap();
    let clean = clean_api.block_by_number(BlockNumberOrTag::Latest).await.unwrap().unwrap();
    assert_eq!(recovered.header.state_root, clean.header.state_root);
}

#[tokio::test(flavor = "multi_thread")]
async fn reverting_prague_transition_rolls_back_mining() {
    assert_failed_mining_is_atomic(FinalizationFailure::RevertingSystemCall).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn malformed_deposit_request_rolls_back_mining() {
    assert_failed_mining_is_atomic(FinalizationFailure::MalformedDeposit).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn manual_mining_rpcs_preserve_controls_on_failure() {
    let prevrandao = b256!("0x1234567890abcdef1234567890abcdef1234567890abcdef1234567890abcdef");
    for method in ["anvil_mine", "evm_mine", "evm_mine_detailed"] {
        let config = NodeConfig::test()
            .with_hardfork(Some(EthereumHardfork::Prague.into()))
            .with_base_fee(Some(0));
        let (api, handle) = spawn(config).await;
        let provider = handle.http_provider();
        let withdrawals = address!("0x00000961ef480eb55e80d19ad83579a64c007002");
        api.anvil_set_code(withdrawals, Bytes::from_static(&[0x5f, 0x5f, 0xfd])).await.unwrap();
        let genesis = api.block_by_number(BlockNumberOrTag::Latest).await.unwrap().unwrap();
        let next_timestamp = genesis.header.timestamp + 100;
        api.evm_set_next_block_timestamp(next_timestamp).unwrap();
        api.anvil_set_next_block_prevrandao(prevrandao).await.unwrap();

        let result: std::result::Result<serde_json::Value, _> = if method == "anvil_mine" {
            provider.raw_request(method.into(), (U256::ONE,)).await
        } else {
            provider
                .raw_request(
                    method.into(),
                    (MineOptions::Options { timestamp: None, blocks: Some(1) },),
                )
                .await
        };
        let error = result.unwrap_err();
        let error = error.as_error_resp().unwrap();
        assert_eq!(error.code, -32603, "{method}");
        assert_eq!(
            error.message,
            "failed to apply withdrawal requests contract call: execution reverted: 0x",
            "{method}"
        );
        assert_eq!(api.backend.best_number(), 0, "{method}");

        api.anvil_set_code(withdrawals, Bytes::new()).await.unwrap();
        api.mine_one().await.unwrap();
        let block = api.block_by_number(BlockNumberOrTag::Latest).await.unwrap().unwrap();
        assert_eq!(block.header.timestamp, next_timestamp, "{method}");
        assert_eq!(block.header.mix_hash, Some(prevrandao), "{method}");

        api.evm_increase_time(U256::ONE).await.unwrap();
        api.mine_one().await.unwrap();
        let following = api.block_by_number(BlockNumberOrTag::Latest).await.unwrap().unwrap();
        assert_ne!(following.header.mix_hash, Some(prevrandao), "{method}");
        assert_eq!(following.header.timestamp, next_timestamp + 1, "{method}");
    }
}

// A halting request system call fails mining with its halt reason.
#[tokio::test(flavor = "multi_thread")]
async fn halting_request_system_call_fails_mining() {
    let config = NodeConfig::test().with_hardfork(Some(EthereumHardfork::Prague.into()));
    let (api, handle) = spawn(config).await;
    // The withdrawal requests contract loops until it runs out of gas.
    let withdrawals = address!("0x00000961ef480eb55e80d19ad83579a64c007002");
    api.anvil_set_code(withdrawals, Bytes::from_static(&[0x5b, 0x5f, 0x56])).await.unwrap();

    let result =
        handle.http_provider().raw_request::<_, serde_json::Value>("evm_mine".into(), ()).await;
    let error = result.unwrap_err();
    let error = error.as_error_resp().unwrap();
    assert_eq!(error.code, -32603);
    assert_eq!(
        error.message,
        "failed to apply withdrawal requests contract call: execution halted: OutOfGas(Basic)"
    );
    assert_eq!(api.backend.best_number(), 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn failed_anvil_mine_preserves_interval_adjustment() {
    let config = NodeConfig::test()
        .with_hardfork(Some(EthereumHardfork::Prague.into()))
        .with_base_fee(Some(0));
    let (api, _) = spawn(config).await;
    let withdrawals = address!("0x00000961ef480eb55e80d19ad83579a64c007002");
    api.anvil_set_code(withdrawals, Bytes::from_static(&[0x5f, 0x5f, 0xfd])).await.unwrap();
    let genesis = api.block_by_number(BlockNumberOrTag::Latest).await.unwrap().unwrap();
    api.evm_set_block_timestamp_interval(17).unwrap();

    api.anvil_mine(Some(U256::from(2)), Some(U256::from(60))).await.unwrap_err();
    api.anvil_set_code(withdrawals, Bytes::new()).await.unwrap();
    api.mine_one().await.unwrap();
    let block = api.block_by_number(BlockNumberOrTag::Latest).await.unwrap().unwrap();
    assert_eq!(block.header.timestamp, genesis.header.timestamp + 17);
    assert!(api.evm_remove_block_timestamp_interval().unwrap());
}

#[tokio::test(flavor = "multi_thread")]
async fn instant_mining_reselects_from_live_pool_after_failure() {
    for drop_failed_transaction in [false, true] {
        let config = NodeConfig::test()
            .with_hardfork(Some(EthereumHardfork::Prague.into()))
            .with_base_fee(Some(0));
        let (api, handle) = spawn(config).await;
        let provider = handle.http_provider();
        let accounts = handle.dev_wallets().collect::<Vec<_>>();
        let withdrawals = address!("0x00000961ef480eb55e80d19ad83579a64c007002");
        api.anvil_set_code(withdrawals, Bytes::from_static(&[0x5f, 0x5f, 0xfd])).await.unwrap();

        let first = TransactionRequest::default()
            .from(accounts[0].address())
            .to(accounts[1].address())
            .value(U256::ONE);
        let first_hash = api.send_transaction(WithOtherFields::new(first)).await.unwrap();
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(api.backend.best_number(), 0);
        assert!(provider.get_transaction_receipt(first_hash).await.unwrap().is_none());

        if drop_failed_transaction {
            assert_eq!(api.anvil_drop_transaction(first_hash).await.unwrap(), Some(first_hash));
        }
        api.anvil_set_code(withdrawals, Bytes::new()).await.unwrap();
        let second = TransactionRequest::default()
            .from(accounts[1].address())
            .to(accounts[2].address())
            .value(U256::ONE);
        let second_hash = api.send_transaction(WithOtherFields::new(second)).await.unwrap();

        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if provider.get_transaction_receipt(second_hash).await.unwrap().is_some() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        let first_receipt = provider.get_transaction_receipt(first_hash).await.unwrap();
        assert_eq!(first_receipt.is_some(), !drop_failed_transaction);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn fixed_and_mixed_mining_failures_remain_bounded() {
    for mixed in [false, true] {
        let config = NodeConfig::test()
            .with_hardfork(Some(EthereumHardfork::Prague.into()))
            .with_base_fee(Some(0))
            .with_mixed_mining(mixed, Some(Duration::from_millis(100)));
        let (api, _handle) = spawn(config).await;
        let withdrawals = address!("0x00000961ef480eb55e80d19ad83579a64c007002");
        api.anvil_set_code(withdrawals, Bytes::from_static(&[0x5f, 0x5f, 0xfd])).await.unwrap();
        tokio::time::sleep(Duration::from_millis(250)).await;
        assert_eq!(api.backend.best_number(), 0, "mixed={mixed}");

        api.anvil_set_code(withdrawals, Bytes::new()).await.unwrap();
        tokio::time::timeout(Duration::from_secs(5), async {
            while api.backend.best_number() == 0 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("scheduler did not recover, mixed={mixed}"));
        assert_eq!(api.backend.best_number(), 1, "mixed={mixed}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn test_reorg_zero_depth_with_transactions_is_rejected() {
    let (api, _handle) = spawn(NodeConfig::test()).await;
    api.mine_one().await.unwrap();
    let tip = api.block_number().unwrap();

    // Nothing is mined by a reorg of depth 0, so a transaction can't be placed anywhere.
    let err = api
        .anvil_reorg(ReorgOptions {
            depth: 0,
            tx_block_pairs: vec![(TransactionData::JSON(TransactionRequest::default().into()), 0)],
        })
        .await
        .unwrap_err();
    assert!(err.to_string().contains("Reorg depth must be at least 1"), "{err}");

    // Block numbers are still checked against the last reorged block.
    let err = api
        .anvil_reorg(ReorgOptions {
            depth: 1,
            tx_block_pairs: vec![(TransactionData::JSON(TransactionRequest::default().into()), 1)],
        })
        .await
        .unwrap_err();
    assert!(err.to_string().contains("must not exceed (depth-1) 0"), "{err}");

    assert_eq!(api.block_number().unwrap(), tip);
}

#[tokio::test(flavor = "multi_thread")]
async fn test_reorg_blockhash_opcode_consistency() {
    let (api, handle) = spawn(NodeConfig::test()).await;
    let provider = handle.http_provider();

    let multicall = Multicall::deploy(&provider).await.unwrap();

    api.evm_mine(Some(MineOptions::Options { timestamp: None, blocks: Some(200) })).await.unwrap();

    let tip_before_reorg = api.block_number().unwrap().to::<u64>();

    let mut cached_hashes: Vec<(u64, alloy_primitives::B256, alloy_primitives::B256)> = Vec::new();
    for i in 1..=10 {
        let block_num = tip_before_reorg - i;
        let rpc_hash =
            provider.get_block_by_number(block_num.into()).await.unwrap().unwrap().header.hash;
        let opcode_hash = multicall.getBlockHash(U256::from(block_num)).call().await.unwrap();
        assert_eq!(rpc_hash, opcode_hash, "RPC and BLOCKHASH opcode should match before reorg");
        cached_hashes.push((block_num, rpc_hash, opcode_hash));
    }

    let tx = TransactionRequest::default();
    api.anvil_reorg(ReorgOptions {
        depth: 5,
        tx_block_pairs: vec![(TransactionData::JSON(tx.into()), 0)],
    })
    .await
    .unwrap();

    api.mine_one().await.unwrap();

    for (block_num, rpc_before, opcode_before) in &cached_hashes {
        let rpc_after =
            provider.get_block_by_number((*block_num).into()).await.unwrap().unwrap().header.hash;
        let opcode_after = multicall.getBlockHash(U256::from(*block_num)).call().await.unwrap();
        if *block_num <= tip_before_reorg.saturating_sub(5) {
            assert_eq!(
                rpc_after, *rpc_before,
                "Block {block_num}: hash should not change for non-reorged blocks"
            );
            assert_eq!(
                opcode_after, *opcode_before,
                "Block {block_num}: BLOCKHASH should not change for non-reorged blocks"
            );
        }
        assert_eq!(
            rpc_after, opcode_after,
            "Block {block_num}: RPC ({rpc_after}) and BLOCKHASH opcode ({opcode_after}) should match after reorg"
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn test_reorg_deep_blockhash_consistency() {
    let (api, handle) = spawn(NodeConfig::test()).await;
    let provider = handle.http_provider();

    let multicall = Multicall::deploy(&provider).await.unwrap();

    // Mine 300 blocks (more than BLOCKHASH limit of 256)
    api.evm_mine(Some(MineOptions::Options { timestamp: None, blocks: Some(300) })).await.unwrap();

    let tip_before_reorg = api.block_number().unwrap().to::<u64>();
    assert!(tip_before_reorg > 256, "Need more than 256 blocks for this test");

    // Check blocks within the 256 window before reorg
    let mut cached_hashes: Vec<(u64, alloy_primitives::B256)> = Vec::new();
    for i in [1, 10, 100, 200, 255] {
        let block_num = tip_before_reorg - i;
        let rpc_hash =
            provider.get_block_by_number(block_num.into()).await.unwrap().unwrap().header.hash;
        let opcode_hash = multicall.getBlockHash(U256::from(block_num)).call().await.unwrap();
        assert_eq!(rpc_hash, opcode_hash, "RPC and BLOCKHASH opcode should match before reorg");
        cached_hashes.push((block_num, rpc_hash));
    }

    // Perform a deep reorg (50 blocks)
    let tx = TransactionRequest::default();
    api.anvil_reorg(ReorgOptions {
        depth: 50,
        tx_block_pairs: vec![(TransactionData::JSON(tx.into()), 0)],
    })
    .await
    .unwrap();

    api.mine_one().await.unwrap();

    let tip_after_reorg = api.block_number().unwrap().to::<u64>();

    // Verify blocks still in the 256 window have consistent hashes
    for (block_num, rpc_before) in &cached_hashes {
        // Skip blocks that were reorged
        if *block_num > tip_after_reorg - 50 {
            continue;
        }
        let rpc_after =
            provider.get_block_by_number((*block_num).into()).await.unwrap().unwrap().header.hash;
        let opcode_after = multicall.getBlockHash(U256::from(*block_num)).call().await.unwrap();
        assert_eq!(
            rpc_after, *rpc_before,
            "Block {block_num}: hash should not change for non-reorged blocks"
        );
        assert_eq!(
            rpc_after, opcode_after,
            "Block {block_num}: RPC and BLOCKHASH should match after deep reorg"
        );
    }

    // Verify BLOCKHASH returns 0 for blocks outside the 256 window
    let old_block = tip_after_reorg.saturating_sub(257);
    if old_block > 0 {
        let opcode_hash = multicall.getBlockHash(U256::from(old_block)).call().await.unwrap();
        assert_eq!(
            opcode_hash,
            alloy_primitives::B256::ZERO,
            "BLOCKHASH should return 0 for blocks outside 256 window"
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn test_rollback() {
    let (api, handle) = spawn(NodeConfig::test()).await;
    let provider = handle.http_provider();

    // Mine 5 blocks
    for _ in 0..5 {
        api.mine_one().await.unwrap();
    }

    // Get block 4 for later comparison
    let block4 = provider.get_block(4.into()).await.unwrap().unwrap();

    // Rollback with None should rollback 1 block
    api.anvil_rollback(None).await.unwrap();

    // Assert we're at block 4 and the block contents are kept the same
    let head = provider.get_block(BlockId::latest()).await.unwrap().unwrap();
    assert_eq!(head, block4);

    // Get blocks 1 and 2 for comparison.
    let block1 = provider.get_block(1.into()).await.unwrap().unwrap();
    let original_block2 = provider.get_block(2.into()).await.unwrap().unwrap();

    // Rollback to block 1
    let depth = 3; // from block 4 to block 1
    api.anvil_rollback(Some(depth)).await.unwrap();

    // Assert we're at block 1 and the block contents are kept the same
    let head = provider.get_block(BlockId::latest()).await.unwrap().unwrap();
    assert_eq!(head, block1);

    // Latest execution sees block 1's base fee, not the discarded head's.
    let basefee_call = WithOtherFields::new(
        TransactionRequest::default()
            .from(handle.dev_accounts().next().unwrap())
            .with_deploy_code(Bytes::from_static(&[0x48, 0x5f, 0x52, 0x60, 0x20, 0x5f, 0xf3]))
            .gas_price(10_000_000_000),
    );
    let basefee = api.call(basefee_call, None, Default::default()).await.unwrap();
    assert_eq!(U256::from_be_slice(&basefee), U256::from(block1.header.base_fee_per_gas.unwrap()));

    // The replacement block 2 inherits its base fee from block 1, like the original block 2.
    api.mine_one().await.unwrap();
    let block2 = provider.get_block(2.into()).await.unwrap().unwrap();
    assert_eq!(block2.header.base_fee_per_gas, original_block2.header.base_fee_per_gas);

    // Rolling back to genesis restores the startup fee for block 1.
    api.anvil_rollback(Some(2)).await.unwrap();
    api.mine_one().await.unwrap();
    let replacement_block1 = provider.get_block(1.into()).await.unwrap().unwrap();
    assert_eq!(replacement_block1.header.base_fee_per_gas, block1.header.base_fee_per_gas);
}

#[tokio::test(flavor = "multi_thread")]
async fn test_reorg_prices_json_transactions_from_common_block() {
    let (api, handle) = spawn(NodeConfig::test().with_base_fee(Some(20_000_000_000))).await;
    let provider = handle.http_provider();
    let accounts = handle.dev_accounts().collect::<Vec<_>>();

    for _ in 0..3 {
        api.mine_one().await.unwrap();
    }
    let original_block2 = provider.get_block(2.into()).await.unwrap().unwrap();

    // The fee-less transaction must be priced for the new block 2, not for the next block of the
    // discarded chain.
    let tx = TransactionRequest::default().from(accounts[0]).to(accounts[1]).value(U256::from(1));
    api.anvil_reorg(ReorgOptions {
        depth: 2,
        tx_block_pairs: vec![(TransactionData::JSON(tx.into()), 0)],
    })
    .await
    .unwrap();

    let block2 = provider.get_block(2.into()).await.unwrap().unwrap();
    assert_eq!(block2.header.base_fee_per_gas, original_block2.header.base_fee_per_gas);
    assert_eq!(block2.transactions.len(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn test_reorg_estimates_json_tx_gas_against_common_block() {
    let (api, handle) = spawn(NodeConfig::test()).await;
    let provider = handle.http_provider();
    let sender = handle.dev_accounts().next().unwrap();

    // `COUNTER_INIT_CODE` writes slot zero during creation. This init code installs the same
    // runtime and leaves the slot unset, so the first call on the deploy block is a
    // zero-to-nonzero SSTORE.
    let init_code = alloy_primitives::bytes!("600a600c600039600a6000f360005460010160005500");
    api.anvil_set_auto_mine(false).await.unwrap();
    let deploy = TransactionRequest::default().from(sender).with_deploy_code(init_code);
    api.send_transaction(WithOtherFields::new(deploy)).await.unwrap();
    api.mine_one().await.unwrap();

    let deploy_block = provider.get_block(1.into()).full().await.unwrap().unwrap();
    let deploy_hash = deploy_block.transactions.hashes().next().unwrap();
    let deploy_receipt = provider.get_transaction_receipt(deploy_hash).await.unwrap().unwrap();
    assert!(deploy_receipt.status());
    let contract = deploy_receipt.contract_address.unwrap();
    assert_eq!(provider.get_code_at(contract).await.unwrap(), abi::COUNTER_RUNTIME_CODE);
    assert_eq!(provider.get_storage_at(contract, U256::ZERO).await.unwrap(), U256::ZERO);

    // One increment per block. After five calls the head prices a nonzero slot, while a depth-5
    // reorg executes on the deploy block.
    for _ in 0..5 {
        let call = TransactionRequest::default().from(sender).to(contract);
        api.send_transaction(WithOtherFields::new(call)).await.unwrap();
        api.mine_one().await.unwrap();
    }
    api.anvil_set_auto_mine(true).await.unwrap();

    let head = provider.get_block_number().await.unwrap();
    assert_eq!(head, 6);
    assert_eq!(provider.get_storage_at(contract, U256::ZERO).await.unwrap(), U256::from(5));

    let increase = TransactionRequest::default().from(sender).to(contract);
    api.anvil_reorg(ReorgOptions {
        depth: 5,
        tx_block_pairs: vec![
            (TransactionData::JSON(increase.clone().into()), 0),
            (TransactionData::JSON(increase.clone().into()), 0),
            (TransactionData::JSON(increase.into()), 0),
        ],
    })
    .await
    .unwrap();

    assert_eq!(provider.get_block_number().await.unwrap(), head);
    let block = provider.get_block(2.into()).full().await.unwrap().unwrap();
    assert_eq!(block.transactions.len(), 3);
    for hash in block.transactions.hashes() {
        let receipt = provider.get_transaction_receipt(hash).await.unwrap().unwrap();
        assert!(receipt.status(), "reorged call {hash} reverted: {receipt:?}");
    }
    assert_eq!(provider.get_storage_at(contract, U256::ZERO).await.unwrap(), U256::from(3));
}

// A missing gas limit is estimated after the transactions before it in the reorged chain, so a call
// to a contract deployed earlier in the reorg gets enough gas.
#[tokio::test(flavor = "multi_thread")]
async fn test_reorg_estimates_json_tx_gas_after_earlier_reorg_txs() {
    let (api, handle) = spawn(NodeConfig::test()).await;
    let provider = handle.http_provider();
    let sender = handle.dev_accounts().next().unwrap();
    for _ in 0..2 {
        api.mine_one().await.unwrap();
    }

    // Installs a runtime that increments slot zero on every call.
    let init_code = alloy_primitives::bytes!("600a600c600039600a6000f360005460010160005500");
    let contract = sender.create(0);
    let deploy = TransactionRequest::default().from(sender).with_deploy_code(init_code);
    let call = TransactionRequest::default().from(sender).to(contract);
    api.anvil_reorg(ReorgOptions {
        depth: 2,
        tx_block_pairs: vec![
            (TransactionData::JSON(deploy.into()), 0),
            (TransactionData::JSON(call.clone().into()), 0),
            (TransactionData::JSON(call.clone().into()), 0),
            (TransactionData::JSON(call.into()), 1),
        ],
    })
    .await
    .unwrap();

    for number in [1, 2] {
        let block = provider.get_block(number.into()).await.unwrap().unwrap();
        for hash in block.transactions.hashes() {
            let receipt = provider.get_transaction_receipt(hash).await.unwrap().unwrap();
            assert!(receipt.status(), "reorged tx {hash} reverted: {receipt:?}");
        }
    }
    assert_eq!(provider.get_storage_at(contract, U256::ZERO).await.unwrap(), U256::from(3));
}

// A missing gas limit is estimated at the number of the block that runs it.
#[tokio::test(flavor = "multi_thread")]
async fn test_reorg_estimates_json_tx_gas_at_reorg_block_number() {
    let (api, handle) = spawn(NodeConfig::test()).await;
    let provider = handle.http_provider();
    let sender = handle.dev_accounts().next().unwrap();
    // Stores to slot zero only above block 1, the common block of the reorg below.
    let contract = Address::repeat_byte(0x42);
    api.anvil_set_code(contract, alloy_primitives::bytes!("43600110600857005b600160005500"))
        .await
        .unwrap();
    for _ in 0..3 {
        api.mine_one().await.unwrap();
    }

    let call = TransactionRequest::default().from(sender).to(contract);
    api.anvil_reorg(ReorgOptions {
        depth: 2,
        tx_block_pairs: vec![(TransactionData::JSON(call.into()), 1)],
    })
    .await
    .unwrap();

    let block = provider.get_block(3.into()).await.unwrap().unwrap();
    let hash = block.transactions.hashes().next().unwrap();
    let receipt = provider.get_transaction_receipt(hash).await.unwrap().unwrap();
    assert!(receipt.status(), "reorged call reverted: {receipt:?}");
    assert_eq!(provider.get_storage_at(contract, U256::ZERO).await.unwrap(), U256::from(1));
}

// A missing gas limit is estimated with the `prevrandao` of the block that runs it.
#[tokio::test(flavor = "multi_thread")]
async fn test_reorg_estimates_json_tx_gas_with_reorg_block_prevrandao() {
    let (api, handle) = spawn(NodeConfig::test()).await;
    let provider = handle.http_provider();
    let sender = handle.dev_accounts().next().unwrap();
    // Stores to slot zero unless `prevrandao` equals the calldata.
    let contract = Address::repeat_byte(0x42);
    api.anvil_set_code(contract, alloy_primitives::bytes!("4460003514600e576001600055005b00"))
        .await
        .unwrap();
    for _ in 0..3 {
        api.mine_one().await.unwrap();
    }

    // The common block's `prevrandao` is not the one of the block mined on top of it.
    let common = provider.get_block(1.into()).await.unwrap().unwrap();
    let call = TransactionRequest::default()
        .from(sender)
        .to(contract)
        .input(common.header.mix_hash.unwrap().0.to_vec().into());
    api.anvil_reorg(ReorgOptions {
        depth: 2,
        tx_block_pairs: vec![(TransactionData::JSON(call.into()), 0)],
    })
    .await
    .unwrap();

    let block = provider.get_block(2.into()).await.unwrap().unwrap();
    let hash = block.transactions.hashes().next().unwrap();
    let receipt = provider.get_transaction_receipt(hash).await.unwrap().unwrap();
    assert!(receipt.status(), "reorged call reverted: {receipt:?}");
    assert_eq!(provider.get_storage_at(contract, U256::ZERO).await.unwrap(), U256::from(1));
}

#[tokio::test(flavor = "multi_thread")]
async fn test_rollback_to_genesis_restores_initial_fees() {
    // The genesis header records 1 gwei, but the explicit zero base fee applies to block 1.
    let (zero_api, zero_handle) = spawn(
        NodeConfig::test()
            .with_hardfork(Some(EthereumHardfork::default().into()))
            .with_genesis(Some(Genesis {
                config: ChainConfig { london_block: Some(0), ..Default::default() },
                base_fee_per_gas: Some(INITIAL_BASE_FEE.into()),
                ..Default::default()
            }))
            .with_base_fee(Some(0)),
    )
    .await;
    zero_api.mine_one().await.unwrap();
    // The reset genesis header keeps the live 123 wei, but block 1 starts at the default fee.
    let (reset_api, reset_handle) = spawn(NodeConfig::test()).await;
    reset_api.anvil_set_next_block_base_fee_per_gas(U256::from(123)).await.unwrap();
    reset_api.anvil_reset(None).await.unwrap();
    reset_api.mine_one().await.unwrap();
    // The loaded chain was seeded with a zero base fee, unlike the default destination node.
    let (source_api, _source_handle) = spawn(NodeConfig::test().with_base_fee(Some(0))).await;
    source_api.mine_one().await.unwrap();
    let dump = source_api.anvil_dump_state(Some(true)).await.unwrap();
    let (load_api, load_handle) = spawn(NodeConfig::test()).await;
    load_api.anvil_load_state(dump).await.unwrap();

    for (api, handle, expected) in [
        (zero_api, zero_handle, 0),
        (reset_api, reset_handle, INITIAL_BASE_FEE),
        (load_api, load_handle, 0),
    ] {
        api.anvil_rollback(Some(1)).await.unwrap();
        api.mine_one().await.unwrap();
        let block1 = handle.http_provider().get_block(1.into()).await.unwrap().unwrap();
        assert_eq!(block1.header.base_fee_per_gas, Some(expected));
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn test_arb_get_block() {
    let (api, _handle) = spawn(NodeConfig::test().with_chain_id(Some(421611u64))).await;

    // Mine two blocks
    api.mine_one().await.unwrap();
    api.mine_one().await.unwrap();

    let best_number = api.block_number().unwrap().to::<u64>();

    assert_eq!(best_number, 2);

    let block = api.block_by_number(1.into()).await.unwrap().unwrap();

    assert_eq!(block.header.number, 1);
}

// Set next_block_timestamp same as previous block
// api.evm_set_next_block_timestamp(0).unwrap();
#[tokio::test(flavor = "multi_thread")]
async fn test_mine_blk_with_prev_timestamp() {
    let (api, handle) = spawn(NodeConfig::test()).await;
    let provider = handle.http_provider();

    let init_blk = provider.get_block(BlockId::latest()).await.unwrap().unwrap();

    let init_number = init_blk.header.number;
    let init_timestamp = init_blk.header.timestamp;

    // mock timestamp
    api.evm_set_next_block_timestamp(init_timestamp).unwrap();

    api.mine_one().await.unwrap();

    let block = provider.get_block(BlockId::latest()).await.unwrap().unwrap();

    let next_blk_num = block.header.number;
    let next_blk_timestamp = block.header.timestamp;

    assert_eq!(next_blk_num, init_number + 1);
    assert_eq!(next_blk_timestamp, init_timestamp);

    // Sleep for 1 second
    tokio::time::sleep(Duration::from_secs(1)).await;

    // Subsequent block should have a greater timestamp than previous block
    api.mine_one().await.unwrap();

    let block = provider.get_block(BlockId::latest()).await.unwrap().unwrap();

    let third_blk_num = block.header.number;
    let third_blk_timestamp = block.header.timestamp;

    assert_eq!(third_blk_num, init_number + 2);
    assert_ne!(third_blk_timestamp, next_blk_timestamp);
    assert!(third_blk_timestamp > next_blk_timestamp);
}

// increase time by 0 seconds i.e next_block_timestamp = prev_block_timestamp
#[tokio::test(flavor = "multi_thread")]
async fn test_increase_time_by_zero() {
    let (api, handle) = spawn(NodeConfig::test()).await;
    let provider = handle.http_provider();

    let init_blk = provider.get_block(BlockId::latest()).await.unwrap().unwrap();

    let init_number = init_blk.header.number;
    let init_timestamp = init_blk.header.timestamp;

    api.evm_set_next_block_timestamp(init_timestamp).unwrap();

    api.mine_one().await.unwrap();

    let block = provider.get_block(BlockId::latest()).await.unwrap().unwrap();

    let next_blk_num = block.header.number;
    let next_blk_timestamp = block.header.timestamp;

    assert_eq!(next_blk_num, init_number + 1);
    assert_eq!(next_blk_timestamp, init_timestamp);
}

// evm_mine(MineOptions::Timestamp(prev_block_timestamp))
#[tokio::test(flavor = "multi_thread")]
async fn evm_mine_blk_with_same_timestamp() {
    let (api, handle) = spawn(NodeConfig::test()).await;
    let provider = handle.http_provider();

    let init_blk = provider.get_block(BlockId::latest()).await.unwrap().unwrap();

    let init_number = init_blk.header.number;
    let init_timestamp = init_blk.header.timestamp;

    api.evm_mine(Some(MineOptions::Timestamp(Some(init_timestamp)))).await.unwrap();

    let block = provider.get_block(BlockId::latest()).await.unwrap().unwrap();

    let next_blk_num = block.header.number;
    let next_blk_timestamp = block.header.timestamp;

    assert_eq!(next_blk_num, init_number + 1);
    assert_eq!(next_blk_timestamp, init_timestamp);
}

#[tokio::test(flavor = "multi_thread")]
async fn test_mine_blocks_with_increasing_timestamps() {
    let (api, _) = spawn(NodeConfig::test()).await;
    let init_block = api.block_by_number(0.into()).await.unwrap().unwrap();

    api.anvil_mine(Some(U256::from(4)), None).await.unwrap();

    let mut timestamps = vec![init_block.header.timestamp];
    for number in 1..=4 {
        let block = api.block_by_number(number.into()).await.unwrap().unwrap();
        timestamps.push(block.header.timestamp);
    }

    assert!(timestamps.windows(2).all(|window| window[0] < window[1]), "{timestamps:#?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn test_mine_blocks_with_zero_interval() {
    let (api, _) = spawn(NodeConfig::test()).await;
    let init_block = api.block_by_number(0.into()).await.unwrap().unwrap();

    api.anvil_mine(Some(U256::from(4)), Some(U256::ZERO)).await.unwrap();

    // A zero interval allows equal timestamps but never goes backwards; the wall clock decides.
    let mut prev = init_block.header.timestamp;
    for number in 1..=4 {
        let block = api.block_by_number(number.into()).await.unwrap().unwrap();
        assert!(block.header.timestamp >= prev, "block {number} went backwards");
        prev = block.header.timestamp;
    }
    assert!(prev <= init_block.header.timestamp + 1, "blocks should share the wall-clock second");

    api.anvil_mine(Some(U256::from(1)), None).await.unwrap();
    let next_block = api.block_by_number(5.into()).await.unwrap().unwrap();
    assert!(next_block.header.timestamp > prev);
}

#[tokio::test(flavor = "multi_thread")]
async fn test_mine_blocks_increase_after_time_jump() {
    let (api, _) = spawn(NodeConfig::test()).await;
    let init_block = api.block_by_number(0.into()).await.unwrap().unwrap();

    api.anvil_mine(Some(U256::from(1)), Some(U256::from(10_000))).await.unwrap();
    api.anvil_mine(Some(U256::from(3)), None).await.unwrap();

    let mut timestamps = Vec::with_capacity(4);
    for number in 1..=4 {
        let block = api.block_by_number(number.into()).await.unwrap().unwrap();
        timestamps.push(block.header.timestamp);
    }

    // A positive interval also adds to the wall-clock offset, so a slow run may add a second.
    assert!(timestamps[0] >= init_block.header.timestamp + 10_000, "{timestamps:#?}");
    assert!(timestamps.windows(2).all(|window| window[0] < window[1]), "{timestamps:#?}");
}

// <https://github.com/foundry-rs/foundry/issues/8962>
#[tokio::test(flavor = "multi_thread")]
async fn test_mine_first_block_with_interval() {
    let (api, _) = spawn(NodeConfig::test()).await;

    let init_block = api.block_by_number(0.into()).await.unwrap().unwrap();
    let init_timestamp = init_block.header.timestamp;

    // Mine 2 blocks with interval of 60.
    let _ = api.anvil_mine(Some(U256::from(2)), Some(U256::from(60))).await;

    let first_block = api.block_by_number(1.into()).await.unwrap().unwrap();
    assert_eq!(first_block.header.timestamp, init_timestamp + 60);

    let second_block = api.block_by_number(2.into()).await.unwrap().unwrap();
    assert_eq!(second_block.header.timestamp, init_timestamp + 120);
}

#[tokio::test(flavor = "multi_thread")]
async fn test_safe_and_finalized_use_configured_slots_in_epoch() {
    let (api, _) = spawn(NodeConfig::test().with_slots_in_an_epoch(2)).await;

    api.anvil_mine(Some(U256::from(5)), None).await.unwrap();
    tokio::time::sleep(Duration::from_millis(100)).await;

    let safe_block = api.block_by_number(BlockNumberOrTag::Safe).await.unwrap().unwrap();
    assert_eq!(safe_block.header.number, 3);

    let finalized_block = api.block_by_number(BlockNumberOrTag::Finalized).await.unwrap().unwrap();
    assert_eq!(finalized_block.header.number, 1);

    let safe_history = api.fee_history(U256::ONE, BlockNumberOrTag::Safe, vec![]).await.unwrap();
    assert_eq!(safe_history.oldest_block, 3);

    let finalized_history =
        api.fee_history(U256::ONE, BlockNumberOrTag::Finalized, vec![]).await.unwrap();
    assert_eq!(finalized_history.oldest_block, 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn test_anvil_reset_non_fork() {
    let (api, handle) = spawn(NodeConfig::test()).await;
    let provider = handle.http_provider();

    // Get initial state
    let init_block = provider.get_block(BlockId::latest()).await.unwrap().unwrap();
    let init_accounts = api.accounts().unwrap();
    let init_balance = provider.get_balance(init_accounts[0]).await.unwrap();

    // Store the instance id before reset
    let instance_id_before = api.instance_id();

    // Mine some blocks and make transactions
    for _ in 0..5 {
        api.mine_one().await.unwrap();
    }

    // Send a transaction
    let to = Address::random();
    let val = U256::from(1337);
    let tx = TransactionRequest::default().with_from(init_accounts[0]).with_to(to).with_value(val);
    let tx = WithOtherFields::new(tx);

    let _ = provider.send_transaction(tx).await.unwrap().get_receipt().await.unwrap();

    // Check state has changed
    let block_before_reset = provider.get_block(BlockId::latest()).await.unwrap().unwrap();
    assert!(block_before_reset.header.number > init_block.header.number);

    let balance_before_reset = provider.get_balance(init_accounts[0]).await.unwrap();
    assert!(balance_before_reset < init_balance);

    let to_balance_before_reset = provider.get_balance(to).await.unwrap();
    assert_eq!(to_balance_before_reset, val);

    // Reset to fresh in-memory state (non-fork)
    api.anvil_reset(None).await.unwrap();

    // Check instance id has changed
    let instance_id_after = api.instance_id();
    assert_ne!(instance_id_before, instance_id_after);

    // Check we're back at genesis
    let block_after_reset = provider.get_block(BlockId::latest()).await.unwrap().unwrap();
    assert_eq!(block_after_reset.header.number, 0);

    // Check accounts are restored to initial state
    let balance_after_reset = provider.get_balance(init_accounts[0]).await.unwrap();
    assert_eq!(balance_after_reset, init_balance);

    // Check the recipient's balance is zero
    let to_balance_after_reset = provider.get_balance(to).await.unwrap();
    assert_eq!(to_balance_after_reset, U256::ZERO);

    // Test we can continue mining after reset
    api.mine_one().await.unwrap();
    let new_block = provider.get_block(BlockId::latest()).await.unwrap().unwrap();
    assert_eq!(new_block.header.number, 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn test_anvil_reset_fork_to_non_fork() {
    let (api, handle) = spawn(fork_config()).await;
    let provider = handle.http_provider();

    // Verify we're in fork mode
    let metadata = api.anvil_metadata().await.unwrap();
    assert!(metadata.forked_network.is_some());

    // Mine some blocks
    for _ in 0..3 {
        api.mine_one().await.unwrap();
    }

    // Reset to non-fork mode
    api.anvil_reset(None).await.unwrap();

    // Verify we're no longer in fork mode
    let metadata_after = api.anvil_metadata().await.unwrap();
    assert!(metadata_after.forked_network.is_none());

    // Check we're at block 0
    let block = provider.get_block(BlockId::latest()).await.unwrap().unwrap();
    assert_eq!(block.header.number, 0);

    // Verify we can still mine blocks
    api.mine_one().await.unwrap();
    let new_block = provider.get_block(BlockId::latest()).await.unwrap().unwrap();
    assert_eq!(new_block.header.number, 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn can_get_node_info_tempo_t0() {
    let config = NodeConfig::test_tempo().with_hardfork(Some(TempoHardfork::T0.into()));
    let (api, handle) = spawn(config).await;

    let node_info = api.anvil_node_info().await.unwrap();

    let provider = handle.http_provider();

    let block_number = provider.get_block_number().await.unwrap();
    let block = provider.get_block(BlockId::from(block_number)).await.unwrap().unwrap();

    let expected_node_info = NodeInfo {
        current_block_number: 0_u64,
        current_block_timestamp: block.header.timestamp,
        current_block_hash: block.header.hash,
        hard_fork: "T0".to_string(),
        transaction_order: "fees".to_owned(),
        environment: NodeEnvironment {
            base_fee: 10_000_000_000,
            chain_id: 31337,
            gas_limit: 500_000_000,
            gas_price: 11_000_000_000,
        },
        fork_config: NodeForkConfig {
            fork_url: None,
            fork_block_number: None,
            fork_retry_backoff: None,
        },
        network: Some("tempo".to_string()),
    };

    assert_eq!(node_info.inner, expected_node_info);
}

#[tokio::test(flavor = "multi_thread")]
async fn can_get_node_info_tempo_t5_from_chain_timestamp() {
    let timestamp = TempoHardfork::T5.mainnet_activation_timestamp().unwrap();
    let config = NodeConfig::test_tempo()
        .with_chain_id(Some(4217u64))
        .with_genesis_timestamp(Some(timestamp));
    let (api, _handle) = spawn(config).await;

    let node_info = api.anvil_node_info().await.unwrap();

    assert_eq!(node_info.hard_fork, "T5");
}

#[tokio::test(flavor = "multi_thread")]
async fn can_get_node_info_tempo_t1() {
    let config = NodeConfig::test_tempo().with_hardfork(Some(TempoHardfork::T1.into()));
    let (api, handle) = spawn(config).await;

    let node_info = api.anvil_node_info().await.unwrap();

    let provider = handle.http_provider();

    let block_number = provider.get_block_number().await.unwrap();
    let block = provider.get_block(BlockId::from(block_number)).await.unwrap().unwrap();

    let expected_node_info = NodeInfo {
        current_block_number: 0_u64,
        current_block_timestamp: block.header.timestamp,
        current_block_hash: block.header.hash,
        hard_fork: "T1".to_string(),
        transaction_order: "fees".to_owned(),
        environment: NodeEnvironment {
            base_fee: 20_000_000_000,
            chain_id: 31337,
            gas_limit: 500_000_000,
            gas_price: 21_000_000_000,
        },
        fork_config: NodeForkConfig {
            fork_url: None,
            fork_block_number: None,
            fork_retry_backoff: None,
        },
        network: Some("tempo".to_string()),
    };

    assert_eq!(node_info.inner, expected_node_info);
}

#[tokio::test(flavor = "multi_thread")]
#[cfg(feature = "monad")]
async fn can_get_node_info_monad() {
    let config = NodeConfig::test_monad()
        .with_hardfork(Some(foundry_evm_hardforks::MonadHardfork::MonadEight.into()));
    let (api, handle) = spawn(config).await;

    let node_info = api.anvil_node_info().await.unwrap();

    let provider = handle.http_provider();

    let block_number = provider.get_block_number().await.unwrap();
    let block = provider.get_block(BlockId::from(block_number)).await.unwrap().unwrap();

    let expected_node_info = NodeInfo {
        current_block_number: 0_u64,
        current_block_timestamp: block.header.timestamp,
        current_block_hash: block.header.hash,
        hard_fork: "MonadEight".to_string(),
        transaction_order: "fees".to_owned(),
        environment: NodeEnvironment {
            base_fee: U256::from_str("0x3b9aca00").unwrap().to(),
            chain_id: 31337,
            gas_limit: 30_000_000,
            gas_price: U256::from_str("0x77359400").unwrap().to(),
        },
        fork_config: NodeForkConfig {
            fork_url: None,
            fork_block_number: None,
            fork_retry_backoff: None,
        },
        network: Some("monad".to_string()),
    };

    assert_eq!(node_info.inner, expected_node_info);
}

#[tokio::test(flavor = "multi_thread")]
#[cfg(feature = "optimism")]
async fn can_get_node_info_optimism() {
    let (api, _) = spawn(NodeConfig::test().with_optimism()).await;

    assert_eq!(api.anvil_node_info().await.unwrap().network.as_deref(), Some("optimism"));
}

#[tokio::test(flavor = "multi_thread")]
async fn can_get_default_base_fee_tempo_t0() {
    let config = NodeConfig::test_tempo().with_hardfork(Some(TempoHardfork::T0.into()));
    let (api, handle) = spawn(config).await;
    let provider = handle.http_provider();

    api.mine_one().await.unwrap();

    let block = provider.get_block(BlockId::latest()).await.unwrap().unwrap();
    assert_eq!(
        block.header.base_fee_per_gas,
        Some(10_000_000_000),
        "T0 base fee should be 10 billion attodollars"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn can_get_automine_state() {
    let (api, handle) = spawn(NodeConfig::test()).await;
    let provider = handle.http_provider();

    // Queried over RPC so the request name, parameter handling and dispatch arm are covered too,
    // not just the handler.
    let automine =
        async || provider.client().request_noparams::<bool>("anvil_getAutomine").await.unwrap();

    assert!(automine().await);

    api.anvil_set_auto_mine(false).await.unwrap();
    assert!(!automine().await);

    // Interval mining is a separate mode and also reports automining as disabled.
    api.anvil_set_interval_mining(1).unwrap();
    assert!(!automine().await);

    api.anvil_set_auto_mine(true).await.unwrap();
    assert!(automine().await);
}

#[tokio::test(flavor = "multi_thread")]
async fn can_drop_all_transactions() {
    let (api, handle) = spawn(NodeConfig::test()).await;
    api.anvil_set_auto_mine(false).await.unwrap();

    let provider = handle.http_provider();
    let sender = handle.dev_wallets().next().unwrap().address();

    for nonce in 0..3u64 {
        api.send_transaction(WithOtherFields::new(
            TransactionRequest::default()
                .with_from(sender)
                .with_to(Address::repeat_byte(0x22))
                .with_value(U256::ONE)
                .with_nonce(nonce),
        ))
        .await
        .unwrap();
    }
    assert_eq!(provider.txpool_status().await.unwrap().pending, 3);

    let _: () = provider.client().request_noparams("anvil_dropAllTransactions").await.unwrap();

    let status = provider.txpool_status().await.unwrap();
    assert_eq!(status.pending, 0);
    assert_eq!(status.queued, 0);

    // Dropping an empty pool is a no-op rather than an error.
    let _: () = provider.client().request_noparams("anvil_dropAllTransactions").await.unwrap();

    // The chain did not advance as a result of dropping.
    assert_eq!(provider.get_block_number().await.unwrap(), 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn can_send_unsigned_transaction() {
    let (api, handle) = spawn(NodeConfig::test()).await;
    let provider = handle.http_provider();

    // Any address can send, without a signer and without impersonating it first.
    let sender = Address::repeat_byte(0x77);
    let recipient = Address::repeat_byte(0x88);
    api.anvil_set_balance(sender, U256::from(1e18 as u64)).await.unwrap();

    // Mine explicitly: the handler returns as soon as the transaction is pooled.
    api.anvil_set_auto_mine(false).await.unwrap();
    let hash: B256 = provider
        .client()
        .request(
            "eth_sendUnsignedTransaction",
            (WithOtherFields::new(
                TransactionRequest::default()
                    .with_from(sender)
                    .with_to(recipient)
                    .with_value(U256::from(1234)),
            ),),
        )
        .await
        .unwrap();
    api.mine_one().await.unwrap();

    let receipt = provider.get_transaction_receipt(hash).await.unwrap().unwrap();
    assert!(receipt.status());
    assert_eq!(receipt.from, sender);
    assert_eq!(provider.get_balance(recipient).await.unwrap(), U256::from(1234));
    assert_eq!(provider.get_transaction_count(sender).await.unwrap(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn send_unsigned_transaction_requires_a_sender() {
    let (_api, handle) = spawn(NodeConfig::test()).await;
    let provider = handle.http_provider();

    let err = provider
        .client()
        .request::<_, B256>(
            "eth_sendUnsignedTransaction",
            (WithOtherFields::new(
                TransactionRequest::default()
                    .with_to(Address::repeat_byte(0x99))
                    .with_value(U256::ONE),
            ),),
        )
        .await
        .unwrap_err();
    let err = err.as_error_resp().unwrap();
    assert_eq!(err.code, -32602);
    assert!(err.message.contains("No Signer available"), "unexpected error: {err}");
}

// https://github.com/foundry-rs/foundry/issues/17725
#[tokio::test(flavor = "multi_thread")]
async fn test_rollback_and_reorg_respect_genesis_block_number() {
    let (api, _handle) = spawn(NodeConfig::test().with_genesis_block_number(Some(100u64))).await;
    api.anvil_mine(Some(U256::from(2)), None).await.unwrap();
    assert_eq!(api.backend.best_number(), 102);

    let err = api.debug_execution_witness(BlockNumberOrTag::Number(100)).await.unwrap_err();
    assert_eq!(err.to_string(), "genesis block has no parent state to build a witness from");

    // Depth 3 would go below genesis.
    let err = api.anvil_rollback(Some(3)).await.unwrap_err();
    let BlockchainError::RpcError(err) = err else { panic!("unexpected rollback error: {err}") };
    assert_eq!(
        err,
        RpcError::invalid_params(
            "Rollback depth must not exceed current chain height: current height 102, depth 3, genesis 100"
        )
    );
    let err = api.anvil_reorg(ReorgOptions { depth: 3, tx_block_pairs: vec![] }).await.unwrap_err();
    let BlockchainError::RpcError(err) = err else { panic!("unexpected reorg error: {err}") };
    assert_eq!(
        err,
        RpcError::invalid_params(
            "Reorg depth must not exceed current chain height: current height 102, depth 3, genesis 100"
        )
    );

    // Depth 2 reaches exactly genesis.
    api.anvil_reorg(ReorgOptions { depth: 2, tx_block_pairs: vec![] }).await.unwrap();
    assert_eq!(api.backend.best_number(), 102);
    api.anvil_rollback(Some(2)).await.unwrap();
    assert_eq!(api.backend.best_number(), 100);
}

#[tokio::test(flavor = "multi_thread")]
async fn lifecycle_transitions_do_not_wait_for_sync_transaction() {
    let (api, handle) = spawn(NodeConfig::test().with_no_mining(true)).await;
    let provider = handle.http_provider();
    let sender = handle.dev_accounts().next().unwrap();
    let request = WithOtherFields::new(
        TransactionRequest::default()
            .with_from(sender)
            .with_to(Address::repeat_byte(0x77))
            .with_value(U256::ONE),
    );
    let send_sync =
        || provider.client().request::<_, FoundryTxReceipt>("eth_sendTransactionSync", (&request,));
    // Drives the RPC until its transaction is pooled and the RPC waits for a receipt.
    async fn wait_until_pooled(
        provider: &impl TxPoolApi<AnyNetwork>,
        send: &mut (impl Future + Unpin),
    ) {
        loop {
            assert!(futures::poll!(&mut *send).is_pending());
            if provider.txpool_status().await.unwrap().pending == 1 {
                break;
            }
            tokio::task::yield_now().await;
        }
    }
    let mine = || provider.client().request::<_, String>("evm_mine", ());
    mine().await.unwrap();

    // A rollback keeps the pool, so the waiting RPC returns the receipt of the next block.
    let mut send = Box::pin(send_sync());
    tokio::time::timeout(Duration::from_secs(5), wait_until_pooled(&provider, &mut send))
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        provider.client().request::<_, ()>("anvil_rollback", (1,)).await.unwrap();
        assert_eq!(provider.get_block_number().await.unwrap(), 0);
        mine().await.unwrap();
    })
    .await
    .expect("rollback waited for the synchronous transaction");
    let receipt = tokio::time::timeout(Duration::from_secs(5), send).await.unwrap().unwrap();
    assert_eq!(receipt.block_number(), Some(1));

    // A reset clears the pool, so the waiting RPC gets no receipt, but other RPCs still run.
    let instance_id = api.instance_id();
    let mut send = Box::pin(send_sync());
    tokio::time::timeout(Duration::from_secs(5), wait_until_pooled(&provider, &mut send))
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        provider.client().request::<_, ()>("anvil_reset", ()).await.unwrap();
        assert_eq!(provider.get_block_number().await.unwrap(), 0);
        mine().await.unwrap();
        assert_eq!(provider.get_block_number().await.unwrap(), 1);
    })
    .await
    .expect("reset waited for the synchronous transaction");
    assert_ne!(api.instance_id(), instance_id);
}

#[tokio::test(flavor = "multi_thread")]
async fn requests_see_one_state_across_reset() {
    let (api, handle) = spawn(NodeConfig::test()).await;
    let provider = handle.http_provider();
    api.mine_one().await.unwrap();
    let instance_id = api.instance_id();

    let metadata = (0..32)
        .map(|_| provider.client().request::<_, Metadata>("anvil_metadata", ()))
        .collect::<futures::stream::FuturesUnordered<_>>()
        .collect::<Vec<_>>();
    let (metadata, reset) = tokio::join!(metadata, api.anvil_reset(None));
    reset.unwrap();

    let reset_instance_id = api.instance_id();
    assert_ne!(reset_instance_id, instance_id);
    for metadata in metadata {
        let metadata = metadata.unwrap();
        let state = (metadata.instance_id, metadata.latest_block_number);
        assert!(
            state == (instance_id, 1) || state == (reset_instance_id, 0),
            "metadata mixes states: {state:?}"
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn concurrent_fork_resets_serialize() {
    let (origin_api, origin_handle) = spawn(NodeConfig::test()).await;
    origin_api.anvil_mine(Some(U256::from(3)), None).await.unwrap();
    let (api, _handle) = spawn(
        NodeConfig::test()
            .with_eth_rpc_url(Some(origin_handle.http_endpoint()))
            .with_fork_block_number(Some(0u64)),
    )
    .await;

    let resets = (1..=3).map(|block_number| {
        api.anvil_reset(Some(Forking { json_rpc_url: None, block_number: Some(block_number) }))
    });
    for reset in futures::future::join_all(resets).await {
        reset.unwrap();
    }

    let fork_block_number = api.get_fork().unwrap().block_number();
    assert!((1..=3).contains(&fork_block_number));
    assert_eq!(api.backend.best_number(), fork_block_number);
    let metadata = api.anvil_metadata().await.unwrap();
    assert_eq!(metadata.latest_block_number, fork_block_number);
    assert_eq!(metadata.forked_network.unwrap().fork_block_number, fork_block_number);
}
