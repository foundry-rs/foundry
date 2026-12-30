use crate::utils::http_provider;
use alloy_eips::{
    BlockId, BlockNumberOrTag, eip2935::HISTORY_STORAGE_ADDRESS, eip4788::BEACON_ROOTS_ADDRESS,
    eip7002::WITHDRAWAL_REQUEST_PREDEPLOY_ADDRESS,
    eip7251::CONSOLIDATION_REQUEST_PREDEPLOY_ADDRESS,
};
use alloy_network::{AnyNetwork, Network, TransactionBuilder};
use alloy_primitives::{Address, B256, Bytes, U256, address, bytes};
use alloy_provider::Provider;
use alloy_rpc_types::{
    TransactionRequest,
    simulate::{SimBlock, SimulatePayload},
    trace::{
        common::TraceResult,
        geth::{GethDebugBuiltInTracerType, GethDebugTracingOptions},
        opcode::{BlockOpcodeGas, TransactionOpcodeGas},
        parity::{Delta, TraceResults, TraceResultsWithTransactionHash, TraceType},
    },
};
use alloy_serde::WithOtherFields;
use anvil::{
    NodeConfig, NodeHandle, PrecompileFactory,
    eth::EthApi,
    evm::{
        DynPrecompile, GasTracker, PrecompileError, PrecompileId, PrecompileInput,
        PrecompileOutput, PrecompileResult,
    },
    spawn,
};
use foundry_evm_hardforks::{EthereumHardfork, TempoHardfork};
use foundry_primitives::FoundryNetwork;
use std::sync::{
    Arc,
    atomic::{AtomicBool, AtomicUsize, Ordering},
};

#[cfg(feature = "optimism")]
use foundry_evm_hardforks::OpHardfork;
#[cfg(feature = "optimism")]
use foundry_evm_networks::NetworkConfigs;

const REPLAY_PRE_EXECUTION_ERROR: &str = "replay pre-execution sentinel";

fn prague() -> NodeConfig {
    NodeConfig::test().with_hardfork(Some(EthereumHardfork::Prague.into()))
}

fn call_tracer() -> GethDebugTracingOptions {
    GethDebugTracingOptions::default().with_tracer(GethDebugBuiltInTracerType::CallTracer.into())
}

/// Simulates one empty block on top of the latest block.
async fn simulate_empty_block(api: &EthApi<FoundryNetwork>) {
    api.simulate_v1(
        SimulatePayload { block_state_calls: vec![SimBlock::default()], ..Default::default() },
        None,
    )
    .await
    .unwrap();
}

/// Mines a value transfer between the first two dev accounts.
async fn mine_transfer(handle: &NodeHandle) -> <AnyNetwork as Network>::ReceiptResponse {
    let mut wallets = handle.dev_wallets();
    let from = wallets.next().unwrap().address();
    let to = wallets.next().unwrap().address();
    handle
        .http_provider()
        .send_transaction(WithOtherFields::new(
            TransactionRequest::default().from(from).to(to).value(U256::ONE),
        ))
        .await
        .unwrap()
        .get_receipt()
        .await
        .unwrap()
}

fn dyn_precompile(
    f: impl Fn(PrecompileInput<'_>, &mut GasTracker) -> PrecompileResult + Send + Sync + 'static,
) -> DynPrecompile {
    Arc::new(f)
}

#[derive(Debug)]
struct FailingHistoryPrecompile(Arc<AtomicBool>);

impl PrecompileFactory for FailingHistoryPrecompile {
    fn precompiles(&self) -> Vec<(Address, PrecompileId, DynPrecompile)> {
        let fail = Arc::clone(&self.0);
        let precompile =
            dyn_precompile(move |_input: PrecompileInput<'_>, _gas: &mut GasTracker| {
                if fail.load(Ordering::SeqCst) {
                    return Err(PrecompileError::fatal(std::io::Error::other(
                        REPLAY_PRE_EXECUTION_ERROR,
                    )));
                }
                Ok(PrecompileOutput::new(Bytes::new()))
            });
        vec![(HISTORY_STORAGE_ADDRESS, PrecompileId::custom("history"), precompile)]
    }
}

#[derive(Debug)]
struct OrderedBlockStartPrecompiles(Arc<AtomicUsize>);

