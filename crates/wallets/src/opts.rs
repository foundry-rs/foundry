use crate::{signer::WalletSigner, utils, wallet_raw::RawWalletOpts};
use alloy_primitives::Address;
use clap::Parser;
use eyre::Result;
use serde::Serialize;

#[cfg(feature = "tempo")]
use alloy_signer_local::PrivateKeySigner;

/// A Tempo Accounts wallet selected by [`WalletOpts`].
///
/// The caller builds the wallet with its own `tempo-alloy`, so this crate does not depend on one
/// and does not read the Tempo Accounts store.
#[cfg(feature = "tempo")]
#[derive(Clone, Debug)]
pub enum TempoWalletSpec {
    /// Sign with `--tempo.access-key` on behalf of `--tempo.root-account`.
    AccessKey {
        /// The root account the access key signs for.
        root_account: Address,
        /// The access key.
        signer: PrivateKeySigner,
    },
    /// No explicit wallet option was given: use the Tempo Accounts store if it holds `from`, and
    /// treat the options as selecting no wallet otherwise.
    Store {
        /// The `--from` account to look up in the store.
        from: Address,
    },
}

/// When the `tempo` feature is enabled this is [`TempoWalletSpec`];
/// otherwise it is `()` so the API shape stays the same.
#[cfg(feature = "tempo")]
pub type MaybeTempoWallet = TempoWalletSpec;
#[cfg(not(feature = "tempo"))]
pub type MaybeTempoWallet = ();

/// The wallet options can either be:
/// 1. Raw (via private key / mnemonic file, see `RawWallet`)
/// 2. Keystore (via file path)
/// 3. Ledger
/// 4. Trezor
/// 5. AWS KMS
/// 6. Google Cloud KMS
/// 7. Turnkey
/// 8. Azure Key Vault
/// 9. Browser wallet
#[derive(Clone, Debug, Default, Serialize, Parser)]
#[command(next_help_heading = "Wallet options", about = None, long_about = None)]
pub struct WalletOpts {
    /// The sender account.
    #[arg(
        long,
        short,
        value_name = "ADDRESS",
        help_heading = "Wallet options - raw",
        env = "ETH_FROM"
    )]
    pub from: Option<Address>,

    #[command(flatten)]
    pub raw: RawWalletOpts,

    /// Use the keystore in the given folder or file.
    #[arg(
        long = "keystore",
        help_heading = "Wallet options - keystore",
        value_name = "PATH",
        env = "ETH_KEYSTORE"
    )]
    pub keystore_path: Option<String>,

    /// Use a keystore from the default keystores folder (~/.foundry/keystores) by its filename
    #[arg(
        long = "account",
        help_heading = "Wallet options - keystore",
        value_name = "ACCOUNT_NAME",
        env = "ETH_KEYSTORE_ACCOUNT",
        conflicts_with = "keystore_path"
    )]
    pub keystore_account_name: Option<String>,

    /// The keystore password.
    ///
    /// Used with --keystore.
    #[arg(
        long = "password",
        help_heading = "Wallet options - keystore",
        requires = "keystore_path",
        value_name = "PASSWORD"
    )]
    pub keystore_password: Option<String>,

    /// The keystore password file path.
    ///
    /// Used with --keystore or --account, and ignored otherwise so that exporting
    /// ETH_PASSWORD does not affect commands using another signer or none.
    #[arg(
        long = "password-file",
        help_heading = "Wallet options - keystore",
        value_name = "PASSWORD_FILE",
        env = "ETH_PASSWORD",
        hide_env_values = true
    )]
    pub keystore_password_file: Option<String>,

    /// Use a Ledger hardware wallet.
    #[arg(long, short, help_heading = "Wallet options - hardware wallet")]
    pub ledger: bool,

    /// Use a Trezor hardware wallet.
    #[arg(long, short, help_heading = "Wallet options - hardware wallet")]
    pub trezor: bool,

    /// Use AWS Key Management Service.
    ///
    /// Ensure the AWS_KMS_KEY_ID environment variable is set.
    #[arg(long, help_heading = "Wallet options - remote", hide = !cfg!(feature = "aws-kms"))]
    pub aws: bool,

    /// Use Google Cloud Key Management Service.
    ///
    /// Ensure the following environment variables are set: GCP_PROJECT_ID, GCP_LOCATION,
    /// GCP_KEY_RING, GCP_KEY_NAME, GCP_KEY_VERSION.
    ///
    /// See: <https://cloud.google.com/kms/docs>
    #[arg(long, help_heading = "Wallet options - remote", hide = !cfg!(feature = "gcp-kms"))]
    pub gcp: bool,

    /// Use Turnkey.
    ///
    /// Ensure the following environment variables are set: TURNKEY_API_PRIVATE_KEY,
    /// TURNKEY_ORGANIZATION_ID, TURNKEY_ADDRESS.
    ///
    /// See: <https://docs.turnkey.com/getting-started/quickstart>
    #[arg(long, help_heading = "Wallet options - remote", hide = !cfg!(feature = "turnkey"))]
    pub turnkey: bool,

    /// Use Azure Key Vault.
    ///
    /// Ensure the AZURE_KEY_VAULT_KEY_ID environment variable is set to the key identifier, e.g.
    /// `https://<vault>.vault.azure.net/keys/<name>/<version>`. Without a version, the latest
    /// version is used, so the address changes when the key is rotated.
    ///
    /// See: <https://learn.microsoft.com/azure/key-vault/keys/about-keys>
    #[arg(long, help_heading = "Wallet options - remote", hide = !cfg!(feature = "azure-key-vault"))]
    pub azure: bool,

    /// Tempo access key private key.
    ///
    /// When set, the transaction is signed with this access key on behalf of
    /// `--tempo.root-account`.
    #[arg(
        long = "tempo.access-key",
        help_heading = "Wallet options - Tempo",
        value_name = "PRIVATE_KEY",
        env = "TEMPO_ACCESS_KEY",
        hide_env_values = true,
        hide = !cfg!(feature = "tempo")
    )]
    pub tempo_access_key: Option<String>,

    /// Tempo root account address (the `from` address for keychain transactions).
    ///
    /// Required when `--tempo.access-key` is set.
    #[arg(
        long = "tempo.root-account",
        help_heading = "Wallet options - Tempo",
        value_name = "ADDRESS",
        requires = "tempo_access_key",
        env = "TEMPO_ROOT_ACCOUNT",
        hide = !cfg!(feature = "tempo")
    )]
    pub tempo_root_account: Option<Address>,
}

