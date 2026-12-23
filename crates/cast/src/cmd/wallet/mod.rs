use crate::cmd::confirm_continue;
use alloy_chains::Chain;
use alloy_dyn_abi::TypedData;
use alloy_primitives::{Address, B256, Bytes, U256, eip191_hash_message, hex};
use alloy_provider::Provider;
use alloy_rpc_types::Authorization;
use alloy_signer::Signer;
use alloy_signer_local::{
    MnemonicBuilder, PrivateKeySigner,
    coins_bip39::{English, Entropy, Mnemonic, WordCount},
};
use clap::Parser;
use eyre::{Context, Result};
use foundry_cli::{
    json::{print_json_success, print_scalar},
    opts::{ChainValueParser, RpcOpts},
    utils::{LoadConfig, get_chain, get_provider, parse_json},
};
use foundry_common::{
    errors::FsPathError,
    fs,
    fs::canonicalize_path,
    sh_println, shell,
    tempo::{
        configurable_account::{
            LINKED_ACCOUNT_SUFFIX, ca_error, ensure_link_available, link_keystore, parse_config,
            parse_p256_key, sign_p256, unlink_keystore,
        },
        pq::{PqKeyType, PqSigningKey},
    },
};
use foundry_config::Config;
use foundry_wallets::{BrowserWalletOpts, RawWalletOpts, WalletOpts, WalletSigner};
use rand_08::{RngCore, thread_rng};
use serde_json::{Value, json};
use std::{
    ffi::OsString,
    path::{Path, PathBuf},
    str::FromStr,
};
use tempo_primitives::transaction::ConfigurableAccountConfig;
use yansi::Paint;

#[cfg(unix)]
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};

pub mod vanity;
use vanity::VanityArgs;

pub mod list;
use list::ListArgs;

mod process_tree;

pub mod session;
use session::SessionArgs;

mod touch_id;
use touch_id::TouchIdArgs;

pub(crate) mod configurable_account;
use configurable_account::{AssembleArgs, OwnersArgs, UpgradeArgs};

mod signature;
use signature::ConfigurableSignOpts;

