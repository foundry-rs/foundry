use std::str::FromStr;

use crate::{
    cmd::{
        erc20::{resolve, send},
        rpc_provider,
    },
    tx::{SendTxOpts, TxParams},
};
use alloy_eips::BlockId;
use alloy_ens::NameOrAddress;
use alloy_network::AnyNetwork;
use alloy_primitives::{B256, Bytes, U256};
use alloy_sol_types::sol;
use clap::Parser;
use eyre::{Result, ensure};
use foundry_cli::{json::print_scalar, opts::RpcOpts, utils::parse_uint};
use foundry_common::provider::RetryProvider;

sol! {
    #[sol(rpc)]
    interface IERC1155 {
        function uri(uint256 id) external view returns (string);
        function balanceOf(address account, uint256 id) external view returns (uint256);
        function isApprovedForAll(address account, address operator) external view returns (bool);
        function setApprovalForAll(address operator, bool approved) external;
        function safeTransferFrom(address from, address to, uint256 id, uint256 value, bytes data) external;
        function safeBatchTransferFrom(address from, address to, uint256[] ids, uint256[] values, bytes data) external;
    }
}

/// Interact with ERC-1155 multi-tokens.
#[derive(Debug, Parser, Clone)]
pub enum Erc1155Subcommand {
    /// Query how many units of a token an owner holds.
    Balance {
        /// The ERC-1155 contract address.
        #[arg(value_parser = NameOrAddress::from_str)]
        token: NameOrAddress,

        /// The owner to query the balance for.
        #[arg(value_parser = NameOrAddress::from_str)]
        owner: NameOrAddress,

        /// The token ID.
        #[arg(value_parser = parse_uint::<U256>)]
        id: U256,

        /// The block height to query at.
        #[arg(long, short = 'B')]
        block: Option<BlockId>,

        #[command(flatten)]
        rpc: RpcOpts,
    },

    /// Query the metadata URI of a token.
    ///
    /// Replaces `{id}` with the token ID as 64 lowercase hex digits, as ERC-1155 clients must.
    /// Use `cast call TOKEN 'uri(uint256)(string)' ID` for the raw template.
    Uri {
        /// The ERC-1155 contract address.
        #[arg(value_parser = NameOrAddress::from_str)]
        token: NameOrAddress,

        /// The token ID.
        #[arg(value_parser = parse_uint::<U256>)]
        id: U256,

        /// The block height to query at.
        #[arg(long, short = 'B')]
        block: Option<BlockId>,

        #[command(flatten)]
        rpc: RpcOpts,
    },

    /// Query whether an operator may manage all of an owner's tokens.
    IsApprovedForAll {
        /// The ERC-1155 contract address.
        #[arg(value_parser = NameOrAddress::from_str)]
        token: NameOrAddress,

        /// The owner address.
        #[arg(value_parser = NameOrAddress::from_str)]
        owner: NameOrAddress,

        /// The operator address.
        #[arg(value_parser = NameOrAddress::from_str)]
        operator: NameOrAddress,

        /// The block height to query at.
        #[arg(long, short = 'B')]
        block: Option<BlockId>,

        #[command(flatten)]
        rpc: RpcOpts,
    },

    /// Transfer units of one token with safeTransferFrom, which reverts unless a contract
    /// recipient accepts them.
    SafeTransferFrom {
        /// The ERC-1155 contract address.
        #[arg(value_parser = NameOrAddress::from_str)]
        token: NameOrAddress,

        /// The current owner.
        #[arg(value_parser = NameOrAddress::from_str)]
        owner: NameOrAddress,

        /// The recipient.
        #[arg(value_parser = NameOrAddress::from_str)]
        to: NameOrAddress,

        /// The token ID.
        #[arg(value_parser = parse_uint::<U256>)]
        id: U256,

        /// The number of units to transfer.
        #[arg(value_parser = parse_uint::<U256>)]
        amount: U256,

        /// Data passed to the recipient's onERC1155Received hook.
        #[arg(default_value = "0x")]
        data: Bytes,

        #[command(flatten)]
        send_tx: SendTxOpts,

        #[command(flatten)]
        tx: TxParams,
    },

