//! Post-quantum Tempo account keys: ML-DSA-87 (FIPS 204, signature type `0x0a`) and
//! SLH-DSA-SHA2-128s (FIPS 205, signature type `0x06`).
//!
//! Both sign a role payload ([`SlhDsaPayload`]): a FIPS context string and a message `X`. ML-DSA-87
//! signs `SHA-512(X)` in pure mode under the context, SLH-DSA the HashSLH-DSA message `M'`. Keys
//! derive their 20-byte Tempo address from the public key.

use alloy_primitives::{Address, B256, Bytes, FixedBytes, hex};
use eyre::Result;
use ml_dsa::{MlDsa87, Seed};
use slh_dsa::Sha2_128s;
use std::{fmt, str::FromStr};
use tempo_primitives::{
    crypto::{SlhDsaPayload, derive_ml_dsa_87_address, derive_slh_dsa_128s_address},
    transaction::{MlDsa87Signature, PrimitiveSignature, SlhDsa128sSignature},
};

/// Length of an ML-DSA-87 private key: the FIPS 204 key generation seed `xi`.
pub const ML_DSA_87_PRIVATE_KEY_LENGTH: usize = 32;

/// Length of an SLH-DSA-SHA2-128s private key: `SK.seed || SK.prf || PK.seed || PK.root`.
pub const SLH_DSA_128S_PRIVATE_KEY_LENGTH: usize = 64;

/// Length of the SLH-DSA-SHA2-128s key generation seeds `SK.seed || SK.prf || PK.seed`.
const SLH_DSA_128S_SEEDS_LENGTH: usize = 48;

/// A post-quantum Tempo key type.
#[derive(Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum)]
pub enum PqKeyType {
    /// ML-DSA-87 (FIPS 204), signature type `0x0a`.
    #[value(name = "ml-dsa-87", alias = "mldsa87")]
    MlDsa87,
    /// SLH-DSA-SHA2-128s (FIPS 205), signature type `0x06`.
    #[value(name = "slh-dsa-128s", alias = "slhdsa128")]
    SlhDsa128s,
}

impl fmt::Display for PqKeyType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::MlDsa87 => "ml-dsa-87",
            Self::SlhDsa128s => "slh-dsa-128s",
        })
    }
}

impl FromStr for PqKeyType {
    type Err = eyre::Report;

    fn from_str(s: &str) -> Result<Self> {
        <Self as clap::ValueEnum>::from_str(s, true)
            .map_err(|_| eyre::eyre!("unknown post-quantum key type {s:?}"))
    }
}

