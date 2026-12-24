//! A cache for the hashes that contracts compute.
//!
//! Solidity hashes the key of a mapping on every access to one of its values, so tests compute the
//! same few hashes over and over. Foundry's `KECCAK256` first looks for a short input in a small
//! table of its thread. alloy's `keccak256_cached` shares one table between all threads and only
//! takes inputs of up to 87 bytes, which excludes the structs below.

use alloy_primitives::{
    B256, KECCAK256_EMPTY, keccak256_uncached, map::foldhash::fast::FixedState,
};
use evm2::{EvmConfig, EvmTypesHost, OpcodeConfig, interpreter::op, utils::WordExt};
use evm2_macros::instruction;
use std::{cell::RefCell, hash::BuildHasher};

/// The longest input to cache. The key of a mapping takes two words, and an encoded struct that
/// identifies a market or a pool often takes five.
const MAX_INPUT_LEN: usize = 5 * 32;

/// How many hashes a thread caches.
const CACHE_SIZE: usize = 1 << 10;

/// An input and its hash.
#[derive(Clone, Copy)]
struct CachedHash {
    hash: B256,
    /// Length of the input, or zero while there is none.
    len: usize,
    input: [u8; MAX_INPUT_LEN],
}

thread_local! {
    /// The cached hashes, by the table index of their input. Empty until the first one.
    static CACHE: RefCell<Vec<CachedHash>> = const { RefCell::new(Vec::new()) };
}

/// Returns the Keccak-256 hash of `input`, which must not be empty.
///
/// A miss skips alloy's cache, which another crate can enable for every `keccak256`.
fn hash(input: &[u8]) -> B256 {
    if input.len() > MAX_INPUT_LEN {
        return keccak256_uncached(input);
    }
    CACHE.with_borrow_mut(|cache| {
        if cache.is_empty() {
            let empty = CachedHash { hash: B256::ZERO, len: 0, input: [0; MAX_INPUT_LEN] };
            cache.resize(CACHE_SIZE, empty);
        }
        let index = FixedState::default().hash_one(input) as usize % CACHE_SIZE;
        let cached = &mut cache[index];
        if cached.input[..cached.len] != *input {
            cached.hash = keccak256_uncached(input);
            cached.len = input.len();
            cached.input[..input.len()].copy_from_slice(input);
        }
        cached.hash
    })
}

/// evm2's `KECCAK256` instruction over the cache.
#[instruction(dynamic_gas)]
fn cached_keccak256(cx: _, [offset, len]: [Word]) -> Result<out> {
    let len = len.to_usize()?;
    cx.gas.spend(cx.state.gas_params().keccak256_word_cost(len))?;
    let hash = if len == 0 {
        KECCAK256_EMPTY
    } else {
        let offset = offset.to_usize()?;
        cx.state.resize_memory(cx.gas, offset, len)?;
        hash(cx.state.memory().slice(offset, len))
    };
    *out = hash.into();
}

