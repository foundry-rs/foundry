//! `cast tempo session`: list and cooperatively close the MPP session channels that paid RPC
//! endpoints opened.

use alloy_primitives::{Address, B256, utils::format_units};
use alloy_provider::{Provider, RootProvider};
use clap::{Parser, Subcommand};
use eyre::{Result, WrapErr, bail, eyre};
use foundry_cli::json::{
    JsonError, JsonMessage, print_json_success, print_json_success_with_warnings,
};
use foundry_common::{
    sh_err, sh_println, sh_status, sh_warn, shell, tempo::tempo_accounts_store_path,
};
use mpp::{
    client::{
        TempoAccountsProvider, TempoNetwork,
        tempo::session::{
            TempoSessionProvider,
            recovery::read_on_chain_channel_state,
            store::{ChannelStore, SqliteChannelStore, SqliteChannelStoreOptions},
        },
    },
    protocol::core::{
        PaymentChallenge, PaymentCredential, format_authorization, parse_payable_challenges,
        parse_receipt,
    },
    tempo_alloy::accounts::{TempoAccountsError, TempoAccountsWallet},
};
use reqwest::{StatusCode, Url};
use rusqlite::{Connection, OpenFlags};
use serde::{Serialize, Serializer};
use std::{
    fmt::Display,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

/// Decimals of TIP-20 tokens, which session channels hold.
const TIP20_DECIMALS: u8 = 6;

/// How long a close request may take, as mpp allows session management requests.
const CLOSE_REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

/// The unpaid request that asks the server for its session challenge.
const PROBE_REQUEST: &str = r#"{"jsonrpc":"2.0","id":1,"method":"eth_chainId","params":[]}"#;

/// Arguments for `cast tempo session`.
#[derive(Debug, Parser)]
pub struct SessionArgs {
    #[command(subcommand)]
    command: SessionSubcommand,
}

#[derive(Debug, Subcommand)]
enum SessionSubcommand {
    /// List the session channels in the local channel store.
    ///
    /// Prints one channel per line: channel ID, server origin, chain ID, token, deposit, amount
    /// paid so far, and state.
    #[command(visible_alias = "ls")]
    List {
        /// Only list channels opened with this paid RPC endpoint.
        #[arg(long, value_name = "URL")]
        rpc_url: Option<Url>,
    },

    /// Ask the server's payee to close session channels and refund their unspent deposit.
    ///
    /// Signs a close for the amount the channel has already paid, with the access key that
    /// opened the channel, and sends it to the server, whose payee submits the close
    /// transaction. Nothing is paid and the access key sends no transaction.
    ///
    /// A channel is only closed when the server's session challenge pays it. A channel that the
    /// chain shows already closed is removed from the store.
    Close {
        /// The channel to close.
        #[arg(value_name = "CHANNEL", required_unless_present = "all", conflicts_with = "all")]
        channel: Option<B256>,

        /// Close every open channel of `--rpc-url`.
        #[arg(long)]
        all: bool,

        /// The paid RPC endpoint that opened the channel.
        #[arg(long, value_name = "URL")]
        rpc_url: Url,

        /// RPC endpoint that reads channel state on chain.
        ///
        /// Defaults to Tempo's public RPC for the channel's chain.
        #[arg(long, value_name = "URL")]
        settlement_rpc_url: Option<Url>,
    },
}

impl SessionArgs {
    pub async fn run(self) -> Result<()> {
        match self.command {
            SessionSubcommand::List { rpc_url } => list(rpc_url.as_ref()),
            SessionSubcommand::Close { channel, all, rpc_url, settlement_rpc_url } => {
                close(channel, all, &rpc_url, settlement_rpc_url).await
            }
        }
    }
}

/// One row of the channel store.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct StoredChannel {
    channel_id: B256,
    origin: String,
    chain_id: u64,
    token: Address,
    #[serde(serialize_with = "display")]
    deposit: u128,
    #[serde(serialize_with = "display")]
    cumulative_amount: u128,
    state: String,
    #[serde(skip)]
    payer: Address,
    #[serde(skip)]
    authorized_signer: Address,
    /// The channel's payment-scope key in the store, when it is a reusable TIP-1034 channel,
    /// the only kind this command can close.
    #[serde(skip)]
    scope_key: Option<String>,
}

