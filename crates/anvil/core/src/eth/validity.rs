//! Validity predicates of `base_sendRawTransactionValidity`.

use alloy_primitives::{Address, Signature, U256};
use serde::Deserialize;

/// Maximum number of predicates a transaction can carry.
pub const MAX_VALIDITY_PREDICATES: usize = 64;

/// How far ahead, in seconds of Base block time, the block-number bound of a transaction can lie.
pub const MAX_VALIDITY_EXPIRY_SECS: u64 = 60;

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
    /// pool when they never hold, and that block must fall within [`MAX_VALIDITY_EXPIRY_SECS`] of
    /// blocks built every `block_interval_millis`.
    pub fn validate_batch(
        predicates: &[Self],
        next_block: u64,
        block_interval_millis: u64,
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
        let Some((index, last_block)) = Self::last_block(predicates) else {
            return Err(ValidityPredicateError::MissingBlockExpiry);
        };
        if last_block < U256::from(next_block) {
            return Err(ValidityPredicateError::ExpiredBlockBound(index, last_block));
        }
        let max_blocks = (MAX_VALIDITY_EXPIRY_SECS * 1_000).div_ceil(block_interval_millis);
        if last_block > U256::from(next_block.saturating_add(max_blocks)) {
            return Err(ValidityPredicateError::ExpiryWindowExceeded(index, last_block));
        }
        Ok(())
    }

    /// Returns the index of the tightest block-number upper bound and the last block it holds in,
    /// or `None` if the predicates allow every later block.
    pub fn last_block(predicates: &[Self]) -> Option<(usize, U256)> {
        predicates
            .iter()
            .enumerate()
            .filter_map(|(index, predicate)| match predicate {
                Self::BlockNumber { op: ValidityOperator::LessThan, value } => {
                    Some((index, value.saturating_sub(U256::from(1))))
                }
                Self::BlockNumber {
                    op: ValidityOperator::LessThanOrEqual | ValidityOperator::Equal,
                    value,
                } => Some((index, *value)),
                _ => None,
            })
            .min_by_key(|(_, last_block)| *last_block)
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
        "block-number predicate at index {0} already expired: last satisfiable block {1} has already been built"
    )]
    ExpiredBlockBound(usize, U256),
    #[error(
        "block-number predicate at index {0} expires too far in the future: last satisfiable block {1} exceeds the maximum validity window of {MAX_VALIDITY_EXPIRY_SECS} seconds"
    )]
    ExpiryWindowExceeded(usize, U256),
}

const fn full_mask() -> U256 {
    U256::MAX
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn expired_block_bound_reports_tightest_bound() {
        let block =
            |op, value: u64| ValidityPredicate::BlockNumber { op, value: U256::from(value) };
        let predicates = [
            block(ValidityOperator::GreaterThan, 0),
            block(ValidityOperator::LessThanOrEqual, 10),
            block(ValidityOperator::LessThan, 2),
        ];
        let err = ValidityPredicate::validate_batch(&predicates, 3, 2_000).unwrap_err();
        assert_eq!(
            err.to_string(),
            "block-number predicate at index 2 already expired: last satisfiable block 1 has already been built"
        );
        assert_eq!(ValidityPredicate::validate_batch(&predicates, 1, 2_000), Ok(()));
    }

    #[test]
    fn block_bound_must_fall_within_expiry_window() {
        let until = |value: u64| {
            [ValidityPredicate::BlockNumber {
                op: ValidityOperator::LessThanOrEqual,
                value: U256::from(value),
            }]
        };
        // 60 seconds are 30 blocks of 2 seconds and 300 blocks of 200 milliseconds.
        assert_eq!(ValidityPredicate::validate_batch(&until(40), 10, 2_000), Ok(()));
        assert_eq!(
            ValidityPredicate::validate_batch(&until(41), 10, 2_000),
            Err(ValidityPredicateError::ExpiryWindowExceeded(0, U256::from(41)))
        );
        assert_eq!(ValidityPredicate::validate_batch(&until(310), 10, 200), Ok(()));
        assert_eq!(
            ValidityPredicate::validate_batch(&until(311), 10, 200),
            Err(ValidityPredicateError::ExpiryWindowExceeded(0, U256::from(311)))
        );
    }
}
