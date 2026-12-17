use super::{CIP64_TX_TYPE, FoundryTxEnvelope, FoundryTxType, FoundryTypedTx, TxCip64};
use crate::FoundryNetwork;
use alloy_consensus::{BlobTransactionSidecarVariant, EthereumTypedTransaction};
use alloy_network::{
    BuildResult, NetworkTransactionBuilder, NetworkWallet, TransactionBuilder,
    TransactionBuilder4844, TransactionBuilderError,
};
use alloy_primitives::{Address, ChainId, TxKind, U256};
use alloy_rpc_types::{AccessList, TransactionInputKind, TransactionRequest};
use alloy_serde::WithOtherFields;
use core::num::NonZeroU64;
use serde::{Deserialize, Serialize};
use tempo_primitives::{
    SignatureType, TEMPO_TX_TYPE_ID, TempoTxType,
    transaction::{Call, SignedKeyAuthorization, TempoSignedAuthorization},
};

#[cfg(all(feature = "base", not(feature = "optimism")))]
use op_alloy_consensus::{DEPOSIT_TX_TYPE_ID, TxDeposit};

#[cfg(any(feature = "base", feature = "optimism"))]
use super::DepositTransactionParts;
#[cfg(any(feature = "base", feature = "optimism"))]
use super::get_deposit_tx_parts;

#[cfg(any(test, feature = "base", feature = "optimism"))]
use alloy_serde::OtherFields;

#[cfg(feature = "base")]
use base_common_consensus::BASE_TX_TYPE_ID as EIP8130_TRANSACTION_TYPE;
#[cfg(feature = "base")]
use base_common_rpc_types::BaseTransactionRequest;

#[cfg(feature = "optimism")]
use op_alloy_consensus::{DEPOSIT_TX_TYPE_ID, POST_EXEC_TX_TYPE_ID, TxDeposit};

pub use tempo_alloy::rpc::TempoTransactionRequest;

/// Foundry transaction request builder.
///
/// This is a union of different transaction request types, instantiated from a
/// [`WithOtherFields<TransactionRequest>`]. The specific variant is determined by the transaction
/// type field and/or the presence of certain fields:
/// - **Ethereum**: Default variant when no special fields are present
/// - **Op**: When `sourceHash`, `mint`, and `isSystemTx` fields are present, or transaction type is
///   `DEPOSIT_TX_TYPE_ID`
/// - **Celo**: When `feeCurrency` is non-null, or transaction type is `0x7b`
/// - **Tempo**: When a Tempo-specific field is present, or transaction type is `TEMPO_TX_TYPE_ID`
#[derive(Clone, Debug, PartialEq, Eq)]
#[allow(clippy::large_enum_variant)]
pub enum FoundryTransactionRequest {
    Ethereum(TransactionRequest),
    #[cfg(feature = "base")]
    Base(BaseTransactionRequest),
    #[cfg(any(feature = "base", feature = "optimism"))]
    Op(WithOtherFields<TransactionRequest>),
    Tempo(Box<TempoTransactionRequest>),
    /// CIP-64 fields alongside the ordinary transaction request.
    Celo(Cip64TransactionRequest),
}

/// Celo CIP-64 request fields. Anvil currently charges native fees.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Cip64TransactionRequest {
    /// Ordinary transaction request fields.
    #[serde(flatten)]
    pub inner: TransactionRequest,
    /// Fee currency retained in the signed envelope.
    pub fee_currency: Option<Address>,
}

const TEMPO_REQUEST_FIELDS: &[&str] = &[
    "feeToken",
    "nonceKey",
    "calls",
    "keyType",
    "keyData",
    "keyId",
    "aaAuthorizationList",
    "keyAuthorization",
    "validBefore",
    "validAfter",
    "feePayerSignature",
    "configurableAccountSimulation",
    "keyAuthorizationSimulation",
];

impl FoundryTransactionRequest {
    /// Returns `true` if this is an Ethereum transaction request.
    pub const fn is_ethereum(&self) -> bool {
        matches!(self, Self::Ethereum(_))
    }

    /// Returns `true` if this is a Base EIP-8130 request.
    #[cfg(feature = "base")]
    pub const fn is_base(&self) -> bool {
        matches!(self, Self::Base(_))
    }

    /// Returns the native Base request.
    #[cfg(feature = "base")]
    pub const fn as_base(&self) -> Option<&BaseTransactionRequest> {
        match self {
            Self::Base(request) => Some(request),
            _ => None,
        }
    }

    /// Returns `true` if this is an OP stack transaction request.
    #[cfg(any(feature = "base", feature = "optimism"))]
    pub const fn is_op(&self) -> bool {
        matches!(self, Self::Op(_))
    }

    /// Returns `true` if this is a Tempo transaction request.
    pub const fn is_tempo(&self) -> bool {
        matches!(self, Self::Tempo(_))
    }

    /// Create a new [`FoundryTransactionRequest`] from given
    /// [`WithOtherFields<TransactionRequest>`].
    #[inline]
    pub fn new(inner: WithOtherFields<TransactionRequest>) -> serde_json::Result<Self> {
        inner.try_into()
    }

    /// Consume the [`FoundryTransactionRequest`] and return the inner transaction request.
    pub fn into_inner(self) -> TransactionRequest {
        match self {
            Self::Ethereum(tx) => tx,
            Self::Celo(tx) => tx.inner,
            #[cfg(feature = "base")]
            Self::Base(tx) => tx.into(),
            #[cfg(any(feature = "base", feature = "optimism"))]
            Self::Op(tx) => tx.inner,
            Self::Tempo(tx) => tx.inner,
        }
    }

