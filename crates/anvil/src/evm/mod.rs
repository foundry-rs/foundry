use alloy_primitives::Address;
use std::fmt::Debug;

pub use crate::eth::backend::evm::{DynPrecompile, PrecompileInput, PrecompileOutput};
pub use evm2::{
    interpreter::GasTracker,
    precompiles::{PrecompileError, PrecompileId, PrecompileResult},
};

/// Object-safe trait that enables injecting extra precompiles when using
/// `anvil` as a library.
///
/// The precompiles run on every network family: they receive the call input and charge gas
/// through evm2's [`GasTracker`].
pub trait PrecompileFactory: Send + Sync + Unpin + Debug {
    /// Returns a set of precompiles to extend the EVM with.
    fn precompiles(&self) -> Vec<(Address, PrecompileId, DynPrecompile)>;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::eth::backend::{
        db::{CacheDB, EmptyDb},
        env::{CfgEnv, EvmEnv},
        evm::{EthEvmNetwork, EvmOptions, TxPayload, build_evm, evm_tx},
    };
    use alloy_consensus::{SignableTransaction, TxLegacy};
    use alloy_primitives::{Bytes, Signature, TxKind};
    use foundry_evm_hardforks::{EthereumHardfork, FoundryHardfork};
    use foundry_primitives::FoundryTxEnvelope;
    use std::sync::Arc;

    // A precompile activated in the `Prague` spec (BLS12-381 G2 map).
    const ETH_PRAGUE_PRECOMPILE: Address = Address::with_last_byte(0x11);

    // A custom precompile address and payload for testing.
    const PRECOMPILE_ADDR: Address = Address::with_last_byte(0x71);
    const PAYLOAD: &[u8] = &[0xde, 0xad, 0xbe, 0xef];

    #[derive(Debug)]
    struct CustomPrecompileFactory;

    impl PrecompileFactory for CustomPrecompileFactory {
        fn precompiles(&self) -> Vec<(Address, PrecompileId, DynPrecompile)> {
            vec![(
                PRECOMPILE_ADDR,
                PrecompileId::custom("echo"),
                Arc::new(|input: PrecompileInput<'_>, gas: &mut GasTracker| {
                    gas.spend(10)?;
                    Ok(PrecompileOutput::new(Bytes::copy_from_slice(input.data)))
                }),
            )]
        }
    }

    fn call(hardfork: EthereumHardfork, factory: Option<Arc<dyn PrecompileFactory>>) -> Bytes {
        let db = CacheDB::new(EmptyDb);
        let mut env = EvmEnv::new(
            CfgEnv { spec: FoundryHardfork::Ethereum(hardfork).into(), ..Default::default() },
            Default::default(),
        );
        env.cfg_env.disable_base_fee = true;
        let opts = EvmOptions {
            hardfork: FoundryHardfork::Ethereum(hardfork),
            precompile_factory: factory,
            ..Default::default()
        };
        let mut evm = build_evm::<EthEvmNetwork>(&db, &env, &opts).unwrap();
        assert!(
            evm2::evm::precompile::PrecompileProvider::contains(
                evm.precompiles(),
                &ETH_PRAGUE_PRECOMPILE
            ) == (hardfork >= EthereumHardfork::Prague)
        );
        let tx = TxLegacy {
            gas_limit: 100_000,
            to: TxKind::Call(PRECOMPILE_ADDR),
            input: PAYLOAD.into(),
            ..Default::default()
        };
        let tx = FoundryTxEnvelope::Legacy(tx.into_signed(Signature::test_signature()));
        let tx = evm_tx::<EthEvmNetwork>(&tx, Address::ZERO, TxPayload::Simulated, None).unwrap();
        let result = evm.transact(&tx).unwrap().discard();
        assert!(result.status);
        result.output
    }

    #[test]
    fn build_eth_evm_with_extra_precompiles_osaka_spec() {
        let output = call(EthereumHardfork::Osaka, Some(Arc::new(CustomPrecompileFactory)));
        assert_eq!(output, Bytes::from_static(PAYLOAD));
    }

    #[test]
    fn build_eth_evm_with_extra_precompiles_prague_spec() {
        let output = call(EthereumHardfork::Prague, Some(Arc::new(CustomPrecompileFactory)));
        assert_eq!(output, Bytes::from_static(PAYLOAD));
    }

    #[test]
    fn build_eth_evm_with_extra_precompiles_london_spec() {
        let output = call(EthereumHardfork::London, Some(Arc::new(CustomPrecompileFactory)));
        assert_eq!(output, Bytes::from_static(PAYLOAD));
    }

    #[test]
    fn build_eth_evm_without_extra_precompiles() {
        let output = call(EthereumHardfork::Osaka, None);
        assert!(output.is_empty());
    }

    #[test]
    fn celo_transfer_rejects_static_context_in_anvil() {
        use alloy_primitives::U256;
        use alloy_sol_types::SolValue;
        use evm2::{
            BaseEvmTypes,
            interpreter::{Host, InstrStop, Message, MessageKind},
        };
        use foundry_evm_networks::celo::transfer::CELO_TRANSFER_ADDRESS;

        let from = Address::with_last_byte(0xa1);
        let to = Address::with_last_byte(0xb2);
        let mut db = CacheDB::new(EmptyDb);
        db.insert_account_info(
            from,
            evm2::evm::AccountInfo::default().with_balance(U256::from(10)),
        );
        let mut env = EvmEnv::new(
            CfgEnv {
                chain_id: 42220,
                spec: FoundryHardfork::Ethereum(EthereumHardfork::Osaka).into(),
                ..Default::default()
            },
            Default::default(),
        );
        env.cfg_env.disable_base_fee = true;
        let opts = EvmOptions {
            hardfork: FoundryHardfork::Ethereum(EthereumHardfork::Osaka),
            celo_transfer: true,
            ..Default::default()
        };
        let mut evm = build_evm::<EthEvmNetwork>(&db, &env, &opts).unwrap();

        for (kind, caller_is_static) in
            [(MessageKind::StaticCall, false), (MessageKind::Call, true)]
        {
            let mut message = Message::<BaseEvmTypes> {
                kind,
                caller_is_static,
                destination: CELO_TRANSFER_ADDRESS,
                call_target: CELO_TRANSFER_ADDRESS,
                code_address: CELO_TRANSFER_ADDRESS,
                gas_limit: 9000,
                input: Bytes::from((from, to, U256::from(4u64)).abi_encode()).into(),
                ..Default::default()
            };
            assert_eq!(
                Host::execute_message(&mut evm, &mut message).unwrap().stop,
                InstrStop::PrecompileError
            );
            assert_eq!(evm.state_mut().account(&from).unwrap().balance(), U256::from(10));
            assert_eq!(evm.state_mut().account(&to).unwrap().balance(), U256::ZERO);
        }

        // Non-static call succeeds as expected.
        let mut message = Message::<BaseEvmTypes> {
            destination: CELO_TRANSFER_ADDRESS,
            call_target: CELO_TRANSFER_ADDRESS,
            code_address: CELO_TRANSFER_ADDRESS,
            gas_limit: 9000,
            input: Bytes::from((from, to, U256::from(4u64)).abi_encode()).into(),
            ..Default::default()
        };
        assert_eq!(Host::execute_message(&mut evm, &mut message).unwrap().stop, InstrStop::Return);
        assert_eq!(evm.state_mut().account(&from).unwrap().balance(), U256::from(6));
        assert_eq!(evm.state_mut().account(&to).unwrap().balance(), U256::from(4));
    }
}
