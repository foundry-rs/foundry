//! ERC-2612 and DAI-style permits.

use crate::{
    cmd::permit::{PermitKind, PermitRequest},
    tx::{SendTxOpts, TxParams},
};
use alloy_ens::NameOrAddress;
use alloy_network::Network;
use alloy_primitives::{Address, B256, U256};
use alloy_provider::Provider;
use alloy_sol_types::{Eip712Domain, sol};
use clap::Args;
use eyre::{Result, WrapErr, ensure};
use foundry_cli::utils::parse_uint;
use serde::Serialize;
use std::str::FromStr;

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
        // Polygon PoS DAI names these differently.
        function getDomainSeperator() external view returns (bytes32);
        function getNonce(address user) external view returns (uint256);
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

    /// DAI's permit, which sets an unlimited or zero allowance.
    interface IDai {
        #[derive(Serialize)]
        struct Permit {
            address holder;
            address spender;
            uint256 nonce;
            uint256 expiry;
            bool allowed;
        }

        function permit(address holder, address spender, uint256 nonce, uint256 expiry,
            bool allowed, uint8 v, bytes32 r, bytes32 s) external;
    }
}

/// Arguments for signing and submitting an ERC-2612 or DAI-style permit.
#[derive(Debug, Clone, Args)]
pub struct PermitArgs {
    /// The token contract address.
    #[arg(value_parser = NameOrAddress::from_str)]
    token: NameOrAddress,
    /// The spender authorized by the permit.
    #[arg(value_parser = NameOrAddress::from_str)]
    spender: NameOrAddress,
    /// The allowance to set, in raw token units.
    ///
    /// With --dai, 0 revokes the allowance and the maximum uint256 grants an unlimited one.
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
    /// Sign a DAI-style permit, which sets an unlimited or zero allowance.
    ///
    /// The deadline becomes DAI's expiry, where 0 means the permit never expires.
    #[arg(long)]
    dai: bool,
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
        self.into_request()?.run().await
    }

    fn into_request(self) -> Result<PermitRequest> {
        let (domain_name, domain_version) = (self.domain_name, self.domain_version);
        let kind = if self.dai {
            // Reject other amounts rather than widen a finite allowance to an unlimited one.
            ensure!(
                self.amount.is_zero() || self.amount == U256::MAX,
                "DAI-style permits set an unlimited or zero allowance; pass $(cast max-uint) or 0"
            );
            PermitKind::Dai { domain_name, domain_version, allowed: !self.amount.is_zero() }
        } else {
            PermitKind::Erc2612 { domain_name, domain_version }
        };
        Ok(PermitRequest {
            token: self.token,
            spender: self.spender,
            amount: self.amount,
            deadline: self.deadline,
            broadcast: self.broadcast,
            send_tx: self.send_tx,
            tx: self.tx,
            kind,
        })
    }
}

/// Resolves an ERC-2612 token's EIP-712 domain and checks it against `DOMAIN_SEPARATOR()`.
///
/// For a DAI-style permit, the separator may come from Polygon PoS DAI's `getDomainSeperator()`.
pub(crate) async fn erc2612_domain<N: Network>(
    provider: &impl Provider<N>,
    token: Address,
    chain_id: U256,
    domain_name: Option<&str>,
    domain_version: Option<&str>,
    dai: bool,
) -> Result<Eip712Domain> {
    let contract = IERC2612::new(token, provider);
    let separator = match contract.DOMAIN_SEPARATOR().call().await {
        Err(err) if dai => contract.getDomainSeperator().call().await.map_err(|_| err),
        separator => separator,
    }
    .wrap_err("Could not read ERC-2612 DOMAIN_SEPARATOR()")?;
    let eip5267 = contract.eip712Domain().call().await;
    let discovered = eip5267.is_ok();
    let mut domain = match eip5267 {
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
    // Polygon PoS bridged tokens put the chain ID in the salt instead of a chainId field.
    let salted = Eip712Domain { chain_id: None, salt: Some(chain_id.into()), ..domain.clone() };
    if !discovered && salted.separator() == separator {
        domain = salted;
    }
    validate_domain(&domain, separator, chain_id, token)?;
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
                args.into_request().unwrap().ensure_broadcast_options().unwrap_err().to_string(),
                "Transaction options require --broadcast"
            );
        }

        let args = base.into_iter().chain(["--async", "--broadcast"]);
        let Erc20Subcommand::Permit(args) = Erc20Subcommand::try_parse_from(args).unwrap() else {
            unreachable!()
        };
        assert!(args.into_request().unwrap().ensure_broadcast_options().is_ok());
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