    /// Get the deposit transaction parts from the request, calling [`get_deposit_tx_parts`] helper
    /// with OtherFields.
    ///
    /// # Returns
    /// - Ok(deposit_tx_parts) if all necessary keys are present to build a deposit transaction.
    /// - Err(missing) if some keys are missing to build a deposit transaction.
    #[cfg(any(feature = "base", feature = "optimism"))]
    pub fn get_deposit_tx_parts(&self) -> Result<DepositTransactionParts, Vec<&'static str>> {
        match self {
            Self::Op(tx) => get_deposit_tx_parts(&tx.other),
            // Not a deposit transaction request, so missing at least sourceHash, mint, and
            // isSystemTx
            _ => Err(vec!["sourceHash", "mint", "isSystemTx"]),
        }
    }

    /// Returns the minimal transaction type this request can be converted into based on the fields
    /// that are set. See [`TransactionRequest::preferred_type`].
    pub fn preferred_type(&self) -> FoundryTxType {
        match self {
            Self::Ethereum(tx) => tx.preferred_type().into(),
            #[cfg(feature = "base")]
            Self::Base(_) => FoundryTxType::Eip8130,
            #[cfg(feature = "optimism")]
            Self::Op(tx) if tx.inner.transaction_type == Some(POST_EXEC_TX_TYPE_ID) => {
                FoundryTxType::PostExec
            }
            #[cfg(any(feature = "base", feature = "optimism"))]
            Self::Op(_) => FoundryTxType::Deposit,
            Self::Tempo(_) => FoundryTxType::Tempo,
            Self::Celo(_) => FoundryTxType::Celo,
        }
    }

    /// Check if all necessary keys are present to build a 4844 transaction,
    /// returning a list of keys that are missing.
    ///
    /// **NOTE:** Inner [`TransactionRequest::complete_4844`] method but "sidecar" key is filtered
    /// from error.
    pub fn complete_4844(&self) -> Result<(), Vec<&'static str>> {
        match self.as_ref().complete_4844() {
            Ok(()) => Ok(()),
            Err(missing) => {
                let filtered: Vec<_> =
                    missing.into_iter().filter(|&key| key != "sidecar").collect();
                if filtered.is_empty() { Ok(()) } else { Err(filtered) }
            }
        }
    }

    /// Check if all necessary keys are present to build a Deposit transaction, returning a list of
    /// keys that are missing.
    #[cfg(any(feature = "base", feature = "optimism"))]
    pub fn complete_deposit(&self) -> Result<(), Vec<&'static str>> {
        self.get_deposit_tx_parts().map(|_| ())
    }

    /// Check if all necessary keys are present to build a Tempo transaction, returning a list of
    /// keys that are missing.
    pub fn complete_tempo(&self) -> Result<(), Vec<&'static str>> {
        match self {
            Self::Tempo(tx) => tx.complete_type(TempoTxType::AA).map(|_| ()),
            // Not a Tempo transaction request, so missing at least feeToken and nonceKey
            _ => Err(vec!["feeToken", "nonceKey"]),
        }
    }

    fn check_type(&self, ty: FoundryTxType) -> Result<(), Vec<&'static str>> {
        match ty {
            FoundryTxType::Legacy => self.as_ref().complete_legacy(),
            FoundryTxType::Eip2930 => self.as_ref().complete_2930(),
            FoundryTxType::Eip1559 => self.as_ref().complete_1559(),
            FoundryTxType::Eip4844 => self.as_ref().complete_4844(),
            FoundryTxType::Eip7702 => self.as_ref().complete_7702(),
            #[cfg(any(feature = "base", feature = "optimism"))]
            FoundryTxType::Deposit => self.complete_deposit(),
            #[cfg(feature = "optimism")]
            FoundryTxType::PostExec => Err(vec!["not implemented for post-exec tx"]),
            #[cfg(feature = "base")]
            FoundryTxType::Eip8130 => {
                Err(vec!["EIP-8130 requires a signed raw transaction envelope"])
            }
            FoundryTxType::Tempo => self.complete_tempo(),
            FoundryTxType::Celo => self.as_ref().complete_1559(),
        }
    }

    /// Check if all necessary keys are present to build a transaction.
    ///
    /// # Returns
    ///
    /// - Ok(type) if all necessary keys are present to build the preferred type.
    /// - Err((type, missing)) if some keys are missing to build the preferred type.
    pub fn missing_keys(&self) -> Result<FoundryTxType, (FoundryTxType, Vec<&'static str>)> {
        let pref = self.preferred_type();
        let result = if pref.is_eip4844() { self.complete_4844() } else { self.check_type(pref) };
        if let Err(missing) = result { Err((pref, missing)) } else { Ok(pref) }
    }

    /// Build a typed transaction from this request.
    ///
    /// Converts the request into a `FoundryTypedTx`, handling all Ethereum and OP-stack transaction
    /// types.
    pub fn build_typed_tx(self) -> Result<FoundryTypedTx, Self> {
        if let Self::Celo(request) = self {
            let fee_currency = request.fee_currency;
            return request
                .inner
                .clone()
                .build_1559()
                .map(|inner| FoundryTypedTx::Celo(TxCip64 { inner, fee_currency }))
                .map_err(|_| Self::Celo(request));
        }
        #[cfg(feature = "base")]
        if self.is_base() {
            return Err(self);
        }
        #[cfg(any(feature = "base", feature = "optimism"))]
        if let Ok(deposit_tx_parts) = self.get_deposit_tx_parts() {
            // Build deposit transaction
            return Ok(FoundryTypedTx::Deposit(TxDeposit {
                from: self.from().unwrap_or_default(),
                source_hash: deposit_tx_parts.source_hash,
                to: self.kind().unwrap_or_default(),
                mint: deposit_tx_parts.mint.unwrap_or_default(),
                value: self.value().unwrap_or_default(),
                gas_limit: self.gas_limit().unwrap_or_default(),
                is_system_transaction: deposit_tx_parts.is_system_transaction,
                input: self.input().cloned().unwrap_or_default(),
            }));
        }
        if self.complete_tempo().is_ok()
            && let Self::Tempo(tx_req) = self
        {
            // Build Tempo transaction
            Ok(FoundryTypedTx::Tempo(
                tx_req.build_aa().map_err(|e| Self::Tempo(Box::new(e.into_value())))?,
            ))
        } else if self.preferred_type().is_eip4844() && self.blob_sidecar().is_none() {
            // if request prefers eip4844 but has no blob sidecar (neither eip4844 nor eip7594
            // format), try to build to eip4844 without sidecar. Follow `preferred_type` rather
            // than `has_eip4844_fields` so a lone `max_fee_per_blob_gas` keeps the type that
            // `missing_keys` validated.
            self.into_inner()
                .build_4844_without_sidecar()
                .map_err(|e| Self::Ethereum(e.into_value()))
                .map(|tx| FoundryTypedTx::Eip4844(tx.into()))
        } else {
            // Use the inner transaction request to build EthereumTypedTransaction
            let typed_tx = self.into_inner().build_typed_tx().map_err(Self::Ethereum)?;
            // Convert EthereumTypedTransaction to FoundryTypedTx
            Ok(match typed_tx {
                EthereumTypedTransaction::Legacy(tx) => FoundryTypedTx::Legacy(tx),
                EthereumTypedTransaction::Eip2930(tx) => FoundryTypedTx::Eip2930(tx),
                EthereumTypedTransaction::Eip1559(tx) => FoundryTypedTx::Eip1559(tx),
                EthereumTypedTransaction::Eip4844(tx) => FoundryTypedTx::Eip4844(tx),
                EthereumTypedTransaction::Eip7702(tx) => FoundryTypedTx::Eip7702(tx),
            })
        }
    }
}

