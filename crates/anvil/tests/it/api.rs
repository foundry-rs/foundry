//! general eth api tests

use crate::{
    abi::{Multicall, SimpleStorage, VendingMachine},
    utils::{
        connect_pubsub_with_wallet, http_provider, http_provider_with_signer, zero_blob_sidecar,
    },
};
use alloy_consensus::{SignableTransaction, Transaction, TxEip1559};
use alloy_network::{
    AnyRpcHeader, EthereumWallet, ReceiptResponse, TransactionBuilder, TransactionBuilder4844,
    TxSignerSync,
};
use alloy_primitives::{
    Address, B256, Bytes, ChainId, Keccak256, U256, bytes, keccak256,
    map::{AddressHashMap, B256HashMap, HashMap},
};
use alloy_provider::{PendingTransactionConfig, Provider};
use alloy_rpc_types::{
    BlockId, BlockNumberOrTag, BlockOverrides, BlockTransactions,
    debug::ExecutionWitness,
    erc4337::{AccountStorage, TransactionConditional},
    request::TransactionRequest,
    state::AccountOverride,
    trace::geth::{
        GethDebugBuiltInTracerType, GethDebugTracingCallOptions, GethDebugTracingOptions,
    },
};
use alloy_rpc_types_eth::{Bundle, EthCallResponse, StateContext, TransactionIndex};
use alloy_rpc_types_mev::{EthCallBundle, EthCallBundleResponse};
use alloy_serde::WithOtherFields;
use alloy_sol_types::SolCall;
use alloy_trie::root::storage_root_unhashed;
use anvil::{
    CHAIN_ID, EthereumHardfork, NodeConfig, NodeHandle, PrecompileFactory,
    eth::{
        api::CLIENT_VERSION,
        error::{BlockchainError, InvalidTransactionError},
    },
    evm::{DynPrecompile, GasTracker, PrecompileId, PrecompileInput, PrecompileOutput},
    spawn,
};
use foundry_common::provider::RetryProviderWithSigner;
use futures::join;
use serde_json::json;
use std::{
    sync::{Arc, Mutex, mpsc},
    time::Duration,
};
use tokio::sync::Notify;

#[tokio::test(flavor = "multi_thread")]
async fn unknown_block_transaction_count_is_none() {
    let (_api, handle) = spawn(NodeConfig::test()).await;
    let provider = handle.http_provider();

    assert_eq!(provider.get_block_transaction_count_by_number(1.into()).await.unwrap(), None);
    assert_eq!(provider.get_block_transaction_count_by_hash(B256::ZERO).await.unwrap(), None);
}

#[tokio::test(flavor = "multi_thread")]
async fn local_block_transaction_count_before_and_after_pruning() {
    let (api, handle) =
        spawn(NodeConfig::test().with_no_mining(true).with_transaction_block_keeper(Some(2usize)))
            .await;
    let provider = handle.http_provider();

    for from in handle.dev_accounts().take(2) {
        let tx = TransactionRequest::default().from(from).to(Address::ZERO).gas_limit(21_000);
        api.send_transaction(WithOtherFields::new(tx)).await.unwrap();
    }
    api.mine_one().await.unwrap();
    let hash = api.backend.best_hash();
    let number = BlockNumberOrTag::Number(1);

    // The new head is empty, but the previous block still has both transactions.
    api.mine_one().await.unwrap();
    let latest =
        provider.get_block_transaction_count_by_number(BlockNumberOrTag::Latest).await.unwrap();
    assert_eq!(latest, Some(0));
    assert_eq!(provider.get_block_transaction_count_by_number(number).await.unwrap(), Some(2));
    assert_eq!(provider.get_block_transaction_count_by_hash(hash).await.unwrap(), Some(2));

    // Pruning clears the transactions but leaves the block available.
    api.mine_one().await.unwrap();
    assert_eq!(provider.get_block_transaction_count_by_number(number).await.unwrap(), Some(0));
    assert_eq!(provider.get_block_transaction_count_by_hash(hash).await.unwrap(), Some(0));
}

#[tokio::test(flavor = "multi_thread")]
async fn can_dev_get_balance() {
    let (api, handle) = spawn(NodeConfig::test()).await;
    let provider = handle.http_provider();

    let genesis_balance = handle.genesis_balance();
    for acc in handle.genesis_accounts() {
        let balance = provider.get_balance(acc).await.unwrap();
        assert_eq!(balance, genesis_balance);
    }

    let address = handle.genesis_accounts().next().unwrap();
    let db = api.backend.get_db().write().await;
    let mut first = Box::pin(api.anvil_add_balance(address, U256::ONE));
    let mut second = Box::pin(api.anvil_add_balance(address, U256::from(2)));
    assert!(futures::poll!(first.as_mut()).is_pending());
    assert!(futures::poll!(second.as_mut()).is_pending());
    drop(db);

    let (first, second) = join!(first, second);
    first.unwrap();
    second.unwrap();
    assert_eq!(provider.get_balance(address).await.unwrap(), genesis_balance + U256::from(3));
}

#[tokio::test(flavor = "multi_thread")]
async fn can_get_base_fee() {
    let (api, handle) =
        spawn(NodeConfig::test().with_hardfork(Some(EthereumHardfork::London.into()))).await;
    let provider = handle.http_provider();

    let base_fee: Option<U256> = provider.client().request("eth_baseFee", ()).await.unwrap();
    assert_eq!(base_fee, api.base_fee().unwrap());

    let expected = U256::from(1234);
    api.anvil_set_next_block_base_fee_per_gas(expected).await.unwrap();

    let base_fee: Option<U256> = provider.client().request("eth_baseFee", ()).await.unwrap();
    assert_eq!(base_fee, Some(expected));
}

#[tokio::test(flavor = "multi_thread")]
async fn can_get_null_base_fee_before_london() {
    let (api, handle) =
        spawn(NodeConfig::test().with_hardfork(Some(EthereumHardfork::Berlin.into()))).await;
    let provider = handle.http_provider();

    let base_fee: Option<U256> = provider.client().request("eth_baseFee", ()).await.unwrap();
    assert_eq!(base_fee, None);

    api.anvil_reset(None).await.unwrap();

    let base_fee: Option<U256> = provider.client().request("eth_baseFee", ()).await.unwrap();
    assert_eq!(base_fee, None);
    let genesis = provider.get_block(BlockId::number(0)).await.unwrap().unwrap();
    assert_eq!(genesis.header.base_fee_per_gas, None);
}

#[tokio::test(flavor = "multi_thread")]
async fn can_modify_chain_id() {
    let (_api, handle) =
        spawn(NodeConfig::test().with_chain_id(Some(ChainId::from(777_u64)))).await;
    let provider = handle.http_provider();

    let chain_id = provider.get_chain_id().await.unwrap();
    assert_eq!(chain_id, 777);

    let chain_id = provider.get_net_version().await.unwrap();
    assert_eq!(chain_id, 777);
}

#[tokio::test(flavor = "multi_thread")]
async fn can_get_node_info() {
    let (api, handle) = spawn(NodeConfig::test()).await;
    let provider = handle.http_provider();

    let block_num = api.block_number().unwrap();
    assert_eq!(block_num, U256::ZERO);
    assert_eq!(provider.get_block_number().await.unwrap(), block_num.to::<u64>());

    let gas_price = provider.get_gas_price().await.unwrap();
    assert!(gas_price > 0);
    assert_eq!(gas_price, api.gas_price());

    let accounts = provider.get_accounts().await.unwrap();
    let dev_accounts: Vec<_> = handle.dev_accounts().collect();
    assert_eq!(accounts.len(), dev_accounts.len());
    for account in dev_accounts {
        assert!(accounts.contains(&account), "Missing dev account {account}");
    }

    assert_eq!(CLIENT_VERSION, provider.get_client_version().await.unwrap());
    assert_eq!(provider.get_chain_id().await.unwrap(), CHAIN_ID);

    let network_id = api.network_id().unwrap().unwrap();
    assert_eq!(network_id, CHAIN_ID.to_string());
    assert_eq!(provider.get_net_version().await.unwrap(), CHAIN_ID);

    let peer_count = provider.raw_request::<_, String>("net_peerCount".into(), ()).await.unwrap();
    assert_eq!(peer_count, "0x0");
}

/// Sends `value` from the first to the second dev account with a signing provider, waits for the
/// receipt, and returns the provider.
async fn send_transfer_with_signer(handle: &NodeHandle, value: U256) -> RetryProviderWithSigner {
    let accounts: Vec<_> = handle.dev_wallets().collect();
    let signer: EthereumWallet = accounts[0].clone().into();
    let provider = http_provider_with_signer(&handle.http_endpoint(), signer);

    let tx = TransactionRequest::default()
        .with_from(accounts[0].address())
        .with_to(accounts[1].address())
        .with_value(value);
    provider.send_transaction(WithOtherFields::new(tx)).await.unwrap().get_receipt().await.unwrap();
    provider
}

