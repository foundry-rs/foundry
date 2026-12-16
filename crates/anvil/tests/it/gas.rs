//! Gas related tests

use crate::utils::http_provider_with_signer;
use alloy_chains::NamedChain;
use alloy_consensus::Transaction;
use alloy_eips::{
    eip7002::WITHDRAWAL_REQUEST_PREDEPLOY_ADDRESS,
    eip7825::MAX_TX_GAS_LIMIT_OSAKA as TX_GAS_LIMIT_CAP,
};
use alloy_genesis::Genesis;
use alloy_network::{EthereumWallet, ReceiptResponse, TransactionBuilder};
use alloy_primitives::{Address, B256, Bytes, U64, U256, bytes, uint};
use alloy_provider::{PendingTransactionBuilder, Provider};
use alloy_rpc_types::{
    AccessList, AccessListItem, BlockId, BlockNumberOrTag, FeeHistory, TransactionRequest,
    trace::parity::TraceType,
};
use alloy_serde::WithOtherFields;
use anvil::{
    EthereumHardfork, NodeConfig,
    eth::{
        backend::env::BlobExcessGasAndPrice,
        error::{BlockchainError, InvalidTransactionError},
        fees::INITIAL_BASE_FEE,
    },
    spawn,
};
use foundry_evm_core::constants::HARDHAT_CONSOLE_ADDRESS;
use foundry_evm_networks::arbitrum;
use std::time::Duration;

const GAS_TRANSFER: u64 = 21_000;

#[tokio::test(flavor = "multi_thread")]
async fn test_gas_limit_applied_from_config() {
    let (api, _handle) = spawn(NodeConfig::test().with_gas_limit(Some(10_000_000))).await;

    assert_eq!(api.gas_limit(), uint!(10_000_000_U256));
}

#[tokio::test(flavor = "multi_thread")]
async fn test_gas_limit_disabled_from_config() {
    let (api, _handle) = spawn(NodeConfig::test().disable_block_gas_limit(true)).await;

    // see https://github.com/foundry-rs/foundry/pull/8933
    assert_eq!(api.gas_limit(), U256::from(U64::MAX));
}

// Calls without a gas limit run out of gas instead of forever when the block gas limit is
// disabled.
#[tokio::test(flavor = "multi_thread")]
async fn test_gas_limit_disabled_caps_calls_without_gas() {
    let (api, handle) = spawn(NodeConfig::test().disable_block_gas_limit(true)).await;
    let provider = handle.http_provider();
    let from = handle.dev_accounts().next().unwrap();
    // JUMPDEST PUSH1 0 JUMP: loops until it runs out of gas.
    let looping = Address::random();
    api.anvil_set_code(looping, bytes!("5b600056")).await.unwrap();
    // Calldata keeps the send off the plain transfer gas fallback.
    let tx =
        TransactionRequest::default().with_from(from).with_to(looping).with_input(bytes!("00"));

    assert!(provider.call(tx.clone().into()).await.is_err());
    assert!(provider.estimate_gas(tx.clone().into()).await.is_err());

    let hash = api.send_transaction(WithOtherFields::new(tx)).await.unwrap();
    let receipt =
        PendingTransactionBuilder::new(provider.root().clone(), hash).get_receipt().await.unwrap();
    assert!(!receipt.status());
    assert_eq!(receipt.gas_used, 1 << 30);
}

#[tokio::test(flavor = "multi_thread")]
async fn test_basefee_full_block() {
    let (_api, handle) = spawn(
        NodeConfig::test().with_base_fee(Some(INITIAL_BASE_FEE)).with_gas_limit(Some(GAS_TRANSFER)),
    )
    .await;

    let wallet = handle.dev_wallets().next().unwrap();
    let signer: EthereumWallet = wallet.clone().into();

    let provider = http_provider_with_signer(&handle.http_endpoint(), signer);

    let tx = TransactionRequest::default().to(Address::random()).with_value(U256::from(1337));
    let tx = WithOtherFields::new(tx);

    provider.send_transaction(tx.clone()).await.unwrap().get_receipt().await.unwrap();

    let base_fee = provider
        .get_block(BlockId::latest())
        .await
        .unwrap()
        .unwrap()
        .header
        .base_fee_per_gas
        .unwrap();

    provider.send_transaction(tx.clone()).await.unwrap().get_receipt().await.unwrap();

    let next_base_fee = provider
        .get_block(BlockId::latest())
        .await
        .unwrap()
        .unwrap()
        .header
        .base_fee_per_gas
        .unwrap();

    assert!(next_base_fee > base_fee);

    // max increase, full block
    assert_eq!(next_base_fee, INITIAL_BASE_FEE + 125_000_000);
}

#[tokio::test(flavor = "multi_thread")]
async fn test_basefee_half_block() {
    let (_api, handle) = spawn(
        NodeConfig::test()
            .with_base_fee(Some(INITIAL_BASE_FEE))
            .with_gas_limit(Some(GAS_TRANSFER * 2)),
    )
    .await;

    let wallet = handle.dev_wallets().next().unwrap();
    let signer: EthereumWallet = wallet.clone().into();

    let provider = http_provider_with_signer(&handle.http_endpoint(), signer);

    let tx = TransactionRequest::default().to(Address::random()).with_value(U256::from(1337));
    let tx = WithOtherFields::new(tx);

    provider.send_transaction(tx.clone()).await.unwrap().get_receipt().await.unwrap();

    let tx = TransactionRequest::default().to(Address::random()).with_value(U256::from(1337));
    let tx = WithOtherFields::new(tx);

    provider.send_transaction(tx.clone()).await.unwrap().get_receipt().await.unwrap();

    let next_base_fee = provider
        .get_block(BlockId::latest())
        .await
        .unwrap()
        .unwrap()
        .header
        .base_fee_per_gas
        .unwrap();

    // unchanged, half block
    assert_eq!(next_base_fee, { INITIAL_BASE_FEE });
}

#[tokio::test(flavor = "multi_thread")]
async fn test_basefee_empty_block() {
    let (api, handle) = spawn(NodeConfig::test().with_base_fee(Some(INITIAL_BASE_FEE))).await;

    let wallet = handle.dev_wallets().next().unwrap();
    let signer: EthereumWallet = wallet.clone().into();

    let provider = http_provider_with_signer(&handle.http_endpoint(), signer);

    let tx = TransactionRequest::default().with_to(Address::random()).with_value(U256::from(1337));
    let tx = WithOtherFields::new(tx);

    provider.send_transaction(tx.clone()).await.unwrap().get_receipt().await.unwrap();

    let base_fee = provider
        .get_block(BlockId::latest())
        .await
        .unwrap()
        .unwrap()
        .header
        .base_fee_per_gas
        .unwrap();

    // mine empty block
    api.mine_one().await.unwrap();

    let next_base_fee = provider
        .get_block(BlockId::latest())
        .await
        .unwrap()
        .unwrap()
        .header
        .base_fee_per_gas
        .unwrap();

    // empty block, decreased base fee
    assert!(next_base_fee < base_fee);
}