impl Default for FoundryTransactionRequest {
    fn default() -> Self {
        Self::Ethereum(TransactionRequest::default())
    }
}

impl Serialize for FoundryTransactionRequest {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        match self {
            Self::Ethereum(tx) => tx.serialize(serializer),
            #[cfg(feature = "base")]
            Self::Base(tx) => tx.serialize(serializer),
            #[cfg(any(feature = "base", feature = "optimism"))]
            Self::Op(tx) => tx.serialize(serializer),
            Self::Tempo(tx) => tx.serialize(serializer),
            Self::Celo(tx) => tx.serialize(serializer),
        }
    }
}

impl<'de> Deserialize<'de> for FoundryTransactionRequest {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        Self::new(WithOtherFields::<TransactionRequest>::deserialize(deserializer)?)
            .map_err(serde::de::Error::custom)
    }
}

impl AsRef<TransactionRequest> for FoundryTransactionRequest {
    fn as_ref(&self) -> &TransactionRequest {
        match self {
            Self::Ethereum(tx) => tx,
            #[cfg(feature = "base")]
            Self::Base(tx) => tx.as_ref(),
            #[cfg(any(feature = "base", feature = "optimism"))]
            Self::Op(tx) => tx,
            Self::Tempo(tx) => tx.as_ref(),
            Self::Celo(tx) => &tx.inner,
        }
    }
}

impl AsMut<TransactionRequest> for FoundryTransactionRequest {
    fn as_mut(&mut self) -> &mut TransactionRequest {
        match self {
            Self::Ethereum(tx) => tx,
            #[cfg(feature = "base")]
            Self::Base(tx) => tx.as_mut(),
            #[cfg(any(feature = "base", feature = "optimism"))]
            Self::Op(tx) => tx,
            Self::Tempo(tx) => tx.as_mut(),
            Self::Celo(tx) => &mut tx.inner,
        }
    }
}

impl TryFrom<WithOtherFields<TransactionRequest>> for FoundryTransactionRequest {
    type Error = serde_json::Error;

