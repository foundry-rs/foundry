//! Foundry's symbolic EVM executor.

#![warn(unused_crate_dependencies)]

use alloy_dyn_abi::{DynSolType, DynSolValue, JsonAbiExt, Specifier};
use alloy_json_abi::{Function, JsonAbi, StateMutability};
use alloy_network::TransactionBuilder;
use alloy_primitives::{
    Address, B256, Bytes, I256, Keccak256, U256, U512, address, hex, keccak256,
    map::{HashMap, HashSet, IndexMap, IndexSet},
};
use alloy_signer::SignerSync;
use alloy_signer_local::{
    PrivateKeySigner,
    coins_bip39::{English, Wordlist},
};
use alloy_sol_types::{SolCall, SolInterface};
use base64::prelude::*;
use evm2::{
    EvmFeatures, SpecId, Version,
    bytecode::{Bytecode, JumpTable},
    constants::{CALL_DEPTH_LIMIT, EIP7702_BYTECODE_LEN},
    interpreter::{GasTracker, op as opcode},
    precompiles::{Precompiles, hash},
};
use foundry_cheatcodes_spec::{SymbolicVm, Vm};
use foundry_common::FoundryTransactionBuilder;
use foundry_config::{
    SymbolicConfig, SymbolicExplorationOrder, SymbolicIntegerEncoding, SymbolicStorageLayout,
};
use foundry_evm::{
    constants::{CALLER, CHEATCODE_ADDRESS, DEFAULT_CREATE2_DEPLOYER, HARDHAT_CONSOLE_ADDRESS},
    core::{abi::console, evm::FoundryEvmNetwork},
    executors::{DynamicTargetCtx, Executor},
    inspectors::cheatcodes::{decode_cheatcode_call, parse_value},
};
use serde::{Deserialize, Serialize};
use std::{
    collections::VecDeque,
    fmt::{self, Write as _},
    fs,
    io::Write,
    ops::{ControlFlow, Deref, DerefMut},
    path::PathBuf,
    process::{Command, Stdio},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use thiserror::Error;
use tracing::{debug, trace, trace_span, warn};

mod abi;
mod consts;
mod executor;
mod runtime;

pub use consts::SYMBOLIC_VM_COMPAT_ADDRESS;
pub(crate) use consts::*;
pub use runtime::{
    ExecutorView, SourceConstants, SymbolicBranchTarget, SymbolicError, SymbolicRunInput,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SymbolicVmCheatcode {
    CreateAddress,
    CreateBool,
    CreateBytes,
    CreateBytesSized,
    CreateBytesFixed(usize),
    /// `createCalldata` for a contract named by `target`, with a trailing view and pure function
    /// flag when `view_flag` is set.
    CreateCalldata {
        target: CreateCalldataTarget,
        view_flag: bool,
    },
    CreateInt,
    CreateIntBits(usize),
    CreateString,
    CreateStringSized,
    CreateUint,
    CreateUintBits(usize),
    EnableSymbolicStorage,
    LoopInvariant,
    SnapshotStorage,
    SnapshotState,
}

impl SymbolicVmCheatcode {
    fn from_selector(selector: [u8; 4]) -> Option<Self> {
        let calldata = |target, view_flag| Self::CreateCalldata { target, view_flag };
        Some(match selector {
            SymbolicVm::createAddressCall::SELECTOR => Self::CreateAddress,
            SymbolicVm::createBoolCall::SELECTOR => Self::CreateBool,
            SymbolicVm::createBytes_0Call::SELECTOR => Self::CreateBytes,
            SymbolicVm::createBytes_1Call::SELECTOR => Self::CreateBytesSized,
            SymbolicVm::createCalldata_0Call::SELECTOR => {
                calldata(CreateCalldataTarget::Name, false)
            }
            SymbolicVm::createCalldata_1Call::SELECTOR => {
                calldata(CreateCalldataTarget::Name, true)
            }
            SymbolicVm::createCalldata_2Call::SELECTOR => {
                calldata(CreateCalldataTarget::FileAndName, false)
            }
            SymbolicVm::createCalldata_3Call::SELECTOR => {
                calldata(CreateCalldataTarget::FileAndName, true)
            }
            SymbolicVm::createCalldata_4Call::SELECTOR => {
                calldata(CreateCalldataTarget::Address, false)
            }
            SymbolicVm::createCalldata_5Call::SELECTOR => {
                calldata(CreateCalldataTarget::Address, true)
            }
            SymbolicVm::createIntCall::SELECTOR => Self::CreateInt,
            SymbolicVm::createString_0Call::SELECTOR => Self::CreateString,
            SymbolicVm::createString_1Call::SELECTOR => Self::CreateStringSized,
            SymbolicVm::createUintCall::SELECTOR => Self::CreateUint,
            SymbolicVm::enableSymbolicStorageCall::SELECTOR
            | Vm::setArbitraryStorage_0Call::SELECTOR => Self::EnableSymbolicStorage,
            SymbolicVm::loopInvariantCall::SELECTOR => Self::LoopInvariant,
            SymbolicVm::snapshotStorageCall::SELECTOR => Self::SnapshotStorage,
            Vm::snapshotStateCall::SELECTOR => Self::SnapshotState,
            _ => {
                let name = SymbolicVm::SymbolicVmCalls::name_by_selector(selector)?;
                return if let Some(bits) = name.strip_prefix("createUint") {
                    bits.parse().ok().map(Self::CreateUintBits)
                } else if let Some(bits) = name.strip_prefix("createInt") {
                    bits.parse().ok().map(Self::CreateIntBits)
                } else if let Some(bytes) = name.strip_prefix("createBytes") {
                    bytes.parse().ok().map(Self::CreateBytesFixed)
                } else {
                    None
                };
            }
        })
    }

    const fn min_input_words(self) -> usize {
        match self {
            Self::CreateUint
            | Self::CreateInt
            | Self::CreateBytesSized
            | Self::CreateStringSized
            | Self::EnableSymbolicStorage
            | Self::LoopInvariant
            | Self::SnapshotStorage => 1,
            Self::CreateCalldata { target, view_flag } => target.words() + view_flag as usize,
            Self::CreateAddress
            | Self::CreateBool
            | Self::CreateBytes
            | Self::CreateBytesFixed(_)
            | Self::CreateIntBits(_)
            | Self::CreateString
            | Self::CreateUintBits(_)
            | Self::SnapshotState => 0,
        }
    }
}

/// Returns the selectors that the symbolic engine answers as `svm.*` helpers at
/// [`SYMBOLIC_VM_COMPAT_ADDRESS`].
pub fn symbolic_vm_selectors() -> impl Iterator<Item = [u8; 4]> {
    SymbolicVm::SymbolicVmCalls::SELECTORS
        .iter()
        .copied()
        .chain([Vm::setArbitraryStorage_0Call::SELECTOR, Vm::snapshotStateCall::SELECTOR])
        .filter(|selector| SymbolicVmCheatcode::from_selector(*selector).is_some())
}

/// The selector of the `svm.snapshotStorage` helper.
pub const SNAPSHOT_STORAGE_SELECTOR: [u8; 4] = SymbolicVm::snapshotStorageCall::SELECTOR;

/// Returns whether concrete revert data from a `check*` or `prove*` test call is a failure that
/// symbolic execution reports instead of pruning: an assertion failure or a `CheatcodeError`, such
/// as an unmet `vm.expectRevert`.
pub fn is_symbolic_failure_revert(data: &[u8]) -> bool {
    runtime::is_assertion_revert(data)
        || data.starts_with(&<Vm::CheatcodeError as alloy_sol_types::SolError>::SELECTOR)
}

/// How a `createCalldata` call names its contract.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CreateCalldataTarget {
    /// A deployed contract address.
    Address,
    /// A contract or interface name.
    Name,
    /// A source file name and a contract or interface name.
    FileAndName,
}

impl CreateCalldataTarget {
    /// Returns the number of ABI head words that name the contract.
    const fn words(self) -> usize {
        match self {
            Self::Address | Self::Name => 1,
            Self::FileAndName => 2,
        }
    }
}

/// Outcome of a symbolic test execution.
///
/// The forge runner treats `Safe` as a passing symbolic test, `Counterexample` as a
/// candidate failure that must be replayed concretely, and `Incomplete` as a failing
/// test because the symbolic engine could not prove the property with the supported
/// semantics and configured resource limits.
#[derive(Clone, Debug)]
pub enum SymbolicRunResult {
    /// All explored paths completed without a feasible failure.
    Safe {
        /// Execution counters collected during the run.
        stats: SymbolicStats,
        /// One concrete successful input, when requested by the caller.
        success_input: Option<SymbolicConcreteInput>,
    },
    /// A feasible failure was found.
    Counterexample {
        /// ABI-typed argument values extracted from the solver model.
        args: Vec<DynSolValue>,
        /// ABI-encoded calldata for the failing invocation.
        calldata: Bytes,
        /// Return data of each `svm.*` helper call on the failing path, in call order.
        svm_returns: Vec<Bytes>,
        /// Return data of each `vm.random*` call on the failing path, in call order.
        random_returns: Vec<Bytes>,
        /// Pc in the test contract of the memory access beyond `memory_limit` or the host word
        /// that halted the failing path. Concrete execution may charge gas for that access first
        /// and run out of gas there.
        memory_halt_pc: Option<usize>,
        /// Concrete setup-storage values needed for replay.
        storage: Vec<SymbolicStorageAssignment>,
        /// Whether a step of the test frame itself, not a call or create it made, failed the
        /// path with no failed `vm.expectEmit` pending, so a replay that reverts must revert with
        /// data that [`is_symbolic_failure_revert`] recognizes.
        test_frame_failure: bool,
        /// Whether this failing path passed through a havoc'd `vm.loopInvariant` body, whose
        /// inductive state may not be concretely reachable from `setUp()`.
        from_loop_invariant: bool,
        /// Whether the model gives a nonzero value to storage that nothing wrote in this run,
        /// which replay usually reads as zero. Unset if the run may have missed a write to it.
        needs_unwritten_storage: bool,
        /// Execution counters collected before the counterexample was returned.
        stats: SymbolicStats,
        /// An earlier counterexample that needs unwritten storage, for callers to replay when this
        /// one does not replay.
        fallback: Option<Box<Self>>,
    },
    /// Execution was intentionally stopped because V1 semantics were insufficient.
    Incomplete {
        /// Category describing why symbolic execution stopped before proving the test.
        kind: SymbolicStopReason,
        /// Human-readable explanation of the unsupported construct or exhausted limit.
        reason: String,
        /// Execution counters collected before execution stopped.
        stats: SymbolicStats,
    },
    /// No path succeeded or reverted, and a feasible path called `vm.skip(true)` at the test level.
    Skipped {
        /// The reason the first skipping path gave, if any.
        reason: Option<String>,
        /// Execution counters collected during the run.
        stats: SymbolicStats,
    },
}

/// One concrete symbolic input materialized from a solver model.
#[derive(Clone, Debug)]
pub struct SymbolicConcreteInput {
    /// ABI-typed argument values extracted from the solver model.
    pub args: Vec<DynSolValue>,
    /// ABI-encoded calldata for replay.
    pub calldata: Bytes,
}

/// Result of best-effort symbolic exploration toward one branch target.
#[derive(Debug)]
pub struct SymbolicBranchTargetSearchResult {
    /// Concrete inputs whose completed root path reached the requested branch outcome.
    pub candidates: Vec<SymbolicConcreteInput>,
    /// Underlying execution result, retained so callers can report incomplete exploration.
    pub execution: SymbolicRunResult,
}

/// A concrete invariant target selected from Foundry's invariant discovery.
#[derive(Clone, Debug)]
pub struct SymbolicInvariantTarget {
    /// Address that receives the sequence call.
    pub address: Address,
    /// Human-readable contract identifier used in counterexample rendering.
    pub contract_name: Option<String>,
    /// ABI function invoked with symbolic arguments.
    pub function: Function,
}

/// Input for best-effort invariant candidate search after one symbolic handler call.
pub struct SymbolicInvariantCandidateInput<'a> {
    /// Read-only view of the concrete Foundry executor containing the replayed invariant frontier
    /// prefix.
    pub executor: ExecutorView<'a>,
    /// Address of the deployed invariant test contract.
    pub invariant_address: Address,
    /// Invariant functions checked independently after the handler call.
    pub invariants: &'a [&'a Function],
    /// Optional campaign hook checked from the unchanged post-handler state.
    pub after_invariant: Option<&'a Function>,
    /// Concrete handler target selected from the captured frontier.
    pub target: &'a SymbolicInvariantTarget,
    /// Sender of the captured handler call.
    pub handler_sender: Address,
    /// Whether symbolic `vm.ffi` calls are allowed to execute subprocesses.
    pub ffi_enabled: bool,
}

