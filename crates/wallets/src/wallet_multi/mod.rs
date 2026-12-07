#[cfg(feature = "browser")]
use crate::{BrowserWalletOpts, wallet_browser::signer::BrowserSigner};
use crate::{
    signer::{PendingSigner, WalletSigner},
    utils,
};
#[cfg(feature = "browser")]
use alloy_network::Network;
use alloy_primitives::{Address, map::AddressHashMap};
use alloy_signer::Signer;
use alloy_signer_ledger::HDPath as LedgerHDPath;
use clap::Parser;
use derive_builder::Builder;
use eyre::Result;
use serde::Serialize;
use std::{collections::HashSet, path::PathBuf};

/// Container for multiple wallets.
#[derive(Debug, Default)]
pub struct MultiWallet {
    /// Vector of wallets that require an action to be unlocked.
    /// Those are lazily unlocked on the first access of the signers.
    pending_signers: Vec<PendingSigner>,
    /// Contains unlocked signers.
    signers: AddressHashMap<WalletSigner>,
}

impl MultiWallet {
    pub fn new(pending_signers: Vec<PendingSigner>, signers: Vec<WalletSigner>) -> Self {
        let signers = signers.into_iter().map(|signer| (signer.address(), signer)).collect();
        Self { pending_signers, signers }
    }

    fn maybe_unlock_pending(&mut self) -> Result<()> {
        for pending in self.pending_signers.drain(..) {
            let signer = pending.unlock()?;
            self.signers.insert(signer.address(), signer);
        }
        Ok(())
    }

    pub fn signers(&mut self) -> Result<&AddressHashMap<WalletSigner>> {
        self.maybe_unlock_pending()?;
        Ok(&self.signers)
    }

    pub fn into_signers(mut self) -> Result<AddressHashMap<WalletSigner>> {
        self.maybe_unlock_pending()?;
        Ok(self.signers)
    }

    pub fn add_signer(&mut self, signer: WalletSigner) {
        self.signers.insert(signer.address(), signer);
    }

    /// Returns addresses for unlocked signers and pending keystores whose address can be read
    /// without unlocking.
    pub fn available_addresses(&self) -> Vec<Address> {
        let mut addresses: Vec<_> = self.signers.keys().copied().collect();
        addresses.extend(self.pending_signers.iter().filter_map(|pending| match pending {
            PendingSigner::Keystore(_, Some(address)) => Some(*address),
            _ => None,
        }));
        addresses
    }
}

/// A macro that initializes multiple wallets
///
/// Should be used with a [`MultiWallet`] instance
macro_rules! create_hw_wallets {
    ($self:ident, $create_signer:expr, $signers:ident) => {
        let mut $signers = vec![];

        if let Some(hd_paths) = &$self.hd_paths {
            for path in hd_paths {
                let hw = $create_signer(Some(path), 0).await?;
                $signers.push(hw);
            }
        }

        if let Some(mnemonic_indexes) = &$self.mnemonic_indexes {
            for index in mnemonic_indexes {
                let hw = $create_signer(None, *index).await?;
                $signers.push(hw);
            }
        }

        if $signers.is_empty() {
            let hw = $create_signer(None, 0).await?;
            $signers.push(hw);
        }
    };
}

/// The wallet options can either be:
/// 1. Ledger
/// 2. Trezor
/// 3. Mnemonics (via file path)
/// 4. Keystores (via file path)
/// 5. Private Keys (cleartext in CLI)
/// 6. Private Keys (interactively via secure prompt)
/// 7. AWS KMS
/// 8. Google Cloud KMS
/// 9. Turnkey
/// 10. Azure Key Vault
#[derive(Builder, Clone, Debug, Default, Serialize, Parser)]
#[command(next_help_heading = "Wallet options", about = None, long_about = None)]
pub struct MultiWalletOpts {
    /// Open an interactive prompt to enter your private key.
    ///
    /// Takes a value for the number of keys to enter.
    #[arg(long, help_heading = "Wallet options - raw", default_value = "0", value_name = "NUM")]
    pub interactives: u32,

    /// Open an interactive prompt to enter your private key.
    #[arg(long, short, help_heading = "Wallet options - raw", conflicts_with = "interactives")]
    pub interactive: bool,

    /// Use the provided private keys.
    #[arg(long, help_heading = "Wallet options - raw", value_name = "RAW_PRIVATE_KEYS")]
    #[builder(default = "None")]
    pub private_keys: Option<Vec<String>>,

