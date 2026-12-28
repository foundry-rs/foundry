//! Tempo Accounts store discovery and local key metadata.

use alloy_primitives::{Address, hex};
use alloy_rlp::Decodable;
use foundry_config::Config;
use serde::{Deserialize, Serialize};
use std::{
    env, fs,
    io::{self, Write},
    path::{Path, PathBuf},
    sync::atomic::{AtomicBool, Ordering},
};
use tempo_alloy::accounts::{
    TempoAccountsError, TempoAccountsStore, TempoAccountsWallet, default_accounts_store_path,
};
use tempo_primitives::{
    SignatureType,
    transaction::{SignedKeyAuthorization, TokenLimit},
};

#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;

/// Environment variable to override the Tempo home directory.
pub const TEMPO_HOME_ENV: &str = "TEMPO_HOME";

/// File name of Foundry's Tempo Accounts store.
const STORE_FILE: &str = "store.json";

/// File name of the MPP channel database beside the store.
pub(crate) const CHANNELS_FILE: &str = "channels.db";

/// Marks a store directory into which the Tempo Wallet 0.x store was imported.
const LEGACY_IMPORT_MARKER: &str = ".imported-tempo-wallet-store";

/// Cryptographic key type used by Tempo Accounts access keys.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum KeyType {
    #[default]
    Secp256k1,
    P256,
    WebAuthn,
    /// A configurable account (owner quorum) acting as an access key, from T14.
    ConfigurableAccount,
    /// An SLH-DSA-SHAKE-128s key (TIP-1190).
    SlhDsa128,
    /// An ML-DSA-65 key (TIP-1193).
    MlDsa65,
}

impl From<SignatureType> for KeyType {
    fn from(value: SignatureType) -> Self {
        match value {
            SignatureType::Secp256k1 => Self::Secp256k1,
            SignatureType::P256 => Self::P256,
            SignatureType::WebAuthn => Self::WebAuthn,
            SignatureType::ConfigurableAccount => Self::ConfigurableAccount,
            SignatureType::SlhDsa128s => Self::SlhDsa128,
            SignatureType::MlDsa65 => Self::MlDsa65,
        }
    }
}

/// Per-token spending limit exposed by the local keychain commands.
#[derive(Debug, Clone)]
pub struct StoredTokenLimit {
    pub currency: Address,
    pub limit: String,
    pub period: u64,
}

impl From<&TokenLimit> for StoredTokenLimit {
    fn from(value: &TokenLimit) -> Self {
        Self { currency: value.token, limit: value.limit.to_string(), period: value.period }
    }
}

/// Non-secret view of one access key in the Tempo Accounts store.
#[derive(Clone, Default)]
pub struct KeyEntry {
    pub wallet_address: Address,
    pub chain_id: u64,
    pub key_type: KeyType,
    pub key_address: Address,
    pub key_authorization: Option<SignedKeyAuthorization>,
    pub expiry: Option<u64>,
    pub limits: Vec<StoredTokenLimit>,
    locally_signable: bool,
}

impl std::fmt::Debug for KeyEntry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("KeyEntry")
            .field("wallet_address", &self.wallet_address)
            .field("chain_id", &self.chain_id)
            .field("key_type", &self.key_type)
            .field("key_address", &self.key_address)
            .field("has_key", &self.locally_signable)
            .field("has_key_authorization", &self.key_authorization.is_some())
            .field("expiry", &self.expiry)
            .field("limits", &self.limits)
            .finish()
    }
}

impl KeyEntry {
    /// Construct non-secret metadata for one Tempo Accounts access key.
    pub const fn new(
        wallet_address: Address,
        chain_id: u64,
        key_type: KeyType,
        key_address: Address,
    ) -> Self {
        Self {
            wallet_address,
            chain_id,
            key_type,
            key_address,
            key_authorization: None,
            expiry: None,
            limits: Vec::new(),
            locally_signable: false,
        }
    }

    /// Attach a pending authorization to this metadata view.
    #[doc(hidden)]
    pub fn with_key_authorization(mut self, authorization: SignedKeyAuthorization) -> Self {
        self.key_authorization = Some(authorization);
        self
    }

    /// Whether the Accounts store contains usable local signing material.
    pub const fn has_inline_key(&self) -> bool {
        self.locally_signable
    }

