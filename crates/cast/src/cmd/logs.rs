use super::MAX_CONCURRENT_RPC_REQUESTS;
use alloy_consensus::BlockHeader;
use alloy_dyn_abi::{EventExt, Specifier};
use alloy_ens::NameOrAddress;
use alloy_json_abi::Event;
use alloy_json_rpc::RpcError;
use alloy_network::{AnyNetwork, BlockResponse, Network};
use alloy_primitives::{Address, B256, TxHash};
use alloy_provider::Provider;
use alloy_rpc_types::{BlockId, BlockNumberOrTag, Filter, FilterBlockOption, Log, Topic};
use alloy_transport::TransportErrorKind;
use clap::Parser;
use eyre::Result;
use foundry_cli::{
    opts::RpcOpts,
    utils::{self, LoadConfig},
};
use foundry_common::{
    fmt::{UIfmt, format_token},
    shell,
};
use futures::{FutureExt, Stream, StreamExt, TryStreamExt, future::Either};
use std::{fmt::Write as _, str::FromStr};
use tokio::signal::ctrl_c;

/// CLI arguments for `cast logs`.
#[derive(Debug, Parser)]
pub struct LogsArgs {
    #[command(flatten)]
    query: LogQueryArgs,

    /// If the RPC type and endpoints supports `eth_subscribe` stream logs instead of printing and
    /// exiting. Will continue until interrupted or TO_BLOCK is reached.
    #[arg(long)]
    subscribe: bool,

    #[command(flatten)]
    rpc: RpcOpts,
}

/// Arguments shared by commands that query logs with `eth_getLogs`.
#[derive(Debug, Parser)]
pub struct LogQueryArgs {
    /// The block height to start query at.
    ///
    /// Can also be the tags earliest, finalized, safe, latest, or pending.
    #[arg(long)]
    from_block: Option<BlockId>,

    /// The block height to stop query at.
    ///
    /// Can also be the tags earliest, finalized, safe, latest, or pending.
    #[arg(long)]
    to_block: Option<BlockId>,

    /// The contract address to filter on.
    #[arg(long, value_parser = NameOrAddress::from_str)]
    address: Option<Vec<NameOrAddress>>,

    /// The signature of the event to filter logs by which will be converted to the first topic or
    /// a topic to filter on.
    #[arg(value_name = "SIG_OR_TOPIC")]
    sig_or_topic: Option<String>,

    /// If used with a signature, the indexed fields of the event to filter by. Otherwise, the
    /// remaining topics of the filter.
    #[arg(value_name = "TOPICS_OR_ARGS")]
    topics_or_args: Vec<String>,

    /// Split the query into chunks of this many blocks to work around provider range/result
    /// limits.
    ///
    /// When omitted, the range is queried in a single request. Pass a value (e.g. `10000`) to
    /// fetch the logs in `query-size`-block chunks instead.
    #[arg(long, value_name = "BLOCKS")]
    query_size: Option<u64>,
}

impl LogsArgs {
    pub async fn run(self) -> Result<()> {
        let Self { query, subscribe, rpc } = self;

        let config = rpc.load_config()?;
        let provider = utils::get_provider(&config)?;
        let (filter, query_size, event) = query.resolve_with_event(&provider).await?;

        if !subscribe {
            let logs = match query_size {
                Some(chunk_size) => get_logs_chunked(&provider, &filter, chunk_size).await?,
                None => provider.get_logs(&filter).await?,
            };
            sh_println!("{}", format_logs(logs, event.as_ref())?)?;
            return Ok(());
        }

        // JSON envelope intentionally unsupported for streaming: --subscribe emits NDJSON events
        // continuously; a terminal JsonEnvelope is pointless.
        // FIXME: this is a hotfix for <https://github.com/foundry-rs/foundry/issues/7682>
        //  currently the alloy `eth_subscribe` impl does not work with all transports, so we use
        // the builtin transport here for now
        let url = config.get_rpc_url_or_localhost_http()?;
        let provider = alloy_provider::ProviderBuilder::<_, _, AnyNetwork>::default()
            .connect(url.as_ref())
            .await?;
        let subscription = provider.subscribe_logs(&filter).await?.into_stream();

        // Subscribe to blocks when a `to_block` is set so the stream ends once it is passed.
        let blocks = match filter.get_to_block() {
            Some(_) => Some(provider.subscribe_blocks().await?.into_stream()),
            None => None,
        };

        // Break on the cancel signal so the JSON array is still closed.
        stream_logs(&mut std::io::stdout(), subscription, blocks, &filter, event.as_ref(), ctrl_c())
            .await
    }
}