    fn try_from(tx: WithOtherFields<TransactionRequest>) -> Result<Self, Self::Error> {
        if tx.transaction_type == Some(CIP64_TX_TYPE)
            || tx.other.get("feeCurrency").is_some_and(|value| !value.is_null())
        {
            if tx.transaction_type.is_some_and(|ty| ty != CIP64_TX_TYPE)
                || tx.gas_price.is_some()
                || tx.has_eip4844_fields()
                || tx.authorization_list.is_some()
                || TEMPO_REQUEST_FIELDS.iter().any(|field| tx.other.contains_key(*field))
                || [
                    "accountChanges",
                    "metadata",
                    "sender",
                    "senderAuth",
                    "payer",
                    "payerAuth",
                    "sourceHash",
                    "mint",
                    "isSystemTx",
                ]
                .iter()
                .any(|field| tx.other.get(*field).is_some_and(|value| !value.is_null()))
            {
                return Err(serde::de::Error::custom("conflicting CIP-64 transaction fields"));
            }
            let fee_currency =
                tx.other.get_deserialized::<Option<Address>>("feeCurrency").transpose()?.flatten();
            let mut inner = tx.inner;
            inner.transaction_type = Some(CIP64_TX_TYPE);
            return Ok(Self::Celo(Cip64TransactionRequest { inner, fee_currency }));
        }
        #[derive(Deserialize)]
        struct NonZeroQuantity(#[serde(with = "alloy_serde::quantity::opt")] Option<NonZeroU64>);

        #[cfg(feature = "base")]
        {
            let present = |field: &str| tx.other.get(field).is_some_and(|value| !value.is_null());
            let base_fields =
                ["accountChanges", "metadata", "sender", "senderAuth", "payer", "payerAuth"]
                    .iter()
                    .any(|field| present(field));
            let phased_calls = tx
                .other
                .get("calls")
                .and_then(serde_json::Value::as_array)
                .is_some_and(|calls| calls.first().is_some_and(serde_json::Value::is_array));
            let explicit_base = tx.transaction_type == Some(EIP8130_TRANSACTION_TYPE);
            if base_fields || phased_calls || explicit_base {
                if tx.transaction_type.is_some() && !explicit_base {
                    return Err(serde::de::Error::custom(
                        "Base fields conflict with transaction type",
                    ));
                }
                if TEMPO_REQUEST_FIELDS.iter().any(|field| {
                    !matches!(*field, "nonceKey" | "calls" | "validBefore" | "validAfter")
                        && present(field)
                }) {
                    return Err(serde::de::Error::custom(
                        "conflicting Base and Tempo request fields",
                    ));
                }
                let mut base =
                    serde_json::from_value::<BaseTransactionRequest>(serde_json::to_value(&tx)?)?;
                base.as_mut().transaction_type = Some(EIP8130_TRANSACTION_TYPE);
                return Ok(Self::Base(base));
            }
        }

        if tx.transaction_type == Some(TEMPO_TX_TYPE_ID)
            || TEMPO_REQUEST_FIELDS.iter().any(|field| {
                tx.other.get(*field).is_some_and(|value| {
                    !value.is_null()
                        && !matches!(
                            (*field, value),
                            (
                                "calls" | "aaAuthorizationList",
                                serde_json::Value::Array(values)
                            ) if values.is_empty()
                        )
                })
            })
        {
            let mut tempo_tx_req: TempoTransactionRequest = tx.inner.into();
            tempo_tx_req.fee_token =
                tx.other.get_deserialized::<Option<Address>>("feeToken").transpose()?.flatten();
            tempo_tx_req.nonce_key =
                tx.other.get_deserialized::<Option<U256>>("nonceKey").transpose()?.flatten();
            tempo_tx_req.calls =
                tx.other.get_deserialized::<Vec<Call>>("calls").transpose()?.unwrap_or_default();
            tempo_tx_req.key_type = tx
                .other
                .get_deserialized::<Option<SignatureType>>("keyType")
                .transpose()?
                .flatten();
            tempo_tx_req.key_data =
                tx.other.get_deserialized::<Option<_>>("keyData").transpose()?.flatten();
            tempo_tx_req.key_id =
                tx.other.get_deserialized::<Option<_>>("keyId").transpose()?.flatten();
            tempo_tx_req.tempo_authorization_list = tx
                .other
                .get_deserialized::<Vec<TempoSignedAuthorization>>("aaAuthorizationList")
                .transpose()?
                .unwrap_or_default();
            tempo_tx_req.key_authorization = tx
                .other
                .get_deserialized::<Option<SignedKeyAuthorization>>("keyAuthorization")
                .transpose()?
                .flatten();
            tempo_tx_req.valid_before = tx
                .other
                .get_deserialized::<NonZeroQuantity>("validBefore")
                .transpose()?
                .and_then(|value| value.0);
            tempo_tx_req.valid_after = tx
                .other
                .get_deserialized::<NonZeroQuantity>("validAfter")
                .transpose()?
                .and_then(|value| value.0);
            tempo_tx_req.fee_payer_signature =
                tx.other.get_deserialized::<Option<_>>("feePayerSignature").transpose()?.flatten();
            tempo_tx_req.configurable_account_simulation = tx
                .other
                .get_deserialized::<Option<_>>("configurableAccountSimulation")
                .transpose()?
                .flatten();
            tempo_tx_req.key_authorization_simulation = tx
                .other
                .get_deserialized::<Option<_>>("keyAuthorizationSimulation")
                .transpose()?
                .flatten();
            return Ok(Self::Tempo(Box::new(tempo_tx_req)));
        }
        #[cfg(all(feature = "base", not(feature = "optimism")))]
        if tx.transaction_type == Some(DEPOSIT_TX_TYPE_ID)
            || get_deposit_tx_parts(&tx.other).is_ok()
        {
            return Ok(Self::Op(tx));
        }
        #[cfg(feature = "optimism")]
        if tx.transaction_type == Some(DEPOSIT_TX_TYPE_ID)
            || tx.transaction_type == Some(POST_EXEC_TX_TYPE_ID)
            || get_deposit_tx_parts(&tx.other).is_ok()
        {
            return Ok(Self::Op(tx));
        }
        Ok(Self::Ethereum(tx.into_inner()))
    }
}

impl From<TransactionRequest> for FoundryTransactionRequest {
    fn from(tx: TransactionRequest) -> Self {
        Self::Ethereum(tx)
    }
}

impl From<FoundryTypedTx> for FoundryTransactionRequest {
    fn from(tx: FoundryTypedTx) -> Self {
        match tx {
            FoundryTypedTx::Legacy(tx) => Self::Ethereum(Into::<TransactionRequest>::into(tx)),
            FoundryTypedTx::Eip2930(tx) => Self::Ethereum(Into::<TransactionRequest>::into(tx)),
            FoundryTypedTx::Eip1559(tx) => Self::Ethereum(Into::<TransactionRequest>::into(tx)),
            FoundryTypedTx::Eip4844(tx) => Self::Ethereum(Into::<TransactionRequest>::into(tx)),
            FoundryTypedTx::Eip7702(tx) => Self::Ethereum(Into::<TransactionRequest>::into(tx)),
            #[cfg(any(feature = "base", feature = "optimism"))]
            FoundryTypedTx::Deposit(tx) => {
                let other = OtherFields::from_iter([
                    ("sourceHash", serde_json::to_value(tx.source_hash).unwrap()),
                    ("mint", serde_json::to_value(U256::from(tx.mint)).unwrap()),
                    ("isSystemTx", serde_json::to_value(tx.is_system_transaction).unwrap()),
                ]);
                WithOtherFields { inner: Into::<TransactionRequest>::into(tx), other }
                    .try_into()
                    .expect("valid deposit transaction request")
            }
            #[cfg(feature = "optimism")]
            FoundryTypedTx::PostExec(tx) => Self::new(WithOtherFields {
                inner: Into::<TransactionRequest>::into(tx),
                other: OtherFields::default(),
            })
            .expect("valid OP post-exec transaction request"),
            #[cfg(feature = "base")]
            FoundryTypedTx::Eip8130(tx) => {
                Self::Base(super::base::simulation_request(tx, None, None, None))
            }
            FoundryTypedTx::Tempo(tx) => Self::Tempo(Box::new(tx.into())),
            FoundryTypedTx::Celo(tx) => {
                let mut inner: TransactionRequest = tx.inner.into();
                inner.transaction_type = Some(CIP64_TX_TYPE);
                Self::Celo(Cip64TransactionRequest { inner, fee_currency: tx.fee_currency })
            }
        }
    }
}

impl From<FoundryTxEnvelope> for FoundryTransactionRequest {
    fn from(tx: FoundryTxEnvelope) -> Self {
        #[cfg(feature = "base")]
        if let FoundryTxEnvelope::Eip8130(tx) = tx {
            let from = tx.recover_sender().ok();
            let sender_auth = Some(tx.sender_auth().clone());
            let payer_auth = Some(tx.payer_auth().clone());
            return Self::Base(super::base::simulation_request(
                tx.into_tx(),
                from,
                sender_auth,
                payer_auth,
            ));
        }
        FoundryTypedTx::from(tx).into()
    }
}

#[cfg(not(feature = "optimism"))]
impl From<alloy_rpc_types_eth::Transaction<FoundryTxEnvelope>> for FoundryTransactionRequest {
    fn from(tx: alloy_rpc_types_eth::Transaction<FoundryTxEnvelope>) -> Self {
        tx.inner.into_inner().into()
    }
}

// TransactionBuilder trait implementation for FoundryNetwork
impl TransactionBuilder for FoundryTransactionRequest {
    fn chain_id(&self) -> Option<ChainId> {
        self.as_ref().chain_id
    }