/// A post-quantum signing key.
#[derive(Clone)]
pub enum PqSigningKey {
    /// An ML-DSA-87 key.
    MlDsa87(Box<ml_dsa::SigningKey<MlDsa87>>),
    /// An SLH-DSA-SHA2-128s key.
    SlhDsa128s(Box<slh_dsa::SigningKey<Sha2_128s>>),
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
            PqKeyType::MlDsa87 => Self::from_ml_dsa_87_seed(B256::random()),
            PqKeyType::SlhDsa128s => {
                Self::from_slh_dsa_128s_seeds(&FixedBytes::<SLH_DSA_128S_SEEDS_LENGTH>::random())
            }
        }
    }

    /// The ML-DSA-87 key generated from the 32-byte seed `seed` (`ML-DSA.KeyGen_internal`).
    pub fn from_ml_dsa_87_seed(seed: B256) -> Self {
        Self::MlDsa87(Box::new(ml_dsa::SigningKey::from_seed(&Seed::from(seed.0))))
    }

    /// The SLH-DSA-SHA2-128s key generated from `SK.seed || SK.prf || PK.seed`
    /// (`slh_keygen_internal`).
    fn from_slh_dsa_128s_seeds(seeds: &[u8; SLH_DSA_128S_SEEDS_LENGTH]) -> Self {
        Self::SlhDsa128s(Box::new(slh_dsa::SigningKey::slh_keygen_internal(
            &seeds[..16],
            &seeds[16..32],
            &seeds[32..],
        )))
    }

    /// Parses a hex private key of `key_type`: the 32-byte seed of an ML-DSA-87 key, or the
    /// 64-byte private key, or the 48-byte key generation seeds, of an SLH-DSA-SHA2-128s key.
    pub fn from_hex(key_type: PqKeyType, private_key: &str) -> Result<Self> {
        let bytes = hex::decode(private_key.trim())
            .map_err(|_| eyre::eyre!("invalid {key_type} private key: expected hex"))?;
        match key_type {
            PqKeyType::MlDsa87 => {
                let seed = B256::try_from(bytes.as_slice()).map_err(|_| {
                    eyre::eyre!(
                        "invalid ml-dsa-87 private key: expected the \
                         {ML_DSA_87_PRIVATE_KEY_LENGTH}-byte seed"
                    )
                })?;
                Ok(Self::from_ml_dsa_87_seed(seed))
            }
            PqKeyType::SlhDsa128s => match bytes.len() {
                SLH_DSA_128S_SEEDS_LENGTH => {
                    Ok(Self::from_slh_dsa_128s_seeds(bytes.as_slice().try_into()?))
                }
                SLH_DSA_128S_PRIVATE_KEY_LENGTH => {
                    // `SK.seed || SK.prf || PK.seed || PK.root`: regenerate the key from its seeds
                    // so a mistyped `PK.root` cannot yield an address no signature verifies for.
                    let key = Self::from_slh_dsa_128s_seeds(
                        bytes[..SLH_DSA_128S_SEEDS_LENGTH].try_into()?,
                    );
                    eyre::ensure!(
                        key.private_key().as_ref() == bytes.as_slice(),
                        "invalid slh-dsa-128s private key: its public key root does not match its \
                         seeds"
                    );
                    Ok(key)
                }
                _ => eyre::bail!(
                    "invalid slh-dsa-128s private key: expected {SLH_DSA_128S_PRIVATE_KEY_LENGTH} \
                     bytes (or the {SLH_DSA_128S_SEEDS_LENGTH}-byte key generation seeds)"
                ),
            },
        }
    }

    /// The key type.
    pub const fn key_type(&self) -> PqKeyType {
        match self {
            Self::MlDsa87(_) => PqKeyType::MlDsa87,
            Self::SlhDsa128s(_) => PqKeyType::SlhDsa128s,
        }
    }

    /// The private key in the form [`Self::from_hex`] parses: the seed of an ML-DSA-87 key, the
    /// 64-byte private key of an SLH-DSA-SHA2-128s key.
    pub fn private_key(&self) -> Bytes {
        match self {
            Self::MlDsa87(key) => Bytes::copy_from_slice(key.as_seed().as_slice()),
            Self::SlhDsa128s(key) => Bytes::copy_from_slice(&key.to_bytes()),
        }
    }

    /// The encoded public key.
    pub fn public_key(&self) -> Bytes {
        match self {
            Self::MlDsa87(key) => {
                Bytes::copy_from_slice(&key.expanded_key().verifying_key().encode())
            }
            Self::SlhDsa128s(key) => {
                let verifying_key: &slh_dsa::VerifyingKey<Sha2_128s> = (**key).as_ref();
                Bytes::copy_from_slice(&verifying_key.to_bytes())
            }
        }
    }

    /// The Tempo address derived from the public key.
    pub fn address(&self) -> Address {
        match self {
            Self::MlDsa87(_) => derive_ml_dsa_87_address(&self.public_key()),
            Self::SlhDsa128s(_) => {
                derive_slh_dsa_128s_address(&B256::from_slice(&self.public_key()))
            }
        }
    }

    /// Signs the role payload `payload` deterministically.
    pub fn sign_payload(&self, payload: &SlhDsaPayload) -> PrimitiveSignature {
        match self {
            Self::MlDsa87(key) => {
                let signature = key
                    .expanded_key()
                    .sign_deterministic(payload.ml_dsa_message().as_slice(), payload.context)
                    .expect("Tempo role contexts are at most 255 bytes");
                PrimitiveSignature::MlDsa87(MlDsa87Signature {
                    public_key: self.public_key(),
                    signature: Bytes::copy_from_slice(&signature.encode()),
                })
            }
            Self::SlhDsa128s(key) => {
                let signature = key.slh_sign_internal(&[&payload.hash_slh_dsa_message()], None);
                PrimitiveSignature::SlhDsa128s(SlhDsa128sSignature {
                    public_key: B256::from_slice(&self.public_key()),
                    signature: Bytes::copy_from_slice(&signature.to_bytes()),
                })
            }
        }
    }

    /// Signs `hash` for `ISignatureVerifier.recover` and `verify` (context `tempo:message:v1`).
    pub fn sign_message(&self, hash: B256) -> PrimitiveSignature {
        self.sign_payload(&SlhDsaPayload::message(hash))
    }

    /// Signs `hash` as an owner approval of the configurable account `account` with
    /// configuration version `version` for `verifyConfigurableAccount`.
    pub fn sign_configurable_message(
        &self,
        hash: B256,
        account: Address,
        version: u64,
    ) -> PrimitiveSignature {
        self.sign_payload(&SlhDsaPayload::configurable_message(hash, account, version))
    }

    /// Signs a standalone sender's transaction, whose signing bytes are `signing_bytes`.
    pub fn sign_tx(&self, signing_bytes: &[u8]) -> PrimitiveSignature {
        self.sign_payload(&SlhDsaPayload::tx(signing_bytes))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ml_dsa_87_signs_verifier_messages() {
        let key = PqSigningKey::from_ml_dsa_87_seed(B256::repeat_byte(7));
        assert_eq!(key.public_key().len(), 2_592);
        let hash = B256::repeat_byte(0x42);
        let signature = key.sign_message(hash);
        // Type byte, public key and signature.
        assert_eq!(signature.to_bytes().len(), 1 + 2_592 + 4_627);
        assert_eq!(signature.to_bytes()[0], 0x0a);
        assert_eq!(signature.recover_message_signer(&hash).unwrap(), key.address());
        assert!(signature.recover_message_signer(&B256::repeat_byte(0x43)).is_err());
        // Deterministic signing.
        assert_eq!(signature, key.sign_message(hash));
    }

    #[test]
    fn slh_dsa_128s_signs_verifier_messages() {
        let key = PqSigningKey::from_hex(PqKeyType::SlhDsa128s, &hex::encode([3u8; 48])).unwrap();
        let hash = B256::repeat_byte(0x42);
        let signature = key.sign_message(hash);
        assert_eq!(signature.to_bytes()[0], 0x06);
        assert_eq!(signature.recover_message_signer(&hash).unwrap(), key.address());
    }

    #[test]
    fn private_keys_round_trip() {
        for key_type in [PqKeyType::MlDsa87, PqKeyType::SlhDsa128s] {
            let key = PqSigningKey::random(key_type);
            let parsed = PqSigningKey::from_hex(key_type, &key.private_key().to_string()).unwrap();
            assert_eq!(parsed.address(), key.address());
            assert_eq!(parsed.public_key(), key.public_key());
        }
        assert!(PqSigningKey::from_hex(PqKeyType::MlDsa87, "0x1234").is_err());
        assert!(PqSigningKey::from_hex(PqKeyType::SlhDsa128s, &hex::encode([0u8; 32])).is_err());
        // A 64-byte SLH-DSA key whose `PK.root` does not match its seeds is rejected.
        let mut mistyped = PqSigningKey::random(PqKeyType::SlhDsa128s).private_key().to_vec();
        mistyped[63] ^= 1;
        assert!(PqSigningKey::from_hex(PqKeyType::SlhDsa128s, &hex::encode(mistyped)).is_err());
    }

    #[test]
    fn parses_key_type_names() {
        assert_eq!("ml-dsa-87".parse::<PqKeyType>().unwrap(), PqKeyType::MlDsa87);
        assert_eq!("slh-dsa-128s".parse::<PqKeyType>().unwrap(), PqKeyType::SlhDsa128s);
        assert!("ml-dsa-65".parse::<PqKeyType>().is_err());
    }
}
