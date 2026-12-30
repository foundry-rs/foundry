use alloy_chains::{Chain, NamedChain};
use alloy_network::{Network, ReceiptResponse};
use alloy_primitives::{Address, TxHash, U256, utils::format_units};
use alloy_provider::{
    PendingTransactionBuilder, PendingTransactionError, Provider, RootProvider, WatchTxError,
};
use eyre::{Result, eyre};
use forge_script_sequence::ScriptSequence;
use foundry_common::{
    FoundryReceiptResponse, retry, retry::RetryError, shell, tempo::known_fee_token_symbol,
};
use indicatif::MultiProgress;

use std::{
    collections::BTreeMap,
    sync::atomic::{AtomicBool, Ordering},
    time::Duration,
};
use tempo_contracts::precompiles::tip20::DECIMALS as TIP20_DECIMALS;
use tempo_primitives::transaction::calc_gas_balance_spending;

/// Marker error type for pending receipts
#[derive(Debug, thiserror::Error)]
#[error(
    "Received a pending receipt for {tx_hash}, but transaction is still known to the node, retrying"
)]
pub struct PendingReceiptError {
    pub tx_hash: TxHash,
}

/// Convenience enum for internal signalling of transaction status
pub enum TxStatus<R: ReceiptResponse> {
    Dropped,
    Success(R),
    Revert(R),
}

impl<R: ReceiptResponse> From<R> for TxStatus<R> {
    fn from(receipt: R) -> Self {
        if receipt.status() { Self::Success(receipt) } else { Self::Revert(receipt) }
    }
}

/// Checks the status of a txhash by first polling for a receipt, then for
/// mempool inclusion. Returns the tx hash, and a status
///
/// While the transaction stays pending past `timeout`, warns once above `progress` that it is still
/// being waited on.
pub async fn check_tx_status<N: Network>(
    provider: &RootProvider<N>,
    hash: TxHash,
    timeout: u64,
    confirmations: u64,
    progress: &MultiProgress,
) -> (TxHash, Result<TxStatus<N::ReceiptResponse>, eyre::Report>) {
    let warned = AtomicBool::new(false);
    let result = retry::Retry::new_no_delay(3)
        .run_async_until_break(|| async {
            let receipt_error = match PendingTransactionBuilder::new(provider.clone(), hash)
                .with_timeout(Some(Duration::from_secs(timeout)))
                .with_required_confirmations(confirmations)
                .get_receipt()
                .await
            {
                Ok(receipt) if is_mined_receipt_for(&receipt, hash) => return Ok(receipt.into()),
                other => other.err(),
            };

            match provider.get_transaction_by_hash(hash).await {
                Ok(None) => Ok(TxStatus::Dropped),
                Err(err) => {
                    let message = match receipt_error {
                        None => format!(
                            "failed to check if transaction {hash} is still known to the node: {err}"
                        ),
                        Some(e) => format!(
                            "failed to check if transaction {hash} is still known to the node after receipt error: {err}; receipt error: {e}"
                        ),
                    };
                    Err(RetryError::Retry(eyre::Report::new(err).wrap_err(message)))
                }
                Ok(Some(_)) => match receipt_error {
                    // The receipt is pending or foreign. Give the node time to mine the transaction.
                    None => {
                        tokio::time::sleep(Duration::from_millis(500)).await;
                        Err(RetryError::Retry(PendingReceiptError { tx_hash: hash }.into()))
                    }
                    Some(PendingTransactionError::TxWatcher(WatchTxError::Timeout)) => {
                        // Waiting is unbounded, so name the transaction once; progress bars
                        // are hidden outside a terminal and redrawn over plain output in one.
                        if !warned.swap(true, Ordering::Relaxed) {
                            progress.suspend(|| {
                                let _ = sh_warn!(
                                    "Transaction {hash} has not been mined after {timeout}s; still waiting for its receipt."
                                );
                            });
                        }
                        Err(RetryError::Continue(eyre!(
                            "tx is still known to the node, waiting for receipt"
                        )))
                    }
                    // Keep the transport error itself in the chain, which the transparent
                    // wrapper would hide, so `--json` can code it.
                    Some(PendingTransactionError::TransportError(err)) => {
                        Err(RetryError::Retry(err.into()))
                    }
                    Some(e) => Err(RetryError::Retry(e.into())),
                },
            }
        })
        .await;

    (hash, result)
}

