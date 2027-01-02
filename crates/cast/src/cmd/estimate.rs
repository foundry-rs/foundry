use super::{
    auth::{confirm_and_build, confirm_auth_rpc_disclosure},
    print_result_line,
};
use crate::{
    tempo,
    tx::{CastTxBuilder, SenderKind, read_only_sender},
};
use alloy_consensus::SignableTransaction;
use alloy_ens::NameOrAddress;
use alloy_network::{Ethereum, Network, NetworkTransactionBuilder, TransactionBuilder};
use alloy_primitives::{Address, Signature, U256, address};
use alloy_provider::Provider;
use alloy_rpc_types::BlockId;
use alloy_sol_types::sol;
use clap::Parser;
use eyre::Result;
use foundry_cli::{
    opts::{RpcOpts, TransactionOpts},
    utils::{LoadConfig, get_chain, parse_ether_value},
};
use foundry_common::{
    FoundryTransactionBuilder,
    provider::ProviderBuilder,
    tempo::{configurable_account::prepare_request, estimate_sponsored_gas},
};
use foundry_config::{Chain, Config};
use foundry_wallets::{BrowserWalletOpts, WalletOpts};
use std::{str::FromStr, sync::Arc};
use tempo_alloy::TempoNetwork;

#[cfg(feature = "base")]
use base_common_network::Base;

/// The OP-stack `GasPriceOracle` predeploy.
const GAS_PRICE_ORACLE: Address = address!("0x420000000000000000000000000000000000000F");

sol! {
    #[sol(rpc)]
    interface IGasPriceOracle {
        function getL1Fee(bytes memory _data) external view returns (uint256);
        function getOperatorFee(uint256 _gasUsed) external view returns (uint256);
    }
}

/// CLI arguments for `cast estimate`.
#[derive(Debug, Parser)]
pub struct EstimateArgs {
    /// The destination of the transaction.
    #[arg(value_parser = NameOrAddress::from_str)]
    to: Option<NameOrAddress>,

    /// The signature of the function to call, or raw `0x`-prefixed calldata (used without `ARGS`).
    sig: Option<String>,

    /// The arguments of the function to call.
    #[arg(allow_negative_numbers = true)]
    args: Vec<String>,

    /// The block height to query at.
    ///
    /// Can also be the tags earliest, finalized, safe, latest, or pending.
    #[arg(long, short = 'B')]
    block: Option<BlockId>,

    /// Calculate the cost of a transaction using the network gas price.
    ///
    /// On OP-stack networks such as Optimism and Base, the cost also includes the L1 data fee and
    /// operator fee reported by the `GasPriceOracle` predeploy.
    ///
    /// If not specified the amount of gas will be estimated.
    #[arg(long)]
    cost: bool,

    #[command(flatten)]
    wallet: WalletOpts,

    #[command(flatten)]
    browser: BrowserWalletOpts,

    #[command(subcommand)]
    command: Option<EstimateSubcommands>,

    #[command(flatten)]
    tx: TransactionOpts,

    /// Skip the EIP-7702 authorization disclosure confirmation.
    #[arg(long)]
    force: bool,

    #[command(flatten)]
    rpc: RpcOpts,
}

#[derive(Debug, Parser)]
pub enum EstimateSubcommands {
    /// Estimate gas cost to deploy a smart contract
    #[command(name = "--create")]
    Create {
        /// The bytecode of contract
        code: String,

        /// The signature of the constructor
        sig: Option<String>,

        /// Constructor arguments
        #[arg(allow_negative_numbers = true)]
        args: Vec<String>,

        /// Ether to send in the transaction
        ///
        /// Either specified in wei, or as a string with a unit type:
        ///
        /// Examples: 1ether, 10gwei, 0.01ether
        #[arg(long, value_parser = parse_ether_value)]
        value: Option<U256>,
    },
}