/// One unconfirmed symbolic input produced by invariant candidate search.
#[derive(Clone, Debug)]
pub struct SymbolicInvariantCandidate {
    /// Index within [`SymbolicInvariantCandidateInput::invariants`] predicted to fail.
    pub invariant_idx: usize,
    /// Concrete handler call extracted from the solver model.
    pub step: SymbolicInvariantStep,
    /// Concrete setup-storage values needed to replay the candidate.
    pub storage: Vec<SymbolicStorageAssignment>,
}

/// An execution or solver limitation encountered during best-effort candidate search.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SymbolicInvariantSearchLimitation {
    /// Category describing why part of the search could not complete.
    pub kind: SymbolicStopReason,
    /// Human-readable description of the limitation.
    pub reason: String,
}

impl From<SymbolicError> for SymbolicInvariantSearchLimitation {
    fn from(error: SymbolicError) -> Self {
        Self { kind: error.stop_reason(), reason: error.to_string() }
    }
}

/// Result of best-effort invariant candidate search after one symbolic handler call.
#[derive(Clone, Debug)]
pub struct SymbolicInvariantCandidateSearchResult {
    /// Unconfirmed candidates that must be replayed concretely by the caller.
    pub candidates: Vec<SymbolicInvariantCandidate>,
    /// First encountered search limitation, unless a later error exhausts the search.
    /// `None` is not a proof of safety.
    pub limitation: Option<SymbolicInvariantSearchLimitation>,
}

