use crate::{CallData, HitMap, HitMaps, ends_block};
use alloy_primitives::{B256, U256};
use evm2::{
    EvmTypesHost, Inspector, InspectorConfig,
    interpreter::{Interpreter, Message, MessageResult, op},
};
use foundry_evm_core::utils::opcodes;
use std::ptr::NonNull;

/// Inspector implementation for collecting coverage information.
///
/// Steps only the instructions that decide which basic blocks run, and counts blocks instead of
/// instructions. See [`HitMap`].
#[derive(Clone, Debug)]
pub struct LineCoverageCollector {
    // NOTE: `current_map` is always a valid reference into `maps`.
    // It is accessed only through `get_or_insert_map` which guarantees that it's valid.
    // Both of these fields are unsafe to access directly outside of `*insert_map`.
    current_map: NonNull<HitMap>,
    current_hash: B256,

    maps: HitMaps,
    /// Whether the last `JUMPI` had a zero condition.
    falls_through: bool,
    /// Whether [`Self::stop_before`] already recorded where the running frame stops.
    stopped: bool,
}

// SAFETY: See comments on `current_map`.
unsafe impl Send for LineCoverageCollector {}
unsafe impl Sync for LineCoverageCollector {}

impl Default for LineCoverageCollector {
    fn default() -> Self {
        Self {
            current_map: NonNull::dangling(),
            current_hash: B256::ZERO,
            maps: Default::default(),
            falls_through: false,
            stopped: false,
        }
    }
}

impl<T: EvmTypesHost> Inspector<T> for LineCoverageCollector {
    fn initialize_interp(&mut self, interp: &mut Interpreter<'_, '_, T>) {
        let message = interp.message();
        let call = (!message.kind.is_create())
            .then(|| (CallData::new(interp.input()), !message.value.is_zero()));
        let map = self.get_or_insert_map(interp);
        if let Some((call, with_value)) = call {
            map.call(call, with_value);
        }
    }

    fn inspector_config(&self) -> InspectorConfig {
        InspectorConfig::new().with_steps(opcodes([op::JUMPDEST, op::JUMPI]))
    }

    fn step(&mut self, interp: &mut Interpreter<'_, '_, T>) {
        let pc = interp.pc();
        match interp.opcode() {
            op::JUMPDEST => self.get_or_insert_map(interp).record(pc),
            op::JUMPI => {
                self.falls_through = interp.stack().peek(1) == Some(U256::ZERO);
                if self.falls_through {
                    self.get_or_insert_map(interp).record_entry(pc + 1);
                }
            }
            // The other inspectors of a stack can step more opcodes.
            _ => {}
        }
    }

    fn frame_end(&mut self, interp: &mut Interpreter<'_, '_, T>) {
        let (pc, opcode) = (interp.pc(), interp.opcode());
        let runs_on = if opcode == op::JUMPI { self.falls_through } else { !ends_block(opcode) };
        let stopped = std::mem::take(&mut self.stopped);
        let map = self.get_or_insert_map(interp);
        map.record_entry(0);
        // The instruction failed, or a message it made stopped the frame.
        if runs_on && !stopped {
            map.stop_before(map.next_pc(pc, opcode));
        }
    }

    fn create_end(
        &mut self,
        _interp: &mut Interpreter<'_, '_, T>,
        message: &Message<T>,
        result: &mut MessageResult<T>,
    ) {
        if result.stop.is_success()
            && let Some(map) = self.maps.get_mut(&message.code.hash_slow())
        {
            map.creation();
        }
    }
}

impl LineCoverageCollector {
    /// Records that a hook stopped the running frame before the instruction it is at.
    ///
    /// [`Inspector::frame_end`] cannot tell that the instruction did not run. Without this call it
    /// counts the instruction.
    pub fn stop_before<T: EvmTypesHost>(&mut self, interp: &Interpreter<'_, '_, T>) {
        self.stopped = true;
        self.get_or_insert_map(interp).stop_before(interp.pc());
    }

