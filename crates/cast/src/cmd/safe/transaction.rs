use super::SafeRpcOpts;
use crate::{
    tempo,
    tx::{CastTxBuilder, apply_poll_interval, resolve_send_signer},
};
use alloy_consensus::{SignableTransaction, Signed};
use alloy_network::{Ethereum, EthereumWallet, Network, ReceiptResponse};
use alloy_primitives::{Address, B256, Bytes, hex};
use alloy_provider::{Provider, fillers::RecommendedFillers};
use alloy_rpc_types::Log;
use alloy_signer::Signature;
use clap::Args;
use eyre::{Context, Result, ensure};
use foundry_cli::{
    opts::{EthereumOpts, TransactionOpts},
    utils::{LoadConfig, resolve_lane},
};
use foundry_common::{FoundryTransactionBuilder, provider::ProviderBuilder};
use foundry_config::Config;
use foundry_wallets::{WalletOpts, WalletSigner};
use serde::Serialize;
use std::time::Duration;
use tempo_alloy::TempoNetwork;

/// Options for sending the onchain transaction of `cast safe create` and `cast safe execute`.
#[derive(Args, Debug)]
pub(super) struct SafeSendOpts {
    #[command(flatten)]
    pub(super) rpc: Box<SafeRpcOpts>,

    #[command(flatten)]
    wallet: Box<WalletOpts>,

    #[command(flatten)]
    tx: Box<TransactionOpts>,
}

pub(super) struct SafeSendResult {
    pub(super) tx_hash: B256,
    pub(super) logs: Vec<Log>,
}

impl SafeSendOpts {
    /// Sends a zero-value call of `data` to `to` and waits for its receipt.
    pub(super) async fn send(
        self,
        to: Address,
        data: Bytes,
        confirmations: u64,
        timeout: Option<u64>,
        poll_interval: Option<u64>,
    ) -> Result<SafeSendResult> {
        let Self { rpc, wallet, tx } = self;
        tempo::ensure_no_pq_key(&tx.tempo, "`cast safe create` or `cast safe execute`")?;
        let config = rpc.load_config()?;
        let eth = EthereumOpts { rpc: rpc.rpc, wallet: *wallet, ..Default::default() };
        let (network, _, signer, access_key) =
            tempo::resolve_transaction_network_and_signer_with_config(&tx.tempo, &eth, &config)
                .await?;
        ensure!(
            access_key.is_none(),
            "Tempo Accounts sessions are not yet supported by `cast safe create` or `cast safe execute`"
        );
        let call = SafeCall { to, data, confirmations, timeout, poll_interval };
        if network.is_tempo() {
            call.send::<TempoNetwork>(eth, *tx, signer, config).await
        } else {
            call.send::<Ethereum>(eth, *tx, signer, config).await
        }
    }
}

struct SafeCall {
    to: Address,
    data: Bytes,
    confirmations: u64,
    timeout: Option<u64>,
    poll_interval: Option<u64>,
}

impl SafeCall {
    async fn send<N>(
        self,
        eth: EthereumOpts,
        mut tx_opts: TransactionOpts,
        mut signer: Option<WalletSigner>,
        config: Config,
    ) -> Result<SafeSendResult>
    where
        N: Network + RecommendedFillers,
        N::TxEnvelope: From<Signed<N::UnsignedTx>>,
        N::UnsignedTx: SignableTransaction<Signature>,
        N::TransactionRequest: FoundryTransactionBuilder<N>,
        N::ReceiptResponse: Serialize,
    {
        ensure!(
            tx_opts.value.is_none_or(|value| value.is_zero()),
            "Safe outer transaction value must be zero"
        );
        ensure!(!tx_opts.blob, "blob transactions are not supported by `cast safe`");
        ensure!(
            tx_opts.auth.is_empty(),
            "EIP-7702 authorizations are not supported by `cast safe`"
        );
        ensure!(
            !tx_opts.tempo.has_sponsor_submission()
                && tx_opts.tempo.sponsor_url.is_none()
                && !tx_opts.tempo.print_sponsor_hash,
            "Tempo sponsorship is not yet supported by `cast safe create` or `cast safe execute`"
        );
        ensure!(
            tx_opts.tempo.session_id()?.is_none(),
            "Tempo Accounts sessions are not yet supported by `cast safe create` or `cast safe execute`"
        );

        let timeout = self.timeout.unwrap_or(config.transaction_timeout);
        resolve_lane(&mut tx_opts.tempo, &config.root)?;
        tempo::print_expires(tx_opts.tempo.resolve_expires())?;
        let account =
            tempo::resolve_account_signer::<N>(&tx_opts.tempo, &config, &eth.wallet, &mut signer)
                .await?;
        let (from, wallet) = if let Some(account) = &account {
            // The account's owners sign the transaction, not the provider's wallet.
            (account.sender(), EthereumWallet::default())
        } else {
            let (signer, from) = resolve_send_signer(signer, &eth).await?;
            (from, EthereumWallet::from(signer))
        };
        let provider = ProviderBuilder::<N>::from_config(&config)?.build_with_wallet(wallet)?;
        let mut builder = CastTxBuilder::new(&provider, tx_opts, &config)
            .await?
            .with_to(Some(self.to.into()))
            .await?
            .with_code_sig_and_args(None, Some(hex::encode_prefixed(self.data)), Vec::new())
            .await?;
        if let Some(account) = &account {
            account.prepare_request::<N>(builder.tx_mut());
        }
        apply_poll_interval(&provider, self.poll_interval, builder.chain().id());
        let (mut request, _) = builder.build(from).await?;
        let fee_provider = (!config.eth_rpc_curl).then_some(&provider);
        tempo::resolve_and_print_fee_token(fee_provider, &mut request, Some(from)).await?;

        let pending = if let Some(account) = &account {
            let raw_tx = request.sign_with_tempo_account(account).await?;
            provider.send_raw_transaction(&raw_tx).await?
        } else {
            provider.send_transaction(request).await?
        };
        let receipt = pending
            .with_required_confirmations(self.confirmations)
            .with_timeout(Some(Duration::from_secs(timeout)))
            .get_receipt()
            .await?;
        ensure!(receipt.status(), "Safe transaction reverted");
        let tx_hash = receipt.transaction_hash();
        let mut receipt = serde_json::to_value(receipt)?;
        let logs = serde_json::from_value(receipt["logs"].take())
            .wrap_err("invalid logs in transaction receipt")?;
        Ok(SafeSendResult { tx_hash, logs })
    }
}