/// Input for bounded symbolic invariant execution.
pub struct SymbolicInvariantRunInput<'a> {
    /// Read-only view of the concrete Foundry executor used as the source of deployed bytecode and
    /// backend state.
    pub executor: ExecutorView<'a>,
    /// Address of the deployed invariant test contract.
    pub invariant_address: Address,
    /// Default sender used when invariant targeting does not configure senders.
    pub sender: Address,
    /// Invariant function checked after each symbolic sequence step.
    pub invariant: &'a Function,
    /// Optional `afterInvariant` hook to execute after a passing invariant check.
    pub after_invariant: Option<&'a Function>,
    /// Concrete target/selector set discovered by Foundry invariant targeting.
    pub targets: Vec<SymbolicInvariantTarget>,
    /// Concrete sender set discovered by Foundry invariant targeting.
    pub senders: Vec<Address>,
    /// Sender addresses excluded by Foundry invariant targeting.
    pub excluded_senders: Vec<Address>,
    /// Maximum number of sequence calls to execute.
    pub depth: usize,
    /// Minimum number of calls after which a run can end. The checks at the end of a run apply to
    /// every sequence of at least this many calls, and always to those of `depth` calls.
    pub min_depth: usize,
    /// Whether to prove the invariant unboundedly via 2-phase `k`-induction.
    pub inductive: bool,
    /// Induction depth `k` when [`Self::inductive`] is enabled (must be at least 1).
    pub inductive_k: usize,
    /// Concrete invariant check interval. `0` means only check at sequence end.
    pub check_interval: u32,
    /// Whether ordinary target-call reverts should be reported as failures.
    pub fail_on_revert: bool,
    /// Whether symbolic `vm.ffi` calls are allowed to execute subprocesses.
    pub ffi_enabled: bool,
    /// Forge's discovery of new targets, set when it also targets project contracts that a
    /// sequence creates or touches, as it does without `targetContract`. A sequence that reaches
    /// such a contract makes the run incomplete instead of safe.
    pub dynamic_targets: Option<DynamicTargetCtx<'a>>,
    /// Contracts excluded by Foundry invariant targeting, which Forge never adds to its targets.
    pub excluded_targets: Vec<Address>,
}