    fn set_chain_id(&mut self, chain_id: ChainId) {
        self.as_mut().chain_id = Some(chain_id);
    }

    fn nonce(&self) -> Option<u64> {
        self.as_ref().nonce
    }

    fn set_nonce(&mut self, nonce: u64) {
        self.as_mut().nonce = Some(nonce);
    }

    fn take_nonce(&mut self) -> Option<u64> {
        self.as_mut().nonce.take()
    }

    fn input(&self) -> Option<&alloy_primitives::Bytes> {
        self.as_ref().input.input()
    }

    fn set_input<T: Into<alloy_primitives::Bytes>>(&mut self, input: T) {
        self.as_mut().input.input = Some(input.into());
    }

    fn set_input_kind<T: Into<alloy_primitives::Bytes>>(
        &mut self,
        input: T,
        kind: TransactionInputKind,
    ) {
        let inner = self.as_mut();
        match kind {
            TransactionInputKind::Input => inner.input.input = Some(input.into()),
            TransactionInputKind::Data => inner.input.data = Some(input.into()),
            TransactionInputKind::Both => {
                let bytes = input.into();
                inner.input.input = Some(bytes.clone());
                inner.input.data = Some(bytes);
            }
        }
    }

    fn from(&self) -> Option<Address> {
        self.as_ref().from
    }

    fn set_from(&mut self, from: Address) {
        self.as_mut().from = Some(from);
    }

    fn kind(&self) -> Option<TxKind> {
        self.as_ref().to
    }

    fn clear_kind(&mut self) {
        self.as_mut().to = None;
    }

    fn set_kind(&mut self, kind: TxKind) {
        self.as_mut().to = Some(kind);
    }

    fn value(&self) -> Option<U256> {
        self.as_ref().value
    }

    fn set_value(&mut self, value: U256) {
        self.as_mut().value = Some(value);
    }

    fn gas_price(&self) -> Option<u128> {
        self.as_ref().gas_price
    }

    fn set_gas_price(&mut self, gas_price: u128) {
        self.as_mut().gas_price = Some(gas_price);
    }

    fn max_fee_per_gas(&self) -> Option<u128> {
        self.as_ref().max_fee_per_gas
    }

    fn set_max_fee_per_gas(&mut self, max_fee_per_gas: u128) {
        self.as_mut().max_fee_per_gas = Some(max_fee_per_gas);
    }

    fn max_priority_fee_per_gas(&self) -> Option<u128> {
        self.as_ref().max_priority_fee_per_gas
    }

    fn set_max_priority_fee_per_gas(&mut self, max_priority_fee_per_gas: u128) {
        self.as_mut().max_priority_fee_per_gas = Some(max_priority_fee_per_gas);
    }

    fn gas_limit(&self) -> Option<u64> {
        self.as_ref().gas
    }

    fn set_gas_limit(&mut self, gas_limit: u64) {
        self.as_mut().gas = Some(gas_limit);
    }

    fn access_list(&self) -> Option<&AccessList> {
        self.as_ref().access_list.as_ref()
    }

    fn set_access_list(&mut self, access_list: AccessList) {
        self.as_mut().access_list = Some(access_list);
    }
}

impl NetworkTransactionBuilder<FoundryNetwork> for FoundryTransactionRequest {
    fn complete_type(&self, ty: FoundryTxType) -> Result<(), Vec<&'static str>> {
        self.check_type(ty)
    }

    fn can_submit(&self) -> bool {
        self.from().is_some()
    }

    fn can_build(&self) -> bool {
        #[cfg(feature = "base")]
        if self.is_base() {
            return false;
        }
        if let Self::Celo(_) = self {
            return self.check_type(FoundryTxType::Celo).is_ok();
        }
        if self.as_ref().can_build() || self.complete_tempo().is_ok() {
            return true;
        }
        #[cfg(any(feature = "base", feature = "optimism"))]
        if self.complete_deposit().is_ok() {
            return true;
        }
        false
    }

    fn output_tx_type(&self) -> FoundryTxType {
        self.preferred_type()
    }

    fn output_tx_type_checked(&self) -> Option<FoundryTxType> {
        let pref = self.preferred_type();
        self.check_type(pref).ok()?;
        Some(pref)
    }