impl PrecompileFactory for OrderedBlockStartPrecompiles {
    fn precompiles(&self) -> Vec<(Address, PrecompileId, DynPrecompile)> {
        let history_order = Arc::clone(&self.0);
        let history = dyn_precompile(move |_input: PrecompileInput<'_>, _gas: &mut GasTracker| {
            if history_order.compare_exchange(0, 1, Ordering::SeqCst, Ordering::SeqCst).is_err() {
                return Err(PrecompileError::fatal(std::io::Error::other(
                    "EIP-2935 did not execute first",
                )));
            }
            Ok(PrecompileOutput::new(Bytes::new()))
        });

        let beacon_order = Arc::clone(&self.0);
        let beacon = dyn_precompile(move |_input: PrecompileInput<'_>, _gas: &mut GasTracker| {
            if beacon_order.compare_exchange(1, 2, Ordering::SeqCst, Ordering::SeqCst).is_err() {
                return Err(PrecompileError::fatal(std::io::Error::other(
                    "EIP-4788 did not execute after EIP-2935",
                )));
            }
            Ok(PrecompileOutput::new(Bytes::new()))
        });

        vec![
            (HISTORY_STORAGE_ADDRESS, PrecompileId::custom("history"), history),
            (BEACON_ROOTS_ADDRESS, PrecompileId::custom("beacon"), beacon),
        ]
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn ethereum_block_start_transitions_use_consensus_order() {
    let order = Arc::new(AtomicUsize::new(0));
    let node_config =
        prague().with_precompile_factory(OrderedBlockStartPrecompiles(Arc::clone(&order)));
    let (api, _) = spawn(node_config).await;

    api.mine_one().await.unwrap();

    assert_eq!(order.load(Ordering::SeqCst), 2);
}

#[cfg(feature = "optimism")]
#[tokio::test(flavor = "multi_thread")]
async fn optimism_spec_id_does_not_enable_ethereum_block_transitions() {
    let order = Arc::new(AtomicUsize::new(0));
    let node_config = NodeConfig::test()
        .with_networks(NetworkConfigs::with_optimism())
        .with_hardfork(Some(OpHardfork::Isthmus.into()))
        .with_precompile_factory(OrderedBlockStartPrecompiles(Arc::clone(&order)));
    let (api, handle) = spawn(node_config).await;

    handle.http_provider().get_block_by_number(BlockNumberOrTag::Pending).await.unwrap();
    simulate_empty_block(&api).await;
    api.mine_one().await.unwrap();

    assert_eq!(order.load(Ordering::SeqCst), 0);
}

/// Tempo blocks store their parent hash in the EIP-2935 history contract. From T13 they run no
/// other Ethereum system call (TIP-1119), while earlier forks also call the beacon roots and
/// request contracts. Genesis predeploys only the history contract either way.
#[tokio::test(flavor = "multi_thread")]
async fn tempo_gates_ethereum_system_calls_at_t13() {
    let call =
        |to: Address, input: Bytes| TransactionRequest::default().with_to(to).with_input(input);
    let history =
        |number: u64| call(HISTORY_STORAGE_ADDRESS, U256::from(number).to_be_bytes::<32>().into());
    let ethereum_only = [
        BEACON_ROOTS_ADDRESS,
        WITHDRAWAL_REQUEST_PREDEPLOY_ADDRESS,
        CONSOLIDATION_REQUEST_PREDEPLOY_ADDRESS,
    ];
    // Sets slot zero when the system address calls it, and returns slot zero to anyone else.
    let marker =
        bytes!("3373fffffffffffffffffffffffffffffffffffffffe146022575f545f5260205ff35b60015f5500");
    for hardfork in [TempoHardfork::T12, TempoHardfork::T13] {
        let called = U256::from(u64::from(!hardfork.is_t13()));
        let (api, handle) =
            spawn(NodeConfig::test_tempo().with_hardfork(Some(hardfork.into()))).await;
        let provider = http_provider(&handle.http_endpoint());
        for address in ethereum_only {
            let code = provider.get_code_at(address).await.unwrap();
            assert!(code.is_empty(), "{address} predeployed at {hardfork:?}");
            api.anvil_set_code(address, marker.clone()).await.unwrap();
        }
        api.mine_one().await.unwrap();
        api.mine_one().await.unwrap();

        let parent = provider.get_block_by_number(1.into()).await.unwrap().unwrap();
        let stored = provider.call(history(1).into()).await.unwrap();
        assert_eq!(B256::from_slice(&stored), parent.header.hash, "{hardfork:?}");
        for address in ethereum_only {
            let slot = provider.get_storage_at(address, U256::ZERO).await.unwrap();
            assert_eq!(slot, called, "{address} at {hardfork:?}");
            api.anvil_set_storage_at(address, U256::ZERO, B256::ZERO).await.unwrap();
        }

        // A simulated block reads the hash its own history call stored, and the next one sees
        // whether the simulated blocks called the other system contracts.
        let latest = provider.get_block_by_number(2.into()).await.unwrap().unwrap();
        let simulated = api
            .simulate_v1(
                SimulatePayload {
                    block_state_calls: vec![
                        SimBlock { calls: vec![history(2)], ..Default::default() },
                        SimBlock {
                            calls: ethereum_only
                                .into_iter()
                                .map(|address| call(address, Bytes::new()))
                                .collect(),
                            ..Default::default()
                        },
                    ],
                    ..Default::default()
                },
                None,
            )
            .await
            .unwrap();
        assert_eq!(
            B256::from_slice(&simulated[0].calls[0].return_data),
            latest.header.hash,
            "{hardfork:?}"
        );
        for (address, result) in ethereum_only.into_iter().zip(&simulated[1].calls) {
            assert_eq!(
                U256::from_be_slice(&result.return_data),
                called,
                "{address} at {hardfork:?}"
            );
        }
    }
}