/// CLI arguments for `cast wallet`.
#[derive(Debug, Parser)]
pub enum WalletSubcommands {
    /// Create a new random keypair, or a Tempo configurable account on Tempo
    ///
    /// With a Tempo signal, the new key becomes the only owner of a Tempo configurable account
    /// (TIP-1107) with threshold 1 and salt 0, and both the account address and the owner key
    /// address are printed. Send from the account address. A Tempo signal is `--chain` (or
    /// `CHAIN` with `--configurable-account`), `chain` or a Tempo network in `foundry.toml`, or an
    /// RPC (`--rpc-url`, `ETH_RPC_URL` or `foundry.toml`) that serves a Tempo chain. The account is
    /// only created where the T14 hardfork is active: the RPC is asked when one is given,
    /// otherwise the compiled Tempo hardfork schedule is read for the chain. Without a Tempo
    /// signal, or before T14, it creates a plain key (EOA). Pass `--eoa` to always create one. On
    /// T14 a configurable account cannot sign MPP payment-channel vouchers itself; from T15 it can
    /// (TIP-1166).
    ///
    /// The account needs no saved configuration: it is recomputed from the key. A keystore is
    /// linked to its account in a `<keystore>.tempo-account` file next to it, so that
    /// `--account <name>` sends from the account on T14; pass `--eoa` there to send from the key.
    ///
    /// Examples:
    /// - cast wallet new (print a new private key and address)
    /// - cast wallet new my-wallet (save to the default keystore directory)
    /// - cast wallet new ~/.foundry/keystores dev (save to an encrypted keystore)
    /// - cast wallet new --chain tempo (create a Tempo configurable account)
    /// - cast wallet new --chain tempo --eoa (create a plain key on Tempo)
    /// - cast wallet new --key-type ml-dsa-65 (create a post-quantum Tempo key)
    #[command(verbatim_doc_comment, visible_alias = "n")]
    New {
        /// If provided, then keypair will be written to an encrypted JSON keystore.
        ///
        /// A single bare argument that is not an existing directory is treated as ACCOUNT_NAME and
        /// saved under the default keystore directory (`~/.foundry/keystores`), matching
        /// `cast wallet import <name>`.
        path: Option<String>,

        /// Account name for the keystore file. If provided, the keystore file
        /// will be named using this account name.
        #[arg(value_name = "ACCOUNT_NAME")]
        account_name: Option<String>,

        /// Triggers a hidden password prompt for the JSON keystore.
        ///
        /// Deprecated: prompting for a hidden password is now the default.
        #[arg(long, short, conflicts_with = "unsafe_password")]
        password: bool,

        /// Password for the JSON keystore in cleartext.
        ///
        /// This is UNSAFE to use and we recommend using the --password.
        #[arg(long, env = "CAST_PASSWORD", value_name = "PASSWORD")]
        unsafe_password: Option<String>,

        /// Number of wallets to generate.
        #[arg(long, short, default_value = "1")]
        number: u32,

        /// Overwrite existing keystore files without prompting.
        #[arg(long)]
        force: bool,

        /// Enroll the keystore for Touch ID-assisted authentication on macOS.
        ///
        /// The macOS login password and explicit keystore passwords remain available.
        #[arg(long, hide = !cfg!(all(target_os = "macos", feature = "touch-id")))]
        touch_id: bool,

        /// Create a Tempo configurable account owned by the new key. This is the default when a
        /// Tempo signal is present and T14 is active there; the flag also reports when there is
        /// none.
        #[arg(long)]
        configurable_account: bool,

        /// Create a plain key (EOA) even with a Tempo signal.
        #[arg(long, conflicts_with = "configurable_account")]
        eoa: bool,

        /// The chain to create the wallet for. A Tempo chain creates a configurable account.
        /// Defaults to `CHAIN` with `--configurable-account`.
        #[arg(long, value_parser = ChainValueParser::default())]
        chain: Option<Chain>,

        /// Create a post-quantum Tempo key (T15) of this type instead of a secp256k1 key.
        ///
        /// Its address is derived from its public key. The key is printed and cannot be saved to a
        /// keystore.
        #[arg(
            long,
            value_name = "TYPE",
            conflicts_with_all = ["path", "password", "touch_id"]
        )]
        key_type: Option<PqKeyType>,

        #[command(flatten)]
        rpc: RpcOpts,
    },

    /// Generates a random BIP39 mnemonic phrase
    #[command(visible_alias = "nm")]
    NewMnemonic {
        /// Number of words for the mnemonic
        #[arg(long, short, default_value = "12")]
        words: usize,

        /// Number of accounts to display
        #[arg(long, short, default_value = "1")]
        accounts: u8,

        /// Entropy to use for the mnemonic
        #[arg(long, short, conflicts_with = "words")]
        entropy: Option<String>,
    },

    /// Generate a vanity address.
    #[command(visible_alias = "va")]
    Vanity(VanityArgs),

    /// Derive the address of a wallet or a Tempo configurable account.
    #[command(visible_aliases = &["a", "addr"])]
    Address {
        /// If provided, the address will be derived from the specified private key.
        #[arg(value_name = "PRIVATE_KEY")]
        private_key_override: Option<String>,

        /// The private key is a post-quantum Tempo key of this type.
        #[arg(long, value_name = "TYPE", requires = "private_key_override")]
        key_type: Option<PqKeyType>,

        /// Use a version-zero Tempo configuration (JSON or file) to derive the address offline.
        /// This uses only the public configuration, even when a signing wallet is configured.
        #[arg(
            long = "tempo.config",
            value_name = "CONFIG",
            value_parser = parse_config,
            conflicts_with = "private_key_override"
        )]
        config: Option<ConfigurableAccountConfig>,

        #[command(flatten)]
        wallet: WalletOpts,

        #[command(flatten)]
        browser: BrowserWalletOpts,
    },

    /// Derive accounts from a mnemonic
    ///
    /// Examples:
    /// - cast wallet derive "test test test test test test test test test test test junk"
    /// - cast wallet derive "$MNEMONIC" --accounts 5
    #[command(verbatim_doc_comment, visible_alias = "d")]
    Derive {
        /// The accounts will be derived from the specified mnemonic phrase.
        #[arg(value_name = "MNEMONIC")]
        mnemonic: String,

        /// Number of accounts to display.
        #[arg(long, short, default_value = "1")]
        accounts: Option<u8>,

        /// Insecure mode: display private keys in the terminal.
        #[arg(long, default_value = "false")]
        insecure: bool,
    },

    /// Sign a message or typed data
    ///
    /// Examples:
    /// - cast wallet sign "hello" --account dev
    /// - cast wallet sign "hello" --private-key $PK
    /// - cast wallet sign --data --from-file typed_data.json --ledger
    /// - cast wallet sign --no-hash --p256 $DIGEST --private-key $P256_KEY
    /// - cast wallet sign --no-hash --key-type ml-dsa-65 $DIGEST --private-key $ML_DSA_KEY
    /// - cast wallet sign "hello" --tempo.configurable-account $ADDRESS --account owner --rpc-url
    ///   $RPC
    #[command(verbatim_doc_comment, visible_alias = "s")]
    Sign {
        /// The message, typed data, or hash to sign.
        ///
        /// Messages starting with 0x are expected to be hex encoded, which get decoded before
        /// being signed.
        ///
        /// The message will be prefixed with the Ethereum Signed Message header and hashed before
        /// signing, unless `--no-hash` is provided.
        ///
        /// Typed data can be provided as a json string or a file name.
        /// Use --data flag to denote the message is a string of typed data.
        /// Use --data --from-file to denote the message is a file name containing typed data.
        /// The data will be combined and hashed using the EIP712 specification before signing.
        /// The data should be formatted as JSON.
        message: String,

        /// Treat the message as JSON typed data.
        #[arg(long)]
        data: bool,

        /// Treat the message as a file containing JSON typed data. Requires `--data`.
        #[arg(long, requires = "data")]
        from_file: bool,

        /// Treat the message as a raw 32-byte hash and sign it directly without hashing it again.
        #[arg(long, conflicts_with = "data")]
        no_hash: bool,

        /// Sign the hash with a raw P-256 private key, from `--private-key` or `--interactive`,
        /// and print a Tempo P-256 signature. A P-256 owner of a configurable account approves
        /// the digest from `cast mktx --raw-unsigned --tempo.digest` this way, for `cast wallet
        /// assemble`. Requires `--no-hash`.
        #[arg(
            long,
            requires = "no_hash",
            conflicts_with_all = [
                "browser", "ledger", "trezor", "mnemonic", "aws", "gcp", "turnkey", "azure",
            ]
        )]
        p256: bool,

        /// Sign the hash with a post-quantum Tempo private key (T15) of this type, from
        /// `--private-key` or `--interactive`, and print a Tempo signature. A post-quantum owner
        /// of a configurable account approves a digest this way, as with `--p256`. Requires
        /// `--no-hash`.
        #[arg(
            long,
            value_name = "TYPE",
            requires = "no_hash",
            conflicts_with_all = [
                "p256", "browser", "ledger", "trezor", "mnemonic", "aws", "gcp", "turnkey",
                "azure",
            ]
        )]
        key_type: Option<PqKeyType>,

        #[command(flatten)]
        wallet: WalletOpts,

        #[command(flatten)]
        browser: BrowserWalletOpts,

        #[command(flatten)]
        configurable: ConfigurableSignOpts,

        #[command(flatten)]
        rpc: RpcOpts,
    },

    /// EIP-7702 sign authorization.
    #[command(visible_alias = "sa")]
    SignAuth {
        /// Address to sign authorization for.
        address: Address,

        #[command(flatten)]
        rpc: RpcOpts,

        #[arg(long)]
        nonce: Option<u64>,

        #[arg(long)]
        chain: Option<Chain>,

        /// Skip the confirmation prompt for wildcard chain authorizations.
        #[arg(long)]
        force: bool,

        /// If set, indicates the authorization will be broadcast by the signing account itself.
        /// This means the nonce used will be the current nonce + 1 (to account for the
        /// transaction that will include this authorization).
        #[arg(long, conflicts_with = "nonce")]
        self_broadcast: bool,

        #[command(flatten)]
        wallet: WalletOpts,
    },

    /// Verify the signature of a message
    ///
    /// Examples:
    /// - cast wallet verify --address $ADDRESS "hello" $SIGNATURE
    /// - cast wallet verify --address $ADDRESS --no-hash $HASH $SIGNATURE
    #[command(verbatim_doc_comment, visible_alias = "v")]
    Verify {
        /// The original message.
        ///
        /// Treats 0x-prefixed strings as hex encoded bytes.
        /// Non 0x-prefixed strings are treated as raw input message.
        ///
        /// The message will be prefixed with the Ethereum Signed Message header and hashed before
        /// signing, unless `--no-hash` is provided.
        ///
        /// Typed data can be provided as a json string or a file name.
        /// Use --data flag to denote the message is a string of typed data.
        /// Use --data --from-file to denote the message is a file name containing typed data.
        /// The data will be combined and hashed using the EIP712 specification before signing.
        /// The data should be formatted as JSON.
        message: String,

        /// An ECDSA signature, a post-quantum Tempo signature, or a Tempo configurable account
        /// envelope (verified via RPC).
        signature: Bytes,

        /// The address of the message signer.
        #[arg(long, short)]
        address: Address,

        /// Treat the message as JSON typed data.
        #[arg(long)]
        data: bool,

        /// Treat the message as a file containing JSON typed data. Requires `--data`.
        #[arg(long, requires = "data")]
        from_file: bool,

        /// Treat the message as a raw 32-byte hash and sign it directly without hashing it again.
        #[arg(long, conflicts_with = "data")]
        no_hash: bool,

        #[command(flatten)]
        rpc: RpcOpts,
    },

    /// Import a private key into an encrypted keystore
    ///
    /// Examples:
    /// - cast wallet import dev --interactive (prompt for the private key)
    /// - cast wallet import dev --private-key $PK
    /// - cast wallet import dev --mnemonic "$MNEMONIC" --mnemonic-index 1
    #[command(verbatim_doc_comment, visible_alias = "i")]
    Import {
        /// The name for the account in the keystore.
        #[arg(value_name = "ACCOUNT_NAME")]
        account_name: String,
        /// If provided, keystore will be saved here instead of the default keystores directory
        /// (~/.foundry/keystores)
        #[arg(long, short)]
        keystore_dir: Option<String>,
        /// Password for the JSON keystore in cleartext
        /// This is unsafe, we recommend using the default hidden password prompt
        #[arg(long, env = "CAST_UNSAFE_PASSWORD", value_name = "PASSWORD")]
        unsafe_password: Option<String>,
        /// Enroll the keystore for Touch ID-assisted authentication on macOS.
        ///
        /// The macOS login password and explicit keystore passwords remain available.
        #[arg(long, hide = !cfg!(all(target_os = "macos", feature = "touch-id")))]
        touch_id: bool,
        #[command(flatten)]
        raw_wallet_options: RawWalletOpts,
    },

    /// List all the accounts in the keystore default directory
    #[command(visible_alias = "ls")]
    List(ListArgs),

    /// Manage temporary Tempo wallet sessions.
    Session(SessionArgs),

    /// Manage Touch ID enrollment for encrypted keystores.
    TouchId(TouchIdArgs),

    /// Show or change the owners of a Tempo configurable account.
    ///
    /// The configuration is rebuilt from the chain, from the account's latest configuration event.
    ///
    /// Examples:
    /// - cast wallet owners $ACCOUNT (show the owners and threshold)
    /// - cast wallet owners add $ACCOUNT $OWNER --threshold 2 --account dev
    /// - cast wallet owners remove $ACCOUNT $OWNER --account dev
    /// - cast wallet owners threshold $ACCOUNT 1 --account dev
    /// - cast wallet owners set $ACCOUNT --owner $A:2 --owner $B --threshold 3 --account dev
    #[command(verbatim_doc_comment)]
    Owners(OwnersArgs),

    /// Upgrade an EOA to a Tempo configurable account in place (TIP-1113).
    ///
    /// The account keeps its address, and its key can no longer sign for it: only the owners
    /// can. This is irreversible. Close the MPP payment channels it signs vouchers for first:
    /// until they close, the old key can still sign vouchers for their deposits, and topping them
    /// up reverts with RootKeyRetired. On T14 the account cannot open new channels as their
    /// voucher signer; from T15 it can, with its configuration commitment as the salt
    /// (TIP-1166).
    ///
    /// Examples:
    /// - cast wallet upgrade --account dev (the account's key becomes its only owner)
    /// - cast wallet upgrade --owner $A --owner $B:2 --threshold 2 --account dev
    #[command(verbatim_doc_comment)]
    Upgrade(UpgradeArgs),

    /// Combine owner signatures into a signed Tempo configurable account transaction.
    ///
    /// Owners on other machines sign the digest from `cast mktx --raw-unsigned --tempo.digest`.
    /// For an unregistered configurable account, pass the same initial `--tempo.config` to both
    /// commands.
    /// Prints the signed raw transaction for `cast publish`.
    ///
    /// Examples:
    /// - read TX DIGEST <<< "$(cast mktx $TO 'f()' --from $ACCOUNT --raw-unsigned --tempo.digest)"
    /// - cast wallet sign --no-hash $DIGEST --account owner1 (on each owner's machine)
    /// - cast wallet assemble $TX $SIG1 $SIG2 --from $ACCOUNT
    /// - cast wallet assemble $TX passkey-assertion.json --from $ACCOUNT
    #[command(verbatim_doc_comment)]
    Assemble(AssembleArgs),

    /// Remove a wallet from the keystore.
    ///
    /// This command requires the wallet alias and will prompt for a password to ensure that only
    /// an authorized user can remove the wallet.
    #[command(visible_aliases = &["rm"], override_usage = "cast wallet remove --name <NAME>")]
    Remove {
        /// The alias (or name) of the wallet to remove.
        #[arg(long, required = true)]
        name: String,
        /// Optionally provide the keystore directory if not provided. default directory will be
        /// used (~/.foundry/keystores).
        #[arg(long)]
        dir: Option<String>,
        /// Password for the JSON keystore in cleartext
        /// This is unsafe, we recommend using the default hidden password prompt
        #[arg(long, env = "CAST_UNSAFE_PASSWORD", value_name = "PASSWORD")]
        unsafe_password: Option<String>,
    },

    /// Derives private key from mnemonic
    ///
    /// Examples:
    /// - cast wallet private-key "test test test test test test test test test test test junk"
    /// - cast wallet private-key "$MNEMONIC" 1 (derive the key at index 1)
    /// - cast wallet private-key "$MNEMONIC" "m/44'/60'/0'/0/1" (use a custom path)
    #[command(verbatim_doc_comment, name = "private-key", visible_alias = "pk", aliases = &["derive-private-key", "--derive-private-key"])]
    PrivateKey {
        /// If provided, the private key will be derived from the specified mnemonic phrase.
        #[arg(value_name = "MNEMONIC")]
        mnemonic_override: Option<String>,

        /// If provided, the private key will be derived using the
        /// specified mnemonic index (if integer) or derivation path.
        #[arg(value_name = "MNEMONIC_INDEX_OR_DERIVATION_PATH")]
        mnemonic_index_or_derivation_path_override: Option<String>,

        #[command(flatten)]
        wallet: WalletOpts,
    },
    /// Get the public key for the given private key.
    #[command(visible_aliases = &["pubkey"])]
    PublicKey {
        /// If provided, the public key will be derived from the specified private key.
        #[arg(long = "raw-private-key", value_name = "PRIVATE_KEY")]
        private_key_override: Option<String>,

        #[command(flatten)]
        wallet: WalletOpts,
    },
    /// Decrypt a keystore file to get the private key
    #[command(name = "decrypt-keystore", visible_alias = "dk")]
    DecryptKeystore {
        /// The name for the account in the keystore.
        #[arg(value_name = "ACCOUNT_NAME")]
        account_name: String,
        /// If not provided, keystore will try to be located at the default keystores directory
        /// (~/.foundry/keystores)
        #[arg(long, short)]
        keystore_dir: Option<String>,
        /// Password for the JSON keystore in cleartext
        /// This is unsafe, we recommend using the default hidden password prompt
        #[arg(long, env = "CAST_UNSAFE_PASSWORD", value_name = "PASSWORD")]
        unsafe_password: Option<String>,
    },

    /// Change the password of a keystore file
    ///
    /// On Unix, this also restricts the file to its owner (mode 0600).
    #[command(name = "change-password", visible_alias = "cp")]
    ChangePassword {
        /// The name for the account in the keystore.
        #[arg(value_name = "ACCOUNT_NAME")]
        account_name: String,
        /// If not provided, keystore will try to be located at the default keystores directory
        /// (~/.foundry/keystores)
        #[arg(long, short)]
        keystore_dir: Option<String>,
        /// Current password for the JSON keystore in cleartext
        /// This is unsafe, we recommend using the default hidden password prompt
        #[arg(long, env = "CAST_UNSAFE_PASSWORD", value_name = "PASSWORD")]
        unsafe_password: Option<String>,
        /// New password for the JSON keystore in cleartext
        /// This is unsafe, we recommend using the default hidden password prompt
        #[arg(long, env = "CAST_UNSAFE_NEW_PASSWORD", value_name = "NEW_PASSWORD")]
        unsafe_new_password: Option<String>,
    },
}

