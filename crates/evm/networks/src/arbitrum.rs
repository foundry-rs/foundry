//! Minimal Arbitrum system contract compatibility helpers.

use alloy_chains::Chain;
use alloy_primitives::{Address, B256, Bytes, U256, hex};
use foundry_evm_hardforks::{EthereumHardfork, FoundryHardfork, ethereum_hardfork_at};

/// ArbSys system contract address.
pub const ARB_SYS_ADDRESS: Address = Address::with_last_byte(0x64);

/// `ArbSys.arbBlockNumber()` selector.
pub const ARB_BLOCK_NUMBER_SELECTOR: [u8; 4] = hex!("a3b1b31d");

/// Gas Nitro charges inside `ArbSys.arbBlockNumber()`: opening the ArbOS state reads its version
/// from storage (800, the EIP-2200 `SLOAD` cost), and copying the 32-byte result costs 3.
pub const ARB_BLOCK_NUMBER_GAS_COST: u64 = 803;

/// Transaction type of ArbOS internal transactions, such as the `StartBlock` transaction that opens
/// every block.
pub const ARBITRUM_INTERNAL_TX_TYPE: u8 = 0x6a;

/// ArbOS version of the Dia upgrade, which activates Osaka.
pub const ARBOS_DIA_VERSION: u64 = 50;

/// Returns whether `chain_id` is an Arbitrum chain.
pub fn is_arbitrum_chain(chain_id: u64) -> bool {
    Chain::from_id(chain_id).is_arbitrum()
}

/// Returns the ABI-encoded result for `ArbSys.arbBlockNumber()`.
pub fn arb_block_number_output(block_number: u64) -> Bytes {
    U256::from(block_number).to_be_bytes::<32>().into()
}

/// Returns the gas cost and ABI-encoded result for `ArbSys.arbBlockNumber()`.
pub fn arb_block_number_call(gas_limit: u64, block_number: u64) -> Option<(u64, Bytes)> {
    (gas_limit >= ARB_BLOCK_NUMBER_GAS_COST)
        .then(|| (ARB_BLOCK_NUMBER_GAS_COST, arb_block_number_output(block_number)))
}

/// Returns the ArbOS version of a block from its Nitro header `mixHash`, which stores it as a
/// big-endian `u64` in bytes 16..24.
pub fn arbos_version(mix_hash: B256) -> u64 {
    u64::from_be_bytes(mix_hash[16..24].try_into().unwrap())
}

/// Returns Prague for an Arbitrum block that its timestamp places at Dia although its header's
/// `mixHash` reports an ArbOS version before Dia.
///
/// Dia's first block can share its timestamp with the last pre-Dia block, so the timestamp alone
/// resolves both to Osaka. Returns `None` whenever the timestamp's hardfork applies.
pub fn block_hardfork(
    chain_id: u64,
    timestamp: u64,
    mix_hash: Option<B256>,
) -> Option<FoundryHardfork> {
    let chain = Chain::from_id(chain_id);
    (chain.is_arbitrum()
        && ethereum_hardfork_at(chain, timestamp) == Some(EthereumHardfork::Osaka)
        && mix_hash.is_some_and(|mix_hash| arbos_version(mix_hash) < ARBOS_DIA_VERSION))
    .then_some(EthereumHardfork::Prague.into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy_chains::NamedChain;
    use alloy_primitives::b256;

    #[test]
    fn block_hardfork_reads_arbos_version_at_dia() {
        // `mixHash` of Arbitrum Sepolia block 217208471, the last block on ArbOS 40, which shares
        // its timestamp with block 217208472, the first block on ArbOS 50 Dia.
        let pre_dia = b256!("0x000000000001b5e20000000000938cd700000000000000280000000000000000");
        let dia = b256!("0x000000000001b5e20000000000938cd700000000000000320000000000000000");
        let sepolia = NamedChain::ArbitrumSepolia as u64;
        let timestamp = 1_763_658_890;

        assert_eq!(arbos_version(pre_dia), 40);
        assert_eq!(arbos_version(dia), ARBOS_DIA_VERSION);
        assert_eq!(
            block_hardfork(sepolia, timestamp, Some(pre_dia)),
            Some(EthereumHardfork::Prague.into())
        );
        assert_eq!(block_hardfork(sepolia, timestamp, Some(dia)), None);
        assert_eq!(block_hardfork(sepolia, timestamp - 1, Some(pre_dia)), None);
        assert_eq!(block_hardfork(sepolia, timestamp, None), None);
        assert_eq!(block_hardfork(NamedChain::Mainnet as u64, timestamp, Some(pre_dia)), None);
    }
}