/// The outcome of one cooperative close.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct ClosedChannel {
    channel_id: B256,
    tx_hash: Option<String>,
    #[serde(serialize_with = "display")]
    deposit: u128,
    /// What the payee captured, when the receipt reports it.
    #[serde(serialize_with = "display_option")]
    spent: Option<u128>,
    #[serde(serialize_with = "display_option")]
    refunded: Option<u128>,
}

/// The Tempo Accounts store that pays 402 challenges, and the channel store beside it.
fn store_paths() -> Result<(PathBuf, PathBuf)> {
    let accounts = tempo_accounts_store_path()
        .ok_or_else(|| eyre!("could not find the home directory for the Tempo key store"))?;
    let channels = accounts.with_file_name("channels.db");
    Ok((accounts, channels))
}

/// Read the channels in the store, optionally only those of one server origin. Rows that do not
/// parse, such as those another Tempo client wrote, are skipped; the second list says why.
fn read_channels(origin: Option<&str>) -> Result<(Vec<StoredChannel>, Vec<String>)> {
    let (_, path) = store_paths()?;
    if !path.try_exists()? {
        return Ok(Default::default());
    }
    let connection = Connection::open_with_flags(&path, OpenFlags::SQLITE_OPEN_READ_ONLY)
        .wrap_err_with(|| format!("failed to open the channel store at {}", path.display()))?;
    // Wait for writers, as the paid RPC transport's store does.
    connection.busy_timeout(Duration::from_secs(5))?;
    let mut statement = connection.prepare(
        "SELECT channel_id, origin, chain_id, token, deposit, cumulative_amount, state, payer,
                authorized_signer,
                CASE WHEN session_protocol = 'v2' THEN scope_key END
         FROM channels WHERE ?1 IS NULL OR origin = ?1 ORDER BY last_used_at DESC",
    )?;
    let rows = statement.query_map([origin], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, i64>(2)?,
            row.get::<_, String>(3)?,
            row.get::<_, String>(4)?,
            row.get::<_, String>(5)?,
            row.get::<_, String>(6)?,
            row.get::<_, String>(7)?,
            row.get::<_, String>(8)?,
            row.get::<_, Option<String>>(9)?,
        ))
    })?;
    let mut channels = Vec::new();
    let mut skipped = Vec::new();
    for row in rows {
        let (id, origin, chain_id, token, deposit, cumulative, state, payer, signer, scope_key) =
            row?;
        let channel = (|| -> Result<_> {
            let payer: Address = payer.parse()?;
            let authorized_signer: Address = signer.parse()?;
            Ok(StoredChannel {
                channel_id: id.parse()?,
                origin,
                chain_id: chain_id.try_into()?,
                token: token.parse()?,
                deposit: deposit.parse()?,
                cumulative_amount: cumulative.parse()?,
                state,
                payer,
                // A zero signer means the payer signs vouchers itself.
                authorized_signer: if authorized_signer.is_zero() {
                    payer
                } else {
                    authorized_signer
                },
                scope_key,
            })
        })();
        match channel {
            Ok(channel) => channels.push(channel),
            Err(error) => skipped.push(format!("skipped unreadable channel {id}: {error}")),
        }
    }
    Ok((channels, skipped))
}

fn list(rpc_url: Option<&Url>) -> Result<()> {
    let origin = rpc_url.map(|url| url.origin().ascii_serialization());
    let (channels, skipped) = read_channels(origin.as_deref())?;
    if shell::is_json() {
        let warnings = skipped
            .into_iter()
            .map(|warning| JsonMessage::warning("tempo.session.unreadable_channel", warning))
            .collect();
        return print_json_success_with_warnings(channels, warnings);
    }
    for warning in skipped {
        sh_warn!("{warning}")?;
    }
    if channels.is_empty() {
        sh_status!("No session channels")?;
    }
    for channel in channels {
        sh_println!(
            "{}\t{}\t{}\t{}\t{}\t{}\t{}",
            channel.channel_id,
            channel.origin,
            channel.chain_id,
            channel.token,
            format_amount(channel.deposit),
            format_amount(channel.cumulative_amount),
            channel.state,
        )?;
    }
    Ok(())
}