    /// Override local signing availability when constructing diagnostic fixtures.
    #[doc(hidden)]
    pub const fn with_locally_signable(mut self, locally_signable: bool) -> Self {
        self.locally_signable = locally_signable;
        self
    }
}

/// Snapshot used by the existing keychain list/show/doctor commands.
#[derive(Debug, Default)]
pub struct AccountsStoreView {
    pub keys: Vec<KeyEntry>,
}

/// Return the path of Foundry's Tempo Accounts store.
///
/// The store lives in `~/.foundry/tempo/store.json`, beside Foundry's other local signing keys in
/// `~/.foundry/keystores`. With `TEMPO_HOME` set, it lives in `$TEMPO_HOME/foundry/store.json`, so
/// one variable relocates all Tempo state. Tempo's own CLI keeps its sessions in `id/store.json`,
/// which Foundry does not share.
///
/// Unlike [`tempo_accounts_store`], this does not import the Tempo Wallet 0.x store.
pub fn tempo_accounts_store_path() -> Option<PathBuf> {
    if let Some(home) = env::var_os(TEMPO_HOME_ENV).filter(|home| !home.is_empty()) {
        return Some(PathBuf::from(home).join("foundry").join(STORE_FILE));
    }
    Config::foundry_dir().map(|dir| dir.join("tempo").join(STORE_FILE))
}

/// Return a handle on Foundry's Tempo Accounts store, which may not exist yet.
///
/// The first call imports the Tempo Wallet 0.x store, `$TEMPO_HOME/wallet/store.json` or
/// `~/.tempo/wallet/store.json`, into it. The import copies the file once and leaves the original
/// in place, so a later edit of either file never reaches the other.
pub fn tempo_accounts_store() -> eyre::Result<TempoAccountsStore> {
    let path = tempo_accounts_store_path()
        .ok_or_else(|| eyre::eyre!("could not find the home directory for the Tempo key store"))?;
    if let Ok(legacy) = default_accounts_store_path()
        && let Err(error) = import_legacy_store(&legacy, &path)
    {
        // Each command opens the store, so warn once per process.
        static WARNED: AtomicBool = AtomicBool::new(false);
        if !WARNED.swap(true, Ordering::Relaxed) {
            let _ = crate::sh_warn!(
                "Not importing the Tempo Wallet key store at {}: {error}",
                legacy.display()
            );
        }
    }
    Ok(TempoAccountsStore::at(path))
}

/// Open Foundry's Tempo Accounts store, or return `None` when it does not exist.
pub fn try_open_tempo_accounts_store() -> eyre::Result<Option<TempoAccountsStore>> {
    let path = tempo_accounts_store()?.path().to_path_buf();
    match TempoAccountsStore::open(path) {
        Ok(store) => Ok(Some(store)),
        Err(error) if is_not_found(&error) => Ok(None),
        Err(error) => Err(error.into()),
    }
}

/// Open a wallet over Foundry's Tempo Accounts store, or return `None` when it does not exist.
pub fn try_tempo_accounts_wallet() -> eyre::Result<Option<TempoAccountsWallet>> {
    Ok(try_open_tempo_accounts_store()?
        .map(|store| TempoAccountsWallet::from_store(store.path()))
        .transpose()?)
}

/// Read non-secret metadata from Foundry's Tempo Accounts store.
pub fn read_tempo_accounts_store() -> Option<AccountsStoreView> {
    let store = match try_open_tempo_accounts_store() {
        Ok(Some(store)) => store,
        Ok(None) => return None,
        Err(error) => {
            tracing::warn!(%error, "failed to open Tempo Accounts store");
            return None;
        }
    };
    let keys = match store.access_keys() {
        Ok(keys) => keys,
        Err(error) => {
            tracing::warn!(%error, path = %store.path().display(), "failed to read Tempo Accounts access keys");
            return None;
        }
    };
    Some(AccountsStoreView {
        keys: keys
            .into_iter()
            .map(|key| KeyEntry {
                wallet_address: key.account(),
                chain_id: key.chain_id(),
                key_type: key.key_type().into(),
                key_address: key.address(),
                key_authorization: key.key_authorization().cloned(),
                expiry: key.expiry(),
                limits: key.limits().iter().map(Into::into).collect(),
                locally_signable: key.is_locally_signable(),
            })
            .collect(),
    })
}

