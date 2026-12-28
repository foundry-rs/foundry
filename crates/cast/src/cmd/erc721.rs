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
use alloy_primitives::{Bytes, U256};
use alloy_sol_types::sol;
use clap::Parser;
use eyre::Result;
use foundry_cli::{json::print_scalar, opts::RpcOpts, utils::parse_uint};
use foundry_common::provider::RetryProvider;

sol! {
    #[sol(rpc)]
    interface IERC721 {
        function tokenURI(uint256 token_id) external view returns (string);
        function balanceOf(address owner) external view returns (uint256);
        function ownerOf(uint256 token_id) external view returns (address);
        function getApproved(uint256 token_id) external view returns (address);
        function isApprovedForAll(address owner, address operator) external view returns (bool);
        function transferFrom(address from, address to, uint256 token_id) external;
        function safeTransferFrom(address from, address to, uint256 token_id) external;
        function safeTransferFrom(address from, address to, uint256 token_id, bytes data) external;
        function approve(address to, uint256 token_id) external;
        function setApprovalForAll(address operator, bool approved) external;
    }
}

/// Interact with ERC-721 tokens.
#[derive(Debug, Parser, Clone)]
pub enum Erc721Subcommand {
    /// Query the owner of a token.
    OwnerOf {
        /// The ERC-721 token contract address.
        #[arg(value_parser = NameOrAddress::from_str)]
        token: NameOrAddress,

        /// The token ID.
        #[arg(value_parser = parse_uint::<U256>)]
        token_id: U256,

        /// The block height to query at.
        #[arg(long, short = 'B')]
        block: Option<BlockId>,

        #[command(flatten)]
        rpc: RpcOpts,
    },

    /// Query the number of tokens an owner holds.
    Balance {
        /// The ERC-721 token contract address.
        #[arg(value_parser = NameOrAddress::from_str)]
        token: NameOrAddress,

        /// The owner to query the balance for.
        #[arg(value_parser = NameOrAddress::from_str)]
        owner: NameOrAddress,

        /// The block height to query at.
        #[arg(long, short = 'B')]
        block: Option<BlockId>,

        #[command(flatten)]
        rpc: RpcOpts,
    },

    /// Query the metadata URI of a token.
    TokenUri {
        /// The ERC-721 token contract address.
        #[arg(value_parser = NameOrAddress::from_str)]
        token: NameOrAddress,

        /// The token ID.
        #[arg(value_parser = parse_uint::<U256>)]
        token_id: U256,

        /// The block height to query at.
        #[arg(long, short = 'B')]
        block: Option<BlockId>,

        #[command(flatten)]
        rpc: RpcOpts,
    },

    /// Query the address approved for a token.
    GetApproved {
        /// The ERC-721 token contract address.
        #[arg(value_parser = NameOrAddress::from_str)]
        token: NameOrAddress,

        /// The token ID.
        #[arg(value_parser = parse_uint::<U256>)]
        token_id: U256,

        /// The block height to query at.
        #[arg(long, short = 'B')]
        block: Option<BlockId>,

        #[command(flatten)]
        rpc: RpcOpts,
    },

