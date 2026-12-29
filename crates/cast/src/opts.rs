use crate::cmd::{
    access_list::AccessListArgs,
    artifact::ArtifactArgs,
    b2e_payload::B2EPayloadArgs,
    bal::BalArgs,
    batch_mktx::BatchMakeTxArgs,
    batch_send::BatchSendArgs,
    bind::BindArgs,
    call::CallArgs,
    call_overrides::CallOverrideOpts,
    constructor_args::ConstructorArgsArgs,
    create2::Create2Args,
    creation_code::CreationCodeArgs,
    erc20::Erc20Subcommand,
    erc721::Erc721Subcommand,
    erc1155::Erc1155Subcommand,
    erc4337::Erc4337Subcommand,
    erc4626::Erc4626Subcommand,
    estimate::EstimateArgs,
    events::EventsArgs,
    find_block::FindBlockArgs,
    interface::InterfaceArgs,
    keychain::{KeyAuthorizationSubcommand, KeychainSubcommand},
    logs::LogsArgs,
    mktx::MakeTxArgs,
    multicall::MulticallArgs,
    permit2::Permit2Subcommand,
    price_feed::PriceFeedArgs,
    receive_policy::ReceivePolicySubcommand,
    rpc::RpcArgs,
    run::RunArgs,
    safe::SafeSubcommand,
    send::SendTxArgs,
    storage::StorageArgs,
    storage_credits::StorageCreditsSubcommand,
    tempo::TempoArgs,
    tip20::Tip20Subcommand,
    tip403::Tip403Subcommand,
    trace::TraceArgs,
    txpool::TxPoolSubcommands,
    vaddr::VaddrSubcommand,
    wallet::WalletSubcommands,
};
use alloy_ens::NameOrAddress;
use alloy_primitives::{Address, B256, Selector, U256};
use alloy_rpc_types::BlockId;
use clap::{ArgAction, ArgGroup, Parser, Subcommand, ValueHint};
use eyre::Result;
use foundry_cli::opts::{EtherscanOpts, GlobalArgs, RpcOpts};
use foundry_common::version::{LONG_VERSION, SHORT_VERSION};
use foundry_evm_networks::NetworkVariant;
use std::{path::PathBuf, str::FromStr};
use tempo_alloy::chainspec::hardfork::TempoHardfork;

#[cfg(any(feature = "base", feature = "optimism"))]
use crate::cmd::da_estimate::DAEstimateArgs;

/// A Swiss Army knife for interacting with Ethereum applications from the command line.
#[derive(Parser)]
#[command(
    name = "cast",
    version = SHORT_VERSION,
    long_version = LONG_VERSION,
    after_help = "Find more information in the book: https://getfoundry.sh/cast/overview",
    next_display_order = None,
)]
pub struct Cast {
    /// Include the global arguments.
    #[command(flatten)]
    pub global: GlobalArgs,

    #[command(subcommand)]
    pub cmd: CastSubcommand,
}

/// The `cast` subcommands.
///
/// Subcommands are declared across several flattened enums because clap's derive generates one
/// `augment_subcommands` function per enum, and in debug builds a single enum holding every
/// subcommand produced a stack frame that overflowed the 2 MiB stack of test threads.
#[derive(Subcommand)]
#[allow(clippy::large_enum_variant, reason = "parsed once per process")]
pub enum CastSubcommand {
    #[command(flatten)]
    Conversion(ConversionSubcommand),

    #[command(flatten)]
    Transaction(TransactionSubcommand),

    #[command(flatten)]
    Abi(AbiSubcommand),

    #[command(flatten)]
    Query(QuerySubcommand),

    #[command(flatten)]
    Misc(MiscSubcommand),
}

/// Constant and conversion subcommands.
#[derive(Subcommand)]
pub enum ConversionSubcommand {
    /// Prints the maximum value of the given integer type.
    #[command(visible_aliases = &["--max-int", "maxi"])]
    MaxInt {
        /// The integer type to get the maximum value of.
        #[arg(default_value = "int256")]
        r#type: String,
    },

    /// Prints the minimum value of the given integer type.
    #[command(visible_aliases = &["--min-int", "mini"])]
    MinInt {
        /// The integer type to get the minimum value of.
        #[arg(default_value = "int256")]
        r#type: String,
    },

    /// Prints the maximum value of the given integer type.
    #[command(visible_aliases = &["--max-uint", "maxu"])]
    MaxUint {
        /// The unsigned integer type to get the maximum value of.
        #[arg(default_value = "uint256")]
        r#type: String,
    },

    /// Prints the zero address.
    #[command(visible_aliases = &["--address-zero", "az"])]
    AddressZero,

    /// Prints the zero hash.
    #[command(visible_aliases = &["--hash-zero", "hz"])]
    HashZero,