/// Input for bounded symbolic invariant execution over one or more predicates sharing setup,
/// targets, senders, and symbolic bounds.
pub struct SymbolicInvariantSuiteRunInput<'a> {
    /// Read-only view of the concrete Foundry executor used as the source of deployed bytecode and
    /// backend state.
    pub executor: ExecutorView<'a>,
    /// Factory producing per-worker read-only executor views so multi-predicate suites can check
    /// predicates in parallel while sharing one handler exploration.
    pub make_executor: &'a (dyn Fn() -> ExecutorView<'a> + Sync),
    /// Address of the deployed invariant test contract.
    pub invariant_address: Address,
    /// Default sender used when invariant targeting does not configure senders.
    pub sender: Address,
    /// Invariant functions checked after each symbolic sequence step.
    pub invariants: Vec<&'a Function>,
    /// Optional `afterInvariant` hook to execute after a passing invariant check.
    pub after_invariant: Option<&'a Function>,
    /// Concrete target/selector set discovered by Foundry invariant targeting.
    pub targets: Vec<SymbolicInvariantTarget>,
    /// Concrete sender set discovered by Foundry invariant targeting.
    pub senders: Vec<Address>,
    /// Sender addresses excluded by Foundry invariant targeting.
    pub excluded_senders: Vec<Address>,
    /// Maximum number of sequence calls to execute.
    pub depth: usize,
    /// Minimum number of calls after which a run can end. The checks at the end of a run apply to
    /// every sequence of at least this many calls, and always to those of `depth` calls.
    pub min_depth: usize,
    /// Concrete invariant check interval. `0` means only check at sequence end.
    pub check_interval: u32,
    /// Whether ordinary target-call reverts should be reported as failures.
    pub fail_on_revert: bool,
    /// Whether symbolic `vm.ffi` calls are allowed to execute subprocesses.
    pub ffi_enabled: bool,
    /// Optional upper bound on worker threads used to check predicates in parallel. Defaults to
    /// `std::thread::available_parallelism()`.
    pub max_workers: Option<usize>,
    /// Optional cancellation callback polled between exploration steps and predicate batches so
    /// `--fail-fast` or Ctrl+C can stop a shared suite promptly.
    pub should_stop: Option<&'a (dyn Fn() -> bool + Sync)>,
    /// Forge's discovery of new targets, set when it also targets project contracts that a
    /// sequence creates or touches, as it does without `targetContract`. A sequence that reaches
    /// such a contract makes the run incomplete instead of safe.
    pub dynamic_targets: Option<DynamicTargetCtx<'a>>,
    /// Contracts excluded by Foundry invariant targeting, which Forge never adds to its targets.
    pub excluded_targets: Vec<Address>,
}

/// One concrete storage value required to replay a symbolic invariant candidate.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SymbolicStorageAssignment {
    /// Account whose storage slot should be initialized.
    pub address: Address,
    /// Concrete storage slot.
    pub slot: U256,
    /// Concrete value extracted from the solver model.
    pub value: U256,
    /// Whether the test itself makes the storage of the account arbitrary, so the value is only
    /// what Forge draws for the slot from then on.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub marked_in_test: bool,
}