async fn close(
    channel: Option<B256>,
    all: bool,
    rpc_url: &Url,
    settlement_rpc_url: Option<Url>,
) -> Result<()> {
    let origin = rpc_url.origin().ascii_serialization();
    let (stored, skipped) = read_channels(Some(&origin))?;
    for warning in skipped {
        sh_warn!("{warning}")?;
    }
    let targets: Vec<_> = if all {
        stored
            .into_iter()
            .filter(|stored| stored.state == "active" && stored.scope_key.is_some())
            .collect()
    } else {
        let channel = channel.expect("clap requires CHANNEL without --all");
        let Some(stored) = stored.into_iter().find(|stored| stored.channel_id == channel) else {
            bail!(
                "no session channel {channel} for {origin} in the channel store; \
                 see `cast tempo session list`"
            );
        };
        if stored.scope_key.is_none() {
            bail!(
                "channel {channel} is not a reusable TIP-1034 session channel, so it cannot be closed here"
            );
        }
        vec![stored]
    };
    if targets.is_empty() {
        sh_status!("No open session channels for {origin}")?;
    }

    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(CLOSE_REQUEST_TIMEOUT)
        .build()?;
    let mut closed = Vec::new();
    let mut errors = Vec::new();
    for target in &targets {
        match close_channel(&client, rpc_url, target, settlement_rpc_url.clone()).await {
            Ok(Some(channel)) => {
                let refunded = match (channel.refunded, channel.spent) {
                    (Some(refunded), Some(spent)) => format!(
                        "refunded {} of {} (spent {})",
                        format_amount(refunded),
                        format_amount(channel.deposit),
                        format_amount(spent),
                    ),
                    _ => format!("deposit {}", format_amount(channel.deposit)),
                };
                let tx = channel.tx_hash.as_ref().map(|tx| format!(" in {tx}")).unwrap_or_default();
                sh_status!("Closed channel {}: {refunded}{tx}", channel.channel_id)?;
                closed.push(channel);
            }
            Ok(None) => sh_status!(
                "Channel {} is already closed on chain; removed it from the store",
                target.channel_id
            )?,
            Err(error) => {
                let message = format!("failed to close channel {}: {error:#}", target.channel_id);
                if !shell::is_json() {
                    sh_err!("{message}")?;
                }
                errors.push(JsonMessage::error("tempo.session.close_failed", message));
            }
        }
    }

    if shell::is_json() {
        if errors.is_empty() {
            return print_json_success(closed);
        }
        return Err(JsonError { data: serde_json::to_value(&closed)?, errors }.into());
    }
    for channel in &closed {
        sh_println!(
            "{}\t{}\t{}",
            channel.channel_id,
            channel.tx_hash.as_deref().unwrap_or_default(),
            channel.refunded.map(format_amount).unwrap_or_default(),
        )?;
    }
    if !errors.is_empty() {
        bail!("failed to close {} of {} session channels", errors.len(), targets.len());
    }
    Ok(())
}

