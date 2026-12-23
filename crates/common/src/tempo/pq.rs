//! Post-quantum Tempo keys (T15): ML-DSA-65 (TIP-1193) and SLH-DSA-SHAKE-128s (TIP-1190).
//!
//! Both sign the same 32-byte digest a secp256k1 key signs in each role, in pure mode with an empty
//! context, and carry their public key in the signature. A key's address is derived from its public
//! key.

use super::{configurable_account::ca_error, signer_env_var};
use crate::FoundryTransactionBuilder;
use alloy_network::{Network, TransactionBuilder};
use alloy_primitives::{Address, B256, Bytes, FixedBytes, U256, hex};
use eyre::Result;
use ml_dsa::{B32, MlDsa65};
use slh_dsa::Shake128s;
use std::{borrow::Cow, fmt, sync::Arc};
use tempo_alloy::rpc::{PrimitiveSignatureType, TempoTransactionRequest};
use tempo_primitives::{
    TempoTxEnvelope,
    crypto::{derive_ml_dsa_65_address, derive_slh_dsa_128s_address},
    transaction::{
        KeychainSignature, MlDsa65Signature, PrimitiveSignature, SignatureType,
        SlhDsa128sSignature, TempoSignature,
    },
};

/// The FIPS 204 and FIPS 205 context of every Tempo signature.
const CONTEXT: &[u8] = &[];

/// Length of each of the three seeds that start an SLH-DSA-SHAKE-128s private key.
const SLH_DSA_SEED_LENGTH: usize = 16;

/// A post-quantum Tempo key type.
#[derive(Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum)]
pub enum PqKeyType {
    /// ML-DSA-65 (FIPS 204), whose private key is its 32-byte key generation seed.
    #[value(name = "ml-dsa-65", alias = "mldsa65")]
    MlDsa65,
    /// SLH-DSA-SHAKE-128s (FIPS 205), whose private key is the 64 bytes
    /// `SK.seed || SK.prf || PK.seed || PK.root`.
    #[value(name = "slh-dsa-128s", aliases = ["slhdsa128", "slhdsa128s"])]
    SlhDsa128s,
}

impl fmt::Display for PqKeyType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::MlDsa65 => "ml-dsa-65",
            Self::SlhDsa128s => "slh-dsa-128s",
        })
    }
}

impl From<PqKeyType> for PrimitiveSignatureType {
    fn from(key_type: PqKeyType) -> Self {
        match key_type {
            PqKeyType::MlDsa65 => Self::MlDsa65,
            PqKeyType::SlhDsa128s => Self::SlhDsa128,
        }
    }
}

impl From<PqKeyType> for SignatureType {
    fn from(key_type: PqKeyType) -> Self {
        match key_type {
            PqKeyType::MlDsa65 => Self::MlDsa65,
            PqKeyType::SlhDsa128s => Self::SlhDsa128s,
        }
    }
}

/// A post-quantum Tempo signing key.
#[derive(Clone)]
pub enum PqSigningKey {
    /// An ML-DSA-65 key.
    MlDsa65(Box<ml_dsa::SigningKey<MlDsa65>>),
    /// An SLH-DSA-SHAKE-128s key.
    SlhDsa128s(Box<slh_dsa::SigningKey<Shake128s>>),
}

impl fmt::Debug for PqSigningKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PqSigningKey")
            .field("key_type", &self.key_type())
            .field("address", &self.address())
            .finish_non_exhaustive()
    }
}

impl PqSigningKey {
    /// Generates a random key of `key_type`.
    pub fn random(key_type: PqKeyType) -> Self {
        match key_type {
            PqKeyType::MlDsa65 => Self::from_ml_dsa_65_seed(&B256::random()),
            PqKeyType::SlhDsa128s => {
                Self::from_slh_dsa_128s_seeds(&FixedBytes::<{ 3 * SLH_DSA_SEED_LENGTH }>::random())
            }
        }
    }

    /// Returns the ML-DSA-65 key that `seed` generates.
    pub fn from_ml_dsa_65_seed(seed: &B256) -> Self {
        Self::MlDsa65(Box::new(ml_dsa::SigningKey::from_seed(&B32::from(seed.0))))
    }