/// Concrete balance, nonce, and block/transaction environment pre-state overrides required to
/// replay an inductive-step invariant counterexample.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SymbolicInductivePrestate {
    /// Concrete pre-state ETH balances for accounts whose balance was read symbolically.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub balances: Vec<(Address, U256)>,
    /// Concrete pre-state account nonces for accounts whose nonce was read symbolically.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub nonces: Vec<(Address, u64)>,
    /// Concrete pre-state `block.timestamp`, when read symbolically.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub block_timestamp: Option<U256>,
    /// Concrete pre-state `block.number`, when read symbolically.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub block_number: Option<U256>,
    /// Concrete pre-state `block.basefee`, when read symbolically.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub block_basefee: Option<U256>,
    /// Concrete pre-state `block.prevrandao` / `block.difficulty`, when read symbolically.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub block_prevrandao: Option<U256>,
    /// Concrete pre-state `block.gaslimit`, when read symbolically.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub block_gaslimit: Option<U256>,
    /// Concrete pre-state `block.coinbase`, when read symbolically.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub block_coinbase: Option<Address>,
    /// Concrete pre-state `block.blobbasefee`, when read symbolically.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub block_blob_basefee: Option<U256>,
    /// Concrete pre-state `block.chainid`, when read symbolically.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub chain_id: Option<U256>,
    /// Concrete pre-state `tx.gasprice`, when read symbolically.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gas_price: Option<U256>,
}

impl SymbolicInductivePrestate {
    /// Returns whether no balance, nonce, or environment pre-state overrides are recorded.
    pub const fn is_empty(&self) -> bool {
        self.balances.is_empty()
            && self.nonces.is_empty()
            && self.block_timestamp.is_none()
            && self.block_number.is_none()
            && self.block_basefee.is_none()
            && self.block_prevrandao.is_none()
            && self.block_gaslimit.is_none()
            && self.block_coinbase.is_none()
            && self.block_blob_basefee.is_none()
            && self.chain_id.is_none()
            && self.gas_price.is_none()
    }
}

/// Outcome of bounded symbolic invariant execution.
#[derive(Clone, Debug)]
pub enum SymbolicInvariantRunResult {
    /// No feasible invariant failure was found within the configured sequence depth.
    Safe(SymbolicStats),
    /// A feasible invariant or handler failure was found.
    Counterexample {
        /// Which part of the invariant run produced the failure.
        kind: SymbolicInvariantCounterexampleKind,
        /// Concrete sequence extracted from the solver model.
        sequence: Vec<SymbolicInvariantStep>,
        /// Concrete setup-storage values needed for replay.
        storage: Vec<SymbolicStorageAssignment>,
        /// Concrete balance and block environment pre-state overrides for inductive-step replay.
        inductive_prestate: Option<Box<SymbolicInductivePrestate>>,
        /// Whether this counterexample came from the inductive step (starting from an arbitrary
        /// invariant-satisfying pre-state) rather than from concrete `setUp()`.
        inductive_step: bool,
        /// Whether this failing path passed through a havoc'd `vm.loopInvariant` body.
        from_loop_invariant: bool,
        /// Whether the model gives a nonzero value to storage that nothing wrote in this run,
        /// which replay usually reads as zero. Unset if the run may have missed a write to it.
        needs_unwritten_storage: bool,
        /// Execution counters collected before the counterexample was returned.
        stats: SymbolicStats,
    },
    /// Execution stopped before proving the invariant.
    Incomplete {
        /// Category describing why symbolic execution stopped.
        kind: SymbolicStopReason,
        /// Human-readable explanation of the unsupported construct or exhausted limit.
        reason: String,
        /// Execution counters collected before execution stopped.
        stats: SymbolicStats,
    },
}

impl SymbolicInvariantRunResult {
    /// Returns `candidate` with the counters of this result instead of a result that is not a
    /// counterexample.
    fn or_counterexample(self, candidate: Option<Self>) -> Self {
        match (self, candidate) {
            (
                Self::Safe(stats) | Self::Incomplete { stats, .. },
                Some(Self::Counterexample {
                    kind,
                    sequence,
                    storage,
                    inductive_prestate,
                    inductive_step,
                    from_loop_invariant,
                    needs_unwritten_storage,
                    ..
                }),
            ) => Self::Counterexample {
                kind,
                sequence,
                storage,
                inductive_prestate,
                inductive_step,
                from_loop_invariant,
                needs_unwritten_storage,
                stats,
            },
            (result, _) => result,
        }
    }
}

/// Part of a symbolic invariant run that produced a replayable counterexample.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SymbolicInvariantCounterexampleKind {
    /// An `invariant_*` or `afterInvariant` check failed.
    Predicate,
    /// A fuzzed target/handler call failed with an assertion.
    Handler,
}

/// One concrete step in a symbolic invariant counterexample sequence.
#[derive(Clone, Debug)]
pub struct SymbolicInvariantStep {
    /// Sender used for the call.
    pub sender: Address,
    /// Target address called by the sequence step.
    pub address: Address,
    /// Human-readable contract identifier, when known.
    pub contract_name: Option<String>,
    /// ABI function name.
    pub function_name: String,
    /// ABI function signature.
    pub signature: String,
    /// ABI-typed arguments extracted from the solver model.
    pub args: Vec<DynSolValue>,
    /// ABI-encoded calldata for replay.
    pub calldata: Bytes,
}

