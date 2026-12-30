//! Skips invariant checks that would repeat an earlier check of the same run.
//!
//! A check is a call whose changes are discarded, so running it again gives the same result unless
//! something it depended on changed. [`PassedChecks`] keeps everything the last check of each
//! invariant loaded, and compares it with the current state, whichever way that state came about.
//! What a check depends on besides its loads either matches ([`Inputs`]) or rules out skipping.

use super::call_invariant_function;
use crate::{
    executors::{Executor, RawCallResult, same_execution_config},
    inspectors::LogCollector,
};
use alloy_primitives::{Bytes, map::HashMap};
use evm2::evm::{AccountInfo, PendingState};
use foundry_evm_core::{
    backend::LocalForkId,
    evm::{BlockEnvFor, EvmEnvFor, FoundryEvmNetwork},
};
use foundry_evm_fuzz::invariant::InvariantContract;

/// The invariants of a run that held when they were last checked.
#[derive(Debug)]
pub(super) struct PassedChecks<FEN: FoundryEvmNetwork> {
    /// What the checks in `checks` depended on besides their loads. `None` if checks cannot be
    /// skipped.
    inputs: Option<Inputs<FEN>>,
    /// The last check of each invariant, by its index.
    checks: HashMap<usize, PassedCheck>,
}

/// A check that passed.
#[derive(Debug)]
struct PassedCheck {
    /// Every account and storage slot the check loaded, with their values before the check.
    loaded: PendingState,
    output: Bytes,
}

impl<FEN: FoundryEvmNetwork> Default for PassedChecks<FEN> {
    fn default() -> Self {
        Self { inputs: None, checks: HashMap::default() }
    }
}

impl<FEN: FoundryEvmNetwork> PassedChecks<FEN> {
    /// Prepares for checking invariants on `executor`, forgetting the passed checks that depended
    /// on something else that changed than what they loaded.
    pub(super) fn start(&mut self, executor: &Executor<FEN>) {
        let inputs = Inputs::new(executor);
        if !matches!((&self.inputs, &inputs), (Some(last), Some(next)) if last.matches(next)) {
            self.checks.clear();
        }
        self.inputs = inputs;
    }

    /// Returns whether checking the invariant of `contract` at index `invariant` on `executor`,
    /// which [`Self::start`] was called with, would repeat its last check, so it holds.
    ///
    /// Debug builds run the check to confirm it.
    pub(super) fn repeats(
        &self,
        invariant: usize,
        contract: &InvariantContract<'_>,
        executor: &Executor<FEN>,
    ) -> bool {
        let Some(last) = self.checks.get(&invariant) else { return false };
        if !executor.backend().has_original_values(&last.loaded) {
            return false;
        }
        debug_assert!(
            call_invariant_function(
                executor,
                contract.address,
                contract.invariant_calldata(invariant)
            )
            .is_ok_and(|(result, success)| {
                result.execution_cancelled
                    || success
                        && !result.unrepeatable
                        && result.result == last.output
                        && same_loads(&result.state_changeset, &last.loaded)
            }),
            "skipped a check of `{}` that does not repeat the last one",
            contract.invariant_fns[invariant].0.name
        );
        true
    }

    /// Records the `result` of a check of `invariant` that passed.
    pub(super) fn record(&mut self, invariant: usize, result: RawCallResult<FEN>) {
        if self.inputs.is_some() && !result.unrepeatable {
            let check = PassedCheck { loaded: result.state_changeset, output: result.result };
            self.checks.insert(invariant, check);
        } else {
            self.checks.remove(&invariant);
        }
    }
}

/// What a check depends on besides the accounts and storage it loads.
#[derive(Debug)]
struct Inputs<FEN: FoundryEvmNetwork> {
    env: EvmEnvFor<FEN>,
    /// Block that the cheatcodes replace the one of `env` with.
    block: Option<BlockEnvFor<FEN>>,
    fork: Option<LocalForkId>,
    fork_block_number: Option<u64>,
}

impl<FEN: FoundryEvmNetwork> Inputs<FEN> {
    /// Returns the inputs of a check on `executor`, or `None` if it can depend on others or has
    /// effects that skipping it would lose.
    fn new(executor: &Executor<FEN>) -> Option<Self> {
        let env = *executor.evm_env();
        let backend = executor.backend();
        let stack = executor.inspector();
        let cheatcodes = stack.cheatcodes.as_deref()?;
        let repeatable = cheatcodes.is_inert()
            // Fails every later check.
            && !backend.has_state_snapshot_failure()
            // Also calls `failed()`, whose loads are not in the check's result.
            && !executor.legacy_assertions()
            // Prints the logs of every check.
            && !matches!(stack.log_collector.as_deref(), Some(LogCollector::LiveLogs));
        repeatable.then(|| Self {
            env,
            block: cheatcodes.block,
            fork: backend.active_fork_id(),
            fork_block_number: backend.active_fork_block_number(),
        })
    }