    /// Convert UTF8 text to hex.
    #[command(
        visible_aliases = &[
        "--from-ascii",
        "--from-utf8",
        "from-ascii",
        "fu",
        "fa"]
    )]
    FromUtf8 {
        /// The text to convert.
        text: Option<String>,
    },

    /// Concatenate hex strings.
    #[command(visible_aliases = &["--concat-hex", "ch"])]
    ConcatHex {
        /// The data to concatenate.
        data: Vec<String>,
    },

    /// Convert binary data into hex data.
    #[command(visible_aliases = &["--from-bin", "from-binx", "fb"])]
    FromBin,

    /// Normalize the input to lowercase, 0x-prefixed hex.
    ///
    /// The input can be:
    /// - mixed case hex with or without 0x prefix
    /// - 0x prefixed hex, concatenated with a ':'
    /// - an absolute path to file
    /// - @tag, where the tag is defined in an environment variable
    #[command(visible_aliases = &["--to-hexdata", "thd", "2hd"])]
    ToHexdata {
        /// The input to normalize.
        input: Option<String>,
    },

    /// Convert an address to a checksummed format (EIP-55).
    #[command(
        visible_aliases = &["--to-checksum-address",
        "--to-checksum",
        "to-checksum",
        "ta",
        "2a"]
    )]
    ToCheckSumAddress {
        /// The address to convert.
        address: Option<Address>,
        /// EIP-155 chain ID to encode the address using EIP-1191.
        chain_id: Option<u64>,
    },

    /// Convert hex data to an ASCII string.
    #[command(visible_aliases = &["--to-ascii", "tas", "2as"])]
    ToAscii {
        /// The hex data to convert.
        hexdata: Option<String>,
    },

    /// Convert hex data to a utf-8 string.
    #[command(visible_aliases = &["--to-utf8", "tu8", "2u8"])]
    ToUtf8 {
        /// The hex data to convert.
        hexdata: Option<String>,
    },

    /// Convert a fixed point number into an integer.
    #[command(visible_aliases = &["--from-fix", "ff"])]
    FromFixedPoint {
        /// The number of decimals to use.
        decimals: Option<String>,

        /// The value to convert.
        #[arg(allow_hyphen_values = true)]
        value: Option<String>,
    },

    /// Right-pads hex data to 32 bytes.
    #[command(visible_aliases = &["--to-bytes32", "tb", "2b"])]
    ToBytes32 {
        /// The hex data to convert.
        bytes: Option<String>,
    },

    /// Convert hex data to the word-aligned layout of a Solidity `bytes memory` value.
    ///
    /// The output contains a 32-byte length prefix followed by the data, right-padded with zeros
    /// to a whole number of 32-byte words.
    #[command(visible_alias = "tbm")]
    ToBytesMemory {
        /// The hex data to convert.
        data: Option<String>,
    },

    /// Pads hex data to a specified length.
    #[command(visible_aliases = &["pd"])]
    Pad {
        /// The hex data to pad.
        data: Option<String>,

        /// Right-pad the data (instead of left-pad).
        #[arg(long)]
        right: bool,

        /// Left-pad the data (default).
        #[arg(long, conflicts_with = "right")]
        left: bool,

        /// Target length in bytes (default: 32).
        #[arg(long, default_value = "32")]
        len: usize,
    },

    /// Convert an integer into a fixed point number.
    #[command(visible_aliases = &["--to-fix", "tf", "2f"])]
    ToFixedPoint {
        /// The number of decimals to use.
        decimals: Option<String>,

        /// The value to convert.
        #[arg(allow_hyphen_values = true)]
        value: Option<String>,
    },

    /// Convert a number to a hex-encoded uint256.
    #[command(name = "to-uint256", visible_aliases = &["--to-uint256", "tu", "2u"])]
    ToUint256 {
        /// The value to convert.
        value: Option<String>,
    },

    /// Convert a number to a hex-encoded int256.
    #[command(name = "to-int256", visible_aliases = &["--to-int256", "ti", "2i"])]
    ToInt256 {
        /// The value to convert.
        value: Option<String>,
    },

    /// Convert an ETH amount into another unit (ether, gwei or wei)
    ///
    /// Examples:
    /// - 1ether wei
    /// - "1 ether" wei
    /// - 1ether
    /// - 1 gwei
    /// - 1gwei ether
    #[command(verbatim_doc_comment, visible_aliases = &["--to-unit", "tun", "2un"])]
    ToUnit {
        /// The value to convert.
        value: Option<String>,

        /// The unit to convert to (ether, gwei, wei).
        #[arg(default_value = "wei")]
        unit: String,
    },

    /// Convert a number from decimal to smallest unit with arbitrary decimals
    ///
    /// Examples:
    /// - 1.0 6    (for USDC, result: 1000000)
    /// - 2.5 12   (for 12 decimals token, result: 2500000000000)
    /// - 1.23 3   (for 3 decimals token, result: 1230)
    #[command(verbatim_doc_comment, visible_aliases = &["--parse-units", "pun"])]
    ParseUnits {
        /// The value to convert.
        value: Option<String>,

        /// The unit to convert to.
        #[arg(default_value = "18")]
        unit: u8,
    },

    /// Format a number from smallest unit to decimal with arbitrary decimals
    ///
    /// Examples:
    /// - 1000000 6       (for USDC, result: 1)
    /// - 2500000000000 12 (for 12 decimals, result: 2.500000000000)
    /// - 1230 3          (for 3 decimals, result: 1.230)
    #[command(verbatim_doc_comment, visible_aliases = &["--format-units", "fun"])]
    FormatUnits {
        /// The value to format.
        value: Option<String>,

        /// The unit to format to.
        #[arg(default_value = "18")]
        unit: u8,
    },

    /// Convert an ETH amount to wei.
    ///
    /// Consider using --to-unit.
    #[command(visible_aliases = &["--to-wei", "tw", "2w"])]
    ToWei {
        /// The value to convert.
        #[arg(allow_hyphen_values = true)]
        value: Option<String>,

        /// The unit to convert from (ether, gwei, wei).
        #[arg(default_value = "eth")]
        unit: String,
    },

    /// Convert wei into an ETH amount.
    ///
    /// Consider using --to-unit.
    #[command(visible_aliases = &["--from-wei", "fw"])]
    FromWei {
        /// The value to convert.
        #[arg(allow_hyphen_values = true)]
        value: Option<String>,

        /// The unit to convert from (ether, gwei, wei).
        #[arg(default_value = "eth")]
        unit: String,
    },

    /// RLP encodes hex data, or an array of hex data
    ///
    /// Accepts a hex-encoded string, or an array of hex-encoded strings.
    /// Can be arbitrarily recursive.
    ///
    /// Examples:
    /// - `cast to-rlp "[]"` -> `0xc0`
    /// - `cast to-rlp "0x22"` -> `0x22`
    /// - `cast to-rlp "[\"0x61\"]"` -> `0xc161`
    /// - `cast to-rlp "[\"0xf1\", \"f2\"]"` -> `0xc481f181f2`
    #[command(verbatim_doc_comment, visible_aliases = &["--to-rlp"])]
    ToRlp {
        /// The value to convert.
        ///
        /// This is a hex-encoded string, or an array of hex-encoded strings.
        /// Can be arbitrarily recursive.
        value: Option<String>,
    },

    /// Decodes RLP hex-encoded data.
    #[command(visible_aliases = &["--from-rlp"])]
    FromRlp {
        /// The RLP hex-encoded data.
        value: Option<String>,

        /// Decode the RLP data as int
        #[arg(long, alias = "int")]
        as_int: bool,
    },

    /// Converts a number of one base to another
    #[command(visible_aliases = &["--to-hex", "th", "2h"])]
    ToHex(ToBaseArgs),

    /// Converts a number of one base to decimal
    #[command(visible_aliases = &["--to-dec", "td", "2d"])]
    ToDec(ToBaseArgs),

    /// Converts a number of one base to another
    #[command(
        visible_aliases = &["--to-base",
        "--to-radix",
        "to-radix",
        "tr",
        "2r"]
    )]
    ToBase {
        #[command(flatten)]
        base: ToBaseArgs,

        /// The output base.
        #[arg(value_name = "BASE")]
        base_out: Option<String>,
    },

    /// Formats a string into bytes32 encoding.
    #[command(name = "format-bytes32-string", visible_aliases = &["--format-bytes32-string"])]
    FormatBytes32String {
        /// The string to format.
        string: Option<String>,
    },

    /// Parses a string from bytes32 encoding.
    #[command(name = "parse-bytes32-string", visible_aliases = &["--parse-bytes32-string"])]
    ParseBytes32String {
        /// The string to parse.
        bytes: Option<String>,
    },

    #[command(name = "parse-bytes32-address", visible_aliases = &["--parse-bytes32-address"])]
    #[command(about = "Parses a checksummed address from bytes32 encoding.")]
    ParseBytes32Address {
        #[arg(value_name = "BYTES")]
        bytes: Option<String>,
    },
}

/// Call and transaction subcommands.
#[derive(Subcommand)]
pub enum TransactionSubcommand {
    /// Perform a call on an account without publishing a transaction
    ///
    /// Examples:
    /// - cast call $TOKEN "balanceOf(address)(uint256)" vitalik.eth
    /// - cast call $TOKEN "transfer(address,uint256)" vitalik.eth 100 --trace
    #[command(verbatim_doc_comment, visible_alias = "c")]
    Call(CallArgs),

