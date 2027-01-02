use super::contracts::{ISafe, SafeTx};
use alloy_network::Ethereum;
use alloy_primitives::{Address, B256, Bytes, U256};
use alloy_sol_types::{SolStruct, eip712_domain};
use clap::Args;
use eyre::{Context, Result, ensure};
use reqwest::{Client, Method, Url, header};
use serde::{Deserialize, Deserializer, Serialize, de::DeserializeOwned};
use serde_json::{Value, json};
use std::str::FromStr;

const SAFE_SIGNATURE_LENGTH: usize = 65;
const CONTRACT_SIGNATURE_HEADER_LENGTH: usize = SAFE_SIGNATURE_LENGTH + U256::BYTES;
const P256_SIGNATURE_DATA_LENGTH: usize = 128;
const P256_SIGNATURE_LENGTH: usize = SAFE_SIGNATURE_LENGTH + P256_SIGNATURE_DATA_LENGTH;

#[derive(Args, Clone, Debug)]
pub struct SafeServiceOpts {
    /// Safe Transaction Service URL. Inferred from the RPC chain ID when omitted.
    /// The `/api` suffix is optional.
    #[arg(long, env = "SAFE_TRANSACTION_SERVICE_URL")]
    pub service_url: Option<Url>,

    /// Safe Transaction Service API key.
    #[arg(long, env = "SAFE_API_KEY")]
    api_key: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SafeTransaction {
    pub safe: Address,
    pub to: Address,
    #[serde(deserialize_with = "deserialize_number_string")]
    pub value: String,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub data: Bytes,
    pub operation: u8,
    #[serde(deserialize_with = "deserialize_number_string")]
    pub safe_tx_gas: String,
    #[serde(deserialize_with = "deserialize_number_string")]
    pub base_gas: String,
    #[serde(deserialize_with = "deserialize_number_string")]
    pub gas_price: String,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub gas_token: Address,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub refund_receiver: Address,
    #[serde(deserialize_with = "deserialize_number_string")]
    pub nonce: String,
    #[serde(alias = "contractTransactionHash")]
    pub safe_tx_hash: B256,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub confirmations: Vec<SafeConfirmation>,
    #[serde(default)]
    pub is_executed: bool,
    #[serde(default)]
    pub transaction_hash: Option<B256>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SafeConfirmation {
    owner: Address,
    #[serde(default)]
    signature: Option<Bytes>,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SafeDelegate {
    safe: Option<Address>,
    delegate: Address,
    delegator: Address,
    label: String,
}

#[derive(Debug, Deserialize)]
pub struct SafeDelegatesResponse {
    #[serde(default)]
    pub next: Option<String>,
    pub results: Vec<SafeDelegate>,
}

impl SafeTransaction {
    fn number(value: &str, field: &str) -> Result<U256> {
        U256::from_str(value).wrap_err_with(|| format!("invalid {field} in transaction"))
    }

    /// Parses the transaction into the struct the Safe contract hashes and executes.
    fn safe_tx(&self) -> Result<SafeTx> {
        Ok(SafeTx {
            to: self.to,
            value: Self::number(&self.value, "value")?,
            data: self.data.clone(),
            operation: self.operation,
            safeTxGas: Self::number(&self.safe_tx_gas, "safeTxGas")?,
            baseGas: Self::number(&self.base_gas, "baseGas")?,
            gasPrice: Self::number(&self.gas_price, "gasPrice")?,
            gasToken: self.gas_token,
            refundReceiver: self.refund_receiver,
            nonce: Self::number(&self.nonce, "nonce")?,
        })
    }

    /// Computes a standard Safe transaction hash locally and checks that the contract agrees.
    pub async fn calculate_hash<P>(&self, provider: &P, chain_id: u64) -> Result<B256>
    where
        P: alloy_provider::Provider<Ethereum>,
    {
        self.hash_safe_tx(&self.safe_tx()?, provider, chain_id).await
    }

    /// Computes the hash of `transaction`, the parsed form of this transaction, like
    /// [`Self::calculate_hash`].
    async fn hash_safe_tx<P>(
        &self,
        transaction: &SafeTx,
        provider: &P,
        chain_id: u64,
    ) -> Result<B256>
    where
        P: alloy_provider::Provider<Ethereum>,
    {
        let calculated = transaction.eip712_signing_hash(&eip712_domain! {
            chain_id: chain_id,
            verifying_contract: self.safe,
        });
        // Safe v1.0.0 through v1.2.0 omit the chain ID from the domain.
        let legacy = transaction.eip712_signing_hash(&eip712_domain! {
            verifying_contract: self.safe,
        });
        let remote = ISafe::new(self.safe, provider)
            .getTransactionHash(
                transaction.to,
                transaction.value,
                transaction.data.clone(),
                transaction.operation,
                transaction.safeTxGas,
                transaction.baseGas,
                transaction.gasPrice,
                transaction.gasToken,
                transaction.refundReceiver,
                transaction.nonce,
            )
            .call()
            .await
            .wrap_err("failed to calculate Safe transaction hash")?;
        ensure!(
            remote == calculated || remote == legacy,
            "Safe transaction hash mismatch: contract returned {remote}, locally calculated {calculated} (chain ID {chain_id}) or {legacy} (pre-v1.3.0 Safe)"
        );
        if remote == legacy {
            sh_warn!(
                "This Safe uses a pre-v1.3.0 transaction hash without a chain ID. Its signatures can be replayed on other chains."
            )?;
        }
        Ok(remote)
    }

    /// Checks that this transaction belongs to `expected_safe` and matches its stated hash, and
    /// returns it parsed.
    pub async fn verify_hash<P>(
        &self,
        expected_safe: Address,
        provider: &P,
        chain_id: u64,
    ) -> Result<SafeTx>
    where
        P: alloy_provider::Provider<Ethereum>,
    {
        ensure!(
            self.safe == expected_safe,
            "Transaction Service returned Safe {}, expected {expected_safe}",
            self.safe
        );
        ensure!(self.operation <= 1, "invalid Safe operation: {}", self.operation);
        let transaction = self.safe_tx()?;
        let calculated = self.hash_safe_tx(&transaction, provider, chain_id).await?;
        ensure!(
            calculated == self.safe_tx_hash,
            "Safe transaction hash mismatch: service/file returned {}, calculated {calculated}",
            self.safe_tx_hash
        );
        Ok(transaction)
    }

    pub fn proposal_body(
        &self,
        sender: Address,
        signature: String,
        origin: Option<String>,
    ) -> Value {
        let mut body = json!({
            "to": self.to.to_checksum(None),
            "value": self.value,
            "data": self.data,
            "operation": self.operation,
            "safeTxGas": self.safe_tx_gas,
            "baseGas": self.base_gas,
            "gasPrice": self.gas_price,
            "gasToken": self.gas_token.to_checksum(None),
            "refundReceiver": self.refund_receiver.to_checksum(None),
            "nonce": self.nonce,
            "contractTransactionHash": self.safe_tx_hash,
            "sender": sender.to_checksum(None),
            "signature": signature,
        });
        if let Some(origin) = origin {
            body["origin"] = Value::String(origin);
        }
        body
    }

    pub fn packed_signatures(&self) -> Result<Bytes> {
        let mut confirmations = self.confirmations.iter().collect::<Vec<_>>();
        confirmations.sort_unstable_by_key(|confirmation| confirmation.owner);
        let static_len = confirmations.len() * SAFE_SIGNATURE_LENGTH;
        let mut signatures = Vec::with_capacity(static_len);
        let mut dynamic = Vec::new();
        for confirmation in confirmations {
            let signature = confirmation.signature.as_ref().ok_or_else(|| {
                eyre::eyre!("confirmation from {} does not contain a signature", confirmation.owner)
            })?;
            ensure!(
                signature.len() >= SAFE_SIGNATURE_LENGTH,
                "invalid signature from {}: expected at least {SAFE_SIGNATURE_LENGTH} bytes, got {}",
                confirmation.owner,
                signature.len()
            );
            let v = signature[SAFE_SIGNATURE_LENGTH - 1];
            match v {
                // Contract (v = 0) and P-256 (v = 2) signatures carry dynamic data after the
                // static part, which points at the dynamic offset.
                0 | 2 => {
                    let kind = if v == 0 { "contract" } else { "P-256" };
                    if v == 0 {
                        ensure!(
                            signature.len() >= CONTRACT_SIGNATURE_HEADER_LENGTH,
                            "contract signature from {} does not contain a length",
                            confirmation.owner
                        );
                        let data_len = U256::from_be_slice(
                            &signature[SAFE_SIGNATURE_LENGTH..CONTRACT_SIGNATURE_HEADER_LENGTH],
                        );
                        ensure!(
                            data_len
                                == U256::from(signature.len() - CONTRACT_SIGNATURE_HEADER_LENGTH),
                            "invalid contract signature length from {}: expected {}, got {data_len}",
                            confirmation.owner,
                            signature.len() - CONTRACT_SIGNATURE_HEADER_LENGTH
                        );
                    } else {
                        ensure!(
                            signature.len() == P256_SIGNATURE_LENGTH,
                            "invalid P-256 signature from {}: expected {P256_SIGNATURE_LENGTH} bytes, got {}",
                            confirmation.owner,
                            signature.len()
                        );
                    }
                    let offset =
                        U256::from_be_slice(&signature[U256::BYTES..SAFE_SIGNATURE_LENGTH - 1]);
                    ensure!(
                        offset == U256::from(SAFE_SIGNATURE_LENGTH),
                        "invalid {kind} signature offset from {}: expected {SAFE_SIGNATURE_LENGTH}, got {offset}",
                        confirmation.owner
                    );

                    signatures.extend_from_slice(&signature[..U256::BYTES]);
                    signatures.extend_from_slice(
                        &U256::from(static_len + dynamic.len()).to_be_bytes::<{ U256::BYTES }>(),
                    );
                    signatures.push(v);
                    dynamic.extend_from_slice(&signature[SAFE_SIGNATURE_LENGTH..]);
                }
                1 => {
                    eyre::bail!(
                        "approved-hash signatures (v = 1) are not supported by `cast safe execute`"
                    );
                }
                _ => {
                    ensure!(
                        signature.len() == SAFE_SIGNATURE_LENGTH,
                        "invalid signature from {}: expected {SAFE_SIGNATURE_LENGTH} bytes, got {}",
                        confirmation.owner,
                        signature.len()
                    );
                    signatures.extend_from_slice(signature);
                }
            }
        }
        ensure!(!signatures.is_empty(), "Safe transaction has no confirmations");
        signatures.extend_from_slice(&dynamic);
        Ok(signatures.into())
    }

    pub fn show_transaction_summary(&self, chain_id: u64) -> Result<()> {
        let operation = if self.operation == 0 { "CALL" } else { "DELEGATECALL" };
        sh_status!("Safe transaction: {}", self.safe_tx_hash)?;
        sh_status!("  Chain ID:        {chain_id}")?;
        sh_status!("  Safe:            {}", self.safe)?;
        sh_status!("  To:              {}", self.to)?;
        sh_status!("  Value:           {}", self.value)?;
        sh_status!("  Operation:       {} ({operation})", self.operation)?;
        sh_status!("  Safe tx gas:     {}", self.safe_tx_gas)?;
        sh_status!("  Base gas:        {}", self.base_gas)?;
        sh_status!("  Gas price:       {}", self.gas_price)?;
        sh_status!("  Gas token:       {}", self.gas_token)?;
        sh_status!("  Refund receiver: {}", self.refund_receiver)?;
        sh_status!("  Nonce:           {}", self.nonce)?;
        sh_status!("  Data:            {}", self.data)?;
        Ok(())
    }
}

impl SafeServiceOpts {
    pub const fn new(service_url: Option<Url>, api_key: Option<String>) -> Self {
        Self { service_url, api_key }
    }

    pub fn endpoint(&self, chain_id: u64, path: &str) -> Result<Url> {
        let mut url = match &self.service_url {
            Some(url) => url.clone(),
            None => default_service_url(chain_id)?,
        };
        let mut endpoint = url.path().trim_end_matches('/').to_string();
        if !endpoint.ends_with("/api") {
            endpoint.push_str("/api");
        }
        endpoint.push('/');
        endpoint.push_str(path.trim_start_matches('/'));
        url.set_path(&endpoint);
        url.set_query(None);
        url.set_fragment(None);
        Ok(url)
    }

    pub fn request(&self, method: Method, url: Url) -> reqwest::RequestBuilder {
        let request = Client::new()
            .request(method, url)
            .header(header::ACCEPT, "application/json")
            .header(header::CONTENT_TYPE, "application/json");
        if let Some(api_key) = &self.api_key { request.bearer_auth(api_key) } else { request }
    }

    /// Sends `request` and returns the successful response body.
    async fn send(&self, request: reqwest::RequestBuilder) -> Result<String> {
        let response = request.send().await.wrap_err("Safe Transaction Service request failed")?;
        let status = response.status();
        let text = response.text().await.wrap_err("failed to read Transaction Service response")?;
        ensure!(status.is_success(), "Safe Transaction Service returned {status}: {}", text.trim());
        Ok(text)
    }

    pub async fn response<T: DeserializeOwned>(
        &self,
        request: reqwest::RequestBuilder,
    ) -> Result<T> {
        serde_json::from_str(&self.send(request).await?)
            .wrap_err("invalid Transaction Service response")
    }

    pub async fn empty_response(&self, request: reqwest::RequestBuilder) -> Result<()> {
        self.send(request).await.map(drop)
    }

    pub async fn get_transaction(
        &self,
        chain_id: u64,
        api_version: &str,
        safe_tx_hash: B256,
    ) -> Result<SafeTransaction> {
        let url = self
            .endpoint(chain_id, &format!("{api_version}/multisig-transactions/{safe_tx_hash}/"))?;
        let transaction: SafeTransaction = self.response(self.request(Method::GET, url)).await?;
        ensure!(
            transaction.safe_tx_hash == safe_tx_hash,
            "Transaction Service returned a different Safe transaction hash"
        );
        Ok(transaction)
    }

    pub async fn next_nonce(
        &self,
        chain_id: u64,
        safe: Address,
        onchain_nonce: U256,
    ) -> Result<U256> {
        let response: Value = self
            .response(self.request(Method::GET, self.next_nonce_endpoint(chain_id, safe)?))
            .await?;
        let Some(nonce) = response
            .get("results")
            .and_then(Value::as_array)
            .and_then(|results| results.first())
            .and_then(|tx| tx.get("nonce"))
        else {
            return Ok(onchain_nonce);
        };
        let nonce = match nonce {
            Value::String(nonce) => U256::from_str(nonce),
            Value::Number(nonce) => U256::from_str(&nonce.to_string()),
            _ => eyre::bail!("invalid nonce returned by Safe Transaction Service"),
        }
        .wrap_err("invalid nonce returned by Safe Transaction Service")?;
        Ok(std::cmp::max(onchain_nonce, nonce.saturating_add(U256::ONE)))
    }

    fn next_nonce_endpoint(&self, chain_id: u64, safe: Address) -> Result<Url> {
        let mut url = self.endpoint(
            chain_id,
            &format!("v1/safes/{}/multisig-transactions/", safe.to_checksum(None)),
        )?;
        url.query_pairs_mut()
            .append_pair("executed", "false")
            .append_pair("ordering", "-nonce")
            .append_pair("limit", "1");
        Ok(url)
    }
}

fn deserialize_number_string<'de, D>(deserializer: D) -> Result<String, D::Error>
where
    D: Deserializer<'de>,
{
    match Value::deserialize(deserializer)? {
        Value::String(value) => Ok(value),
        Value::Number(value) => Ok(value.to_string()),
        value => Err(serde::de::Error::custom(format!("expected number or string, got {value}"))),
    }
}

fn deserialize_null_default<'de, D, T>(deserializer: D) -> Result<T, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de> + Default,
{
    Ok(Option::<T>::deserialize(deserializer)?.unwrap_or_default())
}

/// Returns the EIP-3770 short name used by the Safe Transaction Service and Safe UI.
pub const fn chain_short_name(chain_id: u64) -> Option<&'static str> {
    Some(match chain_id {
        1 => "eth",
        10 => "oeth",
        56 => "bnb",
        100 => "gno",
        130 => "unichain",
        137 => "pol",
        146 => "sonic",
        196 => "okb",
        232 => "lens",
        324 => "zksync",
        480 => "wc",
        4217 => "tempo",
        5000 => "mantle",
        8453 => "base",
        9745 => "plasma",
        10200 => "chi",
        42161 => "arb1",
        42220 => "celo",
        42431 => "tempo-moderato",
        43114 => "avax",
        43111 => "hemi",
        57073 => "ink",
        59144 => "linea",
        747474 => "katana",
        80094 => "berachain",
        84532 => "basesep",
        534352 => "scr",
        11155111 => "sep",
        1313161554 => "aurora",
        _ => return None,
    })
}

/// Returns the Safe web UI link for a proposed transaction when the chain has a known short name.
pub fn safe_app_url(chain_id: u64, safe: Address, safe_tx_hash: B256) -> Option<String> {
    let short_name = chain_short_name(chain_id)?;
    let checksum = safe.to_checksum(None);
    Some(format!(
        "https://app.safe.global/transactions/tx?safe={short_name}:{checksum}&id=multisig_{checksum}_{safe_tx_hash}"
    ))
}

fn default_service_url(chain_id: u64) -> Result<Url> {
    let short_name = chain_short_name(chain_id).ok_or_else(|| {
        eyre::eyre!("no known Safe Transaction Service for chain ID {chain_id}; pass --service-url")
    })?;
    format!("https://api.safe.global/tx-service/{short_name}")
        .parse()
        .wrap_err("invalid built-in Safe Transaction Service URL")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn transaction() -> SafeTransaction {
        SafeTransaction {
            safe: Address::ZERO,
            to: Address::ZERO,
            value: "1".to_string(),
            data: Bytes::new(),
            operation: 0,
            safe_tx_gas: "0".to_string(),
            base_gas: "0".to_string(),
            gas_price: "0".to_string(),
            gas_token: Address::ZERO,
            refund_receiver: Address::ZERO,
            nonce: "7".to_string(),
            safe_tx_hash: B256::ZERO,
            confirmations: Vec::new(),
            is_executed: false,
            transaction_hash: None,
        }
    }

    fn eoa_signature(byte: u8) -> Bytes {
        let mut signature = vec![byte; SAFE_SIGNATURE_LENGTH];
        signature[SAFE_SIGNATURE_LENGTH - 1] = 27;
        signature.into()
    }

    fn contract_signature(owner: Address, payload: &[u8]) -> Bytes {
        let mut signature = Vec::with_capacity(CONTRACT_SIGNATURE_HEADER_LENGTH + payload.len());
        signature.extend_from_slice(owner.into_word().as_slice());
        signature.extend_from_slice(&U256::from(SAFE_SIGNATURE_LENGTH).to_be_bytes::<32>());
        signature.push(0);
        signature.extend_from_slice(&U256::from(payload.len()).to_be_bytes::<32>());
        signature.extend_from_slice(payload);
        signature.into()
    }

    fn p256_signature(owner: Address, payload: &[u8; 128]) -> Bytes {
        let mut signature = Vec::with_capacity(SAFE_SIGNATURE_LENGTH + payload.len());
        signature.extend_from_slice(owner.into_word().as_slice());
        signature.extend_from_slice(&U256::from(SAFE_SIGNATURE_LENGTH).to_be_bytes::<32>());
        signature.push(2);
        signature.extend_from_slice(payload);
        signature.into()
    }

    #[test]
    fn normalizes_transaction_service_urls() {
        for base in [
            "https://api.safe.global/tx-service/tempo-moderato/",
            "https://api.safe.global/tx-service/tempo-moderato/api",
        ] {
            let service =
                SafeServiceOpts { service_url: Some(base.parse().unwrap()), api_key: None };
            assert_eq!(
                service.endpoint(42431, "v2/delegates/").unwrap().as_str(),
                "https://api.safe.global/tx-service/tempo-moderato/api/v2/delegates/"
            );
        }
    }

    #[test]
    fn builds_safe_app_urls_for_known_chains() {
        let safe = Address::repeat_byte(0x11);
        let hash = B256::repeat_byte(0xab);
        assert_eq!(
            safe_app_url(1, safe, hash).as_deref(),
            Some(
                "https://app.safe.global/transactions/tx?safe=eth:0x1111111111111111111111111111111111111111&id=multisig_0x1111111111111111111111111111111111111111_0xabababababababababababababababababababababababababababababababab"
            )
        );
        assert_eq!(safe_app_url(31337, safe, hash), None);
    }

    #[test]
    fn infers_tempo_transaction_service_urls() {
        assert_eq!(
            default_service_url(4217).unwrap().as_str(),
            "https://api.safe.global/tx-service/tempo"
        );
        assert_eq!(
            default_service_url(42431).unwrap().as_str(),
            "https://api.safe.global/tx-service/tempo-moderato"
        );
        for chain_id in [1101, 81457, 31337] {
            assert!(default_service_url(chain_id).is_err());
        }
    }

    #[test]
    fn builds_pending_nonce_query_as_url_parameters() {
        let service = SafeServiceOpts { service_url: None, api_key: None };
        assert_eq!(
            service.next_nonce_endpoint(42431, Address::ZERO).unwrap().as_str(),
            "https://api.safe.global/tx-service/tempo-moderato/api/v1/safes/0x0000000000000000000000000000000000000000/multisig-transactions/?executed=false&ordering=-nonce&limit=1"
        );
    }

    #[test]
    fn parses_transaction_service_response() {
        let transaction: SafeTransaction = serde_json::from_value(json!({
            "safe": Address::ZERO,
            "to": Address::ZERO,
            "value": "1",
            "data": null,
            "operation": 0,
            "safeTxGas": 0,
            "baseGas": "0",
            "gasPrice": 0,
            "gasToken": null,
            "refundReceiver": null,
            "nonce": 7,
            "safeTxHash": B256::ZERO,
        }))
        .unwrap();

        assert_eq!(transaction.data, Bytes::new());
        assert_eq!(transaction.nonce, "7");
        assert_eq!(transaction.gas_token, Address::ZERO);
        assert_eq!(transaction.refund_receiver, Address::ZERO);
    }

    #[test]
    fn packs_confirmations_in_owner_order() {
        let mut transaction = transaction();
        transaction.confirmations = vec![
            SafeConfirmation { owner: Address::repeat_byte(2), signature: Some(eoa_signature(2)) },
            SafeConfirmation { owner: Address::repeat_byte(1), signature: Some(eoa_signature(1)) },
        ];

        let signatures = transaction.packed_signatures().unwrap();
        assert_eq!(&signatures[..64], &[1; 64]);
        assert_eq!(signatures[64], 27);
        assert_eq!(&signatures[65..129], &[2; 64]);
        assert_eq!(signatures[129], 27);
    }

    #[test]
    fn packs_contract_signatures_after_static_signatures() {
        let first_owner = Address::repeat_byte(1);
        let third_owner = Address::repeat_byte(3);
        let first_payload = [4, 5, 6];
        let third_payload = [7, 8, 9, 10];

        let mut transaction = transaction();
        transaction.confirmations = vec![
            SafeConfirmation {
                owner: third_owner,
                signature: Some(contract_signature(third_owner, &third_payload)),
            },
            SafeConfirmation { owner: Address::repeat_byte(2), signature: Some(eoa_signature(2)) },
            SafeConfirmation {
                owner: first_owner,
                signature: Some(contract_signature(first_owner, &first_payload)),
            },
        ];

        let signatures = transaction.packed_signatures().unwrap();
        assert_eq!(&signatures[..32], first_owner.into_word().as_slice());
        assert_eq!(U256::from_be_slice(&signatures[32..64]), U256::from(195));
        assert_eq!(signatures[64], 0);
        assert_eq!(&signatures[65..130], &eoa_signature(2));
        assert_eq!(&signatures[130..162], third_owner.into_word().as_slice());
        assert_eq!(U256::from_be_slice(&signatures[162..194]), U256::from(230));
        assert_eq!(signatures[194], 0);
        assert_eq!(U256::from_be_slice(&signatures[195..227]), U256::from(3));
        assert_eq!(&signatures[227..230], &first_payload);
        assert_eq!(U256::from_be_slice(&signatures[230..262]), U256::from(4));
        assert_eq!(&signatures[262..], &third_payload);
    }

    #[test]
    fn packs_p256_and_contract_signatures_after_static_signatures() {
        let p256_owner = Address::repeat_byte(1);
        let contract_owner = Address::repeat_byte(3);
        let p256_payload = [4; 128];
        let contract_payload = [5, 6, 7];
        let mut transaction = transaction();
        transaction.confirmations = vec![
            SafeConfirmation {
                owner: contract_owner,
                signature: Some(contract_signature(contract_owner, &contract_payload)),
            },
            SafeConfirmation { owner: Address::repeat_byte(2), signature: Some(eoa_signature(2)) },
            SafeConfirmation {
                owner: p256_owner,
                signature: Some(p256_signature(p256_owner, &p256_payload)),
            },
        ];

        let signatures = transaction.packed_signatures().unwrap();
        assert_eq!(&signatures[..32], p256_owner.into_word().as_slice());
        assert_eq!(U256::from_be_slice(&signatures[32..64]), U256::from(195));
        assert_eq!(signatures[64], 2);
        assert_eq!(&signatures[65..130], &eoa_signature(2));
        assert_eq!(&signatures[130..162], contract_owner.into_word().as_slice());
        assert_eq!(U256::from_be_slice(&signatures[162..194]), U256::from(323));
        assert_eq!(signatures[194], 0);
        assert_eq!(&signatures[195..323], &p256_payload);
        assert_eq!(U256::from_be_slice(&signatures[323..355]), U256::from(3));
        assert_eq!(&signatures[355..], &contract_payload);
    }

    #[test]
    fn rejects_malformed_confirmation_signatures() {
        let owner = Address::repeat_byte(1);
        let mut wrong_offset = vec![0; 97];
        wrong_offset[32..64].copy_from_slice(B256::with_last_byte(66).as_slice());
        let mut wrong_length = vec![0; 97];
        wrong_length[32..64].copy_from_slice(B256::with_last_byte(65).as_slice());
        wrong_length[65..97].copy_from_slice(B256::with_last_byte(1).as_slice());

        for signature in [vec![1; 66], vec![0; 65], wrong_offset, wrong_length] {
            let mut transaction = transaction();
            transaction.confirmations =
                vec![SafeConfirmation { owner, signature: Some(signature.into()) }];
            assert!(transaction.packed_signatures().is_err());
        }
    }

    #[test]
    fn rejects_malformed_p256_signatures() {
        let owner = Address::repeat_byte(1);
        let signature = |len: usize, offset: usize| {
            let mut signature = vec![0; len];
            signature[..U256::BYTES].copy_from_slice(owner.into_word().as_slice());
            signature[U256::BYTES..SAFE_SIGNATURE_LENGTH - 1]
                .copy_from_slice(&U256::from(offset).to_be_bytes::<32>());
            signature[SAFE_SIGNATURE_LENGTH - 1] = 2;
            signature
        };

        for signature in [
            signature(SAFE_SIGNATURE_LENGTH, SAFE_SIGNATURE_LENGTH),
            signature(P256_SIGNATURE_LENGTH - 1, SAFE_SIGNATURE_LENGTH),
            signature(P256_SIGNATURE_LENGTH + 1, SAFE_SIGNATURE_LENGTH),
            signature(P256_SIGNATURE_LENGTH, SAFE_SIGNATURE_LENGTH + 1),
        ] {
            let mut transaction = transaction();
            transaction.confirmations =
                vec![SafeConfirmation { owner, signature: Some(signature.into()) }];
            assert!(transaction.packed_signatures().is_err());
        }
    }
}
