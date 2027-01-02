use alloy_primitives::{Address, address, hex};
use std::time::Duration;

// HD wallet key derivation
pub(crate) const DEFAULT_DERIVATION_PATH_PREFIX: &str = "m/44'/60'/0'/0/";
pub(crate) const MAX_REMEMBER_KEYS: u32 = 64;
/// Address of the Halmos-style symbolic VM helpers (`svm.*`).
pub const SYMBOLIC_VM_COMPAT_ADDRESS: Address =
    address!("0xF3993A62377BCd56AE39D773740A5390411E8BC9");

/// The address of Forge's default caller is the hash of these bytes.
pub(crate) const DEFAULT_CALLER_PREIMAGE: &[u8] = b"foundry default caller";
/// The addresses of the other accounts that Forge installs are the hashes of these bytes.
pub(crate) const FORGE_ACCOUNT_PREIMAGES: [&[u8]; 3] = [
    b"hevm cheat code",
    b"foundry library deployer",
    // The public key of the account that deploys the default CREATE2 factory.
    &hex!(
        "0a98b1acb38ed9cd8d0e8f1f03b1588bae140586f8a8049197b65013a3c17690"
        "151ae422e3fdfb26be2e6a4465b1f9cf5c26a5635109929a0d0a11734124d50a"
    ),
];
/// Account whose first transaction deploys the history contract of EIP-2935.
pub(crate) const HISTORY_DEPLOYER: Address = address!("0x3462413Af4609098e1E27A490f554f260213D685");

// Symbolic exponentiation limits
pub(crate) const SYMBOLIC_EXP_CONCRETE_EXPONENT_LIMIT: u64 = 32;
pub(crate) const CONCRETE_BASE_SYMBOLIC_EXPONENT_LIMIT: u64 = 256;

// ABI encoding lengths
pub(crate) const ERROR_DATA_MIN_LEN: usize = 68; // selector (4) + offset (32) + length (32)
/// Maximum byte length materialized for an unbounded symbolic ABI input during concrete replay.
pub(crate) const MAX_UNBOUNDED_REPLAY_BYTES: usize = 1024 * 1024;
/// Divisor tying the per-input dynamic length bound `L = memory_limit / 16` to the configured EVM
/// `memory_limit` in strict `--symbolic-unbounded --symbolic-unbounded-abi` mode.
pub(crate) const UNBOUNDED_ABI_MEMORY_LIMIT_DIVISOR: u64 = 16;
/// Preferred witness byte length for unbounded symbolic `bytes`/`string` inputs.
pub(crate) const UNBOUNDED_BYTES_WITNESS_PREF_LEN: usize = 64;
/// Preferred witness element length for unbounded symbolic dynamic arrays.
pub(crate) const UNBOUNDED_ARRAY_WITNESS_PREF_LEN: usize = 16;
/// Maximum statically-bounded length allowed for symbolic-length `KECCAK256` on unbounded buffers.
pub(crate) const MAX_SYMBOLIC_KECCAK_BOUND: usize = 256;

// `svm.createCalldata` fallback calldata: a selector and the 1024 arbitrary bytes Halmos uses.
pub(crate) const CREATE_CALLDATA_FALLBACK_LEN: usize = 4 + 1024;

// Precompile address layout
pub(crate) const PRECOMPILE_ADDRESS_LEADING_ZEROS: usize = 19;

// EIP-7823 modexp input length limit in bytes, enforced from Osaka.
pub(crate) const MODEXP_INPUT_SIZE_LIMIT: usize = 1024;

// Native stack reserved for nested call frames, which the EVM allows up to its call depth
// limit.
pub(crate) const CALL_FRAME_STACK_RED_ZONE: usize = 1024 * 1024;
pub(crate) const CALL_FRAME_STACK_GROWTH: usize = 8 * 1024 * 1024;

// Native stack reserved for recursive walks over expressions, which can nest deeper than the stack
// of a thread allows. The red zone leaves room for the walks that a visit limit bounds, which do
// not grow the stack.
pub(crate) const EXPR_WALK_STACK_RED_ZONE: usize = 1024 * 1024;
pub(crate) const EXPR_WALK_STACK_GROWTH: usize = 8 * 1024 * 1024;

// Solver subprocess supervision.
/// How often a wait on a solver checks for cancellation. The winner of a race waits for the loser
/// to stop, so this adds to the time of every raced query.
pub(crate) const SOLVER_CANCEL_CHECK_INTERVAL: Duration = Duration::from_millis(5);
/// How long a solver that closed its output may take to report its error and exit.
pub(crate) const SOLVER_EXIT_GRACE: Duration = Duration::from_millis(50);
/// Bytes of a query that an empty pipe to a solver takes at once, on every supported system.
pub(crate) const SOLVER_PIPE_CAPACITY: usize = 16 * 1024;
/// How long to wait for the end of a write to a solver that has read the query or exited.
pub(crate) const SOLVER_WRITE_GRACE: Duration = Duration::from_secs(1);

