use std::str::FromStr;

use super::TempoOpts;
use crate::utils::{parse_ether_value, parse_json, parse_uint};
use alloy_eips::{eip2930::AccessList, eip7702::SignedAuthorization};
use alloy_network::{Network, TransactionBuilder};
use alloy_primitives::{Address, U64, U256, hex};
use alloy_rlp::decode_exact;
use clap::Parser;
use foundry_common::FoundryTransactionBuilder;

/// CLI helper to parse an EIP-7702 authorization list.
/// Can be either a hex-encoded signed authorization or an address.
#[derive(Clone, Debug)]
pub enum CliAuthorizationList {
    /// If an address is provided, we sign the authorization delegating to provided address.
    Address(Address),
    /// If RLP-encoded authorization is provided, we decode it and attach to transaction.
    Signed(SignedAuthorization),
}

impl FromStr for CliAuthorizationList {
    type Err = eyre::Error;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        if let Ok(addr) = Address::from_str(s) {
            return Ok(Self::Address(addr));
        }
        let auth = decode_exact::<SignedAuthorization>(hex::decode(s)?)
            .map_err(|err| eyre::eyre!("Failed to decode authorization: {err}"))?;
        auth.signature().map_err(|err| eyre::eyre!("Invalid authorization signature: {err}"))?;
        Ok(Self::Signed(auth))
    }
}

#[derive(Clone, Debug, Parser)]
#[command(next_help_heading = "Transaction options")]
pub struct TransactionOpts {
    /// Gas limit for the transaction.
    #[arg(long, env = "ETH_GAS_LIMIT", value_parser = parse_uint::<U256>)]
    pub gas_limit: Option<U256>,

    /// Gas price for legacy transactions, or max fee per gas for EIP1559 transactions, either
    /// specified in wei, or as a string with a unit type.
    ///
    /// Examples: 1ether, 10gwei, 0.01ether
    #[arg(
        long,
        env = "ETH_GAS_PRICE",
        value_parser = parse_ether_value,
        value_name = "PRICE"
    )]
    pub gas_price: Option<U256>,

    /// Max priority fee per gas for EIP1559 transactions.
    #[arg(
        long,
        env = "ETH_PRIORITY_GAS_PRICE",
        value_parser = parse_ether_value,
        value_name = "PRICE"
    )]
    pub priority_gas_price: Option<U256>,

    /// Ether to send in the transaction, either specified in wei, or as a string with a unit type.
    ///
    ///
    ///
    /// Examples: 1ether, 10gwei, 0.01ether
    #[arg(long, value_parser = parse_ether_value)]
    pub value: Option<U256>,

    /// Nonce for the transaction.
    #[arg(long, value_parser = parse_uint::<U64>)]
    pub nonce: Option<U64>,

    /// Send a legacy transaction instead of an EIP1559 transaction.
    ///
    /// This is automatically enabled for common networks without EIP1559.
    #[arg(long)]
    pub legacy: bool,

    /// Send a blob transaction using EIP-7594 (PeerDAS) format.
    ///
    /// Note: Use with `--eip4844` for the legacy EIP-4844 format.
    #[arg(long, conflicts_with = "legacy")]
    pub blob: bool,

    /// Send a blob transaction using EIP-4844 (legacy) format instead of EIP-7594. Must be used
    /// with `--blob`.
    #[arg(long, conflicts_with = "legacy", requires = "blob")]
    pub eip4844: bool,

    /// Gas price for EIP-7594/EIP-4844 blob transaction.
    #[arg(long, conflicts_with = "legacy", value_parser = parse_ether_value, env = "ETH_BLOB_GAS_PRICE", value_name = "BLOB_PRICE")]
    pub blob_gas_price: Option<U256>,

    /// EIP-7702 authorization list.
    ///
    /// Can be either a hex-encoded signed authorization or an address.
    #[arg(long, conflicts_with_all = &["legacy", "blob"])]
    pub auth: Vec<CliAuthorizationList>,

    /// EIP-2930 access list.
    ///
    /// Accepts either a JSON-encoded access list or an empty value to create the access list
    /// via an RPC call to `eth_createAccessList`. To retrieve only the access list portion, use
    /// the `cast access-list` command.
    #[arg(long, value_parser = parse_json::<AccessList>)]
    pub access_list: Option<Option<AccessList>>,

    #[command(flatten)]
    pub tempo: TempoOpts,
}

impl TransactionOpts {
    /// Applies gas, value, fee, and network-specific options to a transaction request.
    pub fn apply<N: Network>(&self, tx: &mut N::TransactionRequest, legacy: bool)
    where
        N::TransactionRequest: FoundryTransactionBuilder<N>,
    {
        if let Some(gas_limit) = self.gas_limit {
            tx.set_gas_limit(gas_limit.to());
        }

        if let Some(value) = self.value {
            tx.set_value(value);
        }

        if let Some(gas_price) = self.gas_price {
            if legacy {
                tx.set_gas_price(gas_price.to());
            } else {
                tx.set_max_fee_per_gas(gas_price.to());
            }
        }

        if !legacy && let Some(priority_fee) = self.priority_gas_price {
            tx.set_max_priority_fee_per_gas(priority_fee.to());
        }

        if let Some(max_blob_fee) = self.blob_gas_price {
            tx.set_max_fee_per_blob_gas(max_blob_fee.to())
        }

        // set network-specific options
        self.tempo.apply::<N>(tx, self.nonce.map(|n| n.to()));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy_eips::eip7702::Authorization;

    #[test]
    fn parse_priority_gas_tx_opts() {
        let args: TransactionOpts =
            TransactionOpts::parse_from(["foundry-cli", "--priority-gas-price", "100"]);
        assert!(args.priority_gas_price.is_some());
    }

    #[test]
    fn parse_signed_authorization_rejects_invalid_parity() {
        let auth = |y_parity| {
            let auth = Authorization { chain_id: U256::from(1), address: Address::ZERO, nonce: 0 };
            hex::encode(alloy_rlp::encode(SignedAuthorization::new_unchecked(
                auth,
                y_parity,
                U256::from(1),
                U256::from(1),
            )))
        };

        assert!(matches!(auth(1).parse(), Ok(CliAuthorizationList::Signed(_))));
        assert_eq!(
            auth(27).parse::<CliAuthorizationList>().unwrap_err().to_string(),
            "Invalid authorization signature: invalid parity: 27"
        );
        // Bytes after the signed authorization must not be ignored.
        assert_eq!(
            format!("{}00", auth(1)).parse::<CliAuthorizationList>().unwrap_err().to_string(),
            "Failed to decode authorization: unexpected length"
        );
    }
}
