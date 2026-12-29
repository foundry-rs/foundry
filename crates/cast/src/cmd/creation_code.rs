use super::interface::load_abi_from_file;
use alloy_consensus::Transaction;
use alloy_dyn_abi::{DynSolType, Specifier};
use alloy_json_abi::{Constructor, JsonAbi};
use alloy_network::{AnyRpcTransaction, TransactionResponse};
use alloy_primitives::{Address, B256, Bytes, U64};
use alloy_provider::{Provider, ext::TraceApi};
use alloy_rpc_types::trace::parity::{Action, CreateAction, CreateOutput, TraceOutput};
use clap::Parser;
use eyre::{OptionExt, Result, eyre};
use foundry_block_explorers::{
    ResponseData, contract::ContractCreationData, errors::EtherscanError,
};
use foundry_cli::{
    opts::{EtherscanOpts, RpcOpts},
    utils::{self, LoadConfig, fetch_abi_from_etherscan},
};
use foundry_common::SYSTEM_TRANSACTION_TYPE;
use foundry_config::{Config, ResolvedEtherscanConfig};
use serde::Deserialize;

foundry_config::impl_figment_convert!(CreationCodeArgs, etherscan, rpc);

/// CLI arguments for `cast creation-code`.
#[derive(Parser)]
pub struct CreationCodeArgs {
    /// An Ethereum address, for which the bytecode will be fetched.
    contract: Address,

    /// Path to file containing the contract's JSON ABI. It's necessary if the target contract is
    /// not verified on Etherscan.
    #[arg(long)]
    abi_path: Option<String>,

    /// Disassemble bytecodes into individual opcodes.
    #[arg(long)]
    disassemble: bool,

    /// Return creation bytecode without constructor arguments appended.
    #[arg(long, conflicts_with = "only_args")]
    without_args: bool,

    /// Return only constructor arguments.
    #[arg(long)]
    only_args: bool,

    #[command(flatten)]
    etherscan: EtherscanOpts,

    #[command(flatten)]
    rpc: RpcOpts,
}

impl CreationCodeArgs {
    pub async fn run(self) -> Result<()> {
        let mut config = self.load_config()?;
        let Self { contract, disassemble, without_args, only_args, abi_path, .. } = self;

        let bytecode = fetch_creation_code(&mut config, contract).await?;
        let bytecode = parse_code_output(
            bytecode,
            contract,
            &config,
            abi_path.as_deref(),
            without_args,
            only_args,
        )
        .await?;

        if disassemble {
            sh_println!("{}", super::disassemble(&bytecode))?;
        } else {
            sh_println!("{bytecode}")?;
        }
        Ok(())
    }
}

/// Parses the creation bytecode and returns one of the following:
/// - The complete bytecode
/// - The bytecode without constructor arguments
/// - Only the constructor arguments
pub(crate) async fn parse_code_output(
    bytecode: Bytes,
    contract: Address,
    config: &Config,
    abi_path: Option<&str>,
    without_args: bool,
    only_args: bool,
) -> Result<Bytes> {
    if !without_args && !only_args {
        return Ok(bytecode);
    }

    let abi = load_abi(contract, config, abi_path).await?;
    split_constructor_args(bytecode, &abi, without_args, only_args)
}

/// Splits the constructor arguments described by `abi` off the creation bytecode, returning the
/// bytecode without them or only them.
pub(crate) fn split_constructor_args(
    bytecode: Bytes,
    abi: &JsonAbi,
    without_args: bool,
    only_args: bool,
) -> Result<Bytes> {
    let constructor = match constructor_with_args(abi) {
        Ok(constructor) => constructor,
        Err(e) if only_args => return Err(e),
        Err(_) => return Ok(bytecode),
    };
    let split = constructor_args_offset(constructor, &bytecode)?;
    Ok(if without_args { bytecode.slice(..split) } else { bytecode.slice(split..) })
}

