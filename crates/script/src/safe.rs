use crate::broadcast::BundledState;
use alloy_network::{Ethereum, Network};
use alloy_primitives::{Address, B256, Bytes, U256};
use alloy_provider::Provider;
use alloy_signer::Signer;
use clap::Args;
use eyre::{Context, Result, bail, ensure};
use forge_script_sequence::{SafeProposal, TransactionWithMetadata};
use foundry_cli::json::print_json;
use foundry_common::{
    provider::ProviderBuilder,
    safe::{
        SafeOperation,
        contracts::{ISafe, MULTISEND_CALL_ONLY_V1_4_1},
        multisend::{MultiSendTx, encode_multisend_call},
        service::{SafeServiceOpts, SafeTransaction, safe_app_url},
        signing::sign_safe_hash,
    },
    shell,
};
use foundry_evm::{core::evm::FoundryEvmNetwork, traces::CallKind};
use reqwest::{Method, Url};
use serde::Serialize;
use std::collections::VecDeque;

/// CLI arguments for proposing broadcast transactions to a Safe account.
#[derive(Args, Clone, Debug, Default)]
#[command(next_help_heading = "Safe options")]
pub struct SafeScriptOpts {
    /// Propose broadcast transactions to a Safe account via the Safe Transaction Service
    /// instead of sending them onchain.
    ///
    /// Call-only: scripts containing contract creation (CREATE) transactions are rejected.
    /// Multiple calls are batched into a single DELEGATECALL to Safe's MultiSendCallOnly.
    #[arg(
        long,
        value_name = "ADDRESS",
        requires = "broadcast",
        conflicts_with_all = [
            "resume",
            "verify",
            "unlocked",
            "batch",
            "multi",
            "start_fresh",
        ]
    )]
    pub safe: Option<Address>,

    /// Safe Transaction Service URL. Inferred from the RPC chain ID when omitted.
    /// The `/api` suffix is optional.
    #[arg(long, env = "SAFE_TRANSACTION_SERVICE_URL", value_name = "URL")]
    pub safe_service_url: Option<Url>,

    /// Safe Transaction Service API key.
    #[arg(long, env = "SAFE_API_KEY", value_name = "KEY", hide_env_values = true)]
    pub safe_api_key: Option<String>,

    /// Safe nonce. Defaults to the next queued Transaction Service nonce.
    #[arg(long, value_name = "NONCE", requires = "safe")]
    pub safe_nonce: Option<U256>,

    /// Optional origin metadata shown by Safe clients.
    #[arg(long, value_name = "ORIGIN", requires = "safe")]
    pub safe_origin: Option<String>,

    /// MultiSendCallOnly contract address used when batching multiple calls.
    /// Defaults to the canonical Safe v1.4.1 MultiSendCallOnly deployment.
    #[arg(long, value_name = "ADDRESS", requires = "safe")]
    pub safe_multisend: Option<Address>,
}

impl SafeScriptOpts {
    pub fn service_opts(&self) -> SafeServiceOpts {
        SafeServiceOpts::new(self.safe_service_url.clone(), self.safe_api_key.clone())
    }
}

/// Prepared Safe transaction payload derived from a script's broadcastable calls.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct SafeTxParams {
    pub to: Address,
    pub value: U256,
    pub data: Bytes,
    pub operation: SafeOperation,
    pub call_count: usize,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct SafeProposalJson {
    chain_id: u64,
    safe: Address,
    proposer: Address,
    safe_tx_hash: B256,
    nonce: String,
    to: Address,
    operation: u8,
    value: String,
    data: Bytes,
    call_count: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    safe_ui_url: Option<String>,
}

