//! Signing and submitting permits: ERC-2612, DAI-style, and Permit2 allowance permits.

use crate::{
    cmd::{
        erc20::permit::{IDai, IERC2612, Permit, erc2612_domain, permitCall},
        permit2::{IPermit2, PermitDetails, PermitSingle, permit2_domain},
        send::SendTxArgs,
    },
    tempo,
    tx::{SendTxOpts, TxParams},
};
use alloy_consensus::{SignableTransaction, Signed};
use alloy_dyn_abi::TypedData;
use alloy_ens::NameOrAddress;
use alloy_network::{Ethereum, Network};
use alloy_primitives::{
    Address, U256,
    aliases::{U48, U160},
    hex,
};
use alloy_provider::Provider;
use alloy_signer::{Signature, Signer};
use alloy_sol_types::SolCall;
use eyre::{Result, WrapErr, ensure};
use foundry_cli::{
    json::{print_json_success, print_scalar},
    utils::{LoadConfig, get_provider},
};
use foundry_common::{
    FoundryTransactionBuilder,
    fmt::{UIfmt, UIfmtReceiptExt},
    provider::ProviderBuilder,
    shell,
};
use foundry_config::Config;
use foundry_wallets::WalletSigner;
use serde_json::json;
use tempo_alloy::TempoNetwork;

/// The contract that verifies a permit signature and the domain it is signed for.
#[derive(Debug, Clone)]
pub(crate) enum PermitKind {
    /// An ERC-2612 permit, verified by the token itself.
    Erc2612 { domain_name: Option<String>, domain_version: Option<String> },
    /// A DAI-style permit, verified by the token itself, that sets an unlimited or zero allowance.
    Dai { domain_name: Option<String>, domain_version: Option<String>, allowed: bool },
    /// A Permit2 `PermitSingle`, verified by the Permit2 contract.
    Permit2 { permit2: Address, amount: U160, expiration: U48 },
}

impl PermitKind {
    const fn name(&self) -> &'static str {
        match self {
            Self::Erc2612 { .. } => "ERC-2612 permits",
            Self::Dai { .. } => "DAI-style permits",
            Self::Permit2 { .. } => "Permit2 permits",
        }
    }
}

/// A permit to sign, and optionally submit, with the command's wallet.
#[derive(Debug, Clone)]
pub(crate) struct PermitRequest {
    pub(crate) token: NameOrAddress,
    pub(crate) spender: NameOrAddress,
    pub(crate) amount: U256,
    pub(crate) deadline: U256,
    pub(crate) broadcast: bool,
    pub(crate) send_tx: SendTxOpts,
    pub(crate) tx: TxParams,
    pub(crate) kind: PermitKind,
}

impl PermitRequest {
    pub(crate) async fn run(self) -> Result<()> {
        self.ensure_broadcast_options()?;
        // The permit is signed before its transaction is built, so reject Tempo options first.
        ensure!(
            !self.send_tx.browser.browser || !self.tx.tempo.is_tempo(),
            foundry_common::tempo::BROWSER_TEMPO_OPTIONS_ERROR
        );
        let name = self.kind.name();
        ensure!(self.tx.tempo.session_id()?.is_none(), "Tempo sessions cannot sign {name}");
        tempo::ensure_no_pq_key(&self.tx.tempo, &format!("{name}, which need an ECDSA signature"))?;
        let config = self.send_tx.eth.load_config()?;
        let provider = get_provider(&config)?;
        let rpc_chain_id = provider.get_chain_id().await?;
        ensure!(
            config.chain.is_none_or(|chain| chain.id() == rpc_chain_id),
            "Configured chain does not match the RPC chain"
        );
        let (network, _, signer, access_key) =
            tempo::resolve_transaction_network_and_signer_with_config(
                &self.tx.tempo,
                &self.send_tx.eth,
                &config,
            )
            .await?;
        ensure!(
            access_key.is_none(),
            "Tempo access keys cannot sign {name}; use a root account signer"
        );
        if network.is_tempo() {
            self.run_generic::<TempoNetwork>(signer, config, rpc_chain_id).await
        } else {
            self.run_generic::<Ethereum>(signer, config, rpc_chain_id).await
        }
    }