    /// Use the provided private key.
    #[arg(
        long,
        help_heading = "Wallet options - raw",
        conflicts_with = "private_keys",
        value_name = "RAW_PRIVATE_KEY"
    )]
    #[builder(default = "None")]
    pub private_key: Option<String>,

    /// Use the mnemonic phrases of mnemonic files at the specified paths.
    #[arg(long, alias = "mnemonic-paths", help_heading = "Wallet options - raw")]
    #[builder(default = "None")]
    pub mnemonics: Option<Vec<String>>,

    /// Use a BIP39 passphrases for the mnemonic.
    #[arg(long, help_heading = "Wallet options - raw", value_name = "PASSPHRASE")]
    #[builder(default = "None")]
    pub mnemonic_passphrases: Option<Vec<String>>,

    /// The wallet derivation path.
    ///
    /// Works with both --mnemonic-path and hardware wallets.
    #[arg(
        long = "mnemonic-derivation-paths",
        alias = "hd-paths",
        help_heading = "Wallet options - raw",
        value_name = "PATH"
    )]
    #[builder(default = "None")]
    pub hd_paths: Option<Vec<String>>,

    /// Use the private key from the given mnemonic index.
    ///
    /// Can be used with --mnemonics, --ledger, --aws and --trezor.
    #[arg(
        long,
        conflicts_with = "hd_paths",
        help_heading = "Wallet options - raw",
        default_value = "0",
        value_name = "INDEXES"
    )]
    pub mnemonic_indexes: Option<Vec<u32>>,

    /// Use the keystore by its filename in the given folder.
    #[arg(
        long = "keystore",
        visible_alias = "keystores",
        help_heading = "Wallet options - keystore",
        value_name = "PATHS",
        env = "ETH_KEYSTORE"
    )]
    #[builder(default = "None")]
    pub keystore_paths: Option<Vec<String>>,

    /// Use a keystore from the default keystores folder (~/.foundry/keystores) by its filename.
    #[arg(
        long = "account",
        visible_alias = "accounts",
        help_heading = "Wallet options - keystore",
        value_name = "ACCOUNT_NAMES",
        env = "ETH_KEYSTORE_ACCOUNT",
        conflicts_with = "keystore_paths"
    )]
    #[builder(default = "None")]
    pub keystore_account_names: Option<Vec<String>>,

    /// The keystore password.
    ///
    /// Used with --keystore.
    #[arg(
        long = "password",
        help_heading = "Wallet options - keystore",
        requires = "keystore_paths",
        value_name = "PASSWORDS"
    )]
    #[builder(default = "None")]
    pub keystore_passwords: Option<Vec<String>>,

    /// The keystore password file path.
    ///
    /// Used with --keystore or --account, and ignored otherwise so that exporting
    /// ETH_PASSWORD does not affect commands using another signer or none.
    #[arg(
        long = "password-file",
        help_heading = "Wallet options - keystore",
        value_name = "PATHS",
        env = "ETH_PASSWORD",
        hide_env_values = true
    )]
    #[builder(default = "None")]
    pub keystore_password_files: Option<Vec<String>>,

    /// Use a Ledger hardware wallet.
    #[arg(long, short, help_heading = "Wallet options - hardware wallet")]
    pub ledger: bool,

    /// Use a Trezor hardware wallet.
    #[arg(long, short, help_heading = "Wallet options - hardware wallet")]
    pub trezor: bool,

    /// Use AWS Key Management Service.
    ///
    /// Ensure either one of AWS_KMS_KEY_IDS (comma-separated) or AWS_KMS_KEY_ID environment
    /// variables are set.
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
    /// Ensure either one of AZURE_KEY_VAULT_KEY_IDS (comma-separated) or AZURE_KEY_VAULT_KEY_ID
    /// environment variables are set to key identifiers, e.g.
    /// `https://<vault>.vault.azure.net/keys/<name>/<version>`. Without a version, the latest
    /// version is used, so the address changes when the key is rotated.
    ///
    /// See: <https://learn.microsoft.com/azure/key-vault/keys/about-keys>
    #[arg(long, help_heading = "Wallet options - remote", hide = !cfg!(feature = "azure-key-vault"))]
    pub azure: bool,

    /// Browser wallet options
    #[cfg(feature = "browser")]
    #[command(flatten)]
    pub browser: BrowserWalletOpts,
}