/// Writes logs in the filter's block range until the stream ends, a block passes the upper bound,
/// or `cancel` resolves.
async fn stream_logs<H: BlockHeader>(
    output: &mut impl std::io::Write,
    mut logs: impl Stream<Item = Log> + Unpin,
    mut blocks: Option<impl Stream<Item = H> + Unpin>,
    filter: &Filter,
    event: Option<&Event>,
    cancel: impl Future,
) -> Result<()> {
    let from_block = filter.get_from_block();
    let to_block = filter.get_to_block();
    let format_json = shell::is_json();
    if format_json {
        write!(output, "[")?;
    }

    let mut cancel = std::pin::pin!(cancel);
    let mut first = true;
    let mut warned_decode_failure = false;
    loop {
        tokio::select! {
            block = match &mut blocks {
                Some(bs) => Either::Left(bs.next().fuse()),
                None => Either::Right(futures::future::pending()),
            } => match (block, to_block) {
                (Some(block), Some(to_block)) if block.number() > to_block => break,
                (Some(_), _) => {}
                // An ended stream yields at once, so polling it again would spin.
                (None, _) => blocks = None,
            },
            log = logs.next() => {
                let Some(log) = log else { break };
                // Providers can ignore the subscription's block range and deliver logs before heads.
                if let Some(block) = log.block_number {
                    if to_block.is_some_and(|end| block > end) {
                        break;
                    }
                    if from_block.is_some_and(|start| block < start) {
                        continue;
                    }
                }
                if format_json {
                    if !first {
                        write!(output, ",")?;
                    }
                    first = false;
                    write!(output, "{}", serde_json::to_string(&log).unwrap())?;
                } else {
                    let (formatted, decode_failed) = format_log(&log, event);
                    if decode_failed && !warned_decode_failure {
                        warned_decode_failure = true;
                        sh_warn!(
                            "failed to decode a log with the provided event signature; \
                             make sure its indexed parameters match the log topics"
                        )?;
                    }
                    writeln!(output, "{formatted}")?;
                }
            },
            _ = &mut cancel => break,
            else => break,
        }
    }

    if format_json {
        write!(output, "]")?;
    }
    Ok(())
}

impl LogQueryArgs {
    /// Takes a lone positional transaction hash, if present.
    pub(super) fn take_transaction_hash(&mut self) -> Option<TxHash> {
        if self.from_block.is_none()
            && self.to_block.is_none()
            && self.address.is_none()
            && self.topics_or_args.is_empty()
            && self.query_size.is_none()
            && let Some(tx_hash) = self.sig_or_topic.as_deref().and_then(|value| value.parse().ok())
        {
            self.sig_or_topic = None;
            return Some(tx_hash);
        }
        None
    }

    /// Resolves names and block tags and builds the RPC filter.
    pub async fn resolve<P: Provider<N>, N: Network>(
        self,
        provider: &P,
    ) -> Result<(Filter, Option<u64>)> {
        let (filter, query_size, _) = self.resolve_with_event(provider).await?;
        Ok((filter, query_size))
    }

    async fn resolve_with_event<P: Provider<N>, N: Network>(
        self,
        provider: &P,
    ) -> Result<(Filter, Option<u64>, Option<Event>)> {
        let Self { from_block, to_block, address, sig_or_topic, topics_or_args, query_size } = self;

        let addresses = match address {
            Some(addresses) => Some(
                futures::future::try_join_all(
                    addresses.iter().map(|address| address.resolve(provider)),
                )
                .await?,
            ),
            None => None,
        };

        let from_block =
            convert_block_number(&provider, from_block.unwrap_or_else(BlockId::earliest)).await?;
        let to_block =
            convert_block_number(&provider, to_block.unwrap_or_else(BlockId::latest)).await?;
        let (filter, event) = build_filter(
            Some(from_block),
            Some(to_block),
            addresses,
            sig_or_topic,
            topics_or_args,
        )?;

        Ok((filter, query_size, event))
    }
}

/// Builds a Filter by first trying to parse the `sig_or_topic` as an event signature. If
/// successful, `topics_or_args` is parsed as indexed inputs and converted to topics. Otherwise,
/// `sig_or_topic` is prepended to `topics_or_args` and used as raw topics.
fn build_filter(
    from_block: Option<BlockNumberOrTag>,
    to_block: Option<BlockNumberOrTag>,
    address: Option<Vec<Address>>,
    sig_or_topic: Option<String>,
    topics_or_args: Vec<String>,
) -> Result<(Filter, Option<Event>)> {
    let (topics, event) = match sig_or_topic {
        Some(sig_or_topic) => match foundry_common::abi::get_event(&sig_or_topic) {
            Ok(parsed) => {
                let topics = event_topics(&parsed, &topics_or_args)?;
                (topics, Some(parsed))
            }
            Err(_) => (raw_topics([vec![sig_or_topic], topics_or_args].concat())?, None),
        },
        None => (Default::default(), None),
    };

    let mut filter = Filter {
        block_option: FilterBlockOption::Range { from_block, to_block },
        topics,
        ..Default::default()
    };
    if let Some(address) = address {
        filter = filter.address(address);
    }
    Ok((filter, event))
}