impl WalletSubcommands {
    pub async fn run(self) -> Result<()> {
        match self {
            Self::New {
                path,
                mut account_name,
                unsafe_password,
                number,
                password,
                force,
                touch_id,
                configurable_account,
                eoa,
                chain,
                key_type,
                rpc,
            } => {
                ensure_touch_id_available(touch_id)?;
                // `CAST_PASSWORD` may be set for other keys, so only the flag is rejected.
                eyre::ensure!(
                    key_type.is_none() || unsafe_password == std::env::var("CAST_PASSWORD").ok(),
                    "--key-type cannot be used with --unsafe-password: the key cannot be saved to \
                     a keystore"
                );
                let configurable = configurable_account::new_wallet_is_configurable(
                    eoa,
                    configurable_account,
                    chain,
                    &rpc,
                    key_type.is_some(),
                )
                .await?;

                let path = match path {
                    Some(path) => Some(resolve_new_dir(path, &mut account_name)?),
                    None if key_type.is_some() => None,
                    None if unsafe_password.is_some() || password || touch_id => {
                        let path = resolve_keystore_dir(None)?;
                        fs::create_dir_all(&path)?;
                        Some(path)
                    }
                    None => None,
                };

                if let Some(name) = &account_name {
                    ensure_account_name_available(name)?;
                }

                let json = match path {
                    Some(path) => new_keystores(
                        &path,
                        account_name.as_deref(),
                        unsafe_password,
                        number,
                        force,
                        touch_id,
                        configurable,
                    )?,
                    None => new_keypairs(number, key_type, configurable)?,
                };
                if shell::is_json() {
                    print_json_success(json)?;
                }
            }
            Self::NewMnemonic { words, accounts, entropy } => {
                let phrase = if let Some(entropy) = entropy {
                    let entropy = Entropy::from_slice(&hex::decode(entropy)?)?;
                    Mnemonic::<English>::new_from_entropy(entropy).to_phrase()
                } else {
                    let mut entropy = vec![0u8; WordCount::try_from(words)?.entropy_bytes()];
                    thread_rng().fill_bytes(&mut entropy);
                    Mnemonic::<English>::new_from_entropy(Entropy::from_slice(&entropy)?)
                        .to_phrase()
                };

                let format_json = shell::is_json();
                if !format_json {
                    sh_println!("{}", "Generating mnemonic from provided entropy...".yellow())?;
                }

                let builder = MnemonicBuilder::<English>::default().phrase(phrase.as_str());
                let wallets = (0..accounts)
                    .map(|i| -> Result<_> {
                        Ok(builder
                            .clone()
                            .derivation_path(format!("m/44'/60'/0'/0/{i}"))?
                            .build()?)
                    })
                    .collect::<Result<Vec<_>>>()?;

                if !format_json {
                    sh_println!("{}", "Successfully generated a new mnemonic.".green())?;
                    sh_println!("Phrase:\n{}", phrase.as_str())?;
                    sh_println!("\nAccounts:")?;
                }

                let mut accounts = Vec::new();
                for (i, wallet) in wallets.iter().enumerate() {
                    let public_key = hex::encode_prefixed(wallet.public_key());
                    let private_key = hex::encode_prefixed(wallet.to_bytes());
                    if format_json {
                        let mut account = serde_json::Map::new();
                        account.insert("address".into(), json!(wallet.address().to_string()));
                        if shell::verbosity() > 0 {
                            account.insert("public_key".into(), json!(public_key));
                        }
                        account.insert("private_key".into(), json!(private_key));
                        accounts.push(Value::Object(account));
                    } else {
                        sh_println!("- Account {i}:")?;
                        sh_println!("Address:     {}", wallet.address())?;
                        if shell::verbosity() > 0 {
                            sh_println!("Public key:  {public_key}")?;
                        }
                        sh_println!("Private key: {private_key}\n")?;
                    }
                }

                if format_json {
                    print_json_success(
                        json!({ "mnemonic": phrase.as_str(), "accounts": accounts }),
                    )?;
                }
            }
            Self::Vanity(cmd) => {
                cmd.run()?;
            }
            Self::Address { wallet, browser, private_key_override, key_type, config } => {
                let addr = if let Some(config) = config {
                    eyre::ensure!(
                        config.version == 0,
                        "address derivation requires a version-zero configuration"
                    );
                    config.derive_account().map_err(ca_error)?
                } else if let Some(pk) = &private_key_override
                    && let Some(key_type) = key_type
                {
                    PqSigningKey::from_hex(key_type, pk)?.address()
                } else if let Some(pk) = private_key_override {
                    raw_wallet(RawWalletOpts { private_key: Some(pk), ..Default::default() })
                        .signer()
                        .await?
                        .address()
                } else if let Some(browser) = browser.run::<alloy_network::Ethereum>().await? {
                    browser.address()
                } else {
                    wallet.signer().await?.address()
                };
                print_scalar(addr.to_checksum(None))?;
            }
            Self::Derive { mnemonic, accounts, insecure } => {
                let format_json = shell::is_json();
                let mut accounts_json = Vec::new();
                for i in 0..accounts.unwrap_or(1) {
                    let wallet = raw_wallet(RawWalletOpts {
                        mnemonic: Some(mnemonic.clone()),
                        mnemonic_index: i as u32,
                        ..Default::default()
                    })
                    .signer()
                    .await?;
                    let WalletSigner::Local(wallet) = wallet else {
                        eyre::bail!("Only local wallets are supported by this command");
                    };

                    let address = wallet.address().to_checksum(None);
                    let private_key = hex::encode_prefixed(wallet.to_bytes());
                    if format_json {
                        accounts_json.push(if insecure {
                            json!({ "address": address, "private_key": private_key })
                        } else {
                            json!({ "address": address })
                        });
                    } else {
                        sh_println!("- Account {i}:")?;
                        if insecure {
                            sh_println!("Address:     {address}")?;
                            sh_println!("Private key: {private_key}\n")?;
                        } else {
                            sh_println!("Address:     {address}\n")?;
                        }
                    }
                }

                if format_json {
                    print_json_success(accounts_json)?;
                }
            }
            Self::PublicKey { wallet, private_key_override } => {
                let wallet = private_key_override
                    .map(|pk| {
                        raw_wallet(RawWalletOpts { private_key: Some(pk), ..Default::default() })
                    })
                    .unwrap_or(wallet)
                    .signer()
                    .await?;
                let WalletSigner::Local(wallet) = wallet else {
                    eyre::bail!("Only local wallets are supported by this command");
                };
                print_scalar(hex::encode_prefixed(wallet.public_key()))?;
            }
            Self::Sign {
                message,
                data,
                from_file,
                no_hash,
                p256,
                key_type,
                wallet,
                browser,
                configurable,
                rpc,
            } => {
                if browser.browser && no_hash {
                    eyre::bail!("Raw hash signing is not supported with a browser wallet");
                }

                let typed_data = data.then(|| parse_typed_data(&message, from_file)).transpose()?;

                let (signature, address) = if let Some(account) = configurable.opts.account {
                    let hash = message_hash(&message, typed_data.as_ref(), no_hash)?;
                    (configurable.sign(account, hash, wallet, &rpc).await?.to_vec(), account)
                } else if p256 || key_type.is_some() {
                    let (flag, name) = match key_type {
                        Some(key_type) => ("--key-type", key_type.to_string()),
                        None => ("--p256", "P-256".to_string()),
                    };
                    let private_key = match wallet.raw.private_key {
                        _ if wallet.raw.interactive => {
                            rpassword::prompt_password(format!("Enter {name} private key: "))?
                        }
                        Some(private_key) => private_key,
                        None => eyre::bail!(
                            "{flag} signs with a raw {name} private key; pass it with \
                             --private-key or --interactive"
                        ),
                    };
                    let hash = B256::from_str(&message).wrap_err("invalid 32-byte hash")?;
                    let sig = match key_type {
                        Some(key_type) => {
                            PqSigningKey::from_hex(key_type, &private_key)?.sign_hash(&hash)
                        }
                        None => sign_p256(&parse_p256_key(&private_key)?, &hash)?,
                    };
                    let address = sig.recover_signer(&hash).map_err(ca_error)?;
                    ensure_from_is_signer(wallet.from, address, false)?;
                    (sig.to_bytes().to_vec(), address)
                } else if let Some(browser) = browser.run::<alloy_network::Ethereum>().await? {
                    ensure_from_is_signer(wallet.from, browser.address(), false)?;
                    let sig = if let Some(typed_data) = &typed_data {
                        browser.sign_dynamic_typed_data(typed_data).await?
                    } else {
                        browser.sign_message(&hex_str_to_bytes(&message)?).await?
                    };
                    (sig.as_bytes().to_vec(), browser.address())
                } else {
                    let from = wallet.from;
                    let wallet = wallet.signer().await?;
                    ensure_from_is_signer(from, wallet.address(), true)?;
                    let sig = if let Some(typed_data) = &typed_data {
                        wallet.sign_dynamic_typed_data(typed_data).await?
                    } else if no_hash {
                        wallet.sign_hash(&hex::decode(&message)?[..].try_into()?).await?
                    } else {
                        wallet.sign_message(&hex_str_to_bytes(&message)?).await?
                    };
                    (sig.as_bytes().to_vec(), wallet.address())
                };

                let signature = hex::encode(signature);
                if shell::verbosity() == 0 {
                    print_scalar(format!("0x{signature}"))?;
                } else if shell::is_json() {
                    print_json_success(json!({
                        "message": message,
                        "address": address,
                        "signature": signature,
                    }))?;
                } else {
                    sh_status!("Successfully signed!")?;
                    sh_status!("   Message: {message}")?;
                    sh_status!("   Address: {address}")?;
                    sh_println!("0x{signature}")?;
                }
            }
            Self::SignAuth { rpc, nonce, chain, force, wallet, address, self_broadcast } => {
                let config = rpc.load_config()?;
                let provider = get_provider(&config)?;
                let chain_id = get_chain(chain.or(config.chain), &provider).await?.id();
                if chain_id == 0 && !force {
                    sh_warn!(
                        "Chain ID 0 creates an EIP-7702 authorization that is valid on every chain."
                    )?;
                    if !confirm_continue()? {
                        return Ok(());
                    }
                }

                let wallet = wallet.signer().await?;
                let nonce = match nonce {
                    Some(nonce) => nonce,
                    // When self-broadcasting, the authorization nonce needs to be +1 because the
                    // transaction itself will consume the current nonce.
                    None => {
                        provider.get_transaction_count(wallet.address()).await?
                            + u64::from(self_broadcast)
                    }
                };
                let auth = Authorization { chain_id: U256::from(chain_id), address, nonce };
                let signature = wallet.sign_hash(&auth.signature_hash()).await?;
                let signed = hex::encode_prefixed(alloy_rlp::encode(auth.into_signed(signature)));

                if shell::verbosity() == 0 {
                    print_scalar(signed)?;
                } else if shell::is_json() {
                    print_json_success(json!({
                        "nonce": nonce,
                        "chain_id": chain_id,
                        "address": wallet.address(),
                        "signature": signed,
                    }))?;
                } else {
                    sh_status!("Successfully signed!")?;
                    sh_status!("   Nonce: {nonce}")?;
                    sh_status!("   Chain ID: {chain_id}")?;
                    sh_status!("   Address: {}", wallet.address())?;
                    sh_println!("{signed}")?;
                }
            }
            Self::Verify { message, signature, address, data, from_file, no_hash, rpc } => {
                let typed_data = data.then(|| parse_typed_data(&message, from_file)).transpose()?;
                let hash = message_hash(&message, typed_data.as_ref(), no_hash)?;
                if !signature::verify(address, hash, signature, &rpc).await? {
                    eyre::bail!("Validation failed. Address {address} did not sign this message.");
                }
                if shell::is_json() {
                    print_json_success(json!({"address": address, "result": true}))?;
                } else {
                    sh_println!("Validation succeeded. Address {address} signed this message.")?;
                }
            }
            Self::Import {
                account_name,
                keystore_dir,
                unsafe_password,
                touch_id,
                raw_wallet_options,
            } => {
                ensure_touch_id_available(touch_id)?;
                ensure_account_name_available(&account_name)?;
                let dir = resolve_keystore_dir(keystore_dir)?;
                fs::create_dir_all(&dir)?;

                let keystore_path = dir.join(&account_name);
                if keystore_path.exists() {
                    eyre::bail!("Keystore file already exists at {}", keystore_path.display());
                }
                if touch_id {
                    ensure_touch_id_sidecar_available(&keystore_path)?;
                }

                let Some(WalletSigner::Local(wallet)) = raw_wallet_options.signer()? else {
                    eyre::bail!(
                        "\
Did you set a private key or mnemonic?
Run `cast wallet import --help` and use the corresponding CLI
flag to set your key via:
--private-key, --mnemonic-path or --interactive."
                    );
                };

                let password = password_or_prompt(unsafe_password, "Enter password: ")?;
                let (wallet, _) = write_owner_only_keystore(&keystore_path, || {
                    PrivateKeySigner::encrypt_keystore(
                        dir,
                        &mut thread_rng(),
                        wallet.to_bytes(),
                        &password,
                        Some(&account_name),
                    )
                })?;
                let address = wallet.address();
                // An imported key is not linked to a configurable account; drop a link that a
                // removed keystore of the same name left.
                unlink_keystore(&keystore_path)?;

                if touch_id {
                    let action = format!("keystore was imported at {}", keystore_path.display());
                    enroll_new_keystore(&keystore_path, &password, &action, 0)?;
                }

                if shell::is_json() {
                    let mut result = json!({"account": account_name, "address": address});
                    if touch_id {
                        result["touch_id"] = json!(true);
                    }
                    print_json_success(result)?;
                } else {
                    sh_println!(
                        "{}",
                        format!(
                            "`{account_name}` keystore was saved successfully. Address: {address:?}"
                        )
                        .green()
                    )?;
                    if touch_id {
                        sh_status!("{TOUCH_ID_ENROLLED_STATUS}")?;
                    }
                }
            }
            Self::List(cmd) => {
                cmd.run().await?;
            }
            Self::Session(args) => {
                args.run().await?;
            }
            Self::TouchId(args) => {
                args.run()?;
            }
            Self::Owners(args) => {
                args.run().await?;
            }
            Self::Upgrade(args) => {
                args.run().await?;
            }
            Self::Assemble(args) => {
                args.run().await?;
            }
            Self::Remove { name, dir, unsafe_password } => {
                let keystore_path = existing_keystore_path(&name, dir)?;
                let password = password_or_prompt(unsafe_password, "Enter password: ")?;
                if PrivateKeySigner::decrypt_keystore(&keystore_path, password).is_err() {
                    eyre::bail!("Invalid password - wallet removal cancelled");
                }

                remove_touch_id_sidecar(&keystore_path)?;
                unlink_keystore(&keystore_path)?;
                std::fs::remove_file(&keystore_path).wrap_err_with(|| {
                    format!("Failed to remove keystore file at {}", keystore_path.display())
                })?;

                if shell::is_json() {
                    print_json_success(json!({"account": name, "removed": true}))?;
                } else {
                    sh_println!(
                        "{}",
                        format!("`{name}` keystore was removed successfully.").green()
                    )?;
                }
            }
            Self::PrivateKey {
                wallet,
                mnemonic_override,
                mnemonic_index_or_derivation_path_override,
            } => {
                let (index_override, derivation_path_override) =
                    match mnemonic_index_or_derivation_path_override {
                        Some(value) => match value.parse::<u32>() {
                            Ok(index) => (Some(index), None),
                            Err(_) => (None, Some(value)),
                        },
                        None => (None, None),
                    };
                let wallet = WalletOpts {
                    raw: RawWalletOpts {
                        mnemonic: mnemonic_override.or(wallet.raw.mnemonic),
                        mnemonic_index: index_override.unwrap_or(wallet.raw.mnemonic_index),
                        hd_path: derivation_path_override.or(wallet.raw.hd_path),
                        ..wallet.raw
                    },
                    ..wallet
                }
                .signer()
                .await?;
                let WalletSigner::Local(wallet) = wallet else {
                    eyre::bail!("Only local wallets are supported by this command.");
                };

                let private_key = hex::encode_prefixed(wallet.to_bytes());
                if shell::verbosity() == 0 {
                    print_scalar(private_key)?;
                } else if shell::is_json() {
                    print_json_success(json!({
                        "address": wallet.address(),
                        "private_key": private_key,
                    }))?;
                } else {
                    sh_println!("Address:     {}", wallet.address())?;
                    sh_println!("Private key: {private_key}")?;
                }
            }
            Self::DecryptKeystore { account_name, keystore_dir, unsafe_password } => {
                let keypath = existing_keystore_path(&account_name, keystore_dir)?;
                let password = password_or_prompt(unsafe_password, "Enter password: ")?;
                let wallet = PrivateKeySigner::decrypt_keystore(keypath, password)?;

                let private_key = wallet.to_bytes();
                if shell::is_json() {
                    print_json_success(
                        json!({"account": account_name, "private_key": private_key}),
                    )?;
                } else {
                    sh_println!(
                        "{}",
                        format!("{account_name}'s private key is: {private_key}").green()
                    )?;
                }
            }
            Self::ChangePassword {
                account_name,
                keystore_dir,
                unsafe_password,
                unsafe_new_password,
            } => {
                let keypath = existing_keystore_path(&account_name, keystore_dir)?;
                let sidecar = touch_id_sidecar_path(&keypath);

                let touch_id_enrolled = match touch_id_sidecar_state(&sidecar)? {
                    TouchIdSidecarState::Missing => false,
                    TouchIdSidecarState::Recognized => true,
                    TouchIdSidecarState::Keystore => {
                        eyre::bail!(
                            "refusing to change the password because {} is an existing keystore",
                            sidecar.display()
                        );
                    }
                    TouchIdSidecarState::Unknown => {
                        // Preserve useful structured errors such as UnsupportedVersion.
                        #[cfg(all(target_os = "macos", feature = "touch-id"))]
                        foundry_wallets::touch_id::policy(&keypath)?;

                        // Never continue after an Unknown classification, even if another
                        // parser happens to accept the file.
                        eyre::bail!(
                            "refusing to change the password because {} exists and is not a recognized Touch ID sidecar",
                            sidecar.display()
                        );
                    }
                };

                #[cfg(all(target_os = "macos", feature = "touch-id"))]
                let touch_id_policy = touch_id_enrolled
                    .then(|| foundry_wallets::touch_id::policy(&keypath))
                    .transpose()?;

                let current_password =
                    password_or_prompt(unsafe_password, "Enter current password: ")?;
                // decrypt the keystore to verify the current password and get the private key
                let wallet = PrivateKeySigner::decrypt_keystore(&keypath, current_password.clone())
                    .map_err(|_| eyre::eyre!("Invalid password - password change cancelled"))?;

                let new_password = password_or_prompt(unsafe_new_password, "Enter new password: ")?;
                if current_password == new_password {
                    eyre::bail!("New password cannot be the same as the current password");
                }

                let (wallet, _) = write_owner_only_keystore(&keypath, || {
                    PrivateKeySigner::encrypt_keystore(
                        keypath.parent().unwrap_or(Path::new("")),
                        &mut thread_rng(),
                        wallet.to_bytes(),
                        &new_password,
                        Some(&account_name),
                    )
                })?;

                #[cfg(all(target_os = "macos", feature = "touch-id"))]
                if let Some(policy) = touch_id_policy {
                    foundry_wallets::touch_id::enroll(&keypath, &new_password, policy).map_err(
                        |error| {
                            touch_id_enrollment_failure(
                                &keypath,
                                &format!(
                                    "password for keystore `{account_name}` was changed at {}",
                                    keypath.display()
                                ),
                                error,
                            )
                        },
                    )?;
                }

                #[cfg(not(all(target_os = "macos", feature = "touch-id")))]
                if touch_id_enrolled {
                    match remove_touch_id_sidecar(&keypath) {
                        Ok(true) => {
                            sh_warn!(
                                "Removed the stale Touch ID enrollment after changing the password"
                            )?;
                        }
                        Ok(false) => {}
                        Err(cleanup_error) => {
                            eyre::bail!(
                                "password changed, but Touch ID sidecar cleanup failed: {cleanup_error}. The new password is valid; remove {} manually",
                                sidecar.display()
                            );
                        }
                    }
                }

                let address = wallet.address();
                if shell::is_json() {
                    print_json_success(json!({"account": account_name, "address": address}))?;
                } else {
                    sh_println!(
                        "{}",
                        format!(
                            "Password for keystore `{account_name}` was changed successfully. Address: {address:?}"
                        )
                        .green()
                    )?;
                }
            }
        };

        Ok(())
    }
}