/// Converts a script sequence's broadcastable transactions into a single Safe transaction.
///
/// A single call becomes a direct Safe `CALL`. Multiple calls are packed into a single
/// `DELEGATECALL` to `multisend` (`MultiSendCallOnly`).
pub(crate) fn build_safe_tx_params<N: Network>(
    safe: Address,
    multisend: Address,
    transactions: &VecDeque<TransactionWithMetadata<N>>,
) -> Result<SafeTxParams> {
    ensure!(!transactions.is_empty(), "no transactions to propose to Safe");

    let mut calls = Vec::with_capacity(transactions.len());
    for (idx, tx_meta) in transactions.iter().enumerate() {
        let tx_num = idx + 1;
        ensure!(
            tx_meta.tx().is_unsigned(),
            "forge script --safe does not support pre-signed transactions (transaction {tx_num})"
        );

        let from = tx_meta
            .tx()
            .from()
            .ok_or_else(|| eyre::eyre!("transaction {tx_num} is missing a sender"))?;
        ensure!(
            from == safe,
            "transaction {tx_num} has sender {from}, expected Safe {safe};              broadcast from {safe} or omit explicit sender overrides"
        );

        let Some(to) = tx_meta.tx().to() else {
            let detail = tx_meta
                .contract_name
                .as_deref()
                .map(|name| format!("transaction {tx_num}: {name}"))
                .unwrap_or_else(|| format!("transaction {tx_num}"));
            bail!(
                "forge script --safe does not support contract creation yet ({detail}).                  Use CREATE2 or deploy in a separate non-Safe script."
            );
        };

        if tx_meta.call_kind == CallKind::Create {
            let detail = tx_meta
                .contract_name
                .as_deref()
                .map(|name| format!("transaction {tx_num}: {name}"))
                .unwrap_or_else(|| format!("transaction {tx_num}"));
            bail!(
                "forge script --safe does not support contract creation yet ({detail}).                  Use CREATE2 or deploy in a separate non-Safe script."
            );
        }

        calls.push(MultiSendTx {
            operation: SafeOperation::Call,
            to,
            value: tx_meta.tx().value().unwrap_or_default(),
            data: tx_meta.tx().input().cloned().unwrap_or_default(),
        });
    }

    if calls.len() == 1 {
        let call = calls.pop().expect("checked length");
        Ok(SafeTxParams {
            to: call.to,
            value: call.value,
            data: call.data,
            operation: SafeOperation::Call,
            call_count: 1,
        })
    } else {
        let call_count = calls.len();
        Ok(SafeTxParams {
            to: multisend,
            value: U256::ZERO,
            data: encode_multisend_call(&calls),
            operation: SafeOperation::DelegateCall,
            call_count,
        })
    }
}

