//! `cast multicall` command implementation.
//!
//! Batches read-only calls into a single `eth_call` to Multicall3's `aggregate3`, so every call
//! sees the same block.

use crate::{call_spec::CallSpec, cmd::print_raw_line, tx::decode_revert};
use alloy_dyn_abi::{DynSolValue, FunctionExt};
use alloy_json_abi::Function;
use alloy_network::{AnyNetwork, Network, TransactionBuilder};
use alloy_primitives::{Address, Bytes};
use alloy_provider::{MULTICALL3_ADDRESS, Provider, bindings::IMulticall3};
use alloy_rpc_types::{BlockId, state::StateOverridesBuilder};
use alloy_sol_types::SolCall;
use clap::Parser;
use eyre::{Result, WrapErr};
use foundry_cli::{
    json::{JsonError, JsonMessage, print_json_success},
    opts::{EtherscanOpts, RpcOpts},
    utils::{LoadConfig, get_chain, get_provider},
};
use foundry_common::{
    fmt::{format_token, serialize_value_as_json},
    shell,
};
use foundry_config::{
    Config,
    figment::{self, Metadata, Profile, value::Dict},
    impl_figment_convert_cast,
};
use serde_json::{Value, json};
use tempo_contracts::Multicall3;

/// CLI arguments for `cast multicall`.
#[derive(Debug, Parser)]
pub struct MulticallArgs {
    /// A call to batch, as `to::<sig>[:<args>]` or `to::<0xdata>`. Repeat for each call.
    ///
    /// Add return types to the signature to decode the result, as in
    /// `balanceOf(address)(uint256)`; otherwise the raw return data is printed.
    #[arg(long = "call", value_name = "SPEC", required = true)]
    calls: Vec<String>,

    /// Report calls that fail instead of failing the command.
    ///
    /// A call fails when it reverts or its return data does not decode as its return types. A
    /// failed call prints an empty line and a warning on stderr with the reason, or a record with
    /// `success: false` and the reason with `--json`. Tools such as `xargs` skip empty lines, so
    /// use `--json` to keep records aligned with calls.
    #[arg(long)]
    allow_failure: bool,

    /// The Multicall3 contract address, for chains where it is not at the canonical address.
    ///
    /// When no contract answers there, for example at a block before its deployment, Multicall3's
    /// code runs through a state override instead.
    #[arg(long, value_name = "ADDRESS", default_value_t = MULTICALL3_ADDRESS)]
    multicall_address: Address,

    /// The block height to query at.
    ///
    /// Can also be the tags earliest, finalized, safe, latest, or pending.
    #[arg(long, short = 'B', short_alias = 'b')]
    block: Option<BlockId>,

    #[command(flatten)]
    rpc: RpcOpts,

    #[command(flatten)]
    etherscan: EtherscanOpts,
}

impl_figment_convert_cast!(MulticallArgs);

impl figment::Provider for MulticallArgs {
    fn metadata(&self) -> Metadata {
        Metadata::named("MulticallArgs")
    }

    fn data(&self) -> Result<figment::value::Map<Profile, Dict>, figment::Error> {
        let mut dict = self.rpc.dict();
        dict.extend(self.etherscan.dict());
        Ok(figment::value::Map::from([(Config::selected_profile(), dict)]))
    }
}

/// The outcome of one batched call.
struct CallOutcome {
    /// The raw return or revert data.
    return_data: Bytes,
    /// The decoded return values, when the signature declares return types.
    decoded: Option<Vec<DynSolValue>>,
    /// Why the call failed, if it did.
    error: Option<String>,
}

