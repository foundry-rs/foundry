//! Signed approvals: ERC-2612 permits and Permit2 allowance permits.

use crate::{
    cmd::{
        permit2::{IPermit2, PermitDetails, PermitSingle},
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
    Address, B256, U256,
    aliases::{U48, U160},
    hex,
};
use alloy_provider::Provider;
use alloy_signer::{Signature, Signer};
use alloy_sol_types::{Eip712Domain, SolCall, sol};
use clap::Args;
use eyre::{Result, WrapErr, ensure};
use foundry_cli::{
    json::{print_json_success, print_scalar},
    utils::{LoadConfig, get_provider, parse_uint},
};
use foundry_common::{
    FoundryTransactionBuilder,
    fmt::{UIfmt, UIfmtReceiptExt},
    provider::ProviderBuilder,
    shell,
};
use foundry_config::Config;
use foundry_wallets::WalletSigner;
use serde::Serialize;
use serde_json::json;
use std::str::FromStr;
use tempo_alloy::TempoNetwork;

sol! {
    #[sol(rpc)]
    interface IERC2612 {
        function name() external view returns (string);
        function nonces(address owner) external view returns (uint256);
        function DOMAIN_SEPARATOR() external view returns (bytes32);
        function eip712Domain() external view returns (
            bytes1 fields, string name, string version, uint256 chainId,
            address verifyingContract, bytes32 salt, uint256[] extensions
        );
    }

    function permit(address owner, address spender, uint256 value, uint256 deadline,
        uint8 v, bytes32 r, bytes32 s) external;

    #[derive(Serialize)]
    struct Permit {
        address owner;
        address spender;
        uint256 value;
        uint256 nonce;
        uint256 deadline;
    }
}

/// The contract that verifies a permit signature and the domain it is signed for.
#[derive(Debug, Clone)]
pub(crate) enum PermitKind {
    /// An ERC-2612 permit, verified by the token itself.
    Erc2612 { domain_name: Option<String>, domain_version: Option<String> },
    /// A Permit2 `PermitSingle`, verified by the Permit2 contract.
    Permit2 { permit2: Address, amount: U160, expiration: U48 },
}

impl PermitKind {
    const fn name(&self) -> &'static str {
        match self {
            Self::Erc2612 { .. } => "ERC-2612 permits",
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

/// Arguments for signing and submitting an ERC-2612 permit.
#[derive(Debug, Clone, Args)]
pub struct PermitArgs {
    /// The ERC-2612 token contract address.
    #[arg(value_parser = NameOrAddress::from_str)]
    token: NameOrAddress,
    /// The spender authorized by the permit.
    #[arg(value_parser = NameOrAddress::from_str)]
    spender: NameOrAddress,
    /// The allowance to set, in raw token units.
    #[arg(value_parser = parse_uint::<U256>)]
    amount: U256,
    /// Absolute Unix timestamp in seconds after which the permit cannot be submitted.
    #[arg(long, value_parser = parse_uint::<U256>)]
    deadline: U256,
    /// Override the EIP-712 domain name.
    #[arg(long)]
    domain_name: Option<String>,
    /// Override the EIP-712 domain version (fallback: "1").
    #[arg(long)]
    domain_version: Option<String>,
    /// Submit the permit transaction using the signing wallet.
    #[arg(long)]
    broadcast: bool,
    #[command(flatten)]
    send_tx: SendTxOpts,
    #[command(flatten)]
    tx: TxParams,
}

impl PermitArgs {
    pub(super) async fn run(self) -> Result<()> {
        self.into_request().run().await
    }

    fn into_request(self) -> PermitRequest {
        PermitRequest {
            token: self.token,
            spender: self.spender,
            amount: self.amount,
            deadline: self.deadline,
            broadcast: self.broadcast,
            send_tx: self.send_tx,
            tx: self.tx,
            kind: PermitKind::Erc2612 {
                domain_name: self.domain_name,
                domain_version: self.domain_version,
            },
        }
    }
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
            tempo::resolve_transaction_network_and_signer(&self.tx.tempo, &self.send_tx.eth)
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
        let domain = match &self.kind {
            PermitKind::Erc2612 { domain_name, domain_version } => {
                let (name, version) = (domain_name.as_deref(), domain_version.as_deref());
                erc2612_domain(&provider, token, chain_id, name, version).await?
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
            PermitKind::Erc2612 { .. } => {
                let nonce = IERC2612::new(token, &provider)
                    .nonces(owner)
                    .call()
                    .await
                    .wrap_err("Could not read ERC-2612 nonces(owner)")?;
                let permit =
                    Permit { owner, spender, value: self.amount, nonce, deadline: self.deadline };
                (nonce, TypedData::from_struct(&permit, Some(domain)), None)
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
            None => (
                token,
                permitCall {
                    owner,
                    spender,
                    value: self.amount,
                    deadline: self.deadline,
                    v: signature.v_byte(),
                    r: signature.r().into(),
                    s: signature.s().into(),
                }
                .abi_encode(),
            ),
        };
        if self.broadcast {
            let send = SendTxArgs::contract_call(target.into(), calldata, self.send_tx, self.tx);
            return if let Some(browser) = browser {
                send.run_generic_with_browser::<N>(browser).await
            } else {
                send.run_generic::<N>(wallet, None).await
            };
        }
        if shell::is_json() {
            // Permit2 calls the allowance `amount`; ERC-2612 calls it `value`.
            let amount_key = match self.kind {
                PermitKind::Erc2612 { .. } => "value",
                PermitKind::Permit2 { .. } => "amount",
            };
            let mut output = json!({
                "token": token, "owner": owner, "spender": spender,
                amount_key: self.amount.to_string(), "nonce": nonce.to_string(),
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

    fn ensure_broadcast_options(&self) -> Result<()> {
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

/// Resolves an ERC-2612 token's EIP-712 domain and checks it against `DOMAIN_SEPARATOR()`.
async fn erc2612_domain<N: Network>(
    provider: &impl Provider<N>,
    token: Address,
    chain_id: U256,
    domain_name: Option<&str>,
    domain_version: Option<&str>,
) -> Result<Eip712Domain> {
    let contract = IERC2612::new(token, provider);
    let separator = contract
        .DOMAIN_SEPARATOR()
        .call()
        .await
        .wrap_err("Could not read ERC-2612 DOMAIN_SEPARATOR()")?;
    let mut domain = match contract.eip712Domain().call().await {
        Ok(domain) => discovered_domain(domain)?,
        Err(_) => Eip712Domain {
            name: Some(
                match domain_name {
                    Some(name) => name.to_string(),
                    None => contract
                        .name()
                        .call()
                        .await
                        .wrap_err("Could not read name(); supply --domain-name")?,
                }
                .into(),
            ),
            version: Some("1".into()),
            chain_id: Some(chain_id),
            verifying_contract: Some(token),
            ..Default::default()
        },
    };
    if let Some(name) = domain_name {
        domain.name = Some(name.to_string().into());
    }
    if let Some(version) = domain_version {
        domain.version = Some(version.to_string().into());
    }
    validate_domain(&domain, separator, chain_id, token)?;
    Ok(domain)
}

/// Builds the Permit2 EIP-712 domain and checks that the contract at `permit2` uses it.
pub(crate) async fn permit2_domain<N: Network>(
    provider: &impl Provider<N>,
    permit2: Address,
    chain_id: U256,
) -> Result<Eip712Domain> {
    let domain = Eip712Domain {
        name: Some("Permit2".into()),
        chain_id: Some(chain_id),
        verifying_contract: Some(permit2),
        ..Default::default()
    };
    let separator =
        IPermit2::new(permit2, provider).DOMAIN_SEPARATOR().call().await.wrap_err_with(|| {
            format!("Could not read DOMAIN_SEPARATOR() from Permit2 at {permit2}; set --permit2")
        })?;
    ensure!(
        domain.separator() == separator,
        "The contract at {permit2} does not use the Permit2 EIP-712 domain; set --permit2"
    );
    Ok(domain)
}

fn discovered_domain(domain: IERC2612::eip712DomainReturn) -> Result<Eip712Domain> {
    let fields = domain.fields[0];
    ensure!(
        fields & !0x1f == 0 && domain.extensions.is_empty(),
        "Unsupported EIP-712 domain fields or extensions"
    );
    Ok(Eip712Domain {
        name: (fields & 1 != 0).then(|| domain.name.into()),
        version: (fields & 2 != 0).then(|| domain.version.into()),
        chain_id: (fields & 4 != 0).then_some(domain.chainId),
        verifying_contract: (fields & 8 != 0).then_some(domain.verifyingContract),
        salt: (fields & 16 != 0).then_some(domain.salt),
    })
}

fn validate_domain(
    domain: &Eip712Domain,
    separator: B256,
    chain_id: U256,
    token: Address,
) -> Result<()> {
    ensure!(
        domain.chain_id.is_none_or(|id| id == chain_id),
        "EIP-712 domain chain ID does not match the RPC chain"
    );
    ensure!(
        domain.verifying_contract.is_none_or(|address| address == token),
        "EIP-712 domain verifying contract does not match the token"
    );
    ensure!(
        domain.separator() == separator,
        "EIP-712 domain does not match DOMAIN_SEPARATOR(); check --domain-name and --domain-version"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cmd::erc20::Erc20Subcommand;
    use clap::Parser;

    #[test]
    fn permit_requires_explicit_deadline_and_valid_amount() {
        let args = [
            "erc20",
            "permit",
            "0x0000000000000000000000000000000000000001",
            "0x0000000000000000000000000000000000000002",
            "123",
        ];
        assert!(Erc20Subcommand::try_parse_from(args).is_err());
        assert!(
            Erc20Subcommand::try_parse_from(args.into_iter().chain(["--deadline", "4000000000"]))
                .is_ok()
        );
        let mut invalid = args;
        invalid[4] = "-1";
        assert!(
            Erc20Subcommand::try_parse_from(
                invalid.into_iter().chain(["--deadline", "4000000000"])
            )
            .is_err()
        );
    }

    #[test]
    fn permit_requires_broadcast_for_transaction_options() {
        let base = [
            "erc20",
            "permit",
            "0x0000000000000000000000000000000000000001",
            "0x0000000000000000000000000000000000000002",
            "123",
            "--deadline",
            "4000000000",
        ];
        for option in [["--async", ""], ["--nonce", "1"], ["--gas-limit", "21000"]] {
            let args = base.into_iter().chain(option.into_iter().filter(|value| !value.is_empty()));
            let Erc20Subcommand::Permit(args) = Erc20Subcommand::try_parse_from(args).unwrap()
            else {
                unreachable!()
            };
            assert_eq!(
                args.into_request().ensure_broadcast_options().unwrap_err().to_string(),
                "Transaction options require --broadcast"
            );
        }

        let args = base.into_iter().chain(["--async", "--broadcast"]);
        let Erc20Subcommand::Permit(args) = Erc20Subcommand::try_parse_from(args).unwrap() else {
            unreachable!()
        };
        assert!(args.into_request().ensure_broadcast_options().is_ok());
    }

    #[test]
    fn domain_discovery_respects_fields_and_salt() {
        let domain = discovered_domain(IERC2612::eip712DomainReturn {
            fields: [0x14].into(),
            name: "ignored".into(),
            version: "ignored".into(),
            chainId: U256::ONE,
            verifyingContract: Address::ZERO,
            salt: B256::repeat_byte(42),
            extensions: vec![],
        })
        .unwrap();
        assert_eq!(
            domain,
            Eip712Domain {
                chain_id: Some(U256::ONE),
                salt: Some(B256::repeat_byte(42)),
                ..Default::default()
            }
        );
    }

    #[test]
    fn domain_discovery_rejects_extensions_and_unknown_fields() {
        for (fields, extensions) in [(0x20, vec![]), (0x0f, vec![U256::ONE])] {
            assert!(
                discovered_domain(IERC2612::eip712DomainReturn {
                    fields: [fields].into(),
                    name: String::new(),
                    version: String::new(),
                    chainId: U256::ZERO,
                    verifyingContract: Address::ZERO,
                    salt: B256::ZERO,
                    extensions,
                })
                .is_err()
            );
        }
    }

    #[test]
    fn domain_validation_rejects_mismatched_separator_chain_and_contract() {
        let chain = U256::ONE;
        let token = Address::repeat_byte(1);
        let domain = Eip712Domain {
            name: Some("Token".into()),
            version: Some("2".into()),
            chain_id: Some(chain),
            verifying_contract: Some(token),
            ..Default::default()
        };
        let separator = domain.separator();
        assert!(validate_domain(&domain, separator, chain, token).is_ok());
        assert!(validate_domain(&domain, B256::ZERO, chain, token).is_err());
        assert!(validate_domain(&domain, separator, U256::from(2), token).is_err());
        assert!(validate_domain(&domain, separator, chain, Address::ZERO).is_err());
    }
}