    /// Finish collecting coverage information and return the [`HitMaps`].
    pub fn finish(mut self) -> HitMaps {
        self.maps.values_mut().for_each(HitMap::flush);
        self.maps
    }

    /// Gets the hit map for the current contract, or inserts a new one if it doesn't exist.
    ///
    /// The map is stored in `current_map` and returned as a mutable reference.
    /// See comments on `current_map` for more details.
    #[inline]
    fn get_or_insert_map<T: EvmTypesHost>(
        &mut self,
        interp: &Interpreter<'_, '_, T>,
    ) -> &mut HitMap {
        let hash = interp.original_bytecode_hash();
        if self.current_hash != hash {
            self.insert_map(hash, interp);
        }
        // SAFETY: See comments on `current_map`.
        unsafe { self.current_map.as_mut() }
    }

    #[cold]
    #[inline(never)]
    fn insert_map<T: EvmTypesHost>(&mut self, hash: B256, interp: &Interpreter<'_, '_, T>) {
        self.current_hash = hash;
        // Converts the mutable reference to a `NonNull` pointer.
        self.current_map =
            self.maps.entry(hash).or_insert_with(|| HitMap::new(interp.original_bytecode())).into();
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use alloy_network::TransactionBuilder;
    use alloy_primitives::{Address, Bytes, keccak256};
    use evm2::{
        bytecode::Bytecode,
        evm::{AccountInfo, InMemoryDB},
    };
    use foundry_evm_core::evm::{
        EthEvmNetwork, EvmEnv, EvmFactoryFor, FoundryEvmFactory, FoundryEvmNetwork,
        FoundryTxConversion, SpecFor, TransactionRequestFor, TypesFor,
    };
    use std::collections::BTreeMap;

    pub(crate) const TARGET: Address = Address::with_last_byte(0xC0);

    /// `if (calldataload(0) == 1) { jump(10) }; stop`, with a `JUMPDEST; STOP` at pc 10.
    pub(crate) const BRANCH: &[u8] =
        &[0x60, 0x00, 0x35, 0x60, 0x01, 0x14, 0x60, 0x0a, 0x57, 0x00, 0x5b, 0x00];

    /// Calls `TARGET` running `code` with `input` on `FEN`'s default spec, returning the
    /// transaction status and the inspector.
    pub(crate) fn inspect<FEN: FoundryEvmNetwork, I: Inspector<TypesFor<FEN>> + 'static>(
        code: &[u8],
        input: U256,
        inspector: I,
    ) -> (bool, I)
    where
        TransactionRequestFor<FEN>: Default,
    {
        inspect_with_gas::<FEN, I>(code, input.to_be_bytes::<32>(), 1_000_000, inspector)
    }

