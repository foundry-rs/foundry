//! `cast erc4337` subcommands for ERC-4337 UserOperations.

use crate::cmd::{print_json_success_or, rpc_provider};
use alloy_primitives::{Address, B256, Bytes, U256, address, hex, keccak256};
use alloy_rpc_types::erc4337;
use alloy_sol_types::{SolCall, SolStruct, SolValue, eip712_domain, sol};
use clap::{Parser, ValueEnum};
use eyre::{OptionExt, Result, WrapErr, bail, ensure};
use foundry_cli::{
    json::print_scalar,
    opts::{ChainValueParser, RpcOpts},
    utils::get_chain,
};
use foundry_common::stdin;
use foundry_config::Chain;
use serde::de::DeserializeOwned;
use serde_json::{Map, Value, json};

/// The first 20 bytes of an EntryPoint v0.8 initCode that marks an EIP-7702 account.
const EIP7702_MARKER: Address = address!("0x7702000000000000000000000000000000000000");

/// The factory that marks an EIP-7702 account in the bundler RPC format.
const EIP7702_FACTORY: &str = "0x7702";

/// The error for UserOperations of EIP-7702 accounts, whose hash depends on the account's code.
const EIP7702_UNSUPPORTED: &str = "UserOperations of EIP-7702 accounts are not supported";

sol! {
    /// The struct EntryPoint v0.8 hashes with EIP-712. It needs this exact name and leaves out
    /// the signature, unlike the handleOps struct of the same name.
    struct PackedUserOperation {
        address sender;
        uint256 nonce;
        bytes initCode;
        bytes callData;
        bytes32 accountGasLimits;
        uint256 preVerificationGas;
        bytes32 gasFees;
        bytes paymasterAndData;
    }
}

sol! {
    interface IEntryPoint {
        struct PackedUserOperation {
            address sender;
            uint256 nonce;
            bytes initCode;
            bytes callData;
            bytes32 accountGasLimits;
            uint256 preVerificationGas;
            bytes32 gasFees;
            bytes paymasterAndData;
            bytes signature;
        }

        function handleOps(PackedUserOperation[] ops, address beneficiary) external;
    }

    interface IEntryPointV06 {
        struct UserOperation {
            address sender;
            uint256 nonce;
            bytes initCode;
            bytes callData;
            uint256 callGasLimit;
            uint256 verificationGasLimit;
            uint256 preVerificationGas;
            uint256 maxFeePerGas;
            uint256 maxPriorityFeePerGas;
            bytes paymasterAndData;
            bytes signature;
        }

        function handleOps(UserOperation[] ops, address beneficiary) external;
    }
}

/// Work with ERC-4337 UserOperations.
///
/// UserOperations are JSON in the format of the bundler RPC (ERC-7769): v0.6 operations have
/// initCode and paymasterAndData, v0.7 and v0.8 operations have factory, factoryData, paymaster,
/// and the paymaster gas limits and data as separate fields.
#[derive(Debug, Parser, Clone)]
pub enum Erc4337Subcommand {
    /// Compute the hash of a UserOperation, which the account signs.
    ///
    /// Matches the EntryPoint's getUserOpHash for v0.6, v0.7 and v0.8. The signature may be
    /// left out. Not supported: EntryPoint v0.9, and v0.8 operations of EIP-7702 accounts, whose
    /// hash depends on the account's code.
    ///
    /// Example:
    /// ```text
    /// cast erc4337 hash "$(cat userop.json)" --chain 1
    /// ```
    #[command(verbatim_doc_comment)]
    Hash {
        /// The UserOperation as JSON. Read from stdin if omitted.
        user_op: Option<String>,

        /// The EntryPoint version, which selects how the UserOperation is hashed and the
        /// canonical EntryPoint address.
        #[arg(long, value_enum, default_value_t = EntryPointVersion::V07)]
        entry_point_version: EntryPointVersion,

        /// The EntryPoint address, for chains where it is not at the canonical address of its
        /// version.
        #[arg(long)]
        entry_point: Option<Address>,

        /// The chain name or ID. Read from the RPC if omitted.
        #[arg(long, alias = "chain-id", value_parser = ChainValueParser::default())]
        chain: Option<Chain>,

        #[command(flatten)]
        rpc: RpcOpts,
    },