/// Loads the ABI of `contract` from `abi_path`, or from Etherscan when no path is given.
pub(crate) async fn load_abi(
    contract: Address,
    config: &Config,
    abi_path: Option<&str>,
) -> Result<JsonAbi> {
    if let Some(path) = abi_path {
        return load_abi_from_file(path);
    }
    let abis = fetch_abi_from_etherscan(contract, config, false).await?;
    abis.into_iter().next().map(|(abi, _)| abi).ok_or_eyre("No ABI found.")
}

/// Returns the constructor of `abi`, failing if there is none or it takes no arguments.
pub(crate) fn constructor_with_args(abi: &JsonAbi) -> Result<&Constructor> {
    let constructor = abi.constructor().ok_or_else(|| eyre!("No constructor found."))?;
    if constructor.inputs.is_empty() {
        eyre::bail!("No constructor arguments found.");
    }
    Ok(constructor)
}

/// Returns the offset in `bytecode` at which the ABI-encoded constructor arguments start.
///
/// The arguments are appended to the init code, so their encoding is a word-aligned suffix of the
/// creation bytecode. Static arguments occupy a fixed number of words, but dynamic ones carry
/// their own lengths, so the suffix is searched for a unique candidate that decodes as the
/// constructor inputs and encodes back to the same bytes. Nested ABI data can make this ambiguous.
pub(crate) fn constructor_args_offset(constructor: &Constructor, bytecode: &[u8]) -> Result<usize> {
    let types =
        constructor.inputs.iter().map(|input| input.resolve()).collect::<Result<Vec<_>, _>>()?;
    let min_words = types.iter().map(DynSolType::minimum_words).sum::<usize>();
    let max_offset = bytecode.len().checked_sub(min_words * 32).ok_or_else(|| {
        eyre!(
            "Invalid creation bytecode length: have {} bytes, need at least {} for {} constructor inputs",
            bytecode.len(),
            min_words * 32,
            constructor.inputs.len()
        )
    })?;
    if !types.iter().any(DynSolType::is_dynamic) {
        return Ok(max_offset);
    }

    let tuple = DynSolType::Tuple(types);
    let mut candidates = (min_words..=bytecode.len() / 32)
        .map(|words| bytecode.len() - words * 32)
        .filter(|&offset| {
            let args = &bytecode[offset..];
            tuple.abi_decode_params(args).is_ok_and(|value| value.abi_encode_params() == args)
        });
    let offset = candidates.next().ok_or_else(|| {
        eyre!("Could not find constructor arguments matching the ABI in the creation bytecode")
    })?;
    if candidates.next().is_some() {
        eyre::bail!(
            "Multiple constructor argument suffixes match the ABI in the creation bytecode"
        );
    }
    Ok(offset)
}

/// Fetches the init code indexed for `contract`, or resolves it from its creation transaction.
pub(crate) async fn fetch_creation_code(config: &mut Config, contract: Address) -> Result<Bytes> {
    let provider = utils::get_provider(config)?;
    let chain = provider.get_chain_id().await?.into();
    config.chain = Some(chain);

    let explorer = config
        .get_etherscan_config_with_chain(Some(chain))?
        .ok_or_else(|| eyre!("No Etherscan API key configured for chain {chain}"))?;
    let creation = fetch_explorer_creation(explorer, config.eth_rpc_no_proxy, contract).await?;
    if let Some(code) =
        creation.creation_bytecode.as_str().and_then(|hex| hex.parse::<Bytes>().ok())
        && !code.is_empty()
    {
        return Ok(code);
    }

    let creation_tx_hash = creation.data.transaction_hash;
    if let Some(tx) = provider.get_transaction_by_hash(creation_tx_hash).await?
        && tx.is_create()
    {
        // Ethereum CREATE addresses can be derived even after the receipt has been pruned.
        let address = if let Some(envelope) = tx.as_envelope() {
            Some(tx.from().create(envelope.nonce()))
        } else if let Ok(Some(receipt)) = provider.get_transaction_receipt(creation_tx_hash).await {
            receipt.contract_address.filter(|_| receipt.to.is_none())
        } else {
            op_deposit_create_address(&tx)
        };
        if address == Some(contract) {
            return Ok(tx.input().clone());
        }
    }

    // A constructor or factory can create other contracts in the same transaction.
    let traces = provider
        .trace_transaction(creation_tx_hash)
        .await
        .map_err(|e| eyre!("Could not fetch traces for transaction {}: {}", creation_tx_hash, e))?;
    traces
        .into_iter()
        .filter(|trace| {
            matches!(&trace.trace.result, Some(TraceOutput::Create(CreateOutput { address, .. })) if *address == contract)
        })
        .filter_map(|trace| match trace.trace.action {
            Action::Create(CreateAction { init, .. }) => Some(init),
            _ => None,
        })
        .last()
        .ok_or_else(|| eyre!("Could not find contract creation trace."))
}

