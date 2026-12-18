use crate::{
    base::{Base, NumberWithBase},
    cmd::{erc20::IERC20, rpc_provider},
    opts::{
        AbiSubcommand, Cast as CastArgs, CastSubcommand, ConversionSubcommand, MiscSubcommand,
        QuerySubcommand, ToBaseArgs, TransactionSubcommand,
    },
    traces::identifier::SignaturesIdentifier,
    tx::CastTxSender,
};
use alloy_consensus::{
    Typed2718,
    transaction::{Recovered, SignerRecoverable},
};
use alloy_dyn_abi::{DynSolType, DynSolValue, ErrorExt, EventExt, Specifier};
use alloy_eips::{Encodable2718, eip7702::SignedAuthorization};
use alloy_ens::{NameOrAddress, ProviderEnsExt, namehash};
use alloy_json_rpc::Response;
use alloy_network::{BlockResponse, Ethereum, Network, eip2718::Decodable2718};
use alloy_primitives::{
    Address, B256, Bytes, I256, Keccak256, LogData, Selector, TxHash, U64, U256,
    eip191_hash_message, hex, keccak256,
    utils::{ParseUnits, Unit, UnitsError},
};
use alloy_provider::{PendingTransactionError, Provider};
use alloy_rlp::{decode_exact, encode};
use alloy_rpc_types::BlockId;
use alloy_transport::TransportError;
use clap::{CommandFactory, Parser};
use eyre::{ContextCompat, OptionExt, Result, WrapErr};
use foundry_block_explorers::{Client, source_tree::ExportError};
use foundry_cli::{
    json::{
        JsonError, JsonMessage, print_json_object, print_json_value_or_scalar, print_list,
        print_scalar, print_tokens, print_tokens_with_warnings,
    },
    opts::{GlobalArgs, RpcOpts},
    utils::{self, LoadConfig},
};
use foundry_common::{
    EIP1967_ADMIN_SLOT, EIP1967_BEACON_SLOT, EIP1967_IMPLEMENTATION_SLOT,
    abi::{
        abi_decode_calldata, abi_decode_event_data, encode_function_args,
        encode_function_args_packed, encode_function_args_raw, get_error, get_event, get_func,
    },
    fmt::{
        UIfmt, UIfmtSignatureExt, add_configurable_account_details, format_uint_exp,
        get_pretty_block_attr, get_pretty_tx_attr,
    },
    fs,
    provider::{ProviderBuilder, RetryProvider, rpc_failure},
    selectors::{
        ParsedSignatures, SelectorImportData, SelectorKind, decode_calldata, decode_event_topic,
        decode_function_selector, decode_selectors, import_selectors, parse_signatures,
        pretty_calldata,
    },
    shell, stdin,
    tempo::{
        NATIVE_BALANCE_PLACEHOLDER, OUSD_ADDRESS, PATH_USD_ADDRESS, active_tempo_hardfork,
        classify_payment_lane,
    },
};
use foundry_config::Chain;
use foundry_evm::{backend::rpc_failure_in, hardforks::latest_active_tempo_hardfork};
use foundry_evm_networks::NetworkVariant;
use foundry_primitives::{FoundryNetwork, FoundryTxEnvelope};
use rayon::prelude::*;
use serde::Serialize;
use std::{
    str::FromStr,
    sync::atomic::{AtomicBool, Ordering},
    time::Instant,
};
use tempo_alloy::{TempoNetwork, chainspec::hardfork::TempoHardfork};
use tempo_contracts::precompiles::{ITIP20ChannelReserve, TIP20_CHANNEL_RESERVE_ADDRESS};

#[cfg(feature = "base")]
use base_common_network::Base as BaseNetwork;

#[cfg(feature = "optimism")]
use op_alloy_network::Optimism;

/// Runs `$body` with `$provider` bound to a provider for the selected `--network`.
/// Optionally binds `$network_type` to the selected network type.
///
/// The fallback arm is used for Ethereum and when no network is selected: either `$default` is a
/// provider expression that `$body` runs against, or a full `_ => $default` arm.
macro_rules! with_network_provider {
    ($network:expr, $config:expr, $default:expr, |$provider:ident $(, $network_type:ident)?| $body:expr) => {
        with_network_provider!($network, $config, |$provider $(, $network_type)?| $body, _ => {
            $(type $network_type = Ethereum;)?
            let $provider = $default;
            $body
        })
    };
    ($network:expr, $config:expr, |$provider:ident $(, $network_type:ident)?| $body:expr, _ => $default:expr) => {
        match $network {
            #[cfg(feature = "base")]
            Some(NetworkVariant::Base) => {
                $(type $network_type = BaseNetwork;)?
                let $provider = ProviderBuilder::<BaseNetwork>::from_config($config)?.build()?;
                $body
            }
            #[cfg(feature = "optimism")]
            Some(NetworkVariant::Optimism) => {
                $(type $network_type = Optimism;)?
                let $provider = ProviderBuilder::<Optimism>::from_config($config)?.build()?;
                $body
            }
            Some(NetworkVariant::Tempo) => {
                $(type $network_type = TempoNetwork;)?
                let $provider = ProviderBuilder::<TempoNetwork>::from_config($config)?.build()?;
                $body
            }
            _ => $default,
        }
    };
}

/// Run the `cast` command-line interface.
pub fn run() -> Result<()> {
    GlobalArgs::check_markdown_help::<CastArgs>();

    let warnings = setup().inspect_err(|_| {
        let _ = GlobalArgs::init_error_shell::<CastArgs>();
    })?;

    let args = CastArgs::parse();
    args.global.init()?;
    for warning in warnings {
        let _ = foundry_common::sh_warn!("{warning}");
    }
    args.global.tokio_runtime().block_on(async {
        match run_command(args).await {
            Err(err) if shell::is_json() && err.downcast_ref::<JsonError>().is_none() => {
                Err(json_failure(err).await.into())
            }
            result => result,
        }
    })
}

/// Setup the global logger and other utilities.
pub fn setup() -> Result<Vec<String>> {
    let warnings = utils::common_setup()?;
    utils::subscriber();

    Ok(warnings)
}

