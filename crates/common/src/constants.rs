//! Commonly used constants.

use alloy_chains::NamedChain;
use alloy_primitives::{Address, B256, address, b256};
use std::time::Duration;

/// The dev chain-id, inherited from hardhat
pub const DEV_CHAIN_ID: u64 = 31337;

/// The first four bytes of the call data for a function call specifies the function to be called.
pub const SELECTOR_LEN: usize = 4;

/// Default request timeout for http requests
///
/// Note: this is only used so that connections, that are discarded on the server side won't stay
/// open forever. We assume some nodes may have some backoff baked into them and will delay some
/// responses. This timeout should be a reasonable amount of time to wait for a request.
pub const REQUEST_TIMEOUT: Duration = Duration::from_secs(45);

/// Alchemy free tier cups: <https://docs.alchemy.com/reference/pricing-plans>
pub const ALCHEMY_FREE_TIER_CUPS: u64 = 330;

/// Logged when an error is indicative that the user is trying to fork from a non-archive node.
pub const NON_ARCHIVE_NODE_WARNING: &str = "\
It looks like you're trying to fork from an older block with a non-archive node which is not \
supported. Please try to change your RPC url to an archive node if the issue persists.";

/// Arbitrum L1 sender address of the first transaction in every block.
/// `0x00000000000000000000000000000000000a4b05`
pub const ARBITRUM_SENDER: Address = address!("0x00000000000000000000000000000000000a4b05");

/// The system address, the sender of the first transaction in every block:
/// `0xdeaddeaddeaddeaddeaddeaddeaddeaddead0001`
///
/// See also <https://github.com/ethereum-optimism/optimism/blob/65ec61dde94ffa93342728d324fecf474d228e1f/specs/deposits.md#l1-attributes-deposited-transaction>
pub const OPTIMISM_SYSTEM_ADDRESS: Address = address!("0xdeaddeaddeaddeaddeaddeaddeaddeaddead0001");

/// The system address, the sender of the first transaction in every block:
pub const MONAD_SYSTEM_ADDRESS: Address = address!("0x6f49a8F621353f12378d0046E7d7e4b9B249DC9e");

/// HyperEVM system address that credits HyperCore -> HyperEVM native transfers.
///
/// These are legacy envelopes with `gasPrice = 0` and a receipt `gasUsed` of `0`, so replaying one
/// as a regular transaction fails base fee validation and aborts the whole block replay.
pub const HYPERLIQUID_SYSTEM_ADDRESS: Address = Address::repeat_byte(0x22);

/// First byte of the HyperEVM system address of a linked HyperCore spot token.
///
/// A linked spot token's system address is `0x20` followed by zeros and the token index in
/// big-endian, e.g. `0x20000000000000000000000000000000000000c8` for token 200. Like
/// [HYPERLIQUID_SYSTEM_ADDRESS] for HYPE, it sends the `gasPrice = 0` system transactions that
/// credit most HyperCore -> HyperEVM transfers of that token. USDC (token 0) credits also come
/// from other senders, see [HYPERLIQUID_USDC_SYSTEM_SENDERS].
///
/// See: <https://hyperliquid.gitbook.io/hyperliquid-docs/for-developers/hyperevm/hypercore-less-than-greater-than-hyperevm-transfers>
pub const HYPERLIQUID_TOKEN_SYSTEM_ADDRESS_PREFIX: u8 = 0x20;

/// Returns whether `chain_id` is HyperEVM (Hyperliquid mainnet or testnet).
pub fn is_hyperliquid_chain(chain_id: u64) -> bool {
    chain_id == NamedChain::Hyperliquid as u64 || chain_id == NamedChain::HyperliquidTestnet as u64
}

