//! Minimal zone client ABI, mirrored from tempoxyz/zones at a1c15e9f.
//!
//! Source: <https://github.com/tempoxyz/zones/tree/a1c15e9f002a5efd150f56c5076fb35519288396/crates/contracts/src/precompiles>

use alloy_sol_types::sol;

sol! {
    /// Encrypted recipient and memo submitted to the L1 portal.
    struct DepositPayload {
        bytes32 ephemeralPubkeyX;
        uint8 ephemeralPubkeyYParity;
        bytes ciphertext;
        bytes12 nonce;
        bytes16 tag;
    }

    #[sol(rpc)]
    interface IZonePortal {
        function zoneId() external view returns (uint32);
        event WithdrawalProcessed(address indexed to, bytes32 indexed senderTag,
            address token, uint128 amount, bool callbackSuccess);
        function encryptionKeyAtBlock(uint64 tempoBlockNumber)
            external view returns (bytes32 x, uint8 yParity, uint256 keyIndex);
        function deposit(address token, uint128 amount, uint256 keyIndex,
            DepositPayload encrypted, address tempoRefundRecipient)
            external returns (bytes32 newCurrentDepositQueueHash);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy_sol_types::SolCall;
    use tempo_contracts::zones::IZoneOutbox;

    #[test]
    fn zone_abi_selectors() {
        assert_eq!(IZonePortal::depositCall::SELECTOR, [0x03, 0xdd, 0x6f, 0x34]);
        assert_eq!(IZonePortal::encryptionKeyAtBlockCall::SELECTOR, [0x39, 0xdc, 0x01, 0x5d]);
        assert_eq!(IZoneOutbox::requestWithdrawal_0Call::SELECTOR, [0xb3, 0xb2, 0x00, 0xaa]);
        assert_eq!(IZoneOutbox::requestWithdrawal_1Call::SELECTOR, [0xaf, 0x89, 0xd0, 0x17]);
        assert_eq!(IZoneOutbox::calculateWithdrawalFeeCall::SELECTOR, [0x7b, 0x9c, 0x9a, 0xa4]);
    }
}