/// Run the subcommand.
#[allow(clippy::large_stack_frames)]
pub async fn run_command(args: CastArgs) -> Result<()> {
    match args.cmd {
        // Constants
        CastSubcommand::Conversion(
            ConversionSubcommand::MaxInt { r#type } | ConversionSubcommand::MaxUint { r#type },
        ) => {
            print_scalar(int_bound(&r#type, true)?)?;
        }
        CastSubcommand::Conversion(ConversionSubcommand::MinInt { r#type }) => {
            print_scalar(int_bound(&r#type, false)?)?
        }
        CastSubcommand::Conversion(ConversionSubcommand::AddressZero) => {
            print_scalar(format!("{:?}", Address::ZERO))?
        }
        CastSubcommand::Conversion(ConversionSubcommand::HashZero) => {
            print_scalar(format!("{:?}", B256::ZERO))?
        }

        // Conversions & transformations
        CastSubcommand::Conversion(ConversionSubcommand::FromUtf8 { text }) => {
            print_scalar(hex::encode_prefixed(stdin::unwrap(text, false)?))?;
        }
        CastSubcommand::Conversion(ConversionSubcommand::ToAscii { hexdata }) => {
            let bytes = hex::decode(stdin::unwrap(hexdata, false)?.trim())?;
            eyre::ensure!(bytes.iter().all(u8::is_ascii), "Invalid ASCII bytes");
            print_scalar(String::from_utf8(bytes).unwrap())?;
        }
        CastSubcommand::Conversion(ConversionSubcommand::ToUtf8 { hexdata }) => {
            let bytes = hex::decode(stdin::unwrap(hexdata, false)?.trim())?;
            print_scalar(String::from_utf8_lossy(&bytes).into_owned())?;
        }
        CastSubcommand::Conversion(ConversionSubcommand::FromFixedPoint { value, decimals }) => {
            let (value, decimals) = stdin::unwrap2(value, decimals)?;
            print_scalar(parse_units(&value, parse_unit(&decimals)?)?.to_string())?;
        }
        CastSubcommand::Conversion(ConversionSubcommand::ToFixedPoint { value, decimals }) => {
            let (value, decimals) = stdin::unwrap2(value, decimals)?;

            let number = NumberWithBase::parse_int(&value, None)?;
            let sign = if number.is_nonnegative() { "" } else { "-" };
            let mut value = number.to_string().trim_start_matches('-').to_string();
            let value_len = value.len();
            let decimals_num = NumberWithBase::parse_uint(&decimals, None)?.number();
            let decimals: usize = decimals_num
                .try_into()
                .ok()
                .filter(|&d: &usize| d <= u16::MAX as usize)
                .ok_or_else(|| eyre::eyre!("decimals out of range: {decimals_num}"))?;

            if decimals >= value_len {
                value = format!("0.{value:0>decimals$}");
            } else {
                value.insert(value_len - decimals, '.');
            }
            print_scalar(format!("{sign}{value}"))?;
        }
        CastSubcommand::Conversion(ConversionSubcommand::ConcatHex { data }) => {
            let input;
            let values = if data.is_empty() {
                input = stdin::read(true)?;
                itertools::Either::Left(input.split_whitespace())
            } else {
                itertools::Either::Right(data.iter().map(String::as_str))
            };
            let out = values.map(strip_0x).collect::<String>();
            eyre::ensure!(hex::check_raw(&out), "invalid hex data: {out}");
            print_scalar(format!("0x{out}"))?;
        }
        CastSubcommand::Conversion(ConversionSubcommand::FromBin) => {
            print_scalar(hex::encode_prefixed(stdin::read_bytes(false)?))?;
        }
        CastSubcommand::Conversion(ConversionSubcommand::ToHexdata { input }) => {
            let value = stdin::unwrap_line(input)?;
            let output = match value {
                s if s.starts_with('@') => hex::encode(std::env::var(&s[1..])?),
                s if s.starts_with('/') => hex::encode(fs::read(s)?),
                s => s.split(':').map(|s| strip_0x(s).to_lowercase()).collect(),
            };
            eyre::ensure!(hex::check_raw(&output), "invalid hex data: {output}");
            print_scalar(format!("0x{output}"))?;
        }
        CastSubcommand::Conversion(ConversionSubcommand::ToCheckSumAddress {
            address,
            chain_id,
        }) => {
            print_scalar(stdin::unwrap_line(address)?.to_checksum(chain_id))?;
        }
        CastSubcommand::Conversion(ConversionSubcommand::ToUint256 { value }) => {
            let n = NumberWithBase::parse_uint(&stdin::unwrap_line(value)?, None)?;
            print_scalar(format!("{n:#066x}"))?;
        }
        CastSubcommand::Conversion(ConversionSubcommand::ToInt256 { value }) => {
            let n = NumberWithBase::parse_int(&stdin::unwrap_line(value)?, None)?;
            eyre::ensure!(
                !n.is_nonnegative() || n.number() <= I256::MAX.into_raw(),
                "value out of range for a signed 256-bit integer"
            );
            print_scalar(format!("{n:#066x}"))?;
        }
        CastSubcommand::Conversion(ConversionSubcommand::ToUnit { value, unit }) => {
            let value = stdin::unwrap_line(value)?;
            let value = DynSolType::coerce_str(&DynSolType::Uint(256), &value)?
                .as_uint()
                .wrap_err("Could not convert to uint")?
                .0;
            let unit = parse_unit(&unit).wrap_err("could not parse units")?;
            print_scalar(trim_empty_fraction(ParseUnits::U256(value).format_units(unit)))?;
        }
        CastSubcommand::Conversion(ConversionSubcommand::ParseUnits { value, unit }) => {
            let value = stdin::unwrap_line(value)?;
            let unit = Unit::new(unit).ok_or_else(|| eyre::eyre!("invalid unit"))?;

            print_scalar(parse_units(&value, unit)?.to_string())?;
        }
        CastSubcommand::Conversion(ConversionSubcommand::FormatUnits { value, unit }) => {
            print_scalar(format_units(&stdin::unwrap_line(value)?, unit)?)?;
        }
        CastSubcommand::Conversion(ConversionSubcommand::FromWei { value, unit }) => {
            let value = NumberWithBase::parse_int(&stdin::unwrap_line(value)?, None)?;
            print_scalar(format_signed_units(value, parse_unit(&unit)?))?;
        }
        CastSubcommand::Conversion(ConversionSubcommand::ToWei { value, unit }) => {
            let value = stdin::unwrap_line(value)?;
            let unit = parse_unit(&unit).wrap_err("could not parse units")?;
            print_scalar(parse_units(&value, unit)?.to_string())?;
        }
        CastSubcommand::Conversion(ConversionSubcommand::FromRlp { value, as_int }) => {
            let bytes = hex::decode(stdin::unwrap_line(value)?).wrap_err("Could not decode hex")?;
            let value = if as_int {
                decode_exact::<U256>(&bytes)?.to_string()
            } else {
                decode_exact::<crate::rlp_converter::Item>(&bytes)
                    .wrap_err("Could not decode rlp")?
                    .to_string()
            };
            print_scalar(value)?;
        }
        CastSubcommand::Conversion(ConversionSubcommand::ToRlp { value }) => {
            let value = stdin::unwrap_line(value)?;
            let val =
                serde_json::from_str(&value).unwrap_or_else(|_| serde_json::Value::String(value));
            let item = crate::rlp_converter::Item::value_to_item(&val)?;
            print_scalar(hex::encode_prefixed(encode(item)))?;
        }
        CastSubcommand::Conversion(ConversionSubcommand::ToHex(ToBaseArgs { value, base_in })) => {
            let value = stdin::unwrap_line(value)?;
            print_scalar(to_base(&value, base_in.as_deref(), "hex")?)?;
        }
        CastSubcommand::Conversion(ConversionSubcommand::ToDec(ToBaseArgs { value, base_in })) => {
            let value = stdin::unwrap_line(value)?;
            print_scalar(to_base(&value, base_in.as_deref(), "dec")?)?;
        }
        CastSubcommand::Conversion(ConversionSubcommand::ToBase {
            base: ToBaseArgs { value, base_in },
            base_out,
        }) => {
            let (value, base_out) = stdin::unwrap2(value, base_out)?;
            print_scalar(to_base(&value, base_in.as_deref(), &base_out)?)?;
        }
        CastSubcommand::Conversion(ConversionSubcommand::ToBytes32 { bytes }) => {
            let s = stdin::unwrap_line(bytes)?;
            let s = strip_0x(&s);
            if s.len() > 64 {
                eyre::bail!("string >32 bytes");
            }
            if !s.len().is_multiple_of(2) {
                eyre::bail!("odd number of digits");
            }

            let padded = format!("{s:0<64}");
            print_scalar(padded.parse::<B256>()?.to_string())?;
        }
        CastSubcommand::Conversion(ConversionSubcommand::ToBytesMemory { data }) => {
            let data = stdin::unwrap_line(data)?;
            const WORD: usize = 32;

            let data = hex::decode(data).wrap_err("Could not decode hex")?;
            let padded_len = data.len().next_multiple_of(WORD);
            let mut out = Vec::with_capacity(WORD + padded_len);
            out.extend_from_slice(&U256::from(data.len()).to_be_bytes::<WORD>());
            out.extend_from_slice(&data);
            out.resize(WORD + padded_len, 0);
            print_scalar(hex::encode_prefixed(out))?;
        }
        CastSubcommand::Conversion(ConversionSubcommand::Pad { data, right, left: _, len }) => {
            let s = stdin::unwrap_line(data)?;
            let s = strip_0x(&s);
            let hex_len = len
                .checked_mul(2)
                .filter(|&h| h <= u16::MAX as usize)
                .ok_or_else(|| eyre::eyre!("len out of range: {len}"))?;

            // Validate input
            if s.len() > hex_len {
                eyre::bail!("input length exceeds target length");
            }
            if !s.chars().all(|c| c.is_ascii_hexdigit()) {
                eyre::bail!("input is not a valid hex");
            }

            print_scalar(if right {
                format!("0x{s:0<hex_len$}")
            } else {
                format!("0x{s:0>hex_len$}")
            })?;
        }
        CastSubcommand::Conversion(ConversionSubcommand::FormatBytes32String { string }) => {
            let s = stdin::unwrap_line(string)?;
            let str_bytes: &[u8] = s.as_bytes();
            eyre::ensure!(
                str_bytes.len() <= 32,
                "bytes32 strings must not exceed 32 bytes in length"
            );

            let mut bytes32: [u8; 32] = [0u8; 32];
            bytes32[..str_bytes.len()].copy_from_slice(str_bytes);
            print_scalar(hex::encode_prefixed(bytes32))?;
        }
        CastSubcommand::Conversion(ConversionSubcommand::ParseBytes32String { bytes }) => {
            let s = stdin::unwrap_line(bytes)?;
            let bytes = hex::decode(s)?;
            eyre::ensure!(bytes.len() == 32, "expected 32 byte hex-string");
            let len = bytes.iter().take_while(|x| **x != 0).count();
            print_scalar(std::str::from_utf8(&bytes[..len])?)?;
        }
        CastSubcommand::Conversion(ConversionSubcommand::ParseBytes32Address { bytes }) => {
            let s = stdin::unwrap_line(bytes)?;
            let s = strip_0x(&s);
            if s.len() != 64 {
                eyre::bail!("expected 64 byte hex-string, got {s}");
            }
            let Some(s) = s.strip_prefix("000000000000000000000000") else {
                eyre::bail!("Not convertible to address, there are non-zero bytes");
            };
            print_scalar(Address::from_str(s)?.to_checksum(None))?;
        }

        // ABI encoding & decoding
        CastSubcommand::Abi(AbiSubcommand::DecodeAbi { sig, calldata, input }) => {
            let values = abi_decode_calldata(&sig, &calldata, input, false)?;
            let warnings = if input {
                trailing_bytes_warning(&values, &hex::decode(&calldata)?)
            } else {
                Vec::new()
            };
            print_tokens_with_warnings(&values, warnings)?;
        }
        CastSubcommand::Abi(AbiSubcommand::AbiEncode { sig, packed, args }) => {
            let out = if packed {
                // If the signature is a tuple, we need to prefix it to make it a function
                let sig = if sig.trim_start().starts_with('(') { format!("foo{sig}") } else { sig };

                let func = get_func(&sig)?;
                let encoded = encode_function_args_packed(&func, &args).map_err(|e| {
                    let e = with_trailing_flag_hint(e, func.inputs.len(), &args);
                    eyre::eyre!("Could not ABI encode the function and arguments: {e}")
                })?;
                hex::encode_prefixed(encoded)
            } else {
                let func = get_func(&sig)?;
                let encoded = encode_function_args_raw(&func, &args).map_err(|e| {
                    let e = with_trailing_flag_hint(e, func.inputs.len(), &args);
                    eyre::eyre!("Could not ABI encode the function and arguments: {e}")
                })?;
                hex::encode_prefixed(encoded)
            };
            print_scalar(out)?;
        }
        CastSubcommand::Abi(AbiSubcommand::AbiEncodeEvent { sig, args }) => {
            let event = get_event(&sig)?;
            if event.inputs.len() != args.len() {
                let err = eyre::eyre!(
                    "encode length mismatch: expected {} types, got {}",
                    event.inputs.len(),
                    args.len(),
                );
                return Err(with_trailing_flag_hint(err, event.inputs.len(), &args));
            }

            let types = event
                .inputs
                .iter()
                .map(Specifier::<DynSolType>::resolve)
                .collect::<Result<Vec<_>, _>>()?;
            let tokens = std::iter::zip(&types, &args)
                .map(|(ty, arg)| Ok(DynSolType::coerce_str(ty, arg.as_ref())?))
                .collect::<Result<Vec<_>>>()?;

            let mut topics = if event.anonymous { vec![] } else { vec![event.selector()] };
            // Non-indexed parameters are encoded together as the event body.
            let mut data_tokens = Vec::new();
            for (input, token) in event.inputs.iter().zip(tokens) {
                if input.indexed {
                    topics.push(encode_event_topic(&token));
                } else {
                    data_tokens.push(token);
                }
            }

            let data = DynSolValue::Tuple(data_tokens).abi_encode_params();
            let log_data = LogData::new_unchecked(topics, data.into());
            if shell::is_json() {
                #[derive(serde::Serialize)]
                struct EncodedEvent {
                    topics: Vec<String>,
                    data: String,
                }
                print_json_object(EncodedEvent {
                    topics: log_data.topics().iter().map(|t| t.to_string()).collect(),
                    data: hex::encode_prefixed(&log_data.data),
                })?;
            } else {
                for (i, topic) in log_data.topics().iter().enumerate() {
                    sh_println!("[topic{i}]: {topic}")?;
                }
                if !log_data.data.is_empty() {
                    sh_println!("[data]: {}", hex::encode_prefixed(log_data.data))?;
                }
            }
        }
        CastSubcommand::Abi(AbiSubcommand::DecodeCalldata { sig, calldata, file }) => {
            let raw_hex = match file {
                Some(file_path) => fs::read_to_string(&file_path)?.trim().to_string(),
                None => calldata.unwrap(),
            };
            let (values, warnings) = decode_calldata_args(&sig, &raw_hex)?;
            print_tokens_with_warnings(&values, warnings)?;
        }
        CastSubcommand::Abi(AbiSubcommand::CalldataEncode { sig, args, file }) => {
            let func = get_func(&sig)?;
            let encoded = match file {
                Some(file_path) => {
                    let args = fs::read_to_string(file_path)?
                        .lines()
                        .map(str::trim)
                        .filter(|line| !line.is_empty())
                        .map(String::from)
                        .collect::<Vec<_>>();
                    encode_function_args(&func, &args)?
                }
                None => encode_function_args(&func, &args)
                    .map_err(|e| with_trailing_flag_hint(e, func.inputs.len(), &args))?,
            };
            print_scalar(hex::encode_prefixed(encoded))?;
        }
        CastSubcommand::Abi(AbiSubcommand::DecodeString { data }) => {
            print_tokens(&abi_decode_calldata("Any(string)", &data, true, true)?)?;
        }
        CastSubcommand::Abi(AbiSubcommand::DecodeEvent { sig, data, topics }) => {
            let decoded_values = if let Some(event_sig) = sig {
                let event = get_event(&event_sig)?;
                let data = hex::decode(data)?;
                if topics.is_empty() {
                    abi_decode_event_data(&event, &data)?
                } else {
                    let decoded = event.decode_log_parts(topics, &data)?;
                    let mut indexed = decoded.indexed.into_iter();
                    let mut body = decoded.body.into_iter();
                    event
                        .inputs
                        .iter()
                        .map(|input| {
                            if input.indexed { indexed.next() } else { body.next() }
                                .expect("decoded event has a value for each input")
                        })
                        .collect()
                }
            } else {
                let data = strip_0x(&data);
                let selector: B256 = data.get(..64).unwrap_or_default().parse()?;
                let Some(event) = SignaturesIdentifier::new(false)?.identify_event(selector).await
                else {
                    eyre::bail!("No matching event signature found for selector `{selector}`");
                };
                // Keep `--json` stdout a single JSON document.
                if shell::is_json() {
                    let _ = sh_eprintln!("{}", event.signature());
                } else {
                    let _ = sh_println!("{}", event.signature());
                }
                let expected = event.selector();
                eyre::ensure!(
                    expected == selector,
                    alloy_dyn_abi::Error::EventSignatureMismatch { expected, actual: selector }
                );
                let data = hex::decode(data.get(64..).unwrap_or_default())?;
                // Indexed parameters are not in DATA, but logs sharing a topic0 can index different
                // parameters, like ERC-20 and ERC-721 `Transfer`. Keep the cached indexed flags
                // only if the non-indexed parameters account for all of DATA, otherwise decode
                // every parameter from DATA.
                match abi_decode_event_data(&event, &data) {
                    Ok(values)
                        if DynSolValue::Tuple(values.clone()).abi_encode_params().len()
                            == data.len() =>
                    {
                        values
                    }
                    _ => abi_decode_event_data(&get_event(&event.signature())?, &data)?,
                }
            };
            print_tokens(&decoded_values)?;
        }
        CastSubcommand::Abi(AbiSubcommand::DecodeError { sig, data }) => {
            let error = if let Some(err_sig) = sig {
                get_error(&err_sig)?
            } else {
                let data = strip_0x(&data);
                let selector = data.get(..8).unwrap_or_default();
                let Some(error) =
                    SignaturesIdentifier::new(false)?.identify_error(selector.parse()?).await
                else {
                    eyre::bail!("No matching error signature found for selector `{selector}`");
                };
                // Keep `--json` stdout a single JSON document.
                if shell::is_json() {
                    let _ = sh_eprintln!("{}", error.signature());
                } else {
                    let _ = sh_println!("{}", error.signature());
                }
                error
            };
            print_tokens(&error.decode_error(&hex::decode(data)?)?.body)?;
        }
        CastSubcommand::Abi(AbiSubcommand::Interface(cmd)) => cmd.run().await?,
        CastSubcommand::Abi(AbiSubcommand::CreationCode(cmd)) => cmd.run().await?,
        CastSubcommand::Abi(AbiSubcommand::ConstructorArgs(cmd)) => cmd.run().await?,
        CastSubcommand::Abi(AbiSubcommand::Artifact(cmd)) => cmd.run().await?,
        CastSubcommand::Abi(AbiSubcommand::Bind(cmd)) => cmd.run().await?,
        CastSubcommand::Abi(AbiSubcommand::B2EPayload(cmd)) => cmd.run().await?,
        CastSubcommand::Abi(AbiSubcommand::PrettyCalldata { calldata, offline }) => {
            let calldata = stdin::unwrap_line(calldata)?;
            print_scalar(pretty_calldata(&calldata, offline).await?.to_string())?;
        }
        // JSON: --optimize conflicts with --json at the clap level; optimize=None uses print_scalar
        CastSubcommand::Abi(AbiSubcommand::Sig { sig, optimize }) => {
            let sig = stdin::unwrap_line(sig)?;
            match optimize {
                Some(opt) => {
                    sh_status!("Starting to optimize signature...")?;
                    let start_time = Instant::now();
                    let (selector, signature) = get_selector(&sig, opt)?;
                    sh_status!("Successfully generated in {:?}", start_time.elapsed())?;
                    sh_println!("Selector: {selector}")?;
                    sh_println!("Optimized signature: {signature}")?;
                }
                None => print_scalar(get_selector(&sig, 0)?.0)?,
            }
        }

        // Blockchain & RPC queries
        CastSubcommand::Query(QuerySubcommand::AccessList(cmd)) => cmd.run().await?,
        CastSubcommand::Query(QuerySubcommand::Age { block, rpc }) => {
            let timestamp = rpc_provider(&rpc)?
                .get_block(block.unwrap_or_default())
                .await?
                .ok_or_eyre("block not found")?
                .header
                .timestamp;
            let age = i64::try_from(timestamp)
                .ok()
                .and_then(|timestamp| chrono::DateTime::from_timestamp(timestamp, 0))
                .ok_or_eyre("invalid timestamp")?
                .format("%a %b %e %H:%M:%S %Y");
            print_scalar(format!("{age} UTC"))?;
        }
        CastSubcommand::Query(QuerySubcommand::Balance {
            block,
            who,
            ether,
            rpc,
            erc20,
            overrides,
        }) => {
            if erc20.is_none() && !overrides.is_empty() {
                eyre::bail!("call overrides require `--erc20` when using `cast balance`");
            }
            let (provider, account_addr) = rpc_provider_and_address(&rpc, who).await?;

            match erc20 {
                Some(token) => {
                    let token = IERC20::new(token, &provider);
                    let balance_call =
                        token.balanceOf(account_addr).block(block.unwrap_or_default());
                    let balance = overrides.apply(balance_call.call())?.await?;

                    sh_warn!("--erc20 flag is deprecated, use `cast erc20 balance` instead")?;
                    print_scalar(format_uint_exp(balance))?;
                }
                None => {
                    let value = provider
                        .get_balance(account_addr)
                        .block_id(block.unwrap_or_default())
                        .await?;
                    if value == NATIVE_BALANCE_PLACEHOLDER {
                        sh_warn!(
                            "Tempo has no native token, so this balance is a placeholder; use \
                             `cast erc20 balance <TOKEN> {account_addr}` for a TIP-20 balance, \
                             such as PathUSD ({PATH_USD_ADDRESS}) or OUSD ({OUSD_ADDRESS})"
                        )?;
                    }
                    let out = if ether {
                        ParseUnits::U256(value).format_units(Unit::ETHER)
                    } else {
                        value.to_string()
                    };
                    print_scalar(out)?;
                }
            }
        }
        CastSubcommand::Query(QuerySubcommand::BaseFee { block, rpc }) => {
            let fee = rpc_provider(&rpc)?
                .get_block(block.unwrap_or_default())
                .await?
                .ok_or_eyre("block not found")?
                .header
                .base_fee_per_gas
                .ok_or_eyre("base fee not found")?;
            print_scalar(fee.to_string())?;
        }
        CastSubcommand::Query(QuerySubcommand::Block {
            block,
            full,
            fields,
            raw,
            rpc,
            network,
        }) => {
            let config = rpc.load_config()?;
            #[cfg(feature = "base")]
            let network = if network.is_none() && (raw || fields.iter().any(|f| f == "raw")) {
                crate::cmd::resolve_transaction_network(&config, false)
                    .await?
                    .is_base()
                    .then_some(NetworkVariant::Base)
            } else {
                network
            };
            let block = block.unwrap_or_default();
            // Can use either --raw or specify raw as a field
            let output = if raw || fields.contains(&"raw".into()) {
                with_network_provider!(
                    network,
                    &config,
                    ProviderBuilder::<Ethereum>::from_config(&config)?.build()?,
                    |provider, N| {
                        let block_id = block;
                        let block = provider
                            .get_block(block_id)
                            .kind(full.into())
                            .await?
                            .ok_or_else(|| eyre::eyre!("block {:?} not found", block_id))?;
                        hex::encode_prefixed(alloy_rlp::encode(
                            AsRef::<<N as Network>::Header>::as_ref(block.header()),
                        ))
                    }
                )
            } else {
                let provider = utils::get_provider(&config)?;
                if fields.contains(&"transactions".into()) && !full {
                    eyre::bail!("use --full to view transactions");
                }

                let block = provider
                    .get_block(block)
                    .kind(full.into())
                    .await?
                    .ok_or_else(|| eyre::eyre!("block {:?} not found", block))?;

                if !fields.is_empty() {
                    let mut result = String::new();
                    for field in fields {
                        result.push_str(
                            &get_pretty_block_attr::<alloy_network::AnyNetwork>(&block, &field)
                                .unwrap_or_else(|| format!("{field} is not a valid block field")),
                        );

                        result.push('\n');
                    }
                    result.trim_end().to_string()
                } else if shell::is_json() {
                    serde_json::to_value(&block).unwrap().to_string()
                } else {
                    block.pretty()
                }
            };
            print_json_value_or_scalar(output)?;
        }
        CastSubcommand::Query(QuerySubcommand::BlockNumber { rpc, block }) => {
            let provider = rpc_provider(&rpc)?;
            let number = match block {
                Some(id) => {
                    provider
                        .get_block(id)
                        .await?
                        .ok_or_else(|| eyre::eyre!("block {id:?} not found"))?
                        .header
                        .number
                }
                None => provider.get_block_number().await?,
            };
            print_scalar(number)?;
        }
        CastSubcommand::Query(QuerySubcommand::Bal(cmd)) => cmd.run().await?,
        CastSubcommand::Query(QuerySubcommand::Chain { rpc }) => {
            let provider = rpc_provider(&rpc)?;
            const GENESIS_CHAINS: &[(&str, &str)] = &[
                ("0xa3c565fc15c7478862d50ccd6561e3c06b24cc509bf388941c25ea985ce32cb9", "kovan"),
                ("0x41941023680923e0fe4d74a34bdac8141f2540e3ae90623718e47d66d1ca4a2d", "ropsten"),
                (
                    "0x7ca38a1916c42007829c55e69d3e9a73265554b586a499015373241b8a3fa48b",
                    "optimism-mainnet",
                ),
                (
                    "0xc1fc15cd51159b1f1e5cbc4b82e85c1447ddfa33c52cf1d98d14fba0d6354be1",
                    "optimism-goerli",
                ),
                (
                    "0x02adc9b449ff5f2467b8c674ece7ff9b21319d76c4ad62a67a70d552655927e5",
                    "optimism-kovan",
                ),
                ("0x521982bd54239dc71269eefb58601762cc15cfb2978e0becb46af7962ed6bfaa", "fraxtal"),
                (
                    "0x910f5c4084b63fd860d0c2f9a04615115a5a991254700b39ba072290dbd77489",
                    "fraxtal-testnet",
                ),
                (
                    "0x7ee576b35482195fc49205cec9af72ce14f003b9ae69f6ba0faef4514be8b442",
                    "arbitrum-mainnet",
                ),
                ("0x0cd786a2425d16f152c658316c423e6ce1181e15c3295826d7c9904cba9ce303", "morden"),
                ("0x6341fd3daf94b748c72ced5a5b26028f2474f5f00d824504e4fa37a75767e177", "rinkeby"),
                ("0xbf7e331f7f7c1dd2e05159666b3bf8bc7a8a3a9eb1d518969eab529dd9b88c1a", "goerli"),
                ("0x14c2283285a88fe5fce9bf5c573ab03d6616695d717b12a127188bcacfc743c4", "kotti"),
                (
                    "0xa9c28ce2141b56c474f1dc504bee9b01eb1bd7d1a507580d5519d4437a97de1b",
                    "polygon-pos",
                ),
                (
                    "0x7202b2b53c5a0836e773e319d18922cc756dd67432f9a1f65352b61f4406c697",
                    "polygon-pos-amoy-testnet",
                ),
                (
                    "0x81005434635456a16f74ff7023fbe0bf423abbc8a8deb093ffff455c0ad3b741",
                    "polygon-zkevm",
                ),
                (
                    "0x676c1a76a6c5855a32bdf7c61977a0d1510088a4eeac1330466453b3d08b60b9",
                    "polygon-zkevm-cardona-testnet",
                ),
                ("0x4f1dd23188aab3a76b463e4af801b52b1248ef073c648cbdc4c9333d3da79756", "gnosis"),
                ("0xada44fd8d2ecab8b08f256af07ad3e777f17fb434f8f8e678b312f576212ba9a", "chiado"),
                ("0x6d3c66c5357ec91d5c43af47e234a939b22557cbb552dc45bebbceeed90fbe34", "bsctest"),
                ("0x0d21840abff46b96c84b2ac9e10e4f5cdaeb5693cb665db62a2f3b02d2d57b5b", "bsc"),
                ("0x23a2658170ba70d014ba0d0d2709f8fbfe2fa660cd868c5f282f991eecbe38ee", "ink"),
                (
                    "0xe5fd5cf0be56af58ad5751b401410d6b7a09d830fa459789746a3d0dd1c79834",
                    "ink-sepolia",
                ),
            ];

            let genesis_hash = provider
                .get_block_by_number(0.into())
                .await?
                .ok_or_eyre("block not found")?
                .header
                .hash
                .to_string();
            let chain = match genesis_hash.as_str() {
                // Ethereum and Ethereum Classic share the genesis block and split at the DAO fork.
                "0xd4e56740f876aef8c010b86a40d5f56745a118d0906a34e69aec8c0db1cb8fa3" => {
                    match provider
                        .get_block_by_number(1920000.into())
                        .await?
                        .ok_or_eyre("block not found")?
                        .header
                        .hash
                        .to_string()
                        .as_str()
                    {
                        "0x94365e3a8c0b35089c1d1195081fe7489b528a84b22199c916180db8b28ade7f" => {
                            "etclive"
                        }
                        _ => "ethlive",
                    }
                }
                // Avalanche and Fuji share the genesis block.
                "0x31ced5b9beb7f8782b014660da0cb18cc409f121f408186886e1ca3e8eeca96b" => {
                    match provider
                        .get_block_by_number(1.into())
                        .await?
                        .ok_or_eyre("block not found")?
                        .header
                        .hash
                        .to_string()
                        .as_str()
                    {
                        "0x738639479dc82d199365626f90caa82f7eafcfe9ed354b456fb3d294597ceb53" => {
                            "avalanche-fuji"
                        }
                        _ => "avalanche",
                    }
                }
                hash => GENESIS_CHAINS
                    .iter()
                    .find(|(genesis, _)| *genesis == hash)
                    .map_or("unknown", |(_, chain)| chain),
            };
            print_scalar(chain)?;
        }
        CastSubcommand::Query(QuerySubcommand::ChainId { rpc }) => {
            print_scalar(rpc_provider(&rpc)?.get_chain_id().await?.to_string())?;
        }
        CastSubcommand::Query(QuerySubcommand::Client { rpc }) => {
            print_scalar(rpc_provider(&rpc)?.get_client_version().await?)?;
        }
        CastSubcommand::Query(QuerySubcommand::Code { block, who, disassemble, rpc }) => {
            let (provider, who) = rpc_provider_and_address(&rpc, who).await?;
            let code = provider.get_code_at(who).block_id(block.unwrap_or_default()).await?;
            print_scalar(if disassemble {
                crate::cmd::disassemble(&code)?
            } else {
                code.to_string()
            })?;
        }
        CastSubcommand::Query(QuerySubcommand::Codesize { block, who, rpc }) => {
            let (provider, who) = rpc_provider_and_address(&rpc, who).await?;
            print_scalar(
                provider
                    .get_code_at(who)
                    .block_id(block.unwrap_or_default())
                    .await?
                    .len()
                    .to_string(),
            )?;
        }
        CastSubcommand::Query(QuerySubcommand::ComputeAddress {
            address,
            nonce,
            salt,
            init_code,
            init_code_hash,
            rpc,
        }) => {
            let address = stdin::unwrap_line(address)?;
            let salt = salt.unwrap_or(B256::ZERO);
            let computed = if let Some(init_code_hash) = init_code_hash {
                address.create2(salt, init_code_hash)
            } else if let Some(init_code) = init_code {
                address.create2(salt, keccak256(hex::decode(init_code)?))
            } else {
                // CREATE addresses depend on the deployer nonce, which is fetched over RPC.
                let nonce = match nonce {
                    Some(nonce) => nonce,
                    None => rpc_provider(&rpc)?.get_transaction_count(address).await?,
                };
                address.create(nonce)
            };
            print_scalar(computed.to_checksum(None))?;
        }
        CastSubcommand::Query(QuerySubcommand::Disassemble { bytecode }) => {
            let bytecode = stdin::unwrap_line(bytecode)?;
            print_scalar(crate::cmd::disassemble(&hex::decode(bytecode)?)?)?;
        }
        CastSubcommand::Query(QuerySubcommand::Selectors { bytecode, resolve }) => {
            let bytecode = stdin::unwrap_line(bytecode)?;
            let code = hex::decode(&bytecode)?;
            let info = evmole::contract_info(
                evmole::ContractInfoArgs::new(&code)
                    .with_selectors()
                    .with_arguments()
                    .with_state_mutability(),
            );
            let functions = info
                .functions
                .expect("functions extraction was requested")
                .into_iter()
                .filter(|f| f.dispatch == evmole::SelectorDispatch::Abi)
                .map(|f| {
                    let arguments = f
                        .arguments
                        .expect("arguments extraction was requested")
                        .iter()
                        .map(|t| t.sol_type_name())
                        .collect::<Vec<_>>()
                        .join(",");
                    let mutability =
                        f.state_mutability.expect("state_mutability extraction was requested");
                    (
                        alloy_primitives::Selector::from(f.selector),
                        arguments,
                        mutability.as_json_str(),
                    )
                })
                .collect::<Vec<_>>();

            let resolve_results: Vec<String> = if resolve {
                let selectors = functions
                    .iter()
                    .map(|&(selector, ..)| SelectorKind::Function(selector))
                    .collect::<Vec<_>>();
                let ds = decode_selectors(&selectors).await?;
                ds.into_iter().map(|v| v.join("|")).collect()
            } else {
                vec![]
            };

            if shell::is_json() {
                #[derive(serde::Serialize)]
                struct SelectorInfo {
                    selector: String,
                    arguments: String,
                    state_mutability: String,
                    #[serde(skip_serializing_if = "Option::is_none")]
                    resolved: Option<String>,
                }
                let infos = functions
                    .into_iter()
                    .enumerate()
                    .map(|(pos, (selector, arguments, state_mutability))| SelectorInfo {
                        selector: selector.to_string(),
                        arguments,
                        state_mutability: state_mutability.to_string(),
                        resolved: resolve_results.get(pos).cloned(),
                    })
                    .collect::<Vec<_>>();
                print_json_object(infos)?;
            } else {
                let max_args_len = functions.iter().map(|r| r.1.len()).max().unwrap_or(0);
                let max_mutability_len = functions.iter().map(|r| r.2.len()).max().unwrap_or(0);
                for (pos, (selector, arguments, state_mutability)) in
                    functions.into_iter().enumerate()
                {
                    if resolve {
                        let resolved = &resolve_results[pos];
                        sh_println!(
                            "{selector}\t{arguments:max_args_len$}\t{state_mutability:max_mutability_len$}\t{resolved}"
                        )?
                    } else {
                        sh_println!("{selector}\t{arguments:max_args_len$}\t{state_mutability}")?
                    }
                }
            }
        }
        CastSubcommand::Query(QuerySubcommand::FindBlock(cmd)) => cmd.run().await?,
        CastSubcommand::Query(QuerySubcommand::GasPrice { rpc }) => {
            print_scalar(rpc_provider(&rpc)?.get_gas_price().await?.to_string())?;
        }
        CastSubcommand::Query(QuerySubcommand::Index { key_type, key, slot_number }) => {
            let mut hasher = Keccak256::new();

            let k_ty = DynSolType::parse(&key_type).wrap_err("Could not parse type")?;
            let k = k_ty.coerce_str(&key).wrap_err("Could not parse value")?;
            match k_ty {
                // For value types, `h` pads the value to 32 bytes in the same way as when storing
                // the value in memory.
                DynSolType::Bool
                | DynSolType::Int(_)
                | DynSolType::Uint(_)
                | DynSolType::FixedBytes(_)
                | DynSolType::Address
                | DynSolType::Function => hasher.update(k.as_word().unwrap()),

                // For strings and byte arrays, `h(k)` is just the unpadded data.
                DynSolType::String | DynSolType::Bytes => hasher.update(k.as_packed_seq().unwrap()),

                DynSolType::Array(..)
                | DynSolType::FixedArray(..)
                | DynSolType::Tuple(..)
                | DynSolType::CustomStruct { .. } => {
                    eyre::bail!("Type `{k_ty}` is not supported as a mapping key");
                }
            }

            let p = DynSolType::Uint(256)
                .coerce_str(&slot_number)
                .wrap_err("Could not parse slot number")?;
            let p = p.as_word().unwrap();
            hasher.update(p);

            let location = hasher.finalize();
            print_scalar(location.to_string())?;
        }
        CastSubcommand::Query(QuerySubcommand::IndexErc7201 { id, formula_id }) => {
            eyre::ensure!(formula_id == "erc7201", "unsupported formula ID: {formula_id}");
            let id = stdin::unwrap_line(id)?;
            print_scalar(foundry_common::erc7201(&id).to_string())?;
        }
        CastSubcommand::Query(QuerySubcommand::Implementation { block, beacon, who, rpc }) => {
            let (provider, who) = rpc_provider_and_address(&rpc, who).await?;
            let slot = if beacon { EIP1967_BEACON_SLOT } else { EIP1967_IMPLEMENTATION_SLOT };
            print_scalar(address_at_slot(&provider, who, slot, block).await?)?;
        }
        CastSubcommand::Query(QuerySubcommand::Admin { block, who, rpc }) => {
            let (provider, who) = rpc_provider_and_address(&rpc, who).await?;
            print_scalar(address_at_slot(&provider, who, EIP1967_ADMIN_SLOT, block).await?)?;
        }
        CastSubcommand::Query(QuerySubcommand::Nonce { block, who, rpc }) => {
            let (provider, who) = rpc_provider_and_address(&rpc, who).await?;
            print_scalar(
                provider.get_transaction_count(who).block_id(block.unwrap_or_default()).await?,
            )?;
        }
        CastSubcommand::Query(QuerySubcommand::Codehash { block, who, slots, rpc }) => {
            let (provider, who) = rpc_provider_and_address(&rpc, who).await?;
            print_scalar(
                provider
                    .get_proof(who, slots)
                    .block_id(block.unwrap_or_default())
                    .await?
                    .code_hash
                    .to_string(),
            )?;
        }
        CastSubcommand::Query(QuerySubcommand::StorageRoot { block, who, slots, rpc }) => {
            let (provider, who) = rpc_provider_and_address(&rpc, who).await?;
            print_scalar(
                provider
                    .get_proof(who, slots)
                    .block_id(block.unwrap_or_default())
                    .await?
                    .storage_hash
                    .to_string(),
            )?;
        }
        CastSubcommand::Query(QuerySubcommand::ChannelId {
            payer,
            payee,
            token,
            salt,
            operator,
            authorized_signer,
            expiring_nonce_hash,
            reserve,
            block,
            rpc,
        }) => {
            let provider = rpc_provider(&rpc)?;
            let payer = payer.resolve(&provider).await?;
            let payee = payee.resolve(&provider).await?;
            let token = token.resolve(&provider).await?;
            let operator = resolve_or(operator, Address::ZERO, &provider).await?;
            let authorized_signer = resolve_or(authorized_signer, Address::ZERO, &provider).await?;
            let reserve = resolve_or(reserve, TIP20_CHANNEL_RESERVE_ADDRESS, &provider).await?;

            let channel_id = ITIP20ChannelReserve::new(reserve, &provider)
                .computeChannelId(
                    payer,
                    payee,
                    operator,
                    token,
                    salt,
                    authorized_signer,
                    expiring_nonce_hash,
                )
                .block(block.unwrap_or_default())
                .call()
                .await?;
            print_scalar(format!("{channel_id:#x}"))?;
        }
        CastSubcommand::Query(QuerySubcommand::Proof { address, slots, rpc, block }) => {
            let (provider, address) = rpc_provider_and_address(&rpc, address).await?;
            let value =
                provider.get_proof(address, slots).block_id(block.unwrap_or_default()).await?;
            print_json_object(value)?;
        }
        CastSubcommand::Query(QuerySubcommand::Rpc(cmd)) => cmd.run().await?,
        CastSubcommand::Query(QuerySubcommand::Storage(cmd)) => cmd.run().await?,

        // Calls & transactions
        CastSubcommand::Transaction(TransactionSubcommand::Call(cmd)) => cmd.run().await?,
        CastSubcommand::Transaction(TransactionSubcommand::Estimate(cmd)) => cmd.run().await?,
        CastSubcommand::Transaction(TransactionSubcommand::MakeTx(cmd)) => cmd.run().await?,
        CastSubcommand::Transaction(TransactionSubcommand::PublishTx {
            raw_tx,
            cast_async,
            rpc,
        }) => {
            let provider = rpc_provider(&rpc)?;
            let raw_tx = hex::decode(strip_0x(&raw_tx))?;
            let pending_tx = provider.send_raw_transaction(&raw_tx).await?;
            if cast_async {
                print_scalar(format!("{:#x}", pending_tx.inner().tx_hash()))?;
            } else {
                print_json_object(pending_tx.get_receipt().await?)?;
            }
        }
        CastSubcommand::Transaction(TransactionSubcommand::Receipt {
            tx_hash,
            field,
            cast_async,
            confirmations,
            rpc,
        }) => {
            // JSON: The receipt helper already formats the output.
            sh_println!(
                "{}",
                CastTxSender::new(rpc_provider(&rpc)?)
                    .receipt(tx_hash, field, confirmations, None, cast_async)
                    .await?
            )?
        }
        CastSubcommand::Transaction(TransactionSubcommand::Run(cmd)) => cmd.run().await?,
        CastSubcommand::Transaction(TransactionSubcommand::SendTx(cmd)) => cmd.run().await?,
        CastSubcommand::Transaction(TransactionSubcommand::BatchMakeTx(cmd)) => cmd.run().await?,
        CastSubcommand::Transaction(TransactionSubcommand::BatchSend(cmd)) => cmd.run().await?,
        CastSubcommand::Transaction(TransactionSubcommand::Classify { raw_tx, hardfork }) => {
            let raw_tx = hex::decode(stdin::unwrap_line(raw_tx)?)?;
            let out = format_lane_classification(
                &raw_tx,
                hardfork.unwrap_or_else(latest_active_tempo_hardfork),
                "failed to decode raw transaction",
            )?;
            print_json_value_or_scalar(out)?
        }
        CastSubcommand::Transaction(TransactionSubcommand::Tx {
            tx_hash,
            from,
            nonce,
            field,
            raw,
            lane,
            rpc,
            to_request,
            network,
        }) => {
            let config = rpc.load_config()?;
            #[cfg(feature = "base")]
            let network = match network {
                Some(network) => Some(network),
                None => crate::cmd::resolve_transaction_network(&config, false)
                    .await?
                    .is_base()
                    .then_some(NetworkVariant::Base),
            };
            // Can use either --raw or specify raw as a field
            let is_raw = raw || field.as_deref() == Some("raw");
            let output = if is_raw || lane {
                let encoded: Bytes = with_network_provider!(
                    network,
                    &config,
                    |provider| {
                        let tx =
                            transaction_response(&provider, tx_hash, from, nonce).await?;
                        tx.as_ref().encoded_2718().into()
                    },
                    _ => {
                        let provider = utils::get_provider(&config)?;
                        let tx =
                            transaction_response(&provider, tx_hash, from, nonce).await?;
                        FoundryTxEnvelope::encode_rpc_2718(&tx).wrap_err_with(|| {
                            format!("Cannot EIP-2718 encode transaction type 0x{:x}", tx.ty())
                        })?
                    }
                );
                if lane {
                    // Any error reading the node's Tempo hardfork, such as from a non-Tempo node,
                    // falls back to the rules of the latest hardfork active on Tempo mainnet.
                    let hardfork = active_tempo_hardfork(&utils::get_provider(&config)?)
                        .await
                        .unwrap_or_else(|_| latest_active_tempo_hardfork());
                    format_lane_classification(
                        &encoded,
                        hardfork,
                        "failed to decode transaction for lane classification",
                    )?
                } else {
                    hex::encode_prefixed(encoded)
                }
            } else {
                with_network_provider!(
                    network,
                    &config,
                    utils::get_provider(&config)?,
                    |provider| {
                        let tx = transaction_response(&provider, tx_hash, from, nonce).await?;
                        format_transaction(&provider, tx, field, to_request)?
                    }
                )
            };
            print_json_value_or_scalar(output)?;
        }

        // 4Byte
        CastSubcommand::Abi(AbiSubcommand::FourByte { selector }) => {
            let selector = stdin::unwrap_line(selector)?;
            let sigs = with_local_first(
                local_function_signature(selector).await?,
                decode_function_selector(selector).await,
            )?;
            if sigs.is_empty() {
                eyre::bail!("No matching function signatures found for selector `{selector}`");
            }
            print_list(&sigs)?;
        }

        // JSON envelope intentionally unsupported: output combines an interactive selector
        // disambiguation step with decoded token output; no single stable shape exists.
        CastSubcommand::Abi(AbiSubcommand::FourByteCalldata { calldata }) => {
            let calldata = stdin::unwrap_line(calldata)?;

            if calldata.len() == 10 {
                let selector = calldata.parse()?;
                let sigs = with_local_first(
                    local_function_signature(selector).await?,
                    decode_function_selector(selector).await,
                )?;
                if sigs.is_empty() {
                    eyre::bail!("No matching function signatures found for calldata `{calldata}`");
                }
                for sig in sigs {
                    sh_println!("{sig}")?
                }
                return Ok(());
            }

            let local = match strip_0x(&calldata).get(..8).map(str::parse::<Selector>) {
                // Library types such as `L.S` parse as `uint8`, so a signature whose parsed form
                // has another selector is used only if decoding with that form loses nothing.
                Some(Ok(selector)) => local_function_signature(selector).await?.filter(|sig| {
                    abi_decode_calldata(sig, &calldata, true, true).is_ok_and(|values| {
                        get_func(sig).is_ok_and(|f| f.selector() == selector)
                            || hex::decode(&calldata).is_ok_and(|data| {
                                DynSolValue::Tuple(values).abi_encode_params() == data[4..]
                            })
                    })
                }),
                _ => None,
            };
            let sigs = with_local_first(local, decode_calldata(&calldata).await)?;
            for (i, sig) in sigs.iter().enumerate() {
                let _ = sh_println!("{}) \"{sig}\"", i + 1);
            }

            let sig = match sigs.len() {
                0 => eyre::bail!("No signatures found"),
                1 => &sigs[0],
                _ => {
                    let i: usize = prompt!("Select a function signature by number: ")?;
                    sigs.get(i - 1).ok_or_else(|| eyre::eyre!("Invalid signature index"))?
                }
            };

            // The signature list already went to stdout, so even in `--json` mode the output is
            // not one JSON document and the warnings stay on stderr.
            let (values, warnings) = decode_calldata_args(sig, &calldata)?;
            for warning in warnings {
                let _ = sh_warn!("{}", warning.message);
            }
            print_tokens(&values)?;
        }

        CastSubcommand::Abi(AbiSubcommand::FourByteEvent { topic }) => {
            let topic = stdin::unwrap_line(topic)?;
            let local = SignaturesIdentifier::new(true)?.identify_event(topic).await;
            // Drop cached signatures whose parsed form hashes to another topic.
            let sigs = with_local_first(
                local.filter(|event| event.selector() == topic).map(|event| event.signature()),
                decode_event_topic(topic).await,
            )?;
            if sigs.is_empty() {
                eyre::bail!("No matching event signatures found for topic `{topic}`");
            }
            print_list(&sigs)?;
        }
        // JSON envelope intentionally unsupported: output is a human-readable summary from an
        // external selector registry API with no stable machine-readable schema.
        CastSubcommand::Abi(AbiSubcommand::UploadSignature { signatures }) => {
            let signatures = stdin::unwrap_vec(signatures)?;
            let ParsedSignatures { signatures, abis } = parse_signatures(signatures);
            if !abis.is_empty() {
                import_selectors(SelectorImportData::Abi(abis)).await?.describe();
            }
            if !signatures.is_empty() {
                import_selectors(SelectorImportData::Raw(signatures)).await?.describe();
            }
        }

        // ENS
        CastSubcommand::Query(QuerySubcommand::Namehash { name }) => {
            print_scalar(namehash(&stdin::unwrap_line(name)?).to_string())?;
        }
        CastSubcommand::Query(QuerySubcommand::LookupAddress { who, rpc, verify }) => {
            let provider = rpc_provider(&rpc)?;
            let who = stdin::unwrap_line(who)?;
            let name = provider.lookup_address(&who).await?;
            if verify {
                let address = provider.resolve_name(&name).await?;
                eyre::ensure!(
                    address == who,
                    "Reverse lookup verification failed: got `{address}`, expected `{who}`"
                );
            }
            print_scalar(name)?;
        }
        CastSubcommand::Query(QuerySubcommand::ResolveName { who, rpc, verify }) => {
            let provider = rpc_provider(&rpc)?;
            let who = stdin::unwrap_line(who)?;
            let address = provider
                .resolve_name(&who)
                .await
                .wrap_err(format!("Failed to resolve ENS name: {who}"))?;
            if verify {
                let name = provider.lookup_address(&address).await?;
                eyre::ensure!(
                    name == who,
                    "Forward lookup verification failed: got `{name}`, expected `{who}`"
                );
            }
            print_scalar(address.to_string())?;
        }

        // Misc
        CastSubcommand::Misc(MiscSubcommand::Keccak { data }) => {
            let bytes = match data {
                Some(data) => data.into_bytes(),
                None => stdin::read_bytes(false)?,
            };
            let out = match String::from_utf8(bytes) {
                Ok(s) => {
                    // Hex-decode if data starts with 0x.
                    if s.starts_with("0x") {
                        keccak256(hex::decode(s.trim_end())?)
                    } else {
                        keccak256(s)
                    }
                    .to_string()
                }
                Err(e) => hex::encode_prefixed(keccak256(e.as_bytes())),
            };
            print_scalar(out)?;
        }
        CastSubcommand::Misc(MiscSubcommand::HashMessage { message }) => {
            print_scalar(eip191_hash_message(stdin::unwrap(message, false)?).to_string())?;
        }
        CastSubcommand::Misc(MiscSubcommand::SigEvent { event_string }) => {
            let event = get_event(&stdin::unwrap_line(event_string)?)?;
            print_scalar(format!("{:?}", event.selector()))?;
        }
        CastSubcommand::Misc(MiscSubcommand::LeftShift { value, bits, base_in, base_out }) => {
            print_scalar(shift(&value, &bits, base_in.as_deref(), &base_out, |value, bits| {
                value << bits
            })?)?;
        }
        CastSubcommand::Misc(MiscSubcommand::RightShift { value, bits, base_in, base_out }) => {
            print_scalar(shift(&value, &bits, base_in.as_deref(), &base_out, |value, bits| {
                value.wrapping_shr(bits.saturating_to())
            })?)?;
        }
        CastSubcommand::Misc(MiscSubcommand::Source {
            address,
            directory,
            overwrite,
            explorer_api_url,
            explorer_url,
            etherscan,
            flatten,
        }) => {
            let config = etherscan.load_config()?;
            let chain = config.chain.unwrap_or_default();
            let api_key = config.get_etherscan_api_key(Some(chain));
            let client = explorer_client(chain, api_key, explorer_api_url, explorer_url)?;
            let metadata = client.contract_source_code(address.parse()?).await?;
            match (directory, flatten) {
                (Some(dir), false) => {
                    let sources = metadata.source_tree()?;
                    if overwrite {
                        sources.export_in_place(&dir)?;
                    } else {
                        sources.export_missing(&dir).map_err(|err| match err {
                            ExportError::AlreadyExists(path) => eyre::eyre!(
                                "{} differs from the verified source; pass --overwrite to replace it",
                                path.display()
                            ),
                            err => err.into(),
                        })?;
                    }
                }
                (None, false) => sh_println!("{}", metadata.source_code())?,
                (dir, true) => {
                    let Some(metadata) = metadata.items.first() else {
                        eyre::bail!("Empty contract source code");
                    };

                    let tmp = tempfile::tempdir()?;
                    let project = foundry_common::compile::etherscan_project(metadata, tmp.path())?;
                    let target_path = project.find_contract_path(&metadata.contract_name)?;

                    let flattened = foundry_common::flatten(project, &target_path)?;

                    if let Some(path) = dir {
                        fs::create_dir_all(path.parent().unwrap())?;
                        fs::write(&path, flattened)?;
                        sh_status!("Flattened file written at {}", path.display())?
                    } else {
                        sh_println!("{flattened}")?
                    }
                }
            }
        }
        CastSubcommand::Misc(MiscSubcommand::Create2(cmd)) => cmd.execute()?,
        CastSubcommand::Misc(MiscSubcommand::Wallet { command }) => command.run().await?,
        CastSubcommand::Misc(MiscSubcommand::Safe { command }) => command.run().await?,
        CastSubcommand::Misc(MiscSubcommand::Completions { shell }) => {
            foundry_cli::clap::print_completions(shell, &mut CastArgs::command(), "cast")?
        }
        CastSubcommand::Misc(MiscSubcommand::Logs(cmd)) => cmd.run().await?,
        CastSubcommand::Misc(MiscSubcommand::Events(cmd)) => cmd.run().await?,
        CastSubcommand::Misc(MiscSubcommand::DecodeTransaction { tx, network }) => {
            let tx = stdin::unwrap_line(tx)?;
            let decoded_tx = match network {
                #[cfg(feature = "optimism")]
                Some(NetworkVariant::Optimism) => decode_raw_transaction::<Optimism>(&tx)?,
                Some(NetworkVariant::Tempo) => decode_raw_transaction::<TempoNetwork>(&tx)?,
                #[cfg(feature = "base")]
                Some(NetworkVariant::Base) => decode_raw_transaction::<BaseNetwork>(&tx)?,
                Some(NetworkVariant::Ethereum) => decode_raw_transaction::<Ethereum>(&tx)?,
                #[cfg(feature = "monad")]
                Some(NetworkVariant::Monad) => decode_raw_transaction::<Ethereum>(&tx)?,
                #[cfg(feature = "arc")]
                Some(NetworkVariant::Arc) => decode_raw_transaction::<Ethereum>(&tx)?,
                // Without an explicit `--network` override, decode with the Foundry envelope,
                // which dispatches on the EIP-2718 type byte for the transaction types compiled
                // into `FoundryNetwork`, including Tempo txs (`0x76`).
                None => decode_raw_transaction::<FoundryNetwork>(&tx)?,
            };
            print_json_object(decoded_tx)?;
        }
        CastSubcommand::Misc(MiscSubcommand::RecoverAuthority { auth }) => {
            let auth: SignedAuthorization = serde_json::from_str(&auth)?;
            print_scalar(auth.recover_authority()?.to_string())?;
        }
        CastSubcommand::Misc(MiscSubcommand::TxPool { command }) => command.run().await?,
        CastSubcommand::Misc(MiscSubcommand::Erc20Token { command }) => command.run().await?,
        CastSubcommand::Misc(MiscSubcommand::Erc4626 { command }) => command.run().await?,
        CastSubcommand::Misc(MiscSubcommand::Tip20Token { command }) => command.run().await?,
        CastSubcommand::Misc(MiscSubcommand::ReceivePolicy { command }) => command.run().await?,
        CastSubcommand::Misc(MiscSubcommand::Tip403 { command }) => command.run().await?,
        CastSubcommand::Misc(MiscSubcommand::StorageCredits { command }) => command.run().await?,
        CastSubcommand::Misc(MiscSubcommand::Keychain { command }) => command.run().await?,
        CastSubcommand::Misc(MiscSubcommand::KeyAuthorization { command }) => command.run().await?,
        CastSubcommand::Misc(MiscSubcommand::Tempo(args)) => args.run().await?,
        CastSubcommand::Misc(MiscSubcommand::VirtualAddress { command }) => command.run().await?,
        #[cfg(any(feature = "base", feature = "optimism"))]
        CastSubcommand::Misc(MiscSubcommand::DAEstimate(cmd)) => cmd.run().await?,
        CastSubcommand::Misc(MiscSubcommand::Trace(cmd)) => cmd.run().await?,
    };

    Ok(())
}

/// Builds the default provider for `rpc` and resolves `who` against it.
async fn rpc_provider_and_address(
    rpc: &RpcOpts,
    who: NameOrAddress,
) -> Result<(RetryProvider, Address)> {
    let provider = rpc_provider(rpc)?;
    let who = who.resolve(&provider).await?;
    Ok((provider, who))
}

/// Resolves `who` when given, otherwise returns `default`.
async fn resolve_or(
    who: Option<NameOrAddress>,
    default: Address,
    provider: &RetryProvider,
) -> Result<Address> {
    Ok(match who {
        Some(who) => who.resolve(provider).await?,
        None => default,
    })
}

/// Validates that `encoded` is a supported EIP-2718 transaction and renders its Tempo payment-lane
/// classification under the rules of `hardfork`.
fn format_lane_classification(
    encoded: &[u8],
    hardfork: TempoHardfork,
    decode_context: &'static str,
) -> Result<String> {
    FoundryTxEnvelope::decode_2718_exact(encoded).wrap_err(decode_context)?;
    let classification = classify_payment_lane(encoded, hardfork);
    if shell::is_json() {
        Ok(serde_json::to_string_pretty(&classification)?)
    } else {
        Ok(serde_json::to_string(&classification)?)
    }
}

async fn address_at_slot<N: alloy_network::Network>(
    provider: &impl Provider<N>,
    who: Address,
    slot: B256,
    block: Option<BlockId>,
) -> Result<String> {
    let value =
        provider.get_storage_at(who, slot.into()).block_id(block.unwrap_or_default()).await?;
    Ok(format!("{:?}", Address::from_word(value.into())))
}

async fn transaction_response<N: Network>(
    provider: &impl Provider<N>,
    tx_hash: Option<String>,
    from: Option<NameOrAddress>,
    nonce: Option<u64>,
) -> Result<N::TransactionResponse> {
    if let Some(tx_hash) = tx_hash {
        let tx_hash = TxHash::from_str(&tx_hash).wrap_err("invalid tx hash")?;
        provider
            .get_transaction_by_hash(tx_hash)
            .await?
            .ok_or_else(|| eyre::eyre!("tx not found: {:?}", tx_hash))
    } else if let Some(from) = from {
        let nonce = U64::from(nonce.unwrap_or_default());
        let from = from.resolve(provider.root()).await?;
        provider
            .raw_request::<_, Option<N::TransactionResponse>>(
                "eth_getTransactionBySenderAndNonce".into(),
                (from, nonce),
            )
            .await?
            .ok_or_else(|| {
                eyre::eyre!("tx not found for sender {from} and nonce {:?}", nonce.to::<u64>())
            })
    } else {
        eyre::bail!("tx hash or from address is required")
    }
}

fn format_transaction<N: Network>(
    _provider: &impl Provider<N>,
    tx: N::TransactionResponse,
    field: Option<String>,
    to_request: bool,
) -> Result<String>
where
    N::TransactionResponse: UIfmt,
    N::TxEnvelope: UIfmtSignatureExt,
{
    Ok(if let Some(field) = field {
        if let Some(value) = get_pretty_tx_attr::<N>(&tx, &field) {
            value
        } else {
            let mut tx_json = serde_json::to_value(&tx)?;
            add_configurable_account_details(&mut tx_json);
            let value =
                tx_json.get(&field).ok_or_else(|| eyre::eyre!("invalid tx field: {field}"))?;
            match value {
                serde_json::Value::String(value) => value.clone(),
                value => value.to_string(),
            }
        }
    } else if shell::is_json() {
        // to_value first to sort json object keys
        let mut tx_json = serde_json::to_value(&tx)?;
        add_configurable_account_details(&mut tx_json);
        tx_json.to_string()
    } else if to_request {
        serde_json::to_string_pretty(&Into::<N::TransactionRequest>::into(tx))?
    } else {
        tx.pretty()
    })
}

fn int_bound(s: &str, max: bool) -> Result<String> {
    let ty = DynSolType::parse(s).wrap_err("Invalid type, expected `(u)int<bit size>`")?;
    match ty {
        DynSolType::Int(n) => {
            let max_value = (U256::MAX & U256::ONE.wrapping_shl(n - 1)) - U256::ONE;
            if max {
                Ok(max_value.to_string())
            } else {
                Ok((I256::from_raw(max_value).wrapping_neg() + I256::MINUS_ONE).to_string())
            }
        }
        DynSolType::Uint(n) if max => {
            let mut max_value = U256::MAX;
            if n < 256 {
                max_value &= U256::ONE.wrapping_shl(n).wrapping_sub(U256::ONE);
            }
            Ok(max_value.to_string())
        }
        DynSolType::Uint(_) => Ok("0".to_string()),
        _ => Err(eyre::eyre!("Type is not int/uint: {s}")),
    }
}

/// Formats the unsigned magnitude because the divisor for 77 decimals exceeds `I256::MAX`.
fn format_signed_units(value: NumberWithBase, unit: Unit) -> String {
    if value.is_nonnegative() || value.number().is_zero() {
        return ParseUnits::U256(value.number()).format_units(unit);
    }
    let magnitude = I256::from_raw(value.number()).unsigned_abs();
    format!("-{}", ParseUnits::U256(magnitude).format_units(unit))
}

/// Parses a unit name or a number of decimals.
///
/// [`Unit`]'s `FromStr` reads a number without digits, such as `""`, `0x` or `_`, as 0 decimals.
fn parse_unit(unit: &str) -> Result<Unit> {
    if utils::is_empty_number(unit) {
        return Err(UnitsError::InvalidUnit(unit.to_string()).into());
    }
    Ok(unit.parse()?)
}

/// Parses a decimal amount in `unit`.
///
/// [`ParseUnits::parse_units`] reads input without digits, such as `""`, `.` or `-`, as zero, and
/// drops fraction digits beyond `unit` before validating them, so `1.x` with 0 decimals reads as 1
/// and `1.é` with 1 decimal panics. It also counts `_` as a fraction digit, so `1.5_` with 2
/// decimals reads as 15 instead of 150. Underscores are therefore removed first.
fn parse_units(value: &str, unit: Unit) -> Result<ParseUnits> {
    let value = value.replace('_', "");
    let digits = value.strip_prefix('-').unwrap_or(&value).replacen('.', "", 1);
    if let Some(c) = digits.chars().find(|c| !c.is_ascii_digit()) {
        eyre::bail!("invalid digit: {c}");
    }
    eyre::ensure!(!digits.is_empty(), "cannot parse integer from empty string");
    Ok(ParseUnits::parse_units(&value, unit)?)
}

fn trim_empty_fraction(mut formatted: String) -> String {
    if let Some(dot) = formatted.find('.')
        && formatted[dot + 1..].bytes().all(|digit| digit == b'0')
    {
        formatted.truncate(dot);
    }
    formatted
}

pub(super) fn format_units(value: &str, unit: u8) -> Result<String> {
    let value = NumberWithBase::parse_int(value, None)?;
    let unit = Unit::new(unit).ok_or_else(|| eyre::eyre!("invalid unit"))?;
    Ok(trim_empty_fraction(format_signed_units(value, unit)))
}

fn to_base(value: &str, base_in: Option<&str>, base_out: &str) -> Result<String> {
    let base_in = Base::unwrap_or_detect(base_in, value)?;
    let base_out = base_out.parse()?;
    let n = NumberWithBase::parse_int_in(value, base_in)?.with_base(base_out);
    if base_in == base_out {
        return Ok(value.to_string());
    }
    Ok(format!("{n:#?}"))
}

/// Parses `value` and `bits`, applies `shift` and formats the result with the `base_out`
/// prefix.
fn shift(
    value: &str,
    bits: &str,
    base_in: Option<&str>,
    base_out: &str,
    shift: impl FnOnce(U256, U256) -> U256,
) -> Result<String> {
    let base_out = base_out.parse()?;
    let value = NumberWithBase::parse_uint(value, base_in)?.number();
    let bits = NumberWithBase::parse_uint(bits, None)?.number();
    Ok(format!("{:#?}", NumberWithBase::from(shift(value, bits)).with_base(base_out)))
}

fn explorer_client(
    chain: Chain,
    api_key: Option<String>,
    api_url: Option<String>,
    explorer_url: Option<String>,
) -> Result<Client> {
    let mut builder = Client::builder();

    let deduced = chain.etherscan_urls();

    let explorer_url = explorer_url
        .or(deduced.map(|d| d.1.to_string()))
        .ok_or_eyre("Please provide the explorer browser URL using `--explorer-url`")?;
    builder = builder.with_url(explorer_url)?;

    let api_url = api_url
        .or(deduced.map(|d| d.0.to_string()))
        .ok_or_eyre("Please provide the explorer API URL using `--explorer-api-url`")?;
    builder = builder.with_api_url(api_url)?;

    if let Some(api_key) = api_key {
        builder = builder.with_api_key(api_key);
    }

    builder.build().map_err(Into::into)
}

fn decode_raw_transaction<N: Network<TxEnvelope: SignerRecoverable + Serialize>>(
    tx: &str,
) -> Result<serde_json::Value> {
    let tx_hex = hex::decode(tx)?;
    let tx: N::TxEnvelope = Decodable2718::decode_2718_exact(&tx_hex)?;
    let mut decoded = if let Ok(signer) = tx.recover_signer() {
        serde_json::to_value(Recovered::new_unchecked(tx, signer))?
    } else {
        serde_json::to_value(tx)?
    };
    add_configurable_account_details(&mut decoded);
    Ok(decoded)
}

fn get_selector(signature: &str, optimize: usize) -> Result<(String, String)> {
    if optimize > 4 {
        eyre::bail!("number of leading zeroes must not be greater than 4");
    }
    let func = get_func(signature)?;
    if optimize == 0 {
        let selector = func.selector();
        return Ok((selector.to_string(), String::from(signature)));
    }

    let signature = func.signature();
    let (name, params) = signature.split_at(func.name.len());
    find_optimized_selector(name, params, optimize, 0)
}

/// Searches nonces from `first_nonce` up to `u32::MAX` for a name whose selector has exactly
/// `optimize` leading zero bytes.
fn find_optimized_selector(
    name: &str,
    params: &str,
    optimize: usize,
    first_nonce: u32,
) -> Result<(String, String)> {
    let num_threads = rayon::current_num_threads() as u32;
    let found = AtomicBool::new(false);

    // Each thread walks its own residue class of nonces until one of them finds a match.
    (0..num_threads)
        .into_par_iter()
        .find_map_any(|offset| {
            let mut nonce = first_nonce.checked_add(offset)?;
            while nonce < u32::MAX && !found.load(Ordering::Relaxed) {
                let input = format!("{name}{nonce}{params}");
                let selector = &keccak256(input.as_bytes())[..4];
                if selector.iter().take_while(|&&byte| byte == 0).count() == optimize {
                    found.store(true, Ordering::Relaxed);
                    return Some((hex::encode_prefixed(selector), input));
                }
                nonce = nonce.checked_add(num_threads)?;
            }
            None
        })
        .ok_or_eyre("No selector found")
}

fn strip_0x(s: &str) -> &str {
    s.strip_prefix("0x").unwrap_or(s)
}

/// Points out a flag that was read as an extra ABI argument.
///
/// The variadic ABI arguments accept hyphen values so that negative numbers work, which also
/// captures flags written after the arguments.
fn with_trailing_flag_hint(err: eyre::Report, expected: usize, args: &[String]) -> eyre::Report {
    match args.iter().skip(expected).find(|arg| arg.starts_with("--")) {
        Some(flag) => {
            eyre::eyre!("{err}; `{flag}` was read as an argument; put flags before the signature")
        }
        None => err,
    }
}

/// Encodes the topic of an indexed event parameter.
///
/// Value types are encoded as their 32-byte word. Reference types are hashed over the special
/// in-place encoding defined for indexed event parameters, which differs from regular ABI
/// encoding: `string` and `bytes` contribute their raw contents, and array or struct members are
/// concatenated recursively without any offsets or length prefixes.
///
/// See <https://docs.soliditylang.org/en/latest/abi-spec.html#encoding-of-indexed-event-parameters>
pub(super) fn encode_event_topic(value: &DynSolValue) -> B256 {
    if let Some(word) = value.as_word() {
        return word;
    }
    // Top-level `string` and `bytes` hash their raw contents without padding.
    if let Some(bytes) = value.as_packed_seq() {
        return keccak256(bytes);
    }
    let mut preimage = Vec::new();
    encode_event_topic_preimage(value, &mut preimage);
    keccak256(preimage)
}

/// Encodes a value into the in-place preimage of an indexed event parameter: words as-is,
/// `string`/`bytes` right-padded to a multiple of 32 bytes, and sequences as the concatenation of
/// their encoded members.
fn encode_event_topic_preimage(value: &DynSolValue, out: &mut Vec<u8>) {
    if let Some(word) = value.as_word() {
        out.extend_from_slice(word.as_slice());
    } else if let Some(bytes) = value.as_packed_seq() {
        let pad = bytes.len().next_multiple_of(32) - bytes.len();
        out.extend_from_slice(bytes);
        out.resize(out.len() + pad, 0);
    } else if let Some(values) = value.as_fixed_seq().or_else(|| value.as_array()) {
        for value in values {
            encode_event_topic_preimage(value, out);
        }
    }
}

/// Returns the signature of a function selector from the local signatures cache, which
/// `forge build` and trace decoding populate.
///
/// The stored text is returned as is: parsing it would turn library signatures such as
/// `f(L.E)` into `f(uint8)`, which hashes to another selector.
async fn local_function_signature(selector: Selector) -> Result<Option<String>> {
    Ok(SignaturesIdentifier::new(true)?
        .identify(&[SelectorKind::Function(selector)])
        .await
        .pop()
        .flatten())
}

/// Lists a signature from the local cache first, followed by the other signatures found remotely.
/// The cached signature alone is used when the remote lookup fails.
fn with_local_first(local: Option<String>, remote: Result<Vec<String>>) -> Result<Vec<String>> {
    match (local, remote) {
        (Some(sig), Ok(mut sigs)) => {
            sigs.retain(|remote| *remote != sig);
            sigs.insert(0, sig);
            Ok(sigs)
        }
        (Some(sig), Err(_)) => Ok(vec![sig]),
        (None, remote) => remote,
    }
}

/// ABI-decodes function calldata and returns the arguments with a warning when bytes remain
/// after them.
fn decode_calldata_args(sig: &str, calldata: &str) -> Result<(Vec<DynSolValue>, Vec<JsonMessage>)> {
    let values = abi_decode_calldata(sig, calldata, true, true)?;
    let warnings = hex::decode(calldata)?
        .get(4..)
        .map(|args| trailing_bytes_warning(&values, args))
        .unwrap_or_default();
    Ok((values, warnings))
}

/// Returns a warning when `data` is the canonical encoding of `values` followed by extra bytes.
///
/// Only canonical encodings are checked, since the trailing bytes of others can't be counted.
fn trailing_bytes_warning(values: &[DynSolValue], data: &[u8]) -> Vec<JsonMessage> {
    let encoded = DynSolValue::Tuple(values.to_vec()).abi_encode_params();
    match data.strip_prefix(encoded.as_slice()).map(<[u8]>::len) {
        Some(n @ 1..) => vec![JsonMessage::warning(
            "cast.trailing_bytes",
            format!(
                "ignoring {n} trailing byte{} after the ABI-encoded arguments",
                if n == 1 { "" } else { "s" }
            ),
        )],
        _ => Vec::new(),
    }
}

/// Returns the `--json` errors for `err`: its message coded `cast.revert` when a node reported a
/// revert, `rpc.error` or `rpc.transport` when another RPC request failed, and `cast.error`
/// otherwise, followed by its causes as `cast.error.context`.
async fn json_failure(err: eyre::Report) -> JsonError {
    let mut errors = err
        .chain()
        .map(|e| JsonMessage::error("cast.error.context", e.to_string()))
        .collect::<Vec<_>>();
    let transport = transport_error(&err);
    let (code, details) = match transport.and_then(rpc_revert_data) {
        Some(data) => {
            let mut details = serde_json::json!({});
            if let Some(data) = data {
                details["data"] = serde_json::json!(data);
                // Offline, this finds the custom errors that `cast` decoded for this command.
                if let Some(reason) = crate::tx::decode_revert(&data, true).await {
                    details["reason"] = reason.into();
                }
            }
            ("cast.revert", Some(details))
        }
        None => match rpc_failure_in(err.as_ref()).or_else(|| rpc_failure(transport?)) {
            Some(rpc) => (rpc.kind(), Some(serde_json::json!(rpc))),
            None => ("cast.error", None),
        },
    };
    errors[0].code = code.to_string();
    errors[0].details = details;
    JsonError { data: serde_json::Value::Null, errors }
}

/// Returns the innermost transport error in `err`'s chain, which is the cause, as in `rpc_failure`.
fn transport_error(err: &eyre::Report) -> Option<&TransportError> {
    err.chain()
        .filter_map(|e| match (e.downcast_ref(), e.downcast_ref()) {
            // These wrappers are transparent, so the source chain skips the transport error.
            (Some(alloy_contract::Error::TransportError(error)), _)
            | (_, Some(PendingTransactionError::TransportError(error))) => Some(error),
            _ => e.downcast_ref::<TransportError>(),
        })
        .last()
}

/// Returns whether a node reported a revert in answer to an RPC request, with its revert data
/// when known.
fn rpc_revert_data(error: &TransportError) -> Option<Option<Bytes>> {
    // An HTTP error response can still carry the JSON-RPC error.
    let response;
    let payload = match error.as_error_resp() {
        Some(payload) => payload,
        None => {
            let body = &error.as_transport_err()?.as_http_error()?.body;
            response =
                serde_json::Deserializer::from_str(body).into_iter::<Response>().next()?.ok()?;
            response.payload.as_error()?
        }
    };
    // A request error means the call never ran, even when it echoes a method like `evm_revert`.
    if matches!(payload.code, -32700 | -32600 | -32601 | -32602)
        || (payload.code != 3 && !payload.message.to_lowercase().contains("revert"))
    {
        return None;
    }
    // `as_revert_data` needs "revert" in the message, which a code 3 error may not have.
    let data = payload
        .as_revert_data()
        .or_else(|| serde_json::from_str(payload.data.as_ref()?.get()).ok());
    // Ganache reports a sent transaction's hash where the revert data would be.
    let hash = payload
        .try_data_as::<serde_json::Value>()
        .and_then(Result::ok)
        .and_then(|data| data.get("hash")?.as_str()?.parse::<Bytes>().ok());
    Some(data.filter(|data| Some(data) != hash.as_ref()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy_json_rpc::ErrorPayload;
    use alloy_sol_types::{EventTopic, sol_data};
    use alloy_transport::TransportErrorKind;

    #[test]
    fn rpc_revert_data_skips_request_errors_and_reads_http_bodies() {
        // Geth echoes an unsupported method's name, which can mention a revert.
        let not_found = serde_json::from_str::<ErrorPayload>(
            r#"{"code":-32601,"message":"the method evm_revert does not exist/is not available"}"#,
        )
        .unwrap();
        assert_eq!(rpc_revert_data(&TransportError::err_resp(not_found)), None);

        let hash = format!("0x{}", "ab".repeat(32));
        let ganache = serde_json::from_str::<ErrorPayload>(&format!(
            r#"{{"code":-32000,"message":"VM Exception while processing transaction: revert nope","data":{{"hash":"{hash}","result":"{hash}","reason":"nope"}}}}"#
        ))
        .unwrap();
        assert_eq!(rpc_revert_data(&TransportError::err_resp(ganache)), Some(None));

        let body = r#"{"jsonrpc":"2.0","id":1,"error":{"code":3,"message":"execution reverted","data":"0x1234"}}"#;
        let http = TransportErrorKind::http_error(500, body.to_string());
        assert_eq!(rpc_revert_data(&http), Some(Some(Bytes::from_static(&[0x12, 0x34]))));
    }

    #[test]
    fn parse_unit_rejects_empty_digits() {
        for s in ["", "0x", "_"] {
            assert_eq!(
                parse_unit(s).unwrap_err().to_string(),
                format!("{s:?} is not a valid unit")
            );
        }
        for (s, decimals) in
            [("0", 0), ("18", 18), ("0x12", 18), ("1_8", 18), ("gwei", 9), ("ETH", 18)]
        {
            assert_eq!(parse_unit(s).unwrap().get(), decimals, "{s:?}");
        }
    }

    #[test]
    fn optimized_selector_search_terminates_without_a_match() {
        // Four leading zero bytes will not show up in the last thousand nonces, and the search must
        // report that instead of wrapping the nonce around and starting over.
        // Use two threads so one lane overflows instead of reaching u32::MAX exactly.
        let err = rayon::ThreadPoolBuilder::new().num_threads(2).build().unwrap().install(|| {
            find_optimized_selector("transfer", "(address,uint256)", 4, u32::MAX - 1000)
                .unwrap_err()
        });
        assert_eq!(err.to_string(), "No selector found");
    }

    #[test]
    fn optimized_selector_round_trips() {
        for signature in ["quote(uint)", "quote(uint256 amount)"] {
            let (selector, optimized) = get_selector(signature, 1).unwrap();
            assert_eq!(get_selector(&optimized, 0).unwrap().0, selector, "{optimized}");
            assert!(selector.starts_with("0x00"));
        }
    }

    /// Compares [`super::encode_event_topic`] against alloy's static [`EventTopic`]
    /// implementation, which `sol!`-generated events use to compute indexed topics.
    #[test]
    fn encode_event_topic_matches_static_encoding() {
        let uint = |n: u64| DynSolValue::Uint(U256::from(n), 256);
        let string = |s: &str| DynSolValue::String(s.into());
        let topic = |v: &DynSolValue| super::encode_event_topic(v);

        let long = "abcdefghijklmnopqrstuvwxyz0123456789abcd";
        for s in ["", "hello", long] {
            assert_eq!(
                topic(&string(s)),
                <sol_data::String as EventTopic>::encode_topic(&s.to_string()).0,
                "string {s:?}"
            );
        }

        let bytes = hex::decode("deadbeef").unwrap();
        assert_eq!(
            topic(&DynSolValue::Bytes(bytes.clone())),
            <sol_data::Bytes as EventTopic>::encode_topic(&Bytes::from(bytes)).0,
        );

        let addr = Address::repeat_byte(0x42);
        assert_eq!(
            topic(&DynSolValue::Address(addr)),
            <sol_data::Address as EventTopic>::encode_topic(&addr).0,
        );

        assert_eq!(
            topic(&DynSolValue::Array(vec![uint(1), uint(2)])),
            <sol_data::Array<sol_data::Uint<256>> as EventTopic>::encode_topic(&vec![
                U256::ONE,
                U256::from(2)
            ])
            .0,
        );

        assert_eq!(
            topic(&DynSolValue::FixedArray(vec![uint(7), uint(9)])),
            <sol_data::FixedArray<sol_data::Uint<256>, 2> as EventTopic>::encode_topic(&[
                U256::from(7),
                U256::from(9)
            ])
            .0,
        );

        assert_eq!(
            topic(&DynSolValue::Array(vec![string("alpha"), string(long)])),
            <sol_data::Array<sol_data::String> as EventTopic>::encode_topic(&vec![
                "alpha".to_string(),
                long.to_string()
            ])
            .0,
        );

        assert_eq!(
            topic(&DynSolValue::Tuple(vec![uint(7), string("hello")])),
            <(sol_data::Uint<256>, sol_data::String) as EventTopic>::encode_topic(&(
                U256::from(7),
                "hello".to_string()
            ))
            .0,
        );

        assert_eq!(
            topic(&DynSolValue::Array(vec![
                DynSolValue::Array(vec![uint(1)]),
                DynSolValue::Array(vec![uint(2), uint(3)]),
            ])),
            <sol_data::Array<sol_data::Array<sol_data::Uint<256>>> as EventTopic>::encode_topic(
                &vec![vec![U256::ONE], vec![U256::from(2), U256::from(3)]]
            )
            .0,
        );
    }

    #[test]
    fn trailing_flag_hint() {
        let hint = |expected, args: &[&str]| {
            let args = args.iter().map(|arg| arg.to_string()).collect::<Vec<_>>();
            with_trailing_flag_hint(eyre::eyre!("encode length mismatch"), expected, &args)
                .to_string()
        };

        // A flag after the expected arguments is named in the error.
        assert_eq!(
            hint(1, &["1", "--packed"]),
            "encode length mismatch; `--packed` was read as an argument; put flags before the signature"
        );
        // Only the extra trailing arguments are checked.
        assert_eq!(hint(1, &["--x", "2"]), "encode length mismatch");
        // Too few arguments never mention flags, even when one starts with `--`.
        assert_eq!(hint(2, &["--packed"]), "encode length mismatch");
        assert_eq!(hint(1, &[]), "encode length mismatch");
    }

    #[test]
    fn parse_units_rejects_empty_digits() {
        for s in ["", ".", "_", "-", "-_", ".x"] {
            assert!(parse_units(s, Unit::new(0).unwrap()).is_err(), "{s:?}");
        }
        for (s, decimals, c) in
            [("1.x", 0, 'x'), ("1.0000001x", 6, 'x'), ("1.2.3", 0, '.'), ("1.é", 1, 'é')]
        {
            assert_eq!(
                parse_units(s, Unit::new(decimals).unwrap()).unwrap_err().to_string(),
                format!("invalid digit: {c}"),
                "{s:?}"
            );
        }
        assert_eq!(parse_units("-1.5", Unit::new(1).unwrap()).unwrap().to_string(), "-15");
        assert_eq!(parse_units("1.99", Unit::new(1).unwrap()).unwrap().to_string(), "19");
        assert_eq!(parse_units("abc", Unit::ETHER).unwrap_err().to_string(), "invalid digit: a");
        assert_eq!(parse_units(".5", Unit::new(1).unwrap()).unwrap().to_string(), "5");
        assert_eq!(parse_units("1_000", Unit::new(0).unwrap()).unwrap().to_string(), "1000");
        assert_eq!(parse_units("1.5_", Unit::new(2).unwrap()).unwrap().to_string(), "150");
        assert_eq!(parse_units("1._5", Unit::new(1).unwrap()).unwrap().to_string(), "15");
    }

    #[ephyra::test(tests = 256)]
    fn ephyra_format_units_round_trip(
        limbs: [u64; 4],
        signed: bool,
        #[ephyra(gen = ephyra::gens::int(0..=Unit::MAX.get()))] decimals: u8,
    ) {
        let raw = U256::from_limbs(limbs);
        let amount = if signed { I256::from_raw(raw).to_string() } else { raw.to_string() };
        let formatted = format_units(&amount, decimals).unwrap();
        let parsed = ParseUnits::parse_units(&formatted, Unit::new(decimals).unwrap()).unwrap();
        assert_eq!(parsed.to_string(), amount, "{formatted} at {decimals} decimals");
    }

    #[test]
    fn raw_transaction_decoders_reject_trailing_bytes() {
        let ethereum_tx = "0x02f8b1018223e48374667184147d0df48301388094dac17f958d2ee523a2206206994597c13d831ec780b844a9059cbb000000000000000000000000594bd0e0c83d619e375459f0f9b85a17cb8391b400000000000000000000000000000000000000000000000000000000295d9980c080a0704a930876b48fc99cbee17597dc6660c82cd4de5d6f4ace58fe0fcf3bbcb942a07c94560ed0850c9b8e9ab5f3c50902113decea95db3a6bac7c76edd11b7138aa";
        let tempo_tx = "0x76f8cf82a5bf1485059682f018830494e5f85ef85c9420c0000000000000000000007d9cc57068833ea780b84440c10f190000000000000000000000008a871f4189067637cfc4cc1500abd6244bf1df740000000000000000000000000000000000000000000000000000000005f5e100c08082057e80809420c000000000000000000000000000000000000080c0b841eb100c4cbd96903bf9e97968c0982670bb90fc191ee4544c7ff32d44e901dbea3f6fbdd58255051135c2fe1aa81583a270d96009cbe375f4605ef15971273a4f1b";

        assert!(decode_raw_transaction::<FoundryNetwork>(ethereum_tx).is_ok());
        assert!(decode_raw_transaction::<Ethereum>(ethereum_tx).is_ok());
        assert!(decode_raw_transaction::<TempoNetwork>(tempo_tx).is_ok());

        let ethereum_trailing = format!("{ethereum_tx}ff");
        let tempo_trailing = format!("{tempo_tx}ff");
        assert!(decode_raw_transaction::<FoundryNetwork>(&ethereum_trailing).is_err());
        assert!(decode_raw_transaction::<Ethereum>(&ethereum_trailing).is_err());
        assert!(decode_raw_transaction::<FoundryNetwork>(&tempo_trailing).is_err());
        assert!(decode_raw_transaction::<TempoNetwork>(&tempo_trailing).is_err());

        let mut encoded = hex::decode(ethereum_tx).unwrap();
        let context = "failed to decode raw transaction";
        assert!(format_lane_classification(&encoded, TempoHardfork::T15, context).is_ok());
        encoded.push(0xff);
        assert!(format_lane_classification(&encoded, TempoHardfork::T15, context).is_err());
    }
}