const TOUCH_ID_ENROLLED_STATUS: &str =
    "Touch ID-assisted unlock enrolled; password-based unlock remains available.";

/// Creates `number` encrypted keystores in `dir`, returning their JSON records in JSON mode.
fn new_keystores(
    dir: &Path,
    account_name: Option<&str>,
    unsafe_password: Option<String>,
    number: u32,
    force: bool,
    touch_id: bool,
    configurable: bool,
) -> Result<Vec<Value>> {
    let password = password_or_prompt(unsafe_password, "Enter secret: ")?;
    let names = (0..number)
        .map(|i| account_name.map(|name| indexed_account_name(name, number, i)))
        .collect::<Vec<_>>();

    if touch_id {
        for name in names.iter().flatten() {
            ensure_touch_id_sidecar_available(&dir.join(name))?;
        }
    }
    // A link must not replace a keystore that an earlier version created under its name.
    if configurable {
        for name in names.iter().flatten() {
            ensure_link_available(&dir.join(name))?;
        }
    }

    // Prevent accidental overwriting: check all target files upfront.
    if !force {
        let existing =
            names.iter().flatten().filter(|name| dir.join(name).exists()).collect::<Vec<_>>();
        if !existing.is_empty() {
            sh_eprintln!("The following keystore file(s) already exist:")?;
            for file in &existing {
                sh_eprintln!("   - {file}")?;
            }
            let input: String = foundry_common::prompt!(
                "\nDo you want to overwrite all {} file(s)? [y/N]: ",
                existing.len()
            )?;
            if !input.trim().eq_ignore_ascii_case("y") {
                eyre::bail!("Operation cancelled. No keystores were modified.");
            }
        }
    }

    let mut rng = thread_rng();
    let mut json_values = Vec::new();
    for (i, name) in names.iter().enumerate() {
        // Pick the file name up front, so the file can be created owner-only before the key is
        // written. Unnamed keystores keep the library's UUID naming.
        let name = name.clone().unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
        let keystore_path = dir.join(&name);
        let (wallet, _) = write_owner_only_keystore(&keystore_path, || {
            PrivateKeySigner::new_keystore(dir, &mut rng, &password, Some(name.as_str()))
        })?;

        if touch_id {
            let action = format!("keystore was created at {}", keystore_path.display());
            enroll_new_keystore(&keystore_path, &password, &action, i)?;
        }

        let owner = wallet.address().to_checksum(None);
        let account = new_account(wallet.address(), configurable)?;
        // Link the keystore to its configurable account, so that `--account` sends from it, and
        // drop a link that an overwritten keystore left.
        if configurable {
            link_keystore(&keystore_path, wallet.address())?;
        } else {
            unlink_keystore(&keystore_path)?;
        }
        if shell::is_json() {
            let mut result = json!({
                "address": account.as_deref().unwrap_or(&owner),
                "public_key": hex::encode_prefixed(wallet.public_key()),
                "path": format!("{}", keystore_path.display()),
            });
            if account.is_some() {
                result["owner"] = json!(owner);
            }
            if touch_id {
                result["touch_id"] = json!(true);
            }
            json_values.push(result);
        } else {
            sh_status!("Created new encrypted keystore file: {}", keystore_path.display())?;
            if touch_id {
                sh_status!("{TOUCH_ID_ENROLLED_STATUS}")?;
            }
            print_new_addresses(&owner, account.as_deref(), "Address:    ", "Owner key:  ")?;
            if shell::verbosity() > 0 {
                sh_status!("Public key: {}", hex::encode_prefixed(wallet.public_key()))?;
            }
            // The machine-readable stdout record duplicates the prose above when stdout is an
            // interactive terminal.
            if !shell::is_out_tty() {
                match &account {
                    Some(account) => sh_println!("{account}\t{owner}")?,
                    None => sh_println!("{owner}")?,
                }
            }
        }
    }
    Ok(json_values)
}