    /// Returns the SLH-DSA-SHAKE-128s key that `SK.seed || SK.prf || PK.seed` generates.
    fn from_slh_dsa_128s_seeds(seeds: &FixedBytes<{ 3 * SLH_DSA_SEED_LENGTH }>) -> Self {
        let (sk_seed, seeds) = seeds.split_at(SLH_DSA_SEED_LENGTH);
        let (sk_prf, pk_seed) = seeds.split_at(SLH_DSA_SEED_LENGTH);
        Self::SlhDsa128s(Box::new(slh_dsa::SigningKey::slh_keygen_internal(
            sk_seed, sk_prf, pk_seed,
        )))
    }

    /// Parses the hex private key of a `key_type` key, in the form [`Self::private_key`] returns.
    pub fn from_hex(key_type: PqKeyType, private_key: &str) -> Result<Self> {
        // The error must not repeat the key.
        let bytes = hex::decode(private_key.trim())
            .map_err(|_| eyre::eyre!("invalid {key_type} private key: expected hex"))?;
        Self::from_bytes(key_type, &bytes)
    }

    /// Returns the `key_type` key with the given private key, in the form [`Self::private_key`]
    /// returns.
    pub fn from_bytes(key_type: PqKeyType, private_key: &[u8]) -> Result<Self> {
        // The errors must not repeat the key.
        let invalid =
            |length: usize| eyre::eyre!("invalid {key_type} private key: expected {length} bytes");
        match key_type {
            PqKeyType::MlDsa65 => B256::try_from(private_key)
                .map(|seed| Self::from_ml_dsa_65_seed(&seed))
                .map_err(|_| invalid(B256::len_bytes())),
            PqKeyType::SlhDsa128s => {
                let bytes = FixedBytes::<64>::try_from(private_key)
                    .map_err(|_| invalid(FixedBytes::<64>::len_bytes()))?;
                // `PK.root` follows from the seeds. A mistyped one would derive an address that no
                // signature of the key recovers.
                let key = Self::from_slh_dsa_128s_seeds(&FixedBytes::from_slice(
                    &bytes[..3 * SLH_DSA_SEED_LENGTH],
                ));
                eyre::ensure!(
                    key.private_key().as_ref() == bytes.as_slice(),
                    "invalid {key_type} private key: its public key does not match its seeds"
                );
                Ok(key)
            }
        }
    }

    /// Resolves the key a signer URI names: `ml-dsa-65://KEY` or `slh-dsa-128s://KEY`, or
    /// `ml-dsa-65+env://VAR` or `slh-dsa-128s+env://VAR` for a key in an environment variable.
    ///
    /// Returns `None` for a URI with another scheme.
    pub fn from_uri(uri: &str) -> Result<Option<Self>> {
        let Some((scheme, value)) = uri.trim().split_once("://") else { return Ok(None) };
        let (key_type, env) = match scheme.split_once('+') {
            Some((key_type, source)) if source.eq_ignore_ascii_case("env") => (key_type, true),
            _ => (scheme, false),
        };
        let Ok(key_type) = <PqKeyType as clap::ValueEnum>::from_str(key_type, true) else {
            return Ok(None);
        };
        let private_key = if env { Cow::Owned(signer_env_var(value)?) } else { value.into() };
        Self::from_hex(key_type, &private_key).map(Some)
    }

    /// The key type.
    pub const fn key_type(&self) -> PqKeyType {
        match self {
            Self::MlDsa65(_) => PqKeyType::MlDsa65,
            Self::SlhDsa128s(_) => PqKeyType::SlhDsa128s,
        }
    }

    /// The private key: the seed of an ML-DSA-65 key, or the FIPS 205 encoding of an
    /// SLH-DSA-SHAKE-128s key.
    pub fn private_key(&self) -> Bytes {
        match self {
            Self::MlDsa65(key) => Bytes::copy_from_slice(&key.to_seed()),
            Self::SlhDsa128s(key) => Bytes::copy_from_slice(&key.to_bytes()),
        }
    }

    /// The encoded public key.
    pub fn public_key(&self) -> Bytes {
        match self {
            Self::MlDsa65(key) => {
                Bytes::copy_from_slice(&key.expanded_key().verifying_key().encode())
            }
            Self::SlhDsa128s(key) => {
                let verifying_key: &slh_dsa::VerifyingKey<Shake128s> = (**key).as_ref();
                Bytes::copy_from_slice(&verifying_key.to_bytes())
            }
        }
    }