impl MultiWalletOpts {
    /// Returns [MultiWallet] container configured with provided options.
    pub async fn get_multi_wallet(&self) -> Result<MultiWallet> {
        let mut pending = Vec::new();
        let mut signers: Vec<WalletSigner> = Vec::new();

        if let Some(ledgers) = self.ledgers().await? {
            signers.extend(ledgers);
        }
        if let Some(trezors) = self.trezors().await? {
            signers.extend(trezors);
        }
        if let Some(aws_signers) = self.aws_signers().await? {
            signers.extend(aws_signers);
        }
        if let Some(gcp_signer) = self.gcp_signers().await? {
            signers.extend(gcp_signer);
        }
        if let Some(turnkey_signers) = self.turnkey_signers()? {
            signers.extend(turnkey_signers);
        }
        if let Some(azure_signers) = self.azure_signers().await? {
            signers.extend(azure_signers);
        }
        if let Some((pending_keystores, unlocked)) = self.keystores()? {
            pending.extend(pending_keystores);
            signers.extend(unlocked);
        }
        if let Some(pks) = self.private_keys()? {
            signers.extend(pks);
        }
        if let Some(mnemonics) = self.mnemonics()? {
            signers.extend(mnemonics);
        }
        if self.interactive {
            pending.push(PendingSigner::Interactive);
        }
        if self.interactives > 0 {
            pending.extend(std::iter::repeat_n(
                PendingSigner::Interactive,
                self.interactives as usize,
            ));
        }

        Ok(MultiWallet::new(pending, signers))
    }

    pub fn private_keys(&self) -> Result<Option<Vec<WalletSigner>>> {
        let mut pks = vec![];
        if let Some(private_key) = &self.private_key {
            pks.push(private_key);
        }
        if let Some(private_keys) = &self.private_keys {
            for pk in private_keys {
                pks.push(pk);
            }
        }
        if pks.is_empty() {
            Ok(None)
        } else {
            let wallets = pks
                .into_iter()
                .map(|pk| utils::create_private_key_signer(pk))
                .collect::<Result<Vec<_>>>()?;
            Ok(Some(wallets))
        }
    }

    fn keystore_paths(&self) -> Result<Option<Vec<PathBuf>>> {
        if let Some(keystore_paths) = &self.keystore_paths {
            return Ok(Some(keystore_paths.iter().map(PathBuf::from).collect()));
        }
        if let Some(keystore_account_names) = &self.keystore_account_names {
            // TODO: temporary replacement for `Config::foundry_keystores_dir` to not depend on
            // `foundry-config` crate
            let default_keystore_dir = dirs::home_dir()
                .map(|p| p.join(".foundry").join("keystores"))
                .ok_or_else(|| eyre::eyre!("Could not find the default keystore directory."))?;
            return Ok(Some(
                keystore_account_names
                    .iter()
                    .map(|keystore_name| default_keystore_dir.join(keystore_name))
                    .collect(),
            ));
        }
        Ok(None)
    }

    /// Returns all wallets read from the provided keystores arguments
    ///
    /// Returns `Ok(None)` if no keystore provided.
    pub fn keystores(&self) -> Result<Option<(Vec<PendingSigner>, Vec<WalletSigner>)>> {
        if let Some(keystore_paths) = self.keystore_paths()? {
            let mut pending = Vec::new();
            let mut signers = Vec::new();

            let mut passwords_iter =
                self.keystore_passwords.iter().flat_map(|passwords| passwords.iter());

            let mut password_files_iter = self
                .keystore_password_files
                .iter()
                .flat_map(|password_files| password_files.iter());

            for path in &keystore_paths {
                let (maybe_signer, maybe_pending) = utils::create_keystore_signer(
                    path,
                    passwords_iter.next().map(|password| password.as_str()),
                    password_files_iter.next().map(|password_file| password_file.as_str()),
                )?;
                if let Some(pending_signer) = maybe_pending {
                    pending.push(pending_signer);
                } else if let Some(signer) = maybe_signer {
                    signers.push(signer);
                }
            }
            return Ok(Some((pending, signers)));
        }
        Ok(None)
    }