    fn matches(&self, other: &Self) -> bool {
        let Self { env, block, fork, fork_block_number } = self;
        same_execution_config::<FEN>(env, &other.env)
            && env.block == other.env.block
            && *block == other.block
            && *fork == other.fork
            && *fork_block_number == other.fork_block_number
    }
}

/// Returns whether two checks loaded the same values and left the same storage, apart from nonces.
/// See [`Backend::has_original_values`](foundry_evm_core::backend::Backend::has_original_values).
///
/// The balances they left can differ: OP credits the caller an operator fee refund, which depends
/// on L1 data that it reads without loading it.
fn same_loads(a: &PendingState, b: &PendingState) -> bool {
    let without_nonce =
        |info: Option<&AccountInfo>| info.map(|info| AccountInfo { nonce: 0, ..info.clone() });
    a.account_changes().count() == b.account_changes().count()
        && a.account_changes().all(|a| {
            b.account_changes_for(&a.address).is_some_and(|b| {
                without_nonce(a.original) == without_nonce(b.original) && a.storage == b.storage
            })
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::executors::{ExecutorBuilder, test_executor};
    use alloy_json_abi::{Function, JsonAbi};
    use alloy_primitives::{Address, B256, U256, hex};
    use alloy_sol_types::SolCall;
    use evm2::{EvmFeatures, bytecode::Bytecode};
    use foundry_cheatcodes::{CheatsConfig, Vm, Vm::AccessListItem};
    use foundry_evm_core::{
        constants::CHEATCODE_ADDRESS,
        evm::{EthEvmNetwork, TempoEvmNetwork},
    };
    use std::sync::Arc;

    #[cfg(any(feature = "monad", feature = "optimism"))]
    use alloy_primitives::address;
    #[cfg(feature = "monad")]
    use foundry_evm_core::evm::MonadEvmNetwork;
    #[cfg(feature = "optimism")]
    use foundry_evm_core::evm::OpEvmNetwork;

    /// The contract with the invariant.
    const TEST: Address = Address::repeat_byte(0x11);
    /// Called by the invariant. Runs [`REVERT_AFTER_LOAD`].
    const CALLED: Address = Address::repeat_byte(0x22);
    /// The invariant loads its balance.
    const FUNDED: Address = Address::repeat_byte(0x33);
    /// Never loaded by the invariant.
    const UNRELATED: Address = Address::repeat_byte(0x44);
    /// Sends the calls between checks. The checks load the nonce of their own sender.
    const SENDER: Address = Address::repeat_byte(0x55);

    /// SLOAD(0), REVERT(0, 0)
    const REVERT_AFTER_LOAD: Bytes = Bytes::from_static(&hex!("5f54505f5ffd"));

    fn new_executor<FEN: FoundryEvmNetwork>() -> Executor<FEN> {
        test_executor(
            ExecutorBuilder::default()
                .inspectors(|stack| stack.cheatcodes(Arc::new(CheatsConfig::default())))
                .gas_limit(1 << 24),
            Default::default(),
        )
    }

    /// Returns an executor with an invariant that loads slot 0 of [`TEST`] and the balance of
    /// [`FUNDED`], calls [`CALLED`], and makes the cheatcode call `cheatcode`.
    fn executor_with_invariant(cheatcode: &[u8]) -> Executor<EthEvmNetwork> {
        // SLOAD(0), BALANCE(FUNDED)
        let mut code = [&hex!("5f545073")[..], FUNDED.as_slice(), &hex!("3150")].concat();
        // CALL(GAS, CALLED, 0, 0, 0, 0, 0)
        code.extend([&hex!("5f5f5f5f5f73")[..], CALLED.as_slice(), &hex!("5af150")].concat());
        // CODECOPY(0, offset, len), CALL(GAS, CHEATCODE_ADDRESS, 0, 0, len, 0, 0), STOP
        let len = (cheatcode.len() as u16).to_be_bytes();
        let offset = (code.len() as u16 + 40).to_be_bytes();
        code.extend([&hex!("61")[..], &len, &hex!("61"), &offset, &hex!("5f39")].concat());
        code.extend([&hex!("5f5f61")[..], &len, &hex!("5f5f73")].concat());
        code.extend([CHEATCODE_ADDRESS.as_slice(), &hex!("5af15000")].concat());
        assert_eq!(code.len(), usize::from(u16::from_be_bytes(offset)));
        code.extend(cheatcode);

        executor_with_code(&code)
    }

    /// Returns an executor with an invariant that runs `code`.
    fn executor_with_code(code: &[u8]) -> Executor<EthEvmNetwork> {
        let mut executor = new_executor();
        executor.set_code(TEST, Bytecode::new_raw(code.to_vec().into())).unwrap();
        executor.set_code(CALLED, Bytecode::new_raw(REVERT_AFTER_LOAD)).unwrap();
        executor
    }

    /// Checks the invariant like a campaign does and returns whether the check was skipped.
    fn check<FEN: FoundryEvmNetwork>(
        passed: &mut PassedChecks<FEN>,
        executor: &Executor<FEN>,
    ) -> bool {
        let invariant = Function::parse("invariant_ok()").unwrap();
        let abi = JsonAbi::new();
        let contract =
            InvariantContract::new(TEST, "Test", vec![(&invariant, false)], 0, false, &abi);
        passed.start(executor);
        if passed.repeats(0, &contract, executor) {
            return true;
        }
        let (result, success) =
            call_invariant_function(executor, TEST, contract.invariant_calldata(0)).unwrap();
        if success {
            passed.record(0, result);
        }
        false
    }

    fn cheat(executor: &mut Executor<EthEvmNetwork>, call: impl SolCall) -> Bytes {
        let calldata = call.abi_encode().into();
        let result =
            executor.transact_raw(SENDER, CHEATCODE_ADDRESS, calldata, U256::ZERO).unwrap();
        assert!(!result.reverted, "{}", hex::encode(&result.result));
        result.result
    }

    fn store(target: Address, value: u64) -> Vm::storeCall {
        Vm::storeCall { target, slot: B256::ZERO, value: U256::from(value).into() }
    }

    /// Asserts that a check of an invariant that calls no cheatcode is skipped after `change`, or
    /// not.
    #[track_caller]
    fn assert_skipped(skipped: bool, change: impl FnOnce(&mut Executor<EthEvmNetwork>)) {
        let mut executor = executor_with_invariant(&[]);
        cheat(&mut executor, store(UNRELATED, 1));
        let mut passed = PassedChecks::default();
        assert!(!check(&mut passed, &executor));
        assert!(check(&mut passed, &executor));
        change(&mut executor);
        assert_eq!(check(&mut passed, &executor), skipped);
    }

    #[test]
    fn skips_checks_that_load_the_same_values() {
        assert_skipped(true, |executor| {
            cheat(executor, store(UNRELATED, 2));
        });
        assert_skipped(true, |executor| {
            cheat(executor, store(TEST, 2));
            cheat(executor, store(TEST, 0));
        });
        assert_skipped(false, |executor| {
            cheat(executor, store(TEST, 2));
        });
        // The frame that loaded this slot reverted.
        assert_skipped(false, |executor| {
            cheat(executor, store(CALLED, 2));
        });
        assert_skipped(false, |executor| {
            cheat(executor, Vm::dealCall { account: FUNDED, newBalance: U256::ONE });
        });
        assert_skipped(false, |executor| {
            let code = Bytes::from_static(&hex!("5f5ffd"));
            cheat(executor, Vm::etchCall { target: CALLED, newRuntimeBytecode: code });
        });
    }

    #[test]
    fn ignores_ordinary_nonces() {
        let mut executor = executor_with_invariant(&[]);
        let mut passed = PassedChecks::default();
        let mut check_with_nonce = |nonce| {
            executor.set_nonce(FUNDED, nonce).unwrap();
            check(&mut passed, &executor)
        };
        assert!(!check_with_nonce(0));
        // No longer an empty account.
        assert!(!check_with_nonce(1));
        assert!(check_with_nonce(2));
        // An isolated call from the account would fail.
        assert!(!check_with_nonce(u64::MAX));
    }

    #[test]
    fn runs_checks_that_create_contracts() {
        // CREATE(0, 0, 0)
        let executor = executor_with_code(&hex!("5f5f5ff000"));
        let mut passed = PassedChecks::default();
        assert!(!check(&mut passed, &executor));
        assert!(!check(&mut passed, &executor));
    }

    #[test]
    fn compares_values_loaded_by_isolated_calls() {
        // CALL(GAS, CALLED, 0, 0, 0, 0, 0)
        let code = [&hex!("5f5f5f5f5f73")[..], CALLED.as_slice(), &hex!("5af100")].concat();
        let mut executor = executor_with_code(&code);
        executor.inspector_mut().enable_isolation(true);
        // SLOAD(0)
        executor.set_code(CALLED, Bytecode::new_raw(Bytes::from_static(&hex!("5f5400")))).unwrap();

        // The transaction of the isolated call is rejected, since its sender `TEST` has code.
        let mut passed = PassedChecks::default();
        assert!(!check(&mut passed, &executor));
        assert!(!check(&mut passed, &executor));

        executor.evm_env_mut().set_feature(EvmFeatures::EIP3607, false);
        assert!(!check(&mut passed, &executor));
        assert!(check(&mut passed, &executor));
        cheat(&mut executor, store(CALLED, 1));
        assert!(!check(&mut passed, &executor));
        assert!(check(&mut passed, &executor));

        // The slot a reverted call loaded is missing from the result.
        executor.set_code(CALLED, Bytecode::new_raw(REVERT_AFTER_LOAD)).unwrap();
        assert!(!check(&mut passed, &executor));
        assert!(!check(&mut passed, &executor));
    }

    #[test]
    fn compares_values_restored_by_a_snapshot() {
        let mut executor = executor_with_invariant(&[]);
        let mut passed = PassedChecks::default();
        let snapshot = cheat(&mut executor, Vm::snapshotStateCall {});
        cheat(&mut executor, store(CALLED, 1));
        assert!(!check(&mut passed, &executor));
        cheat(&mut executor, Vm::revertToStateCall { snapshotId: U256::from_be_slice(&snapshot) });
        assert!(!check(&mut passed, &executor));
        assert!(check(&mut passed, &executor));
    }

    /// Asserts that a check of an invariant that calls no cheatcode runs again after `call`.
    #[track_caller]
    fn assert_runs_after(call: impl SolCall) {
        assert_skipped(false, |executor| {
            cheat(executor, call);
        });
    }

    #[test]
    fn runs_checks_that_cheatcodes_affect() {
        // The environment.
        assert_runs_after(Vm::warpCall { newTimestamp: U256::from(100) });
        assert_runs_after(Vm::rollCall { newHeight: U256::from(100) });
        assert_runs_after(Vm::prevrandao_0Call { newPrevrandao: B256::repeat_byte(1) });
        assert_runs_after(Vm::feeCall { newBasefee: U256::from(100) });
        assert_runs_after(Vm::txGasPriceCall { newGasPrice: U256::from(100) });
        assert_runs_after(Vm::chainIdCall { newChainId: U256::from(100) });
        assert_runs_after(Vm::blobhashesCall { hashes: vec![B256::repeat_byte(1)] });
        assert_runs_after(Vm::setEvmVersionCall { evm: "paris".into() });
        assert_runs_after(Vm::setBlockhashCall { blockNumber: U256::ZERO, blockHash: B256::ZERO });
        assert_skipped(false, |executor| executor.evm_env_mut().block.timestamp += U256::ONE);
        assert_skipped(false, |executor| {
            executor.evm_env_mut().set_feature(EvmFeatures::EIP3607, false);
        });

        // The next call.
        assert_runs_after(Vm::startPrank_0Call { msgSender: UNRELATED });
        assert_skipped(true, |executor| {
            cheat(executor, Vm::startPrank_0Call { msgSender: UNRELATED });
            cheat(executor, Vm::stopPrankCall {});
        });
        assert_skipped(false, |executor| {
            let cheatcodes = executor.inspector_mut().cheatcodes.as_mut().unwrap();
            cheatcodes.origin_override = Some(UNRELATED);
        });
        assert_runs_after(Vm::nextCallGasPriceCall { newGasPrice: U256::from(100) });
        assert_runs_after(Vm::startBroadcast_1Call { signer: UNRELATED });
        assert_runs_after(Vm::attachBlobCall { blob: Bytes::from_static(&[1]) });
        assert_runs_after(Vm::signAndAttachDelegation_0Call {
            implementation: UNRELATED,
            privateKey: U256::ONE,
        });
        assert_runs_after(Vm::accessListCall {
            access: vec![AccessListItem { target: UNRELATED, storageKeys: vec![B256::ZERO] }],
        });
        assert_runs_after(Vm::interceptInitcodeCall {});
        assert_runs_after(Vm::expectRevert_0Call {});
        assert_runs_after(Vm::assumeNoRevert_0Call {});
        assert_runs_after(Vm::expectEmit_2Call {});
        assert_runs_after(Vm::expectCreateCall { bytecode: Bytes::new(), deployer: UNRELATED });
        assert_runs_after(Vm::expectCall_0Call { callee: UNRELATED, data: Bytes::new() });
        assert_runs_after(Vm::expectSafeMemoryCall { min: 0, max: 32 });

        // Every later call.
        assert_runs_after(Vm::mockCall_0Call {
            callee: CALLED,
            data: Bytes::new(),
            returnData: Bytes::new(),
        });
        assert_runs_after(Vm::mockFunctionCall {
            callee: CALLED,
            target: UNRELATED,
            data: Bytes::new(),
        });
        assert_runs_after(Vm::setArbitraryStorage_0Call { target: UNRELATED });
        assert_runs_after(Vm::registerSloadHookCall {
            target: UNRELATED,
            callback: Default::default(),
        });
        assert_runs_after(Vm::pauseGasMeteringCall {});
        assert_runs_after(Vm::resetGasMeteringCall {});
    }

    #[test]
    fn repeats_only_checks_with_repeatable_cheatcodes() {
        for (cheatcode, repeatable) in [
            (Vm::assertTrue_0Call { condition: true }.abi_encode(), true),
            (Vm::toString_0Call { value: UNRELATED }.abi_encode(), true),
            (Vm::loadCall { target: UNRELATED, slot: B256::ZERO }.abi_encode(), true),
            (Vm::getBlockTimestampCall {}.abi_encode(), true),
            (Vm::randomUint_0Call {}.abi_encode(), false),
            (Vm::getRecordedLogsCall {}.abi_encode(), false),
            (Vm::warpCall { newTimestamp: U256::from(100) }.abi_encode(), false),
        ] {
            let executor = executor_with_invariant(&cheatcode);
            let mut passed = PassedChecks::default();
            assert!(!check(&mut passed, &executor));
            assert_eq!(check(&mut passed, &executor), repeatable, "{}", hex::encode(&cheatcode));
        }
    }

    #[test]
    fn compares_values_loaded_by_cheatcodes() {
        let cheatcode = Vm::loadCall { target: UNRELATED, slot: B256::ZERO }.abi_encode();
        let mut executor = executor_with_invariant(&cheatcode);
        let mut passed = PassedChecks::default();
        assert!(!check(&mut passed, &executor));
        assert!(check(&mut passed, &executor));
        cheat(&mut executor, store(UNRELATED, 1));
        assert!(!check(&mut passed, &executor));
    }

    #[test]
    fn runs_every_check_that_can_depend_on_more() {
        for change in [
            (|executor| executor.set_legacy_assertions(true)) as fn(&mut Executor<EthEvmNetwork>),
            |executor| executor.backend_mut().set_state_snapshot_failure(true),
            |executor| {
                executor.inspector_mut().log_collector = Some(LogCollector::LiveLogs.into());
            },
            |executor| executor.inspector_mut().cheatcodes = None,
        ] {
            let mut executor = executor_with_invariant(&[]);
            assert!(Inputs::new(&executor).is_some());
            change(&mut executor);
            assert!(Inputs::new(&executor).is_none());
        }
    }

    #[test]
    fn repeats_only_checks_that_read_no_network_state() {
        fn repeats<FEN: FoundryEvmNetwork>(called: Address) -> bool {
            // CALL(GAS, called, 0, 0, 0, 0, 0)
            let code = [&hex!("5f5f5f5f5f73")[..], called.as_slice(), &hex!("5af100")].concat();
            let mut executor = new_executor::<FEN>();
            executor.set_code(TEST, Bytecode::new_raw(code.into())).unwrap();
            executor.set_code(CALLED, Bytecode::new_raw(REVERT_AFTER_LOAD)).unwrap();
            let mut passed = PassedChecks::default();
            assert!(!check(&mut passed, &executor));
            check(&mut passed, &executor)
        }

        assert!(repeats::<TempoEvmNetwork>(CALLED));
        #[cfg(feature = "monad")]
        {
            assert!(repeats::<MonadEvmNetwork>(CALLED));
            // The reserve balance precompile.
            let precompile = address!("0x0000000000000000000000000000000000001001");
            assert!(!repeats::<MonadEvmNetwork>(precompile));
        }
    }

    #[test]
    #[cfg(feature = "optimism")]
    fn ignores_balances_left_by_fees() {
        // The predeploy with the operator fee scalar, which OP reads without loading it.
        const L1_BLOCK: Address = address!("0x4200000000000000000000000000000000000015");

        let mut executor = new_executor::<OpEvmNetwork>();
        executor.set_code(TEST, Bytecode::new_raw(Bytes::from_static(&hex!("00")))).unwrap();
        let mut passed = PassedChecks::default();
        for (scalar, skipped) in [(1, false), (2, true)] {
            let slot = U256::from(scalar) << 64;
            executor.set_storage_slot(L1_BLOCK, U256::from(8), slot).unwrap();
            assert_eq!(check(&mut passed, &executor), skipped);
        }
    }
}