    /// Perform many calls in one request through Multicall3, all at the same block
    ///
    /// Prints one line per call, in order. Each call runs with Multicall3 as msg.sender, and
    /// Multicall3's own getEthBalance(address) reads native balances.
    ///
    /// Examples:
    /// - cast multicall --call "$TOKEN::totalSupply()(uint256)" --call "$TOKEN::decimals()(uint8)"
    /// - cast multicall --call "$MULTICALL3::getEthBalance(address)(uint256):$ALICE" -b 19000000
    #[command(verbatim_doc_comment)]
    Multicall(MulticallArgs),

    /// Build and sign a transaction
    ///
    /// Examples:
    /// - cast mktx vitalik.eth --value 0.1ether --private-key $PK
    /// - cast mktx $TOKEN "transfer(address,uint256)" vitalik.eth 100 --account dev
    #[command(verbatim_doc_comment, name = "mktx", visible_alias = "m")]
    MakeTx(MakeTxArgs),

    /// Classify a raw transaction into the Tempo payment or general lane.
    Classify {
        /// The raw signed transaction.
        raw_tx: Option<String>,

        /// The Tempo hardfork whose payment-lane rules apply, e.g. `t15`.
        ///
        /// Defaults to the latest hardfork active on Tempo mainnet.
        #[arg(long, value_name = "HARDFORK")]
        hardfork: Option<TempoHardfork>,
    },

    /// Get information about a transaction
    ///
    /// Examples:
    /// - cast tx $TX_HASH
    /// - cast tx $TX_HASH blockNumber (only print the blockNumber field)
    /// - cast tx $TX_HASH --raw
    #[command(verbatim_doc_comment, visible_alias = "t")]
    Tx {
        /// The transaction hash.
        tx_hash: Option<String>,

        /// The sender of the transaction.
        #[arg(long, value_parser = NameOrAddress::from_str)]
        from: Option<NameOrAddress>,

        /// Nonce of the transaction.
        #[arg(long)]
        nonce: Option<u64>,

        /// If specified, only get the given field of the transaction. If "raw", the RLP encoded
        /// transaction will be printed.
        field: Option<String>,

        /// Print the raw RLP encoded transaction.
        #[arg(long, conflicts_with = "field")]
        raw: bool,

        /// Classify the transaction into the Tempo payment or general lane, with the rules of
        /// the hardfork active at the chain head.
        #[arg(long, conflicts_with_all = ["field", "raw", "to_request"])]
        lane: bool,

        #[command(flatten)]
        rpc: RpcOpts,

        /// If specified, the transaction will be converted to a TransactionRequest JSON format.
        #[arg(long)]
        to_request: bool,

        /// Specify the Network for correct encoding.
        #[arg(long, short, num_args = 1, value_name = "NETWORK")]
        network: Option<NetworkVariant>,
    },

    /// Get the transaction receipt for a transaction
    ///
    /// Examples:
    /// - cast receipt $TX_HASH
    /// - cast receipt $TX_HASH status (only print the status field)
    #[command(verbatim_doc_comment, visible_alias = "re")]
    Receipt {
        /// The transaction hash.
        tx_hash: String,

        /// If specified, only get the given field of the transaction.
        field: Option<String>,

        /// The number of confirmations until the receipt is fetched
        #[arg(long, default_value = "1")]
        confirmations: u64,

        /// Exit immediately if the transaction was not found.
        #[arg(id = "async", long = "async", env = "CAST_ASYNC", alias = "cast-async")]
        cast_async: bool,

        #[command(flatten)]
        rpc: RpcOpts,
    },

    /// Sign and publish a transaction
    ///
    /// Examples:
    /// - cast send vitalik.eth --value 0.1ether --private-key $PK (transfer ETH)
    /// - cast send $TOKEN "transfer(address,uint256)" vitalik.eth 100 --account dev
    /// - cast send --private-key $PK --create $BYTECODE (deploy a contract)
    #[command(verbatim_doc_comment, name = "send", visible_alias = "s")]
    SendTx(SendTxArgs),

    /// Build and sign a batch transaction (Tempo).
    #[command(name = "batch-mktx", visible_alias = "bm")]
    BatchMakeTx(BatchMakeTxArgs),

    /// Sign and publish a batch transaction (Tempo).
    #[command(name = "batch-send", visible_alias = "bs")]
    BatchSend(BatchSendArgs),

    /// Publish a raw transaction to the network.
    #[command(name = "publish", visible_alias = "p")]
    PublishTx {
        /// The raw transaction
        raw_tx: String,

        /// Only print the transaction hash and exit immediately.
        #[arg(id = "async", long = "async", env = "CAST_ASYNC", alias = "cast-async")]
        cast_async: bool,

        #[command(flatten)]
        rpc: RpcOpts,
    },

    /// Estimate the gas cost of a transaction
    ///
    /// Examples:
    /// - cast estimate vitalik.eth --value 0.1ether
    /// - cast estimate $CONTRACT "deposit()" --value 1ether
    #[command(verbatim_doc_comment, visible_alias = "e")]
    Estimate(EstimateArgs),

    /// Runs a published transaction in a local environment and prints the trace
    ///
    /// If the node serves an EIP-7928 block access list (BAL) for the transaction's block, the
    /// transaction's prestate is read from it instead of replaying the earlier transactions of
    /// the block. Pass `--no-bal` to always replay the block.
    ///
    /// Examples:
    /// - cast run $TX_HASH
    /// - cast run $TX_HASH --quick (only use the state from the previous block)
    /// - cast run $TX_HASH --debug (open the transaction in the debugger)
    #[command(verbatim_doc_comment, visible_alias = "r")]
    Run(RunArgs),
}

/// ABI encoding and decoding, selector and contract artifact subcommands.
#[derive(Subcommand)]
pub enum AbiSubcommand {
    /// ABI-encode a function with arguments.
    #[command(name = "calldata", visible_alias = "cd")]
    CalldataEncode {
        /// The function signature in the format `<name>(<in-types>)(<out-types>)`
        sig: String,

        /// The arguments to encode.
        #[arg(allow_hyphen_values = true)]
        args: Vec<String>,

        // Path to file containing arguments to encode.
        #[arg(long, value_name = "PATH")]
        file: Option<PathBuf>,
    },

    /// Decode ABI-encoded input data
    ///
    /// Similar to `abi-decode --input`, but function selector MUST be prefixed in `calldata`.
    ///
    /// Examples:
    /// - cast decode-calldata "transfer(address,uint256)" $CALLDATA
    /// - cast decode-calldata --json "transfer(address,uint256)" $CALLDATA
    #[command(verbatim_doc_comment, visible_aliases = &["calldata-decode", "--calldata-decode", "cdd"])]
    DecodeCalldata {
        /// The function signature in the format `<name>(<in-types>)(<out-types>)`.
        sig: String,

        /// The ABI-encoded calldata.
        #[arg(required_unless_present = "file", index = 2)]
        calldata: Option<String>,

        /// Load ABI-encoded calldata from a file instead.
        #[arg(long = "file", short = 'f', conflicts_with = "calldata")]
        file: Option<PathBuf>,
    },

