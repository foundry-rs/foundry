//! Validity predicates of `base_sendRawTransactionValidity`.

use alloy_primitives::{Address, Signature, U256};
use serde::Deserialize;

/// Maximum number of predicates a transaction can carry.
pub const MAX_VALIDITY_PREDICATES: usize = 64;

/// Options of `base_sendRawTransactionValidity`.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SendRawTransactionValidityOptions {
    /// Predicates that must all hold where the transaction is included.
    pub validity: Vec<ValidityPredicate>,
    /// Authorization of the predicates by the transaction sender, which is not verified.
    #[serde(default)]
    pub validity_signature: Option<Signature>,
}

/// A condition on the state or block a transaction is included at.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(tag = "type", content = "params", rename_all = "snake_case", deny_unknown_fields)]
pub enum ValidityPredicate {
    /// Compares an account balance with `value`.
    Balance { address: Address, op: ValidityOperator, value: U256 },
    /// Compares an account nonce with `value`.
    Nonce { address: Address, op: ValidityOperator, value: U256 },
    /// Compares `storage(address, slot) & mask` with `value`.
    Storage {
        address: Address,
        slot: U256,
        #[serde(default = "full_mask")]
        mask: U256,
        op: ValidityOperator,
        value: U256,
    },
    /// Compares the number of the block being built with `value`.
    BlockNumber { op: ValidityOperator, value: U256 },
}

impl ValidityPredicate {
    /// Checks the predicates submitted for a transaction that `next_block` can include first.
    ///
    /// They must bound the last block the transaction can be included in, so that it leaves the
    /// pool when they never hold.
    pub fn validate_batch(
        predicates: &[Self],
        next_block: u64,
    ) -> Result<(), ValidityPredicateError> {
        if predicates.is_empty() {
            return Err(ValidityPredicateError::Empty);
        }
        if predicates.len() > MAX_VALIDITY_PREDICATES {
            return Err(ValidityPredicateError::TooMany(predicates.len()));
        }
        for (index, predicate) in predicates.iter().enumerate() {
            if let Self::Storage { mask, value, .. } = predicate
                && !(*value & !*mask).is_zero()
            {
                return Err(ValidityPredicateError::StorageValueOutsideMask(index));
            }
        }
        let Some(last_block) = Self::last_block(predicates) else {
            return Err(ValidityPredicateError::MissingBlockExpiry);
        };
        if last_block < U256::from(next_block) {
            return Err(ValidityPredicateError::ExpiredBlockBound(last_block));
        }
        Ok(())
    }

    /// Returns the last block the block-number predicates can hold in, or `None` if they allow
    /// every later block.
    pub fn last_block(predicates: &[Self]) -> Option<U256> {
        predicates
            .iter()
            .filter_map(|predicate| match predicate {
                Self::BlockNumber { op: ValidityOperator::LessThan, value } => {
                    Some(value.saturating_sub(U256::from(1)))
                }
                Self::BlockNumber {
                    op: ValidityOperator::LessThanOrEqual | ValidityOperator::Equal,
                    value,
                } => Some(*value),
                _ => None,
            })
            .min()
    }
}

/// The comparison of a [`ValidityPredicate`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
pub enum ValidityOperator {
    #[serde(rename = "<")]
    LessThan,
    #[serde(rename = "<=")]
    LessThanOrEqual,
    #[serde(rename = "=")]
    Equal,
    #[serde(rename = "!=")]
    NotEqual,
    #[serde(rename = ">")]
    GreaterThan,
    #[serde(rename = ">=")]
    GreaterThanOrEqual,
}

impl ValidityOperator {
    /// Returns whether `left op right` holds.
    pub fn matches(self, left: U256, right: U256) -> bool {
        match self {
            Self::LessThan => left < right,
            Self::LessThanOrEqual => left <= right,
            Self::Equal => left == right,
            Self::NotEqual => left != right,
            Self::GreaterThan => left > right,
            Self::GreaterThanOrEqual => left >= right,
        }
    }
}

/// Why a batch of validity predicates is rejected.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum ValidityPredicateError {
    #[error("validity predicates must not be empty")]
    Empty,
    #[error("too many validity predicates: {0} (maximum {MAX_VALIDITY_PREDICATES})")]
    TooMany(usize),
    #[error("storage predicate at index {0} has value bits set outside its mask")]
    StorageValueOutsideMask(usize),
    #[error("validity transactions require a block-number predicate with an upper bound")]
    MissingBlockExpiry,
    #[error(
        "block-number predicate already expired: last satisfiable block {0} has already been built"
    )]
    ExpiredBlockBound(U256),
}

const fn full_mask() -> U256 {
    U256::MAX
}