impl WalletOpts {
    /// Attempts to resolve a signer from the configured wallet options.
    ///
    /// Returns the signer and, when the `tempo` feature is enabled and Tempo Accounts mode may be
    /// used, a [`TempoWalletSpec`] describing the Tempo Accounts wallet to build.
    ///
    /// Returns `Ok((None, None))` if no wallet option was configured and no Tempo fallback
    /// applies.
    pub async fn maybe_signer(&self) -> Result<(Option<WalletSigner>, Option<MaybeTempoWallet>)> {
        trace!("start finding signer");

        // If a Tempo access key is provided on the CLI, use it directly.
        #[cfg(feature = "tempo")]
        if let Some(access_key) = &self.tempo_access_key {
            let root_account = self.tempo_root_account.ok_or_else(|| {
                eyre::eyre!("--tempo.root-account is required when --tempo.access-key is set")
            })?;
            let signer = utils::create_local_signer(access_key)?;
            return Ok((None, Some(TempoWalletSpec::AccessKey { root_account, signer })));
        }

        let get_env = |key: &str| {
            std::env::var(key)
                .map_err(|_| eyre::eyre!("{key} environment variable is required for signer"))
        };

        let signer = if self.ledger {
            utils::create_ledger_signer(self.raw.hd_path.as_deref(), self.raw.mnemonic_index)
                .await?
        } else if self.trezor {
            utils::create_trezor_signer(self.raw.hd_path.as_deref(), self.raw.mnemonic_index)
                .await?
        } else if self.aws {
            let key_id = get_env("AWS_KMS_KEY_ID")?;
            WalletSigner::from_aws(key_id.trim().to_string()).await?
        } else if self.gcp {
            let project_id = get_env("GCP_PROJECT_ID")?;
            let location = get_env("GCP_LOCATION")?;
            let keyring = get_env("GCP_KEY_RING")?;
            let key_name = get_env("GCP_KEY_NAME")?;
            let key_version = get_env("GCP_KEY_VERSION")?
                .parse()
                .map_err(|_| eyre::eyre!("GCP_KEY_VERSION could not be parsed into u64"))?;
            WalletSigner::from_gcp(project_id, location, keyring, key_name, key_version).await?
        } else if self.turnkey {
            let api_private_key = get_env("TURNKEY_API_PRIVATE_KEY")?;
            let organization_id = get_env("TURNKEY_ORGANIZATION_ID")?;
            let address_str = get_env("TURNKEY_ADDRESS")?;
            let address = address_str.parse().map_err(|_| {
                eyre::eyre!("TURNKEY_ADDRESS could not be parsed as an Ethereum address")
            })?;
            WalletSigner::from_turnkey(api_private_key, organization_id, address)?
        } else if self.azure {
            let key_id = get_env("AZURE_KEY_VAULT_KEY_ID")?;
            WalletSigner::from_azure(key_id.trim().to_string()).await?
        } else if let Some(raw_wallet) = self.raw.signer()? {
            raw_wallet
        } else if let Some(path) = utils::maybe_get_keystore_path(
            self.keystore_path.as_deref(),
            self.keystore_account_name.as_deref(),
        )? {
            let (maybe_signer, maybe_pending) = utils::create_keystore_signer(
                &path,
                self.keystore_password.as_deref(),
                self.keystore_password_file.as_deref(),
            )?;
            if let Some(pending) = maybe_pending {
                pending.unlock()?
            } else if let Some(signer) = maybe_signer {
                signer
            } else {
                unreachable!()
            }
        } else {
            // No explicit wallet option was provided. Let the caller try the Tempo Accounts store
            // for `--from`.
            #[cfg(feature = "tempo")]
            if let Some(from) = self.from {
                return Ok((None, Some(TempoWalletSpec::Store { from })));
            }

            return Ok((None, None));
        };

        Ok((Some(signer), None))
    }