    /// Decode EntryPoint handleOps calldata into its UserOperations and beneficiary.
    ///
    /// Detects v0.6 and v0.7/v0.8 calldata from the selector and prints the UserOperations as
    /// JSON in the bundler RPC format, which `cast erc4337 hash` reads.
    Decode {
        /// The handleOps calldata. Read from stdin if omitted.
        calldata: Option<String>,
    },
}

/// An EntryPoint release.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum EntryPointVersion {
    #[value(name = "0.6")]
    V06,
    #[value(name = "0.7")]
    V07,
    #[value(name = "0.8")]
    V08,
}

impl EntryPointVersion {
    const fn canonical_address(self) -> Address {
        match self {
            Self::V06 => address!("0x5FF137D4b0FDCD49DcA30c7CF57E578a026d2789"),
            Self::V07 => address!("0x0000000071727De22E5E9d8BAf0edAc6f37da032"),
            Self::V08 => address!("0x4337084D9E255Ff0702461CF8895CE9E3b5Ff108"),
        }
    }
}

impl Erc4337Subcommand {
    pub async fn run(self) -> Result<()> {
        match self {
            Self::Hash { user_op, entry_point_version, entry_point, chain, rpc } => {
                let user_op = stdin::unwrap(user_op, false)?;
                let chain = get_chain(chain, rpc_provider(&rpc)?)
                    .await
                    .wrap_err("could not read the chain ID from the RPC; set --chain")?;
                let entry_point = entry_point.unwrap_or(entry_point_version.canonical_address());
                print_scalar(user_op_hash(entry_point_version, &user_op, entry_point, chain.id())?)
            }
            Self::Decode { calldata } => {
                let calldata = hex::decode(stdin::unwrap_line(calldata)?)?;
                let decoded = decode_handle_ops(&calldata)?;
                let plain = serde_json::to_string_pretty(&decoded)?;
                print_json_success_or(decoded, plain)
            }
        }
    }
}

/// Computes the hash the EntryPoint at `entry_point` on `chain_id` returns from getUserOpHash.
fn user_op_hash(
    version: EntryPointVersion,
    user_op: &str,
    entry_point: Address,
    chain_id: u64,
) -> Result<B256> {
    let hash_with_entry_point =
        |hash: B256| keccak256((hash, entry_point, U256::from(chain_id)).abi_encode());
    if version == EntryPointVersion::V06 {
        let op = parse_user_op::<erc4337::UserOperation>(user_op, ["factory", "paymaster"])?;
        let encoded = (
            op.sender,
            op.nonce,
            keccak256(&op.init_code),
            keccak256(&op.call_data),
            op.call_gas_limit,
            op.verification_gas_limit,
            op.pre_verification_gas,
            op.max_fee_per_gas,
            op.max_priority_fee_per_gas,
            keccak256(&op.paymaster_and_data),
        );
        return Ok(hash_with_entry_point(keccak256(encoded.abi_encode())));
    }

    let op = pack(parse_user_op(user_op, ["initCode", "paymasterAndData"])?)?;
    if version == EntryPointVersion::V07 {
        // v0.7 hashes the fields like the EIP-712 struct hash of v0.8, without the type hash.
        return Ok(hash_with_entry_point(keccak256(op.eip712_encode_data())));
    }
    ensure!(!op.initCode.starts_with(EIP7702_MARKER.as_slice()), EIP7702_UNSUPPORTED);
    let domain = eip712_domain! {
        name: "ERC4337",
        version: "1",
        chain_id: chain_id,
        verifying_contract: entry_point,
    };
    Ok(op.eip712_signing_hash(&domain))
}

