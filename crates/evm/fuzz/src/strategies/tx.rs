use super::{
    DictionaryRead, EvmFuzzState, FuzzState, fuzz_calldata, fuzz_calldata_from_state,
    fuzz_msg_value, fuzz_param, fuzz_param_from_state,
};
use crate::{
    BasicTxDetails, CallDetails, FuzzFixtures, GasStarvation,
    invariant::{FuzzRunIdentifiedContracts, SenderFilters},
};
use alloy_dyn_abi::DynSolType;
use alloy_json_abi::Function;
use alloy_primitives::{Address, U256, keccak256};
use eyre::{Result, eyre};
use foundry_config::InvariantConfig;
use proptest::{prelude::*, test_runner::TestRunner};
use std::{cell::RefCell, rc::Rc};

#[derive(Default)]
struct PlannedCalls {
    generation: u64,
    calls: Vec<BoxedStrategy<CallDetails>>,
}

/// Concrete generator for stateless and invariant transactions.
#[derive(Clone)]
pub struct TxGenerator {
    strategy: BoxedStrategy<BasicTxDetails>,
}

impl TxGenerator {
    /// Wraps a prebuilt strategy, primarily for deterministic tests.
    pub const fn from_strategy(strategy: BoxedStrategy<BasicTxDetails>) -> Self {
        Self { strategy }
    }
    /// Creates a fixed-target, fixed-sender stateless generator.
    pub fn stateless(
        state: EvmFuzzState,
        fixtures: FuzzFixtures,
        target: Address,
        sender: Address,
        function: Function,
        dictionary_weight: u32,
        payable_value_weight: u32,
    ) -> Self {
        let call = Self::call_strategy(
            &state,
            &fixtures,
            target,
            function,
            dictionary_weight,
            payable_value_weight,
        );
        Self {
            strategy: call
                .prop_map(move |call_details| BasicTxDetails {
                    warp: None,
                    roll: None,
                    sender,
                    call_details,
                })
                .boxed(),
        }
    }

    /// Creates a lazy invariant generator whose target list follows deployed contracts.
    pub fn invariant(
        state: FuzzState,
        senders: SenderFilters,
        contracts: FuzzRunIdentifiedContracts,
        config: InvariantConfig,
        fixtures: FuzzFixtures,
    ) -> Self {
        let dictionary_weight = config.dictionary.dictionary_weight;
        let payable_value_weight = config.corpus.payable_value_weight;
        let planned = Rc::new(RefCell::new(PlannedCalls::default()));
        // The sender and delay strategies do not depend on the selected call: build them once.
        let sender = select_sender(&state, senders, dictionary_weight);
        let warp =
            optional_bounded(&state, config.max_time_delay.map(u64::from), dictionary_weight);
        let roll =
            optional_bounded(&state, config.max_block_delay.map(u64::from), dictionary_weight);
        let gas_price = optional_bounded(&state, config.max_gas_price, dictionary_weight);
        let gas_starvation = gas_starvation(config.gas_starvation_weight);
        let strategy = any::<prop::sample::Selector>()
            .prop_flat_map(move |selector| {
                let call = {
                    let generation = contracts.fuzzed_functions_generation();
                    let mut planned = planned.borrow_mut();
                    if planned.generation != generation || planned.calls.is_empty() {
                        planned.calls = contracts
                            .fuzzed_functions()
                            .iter()
                            .map(|(target, function)| {
                                Self::call_strategy(
                                    &state,
                                    &fixtures,
                                    *target,
                                    function.clone(),
                                    dictionary_weight,
                                    payable_value_weight,
                                )
                            })
                            .collect();
                        planned.generation = generation;
                    }
                    selector.select(planned.calls.iter()).clone()
                };
                (
                    warp.clone(),
                    roll.clone(),
                    sender.clone(),
                    gas_price.clone(),
                    gas_starvation.clone(),
                    call,
                )
            })
            // A zero delay is no delay, while a zero gas price is a price the call reads.
            .prop_map(move |(warp, roll, sender, gas_price, gas_starvation, call_details)| {
                BasicTxDetails {
                    warp: warp.filter(|warp| !warp.is_zero()),
                    roll: roll.filter(|roll| !roll.is_zero()),
                    sender,
                    call_details: CallDetails {
                        gas_price: gas_price.map(|p| p.to()),
                        gas_starvation,
                        ..call_details
                    },
                }
            })
            .boxed();
        Self { strategy }
    }

