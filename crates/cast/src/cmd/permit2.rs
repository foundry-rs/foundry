use std::str::FromStr;

use crate::{
    cmd::{
        permit::{PermitKind, PermitRequest},
        resolve, rpc_provider, send,
    },
    tx::{SendTxOpts, TxParams},
};
use alloy_eips::BlockId;
use alloy_ens::NameOrAddress;
use alloy_network::Network;
use alloy_primitives::{
    Address, U256, address,
    aliases::{U48, U160},
};
use alloy_provider::Provider;
use alloy_sol_types::{Eip712Domain, sol};
use clap::{Args, Parser};
use eyre::{Result, WrapErr, ensure};
use foundry_cli::{json::print_json_success, opts::RpcOpts, utils::parse_uint};
use foundry_common::shell;
use serde::Serialize;
use serde_json::json;

/// The canonical Permit2 deployment, at the same address on most chains.
const PERMIT2: Address = address!("0x000000000022D473030F116dDEE9F6B43aC78BA3");

sol! {
    #[derive(Serialize)]
    struct PermitDetails {
        address token;
        uint160 amount;
        uint48 expiration;
        uint48 nonce;
    }

    #[derive(Serialize)]
    struct PermitSingle {
        PermitDetails details;
        address spender;
        uint256 sigDeadline;
    }

    #[sol(rpc)]
    interface IPermit2 {
        struct TokenSpenderPair {
            address token;
            address spender;
        }

        function DOMAIN_SEPARATOR() external view returns (bytes32);
        function allowance(address user, address token, address spender)
            external view returns (uint160 amount, uint48 expiration, uint48 nonce);
        function approve(address token, address spender, uint160 amount, uint48 expiration) external;
        function lockdown(TokenSpenderPair[] approvals) external;
        function invalidateNonces(address token, address spender, uint48 newNonce) external;
        function permit(address owner, PermitSingle permitSingle, bytes signature) external;
    }
}

/// Interact with Uniswap's Permit2 allowance contract.
///
/// Permit2 can only move tokens that the owner has approved it for with a regular ERC-20
/// approval, for example `cast erc20 approve $TOKEN 0x000000000022D473030F116dDEE9F6B43aC78BA3
/// $AMOUNT`. Amounts are in raw token units, and expirations are absolute Unix timestamps in
/// seconds. An expiration of 0 limits the allowance to the block that sets it.
#[derive(Debug, Parser, Clone)]
pub enum Permit2Subcommand {
    /// Query the Permit2 allowance a spender has over an owner's tokens.
    ///
    /// Prints the amount, the expiration, and the nonce the next permit must sign, separated by
    /// tabs.
    Allowance {
        /// The ERC-20 token address.
        #[arg(value_parser = NameOrAddress::from_str)]
        token: NameOrAddress,

        /// The token owner.
        #[arg(value_parser = NameOrAddress::from_str)]
        owner: NameOrAddress,

        /// The spender.
        #[arg(value_parser = NameOrAddress::from_str)]
        spender: NameOrAddress,

        #[command(flatten)]
        permit2: Permit2Opts,

        /// The block height to query at.
        #[arg(long, short = 'B')]
        block: Option<BlockId>,

        #[command(flatten)]
        rpc: RpcOpts,
    },

    /// Set a spender's Permit2 allowance over the sender's tokens.
    Approve {
        /// The ERC-20 token address.
        #[arg(value_parser = NameOrAddress::from_str)]
        token: NameOrAddress,

        /// The spender.
        #[arg(value_parser = NameOrAddress::from_str)]
        spender: NameOrAddress,

        /// The allowance, in raw token units.
        #[arg(value_parser = parse_uint::<U160>)]
        amount: U160,

        /// Absolute Unix timestamp in seconds after which the allowance cannot be used.
        #[arg(long, value_parser = parse_uint::<U48>)]
        expiration: U48,

        #[command(flatten)]
        permit2: Permit2Opts,

        #[command(flatten)]
        send_tx: SendTxOpts,

        #[command(flatten)]
        tx: TxParams,
    },

    /// Set a spender's Permit2 allowance over the sender's tokens to zero.
    ///
    /// This keeps the nonce, so a signed permit that has not been submitted can still restore the
    /// allowance before its deadline. Use invalidate-nonces to cancel signed permits.
    Lockdown {
        /// The ERC-20 token address.
        #[arg(value_parser = NameOrAddress::from_str)]
        token: NameOrAddress,

        /// The spender.
        #[arg(value_parser = NameOrAddress::from_str)]
        spender: NameOrAddress,

        #[command(flatten)]
        permit2: Permit2Opts,

        #[command(flatten)]
        send_tx: SendTxOpts,

        #[command(flatten)]
        tx: TxParams,
    },

    /// Cancel the sender's signed Permit2 permits for a token and spender.
    ///
    /// Moves the nonce forward to NEW_NONCE, so permits signed for lower nonces can no longer be
    /// submitted. Permit2 rejects a new nonce that is not higher than the current one, or more
    /// than 65535 above it.
    InvalidateNonces {
        /// The ERC-20 token address.
        #[arg(value_parser = NameOrAddress::from_str)]
        token: NameOrAddress,

        /// The spender.
        #[arg(value_parser = NameOrAddress::from_str)]
        spender: NameOrAddress,

        /// The new nonce.
        #[arg(value_parser = parse_uint::<U48>)]
        new_nonce: U48,

        #[command(flatten)]
        permit2: Permit2Opts,

        #[command(flatten)]
        send_tx: SendTxOpts,

        #[command(flatten)]
        tx: TxParams,
    },

