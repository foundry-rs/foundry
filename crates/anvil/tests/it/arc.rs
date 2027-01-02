//! Arc network tests.

use crate::utils::http_provider_with_signer;
use alloy_network::{EthereumWallet, ReceiptResponse, TransactionBuilder};
use alloy_primitives::{B256, Bytes, U256};
use alloy_provider::Provider;
use alloy_rpc_types::TransactionRequest;
use alloy_sol_types::SolCall;
use anvil::{NodeConfig, spawn};

#[tokio::test(flavor = "multi_thread")]
async fn arc_standalone_runs_arc_execution() {
    let (_api, handle) = spawn(NodeConfig::test_arc()).await;
    let accounts: Vec<_> = handle.dev_wallets().collect();
    let (from, to) = (accounts[0].address(), accounts[1].address());
    let signer: EthereumWallet = accounts[0].clone().into();
    let provider = http_provider_with_signer(&handle.http_endpoint(), signer);
    let before = provider.get_balance(to).await.unwrap();

    let receipt = provider
        .send_transaction(
            TransactionRequest::default()
                .with_from(from)
                .with_to(to)
                .with_value(U256::from(1_234))
                .with_gas_limit(21_000)
                .into(),
        )
        .await
        .unwrap()
        .get_receipt()
        .await
        .unwrap();

    assert!(receipt.status());
    assert_eq!(provider.get_balance(to).await.unwrap(), before + U256::from(1_234));
    // Arc logs native value transfers as EIP-7708 `Transfer` events, which Ethereum does not.
    let logs = receipt.inner.logs();
    assert_eq!(logs.len(), 1);
    assert_eq!(logs[0].address(), evm2::evm::SYSTEM_ADDRESS);
}

#[tokio::test(flavor = "multi_thread")]
async fn arc_standalone_restores_precompile_accounts_on_reset() {
    for (chain_id, stub) in [(5_042u64, 0xef), (5_042_002, 0x01)] {
        let config = NodeConfig::test_arc()
            .with_chain_id(Some(chain_id))
            .with_hardfork(Some(arc_evm2::ArcHardfork::Zero6.into()));
        let (api, handle) = spawn(config).await;
        let provider = handle.http_provider();
        let target = arc_evm2::CALL_FROM_ADDRESS;
        assert_eq!(provider.get_code_at(target).await.unwrap().as_ref(), &[stub]);
        api.anvil_set_code(target, Default::default()).await.unwrap();
        assert!(provider.get_code_at(target).await.unwrap().is_empty());
        api.anvil_reset(None).await.unwrap();
        assert_eq!(provider.get_code_at(target).await.unwrap().as_ref(), &[stub]);
        assert_eq!(provider.get_transaction_count(target).await.unwrap(), 1);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn arc_fork_discovers_network_and_reads_native_supply() {
    let (source, handle) = spawn(NodeConfig::test_arc().with_chain_id(Some(5_042u64))).await;
    let authority = arc_evm2::NATIVE_COIN_AUTHORITY_ADDRESS;
    let supply = B256::with_last_byte(42);
    source.anvil_set_storage_at(authority, U256::from(2), supply).await.unwrap();
    source.anvil_set_code(arc_evm2::CALL_FROM_ADDRESS, Bytes::new()).await.unwrap();
    source.mine_one().await.unwrap();

    let (_fork, fork_handle) =
        spawn(NodeConfig::test().with_eth_rpc_url(Some(handle.http_endpoint()))).await;
    let provider = fork_handle.http_provider();
    let input = arc_evm2::precompiles::INativeCoinAuthority::totalSupplyCall {}.abi_encode();
    let call = TransactionRequest::default().with_to(authority).with_input(Bytes::from(input));
    assert_eq!(provider.call(call.into()).await.unwrap().as_ref(), supply.as_slice());
    assert!(provider.get_code_at(arc_evm2::CALL_FROM_ADDRESS).await.unwrap().is_empty());
}
