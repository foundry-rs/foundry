//! Client-side deposit ECIES, mirrored from tempoxyz/zones at a1c15e9f, and TIP-1196 symmetric
//! deposit codes.
//!
//! ECIES source: <https://github.com/tempoxyz/zones/tree/a1c15e9f002a5efd150f56c5076fb35519288396/crates/precompiles/src/ecies.rs>

use super::abi::DepositPayload;
use aes_gcm::{Aes256Gcm, KeyInit, Nonce, aead::Aead};
use alloy_primitives::{Address, B256, U256, keccak256};
use alloy_provider::{Provider, RootProvider};
use eyre::{Result, WrapErr, ensure, eyre};
use hkdf::Hkdf;
use k256::{
    AffinePoint, ProjectivePoint, PublicKey, SecretKey, elliptic_curve::sec1::ToEncodedPoint,
};
use serde::Deserialize;
use serde_json::json;
use sha2::Sha256;
use tempo_alloy::TempoNetwork;
use tempo_contracts::zones::ZonePortal::SymmetricPayload;

/// Encrypt `[recipient(20) | memo(32) | padding(12)]` for the sequencer.
pub(super) fn encrypt_deposit(
    x: B256,
    parity: u8,
    to: Address,
    memo: B256,
    sender: Address,
    portal: Address,
    key_index: U256,
) -> Result<DepositPayload> {
    let mut compressed = [0u8; 33];
    compressed[0] = match parity {
        0 | 1 => parity + 2,
        2 | 3 => parity,
        _ => return Err(eyre!("invalid sequencer encryption key parity")),
    };
    compressed[1..].copy_from_slice(x.as_slice());
    let public = PublicKey::from_sec1_bytes(&compressed)
        .map_err(|_| eyre!("invalid sequencer encryption public key"))?;
    let ephemeral = SecretKey::random(&mut rand_08::thread_rng());
    let encoded = ephemeral.public_key().to_encoded_point(true);
    let ephemeral_x = B256::from_slice(encoded.x().unwrap());
    let shared = AffinePoint::from(
        ProjectivePoint::from(*public.as_affine()) * *ephemeral.to_nonzero_scalar(),
    );
    let shared = shared.to_encoded_point(true);
    let mut info = [0u8; 104];
    info[..20].copy_from_slice(portal.as_slice());
    info[20..52].copy_from_slice(&key_index.to_be_bytes::<32>());
    info[52..84].copy_from_slice(ephemeral_x.as_slice());
    info[84..].copy_from_slice(sender.as_slice());
    let mut key = [0u8; 32];
    Hkdf::<Sha256>::new(Some(b"ecies-aes-key"), shared.x().unwrap())
        .expand(&info, &mut key)
        .map_err(|_| eyre!("deposit key derivation failed"))?;
    let mut plaintext = [0u8; 64];
    plaintext[..20].copy_from_slice(to.as_slice());
    plaintext[20..52].copy_from_slice(memo.as_slice());
    let nonce: [u8; 12] = rand_08::random();
    let mut encrypted = Aes256Gcm::new((&key).into())
        .encrypt(Nonce::from_slice(&nonce), plaintext.as_ref())
        .map_err(|_| eyre!("deposit encryption failed"))?;
    let tag = encrypted.split_off(64);
    Ok(DepositPayload {
        ephemeralPubkeyX: ephemeral_x,
        ephemeralPubkeyYParity: encoded.as_bytes()[0],
        ciphertext: encrypted.into(),
        nonce: nonce.into(),
        tag: tag.as_slice().try_into()?,
    })
}

/// A `zone_issueDepositCodes` response, with the fields a payer checks.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct IssuedDepositCodes {
    chain_id: u64,
    codes: Vec<DepositCode>,
}

/// One deposit code with the blind that its tag commits with.
#[derive(Debug, Deserialize)]
struct DepositCode {
    c0: B256,
    c1: B256,
    tag: B256,
    blind: B256,
}

/// Requests a TIP-1196 deposit code for `to` and `memo` from the zone oracle at `url`, and checks
/// that the code can credit only them on the zone with chain ID `zone_chain_id`.
pub(super) async fn request_symmetric_code(
    url: &str,
    zone_chain_id: u64,
    to: Address,
    memo: B256,
) -> Result<SymmetricPayload> {
    let zone = RootProvider::<TempoNetwork>::new_http(
        url.parse().wrap_err_with(|| format!("invalid zone RPC URL {url:?}"))?,
    );
    let request = json!({
        "recipient": to,
        "memo": memo,
        "count": 1,
        "callerEntropy": B256::random(),
    });
    let issued: IssuedDepositCodes = zone
        .raw_request("zone_issueDepositCodes".into(), (request,))
        .await
        .wrap_err_with(|| format!("zone RPC {url} did not issue a deposit code"))?;
    ensure!(
        issued.chain_id == zone_chain_id,
        "zone RPC {url} issued a deposit code for another zone"
    );
    let [code] = <[_; 1]>::try_from(issued.codes)
        .map_err(|_| eyre!("zone RPC {url} did not return exactly one deposit code"))?;
    ensure!(
        code.tag == symmetric_tag(zone_chain_id, code.blind, to, memo),
        "zone RPC {url} issued a deposit code that does not commit to the recipient and memo"
    );
    Ok(SymmetricPayload { c0: code.c0, c1: code.c1, tag: code.tag })
}