    async fn run_generic<N: Network>(
        self,
        pre_resolved_signer: Option<WalletSigner>,
        config: Config,
        rpc_chain_id: u64,
    ) -> Result<()>
    where
        N::TxEnvelope: From<Signed<N::UnsignedTx>>,
        N::UnsignedTx: SignableTransaction<Signature>,
        N::TransactionRequest: FoundryTransactionBuilder<N>,
        N::ReceiptResponse: UIfmt + UIfmtReceiptExt,
    {
        let provider = ProviderBuilder::<N>::from_config(&config)?.build()?;
        let token = self.token.resolve(&provider).await?;
        let spender = self.spender.resolve(&provider).await?;
        let chain_id = U256::from(rpc_chain_id);
        let dai = matches!(self.kind, PermitKind::Dai { .. });
        let domain = match &self.kind {
            PermitKind::Erc2612 { domain_name, domain_version }
            | PermitKind::Dai { domain_name, domain_version, .. } => {
                let (name, version) = (domain_name.as_deref(), domain_version.as_deref());
                erc2612_domain(&provider, token, chain_id, name, version, dai).await?
            }
            PermitKind::Permit2 { permit2, .. } => {
                permit2_domain(&provider, *permit2, chain_id).await?
            }
        };

        let browser = self.send_tx.browser.run::<N>().await?;
        if let Some(browser) = &browser
            && domain.chain_id.is_some()
            && browser.chain_id() != rpc_chain_id
        {
            browser.switch_chain(rpc_chain_id).await?;
        }
        let wallet = if browser.is_none() {
            Some(match pre_resolved_signer {
                Some(signer) => signer,
                None => self.send_tx.eth.wallet.signer().await?,
            })
        } else {
            None
        };
        let owner = browser
            .as_ref()
            .map(|wallet| wallet.address())
            .unwrap_or_else(|| wallet.as_ref().expect("signer resolved").address());
        ensure!(
            self.send_tx.eth.wallet.from.is_none_or(|from| from == owner),
            "--from must match the permit signing wallet"
        );
        let (nonce, typed_data, permit2_call) = match &self.kind {
            PermitKind::Erc2612 { .. } | PermitKind::Dai { .. } => {
                let contract = IERC2612::new(token, &provider);
                let nonce = match contract.nonces(owner).call().await {
                    Err(err) if dai => contract.getNonce(owner).call().await.map_err(|_| err),
                    nonce => nonce,
                }
                .wrap_err("Could not read ERC-2612 nonces(owner)")?;
                let typed_data = if let PermitKind::Dai { allowed, .. } = self.kind {
                    let expiry = self.deadline;
                    let permit = IDai::Permit { holder: owner, spender, nonce, expiry, allowed };
                    TypedData::from_struct(&permit, Some(domain))
                } else {
                    let (value, deadline) = (self.amount, self.deadline);
                    let permit = Permit { owner, spender, value, nonce, deadline };
                    TypedData::from_struct(&permit, Some(domain))
                };
                (nonce, typed_data, None)
            }
            PermitKind::Permit2 { permit2, amount, expiration } => {
                let nonce = IPermit2::new(*permit2, &provider)
                    .allowance(owner, token, spender)
                    .call()
                    .await
                    .wrap_err("Could not read Permit2 allowance(owner, token, spender)")?
                    .nonce;
                let details =
                    PermitDetails { token, amount: *amount, expiration: *expiration, nonce };
                let permit = PermitSingle { details, spender, sigDeadline: self.deadline };
                let typed_data = TypedData::from_struct(&permit, Some(domain));
                (U256::from(nonce), typed_data, Some((*permit2, permit)))
            }
        };
        let signature = if let Some(browser) = &browser {
            browser.sign_dynamic_typed_data(&typed_data).await?
        } else {
            wallet.as_ref().expect("signer resolved").sign_dynamic_typed_data(&typed_data).await?
        };
        let (target, calldata) = match permit2_call {
            Some((permit2, permit_single)) => {
                let signature = signature.as_bytes().into();
                let call = IPermit2::permitCall { owner, permitSingle: permit_single, signature };
                (permit2, call.abi_encode())
            }
            None => {
                let (v, r, s) = (signature.v_byte(), signature.r().into(), signature.s().into());
                let calldata = if let PermitKind::Dai { allowed, .. } = self.kind {
                    let expiry = self.deadline;
                    IDai::permitCall { holder: owner, spender, nonce, expiry, allowed, v, r, s }
                        .abi_encode()
                } else {
                    let (value, deadline) = (self.amount, self.deadline);
                    permitCall { owner, spender, value, deadline, v, r, s }.abi_encode()
                };
                (token, calldata)
            }
        };
        if self.broadcast {
            let send = SendTxArgs::contract_call(target.into(), calldata, self.send_tx, self.tx);
            return if let Some(browser) = browser {
                send.run_generic_with_browser::<N>(Some(config), browser).await
            } else {
                send.run_generic::<N>(Some(config), wallet, None).await
            };
        }
        if shell::is_json() {
            // Each permit names the allowance as its signed struct does.
            let (amount_key, amount) = match self.kind {
                PermitKind::Erc2612 { .. } => ("value", json!(self.amount.to_string())),
                PermitKind::Dai { allowed, .. } => ("allowed", json!(allowed)),
                PermitKind::Permit2 { .. } => ("amount", json!(self.amount.to_string())),
            };
            let mut output = json!({
                "token": token, "owner": owner, "spender": spender,
                amount_key: amount, "nonce": nonce.to_string(),
                "deadline": self.deadline.to_string(),
                "signature": hex::encode_prefixed(signature.as_bytes()),
                "calldata": hex::encode_prefixed(calldata), "typed_data": typed_data,
            });
            if let PermitKind::Permit2 { permit2, expiration, .. } = self.kind {
                output["permit2"] = json!(permit2);
                output["expiration"] = json!(expiration.to_string());
            }
            print_json_success(output)?;
        } else {
            print_scalar(hex::encode_prefixed(signature.as_bytes()))?;
        }
        Ok(())
    }

    pub(super) fn ensure_broadcast_options(&self) -> Result<()> {
        let send_options = self.send_tx.cast_async
            || self.send_tx.sync
            || self.send_tx.confirmations != 1
            || self.send_tx.timeout.is_some()
            || self.send_tx.poll_interval.is_some();
        let transaction_options = self.tx.gas_limit.is_some()
            || self.tx.gas_price.is_some()
            || self.tx.priority_gas_price.is_some()
            || self.tx.nonce.is_some()
            || self.tx.tempo.is_tempo()
            || self.tx.tempo.session_id()?.is_some()
            || self.tx.tempo.lanes_file.is_some();
        ensure!(
            self.broadcast || !(send_options || transaction_options),
            "Transaction options require --broadcast"
        );
        Ok(())
    }
}