    /// The address derived from the public key.
    pub fn address(&self) -> Address {
        let public_key = self.public_key();
        match self {
            Self::MlDsa65(_) => derive_ml_dsa_65_address(&public_key),
            Self::SlhDsa128s(_) => derive_slh_dsa_128s_address(&B256::from_slice(&public_key)),
        }
    }

    /// Signs `digest` deterministically.
    pub fn sign_hash(&self, digest: &B256) -> PrimitiveSignature {
        let public_key = self.public_key();
        match self {
            Self::MlDsa65(key) => {
                let signature = key
                    .expanded_key()
                    .sign_deterministic(digest.as_slice(), CONTEXT)
                    .expect("the empty context is valid");
                PrimitiveSignature::MlDsa65(Box::new(MlDsa65Signature {
                    public_key: FixedBytes::from_slice(&public_key),
                    signature: FixedBytes::from_slice(&signature.encode()),
                }))
            }
            Self::SlhDsa128s(key) => {
                let signature = key
                    .try_sign_with_context(digest.as_slice(), CONTEXT, None)
                    .expect("the empty context is valid");
                PrimitiveSignature::SlhDsa128s(Box::new(SlhDsa128sSignature {
                    public_key: B256::from_slice(&public_key),
                    signature: FixedBytes::from_slice(&signature.to_bytes()),
                }))
            }
        }
    }
}

/// Signs Tempo transactions with a post-quantum key: from the key's own account, or, as an access
/// key of another account, with keychain V2 signatures.
#[derive(Clone, Debug)]
pub struct PqAccountSigner {
    key: Arc<PqSigningKey>,
    address: Address,
    /// The account that the key signs for as an access key, if any.
    parent: Option<Address>,
}

impl PqAccountSigner {
    /// Signs with `key` for `from`: as its access key, unless `from` is `None` or the key's own
    /// address.
    pub fn new(key: PqSigningKey, from: Option<Address>) -> Self {
        let address = key.address();
        Self { key: Arc::new(key), address, parent: from.filter(|from| *from != address) }
    }

    /// The transaction sender: the account the access key signs for, else the key's own account.
    pub fn sender(&self) -> Address {
        self.parent.unwrap_or(self.address)
    }

    /// The key's address when it signs as an access key, else `None`.
    pub fn access_key(&self) -> Option<Address> {
        self.parent.map(|_| self.address)
    }

    /// Makes `tx` a Tempo transaction from the sender, whose gas estimate models the key's
    /// signature. Post-quantum signatures only sign Tempo (`0x76`) transactions.
    pub fn prepare_request<N: Network>(&self, tx: &mut N::TransactionRequest)
    where
        N::TransactionRequest: FoundryTransactionBuilder<N>,
    {
        tx.set_from(self.sender());
        if tx.nonce_key().is_none() {
            tx.set_nonce_key(U256::ZERO);
        }
        tx.set_key_type(self.key.key_type().into());
        if let Some(key) = self.access_key() {
            tx.set_key_id(key);
        }
    }

    /// Signs a filled request.
    pub fn sign_request(&self, request: TempoTransactionRequest) -> Result<TempoTxEnvelope> {
        if let Some(from) = request.from() {
            eyre::ensure!(
                from == self.sender(),
                "transaction sender {from} is not {}, which the post-quantum key {} signs for",
                self.sender(),
                self.address
            );
        }
        let tx = request.build_aa().map_err(ca_error)?;
        let signature = self.sign_hash(&tx.signature_hash());
        Ok(TempoTxEnvelope::AA(tx.into_signed(signature)))
    }