/// Input for a symbolic equivalence check of two runtime bytecodes.
pub struct SymbolicEquivalenceInput<'a> {
    /// Read-only view of the concrete Foundry executor that supplies the environment and the
    /// pre-state both codes start from.
    pub executor: ExecutorView<'a>,
    /// Address both codes run at, so they share one storage pre-state.
    pub address: Address,
    /// Runtime bytecode of the first contract.
    pub code_a: Bytes,
    /// Runtime bytecode of the second contract.
    pub code_b: Bytes,
    /// Fixed call value of the top-level call; symbolic when `None`.
    pub value: Option<U256>,
    /// When set, calldata is limited to ABI-encoded calls of this function.
    pub function: Option<&'a Function>,
    /// Fixed lengths of raw calldata to explore when `function` is `None`. When empty, the
    /// calldata length is symbolic, up to `max_calldata` bytes.
    pub calldata_lengths: Vec<usize>,
    /// Largest symbolic calldata, in bytes.
    pub max_calldata: usize,
    /// Largest return data of a call into unknown code, in bytes.
    pub max_returndata: usize,
    /// Assume calls into unknown code never re-enter the programs, like hevm's
    /// `--promise-no-reent`. Without it a state-changing CALL into unknown code is incomplete.
    pub promise_no_reent: bool,
    /// Compare the programs modulo gas, like hevm: inputs on which either program runs out of
    /// memory gas are left out instead of counting as a difference.
    pub ignore_out_of_gas: bool,
}

/// Concrete transaction and block environment of an equivalence counterexample.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SymbolicEquivalenceEnv {
    /// Address both programs run at.
    pub address: Address,
    /// Sender of the call.
    pub caller: Address,
    /// Origin of the transaction.
    pub origin: Address,
    /// Call value.
    pub value: U256,
    /// Block timestamp.
    pub timestamp: U256,
    /// Block number.
    pub number: U256,
    /// `PREVRANDAO` / `DIFFICULTY`.
    pub prevrandao: U256,
    /// Block gas limit.
    pub gas_limit: U256,
    /// Base fee.
    pub basefee: U256,
    /// Blob base fee.
    pub blob_basefee: U256,
    /// Chain ID.
    pub chain_id: U256,
    /// Beacon chain slot number, as `SLOTNUM` reads it.
    pub slot_num: U256,
    /// Block beneficiary.
    pub coinbase: Address,
    /// Gas price.
    pub gas_price: U256,
    /// Starting balances of the accounts the counterexample reads.
    pub balances: Vec<(Address, U256)>,
    /// Starting runtime bytecode of external accounts whose code size the counterexample
    /// constrained to be non-empty, keyed by their concrete address in the counterexample.
    pub code: Vec<(Address, Bytes)>,
    /// Non-zero starting nonces of accounts whose `EXTCODEHASH` the counterexample constrained
    /// to be non-empty without code or balance.
    pub nonces: Vec<(Address, u64)>,
}

/// Outcome of a symbolic equivalence check.
#[derive(Clone, Debug)]
pub enum SymbolicEquivalenceResult {
    /// Every explored pair of paths agreed on success, output and storage.
    Equivalent {
        /// Execution counters collected during the run.
        stats: SymbolicStats,
    },
    /// The solver found an input on which the two codes differ. Callers must replay it
    /// concretely before reporting it.
    Counterexample {
        /// Calldata that distinguishes the two codes.
        calldata: Bytes,
        /// ABI-typed arguments, when the check was limited to a function.
        args: Vec<DynSolValue>,
        /// Pre-state storage values the counterexample needs.
        storage: Vec<SymbolicStorageAssignment>,
        /// Transaction and block environment of the counterexample.
        env: Box<SymbolicEquivalenceEnv>,
        /// Calls into unknown code on the two paths, whose answers come from the model.
        unknown_calls: usize,
        /// Whether a path read `GAS`, which the model chooses freely.
        reads_gas: bool,
        /// Whether a path read `BLOCKHASH`, whose hashes the model chooses freely.
        reads_block_hashes: bool,
        /// Whether a path read a blob hash that the model chooses freely, while replay reads zero.
        /// Such a counterexample is only returned when none exists with zero blob hashes and empty
        /// transient storage at entry.
        reads_blob_hashes: bool,
        /// Whether a path read or wrote transient storage, whose values at entry the model chooses
        /// freely, like blob hashes.
        uses_transient_storage: bool,
        /// Whether a path read `ORIGIN`, which concrete replay equates to `env.caller`.
        reads_origin: bool,
        /// Whether the counterexample constrains `EXTCODEHASH` of unknown non-empty code to a
        /// value other than the hash of replay's zero-filled placeholder bytecode.
        unknown_codehash: bool,
        /// Execution counters collected before the counterexample was found.
        stats: SymbolicStats,
    },
    /// The check stopped before it could establish equivalence.
    Incomplete {
        /// Category describing why the check stopped.
        kind: SymbolicStopReason,
        /// Human-readable explanation.
        reason: String,
        /// Execution counters collected before the check stopped.
        stats: SymbolicStats,
    },
}