    /// Decode ABI-encoded string.
    ///
    /// Similar to `calldata-decode --input`, but the function argument is a `string`
    #[command(visible_aliases = &["string-decode", "--string-decode", "sd"])]
    DecodeString {
        /// The ABI-encoded string.
        data: String,
    },

    /// Decode event data
    ///
    /// With `--sig`, DATA contains only the encoded non-indexed event data, without topics.
    /// Pass `--topics` to also decode indexed parameters and print all parameters in declaration
    /// order. Without topics, indexed parameters are skipped. Indexed arrays, tuples, strings,
    /// and bytes are returned as hashes; their original values cannot be recovered.
    ///
    /// Examples:
    /// - cast decode-event --sig "Transfer(address indexed from, address indexed to, uint256
    ///   value)" $DATA
    /// - cast decode-event --sig "Transfer(address indexed from, address indexed to, uint256
    ///   value)" --topics $TOPIC0,$TOPIC1,$TOPIC2 $DATA
    /// - cast decode-event $DATA (topic0-prefixed data; looks up the signature)
    #[command(verbatim_doc_comment, visible_aliases = &["event-decode", "--event-decode", "ed"])]
    DecodeEvent {
        /// The event signature. If none provided then tries to decode from local cache or <https://4byte.sourcify.dev>.
        #[arg(long, visible_alias = "event-sig")]
        sig: Option<String>,
        /// The event data to decode. Use 0x for events with only indexed parameters.
        data: String,

        /// The log topics, including topic0 for non-anonymous events, in log order.
        ///
        /// Repeat the flag or separate topics with commas. Requires --sig with indexed parameters
        /// marked explicitly. Anonymous events do not have a signature topic.
        #[arg(long, short = 't', value_delimiter = ',', requires = "sig")]
        topics: Vec<B256>,
    },

    /// Decode custom error data.
    #[command(visible_aliases = &["error-decode", "--error-decode", "erd"])]
    DecodeError {
        /// The error signature. If none provided then tries to decode from local cache or <https://4byte.sourcify.dev>.
        #[arg(long, visible_alias = "error-sig")]
        sig: Option<String>,
        /// The error data to decode.
        data: String,
    },

    /// Decode ABI-encoded input or output data
    ///
    /// Defaults to decoding output data. To decode input data pass --input.
    ///
    /// When passing `--input`, function selector must NOT be prefixed in `calldata` string.
    ///
    /// Examples:
    /// - cast decode-abi "balanceOf(address)(uint256)" $DATA
    /// - cast decode-abi --input "transfer(address,uint256)" $CALLDATA
    #[command(verbatim_doc_comment, name = "decode-abi", visible_aliases = &["abi-decode", "--abi-decode", "ad"])]
    DecodeAbi {
        /// The function signature in the format `<name>(<in-types>)(<out-types>)`.
        sig: String,

        /// The ABI-encoded calldata.
        calldata: String,

        /// Whether to decode the input or output data.
        #[arg(long, short, help_heading = "Decode input data instead of output data")]
        input: bool,
    },

    /// ABI encode the given function argument, excluding the selector
    ///
    /// Examples:
    /// - cast abi-encode "transfer(address,uint256)" $ADDRESS 100
    /// - cast abi-encode --packed "f(string,uint64)" hello 100
    #[command(verbatim_doc_comment, visible_alias = "ae")]
    AbiEncode {
        /// The function signature.
        sig: String,

        /// Whether to use packed encoding.
        #[arg(long)]
        packed: bool,

        /// The arguments of the function.
        #[arg(allow_hyphen_values = true)]
        args: Vec<String>,
    },

    /// ABI encode an event and its arguments to generate topics and data.
    #[command(visible_alias = "aee")]
    AbiEncodeEvent {
        /// The event signature.
        sig: String,

        /// The arguments of the event.
        #[arg(allow_hyphen_values = true)]
        args: Vec<String>,
    },

    /// Get the function signatures for the given selector from <https://4byte.sourcify.dev>.
    #[command(name = "4byte", visible_aliases = &["4", "4b"])]
    FourByte {
        /// The function selector.
        selector: Option<Selector>,
    },

    /// Decode ABI-encoded calldata using <https://4byte.sourcify.dev>.
    #[command(name = "4byte-calldata", aliases = &["4byte-decode", "4d", "4bd"], visible_aliases = &["4c", "4bc"])]
    FourByteCalldata {
        /// The ABI-encoded calldata.
        calldata: Option<String>,
    },

    /// Get the event signature for a given topic 0 from <https://4byte.sourcify.dev>.
    #[command(name = "4byte-event", visible_aliases = &["4e", "4be", "topic0-event", "t0e"])]
    FourByteEvent {
        /// Topic 0
        #[arg(value_name = "TOPIC_0")]
        topic: Option<B256>,
    },

    /// Upload the given signatures to <https://4byte.sourcify.dev>.
    ///
    /// Example inputs:
    /// - "transfer(address,uint256)"
    /// - "function transfer(address,uint256)"
    /// - "function transfer(address,uint256)" "event Transfer(address,address,uint256)"
    /// - "./out/Contract.sol/Contract.json"
    #[command(visible_aliases = &["ups"])]
    UploadSignature {
        /// The signatures to upload.
        ///
        /// Prefix with 'function', 'event', or 'error'. Defaults to function if no prefix given.
        /// Can also take paths to contract artifact JSON.
        signatures: Vec<String>,
    },

    /// Pretty print calldata.
    ///
    /// Tries to decode the calldata using <https://4byte.sourcify.dev> unless --offline is passed.
    #[command(visible_alias = "pc")]
    PrettyCalldata {
        /// The calldata.
        calldata: Option<String>,

        /// Skip the <https://4byte.sourcify.dev> lookup.
        #[arg(long, short)]
        offline: bool,
    },

    /// Download a contract creation code from Etherscan and RPC.
    #[command(visible_alias = "cc")]
    CreationCode(CreationCodeArgs),

    /// Generate an artifact file, that can be used to deploy a contract locally.
    #[command(visible_alias = "ar")]
    Artifact(ArtifactArgs),

    /// Display constructor arguments used for the contract initialization.
    #[command(visible_alias = "cra")]
    ConstructorArgs(ConstructorArgsArgs),

    /// Generate a Solidity interface from a given ABI
    ///
    /// Currently does not support ABI encoder v2.
    ///
    /// Examples:
    /// - cast interface $TOKEN --etherscan-api-key $KEY (fetch the ABI from Etherscan)
    /// - cast interface ./out/Counter.sol/Counter.json (load a local ABI file)
    #[command(verbatim_doc_comment, visible_alias = "i")]
    Interface(InterfaceArgs),

    /// Generate a rust binding from a given ABI.
    #[command(visible_alias = "bi")]
    Bind(BindArgs),