    /// Transfer units of several tokens in one call with safeBatchTransferFrom, which reverts
    /// unless a contract recipient accepts them.
    SafeBatchTransferFrom {
        /// The ERC-1155 contract address.
        #[arg(value_parser = NameOrAddress::from_str)]
        token: NameOrAddress,

        /// The current owner.
        #[arg(value_parser = NameOrAddress::from_str)]
        owner: NameOrAddress,

        /// The recipient.
        #[arg(value_parser = NameOrAddress::from_str)]
        to: NameOrAddress,

        /// Comma-separated token IDs.
        #[arg(long, required = true, value_delimiter = ',', value_parser = parse_uint::<U256>)]
        ids: Vec<U256>,

        /// Comma-separated numbers of units, one per token ID.
        #[arg(long, required = true, value_delimiter = ',', value_parser = parse_uint::<U256>)]
        amounts: Vec<U256>,

        /// Data passed to the recipient's onERC1155BatchReceived hook.
        #[arg(default_value = "0x")]
        data: Bytes,

        #[command(flatten)]
        send_tx: SendTxOpts,

        #[command(flatten)]
        tx: TxParams,
    },

    /// Allow or revoke an operator for all of the sender's tokens.
    SetApprovalForAll {
        /// The ERC-1155 contract address.
        #[arg(value_parser = NameOrAddress::from_str)]
        token: NameOrAddress,

        /// The operator address.
        #[arg(value_parser = NameOrAddress::from_str)]
        operator: NameOrAddress,

        /// Whether to approve (`true`) or revoke (`false`) the operator.
        #[arg(action = clap::ArgAction::Set)]
        approved: bool,

        #[command(flatten)]
        send_tx: SendTxOpts,

        #[command(flatten)]
        tx: TxParams,
    },
}

impl Erc1155Subcommand {
    pub async fn run(self) -> Result<()> {
        match self {
            Self::Balance { token, owner, id, block, rpc } => {
                let (provider, token) = token_at(&rpc, token).await?;
                let owner = owner.resolve(&provider).await?;
                let balance =
                    token.balanceOf(owner, id).block(block.unwrap_or_default()).call().await?;
                print_scalar(balance.to_string())
            }
            Self::Uri { token, id, block, rpc } => {
                let (_, token) = token_at(&rpc, token).await?;
                let uri = token.uri(id).block(block.unwrap_or_default()).call().await?;
                print_scalar(substitute_id(&uri, id))
            }
            Self::IsApprovedForAll { token, owner, operator, block, rpc } => {
                let (provider, token) = token_at(&rpc, token).await?;
                let owner = owner.resolve(&provider).await?;
                let operator = operator.resolve(&provider).await?;
                let approved = token
                    .isApprovedForAll(owner, operator)
                    .block(block.unwrap_or_default())
                    .call()
                    .await?;
                print_scalar(approved)
            }
            Self::SafeTransferFrom { token, owner, to, id, amount, data, send_tx, tx } => {
                let from = resolve(&send_tx.eth.rpc, owner).await?;
                let to = resolve(&send_tx.eth.rpc, to).await?;
                let call = IERC1155::safeTransferFromCall { from, to, id, value: amount, data };
                send(token, call, send_tx, tx).await
            }
            Self::SafeBatchTransferFrom { token, owner, to, ids, amounts, data, send_tx, tx } => {
                ensure!(
                    ids.len() == amounts.len(),
                    "--ids and --amounts must have the same length"
                );
                let from = resolve(&send_tx.eth.rpc, owner).await?;
                let to = resolve(&send_tx.eth.rpc, to).await?;
                let call =
                    IERC1155::safeBatchTransferFromCall { from, to, ids, values: amounts, data };
                send(token, call, send_tx, tx).await
            }
            Self::SetApprovalForAll { token, operator, approved, send_tx, tx } => {
                let operator = resolve(&send_tx.eth.rpc, operator).await?;
                send(token, IERC1155::setApprovalForAllCall { operator, approved }, send_tx, tx)
                    .await
            }
        }
    }
}

async fn token_at(
    rpc: &RpcOpts,
    token: NameOrAddress,
) -> Result<(RetryProvider, IERC1155::IERC1155Instance<RetryProvider, AnyNetwork>)> {
    let provider = rpc_provider(rpc)?;
    let token = token.resolve(&provider).await?;
    Ok((provider.clone(), IERC1155::new(token, provider)))
}

/// Replaces each `{id}` in a metadata URI with the ID as 64 lowercase hex digits.
fn substitute_id(uri: &str, id: U256) -> String {
    uri.replace("{id}", &format!("{:x}", B256::from(id)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn substitute_id_replaces_every_placeholder() {
        let id = "0000000000000000000000000000000000000000000000000000000000000abc";
        assert_eq!(
            substitute_id("ipfs://{id}/{id}.json", U256::from(0xabc)),
            format!("ipfs://{id}/{id}.json")
        );
        assert_eq!(substitute_id("{id}", U256::ZERO), "0".repeat(64));
        assert_eq!(substitute_id("{id}", U256::MAX), "f".repeat(64));
        assert_eq!(substitute_id("ipfs://static.json", U256::ONE), "ipfs://static.json");
    }
}