/// High-level reason a symbolic run stopped without a proof or replayed counterexample.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum SymbolicStopReason {
    /// The executor reached a supported-but-incomplete semantic boundary.
    Stuck,
    /// Every explored execution path ended in an ordinary revert.
    RevertAll,
    /// The solver timed out or returned `unknown`.
    Timeout,
    /// An internal engine, backend, or solver process error occurred.
    Error,
}

/// Symbolic execution counters.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SymbolicStats {
    /// Number of explored symbolic paths.
    pub paths: usize,
    /// Number of normalized solver queries issued during the run.
    pub solver_queries: usize,
    /// Number of queries sent to the SMT backend after local fast paths.
    #[serde(default)]
    pub smt_queries: usize,
    /// Number of satisfiability checks requested by the executor.
    #[serde(default)]
    pub sat_queries: usize,
    /// Number of concrete model requests requested by the executor.
    #[serde(default)]
    pub model_queries: usize,
    /// Number of satisfiability checks served from the normalized cache or a model of the path.
    #[serde(default)]
    pub sat_cache_hits: usize,
    /// Number of model requests served from the normalized model cache.
    #[serde(default)]
    pub model_cache_hits: usize,
    /// Number of satisfiable witnesses produced by local hard-arithmetic search.
    #[serde(default)]
    pub heuristic_witnesses: usize,
    /// Wall-clock time spent waiting on backend solver subprocesses, in milliseconds.
    #[serde(default)]
    pub solver_time_ms: u64,
    /// Total SMT-LIB input bytes sent to backend solver subprocesses.
    #[serde(default)]
    pub smt_input_bytes: u64,
    /// Largest single SMT-LIB query input sent to a backend solver subprocess, in bytes.
    #[serde(default)]
    pub smt_max_query_bytes: u64,
    /// Wall-clock time spent building SMT-LIB query strings, in milliseconds.
    #[serde(default)]
    pub smt_build_time_ms: u64,
    /// Longest single backend solver subprocess query, in milliseconds.
    #[serde(default)]
    pub smt_max_query_time_ms: u64,
    /// Number of queries raced against their integer encoding.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub int_encoding_races: usize,
    /// Number of raced queries whose `unsat` came from the integer encoding.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub int_encoding_unsat: usize,
    /// Whether a `bytes`, `string` or array value only had the length
    /// `symbolic.default_dynamic_length`, because no other setting covers it.
    #[serde(skip)]
    pub used_default_length: bool,
    /// Whether strict unbounded proof mode was active during the run.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub unbounded: bool,
    /// Number of compositional function summaries constructed during the run.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub summaries_built: usize,
    /// Number of external calls resolved using a cached compositional function summary.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub summary_hits: usize,
}

impl SymbolicStats {
    /// Combines handler-exploration counters with a predicate worker's own counters.
    pub(crate) fn combine_with(self, other: Self) -> Self {
        Self {
            paths: self.paths.saturating_add(other.paths),
            solver_queries: self.solver_queries.saturating_add(other.solver_queries),
            smt_queries: self.smt_queries.saturating_add(other.smt_queries),
            sat_queries: self.sat_queries.saturating_add(other.sat_queries),
            model_queries: self.model_queries.saturating_add(other.model_queries),
            sat_cache_hits: self.sat_cache_hits.saturating_add(other.sat_cache_hits),
            model_cache_hits: self.model_cache_hits.saturating_add(other.model_cache_hits),
            heuristic_witnesses: self.heuristic_witnesses.saturating_add(other.heuristic_witnesses),
            solver_time_ms: self.solver_time_ms.saturating_add(other.solver_time_ms),
            smt_input_bytes: self.smt_input_bytes.saturating_add(other.smt_input_bytes),
            smt_max_query_bytes: self.smt_max_query_bytes.max(other.smt_max_query_bytes),
            smt_build_time_ms: self.smt_build_time_ms.saturating_add(other.smt_build_time_ms),
            smt_max_query_time_ms: self.smt_max_query_time_ms.max(other.smt_max_query_time_ms),
            int_encoding_races: self.int_encoding_races.saturating_add(other.int_encoding_races),
            int_encoding_unsat: self.int_encoding_unsat.saturating_add(other.int_encoding_unsat),
            used_default_length: self.used_default_length || other.used_default_length,
            unbounded: self.unbounded || other.unbounded,
            summaries_built: self.summaries_built.saturating_add(other.summaries_built),
            summary_hits: self.summary_hits.saturating_add(other.summary_hits),
        }
    }
}

