//! HyperEVM read precompile helpers.
//!
//! HyperEVM's read precompiles return HyperCore state, such as balances, positions and prices.
//! That state is not part of the EVM, so a fork can only answer them by asking its endpoint.

use alloy_chains::{Chain, NamedChain};
use alloy_primitives::Address;

/// Base gas of a read precompile call.
pub const READ_PRECOMPILE_BASE_GAS: u64 = 1_000;

/// Gas a read precompile call charges per byte of input and output.
pub const READ_PRECOMPILE_BYTE_GAS: u64 = 33;

/// Returns whether `chain_id` is HyperEVM mainnet or testnet.
pub fn is_hyperevm_chain(chain_id: u64) -> bool {
    matches!(
        Chain::from_id(chain_id).named(),
        Some(NamedChain::Hyperliquid | NamedChain::HyperliquidTestnet)
    )
}

/// Returns whether `address` is in the range HyperEVM reserves for read precompiles,
/// `0x0800..=0x08ff`.
///
/// HyperEVM adds precompiles to the range over time, so an address in it does not have to be
/// live. A call to one that is not returns no data, like a call to an empty account.
pub fn is_read_precompile(address: Address) -> bool {
    address[..18] == [0; 18] && address[18] == 0x08
}

/// Returns whether a JSON-RPC error an endpoint answers an `eth_call` to a read precompile with
/// says that the precompile rejected its input.
///
/// On chain such a call fails and uses all of its gas. Any other error, such as a rate limit,
/// says nothing about the call. The message is matched as well because endpoints use the code
/// for other server errors too.
pub fn is_rejected_read(code: i64, message: &str) -> bool {
    code == -32003 && message.contains("PrecompileError")
}

/// Returns the read precompiles in address order.
pub fn read_precompiles() -> impl Iterator<Item = Address> {
    (0x0800..=0x08ff_u16).map(|number| {
        let mut address = Address::ZERO;
        address[18..].copy_from_slice(&number.to_be_bytes());
        address
    })
}

/// Returns the gas a read precompile call charges.
///
/// Measured on HyperEVM mainnet and testnet, by lowering the gas limit of calls to several
/// precompiles until they fail.
pub const fn read_precompile_gas(input_len: usize, output_len: usize) -> u64 {
    READ_PRECOMPILE_BASE_GAS
        .saturating_add(READ_PRECOMPILE_BYTE_GAS.saturating_mul((input_len + output_len) as u64))
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy_primitives::address;

    #[test]
    fn read_precompile_range() {
        assert!(is_read_precompile(address!("0x0000000000000000000000000000000000000800")));
        assert!(is_read_precompile(address!("0x00000000000000000000000000000000000008ff")));
        assert!(!is_read_precompile(address!("0x00000000000000000000000000000000000007ff")));
        assert!(!is_read_precompile(address!("0x0000000000000000000000000000000000000900")));
        assert!(!is_read_precompile(address!("0x0000000000000000000000000000000000010800")));
        assert!(read_precompiles().all(is_read_precompile));
        assert_eq!(read_precompiles().count(), 256);
    }

    #[test]
    fn rejected_read_needs_code_and_message() {
        assert!(is_rejected_read(-32003, "EVM error: PrecompileError"));
        assert!(!is_rejected_read(-32003, "rate limited"));
        assert!(!is_rejected_read(-32000, "EVM error: PrecompileError"));
    }

    #[test]
    fn read_precompile_gas_matches_mainnet() {
        // `l1BlockNumber()`, `oraclePx(uint32)`, `bbo(uint64)` and `spotBalance(address,uint64)`.
        assert_eq!(read_precompile_gas(0, 32), 2_056);
        assert_eq!(read_precompile_gas(32, 32), 3_112);
        assert_eq!(read_precompile_gas(32, 64), 4_168);
        assert_eq!(read_precompile_gas(64, 96), 6_280);
    }
}