    /// Signs the transaction hash `hash`. As an access key, the key signs the keychain V2 hash
    /// `keccak256(0x04 || hash || parent)` instead, and its signature is wrapped in a keychain
    /// signature for the parent.
    fn sign_hash(&self, hash: &B256) -> TempoSignature {
        match self.parent {
            Some(parent) => {
                let signature = self.key.sign_hash(&KeychainSignature::signing_hash(*hash, parent));
                TempoSignature::Keychain(KeychainSignature::new(parent, signature))
            }
            None => TempoSignature::Primitive(self.key.sign_hash(hash)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::ValueEnum;

    fn keys() -> [PqSigningKey; 2] {
        [
            PqSigningKey::from_ml_dsa_65_seed(&B256::repeat_byte(0x65)),
            PqSigningKey::from_slh_dsa_128s_seeds(&FixedBytes::repeat_byte(0x12)),
        ]
    }

    #[test]
    fn signatures_recover_the_key_address() {
        let digest = B256::repeat_byte(0x42);
        for key in keys() {
            let signature = key.sign_hash(&digest);
            assert_eq!(signature.recover_signer(&digest).unwrap(), key.address());
            assert_eq!(key.sign_hash(&digest), signature);

            let other = B256::repeat_byte(0x43);
            assert_ne!(signature.recover_signer(&other).ok(), Some(key.address()));
        }
    }

    #[test]
    fn private_keys_round_trip() {
        for key in keys() {
            let private_key = key.private_key().to_string();
            for private_key in [private_key.as_str(), private_key.trim_start_matches("0x")] {
                let parsed = PqSigningKey::from_hex(key.key_type(), private_key).unwrap();
                assert_eq!(parsed.address(), key.address());
            }
            let uri = format!("{}://{private_key}", key.key_type());
            assert_eq!(PqSigningKey::from_uri(&uri).unwrap().unwrap().address(), key.address());
        }
    }

    #[test]
    fn invalid_private_keys_are_not_repeated_in_errors() {
        let [ml_dsa, slh_dsa] = keys();
        let mut wrong_root = slh_dsa.private_key().to_vec();
        *wrong_root.last_mut().unwrap() ^= 1;
        for (key_type, private_key, error) in [
            (
                PqKeyType::MlDsa65,
                slh_dsa.private_key().to_string(),
                "invalid ml-dsa-65 private key: expected 32 bytes",
            ),
            (
                PqKeyType::MlDsa65,
                "not hex".to_string(),
                "invalid ml-dsa-65 private key: expected hex",
            ),
            (
                PqKeyType::SlhDsa128s,
                ml_dsa.private_key().to_string(),
                "invalid slh-dsa-128s private key: expected 64 bytes",
            ),
            (
                PqKeyType::SlhDsa128s,
                hex::encode(wrong_root),
                "invalid slh-dsa-128s private key: its public key does not match its seeds",
            ),
        ] {
            let err = PqSigningKey::from_hex(key_type, &private_key).unwrap_err();
            assert_eq!(err.to_string(), error);
        }
    }

    #[test]
    fn debug_omits_the_private_key() {
        for key in keys() {
            assert_eq!(
                format!("{key:?}"),
                format!(
                    "PqSigningKey {{ key_type: {:?}, address: {:?}, .. }}",
                    key.key_type(),
                    key.address()
                )
            );
        }
    }

    #[test]
    fn uris_of_other_schemes_are_left_alone() {
        for uri in ["private-key://0x01", "env://KEY", "ledger://", "p256+env://KEY", "0x01"] {
            assert!(PqSigningKey::from_uri(uri).unwrap().is_none(), "{uri}");
        }
        assert_eq!(
            PqSigningKey::from_uri("ml-dsa-65+env://FOUNDRY_UNSET_PQ_KEY").unwrap_err().to_string(),
            "environment variable named by env:// is not set"
        );
    }

    #[test]
    fn account_signatures_recover_the_sender() {
        let hash = B256::repeat_byte(0x42);
        for key in keys() {
            let address = key.address();
            for from in [None, Some(address)] {
                let signer = PqAccountSigner::new(key.clone(), from);
                assert_eq!((signer.sender(), signer.access_key()), (address, None));
                assert_eq!(signer.sign_hash(&hash).recover_signer(&hash).unwrap(), address);
            }

            let parent = Address::repeat_byte(0x11);
            let signer = PqAccountSigner::new(key, Some(parent));
            assert_eq!((signer.sender(), signer.access_key()), (parent, Some(address)));
            let signature = signer.sign_hash(&hash);
            assert_eq!(signature.recover_signer(&hash).unwrap(), parent);
            assert_eq!(signature.as_keychain().unwrap().key_id(&hash).unwrap(), address);
        }
    }

    #[test]
    fn key_type_names() {
        for key_type in PqKeyType::value_variants() {
            assert_eq!(PqKeyType::from_str(&key_type.to_string(), false).as_ref(), Ok(key_type));
        }
        assert_eq!(PqKeyType::from_str("mldsa65", false), Ok(PqKeyType::MlDsa65));
        assert_eq!(PqKeyType::from_str("slhdsa128", false), Ok(PqKeyType::SlhDsa128s));
    }
}