    pub fn mnemonics(&self) -> Result<Option<Vec<WalletSigner>>> {
        if let Some(ref mnemonics) = self.mnemonics {
            let mut wallets = vec![];

            let mut hd_paths_iter =
                self.hd_paths.iter().flat_map(|paths| paths.iter().map(String::as_str));

            let mut passphrases_iter = self
                .mnemonic_passphrases
                .iter()
                .flat_map(|passphrases| passphrases.iter().map(String::as_str));

            let mut indexes_iter =
                self.mnemonic_indexes.iter().flat_map(|indexes| indexes.iter().copied());

            for mnemonic in mnemonics {
                let wallet = utils::create_mnemonic_signer(
                    mnemonic,
                    passphrases_iter.next(),
                    hd_paths_iter.next(),
                    indexes_iter.next().unwrap_or(0),
                )?;
                wallets.push(wallet);
            }
            return Ok(Some(wallets));
        }
        Ok(None)
    }

    pub async fn ledgers(&self) -> Result<Option<Vec<WalletSigner>>> {
        if self.ledger {
            return utils::create_ledger_signers(self.ledger_paths()).await.map(Some);
        }
        Ok(None)
    }

    /// Returns the Ledger derivation paths to load, in the order given and without duplicates.
    ///
    /// HD paths take precedence over mnemonic indexes, which default to `[0]` on the command
    /// line. Without either, the first Ledger Live account is used.
    fn ledger_paths(&self) -> Vec<LedgerHDPath> {
        let mut paths = if let Some(hd_paths) = &self.hd_paths {
            hd_paths.iter().cloned().map(LedgerHDPath::Other).collect::<Vec<_>>()
        } else {
            self.mnemonic_indexes
                .iter()
                .flatten()
                .map(|&index| LedgerHDPath::LedgerLive(index as usize))
                .collect()
        };
        if paths.is_empty() {
            return vec![LedgerHDPath::LedgerLive(0)];
        }
        let mut seen = HashSet::new();
        paths.retain(|path| seen.insert(path.to_string()));
        paths
    }

    pub async fn trezors(&self) -> Result<Option<Vec<WalletSigner>>> {
        if self.trezor {
            let mut args = self.clone();

            if args.hd_paths.is_some() {
                args.mnemonic_indexes = None;
            }

            create_hw_wallets!(args, utils::create_trezor_signer, wallets);
            return Ok(Some(wallets));
        }
        Ok(None)
    }

    pub async fn aws_signers(&self) -> Result<Option<Vec<WalletSigner>>> {
        #[cfg(feature = "aws-kms")]
        if self.aws {
            let mut wallets = vec![];
            let aws_keys = std::env::var("AWS_KMS_KEY_IDS")
                .or(std::env::var("AWS_KMS_KEY_ID"))?
                .split(',')
                .map(|k| k.to_string())
                .collect::<Vec<_>>();

            for key in aws_keys {
                let aws_signer = WalletSigner::from_aws(key).await?;
                wallets.push(aws_signer)
            }

            return Ok(Some(wallets));
        }

        Ok(None)
    }

    /// Returns a list of GCP signers if the GCP flag is set.
    ///
    /// The GCP signers are created from the following environment variables:
    /// - GCP_PROJECT_ID: The GCP project ID. e.g. `my-project-123456`.
    /// - GCP_LOCATION: The GCP location. e.g. `us-central1`.
    /// - GCP_KEY_RING: The GCP key ring name. e.g. `my-key-ring`.
    /// - GCP_KEY_NAME: The GCP key name. e.g. `my-key`.
    /// - GCP_KEY_VERSION: The GCP key version. e.g. `1`.
    ///
    /// For more information on GCP KMS, see the [official documentation](https://cloud.google.com/kms/docs).
    pub async fn gcp_signers(&self) -> Result<Option<Vec<WalletSigner>>> {
        #[cfg(feature = "gcp-kms")]
        if self.gcp {
            let mut wallets = vec![];

            let project_id = std::env::var("GCP_PROJECT_ID")?;
            let location = std::env::var("GCP_LOCATION")?;
            let key_ring = std::env::var("GCP_KEY_RING")?;
            let key_name = std::env::var("GCP_KEY_NAME")?;
            let key_version = std::env::var("GCP_KEY_VERSION")?;

            let gcp_signer = WalletSigner::from_gcp(
                project_id,
                location,
                key_ring,
                key_name,
                key_version.parse()?,
            )
            .await?;
            wallets.push(gcp_signer);

            return Ok(Some(wallets));
        }

        Ok(None)
    }