/// Generates `number` random keypairs, returning their JSON records in JSON mode.
///
/// With `configurable`, each key is the only owner of a Tempo configurable account, whose address
/// leads the record.
fn new_keypairs(
    number: u32,
    key_type: Option<PqKeyType>,
    configurable: bool,
) -> Result<Vec<Value>> {
    let mut rng = thread_rng();
    let mut json_values = Vec::new();
    for _ in 0..number {
        let (address, public_key, private_key) = match key_type {
            Some(key_type) => {
                let key = PqSigningKey::random(key_type);
                (key.address(), key.public_key(), key.private_key().to_string())
            }
            None => {
                let wallet = PrivateKeySigner::random_with(&mut rng);
                let private_key = hex::encode_prefixed(wallet.to_bytes());
                (wallet.address(), wallet.public_key().into(), private_key)
            }
        };
        let owner = address.to_checksum(None);
        let account = new_account(address, configurable)?;
        if shell::is_json() {
            let mut result = json!({
                "address": account.as_deref().unwrap_or(&owner),
                "public_key": public_key,
                "private_key": private_key,
            });
            if let Some(key_type) = key_type {
                result["key_type"] = json!(key_type.to_string());
            }
            if account.is_some() {
                result["owner"] = json!(owner);
            }
            json_values.push(result);
        } else {
            if account.is_some() {
                sh_status!("Successfully created new Tempo configurable account.")?;
            } else {
                sh_status!("Successfully created new keypair.")?;
            }
            print_new_addresses(&owner, account.as_deref(), "Address:     ", "Owner key:   ")?;
            if let Some(key_type) = key_type {
                sh_status!("Key type:    {key_type}")?;
            }
            if shell::verbosity() > 0 {
                sh_status!("Public key:  {public_key}")?;
            }
            sh_status!("Private key: {private_key}")?;
            // The machine-readable stdout record duplicates the prose above when stdout is an
            // interactive terminal. A configurable account appends its owner key's address.
            if !shell::is_out_tty() {
                match &account {
                    Some(account) => sh_println!("{account}\t{private_key}\t{owner}")?,
                    None => sh_println!("{owner}\t{private_key}")?,
                }
            }
        }
    }
    Ok(json_values)
}