    /// Convert Beacon payload to execution payload.
    #[command(visible_alias = "b2e")]
    B2EPayload(B2EPayloadArgs),

    /// Get the selector for a function
    ///
    /// Examples:
    /// - cast sig "transfer(address,uint256)"
    /// - cast sig "deposit(uint256)" 2 (optimize for 2 leading zero bytes)
    #[command(verbatim_doc_comment, visible_alias = "si")]
    Sig {
        /// The function signature, e.g. transfer(address,uint256).
        sig: Option<String>,

        /// Optimize signature to contain provided amount of leading zeroes in selector.
        #[arg(conflicts_with = "json")]
        optimize: Option<usize>,
    },
}

/// Blockchain, RPC and ENS query subcommands.
#[derive(Subcommand)]
#[allow(clippy::large_enum_variant, reason = "parsed once per process")]
pub enum QuerySubcommand {
    /// Create an access list for a transaction
    ///
    /// Examples:
    /// - cast access-list vitalik.eth --value 0.1ether
    /// - cast access-list $TOKEN "transfer(address,uint256)" vitalik.eth 100
    #[command(verbatim_doc_comment, visible_aliases = &["ac", "acl"])]
    AccessList(AccessListArgs),

    /// Get information about a block
    ///
    /// Examples:
    /// - cast block latest
    /// - cast block 21000000 --field timestamp
    /// - cast block latest --json
    #[command(verbatim_doc_comment, visible_alias = "bl")]
    Block {
        /// The block height to query at.
        ///
        /// Can also be the tags earliest, finalized, safe, latest, or pending.
        block: Option<BlockId>,

        /// If specified, only get the given field of the block.
        #[arg(short, long = "field", aliases = ["fields"], num_args = 0.., action = ArgAction::Append, value_delimiter = ',')]
        fields: Vec<String>,

        /// Print the raw RLP encoded block header.
        #[arg(long, conflicts_with = "fields")]
        raw: bool,

        #[arg(long, env = "CAST_FULL_BLOCK")]
        full: bool,

        #[command(flatten)]
        rpc: RpcOpts,

        /// Specify the Network for correct encoding.
        #[arg(long, short, num_args = 1, value_name = "NETWORK")]
        network: Option<NetworkVariant>,
    },

    /// Get the latest block number.
    #[command(visible_alias = "bn")]
    BlockNumber {
        /// The hash or tag to query. If not specified, the latest number is returned.
        block: Option<BlockId>,
        #[command(flatten)]
        rpc: RpcOpts,
    },

    /// Get the EIP-7928 block access list of a block
    ///
    /// Examples:
    /// - cast bal latest
    /// - cast bal 21000000 --raw
    #[command(verbatim_doc_comment, visible_alias = "block-access-list")]
    Bal(BalArgs),

    /// Get the symbolic name of the current chain.
    Chain {
        #[command(flatten)]
        rpc: RpcOpts,
    },

    /// Get the Ethereum chain ID.
    #[command(visible_aliases = &["ci", "cid"])]
    ChainId {
        #[command(flatten)]
        rpc: RpcOpts,
    },

    /// Get the current client version.
    #[command(visible_alias = "cl")]
    Client {
        #[command(flatten)]
        rpc: RpcOpts,
    },