/// Returns whether `address` is the HyperEVM system address of a linked HyperCore spot token,
/// see [HYPERLIQUID_TOKEN_SYSTEM_ADDRESS_PREFIX].
///
/// This only looks at the address: on other chains these addresses are ordinary accounts, so
/// callers should also check [is_hyperliquid_chain].
pub fn is_hyperliquid_token_system_address(address: Address) -> bool {
    // Token indices are `uint64` (as in the CoreWriter actions), so only the last 8 bytes may be
    // non-zero.
    address[0] == HYPERLIQUID_TOKEN_SYSTEM_ADDRESS_PREFIX && address[1..12].iter().all(|&b| b == 0)
}

/// Senders of HyperEVM USDC credit system transactions outside the `0x20` range.
///
/// USDC (HyperCore token 0) is linked to Circle's `CoreDepositWallet`
/// (`0x6b9e773128f453f5c2c60935ee2de2cbc5390a24`, the token's `evmContract` in `spotMeta`), and
/// HyperCore -> HyperEVM USDC credits include `gasPrice = 0` legacy system transactions that call
/// `transfer` on native USDC from the `CoreDepositWallet` itself or from
/// `0xc20699185c15d0a2fd65779bb5d69f5b0b113c00` (no code; observed in
/// `eth_getSystemTxsByBlockNumber`, e.g. block `0x32800af`).
///
/// See: <https://developers.circle.com/cctp/references/hypercore-contract-addresses>
pub const HYPERLIQUID_USDC_SYSTEM_SENDERS: [Address; 2] = [
    address!("0x6b9e773128f453f5c2c60935ee2de2cbc5390a24"),
    address!("0xc20699185c15d0a2fd65779bb5d69f5b0b113c00"),
];

/// MegaETH system address for `Set Slots` in the MegaETH oracle.
///
/// Transactions from this sender are submitted with gas price 0.
///
/// See: <https://mega.etherscan.io/address/0xa887dcb9d5f39ef79272801d05abdf707cfbbd1d>
pub const MEGA_SYSTEM_ADDRESS: Address = address!("0xa887dcb9d5f39ef79272801d05abdf707cfbbd1d");

/// Transaction identifier of System transaction types
pub const SYSTEM_TRANSACTION_TYPE: u8 = 126;

/// Default user agent set as the header for requests that don't specify one.
pub const DEFAULT_USER_AGENT: &str = concat!("foundry/", env!("CARGO_PKG_VERSION"));

/// Prefix for auto-generated type bindings using `forge bind-json`.
pub const TYPE_BINDING_PREFIX: &str = "string constant schema_";

/// Returns whether the sender is a known L2 system sender that is the first tx in every block.
///
/// Transactions from these senders usually don't have a any fee information OR set absurdly high fees that exceed the gas limit (See: <https://github.com/foundry-rs/foundry/pull/10608>)
///
/// See: [ARBITRUM_SENDER], [OPTIMISM_SYSTEM_ADDRESS], [MONAD_SYSTEM_ADDRESS],
/// [MEGA_SYSTEM_ADDRESS], [HYPERLIQUID_SYSTEM_ADDRESS] and [Address::ZERO]. On HyperEVM
/// (`chain_id` is Hyperliquid mainnet or testnet, see [is_hyperliquid_chain]), the token system
/// addresses (see [is_hyperliquid_token_system_address]) and [HYPERLIQUID_USDC_SYSTEM_SENDERS]
/// are system senders too; elsewhere they are ordinary accounts. Pass `None` when the chain is
/// unknown.
pub fn is_known_system_sender(sender: Address, chain_id: Option<u64>) -> bool {
    [
        ARBITRUM_SENDER,
        OPTIMISM_SYSTEM_ADDRESS,
        MONAD_SYSTEM_ADDRESS,
        MEGA_SYSTEM_ADDRESS,
        HYPERLIQUID_SYSTEM_ADDRESS,
        Address::ZERO,
    ]
    .contains(&sender)
        || (chain_id.is_some_and(is_hyperliquid_chain)
            && (is_hyperliquid_token_system_address(sender)
                || HYPERLIQUID_USDC_SYSTEM_SENDERS.contains(&sender)))
}