/// Close one channel, or return `None` when the chain shows it already closed.
async fn close_channel(
    client: &reqwest::Client,
    rpc_url: &Url,
    target: &StoredChannel,
    settlement_rpc_url: Option<Url>,
) -> Result<Option<ClosedChannel>> {
    let (session, store) = session_provider(rpc_url, target, settlement_rpc_url)?;
    let chain = RootProvider::<TempoNetwork>::new_http(session.rpc_url().clone());
    // Another network shows no deposit for this channel, which would read as closed.
    let rpc_chain_id = chain.get_chain_id().await?;
    if rpc_chain_id != target.chain_id {
        bail!(
            "the settlement RPC is on chain {rpc_chain_id}, but the channel is on chain {}",
            target.chain_id
        );
    }
    if read_on_chain_channel_state(&chain, target.channel_id).await?.deposit == 0 {
        if let Some(kept) = forget(&store, &chain, rpc_url, target).await? {
            bail!("the chain shows no deposit in this channel, but it was kept: {kept}");
        }
        return Ok(None);
    }

    // Sign the close for the session challenge that pays this channel. Checking that the
    // challenge restores this very channel keeps a close from reaching another payee.
    let url = rpc_url.as_str();
    let probe = client
        .post(url)
        .header(reqwest::header::CONTENT_TYPE, "application/json")
        .header("accept-payment", "tempo/session")
        .body(PROBE_REQUEST)
        .send()
        .await
        // The URL may hold an API key in its path or query.
        .map_err(reqwest::Error::without_url)?;
    let mut challenge = None;
    let mut restore_error = None;
    for candidate in session_challenges(&probe) {
        match session.restore(&candidate).await {
            Ok(true)
                if session.restored_channel_id(&candidate).and_then(|id| id.parse().ok())
                    == Some(target.channel_id) =>
            {
                challenge = Some(candidate);
                break;
            }
            Ok(_) => {}
            Err(error) => restore_error = Some(error),
        }
    }
    let Some(challenge) = challenge else {
        let reason = restore_error.map(|error| format!(": {error}")).unwrap_or_default();
        bail!(
            "the server's session challenge does not pay this channel (HTTP {}), so it cannot \
             close it{reason}",
            probe.status()
        );
    };
    let Some(entry) =
        session.channels().into_values().find(|entry| entry.channel_id == target.channel_id)
    else {
        bail!("the channel was not restored");
    };

    // Close at the amount already paid: the close settles it and pays nothing more.
    let mut response = post_close(client, url, &session, &challenge, &entry).await?;
    if response.status() == StatusCode::PAYMENT_REQUIRED
        && let Some(refreshed) = session_challenges(&response).into_iter().next()
    {
        response = post_close(client, url, &session, &refreshed, &entry).await?;
    }
    let status = response.status();
    if !status.is_success() && status != StatusCode::GONE {
        let body = response.text().await.unwrap_or_default();
        bail!("close request returned {status}: {body}");
    }
    let receipt = response
        .headers()
        .get("payment-receipt")
        .and_then(|header| header.to_str().ok())
        .and_then(|header| parse_receipt(header).ok());
    if receipt.is_none() && status != StatusCode::GONE {
        bail!("the server returned no receipt for the close (HTTP {status}); the channel is kept");
    }

    if let Some(kept) = forget(&store, &chain, rpc_url, target).await? {
        if status == StatusCode::GONE {
            bail!(
                "the server no longer knows this channel, but the chain still holds its deposit; \
                 the account's root key can reclaim it with requestClose and withdraw"
            );
        }
        sh_warn!("Kept channel {} in the store after the close: {kept}", target.channel_id)?;
    }
    let extension = |key: &str| {
        receipt
            .as_ref()
            .and_then(|receipt| receipt.extensions.get(key)?.as_str().map(str::to_owned))
    };
    let spent = extension("spent").and_then(|spent| spent.parse::<u128>().ok());
    Ok(Some(ClosedChannel {
        channel_id: target.channel_id,
        tx_hash: extension("txHash"),
        deposit: entry.deposit,
        spent,
        refunded: spent.map(|spent| entry.deposit.saturating_sub(spent)),
    }))
}

/// Build a session provider for `rpc_url` like the paid RPC transport's, from the same channel
/// store and namespace, but signing with the access key that opened `target`. Deposits, top-ups
/// and swaps are left unset: closing never locks funds.
fn session_provider(
    rpc_url: &Url,
    target: &StoredChannel,
    settlement_rpc_url: Option<Url>,
) -> Result<(TempoSessionProvider, Arc<SqliteChannelStore>)> {
    let (accounts, channels) = store_paths()?;
    let key = TempoAccountsWallet::from_store(&accounts)
        .and_then(|wallet| {
            wallet.access_key(target.payer, target.chain_id, target.authorized_signer)
        })
        .map_err(|error| match error {
            TempoAccountsError::MissingAccessKey { .. } => missing_key(target, &accounts),
            error => eyre!("failed to read the Tempo key store at {}: {error}", accounts.display()),
        })?;
    let mut redacted = rpc_url.clone();
    let _ = redacted.set_username("");
    let _ = redacted.set_password(None);
    redacted.set_query(None);
    let store = Arc::new(
        SqliteChannelStore::open(SqliteChannelStoreOptions {
            namespace: rpc_url.origin().ascii_serialization(),
            path: Some(channels),
            request_url: Some(redacted.to_string()),
        })
        .wrap_err("failed to open the Tempo channel store")?,
    );
    let mut provider = TempoAccountsProvider::new(TempoAccountsWallet::from_access_key(key))
        .with_expected_chain_id(target.chain_id)
        .with_session_store(store.clone());
    if let Some(url) = settlement_rpc_url {
        provider = provider.with_rpc_url(url);
    }
    Ok((provider.session_for(rpc_url.as_str())?, store))
}