impl EstimateArgs {
    pub async fn run(self) -> Result<()> {
        let config = self.rpc.load_config()?;
        let requires_tempo = self.tx.tempo.is_tempo()
            || self.tx.tempo.session_id()?.is_some()
            || self.wallet.tempo_access_key.is_some();
        let (network, chain) =
            tempo::resolve_sender_network(&config, requires_tempo, &self.tx.tempo, &self.wallet)
                .await?;
        if network.is_tempo() {
            return self.run_with_network::<TempoNetwork>(config, chain, false).await;
        }
        #[cfg(feature = "base")]
        if network.is_base() {
            super::validate_base_transaction_options(&self.tx)?;
            return self.run_with_network::<Base>(config, chain, true).await;
        }
        self.run_with_network::<Ethereum>(config, chain, network.is_optimism()).await
    }

    /// `op_stack` adds the fees an OP-stack chain charges on top of execution to `--cost`.
    async fn run_with_network<N: Network>(
        self,
        config: Config,
        chain: Option<Chain>,
        op_stack: bool,
    ) -> Result<()>
    where
        N::TransactionRequest: FoundryTransactionBuilder<N>,
        N::UnsignedTx: SignableTransaction<Signature>,
    {
        let Self {
            to,
            mut sig,
            mut args,
            mut tx,
            block,
            cost,
            wallet,
            browser,
            force,
            rpc: _,
            command,
        } = self;

        let provider = ProviderBuilder::<N>::from_config(&config)?.build()?;
        let chain = get_chain(chain.or(config.chain), &provider).await?;
        let chain_id = chain.id();
        tempo::ensure_configurable_account_is_from(&tx.tempo, wallet.from)?;
        let as_access_key = tx.tempo.configurable_access_key.is_some();
        let simulation_wallet = wallet.clone();
        let pq_signer = if browser.browser {
            tempo::ensure_no_account_signer(&tx.tempo, "--browser")?;
            None
        } else {
            tx.tempo.pq_account_signer(&config, &wallet).await?
        };
        let (sender, is_browser, access_key) = match &pq_signer {
            // The key signs, not an access key that the Tempo Accounts store has for `--from`.
            Some(signer) => (signer.sender().into(), false, None),
            None => read_only_sender::<N>(&browser, wallet, &tx, chain_id).await?,
        };
        // Like `cast send`, an access key signs for its root account and is estimated with its key.
        if let Some(access_key) = &access_key {
            tempo::ensure_no_account_signer(&tx.tempo, "an access key")?;
            if tx.tempo.key_id.is_none() {
                tx.tempo.key_id = access_key.key_id().ok();
            }
        }
        // `--curl` prints only the first request, which must be the estimate itself.
        let sponsored = tx.tempo.is_sponsored() && !config.eth_rpc_curl;
        let sponsor = tx.tempo.sponsor;
        // Share the resolved signer with the configurable account lookup.
        let (sender, signer) = match sender {
            SenderKind::OwnedSigner(signer) => (None, Some(Arc::new(*signer))),
            sender => (Some(sender), None),
        };
        let mut sender = match (tx.tempo.configurable.account, sender) {
            (Some(account), _) if !is_browser => account.into(),
            (_, Some(sender)) => sender,
            (_, None) => SenderKind::Signer(signer.as_deref().expect("an owned signer")),
        };
        // A configurable account sender is estimated with its owners' approvals.
        let simulation = if is_browser
            || access_key.is_some()
            || pq_signer.is_some()
            || sender.address().is_zero()
        {
            None
        } else {
            tempo::configurable_account_simulation::<N>(
                &tx.tempo,
                &config,
                &simulation_wallet,
                sender.address(),
                signer.clone(),
                block.unwrap_or_default(),
            )
            .await?
        };

        let code = if let Some(EstimateSubcommands::Create {
            code,
            sig: create_sig,
            args: create_args,
            value,
        }) = command
        {
            sig = create_sig;
            args = create_args;
            if let Some(value) = value {
                tx.value = Some(value);
            }
            Some(code)
        } else {
            None
        };

        let mut builder = CastTxBuilder::for_chain(&provider, tx, &config, chain)
            .await?
            .with_to(to)
            .await?
            .with_code_sig_and_args(code, sig, args)
            .await?
            .raw();
        if let Some(signer) = &pq_signer {
            signer.prepare_request::<N>(builder.tx_mut());
        }
        if let Some((account, simulation)) = simulation {
            // A configurable access key signs for the sender as its `keyId`.
            let from = if as_access_key {
                builder.tx_mut().set_key_id(account);
                sender.address()
            } else {
                sender = account.into();
                account
            };
            prepare_request::<N>(builder.tx_mut(), from, simulation);
        }
        let tx = if let Some(access_key) = &access_key {
            // The estimate sends every authorization to the RPC, however the request is built.
            if builder.has_auth()
                && !confirm_auth_rpc_disclosure(&builder, &access_key.account().into(), force)?
            {
                return Ok(());
            }
            builder.build_with_tempo_wallet(access_key).await?.0
        } else {
            let Some(tx) = confirm_and_build(builder, sender, force, None, true).await? else {
                return Ok(());
            };
            tx
        };

        let block = block.unwrap_or_default();
        let fee_request = (cost && op_stack).then(|| tx.clone());
        // Estimated as `cast send` estimates a sponsored transaction.
        let gas = if sponsored {
            estimate_sponsored_gas(&provider, tx, sponsor, Some(block)).await?.0
        } else {
            provider.estimate_gas(tx).block(block).await?
        };
        if cost {
            let gas_price = provider.get_gas_price().await?;
            let mut cost = gas_price * gas as u128;
            if let Some(request) = fee_request {
                let fees = op_stack_fees(&provider, request, gas, gas_price, block).await?;
                cost = cost.saturating_add(fees.saturating_to());
            }
            print_result_line(cost as f64 / 1e18)
        } else {
            print_result_line(gas)
        }
    }
}

