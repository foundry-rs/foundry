use super::{SafeOperation, contracts::IMultiSendCallOnly};
use alloy_primitives::{Address, Bytes, U256};
use alloy_sol_types::SolCall;

/// A single inner transaction encoded inside a Safe `MultiSendCallOnly` batch.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MultiSendTx {
    pub operation: SafeOperation,
    pub to: Address,
    pub value: U256,
    pub data: Bytes,
}

/// Packs transactions into the byte format expected by Safe's `multiSend(bytes)`:
/// `uint8 operation || address to || uint256 value || uint256 dataLength || bytes data`.
pub fn encode_multisend_transactions(txs: &[MultiSendTx]) -> Bytes {
    let capacity = txs.iter().map(|tx| 1 + 20 + 32 + 32 + tx.data.len()).sum();
    let mut packed = Vec::with_capacity(capacity);
    for tx in txs {
        packed.push(tx.operation as u8);
        packed.extend_from_slice(tx.to.as_slice());
        packed.extend_from_slice(&tx.value.to_be_bytes::<32>());
        packed.extend_from_slice(&U256::from(tx.data.len()).to_be_bytes::<32>());
        packed.extend_from_slice(&tx.data);
    }
    packed.into()
}

/// ABI-encodes a `MultiSendCallOnly.multiSend(bytes)` call for the given transactions.
pub fn encode_multisend_call(txs: &[MultiSendTx]) -> Bytes {
    IMultiSendCallOnly::multiSendCall { transactions: encode_multisend_transactions(txs) }
        .abi_encode()
        .into()
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy_primitives::{address, bytes, hex};

    #[test]
    fn encodes_packed_multisend_transactions() {
        let tx1 = MultiSendTx {
            operation: SafeOperation::Call,
            to: address!("1111111111111111111111111111111111111111"),
            value: U256::from(100u64),
            data: bytes!("a9059cbb"),
        };
        let tx2 = MultiSendTx {
            operation: SafeOperation::Call,
            to: address!("2222222222222222222222222222222222222222"),
            value: U256::ZERO,
            data: Bytes::new(),
        };

        let packed = encode_multisend_transactions(&[tx1.clone(), tx2.clone()]);
        assert_eq!(packed.len(), (1 + 20 + 32 + 32 + 4) + (1 + 20 + 32 + 32));

        // First entry
        assert_eq!(packed[0], 0);
        assert_eq!(&packed[1..21], tx1.to.as_slice());
        assert_eq!(U256::from_be_slice(&packed[21..53]), U256::from(100u64));
        assert_eq!(U256::from_be_slice(&packed[53..85]), U256::from(4u64));
        assert_eq!(&packed[85..89], &hex!("a9059cbb"));

        // Second entry
        assert_eq!(packed[89], 0);
        assert_eq!(&packed[90..110], tx2.to.as_slice());
        assert_eq!(U256::from_be_slice(&packed[110..142]), U256::ZERO);
        assert_eq!(U256::from_be_slice(&packed[142..174]), U256::ZERO);

        // ABI-encoded multiSend(bytes) selector is 0x8d80ff0a
        let call = encode_multisend_call(&[tx1, tx2]);
        assert_eq!(&call[..4], &hex!("8d80ff0a"));
        let decoded = IMultiSendCallOnly::multiSendCall::abi_decode(&call).unwrap();
        assert_eq!(decoded.transactions, packed);
    }
}