fn missing_key(target: &StoredChannel, accounts: &Path) -> eyre::Report {
    eyre!(
        "the access key {} of account {} that opened this channel on chain {} is not in the \
         Tempo key store at {}, or has expired; nothing was closed",
        target.authorized_signer,
        target.payer,
        target.chain_id,
        accounts.display()
    )
}

/// The Tempo session challenges of a `402` response.
fn session_challenges(response: &reqwest::Response) -> Vec<PaymentChallenge> {
    parse_payable_challenges(
        response
            .headers()
            .get_all(reqwest::header::WWW_AUTHENTICATE)
            .iter()
            .map(|value| value.as_bytes()),
    )
    .into_iter()
    .filter_map(Result::ok)
    .filter(|challenge| {
        challenge.method.as_str() == "tempo" && challenge.intent.as_str() == "session"
    })
    .collect()
}

/// Send the close credential for `entry`'s paid amount in answer to `challenge`.
async fn post_close(
    client: &reqwest::Client,
    url: &str,
    session: &TempoSessionProvider,
    challenge: &PaymentChallenge,
    entry: &mpp::client::tempo::session::channel_ops::ChannelEntry,
) -> Result<reqwest::Response> {
    // A credential in another header could follow a redirect; mpp refuses those too.
    if challenge.credential_header() != "Authorization" {
        bail!("the server asks for the close in the {} header", challenge.credential_header());
    }
    let credential: PaymentCredential = session
        .close_credential_at_for_challenge(
            challenge,
            &entry.channel_id.to_string(),
            entry.cumulative_amount,
        )
        .await?;
    Ok(client
        .post(url)
        .header(reqwest::header::AUTHORIZATION, format_authorization(&credential)?)
        .send()
        .await
        .map_err(reqwest::Error::without_url)?)
}

/// Remove `target` from the store once the chain shows it closed. Returns why it was kept, or
/// `None` once removed. The scope's lease keeps a paid RPC from opening a channel in the same
/// scope meanwhile.
async fn forget(
    store: &SqliteChannelStore,
    chain: &RootProvider<TempoNetwork>,
    rpc_url: &Url,
    target: &StoredChannel,
) -> Result<Option<&'static str>> {
    let namespace = format!("{}\n", rpc_url.origin().ascii_serialization());
    let Some(key) = target.scope_key.as_deref().and_then(|key| key.strip_prefix(&namespace)) else {
        return Ok(Some("it is stored for another server"));
    };
    // A row filed for one wallet, `<scope>#<wallet>`, is paid under its scope's lease.
    let scope = key.split_once('#').map_or(key, |(scope, _)| scope);
    let _lease = tokio::time::timeout(CLOSE_REQUEST_TIMEOUT, store.acquire(scope))
        .await
        .map_err(|_| eyre!("timed out waiting for the channel store's lease"))??;
    let kept = match store.get(key).await? {
        Some(stored) if stored.channel_id != target.channel_id => {
            Some("another channel took its place in the store")
        }
        Some(stored) if stored.pending_open.is_some() => {
            Some("its open has not landed on chain, so there is nothing to close yet")
        }
        Some(_) if read_on_chain_channel_state(chain, target.channel_id).await?.deposit != 0 => {
            Some("the chain does not show it closed yet")
        }
        Some(_) => None,
        None => Some("it is no longer in the store"),
    };
    if kept.is_none() {
        store.delete(key).await?;
    }
    Ok(kept)
}

fn format_amount(amount: u128) -> String {
    format_units(amount, TIP20_DECIMALS).unwrap_or_else(|_| amount.to_string())
}

fn display<S: Serializer>(value: &impl Display, serializer: S) -> Result<S::Ok, S::Error> {
    serializer.collect_str(value)
}

fn display_option<S: Serializer>(
    value: &Option<impl Display>,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    match value {
        Some(value) => serializer.collect_str(value),
        None => serializer.serialize_none(),
    }
}