#[tokio::test(flavor = "multi_thread")]
async fn test_respect_base_fee() {
    let base_fee = 50u128;
    let (_api, handle) = spawn(NodeConfig::test().with_base_fee(Some(base_fee as u64))).await;

    let provider = handle.http_provider();

    let tx = TransactionRequest::default().with_to(Address::random()).with_value(U256::from(100));
    let mut tx = WithOtherFields::new(tx);

    let mut underpriced = tx.clone();
    underpriced.set_gas_price(base_fee - 1);

    let res = provider.send_transaction(underpriced).await;
    assert!(res.is_err());
    assert!(res.unwrap_err().to_string().contains("max fee per gas less than block base fee"));

    tx.set_gas_price(base_fee);
    provider.send_transaction(tx.clone()).await.unwrap().get_receipt().await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn cap_only_calls_pay_the_base_fee() {
    let (api, handle) = spawn(NodeConfig::test()).await;
    let provider = handle.http_provider();
    let from = handle.dev_wallets().next().unwrap().address();

    // Returns GASPRICE.
    let contract = Address::repeat_byte(0x3a);
    api.anvil_set_code(contract, bytes!("3a5f5260205ff3")).await.unwrap();
    let block = provider.get_block_by_number(BlockNumberOrTag::Latest).await.unwrap().unwrap();
    let base_fee = block.header.base_fee_per_gas.unwrap() as u128;

    let cap_only =
        TransactionRequest::default().from(from).to(contract).max_fee_per_gas(base_fee * 10);
    let tipped = cap_only.clone().max_priority_fee_per_gas(1);
    // A tip without a fee cap pays the base fee plus the tip.
    let tip_only =
        TransactionRequest::default().from(from).to(contract).max_priority_fee_per_gas(1);
    for (request, expected) in
        [(cap_only, base_fee), (tipped, base_fee + 1), (tip_only, base_fee + 1)]
    {
        let request = WithOtherFields::new(request);
        let output = provider.call(request.clone()).block(BlockId::latest()).await.unwrap();
        assert_eq!(U256::from_be_slice(&output), U256::from(expected));

        let traced = api
            .trace_call(request, [TraceType::Trace].into_iter().collect(), Some(BlockId::latest()))
            .await
            .unwrap();
        assert_eq!(U256::from_be_slice(&traced.output), U256::from(expected));
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn tip_only_requests_estimate_and_send() {
    let (_api, handle) = spawn(NodeConfig::test()).await;
    let provider = handle.http_provider();
    let from = handle.dev_wallets().next().unwrap().address();
    // The suggested tip, then one above it that a fee cap filled without it would not cover. The
    // order matters: the mined 10 gwei tip raises the next suggestion.
    for tip in [1_000_000_000u128, 10_000_000_000] {
        let request = serde_json::json!({
            "from": from,
            "to": Address::random(),
            "value": "0x1",
            "maxPriorityFeePerGas": format!("{tip:#x}"),
        });

        let gas =
            provider.raw_request::<_, U64>("eth_estimateGas".into(), (&request,)).await.unwrap();
        assert_eq!(gas.to::<u64>(), GAS_TRANSFER);

        let hash = provider
            .raw_request::<_, B256>("eth_sendTransaction".into(), (&request,))
            .await
            .unwrap();
        let receipt = PendingTransactionBuilder::new(provider.root().clone(), hash)
            .with_timeout(Some(Duration::from_secs(10)))
            .get_receipt()
            .await
            .unwrap();
        assert!(receipt.status());
        let block =
            provider.get_block_by_number(receipt.block_number.unwrap().into()).await.unwrap();
        let base_fee = block.unwrap().header.base_fee_per_gas.unwrap() as u128;
        assert_eq!(receipt.effective_gas_price, base_fee + tip);
        // The filled fee cap counts the tip once.
        let tx = provider
            .raw_request::<_, serde_json::Value>("eth_getTransactionByHash".into(), (hash,))
            .await
            .unwrap();
        assert_eq!(tx["maxFeePerGas"], format!("{:#x}", base_fee + tip));
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn test_tip_above_fee_cap() {
    let base_fee = 50u128;
    let (_api, handle) = spawn(NodeConfig::test().with_base_fee(Some(base_fee as u64))).await;

    let provider = handle.http_provider();

    let tx = TransactionRequest::default()
        .max_fee_per_gas(base_fee)
        .max_priority_fee_per_gas(base_fee + 1)
        .with_to(Address::random())
        .with_value(U256::from(100));
    let tx = WithOtherFields::new(tx);

    let res = provider.send_transaction(tx.clone()).await;
    assert!(res.is_err());
    assert!(
        res.unwrap_err()
            .to_string()
            .contains("max priority fee per gas higher than max fee per gas")
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn priced_calls_without_gas_limit_are_capped_by_allowance() {
    for config in [NodeConfig::test(), NodeConfig::test().with_optimism()] {
        priced_calls_without_gas_limit_are_capped_by_allowance_on(config).await;
    }
}

async fn priced_calls_without_gas_limit_are_capped_by_allowance_on(config: NodeConfig) {
    let (api, handle) = spawn(config).await;
    let provider = handle.http_provider();

    // The sender can pay for 100_000 gas, far below the block gas limit.
    let from = Address::repeat_byte(0x11);
    let gas_price = 10_000_000_000_000u128;
    api.anvil_set_balance(from, U256::from(gas_price * 100_000)).await.unwrap();

    // Returns GAS, the gas left after the transaction's 21_000 and the opcode's 2.
    let contract = Address::repeat_byte(0x5a);
    api.anvil_set_code(contract, bytes!("5a5f5260205ff3")).await.unwrap();
    let request = TransactionRequest::default().from(from).to(contract).gas_price(gas_price);

    // Sending half of the balance as value halves the gas the sender can pay for.
    let half = request.clone().value(U256::from(gas_price * 50_000));
    for (request, allowance) in [(request.clone(), 100_000), (half, 50_000)] {
        let request = WithOtherFields::new(request);
        let output = provider.call(request.clone()).await.unwrap();
        assert_eq!(U256::from_be_slice(&output), U256::from(allowance - 21_002));

        let traced =
            api.trace_call(request, [TraceType::Trace].into_iter().collect(), None).await.unwrap();
        assert_eq!(traced.output, output);
    }

    // An explicit gas limit is not lowered to what the sender can pay for, and a sender that
    // cannot pay for any transaction still fails the funds check.
    let unfunded = request.clone().from(Address::repeat_byte(0x12));
    for request in [request.gas_limit(200_000), unfunded] {
        let error = provider.call(WithOtherFields::new(request)).await.unwrap_err();
        let error = error.as_error_resp().unwrap();
        assert_eq!(
            (error.code, error.message.as_ref()),
            (-32003, "Insufficient funds for gas * price + value")
        );
    }
}

#[cfg(feature = "optimism")]
#[tokio::test(flavor = "multi_thread")]
async fn priced_deposit_calls_without_gas_limit_keep_default_budget() {
    let (api, handle) = spawn(NodeConfig::test().with_optimism()).await;
    let provider = handle.http_provider();
    let from = Address::repeat_byte(0x11);
    let gas_price = 10_000_000_000_000u128;
    api.anvil_set_balance(from, U256::from(gas_price * 100_000)).await.unwrap();

    let contract = Address::repeat_byte(0x5a);
    api.anvil_set_code(contract, bytes!("5a5f5260205ff3")).await.unwrap();
    let gas_limit = api.gas_limit();
    // Deposits mint funds before paying for execution, so the pre-mint balance must not
    // lower their default gas budget.
    let request = WithOtherFields {
        inner: TransactionRequest::default()
            .from(from)
            .to(contract)
            .gas_price(gas_price)
            .transaction_type(0x7e),
        other: serde_json::json!({
            "sourceHash": B256::repeat_byte(0x01),
            "mint": gas_limit * U256::from(gas_price),
            "isSystemTx": false,
        })
        .try_into()
        .unwrap(),
    };
    let output = provider.call(request.clone()).await.unwrap();
    assert_eq!(U256::from_be_slice(&output), gas_limit - U256::from(21_002));
    let traced =
        api.trace_call(request, [TraceType::Trace].into_iter().collect(), None).await.unwrap();
    assert_eq!(traced.output, output);
}

#[tokio::test(flavor = "multi_thread")]
async fn test_zero_block_fee_history_is_empty() {
    let (api, _handle) = spawn(NodeConfig::test()).await;

    let history = api.fee_history(U256::ZERO, BlockNumberOrTag::Latest, vec![50.0]).await.unwrap();

    assert_eq!(history.oldest_block, 0);
    assert!(history.base_fee_per_gas.is_empty());
    assert!(history.gas_used_ratio.is_empty());
    assert!(history.reward.is_none());
    assert!(history.base_fee_per_blob_gas.is_empty());
    assert!(history.blob_gas_used_ratio.is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn test_fork_fee_history_oversized_count() {
    let (origin, origin_handle) = spawn(NodeConfig::test()).await;
    origin.anvil_mine(Some(U256::from(2)), None).await.unwrap();
    let (fork, fork_handle) =
        spawn(NodeConfig::test().with_eth_rpc_url(Some(origin_handle.http_endpoint()))).await;
    fork.mine_one().await.unwrap();

    for (handle, highest) in [(&origin_handle, 2), (&fork_handle, 3)] {
        let provider = handle.http_provider();
        for newest in 1..=highest {
            for count in [
                U256::ZERO,
                U256::ONE,
                U256::from(u64::MAX),
                U256::from(u64::MAX) + U256::ONE,
                U256::MAX,
            ] {
                let history: FeeHistory = provider
                    .client()
                    .request(
                        "eth_feeHistory",
                        (count, BlockNumberOrTag::Number(newest), Vec::<f64>::new()),
                    )
                    .await
                    .unwrap();
                let bounded = count.min(U256::from(newest + 1)).to::<u64>();
                let expected = provider
                    .get_fee_history(bounded, BlockNumberOrTag::Number(newest), &[])
                    .await
                    .unwrap();
                assert_eq!(history, expected, "count={count}, newest={newest}");
            }
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn test_can_use_fee_history() {
    let base_fee = 50u128;
    let (_api, handle) = spawn(NodeConfig::test().with_base_fee(Some(base_fee as u64))).await;
    let provider = handle.http_provider();

    for _ in 0..10 {
        let fee_history = provider.get_fee_history(1, Default::default(), &[]).await.unwrap();
        let next_base_fee = *fee_history.base_fee_per_gas.last().unwrap();

        let tx = TransactionRequest::default()
            .with_to(Address::random())
            .with_value(U256::from(100))
            .with_gas_price(next_base_fee);
        let tx = WithOtherFields::new(tx);

        let receipt =
            provider.send_transaction(tx.clone()).await.unwrap().get_receipt().await.unwrap();
        assert!(receipt.inner.inner.is_success());

        let fee_history_after = provider.get_fee_history(1, Default::default(), &[]).await.unwrap();
        let latest_fee_history_fee = *fee_history_after.base_fee_per_gas.first().unwrap() as u64;
        let latest_block = provider.get_block(BlockId::latest()).await.unwrap().unwrap();

        assert_eq!(latest_block.header.base_fee_per_gas.unwrap(), latest_fee_history_fee);
        assert_eq!(latest_fee_history_fee, next_base_fee as u64);
    }
}

// `base_fee_per_gas` includes one entry for the block after the requested range. For a
// historical range, that entry must come from the historical child rather than the current
// chain head's next-block fee.
#[tokio::test(flavor = "multi_thread")]
async fn test_fee_history_historical_next_block_fee() {
    let (api, handle) =
        spawn(NodeConfig::test().with_hardfork(Some(EthereumHardfork::Cancun.into()))).await;
    let provider = handle.http_provider();
    let blob_params = api.backend.blob_params();
    let blob_update_fraction = u64::try_from(blob_params.update_fraction).unwrap();

    for (base_fee, excess_blob_gas) in [(100, 0), (200, 10_000_000), (300, 20_000_000)] {
        api.anvil_set_next_block_base_fee_per_gas(U256::from(base_fee)).await.unwrap();
        api.backend.fees().set_blob_excess_gas_and_price(BlobExcessGasAndPrice::new(
            excess_blob_gas,
            blob_update_fraction,
        ));
        api.mine_one().await.unwrap();
    }
    api.anvil_set_next_block_base_fee_per_gas(U256::from(400)).await.unwrap();
    api.backend.fees().set_blob_excess_gas_and_price(BlobExcessGasAndPrice::new(
        30_000_000,
        blob_update_fraction,
    ));

    let history = api.fee_history(U256::ONE, BlockNumberOrTag::Number(1), vec![]).await.unwrap();
    let historical = provider.get_block(BlockId::number(1)).await.unwrap().unwrap();
    let historical_child = provider.get_block(BlockId::number(2)).await.unwrap().unwrap();
    let historical_next_fee = historical_child.header.base_fee_per_gas.unwrap() as u128;
    let historical_blob_fee = historical.header.blob_fee().unwrap();
    let historical_next_blob_fee = historical_child.header.blob_fee().unwrap();

    assert_eq!(history.base_fee_per_gas, vec![100, historical_next_fee]);
    assert_ne!(historical_next_fee, api.base_fee().unwrap().unwrap().to::<u128>());
    assert_eq!(history.base_fee_per_blob_gas, vec![historical_blob_fee, historical_next_blob_fee]);
    assert_ne!(historical_next_blob_fee, api.backend.fees().base_fee_per_blob_gas());
}

// Cache entries from the previous chain must not survive `anvil_reset` merely because the new
// chain reuses the same block number.
#[tokio::test(flavor = "multi_thread")]
async fn test_fee_history_ignores_stale_cache_after_reset() {
    let (api, handle) = spawn(NodeConfig::test()).await;
    let provider = handle.http_provider();

    let old_history =
        api.fee_history(U256::ONE, BlockNumberOrTag::Number(0), vec![]).await.unwrap();
    api.anvil_set_next_block_base_fee_per_gas(U256::from(123)).await.unwrap();
    api.anvil_reset(None).await.unwrap();

    let genesis = provider.get_block(BlockId::number(0)).await.unwrap().unwrap();
    let genesis_base_fee = genesis.header.base_fee_per_gas.unwrap() as u128;
    let new_history =
        api.fee_history(U256::ONE, BlockNumberOrTag::Number(0), vec![]).await.unwrap();

    assert_eq!(genesis_base_fee, 123);
    assert_ne!(old_history.base_fee_per_gas[0], genesis_base_fee);
    assert_eq!(new_history.base_fee_per_gas[0], genesis_base_fee);
    assert_eq!(api.base_fee().unwrap(), Some(U256::from(INITIAL_BASE_FEE)));

    api.mine_one().await.unwrap();
    let first = provider.get_block(BlockId::number(1)).await.unwrap().unwrap();
    assert_eq!(first.header.base_fee_per_gas, Some(INITIAL_BASE_FEE));
}

// Zero gas limits must not serialize gasUsedRatio as null.
#[tokio::test(flavor = "multi_thread")]
async fn test_fee_history_zero_gas_limit_does_not_produce_null_ratio() {
    let (api, handle) = spawn(NodeConfig::test()).await;
    let provider = handle.http_provider();

    assert!(api.evm_set_block_gas_limit(U256::ZERO).unwrap());
    api.mine_one().await.unwrap();

    // Use HTTP to exercise JSON serialization and client deserialization.
    let fee_history = provider
        .get_fee_history(1, BlockNumberOrTag::Latest, &[])
        .await
        .expect("gasUsedRatio must deserialize as a finite f64, not null");

    let ratio = *fee_history.gas_used_ratio.last().unwrap();
    assert_eq!(ratio, 0.0, "a zero-gas-limit block used none of its (zero) capacity");
}

#[tokio::test(flavor = "multi_thread")]
async fn test_memory_reset_restores_explicit_genesis_base_fee() {
    let (api, handle) = spawn(
        NodeConfig::test()
            .with_hardfork(Some(EthereumHardfork::default().into()))
            .with_genesis(Some(Genesis { base_fee_per_gas: Some(0), ..Default::default() })),
    )
    .await;
    let provider = handle.http_provider();

    api.anvil_set_next_block_base_fee_per_gas(U256::from(999)).await.unwrap();
    api.anvil_reset(None).await.unwrap();

    let genesis = provider.get_block(BlockId::number(0)).await.unwrap().unwrap();
    assert_eq!(genesis.header.base_fee_per_gas, Some(0));
    assert_eq!(api.base_fee().unwrap(), Some(U256::ZERO));
    api.mine_one().await.unwrap();
    let first = provider.get_block(BlockId::number(1)).await.unwrap().unwrap();
    assert_eq!(first.header.base_fee_per_gas, Some(0));
}

#[tokio::test(flavor = "multi_thread")]
async fn test_estimate_gas_empty_data() {
    let (api, handle) = spawn(NodeConfig::test()).await;
    let accounts = handle.dev_accounts().collect::<Vec<_>>();
    let from = accounts[0];
    let to = accounts[1];

    let tx_without_data =
        TransactionRequest::default().with_from(from).with_to(to).with_value(U256::ONE);

    let gas_without_data = api
        .estimate_gas(WithOtherFields::new(tx_without_data), None, Default::default())
        .await
        .unwrap();

    let tx_with_empty_data = TransactionRequest::default()
        .with_from(from)
        .with_to(to)
        .with_value(U256::ONE)
        .with_input(vec![]);

    let gas_with_empty_data = api
        .estimate_gas(WithOtherFields::new(tx_with_empty_data), None, Default::default())
        .await
        .unwrap();

    let tx_with_data = TransactionRequest::default()
        .with_from(from)
        .with_to(to)
        .with_value(U256::ONE)
        .with_input(vec![0x12, 0x34]);

    let gas_with_data = api
        .estimate_gas(WithOtherFields::new(tx_with_data), None, Default::default())
        .await
        .unwrap();

    assert_eq!(gas_without_data, U256::from(GAS_TRANSFER));
    assert_eq!(gas_with_empty_data, U256::from(GAS_TRANSFER));
    assert!(gas_with_data > U256::from(GAS_TRANSFER));
    assert_eq!(gas_without_data, gas_with_empty_data);
}

#[tokio::test(flavor = "multi_thread")]
async fn test_estimate_gas_empty_precompile_data() {
    let (api, _handle) = spawn(NodeConfig::test()).await;
    let identity_precompile = Address::with_last_byte(4);
    let tx = TransactionRequest::default()
        .with_to(identity_precompile)
        .with_gas_price(1_000_000_000)
        .with_input(vec![]);

    let gas = api.estimate_gas(WithOtherFields::new(tx), None, Default::default()).await.unwrap();

    assert_eq!(gas, U256::from(GAS_TRANSFER + 15));
}

#[tokio::test(flavor = "multi_thread")]
async fn test_estimate_gas_block_precompile() {
    let (api, handle) =
        spawn(NodeConfig::test().with_chain_id(Some(NamedChain::Arbitrum as u64))).await;
    let from = handle.dev_accounts().next().unwrap();
    let empty_input = TransactionRequest::default()
        .with_from(from)
        .with_to(arbitrum::ARB_SYS_ADDRESS)
        .with_input(vec![]);

    let err = api
        .estimate_gas(WithOtherFields::new(empty_input), None, Default::default())
        .await
        .unwrap_err();

    assert_eq!(err.to_string(), "EVM error PrecompileError");

    let valid_input = TransactionRequest::default()
        .with_from(from)
        .with_to(arbitrum::ARB_SYS_ADDRESS)
        .with_input(Bytes::from(arbitrum::ARB_BLOCK_NUMBER_SELECTOR));
    let gas = api
        .estimate_gas(WithOtherFields::new(valid_input), None, Default::default())
        .await
        .unwrap();

    // 21000 base, 64 for the four calldata bytes and 803 inside ArbSys.
    assert_eq!(gas, U256::from(21_867));
}

#[tokio::test(flavor = "multi_thread")]
async fn test_estimate_gas_simple_transfer_checks_funds() {
    let (api, handle) = spawn(NodeConfig::test()).await;
    let to = handle.dev_accounts().next().unwrap();
    let from = Address::random();

    let tx = TransactionRequest::default().with_from(from).with_to(to).with_value(U256::ONE);
    let err =
        api.estimate_gas(WithOtherFields::new(tx), None, Default::default()).await.unwrap_err();

    assert!(err.to_string().contains("Insufficient funds for gas * price + value"));
}

#[tokio::test(flavor = "multi_thread")]
async fn test_estimate_gas_simple_transfer_without_from_uses_transfer_fast_path() {
    let (api, handle) = spawn(NodeConfig::test()).await;
    let to = handle.dev_accounts().next().unwrap();

    let tx = TransactionRequest::default().with_to(to).with_value(U256::ONE);
    let gas = api.estimate_gas(WithOtherFields::new(tx), None, Default::default()).await.unwrap();

    assert_eq!(gas, U256::from(GAS_TRANSFER));
}

#[tokio::test(flavor = "multi_thread")]
async fn test_estimate_gas_without_from_with_gas_price_uses_transfer_fast_path() {
    let (api, handle) = spawn(NodeConfig::test()).await;
    let to = handle.dev_accounts().next().unwrap();

    let tx = TransactionRequest::default().with_to(to).with_gas_price(INITIAL_BASE_FEE as u128);
    let gas = api.estimate_gas(WithOtherFields::new(tx), None, Default::default()).await.unwrap();

    assert_eq!(gas, U256::from(GAS_TRANSFER));
}

#[tokio::test(flavor = "multi_thread")]
async fn test_estimate_gas_without_from_with_gas_price_does_not_fund_caller() {
    let (api, _handle) = spawn(NodeConfig::test()).await;
    let contract = Address::random();
    // Reverts if `BALANCE(ORIGIN)` is zero.
    api.anvil_set_code(contract, bytes!("323115600757005b5f5ffd")).await.unwrap();

    let tx =
        TransactionRequest::default().with_to(contract).with_gas_price(INITIAL_BASE_FEE as u128);
    let error =
        api.estimate_gas(WithOtherFields::new(tx), None, Default::default()).await.unwrap_err();

    assert!(matches!(
        error,
        BlockchainError::InvalidTransaction(InvalidTransactionError::Revert(Some(data)))
            if data.is_empty()
    ));
}

#[tokio::test(flavor = "multi_thread")]
async fn test_estimate_gas_fee_token_does_not_skip_funds_check_outside_tempo() {
    let (api, handle) = spawn(NodeConfig::test()).await;
    let to = handle.dev_accounts().next().unwrap();
    let from = Address::random();

    let tx: WithOtherFields<TransactionRequest> = WithOtherFields {
        inner: TransactionRequest::default().with_from(from).with_to(to).with_value(U256::ONE),
        other: [(
            "feeToken".to_string(),
            serde_json::json!("0x20c0000000000000000000000000000000000001"),
        )]
        .into_iter()
        .collect(),
    };
    let err = api.estimate_gas(tx, None, Default::default()).await.unwrap_err();

    assert!(err.to_string().contains("Insufficient funds for gas * price + value"));
}

#[tokio::test(flavor = "multi_thread")]
async fn test_estimation_with_print_traces() {
    let contract = Address::random();
    let mut results = Vec::new();
    for print_traces in [false, true] {
        let (api, handle) = spawn(NodeConfig::test().with_print_traces(print_traces)).await;
        let provider = handle.http_provider();
        let from = handle.dev_accounts().next().unwrap();
        // Return the old slot value and store calldata[0], reverting after the write if zero.
        api.anvil_set_code(
            contract,
            bytes!("600054600052600035806000551560165760206000f35b60006000fd"),
        )
        .await
        .unwrap();
        api.anvil_set_storage_at(contract, U256::ZERO, B256::with_last_byte(3)).await.unwrap();
        let mut request = WithOtherFields::new(
            TransactionRequest::default()
                .from(from)
                .to(contract)
                .gas_limit(200_000)
                .input(Bytes::copy_from_slice(B256::with_last_byte(5).as_slice()).into()),
        );
        let estimate = api.estimate_gas(request.clone(), None, Default::default()).await.unwrap();
        let access_list = api.create_access_list(request.clone(), None, None).await.unwrap();
        assert_eq!(access_list.error, None);
        let expected_access_list = AccessList::from(vec![AccessListItem {
            address: contract,
            storage_keys: vec![B256::ZERO],
        }]);
        assert_eq!(access_list.access_list, expected_access_list);

        // The estimated limit must execute successfully, while one gas less must fail.
        request.gas = Some(estimate.to());
        let output = api.call(request.clone(), None, Default::default()).await.unwrap();
        assert_eq!(output.as_ref(), B256::with_last_byte(3).0);
        request.gas = Some(estimate.to::<u64>() - 1);
        assert!(api.call(request.clone(), None, Default::default()).await.is_err());

        request.gas = Some(200_000);
        request.input = Bytes::from(vec![0; 32]).into();
        let error = api.estimate_gas(request.clone(), None, Default::default()).await.unwrap_err();
        assert!(matches!(
            error,
            BlockchainError::InvalidTransaction(InvalidTransactionError::Revert(Some(data)))
                if data.is_empty()
        ));
        let reverted = api.create_access_list(request, None, None).await.unwrap();
        assert_eq!(reverted.error.as_deref(), Some("execution reverted"));
        assert_eq!(reverted.access_list, expected_access_list);

        // The console collector must remain active: malformed console calldata must revert,
        // rather than succeed as an ordinary call to an address without code.
        let console_request = WithOtherFields::new(
            TransactionRequest::default()
                .from(from)
                .to(HARDHAT_CONSOLE_ADDRESS)
                .gas_limit(200_000)
                .input(bytes!("01").into()),
        );
        let error = api.estimate_gas(console_request, None, Default::default()).await.unwrap_err();
        let BlockchainError::InvalidTransaction(InvalidTransactionError::Revert(Some(data))) =
            error
        else {
            panic!("expected console decoding revert, got {error:?}");
        };
        assert!(!data.is_empty());
        assert_eq!(provider.get_storage_at(contract, U256::ZERO).await.unwrap(), U256::from(3));
        assert_eq!(provider.get_transaction_count(from).await.unwrap(), 0);
        results.push((estimate, access_list, reverted, data));
    }
    assert_eq!(results[0], results[1]);
}

#[tokio::test(flavor = "multi_thread")]
async fn zero_fee_calls_observe_zero_base_fee() {
    let (api, handle) = spawn(NodeConfig::test()).await;
    let provider = handle.http_provider();
    let from = handle.dev_wallets().next().unwrap().address();

    // Returns BASEFEE.
    let contract = Address::repeat_byte(0x48);
    api.anvil_set_code(contract, bytes!("485f5260205ff3")).await.unwrap();
    let base_fee = provider.get_block_by_number(BlockNumberOrTag::Latest).await.unwrap().unwrap();
    let base_fee = U256::from(base_fee.header.base_fee_per_gas.unwrap());

    let free = WithOtherFields::new(TransactionRequest::default().from(from).to(contract));
    let typed_free =
        WithOtherFields::new(free.inner.clone().max_fee_per_gas(0).max_priority_fee_per_gas(0));
    let priced = WithOtherFields::new(free.inner.clone().gas_price(base_fee.to()));
    let trace = || [TraceType::Trace].into_iter().collect();
    for (request, expected) in
        [(free.clone(), U256::ZERO), (typed_free, U256::ZERO), (priced.clone(), base_fee)]
    {
        let output = provider.call(request.clone()).block(BlockId::latest()).await.unwrap();
        assert_eq!(U256::from_be_slice(&output), expected);

        let traced = api.trace_call(request, trace(), Some(BlockId::latest())).await.unwrap();
        assert_eq!(U256::from_be_slice(&traced.output), expected);
    }

    // Access lists see the same base fee. The contract loads slot BASEFEE.
    let sload_base_fee = Address::repeat_byte(0x54);
    api.anvil_set_code(sload_base_fee, bytes!("485400")).await.unwrap();
    for (request, expected) in [(free.clone(), U256::ZERO), (priced.clone(), base_fee)] {
        let request = WithOtherFields::new(request.inner.to(sload_base_fee));
        let result = api.create_access_list(request, None, None).await.unwrap();
        assert_eq!(result.access_list.0[0].storage_keys, [B256::from(expected)]);
    }

    // Each call in a batch gets its own fee environment.
    let batch = [free.clone(), priced.clone(), free.clone()].map(|request| (request, trace()));
    let traced = api.trace_call_many(batch.to_vec(), Some(BlockId::latest())).await.unwrap();
    let outputs =
        traced.iter().map(|result| U256::from_be_slice(&result.output)).collect::<Vec<_>>();
    assert_eq!(outputs, [U256::ZERO, base_fee, U256::ZERO]);

    // Store slot 1 when BASEFEE, or GASPRICE, is non-zero. A priced list is the one a
    // transaction uses. A sender funded for a few calls gets a balance-capped gas limit.
    let base_fee_branch = Address::repeat_byte(0x15);
    api.anvil_set_code(base_fee_branch, bytes!("4815600a5760016001555b00")).await.unwrap();
    let gas_price_branch = Address::repeat_byte(0x3b);
    api.anvil_set_code(gas_price_branch, bytes!("3a15600a5760016001555b00")).await.unwrap();
    let funded = Address::repeat_byte(0xf0);
    api.anvil_set_balance(funded, U256::from(200_000) * base_fee).await.unwrap();
    let priced_funded = WithOtherFields::new(priced.inner.clone().from(funded));
    for contract in [base_fee_branch, gas_price_branch] {
        let to = |request: &WithOtherFields<TransactionRequest>| {
            WithOtherFields::new(request.inner.clone().to(contract))
        };
        let result = api.create_access_list(to(&free), None, None).await.unwrap();
        assert_eq!(result.access_list, AccessList::default());

        let result = api.create_access_list(to(&priced_funded), None, None).await.unwrap();
        assert_eq!(result.error, None);
        assert_eq!(
            result.access_list,
            AccessList::from(vec![AccessListItem {
                address: contract,
                storage_keys: vec![B256::with_last_byte(1)],
            }])
        );

        let request = to(&priced).with_access_list(result.access_list);
        let receipt =
            provider.send_transaction(request).await.unwrap().get_receipt().await.unwrap();
        assert_eq!(U256::from(receipt.gas_used()), result.gas_used);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn priced_calls_below_base_fee_are_rejected() {
    let (api, handle) = spawn(NodeConfig::test()).await;
    let provider = handle.http_provider();
    let from = handle.dev_wallets().next().unwrap().address();
    let to = handle.dev_accounts().nth(1).unwrap();

    // Returns GASPRICE.
    let contract = Address::repeat_byte(0x3a);
    api.anvil_set_code(contract, bytes!("3a5f5260205ff3")).await.unwrap();
    let block = provider.get_block_by_number(BlockNumberOrTag::Latest).await.unwrap().unwrap();
    let base_fee = block.header.base_fee_per_gas.unwrap() as u128;
    let latest = Some(BlockId::latest());
    let trace = || [TraceType::Trace].into_iter().collect();
    let is_fee_cap_too_low = |err: BlockchainError| {
        matches!(err, BlockchainError::InvalidTransaction(InvalidTransactionError::FeeCapTooLow))
    };

    let call = TransactionRequest::default().from(from).to(contract);
    let legacy = WithOtherFields::new(call.clone().gas_price(base_fee - 1));
    let capped = WithOtherFields::new(call.clone().max_fee_per_gas(base_fee - 1));
    let transfer = WithOtherFields::new(
        TransactionRequest::default().from(from).to(to).gas_price(base_fee - 1),
    );
    for request in [legacy, capped, transfer] {
        let err = api.call(request.clone(), latest, Default::default()).await.unwrap_err();
        assert!(is_fee_cap_too_low(err));
        let err = api.trace_call(request.clone(), trace(), latest).await.unwrap_err();
        assert!(is_fee_cap_too_low(err));
        let err = api.estimate_gas(request.clone(), latest, Default::default()).await.unwrap_err();
        assert!(is_fee_cap_too_low(err));

        // A batch with an underpriced call fails as a whole.
        let free = WithOtherFields::new(call.clone());
        let batch = vec![(free, trace()), (request, trace())];
        let err = api.trace_call_many(batch, latest).await.unwrap_err();
        assert!(is_fee_cap_too_low(err));
    }

    // A fee cap at the base fee is accepted even when the tip cannot be paid in full.
    let tipped = WithOtherFields::new(call.max_fee_per_gas(base_fee).max_priority_fee_per_gas(1));
    let output = api.call(tipped.clone(), latest, Default::default()).await.unwrap();
    assert_eq!(U256::from_be_slice(&output), U256::from(base_fee));
    let traced = api.trace_call(tipped, trace(), latest).await.unwrap();
    assert_eq!(U256::from_be_slice(&traced.output), U256::from(base_fee));
}

#[tokio::test(flavor = "multi_thread")]
async fn priced_calls_below_base_fee_are_rejected_after_zero_base_fee() {
    let (api, handle) = spawn(NodeConfig::test().with_base_fee(Some(0))).await;
    let from = handle.dev_wallets().next().unwrap().address();
    let to = handle.dev_accounts().nth(1).unwrap();
    let call = WithOtherFields::new(TransactionRequest::default().from(from).to(to).gas_price(1));

    // A zero base fee disables the check for this call only.
    api.call(call.clone(), Some(BlockId::latest()), Default::default()).await.unwrap();

    api.anvil_set_next_block_base_fee_per_gas(U256::from(INITIAL_BASE_FEE)).await.unwrap();
    api.mine_one().await.unwrap();
    let err = api.call(call, Some(BlockId::latest()), Default::default()).await.unwrap_err();
    assert!(matches!(
        err,
        BlockchainError::InvalidTransaction(InvalidTransactionError::FeeCapTooLow)
    ));
}

#[tokio::test(flavor = "multi_thread")]
async fn priced_calls_skip_base_fee_check_before_london() {
    let (api, handle) =
        spawn(NodeConfig::test().with_hardfork(Some(EthereumHardfork::Berlin.into()))).await;
    let from = handle.dev_wallets().next().unwrap().address();
    let to = handle.dev_accounts().nth(1).unwrap();
    let transfer =
        WithOtherFields::new(TransactionRequest::default().from(from).to(to).gas_price(1));
    let latest = Some(BlockId::latest());

    api.call(transfer.clone(), latest, Default::default()).await.unwrap();
    let gas = api.estimate_gas(transfer, latest, Default::default()).await.unwrap();
    assert_eq!(gas, U256::from(21_000));
}

// <https://github.com/foundry-rs/foundry/issues/17428>
#[tokio::test(flavor = "multi_thread")]
async fn test_estimate_gas_transfers_across_hardforks() {
    for hardfork in [EthereumHardfork::Osaka, EthereumHardfork::Amsterdam] {
        let (api, handle) = spawn(NodeConfig::test().with_hardfork(Some(hardfork.into()))).await;
        let provider = handle.http_provider();
        let mut accounts = handle.dev_accounts();
        let from = accounts.next().unwrap();
        let existing = accounts.next().unwrap();
        let fresh = Address::random();
        // Bytecode excludes this call from the transfer shortcut, so the binary search runs.
        let contract = Address::random();
        api.anvil_set_code(contract, bytes!("00")).await.unwrap();
        let amsterdam = hardfork == EthereumHardfork::Amsterdam;

        // Under EIP-2780 only a value transfer to another account costs 21000. Under EIP-8037 a
        // value transfer to an empty account also pays new-account state gas.
        for (to, value, expected) in [
            (from, U256::ONE, if amsterdam { 12_000 } else { GAS_TRANSFER }),
            (existing, U256::ZERO, if amsterdam { 15_000 } else { GAS_TRANSFER }),
            (existing, U256::ONE, GAS_TRANSFER),
            (fresh, U256::ZERO, if amsterdam { 15_000 } else { GAS_TRANSFER }),
            (fresh, U256::ONE, if amsterdam { 204_600 } else { GAS_TRANSFER }),
            (contract, U256::ZERO, if amsterdam { 15_000 } else { GAS_TRANSFER }),
        ] {
            let tx = TransactionRequest::default().with_from(from).with_to(to).with_value(value);
            for gas_limit in [None, Some(expected)] {
                let mut tx = tx.clone();
                tx.gas = gas_limit;
                assert_eq!(
                    provider.estimate_gas(WithOtherFields::new(tx)).await.unwrap(),
                    expected
                );
            }
            let short = tx.clone().with_gas_limit(expected - 1);
            assert!(provider.estimate_gas(WithOtherFields::new(short)).await.is_err());

            let receipt = provider
                .send_transaction(WithOtherFields::new(tx.with_gas_limit(expected)))
                .await
                .unwrap()
                .get_receipt()
                .await
                .unwrap();
            assert!(receipt.status());
            assert_eq!(receipt.gas_used, expected);
        }
    }
}

// <https://github.com/foundry-rs/foundry/issues/17540>
#[tokio::test(flavor = "multi_thread")]
async fn test_estimate_gas_create_without_nonce_amsterdam() {
    let (api, handle) =
        spawn(NodeConfig::test().with_hardfork(Some(EthereumHardfork::Amsterdam.into()))).await;
    let provider = handle.http_provider();
    let from = handle.dev_accounts().next().unwrap();
    // An empty creation pays 24000 regular gas plus 183600 EIP-8037 account-creation state gas.
    let expected = 207_600;

    // After the first creation, the address for nonce 0 is no longer empty, but later creations
    // still create a new account at the address for the sender's current nonce.
    for _ in 0..2 {
        let tx = TransactionRequest::default().with_from(from).with_deploy_code(Bytes::new());
        assert_eq!(
            provider.estimate_gas(WithOtherFields::new(tx.clone())).await.unwrap(),
            expected
        );

        let receipt = provider
            .send_transaction(WithOtherFields::new(tx.with_gas_limit(expected)))
            .await
            .unwrap()
            .get_receipt()
            .await
            .unwrap();
        assert!(receipt.status());
        assert_eq!(receipt.gas_used, expected);
    }

    // A call without a nonce still runs for a sender whose nonce cannot be incremented.
    let maxed = handle.dev_accounts().nth(1).unwrap();
    api.anvil_set_nonce(maxed, U256::from(u64::MAX)).await.unwrap();
    let call = TransactionRequest::default().with_from(maxed).with_to(from);
    provider.call(WithOtherFields::new(call)).await.unwrap();
}

// https://github.com/foundry-rs/foundry/issues/17725
#[tokio::test(flavor = "multi_thread")]
async fn test_fee_history_respects_genesis_block_number() {
    let (api, handle) = spawn(NodeConfig::test().with_genesis_block_number(Some(100u64))).await;
    let provider = handle.http_provider();

    // The range is clamped to the blocks that exist, both before and after the first mined block.
    for (head, blocks) in [(100, 1), (101, 2)] {
        if head > 100 {
            api.mine_one().await.unwrap();
        }
        let history =
            api.fee_history(U256::from(10), BlockNumberOrTag::Latest, vec![]).await.unwrap();
        assert_eq!(history.oldest_block, 100, "head={head}");
        assert_eq!(history.gas_used_ratio.len(), blocks, "head={head}");
        assert_eq!(history.base_fee_per_gas.len(), blocks + 1, "head={head}");

        // Fee estimation requests more blocks than exist.
        provider.estimate_eip1559_fees().await.unwrap();
    }

    // A range ending before genesis has no blocks.
    api.fee_history(U256::ONE, BlockNumberOrTag::Number(99), vec![]).await.unwrap_err();
}

// <https://github.com/foundry-rs/foundry/issues/17716>
#[tokio::test(flavor = "multi_thread")]
async fn test_amsterdam_state_gas_reservoir() {
    // Stores and returns `gasleft()`, which reports only regular gas.
    let gasleft_code = bytes!("5a8060005560005260206000f3");
    // Deploys 12000 zero bytes, which pay 18,360,000 code deposit state gas.
    let large_deploy_code = bytes!("612ee06000f3");
    // The cap bounds regular gas, out of which the call pays 15,000 intrinsic gas and 2 for `GAS`.
    let expected_gasleft = U256::from(TX_GAS_LIMIT_CAP - 15_002);

    for enable_tx_gas_limit in [false, true] {
        let (api, handle) = spawn(
            NodeConfig::test()
                .with_hardfork(Some(EthereumHardfork::Amsterdam.into()))
                .enable_tx_gas_limit(enable_tx_gas_limit),
        )
        .await;
        let provider = handle.http_provider();
        let from = handle.dev_accounts().next().unwrap();
        let contract = Address::random();
        api.anvil_set_code(contract, gasleft_code.clone()).await.unwrap();

        let tx = TransactionRequest::default()
            .with_from(from)
            .with_to(contract)
            .with_gas_limit(30_000_000);
        let output = provider.call(WithOtherFields::new(tx.clone())).await.unwrap();
        assert_eq!(U256::from_be_slice(&output), expected_gasleft);

        let receipt = provider
            .send_transaction(WithOtherFields::new(tx.clone()))
            .await
            .unwrap()
            .get_receipt()
            .await
            .unwrap();
        assert!(receipt.status());
        assert_eq!(provider.get_storage_at(contract, U256::ZERO).await.unwrap(), expected_gasleft);

        let deploy = TransactionRequest::default()
            .with_from(from)
            .with_deploy_code(large_deploy_code.clone());
        let estimate = provider.estimate_gas(WithOtherFields::new(deploy.clone())).await.unwrap();
        assert!(estimate > TX_GAS_LIMIT_CAP, "{estimate}");
        let receipt = provider
            .send_transaction(WithOtherFields::new(deploy.with_gas_limit(estimate)))
            .await
            .unwrap()
            .get_receipt()
            .await
            .unwrap();
        assert!(receipt.status());
        assert_eq!(receipt.gas_used, estimate);

        // A transaction whose estimate fails falls back to the block gas limit, not the cap.
        let reverting =
            TransactionRequest::default().with_from(from).with_deploy_code(bytes!("60006000fd"));
        let pending = provider.send_transaction(WithOtherFields::new(reverting)).await.unwrap();
        let sent = provider.get_transaction_by_hash(*pending.tx_hash()).await.unwrap().unwrap();
        assert_eq!(sent.inner.gas_limit(), 30_000_000);

        // A memory reset keeps the cap in place.
        api.anvil_reset(None).await.unwrap();
        api.anvil_set_code(contract, gasleft_code.clone()).await.unwrap();
        let output = provider.call(WithOtherFields::new(tx)).await.unwrap();
        assert_eq!(U256::from_be_slice(&output), expected_gasleft);
    }
}

// A gas limit below the EIP-7623 calldata floor is an intrinsic gas error, which gas estimation
// reports as out of gas and the pool rejects at submission.
#[tokio::test(flavor = "multi_thread")]
async fn gas_limit_below_calldata_floor() {
    let (_api, handle) = spawn(NodeConfig::test()).await;
    let provider = handle.http_provider();
    let tx = WithOtherFields::new(
        TransactionRequest::default()
            .with_from(handle.dev_accounts().next().unwrap())
            .with_to(Address::random())
            .with_input(vec![0xab; 1000])
            .with_gas_limit(50_000),
    );

    let err = provider.call(tx.clone()).await.unwrap_err();
    let err = err.as_error_resp().unwrap();
    assert_eq!(err.code, -32000);
    assert_eq!(err.message, "intrinsic gas too low");

    let err = provider.estimate_gas(tx.clone()).await.unwrap_err();
    let err = err.as_error_resp().unwrap();
    assert_eq!(err.code, -32003);
    assert_eq!(err.message, "Out of gas: gas required exceeds allowance: 50000");

    let err = provider.send_transaction(tx.clone()).await.unwrap_err();
    let err = err.as_error_resp().unwrap();
    assert_eq!(err.code, -32000);
    assert_eq!(err.message, "intrinsic gas too low");

    // Below the calldata intrinsic gas, which is lower than the floor.
    let err = provider.send_transaction(tx.with_gas_limit(30_000)).await.unwrap_err();
    let err = err.as_error_resp().unwrap();
    assert_eq!(err.code, -32000);
    assert_eq!(err.message, "intrinsic gas too low");
    assert_eq!(provider.get_block_number().await.unwrap(), 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn access_list_gas_retains_ethereum_floor_and_refunds() {
    let (api, handle) =
        spawn(NodeConfig::test().with_hardfork(Some(EthereumHardfork::Prague.into()))).await;
    let provider = handle.http_provider();
    let sender = handle.dev_accounts().next().unwrap();
    let contract = Address::repeat_byte(0x54);

    // STOP leaves the calldata floor above execution consumption.
    api.anvil_set_code(contract, bytes!("00")).await.unwrap();
    let request = WithOtherFields::new(
        TransactionRequest::default()
            .from(sender)
            .to(contract)
            .gas_limit(200_000)
            .input(Bytes::from(vec![1; 1000]).into()),
    );
    let access_list = provider.create_access_list(&request).await.unwrap();
    assert_eq!(access_list.error, None);
    assert_eq!(access_list.gas_used, U256::from(61_000));
    let balance_before = provider.get_balance(sender).await.unwrap();
    let receipt = provider.send_transaction(request).await.unwrap().get_receipt().await.unwrap();
    assert!(receipt.status());
    assert_eq!(U256::from(receipt.gas_used()), access_list.gas_used);
    assert_eq!(
        balance_before - provider.get_balance(sender).await.unwrap(),
        U256::from(receipt.gas_used()) * U256::from(receipt.effective_gas_price())
    );
    let block = provider.get_block_by_hash(receipt.block_hash().unwrap()).await.unwrap().unwrap();
    assert_eq!(block.header.gas_used, receipt.gas_used());

    // Clearing an existing slot refunds 4,800 gas with the generated access list applied.
    api.anvil_set_code(contract, bytes!("5f5f5500")).await.unwrap();
    api.anvil_set_storage_at(contract, U256::ZERO, B256::with_last_byte(1)).await.unwrap();
    let request = WithOtherFields::new(
        TransactionRequest::default().from(sender).to(contract).gas_limit(200_000),
    );
    let access_list = provider.create_access_list(&request).await.unwrap();
    assert_eq!(access_list.error, None);
    assert_eq!(access_list.gas_used, U256::from(23_404));
    let balance_before = provider.get_balance(sender).await.unwrap();
    let receipt = provider
        .send_transaction(request.with_access_list(access_list.access_list))
        .await
        .unwrap()
        .get_receipt()
        .await
        .unwrap();
    assert!(receipt.status());
    assert_eq!(U256::from(receipt.gas_used()), access_list.gas_used);
    assert_eq!(
        balance_before - provider.get_balance(sender).await.unwrap(),
        U256::from(receipt.gas_used()) * U256::from(receipt.effective_gas_price())
    );
    let block = provider.get_block_by_hash(receipt.block_hash().unwrap()).await.unwrap().unwrap();
    assert_eq!(block.header.gas_used, receipt.gas_used());
}

// Reward percentiles are exact like geth's, not rounded to a fixed resolution.
#[tokio::test(flavor = "multi_thread")]
async fn test_fee_history_fractional_reward_percentiles() {
    let (api, handle) = spawn(NodeConfig::test()).await;
    let provider = handle.http_provider();
    api.anvil_set_auto_mine(false).await.unwrap();

    let accounts = handle.dev_accounts().take(2).collect::<Vec<_>>();
    for (from, tip) in accounts.iter().zip([1_000_000_000, 2_000_000_000]) {
        let tx = TransactionRequest::default()
            .from(*from)
            .to(Address::random())
            .max_fee_per_gas(100_000_000_000)
            .max_priority_fee_per_gas(tip);
        let _ = provider.send_transaction(WithOtherFields::new(tx)).await.unwrap();
    }
    api.mine_one().await.unwrap();

    // Both transfers use 21000 gas, so 50.1% of the block's gas lies in the higher tip.
    let history =
        api.fee_history(U256::ONE, BlockNumberOrTag::Latest, vec![50.0, 50.1]).await.unwrap();
    assert_eq!(history.reward, Some(vec![vec![1_000_000_000, 2_000_000_000]]));
}

// A transaction sent without a gas limit is estimated on the block it will be mined in.
#[tokio::test(flavor = "multi_thread")]
async fn test_send_transaction_estimates_gas_on_pending_block() {
    let (api, handle) = spawn(NodeConfig::test()).await;
    let provider = handle.http_provider();
    let from = handle.dev_accounts().next().unwrap();
    let contract = Address::random();
    let latest = provider.get_block(BlockId::latest()).await.unwrap().unwrap();
    let timestamp = latest.header.timestamp + 100;
    // Reverts if `TIMESTAMP` is below `timestamp`.
    let mut code = vec![0x63];
    code.extend_from_slice(&(timestamp as u32).to_be_bytes());
    code.extend_from_slice(&[0x42, 0x10, 0x60, 0x0b, 0x57, 0x00, 0x5b, 0x5f, 0x5f, 0xfd]);
    api.anvil_set_code(contract, code.into()).await.unwrap();
    api.evm_set_next_block_timestamp(timestamp).unwrap();

    let tx = TransactionRequest::default().with_from(from).with_to(contract);
    let hash = api.send_transaction(WithOtherFields::new(tx)).await.unwrap();

    let receipt =
        PendingTransactionBuilder::new(provider.root().clone(), hash).get_receipt().await.unwrap();
    assert!(receipt.status());
}

// A replacement sent without a gas limit is not estimated on top of the transaction it replaces.
#[tokio::test(flavor = "multi_thread")]
async fn test_send_transaction_replacement_estimates_gas_without_replaced_tx() {
    let (api, handle) = spawn(NodeConfig::test().with_no_mining(true)).await;
    let provider = handle.http_provider();
    let from = handle.dev_accounts().next().unwrap();
    let contract = Address::random();
    // Sets slot 0 to 1.
    api.anvil_set_code(contract, bytes!("600160005500")).await.unwrap();
    let tx = TransactionRequest::default()
        .with_from(from)
        .with_to(contract)
        .with_nonce(0)
        .with_gas_price(INITIAL_BASE_FEE as u128 * 2);

    api.send_transaction(WithOtherFields::new(tx.clone().with_gas_limit(100_000))).await.unwrap();
    let hash = api
        .send_transaction(WithOtherFields::new(tx.with_gas_price(INITIAL_BASE_FEE as u128 * 4)))
        .await
        .unwrap();
    api.mine_one().await.unwrap();

    let receipt = provider.get_transaction_receipt(hash).await.unwrap().unwrap();
    assert!(receipt.status());
}

// A transaction from another sender that the pool orders after this one is not executed before
// estimating it.
#[tokio::test(flavor = "multi_thread")]
async fn test_send_transaction_estimates_gas_without_later_ordered_tx() {
    let (api, handle) = spawn(NodeConfig::test().with_no_mining(true)).await;
    let provider = handle.http_provider();
    let mut accounts = handle.dev_accounts();
    let (low, high) = (accounts.next().unwrap(), accounts.next().unwrap());
    let contract = Address::random();
    // Sets slot 0 to 1.
    api.anvil_set_code(contract, bytes!("600160005500")).await.unwrap();
    let tx = |from, gas_price| {
        TransactionRequest::default().with_from(from).with_to(contract).with_gas_price(gas_price)
    };

    let low = api.send_transaction(WithOtherFields::new(tx(low, INITIAL_BASE_FEE as u128 * 2)));
    let low = low.await.unwrap();
    let high = api.send_transaction(WithOtherFields::new(tx(high, INITIAL_BASE_FEE as u128 * 4)));
    let high = high.await.unwrap();
    api.mine_one().await.unwrap();

    for hash in [high, low] {
        let receipt = provider.get_transaction_receipt(hash).await.unwrap().unwrap();
        assert!(receipt.status());
    }
}

// A transaction is estimated before the post-block transitions of the block it is mined in, such
// as the EIP-7002 withdrawal request queue drain.
#[tokio::test(flavor = "multi_thread")]
async fn test_send_transaction_estimates_gas_before_request_queue_drain() {
    let (api, handle) = spawn(
        NodeConfig::test()
            .with_hardfork(Some(EthereumHardfork::Prague.into()))
            .with_no_mining(true),
    )
    .await;
    let provider = handle.http_provider();
    let from = handle.dev_accounts().next().unwrap();
    // A 48-byte validator public key followed by an 8-byte amount.
    let request = TransactionRequest::default()
        .with_from(from)
        .with_to(WITHDRAWAL_REQUEST_PREDEPLOY_ADDRESS)
        .with_input(Bytes::from(vec![1; 56]))
        .with_value(U256::ONE);

    let first = api.send_transaction(WithOtherFields::new(request.clone())).await.unwrap();
    let second = api.send_transaction(WithOtherFields::new(request)).await.unwrap();
    api.mine_one().await.unwrap();

    for hash in [first, second] {
        let receipt = provider.get_transaction_receipt(hash).await.unwrap().unwrap();
        assert!(receipt.status());
    }
}

// A transaction is estimated after the sender's pending transactions with lower nonces, such as
// the deployment of the contract it calls.
#[tokio::test(flavor = "multi_thread")]
async fn test_send_transaction_estimates_gas_after_sender_pending_txs() {
    let (api, handle) = spawn(NodeConfig::test().with_no_mining(true)).await;
    let provider = handle.http_provider();
    let from = handle.dev_accounts().next().unwrap();
    // Deploys code that sets slot 0 to 1.
    let deploy = TransactionRequest::default()
        .with_from(from)
        .with_nonce(0)
        .with_deploy_code(bytes!("6006600c60003960066000f3600160005500"));
    let call = TransactionRequest::default().with_from(from).with_to(from.create(0));

    let deploy = api.send_transaction(WithOtherFields::new(deploy)).await.unwrap();
    let call = api.send_transaction(WithOtherFields::new(call)).await.unwrap();
    api.mine_one().await.unwrap();

    for hash in [deploy, call] {
        let receipt = provider.get_transaction_receipt(hash).await.unwrap().unwrap();
        assert!(receipt.status());
    }
}

// A transaction sent without fees is filled with a zero tip when the minimum tip is disabled.
#[tokio::test(flavor = "multi_thread")]
async fn test_send_transaction_without_fees_on_zero_fee_chain() {
    let (api, handle) =
        spawn(NodeConfig::test().with_base_fee(Some(0)).disable_min_priority_fee(true)).await;
    let provider = handle.http_provider();
    let mut accounts = handle.dev_accounts();
    let (from, to) = (accounts.next().unwrap(), accounts.next().unwrap());

    let tx = TransactionRequest::default().with_from(from).with_to(to).with_value(U256::from(1));
    let hash = api.send_transaction(WithOtherFields::new(tx)).await.unwrap();

    let receipt =
        PendingTransactionBuilder::new(provider.root().clone(), hash).get_receipt().await.unwrap();
    assert!(receipt.status());
}

#[tokio::test(flavor = "multi_thread")]
async fn test_arbitrum_osaka_lifts_tx_gas_limit_cap() {
    let (api, handle) = spawn(
        NodeConfig::test()
            .with_chain_id(Some(NamedChain::Arbitrum as u64))
            .with_hardfork(Some(EthereumHardfork::Osaka.into()))
            .enable_tx_gas_limit(true)
            .with_gas_limit(Some(40_000_000)),
    )
    .await;
    let provider = handle.http_provider();
    let accounts = provider.get_accounts().await.unwrap();
    // Arbitrum caps L2 execution gas, while the gas limit also covers L1 gas, so a limit above
    // both Ethereum's and Arbitrum's caps is accepted, at startup and after a reset.
    let tx = TransactionRequest::default()
        .with_from(accounts[0])
        .with_to(accounts[1])
        .with_gas_limit(33_000_000);
    for reset in [false, true] {
        if reset {
            api.anvil_reset(None).await.unwrap();
        }
        let receipt = provider
            .send_transaction(WithOtherFields::new(tx.clone()))
            .await
            .unwrap()
            .get_receipt()
            .await
            .unwrap();
        assert!(receipt.status());
    }
}

// EIP-8037 headers report the larger of the block's regular and state gas, so a block holds
// transactions whose receipt gas adds up to more than its gas limit.
#[tokio::test(flavor = "multi_thread")]
async fn amsterdam_header_gas_is_larger_of_regular_and_state_gas() {
    let (api, handle) = spawn(
        NodeConfig::test()
            .with_hardfork(Some(EthereumHardfork::Amsterdam.into()))
            .with_gas_limit(Some(400_000)),
    )
    .await;
    let provider = handle.http_provider();
    api.anvil_set_auto_mine(false).await.unwrap();

    // Each transfer creates an account: 21,000 regular gas and 183,600 state gas, so the third
    // doesn't fit the 400,000 state gas left after two.
    let transfers = handle
        .dev_accounts()
        .take(3)
        .map(|from| {
            TransactionRequest::default()
                .from(from)
                .to(Address::random())
                .value(U256::ONE)
                .gas_limit(204_600)
        })
        .collect::<Vec<_>>();
    let simulated = provider
        .raw_request::<_, serde_json::Value>(
            "eth_simulateV1".into(),
            (serde_json::json!({ "blockStateCalls": [{ "calls": transfers[..2] }] }),),
        )
        .await
        .unwrap();
    let mut hashes = Vec::new();
    for transfer in transfers {
        hashes.push(
            *provider.send_transaction(WithOtherFields::new(transfer)).await.unwrap().tx_hash(),
        );
    }
    api.mine_one().await.unwrap();

    let block = provider.get_block(BlockId::latest()).await.unwrap().unwrap();
    assert_eq!(block.transactions.len(), 2);
    assert_eq!(block.header.gas_used, 367_200);
    api.mine_one().await.unwrap();
    let mut blocks = Vec::new();
    for hash in hashes {
        let receipt = provider.get_transaction_receipt(hash).await.unwrap().unwrap();
        assert_eq!(receipt.gas_used(), 204_600);
        blocks.push(receipt.block_number.unwrap());
    }
    blocks.sort_unstable();
    assert_eq!(blocks, [block.header.number, block.header.number, block.header.number + 1]);
    assert_eq!(simulated[0]["gasUsed"], serde_json::json!(U64::from(367_200)));
}

#[tokio::test(flavor = "multi_thread")]
async fn amsterdam_fee_history_rewards_cover_header_gas_above_receipts() {
    let (_api, handle) =
        spawn(NodeConfig::test().with_hardfork(Some(EthereumHardfork::Amsterdam.into()))).await;
    let provider = handle.http_provider();
    let from = handle.dev_accounts().next().unwrap();

    // Sets slot 0 to 1 on deployment; the runtime clears it, which earns a refund.
    let deploy = TransactionRequest::default()
        .from(from)
        .with_deploy_code(bytes!("60016000556004601160003960046000f35f5f5500"));
    let receipt = provider
        .send_transaction(WithOtherFields::new(deploy))
        .await
        .unwrap()
        .get_receipt()
        .await
        .unwrap();
    let clear = TransactionRequest::default()
        .from(from)
        .to(receipt.contract_address.unwrap())
        .gas_limit(100_000)
        .max_priority_fee_per_gas(1_000_000_000);
    let receipt = provider
        .send_transaction(WithOtherFields::new(clear))
        .await
        .unwrap()
        .get_receipt()
        .await
        .unwrap();

    let block = provider.get_block(BlockId::latest()).await.unwrap().unwrap();
    assert!(receipt.status());
    assert!(block.header.gas_used > receipt.gas_used(), "the refund leaves header gas above it");
    let fee_history =
        provider.get_fee_history(1, BlockNumberOrTag::Latest, &[50.0, 100.0]).await.unwrap();
    assert_eq!(fee_history.reward, Some(vec![vec![1_000_000_000, 1_000_000_000]]));
}