// Portfolio scheduler launch delays.
pub(crate) const SECOND_PORTFOLIO_SOLVER_DELAY: Duration = Duration::from_millis(100);
pub(crate) const RESCUE_PORTFOLIO_SOLVER_DELAY: Duration = Duration::from_millis(500);
/// How long the z3 session alone gets on a linear query before the integer encoding races it.
pub(crate) const LINEAR_SESSION_TIMEOUT_MS: u32 = 500;

// Portfolio scheduler tuning
pub(crate) const PORTFOLIO_SCHEDULER_HISTORY: usize = 8;
pub(crate) const PORTFOLIO_SCHEDULER_MIN_RECENCY_WEIGHT: i64 = 1;
pub(crate) const PORTFOLIO_SCHEDULER_SPEED_BONUS_CAP_MS: u128 = 100;
pub(crate) const PORTFOLIO_SCHEDULER_MAX_SPEED_BONUS: i64 = 100;

// Solver query cache limits
pub(crate) const SYMBOLIC_SOLVER_SAT_CACHE_MAX_ENTRIES: usize = 4096;
/// The SAT cache still takes the results of witnesses, refutations and queries up to this size.
pub(crate) const SYMBOLIC_SOLVER_DECIDED_CACHE_MAX_ENTRIES: usize =
    2 * SYMBOLIC_SOLVER_SAT_CACHE_MAX_ENTRIES;
pub(crate) const SYMBOLIC_SOLVER_MODEL_CACHE_MAX_ENTRIES: usize = 512;

// Bounded witness search limits.
pub(crate) const HARD_ARITH_FALLBACK_MAX_VARS: usize = 5;
/// Preferred witness search size; a miss within it, and in the wide retry, defers instead of
/// asking the solver.
pub(crate) const HARD_ARITH_DEFER_MAX_VARS: usize = 4;
pub(crate) const HARD_ARITH_FALLBACK_MAX_ASSIGNMENTS: usize = 50_000;
/// Budget for retrying a missed preferred selection with up to `HARD_ARITH_FALLBACK_MAX_VARS`.
pub(crate) const HARD_ARITH_FALLBACK_RETRY_MAX_ASSIGNMENTS: usize = 10_000;
/// Expression nodes one witness search may charge for checking partial assignments, so the cost
/// of a search does not grow with the size of its constraints.
///
/// Each check is charged the full size of every constraint it evaluates. Evaluation only follows
/// the taken branch of a selection, so the work is usually far smaller than the charge.
pub(crate) const HARD_ARITH_FALLBACK_MAX_CHECK_VISITS: usize = 1 << 23;
/// Expression nodes one witness search may visit while completing and seeding candidate models.
pub(crate) const HARD_ARITH_FALLBACK_MAX_SUPPORT_VISITS: usize = 1 << 21;
/// Check visit budget for the wide retry.
pub(crate) const HARD_ARITH_FALLBACK_RETRY_MAX_CHECK_VISITS: usize =
    HARD_ARITH_FALLBACK_MAX_CHECK_VISITS / 4;
/// Support visit budget for the wide retry.
pub(crate) const HARD_ARITH_FALLBACK_RETRY_MAX_SUPPORT_VISITS: usize =
    HARD_ARITH_FALLBACK_MAX_SUPPORT_VISITS / 4;
pub(crate) const FALLBACK_MODEL_MAX_VARS: usize = 5;
pub(crate) const FALLBACK_MODEL_MAX_CANDIDATES_PER_VAR: usize = 24;
pub(crate) const FALLBACK_MODEL_MAX_ASSIGNMENTS: usize =
    FALLBACK_MODEL_MAX_CANDIDATES_PER_VAR * FALLBACK_MODEL_MAX_CANDIDATES_PER_VAR;
/// Word nodes the single-variable candidate sweep may evaluate, counting each candidate as the
/// size of the constraints, so a large constraint without a witness falls through to the solver.
/// A truncated miss over hard arithmetic may defer the branch, as a multi-variable path does.
pub(crate) const FALLBACK_SINGLE_VAR_MAX_NODE_EVALS: usize = 1 << 22;
/// Single-variable candidates built from constant division chains, tried before the generic
/// portfolio.
pub(crate) const FALLBACK_MODEL_MAX_DIVISOR_CANDIDATES: usize = 512;
/// Maximum threshold/scale combinations, including those that overflow or yield duplicates.
pub(crate) const FALLBACK_MODEL_MAX_DIVISOR_COMBINATIONS: usize = 4096;
/// Smallest and largest constants each used as division chain thresholds when a query has more
/// than twice as many.
pub(crate) const FALLBACK_MODEL_DIVISOR_THRESHOLDS_PER_END: usize = 8;
/// Check visit budget for the bounded search of easy constraints.
pub(crate) const FALLBACK_MODEL_MAX_CHECK_VISITS: usize = HARD_ARITH_FALLBACK_MAX_CHECK_VISITS;
/// Support visit budget for the bounded search of easy constraints.
pub(crate) const FALLBACK_MODEL_MAX_SUPPORT_VISITS: usize = HARD_ARITH_FALLBACK_MAX_SUPPORT_VISITS;