/// Checks the status of a txhash once without waiting. Returns `None` while the transaction is
/// still known to the node but has no receipt with the requested confirmations.
pub async fn check_tx_status_once<N: Network>(
    provider: &RootProvider<N>,
    hash: TxHash,
    confirmations: u64,
) -> Option<TxStatus<N::ReceiptResponse>> {
    let receipt = provider
        .get_transaction_receipt(hash)
        .await
        .ok()
        .flatten()
        .filter(|receipt| is_mined_receipt_for(receipt, hash));
    if let Some(receipt) = receipt {
        let confirmed = confirmations <= 1
            || provider.get_block_number().await.is_ok_and(|latest| {
                receipt.block_number().is_some_and(|block| {
                    block.checked_add(confirmations - 1).is_some_and(|required| latest >= required)
                })
            });
        return confirmed.then(|| receipt.into());
    }
    matches!(provider.get_transaction_by_hash(hash).await, Ok(None)).then_some(TxStatus::Dropped)
}

/// Returns true if `receipt` is a mined receipt for `hash`.
pub(crate) fn is_mined_receipt_for<R: ReceiptResponse>(receipt: &R, hash: TxHash) -> bool {
    receipt.transaction_hash() == hash
        && receipt.block_number().is_some()
        && receipt.block_hash().is_some()
        && receipt.transaction_index().is_some()
}

/// Formats the fees the receipts paid and returns whether they are Tempo fees.
///
/// Tempo receipts are charged in their fee token, rounded up to TIP-20 units per transaction, with
/// one total per token; a Tempo receipt without a fee token was free. Other receipts pay
/// `gas_used * effective_gas_price` in the chain's native currency.
pub fn format_fees_paid<'a, R: ReceiptResponse + FoundryReceiptResponse + 'a>(
    chain: Chain,
    receipts: impl IntoIterator<Item = &'a R>,
) -> (String, bool) {
    let mut native = U256::ZERO;
    let mut tokens = BTreeMap::<Address, U256>::new();
    let mut tempo = false;
    for receipt in receipts {
        let (gas_used, gas_price) = (receipt.gas_used(), receipt.effective_gas_price());
        match receipt.tempo_fee_token() {
            Some(fee_token) => {
                tempo = true;
                if let Some(token) = fee_token {
                    *tokens.entry(token).or_default() +=
                        calc_gas_balance_spending(gas_used, gas_price);
                }
            }
            None => native += U256::from(gas_used).saturating_mul(U256::from(gas_price)),
        }
    }

    if !tempo {
        let paid = format_units(native, 18).unwrap_or_else(|_| "N/A".to_string());
        let symbol = NamedChain::try_from(chain)
            .unwrap_or_default()
            .native_currency_symbol()
            .unwrap_or("ETH");
        return (format!("{} {symbol}", paid.trim_end_matches('0')), false);
    }
    let totals = tokens
        .into_iter()
        .map(|(token, paid)| {
            let paid = format_units(paid, TIP20_DECIMALS).unwrap_or_else(|_| "N/A".to_string());
            let symbol =
                known_fee_token_symbol(token).map_or_else(|| token.to_string(), str::to_string);
            format!("{} {symbol}", paid.trim_end_matches('0').trim_end_matches('.'))
        })
        .collect::<Vec<_>>();
    (if totals.is_empty() { "0".to_string() } else { totals.join(" + ") }, true)
}