/// SMT-LIB-backed symbolic executor.
///
/// This executor is intentionally separate from the concrete evm2 executor used by
/// Foundry. It consumes bytecode and state from an existing [`Executor`], explores
/// symbolic branches, and returns either a proof result, a counterexample candidate,
/// or an incomplete result.
pub struct SymbolicExecutor {
    config: SymbolicConfig,
    cx: runtime::SymCx,
    solver: runtime::SmtLibSubprocessSolver,
    deferred_incomplete: Option<DeferredIncomplete>,
    /// Number of paths dropped at the depth limit or at something that is not modeled.
    dropped_paths: u32,
    deadline: Option<Instant>,
    nested_deferred_mode: DeferredPathMode,
    stateless_retry_safe: bool,
    folded_slots: runtime::FoldedSlots,
    /// Set while an equivalence check runs.
    equivalence: Option<EquivalenceMode>,
    /// Unknown calls recorded on side A's current completed path, available for side B to reuse
    /// when a call's inputs and ordinal provably match.
    equivalence_side_a_calls: Option<Arc<[runtime::UnknownCall]>>,
    loop_invariant: executor::LoopInvariantState,
    loop_merge: executor::LoopMerge,
    /// The paths that `symbolic.loop` dropped.
    cut_loops: Vec<runtime::CutLoop>,
    /// Time spent on asking the solver which iterations that `symbolic.loop` counts really forked,
    /// and which arms of a merged branch a path can take. All of these checks share one timeout,
    /// which bounds none of the other exploration.
    loop_check_time: Duration,
    /// Run-scoped cache of compositional function summaries (`symbolic.cse`).
    summary_cache: executor::SummaryCache,
    /// Active summary extraction context while building a compositional function summary.
    summary_extraction: Option<executor::SummaryExtractionCtx>,
    /// The first counterexample whose model needs nonzero unwritten storage, which replay reads
    /// as zero without a fork. The run reports it only when it finds no other counterexample.
    unwritten_storage_counterexample: Option<SymbolicRunResult>,
    /// The same for the first such counterexample of an invariant run.
    unwritten_storage_sequence: Option<SymbolicInvariantRunResult>,
    /// The default sender of an invariant run without target senders, until an explored call may
    /// tell it from another one. Forge draws a random sender for each handler call there, so
    /// calls from this one prove nothing about the others once a call:
    ///
    /// - reads the sender with `CALLER`, `ORIGIN`, or `vm.readCallers`, in any frame. The origin
    ///   counts in predicates and `afterInvariant` too, since a handler call that leaves a prank
    ///   active passes its origin on to them.
    /// - makes a `DELEGATECALL` as the sender while a prank is active, which Forge applies if the
    ///   sender set it.
    /// - uses the storage of an account without code, with `vm.load`, `vm.etch`, or a function
    ///   mocked by `vm.mockFunction`. Forge deletes an empty account that sends a call, together
    ///   with its storage.
    ///
    /// Nothing else the engine models depends on the sender. Its account does not change, since
    /// handler calls carry no value and pay no fees, and Forge takes the nonce increment back.
    /// Forge also accepts senders with code. Logs, `vm.accesses`, mocks, and expected calls do not
    /// name the sender. A state diff names it, but the engine does not support state diffs.
    unobserved_sender: Option<Address>,
    /// The contract of a running fuzz test whose `fail_on_revert` is off.
    lenient_fuzz_target: Option<Address>,
    /// Per-predicate `symbolic.dynamic_lengths` keys used during the last multi-predicate suite.
    suite_used_length_keys: Vec<HashSet<String>>,
}

/// Settings of a running equivalence check.
#[derive(Clone, Copy, Debug)]
struct EquivalenceMode {
    /// Assume unknown code never calls back into the programs, so CALLs into it are abstracted.
    promise_no_reent: bool,
    /// Largest return data of a call into unknown code, in bytes.
    max_returndata: usize,
    /// Whether a program read GAS, which counterexamples may then depend on.
    reads_gas: bool,
    /// Whether a program read a block hash, which counterexamples may then depend on.
    reads_block_hashes: bool,
    /// Whether a program read a blob hash.
    reads_blob_hashes: bool,
    /// Whether a program read or wrote transient storage, so that its values at entry may matter.
    uses_transient_storage: bool,
    /// Whether the transaction's blob hashes and what its earlier calls left in transient storage
    /// are unknown instead of zero, as replay reads them.
    unknown_transaction: bool,
    /// Leave out inputs on which a program runs out of memory gas.
    ignore_out_of_gas: bool,
}

impl EquivalenceMode {
    /// Forgets what the programs read, for another pass over their paths.
    const fn reset_reads(&mut self) {
        self.reads_gas = false;
        self.reads_block_hashes = false;
        self.reads_blob_hashes = false;
        self.uses_transient_storage = false;
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DeferredPathMode {
    Skip,
    Yield,
    Drain,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DeferredIncomplete {
    Unsupported(&'static str),
    DepthLimit,
    SolverUnknown,
    HardArithmetic,
    InvalidKeccakModel,
}

const fn is_zero(value: &usize) -> bool {
    *value == 0
}

/// Returns whether `code` may reside at `tx.origin` on `spec_id` under EIP-3607 and EIP-7702.
pub fn is_valid_origin_code(spec_id: SpecId, code: &Bytecode) -> bool {
    code.is_empty()
        || (spec_id >= SpecId::PRAGUE
            && (code.is_eip7702() || Bytecode::new_eip7702_raw(code.original_bytes()).is_ok()))
}
