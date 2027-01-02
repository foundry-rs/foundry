use alloy_dyn_abi::TypedData;
use alloy_primitives::{Address, B256, Signature, hex};
use alloy_signer::Signer;
use eyre::Result;
use foundry_wallets::WalletSigner;
use serde_json::json;
use std::time::{SystemTime, UNIX_EPOCH};

const DELEGATE_TOTP_PERIOD_SECS: u64 = 60 * 60;

pub async fn sign_delegate(
    signer: &WalletSigner,
    delegate: Address,
    chain_id: u64,
) -> Result<String> {
    let totp = SystemTime::now().duration_since(UNIX_EPOCH).expect("time went backwards").as_secs()
        / DELEGATE_TOTP_PERIOD_SECS;
    let typed_data = delegate_typed_data(delegate, chain_id, totp)?;
    sign_delegate_typed_data(signer, &typed_data, matches!(signer, WalletSigner::Trezor(_))).await
}

pub async fn sign_safe_hash(signer: &WalletSigner, safe_tx_hash: B256) -> Result<String> {
    let signature = signer.sign_message(safe_tx_hash.as_slice()).await?;
    Ok(normalize_signature(&signature, true))
}

fn delegate_typed_data(delegate: Address, chain_id: u64, totp: u64) -> Result<TypedData> {
    Ok(serde_json::from_value(json!({
        "types": {
            "EIP712Domain": [
                { "name": "name", "type": "string" },
                { "name": "version", "type": "string" },
                { "name": "chainId", "type": "uint256" }
            ],
            "Delegate": [
                { "name": "delegateAddress", "type": "address" },
                { "name": "totp", "type": "uint256" }
            ]
        },
        "primaryType": "Delegate",
        "domain": {
            "name": "Safe Transaction Service",
            "version": "1.0",
            "chainId": chain_id
        },
        "message": {
            "delegateAddress": delegate.to_checksum(None),
            "totp": totp
        }
    }))?)
}

async fn sign_delegate_typed_data(
    signer: &WalletSigner,
    typed_data: &TypedData,
    safe_eth_sign: bool,
) -> Result<String> {
    let signature = if safe_eth_sign {
        signer.sign_message(typed_data.eip712_signing_hash()?.as_slice()).await?
    } else {
        signer.sign_dynamic_typed_data(typed_data).await?
    };
    Ok(normalize_signature(&signature, safe_eth_sign))
}

/// Encodes `signature` with `v` as 27 or 28, plus 4 for Safe's `eth_sign` signature type.
fn normalize_signature(signature: &Signature, safe_eth_sign: bool) -> String {
    let mut signature = signature.as_bytes();
    if safe_eth_sign {
        signature[64] += 4;
    }
    hex::encode_prefixed(signature)
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy_primitives::U256;

    #[test]
    fn normalizes_signature_v() {
        let signature = |y_parity| Signature::new(U256::ZERO, U256::ZERO, y_parity);
        let encoded = |v: &str| format!("0x{}{v}", "00".repeat(64));
        assert_eq!(normalize_signature(&signature(false), false), encoded("1b"));
        assert_eq!(normalize_signature(&signature(true), false), encoded("1c"));
        assert_eq!(normalize_signature(&signature(false), true), encoded("1f"));
        assert_eq!(normalize_signature(&signature(true), true), encoded("20"));
    }

    #[tokio::test]
    async fn signs_delegate_typed_data_with_supported_safe_signatures() -> Result<()> {
        let typed_data = delegate_typed_data(Address::repeat_byte(0x11), 1, 1)?;
        let signer = WalletSigner::from_private_key(&B256::repeat_byte(1))?;
        let signing_hash = typed_data.eip712_signing_hash()?;

        for safe_eth_sign in [false, true] {
            let signature = sign_delegate_typed_data(&signer, &typed_data, safe_eth_sign).await?;
            let mut bytes = hex::decode(signature.strip_prefix("0x").unwrap())?;
            if safe_eth_sign {
                assert!(matches!(bytes[64], 31 | 32));
                bytes[64] -= 4;
            } else {
                assert!(matches!(bytes[64], 27 | 28));
            }
            let signature = Signature::from_raw(&bytes)?;
            let recovered = if safe_eth_sign {
                signature.recover_address_from_msg(signing_hash.as_slice())?
            } else {
                signature.recover_address_from_prehash(&signing_hash)?
            };
            assert_eq!(recovered, signer.address());
        }
        Ok(())
    }
}