/// Prints parts of the receipt to stdout
pub fn format_receipt<N: Network>(
    chain: Chain,
    receipt: &N::ReceiptResponse,
    sequence: Option<&ScriptSequence<N>>,
) -> String
where
    N::ReceiptResponse: FoundryReceiptResponse,
{
    let gas_used = receipt.gas_used();
    let gas_price = receipt.effective_gas_price();
    let block_number = receipt.block_number().unwrap_or_default();
    let success = receipt.status();

    let (contract_name, function) = sequence
        .and_then(|seq| {
            seq.transactions
                .iter()
                .find(|tx| tx.hash == Some(receipt.transaction_hash()))
                .map(|tx| (tx.contract_name.clone(), tx.function.clone()))
        })
        .unwrap_or((None, None));

    if shell::is_json() {
        let mut json = serde_json::json!({
            "chain": chain,
            "status": if success {
                "success"
            } else {
                "failed"
            },
            "tx_hash": receipt.transaction_hash(),
            "contract_address": receipt.contract_address().map(|addr| addr.to_string()),
            "block_number": block_number,
            "gas_used": gas_used,
            "gas_price": gas_price,
        });

        if let Some(name) = &contract_name
            && !name.is_empty()
        {
            json["contract_name"] = serde_json::Value::String(name.clone());
        }
        if let Some(func) = &function
            && !func.is_empty()
        {
            json["function"] = serde_json::Value::String(func.clone());
        }

        let _ = sh_println!("{}", json);

        String::new()
    } else {
        let contract_info = match &contract_name {
            Some(name) if !name.is_empty() => format!("\nContract: {name}"),
            _ => String::new(),
        };

        let function_info = match &function {
            Some(func) if !func.is_empty() => format!("\nFunction: {func}"),
            _ => String::new(),
        };

        format!(
            "\n##### {chain}\n{status} Hash: {tx_hash:?}{contract_info}{function_info}{contract_address}\nBlock: {block_number}\n{gas}\n\n",
            status = if success { "✅  [Success]" } else { "❌  [Failed]" },
            tx_hash = receipt.transaction_hash(),
            contract_address = if let Some(addr) = receipt.contract_address() {
                format!("\nContract Address: {}", addr.to_checksum(None))
            } else {
                String::new()
            },
            gas = if gas_price == 0 {
                format!("Gas Used: {gas_used}")
            } else {
                let (paid, tempo) = format_fees_paid(chain, [receipt]);
                if tempo {
                    format!("Paid: {paid} ({gas_used} gas)")
                } else {
                    let gas_price =
                        format_units(U256::from(gas_price), 9).unwrap_or_else(|_| "N/A".into());
                    format!(
                        "Paid: {paid} ({gas_used} gas * {} gwei)",
                        gas_price.trim_end_matches('0').trim_end_matches('.')
                    )
                }
            },
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy_network::{Ethereum, TransactionBuilder};
    use alloy_primitives::{B256, Bloom};
    use alloy_provider::{ProviderBuilder, mock::Asserter};
    use alloy_rpc_types::{TransactionReceipt, TransactionRequest};
    use std::collections::VecDeque;
    use tempo_alloy::rpc::TempoTransactionReceipt;

    fn mock_receipt(tx_hash: B256, success: bool) -> TransactionReceipt {
        serde_json::from_value(serde_json::json!({
            "type": "0x02", "status": if success { "0x1" } else { "0x0" },
            "cumulativeGasUsed": "0x5208", "logs": [], "transactionHash": tx_hash,
            "logsBloom": format!("{:#x}", Bloom::ZERO),
            "transactionIndex": "0x0", "blockHash": B256::ZERO, "blockNumber": "0x3039",
            "gasUsed": "0x5208", "effectiveGasPrice": "0x4a817c800",
            "from": "0x0000000000000000000000000000000000000000",
            "to": "0x0000000000000000000000000000000000000000", "contractAddress": null
        }))
        .unwrap()
    }

    fn mock_sequence(
        tx_hash: B256,
        contract: Option<&str>,
        func: Option<&str>,
    ) -> ScriptSequence<Ethereum> {
        let tx = serde_json::from_value(serde_json::json!({
            "hash": tx_hash, "transactionType": "CALL",
            "contractName": contract, "contractAddress": null, "function": func,
            "arguments": null, "additionalContracts": [], "isFixedGasLimit": false,
            "transaction": {
                "type": "0x02", "chainId": "0x1", "nonce": "0x0", "gas": "0x5208",
                "maxFeePerGas": "0x4a817c800", "maxPriorityFeePerGas": "0x3b9aca00",
                "to": "0x0000000000000000000000000000000000000000",
                "value": "0x0", "input": "0x", "accessList": []
            },
        }))
        .unwrap();
        ScriptSequence { transactions: VecDeque::from([tx]), chain: 1, ..Default::default() }
    }

    #[test]
    fn format_receipt_displays_contract_and_function() {
        let hash = B256::repeat_byte(0x42);
        let seq = mock_sequence(hash, Some("MyContract"), Some("init(address)"));
        let out = format_receipt(Chain::mainnet(), &mock_receipt(hash, true), Some(&seq));

        assert!(out.contains("Contract: MyContract"));
        assert!(out.contains("Function: init(address)"));
        assert!(out.contains("✅  [Success]"));
    }

    #[test]
    fn format_receipt_without_sequence_omits_metadata() {
        let hash = B256::repeat_byte(0x42);
        let out = format_receipt::<Ethereum>(Chain::mainnet(), &mock_receipt(hash, true), None);

        assert!(!out.contains("Contract:"));
        assert!(!out.contains("Function:"));
    }

    #[test]
    fn format_receipt_skips_empty_contract_name() {
        let hash = B256::repeat_byte(0x42);
        let seq = mock_sequence(hash, Some(""), Some("transfer(address)"));
        let out = format_receipt(Chain::mainnet(), &mock_receipt(hash, true), Some(&seq));

        assert!(!out.contains("Contract:"));
        assert!(out.contains("Function: transfer(address)"));
    }

    #[test]
    fn format_receipt_handles_missing_tx_in_sequence() {
        let seq = mock_sequence(B256::repeat_byte(0x99), Some("Other"), Some("other()"));
        let out = format_receipt(
            Chain::mainnet(),
            &mock_receipt(B256::repeat_byte(0x42), true),
            Some(&seq),
        );

        assert!(!out.contains("Contract:"));
        assert!(!out.contains("Function:"));
    }

    #[test]
    fn format_receipt_shows_contract_on_failure() {
        let hash = B256::repeat_byte(0x42);
        let seq = mock_sequence(hash, Some("FailContract"), Some("fail()"));
        let out = format_receipt(Chain::mainnet(), &mock_receipt(hash, false), Some(&seq));

        assert!(out.contains("❌  [Failed]"));
        assert!(out.contains("Contract: FailContract"));
    }

    #[tokio::test]
    async fn check_tx_status_marks_null_transaction_lookup_as_dropped() {
        let hash = B256::repeat_byte(0x42);
        let asserter = Asserter::new();
        let provider: RootProvider<Ethereum> =
            ProviderBuilder::default().connect_mocked_client(asserter.clone());
        let not_found: Option<serde_json::Value> = None;

        for _ in 0..50_000 {
            asserter.push_success(&not_found);
        }

        let null_responder = tokio::spawn({
            let asserter = asserter.clone();
            async move {
                let not_found: Option<serde_json::Value> = None;
                loop {
                    for _ in 0..1_000 {
                        asserter.push_success(&not_found);
                    }
                    tokio::task::yield_now().await;
                }
            }
        });

        let result = tokio::time::timeout(
            Duration::from_secs(2),
            check_tx_status(&provider, hash, 0, 1, &Default::default()),
        )
        .await;
        null_responder.abort();

        let (returned_hash, status) = result.expect(
            "check_tx_status should not keep waiting when eth_getTransactionByHash returns null",
        );

        assert_eq!(returned_hash, hash);
        assert!(matches!(status.unwrap(), TxStatus::Dropped));
    }

    #[tokio::test]
    async fn check_tx_status_once_requires_confirmations() {
        let hash = B256::repeat_byte(0x42);
        // The receipt is mined in block 0x3039.
        for (latest, confirmations, confirmed) in [
            (0x3039u64, 1, true),
            (0x303a, 3, false),
            (0x303b, 3, true),
            (u64::MAX, u64::MAX, false),
        ] {
            let asserter = Asserter::new();
            let provider: RootProvider<Ethereum> =
                ProviderBuilder::default().connect_mocked_client(asserter.clone());
            asserter.push_success(&mock_receipt(hash, true));
            asserter.push_success(&U256::from(latest));

            let status = check_tx_status_once(&provider, hash, confirmations).await;
            assert_eq!(status.is_some(), confirmed, "{latest} {confirmations}");
        }
    }

    #[tokio::test]
    async fn check_tx_status_does_not_mark_lookup_errors_as_dropped() {
        let hash = B256::repeat_byte(0x42);
        let asserter = Asserter::new();
        let provider: RootProvider<Ethereum> =
            ProviderBuilder::default().connect_mocked_client(asserter.clone());
        let not_found: Option<serde_json::Value> = None;

        // Initial receipt lookup while registering the pending transaction.
        asserter.push_success(&not_found);
        for _ in 0..50 {
            asserter.push_failure_msg("lookup unavailable");
        }

        let (_, status) = check_tx_status(&provider, hash, 0, 1, &Default::default()).await;
        let err = match status {
            Ok(_) => panic!("transaction lookup errors should not be marked as dropped"),
            Err(err) => err.to_string(),
        };

        assert!(err.contains("failed to check if transaction"));
        assert!(err.contains("lookup unavailable"));
    }

    #[tokio::test]
    async fn check_tx_status_rejects_foreign_receipt() {
        let hash = B256::repeat_byte(0x42);
        let foreign = mock_receipt(B256::repeat_byte(0x99), true);
        let asserter = Asserter::new();
        let provider: RootProvider<Ethereum> =
            ProviderBuilder::default().connect_mocked_client(asserter.clone());

        // Receipt lookups while registering and polling, then the transaction lookup.
        asserter.push_success(&foreign);
        asserter.push_success(&foreign);
        asserter.push_success(&None::<()>);

        let (_, status) = check_tx_status(&provider, hash, 0, 1, &Default::default()).await;

        assert!(matches!(status.unwrap(), TxStatus::Dropped));
    }

    /// Upper bound for the anvil-based `check_tx_status` tests, so a hang fails fast
    /// instead of stalling the suite.
    const CHECK_TX_TIMEOUT: Duration = Duration::from_secs(15);

    /// A tx hash the node doesn't know about (rejected at submission or dropped from
    /// the mempool) must resolve to `TxStatus::Dropped` rather than polling forever.
    #[tokio::test(flavor = "multi_thread")]
    async fn check_tx_status_unknown_tx_is_dropped() {
        let (_api, handle) = anvil::spawn(anvil::NodeConfig::test()).await;
        let provider = ProviderBuilder::new()
            .connect_http(handle.http_endpoint().parse().unwrap())
            .root()
            .clone();

        // Random hash the node has never seen.
        let unknown_hash = B256::repeat_byte(0xab);

        // Inner `timeout=1` bounds the pending-tx watcher; the outer `tokio::time::timeout`
        // guarantees the test fails fast if the watcher ever hangs again.
        let (returned_hash, status) = tokio::time::timeout(
            CHECK_TX_TIMEOUT,
            check_tx_status::<Ethereum>(&provider, unknown_hash, 1, 1, &Default::default()),
        )
        .await
        .expect("check_tx_status hung on an unknown tx hash");

        assert_eq!(returned_hash, unknown_hash);
        let status = status.expect("unknown tx should resolve to Ok(TxStatus::Dropped)");
        assert!(
            matches!(status, TxStatus::Dropped),
            "expected TxStatus::Dropped for an unknown tx",
        );
    }

    /// A tx that is initially in the mempool (so `eth_getTransactionByHash` returns
    /// `Some`) and is later dropped from it must:
    ///   1. keep retrying while the node still knows the tx (the `Ok(Some(_))` branch), and
    ///   2. resolve to `TxStatus::Dropped` once the node forgets it (the `Ok(None)` branch).
    #[tokio::test(flavor = "multi_thread")]
    async fn check_tx_status_known_then_dropped_resolves_to_dropped() {
        // `no_mining` keeps the tx pending so `get_receipt` always times out and the
        // watcher exercises the `WatchTxError::Timeout` + `get_transaction_by_hash`
        // branch on every retry.
        let (api, handle) = anvil::spawn(anvil::NodeConfig::test().with_no_mining(true)).await;
        let signer_provider =
            ProviderBuilder::new().connect_http(handle.http_endpoint().parse().unwrap());

        let mut wallets = handle.dev_wallets();
        let from = wallets.next().unwrap().address();
        let to = wallets.next().unwrap().address();
        let tx = TransactionRequest::default().with_from(from).with_to(to).with_value(U256::ONE);

        let pending = signer_provider.send_transaction(tx).await.unwrap();
        let tx_hash = *pending.tx_hash();

        // Run `check_tx_status` concurrently; while it loops on `Ok(Some(_))`, drop the
        // tx from the mempool so the next iteration sees `Ok(None)` and exits.
        let provider = signer_provider.root().clone();
        let watcher = tokio::spawn(async move {
            tokio::time::timeout(
                CHECK_TX_TIMEOUT,
                check_tx_status::<Ethereum>(&provider, tx_hash, 1, 1, &Default::default()),
            )
            .await
        });

        // Give the watcher at least one Continue iteration before evicting the tx.
        tokio::time::sleep(Duration::from_millis(1500)).await;
        api.anvil_drop_transaction(tx_hash).await.unwrap();

        let (returned_hash, status) = watcher
            .await
            .unwrap()
            .expect("check_tx_status hung after the tx was dropped from the mempool");
        assert_eq!(returned_hash, tx_hash);
        let status = status.expect("dropped tx should resolve to Ok(TxStatus::Dropped)");
        assert!(
            matches!(status, TxStatus::Dropped),
            "expected TxStatus::Dropped after the tx was evicted from the mempool",
        );
    }

    /// A real, mined transaction must resolve to `TxStatus::Success` and not be
    /// misclassified as dropped.
    #[tokio::test(flavor = "multi_thread")]
    async fn check_tx_status_mined_tx_is_success() {
        let (_api, handle) = anvil::spawn(anvil::NodeConfig::test()).await;
        let signer_provider =
            ProviderBuilder::new().connect_http(handle.http_endpoint().parse().unwrap());

        let mut wallets = handle.dev_wallets();
        let from = wallets.next().unwrap().address();
        let to = wallets.next().unwrap().address();
        let tx = TransactionRequest::default().with_from(from).with_to(to).with_value(U256::ONE);

        // Send and mine the tx so a receipt is immediately available.
        let pending = signer_provider.send_transaction(tx).await.unwrap();
        let tx_hash = *pending.tx_hash();
        let _ = pending.get_receipt().await.unwrap();

        let provider = signer_provider.root().clone();
        let (returned_hash, status) = tokio::time::timeout(
            CHECK_TX_TIMEOUT,
            check_tx_status::<Ethereum>(&provider, tx_hash, 5, 1, &Default::default()),
        )
        .await
        .expect("check_tx_status hung on a mined tx");

        assert_eq!(returned_hash, tx_hash);
        let status = status.expect("mined tx should resolve to Ok(TxStatus::Success)");
        assert!(
            matches!(status, TxStatus::Success(_)),
            "expected TxStatus::Success for a mined ETH transfer",
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn check_tx_status_waits_for_confirmations() {
        let (api, handle) = anvil::spawn(anvil::NodeConfig::test().with_no_mining(true)).await;
        let signer_provider =
            ProviderBuilder::new().connect_http(handle.http_endpoint().parse().unwrap());

        let mut wallets = handle.dev_wallets();
        let from = wallets.next().unwrap().address();
        let to = wallets.next().unwrap().address();
        let tx = TransactionRequest::default().with_from(from).with_to(to).with_value(U256::ONE);

        let pending = signer_provider.send_transaction(tx).await.unwrap();
        let tx_hash = *pending.tx_hash();
        api.mine_one().await.unwrap();

        let provider = signer_provider.root().clone();
        let mut watcher = tokio::spawn(async move {
            check_tx_status::<Ethereum>(&provider, tx_hash, 5, 3, &Default::default()).await
        });

        assert!(tokio::time::timeout(Duration::from_millis(500), &mut watcher).await.is_err());

        api.anvil_mine(Some(U256::from(2)), None).await.unwrap();
        let (returned_hash, status) =
            tokio::time::timeout(CHECK_TX_TIMEOUT, watcher).await.unwrap().unwrap();

        assert_eq!(returned_hash, tx_hash);
        assert!(matches!(status.unwrap(), TxStatus::Success(_)));
    }

    #[test]
    fn format_fees_paid_matches_tempo_charges() {
        let payer = "0xf39fd6e51aad88f6f4ce6ab8827279cfffb92266";
        let alpha = "0x20c0000000000000000000000000000000000001";
        let path = "0x20c0000000000000000000000000000000000000";
        let json = |gas_used: u64, gas_price: u128, fee: serde_json::Value| {
            let mut receipt =
                serde_json::to_value(mock_receipt(B256::repeat_byte(0x42), true)).unwrap();
            receipt["gasUsed"] = format!("{gas_used:#x}").into();
            receipt["effectiveGasPrice"] = format!("{gas_price:#x}").into();
            receipt.as_object_mut().unwrap().extend(fee.as_object().unwrap().clone());
            receipt
        };
        let tempo = |gas_used, gas_price, token: Option<&str>| {
            let fee = match token {
                Some(token) => serde_json::json!({"feePayer": payer, "feeToken": token}),
                None => serde_json::json!({"feePayer": payer}),
            };
            serde_json::from_value::<TempoTransactionReceipt>(json(gas_used, gas_price, fee))
                .unwrap()
        };
        let paid = |receipts: &[TempoTransactionReceipt]| {
            format_fees_paid(Chain::from_id(31337), receipts)
        };

        // Gas used and prices from three anvil --tempo transfers whose payer's AlphaUSD balance
        // fell by 3671 units; one total over all three rounds to 3669.
        let charged = [
            tempo(271_000, 12_000_000_001, Some(alpha)),
            tempo(21_040, 10_540_650_001, Some(alpha)),
            tempo(21_200, 9_225_840_942, Some(alpha)),
        ];
        assert_eq!(paid(&charged), ("0.003671 AlphaUSD".to_string(), true));

        // Each fee token gets its own total, and a token without a known symbol shows its address.
        let unknown = "0x20c00000000000000000000000000000000000ff";
        assert_eq!(
            paid(&[
                tempo(21_000, 20_000_000_000, Some(path)),
                charged[0].clone(),
                tempo(21_000, 20_000_000_000, Some(unknown)),
            ]),
            (format!("0.00042 PathUSD + 0.003253 AlphaUSD + 0.00042 {unknown}"), true)
        );

        // A Tempo receipt without a fee token was free and adds nothing.
        let free = tempo(21_000, 20_000_000_000, None);
        assert_eq!(
            paid(&[charged[0].clone(), free.clone()]),
            ("0.003253 AlphaUSD".to_string(), true)
        );
        assert_eq!(paid(&[free]), ("0".to_string(), true));

        // Other receipts pay the native currency, in wei.
        let native = serde_json::from_value::<TransactionReceipt>(json(
            21_000,
            20_000_000_001,
            serde_json::json!({}),
        ))
        .unwrap();
        assert_eq!(
            format_fees_paid(Chain::from_id(31337), [&native]),
            ("0.000420000000021 ETH".to_string(), false)
        );
    }
}