    /// Query whether an operator may manage all of an owner's tokens.
    IsApprovedForAll {
        /// The ERC-721 token contract address.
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

    /// Transfer a token with transferFrom, without a receiver check.
    TransferFrom {
        /// The ERC-721 token contract address.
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
        token_id: U256,

        #[command(flatten)]
        send_tx: SendTxOpts,

        #[command(flatten)]
        tx: TxParams,
    },

    /// Transfer a token with safeTransferFrom, which checks that a contract recipient accepts it.
    ///
    /// Without DATA, this calls the 3-argument overload. With DATA, even empty `0x`, it calls the
    /// 4-argument overload.
    SafeTransferFrom {
        /// The ERC-721 token contract address.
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
        token_id: U256,

        /// Data passed to the recipient's onERC721Received hook.
        data: Option<Bytes>,

        #[command(flatten)]
        send_tx: SendTxOpts,

        #[command(flatten)]
        tx: TxParams,
    },

    /// Approve an address to transfer a token.
    Approve {
        /// The ERC-721 token contract address.
        #[arg(value_parser = NameOrAddress::from_str)]
        token: NameOrAddress,

        /// The address to approve, or the zero address to clear the approval.
        #[arg(value_parser = NameOrAddress::from_str)]
        to: NameOrAddress,

        /// The token ID.
        #[arg(value_parser = parse_uint::<U256>)]
        token_id: U256,

        #[command(flatten)]
        send_tx: SendTxOpts,

        #[command(flatten)]
        tx: TxParams,
    },

    /// Allow or revoke an operator for all of the sender's tokens.
    SetApprovalForAll {
        /// The ERC-721 token contract address.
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

impl Erc721Subcommand {
    pub async fn run(self) -> Result<()> {
        match self {
            Self::OwnerOf { token, token_id, block, rpc } => {
                let (_, nft) = token_at(&rpc, token).await?;
                let owner = nft.ownerOf(token_id).block(block.unwrap_or_default()).call().await?;
                print_scalar(owner.to_string())
            }
            Self::Balance { token, owner, block, rpc } => {
                let (provider, nft) = token_at(&rpc, token).await?;
                let owner = owner.resolve(&provider).await?;
                let balance = nft.balanceOf(owner).block(block.unwrap_or_default()).call().await?;
                print_scalar(balance.to_string())
            }
            Self::TokenUri { token, token_id, block, rpc } => {
                let (_, nft) = token_at(&rpc, token).await?;
                let uri = nft.tokenURI(token_id).block(block.unwrap_or_default()).call().await?;
                print_scalar(uri)
            }
            Self::GetApproved { token, token_id, block, rpc } => {
                let (_, nft) = token_at(&rpc, token).await?;
                let approved =
                    nft.getApproved(token_id).block(block.unwrap_or_default()).call().await?;
                print_scalar(approved.to_string())
            }
            Self::IsApprovedForAll { token, owner, operator, block, rpc } => {
                let (provider, nft) = token_at(&rpc, token).await?;
                let owner = owner.resolve(&provider).await?;
                let operator = operator.resolve(&provider).await?;
                let approved = nft
                    .isApprovedForAll(owner, operator)
                    .block(block.unwrap_or_default())
                    .call()
                    .await?;
                print_scalar(approved)
            }
            Self::TransferFrom { token, owner, to, token_id, send_tx, tx } => {
                let from = resolve(&send_tx.eth.rpc, owner).await?;
                let to = resolve(&send_tx.eth.rpc, to).await?;
                send(token, IERC721::transferFromCall { from, to, token_id }, send_tx, tx).await
            }
            Self::SafeTransferFrom { token, owner, to, token_id, data, send_tx, tx } => {
                let from = resolve(&send_tx.eth.rpc, owner).await?;
                let to = resolve(&send_tx.eth.rpc, to).await?;
                match data {
                    None => {
                        let call = IERC721::safeTransferFrom_0Call { from, to, token_id };
                        send(token, call, send_tx, tx).await
                    }
                    Some(data) => {
                        let call = IERC721::safeTransferFrom_1Call { from, to, token_id, data };
                        send(token, call, send_tx, tx).await
                    }
                }
            }
            Self::Approve { token, to, token_id, send_tx, tx } => {
                let to = resolve(&send_tx.eth.rpc, to).await?;
                send(token, IERC721::approveCall { to, token_id }, send_tx, tx).await
            }
            Self::SetApprovalForAll { token, operator, approved, send_tx, tx } => {
                let operator = resolve(&send_tx.eth.rpc, operator).await?;
                send(token, IERC721::setApprovalForAllCall { operator, approved }, send_tx, tx)
                    .await
            }
        }
    }
}

async fn token_at(
    rpc: &RpcOpts,
    token: NameOrAddress,
) -> Result<(RetryProvider, IERC721::IERC721Instance<RetryProvider, AnyNetwork>)> {
    let provider = rpc_provider(rpc)?;
    let token = token.resolve(&provider).await?;
    Ok((provider.clone(), IERC721::new(token, provider)))
}
