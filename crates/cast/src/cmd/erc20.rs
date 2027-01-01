use foundry_common::fmt::format_uint_exp;
use std::str::FromStr;

use crate::{
    cmd::{
        ReadOpts, call_overrides::CallOverrideOpts, print_json_success_or, resolve,
        resolve_with_provider, send,
    },
    tx::{SendTxOpts, TxParams},
};
use alloy_ens::NameOrAddress;
use alloy_primitives::U256;
use alloy_sol_types::sol;
use clap::Parser;
use eyre::Result;
use foundry_cli::{json::print_scalar, utils::parse_uint};

pub(crate) mod permit;

sol! {
    #[sol(rpc)]
    interface IERC20 {
        event Transfer(address indexed from, address indexed to, uint256 value);

        function name() external view returns (string);
        function symbol() external view returns (string);
        function decimals() external view returns (uint8);
        function totalSupply() external view returns (uint256);
        function balanceOf(address owner) external view returns (uint256);
        function transfer(address to, uint256 amount) external returns (bool);
        function approve(address spender, uint256 amount) external returns (bool);
        function allowance(address owner, address spender) external view returns (uint256);
        function mint(address to, uint256 amount) external;
        function burn(uint256 amount) external;
    }
}

/// Interact with ERC20 tokens.
#[derive(Debug, Parser, Clone)]
pub enum Erc20Subcommand {
    /// Sign an ERC-2612 or DAI-style approval without sending it, or submit it with --broadcast.
    ///
    /// The owner is the signing wallet. Amounts are in raw token units and the deadline is an
    /// absolute Unix timestamp in seconds. This does not transfer tokens or deposit into a vault.
    /// For deposits, the permit must target the underlying asset, not the vault's share token.
    ///
    /// By default stdout contains the 65-byte signature (r, s, v). With --json, it contains the
    /// signature, permit calldata, owner, spender, value, nonce, deadline, token, and typed data.
    /// With --broadcast, output follows cast send: a receipt, or a transaction hash with --async.
    /// Anyone can submit the generated calldata to the token before the deadline.
    /// Transaction options require --broadcast; --nonce selects the transaction nonce, while the
    /// permit nonce is always read from the token.
    ///
    /// Uses EIP-5267 domain discovery when available. Otherwise uses name(), version "1", the
    /// RPC chain ID, and the token address, with the chain ID as the salt instead for Polygon PoS
    /// bridged tokens. --domain-name and --domain-version override the name and version. The
    /// resulting domain must match DOMAIN_SEPARATOR() before signing.
    ///
    /// --dai signs DAI's permit(holder, spender, nonce, expiry, allowed) instead, with the same
    /// domain resolution, falling back to getDomainSeperator() and getNonce(owner) as on Polygon
    /// PoS DAI. Its AMOUNT must be 0 to revoke or $(cast max-uint) for an unlimited
    /// allowance, a deadline of 0 never expires, and --json reports `allowed` instead of `value`.
    /// Use `cast permit2 permit` for Permit2.
    ///
    /// Example:
    /// ```text
    /// cast erc20 permit $TOKEN $SPENDER 1000000 --deadline $DEADLINE \
    ///     --account owner --rpc-url $RPC_URL --json
    /// cast erc20 permit $TOKEN $SPENDER 1000000 --deadline $DEADLINE \
    ///     --account owner --rpc-url $RPC_URL --broadcast --async
    /// cast erc20 permit $DAI $SPENDER $(cast max-uint) --dai --deadline $DEADLINE \
    ///     --account owner --rpc-url $RPC_URL
    /// ```
    #[command(verbatim_doc_comment)]
    Permit(permit::PermitArgs),

    /// Query ERC20 token balance.
    #[command(visible_alias = "b")]
    Balance {
        /// The ERC20 token contract address.
        #[arg(value_parser = NameOrAddress::from_str)]
        token: NameOrAddress,

        /// The owner to query balance for.
        #[arg(value_parser = NameOrAddress::from_str)]
        owner: NameOrAddress,

        #[command(flatten)]
        read: ReadOpts,

        #[command(flatten)]
        overrides: CallOverrideOpts,
    },

    /// Transfer ERC20 tokens.
    #[command(visible_aliases = ["t", "send"])]
    Transfer {
        /// The ERC20 token contract address.
        #[arg(value_parser = NameOrAddress::from_str)]
        token: NameOrAddress,

        /// The recipient address.
        #[arg(value_parser = NameOrAddress::from_str)]
        to: NameOrAddress,

        /// The amount to transfer.
        amount: String,

        #[command(flatten)]
        send_tx: SendTxOpts,

        #[command(flatten)]
        tx: TxParams,
    },

    /// Approve ERC20 token spending.
    #[command(visible_alias = "a")]
    Approve {
        /// The ERC20 token contract address.
        #[arg(value_parser = NameOrAddress::from_str)]
        token: NameOrAddress,

        /// The spender address.
        #[arg(value_parser = NameOrAddress::from_str)]
        spender: NameOrAddress,

        /// The amount to approve.
        amount: String,

        #[command(flatten)]
        send_tx: SendTxOpts,

        #[command(flatten)]
        tx: TxParams,
    },