/// Encodes `args` as the indexed topics of `event`; empty arguments match any value. Anonymous
/// events have no selector topic, so their indexed inputs start at the first topic.
fn event_topics(event: &Event, args: &[String]) -> Result<[Topic; 4]> {
    let mut topics = if event.anonymous { vec![] } else { vec![Topic::from(event.selector())] };
    let indexed = event.inputs.iter().filter(|input| input.indexed);
    let indexed_count = indexed.clone().count();
    eyre::ensure!(
        topics.len() + indexed_count <= 4,
        "event `{}` has too many indexed inputs: a log has at most 4 topics",
        event.name
    );
    // `zip` stops at the shorter side, so arguments past the last indexed input would be dropped
    // without a word and the query would match more logs than the user asked for.
    eyre::ensure!(
        args.len() <= indexed_count,
        "event `{}` has {indexed_count} indexed parameters, but {} filter arguments were provided",
        event.name,
        args.len()
    );
    for (input, arg) in indexed.zip(args) {
        let kind = input.resolve()?;
        topics.push(if arg.is_empty() {
            Topic::default()
        } else {
            Topic::from(kind.coerce_str(arg)?.encode_topic())
        });
    }
    topics.resize(4, Topic::default());
    Ok(topics.try_into().unwrap())
}

/// Parses raw topic hashes; empty topics match any value.
fn raw_topics(topics: Vec<String>) -> Result<[Topic; 4]> {
    // `resize` truncates, so topics past the fourth would be dropped without a word and the
    // query would match more logs than the user asked for.
    eyre::ensure!(
        topics.len() <= 4,
        "a log filter supports at most 4 topics, but {} were provided",
        topics.len()
    );
    let mut topics = topics
        .into_iter()
        .map(|topic| {
            Ok(if topic.is_empty() {
                Topic::default()
            } else {
                Topic::from(B256::from_str(&topic)?)
            })
        })
        .collect::<Result<Vec<_>>>()?;
    topics.resize(4, Topic::default());
    Ok(topics.try_into().unwrap())
}

/// Fetches logs for the inclusive `[from, to]` range, recursively bisecting on failure.
fn get_logs_bisecting<'a, P: Provider<N>, N: Network>(
    provider: &'a P,
    filter: &'a Filter,
    from: u64,
    to: u64,
) -> futures::future::BoxFuture<'a, Result<Vec<Log>>> {
    Box::pin(async move {
        let range_filter = filter.clone().from_block(from).to_block(to);
        match provider.get_logs(&range_filter).await {
            Ok(logs) => Ok(logs),
            Err(e) => {
                // Only bisect range-limit errors with room left to split; surface anything
                // else immediately.
                if from >= to || !is_range_limit_error(&e) {
                    return Err(e.into());
                }

                // Bisect sequentially: this path is only reached after a provider failure, so
                // fanning out concurrently here would risk amplifying rate-limit errors and
                // would defeat the top-level concurrency cap.
                let mid = from + (to - from) / 2;
                let mut left = get_logs_bisecting(provider, filter, from, mid).await?;
                let right = get_logs_bisecting(provider, filter, mid + 1, to).await?;
                left.extend(right);
                Ok(left)
            }
        }
    })
}

/// Retrieves logs for the inclusive `[from, to]` range using concurrent chunked requests.
async fn get_logs_chunked_concurrent<P: Provider<N>, N: Network>(
    provider: &P,
    filter: &Filter,
    from: u64,
    to: u64,
    chunk_size: u64,
) -> Result<Vec<Log>> {
    let chunk_ranges = (from..=to)
        .step_by(chunk_size as usize)
        .map(|start| (start, start.saturating_add(chunk_size - 1).min(to)));

    // `buffered` preserves input order, so results stay ordered by block. `try_concat` stops
    // early and surfaces the error if any chunk ultimately fails.
    futures::stream::iter(chunk_ranges)
        .map(|(start, end)| get_logs_bisecting(provider, filter, start, end))
        .buffered(MAX_CONCURRENT_RPC_REQUESTS)
        .try_concat()
        .await
}