    /// Compute the contract address from a given nonce and deployer address.
    #[command(
        visible_alias = "ca",
        group(ArgGroup::new("create2_code").args(["init_code", "init_code_hash"]))
    )]
    ComputeAddress {
        /// The deployer address.
        address: Option<Address>,

        /// The nonce of the deployer address.
        #[arg(
            long,
            conflicts_with = "salt",
            conflicts_with = "init_code",
            conflicts_with = "init_code_hash"
        )]
        nonce: Option<u64>,

        /// The salt for CREATE2 address computation.
        #[arg(long, conflicts_with = "nonce", requires = "create2_code")]
        salt: Option<B256>,

        /// The init code for CREATE2 address computation.
        #[arg(
            long,
            requires = "salt",
            conflicts_with = "init_code_hash",
            conflicts_with = "nonce"
        )]
        init_code: Option<String>,

        /// The init code hash for CREATE2 address computation.
        #[arg(long, requires = "salt", conflicts_with = "init_code", conflicts_with = "nonce")]
        init_code_hash: Option<B256>,

        #[command(flatten)]
        rpc: RpcOpts,
    },

    /// Disassembles a hex-encoded bytecode into a human-readable representation.
    #[command(visible_alias = "da")]
    Disassemble {
        /// The hex-encoded bytecode.
        bytecode: Option<String>,
    },

    /// Calculate the ENS namehash of a name.
    #[command(visible_aliases = &["na", "nh"])]
    Namehash { name: Option<String> },

    /// Compute the storage slot for an entry in a mapping.
    #[command(visible_alias = "in")]
    Index {
        /// The mapping key type.
        key_type: String,

        /// The mapping key.
        key: String,

        /// The storage slot of the mapping.
        slot_number: String,
    },

    /// Compute storage slots as specified by `ERC-7201: Namespaced Storage Layout`.
    #[command(name = "index-erc7201", alias = "index-erc-7201", visible_aliases = &["index7201", "in7201"])]
    IndexErc7201 {
        /// The arbitrary identifier.
        id: Option<String>,
        /// The formula ID. Currently the only supported formula is `erc7201`.
        #[arg(long, default_value = "erc7201")]
        formula_id: String,
    },

    /// Fetch the EIP-1967 implementation for a contract
    /// Can read from the implementation slot or the beacon slot.
    #[command(visible_alias = "impl")]
    Implementation {
        /// The block height to query at.
        ///
        /// Can also be the tags earliest, finalized, safe, latest, or pending.
        #[arg(long, short = 'B')]
        block: Option<BlockId>,

        /// Fetch the implementation from the beacon slot.
        ///
        /// If not specified, the implementation slot is used.
        #[arg(long)]
        beacon: bool,

        /// The address for which the implementation will be fetched.
        #[arg(value_parser = NameOrAddress::from_str)]
        who: NameOrAddress,

        #[command(flatten)]
        rpc: RpcOpts,
    },

    /// Fetch the EIP-1967 admin account
    #[command(visible_alias = "adm")]
    Admin {
        /// The block height to query at.
        ///
        /// Can also be the tags earliest, finalized, safe, latest, or pending.
        #[arg(long, short = 'B')]
        block: Option<BlockId>,

        /// The address from which the admin account will be fetched.
        #[arg(value_parser = NameOrAddress::from_str)]
        who: NameOrAddress,

        #[command(flatten)]
        rpc: RpcOpts,
    },

    /// Get the timestamp of a block.
    #[command(visible_alias = "a")]
    Age {
        /// The block height to query at.
        ///
        /// Can also be the tags earliest, finalized, safe, latest, or pending.
        block: Option<BlockId>,

        #[command(flatten)]
        rpc: RpcOpts,
    },

    /// Get the balance of an account in wei
    ///
    /// Examples:
    /// - cast balance vitalik.eth --ether
    /// - cast balance vitalik.eth --erc20 0x6B175474E89094C44Da98b954EedeAC495271d0F
    #[command(verbatim_doc_comment, visible_alias = "b")]
    Balance {
        /// The block height to query at.
        ///
        /// Can also be the tags earliest, finalized, safe, latest, or pending.
        #[arg(long, short = 'B')]
        block: Option<BlockId>,

        /// The account to query.
        #[arg(value_parser = NameOrAddress::from_str)]
        who: NameOrAddress,

        /// Format the balance in ether.
        #[arg(long, short)]
        ether: bool,

        #[command(flatten)]
        rpc: RpcOpts,

        /// erc20 address to query, with the method `balanceOf(address) return (uint256)`, alias
        /// with '--erc721'
        #[arg(long, alias = "erc721")]
        erc20: Option<Address>,

        #[command(flatten)]
        overrides: CallOverrideOpts,
    },

    /// Get the basefee of a block.
    #[command(visible_aliases = &["ba", "fee", "basefee"])]
    BaseFee {
        /// The block height to query at.
        ///
        /// Can also be the tags earliest, finalized, safe, latest, or pending.
        block: Option<BlockId>,

        #[command(flatten)]
        rpc: RpcOpts,
    },

    /// Get the runtime bytecode of a contract
    ///
    /// Examples:
    /// - cast code 0xC02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2
    /// - cast code 0xC02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2 --disassemble
    #[command(verbatim_doc_comment, visible_alias = "co")]
    Code {
        /// The block height to query at.
        ///
        /// Can also be the tags earliest, finalized, safe, latest, or pending.
        #[arg(long, short = 'B')]
        block: Option<BlockId>,

        /// The contract address.
        #[arg(value_parser = NameOrAddress::from_str)]
        who: NameOrAddress,

        /// Disassemble bytecodes.
        #[arg(long, short)]
        disassemble: bool,

        #[command(flatten)]
        rpc: RpcOpts,
    },

    /// Get the runtime bytecode size of a contract.
    #[command(visible_alias = "cs")]
    Codesize {
        /// The block height to query at.
        ///
        /// Can also be the tags earliest, finalized, safe, latest, or pending.
        #[arg(long, short = 'B')]
        block: Option<BlockId>,

        /// The contract address.
        #[arg(value_parser = NameOrAddress::from_str)]
        who: NameOrAddress,

        #[command(flatten)]
        rpc: RpcOpts,
    },

    /// Get the current gas price.
    #[command(visible_alias = "g")]
    GasPrice {
        #[command(flatten)]
        rpc: RpcOpts,
    },

    /// Perform an ENS lookup.
    #[command(visible_alias = "rn")]
    ResolveName {
        /// The name to lookup.
        who: Option<String>,

        /// Perform a reverse lookup to verify that the name is correct.
        #[arg(long)]
        verify: bool,

        #[command(flatten)]
        rpc: RpcOpts,
    },

    /// Perform an ENS reverse lookup.
    #[command(visible_alias = "la")]
    LookupAddress {
        /// The account to perform the lookup for.
        who: Option<Address>,

        /// Perform a normal lookup to verify that the address is correct.
        #[arg(long)]
        verify: bool,

        #[command(flatten)]
        rpc: RpcOpts,
    },

    /// Get the raw value of a contract's storage slot
    ///
    /// Examples:
    /// - cast storage 0xC02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2 0
    /// - cast storage $TOKEN --etherscan-api-key $KEY (decode the full storage layout)
    #[command(verbatim_doc_comment, visible_alias = "st")]
    Storage(StorageArgs),

    /// Generate a storage proof for a given storage slot.
    #[command(visible_alias = "pr")]
    Proof {
        /// The contract address.
        #[arg(value_parser = NameOrAddress::from_str)]
        address: NameOrAddress,

        /// The storage slot numbers (hex or decimal).
        #[arg(value_parser = parse_slot)]
        slots: Vec<B256>,

        /// The block height to query at.
        ///
        /// Can also be the tags earliest, finalized, safe, latest, or pending.
        #[arg(long, short = 'B')]
        block: Option<BlockId>,

        #[command(flatten)]
        rpc: RpcOpts,
    },

    /// Get the nonce for an account.
    #[command(visible_alias = "n")]
    Nonce {
        /// The block height to query at.
        ///
        /// Can also be the tags earliest, finalized, safe, latest, or pending.
        #[arg(long, short = 'B')]
        block: Option<BlockId>,

        /// The address to get the nonce for.
        #[arg(value_parser = NameOrAddress::from_str)]
        who: NameOrAddress,

        #[command(flatten)]
        rpc: RpcOpts,
    },

    /// Get the codehash for an account.
    #[command()]
    Codehash {
        /// The block height to query at.
        ///
        /// Can also be the tags earliest, finalized, safe, latest, or pending.
        #[arg(long, short = 'B')]
        block: Option<BlockId>,

        /// The address to get the codehash for.
        #[arg(value_parser = NameOrAddress::from_str)]
        who: NameOrAddress,

        /// The storage slot numbers (hex or decimal).
        #[arg(value_parser = parse_slot)]
        slots: Vec<B256>,

        #[command(flatten)]
        rpc: RpcOpts,
    },

    /// Get the storage root for an account.
    #[command(visible_alias = "sr")]
    StorageRoot {
        /// The block height to query at.
        ///
        /// Can also be the tags earliest, finalized, safe, latest, or pending.
        #[arg(long, short = 'B')]
        block: Option<BlockId>,

        /// The address to get the storage root for.
        #[arg(value_parser = NameOrAddress::from_str)]
        who: NameOrAddress,

        /// The storage slot numbers (hex or decimal).
        #[arg(value_parser = parse_slot)]
        slots: Vec<B256>,

        #[command(flatten)]
        rpc: RpcOpts,
    },

    /// Compute a Tempo TIP-20 channel reserve channel ID.
    #[command(name = "channel-id")]
    ChannelId {
        /// Channel payer address.
        #[arg(value_parser = NameOrAddress::from_str)]
        payer: NameOrAddress,

        /// Channel payee address.
        #[arg(value_parser = NameOrAddress::from_str)]
        payee: NameOrAddress,

        /// TIP-20 token address locked by the channel.
        #[arg(value_parser = NameOrAddress::from_str)]
        token: NameOrAddress,

        /// Channel salt, as passed to `open`. From T15, opening a channel requires the salt to be
        /// the voucher signer's configuration commitment when it has one (the authorized signer,
        /// or else the payer). For an existing channel, pass the salt it was opened with, even if
        /// the signer's configuration changed since (TIP-1166).
        salt: B256,

        /// Optional relayer allowed to submit settlements for the payee.
        #[arg(long, value_parser = NameOrAddress::from_str)]
        operator: Option<NameOrAddress>,

        /// Optional voucher signer. Defaults to the zero address, meaning the payer signs.
        #[arg(long, value_parser = NameOrAddress::from_str)]
        authorized_signer: Option<NameOrAddress>,

        /// Transaction-derived expiring nonce hash from ChannelOpened.
        #[arg(long, default_value_t = B256::ZERO)]
        expiring_nonce_hash: B256,

        /// Channel reserve precompile address.
        #[arg(long, value_parser = NameOrAddress::from_str)]
        reserve: Option<NameOrAddress>,

        /// The block height to query at.
        ///
        /// Can also be the tags earliest, finalized, safe, latest, or pending.
        #[arg(long, short = 'B')]
        block: Option<BlockId>,

        #[command(flatten)]
        rpc: RpcOpts,
    },

    /// Get the block number closest to the provided timestamp.
    #[command(visible_alias = "f")]
    FindBlock(FindBlockArgs),

    /// Perform a raw JSON-RPC request
    ///
    /// Examples:
    /// - cast rpc eth_blockNumber
    /// - cast rpc eth_getBlockByNumber 0x123 false
    /// - cast rpc eth_getBlockByNumber '["0x123", false]' --raw
    #[command(verbatim_doc_comment, visible_alias = "rp")]
    Rpc(RpcArgs),

    /// Extracts function selectors and arguments from bytecode
    #[command(visible_alias = "sel")]
    Selectors {
        /// The hex-encoded bytecode.
        bytecode: Option<String>,

        /// Resolve the function signatures for the extracted selectors using <https://4byte.sourcify.dev>
        #[arg(long, short)]
        resolve: bool,
    },
}