    /// Draws the next transaction from this generator.
    pub fn next_tx(&self, runner: &mut TestRunner) -> Result<BasicTxDetails> {
        Ok(self.strategy.new_tree(runner).map_err(|_| eyre!("Could not generate case"))?.current())
    }

    /// Generates calldata and payable value for one contract call.
    pub(crate) fn call_strategy<S: DictionaryRead>(
        state: &S,
        fixtures: &FuzzFixtures,
        target: Address,
        function: Function,
        dictionary_weight: u32,
        payable_value_weight: u32,
    ) -> BoxedStrategy<CallDetails> {
        let payable = function.state_mutability == alloy_json_abi::StateMutability::Payable;
        let dictionary_weight = dictionary_weight.min(100);
        let calldata = prop_oneof![
            100 - dictionary_weight => fuzz_calldata(function.clone(), fixtures),
            dictionary_weight => fuzz_calldata_from_state(function, state, fixtures),
        ];
        let value =
            if payable { fuzz_msg_value(payable_value_weight).boxed() } else { Just(None).boxed() };
        (calldata, value)
            .prop_map(move |(calldata, value)| CallDetails {
                target,
                calldata,
                value,
                gas_price: None,
                gas_starvation: None,
            })
            .boxed()
    }
}

/// Generates a block delay or gas price of at most `max` like a fuzzed `uint256` argument, so
/// dictionary constants such as `1 days` and zero values are drawn regularly. `None` when `max` is
/// unset or zero.
fn optional_bounded(
    state: &FuzzState,
    max: Option<u64>,
    dictionary_weight: u32,
) -> BoxedStrategy<Option<U256>> {
    let Some(max) = max.filter(|max| *max > 0) else { return Just(None).boxed() };
    let modulus = U256::from(max) + U256::ONE;
    let dictionary_weight = dictionary_weight.min(100);
    prop_oneof![
        100 - dictionary_weight => fuzz_param(&DynSolType::Uint(256)),
        dictionary_weight => fuzz_param_from_state(&DynSolType::Uint(256), state),
    ]
    .prop_map(move |value| Some(value.as_uint().unwrap().0 % modulus))
    .boxed()
}

/// Generates a gas starvation for `weight` percent of the calls. Its numbers are random, and the
/// execution reduces them to a call and a gas limit.
fn gas_starvation(weight: u32) -> BoxedStrategy<Option<GasStarvation>> {
    let weight = weight.min(100);
    if weight == 0 {
        return Just(None).boxed();
    }
    prop_oneof![
        100 - weight => Just(None),
        weight => any::<(u32, u64)>()
            .prop_map(|(call, gas)| Some(GasStarvation { call, gas, random: true })),
    ]
    .boxed()
}