/// Returns the checksummed address of the configurable account that `owner` alone controls when
/// `configurable` is set.
fn new_account(owner: Address, configurable: bool) -> Result<Option<String>> {
    configurable
        .then(|| {
            Ok(foundry_common::tempo::configurable_account::single_owner_account(owner)?
                .to_checksum(None))
        })
        .transpose()
}

/// Prints the address of a new wallet: the account and its owner key for a configurable account.
fn print_new_addresses(
    owner: &str,
    account: Option<&str>,
    address_label: &str,
    owner_label: &str,
) -> Result<()> {
    match account {
        Some(account) => {
            sh_status!("{address_label}{account}")?;
            sh_status!("{owner_label}{owner}")?;
        }
        None => sh_status!("{address_label}{owner}")?,
    }
    Ok(())
}

fn raw_wallet(raw: RawWalletOpts) -> WalletOpts {
    WalletOpts { raw, ..Default::default() }
}

/// Parses EIP-712 typed data from a JSON string, or from the file it names when `from_file`.
fn parse_typed_data(message: &str, from_file: bool) -> Result<TypedData> {
    if from_file { Ok(fs::read_json_file(Path::new(message))?) } else { Ok(parse_json(message)?) }
}

/// Strips the 0x prefix from a hex string and decodes it to bytes.
///
/// Treats the string as raw bytes if it doesn't start with 0x.
fn hex_str_to_bytes(s: &str) -> Result<Vec<u8>> {
    Ok(match s.strip_prefix("0x") {
        Some(data) => hex::decode(data).wrap_err("Could not decode 0x-prefixed string.")?,
        None => s.as_bytes().to_vec(),
    })
}

/// Returns `password` when given, otherwise prompts for it on the terminal.
fn password_or_prompt(password: Option<String>, prompt: &str) -> Result<String> {
    match password {
        Some(password) => Ok(password),
        None => Ok(rpassword::prompt_password(prompt)?),
    }
}

/// Resolves the directory for `cast wallet new`.
///
/// A bare name that does not exist relative to the current directory is rewritten into
/// `account_name` and stored in the default keystore directory, matching
/// `cast wallet import <name>`. Path-like values and probe failures other than `NotFound` still
/// error.
fn resolve_new_dir(path: String, account_name: &mut Option<String>) -> Result<PathBuf> {
    // Probe the relative path instead of canonicalizing it: canonicalization also resolves the
    // current directory, which fails with `EPERM`/`EACCES` when one of its ancestors is not
    // accessible (e.g. macOS privacy-protected folders).
    if account_name.is_none()
        && is_bare_account_name(&path)
        && matches!(Path::new(&path).try_exists(), Ok(false))
    {
        *account_name = Some(path);
        let dir = resolve_keystore_dir(None)?;
        fs::create_dir_all(&dir)?;
        return Ok(dir);
    }

    match canonicalize_path(&path) {
        Ok(dir) if dir.is_dir() => Ok(dir),
        Ok(dir) => eyre::bail!("`{}` is not a directory", dir.display()),
        Err(e) => eyre::bail!(
            "If you specified a directory, please make sure it exists, or create it before running `cast wallet new <DIR>`.\n{path} is not a directory.\nError: {e}"
        ),
    }
}

/// Returns true when `value` is a bare keystore account name rather than a filesystem path.
///
/// Path-like values (`.`, `..`, anything containing a separator or `:`, including Windows
/// prefixes such as `C:foo` and ADS names such as `foo:bar`) stay on the existing
/// directory-resolution path for `cast wallet new`.
fn is_bare_account_name(value: &str) -> bool {
    !value.is_empty()
        && value != "."
        && value != ".."
        && !value.contains('/')
        && !value.contains('\\')
        // `C:foo` is a drive-relative path; `foo:bar` is an alternate data stream on
        // Windows. Joining either can write outside the default keystore directory
        // or hide the keystore in a stream so listing/loading miss it.
        && !value.contains(':')
}

/// Resolves the keystore directory, defaulting to `~/.foundry/keystores`.
fn resolve_keystore_dir(dir: Option<String>) -> Result<PathBuf> {
    match dir {
        Some(dir) => Ok(PathBuf::from(dir)),
        None => Config::foundry_keystores_dir()
            .ok_or_else(|| eyre::eyre!("Could not find the default keystore directory.")),
    }
}

/// Validates `account_name` and resolves its existing keystore file in `dir`.
fn existing_keystore_path(account_name: &str, dir: Option<String>) -> Result<PathBuf> {
    ensure_account_name_available(account_name)?;
    let keystore_path = resolve_keystore_dir(dir)?.join(account_name);
    if !keystore_path.exists() {
        eyre::bail!("Keystore file does not exist at {}", keystore_path.display());
    }
    Ok(keystore_path)
}

fn ensure_touch_id_available(touch_id: bool) -> Result<()> {
    if !touch_id {
        return Ok(());
    }

    #[cfg(all(target_os = "macos", feature = "touch-id"))]
    {
        if !foundry_wallets::touch_id::is_available() {
            eyre::bail!("Touch ID is unavailable on this Mac");
        }
        Ok(())
    }

    #[cfg(not(all(target_os = "macos", feature = "touch-id")))]
    eyre::bail!("`--touch-id` requires macOS and a cast build with the `touch-id` feature");
}

const TOUCH_ID_SIDECAR_SUFFIX: &str = ".touchid";

fn ensure_account_name_available(name: &str) -> Result<()> {
    let file_name = Path::new(name).file_name().and_then(|s| s.to_str());
    if name.is_empty() || name.contains('\\') || file_name != Some(name) {
        eyre::bail!("account name must be a single path segment");
    }
    for suffix in [TOUCH_ID_SIDECAR_SUFFIX, LINKED_ACCOUNT_SUFFIX] {
        if name.ends_with(suffix) {
            eyre::bail!("account names ending in `{suffix}` are reserved");
        }
    }
    Ok(())
}

fn touch_id_sidecar_path(keystore_path: &Path) -> PathBuf {
    let mut path = OsString::from(keystore_path.as_os_str());
    path.push(TOUCH_ID_SIDECAR_SUFFIX);
    path.into()
}

/// Classification of a file at a `.touchid` path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TouchIdSidecarState {
    /// No filesystem entry exists at the path.
    Missing,
    /// The file strictly matches the currently supported Touch ID sidecar schema.
    Recognized,
    /// The file is an Ethereum keystore.
    Keystore,
    /// Anything else: malformed JSON, empty object, array, unrelated object,
    /// unsupported sidecar version, unknown policy, invalid hex, empty payload,
    /// truncated sealed payload, invalid X9.63 prefix, or future sidecar format.
    Unknown,
}

/// The only sidecar version this Cast release understands.
const TOUCH_ID_SIDECAR_VERSION: u32 = 1;

/// Minimum encoded ciphertext payload:
/// 65-byte P-256 X9.63 public key + 12-byte ChaChaPoly nonce + 16-byte tag.
///
/// The encrypted password itself may be empty, so 93 bytes is the true minimum.
const TOUCH_ID_SEALED_PASSWORD_MIN_LEN: usize = 65 + 12 + 16;

/// X9.63 prefix for an uncompressed P-256 public key.
const TOUCH_ID_X963_UNCOMPRESSED_PREFIX: u8 = 0x04;

/// Strict deserialization-only representation of the persisted sidecar format.
///
/// Uses `deny_unknown_fields` so that any unrecognized field (e.g. from a
/// future sidecar version) causes a parse failure, which maps to `Unknown`.
///
/// This duplicates `foundry_wallets::touch_id` on purpose: that module only exists on macOS
/// builds with the `touch-id` feature, while sidecar files must be classified everywhere.
#[derive(Debug, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct TouchIdSidecarWire {
    version: u32,
    policy: TouchIdPolicyWire,
    se_key: String,
    sealed_password: String,
}

impl TouchIdSidecarWire {
    /// Whether this is a supported sidecar with plausible payload bytes: `se_key` is non-empty
    /// hex and `sealed_password` is hex of at least 93 bytes starting with 0x04.
    fn is_recognized(&self) -> bool {
        self.version == TOUCH_ID_SIDECAR_VERSION
            && hex::decode(&self.se_key).is_ok_and(|se_key| !se_key.is_empty())
            && hex::decode(&self.sealed_password).is_ok_and(|sealed| {
                sealed.len() >= TOUCH_ID_SEALED_PASSWORD_MIN_LEN
                    && sealed.first() == Some(&TOUCH_ID_X963_UNCOMPRESSED_PREFIX)
            })
    }
}