    fn inspect_with_gas<FEN: FoundryEvmNetwork, I: Inspector<TypesFor<FEN>> + 'static>(
        code: &[u8],
        input: impl Into<Bytes>,
        gas_limit: u64,
        inspector: I,
    ) -> (bool, I)
    where
        TransactionRequestFor<FEN>: Default,
    {
        let caller = Address::with_last_byte(0xCA);
        let chain_id = 31337;
        let mut db = InMemoryDB::default();
        db.insert_account_info(&caller, AccountInfo::default().with_balance(U256::from(1e18)));
        db.insert_account_info(
            &TARGET,
            AccountInfo::default().with_code(Bytecode::new_legacy(Bytes::copy_from_slice(code))),
        );
        let factory = EvmFactoryFor::<FEN>::default();
        let spec = SpecFor::<FEN>::default();
        let env = EvmEnv::new(spec, factory.version(spec, chain_id), Default::default());
        let mut evm = factory.create_evm(db, env);
        evm.set_inspector(inspector);
        let request = TransactionRequestFor::<FEN>::default()
            .with_from(caller)
            .with_to(TARGET)
            .with_input(input)
            .with_nonce(0)
            .with_chain_id(chain_id)
            .with_gas_limit(gas_limit)
            .with_max_fee_per_gas(0)
            .with_max_priority_fee_per_gas(0);
        let tx = TypesFor::<FEN>::tx_from_request(request).unwrap();
        let status = evm.transact(&tx).unwrap().commit().status;
        (status, *evm.clear_inspector_as::<I>().unwrap())
    }

    fn line_coverage_suite<FEN: FoundryEvmNetwork>()
    where
        TransactionRequestFor<FEN>: Default,
    {
        for (input, pcs) in [(1, &[0, 2, 3, 5, 6, 8, 10, 11][..]), (2, &[0, 2, 3, 5, 6, 8, 9][..])]
        {
            let (status, collector) =
                inspect::<FEN, _>(BRANCH, U256::from(input), LineCoverageCollector::default());
            assert!(status);
            let maps = collector.finish();
            let map = &maps[&keccak256(BRANCH)];
            let hits = map.instruction_hits().iter().collect::<Vec<_>>();
            assert_eq!(hits, pcs.iter().map(|&pc| (pc, 1)).collect::<Vec<_>>());
            // The small inputs are left-padded, so their selector is zero.
            assert_eq!(map.selector_calls[&[0; 4]].without_value, 1);
            assert_eq!(map.creations, 0);
        }

        // A successful `create(0, 0, 1)` of the init code `STOP` counts one creation.
        let (status, collector) = inspect::<FEN, _>(
            &[0x60, 0x01, 0x60, 0x00, 0x60, 0x00, 0xf0, 0x00],
            U256::ZERO,
            LineCoverageCollector::default(),
        );
        assert!(status);
        assert_eq!(collector.finish()[&keccak256([0x00])].creations, 1);
    }

    #[test]
    fn line_coverage() {
        line_coverage_suite::<foundry_evm_core::evm::EthEvmNetwork>();
        line_coverage_suite::<foundry_evm_core::evm::TempoEvmNetwork>();
        #[cfg(feature = "optimism")]
        line_coverage_suite::<foundry_evm_core::evm::OpEvmNetwork>();
        #[cfg(feature = "base")]
        line_coverage_suite::<foundry_evm_core::evm::BaseEvmNetwork>();
        #[cfg(feature = "monad")]
        line_coverage_suite::<foundry_evm_core::evm::MonadEvmNetwork>();
    }

    /// The hits of each instruction, by code hash and program counter.
    type Hits = BTreeMap<(B256, u32), u32>;

    /// Counts the instructions as they run.
    #[derive(Default)]
    struct StepCounter(Hits);

    impl<T: EvmTypesHost> Inspector<T> for StepCounter {
        fn step(&mut self, interp: &mut Interpreter<'_, '_, T>) {
            let key = (interp.original_bytecode_hash(), interp.pc() as u32);
            *self.0.entry(key).or_default() += 1;
        }
    }

    fn collected_hits(collector: LineCoverageCollector) -> Hits {
        let maps = collector.finish();
        maps.iter()
            .flat_map(|(&hash, map)| {
                let hits = map.instruction_hits();
                hits.iter().map(|(pc, hits)| ((hash, pc), hits)).collect::<Vec<_>>()
            })
            .collect()
    }

    #[test]
    fn block_hits_match_the_instructions_that_run() {
        // Counts down from 3, with a branch whose fall-through is a `JUMPDEST` in the loop.
        let count_down = &[
            op::PUSH1,
            3,
            op::JUMPDEST,
            op::PUSH1,
            1,
            op::SWAP1,
            op::SUB,
            op::DUP1,
            op::PUSH1,
            2,
            op::EQ,
            op::PUSH1,
            14,
            op::JUMPI,
            op::JUMPDEST,
            op::DUP1,
            op::PUSH1,
            2,
            op::JUMPI,
            op::PUSH0,
            op::PUSH0,
            op::REVERT,
        ][..];
        // Calls itself with one byte of input and all but 1/64 of its gas, then creates a contract
        // whose init code fails.
        let mut nested = vec![op::CALLDATASIZE, op::PUSH1, 0, op::JUMPI];
        nested.extend([op::PUSH0, op::PUSH0, op::PUSH1, 1, op::PUSH0, op::PUSH0, op::ADDRESS]);
        nested.extend([op::GAS, op::CALL, op::POP, op::JUMPDEST]);
        nested.extend([op::PUSH1, op::ADD, op::PUSH0, op::MSTORE8]);
        nested.extend([op::PUSH1, 1, op::PUSH0, op::PUSH0, op::CREATE, op::POP, op::MSIZE]);
        nested[2] = nested.iter().position(|&opcode| opcode == op::JUMPDEST).unwrap() as u8;
        // Calls itself with one byte of input, which jumps to the `JUMPDEST` that is the immediate
        // of the failing `DUPN` the outer frame then runs into.
        let mut immediate = vec![op::CALLDATASIZE, op::PUSH1, 0, op::JUMPI];
        immediate.extend([op::PUSH0, op::PUSH0, op::PUSH1, 1, op::PUSH0, op::PUSH0, op::ADDRESS]);
        immediate.extend([op::GAS, op::CALL, op::POP, op::DUPN, op::JUMPDEST]);
        immediate.extend([op::PUSH0, op::PUSH0, op::RETURN]);
        immediate[2] = immediate.iter().position(|&opcode| opcode == op::JUMPDEST).unwrap() as u8;

        let mut stops = 0;
        for code in [
            BRANCH,
            count_down,
            &nested,
            &immediate,
            // Falls through to the implicit `STOP`.
            &[op::PUSH0, op::PUSH0, op::JUMPI],
            // The push data continues past the end of the code.
            &[op::PUSH0, op::PUSH3, 1],
            // The branches fail.
            &[op::PUSH1, 1, op::PUSH0, op::JUMPI, op::STOP],
            &[op::PUSH0, op::JUMPI, op::STOP],
            &[op::PUSH1, 3, op::JUMP, op::STOP],
            // `ADD` and an unknown opcode fail inside a block.
            &[op::JUMPDEST, op::PUSH0, op::ADD, op::PUSH0, op::STOP],
            &[op::JUMPDEST, op::PUSH0, 0x0c, op::PUSH0, op::STOP],
            &[op::PUSH0, op::INVALID, op::PUSH0],
        ] {
            // Stops at every instruction that the program can run out of gas at.
            for gas in (0..200).chain([1_000, 40_000, 200_000]) {
                let run = |inspector| {
                    inspect_with_gas::<EthEvmNetwork, _>(code, [], 21_000 + gas, inspector).1
                };
                let (Some(counter), collector) =
                    run((Some(StepCounter::default()), LineCoverageCollector::default()))
                else {
                    unreachable!()
                };
                assert_eq!(collected_hits(collector), counter.0, "{code:02x?} with {gas} gas");
                // Without the steps of another inspector.
                let (_, collector) = run((None, LineCoverageCollector::default()));
                assert_eq!(collected_hits(collector), counter.0, "{code:02x?} with {gas} gas");
                stops += counter.0.len();
            }
        }
        assert!(stops > 10_000);
    }

    #[test]
    fn merged_block_hits_keep_the_stops() {
        let code = &[op::JUMPDEST, op::PUSH0, op::PUSH0, op::PUSH0, op::STOP][..];
        let mut maps = HitMaps::default();
        for gas in [2, 4, 100] {
            let collector = LineCoverageCollector::default();
            let (_, collector) =
                inspect_with_gas::<EthEvmNetwork, _>(code, [], 21_000 + gas, collector);
            maps.merge(collector.finish());
        }
        // The frame that runs out of gas at an instruction counts it.
        let hits = maps[&keccak256(code)].instruction_hits().iter().collect::<Vec<_>>();
        assert_eq!(hits, [(0, 3), (1, 3), (2, 2), (3, 1), (4, 1)]);
    }
}
