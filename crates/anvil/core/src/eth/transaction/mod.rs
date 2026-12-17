//! Transaction related types
use alloy_consensus::{
    Transaction, Typed2718,
    crypto::RecoveryError,
    transaction::{SignerRecoverable, TxHashRef},
};

use alloy_eips::eip2718::Encodable2718;
use alloy_primitives::{Address, B256, Bytes, TxHash, U256};
use alloy_rlp::{Decodable, Encodable};
use bytes::BufMut;
use evm2::interpreter::InstrStop;
use evm2_inspectors::tracing::types::CallTraceNode;
use foundry_primitives::FoundryTxEnvelope;
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, ops::Deref};

/// A wrapper for a transaction envelope that allows impersonating accounts.
///
/// This is a helper that carries the `impersonated` sender so that the right hash
/// can be created.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct MaybeImpersonatedTransaction<T> {
    transaction: T,
    impersonated_sender: Option<Address>,
}

impl<T: Typed2718> Typed2718 for MaybeImpersonatedTransaction<T> {
    fn ty(&self) -> u8 {
        self.transaction.ty()
    }
}

impl<T> MaybeImpersonatedTransaction<T> {
    /// Creates a new wrapper for the given transaction
    pub const fn new(transaction: T) -> Self {
        Self { transaction, impersonated_sender: None }
    }

    /// Creates a new impersonated transaction wrapper using the given sender
    pub const fn impersonated(transaction: T, impersonated_sender: Address) -> Self {
        Self { transaction, impersonated_sender: Some(impersonated_sender) }
    }

    /// Returns whether the transaction is impersonated
    pub const fn is_impersonated(&self) -> bool {
        self.impersonated_sender.is_some()
    }

    /// Returns the inner transaction.
    pub fn into_inner(self) -> T {
        self.transaction
    }

    /// Maps the inner transaction while preserving impersonation metadata.
    pub fn map<U>(self, f: impl FnOnce(T) -> U) -> MaybeImpersonatedTransaction<U> {
        MaybeImpersonatedTransaction {
            transaction: f(self.transaction),
            impersonated_sender: self.impersonated_sender,
        }
    }
}

impl<T: SignerRecoverable + TxHashRef + Encodable> MaybeImpersonatedTransaction<T> {
    /// Recovers the Ethereum address which was used to sign the transaction.
    pub fn recover(&self) -> Result<Address, RecoveryError> {
        if let Some(sender) = self.impersonated_sender {
            return Ok(sender);
        }
        self.transaction.recover_signer()
    }

    /// Returns the hash of the transaction.
    ///
    /// If the transaction is impersonated, returns a unique hash derived by appending the
    /// impersonated sender address to the encoded transaction before hashing.
    pub fn hash(&self) -> B256 {
        if let Some(sender) = self.impersonated_sender {
            let mut buffer = Vec::new();
            self.transaction.encode(&mut buffer);
            buffer.extend_from_slice(sender.as_ref());
            return alloy_primitives::utils::keccak256(&buffer);
        }
        *self.transaction.tx_hash()
    }
}

impl<T: Encodable2718> Encodable2718 for MaybeImpersonatedTransaction<T> {
    fn encode_2718_len(&self) -> usize {
        self.transaction.encode_2718_len()
    }

    fn encode_2718(&self, out: &mut dyn BufMut) {
        self.transaction.encode_2718(out)
    }
}

impl<T: Encodable> Encodable for MaybeImpersonatedTransaction<T> {
    fn encode(&self, out: &mut dyn bytes::BufMut) {
        self.transaction.encode(out)
    }

    fn length(&self) -> usize {
        self.transaction.length()
    }
}

impl From<MaybeImpersonatedTransaction<Self>> for FoundryTxEnvelope {
    fn from(value: MaybeImpersonatedTransaction<Self>) -> Self {
        value.transaction
    }
}

impl<T> From<T> for MaybeImpersonatedTransaction<T> {
    fn from(value: T) -> Self {
        Self::new(value)
    }
}

impl<T: Decodable> Decodable for MaybeImpersonatedTransaction<T> {
    fn decode(buf: &mut &[u8]) -> alloy_rlp::Result<Self> {
        T::decode(buf).map(Self::new)
    }
}