/// EIP-1967 proxy implementation slot:
/// `bytes32(uint256(keccak256('eip1967.proxy.implementation')) - 1)`.
pub const EIP1967_IMPLEMENTATION_SLOT: B256 =
    b256!("0x360894a13ba1a3210667c828492db98dca3e2076cc3735a920a3ca505d382bbc");

/// EIP-1967 proxy admin slot: `bytes32(uint256(keccak256('eip1967.proxy.admin')) - 1)`.
pub const EIP1967_ADMIN_SLOT: B256 =
    b256!("0xb53127684a568b3173ae13b9f8a6016e243e63b6e8ee1178d6a717850b5d6103");

/// EIP-1967 proxy beacon slot: `bytes32(uint256(keccak256('eip1967.proxy.beacon')) - 1)`.
pub const EIP1967_BEACON_SLOT: B256 =
    b256!("0xa3f0ad74e5423aebfd80d3ef4346578335a9a72aeaee59ff6cb3582b35133d50");

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_constant_sender() {
        let arb = address!("0x00000000000000000000000000000000000a4b05");
        assert_eq!(arb, ARBITRUM_SENDER);
        let base = address!("0xdeaddeaddeaddeaddeaddeaddeaddeaddead0001");
        assert_eq!(base, OPTIMISM_SYSTEM_ADDRESS);
    }

    #[test]
    fn test_hyperliquid_system_senders() {
        let hyperevm = NamedChain::Hyperliquid as u64;
        // HYPE.
        assert!(is_known_system_sender(
            address!("0x2222222222222222222222222222222222222222"),
            Some(hyperevm)
        ));
        // Spot tokens: `0x20`, zeros, then the big-endian token index.
        for token in [
            address!("0x2000000000000000000000000000000000000000"),
            address!("0x20000000000000000000000000000000000000c8"),
            address!("0x200000000000000000000000000000000000010c"),
            address!("0x20000000000000000000000000000000ffffffff"),
            address!("0x200000000000000000000000ffffffffffffffff"),
        ] {
            assert!(is_hyperliquid_token_system_address(token), "{token}");
            assert!(is_known_system_sender(token, Some(hyperevm)), "{token}");
        }
        // USDC credits from outside the `0x20` range.
        for sender in HYPERLIQUID_USDC_SYSTEM_SENDERS {
            assert!(!is_hyperliquid_token_system_address(sender), "{sender}");
            assert!(is_known_system_sender(sender, Some(hyperevm)), "{sender}");
        }
        for other in [
            address!("0x2100000000000000000000000000000000000001"),
            address!("0x2000000000000000000000010000000000000001"),
            address!("0x0000000000000000000000000000000000000020"),
            address!("0x20deaddeaddeaddeaddeaddeaddeaddeaddead01"),
        ] {
            assert!(!is_hyperliquid_token_system_address(other), "{other}");
            assert!(!is_known_system_sender(other, Some(hyperevm)), "{other}");
        }
    }

    #[test]
    fn test_hyperliquid_system_senders_other_chains() {
        // The same senders are ordinary accounts on other chains, and when the chain is unknown.
        let senders = [
            address!("0x20000000000000000000000000000000000000c8"),
            HYPERLIQUID_USDC_SYSTEM_SENDERS[0],
            HYPERLIQUID_USDC_SYSTEM_SENDERS[1],
        ];
        for sender in senders {
            assert!(is_known_system_sender(sender, Some(NamedChain::HyperliquidTestnet as u64)));
            for chain_id in [Some(NamedChain::Mainnet as u64), Some(NamedChain::Base as u64), None]
            {
                assert!(!is_known_system_sender(sender, chain_id), "{sender} on {chain_id:?}");
            }
        }
        // Senders that are system senders on their own network keep working without a chain.
        assert!(is_known_system_sender(OPTIMISM_SYSTEM_ADDRESS, None));
    }
}