/// Copy the Tempo Wallet 0.x store at `legacy` to `path` once, leaving the original in place.
///
/// A marker beside `path` records the import, so a store that the user deletes stays deleted.
/// The copy never replaces an existing file, even one that another process writes meanwhile.
/// The MPP channel database beside the store moves with it, since its open channels belong to
/// the store's keys.
fn import_legacy_store(legacy: &Path, path: &Path) -> eyre::Result<()> {
    let Some(dir) = path.parent() else { return Ok(()) };
    let marker = dir.join(LEGACY_IMPORT_MARKER);
    if path.try_exists()? || marker.try_exists()? {
        return Ok(());
    }
    // Copy only a store that opens, so a damaged legacy file never breaks Foundry's own store.
    match TempoAccountsStore::open(legacy) {
        Ok(_) => {}
        Err(error) if is_not_found(&error) => return Ok(()),
        Err(error) => return Err(error.into()),
    }

    fs::create_dir_all(dir)?;
    #[cfg(unix)]
    fs::set_permissions(dir, fs::Permissions::from_mode(0o700))?;
    // SQLite keeps the channel database in WAL mode, so its log holds committed writes too. The
    // log goes first, so the database never opens without it.
    let channels = legacy.with_file_name(CHANNELS_FILE);
    let target = path.with_file_name(CHANNELS_FILE);
    if channels.try_exists()? && !target.try_exists()? {
        let wal = |path: &Path| path.with_file_name(format!("{CHANNELS_FILE}-wal"));
        if wal(&channels).try_exists()? {
            copy_private(&wal(&channels), dir, &wal(&target))?;
        }
        copy_private(&channels, dir, &target)?;
    }
    if !copy_private(legacy, dir, path)? {
        return Ok(());
    }
    fs::write(&marker, b"")?;
    let _ = crate::sh_status!(
        "Imported Tempo access keys from {0} into {1}. {0} still holds their private keys, so \
         `cast wallet session revoke --local` does not erase them there; delete it once nothing \
         else uses it",
        legacy.display(),
        path.display()
    );
    Ok(())
}

/// Copy `from` to a new file at `to` in `dir`, readable only by its owner. Returns `false` when
/// `to` already exists, which the copy leaves unchanged.
fn copy_private(from: &Path, dir: &Path, to: &Path) -> io::Result<bool> {
    let contents = fs::read(from)?;
    // `NamedTempFile` creates the file readable only by its owner, as the store requires.
    let mut file = tempfile::NamedTempFile::new_in(dir)?;
    file.write_all(&contents)?;
    file.as_file().sync_all()?;
    match file.persist_noclobber(to) {
        Ok(_) => Ok(true),
        Err(error) if error.error.kind() == io::ErrorKind::AlreadyExists => Ok(false),
        Err(error) => Err(error.error),
    }
}

/// Whether `error` reports a store file that does not exist.
fn is_not_found(error: &TempoAccountsError) -> bool {
    matches!(error, TempoAccountsError::Read { source, .. } if source.kind() == io::ErrorKind::NotFound)
}