/// Resolves a [`BlockNumberOrTag`] to a concrete block number, querying the provider for tags.
async fn resolve_block_tag<P: Provider<N>, N: Network>(
    provider: &P,
    tag: BlockNumberOrTag,
) -> Result<u64> {
    match tag {
        BlockNumberOrTag::Number(number) => Ok(number),
        BlockNumberOrTag::Earliest => Ok(0),
        tag => {
            let block = provider
                .get_block(BlockId::Number(tag))
                .await?
                .ok_or_else(|| eyre::eyre!("could not resolve block tag `{tag}`"))?;
            Ok(block.header().number())
        }
    }
}

/// Resolves the filter's block range to concrete block numbers.
///
/// Returns `None` when the filter does not target a block-number range (e.g. it filters by
/// block hash), in which case chunking is not possible. Tags such as `latest` and `earliest`
/// are resolved against the provider so that the common case (`--to-block` defaulting to
/// `latest`) can still be chunked.
async fn resolve_block_range<P: Provider<N>, N: Network>(
    provider: &P,
    filter: &Filter,
) -> Result<Option<(u64, u64)>> {
    let FilterBlockOption::Range { from_block, to_block } = &filter.block_option else {
        return Ok(None);
    };

    let from_tag = from_block.unwrap_or(BlockNumberOrTag::Earliest);
    let to_tag = to_block.unwrap_or(BlockNumberOrTag::Latest);

    // `pending` is not a concrete canonical range boundary; don't chunk it, so the single
    // request preserves the provider's native `pending` semantics.
    if from_tag.is_pending() || to_tag.is_pending() {
        return Ok(None);
    }

    let from = resolve_block_tag(provider, from_tag).await?;
    // Resolve identical tags only once so a moving head (e.g. `latest`..`latest`) can't yield
    // an inconsistent range.
    let to = if from_tag == to_tag { from } else { resolve_block_tag(provider, to_tag).await? };
    Ok(Some((from, to)))
}

/// Retrieves logs, splitting the request into fixed-size block chunks when needed.
pub(super) async fn get_logs_chunked<P: Provider<N>, N: Network>(
    provider: &P,
    filter: &Filter,
    chunk_size: u64,
) -> Result<Vec<Log>> {
    let Some((from, to)) = resolve_block_range(provider, filter).await? else {
        return provider.get_logs(filter).await.map_err(Into::into);
    };
    // Inverted range yields no logs; warn instead of returning empty silently.
    if from > to {
        sh_warn!(
            "requested block range is inverted (from-block {from} > to-block {to}); no logs to return"
        )?;
        return Ok(vec![]);
    }
    // A zero chunk size disables chunking.
    if chunk_size == 0 {
        return provider.get_logs(filter).await.map_err(Into::into);
    }
    if to - from < chunk_size {
        return get_logs_bisecting(provider, filter, from, to).await;
    }

    get_logs_chunked_concurrent(provider, filter, from, to, chunk_size).await
}

async fn convert_block_number<P: Provider<N>, N: Network>(
    provider: &P,
    block: BlockId,
) -> Result<BlockNumberOrTag> {
    match block {
        BlockId::Number(number) => Ok(number),
        BlockId::Hash(hash) => {
            let block = provider
                .get_block_by_hash(hash.block_hash)
                .await?
                .ok_or_else(|| eyre::eyre!("block {} not found", hash.block_hash))?;
            Ok(block.header().number().into())
        }
    }
}

fn format_logs(logs: Vec<Log>, event: Option<&Event>) -> Result<String> {
    if shell::is_json() {
        Ok(serde_json::to_string(&logs)?)
    } else {
        let total = logs.len();
        let mut failed = 0;
        let formatted = logs
            .iter()
            .map(|log| {
                let (text, decode_failed) = format_log(log, event);
                failed += usize::from(decode_failed);
                text
            })
            .collect::<Vec<_>>()
            .join("\n");
        if failed > 0 {
            sh_warn!(
                "failed to decode {failed} of {total} logs with the provided event signature; \
                 make sure its indexed parameters match the log topics"
            )?;
        }
        Ok(formatted)
    }
}

fn format_log(log: &Log, event: Option<&Event>) -> (String, bool) {
    let mut pretty = log.pretty();
    let mut decode_failed = false;
    if let Some(event) = event {
        match format_log_params(event, log) {
            Some(decoded) => pretty.push_str(&decoded),
            None => decode_failed = true,
        }
    }
    (pretty.replacen('\n', "- ", 1).replace('\n', "\n  "), decode_failed)
}