/// The policy values currently recognised by this Cast release.
#[derive(Clone, Copy, Debug, serde::Deserialize)]
#[serde(rename_all = "kebab-case")]
enum TouchIdPolicyWire {
    UserPresence,
    CurrentBiometry,
}

impl TouchIdPolicyWire {
    const fn as_str(self) -> &'static str {
        match self {
            Self::UserPresence => "user-presence",
            Self::CurrentBiometry => "current-biometry",
        }
    }
}

/// Returns the state of the file at `path` with respect to the Touch ID sidecar schema.
///
/// Classification order:
/// 1. Not found → `Missing`
/// 2. Has both `version` and `crypto`/`Crypto` fields → `Keystore`
/// 3. Parses strictly as a v1 Touch ID sidecar + plausible payload → `Recognized`
/// 4. Everything else → `Unknown`
fn touch_id_sidecar_state(path: &Path) -> Result<TouchIdSidecarState> {
    let value = match fs::read_json_file::<Value>(path) {
        Ok(v) => v,
        Err(FsPathError::Read { source, .. }) if source.kind() == std::io::ErrorKind::NotFound => {
            return Ok(TouchIdSidecarState::Missing);
        }
        Err(e) => return Err(e.into()),
    };

    if value.get("version").is_some()
        && (value.get("crypto").is_some() || value.get("Crypto").is_some())
    {
        return Ok(TouchIdSidecarState::Keystore);
    }

    Ok(match serde_json::from_value::<TouchIdSidecarWire>(value) {
        Ok(wire) if wire.is_recognized() => TouchIdSidecarState::Recognized,
        _ => TouchIdSidecarState::Unknown,
    })
}

fn touch_id_sidecar_policy(path: &Path) -> Result<TouchIdPolicyWire> {
    let value = fs::read_json_file::<Value>(path)?;
    let wire = serde_json::from_value::<TouchIdSidecarWire>(value)
        .wrap_err_with(|| format!("failed to parse Touch ID sidecar at {}", path.display()))?;
    if !wire.is_recognized() {
        eyre::bail!("{} is not a recognized Touch ID sidecar", path.display());
    }
    Ok(wire.policy)
}

fn is_touch_id_sidecar(path: &Path) -> Result<bool> {
    let is_sidecar_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| name.ends_with(TOUCH_ID_SIDECAR_SUFFIX));
    Ok(is_sidecar_name && touch_id_sidecar_state(path)? == TouchIdSidecarState::Recognized)
}

fn ensure_touch_id_sidecar_available(keystore_path: &Path) -> Result<()> {
    let sidecar = touch_id_sidecar_path(keystore_path);
    match touch_id_sidecar_state(&sidecar)? {
        TouchIdSidecarState::Missing | TouchIdSidecarState::Recognized => Ok(()),
        TouchIdSidecarState::Keystore => {
            eyre::bail!(
                "refusing Touch ID enrollment because {} is an existing keystore",
                sidecar.display()
            );
        }
        TouchIdSidecarState::Unknown => {
            eyre::bail!(
                "refusing Touch ID enrollment because {} already exists and is not a recognized Touch ID sidecar",
                sidecar.display()
            );
        }
    }
}

/// The signing hash of EIP-712 typed data, a raw digest, or an EIP-191 message.
fn message_hash(message: &str, typed_data: Option<&TypedData>, no_hash: bool) -> Result<B256> {
    Ok(if let Some(typed_data) = typed_data {
        typed_data.eip712_signing_hash()?
    } else if no_hash {
        message.parse().wrap_err("invalid 32-byte hash")?
    } else {
        eip191_hash_message(hex_str_to_bytes(message)?)
    })
}

fn indexed_account_name(base: &str, number: u32, index: u32) -> String {
    if number == 1 { base.to_string() } else { format!("{base}_{}", index + 1) }
}

/// Runs `write`, which writes a keystore to `path`, so that the file is owner-only (0600) before
/// any key material reaches it.
///
/// The keystore library writes with `File::create`, which uses the default mode (0644 under a
/// typical umask) for a new file and keeps the mode of an existing one. So the file is created or
/// restricted to 0600 first, and the library then truncates and fills it without changing that.
/// An existing file is not truncated here, so a failed `chmod` leaves it intact. If the `chmod` or
/// the write fails, a file created here is removed again.
fn write_owner_only_keystore<T, E>(
    path: &Path,
    write: impl FnOnce() -> std::result::Result<T, E>,
) -> Result<T>
where
    E: Into<eyre::Report>,
{
    #[cfg(unix)]
    {
        let created = !path.exists();
        let file = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .open(path)
            .wrap_err_with(|| format!("failed to open keystore file {}", path.display()))?;
        let result = file
            .set_permissions(std::fs::Permissions::from_mode(0o600))
            .wrap_err_with(|| {
                format!("failed to restrict permissions of keystore {}", path.display())
            })
            .and_then(|()| write().map_err(Into::into));
        if result.is_err() && created {
            let _ = std::fs::remove_file(path);
        }
        result
    }

    #[cfg(not(unix))]
    {
        let _ = path;
        write().map_err(Into::into)
    }
}

fn remove_touch_id_sidecar(keystore_path: &Path) -> Result<bool> {
    let sidecar = touch_id_sidecar_path(keystore_path);
    match touch_id_sidecar_state(&sidecar)? {
        TouchIdSidecarState::Missing => Ok(false),
        TouchIdSidecarState::Recognized => match std::fs::remove_file(&sidecar) {
            Ok(()) => Ok(true),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(error) => Err(error).wrap_err_with(|| {
                format!("Failed to remove Touch ID sidecar at {}", sidecar.display())
            }),
        },
        TouchIdSidecarState::Keystore => {
            eyre::bail!("refusing to remove existing keystore at {}", sidecar.display());
        }
        TouchIdSidecarState::Unknown => {
            eyre::bail!(
                "refusing to remove {} because it is not a recognized Touch ID sidecar",
                sidecar.display()
            );
        }
    }
}

/// Enrolls a freshly written keystore for Touch ID with the default policy.
///
/// `completed_action` describes the keystore write that already succeeded; `index` is the
/// keystore's position in a `cast wallet new --number` batch.
#[cfg(all(target_os = "macos", feature = "touch-id"))]
fn enroll_new_keystore(
    keystore_path: &Path,
    password: &str,
    completed_action: &str,
    index: usize,
) -> Result<()> {
    ensure_touch_id_sidecar_available(keystore_path).map_err(|e| {
        eyre::eyre!(
            "{completed_action}, but Touch ID enrollment preflight failed: {e}. The sidecar was left untouched and must be resolved manually before password-prompt fallback is reliable"
        )
    })?;
    foundry_wallets::touch_id::enroll(
        keystore_path,
        password,
        foundry_wallets::touch_id::Policy::default(),
    )
    .map_err(|error| {
        let note = if index == 0 { "" } else { " (earlier batch keystores were not rolled back)" };
        touch_id_enrollment_failure(keystore_path, &format!("{completed_action}{note}"), error)
    })
}

/// Unreachable in practice: [`ensure_touch_id_available`] rejects `--touch-id` on this platform.
#[cfg(not(all(target_os = "macos", feature = "touch-id")))]
const fn enroll_new_keystore(_: &Path, _: &str, _: &str, _: usize) -> Result<()> {
    Ok(())
}

#[cfg(all(target_os = "macos", feature = "touch-id"))]
fn touch_id_enrollment_failure(
    keystore_path: &Path,
    completed_action: &str,
    enrollment_error: impl std::fmt::Display,
) -> eyre::Report {
    match remove_touch_id_sidecar(keystore_path) {
        Ok(true) => eyre::eyre!(
            "{completed_action}, but Touch ID enrollment failed: {enrollment_error}. The stale Touch ID sidecar was removed; password-prompt fallback remains available"
        ),
        Ok(false) => eyre::eyre!(
            "{completed_action}, but Touch ID enrollment failed: {enrollment_error}. No stale Touch ID sidecar remained; password-prompt fallback remains available"
        ),
        Err(cleanup_error) => eyre::eyre!(
            "{completed_action}, but Touch ID enrollment failed: {enrollment_error}. The stale sidecar could not be removed: {cleanup_error}. Remove {} manually before password-prompt fallback is possible",
            touch_id_sidecar_path(keystore_path).display()
        ),
    }
}