#[derive(Debug)]
struct CountingPostBlockPrecompiles(Arc<AtomicUsize>);

impl PrecompileFactory for CountingPostBlockPrecompiles {
    fn precompiles(&self) -> Vec<(Address, PrecompileId, DynPrecompile)> {
        [WITHDRAWAL_REQUEST_PREDEPLOY_ADDRESS, CONSOLIDATION_REQUEST_PREDEPLOY_ADDRESS]
            .into_iter()
            .map(|address| {
                let calls = Arc::clone(&self.0);
                let precompile =
                    dyn_precompile(move |_input: PrecompileInput<'_>, _gas: &mut GasTracker| {
                        calls.fetch_add(1, Ordering::SeqCst);
                        Ok(PrecompileOutput::new(Bytes::new()))
                    });
                (address, PrecompileId::custom("request"), precompile)
            })
            .collect()
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn complete_block_paths_run_post_transitions_once() {
    let calls = Arc::new(AtomicUsize::new(0));
    let node_config =
        prague().with_precompile_factory(CountingPostBlockPrecompiles(Arc::clone(&calls)));
    let (api, handle) = spawn(node_config).await;

    handle.http_provider().get_block_by_number(BlockNumberOrTag::Pending).await.unwrap();
    assert_eq!(calls.load(Ordering::SeqCst), 2);

    simulate_empty_block(&api).await;
    assert_eq!(calls.load(Ordering::SeqCst), 4);

    api.mine_one().await.unwrap();
    assert_eq!(calls.load(Ordering::SeqCst), 6);
}

#[tokio::test(flavor = "multi_thread")]
async fn transaction_prefix_replay_does_not_drain_post_block_queues() {
    let calls = Arc::new(AtomicUsize::new(0));
    let node_config =
        prague().with_precompile_factory(CountingPostBlockPrecompiles(Arc::clone(&calls)));
    let (api, handle) = spawn(node_config).await;
    let receipt = mine_transfer(&handle).await;
    assert_eq!(calls.load(Ordering::SeqCst), 2);
    calls.store(0, Ordering::SeqCst);

    api.trace_replay_transaction(
        receipt.transaction_hash,
        [TraceType::Trace].into_iter().collect(),
    )
    .await
    .unwrap();

    assert_eq!(calls.load(Ordering::SeqCst), 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn eip2935_genesis_deployment() {
    let (_api, handle) = spawn(prague()).await;
    let provider = http_provider(&handle.http_endpoint());
    let code = provider.get_code_at(HISTORY_STORAGE_ADDRESS).await.unwrap();
    assert!(!code.is_empty(), "EIP-2935 history storage contract should be deployed at genesis");
    // No system call runs at genesis, so no parent hash is written into its storage.
    let slot = provider.get_storage_at(HISTORY_STORAGE_ADDRESS, U256::ZERO).await.unwrap();
    assert_eq!(slot, U256::ZERO, "No hash should be stored in the contract at genesis");

    let node_config = NodeConfig::test().with_hardfork(Some(EthereumHardfork::Cancun.into()));
    let (_api, handle) = spawn(node_config).await;
    let provider = http_provider(&handle.http_endpoint());
    let code = provider.get_code_at(HISTORY_STORAGE_ADDRESS).await.unwrap();
    assert!(code.is_empty(), "EIP-2935 contract should NOT be deployed before Prague");
}

#[tokio::test(flavor = "multi_thread")]
async fn eip2935_stores_parent_block_hash() {
    let node_config = prague();
    let (api, handle) = spawn(node_config).await;
    let provider = http_provider(&handle.http_endpoint());

    // Mine a few blocks so there are parent hashes to store
    api.mine_one().await.unwrap();
    api.mine_one().await.unwrap();
    api.mine_one().await.unwrap();

    // Block 1's hash should be stored when block 2 was mined
    let block1 = provider
        .get_block_by_number(BlockNumberOrTag::from(1))
        .await
        .unwrap()
        .expect("block 1 should exist");
    let block1_hash = block1.header.hash;

    // Query the history storage contract for block 1's hash.
    // The EIP-2935 contract uses raw calldata (not ABI-encoded): pass the block number
    // as a 32-byte big-endian word directly.
    let call_data: [u8; 32] = U256::ONE.to_be_bytes();
    let tx = TransactionRequest::default().with_to(HISTORY_STORAGE_ADDRESS).with_input(call_data);
    let result = provider.call(tx.into()).await.unwrap();

    let stored_hash = alloy_primitives::B256::from_slice(&result);
    assert_eq!(stored_hash, block1_hash, "EIP-2935 contract should store parent block hash");
}

// Failing EIP-2935 and EIP-4788 system calls do not invalidate the block.
#[tokio::test(flavor = "multi_thread")]
async fn failing_block_start_system_calls_do_not_stop_mining() {
    let node_config = prague();
    let (api, _handle) = spawn(node_config).await;
    // The history contract reverts and the beacon roots contract loops until out of gas.
    api.anvil_set_code(HISTORY_STORAGE_ADDRESS, bytes!("5f5ffd")).await.unwrap();
    api.anvil_set_code(BEACON_ROOTS_ADDRESS, bytes!("5b5f56")).await.unwrap();

    api.mine_one().await.unwrap();
    assert_eq!(api.backend.best_number(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn eip2935_local_block_replay_applies_pre_execution_changes() {
    let node_config = prague();
    let (api, handle) = spawn(node_config).await;
    let provider = handle.http_provider();
    let probe = address!("0000000000000000000000000000000000001000");

    // Forward the calldata to the history contract and store the returned parent hash at slot zero
    // only when it is non-zero.
    api.anvil_set_code(
        probe,
        bytes!(
            "60205f5f3760205f60205f730000f90827f1c53a10cb7a02335b1753200029355afa505f518015602d575f55005b00"
        ),
    )
    .await
    .unwrap();
    api.mine_one().await.unwrap();

    let parent = provider
        .get_block_by_number(BlockNumberOrTag::Latest)
        .await
        .unwrap()
        .expect("parent block should exist");
    api.anvil_set_auto_mine(false).await.unwrap();

    let from = handle.dev_wallets().next().unwrap().address();
    let call_data: [u8; 32] = U256::from(parent.header.number).to_be_bytes();
    let pending = provider
        .send_transaction(WithOtherFields::new(
            TransactionRequest::default()
                .from(from)
                .to(probe)
                .with_input(call_data)
                .with_gas_limit(100_000),
        ))
        .await
        .unwrap();
    let second_hash = api
        .send_transaction(WithOtherFields::new(
            TransactionRequest::default()
                .from(from)
                .to(probe)
                .nonce(1)
                .with_input(call_data)
                .with_gas_limit(100_000),
        ))
        .await
        .unwrap();
    api.mine_one().await.unwrap();
    let receipt = pending.get_receipt().await.unwrap();
    let block_number = receipt.block_number.unwrap();

    let replay = api
        .trace_replay_block_transactions(
            block_number.into(),
            [TraceType::StateDiff].into_iter().collect(),
        )
        .await
        .unwrap();
    let storage = &replay[0]
        .full_trace
        .state_diff
        .as_ref()
        .expect("state diff should be present")
        .get(&probe)
        .expect("probe should change")
        .storage;
    assert_eq!(storage.get(&B256::ZERO), Some(&Delta::changed(B256::ZERO, parent.header.hash)));

    let options = call_tracer();
    let result = api
        .backend
        .debug_trace_transaction(receipt.transaction_hash, options.clone())
        .await
        .unwrap();
    let second = api.backend.debug_trace_transaction(second_hash, options.clone()).await.unwrap();
    assert_eq!(
        serde_json::to_value(
            api.backend.debug_trace_block_by_number(block_number.into(), options).await.unwrap()
        )
        .unwrap(),
        serde_json::to_value(vec![
            TraceResult::<_, String>::Success { result, tx_hash: Some(receipt.transaction_hash) },
            TraceResult::Success { result: second, tx_hash: Some(second_hash) },
        ])
        .unwrap(),
    );

    let opcode_gas: Option<BlockOpcodeGas> = provider
        .raw_request("trace_blockOpcodeGas".into(), (BlockId::number(block_number),))
        .await
        .unwrap();
    assert!(opcode_gas.expect("block should exist").contains("SSTORE"));
}

#[tokio::test(flavor = "multi_thread")]
async fn eip2935_local_block_replay_propagates_pre_execution_errors() {
    let fail = Arc::new(AtomicBool::new(false));
    let node_config = prague().with_precompile_factory(FailingHistoryPrecompile(Arc::clone(&fail)));
    let (api, handle) = spawn(node_config).await;
    let provider = handle.http_provider();

    let receipt = mine_transfer(&handle).await;
    let block_number = receipt.block_number.unwrap();
    api.mine_one().await.unwrap();
    let empty_block_number = provider.get_block_number().await.unwrap();
    assert_eq!(empty_block_number, block_number + 1);

    fail.store(true, Ordering::SeqCst);

    let block_replay: Result<Vec<TraceResultsWithTransactionHash>, _> = provider
        .client()
        .request("trace_replayBlockTransactions", (block_number, vec![TraceType::Trace]))
        .await;
    let transaction_replay: Result<TraceResults, _> = provider
        .client()
        .request("trace_replayTransaction", (receipt.transaction_hash, vec![TraceType::Trace]))
        .await;
    let transaction_opcode_replay: Result<Option<TransactionOpcodeGas>, _> = provider
        .raw_request("trace_transactionOpcodeGas".into(), (receipt.transaction_hash,))
        .await;
    let opcode_replay: Result<Option<BlockOpcodeGas>, _> =
        provider.raw_request("trace_blockOpcodeGas".into(), (BlockId::number(block_number),)).await;
    let empty_opcode_replay: Result<Option<BlockOpcodeGas>, _> = provider
        .raw_request("trace_blockOpcodeGas".into(), (BlockId::number(empty_block_number),))
        .await;

    for error in [
        block_replay.unwrap_err(),
        transaction_replay.unwrap_err(),
        transaction_opcode_replay.unwrap_err(),
        opcode_replay.unwrap_err(),
        empty_opcode_replay.unwrap_err(),
    ] {
        let response = error.as_error_resp().expect("should return a JSON-RPC error");
        assert_eq!(response.code, -32603);
        assert!(response.message.contains(REPLAY_PRE_EXECUTION_ERROR), "{response:?}");
    }

    let options = call_tracer();
    let error = api
        .backend
        .debug_trace_transaction(receipt.transaction_hash, options.clone())
        .await
        .unwrap_err();
    assert!(matches!(
        api.backend
            .debug_trace_block_by_number(block_number.into(), options.clone())
            .await
            .unwrap()
            .as_slice(),
        [TraceResult::Error { error: block_error, tx_hash: Some(hash) }]
            if *block_error == error.to_string() && *hash == receipt.transaction_hash
    ));
    assert!(
        api.backend
            .debug_trace_block_by_number(empty_block_number.into(), options)
            .await
            .unwrap()
            .is_empty()
    );

    let genesis_opcode_gas: Option<BlockOpcodeGas> =
        provider.raw_request("trace_blockOpcodeGas".into(), (BlockId::number(0),)).await.unwrap();
    assert!(genesis_opcode_gas.expect("genesis block should exist").transactions.is_empty());
    assert_eq!(provider.get_block_number().await.unwrap(), empty_block_number);
}

#[tokio::test(flavor = "multi_thread")]
async fn geth_block_replay_discards_partial_results_on_execution_error() {
    let fail = Arc::new(AtomicBool::new(false));
    // Cancun has no history system call, so the injected failure occurs only in the second tx.
    let config = NodeConfig::test()
        .with_hardfork(Some(EthereumHardfork::Cancun.into()))
        .with_precompile_factory(FailingHistoryPrecompile(Arc::clone(&fail)));
    let (api, handle) = spawn(config).await;
    let provider = handle.http_provider();
    let mut wallets = handle.dev_wallets();
    let from = wallets.next().unwrap().address();
    let to = wallets.next().unwrap().address();
    api.anvil_set_auto_mine(false).await.unwrap();
    let mut hashes = Vec::new();
    for (nonce, target) in [to, HISTORY_STORAGE_ADDRESS, to].into_iter().enumerate() {
        let transaction = TransactionRequest::default()
            .from(from)
            .to(target)
            .nonce(nonce as u64)
            .value(U256::ONE)
            .gas_limit(30_000);
        hashes.push(api.send_transaction(WithOtherFields::new(transaction)).await.unwrap());
    }
    api.mine_one().await.unwrap();
    let balance = provider.get_balance(to).await.unwrap();
    let block_number = provider.get_block_number().await.unwrap();
    fail.store(true, Ordering::SeqCst);

    let options = call_tracer();
    let mut expected = Vec::new();
    for hash in hashes {
        expected.push(match api.backend.debug_trace_transaction(hash, options.clone()).await {
            Ok(result) => TraceResult::Success { result, tx_hash: Some(hash) },
            Err(error) => TraceResult::Error { error: error.to_string(), tx_hash: Some(hash) },
        });
    }
    assert!(expected[0].is_success());
    assert!(expected[1].is_error());
    assert!(expected[2].is_error());
    assert_eq!(
        serde_json::to_value(
            api.backend.debug_trace_block_by_number(block_number.into(), options).await.unwrap()
        )
        .unwrap(),
        serde_json::to_value(expected).unwrap(),
    );
    assert_eq!(provider.get_balance(to).await.unwrap(), balance);
    assert_eq!(provider.get_transaction_count(from).await.unwrap(), 3);
    assert_eq!(provider.get_block_number().await.unwrap(), block_number);
}

/// Blocks mined on a fork run their system calls against slots prefetched from the origin, and
/// store the same values a local chain does.
#[tokio::test(flavor = "multi_thread")]
async fn fork_system_calls_store_parent_hash_and_beacon_root() {
    let (origin_api, origin_handle) = spawn(prague()).await;
    for _ in 0..3 {
        origin_api.mine_one().await.unwrap();
    }
    let (fork_api, fork_handle) = spawn(
        NodeConfig::test()
            .with_no_storage_caching(true)
            .with_eth_rpc_url(Some(origin_handle.http_endpoint())),
    )
    .await;
    let provider = http_provider(&fork_handle.http_endpoint());
    let history = |number: u64| {
        TransactionRequest::default()
            .with_to(HISTORY_STORAGE_ADDRESS)
            .with_input(U256::from(number).to_be_bytes::<32>())
    };

    // A hash the origin stored before the fork is read from the origin.
    let block2 = provider.get_block_by_number(2.into()).await.unwrap().unwrap();
    let stored = provider.call(history(2).into()).await.unwrap();
    assert_eq!(B256::from_slice(&stored), block2.header.hash);

    for _ in 0..2 {
        fork_api.mine_one().await.unwrap();
        let block = provider.get_block_by_number(BlockNumberOrTag::Latest).await.unwrap().unwrap();
        let parent = block.header.number - 1;

        let stored = provider.call(history(parent).into()).await.unwrap();
        assert_eq!(B256::from_slice(&stored), block.header.parent_hash);

        let slot = block.header.timestamp % 8191;
        let timestamp = provider
            .get_storage_at(BEACON_ROOTS_ADDRESS, U256::from(slot))
            .block_id(BlockId::latest())
            .await
            .unwrap();
        assert_eq!(timestamp, U256::from(block.header.timestamp));
        let root = provider
            .get_storage_at(BEACON_ROOTS_ADDRESS, U256::from(slot + 8191))
            .block_id(BlockId::latest())
            .await
            .unwrap();
        assert_eq!(B256::from(root), block.header.parent_beacon_block_root.unwrap());
    }
}