/// Makes `KECCAK256` use the cache in `config`, which starts from the opcode table of `C`'s base
/// spec. A network with its own instruction, which can charge differently, keeps it.
pub(crate) const fn cache_hashes<T: EvmTypesHost, C: EvmConfig<T>>(config: &mut OpcodeConfig<T>) {
    if !config.is_overridden(&OpcodeConfig::base::<C>(), op::KECCAK256) {
        let gas = config.static_gas(op::KECCAK256);
        config.set_instruction::<cached_keccak256<T>>(op::KECCAK256, gas);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::evm::{
        EthEvmNetwork, EvmEnv, EvmFactoryFor, FoundryEvmFactory, FoundryEvmNetwork,
        FoundryTxConversion, SpecFor, TempoEvmNetwork, TransactionRequestFor, TypesFor,
        tests::{ETHER, db_with, store_request},
    };
    use alloy_network::TransactionBuilder;
    use alloy_primitives::{Address, Bytes, U256, keccak256};
    use evm2::{ExecutionConfig, bytecode::Bytecode, evm::AccountInfo, interpreter::InstrStop};

    #[test]
    fn tells_inputs_apart() {
        // More inputs than the table holds, and inputs that only differ in their length.
        for _ in 0..2 {
            for i in 0..4 * CACHE_SIZE {
                let input = i.to_be_bytes().repeat(8);
                assert_eq!(hash(&input), keccak256(&input), "{i}");
            }
            for len in 1..=MAX_INPUT_LEN + 1 {
                let input = vec![0; len];
                assert_eq!(hash(&input), keccak256(&input), "{len}");
            }
        }
    }

    /// Asserts that `KECCAK256` returns, charges and fails as in `FEN`'s default opcode table.
    fn assert_hashes_like_network<FEN: FoundryEvmNetwork>(spec: SpecFor<FEN>)
    where
        TransactionRequestFor<FEN>: Default,
    {
        // Copies the calldata to the memory and returns the hash of the range that its first two
        // words give: CALLDATASIZE; PUSH0; PUSH0; CALLDATACOPY; PUSH1 32; CALLDATALOAD; PUSH0;
        // CALLDATALOAD; KECCAK256; PUSH0; MSTORE; PUSH1 32; PUSH0; RETURN.
        const HASH: &[u8] = &[
            0x36, 0x5f, 0x5f, 0x37, 0x60, 0x20, 0x35, 0x5f, 0x35, 0x20, 0x5f, 0x52, 0x60, 0x20,
            0x5f, 0xf3,
        ];
        let caller = Address::repeat_byte(0xca);
        let target = Address::repeat_byte(0x11);
        let mut db = db_with(&[(caller, ETHER)], 0);
        let code = Bytecode::new_legacy(Bytes::from_static(HASH));
        db.insert_account_info(&target, AccountInfo::default().with_code(code));

        let factory = EvmFactoryFor::<FEN>::default();
        let env = EvmEnv::new(spec, factory.version(spec, 1), Default::default());
        let mut evm = factory.new_evm(db, env);
        let ours = factory.execution_config(spec, env.version);
        let default = ExecutionConfig::for_spec_and_version(spec, env.version);

        let mut stops = Vec::new();
        let max = U256::MAX;
        for (offset, len) in [
            (U256::ZERO, U256::ZERO),
            (max, U256::ZERO),
            (U256::from(64), U256::from(1)),
            (U256::from(31), U256::from(64)),
            (U256::from(64), U256::from(MAX_INPUT_LEN)),
            (U256::from(64), U256::from(MAX_INPUT_LEN + 1)),
            // Grows the memory, by more than the gas pays for in the end.
            (U256::from(4096), U256::from(64)),
            (U256::from(1 << 20), U256::from(4096)),
            (U256::from(1 << 30), U256::from(1)),
            (U256::ZERO, U256::from(1 << 30)),
            (max, U256::from(1)),
            (U256::ZERO, max),
        ] {
            let mut input = [offset, len].map(B256::from).concat();
            input.extend(1..=255);
            let request = store_request::<FEN>(caller, target, 0, 0, 1).with_input(input);
            let tx = TypesFor::<FEN>::tx_from_request(request).unwrap();
            let mut run = |config: &ExecutionConfig<_>| {
                let precompiles = factory.precompiles(&env, evm.ext());
                evm.set_execution_config(
                    config.clone(),
                    spec,
                    factory.tx_registry(spec),
                    precompiles,
                );
                evm.transact(&tx).unwrap().discard().with_ext(())
            };
            let expected = run(&default);
            // The second run finds the hash that the first one cached.
            for _ in 0..2 {
                assert_eq!(run(&ours), expected, "{offset} {len}");
            }
            stops.push(expected.stop);
        }
        assert!(stops.contains(&InstrStop::Return));
        assert!(stops.iter().any(|stop| *stop != InstrStop::Return));
    }

    #[test]
    fn hashes_like_every_network() {
        assert_hashes_like_network::<EthEvmNetwork>(Default::default());
        assert_hashes_like_network::<TempoEvmNetwork>(Default::default());
        #[cfg(feature = "optimism")]
        assert_hashes_like_network::<crate::evm::OpEvmNetwork>(Default::default());
        #[cfg(feature = "base")]
        assert_hashes_like_network::<crate::evm::BaseEvmNetwork>(Default::default());
        #[cfg(feature = "monad")]
        for spec in monad_evm2::MonadHardfork::ALL {
            assert_hashes_like_network::<crate::evm::MonadEvmNetwork>(spec);
        }
    }
}
