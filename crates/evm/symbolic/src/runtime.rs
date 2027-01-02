use super::{abi::*, *};

mod address;
mod bytes;
mod calldata;
mod cheatcodes;
mod control;
mod evm;
mod executor_view;
mod expr;
mod folded_slots;
mod memory;
mod precompiles;
mod solver;
mod state;
mod symbols;

pub(crate) use address::*;
pub(crate) use bytes::*;
pub(crate) use calldata::*;
pub(crate) use cheatcodes::*;
pub(crate) use control::*;
pub(crate) use evm::*;
pub use executor_view::ExecutorView;
pub(crate) use expr::*;
pub use folded_slots::SourceConstants;
pub(crate) use folded_slots::{AccountStorage, FoldedSlots, is_fixed_slot, is_folded_slot};
pub(crate) use memory::*;
pub(crate) use precompiles::*;
pub(crate) use solver::{
    BranchFeasibility, ChcBadQuery, ChcProblem, ChcResult, ChcTransition, SmtLibSubprocessSolver,
    SolverCacheSnapshot, SolverSession, StorageRead, collect_storage_reads,
};
pub(crate) use state::*;
pub(crate) use symbols::*;

/// One comparison site from a fuzz branch frontier to target during symbolic execution.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SymbolicBranchTarget {
    /// Contract address where the comparison executed.
    address: Address,
    /// Program counter of the comparison opcode.
    pc: usize,
    /// Comparison opcode.
    opcode: u8,
    /// Concrete result observed by fuzzing. Symbolic execution targets the opposite result.
    result: bool,
}

impl SymbolicBranchTarget {
    pub const fn new(address: Address, pc: usize, opcode: u8, result: bool) -> Self {
        Self { address, pc, opcode, result }
    }

    pub(crate) const fn result(self) -> bool {
        self.result
    }

    pub(crate) fn matches(self, address: Address, pc: usize, opcode: u8) -> bool {
        self.address == address && self.pc == pc && self.opcode == opcode
    }
}

pub struct SymbolicRunInput<'a> {
    /// Read-only view of the concrete Foundry executor used as the source of deployed bytecode and
    /// backend state.
    pub executor: ExecutorView<'a>,
    /// Address of the deployed test contract whose runtime bytecode will be explored.
    pub target: Address,
    /// Sender used for symbolic execution environment opcodes such as `CALLER` and `ORIGIN`.
    pub sender: Address,
    /// ABI function to invoke symbolically.
    pub function: &'a Function,
    /// Call value exposed to the symbolic execution through `CALLVALUE`.
    pub value: U256,
    /// Whether symbolic `vm.ffi` calls are allowed to execute subprocesses.
    pub ffi_enabled: bool,
    /// Whether to return one successful concrete input when execution is safe.
    pub collect_success_input: bool,
    /// Concrete fuzz corpus entries used as path-priority hints.
    pub corpus_seeds: Vec<SymbolicConcreteInput>,
    /// Optional comparison site whose opposite branch should be solved.
    pub branch_target: Option<SymbolicBranchTarget>,
    /// The `fuzz.fail_on_revert` setting of a fuzz test run symbolically, under which a revert
    /// fails the test as in a fuzz campaign. `None` prunes reverting paths, as `check*` tests do.
    pub fuzz_fail_on_revert: Option<bool>,
}