impl<FEN: FoundryEvmNetwork> BundledState<FEN> {
    /// Proposes the bundled script transactions to the configured Safe via the Safe Transaction
    /// Service instead of broadcasting them onchain.
    pub async fn propose_safe(mut self) -> Result<()> {
        let safe = self.args.safe.safe.expect("propose_safe called without --safe");

        ensure!(
            !self.sequence.is_multi(),
            "forge script --safe does not support multi-chain scripts yet"
        );

        let rpc_url = self.sequence.rpc_url(0).to_owned();
        let (chain_id, params) = {
            let sequence = &self.sequence.sequences()[0];
            if sequence.transactions.is_empty() {
                sh_warn!("No transactions to propose to Safe.")?;
                return Ok(());
            }
            let multisend = self.args.safe.safe_multisend.unwrap_or(MULTISEND_CALL_ONLY_V1_4_1);
            let params = build_safe_tx_params(safe, multisend, &sequence.transactions)?;
            (sequence.chain, params)
        };

        // Resolve the proposer signer (must be a Safe owner or delegate).
        let mut multi_wallet = self.script_wallets.into_multi_wallet();
        let signers = multi_wallet.signers()?;
        if signers.is_empty() {
            if self.browser_wallet.is_some() {
                bail!("forge script --safe does not support --browser wallets yet");
            }
            bail!(
                "no proposer signer configured for --safe; pass a wallet option                  (for example --private-key, --account, or --ledger) for a Safe owner or delegate"
            );
        }
        ensure!(
            signers.len() == 1,
            "multiple signers configured ({}); pass a single proposer wallet when using --safe",
            signers.len()
        );
        let (_, signer) = signers.iter().next().expect("checked length");
        let proposer = signer.address();

        let provider = ProviderBuilder::<Ethereum>::from_config_with_url(
            &self.script_config.config,
            &rpc_url,
        )?
        .build()?;

        let safe_code = provider
            .get_code_at(safe)
            .await
            .wrap_err_with(|| format!("failed to fetch code for Safe {safe}"))?;
        ensure!(
            !safe_code.is_empty(),
            "Safe address {safe} has no deployed code on chain {chain_id}"
        );

        if params.call_count > 1 {
            let multisend_code = provider.get_code_at(params.to).await.wrap_err_with(|| {
                format!("failed to fetch code for MultiSendCallOnly {}", params.to)
            })?;
            ensure!(
                !multisend_code.is_empty(),
                "MultiSendCallOnly at {} has no deployed code on chain {chain_id};                  pass --safe-multisend <ADDRESS> to override",
                params.to
            );
        }

        let service = self.args.safe.service_opts();
        let nonce = match self.args.safe.safe_nonce {
            Some(nonce) => nonce,
            None => {
                let onchain_nonce = ISafe::new(safe, &provider)
                    .nonce()
                    .call()
                    .await
                    .wrap_err("failed to fetch Safe nonce")?;
                service.next_nonce(chain_id, safe, onchain_nonce).await?
            }
        };

        let mut transaction = SafeTransaction {
            safe,
            to: params.to,
            value: params.value.to_string(),
            data: params.data.clone(),
            operation: params.operation as u8,
            safe_tx_gas: "0".to_string(),
            base_gas: "0".to_string(),
            gas_price: "0".to_string(),
            gas_token: Address::ZERO,
            refund_receiver: Address::ZERO,
            nonce: nonce.to_string(),
            safe_tx_hash: B256::ZERO,
            confirmations: Vec::new(),
            is_executed: false,
            transaction_hash: None,
        };
        transaction.safe_tx_hash = transaction.calculate_hash(&provider, chain_id).await?;

        let signature = sign_safe_hash(signer, transaction.safe_tx_hash).await?;
        let origin = self
            .args
            .safe
            .safe_origin
            .clone()
            .or_else(|| Some(format!("forge script {}", self.args.path)));
        let url = service.endpoint(
            chain_id,
            &format!("v2/safes/{}/multisig-transactions/", safe.to_checksum(None)),
        )?;
        let body = transaction.proposal_body(proposer, signature, origin);
        service.empty_response(service.request(Method::POST, url).json(&body)).await?;

        let safe_ui_url = safe_app_url(chain_id, safe, transaction.safe_tx_hash);

        // Record the proposal in the broadcast artifact without writing fake onchain receipts.
        {
            let sequence = &mut self.sequence.sequences_mut()[0];
            sequence.safe_proposal = Some(SafeProposal {
                safe,
                proposer,
                safe_tx_hash: transaction.safe_tx_hash,
                nonce: transaction.nonce.clone(),
                to: transaction.to,
                operation: transaction.operation,
                value: transaction.value.clone(),
                data: transaction.data.clone(),
            });
        }
        // The sequence prints the save status and writes the timestamped files when dropped.
        self.sequence.save(true, false)?;

        if shell::is_json() {
            print_json(&SafeProposalJson {
                chain_id,
                safe,
                proposer,
                safe_tx_hash: transaction.safe_tx_hash,
                nonce: transaction.nonce,
                to: transaction.to,
                operation: transaction.operation,
                value: transaction.value,
                data: transaction.data,
                call_count: params.call_count,
                safe_ui_url,
            })?;
        } else {
            sh_println!("")?;
            transaction.show_transaction_summary(chain_id)?;
            sh_status!("  Proposer:        {proposer}")?;
            if params.call_count > 1 {
                sh_status!("  Batched calls:   {}", params.call_count)?;
            }
            if let Some(ui_url) = safe_ui_url {
                sh_status!("  Safe UI:         {ui_url}")?;
            }
            sh_println!(
                "
Safe proposal submitted. Collect remaining confirmations and execute in the Safe UI or with `cast safe sign` / `cast safe execute`."
            )?;
        }

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ScriptArgs;
    use alloy_primitives::{address, bytes};
    use alloy_rpc_types::TransactionRequest;
    use clap::Parser;
    use foundry_common::TransactionMaybeSigned;

    fn call_tx(
        from: Address,
        to: Address,
        value: U256,
        data: Bytes,
        call_kind: CallKind,
    ) -> TransactionWithMetadata<Ethereum> {
        let mut req =
            TransactionRequest::default().from(from).to(to).value(value).input(data.into());
        req.nonce = Some(0);
        let mut meta =
            TransactionWithMetadata::from_tx_request(TransactionMaybeSigned::Unsigned(req));
        meta.call_kind = call_kind;
        meta
    }

    fn create_tx(from: Address, name: Option<&str>) -> TransactionWithMetadata<Ethereum> {
        let mut req = TransactionRequest::default().from(from).input(bytes!("6080604052").into());
        req.nonce = Some(0);
        let mut meta =
            TransactionWithMetadata::from_tx_request(TransactionMaybeSigned::Unsigned(req));
        meta.call_kind = CallKind::Create;
        meta.contract_name = name.map(str::to_string);
        meta
    }

    #[test]
    fn single_call_builds_direct_safe_call() {
        let safe = address!("1111111111111111111111111111111111111111");
        let target = address!("2222222222222222222222222222222222222222");
        let txs = VecDeque::from([call_tx(
            safe,
            target,
            U256::from(42u64),
            bytes!("deadbeef"),
            CallKind::Call,
        )]);

        let params = build_safe_tx_params(safe, MULTISEND_CALL_ONLY_V1_4_1, &txs).unwrap();
        assert_eq!(params.to, target);
        assert_eq!(params.value, U256::from(42u64));
        assert_eq!(params.data, bytes!("deadbeef"));
        assert_eq!(params.operation, SafeOperation::Call);
        assert_eq!(params.call_count, 1);
    }

    #[test]
    fn multiple_calls_build_multisend_delegatecall() {
        let safe = address!("1111111111111111111111111111111111111111");
        let target1 = address!("2222222222222222222222222222222222222222");
        let target2 = address!("3333333333333333333333333333333333333333");
        let txs = VecDeque::from([
            call_tx(safe, target1, U256::from(10u64), bytes!("aabbccdd"), CallKind::Call),
            call_tx(safe, target2, U256::ZERO, bytes!("11223344"), CallKind::Call),
        ]);

        let params = build_safe_tx_params(safe, MULTISEND_CALL_ONLY_V1_4_1, &txs).unwrap();
        assert_eq!(params.to, MULTISEND_CALL_ONLY_V1_4_1);
        assert_eq!(params.value, U256::ZERO);
        assert_eq!(params.operation, SafeOperation::DelegateCall);
        assert_eq!(params.call_count, 2);

        let expected = encode_multisend_call(&[
            MultiSendTx {
                operation: SafeOperation::Call,
                to: target1,
                value: U256::from(10u64),
                data: bytes!("aabbccdd"),
            },
            MultiSendTx {
                operation: SafeOperation::Call,
                to: target2,
                value: U256::ZERO,
                data: bytes!("11223344"),
            },
        ]);
        assert_eq!(params.data, expected);
    }

    #[test]
    fn rejects_contract_creation_transaction() {
        let safe = address!("1111111111111111111111111111111111111111");
        let txs = VecDeque::from([create_tx(safe, Some("MyContract"))]);

        let err = build_safe_tx_params(safe, MULTISEND_CALL_ONLY_V1_4_1, &txs).unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("does not support contract creation yet"), "unexpected error: {msg}");
        assert!(msg.contains("transaction 1: MyContract"), "unexpected error: {msg}");
    }