    pub async fn signer(&self) -> Result<WalletSigner> {
        self.maybe_signer().await?.0.ok_or_else(|| {
            eyre::eyre!(
                "\
Error accessing local wallet. Did you pass a keystore, hardware wallet, private key or mnemonic?

Run the command with --help flag for more information or use the corresponding CLI
flag to set your key via:

--keystore
--interactive
--private-key
--mnemonic-path
--aws
--gcp
--turnkey
--azure
--trezor
--ledger
--browser

Alternatively, when using the `cast send` or `cast mktx` commands with a local node
or RPC that has unlocked accounts, the --unlocked or --ethsign flags can be used,
respectively. The sender address can be specified by setting the `ETH_FROM` environment
variable to the desired unlocked account address, or by providing the address directly
using the --from flag."
            )
        })
    }
}

impl From<RawWalletOpts> for WalletOpts {
    fn from(options: RawWalletOpts) -> Self {
        Self { raw: options, ..Default::default() }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::MultiWalletOpts;
    #[allow(redundant_imports)]
    use alloy_signer::Signer;
    use clap::CommandFactory;
    use std::{path::Path, str::FromStr};

    #[cfg(feature = "tempo")]
    use alloy_primitives::b256;

    #[tokio::test]
    async fn find_keystore() {
        let keystore = Path::new(concat!(env!("CARGO_MANIFEST_DIR"), "/test-data/keystore"));
        let keystore_file = keystore
            .join("UTC--2022-12-20T10-30-43.591916000Z--ec554aeafe75601aaab43bd4621a22284db566c2");
        let password_file = keystore.join("password-ec554");
        let wallet: WalletOpts = WalletOpts::parse_from([
            "foundry-cli",
            "--from",
            "560d246fcddc9ea98a8b032c9a2f474efb493c28",
            "--keystore",
            keystore_file.to_str().unwrap(),
            "--password-file",
            password_file.to_str().unwrap(),
        ]);
        let signer = wallet.signer().await.unwrap();
        assert_eq!(
            signer.address(),
            Address::from_str("ec554aeafe75601aaab43bd4621a22284db566c2").unwrap()
        );
    }

    #[tokio::test]
    async fn illformed_private_key_generates_user_friendly_error() {
        let wallet = WalletOpts {
            raw: RawWalletOpts {
                interactive: false,
                private_key: Some("123".to_string()),
                mnemonic: None,
                mnemonic_passphrase: None,
                hd_path: None,
                mnemonic_index: 0,
            },
            from: None,
            keystore_path: None,
            keystore_account_name: None,
            keystore_password: None,
            keystore_password_file: None,
            ledger: false,
            trezor: false,
            aws: false,
            gcp: false,
            turnkey: false,
            azure: false,
            tempo_access_key: None,
            tempo_root_account: None,
        };
        match wallet.signer().await {
            Ok(_) => {
                panic!("illformed private key shouldn't decode")
            }
            Err(x) => {
                assert!(
                    x.to_string().contains("Failed to decode private key"),
                    "Error message is not user-friendly"
                );
            }
        }
    }

    #[cfg(feature = "tempo")]
    #[tokio::test]
    async fn tempo_access_key_resolves_to_one_wallet() {
        let account = Address::repeat_byte(0x11);
        let wallet = WalletOpts {
            tempo_access_key: Some(
                "0x59c6995e998f97a5a004497e5da3b5d2b2b66a87f064d39c44da0b6d6e4f8ff0".to_owned(),
            ),
            tempo_root_account: Some(account),
            ..Default::default()
        };

        let (signer, tempo_wallet) = wallet.maybe_signer().await.unwrap();
        assert!(signer.is_none());
        let Some(TempoWalletSpec::AccessKey { root_account, signer }) = tempo_wallet else {
            panic!("expected a Tempo access key wallet, got {tempo_wallet:?}");
        };
        assert_eq!(root_account, account);
        assert_eq!(
            signer.to_bytes(),
            b256!("0x59c6995e998f97a5a004497e5da3b5d2b2b66a87f064d39c44da0b6d6e4f8ff0")
        );
    }

    #[cfg(feature = "tempo")]
    #[tokio::test]
    async fn tempo_store_is_left_to_the_caller() {
        let from = Address::repeat_byte(0x22);
        let wallet = WalletOpts { from: Some(from), ..Default::default() };

        let (signer, tempo_wallet) = wallet.maybe_signer().await.unwrap();
        assert!(signer.is_none());
        assert!(matches!(tempo_wallet, Some(TempoWalletSpec::Store { from: f }) if f == from));
    }

    #[tokio::test]
    async fn eth_password_env_does_not_require_keystore() {
        // `ETH_PASSWORD` sets `--password-file`, which only applies to keystores, so
        // exporting it must not break commands that use another signer or none.
        unsafe {
            std::env::set_var("ETH_PASSWORD", "/path/to/password-file");
        }
        let private_key = WalletOpts::try_parse_from([
            "foundry-cli",
            "--private-key",
            "0xac0974bec39a17e36ba4a6b4d238ff944bacb478cbed5efcae784d7bf4f2ff80",
        ]);
        let no_wallet = WalletOpts::try_parse_from(["foundry-cli"]);
        unsafe {
            std::env::remove_var("ETH_PASSWORD");
        }

        let wallet = private_key.unwrap();
        assert_eq!(wallet.keystore_password_file.as_deref(), Some("/path/to/password-file"));
        assert_eq!(
            wallet.signer().await.unwrap().address(),
            Address::from_str("0xf39Fd6e51aad88F6F4ce6aB8827279cffFb92266").unwrap()
        );
        assert!(no_wallet.is_ok());
    }

    #[test]
    fn help_hides_secret_env_values() {
        const CHILD_MODE: &str = "FOUNDRY_WALLETS_HELP_TEST";
        if std::env::var_os(CHILD_MODE).is_some() {
            for mut cmd in [WalletOpts::command(), MultiWalletOpts::command()] {
                println!("{}\n{}", cmd.render_help(), cmd.render_long_help());
            }
            return;
        }

        // Set the secrets in a child process so other tests in this process do not see them.
        let secrets = [
            (
                "TEMPO_ACCESS_KEY",
                "0x59c6995e998f97a5a004497e5da3b5d2b2b66a87f064d39c44da0b6d6e4f8ff0",
            ),
            ("ETH_PASSWORD", "/secret/password-file"),
        ];
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "opts::tests::help_hides_secret_env_values", "--nocapture"])
            .env(CHILD_MODE, "1")
            .envs(secrets)
            .output()
            .unwrap();
        assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
        let help = String::from_utf8(output.stdout).unwrap();
        assert!(help.contains("ETH_PASSWORD"), "help was not rendered:\n{help}");
        for (key, value) in secrets {
            assert!(!help.contains(value), "{key} value leaked in help:\n{help}");
        }
    }
}