/// Formats decoded event parameters in declaration order.
fn format_log_params(event: &Event, log: &Log) -> Option<String> {
    let decoded = event.decode_log(log.data()).ok()?;
    let mut indexed = decoded.indexed.iter();
    let mut body = decoded.body.iter();
    let mut result = String::from("\ndecoded:");
    for (i, input) in event.inputs.iter().enumerate() {
        let value = if input.indexed { indexed.next() } else { body.next() }?;
        let name = if input.name.is_empty() { format!("param{i}") } else { input.name.clone() };
        write!(result, "\n\t{name}: {}", format_token(value)).ok()?;
    }
    Some(result)
}

/// Returns `true` if `err` is a provider range/result-size limit that retrying over a smaller
/// range can fix. Network, auth, rate-limit, and malformed-response errors return `false`.
fn is_range_limit_error(err: &RpcError<TransportErrorKind>) -> bool {
    // Only HTTP 413 (payload too large) is fixable by a smaller range; other transport errors
    // (network, auth 401/403, rate-limit 429) are not.
    if let RpcError::Transport(kind) = err {
        return kind.as_http_error().is_some_and(|http| http.status == 413);
    }

    // Range/result-size limits are reported as JSON-RPC server error responses; every other
    // variant falls through to `false`.
    let RpcError::ErrorResp(payload) = err else { return false };
    let message = payload.message.to_ascii_lowercase();

    // Phrases providers use for range/result-size limits, kept specific so rate-limit/quota
    // wording (e.g. "no more than 10 requests per second") doesn't match.
    const RANGE_LIMIT_HINTS: &[&str] = &[
        "block range",
        "blocks range",
        "range is too",
        "range too",
        "returned more than",
        "response size",
        "result set",
        "too many results",
        "too many blocks",
        "maximum block range",
        "max block range",
    ];
    RANGE_LIMIT_HINTS.iter().any(|hint| message.contains(hint))
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy_dyn_abi::DynSolValue;
    use alloy_primitives::{Log as PrimitiveLog, U256, keccak256};

    fn rpc_log(topics: Vec<B256>, data: Vec<u8>) -> Log {
        Log {
            inner: PrimitiveLog::new_unchecked(Address::ZERO, topics, data.into()),
            ..Default::default()
        }
    }

    #[test]
    fn format_log_params_respects_signature_indexed_flags() {
        let event = Event::parse("event Ev(bytes32 indexed a, address b)").unwrap();
        let a = B256::repeat_byte(0x11);
        let b = Address::repeat_byte(0x22);
        let log = rpc_log(vec![event.selector(), a], DynSolValue::Address(b).abi_encode());

        let params = format_log_params(&event, &log).unwrap();
        assert_eq!(params, format!("\ndecoded:\n\ta: {a}\n\tb: {b}"));
    }

    #[test]
    fn format_log_params_requires_explicit_indexed_flags() {
        let event = Event::parse("event Ev(uint256 id, address owner)").unwrap();
        let owner = Address::repeat_byte(0x22);
        let log = rpc_log(
            vec![event.selector(), B256::with_last_byte(7)],
            DynSolValue::Address(owner).abi_encode(),
        );

        assert_eq!(format_log_params(&event, &log), None);
    }

    #[test]
    fn format_log_params_preserves_declaration_order() {
        let event =
            Event::parse("event Ev(uint256 a, bytes32 indexed b, address c, bytes32 indexed d)")
                .unwrap();
        let b = B256::repeat_byte(0x11);
        let c = Address::repeat_byte(0x22);
        let d = B256::repeat_byte(0x33);
        let data = DynSolValue::Tuple(vec![
            DynSolValue::Uint(U256::from(7), 256),
            DynSolValue::Address(c),
        ])
        .abi_encode_params();
        let log = rpc_log(vec![event.selector(), b, d], data);

        let params = format_log_params(&event, &log).unwrap();
        assert_eq!(params, format!("\ndecoded:\n\ta: 7\n\tb: {b}\n\tc: {c}\n\td: {d}"));
    }

    #[test]
    fn format_log_params_decodes_anonymous_event() {
        let event = Event::parse("event Ev(bytes32 indexed key, uint256 value) anonymous").unwrap();
        let key = B256::repeat_byte(0x44);
        let log = rpc_log(vec![key], DynSolValue::Uint(U256::from(9), 256).abi_encode());

        let params = format_log_params(&event, &log).unwrap();
        assert_eq!(params, format!("\ndecoded:\n\tkey: {key}\n\tvalue: 9"));
    }

    #[test]
    fn format_log_params_displays_dynamic_indexed_hash() {
        let event = Event::parse("event Ev(string indexed key, uint256 value)").unwrap();
        let key = keccak256("hello");
        let log = rpc_log(
            vec![event.selector(), key],
            DynSolValue::Uint(U256::from(9), 256).abi_encode(),
        );

        let params = format_log_params(&event, &log).unwrap();
        assert_eq!(params, format!("\ndecoded:\n\tkey: {key}\n\tvalue: 9"));
    }

    #[test]
    fn format_log_params_mismatching_log() {
        let event = Event::parse("event Ev(uint256 indexed a, uint256 b)").unwrap();
        let log = rpc_log(vec![event.selector()], DynSolValue::Uint(U256::ONE, 256).abi_encode());
        assert_eq!(format_log_params(&event, &log), None);
    }

    const ADDRESS: &str = "0x4D1A2e2bB4F88F0250f26Ffff098B0b30B26BF38";
    const OTHER_ADDRESS: &str = "0x000000000000000000000000000000000000dead";
    const TRANSFER_SIG: &str = "Transfer(address indexed,address indexed,uint256)";
    const TRANSFER_TOPIC: &str =
        "0xddf252ad1be2c89b69c2b068fc378daa952ba7f163c4a11628f55a4df523b3ef";

    fn filter(sig_or_topic: &str, args: &[&str]) -> Result<Filter> {
        build_filter(
            None,
            None,
            None,
            Some(sig_or_topic.to_string()),
            args.iter().map(|s| s.to_string()).collect(),
        )
        .map(|(filter, _)| filter)
    }

    fn topics(topics: [Topic; 4]) -> Filter {
        Filter { topics, ..Default::default() }
    }

    #[test]
    fn builds_filters() {
        let transfer_topic = B256::from_str(TRANSFER_TOPIC).unwrap();
        let addr: Address = ADDRESS.parse().unwrap();
        let other_addr: Address = OTHER_ADDRESS.parse().unwrap();
        let addr_topic = Topic::from(addr);
        let any = Topic::default;

        let from_block = Some(BlockNumberOrTag::from(1337));
        let to_block = Some(BlockNumberOrTag::Latest);
        let (basic, _) =
            build_filter(from_block, to_block, Some(vec![addr]), None, vec![]).unwrap();
        assert_eq!(
            basic,
            Filter {
                block_option: FilterBlockOption::Range { from_block, to_block },
                address: addr.into(),
                topics: Default::default(),
            }
        );

        let cases: [(&str, &[&str], [Topic; 4]); 10] = [
            (TRANSFER_SIG, &[], [transfer_topic.into(), any(), any(), any()]),
            (TRANSFER_SIG, &[ADDRESS], [transfer_topic.into(), addr_topic.clone(), any(), any()]),
            (TRANSFER_SIG, &["", ADDRESS], [transfer_topic.into(), any(), addr_topic, any()]),
            (
                TRANSFER_TOPIC,
                &[TRANSFER_TOPIC],
                [transfer_topic.into(), transfer_topic.into(), any(), any()],
            ),
            (
                TRANSFER_TOPIC,
                &["", TRANSFER_TOPIC],
                [transfer_topic.into(), any(), transfer_topic.into(), any()],
            ),
            (
                "event Owned(uint256 value, address indexed owner)",
                &[ADDRESS],
                [
                    Event::parse("event Owned(uint256 value, address indexed owner)")
                        .unwrap()
                        .selector()
                        .into(),
                    addr.into(),
                    any(),
                    any(),
                ],
            ),
            (
                "event Message(string indexed value)",
                &["hello"],
                [
                    Event::parse("event Message(string indexed value)").unwrap().selector().into(),
                    keccak256("hello").into(),
                    any(),
                    any(),
                ],
            ),
            (
                "Swap(address indexed from, address indexed to, uint256 value)",
                &[],
                [
                    Event::parse(
                        "event Swap(address indexed from, address indexed to, uint256 value)",
                    )
                    .unwrap()
                    .selector()
                    .into(),
                    any(),
                    any(),
                    any(),
                ],
            ),
            (
                "event Anon(address indexed a, uint256 indexed b, uint256 c, address indexed d) anonymous",
                &[ADDRESS, "7", ""],
                [addr.into(), B256::with_last_byte(7).into(), any(), any()],
            ),
            (
                "event Anon(address indexed a, uint256 indexed b, uint256 indexed c, address indexed d) anonymous",
                &[ADDRESS, "7", "", OTHER_ADDRESS],
                [addr.into(), B256::with_last_byte(7).into(), any(), other_addr.into()],
            ),
        ];
        for (sig_or_topic, args, expected) in cases {
            assert_eq!(filter(sig_or_topic, args).unwrap(), topics(expected), "{sig_or_topic}");
        }

        let too_many = filter(
            "event Wide(address indexed a, uint256 indexed b, uint256 indexed c, uint256 indexed d)",
            &[],
        )
        .unwrap_err();
        assert!(too_many.to_string().contains("too many indexed inputs"), "{too_many}");

        let (multiple, _) = build_filter(
            None,
            None,
            Some(vec![Address::ZERO, addr]),
            Some(TRANSFER_TOPIC.to_string()),
            vec![],
        )
        .unwrap();
        assert_eq!(
            multiple,
            Filter {
                address: vec![Address::ZERO, addr].into(),
                topics: [transfer_topic.into(), any(), any(), any()],
                ..Default::default()
            }
        );
    }

    #[test]
    fn rejects_excess_event_filter_arguments() {
        // `Transfer` only indexes `from` and `to`; a third argument cannot be expressed as a topic
        // and would otherwise be dropped without a word, running the query with fewer conditions
        // than the user asked for.
        let err = filter(TRANSFER_SIG, &[ADDRESS, OTHER_ADDRESS, "1234"]).unwrap_err();
        assert!(err.to_string().contains("2 indexed parameters, but 3 filter arguments"), "{err}");
    }

    #[test]
    fn rejects_more_than_four_raw_topics() {
        // A log carries at most 4 topics; the fifth one would otherwise be truncated.
        let err = filter(
            TRANSFER_TOPIC,
            &[TRANSFER_TOPIC, TRANSFER_TOPIC, TRANSFER_TOPIC, TRANSFER_TOPIC],
        )
        .unwrap_err();
        assert!(err.to_string().contains("at most 4 topics"), "{err}");
    }

    #[test]
    fn rejects_invalid_arguments_and_topics() {
        let cases = [
            (TRANSFER_SIG, &["1234"][..], "parser error:\n1234\n^\ninvalid string length"),
            ("asdasdasd", &[], "odd number of digits"),
            (ADDRESS, &[], "invalid string length"),
            (TRANSFER_TOPIC, &["1234"], "invalid string length"),
        ];
        for (sig_or_topic, args, expected) in cases {
            let err = filter(sig_or_topic, args).unwrap_err().to_string().to_lowercase();
            assert_eq!(err, expected, "{sig_or_topic}");
        }
    }
}