    pub fn turnkey_signers(&self) -> Result<Option<Vec<WalletSigner>>> {
        #[cfg(feature = "turnkey")]
        if self.turnkey {
            let api_private_key = std::env::var("TURNKEY_API_PRIVATE_KEY")?;
            let organization_id = std::env::var("TURNKEY_ORGANIZATION_ID")?;
            let address = std::env::var("TURNKEY_ADDRESS")?.parse()?;

            let signer = WalletSigner::from_turnkey(api_private_key, organization_id, address)?;
            return Ok(Some(vec![signer]));
        }

        Ok(None)
    }

    /// Returns a list of Azure Key Vault signers if the Azure flag is set.
    ///
    /// The key identifiers are read from `AZURE_KEY_VAULT_KEY_IDS` (comma-separated) or
    /// `AZURE_KEY_VAULT_KEY_ID`, e.g. `https://<vault>.vault.azure.net/keys/<name>/<version>`.
    pub async fn azure_signers(&self) -> Result<Option<Vec<WalletSigner>>> {
        #[cfg(feature = "azure-key-vault")]
        if self.azure {
            let mut wallets = vec![];
            let azure_keys = std::env::var("AZURE_KEY_VAULT_KEY_IDS")
                .or(std::env::var("AZURE_KEY_VAULT_KEY_ID"))?
                .split(',')
                .map(|k| k.to_string())
                .collect::<Vec<_>>();

            // One credential for all keys, so the CLI tool is selected once.
            let credential = crate::azure::credential()?;
            for key_id in azure_keys {
                let azure_signer =
                    WalletSigner::from_azure_with_credential(&key_id, credential.clone()).await?;
                wallets.push(azure_signer);
            }

            return Ok(Some(wallets));
        }

        Ok(None)
    }

    /// Returns the Turnkey address if `--turnkey` flag is set and `TURNKEY_ADDRESS` is available.
    pub fn turnkey_address(&self) -> Option<alloy_primitives::Address> {
        #[cfg(feature = "turnkey")]
        if self.turnkey {
            return std::env::var("TURNKEY_ADDRESS").ok().and_then(|addr| addr.parse().ok());
        }

        None
    }