/// Derives the address of a creation deposit when its RPC response identifies the execution nonce.
fn op_deposit_create_address(tx: &AnyRpcTransaction) -> Option<Address> {
    let deposit = &tx.as_ref().as_unknown()?.inner;
    let fields = deposit.fields();
    if deposit.ty.0 != SYSTEM_TRANSACTION_TYPE
        || fields.try_get_deserialized::<B256>("sourceHash").is_err()
    {
        return None;
    }

    // OP RPCs can report zero for an unknown nonce. A Canyon receipt version identifies
    // a receipt-derived nonce, including a genuine zero.
    let nonce = fields.try_get_deserialized::<U64>("nonce").ok()?;
    if nonce.is_zero()
        && fields.try_get_deserialized::<U64>("depositReceiptVersion").ok()? != U64::from(1)
    {
        return None;
    }
    Some(tx.from().create(nonce.to()))
}

/// The address-specific init code is optional on Etherscan-compatible explorers.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ExplorerCreation {
    #[serde(flatten)]
    data: ContractCreationData,
    #[serde(default)]
    creation_bytecode: serde_json::Value,
}

/// Reads the bytecode and transaction hash from the same getcontractcreation response.
async fn fetch_explorer_creation(
    explorer: ResolvedEtherscanConfig,
    no_proxy: bool,
    contract: Address,
) -> Result<ExplorerCreation, EtherscanError> {
    let mut client = reqwest::Client::builder();
    if no_proxy {
        client = client.no_proxy();
    }
    let mut request = client
        .build()?
        .get(explorer.api_url)
        .header(reqwest::header::ACCEPT, "application/json")
        .query(&[("module", "contract"), ("action", "getcontractcreation")])
        .query(&[("contractaddresses", contract)]);
    if !explorer.key.is_empty() {
        request = request.query(&[("apikey", explorer.key)]);
    }
    let response = request
        .send()
        .await?
        .error_for_status()?
        .json::<ResponseData<Vec<ExplorerCreation>>>()
        .await?;
    match response {
        ResponseData::Success(response) if response.status == "1" => response
            .result
            .into_iter()
            .find(|record| record.data.contract_address == contract)
            .ok_or(EtherscanError::ContractNotFound(contract)),
        ResponseData::Success(response) => Err(EtherscanError::ErrorResponse {
            status: response.status,
            message: response.message,
            result: None,
        }),
        ResponseData::Error { status, message, result } => {
            Err(EtherscanError::ErrorResponse { status, message, result })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy_dyn_abi::DynSolValue;
    use alloy_primitives::U256;
    use std::io::Write;

    fn constructor(inputs: &str) -> Constructor {
        let abi: JsonAbi =
            serde_json::from_str(&format!(r#"[{{"type":"constructor","inputs":[{inputs}]}}]"#))
                .unwrap();
        abi.constructor().unwrap().clone()
    }

    #[test]
    fn splits_static_constructor_args() {
        let constructor = constructor(
            r#"{"name":"owner","type":"address"},{"name":"limits","type":"uint256[2]"}"#,
        );
        let args = DynSolValue::Tuple(vec![
            DynSolValue::Address(Address::repeat_byte(0x11)),
            DynSolValue::FixedArray(vec![
                DynSolValue::Uint(U256::ONE, 256),
                DynSolValue::Uint(U256::from(2), 256),
            ]),
        ])
        .abi_encode_params();
        let init_code = vec![0xfe; 77];
        let bytecode = [init_code.as_slice(), args.as_slice()].concat();

        assert_eq!(constructor_args_offset(&constructor, &bytecode).unwrap(), init_code.len());
    }

    #[test]
    fn splits_dynamic_constructor_args() {
        let constructor = constructor(
            r#"{"name":"name","type":"string"},{"name":"supply","type":"uint256"},{"name":"admins","type":"address[]"}"#,
        );
        let args = DynSolValue::Tuple(vec![
            DynSolValue::String("Creation code with a name longer than one word".into()),
            DynSolValue::Uint(U256::from(42), 256),
            DynSolValue::Array(vec![
                DynSolValue::Address(Address::repeat_byte(0x11)),
                DynSolValue::Address(Address::repeat_byte(0x22)),
            ]),
        ])
        .abi_encode_params();
        let init_code = vec![0xfe; 77];
        let bytecode = [init_code.as_slice(), args.as_slice()].concat();

        let offset = constructor_args_offset(&constructor, &bytecode).unwrap();
        assert_eq!(offset, init_code.len());
        assert_eq!(&bytecode[offset..], args.as_slice());
    }

    #[test]
    fn rejects_ambiguous_dynamic_constructor_args() {
        let constructor = constructor(r#"{"name":"data","type":"bytes"}"#);
        let nested =
            DynSolValue::Tuple(vec![DynSolValue::Bytes(vec![0x42; 32])]).abi_encode_params();
        let args = DynSolValue::Tuple(vec![DynSolValue::Bytes(nested)]).abi_encode_params();
        for init_len in [64, 77] {
            let bytecode = [vec![0xfe; init_len], args.clone()].concat();
            assert_eq!(
                constructor_args_offset(&constructor, &bytecode).unwrap_err().to_string(),
                "Multiple constructor argument suffixes match the ABI in the creation bytecode"
            );
        }
    }

    #[test]
    fn rejects_creation_code_without_matching_args() {
        let constructor = constructor(r#"{"name":"name","type":"string"}"#);
        let bytecode = vec![0xfe; 100];

        let err = constructor_args_offset(&constructor, &bytecode).unwrap_err();
        assert_eq!(
            err.to_string(),
            "Could not find constructor arguments matching the ABI in the creation bytecode"
        );
    }

    #[tokio::test]
    async fn rejects_creation_code_shorter_than_constructor_head() {
        let mut abi = tempfile::NamedTempFile::new().unwrap();
        write!(
            abi,
            r#"{{"abi":[{{"type":"constructor","inputs":[{{"name":"value","type":"uint256"}}]}}]}}"#
        )
        .unwrap();

        for (without_args, only_args) in [(true, false), (false, true)] {
            let err = parse_code_output(
                Bytes::from(vec![0; 31]),
                Address::ZERO,
                &Config::default(),
                abi.path().to_str(),
                without_args,
                only_args,
            )
            .await
            .unwrap_err();

            assert_eq!(
                err.to_string(),
                "Invalid creation bytecode length: have 31 bytes, need at least 32 for 1 constructor inputs"
            );
        }
    }

    #[test]
    fn op_deposit_zero_nonce_requires_receipt_metadata() {
        let sender = Address::repeat_byte(1);
        for (nonce, version, expected) in [
            (Some("0x0"), None, None),
            (None, Some("0x1"), None),
            (Some("0x0"), Some("0x1"), Some(sender.create(0))),
        ] {
            let tx = serde_json::from_value(serde_json::json!({
                "type": "0x7e", "hash": B256::ZERO, "from": sender, "to": null,
                "sourceHash": B256::ZERO, "nonce": nonce, "depositReceiptVersion": version,
            }))
            .unwrap();
            assert_eq!(op_deposit_create_address(&tx), expected);
        }
    }
}