/// Miscellaneous subcommands.
#[derive(Subcommand)]
pub enum MiscSubcommand {
    /// Perform a left shifting operation
    #[command(name = "shl")]
    LeftShift {
        /// The value to shift.
        value: String,

        /// The number of bits to shift.
        bits: String,

        /// The input base.
        #[arg(long)]
        base_in: Option<String>,

        /// The output base.
        #[arg(long, default_value = "16")]
        base_out: String,
    },

    /// Perform a right shifting operation
    #[command(name = "shr")]
    RightShift {
        /// The value to shift.
        value: String,

        /// The number of bits to shift.
        bits: String,

        /// The input base,
        #[arg(long)]
        base_in: Option<String>,

        /// The output base,
        #[arg(long, default_value = "16")]
        base_out: String,
    },

    /// Get logs by signature or topic
    ///
    /// Event declarations decode matching logs in text output. Indexed parameters must be marked
    /// `indexed` in the declaration. JSON output remains raw.
    ///
    /// Examples:
    /// - cast logs "Transfer(address indexed from, address indexed to, uint256 value)"
    /// - cast logs --address $TOKEN --from-block 21000000 --to-block latest $TOPIC_0
    #[command(verbatim_doc_comment, visible_alias = "l")]
    Logs(LogsArgs),

    /// Fetch and decode events from a transaction receipt or log filter.
    ///
    /// Examples:
    /// - cast events $TX_HASH
    /// - cast events --tx-hash $TX_HASH
    /// - cast events --address $TOKEN --from-block 21000000 --to-block latest
    /// - cast events --address $TOKEN "Transfer(address indexed,address indexed,uint256)"
    ///
    /// A lone 32-byte positional value is treated as a transaction hash. Qualify a raw topic with
    /// an address, block range, additional topic, or query size.
    #[command(verbatim_doc_comment, visible_alias = "ev")]
    Events(EventsArgs),

    /// Generate event signatures from event string.
    #[command(visible_alias = "se")]
    SigEvent {
        /// The event string.
        event_string: Option<String>,
    },

    /// Hash arbitrary data using Keccak-256
    ///
    /// Examples:
    /// - cast keccak "hello world"
    /// - cast keccak 0xdeadbeef
    /// - echo -n "some data" | cast keccak (hash data from stdin)
    #[command(verbatim_doc_comment, visible_aliases = &["k", "keccak256"])]
    Keccak {
        /// The data to hash.
        data: Option<String>,
    },

    /// Hash a message according to EIP-191.
    #[command(visible_aliases = &["--hash-message", "hm"])]
    HashMessage {
        /// The message to hash.
        message: Option<String>,
    },

    /// Get the source code of a contract from a block explorer.
    #[command(visible_aliases = &["et", "src"])]
    Source {
        /// The contract's address.
        address: String,

        /// Whether to flatten the source code.
        #[arg(long, short)]
        flatten: bool,

        /// Write sources into this directory, or to this file with --flatten.
        /// Directory exports skip identical files and fail if an existing file differs.
        #[arg(short, value_hint = ValueHint::DirPath, alias = "path")]
        directory: Option<PathBuf>,

        /// Replace existing source files when exporting to a directory.
        #[arg(long, requires = "directory", conflicts_with = "flatten")]
        overwrite: bool,

        #[command(flatten)]
        etherscan: EtherscanOpts,

        /// Alternative explorer API URL to use that adheres to the Etherscan API. If not provided,
        /// defaults to Etherscan.
        #[arg(long, env = "EXPLORER_API_URL")]
        explorer_api_url: Option<String>,

        /// Alternative explorer browser URL.
        #[arg(long, env = "EXPLORER_URL")]
        explorer_url: Option<String>,
    },

    /// Wallet management utilities.
    #[command(visible_alias = "w")]
    Wallet {
        #[command(subcommand)]
        command: WalletSubcommands,
    },

    /// Create, propose, and sign Safe transactions.
    Safe {
        #[command(subcommand)]
        command: SafeSubcommand,
    },

    /// Generate a deterministic contract address using CREATE2.
    #[command(visible_alias = "c2")]
    Create2(Create2Args),

    /// Generate shell completions script.
    #[command(visible_alias = "com")]
    Completions {
        #[arg(value_enum)]
        shell: foundry_cli::clap::Shell,
    },

    /// Decodes a raw signed EIP 2718 typed transaction
    #[command(visible_aliases = &["dt", "decode-tx"])]
    DecodeTransaction {
        /// Encoded transaction
        tx: Option<String>,

        /// Override the network used to decode the transaction.
        ///
        /// By default, cast decodes with Foundry's transaction envelope, which recognizes
        /// standard Ethereum txs and Foundry-supported network-specific tx types such as Tempo.
        #[arg(long, short, num_args = 1, value_name = "NETWORK")]
        network: Option<NetworkVariant>,
    },

    /// Recovery an EIP-7702 authority from a Authorization JSON string.
    #[command(visible_aliases = &["decode-auth"])]
    RecoverAuthority { auth: String },

    /// Inspect the TxPool of a node.
    #[command(visible_alias = "tp")]
    TxPool {
        #[command(subcommand)]
        command: TxPoolSubcommands,
    },

    /// Estimates the data availability size of a given opstack block.
    #[cfg(any(feature = "base", feature = "optimism"))]
    #[command(name = "da-estimate")]
    DAEstimate(DAEstimateArgs),

    /// ERC20 token operations.
    #[command(visible_alias = "erc20")]
    Erc20Token {
        #[command(subcommand)]
        command: Erc20Subcommand,
    },

    /// ERC-4626 tokenized vault operations.
    #[command(name = "erc4626", visible_alias = "vault")]
    Erc4626 {
        #[command(subcommand)]
        command: Erc4626Subcommand,
    },