    /// Query ERC20 token allowance.
    #[command(visible_alias = "al")]
    Allowance {
        /// The ERC20 token contract address.
        #[arg(value_parser = NameOrAddress::from_str)]
        token: NameOrAddress,

        /// The owner address.
        #[arg(value_parser = NameOrAddress::from_str)]
        owner: NameOrAddress,

        /// The spender address.
        #[arg(value_parser = NameOrAddress::from_str)]
        spender: NameOrAddress,

        #[command(flatten)]
        read: ReadOpts,
    },

    /// Query ERC20 token name.
    #[command(visible_alias = "n")]
    Name {
        /// The ERC20 token contract address.
        #[arg(value_parser = NameOrAddress::from_str)]
        token: NameOrAddress,

        #[command(flatten)]
        read: ReadOpts,
    },

    /// Query ERC20 token symbol.
    #[command(visible_alias = "s")]
    Symbol {
        /// The ERC20 token contract address.
        #[arg(value_parser = NameOrAddress::from_str)]
        token: NameOrAddress,

        #[command(flatten)]
        read: ReadOpts,
    },

    /// Query ERC20 token decimals.
    #[command(visible_alias = "d")]
    Decimals {
        /// The ERC20 token contract address.
        #[arg(value_parser = NameOrAddress::from_str)]
        token: NameOrAddress,

        #[command(flatten)]
        read: ReadOpts,
    },

    /// Query ERC20 token total supply.
    #[command(visible_alias = "ts")]
    TotalSupply {
        /// The ERC20 token contract address.
        #[arg(value_parser = NameOrAddress::from_str)]
        token: NameOrAddress,

        #[command(flatten)]
        read: ReadOpts,
    },

    /// Mint ERC20 tokens (if the token supports minting).
    #[command(visible_alias = "m")]
    Mint {
        /// The ERC20 token contract address.
        #[arg(value_parser = NameOrAddress::from_str)]
        token: NameOrAddress,

        /// The recipient address.
        #[arg(value_parser = NameOrAddress::from_str)]
        to: NameOrAddress,

        /// The amount to mint.
        amount: String,

        #[command(flatten)]
        send_tx: SendTxOpts,

        #[command(flatten)]
        tx: TxParams,
    },

    /// Burn ERC20 tokens.
    #[command(visible_alias = "bu")]
    Burn {
        /// The ERC20 token contract address.
        #[arg(value_parser = NameOrAddress::from_str)]
        token: NameOrAddress,

        /// The amount to burn.
        amount: String,

        #[command(flatten)]
        send_tx: SendTxOpts,

        #[command(flatten)]
        tx: TxParams,
    },
}

impl Erc20Subcommand {
    pub async fn run(self) -> Result<()> {
        match self {
            Self::Permit(args) => args.run().await,
            Self::Allowance { token, owner, spender, read } => {
                let (erc20, block) = read.contract_at(token, IERC20::new).await?;
                let [owner, spender] =
                    resolve_with_provider(erc20.provider(), [owner, spender]).await?;
                print_amount(erc20.allowance(owner, spender).block(block).call().await?)
            }
            Self::Balance { token, owner, read, overrides } => {
                let (erc20, block) = read.contract_at(token, IERC20::new).await?;
                let owner = owner.resolve(erc20.provider()).await?;
                let call = erc20.balanceOf(owner).block(block);
                let balance = overrides.apply(call.call())?.await?;
                print_scalar(balance.to_string())
            }
            Self::Name { token, read } => {
                let (erc20, block) = read.contract_at(token, IERC20::new).await?;
                print_scalar(erc20.name().block(block).call().await?)
            }
            Self::Symbol { token, read } => {
                let (erc20, block) = read.contract_at(token, IERC20::new).await?;
                print_scalar(erc20.symbol().block(block).call().await?)
            }
            Self::Decimals { token, read } => {
                let (erc20, block) = read.contract_at(token, IERC20::new).await?;
                print_scalar(erc20.decimals().block(block).call().await?)
            }
            Self::TotalSupply { token, read } => {
                let (erc20, block) = read.contract_at(token, IERC20::new).await?;
                print_amount(erc20.totalSupply().block(block).call().await?)
            }
            Self::Transfer { token, to, amount, send_tx, tx } => {
                let [to] = resolve(&send_tx.eth.rpc, [to]).await?;
                let call = IERC20::transferCall { to, amount: parse_uint(&amount)? };
                send(token, call, send_tx, tx).await
            }
            Self::Approve { token, spender, amount, send_tx, tx } => {
                let [spender] = resolve(&send_tx.eth.rpc, [spender]).await?;
                let call = IERC20::approveCall { spender, amount: parse_uint(&amount)? };
                send(token, call, send_tx, tx).await
            }
            Self::Mint { token, to, amount, send_tx, tx } => {
                let [to] = resolve(&send_tx.eth.rpc, [to]).await?;
                let call = IERC20::mintCall { to, amount: parse_uint(&amount)? };
                send(token, call, send_tx, tx).await
            }
            Self::Burn { token, amount, send_tx, tx } => {
                send(token, IERC20::burnCall { amount: parse_uint(&amount)? }, send_tx, tx).await
            }
        }
    }
}

/// Prints a token amount: the raw decimal string in JSON mode, exponent-annotated otherwise.
pub(crate) fn print_amount(amount: U256) -> Result<()> {
    print_json_success_or(amount.to_string().into(), format_uint_exp(amount))
}