impl<T> AsRef<T> for MaybeImpersonatedTransaction<T> {
    fn as_ref(&self) -> &T {
        &self.transaction
    }
}

impl<T> Deref for MaybeImpersonatedTransaction<T> {
    type Target = T;

    fn deref(&self) -> &Self::Target {
        &self.transaction
    }
}

/// Queued transaction
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PendingTransaction<T> {
    /// The actual transaction
    pub transaction: MaybeImpersonatedTransaction<T>,
    /// the recovered sender of this transaction
    sender: Address,
    /// hash of `transaction`, so it can easily be reused with encoding and hashing again
    hash: TxHash,
}

impl<T> PendingTransaction<T> {
    pub const fn hash(&self) -> &TxHash {
        &self.hash
    }

    pub const fn sender(&self) -> &Address {
        &self.sender
    }
}

impl<T: SignerRecoverable + TxHashRef + Encodable> PendingTransaction<T> {
    pub fn new(transaction: T) -> Result<Self, RecoveryError> {
        let transaction = MaybeImpersonatedTransaction::new(transaction);
        let sender = transaction.recover()?;
        let hash = transaction.hash();
        Ok(Self { transaction, sender, hash })
    }

    pub fn with_impersonated(transaction: T, sender: Address) -> Self {
        let transaction = MaybeImpersonatedTransaction::impersonated(transaction, sender);
        let hash = transaction.hash();
        Self { transaction, sender, hash }
    }

    /// Creates a pending transaction from an existing wrapper and authoritative sender.
    pub fn with_sender(transaction: MaybeImpersonatedTransaction<T>, sender: Address) -> Self {
        let hash = transaction.hash();
        Self { transaction, sender, hash }
    }

    /// Converts a [`MaybeImpersonatedTransaction`] into a [`PendingTransaction`].
    pub fn from_maybe_impersonated(
        transaction: MaybeImpersonatedTransaction<T>,
    ) -> Result<Self, RecoveryError> {
        if let Some(impersonated) = transaction.impersonated_sender {
            Ok(Self::with_impersonated(transaction.transaction, impersonated))
        } else {
            Self::new(transaction.transaction)
        }
    }
}

impl<T: Transaction> PendingTransaction<T> {
    pub fn nonce(&self) -> u64 {
        self.transaction.nonce()
    }
}

/// Represents all relevant information of an executed transaction
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct TransactionInfo {
    pub transaction_hash: B256,
    pub transaction_index: u64,
    pub from: Address,
    pub to: Option<Address>,
    pub contract_address: Option<Address>,
    /// Call traces that dumps of older versions saved. Trace requests replay transactions
    /// without them. Always serialized, because older versions require the field.
    #[serde(default)]
    pub traces: Vec<CallTraceNode>,
    pub exit: InstrStop,
    pub out: Option<Bytes>,
    pub nonce: u64,
    pub gas_used: u64,
    /// The chain ID the transaction executed with, which `anvil_setChainId` can change later.
    #[serde(default)]
    pub chain_id: Option<u64>,
    /// The `anvil_impersonateSignature` ecrecover overrides the transaction used, which can
    /// change later.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub recover_overrides: BTreeMap<Bytes, Address>,
    /// Whether console logs were on when the transaction executed. They revert console calls
    /// with malformed input, and a node that loads a dump can turn them off.
    #[serde(default)]
    pub console_log: Option<bool>,
    /// The L1 data fee an OP-stack transaction paid. `None` on networks without one and in dumps
    /// of older versions.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub l1_fee: Option<U256>,
}

#[cfg(test)]
mod tests {
    use super::*;

    struct EncodableLength;

    impl Encodable for EncodableLength {
        fn encode(&self, _: &mut dyn BufMut) {
            panic!("length should not encode")
        }

        fn length(&self) -> usize {
            42
        }
    }

    #[test]
    fn rlp_length_delegates_to_inner_transaction() {
        assert_eq!(MaybeImpersonatedTransaction::new(EncodableLength).length(), 42);
    }
}