    /// ERC-721 non-fungible token operations.
    #[command(name = "erc721")]
    Erc721 {
        #[command(subcommand)]
        command: Erc721Subcommand,
    },

    /// ERC-1155 multi-token operations.
    #[command(name = "erc1155")]
    Erc1155 {
        #[command(subcommand)]
        command: Erc1155Subcommand,
    },

    /// ERC-4337 UserOperation hashing and decoding.
    #[command(name = "erc4337")]
    Erc4337 {
        #[command(subcommand)]
        command: Erc4337Subcommand,
    },

    /// Permit2 allowance operations.
    #[command(name = "permit2")]
    Permit2 {
        #[command(subcommand)]
        command: Permit2Subcommand,
    },

    /// Read a Chainlink AggregatorV3 price feed.
    ///
    /// Prints the price scaled by the feed's decimals, the round ID, updatedAt as a Unix
    /// timestamp, the age of the answer in seconds at the queried block, and the feed
    /// description, separated by tabs.
    ///
    /// Fails when the round is incomplete (updatedAt is 0) or the answer is older than
    /// --max-age. Warns on stderr when the answer is not positive, was carried over from an
    /// earlier round (answeredInRound < roundId, which current Chainlink feeds never report),
    /// or is dated after the queried block.
    ///
    /// Example:
    /// ```text
    /// cast price-feed 0x5f4eC3Df9cbd43714FE2740f5E3616155c5b8419 --max-age 3600 --rpc-url $RPC_URL
    /// ```
    #[command(verbatim_doc_comment)]
    PriceFeed(PriceFeedArgs),

    /// TIP-20 token operations (Tempo).
    #[command(visible_alias = "tip20")]
    Tip20Token {
        #[command(subcommand)]
        command: Tip20Subcommand,
    },

    /// Account-level receive policy operations (Tempo).
    #[command(name = "receive-policy")]
    ReceivePolicy {
        #[command(subcommand)]
        command: ReceivePolicySubcommand,
    },

    /// TIP-403 policy registry operations (Tempo).
    #[command(name = "tip403")]
    Tip403 {
        #[command(subcommand)]
        command: Tip403Subcommand,
    },

    /// T7 storage credits operations (Tempo).
    #[command(name = "storage-credits", visible_alias = "sc")]
    StorageCredits {
        #[command(subcommand)]
        command: StorageCreditsSubcommand,
    },

    /// Tempo keychain (access key) management.
    #[command(visible_alias = "kc")]
    Keychain {
        #[command(subcommand)]
        command: KeychainSubcommand,
    },

    /// Tempo key authorization RLP helpers.
    #[command(name = "key-authorization", visible_alias = "key-auth")]
    KeyAuthorization {
        #[command(subcommand)]
        command: KeyAuthorizationSubcommand,
    },

    /// Tempo wallet and zone operations.
    Tempo(TempoArgs),

    /// TIP-1022 virtual address registry operations (Tempo).
    #[command(visible_alias = "vaddr")]
    VirtualAddress {
        #[command(subcommand)]
        command: VaddrSubcommand,
    },

    #[command(name = "trace")]
    Trace(TraceArgs),
}

/// CLI arguments for `cast --to-base`.
#[derive(Debug, Parser)]
pub struct ToBaseArgs {
    /// The value to convert.
    #[arg(allow_hyphen_values = true)]
    pub value: Option<String>,

    /// The input base.
    #[arg(long, short = 'i')]
    pub base_in: Option<String>,
}

pub fn parse_slot(s: &str) -> Result<B256> {
    let slot = foundry_cli::utils::parse_uint::<U256>(s)
        .map_err(|e| eyre::eyre!("Could not parse slot number: {e}"))?;
    Ok(B256::from(slot))
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::CommandFactory;

    #[test]
    fn verify_cli() {
        Cast::command().debug_assert();
    }

    #[test]
    fn parse_proof_slot() {
        let args: Cast = Cast::parse_from([
            "foundry-cli",
            "proof",
            "0xC02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2",
            "0",
            "1",
            "0x0000000000000000000000000000000000000000000000000000000000000000",
            "0x1",
            "0x01",
        ]);
        match args.cmd {
            CastSubcommand::Query(QuerySubcommand::Proof { slots, .. }) => {
                assert_eq!(
                    slots,
                    vec![
                        B256::ZERO,
                        U256::ONE.into(),
                        B256::ZERO,
                        U256::ONE.into(),
                        U256::ONE.into()
                    ]
                );
            }
            _ => unreachable!(),
        };
    }

    #[test]
    fn parse_call_data() {
        let args: Cast = Cast::parse_from([
            "foundry-cli",
            "calldata",
            "f()",
            "5c9d55b78febcc2061715ba4f57ecf8ea2711f2c",
            "2",
        ]);
        match args.cmd {
            CastSubcommand::Abi(AbiSubcommand::CalldataEncode { args, .. }) => {
                assert_eq!(
                    args,
                    vec!["5c9d55b78febcc2061715ba4f57ecf8ea2711f2c".to_string(), "2".to_string()]
                )
            }
            _ => unreachable!(),
        };
    }

    #[test]
    fn parse_call_data_with_file() {
        let args: Cast = Cast::parse_from(["foundry-cli", "calldata", "f()", "--file", "test.txt"]);
        match args.cmd {
            CastSubcommand::Abi(AbiSubcommand::CalldataEncode { sig, file, args }) => {
                assert_eq!(sig, "f()".to_string());
                assert_eq!(file, Some(PathBuf::from("test.txt")));
                assert!(args.is_empty());
            }
            _ => unreachable!(),
        };
    }

    #[test]
    fn compute_address_salt_requires_init_code() {
        let hash = B256::ZERO.to_string();
        let parse = |code: &[&str]| {
            let args =
                ["foundry-cli", "compute-address", "0x0000000000000000000000000000000000000000"];
            Cast::try_parse_from(args.iter().chain(&["--salt", &hash]).chain(code))
        };
        let err = parse(&[]).err().unwrap();
        assert_eq!(err.kind(), clap::error::ErrorKind::MissingRequiredArgument);
        parse(&["--init-code", "0x00"]).unwrap();
        parse(&["--init-code-hash", &hash]).unwrap();
    }

    // <https://github.com/foundry-rs/book/issues/1019>
    #[test]
    fn parse_signature() {
        let args: Cast = Cast::parse_from([
            "foundry-cli",
            "sig",
            "__$_$__$$$$$__$$_$$$_$$__$$___$$(address,address,uint256)",
        ]);
        match args.cmd {
            CastSubcommand::Abi(AbiSubcommand::Sig { sig, .. }) => {
                let sig = sig.unwrap();
                assert_eq!(
                    sig,
                    "__$_$__$$$$$__$$_$$$_$$__$$___$$(address,address,uint256)".to_string()
                );

                let selector = foundry_common::abi::get_func(&sig).unwrap().selector();
                assert_eq!(selector.to_string(), "0x23b872dd");
            }
            _ => unreachable!(),
        };
    }
}