/// Fails unless the sender `from` (from `--from` or `ETH_FROM`), if any, is the `signer`. With
/// `configurable`, the error also points to `--tempo.configurable-account`, which the signer
/// allows.
fn ensure_from_is_signer(from: Option<Address>, signer: Address, configurable: bool) -> Result<()> {
    if let Some(from) = from
        && from != signer
    {
        let account = if configurable {
            format!(
                ", or --tempo.configurable-account {from} to sign as that Tempo configurable account"
            )
        } else {
            String::new()
        };
        eyre::bail!(
            "sender {from} (--from or ETH_FROM) is not the signer {signer}; unset ETH_FROM or pass \
             --from {signer} to sign as the signer{account}"
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy_primitives::{Signature, address};

    fn sidecar_json(version: u32, policy: &str, se_key: &str, sealed_password: &str) -> String {
        json!({
            "version": version,
            "policy": policy,
            "se_key": se_key,
            "sealed_password": sealed_password,
        })
        .to_string()
    }

    fn sealed_password(prefix: &str, len: usize) -> String {
        format!("{prefix}{}", "00".repeat(len - 1))
    }

    #[test]
    fn recovers_signer_for_each_message_kind() {
        let address = address!("0x7E5F4552091A69125d5DfCb7b8C2659029395Bdf"); // private key = 1

        let prehash = alloy_primitives::keccak256("hello");
        let signature = Signature::from_str("433ec3d37e4f1253df15e2dea412fed8e915737730f74b3dfb1353268f932ef5557c9158e0b34bce39de28d11797b42e9b1acb2749230885fe075aedc3e491a41b").unwrap();
        assert_eq!(
            signature
                .recover_address_from_prehash(
                    &message_hash(&hex::encode(prehash), None, true).unwrap()
                )
                .unwrap(),
            address
        );

        let typed_data = r#"{"domain":{"name":"Test","version":"1","chainId":1,"verifyingContract":"0xDeaDbeefdEAdbeefdEadbEEFdeadbeEFdEaDbeeF"},"message":{"value":123},"primaryType":"Data","types":{"Data":[{"name":"value","type":"uint256"}]}}"#;
        let signature = Signature::from_str("0285ff83b93bd01c14e201943af7454fe2bc6c98be707a73888c397d6ae3b0b92f73ca559f81cbb19fe4e0f1dc4105bd7b647c6a84b033057977cf2ec982daf71b").unwrap();
        let hash =
            message_hash(typed_data, Some(&parse_typed_data(typed_data, false).unwrap()), false)
                .unwrap();
        assert_eq!(signature.recover_address_from_prehash(&hash).unwrap(), address);
    }

    #[test]
    fn new_keystores_preflight_every_touch_id_sidecar() {
        let dir = tempfile::tempdir().unwrap();
        let sidecar = dir.path().join("batch_2.touchid");
        std::fs::write(&sidecar, r#"{"version":3,"crypto":{}}"#).unwrap();

        let error =
            new_keystores(dir.path(), Some("batch"), Some("pw".into()), 2, false, true, false)
                .unwrap_err();
        assert_eq!(
            error.to_string(),
            format!(
                "refusing Touch ID enrollment because {} is an existing keystore",
                sidecar.display()
            )
        );
        assert!(!dir.path().join("batch_1").exists());
    }

    #[test]
    fn classifies_touch_id_sidecars() {
        use TouchIdSidecarState::*;

        let valid_sealed = sealed_password("04", TOUCH_ID_SEALED_PASSWORD_MIN_LEN);
        let cases = [
            (None, Missing),
            (Some(sidecar_json(1, "user-presence", "aa", &valid_sealed)), Recognized),
            (Some(sidecar_json(1, "current-biometry", "aa", &valid_sealed)), Recognized),
            (Some(r#"{"version":3,"crypto":{}}"#.to_string()), Keystore),
            (Some(r#"{"version":3,"Crypto":{}}"#.to_string()), Keystore),
            (Some("{}".to_string()), Unknown),
            (Some("[]".to_string()), Unknown),
            (Some(r#"{"application":"unrelated"}"#.to_string()), Unknown),
            // unsupported version
            (Some(sidecar_json(2, "user-presence", "aa", &valid_sealed)), Unknown),
            // unknown field is rejected by `deny_unknown_fields`
            (
                Some(
                    json!({
                        "version": 1,
                        "policy": "user-presence",
                        "se_key": "aa",
                        "sealed_password": valid_sealed,
                        "future_field": true
                    })
                    .to_string(),
                ),
                Unknown,
            ),
            (Some(sidecar_json(1, "future-policy", "aa", &valid_sealed)), Unknown),
            // invalid payloads
            (Some(sidecar_json(1, "user-presence", "", &valid_sealed)), Unknown),
            (Some(sidecar_json(1, "user-presence", "zz", &valid_sealed)), Unknown),
            (Some(sidecar_json(1, "user-presence", "aa", "")), Unknown),
            (Some(sidecar_json(1, "user-presence", "aa", "zz")), Unknown),
            (
                Some(sidecar_json(
                    1,
                    "user-presence",
                    "aa",
                    &sealed_password("04", TOUCH_ID_SEALED_PASSWORD_MIN_LEN - 1),
                )),
                Unknown,
            ),
            (
                Some(sidecar_json(
                    1,
                    "user-presence",
                    "aa",
                    &sealed_password("03", TOUCH_ID_SEALED_PASSWORD_MIN_LEN),
                )),
                Unknown,
            ),
        ];

        for (content, expected) in cases {
            let dir = tempfile::tempdir().unwrap();
            let keystore = dir.path().join("account");
            let sidecar = touch_id_sidecar_path(&keystore);
            if let Some(content) = &content {
                std::fs::write(&sidecar, content).unwrap();
            }

            assert_eq!(touch_id_sidecar_state(&sidecar).unwrap(), expected, "{content:?}");
            assert_eq!(is_touch_id_sidecar(&sidecar).unwrap(), expected == Recognized);

            // Enrollment preflight and removal only ever touch recognized sidecars.
            let preflight = ensure_touch_id_sidecar_available(&keystore);
            let removal = remove_touch_id_sidecar(&keystore);
            match expected {
                Missing => {
                    preflight.unwrap();
                    assert!(!removal.unwrap());
                }
                Recognized => {
                    preflight.unwrap();
                    assert!(removal.unwrap());
                    assert!(!sidecar.exists());
                }
                Keystore => {
                    let err = preflight.unwrap_err().to_string();
                    assert!(err.contains("is an existing keystore"), "{err}");
                    let err = removal.unwrap_err().to_string();
                    assert!(err.contains("refusing to remove existing keystore"), "{err}");
                }
                Unknown => {
                    for err in [preflight.unwrap_err(), removal.unwrap_err()] {
                        let err = err.to_string();
                        assert!(err.contains("is not a recognized Touch ID sidecar"), "{err}");
                    }
                }
            }
            if expected != Recognized {
                assert_eq!(
                    std::fs::read_to_string(&sidecar).ok(),
                    content,
                    "file must be untouched"
                );
            }
        }
    }

    #[test]
    fn malformed_json_propagates_error() {
        let dir = tempfile::tempdir().unwrap();
        let sidecar = dir.path().join("account.touchid");
        std::fs::write(&sidecar, "not json").unwrap();
        // Malformed JSON is an I/O/parse error, not Unknown.
        assert!(is_touch_id_sidecar(&sidecar).is_err());
        assert!(touch_id_sidecar_state(&sidecar).is_err());
    }

    #[test]
    fn wallet_sign_auth_nonce_and_self_broadcast_conflict() {
        let result = WalletSubcommands::try_parse_from([
            "foundry-cli",
            "sign-auth",
            "0xDeaDbeefdEAdbeefdEadbEEFdeadbeEFdEaDbeeF",
            "--nonce",
            "42",
            "--self-broadcast",
        ]);
        assert!(
            result.is_err(),
            "expected error when both --nonce and --self-broadcast are provided"
        );
    }

    #[test]
    fn rejects_path_keystore_account_name() {
        assert!(ensure_account_name_available("dev").is_ok());
        assert!(ensure_account_name_available("testAccount").is_ok());
        for invalid in ["../pwned", "nested/alias", "foo/../bar", "..", ".", "", "foo\\bar"] {
            assert!(ensure_account_name_available(invalid).is_err(), "{invalid:?}");
        }
    }

    #[test]
    fn can_parse_wallet_new_bare_account_name() {
        let args = WalletSubcommands::parse_from(["foundry-cli", "new", "my-wallet"]);
        match args {
            WalletSubcommands::New { path, account_name, .. } => {
                assert_eq!(path.as_deref(), Some("my-wallet"));
                assert_eq!(account_name, None);
            }
            _ => panic!("expected WalletSubcommands::New"),
        }
    }

    #[test]
    fn bare_account_name_heuristic() {
        assert!(is_bare_account_name("my-wallet"));
        assert!(is_bare_account_name("dev"));
        assert!(!is_bare_account_name(""));
        assert!(!is_bare_account_name("."));
        assert!(!is_bare_account_name(".."));
        assert!(!is_bare_account_name("./missing-dir"));
        assert!(!is_bare_account_name("missing-dir/"));
        assert!(!is_bare_account_name("/tmp/keystores"));
        assert!(!is_bare_account_name(r"C:\keystores"));
        assert!(!is_bare_account_name("C:foo"));
        assert!(!is_bare_account_name("foo:bar"));
    }

    #[cfg(unix)]
    #[test]
    fn new_keystore_is_owner_only() {
        let dir = tempfile::tempdir().unwrap();
        new_keystores(dir.path(), Some("alice"), Some("secret".to_string()), 1, true, false, false)
            .unwrap();
        let mode = std::fs::metadata(dir.path().join("alice")).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }

    #[cfg(unix)]
    #[test]
    fn unnamed_new_keystore_is_owner_only() {
        let dir = tempfile::tempdir().unwrap();
        new_keystores(dir.path(), None, Some("secret".to_string()), 1, true, false, false).unwrap();
        let entries = std::fs::read_dir(dir.path()).unwrap().collect::<Vec<_>>();
        assert_eq!(entries.len(), 1);
        let path = entries[0].as_ref().unwrap().path();
        assert!(uuid::Uuid::parse_str(path.file_name().unwrap().to_str().unwrap()).is_ok());
        assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
    }

    #[cfg(unix)]
    #[test]
    fn failed_keystore_write_removes_created_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("carol");
        let result: Result<()> = write_owner_only_keystore(&path, || Err(eyre::eyre!("boom")));
        assert!(result.is_err());
        assert!(!path.exists());
    }
}