#[cfg(test)]
mod logs_bisecting {
    use super::*;
    use alloy_json_rpc::{RequestPacket, ResponsePacket, SerializedRequest};
    use alloy_provider::ProviderBuilder;
    use alloy_rpc_client::RpcClient;
    use alloy_transport::{
        TransportError, TransportFut,
        mock::{Asserter, MockTransport},
    };
    use std::{
        sync::{Arc, Mutex},
        task::{Context, Poll},
    };
    use tower::Service;

    fn log_at(block: u64) -> Log {
        Log { block_number: Some(block), ..Default::default() }
    }

    /// Streams `logs` with `filter` while the block subscription stays silent.
    async fn streamed(logs: Vec<Log>, filter: Filter) -> String {
        let mut output = Vec::new();
        let blocks = futures::stream::pending::<alloy_rpc_types::Header>();
        stream_logs(
            &mut output,
            futures::stream::iter(logs),
            Some(blocks),
            &filter,
            None,
            futures::future::pending::<()>(),
        )
        .await
        .unwrap();
        String::from_utf8(output).unwrap()
    }

    // An ended block subscription must not be polled again, or the loop spins until the next log.
    #[tokio::test]
    async fn ended_block_subscription_is_not_polled_again() {
        let polls = Arc::new(Mutex::new(0usize));
        let blocks = futures::stream::poll_fn({
            let polls = polls.clone();
            move |_| {
                let mut polls = polls.lock().unwrap();
                *polls += 1;
                assert!(*polls < 1000, "the ended block subscription keeps being polled");
                Poll::<Option<alloy_rpc_types::Header>>::Ready(None)
            }
        });
        let logs = futures::stream::once(async {
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            log_at(1)
        });
        let mut output = Vec::new();
        stream_logs(
            &mut output,
            logs.boxed(),
            Some(blocks),
            &Filter::new().to_block(1),
            None,
            futures::future::pending::<()>(),
        )
        .await
        .unwrap();
        assert_eq!(String::from_utf8(output).unwrap(), format_log(&log_at(1), None).0 + "\n");
        assert_eq!(*polls.lock().unwrap(), 1);
    }