impl MulticallArgs {
    pub async fn run(self) -> Result<()> {
        let config = self.load_config()?;
        let provider = get_provider(&config)?;
        let specs = self.calls.iter().map(|s| CallSpec::parse(s)).collect::<Result<Vec<_>>>()?;
        if let Some(i) = specs.iter().position(|spec| !spec.value.is_zero()) {
            eyre::bail!("call {}: Multicall3 reads cannot send value", i + 1);
        }

        // Only a signature without parentheses needs the chain, for its Etherscan ABI lookup, so
        // full signatures do not cost an extra request.
        let needs_etherscan =
            specs.iter().any(|spec| spec.sig.as_ref().is_some_and(|sig| !sig.contains('(')));
        let (chain, etherscan) = if needs_etherscan {
            let chain = get_chain(config.chain, &provider).await?;
            (chain, config.get_etherscan_config_with_chain(Some(chain)).ok().flatten())
        } else {
            (config.chain.unwrap_or_default(), None)
        };
        let key = etherscan.as_ref().map(|c| c.key.as_str());
        let url = etherscan.as_ref().map(|c| c.api_url.as_str());

        let mut calls = Vec::with_capacity(specs.len());
        let mut funcs = Vec::with_capacity(specs.len());
        for (i, spec) in specs.iter().enumerate() {
            let (input, func) = spec.encode(i, chain, &provider, key, url).await?;
            // Every call may fail inside Multicall3, so a revert is attributed to its call below
            // instead of reverting the whole batch with a generic reason.
            calls.push(IMulticall3::Call3 { target: spec.to, allowFailure: true, callData: input });
            funcs.push(func);
        }

        let tx = <AnyNetwork as Network>::TransactionRequest::default()
            .with_to(self.multicall_address)
            .with_input(IMulticall3::aggregate3Call { calls }.abi_encode());
        let block = self.block.unwrap_or_default();
        let mut output = provider.call(tx.clone()).block(block).await?;
        // Multicall3 is missing on some chains and before its deployment block, so run its code
        // through a state override instead.
        let missing = || {
            format!(
                "no Multicall3 contract at {} at block {block}, and the RPC endpoint could not run \
                 one through a state override; pass --multicall-address",
                self.multicall_address
            )
        };
        if output.is_empty() {
            sh_status!(
                "No contract at {} at block {block}; running Multicall3 through a state override",
                self.multicall_address
            )?;
            let overrides = StateOverridesBuilder::default()
                .with_code(self.multicall_address, Multicall3::DEPLOYED_BYTECODE.clone())
                .build();
            output =
                provider.call(tx).block(block).overrides(overrides).await.wrap_err_with(missing)?;
            // Some endpoints ignore state overrides instead of rejecting them.
            eyre::ensure!(!output.is_empty(), missing());
        }
        let results =
            IMulticall3::aggregate3Call::abi_decode_returns(&output).wrap_err_with(|| {
                format!("{} did not return an aggregate3 result", self.multicall_address)
            })?;
        eyre::ensure!(
            results.len() == specs.len(),
            "Multicall3 returned {} results for {} calls",
            results.len(),
            specs.len()
        );

        let mut outcomes = Vec::with_capacity(results.len());
        for (result, func) in results.into_iter().zip(&funcs) {
            outcomes.push(outcome(result, func.as_ref()).await);
        }

        let failures = outcomes
            .iter()
            .zip(&self.calls)
            .enumerate()
            .filter_map(|(i, (outcome, spec))| {
                outcome.error.as_ref().map(|error| format!("call {} ({spec}) {error}", i + 1))
            })
            .collect::<Vec<_>>();
        let failed = (!self.allow_failure && !failures.is_empty()).then(|| {
            format!(
                "{} of {} calls failed; pass --allow-failure to report them per call",
                failures.len(),
                outcomes.len()
            )
        });

        // JSON records carry each call's error, so they are not repeated on stderr.
        if shell::is_json() {
            let records = outcomes.into_iter().map(json_record).collect::<Result<Vec<_>>>()?;
            if let Some(message) = failed {
                let error = JsonMessage::error("multicall.call_failed", message);
                return Err(JsonError::new(records, error)?.into());
            }
            return print_json_success(records);
        }
        if let Some(message) = failed {
            eyre::bail!("{message}\n{}", failures.join("\n"));
        }
        for failure in &failures {
            sh_warn!("{failure}")?;
        }
        for outcome in &outcomes {
            print_raw_line(text_record(outcome))?;
        }
        Ok(())
    }
}

/// Decodes one Multicall3 result with the signature of its call.
async fn outcome(result: IMulticall3::Result, func: Option<&Function>) -> CallOutcome {
    let IMulticall3::Result { success, returnData: return_data } = result;
    if !success {
        let error = match decode_revert(&return_data, false).await {
            Some(reason) => format!("reverted: {reason}"),
            None if return_data.is_empty() => "reverted without data".to_string(),
            None => format!("reverted with data {return_data}"),
        };
        return CallOutcome { return_data, decoded: None, error: Some(error) };
    }
    let Some(func) = func.filter(|func| !func.outputs.is_empty()) else {
        return CallOutcome { return_data, decoded: None, error: None };
    };
    match func.abi_decode_output(&return_data) {
        Ok(decoded) => CallOutcome { return_data, decoded: Some(decoded), error: None },
        // Calls to an account without code succeed with no return data.
        Err(_) if return_data.is_empty() => CallOutcome {
            return_data,
            decoded: None,
            error: Some("returned no data; is the target a contract?".to_string()),
        },
        Err(err) => CallOutcome {
            return_data,
            decoded: None,
            error: Some(format!("returned data that does not decode as its return types: {err}")),
        },
    }
}

/// Formats one call's line: its tab-separated decoded values, its raw return data when the
/// signature has no return types, or an empty line when it failed.
fn text_record(outcome: &CallOutcome) -> String {
    match (&outcome.error, &outcome.decoded) {
        (Some(_), _) => String::new(),
        (None, Some(decoded)) => decoded.iter().map(format_token).collect::<Vec<_>>().join("\t"),
        (None, None) => outcome.return_data.to_string(),
    }
}

/// Formats one call's JSON record.
fn json_record(outcome: CallOutcome) -> Result<Value> {
    let CallOutcome { return_data, decoded, error } = outcome;
    let mut record = json!({ "success": error.is_none(), "return_data": return_data });
    if let Some(decoded) = decoded {
        record["decoded"] = decoded
            .into_iter()
            .map(|value| serialize_value_as_json(value, None, true))
            .collect::<Result<Vec<_>>>()?
            .into();
    }
    if let Some(error) = error {
        record["error"] = error.into();
    }
    Ok(record)
}