    /// Prepares [`FoundryTransactionRequest`] by trimming conflicting fields, and filling with
    /// default values the mandatory fields.
    fn prep_for_submission(&mut self) {
        #[cfg(feature = "base")]
        if self.is_base() {
            return;
        }
        let preferred_type = self.preferred_type();
        let inner = self.as_mut();
        inner.transaction_type = Some(preferred_type as u8);
        inner.gas.is_none().then(|| inner.set_gas_limit(Default::default()));
        let is_deposit = {
            #[cfg(any(feature = "base", feature = "optimism"))]
            {
                preferred_type.is_deposit()
            }
            #[cfg(not(any(feature = "base", feature = "optimism")))]
            {
                false
            }
        };
        if !is_deposit && !preferred_type.is_tempo() && !preferred_type.is_celo() {
            inner.trim_conflicting_keys();
            inner.populate_blob_hashes();
        }
        if !is_deposit {
            inner.nonce.is_none().then(|| inner.set_nonce(Default::default()));
        }
        if preferred_type.is_legacy() || preferred_type.is_eip2930() {
            inner.gas_price.is_none().then(|| inner.set_gas_price(Default::default()));
        }
        if preferred_type.is_eip2930() {
            inner.access_list.is_none().then(|| inner.set_access_list(Default::default()));
        }
        if preferred_type.is_eip1559()
            || preferred_type.is_eip4844()
            || preferred_type.is_eip7702()
            || preferred_type.is_tempo()
            || preferred_type.is_celo()
        {
            inner
                .max_priority_fee_per_gas
                .is_none()
                .then(|| inner.set_max_priority_fee_per_gas(Default::default()));
            inner.max_fee_per_gas.is_none().then(|| inner.set_max_fee_per_gas(Default::default()));
        }
        if preferred_type.is_eip4844() {
            inner
                .as_ref()
                .max_fee_per_blob_gas()
                .is_none()
                .then(|| inner.as_mut().set_max_fee_per_blob_gas(Default::default()));
        }
    }

    fn build_unsigned(self) -> BuildResult<FoundryTypedTx, FoundryNetwork> {
        if let Err((tx_type, missing)) = self.missing_keys() {
            return Err(TransactionBuilderError::InvalidTransactionRequest(tx_type, missing)
                .into_unbuilt(self));
        }
        Ok(self.build_typed_tx().expect("checked by missing_keys"))
    }

    async fn build<W: NetworkWallet<FoundryNetwork>>(
        self,
        wallet: &W,
    ) -> Result<FoundryTxEnvelope, TransactionBuilderError<FoundryNetwork>> {
        Ok(wallet.sign_request(self).await?)
    }
}

impl TransactionBuilder4844 for FoundryTransactionRequest {
    fn max_fee_per_blob_gas(&self) -> Option<u128> {
        self.as_ref().max_fee_per_blob_gas()
    }

    fn set_max_fee_per_blob_gas(&mut self, max_fee_per_blob_gas: u128) {
        self.as_mut().set_max_fee_per_blob_gas(max_fee_per_blob_gas);
    }

    fn blob_sidecar(&self) -> Option<&BlobTransactionSidecarVariant> {
        self.as_ref().blob_sidecar()
    }