    #[tokio::test]
    async fn subscription_skips_logs_before_from_block() {
        let filter = Filter::new().from_block(5);
        let expected = [5, 6].map(|block| format_log(&log_at(block), None).0 + "\n").concat();
        assert_eq!(streamed(vec![log_at(4), log_at(5), log_at(6)], filter).await, expected);
    }

    // Log subscriptions ignore the filter's block range, so a log can arrive before the block that
    // passes `to_block` does.
    #[tokio::test]
    async fn subscription_stops_at_first_log_past_to_block() {
        let expected = [5, 6].map(|block| format_log(&log_at(block), None).0 + "\n").concat();
        assert_eq!(
            streamed(vec![log_at(5), log_at(6), log_at(7), log_at(6)], Filter::new().to_block(6))
                .await,
            expected
        );
    }

    /// Mock transport that records the `eth_getLogs` `[fromBlock, toBlock]` ranges it is asked for
    /// while delegating the actual responses to a FIFO [`Asserter`].
    #[derive(Clone)]
    struct RecordingTransport {
        inner: MockTransport,
        ranges: Arc<Mutex<Vec<(String, String)>>>,
    }

    impl RecordingTransport {
        fn new(asserter: Asserter) -> Self {
            Self { inner: MockTransport::new(asserter), ranges: Arc::new(Mutex::new(Vec::new())) }
        }