/// Decode an RLP key authorization stored by Tempo Accounts.
pub fn decode_key_authorization<T: Decodable>(encoded: &str) -> eyre::Result<T> {
    let bytes = hex::decode(encoded)?;
    let mut bytes = bytes.as_slice();
    let authorization = T::decode(&mut bytes)?;
    if !bytes.is_empty() {
        eyre::bail!("key authorization has trailing bytes");
    }
    Ok(authorization)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tempo::test_env_mutex;

    const LEGACY_STORE: &str = r#"{"activeAccount":0,"chainId":42431,"accounts":[{"address":"0x0000000000000000000000000000000000000042"}],"accessKeys":[]}"#;

    #[tokio::test]
    async fn imports_legacy_store_once_and_keeps_it() {
        let _guard = test_env_mutex().lock().await;
        let home = tempfile::tempdir().unwrap();
        // SAFETY: serialized with every other test that mutates TEMPO_HOME.
        unsafe { env::set_var(TEMPO_HOME_ENV, home.path()) };
        let legacy = home.path().join("wallet/store.json");
        let current = home.path().join("foundry/store.json");
        fs::create_dir_all(legacy.parent().unwrap()).unwrap();
        fs::write(&legacy, LEGACY_STORE).unwrap();
        fs::write(home.path().join("wallet/channels.db"), "db").unwrap();
        fs::write(home.path().join("wallet/channels.db-wal"), "wal").unwrap();

        // The first access copies the legacy store, which stays in place.
        let store = try_open_tempo_accounts_store().unwrap().expect("imported store");
        assert_eq!(store.path(), current);
        assert_eq!(fs::read_to_string(&current).unwrap(), LEGACY_STORE);
        assert_eq!(fs::read_to_string(&legacy).unwrap(), LEGACY_STORE);
        // The channel database and its WAL log move with the keys that opened the channels.
        assert_eq!(fs::read_to_string(home.path().join("foundry/channels.db")).unwrap(), "db");
        assert_eq!(fs::read_to_string(home.path().join("foundry/channels.db-wal")).unwrap(), "wal");
        assert!(home.path().join("wallet/channels.db").exists());
        #[cfg(unix)]
        assert_eq!(fs::metadata(&current).unwrap().permissions().mode() & 0o777, 0o600);

        // A store that the user deletes stays deleted.
        fs::remove_file(&current).unwrap();
        assert!(try_open_tempo_accounts_store().unwrap().is_none());
        assert!(!current.exists());

        // SAFETY: serialized with every other test that mutates TEMPO_HOME.
        unsafe { env::remove_var(TEMPO_HOME_ENV) };
    }

    #[tokio::test]
    async fn import_never_replaces_existing_store_or_copies_damaged_one() {
        let _guard = test_env_mutex().lock().await;
        let home = tempfile::tempdir().unwrap();
        // SAFETY: serialized with every other test that mutates TEMPO_HOME.
        unsafe { env::set_var(TEMPO_HOME_ENV, home.path()) };
        let legacy = home.path().join("wallet/store.json");
        let current = home.path().join("foundry/store.json");
        fs::create_dir_all(legacy.parent().unwrap()).unwrap();
        fs::create_dir_all(current.parent().unwrap()).unwrap();

        // An existing Foundry store wins over the legacy one.
        let own = LEGACY_STORE.replace("42431", "4217");
        fs::write(&current, &own).unwrap();
        fs::write(&legacy, LEGACY_STORE).unwrap();
        tempo_accounts_store().unwrap();
        assert_eq!(fs::read_to_string(&current).unwrap(), own);

        // A legacy store that does not open is not copied.
        fs::remove_file(&current).unwrap();
        fs::write(&legacy, "not json").unwrap();
        assert!(try_open_tempo_accounts_store().unwrap().is_none());

        // SAFETY: serialized with every other test that mutates TEMPO_HOME.
        unsafe { env::remove_var(TEMPO_HOME_ENV) };
    }

    #[tokio::test]
    async fn failed_import_leaves_commands_working_and_is_retried() {
        let _guard = test_env_mutex().lock().await;
        let home = tempfile::tempdir().unwrap();
        // SAFETY: serialized with every other test that mutates TEMPO_HOME.
        unsafe { env::set_var(TEMPO_HOME_ENV, home.path()) };
        let legacy = home.path().join("wallet/store.json");
        let channels = home.path().join("wallet/channels.db");
        fs::create_dir_all(&channels).unwrap();
        fs::write(&legacy, LEGACY_STORE).unwrap();

        #[cfg(unix)]
        {
            fs::set_permissions(home.path(), fs::Permissions::from_mode(0o500)).unwrap();
            assert!(try_tempo_accounts_wallet().unwrap().is_none());
            fs::set_permissions(home.path(), fs::Permissions::from_mode(0o700)).unwrap();
        }

        assert!(try_open_tempo_accounts_store().unwrap().is_none());
        fs::remove_dir(&channels).unwrap();
        fs::write(&channels, "db").unwrap();
        assert!(try_open_tempo_accounts_store().unwrap().is_some());
        assert_eq!(fs::read_to_string(home.path().join("foundry/channels.db")).unwrap(), "db");

        // SAFETY: serialized with every other test that mutates TEMPO_HOME.
        unsafe { env::remove_var(TEMPO_HOME_ENV) };
    }
}