/// TIP-1196 commitment to `recipient` and `memo` on the zone with chain ID `zone_chain_id`.
fn symmetric_tag(zone_chain_id: u64, blind: B256, recipient: Address, memo: B256) -> B256 {
    keccak256(
        [
            b"tempo.zone.deposit.v1".as_slice(),
            &zone_chain_id.to_be_bytes(),
            blind.as_slice(),
            recipient.as_slice(),
            memo.as_slice(),
        ]
        .concat(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy_primitives::{address, b256};

    #[test]
    fn deposit_roundtrip_and_context_binding() {
        let sequencer = SecretKey::from_slice(&[7; 32]).unwrap();
        let public = sequencer.public_key().to_encoded_point(true);
        let x = B256::from_slice(public.x().unwrap());
        let to = Address::repeat_byte(0xbb);
        let memo = B256::repeat_byte(0xcc);
        let sender = Address::repeat_byte(0xdd);
        let portal = Address::repeat_byte(0xaa);
        let index = U256::from(42);
        let payload =
            encrypt_deposit(x, public.as_bytes()[0], to, memo, sender, portal, index).unwrap();
        assert_eq!(payload.ciphertext.len(), 64);
        let mut ephemeral = [0u8; 33];
        ephemeral[0] = payload.ephemeralPubkeyYParity;
        ephemeral[1..].copy_from_slice(payload.ephemeralPubkeyX.as_slice());
        let ephemeral = PublicKey::from_sec1_bytes(&ephemeral).unwrap();
        let shared = AffinePoint::from(
            ProjectivePoint::from(*ephemeral.as_affine()) * *sequencer.to_nonzero_scalar(),
        );
        let shared = shared.to_encoded_point(true);
        // Zones' decryption context is packed, not ABI-padded.
        let mut info = [
            portal.as_slice(),
            &index.to_be_bytes::<32>(),
            payload.ephemeralPubkeyX.as_slice(),
            sender.as_slice(),
        ]
        .concat();
        let mut ciphertext = payload.ciphertext.to_vec();
        ciphertext.extend_from_slice(payload.tag.as_slice());
        let mut key = [0u8; 32];
        Hkdf::<Sha256>::new(Some(b"ecies-aes-key"), shared.x().unwrap())
            .expand(&info, &mut key)
            .unwrap();
        let cipher = Aes256Gcm::new((&key).into());
        let plaintext = cipher
            .decrypt(Nonce::from_slice(payload.nonce.as_slice()), ciphertext.as_slice())
            .unwrap();
        assert_eq!(&plaintext[..20], to.as_slice());
        assert_eq!(&plaintext[20..52], memo.as_slice());
        assert_eq!(&plaintext[52..], &[0; 12]);
        // Changing any bound field must fail authentication.
        for offset in [0, 20, 52, 84] {
            info[offset] ^= 1;
            Hkdf::<Sha256>::new(Some(b"ecies-aes-key"), shared.x().unwrap())
                .expand(&info, &mut key)
                .unwrap();
            assert!(
                Aes256Gcm::new((&key).into())
                    .decrypt(Nonce::from_slice(payload.nonce.as_slice()), ciphertext.as_slice())
                    .is_err()
            );
            info[offset] ^= 1;
        }
        let second =
            encrypt_deposit(x, public.as_bytes()[0], to, memo, sender, portal, index).unwrap();
        assert_ne!(payload.ephemeralPubkeyX, second.ephemeralPubkeyX);
        assert_ne!(payload.nonce, second.nonce);
    }

    #[test]
    fn rejects_invalid_encryption_keys() {
        for parity in [0, 1, 2, 3, 4, 255] {
            assert!(
                encrypt_deposit(
                    B256::repeat_byte(0xff),
                    parity,
                    Address::ZERO,
                    B256::ZERO,
                    Address::ZERO,
                    Address::ZERO,
                    U256::ZERO
                )
                .is_err()
            );
        }
    }

    /// The conformance vector in TIP-1196.
    #[test]
    fn symmetric_tag_matches_tip_vector() {
        let blind = b256!("0x9f49c6dbd22964ce326a85508e10996401baaf2da393a43f18d355205f83bd3f");
        let recipient = address!("0x2222222222222222222222222222222222222222");
        let memo = b256!("0x00000000000000000000000000000000000000000000000000000000deadbeef");
        let tag = b256!("0xd8c6e3286d770fa27f259ea4a6226d38b42780b27d82d6f64c584d7f10eec5d1");
        assert_eq!(symmetric_tag(42170007, blind, recipient, memo), tag);
        assert_ne!(symmetric_tag(42170008, blind, recipient, memo), tag);
    }
}