/// Returns the L1 data fee and operator fee that an OP-stack chain charges for `request` on top of
/// its execution fee.
async fn op_stack_fees<N: Network, P: Provider<N>>(
    provider: &P,
    mut request: N::TransactionRequest,
    gas: u64,
    gas_price: u128,
    block: BlockId,
) -> Result<U256>
where
    N::UnsignedTx: SignableTransaction<Signature>,
{
    // The oracle prices the unsigned EIP-2718 encoding, so fill the fields the estimate left unset.
    // A missing nonce only shifts the encoded size by a few bytes.
    request.set_gas_limit(gas);
    if request.nonce().is_none() {
        request.set_nonce(0);
    }
    if request.gas_price().is_none() {
        if request.max_fee_per_gas().is_none() {
            request.set_max_fee_per_gas(gas_price);
        }
        if request.max_priority_fee_per_gas().is_none() {
            request.set_max_priority_fee_per_gas(0);
        }
    }
    let data =
        request.build_unsigned().map_err(|err| eyre::eyre!("{}", err.error))?.encoded_for_signing();
    let oracle = IGasPriceOracle::new(GAS_PRICE_ORACLE, provider);
    let l1_fee = oracle.getL1Fee(data.into()).block(block);
    let operator_fee = oracle.getOperatorFee(U256::from(gas)).block(block);
    let (l1_fee, operator_fee) = tokio::join!(l1_fee.call(), operator_fee.call());
    let l1_fee = match l1_fee {
        // Local nodes such as Anvil in Optimism mode have no oracle.
        Err(alloy_contract::Error::ZeroData(..)) => {
            sh_warn!(
                "no GasPriceOracle at {GAS_PRICE_ORACLE}, so the cost includes only the execution fee"
            )?;
            return Ok(U256::ZERO);
        }
        l1_fee => l1_fee?,
    };
    // Oracles deployed before Isthmus have no `getOperatorFee`, so a reverted call counts as no
    // operator fee.
    let operator_fee = match operator_fee {
        Err(alloy_contract::Error::TransportError(err))
            if err
                .as_error_resp()
                .is_some_and(|err| err.message.to_ascii_lowercase().contains("revert")) =>
        {
            U256::ZERO
        }
        operator_fee => operator_fee?,
    };
    Ok(l1_fee.saturating_add(operator_fee))
}