/// Error returned by the internal symbolic executor.
///
/// Public callers normally receive these errors as [`SymbolicRunResult::Incomplete`]
/// through [`SymbolicExecutor::run`]. The enum is public so integration code and tests
/// can inspect exact failure causes when using lower-level helpers in this crate.
#[derive(Debug, Error)]
pub enum SymbolicError {
    /// The target account was not present in the executor backend.
    #[error("missing account {0}")]
    MissingAccount(Address),
    /// The target account had no runtime bytecode.
    #[error("missing code for account {0}")]
    MissingCode(Address),
    /// The concrete backend returned an error while reading account state.
    #[error("backend error: {0}")]
    Backend(String),
    /// The function ABI contains a type that is not supported by the V1 symbolic calldata model.
    #[error("unsupported ABI type for symbolic execution: {0}")]
    UnsupportedAbi(String),
    /// Symbolic calldata variant expansion exceeded the configured path-width budget.
    #[error("symbolic calldata variant limit exceeded ({0})")]
    CalldataVariantLimit(usize),
    /// Symbolic execution reached a feature that is not implemented yet.
    #[error("unsupported symbolic execution feature: {0}")]
    Unsupported(&'static str),
    /// Symbolic execution reached an opcode that is not implemented yet.
    #[error("unsupported opcode 0x{0:02x}")]
    UnsupportedOpcode(u8),
    /// Runtime bytecode was malformed in a way that prevents symbolic execution.
    #[error("invalid bytecode: {0}")]
    InvalidBytecode(&'static str),
    /// A jump targeted a byte offset that is not a valid `JUMPDEST`.
    #[error("invalid jump destination {0}")]
    InvalidJump(usize),
    /// The symbolic stack was popped without enough values.
    #[error("stack underflow")]
    StackUnderflow,
    /// The symbolic stack exceeded the EVM stack limit.
    #[error("stack overflow")]
    StackOverflow,
    /// The solver process failed, timed out, or returned an unexpected response.
    #[error("solver error: {0}")]
    Solver(String),
    /// The solver returned `unknown`.
    #[error("solver returned unknown")]
    SolverUnknown,
    /// The configured symbolic execution timeout was exceeded.
    #[error("symbolic execution timeout exceeded ({0}s)")]
    Timeout(u32),
    /// The configured maximum number of solver queries was reached.
    #[error("symbolic solver query limit exceeded ({0})")]
    SolverQueryLimit(usize),
    /// ABI encoding failed while constructing a concrete counterexample call.
    #[error(transparent)]
    Abi(#[from] alloy_dyn_abi::Error),
    /// A path reached the configured maximum number of opcodes.
    #[error("symbolic depth limit exceeded ({0})")]
    DepthLimit(u32),
    /// The paths of a run or of one of its call frames exceeded the path-width budget.
    #[error("symbolic path limit exceeded ({0})")]
    PathLimit(usize),
    /// The solver model failed path constraints that rely on the symbolic Keccak heuristic.
    #[error("solver model does not satisfy path constraints involving symbolic Keccak heuristic")]
    InvalidKeccakModel,
    /// The materialized witness for an unbounded dynamic input exceeded
    /// `MAX_UNBOUNDED_REPLAY_BYTES`.
    #[error("unsupported symbolic execution feature: {0}")]
    ReplayLengthLimit(&'static str),
    /// A failing path's `UnboundedString` witness requires invalid UTF-8 bytes.
    #[error(
        "unsupported symbolic execution feature: symbolic string counterexample is not valid UTF-8"
    )]
    InvalidUtf8StringModel,
}

impl SymbolicError {
    pub(super) const fn stop_reason(&self) -> SymbolicStopReason {
        match self {
            Self::Unsupported(_)
            | Self::CalldataVariantLimit(_)
            | Self::UnsupportedOpcode(_)
            | Self::SolverQueryLimit(_)
            | Self::DepthLimit(_)
            | Self::PathLimit(_)
            | Self::InvalidKeccakModel
            | Self::ReplayLengthLimit(_)
            | Self::InvalidUtf8StringModel => SymbolicStopReason::Stuck,
            Self::SolverUnknown | Self::Timeout(_) => SymbolicStopReason::Timeout,
            Self::Solver(_)
            | Self::MissingAccount(_)
            | Self::MissingCode(_)
            | Self::Backend(_)
            | Self::UnsupportedAbi(_)
            | Self::InvalidBytecode(_)
            | Self::InvalidJump(_)
            | Self::StackUnderflow
            | Self::StackOverflow
            | Self::Abi(_) => SymbolicStopReason::Error,
        }
    }

    /// Whether the error reports an exhausted path-width budget.
    pub(super) const fn is_path_limit(&self) -> bool {
        matches!(self, Self::PathLimit(_))
    }
}

impl fmt::Display for SymbolicRunResult {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Safe { stats, .. } => write!(f, "safe after {} paths", stats.paths),
            Self::Counterexample { stats, .. } => {
                write!(f, "counterexample after {} paths", stats.paths)
            }
            Self::Incomplete { kind, reason, .. } => {
                write!(f, "incomplete symbolic execution ({kind:?}): {reason}")
            }
            Self::Skipped { reason: Some(reason), .. } => write!(f, "skipped: {reason}"),
            Self::Skipped { reason: None, .. } => f.write_str("skipped"),
        }
    }
}