    /// Launches and returns the Browser signer if `--browser` flag is set
    #[cfg(feature = "browser")]
    pub async fn browser_signer<N: Network>(&self) -> Result<Option<BrowserSigner<N>>> {
        self.browser.run().await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy_primitives::address;
    use std::path::Path;

    #[test]
    fn parse_keystore_args() {
        let args: MultiWalletOpts =
            MultiWalletOpts::parse_from(["foundry-cli", "--keystores", "my/keystore/path"]);
        assert_eq!(args.keystore_paths, Some(vec!["my/keystore/path".to_string()]));

        unsafe {
            std::env::set_var("ETH_KEYSTORE", "MY_KEYSTORE");
        }
        let args: MultiWalletOpts = MultiWalletOpts::parse_from(["foundry-cli"]);
        assert_eq!(args.keystore_paths, Some(vec!["MY_KEYSTORE".to_string()]));

        unsafe {
            std::env::remove_var("ETH_KEYSTORE");
        }
    }

    #[test]
    fn parse_keystore_password_file() {
        let keystore = Path::new(concat!(env!("CARGO_MANIFEST_DIR"), "/test-data/keystore"));
        let keystore_file = keystore
            .join("UTC--2022-12-20T10-30-43.591916000Z--ec554aeafe75601aaab43bd4621a22284db566c2");

        let keystore_password_file = keystore.join("password-ec554").into_os_string();

        let args: MultiWalletOpts = MultiWalletOpts::parse_from([
            "foundry-cli",
            "--keystores",
            keystore_file.to_str().unwrap(),
            "--password-file",
            keystore_password_file.to_str().unwrap(),
        ]);
        assert_eq!(
            args.keystore_password_files,
            Some(vec![keystore_password_file.to_str().unwrap().to_string()])
        );

        let (_, unlocked) = args.keystores().unwrap().unwrap();
        assert_eq!(unlocked.len(), 1);
        assert_eq!(unlocked[0].address(), address!("0xec554aeafe75601aaab43bd4621a22284db566c2"));
    }

    // https://github.com/foundry-rs/foundry/issues/12916
    #[test]
    #[cfg(feature = "turnkey")]
    fn turnkey_address_returns_address_when_flag_set() {
        let args: MultiWalletOpts = MultiWalletOpts::parse_from(["foundry-cli", "--turnkey"]);
        assert!(args.turnkey);

        unsafe {
            std::env::set_var("TURNKEY_ADDRESS", "0x1234567890123456789012345678901234567890");
        }

        let addr = args.turnkey_address();
        assert_eq!(addr, Some(address!("0x1234567890123456789012345678901234567890")));

        unsafe {
            std::env::remove_var("TURNKEY_ADDRESS");
        }
    }

    #[test]
    fn turnkey_address_returns_none_when_flag_not_set() {
        let args: MultiWalletOpts = MultiWalletOpts::parse_from(["foundry-cli"]);
        assert!(!args.turnkey);

        unsafe {
            std::env::set_var("TURNKEY_ADDRESS", "0x1234567890123456789012345678901234567890");
        }

        let addr = args.turnkey_address();
        assert_eq!(addr, None);

        unsafe {
            std::env::remove_var("TURNKEY_ADDRESS");
        }
    }

    // https://github.com/foundry-rs/foundry/issues/5179
    #[test]
    fn should_not_require_the_mnemonics_flag_with_mnemonic_indexes() {
        let wallet_options = vec![
            ("ledger", "--mnemonic-indexes", 1),
            ("trezor", "--mnemonic-indexes", 2),
            ("aws", "--mnemonic-indexes", 10),
            ("turnkey", "--mnemonic-indexes", 11),
            ("azure", "--mnemonic-indexes", 12),
        ];

        for test_case in wallet_options {
            let args: MultiWalletOpts = MultiWalletOpts::parse_from([
                "foundry-cli",
                &format!("--{}", test_case.0),
                test_case.1,
                &test_case.2.to_string(),
            ]);

            match test_case.0 {
                "ledger" => assert!(args.ledger),
                "trezor" => assert!(args.trezor),
                "aws" => assert!(args.aws),
                "turnkey" => assert!(args.turnkey),
                "azure" => assert!(args.azure),
                _ => panic!("Should have matched one of the previous wallet options"),
            }

            assert_eq!(
                args.mnemonic_indexes.expect("--mnemonic-indexes should have been set")[0],
                test_case.2
            )
        }
    }

    // https://github.com/foundry-rs/foundry/issues/18604
    #[test]
    fn ledger_paths_keep_order_and_drop_duplicates() {
        let paths = |args: &[&str]| {
            MultiWalletOpts::parse_from(["foundry-cli", "--ledger"].iter().chain(args))
                .ledger_paths()
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
        };

        assert_eq!(paths(&[]), ["m/44'/60'/0'/0/0"]);
        assert_eq!(
            paths(&[
                "--mnemonic-indexes",
                "2",
                "--mnemonic-indexes",
                "0",
                "--mnemonic-indexes",
                "2"
            ]),
            ["m/44'/60'/2'/0/0", "m/44'/60'/0'/0/0"]
        );
        // HD paths replace the default mnemonic index 0 instead of adding to it.
        assert_eq!(
            paths(&[
                "--hd-paths",
                "m/44'/60'/0'/7",
                "--hd-paths",
                "m/44'/60'/3'/0/0",
                "--hd-paths",
                "m/44'/60'/0'/7"
            ]),
            ["m/44'/60'/0'/7", "m/44'/60'/3'/0/0"]
        );
        assert_eq!(
            MultiWalletOpts::default()
                .ledger_paths()
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>(),
            ["m/44'/60'/0'/0/0"]
        );
    }

    #[test]
    fn available_addresses_includes_pending_keystores() {
        let address = Address::random();
        let wallet = MultiWallet::new(
            vec![
                PendingSigner::Keystore(PathBuf::from("keystore"), Some(address)),
                PendingSigner::Interactive,
            ],
            vec![],
        );

        assert_eq!(wallet.available_addresses(), vec![address]);
    }

    #[test]
    fn eth_password_env_does_not_require_keystore() {
        unsafe {
            std::env::set_var("ETH_PASSWORD", "/path/to/password-file");
        }
        let args = MultiWalletOpts::try_parse_from([
            "foundry-cli",
            "--private-keys",
            "0xac0974bec39a17e36ba4a6b4d238ff944bacb478cbed5efcae784d7bf4f2ff80",
        ]);
        unsafe {
            std::env::remove_var("ETH_PASSWORD");
        }

        let args = args.unwrap();
        assert_eq!(args.keystore_password_files, Some(vec!["/path/to/password-file".to_string()]));
        assert_eq!(args.private_keys.map(|keys| keys.len()), Some(1));
    }
}