/// Parses a UserOperation JSON object that may leave out its signature, rejecting the fields
/// that only UserOperations of other EntryPoint versions have.
fn parse_user_op<T: DeserializeOwned>(user_op: &str, other_fields: [&str; 2]) -> Result<T> {
    let mut op = serde_json::from_str::<Map<String, Value>>(user_op)
        .wrap_err("UserOperation is not a JSON object")?;
    if let Some(field) =
        other_fields.iter().find(|field| op.get(**field).is_some_and(|value| !value.is_null()))
    {
        bail!("{field} belongs to another EntryPoint version; set --entry-point-version");
    }
    ensure!(
        op.get("factory").and_then(Value::as_str) != Some(EIP7702_FACTORY),
        EIP7702_UNSUPPORTED
    );
    op.entry("signature").or_insert_with(|| "0x".into());
    serde_json::from_value(op.into()).wrap_err("invalid UserOperation")
}

/// Packs the hashed fields of an RPC UserOperation into the on-chain form of EntryPoint v0.7 and
/// v0.8.
fn pack(op: erc4337::PackedUserOperation) -> Result<PackedUserOperation> {
    let init_code = match op.factory {
        Some(factory) => [factory.as_slice(), &op.factory_data.unwrap_or_default()].concat(),
        None => {
            ensure!(op.factory_data.is_none(), "factoryData is set without a factory");
            Vec::new()
        }
    };
    let paymaster_and_data = match op.paymaster {
        Some(paymaster) => [
            paymaster.as_slice(),
            &u128_bytes(
                op.paymaster_verification_gas_limit
                    .ok_or_eyre("paymasterVerificationGasLimit is missing")?,
                "paymasterVerificationGasLimit",
            )?,
            &u128_bytes(
                op.paymaster_post_op_gas_limit.ok_or_eyre("paymasterPostOpGasLimit is missing")?,
                "paymasterPostOpGasLimit",
            )?,
            &op.paymaster_data.unwrap_or_default(),
        ]
        .concat(),
        None => {
            ensure!(
                op.paymaster_verification_gas_limit.is_none()
                    && op.paymaster_post_op_gas_limit.is_none()
                    && op.paymaster_data.is_none(),
                "paymaster fields are set without a paymaster"
            );
            Vec::new()
        }
    };
    Ok(PackedUserOperation {
        sender: op.sender,
        nonce: op.nonce,
        initCode: init_code.into(),
        callData: op.call_data,
        accountGasLimits: pack_u128s(
            op.verification_gas_limit,
            "verificationGasLimit",
            op.call_gas_limit,
            "callGasLimit",
        )?,
        preVerificationGas: op.pre_verification_gas,
        gasFees: pack_u128s(
            op.max_priority_fee_per_gas,
            "maxPriorityFeePerGas",
            op.max_fee_per_gas,
            "maxFeePerGas",
        )?,
        paymasterAndData: paymaster_and_data.into(),
    })
}