    /// Sign a Permit2 allowance without sending a transaction, or submit it with --broadcast.
    ///
    /// The owner is the signing wallet. This signs a PermitSingle for one token and spender,
    /// using the next nonce from Permit2's allowance. The signature stops being valid after
    /// --deadline; the allowance it grants stops being usable after --expiration.
    ///
    /// By default stdout contains the 65-byte signature (r, s, v). With --json, it contains the
    /// signature, permit calldata, owner, spender, amount, nonce, expiration, deadline, token,
    /// Permit2 address, and typed data. With --broadcast, output follows cast send.
    /// Anyone can submit the generated calldata to Permit2 before the deadline.
    /// Transaction options require --broadcast.
    ///
    /// Example:
    /// ```text
    /// cast permit2 permit $TOKEN $SPENDER 1000000 --expiration $EXPIRATION \
    ///     --deadline $DEADLINE --account owner --rpc-url $RPC_URL --json
    /// ```
    #[command(verbatim_doc_comment)]
    Permit(Permit2PermitArgs),
}

/// Selects the Permit2 deployment.
#[derive(Debug, Clone, Args)]
pub struct Permit2Opts {
    /// The Permit2 contract address, for chains where it is not at the canonical address.
    #[arg(long = "permit2", default_value_t = PERMIT2)]
    address: Address,
}

/// Arguments for signing and submitting a Permit2 permit.
#[derive(Debug, Clone, Args)]
pub struct Permit2PermitArgs {
    /// The ERC-20 token address.
    #[arg(value_parser = NameOrAddress::from_str)]
    token: NameOrAddress,

    /// The spender authorized by the permit.
    #[arg(value_parser = NameOrAddress::from_str)]
    spender: NameOrAddress,

    /// The allowance to set, in raw token units.
    #[arg(value_parser = parse_uint::<U160>)]
    amount: U160,

    /// Absolute Unix timestamp in seconds after which the allowance cannot be used.
    #[arg(long, value_parser = parse_uint::<U48>)]
    expiration: U48,

    /// Absolute Unix timestamp in seconds after which the permit cannot be submitted.
    #[arg(long, value_parser = parse_uint::<U256>)]
    deadline: U256,

    #[command(flatten)]
    permit2: Permit2Opts,

    /// Submit the permit transaction using the signing wallet.
    #[arg(long)]
    broadcast: bool,

    #[command(flatten)]
    send_tx: SendTxOpts,

    #[command(flatten)]
    tx: TxParams,
}

impl Permit2Opts {
    /// Returns the Permit2 address after checking that it holds a contract using the Permit2
    /// EIP-712 domain, so writes to a wrong address fail instead of succeeding as no-ops.
    async fn verified(&self, rpc: &RpcOpts) -> Result<NameOrAddress> {
        let provider = rpc_provider(rpc)?;
        let chain_id = U256::from(provider.get_chain_id().await?);
        permit2_domain(&provider, self.address, chain_id).await?;
        Ok(self.address.into())
    }
}

impl Permit2Subcommand {
    pub async fn run(self) -> Result<()> {
        match self {
            Self::Allowance { token, owner, spender, permit2, block, rpc } => {
                let provider = rpc_provider(&rpc)?;
                let token = token.resolve(&provider).await?;
                let owner = owner.resolve(&provider).await?;
                let spender = spender.resolve(&provider).await?;
                let allowance = IPermit2::new(permit2.address, &provider)
                    .allowance(owner, token, spender)
                    .block(block.unwrap_or_default())
                    .call()
                    .await?;
                if shell::is_json() {
                    print_json_success(json!({
                        "amount": allowance.amount.to_string(),
                        "expiration": allowance.expiration.to_string(),
                        "nonce": allowance.nonce.to_string(),
                    }))
                } else {
                    let IPermit2::allowanceReturn { amount, expiration, nonce } = allowance;
                    sh_println!("{amount}\t{expiration}\t{nonce}")
                }
            }
            Self::Approve { token, spender, amount, expiration, permit2, send_tx, tx } => {
                let [token, spender] = resolve(&send_tx.eth.rpc, [token, spender]).await?;
                let call = IPermit2::approveCall { token, spender, amount, expiration };
                send(permit2.verified(&send_tx.eth.rpc).await?, call, send_tx, tx).await
            }
            Self::Lockdown { token, spender, permit2, send_tx, tx } => {
                let [token, spender] = resolve(&send_tx.eth.rpc, [token, spender]).await?;
                let approvals = vec![IPermit2::TokenSpenderPair { token, spender }];
                let permit2 = permit2.verified(&send_tx.eth.rpc).await?;
                send(permit2, IPermit2::lockdownCall { approvals }, send_tx, tx).await
            }
            Self::InvalidateNonces { token, spender, new_nonce, permit2, send_tx, tx } => {
                let [token, spender] = resolve(&send_tx.eth.rpc, [token, spender]).await?;
                let call = IPermit2::invalidateNoncesCall { token, spender, newNonce: new_nonce };
                send(permit2.verified(&send_tx.eth.rpc).await?, call, send_tx, tx).await
            }
            Self::Permit(args) => {
                PermitRequest {
                    token: args.token,
                    spender: args.spender,
                    amount: U256::from(args.amount),
                    deadline: args.deadline,
                    broadcast: args.broadcast,
                    send_tx: args.send_tx,
                    tx: args.tx,
                    kind: PermitKind::Permit2 {
                        permit2: args.permit2.address,
                        amount: args.amount,
                        expiration: args.expiration,
                    },
                }
                .run()
                .await
            }
        }
    }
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
