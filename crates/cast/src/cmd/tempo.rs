use alloy_primitives::Address;
use clap::Parser;
use eyre::{Result, eyre};
use foundry_common::tempo::{
    EnsureAccessKeyConfig, PATH_USD_ADDRESS, decode_key_authorization, ensure_access_key,
    tempo_accounts_store,
};
use foundry_wallets::{error::PrivateKeyError, utils::create_local_signer};
use std::{convert::Infallible, fmt, str::FromStr};
use tempo_primitives::transaction::SignedKeyAuthorization;

mod session;
mod zone;

/// Tempo-specific commands.
#[derive(Debug, Parser)]
pub struct TempoArgs {
    #[command(subcommand)]
    command: TempoSubcommand,
}

impl TempoArgs {
    pub async fn run(self) -> Result<()> {
        self.command.run().await
    }
}

/// Tempo wallet and zone integration commands.
#[derive(Debug, Parser)]
#[allow(clippy::large_enum_variant, reason = "parsed once per process")]
pub enum TempoSubcommand {
    /// Deposit into and withdraw from Tempo zones.
    Zone(zone::ZoneArgs),

    /// Authorize a new access key for your Tempo account with Tempo ID.
    ///
    /// Generates a local access key and prints a code to confirm on Tempo ID's
    /// device page, where you approve the key with your passkey. The key may
    /// spend up to 10 pathUSD, and up to 10 of `--token` when it names another
    /// stablecoin, and expires after 30 days. It is saved to
    /// `~/.foundry/tempo/store.json` (`$TEMPO_HOME/foundry/store.json` when
    /// `TEMPO_HOME` is set). Also runs automatically on a 402 from a Tempo RPC
    /// when no local key is configured.
    ///
    /// When the store holds several keys, a 402 is paid by the newest key, from
    /// any account, whose chain, scopes, spending limits and expiry cover the
    /// payment. Keys from `cast tempo import-access-key` and `cast wallet
    /// session create` count too, and the store's active account is not used.
    /// A key that the chain shows spent or revoked is skipped.
    ///
    /// Env: `TEMPO_HOME`, `TEMPO_ID_URL` (override the Tempo ID origin).
    Login {
        /// Chain ID to authorize the key for. Defaults to Tempo mainnet (4217).
        #[arg(long, default_value_t = 4217)]
        chain_id: u64,

        /// Print the device page's URL to stderr instead of opening a browser.
        #[arg(long)]
        no_browser: bool,

        /// Stablecoin that the key pays with, beside the pathUSD that pays its fees.
        #[arg(long, value_name = "ADDRESS", default_value_t = PATH_USD_ADDRESS)]
        token: Address,
    },

    /// Import a signed secp256k1 access key into Foundry's Tempo Accounts store.
    ///
    /// The signed authorization may be pending or already provisioned. The
    /// access-key private key is persisted to `store.json`; the authorizing
    /// root key is never stored.
    ImportAccessKey {
        /// Root Tempo account controlled by the access key.
        #[arg(long)]
        account: Address,

        /// Access-key private key to persist.
        #[arg(long, env = "TEMPO_ACCESS_KEY", hide_env_values = true)]
        access_key: AccessKeyInput,

        /// Signed key authorization encoded as RLP hex.
        #[arg(long)]
        authorization: String,
    },

    /// List and close the MPP session channels that paid RPC endpoints opened.
    ///
    /// A paid RPC that charges per request opens a session channel on Tempo and locks a deposit
    /// in it. Channels never close on their own: the escrow does not expire them and servers do
    /// not close idle ones, so the deposit stays locked until the channel is closed. `close` asks
    /// the server's payee to close cooperatively, which refunds the unspent deposit at once.
    /// Otherwise the account's root key can call `requestClose` on the escrow and `withdraw`
    /// after its 15-minute grace period; an access key cannot.
    Session(session::SessionArgs),
}

impl TempoSubcommand {
    pub async fn run(self) -> Result<()> {
        match self {
            Self::Zone(args) => args.run().await,
            Self::Login { chain_id, no_browser, token } => {
                let mut cfg = EnsureAccessKeyConfig::from_env(chain_id).with_token(token);
                cfg.no_browser |= no_browser;
                let outcome = ensure_access_key(cfg).await?;
                let _ = foundry_common::sh_status!(
                    "Authorized key {} for wallet {} on chain {}",
                    outcome.key_address,
                    outcome.wallet_address,
                    outcome.chain_id,
                );
                Ok(())
            }
            Self::ImportAccessKey { account, access_key, authorization } => {
                // The helper names an unprefixed input that matches an env var; don't echo it.
                let access_key = create_local_signer(&access_key.0).map_err(|err| {
                    match err.downcast_ref::<PrivateKeyError>() {
                        Some(PrivateKeyError::ExistsAsEnvVar(_)) => {
                            eyre!("Failed to decode private key")
                        }
                        _ => err,
                    }
                })?;
                let authorization =
                    decode_key_authorization::<SignedKeyAuthorization>(&authorization)?;
                let chain_id = authorization.chain_id;
                let key_address = access_key.address();
                let store = tempo_accounts_store()?;
                store.upsert_secp256k1_access_key(account, &access_key, &authorization)?;
                let _ = foundry_common::sh_status!(
                    "Imported access key {} for wallet {} on chain {} into {}",
                    key_address,
                    account,
                    chain_id,
                    store.path().display(),
                );
                Ok(())
            }
            Self::Session(args) => args.run().await,
        }
    }
}

/// Raw access-key input, parsed in `run` so neither clap errors nor `Debug` output show it.
#[derive(Clone)]
pub struct AccessKeyInput(String);

impl FromStr for AccessKeyInput {
    type Err = Infallible;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Ok(Self(s.to_string()))
    }
}

impl fmt::Debug for AccessKeyInput {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("AccessKeyInput(<redacted>)")
    }
}