    fn set_blob_sidecar(&mut self, sidecar: BlobTransactionSidecarVariant) {
        self.as_mut().set_blob_sidecar(sidecar);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy_consensus::TxEip4844Variant;
    use alloy_primitives::{B256, Bytes, Signature};
    use tempo_primitives::{
        TempoSignature, TempoTransaction,
        transaction::{Authorization, KeyAuthorization, PrimitiveSignature},
    };

    fn default_tx_req() -> TransactionRequest {
        TransactionRequest::default()
            .with_to(Address::random())
            .with_nonce(1)
            .with_value(U256::from(1000000))
            .with_gas_limit(1000000)
            .with_max_fee_per_gas(1000000)
            .with_max_priority_fee_per_gas(1000000)
    }

    #[test]
    fn request_predicates() {
        let ethereum = FoundryTransactionRequest::default();
        assert!(ethereum.is_ethereum());
        assert!(!ethereum.is_tempo());

        let tempo = FoundryTransactionRequest::Tempo(Box::default());
        assert!(tempo.is_tempo());
        assert!(!tempo.is_ethereum());

        #[cfg(any(feature = "base", feature = "optimism"))]
        {
            let op = FoundryTransactionRequest::Op(WithOtherFields::default());
            assert!(op.is_op());
            assert!(!op.is_ethereum());
            assert!(!op.is_tempo());
        }
    }

    #[test]
    fn test_routing_ethereum_default() {
        let tx = default_tx_req();
        let req: FoundryTransactionRequest = WithOtherFields::new(tx).try_into().unwrap();

        assert!(req.is_ethereum());
        assert!(matches!(req.build_unsigned(), Ok(FoundryTypedTx::Eip1559(_))));
    }

    #[test]
    fn test_routing_blob_fee_without_blobs() {
        // A lone `max_fee_per_blob_gas` does not make a request EIP-4844.
        let tx = default_tx_req().with_max_fee_per_blob_gas(1);
        let req: FoundryTransactionRequest = WithOtherFields::new(tx).try_into().unwrap();
        assert!(matches!(req.build_unsigned(), Ok(FoundryTypedTx::Eip1559(_))));

        // Blob hashes still build an EIP-4844 transaction without a sidecar.
        let mut tx = default_tx_req().with_max_fee_per_blob_gas(1);
        tx.blob_versioned_hashes = Some(vec![B256::repeat_byte(1)]);
        let req: FoundryTransactionRequest = WithOtherFields::new(tx).try_into().unwrap();
        assert!(matches!(
            req.build_unsigned(),
            Ok(FoundryTypedTx::Eip4844(TxEip4844Variant::TxEip4844(_)))
        ));
    }

    #[test]
    fn test_routing_tempo_by_fee_token() {
        let tx = default_tx_req();
        let mut other = OtherFields::default();
        other.insert("feeToken".to_string(), serde_json::to_value(Address::random()).unwrap());

        let req: FoundryTransactionRequest =
            FoundryTransactionRequest::new(WithOtherFields { inner: tx, other }).unwrap();

        assert!(req.is_tempo());
        assert!(matches!(req.build_unsigned(), Ok(FoundryTypedTx::Tempo(_))));
    }

    #[cfg(feature = "base")]
    #[test]
    fn base_and_tempo_request_routing() {
        let call = serde_json::json!({ "to": Address::ZERO, "data": "0x", "value": "0x0" });
        for (value, expected_type) in [
            (serde_json::json!({"calls": [call]}), FoundryTxType::Tempo),
            (serde_json::json!({"nonceKey": "0x1"}), FoundryTxType::Tempo),
            (serde_json::json!({"validBefore": "0x123"}), FoundryTxType::Tempo),
            (serde_json::json!({"calls": []}), FoundryTxType::Eip1559),
            (serde_json::json!({"calls": [[call]], "validBefore": 123}), FoundryTxType::Eip8130),
            (serde_json::json!({"type": "0x79"}), FoundryTxType::Eip8130),
            (serde_json::json!({"type": "0x79", "nonceKey": "0x1"}), FoundryTxType::Eip8130),
            (serde_json::json!({"type": "0x76", "calls": [call]}), FoundryTxType::Tempo),
            (
                serde_json::json!({"sender": Address::ZERO, "feeToken": null}),
                FoundryTxType::Eip8130,
            ),
        ] {
            let request: FoundryTransactionRequest = serde_json::from_value(value.clone())
                .unwrap_or_else(|err| panic!("{value}: {err}"));
            assert_eq!(request.preferred_type(), expected_type, "{value}");
            if expected_type.is_eip8130() {
                assert!(request.is_base(), "{value}");
                assert!(!request.can_build(), "{value}");
            }
            let roundtrip: FoundryTransactionRequest =
                serde_json::from_value(serde_json::to_value(&request).unwrap()).unwrap();
            assert_eq!(request, roundtrip);
        }
        for value in [
            serde_json::json!({"type": "0x76", "calls": [[call]]}),
            serde_json::json!({"type": "0x79", "feeToken": Address::ZERO}),
            serde_json::json!({"type": "0x2", "sender": Address::ZERO}),
            serde_json::json!({"type": "0x79", "calls": [call]}),
        ] {
            assert!(
                serde_json::from_value::<FoundryTransactionRequest>(value.clone()).is_err(),
                "{value}"
            );
        }
    }

    #[test]
    fn test_routing_serialized_non_aa_tempo_request_to_ethereum() {
        let request = TempoTransactionRequest { inner: default_tx_req(), ..Default::default() };
        let request = serde_json::from_value::<WithOtherFields<TransactionRequest>>(
            serde_json::to_value(request).unwrap(),
        )
        .unwrap();

        let request = FoundryTransactionRequest::try_from(request).unwrap();

        assert!(request.is_ethereum());
        assert!(matches!(request.build_unsigned(), Ok(FoundryTypedTx::Eip1559(_))));
    }

    #[test]
    #[cfg(any(feature = "base", feature = "optimism"))]
    fn test_routing_op_by_deposit_fields() {
        let tx = default_tx_req();
        let mut other = OtherFields::default();
        other.insert("sourceHash".to_string(), serde_json::to_value(B256::ZERO).unwrap());
        other.insert("mint".to_string(), serde_json::to_value(U256::from(1000)).unwrap());
        other.insert("isSystemTx".to_string(), serde_json::to_value(false).unwrap());

        let req: FoundryTransactionRequest =
            FoundryTransactionRequest::new(WithOtherFields { inner: tx, other }).unwrap();

        assert!(req.is_op());
        assert!(matches!(req.build_unsigned(), Ok(FoundryTypedTx::Deposit(_))));
    }

    #[test]
    fn test_op_incomplete_routes_to_ethereum() {
        let tx = default_tx_req();
        let mut other = OtherFields::default();
        // Only provide 2 of 3 required Op fields
        other.insert("sourceHash".to_string(), serde_json::to_value(B256::ZERO).unwrap());
        other.insert("mint".to_string(), serde_json::to_value(U256::from(1000)).unwrap());

        let req: FoundryTransactionRequest =
            FoundryTransactionRequest::new(WithOtherFields { inner: tx, other }).unwrap();

        assert!(req.is_ethereum());
        assert!(matches!(req.build_unsigned(), Ok(FoundryTypedTx::Eip1559(_))));
    }

    #[test]
    fn test_ethereum_with_unrelated_other_fields() {
        let tx = default_tx_req();
        let mut other = OtherFields::default();
        other.insert("anotherField".to_string(), serde_json::to_value(123).unwrap());

        let req: FoundryTransactionRequest =
            FoundryTransactionRequest::new(WithOtherFields { inner: tx, other }).unwrap();

        assert!(req.is_ethereum());
        assert!(matches!(req.build_unsigned(), Ok(FoundryTypedTx::Eip1559(_))));
    }

    #[test]
    fn test_serialization_ethereum() {
        let tx = default_tx_req();
        let original: FoundryTransactionRequest = WithOtherFields::new(tx).try_into().unwrap();

        let serialized = serde_json::to_string(&original).unwrap();
        let deserialized: FoundryTransactionRequest = serde_json::from_str(&serialized).unwrap();

        assert!(deserialized.is_ethereum());
    }

    #[test]
    #[cfg(any(feature = "base", feature = "optimism"))]
    fn test_serialization_op() {
        let tx = default_tx_req();
        let mut other = OtherFields::default();
        other.insert("sourceHash".to_string(), serde_json::to_value(B256::ZERO).unwrap());
        other.insert("mint".to_string(), serde_json::to_value(U256::from(1000)).unwrap());
        other.insert("isSystemTx".to_string(), serde_json::to_value(false).unwrap());

        let original: FoundryTransactionRequest =
            FoundryTransactionRequest::new(WithOtherFields { inner: tx, other }).unwrap();

        let serialized = serde_json::to_string(&original).unwrap();
        let deserialized: FoundryTransactionRequest = serde_json::from_str(&serialized).unwrap();

        assert!(deserialized.is_op());
    }

    #[test]
    fn test_serialization_tempo() {
        let tx = default_tx_req();
        let mut other = OtherFields::default();
        other.insert("feeToken".to_string(), serde_json::to_value(Address::ZERO).unwrap());
        other.insert("nonceKey".to_string(), serde_json::to_value(U256::from(42)).unwrap());

        let original: FoundryTransactionRequest =
            FoundryTransactionRequest::new(WithOtherFields { inner: tx, other }).unwrap();

        let serialized = serde_json::to_string(&original).unwrap();
        let deserialized: FoundryTransactionRequest = serde_json::from_str(&serialized).unwrap();

        assert!(deserialized.is_tempo());
    }

    #[test]
    fn test_tempo_request_decodes_all_extension_fields() {
        let signature = Signature::test_signature();
        let expected = TempoTransactionRequest {
            inner: TransactionRequest {
                transaction_type: Some(TEMPO_TX_TYPE_ID),
                ..default_tx_req()
            },
            fee_token: Some(Address::repeat_byte(0x11)),
            nonce_key: Some(U256::from(42)),
            calls: vec![Call {
                to: TxKind::Call(Address::repeat_byte(0x22)),
                value: U256::from(7),
                input: Bytes::from_static(&[0xde, 0xad]),
            }],
            key_type: Some(SignatureType::WebAuthn),
            key_data: Some(Bytes::from_static(&[0xbe, 0xef])),
            key_id: Some(Address::repeat_byte(0x33)),
            tempo_authorization_list: vec![TempoSignedAuthorization::new_unchecked(
                Authorization {
                    chain_id: U256::from(4217),
                    address: Address::repeat_byte(0x44),
                    nonce: 3,
                },
                TempoSignature::default(),
            )],
            key_authorization: Some(
                KeyAuthorization::unrestricted(
                    4217,
                    SignatureType::Secp256k1,
                    Address::repeat_byte(0x55),
                )
                .into_signed(PrimitiveSignature::Secp256k1(signature)),
            ),
            valid_before: NonZeroU64::new(100),
            valid_after: NonZeroU64::new(10),
            fee_payer_signature: Some(signature),
            configurable_account_simulation: None,
            key_authorization_simulation: None,
        };
        let request = serde_json::from_value::<WithOtherFields<TransactionRequest>>(
            serde_json::to_value(&expected).unwrap(),
        )
        .unwrap();

        let decoded = FoundryTransactionRequest::try_from(request).unwrap();

        let FoundryTransactionRequest::Tempo(decoded) = decoded else { panic!() };
        assert_eq!(*decoded, expected);
    }

    #[test]
    fn test_malformed_tempo_field_is_rejected() {
        let mut other = OtherFields::default();
        other.insert("nonceKey".to_string(), serde_json::json!("not a quantity"));

        let result =
            FoundryTransactionRequest::new(WithOtherFields { inner: default_tx_req(), other });

        assert!(result.is_err());
    }

    #[test]
    fn test_tempo_validity_uses_rpc_quantities() {
        let request = serde_json::from_value::<FoundryTransactionRequest>(serde_json::json!({
            "type": "0x76",
            "validBefore": "0x64",
            "validAfter": "0xa",
        }))
        .unwrap();

        let FoundryTransactionRequest::Tempo(request) = request else { panic!() };
        assert_eq!(request.valid_before, NonZeroU64::new(100));
        assert_eq!(request.valid_after, NonZeroU64::new(10));
    }

    #[test]
    fn test_tempo_typed_request_roundtrip_preserves_fields() {
        let tx = TempoTransaction {
            chain_id: 4217,
            nonce: 7,
            fee_payer_signature: None,
            valid_before: NonZeroU64::new(100),
            valid_after: NonZeroU64::new(10),
            gas_limit: 100_000,
            max_fee_per_gas: 20,
            max_priority_fee_per_gas: 2,
            fee_token: Some(Address::random()),
            access_list: Default::default(),
            calls: vec![Call {
                to: TxKind::Call(Address::random()),
                value: U256::from(42),
                input: vec![1, 2, 3].into(),
            }],
            tempo_authorization_list: Vec::new(),
            nonce_key: U256::from(9),
            key_authorization: None,
        };

        let request: FoundryTransactionRequest = FoundryTypedTx::Tempo(tx.clone()).into();
        let rebuilt = request.build_unsigned().unwrap();

        assert_eq!(rebuilt, FoundryTypedTx::Tempo(tx));
    }

    #[test]
    #[cfg(any(feature = "base", feature = "optimism"))]
    fn test_deposit_typed_tx_roundtrip() {
        let deposit_tx = TxDeposit {
            from: Address::random(),
            source_hash: B256::random(),
            to: TxKind::Call(Address::random()),
            mint: 1000u128,
            value: U256::from(500),
            gas_limit: 21000,
            is_system_transaction: true,
            input: Default::default(),
        };

        let req: FoundryTransactionRequest = FoundryTypedTx::Deposit(deposit_tx.clone()).into();

        assert!(req.is_op());

        let parts = req.get_deposit_tx_parts().expect("should parse deposit parts");
        assert_eq!(parts.source_hash, deposit_tx.source_hash);
        assert_eq!(parts.mint, Some(deposit_tx.mint));
        assert_eq!(parts.is_system_transaction, deposit_tx.is_system_transaction);
    }
}
