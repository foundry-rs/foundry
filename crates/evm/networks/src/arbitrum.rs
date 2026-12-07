//! Minimal Arbitrum system contract compatibility helpers.

use alloy_chains::Chain;
use alloy_primitives::{Address, B256, Bytes, U256, hex};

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

/// EIP-7825 transaction gas limit cap from the Dia upgrade on, applied to L2 execution gas,
/// excluding L1 gas.
///
/// See <https://docs.arbitrum.io/run-arbitrum-node/arbos-releases/arbos51>.
pub const ARBITRUM_TX_GAS_LIMIT_CAP: u64 = 32_000_000;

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