    #[test]
    fn allows_create2_call_to_deployer() {
        let safe = address!("1111111111111111111111111111111111111111");
        let deployer = address!("4e59b44847b379578588920cA78FbF26c0B4956C");
        let txs = VecDeque::from([call_tx(
            safe,
            deployer,
            U256::ZERO,
            bytes!("00000000000000000000000000000000000000000000000000000000000000016080"),
            CallKind::Create2,
        )]);

        let params = build_safe_tx_params(safe, MULTISEND_CALL_ONLY_V1_4_1, &txs).unwrap();
        assert_eq!(params.to, deployer);
        assert_eq!(params.operation, SafeOperation::Call);
    }

    #[test]
    fn rejects_sender_mismatch() {
        let safe = address!("1111111111111111111111111111111111111111");
        let other = address!("9999999999999999999999999999999999999999");
        let target = address!("2222222222222222222222222222222222222222");
        let txs =
            VecDeque::from([call_tx(other, target, U256::ZERO, Bytes::new(), CallKind::Call)]);

        let err = build_safe_tx_params(safe, MULTISEND_CALL_ONLY_V1_4_1, &txs).unwrap_err();
        assert!(err.to_string().contains("expected Safe"), "unexpected error: {err}");
    }

    #[test]
    fn cli_safe_requires_broadcast_and_rejects_conflicts() {
        let safe = "0x1111111111111111111111111111111111111111";

        // Missing --broadcast
        let err = ScriptArgs::try_parse_from(["script", "Script.s.sol", "--safe", safe])
            .unwrap_err()
            .to_string();
        assert!(err.contains("--broadcast"), "unexpected error: {err}");

        // Valid with --broadcast
        let args = ScriptArgs::try_parse_from([
            "script",
            "Script.s.sol",
            "--safe",
            safe,
            "--broadcast",
            "--safe-nonce",
            "7",
            "--safe-origin",
            "my-script",
        ])
        .unwrap();
        assert_eq!(args.safe.safe, Some(address!("1111111111111111111111111111111111111111")));
        assert_eq!(args.safe.safe_nonce, Some(U256::from(7u64)));
        assert_eq!(args.safe.safe_origin.as_deref(), Some("my-script"));

        // Conflicting flags
        for flag in ["--resume", "--verify", "--unlocked", "--batch", "--multi", "--start-fresh"] {
            let err = ScriptArgs::try_parse_from([
                "script",
                "Script.s.sol",
                "--safe",
                safe,
                "--broadcast",
                flag,
            ])
            .unwrap_err()
            .to_string();
            assert!(
                err.contains("cannot be used with"),
                "expected conflict for {flag}, got: {err}"
            );
        }

        // Auxiliary Safe options require --safe
        let err = ScriptArgs::try_parse_from([
            "script",
            "Script.s.sol",
            "--broadcast",
            "--safe-nonce",
            "1",
        ])
        .unwrap_err()
        .to_string();
        assert!(err.contains("--safe"), "unexpected error: {err}");
    }
}