/// Unpacks an on-chain v0.7 or v0.8 UserOperation into its RPC form.
fn unpack(op: IEntryPoint::PackedUserOperation) -> Result<erc4337::PackedUserOperation> {
    let init_code = &op.initCode;
    let (factory, factory_data) = match init_code.len() {
        0 => (None, None),
        len if len >= 20 => (
            Some(Address::from_slice(&init_code[..20])),
            Some(Bytes::copy_from_slice(&init_code[20..])),
        ),
        // v0.8 accepts a shortened EIP-7702 marker.
        len if len >= 2 && EIP7702_MARKER.starts_with(init_code) => (Some(EIP7702_MARKER), None),
        len => bail!("initCode of {len} bytes is shorter than a factory address"),
    };
    let pm = &op.paymasterAndData;
    let (paymaster, pm_verification, pm_post_op, pm_data) = match pm.len() {
        0 => (None, None, None, None),
        len if len >= 52 => (
            Some(Address::from_slice(&pm[..20])),
            Some(U256::from_be_slice(&pm[20..36])),
            Some(U256::from_be_slice(&pm[36..52])),
            Some(Bytes::copy_from_slice(&pm[52..])),
        ),
        len => bail!("paymasterAndData of {len} bytes is shorter than 52 bytes"),
    };
    let (verification_gas_limit, call_gas_limit) = split_u128s(op.accountGasLimits);
    let (max_priority_fee_per_gas, max_fee_per_gas) = split_u128s(op.gasFees);
    Ok(erc4337::PackedUserOperation {
        sender: op.sender,
        nonce: op.nonce,
        factory,
        factory_data,
        call_data: op.callData,
        call_gas_limit,
        verification_gas_limit,
        pre_verification_gas: op.preVerificationGas,
        max_fee_per_gas,
        max_priority_fee_per_gas,
        paymaster,
        paymaster_verification_gas_limit: pm_verification,
        paymaster_post_op_gas_limit: pm_post_op,
        paymaster_data: pm_data,
        signature: op.signature,
    })
}

/// Decodes v0.6 or v0.7/v0.8 handleOps calldata into `{ beneficiary, ops }`.
fn decode_handle_ops(calldata: &[u8]) -> Result<Value> {
    let selector = calldata.get(..4).unwrap_or_default();
    if selector == IEntryPoint::handleOpsCall::SELECTOR {
        let call = IEntryPoint::handleOpsCall::abi_decode(calldata)?;
        let ops = call
            .ops
            .into_iter()
            .map(|op| {
                let op = unpack(op)?;
                let eip7702 = op.factory == Some(EIP7702_MARKER);
                let mut op = serde_json::to_value(op)?;
                if eip7702 {
                    op["factory"] = EIP7702_FACTORY.into();
                }
                Ok(op)
            })
            .collect::<Result<Vec<_>>>()?;
        Ok(json!({ "beneficiary": call.beneficiary, "ops": ops }))
    } else if selector == IEntryPointV06::handleOpsCall::SELECTOR {
        let call = IEntryPointV06::handleOpsCall::abi_decode(calldata)?;
        let ops = call
            .ops
            .into_iter()
            .map(|op| erc4337::UserOperation {
                sender: op.sender,
                nonce: op.nonce,
                init_code: op.initCode,
                call_data: op.callData,
                call_gas_limit: op.callGasLimit,
                verification_gas_limit: op.verificationGasLimit,
                pre_verification_gas: op.preVerificationGas,
                max_fee_per_gas: op.maxFeePerGas,
                max_priority_fee_per_gas: op.maxPriorityFeePerGas,
                paymaster_and_data: op.paymasterAndData,
                signature: op.signature,
            })
            .collect::<Vec<_>>();
        Ok(json!({ "beneficiary": call.beneficiary, "ops": ops }))
    } else {
        bail!("calldata is not an EntryPoint handleOps call")
    }
}

/// Encodes `value` as the 16 big-endian bytes the EntryPoint packs gas values into.
fn u128_bytes(value: U256, name: &str) -> Result<[u8; 16]> {
    let value = u128::try_from(value).map_err(|_| eyre::eyre!("{name} does not fit 128 bits"))?;
    Ok(value.to_be_bytes())
}

/// Packs two 128-bit values into one word, `high` first.
fn pack_u128s(high: U256, high_name: &str, low: U256, low_name: &str) -> Result<B256> {
    Ok(B256::from_slice(&[u128_bytes(high, high_name)?, u128_bytes(low, low_name)?].concat()))
}

/// Splits a word into its high and low 128 bits.
fn split_u128s(word: B256) -> (U256, U256) {
    (U256::from_be_slice(&word[..16]), U256::from_be_slice(&word[16..]))
}