#[tokio::test(flavor = "multi_thread")]
async fn can_get_block_by_number() {
    let (_api, handle) = spawn(NodeConfig::test()).await;
    let val = handle.genesis_balance().checked_div(U256::from(2)).unwrap();
    let provider = send_transfer_with_signer(&handle, val).await;

    let block = provider.get_block(BlockId::number(1)).full().await.unwrap().unwrap();
    assert_eq!(block.transactions.len(), 1);

    let block = provider.get_block(BlockId::hash(block.header.hash)).full().await.unwrap().unwrap();
    assert_eq!(block.transactions.len(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn can_get_header_by_number() {
    let (_api, handle) = spawn(NodeConfig::test()).await;
    let provider = send_transfer_with_signer(&handle, U256::ONE).await;

    let block = provider.get_block(BlockId::number(1)).await.unwrap().unwrap();
    let header: Option<AnyRpcHeader> =
        provider.client().request("eth_getHeaderByNumber", ("0x1",)).await.unwrap();
    let header = header.unwrap();
    assert_eq!(header.hash, block.header.hash);
    assert_eq!(header.number, block.header.number);
    assert_eq!(header.transactions_root, block.header.transactions_root);

    // `size` and `totalDifficulty` belong to the block, not the header schema.
    assert_eq!(header.size, None);
    assert_eq!(header.total_difficulty, None);

    let pending: Option<AnyRpcHeader> =
        provider.client().request("eth_getHeaderByNumber", ("pending",)).await.unwrap();
    let pending = pending.unwrap();
    assert_eq!(pending.size, None);
    assert_eq!(pending.total_difficulty, None);

    let missing: Option<AnyRpcHeader> =
        provider.client().request("eth_getHeaderByNumber", ("0x2",)).await.unwrap();
    assert_eq!(missing, None);
}

#[tokio::test(flavor = "multi_thread")]
async fn can_get_header_by_hash() {
    let (_api, handle) = spawn(NodeConfig::test()).await;
    let provider = send_transfer_with_signer(&handle, U256::ONE).await;

    let block = provider.get_block(BlockId::number(1)).await.unwrap().unwrap();
    let header: Option<AnyRpcHeader> =
        provider.client().request("eth_getHeaderByHash", (block.header.hash,)).await.unwrap();
    let header = header.unwrap();
    assert_eq!(header.hash, block.header.hash);
    assert_eq!(header.number, block.header.number);
    assert_eq!(header.transactions_root, block.header.transactions_root);
    assert_eq!(header.size, None);
    assert_eq!(header.total_difficulty, None);

    let missing: Option<AnyRpcHeader> =
        provider.client().request("eth_getHeaderByHash", (B256::ZERO,)).await.unwrap();
    assert_eq!(missing, None);
}

#[tokio::test(flavor = "multi_thread")]
async fn can_resolve_safe_and_finalized_block_tags_with_configured_epoch_slots() {
    let slots_in_an_epoch = 3;
    let (api, handle) = spawn(NodeConfig::test().with_slots_in_an_epoch(slots_in_an_epoch)).await;
    let provider = handle.http_provider();

    api.anvil_mine(Some(U256::from(8)), None).await.unwrap();
    let latest = provider.get_block_number().await.unwrap();
    assert_eq!(latest, 8);

    let safe = provider.get_block(BlockId::safe()).await.unwrap().unwrap();
    assert_eq!(safe.header.number, latest - slots_in_an_epoch);

    let finalized = provider.get_block(BlockId::finalized()).await.unwrap().unwrap();
    assert_eq!(finalized.header.number, latest - slots_in_an_epoch * 2);

    let fee_history = api.fee_history(U256::ONE, BlockNumberOrTag::Safe, vec![]).await.unwrap();
    assert_eq!(fee_history.oldest_block, latest - slots_in_an_epoch);
}

#[tokio::test(flavor = "multi_thread")]
async fn can_resolve_safe_and_finalized_block_tags_to_genesis_before_configured_epoch() {
    let (api, handle) = spawn(NodeConfig::test().with_slots_in_an_epoch(3)).await;
    let provider = handle.http_provider();

    api.anvil_mine(Some(U256::from(2)), None).await.unwrap();
    let genesis = provider.get_block(BlockId::number(0)).await.unwrap().unwrap();

    let safe = provider.get_block(BlockId::safe()).await.unwrap().unwrap();
    assert_eq!(safe.header.number, genesis.header.number);
    assert_eq!(safe.header.hash, genesis.header.hash);

    let finalized = provider.get_block(BlockId::finalized()).await.unwrap().unwrap();
    assert_eq!(finalized.header.number, genesis.header.number);
    assert_eq!(finalized.header.hash, genesis.header.hash);

    let fee_history =
        api.fee_history(U256::ONE, BlockNumberOrTag::Finalized, vec![]).await.unwrap();
    assert_eq!(fee_history.oldest_block, genesis.header.number);
}

#[tokio::test(flavor = "multi_thread")]
async fn can_get_pending_block() {
    let (api, handle) = spawn(NodeConfig::test()).await;

    let accounts: Vec<_> = handle.dev_wallets().collect();
    let signer: EthereumWallet = accounts[0].clone().into();
    let from = accounts[0].address();
    let to = accounts[1].address();

    let provider = connect_pubsub_with_wallet(&handle.http_endpoint(), signer).await;

    let block = provider.get_block(BlockId::pending()).await.unwrap().unwrap();
    assert_eq!(block.header.number, 1);

    let num = provider.get_block_number().await.unwrap();
    assert_eq!(num, 0);

    api.anvil_set_auto_mine(false).await.unwrap();

    let tx = TransactionRequest::default().with_from(from).with_to(to).with_value(U256::from(100));

    let balance = provider.get_balance(to).await.unwrap();
    let pending = provider.send_transaction(tx.clone()).await.unwrap().register().await.unwrap();

    assert_eq!(provider.get_balance(to).pending().await.unwrap(), balance + U256::from(100));
    assert_eq!(provider.get_balance(to).await.unwrap(), balance);

    let num = provider.get_block_number().await.unwrap();
    assert_eq!(num, 0);

    let block = provider.get_block(BlockId::pending()).await.unwrap().unwrap();
    assert_eq!(block.header.number, 1);
    assert_eq!(block.transactions.len(), 1);
    assert_eq!(block.transactions, BlockTransactions::Hashes(vec![*pending.tx_hash()]));

    let block = provider.get_block(BlockId::pending()).full().await.unwrap().unwrap();
    assert_eq!(block.header.number, 1);
    assert_eq!(block.transactions.len(), 1);

    let receipts = provider.get_block_receipts(BlockId::pending()).await.unwrap().unwrap();
    assert_eq!(receipts.len(), 1);
    assert_eq!(receipts[0].transaction_hash(), *pending.tx_hash());
    assert_eq!(receipts[0].block_number(), Some(block.header.number));
    assert_eq!(receipts[0].block_hash(), Some(block.header.hash));
}

// Accounts that the pending block does not touch keep their head state.
#[tokio::test(flavor = "multi_thread")]
async fn can_get_pending_account() {
    let (api, handle) = spawn(NodeConfig::test()).await;
    let provider = handle.http_provider();
    api.anvil_set_auto_mine(false).await.unwrap();
    let mut accounts = handle.dev_accounts();
    let (sender, untouched) = (accounts.next().unwrap(), accounts.next().unwrap());

    let recipient = Address::random();
    let tx = TransactionRequest::default().from(sender).to(recipient).value(U256::from(100));
    let _ = provider.send_transaction(WithOtherFields::new(tx)).await.unwrap();

    let account = provider.get_account(untouched).await.unwrap();
    assert_eq!(provider.get_account(untouched).pending().await.unwrap(), account);
    assert_eq!(provider.get_account(recipient).pending().await.unwrap().balance, U256::from(100));
}

// While forking, accounts created locally are served at the pending block, and others need the
// unavailable upstream state.
#[tokio::test(flavor = "multi_thread")]
async fn can_get_pending_created_account_on_fork() {
    let (_origin_api, origin) = spawn(NodeConfig::test()).await;
    let (api, handle) =
        spawn(NodeConfig::test().with_eth_rpc_url(Some(origin.http_endpoint()))).await;
    let provider = handle.http_provider();
    let sender = handle.dev_accounts().next().unwrap();
    let deploy = |code: Bytes| {
        WithOtherFields::new(TransactionRequest::default().from(sender).with_deploy_code(code))
    };

    // The constructor runs `SSTORE(0, 7)` and deploys `SSTORE(0, CALLDATALOAD(0))`.
    let mined = provider
        .send_transaction(deploy(bytes!("60076000556008601160003960086000f36000356000550000")))
        .await
        .unwrap()
        .get_receipt()
        .await
        .unwrap()
        .contract_address
        .unwrap();

    api.anvil_set_auto_mine(false).await.unwrap();
    let tx =
        TransactionRequest::default().from(sender).to(mined).with_input(B256::with_last_byte(9));
    let _ = provider.send_transaction(WithOtherFields::new(tx)).await.unwrap();
    // The constructor runs `SSTORE(0, 7)`.
    let nonce = provider.get_transaction_count(sender).pending().await.unwrap();
    let _ = provider.send_transaction(deploy(bytes!("6007600055"))).await.unwrap();

    for (address, value) in [(mined, 9), (sender.create(nonce), 7)] {
        let account = provider.get_account(address).pending().await.unwrap();
        assert_eq!(account.storage_root, storage_root_unhashed([(B256::ZERO, U256::from(value))]));
    }
    assert!(provider.get_account(sender).pending().await.is_err());
}

#[tokio::test(flavor = "multi_thread")]
async fn can_call_on_pending_block() {
    let (api, handle) = spawn(NodeConfig::test()).await;

    let wallet = handle.dev_wallets().next().unwrap();
    let signer: EthereumWallet = wallet.clone().into();
    let sender = wallet.address();

    let provider = http_provider_with_signer(&handle.http_endpoint(), signer);

    let num = provider.get_block_number().await.unwrap();
    assert_eq!(num, 0);

    api.anvil_set_auto_mine(false).await.unwrap();

    let _contract_pending = Multicall::deploy_builder(&provider)
        .from(wallet.address())
        .send()
        .await
        .unwrap()
        .register()
        .await
        .unwrap();
    let contract_address = sender.create(0);
    let contract = Multicall::new(contract_address, &provider);

    let num = provider.get_block_number().await.unwrap();
    assert_eq!(num, 0);

    // Ensure that we can get the block_number from the pending contract
    let Multicall::aggregateReturn { blockNumber: ret_block_number, .. } =
        contract.aggregate(vec![]).block(BlockId::pending()).call().await.unwrap();
    assert_eq!(ret_block_number, U256::ONE);

    let accounts: Vec<Address> = handle.dev_wallets().map(|w| w.address()).collect();

    for i in 1..10 {
        api.anvil_set_coinbase(accounts[i % accounts.len()]).await.unwrap();
        api.evm_set_block_gas_limit(U256::from(30_000_000 + i)).unwrap();

        api.anvil_mine(Some(U256::ONE), None).await.unwrap();
        tokio::time::sleep(Duration::from_millis(100)).await;
    }

    // Ensure that the right header values are set when calling a past block
    for anvil_block_number in 1..(api.block_number().unwrap().to::<usize>() + 1) {
        let block_number = BlockNumberOrTag::Number(anvil_block_number as u64);
        let block = api.block_by_number(block_number).await.unwrap().unwrap();

        let ret_timestamp = contract
            .getCurrentBlockTimestamp()
            .block(BlockId::number(anvil_block_number as u64))
            .call()
            .await
            .unwrap();
        assert_eq!(block.header.timestamp, ret_timestamp.to::<u64>());

        let ret_gas_limit = contract
            .getCurrentBlockGasLimit()
            .block(BlockId::number(anvil_block_number as u64))
            .call()
            .await
            .unwrap();
        assert_eq!(block.header.gas_limit, ret_gas_limit.to::<u64>());

        let ret_coinbase = contract
            .getCurrentBlockCoinbase()
            .block(BlockId::number(anvil_block_number as u64))
            .call()
            .await
            .unwrap();
        assert_eq!(block.header.beneficiary, ret_coinbase);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn rejects_estimate_gas_and_call_with_undersized_max_fee_per_gas() {
    for estimate in [true, false] {
        let (api, handle) = spawn(NodeConfig::test()).await;
        let wallet = handle.dev_wallets().next().unwrap();
        let signer: EthereumWallet = wallet.clone().into();
        let provider = http_provider_with_signer(&handle.http_endpoint(), signer);

        api.anvil_set_auto_mine(true).await.unwrap();

        let simple_storage_contract =
            SimpleStorage::deploy(&provider, "toto".to_string()).await.unwrap();

        let undersized_max_fee_per_gas = 1;
        let latest_block = api.block_by_number(BlockNumberOrTag::Latest).await.unwrap().unwrap();
        assert!(undersized_max_fee_per_gas < latest_block.header.base_fee_per_gas.unwrap());

        let err = if estimate {
            simple_storage_contract
                .setValue("new_value".to_string())
                .max_fee_per_gas(undersized_max_fee_per_gas.into())
                .from(wallet.address())
                .estimate_gas()
                .await
                .unwrap_err()
        } else {
            simple_storage_contract
                .lastSender()
                .max_fee_per_gas(undersized_max_fee_per_gas.into())
                .from(wallet.address())
                .call()
                .await
                .unwrap_err()
        };
        assert_eq!(
            err.to_string(),
            "server returned an error response: error code -32003: max fee per gas less than block base fee",
            "estimate: {estimate}"
        );
    }
}

// Halts and invalid state overrides are reported with their messages and error codes.
#[tokio::test(flavor = "multi_thread")]
async fn reports_halt_and_state_override_errors() {
    let (api, handle) = spawn(NodeConfig::test()).await;
    let provider = handle.http_provider();
    let contract = Address::random();
    api.anvil_set_code(contract, bytes!("fe")).await.unwrap();
    let request = WithOtherFields::new(TransactionRequest::default().to(contract));

    let result = api.create_access_list(request.clone(), None, None).await.unwrap();
    assert_eq!(result.error.as_deref(), Some("invalid 0xFE opcode"));

    let overrides = AddressHashMap::from_iter([(
        contract,
        AccountOverride {
            state: Some(Default::default()),
            state_diff: Some(Default::default()),
            ..Default::default()
        },
    )]);
    let error = provider.call(request).overrides(overrides).await.unwrap_err();
    let error = error.as_error_resp().unwrap();
    assert_eq!(error.code, -32602);
    assert_eq!(
        error.message,
        format!(
            "State override error: state and state_diff can't be used together for account {contract}"
        )
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn can_call_with_state_override() {
    let (api, handle) = spawn(NodeConfig::test()).await;
    let wallet = handle.dev_wallets().next().unwrap();
    let signer: EthereumWallet = wallet.clone().into();
    let account = wallet.address();

    let provider = http_provider_with_signer(&handle.http_endpoint(), signer);

    api.anvil_set_auto_mine(true).await.unwrap();

    let multicall_contract = Multicall::deploy(&provider).await.unwrap();

    let init_value = "toto".to_string();

    let simple_storage_contract =
        SimpleStorage::deploy(&provider, init_value.clone()).await.unwrap();

    // Test the `balance` account override
    let balance = U256::from(42u64);
    let mut overrides = AddressHashMap::default();
    overrides.insert(account, AccountOverride { balance: Some(balance), ..Default::default() });
    let result = multicall_contract.getEthBalance(account).state(overrides).call().await.unwrap();
    assert_eq!(result, balance);

    // Test the `state_diff` account override
    let mut state_diff = B256HashMap::default();
    state_diff.insert(B256::ZERO, account.into_word());
    let mut overrides = AddressHashMap::default();
    overrides.insert(
        *simple_storage_contract.address(),
        AccountOverride {
            // The `lastSender` is in the first storage slot
            state_diff: Some(state_diff),
            ..Default::default()
        },
    );

    let last_sender =
        simple_storage_contract.lastSender().state(HashMap::default()).call().await.unwrap();
    // No `sender` set without override
    assert_eq!(last_sender, Address::ZERO);

    let last_sender =
        simple_storage_contract.lastSender().state(overrides.clone()).call().await.unwrap();
    // `sender` *is* set with override
    assert_eq!(last_sender, account);

    let value = simple_storage_contract.getValue().state(overrides).call().await.unwrap();
    // `value` *is not* changed with state-diff
    assert_eq!(value, init_value);

    // Test the `state` account override
    let mut state = B256HashMap::default();
    state.insert(B256::ZERO, account.into_word());
    let mut overrides = AddressHashMap::default();
    overrides.insert(
        *simple_storage_contract.address(),
        AccountOverride {
            // The `lastSender` is in the first storage slot
            state: Some(state),
            ..Default::default()
        },
    );

    let last_sender =
        simple_storage_contract.lastSender().state(overrides.clone()).call().await.unwrap();
    // `sender` *is* set with override
    assert_eq!(last_sender, account);

    let value = simple_storage_contract.getValue().state(overrides).call().await.unwrap();
    // `value` *is* changed with state
    assert_eq!(value, "");
}

// As in eth_simulateV1, state overrides change the precompiles of eth_call, eth_estimateGas and
// debug_traceCall: a precompile can be moved, and a code override replaces it.
#[tokio::test(flavor = "multi_thread")]
async fn can_call_with_precompile_overrides() {
    let (api, handle) = spawn(NodeConfig::test()).await;
    let provider = handle.http_provider();
    let ecrecover = Address::with_last_byte(1);
    let identity = Address::with_last_byte(4);
    let destination = Address::repeat_byte(0xc2);
    let call = |to: Address| {
        WithOtherFields::new(TransactionRequest::default().to(to).input(bytes!("1234").into()))
    };
    let account_override = |address, code: Option<Bytes>, move_precompile_to| {
        AddressHashMap::from_iter([(
            address,
            AccountOverride { code, move_precompile_to, ..Default::default() },
        )])
    };
    let moved = account_override(identity, None, Some(destination));
    // Returns 42.
    let replaced = account_override(identity, Some(bytes!("602a60005260206000f3")), None);

    for (to, overrides, expected) in [
        (identity, &moved, Bytes::new()),
        (destination, &moved, bytes!("1234")),
        (identity, &replaced, B256::with_last_byte(42).into()),
    ] {
        let output = provider.call(call(to)).overrides(overrides.clone()).await.unwrap();
        assert_eq!(output, expected);

        let options = GethDebugTracingCallOptions::default()
            .with_tracing_options(
                GethDebugTracingOptions::default()
                    .with_tracer(GethDebugBuiltInTracerType::CallTracer.into()),
            )
            .with_state_overrides(overrides.clone());
        let trace = api.debug_trace_call(call(to), None, options).await.unwrap();
        assert_eq!(trace.try_into_call_frame().unwrap().output.unwrap_or_default(), expected);
    }

    // ecrecover charges 3,000 gas at its new address.
    let request = WithOtherFields::new(TransactionRequest::default().to(destination));
    let moved = account_override(ecrecover, None, Some(destination));
    assert_eq!(provider.estimate_gas(request).overrides(moved).await.unwrap(), 24_000);
    let request = WithOtherFields::new(TransactionRequest::default().to(identity));
    let reverts = account_override(identity, Some(bytes!("5f5ffd")), None);
    let error = provider.estimate_gas(request).overrides(reverts).await.unwrap_err();
    assert!(error.to_string().contains("execution reverted"), "{error}");

    // Two precompiles can move to the same destination, which serves the higher source.
    let mut both = account_override(ecrecover, None, Some(destination));
    both.extend(account_override(identity, None, Some(destination)));
    assert_eq!(provider.call(call(destination)).overrides(both).await.unwrap(), bytes!("1234"));

    // Only a precompile can move, and not to an address with its own override.
    let mut overridden = account_override(destination, Some(bytes!("00")), None);
    overridden.extend(account_override(identity, None, Some(destination)));
    for (overrides, message) in [
        (
            account_override(destination, None, Some(identity)),
            format!("account {destination} is not a precompile"),
        ),
        (overridden, format!("account {destination} is already overridden")),
    ] {
        let error = provider.call(call(identity)).overrides(overrides).await.unwrap_err();
        let error = error.as_error_resp().unwrap();
        assert_eq!(error.code, -32000);
        assert_eq!(error.message, message);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn can_call_many() {
    let (_api, handle) = spawn(NodeConfig::test()).await;
    let wallet = handle.dev_wallets().next().unwrap();
    let signer: EthereumWallet = wallet.clone().into();
    let from = wallet.address();

    let provider = http_provider_with_signer(&handle.http_endpoint(), signer);

    let simple_storage_contract =
        SimpleStorage::deploy(&provider, "initial".to_string()).await.unwrap();

    let set_value = simple_storage_contract.setValue("updated".to_string());
    let get_value = simple_storage_contract.getValue();
    let transactions = vec![
        WithOtherFields::new(
            TransactionRequest::default()
                .with_from(from)
                .with_to(*simple_storage_contract.address())
                .with_input(set_value.calldata().clone()),
        ),
        WithOtherFields::new(
            TransactionRequest::default()
                .with_from(from)
                .with_to(*simple_storage_contract.address())
                .with_input(get_value.calldata().clone()),
        ),
    ];

    let response: Vec<Vec<EthCallResponse>> = provider
        .client()
        .request(
            "eth_callMany",
            (vec![
                Bundle { transactions, block_override: None },
                Bundle { transactions: Vec::new(), block_override: None },
            ],),
        )
        .await
        .unwrap();

    assert_eq!(response.len(), 2);
    assert_eq!(response[0].len(), 2);
    assert!(response[1].is_empty());
    assert_eq!(response[0][0].error, None);
    let output = response[0][1].clone().ensure_ok().unwrap();
    let value = SimpleStorage::getValueCall::abi_decode_returns(&output).unwrap();
    assert_eq!(value, "updated");
}

#[tokio::test(flavor = "multi_thread")]
async fn call_many_at_transaction_index() {
    let (api, handle) = spawn(NodeConfig::test()).await;
    let wallet = handle.dev_wallets().next().unwrap();
    let provider = http_provider_with_signer(&handle.http_endpoint(), wallet.into());

    let storage = SimpleStorage::deploy(&provider, "initial".to_string()).await.unwrap();

    api.anvil_set_auto_mine(false).await.unwrap();
    let first = storage.setValue("first".to_string()).send().await.unwrap();
    let second = storage.setValue("second".to_string()).send().await.unwrap();
    api.mine_one().await.unwrap();
    let block = first.get_receipt().await.unwrap().block_number.unwrap();
    assert_eq!(second.get_receipt().await.unwrap().block_number, Some(block));

    let get_value = WithOtherFields::new(
        TransactionRequest::default()
            .with_to(*storage.address())
            .with_input(storage.getValue().calldata().clone()),
    );
    // An index past the last transaction is the state of the whole block.
    for (index, expected) in ["initial", "first", "second", "second"].into_iter().enumerate() {
        let response: Vec<Vec<EthCallResponse>> = provider
            .client()
            .request(
                "eth_callMany",
                (
                    vec![Bundle { transactions: vec![get_value.clone()], block_override: None }],
                    StateContext {
                        block_number: Some(block.into()),
                        transaction_index: Some(TransactionIndex::Index(index)),
                    },
                ),
            )
            .await
            .unwrap();
        let output = response[0][0].clone().ensure_ok().unwrap();
        assert_eq!(SimpleStorage::getValueCall::abi_decode_returns(&output).unwrap(), expected);
    }

    // Calls at a transaction index keep the chain ID the block executed with, also at an index
    // that covers the whole block.
    api.anvil_set_chain_id(999).await.unwrap();
    // CHAINID PUSH0 MSTORE PUSH1 0x20 PUSH0 RETURN
    let chain_id =
        WithOtherFields::new(TransactionRequest::default().with_input(bytes!("0x465f5260205ff3")));
    for index in [1, 2] {
        let response: Vec<Vec<EthCallResponse>> = provider
            .client()
            .request(
                "eth_callMany",
                (
                    vec![Bundle { transactions: vec![chain_id.clone()], block_override: None }],
                    StateContext {
                        block_number: Some(block.into()),
                        transaction_index: Some(TransactionIndex::Index(index)),
                    },
                ),
            )
            .await
            .unwrap();
        let output = response[0][0].clone().ensure_ok().unwrap();
        assert_eq!(U256::from_be_slice(&output), U256::from(CHAIN_ID));
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn call_many_progresses_block_context() {
    let (api, handle) = spawn(NodeConfig::test()).await;
    let provider = handle.http_provider();
    let probe = Address::repeat_byte(0x42);
    // Return NUMBER followed by TIMESTAMP.
    api.anvil_set_code(probe, bytes!("435f524260205260405ff3")).await.unwrap();

    let request = || {
        WithOtherFields::new(TransactionRequest::default().with_to(probe).with_gas_limit(100_000))
    };
    let bundles = vec![
        Bundle {
            transactions: vec![request()],
            block_override: Some(BlockOverrides {
                number: Some(U256::from(99)),
                time: Some(1_234),
                ..Default::default()
            }),
        },
        Bundle { transactions: Vec::new(), block_override: None },
        Bundle { transactions: vec![request()], block_override: None },
    ];

    let response: Vec<Vec<EthCallResponse>> =
        provider.client().request("eth_callMany", (bundles,)).await.unwrap();
    let first = response[0][0].clone().ensure_ok().unwrap();
    let third = response[2][0].clone().ensure_ok().unwrap();

    assert_eq!(U256::from_be_slice(&first[..32]), U256::from(99));
    assert_eq!(U256::from_be_slice(&first[32..]), U256::from(1_234));
    assert_eq!(U256::from_be_slice(&third[..32]), U256::from(101));
    assert_eq!(U256::from_be_slice(&third[32..]), U256::from(1_236));
}

#[tokio::test(flavor = "multi_thread")]
async fn can_call_bundle() {
    let (api, handle) = spawn(NodeConfig::test()).await;
    let provider = handle.http_provider();
    let wallets = handle.dev_wallets().collect::<Vec<_>>();
    let sender = wallets[1].address();
    let coinbase = wallets[2].address();
    let initial_coinbase_balance = provider.get_balance(coinbase).await.unwrap();
    let fees = provider.estimate_eip1559_fees().await.unwrap();
    let base_fee = api.base_fee().unwrap().unwrap().to::<u64>();

    let mut raw_transactions = Vec::new();
    let mut transaction_hashes = Vec::new();
    let mut expected_gas_fees = U256::ZERO;
    for (nonce, value) in [(0, 1), (1, 2)] {
        let mut tx = TxEip1559 {
            chain_id: CHAIN_ID,
            nonce,
            // Ethereum charges consumption even when the signed allowance is larger.
            gas_limit: 100_000,
            max_fee_per_gas: fees.max_fee_per_gas,
            max_priority_fee_per_gas: fees.max_priority_fee_per_gas,
            to: coinbase.into(),
            value: U256::from(value),
            ..Default::default()
        };
        let signature = wallets[1].sign_transaction_sync(&mut tx).unwrap();
        let tx = tx.into_signed(signature);
        let gas_price = tx.effective_tip_per_gas(base_fee).unwrap();
        expected_gas_fees += U256::from(gas_price) * U256::from(21_000);
        transaction_hashes.push(*tx.hash());

        let mut encoded = Vec::new();
        tx.eip2718_encode(&mut encoded);
        raw_transactions.push(encoded.into());
    }

    let response: EthCallBundleResponse = provider
        .client()
        .request(
            "eth_callBundle",
            (EthCallBundle {
                txs: raw_transactions.clone(),
                block_number: 1,
                state_block_number: BlockNumberOrTag::Latest,
                coinbase: Some(coinbase),
                ..Default::default()
            },),
        )
        .await
        .unwrap();

    let mut expected_bundle_hash = Keccak256::new();
    for hash in transaction_hashes {
        expected_bundle_hash.update(hash);
    }
    assert_eq!(response.bundle_hash, expected_bundle_hash.finalize());
    assert_eq!(response.state_block_number, 0);
    assert_eq!(response.total_gas_used, 42_000);
    assert_eq!(response.gas_fees, expected_gas_fees);
    assert_eq!(response.eth_sent_to_coinbase, U256::from(3));
    assert_eq!(response.coinbase_diff, expected_gas_fees + U256::from(3));
    assert_eq!(
        response.bundle_gas_price,
        response.coinbase_diff / U256::from(response.total_gas_used)
    );
    assert_eq!(response.results.len(), 2);
    assert_eq!(response.results[0].from_address, sender);
    assert_eq!(response.results[0].to_address, Some(coinbase));
    assert_eq!(response.results[0].eth_sent_to_coinbase, U256::ONE);
    assert_eq!(response.results[1].eth_sent_to_coinbase, U256::from(2));
    for result in &response.results {
        assert_eq!(result.gas_used, 21_000);
        assert_eq!(result.gas_fees, result.gas_price * U256::from(result.gas_used));
    }
    assert!(response.results.iter().all(|result| result.revert.is_none()));

    assert_eq!(provider.get_balance(coinbase).await.unwrap(), initial_coinbase_balance);

    let empty_bundle: Result<EthCallBundleResponse, _> = provider
        .client()
        .request(
            "eth_callBundle",
            (EthCallBundle {
                block_number: 1,
                state_block_number: BlockNumberOrTag::Latest,
                ..Default::default()
            },),
        )
        .await;
    assert!(empty_bundle.unwrap_err().to_string().contains("bundle missing txs"));

    let zero_block: Result<EthCallBundleResponse, _> = provider
        .client()
        .request(
            "eth_callBundle",
            (EthCallBundle {
                txs: vec![raw_transactions[0].clone()],
                state_block_number: BlockNumberOrTag::Latest,
                ..Default::default()
            },),
        )
        .await;
    assert!(zero_block.unwrap_err().to_string().contains("bundle missing blockNumber"));
}

#[tokio::test(flavor = "multi_thread")]
async fn call_bundle_uses_next_block_base_fee() {
    let (api, handle) = spawn(
        NodeConfig::test()
            .with_base_fee(Some(1_000))
            .with_gas_limit(Some(84_000))
            .with_no_mining(true),
    )
    .await;
    let wallet = handle.dev_wallets().next().unwrap();
    let bundle = |max_fee_per_gas| {
        let mut tx = TxEip1559 {
            chain_id: CHAIN_ID,
            gas_limit: 21_000,
            max_fee_per_gas,
            max_priority_fee_per_gas: 100,
            to: wallet.address().into(),
            ..Default::default()
        };
        let signature = wallet.sign_transaction_sync(&mut tx).unwrap();
        EthCallBundle::from_2718([tx.into_signed(signature)]).with_block_number(2)
    };

    // Empty block 1 lowers the base fee from 1,000 to 875, leaving a tip of 25.
    api.mine_one().await.unwrap();
    let result = api.call_bundle(bundle(900)).await.unwrap();
    assert_eq!(result.gas_fees, U256::from(25 * 21_000));

    // A different target height still builds on the same state block.
    assert_eq!(api.call_bundle(bundle(900).with_block_number(3)).await.unwrap(), result);

    // A configured next fee takes precedence over the normal decrease.
    api.anvil_set_next_block_base_fee_per_gas(U256::from(1_100)).await.unwrap();
    assert!(matches!(
        api.call_bundle(bundle(1_050)).await,
        Err(BlockchainError::InvalidTransaction(InvalidTransactionError::FeeCapTooLow))
    ));
    assert_eq!(api.call_bundle(bundle(900).with_base_fee(875)).await.unwrap(), result);

    // Pending block 2 uses 21,000 of 84,000 gas, lowering its child's fee from 1,100 to 1,032.
    let sender = handle.dev_accounts().nth(1).unwrap();
    let tx = TransactionRequest::default().from(sender).to(wallet.address()).gas_limit(21_000);
    api.send_transaction(WithOtherFields::new(tx)).await.unwrap();
    let pending =
        bundle(1_050).with_block_number(3).with_state_block_number(BlockNumberOrTag::Pending);
    let response = api.call_bundle(pending.clone()).await.unwrap();
    assert_eq!(response.state_block_number, 2);
    assert_eq!(response.gas_fees, U256::from(18 * 21_000));
    let overridden = api.call_bundle(pending.with_base_fee(1_000)).await.unwrap();
    assert_eq!(overridden.gas_fees, U256::from(50 * 21_000));

    // Replay block 2 after the head has moved past it.
    api.anvil_mine(Some(U256::from(2)), None).await.unwrap();
    let replay = api.call_bundle(bundle(1_125).with_state_block_number(1)).await.unwrap();
    assert_eq!(replay.gas_fees, U256::from(25 * 21_000));
}

#[tokio::test(flavor = "multi_thread")]
async fn can_mine_while_mining() {
    let (api, _) = spawn(NodeConfig::test()).await;

    let total_blocks = 200;

    let block_number =
        api.block_by_number(BlockNumberOrTag::Latest).await.unwrap().unwrap().header.number;
    assert_eq!(block_number, 0);

    let block = api.block_by_number(BlockNumberOrTag::Number(block_number)).await.unwrap().unwrap();
    assert_eq!(block.header.number, 0);

    let result = join!(
        api.anvil_mine(Some(U256::from(total_blocks / 2)), None),
        api.anvil_mine(Some(U256::from(total_blocks / 2)), None)
    );
    result.0.unwrap();
    result.1.unwrap();
    tokio::time::sleep(Duration::from_millis(100)).await;

    let block_number =
        api.block_by_number(BlockNumberOrTag::Latest).await.unwrap().unwrap().header.number;
    assert_eq!(block_number, total_blocks);

    let block = api.block_by_number(BlockNumberOrTag::Number(block_number)).await.unwrap().unwrap();
    assert_eq!(block.header.number, total_blocks);
}

#[tokio::test(flavor = "multi_thread")]
async fn can_send_raw_tx_sync() {
    let node_config = NodeConfig::test().with_hardfork(Some(EthereumHardfork::Prague.into()));
    let (api, handle) = spawn(node_config).await;
    let provider = http_provider(&handle.http_endpoint());

    let wallets = handle.dev_wallets().collect::<Vec<_>>();
    let eip1559_est = provider.estimate_eip1559_fees().await.unwrap();

    let from = wallets[0].address();
    let mut tx = TxEip1559 {
        max_fee_per_gas: eip1559_est.max_fee_per_gas,
        max_priority_fee_per_gas: eip1559_est.max_priority_fee_per_gas,
        gas_limit: 100000,
        chain_id: 31337,
        to: alloy_primitives::TxKind::Call(from),
        input: bytes!("11112222"),
        ..Default::default()
    };
    let signature = wallets[1].sign_transaction_sync(&mut tx).unwrap();

    let tx = tx.into_signed(signature);
    let mut encoded = Vec::new();
    tx.eip2718_encode(&mut encoded);

    let trailing = [encoded.as_slice(), &[0xff]].concat();
    let err = api.send_raw_transaction(trailing.into()).await.unwrap_err();
    assert!(matches!(err, anvil::eth::error::BlockchainError::FailedToDecodeSignedTransaction));

    let receipt = api.send_raw_transaction_sync(encoded.into(), None).await.unwrap();
    assert_eq!(receipt.from(), wallets[1].address());
    assert_eq!(receipt.to(), tx.to());
}

#[tokio::test(flavor = "multi_thread")]
async fn can_parse_raw_tx_sync_timeout() {
    let (_api, handle) = spawn(NodeConfig::test()).await;
    let provider = handle.http_provider();

    let one_arg: Result<serde_json::Value, _> = provider
        .client()
        .request("eth_sendRawTransactionSync", (alloy_primitives::Bytes::default(),))
        .await;
    assert!(one_arg.unwrap_err().to_string().contains("Empty transaction data"));

    let null_timeout: Result<serde_json::Value, _> = provider
        .client()
        .request(
            "eth_sendRawTransactionSync",
            (alloy_primitives::Bytes::default(), Option::<u64>::None),
        )
        .await;
    assert!(null_timeout.unwrap_err().to_string().contains("Empty transaction data"));

    let timeout: Result<serde_json::Value, _> = provider
        .client()
        .request("eth_sendRawTransactionSync", (alloy_primitives::Bytes::default(), 1u64))
        .await;
    assert!(timeout.unwrap_err().to_string().contains("Empty transaction data"));
}

#[tokio::test(flavor = "multi_thread")]
async fn raw_tx_sync_timeout_returns_transaction_hash() {
    let (_api, handle) = spawn(NodeConfig::test().with_no_mining(true)).await;
    let provider = http_provider(&handle.http_endpoint());

    let wallets = handle.dev_wallets().collect::<Vec<_>>();
    let eip1559_est = provider.estimate_eip1559_fees().await.unwrap();
    let mut tx = TxEip1559 {
        max_fee_per_gas: eip1559_est.max_fee_per_gas,
        max_priority_fee_per_gas: eip1559_est.max_priority_fee_per_gas,
        gas_limit: 100000,
        chain_id: 31337,
        to: alloy_primitives::TxKind::Call(wallets[0].address()),
        ..Default::default()
    };
    let signature = wallets[1].sign_transaction_sync(&mut tx).unwrap();
    let tx = tx.into_signed(signature);
    let expected_hash = *tx.hash();
    let mut encoded = Vec::new();
    tx.eip2718_encode(&mut encoded);

    let response: Result<serde_json::Value, _> = provider
        .client()
        .request("eth_sendRawTransactionSync", (alloy_primitives::Bytes::from(encoded), 1u64))
        .await;
    let error = response.unwrap_err();
    assert_eq!(error.tx_hash_data(), Some(expected_hash));
    let error = error.as_error_resp().unwrap();
    assert_eq!(error.code, 4);
    assert_eq!(error.message, "Transaction confirmation timeout");
}

#[tokio::test(flavor = "multi_thread")]
async fn can_send_raw_transaction_conditional() {
    let node_config = NodeConfig::test().with_hardfork(Some(EthereumHardfork::Prague.into()));
    let (_api, handle) = spawn(node_config).await;
    let provider = http_provider(&handle.http_endpoint());

    let wallets = handle.dev_wallets().collect::<Vec<_>>();
    let eip1559_est = provider.estimate_eip1559_fees().await.unwrap();

    let from = wallets[0].address();
    let mut tx = TxEip1559 {
        max_fee_per_gas: eip1559_est.max_fee_per_gas,
        max_priority_fee_per_gas: eip1559_est.max_priority_fee_per_gas,
        gas_limit: 100000,
        chain_id: 31337,
        to: alloy_primitives::TxKind::Call(from),
        input: bytes!("11112222"),
        ..Default::default()
    };
    let signature = wallets[1].sign_transaction_sync(&mut tx).unwrap();

    let tx = tx.into_signed(signature);
    let mut encoded = Vec::new();
    tx.eip2718_encode(&mut encoded);

    let tx_hash = provider
        .raw_request(
            "eth_sendRawTransactionConditional".into(),
            (
                alloy_primitives::Bytes::from(encoded),
                TransactionConditional { block_number_min: Some(0), ..Default::default() },
            ),
        )
        .await
        .unwrap();

    let tx_hash = provider
        .watch_pending_transaction(PendingTransactionConfig::new(tx_hash))
        .await
        .unwrap()
        .await
        .unwrap();

    let receipt = provider.get_transaction_receipt(tx_hash).await.unwrap().unwrap();
    assert_eq!(receipt.from(), wallets[1].address());
    assert_eq!(receipt.to(), tx.to());
}

#[tokio::test(flavor = "multi_thread")]
async fn ignores_raw_transaction_conditional_prestate() {
    let (_api, handle) = spawn(NodeConfig::test()).await;
    let provider = handle.http_provider();

    let result: std::result::Result<serde_json::Value, _> = provider
        .raw_request(
            "eth_sendRawTransactionConditional".into(),
            (
                alloy_primitives::Bytes::default(),
                TransactionConditional { block_number_min: Some(u64::MAX), ..Default::default() },
            ),
        )
        .await;

    let err = result.unwrap_err().to_string();
    assert!(err.contains("Empty transaction data"), "{err}");
}

#[tokio::test(flavor = "multi_thread")]
async fn enforces_raw_transaction_conditional() {
    let (api, handle) = spawn(NodeConfig::test()).await;
    let provider = handle.http_provider();
    api.anvil_set_auto_mine(false).await.unwrap();

    let wallet = handle.dev_wallets().next().unwrap();
    let fees = provider.estimate_eip1559_fees().await.unwrap();
    let sign = || {
        let mut tx = TxEip1559 {
            chain_id: CHAIN_ID,
            gas_limit: 21_000,
            max_fee_per_gas: fees.max_fee_per_gas,
            max_priority_fee_per_gas: fees.max_priority_fee_per_gas,
            to: alloy_primitives::TxKind::Call(Address::ZERO),
            ..Default::default()
        };
        let signature = wallet.sign_transaction_sync(&mut tx).unwrap();
        let mut encoded = Vec::new();
        tx.into_signed(signature).eip2718_encode(&mut encoded);
        Bytes::from(encoded)
    };
    let slot_is_one = TransactionConditional {
        known_accounts: AddressHashMap::from_iter([(
            Address::repeat_byte(0x42),
            AccountStorage::Slots(HashMap::from_iter([(U256::ZERO, B256::from(U256::ONE))])),
        )]),
        ..Default::default()
    };
    let send = |tx, condition| {
        provider.raw_request::<_, B256>("eth_sendRawTransactionConditional".into(), (tx, condition))
    };

    // A condition that doesn't hold against the latest block or state is rejected.
    for condition in
        [slot_is_one, TransactionConditional { block_number_min: Some(1), ..Default::default() }]
    {
        let err = send(sign(), condition).await.unwrap_err();
        assert_eq!(err.as_error_resp().unwrap().code, -32003, "{err}");
    }

    // A transaction whose `blockNumberMax` has passed is dropped.
    let condition = TransactionConditional { block_number_max: Some(0), ..Default::default() };
    let tx_hash = send(sign(), condition).await.unwrap();
    api.evm_mine(None).await.unwrap();
    assert!(provider.get_transaction_by_hash(tx_hash).await.unwrap().is_none());
}

#[tokio::test(flavor = "multi_thread")]
async fn drops_raw_transaction_conditional_with_changed_known_accounts() {
    let (api, handle) = spawn(NodeConfig::test()).await;
    let provider = handle.http_provider();
    api.anvil_set_auto_mine(false).await.unwrap();

    // Sets its storage slot 0 to 1 when called.
    let contract = Address::repeat_byte(0x42);
    api.anvil_set_code(contract, bytes!("600160005500")).await.unwrap();

    let wallets = handle.dev_wallets().collect::<Vec<_>>();
    let fees = provider.estimate_eip1559_fees().await.unwrap();
    let sign = |index: usize| {
        let mut tx = TxEip1559 {
            chain_id: CHAIN_ID,
            gas_limit: 100_000,
            max_fee_per_gas: fees.max_fee_per_gas,
            max_priority_fee_per_gas: fees.max_priority_fee_per_gas,
            to: alloy_primitives::TxKind::Call(contract),
            ..Default::default()
        };
        let signature = wallets[index].sign_transaction_sync(&mut tx).unwrap();
        let mut encoded = Vec::new();
        tx.into_signed(signature).eip2718_encode(&mut encoded);
        Bytes::from(encoded)
    };

    // The write runs first in the block, so the condition holds when sent but not at inclusion.
    let write_hash = *provider.send_raw_transaction(&sign(0)).await.unwrap().tx_hash();
    let condition = TransactionConditional {
        known_accounts: AddressHashMap::from_iter([(
            contract,
            AccountStorage::Slots(HashMap::from_iter([(U256::ZERO, B256::ZERO)])),
        )]),
        ..Default::default()
    };
    let conditional_hash = provider
        .raw_request::<_, B256>("eth_sendRawTransactionConditional".into(), (sign(1), condition))
        .await
        .unwrap();
    api.anvil_set_auto_mine(true).await.unwrap();

    // Automine mines the write without producing empty blocks to retry the conditional.
    tokio::time::sleep(Duration::from_secs(3)).await;
    assert_eq!(provider.get_block_number().await.unwrap(), 1);
    assert!(provider.get_transaction_receipt(write_hash).await.unwrap().is_some());
    assert!(provider.get_transaction_by_hash(conditional_hash).await.unwrap().is_none());
}

#[tokio::test(flavor = "multi_thread")]
async fn can_send_tx_sync() {
    let node_config = NodeConfig::test().with_hardfork(Some(EthereumHardfork::Prague.into()));
    let (api, handle) = spawn(node_config).await;

    let wallets = handle.dev_wallets().collect::<Vec<_>>();
    let logger_bytecode = bytes!("66365f5f37365fa05f5260076019f3");

    let from = wallets[0].address();
    let tx = TransactionRequest::default()
        .with_from(from)
        .into_create()
        .with_nonce(0)
        .with_input(logger_bytecode);

    let receipt = api.send_transaction_sync(WithOtherFields::new(tx)).await.unwrap();
    assert_eq!(receipt.from(), wallets[0].address());
}

// A fork resolves code it has not loaded yet through the upstream's `debug_codeByHash`.
#[tokio::test(flavor = "multi_thread")]
async fn can_get_code_by_hash_from_fork() {
    let (origin_api, origin) = spawn(NodeConfig::test()).await;
    let code = Bytes::from(B256::random());
    let code_hash = keccak256(&code);
    origin_api.anvil_set_code(Address::random(), code.clone()).await.unwrap();
    assert_eq!(origin_api.debug_code_by_hash(code_hash, None).await.unwrap(), Some(code.clone()));

    let (api, _) = spawn(NodeConfig::test().with_eth_rpc_url(Some(origin.http_endpoint()))).await;
    assert_eq!(api.debug_code_by_hash(code_hash, None).await.unwrap(), Some(code));
}

#[tokio::test(flavor = "multi_thread")]
async fn unknown_code_by_hash_is_none() {
    let (api, _) = spawn(NodeConfig::test()).await;
    assert_eq!(api.debug_code_by_hash(B256::random(), None).await.unwrap(), None);
}

#[tokio::test(flavor = "multi_thread")]
async fn can_debug_get_modified_accounts_by_number() {
    let (_api, handle) = spawn(NodeConfig::test()).await;
    let provider = handle.http_provider();

    let response: serde_json::Value = provider
        .raw_request("debug_getModifiedAccountsByNumber".into(), (0u64, 1u64))
        .await
        .unwrap();
    assert_eq!(response, serde_json::Value::Null);
}

#[tokio::test(flavor = "multi_thread")]
async fn can_debug_free_os_memory() {
    let (_api, handle) = spawn(NodeConfig::test()).await;
    let provider = handle.http_provider();

    let response: serde_json::Value =
        provider.raw_request("debug_freeOSMemory".into(), ()).await.unwrap();
    assert_eq!(response, serde_json::Value::Null);
}

#[tokio::test(flavor = "multi_thread")]
async fn test_fill_transaction_fills_missing_fields() {
    let (api, handle) = spawn(NodeConfig::test()).await;
    let from = handle.dev_wallets().next().unwrap().address();
    let fill = async |tx_req: TransactionRequest| {
        api.fill_transaction(WithOtherFields::new(
            tx_req.with_from(from).with_to(Address::random()),
        ))
        .await
        .unwrap()
        .tx
    };

    let filled = fill(TransactionRequest::default().with_gas_limit(21_000)).await;
    assert_eq!(filled.chain_id(), Some(CHAIN_ID), "chain id");

    let provided_nonce = 100u64;
    let provided_gas_limit = 50_000u64;
    let filled = fill(
        TransactionRequest::default()
            .with_value(U256::from(1000))
            .with_nonce(provided_nonce)
            .with_gas_limit(provided_gas_limit),
    )
    .await;
    assert_eq!(filled.nonce(), provided_nonce, "provided fields");
    assert_eq!(filled.gas_limit(), provided_gas_limit, "provided fields");

    let filled = fill(TransactionRequest::default()).await;
    assert!(filled.is_eip1559(), "all missing fields");
    assert!(filled.gas_limit() > 0, "all missing fields");
    assert!(filled.max_fee_per_gas() > 0, "all missing fields");
    assert!(filled.max_priority_fee_per_gas().is_some(), "all missing fields");

    let tx_req = TransactionRequest { transaction_type: Some(2), ..Default::default() };
    assert!(
        fill(tx_req).await.max_fee_per_blob_gas().is_none(),
        "max_fee_per_blob_gas should not be set for non-blob tx"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn test_fill_transaction_fills_nonce() {
    let (api, handle) = spawn(NodeConfig::test()).await;

    let accounts: Vec<_> = handle.dev_wallets().collect();
    let signer: EthereumWallet = accounts[0].clone().into();
    let from = accounts[0].address();
    let to = accounts[1].address();

    let provider = http_provider_with_signer(&handle.http_endpoint(), signer);

    // Send a transaction to increment nonce
    let tx = TransactionRequest::default().with_from(from).with_to(to).with_value(U256::from(100));
    let tx = WithOtherFields::new(tx);
    provider.send_transaction(tx).await.unwrap().get_receipt().await.unwrap();

    // Now the account should have nonce 1
    let tx_req = TransactionRequest::default()
        .with_from(from)
        .with_to(to)
        .with_value(U256::from(1000))
        .with_gas_limit(21_000);

    let filled = api.fill_transaction(WithOtherFields::new(tx_req)).await.unwrap();

    assert_eq!(filled.tx.nonce(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn test_fill_transaction_eip4844_blob_fee() {
    let node_config = NodeConfig::test().with_hardfork(Some(EthereumHardfork::Cancun.into()));
    let (api, handle) = spawn(node_config).await;
    let wallet = handle.dev_wallets().next().unwrap();
    let from = wallet.address();

    // EIP-4844 blob transaction with sidecar but no blob fee
    let mut tx_req = TransactionRequest::default().with_from(from).with_to(Address::random());
    tx_req.sidecar = Some(zero_blob_sidecar(1).into());
    tx_req.transaction_type = Some(3); // EIP-4844

    let filled = api.fill_transaction(WithOtherFields::new(tx_req)).await.unwrap();

    // Blob transaction should have max_fee_per_blob_gas filled
    assert!(
        filled.tx.max_fee_per_blob_gas().is_some(),
        "max_fee_per_blob_gas should be filled for blob tx"
    );
    assert!(filled.tx.blob_versioned_hashes().is_some(), "blob_versioned_hashes should be present");
}

#[tokio::test(flavor = "multi_thread")]
async fn test_fill_transaction_eip4844_preserves_blob_fee() {
    let node_config = NodeConfig::test().with_hardfork(Some(EthereumHardfork::Cancun.into()));
    let (api, handle) = spawn(node_config).await;
    let wallet = handle.dev_wallets().next().unwrap();
    let from = wallet.address();

    let provided_blob_fee = 5_000_000u128;

    // EIP-4844 blob transaction with blob fee already set
    let mut tx_req = TransactionRequest::default()
        .with_from(from)
        .with_to(Address::random())
        .with_max_fee_per_blob_gas(provided_blob_fee);
    tx_req.sidecar = Some(zero_blob_sidecar(1).into());
    tx_req.transaction_type = Some(3); // EIP-4844

    let filled = api.fill_transaction(WithOtherFields::new(tx_req)).await.unwrap();

    // Should preserve the provided blob fee
    assert_eq!(
        filled.tx.max_fee_per_blob_gas(),
        Some(provided_blob_fee),
        "should preserve provided max_fee_per_blob_gas"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn test_fill_transaction_reverts_on_gas_estimation_failure() {
    let (api, handle) = spawn(NodeConfig::test()).await;

    let accounts: Vec<_> = handle.dev_wallets().collect();
    let signer: EthereumWallet = accounts[0].clone().into();
    let from = accounts[0].address();

    let provider = http_provider_with_signer(&handle.http_endpoint(), signer);

    // Deploy VendingMachine contract
    let contract = VendingMachine::deploy(&provider).await.unwrap();
    let contract_address = *contract.address();

    // Call buy function with insufficient ether
    let tx_req = TransactionRequest::default()
        .with_from(from)
        .with_to(contract_address)
        .with_input(VendingMachine::buyCall { amount: U256::from(10) }.abi_encode());

    // fill_transaction should fail because gas estimation fails due to revert
    let result = api.fill_transaction(WithOtherFields::new(tx_req)).await;

    assert!(result.is_err(), "fill_transaction should return an error when gas estimation fails");
    let error_message = result.unwrap_err().to_string();
    assert!(
        error_message.contains("execution reverted"),
        "Error should indicate a revert, got: {error_message}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn test_send_transaction_uses_valid_fallback_gas_on_osaka() {
    let (api, handle) = spawn(
        NodeConfig::test()
            .with_hardfork(Some(EthereumHardfork::Osaka.into()))
            .enable_tx_gas_limit(true),
    )
    .await;

    let accounts: Vec<_> = handle.dev_wallets().collect();
    let signer: EthereumWallet = accounts[0].clone().into();
    let from = accounts[0].address();

    let provider = http_provider_with_signer(&handle.http_endpoint(), signer);

    // Deploy VendingMachine contract.
    let contract = VendingMachine::deploy(&provider).await.unwrap();
    let contract_address = *contract.address();

    // Call buy with insufficient ether and without gas limit.
    let tx_req = TransactionRequest::default()
        .with_from(from)
        .with_to(contract_address)
        .with_input(VendingMachine::buyCall { amount: U256::from(10) }.abi_encode());

    let receipt = api.send_transaction_sync(WithOtherFields::new(tx_req)).await.unwrap();
    assert!(!receipt.status(), "transaction should preserve send-path revert semantics");
}

#[tokio::test(flavor = "multi_thread")]
async fn can_get_execution_witness() {
    let (api, handle) = spawn(NodeConfig::test()).await;

    let accounts: Vec<_> = handle.dev_wallets().collect();
    let signer: EthereumWallet = accounts[0].clone().into();
    let from = accounts[0].address();
    let to = accounts[1].address();

    let provider = http_provider_with_signer(&handle.http_endpoint(), signer);

    // Deploy a contract so the witness contains code and storage.
    let contract = SimpleStorage::deploy(&provider, "initial".to_string()).await.unwrap();
    let receipt = contract
        .setValue("updated".to_string())
        .from(from)
        .send()
        .await
        .unwrap()
        .get_receipt()
        .await
        .unwrap();
    let number = receipt.block_number.unwrap();

    // No witness exists for the genesis block since it has no parent state.
    api.debug_execution_witness(BlockNumberOrTag::Number(0)).await.unwrap_err();

    let witness: ExecutionWitness = provider
        .client()
        .request("debug_executionWitness", (BlockNumberOrTag::Number(number),))
        .await
        .unwrap();

    // The witness contains the full parent state trie, so the parent state root must be among the
    // collected nodes.
    let parent = provider.get_block(BlockId::number(number - 1)).await.unwrap().unwrap();
    assert!(witness.state.iter().any(|node| keccak256(node) == parent.header.state_root));

    // Preimages of the touched account addresses and the deployed code are included.
    assert!(witness.keys.iter().any(|key| key.as_ref() == from.as_slice()));
    assert!(witness.keys.iter().any(|key| key.as_ref() == to.as_slice()));
    assert!(witness.keys.iter().any(|key| key.len() == 32));
    assert!(!witness.codes.is_empty());

    // Ancestor headers start at the parent block.
    assert_eq!(witness.headers.len(), number as usize);
    assert_eq!(keccak256(&witness.headers[0]), parent.header.hash);

    let tx = TransactionRequest::default().with_from(from).with_to(to).with_value(U256::ONE);
    provider.send_transaction(WithOtherFields::new(tx)).await.unwrap().get_receipt().await.unwrap();

    // Witnesses for older blocks are served from the state history.
    let historical: ExecutionWitness = provider
        .client()
        .request("debug_executionWitness", (BlockNumberOrTag::Number(number),))
        .await
        .unwrap();
    assert_eq!(historical, witness);
}

const GATE_PRECOMPILE: Address = Address::repeat_byte(0x42);

/// Precompile that signals when an EVM enters it and blocks until the test releases it.
#[derive(Debug)]
struct GatePrecompile {
    entered: Arc<Notify>,
    release: Arc<Mutex<mpsc::Receiver<()>>>,
}

impl PrecompileFactory for GatePrecompile {
    fn precompiles(&self) -> Vec<(Address, PrecompileId, DynPrecompile)> {
        let entered = Arc::clone(&self.entered);
        let release = Arc::clone(&self.release);
        let precompile = Arc::new(move |_input: PrecompileInput<'_>, _gas: &mut GasTracker| {
            entered.notify_one();
            let _ = release.lock().unwrap().recv();
            Ok(PrecompileOutput::new(Bytes::new()))
        });
        vec![(GATE_PRECOMPILE, PrecompileId::custom("gate"), precompile)]
    }
}

// A long call must not hold up requests on other connections while it runs.
#[test]
fn long_call_does_not_block_other_requests() {
    let call = TransactionRequest::default().with_to(GATE_PRECOMPILE);
    let mut tx = TxEip1559 {
        chain_id: CHAIN_ID,
        gas_limit: 21_000,
        max_fee_per_gas: 20_000_000_000,
        to: GATE_PRECOMPILE.into(),
        ..Default::default()
    };
    let signature = NodeConfig::test().signer_accounts[0].sign_transaction_sync(&mut tx).unwrap();
    let mut raw_tx = Vec::new();
    tx.into_signed(signature).eip2718_encode(&mut raw_tx);
    let requests = [
        ("eth_call", json!([call, "latest"])),
        ("eth_createAccessList", json!([call, "latest"])),
        ("debug_traceCall", json!([call, "latest"])),
        ("trace_call", json!([call, ["trace"], "latest"])),
        ("trace_callMany", json!([[[call, ["trace"]]], "latest"])),
        ("trace_rawTransaction", json!([Bytes::from(raw_tx), ["trace"], "latest"])),
    ];
    let rt = tokio::runtime::Runtime::new().unwrap();

    for (method, params) in requests {
        let entered = Arc::new(Notify::new());
        let (release, release_rx) = mpsc::channel::<()>();
        let gate = GatePrecompile {
            entered: Arc::clone(&entered),
            release: Arc::new(Mutex::new(release_rx)),
        };
        // With a single worker, a call that runs on it stalls the node's I/O until it returns.
        let node_rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .unwrap();
        let (_api, handle) =
            node_rt.block_on(spawn(NodeConfig::test().with_precompile_factory(gate)));

        let (chain_id, response) = rt.block_on(async {
            let provider = handle.http_provider();
            let response = tokio::spawn(async move {
                provider.raw_request::<_, serde_json::Value>(method.into(), params).await
            });

            tokio::time::timeout(Duration::from_secs(10), entered.notified())
                .await
                .unwrap_or_else(|_| panic!("{method} did not reach the EVM"));
            let chain_id =
                tokio::time::timeout(Duration::from_secs(2), handle.http_provider().get_chain_id())
                    .await;
            // Dropping the sender releases this and any later entry, also when the test panics.
            drop(release);
            (chain_id, tokio::time::timeout(Duration::from_secs(10), response).await)
        });

        chain_id.unwrap_or_else(|_| panic!("eth_chainId waited for the {method}")).unwrap();
        let response = response
            .unwrap_or_else(|_| panic!("{method} did not return after release"))
            .unwrap()
            .unwrap();
        if method == "eth_call" {
            assert_eq!(response, "0x");
        }
    }
}