        fn record(&self, req: &SerializedRequest) {
            if req.method() != "eth_getLogs" {
                return;
            }
            let Some(params) = req.params() else { return };
            let Ok(value) = serde_json::from_str::<serde_json::Value>(params.get()) else { return };
            let Some(filter) = value.get(0) else { return };
            let field =
                |name| filter.get(name).and_then(|v| v.as_str()).unwrap_or_default().to_string();
            self.ranges.lock().unwrap().push((field("fromBlock"), field("toBlock")));
        }
    }

    impl Service<RequestPacket> for RecordingTransport {
        type Response = ResponsePacket;
        type Error = TransportError;
        type Future = TransportFut<'static>;

        fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
            self.inner.poll_ready(cx)
        }

        fn call(&mut self, req: RequestPacket) -> Self::Future {
            match &req {
                RequestPacket::Single(req) => self.record(req),
                RequestPacket::Batch(reqs) => reqs.iter().for_each(|req| self.record(req)),
            }
            self.inner.call(req)
        }
    }

    // A range-limit failure splits depth-first into [0,1]/[2,3] and aggregates in range order.
    #[tokio::test]
    async fn bisects_single_chunk_and_aggregates_in_order() {
        let asserter = Asserter::new();
        asserter.push_failure_msg("query returned more than 10000 results");
        asserter.push_success(&vec![log_at(0)]);
        asserter.push_success(&vec![log_at(2)]);

        let transport = RecordingTransport::new(asserter);
        let ranges = transport.ranges.clone();
        let provider = ProviderBuilder::<_, _, AnyNetwork>::default()
            .connect_client(RpcClient::new(transport, true));

        let filter = Filter::new().from_block(0).to_block(3);
        let logs = get_logs_chunked(&provider, &filter, 4).await.unwrap();
        let blocks: Vec<_> = logs.iter().map(|l| l.block_number).collect();
        assert_eq!(blocks, vec![Some(0), Some(2)]);

        // The original range fails, then bisection requests exactly the two halves in order.
        let ranges = ranges.lock().unwrap();
        assert_eq!(
            *ranges,
            vec![
                ("0x0".to_string(), "0x3".to_string()),
                ("0x0".to_string(), "0x1".to_string()),
                ("0x2".to_string(), "0x3".to_string()),
            ]
        );
    }

    // A single-block failure can't be split, so the error is surfaced.
    #[tokio::test]
    async fn surfaces_single_block_failure() {
        let asserter = Asserter::new();
        asserter.push_failure_msg("query returned more than 10000 results");

        let provider =
            ProviderBuilder::<_, _, AnyNetwork>::default().connect_mocked_client(asserter);

        let err = get_logs_bisecting(&provider, &Filter::new(), 5, 5).await.unwrap_err();
        assert!(err.to_string().contains("more than 10000 results"), "got: {err}");
    }

    // A non-range error fails after one request instead of bisecting.
    #[tokio::test]
    async fn does_not_bisect_non_range_errors() {
        let asserter = Asserter::new();
        asserter.push_failure_msg("unauthorized: invalid api key");

        let provider =
            ProviderBuilder::<_, _, AnyNetwork>::default().connect_mocked_client(asserter);

        let err = get_logs_bisecting(&provider, &Filter::new(), 0, 3).await.unwrap_err();
        assert!(err.to_string().contains("unauthorized"), "got: {err}");
    }
}