fn select_sender(
    state: &FuzzState,
    senders: SenderFilters,
    dictionary_weight: u32,
) -> BoxedStrategy<Address> {
    if senders.targeted.is_empty() {
        let dictionary_weight = dictionary_weight.min(100);
        prop_oneof![
            100 - dictionary_weight => fuzz_param(&DynSolType::Address),
            dictionary_weight => fuzz_param_from_state(&DynSolType::Address, state),
        ]
        .prop_map(move |value| {
            let mut sender = value.as_address().unwrap();
            // Derive replacements from the excluded sender so a seed reproduces the campaign.
            while senders.excluded.contains(&sender) {
                sender = Address::from_word(keccak256(sender));
            }
            sender
        })
        .boxed()
    } else {
        any::<prop::sample::Index>().prop_map(move |index| *index.get(&senders.targeted)).boxed()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::invariant::{TargetedContract, TargetedContracts};
    use alloy_json_abi::JsonAbi;
    use evm2::evm::InMemoryDB;
    use foundry_config::FuzzDictionaryConfig;

    #[test]
    fn bounded_values_draw_dictionary_constants_and_zero() {
        let mut state = EvmFuzzState::test();
        state.collect_values([U256::from(86400).into(), U256::MAX.into(), U256::ZERO.into()]);
        let state = state.into_invariant();
        let mut runner = TestRunner::deterministic();
        assert_eq!(
            optional_bounded(&state, Some(0), 100).new_tree(&mut runner).unwrap().current(),
            None
        );

        // The maximum itself is a valid value, and zero stays a drawn value, such as a zero gas
        // price, rather than turning into no value.
        let values = (0..1000)
            .map(|_| {
                optional_bounded(&state, Some(86400), 100).new_tree(&mut runner).unwrap().current()
            })
            .collect::<Vec<_>>();
        assert!(values.contains(&Some(U256::from(86400))));
        assert!(values.contains(&Some(U256::ZERO)));
        assert!(values.iter().all(|value| value.is_some_and(|value| value <= U256::from(86400))));
    }

    #[test]
    fn gas_starvation_follows_weight() {
        let mut runner = TestRunner::deterministic();
        let mut starved = |weight| {
            (0..1000)
                .filter(|_| {
                    gas_starvation(weight).new_tree(&mut runner).unwrap().current().is_some()
                })
                .count()
        };
        assert_eq!(starved(0), 0);
        assert!((50..150).contains(&starved(10)));
        assert_eq!(starved(100), 1000);
        assert_eq!(starved(1000), 1000);
    }

    #[test]
    fn stateless_generator_has_fixed_metadata() {
        let target = Address::with_last_byte(1);
        let sender = Address::with_last_byte(2);
        let function = Function::parse("fuzz(uint256)").unwrap();
        let generator = TxGenerator::stateless(
            EvmFuzzState::test(),
            FuzzFixtures::default(),
            target,
            sender,
            function,
            40,
            10,
        );
        let mut runner = TestRunner::deterministic();
        let tx = generator.next_tx(&mut runner).unwrap();
        assert_eq!(tx.sender, sender);
        assert_eq!(tx.call_details.target, target);
        assert_eq!(tx.warp, None);
        assert_eq!(tx.roll, None);
    }

    #[test]
    fn invariant_generator_refreshes_removed_targets_lazily() {
        let retained = Address::with_last_byte(1);
        let removed = Address::with_last_byte(2);
        let function = Function::parse("fuzz(uint256)").unwrap();
        let mut abi = JsonAbi::new();
        abi.functions.entry(function.name.clone()).or_default().push(function);
        let mut targets = TargetedContracts::new();
        targets.insert(retained, TargetedContract::new("Retained".into(), abi.clone()));
        targets.insert(removed, TargetedContract::new("Removed".into(), abi));
        let identified = FuzzRunIdentifiedContracts::new(targets, false);
        let state =
            EvmFuzzState::new(&[], &InMemoryDB::default(), FuzzDictionaryConfig::default(), None)
                .into_invariant();
        let generator = TxGenerator::invariant(
            state,
            SenderFilters::default(),
            identified.clone(),
            InvariantConfig::default(),
            FuzzFixtures::default(),
        );
        let mut runner = TestRunner::deterministic();

        // Populate the lazy cache while both calls are available, then invalidate it solely via
        // the public lifecycle API used after invariant runs.
        let _ = generator.next_tx(&mut runner).unwrap();
        identified.clear_created_contracts(vec![removed]);
        for _ in 0..32 {
            assert_eq!(generator.next_tx(&mut runner).unwrap().call_details.target, retained);
        }
    }
}
