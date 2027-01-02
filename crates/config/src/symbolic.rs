//! Configuration for symbolic testing.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// Storage modelling mode for symbolic tests.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SymbolicStorageLayout {
    /// Model Solidity storage layout precisely where the symbolic executor knows the layout shape.
    #[default]
    Solidity,
    /// Treat every storage read as potentially arbitrary symbolic storage.
    Generic,
    /// Treat unwritten symbolic storage reads as zero.
    ZeroInit,
}

/// Pending symbolic path exploration order.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SymbolicExplorationOrder {
    /// Explore pending paths in first-in, first-out order.
    #[default]
    Bfs,
    /// Explore pending paths in last-in, first-out order.
    Dfs,
}

/// When symbolic tests race an integer encoding of solver queries.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SymbolicIntegerEncoding {
    /// Send queries only to the configured solvers.
    Off,
    /// Race the integer encoding of queries against the configured solver.
    #[default]
    Auto,
}

/// Configuration for symbolic testing.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SymbolicConfig {
    /// Whether to run symbolic tests.
    ///
    /// When enabled, `forge test` runs `check*` and `prove*` functions symbolically, and
    /// `invariant*` and `statefulFuzz*` functions explore a bounded symbolic call sequence.
    /// A `PASS` holds only for the modeled EVM surface and the configured bounds, and a
    /// counterexample is reported only after it replays concretely. Symbolic tests need the
    /// configured `solver` installed. The `--symbolic` flag also enables this.
    pub enabled: bool,
    /// Whether to run fuzz tests symbolically and persist the concrete inputs found to the fuzz
    /// corpus.
    ///
    /// The concrete input seeds this and later fuzz campaigns. It is one that fails the test if
    /// the symbolic run finds one. This requires `fuzz.corpus_dir`; without it, seeding is skipped
    /// with a warning.
    pub seed_corpus: bool,
    /// Whether to run fuzz tests symbolically, using existing fuzz corpus entries as
    /// path-priority hints.
    ///
    /// Fuzz tests run as symbolic tests instead of being fuzzed. Up to `corpus_seed_limit`
    /// entries are imported from `fuzz.corpus_dir`; without a corpus directory, the test runs
    /// without imported seeds and a warning is shown.
    pub use_fuzz_corpus: bool,
    /// Maximum number of fuzz corpus entries to import for one symbolic test.
    ///
    /// Applies when `use_fuzz_corpus` is enabled. `0` imports none.
    pub corpus_seed_limit: usize,
    /// Whether to solve for branches recorded in fuzz branch frontier artifacts and add the
    /// results to the corpus.
    ///
    /// For a fuzz test, Forge imports frontiers from `fuzz.frontier_dir`, replays each recorded
    /// one-call seed as a path-priority hint, constrains symbolic execution to flip the captured
    /// comparison, and writes to `fuzz.corpus_dir` only candidates that replay with the expected
    /// concrete outcome. The test fails with the first of them that fails it. For an invariant
    /// test, it imports frontiers from `invariant.frontier_dir`, replays each recorded call
    /// prefix, symbolically solves only the call that reached the comparison, and writes
    /// candidates to `invariant.corpus_dir`. Missing directories skip the seeding with a warning.
    ///
    /// This is an explicit follow-up to a concrete campaign that captured frontiers, not symbolic
    /// work in every fuzz run. Keep `timeout` short to bound iteration, and use `frontier_ids`,
    /// `frontier_pcs`, `frontier_selectors` or a lower `frontier_limit` to spend solver time only
    /// on selected sites.
    pub use_fuzz_frontiers: bool,
    /// Whether invariant frontier seeding first checks if a selected call can break an invariant.
    ///
    /// Enabling this also enables invariant frontier seeding, as `use_fuzz_frontiers` does for
    /// invariant tests. For each selected frontier, Forge replays the concrete call prefix,
    /// symbolically executes the target call, and checks the configured invariant functions from
    /// the resulting state, before separately trying to flip the recorded branch. Without
    /// `afterInvariant`, each invariant function is checked independently; with it, the check
    /// uses the campaign's anchor invariant and hook. Only candidates that reproduce the failure
    /// during concrete replay are persisted. Like invariant frontier seeding, it needs
    /// `invariant.frontier_dir` and `invariant.corpus_dir`.
    ///
    /// An incomplete symbolic search is not a proof that the invariant holds.
    ///
    /// ```toml
    /// [profile.default.symbolic]
    /// use_fuzz_frontiers = true
    /// check_invariant_frontiers = true
    /// ```
    #[serde(default)]
    pub check_invariant_frontiers: bool,
    /// Whether one bounded symbolic solver worker assists a running invariant campaign.
    ///
    /// The worker takes comparisons observed by the first concrete fuzz worker and tries to flip
    /// their branches from the replayed call prefix. The concrete campaign executes the sequences
    /// it returns from setup, with its normal predicate checks, failure reporting, shrinking and
    /// corpus persistence, and they can expose new frontiers during the same campaign. This does
    /// not require `enabled` (the `--symbolic-live` flag also enables it).
    ///
    /// Budgets apply per campaign: `timeout` (30 seconds when unset) limits when new searches
    /// start, while `max_solver_queries` and `frontier_limit` bound solver queries and submitted
    /// frontiers. A zero timeout, query budget or frontier limit disables it. Each search has its
    /// own one-second solver timeout, and an in-flight search can finish after the deadline.
    ///
    /// The worker keeps a backlog of up to 32 frontiers, preferring shorter prefixes; admission
    /// is lossy. At most 1024 calls and 64 KiB of calldata are retained per sequence; longer
    /// sequences are not used. It adds one solver thread to the configured fuzz workers, and
    /// short campaigns can finish before candidates arrive.
    ///
    /// It does not support optimization campaigns or `invariant.call_override`, and solves only
    /// setup-known targets with zero transaction value, keeping the concrete sender. Unsupported
    /// operations and exhausted budgets leave the concrete campaign running. Frontier filters do
    /// not apply. Only the direct solver process is killed on shutdown, with a signal that it
    /// cannot catch, so a wrapper command should replace itself with the solver.
    ///
    /// Live assistance does not prove safety. JSON output reports worker counters under
    /// `symbolic_live`, where `scheduled` counts sequences handed to the campaign, not coverage
    /// gains.
    ///
    /// ```toml
    /// [profile.default.symbolic]
    /// live = true
    /// timeout = 30
    /// max_solver_queries = 10000
    /// frontier_limit = 256
    /// ```
    #[serde(default)]
    pub live: bool,
    /// Maximum number of branch frontiers to import per symbolic run, or to submit per live
    /// campaign.
    ///
    /// Applies to `use_fuzz_frontiers`, `check_invariant_frontiers` and `live`. `0` imports none.
    pub frontier_limit: usize,
    /// Fuzz branch frontier artifact IDs to import.
    ///
    /// Empty means any ID. Non-empty frontier filters combine, so a frontier is imported only if
    /// it matches every non-empty filter (`frontier_ids`, `frontier_pcs`, `frontier_selectors`).
    #[serde(
        default,
        deserialize_with = "crate::deserialize_list",
        skip_serializing_if = "Vec::is_empty"
    )]
    pub frontier_ids: Vec<u64>,
    /// Program counters of fuzz branch frontier comparisons to import.
    ///
    /// Empty means any program counter. Combines with the other frontier filters.
    #[serde(
        default,
        deserialize_with = "crate::deserialize_list",
        skip_serializing_if = "Vec::is_empty"
    )]
    pub frontier_pcs: Vec<usize>,
    /// Calldata selectors of fuzz branch frontiers to import.
    ///
    /// Each entry is a 4-byte hex selector, with or without `0x`, such as `"0x12345678"`; invalid
    /// entries are ignored with a warning. Empty means any selector. Combines with the other
    /// frontier filters.
    #[serde(
        default,
        deserialize_with = "crate::deserialize_list",
        skip_serializing_if = "Vec::is_empty"
    )]
    pub frontier_selectors: Vec<String>,
    /// SMT solver to invoke for symbolic tests.
    ///
    /// Known names are `z3`, `yices`, `cvc5`, `cvc5-int`, `bitwuzla` and `bitwuzla-abs`. Any other
    /// value is treated as the path or name of a z3-compatible executable and invoked with
    /// `-in -smt2`. Use `solver_command` for other command lines or wrapper tools. A nonempty
    /// `solver_command` or `solver_portfolio` takes precedence.
    ///
    /// Custom solver values run local programs when symbolic tests run, including values from
    /// inline `forge-config` or `@custom:halmos` annotations: review solver settings before
    /// running symbolic tests from an untrusted project.
    pub solver: String,
    /// Exact solver command line to invoke, overriding `solver` and `solver_portfolio`.
    ///
    /// The command, such as `"z3 -in -smt2"`, is split into arguments and run directly, not
    /// through a shell. Timeouts kill only the direct solver process, with a signal that it cannot
    /// catch, so a wrapper command should replace itself with the solver. Like `solver`, it runs a
    /// local program.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub solver_command: Option<String>,
    /// Solver names or commands to race in parallel.
    ///
    /// Solvers start in the listed order with staged starts: the first immediately, the second
    /// shortly after if the query is still unresolved, and later ones as rescue solvers. The first
    /// validated `sat` result wins; by default `unsat` is used only once every solver needed to
    /// rule out `sat` has finished (see `solver_portfolio_first_unsat`). A nonempty portfolio
    /// overrides `solver` and is ignored when `solver_command` is set. Entries without whitespace,
    /// quotes or backslashes are resolved like `solver`; others are split into arguments like
    /// `solver_command`, never run through a shell.
    ///
    /// Start with a small portfolio such as `["yices", "z3"]`: broader ones can use more CPU and
    /// be slower when one solver already handles most queries. `dump_smt` prints each solver's
    /// order, launch delay and per-query outcome for comparison.
    #[serde(
        default,
        deserialize_with = "crate::deserialize_list",
        skip_serializing_if = "Vec::is_empty"
    )]
    pub solver_portfolio: Vec<String>,
    /// Whether a configured `solver_portfolio` accepts the first `unsat` result immediately.
    ///
    /// - `false` (default): keeps launching remaining staged solvers after an `unsat` so another
    ///   solver can still cross-check it with a validated `sat` counterexample.
    /// - `true`: the first `unsat` wins immediately, cancels any in-flight solvers and skips
    ///   launching pending ones, unless an earlier solver already returned an invalid `sat` model
    ///   (in which case disagreement still fails the query).
    #[serde(default)]
    pub solver_portfolio_first_unsat: bool,
    /// Whether to race an integer encoding of queries against the configured solver.
    ///
    /// - `off`: queries go only to the configured solver.
    /// - `auto`: a query that the integer encoding covers also goes to z3 on that encoding. For a
    ///   query that multiplies, divides or takes a remainder between symbolic values or uses
    ///   `addmod` or `mulmod`, the integer query starts first; for any other query, it starts only
    ///   once the bit-vector query has run for a short time without an answer, so a query the
    ///   configured solver answers quickly never waits for it. The first `sat` or `unsat` answer
    ///   wins and cancels the other solver, after validating any model it returns; when an integer
    ///   model fails validation and the bit-vector query is `unsat`, the query fails instead.
    ///
    /// The integer encoding is exact: each word becomes an integer in `[0, 2^256)` and wrapping
    /// operators reduce modulo `2^256`, so both queries have the same answers and models. Integer
    /// solving decides many products and quotients, and some comparisons of differences, that
    /// bit-vector solving times out on. The race runs `z3` from `PATH`, is skipped when `z3` is
    /// not installed, and is ignored when `solver_command` or `solver_portfolio` is set. The
    /// `int_encoding_races` and `int_encoding_unsat` result counters record how many queries
    /// raced the integer encoding and how many it decided `unsat`.
    #[serde(default)]
    pub integer_encoding: SymbolicIntegerEncoding,
    /// Solver timeout in seconds.
    ///
    /// It bounds each SMT query, and also the deferred hard-arithmetic solver phase of stateless
    /// tests, all their checks for `loop`, frontier solving, and the whole wall-clock exploration
    /// of a symbolic invariant test before it falls back to fuzzing. Once the solver leaves a
    /// branch of a stateless test undecided, which makes the test incomplete, it also bounds the
    /// rest of that test, starting from the first undecided query, or once a path reaches
    /// `max_depth`, starting there. With `unbounded`, `unbounded_dynamic_lengths` or `cse`, it
    /// bounds the whole wall-clock run of a stateless test from the start, including
    /// counterexample minimization, which then takes at most five seconds; otherwise minimization
    /// takes at most one more timeout. When a stateless test reaches `max_paths` and is rerun with
    /// merged loop exits, the rerun takes one more timeout, or what is left of the running one; in
    /// `forge equivalence`, both passes share the configured timeout. A timeout makes the result
    /// incomplete. `0` removes these limits, except for `live`, where it disables assistance.
    pub timeout: Option<u32>,
    /// Halmos-compatible bound on loop iterations per path.
    ///
    /// Iterations, which include recursive calls, are counted per loop and calling context, and
    /// the count starts over in each nested call and in each call of an invariant sequence,
    /// including the invariant checks. Only iterations in which the path forks count, so a loop
    /// with a constant number of iterations is not bounded unless its body branches on symbolic
    /// values. Paths that would iterate further are dropped, which makes the result incomplete
    /// unless other paths run the code behind the loop and both arms of the branches in it. A
    /// `PASS` then covers only the explored iterations. When unset, loops are bounded only by
    /// `max_depth`. Setting it disables the merged-loop-exit rerun described under `max_paths`.
    #[serde(default, rename = "loop", skip_serializing_if = "Option::is_none")]
    pub loop_bound: Option<u32>,
    /// Halmos-compatible alias for `max_depth`, which it overrides when set, unless the test sets
    /// `max_depth` inline.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub depth: Option<u32>,
    /// Halmos-compatible alias for `max_paths`, which it overrides when set, unless the test sets
    /// `max_paths` inline.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub width: Option<u32>,
    /// Maximum number of opcodes to execute along one symbolic path.
    ///
    /// A path that reaches it is dropped, which makes the result incomplete unless another path
    /// has a counterexample. `depth` overrides it when set.
    pub max_depth: u32,
    /// Maximum number of symbolic paths to explore per test.
    ///
    /// It also caps how many calldata shapes dynamic length sets expand into. Exceeding it makes
    /// the result incomplete, except that a stateless test or `forge equivalence` check that
    /// reached a symbolic branch of a stack-only loop is rerun once with the paths that leave such
    /// loops through their exit merged into one path per loop entry; the rerun's result is
    /// reported only when it proves the property or finds a counterexample candidate. `width`
    /// overrides it when set.
    pub max_paths: u32,
    /// Maximum number of calls in a bounded symbolic invariant sequence.
    ///
    /// A `PASS` covers only sequences up to this length; deeper sequences are not explored and
    /// not reported as incomplete. Ignored when `inductive` is enabled.
    pub invariant_depth: u32,
    /// Whether to prove stateful invariants unboundedly by `k`-induction.
    ///
    /// When enabled, `invariant*` and `statefulFuzz*` functions run a 2-phase inductive proof:
    /// a concrete base case covering depths `0..inductive_k - 1` from `setUp()`, followed by a
    /// `k`-step inductive step starting from an arbitrary invariant-satisfying symbolic pre-state.
    /// A `PASS` proves the invariant holds for all transaction counts within the modeled EVM
    /// surface and configured path, depth, solver-query, and calldata bounds. The
    /// `--symbolic-inductive` flag also enables this.
    #[serde(default)]
    pub inductive: bool,
    /// Induction depth `k` used when `inductive` is enabled.
    ///
    /// `1` proves 1-inductive invariants (base case at depth `0`, 1-step inductive transition).
    /// Larger values verify bounded depths `0..k - 1` from `setUp()` and assume the invariant
    /// holds across `k` consecutive transitions from an arbitrary pre-state. Values below `1`
    /// report an incomplete run. The `--symbolic-inductive-k` flag also sets this.
    ///
    /// Block environment fields, such as the timestamp and number, are symbolic in the pre-state
    /// and stay fixed across the `k` transitions unless a call changes them with a cheatcode, as
    /// in a concrete campaign without `max_time_delay` or `max_block_delay`. Results with `k >= 2`
    /// list this as the `fixed_block_env` semantic assumption, which does not make them
    /// incomplete.
    #[serde(default = "default_inductive_k")]
    pub inductive_k: u32,
    /// Order in which pending symbolic paths are explored.
    ///
    /// It only changes which queued path runs next, not path or solver limits or portfolio
    /// scheduling.
    ///
    /// - `bfs`: breadth-first, oldest pending path first.
    /// - `dfs`: depth-first, newest pending path first.
    #[serde(default)]
    pub exploration_order: SymbolicExplorationOrder,
    /// Maximum number of solver queries per symbolic test.
    ///
    /// Reaching it makes the result incomplete. For `live`, it is the budget for the whole
    /// campaign.
    pub max_solver_queries: u32,
    /// Length used for a dynamic ABI input when no other length setting applies.
    ///
    /// Dynamic inputs (`bytes`, `string` and dynamic arrays) take one of a bounded set of lengths.
    /// Lengths resolve in this order: `dynamic_lengths`, then `default_array_lengths` or
    /// `default_bytes_lengths`, then `array_lengths`, then this value.
    pub default_dynamic_length: u32,
    /// Maximum length allowed for a symbolic dynamic ABI input.
    ///
    /// A configured length above it is a configuration error.
    pub max_dynamic_length: u32,
    /// Positional lengths for dynamic ABI inputs, applied in ABI traversal order.
    ///
    /// Each entry is the length of the next dynamic leaf, in deterministic ABI pre-order, that
    /// `dynamic_lengths`, `default_array_lengths` and `default_bytes_lengths` did not set. Extra
    /// entries that no dynamic leaf uses are a configuration error.
    ///
    /// ```solidity
    /// /// forge-config: default.symbolic.array_lengths = [3]
    /// function check_bytes(bytes memory data) external pure {}
    /// ```
    #[serde(deserialize_with = "crate::deserialize_list")]
    pub array_lengths: Vec<u32>,
    /// Sets of lengths for dynamic ABI inputs, keyed by ABI argument name or generated symbolic
    /// name.
    ///
    /// Keys are argument names, array elements and struct members of them such as `"data[1]"` and
    /// `"order.data"`, or generated names such as `calldata_0`. Each value is a set of lengths,
    /// such as `{ data = [3] }`; every length becomes a separate calldata shape, and nested
    /// dynamic values explore the cross product. These lengths take precedence over every other
    /// length setting.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub dynamic_lengths: BTreeMap<String, Vec<u32>>,
    /// Set of lengths for dynamic ABI arrays without a `dynamic_lengths` entry.
    ///
    /// Each length becomes a separate calldata shape. When empty, `array_lengths` and then
    /// `default_dynamic_length` apply.
    #[serde(
        default,
        deserialize_with = "crate::deserialize_list",
        skip_serializing_if = "Vec::is_empty"
    )]
    pub default_array_lengths: Vec<u32>,
    /// Set of lengths for ABI `bytes` and `string` values without a `dynamic_lengths` entry.
    ///
    /// Each length becomes a separate calldata shape. When empty, `array_lengths` and then
    /// `default_dynamic_length` apply.
    #[serde(
        default,
        deserialize_with = "crate::deserialize_list",
        skip_serializing_if = "Vec::is_empty"
    )]
    pub default_bytes_lengths: Vec<u32>,
    /// Whether dynamic ABI inputs use symbolic lengths instead of fixed-length expansion.
    ///
    /// When enabled, top-level dynamic `bytes`, `string`, and 1D dynamic primitive arrays
    /// (`uint256[]`, `address[]`, `bytes32[]`, and similar) are modeled as a single
    /// symbolic-length calldata shape backed by SMT arrays, instead of eagerly expanding
    /// `default_dynamic_length` or `array_lengths`. `max_calldata_bytes` caps the calldata size
    /// unless `unbounded` is also enabled, which leaves only the 64-bit range of ABI lengths and
    /// offsets as a limit. Explicit per-argument `dynamic_lengths`, `default_array_lengths`,
    /// `default_bytes_lengths`, and `array_lengths` overrides still take precedence when set. The
    /// `--symbolic-unbounded-abi` flag also enables this.
    #[serde(default)]
    pub unbounded_dynamic_lengths: bool,
    /// Maximum size of symbolic calldata, in bytes.
    ///
    /// Generated calldata larger than this, and symbolic-size data copies above it during
    /// execution, are unsupported and make the result incomplete. It does not cap inputs that
    /// `unbounded_dynamic_lengths` models with symbolic lengths when `unbounded` is also enabled.
    pub max_calldata_bytes: u32,
    /// Whether a symbolic call target may always be an address other than a known contract.
    ///
    /// Concrete call targets, and symbolic targets constrained to known deployed contracts or
    /// active precompiles, are always supported. A symbolic target that may be any other address
    /// is modeled as a successful call to an empty account with no code. By default, it makes the
    /// result incomplete if the call sends value, a fork is active, or the chain is an Arbitrum
    /// chain. When enabled, it is modeled there as well, including the value transfer for `CALL`;
    /// arbitrary unknown code is still not modeled.
    pub symbolic_call_targets: bool,
    /// Whether to print each SMT-LIB query to standard error before invoking the solver.
    ///
    /// With a `solver_portfolio`, it also prints each solver's order, launch delay and per-query
    /// outcome.
    pub dump_smt: bool,
    /// How symbolic tests model storage they have not written.
    ///
    /// - `solidity`: reads at concrete slots use the existing state; a read of an unwritten slot
    ///   at a symbolic key returns any slot the account already has, such as those `setUp` wrote,
    ///   or else an unknown value.
    /// - `generic`: every storage read may return an arbitrary value, as if
    ///   `vm.setArbitraryStorage` applied to every account.
    /// - `zero_init`: like `solidity`, but a read of an unwritten slot at a symbolic key returns
    ///   zero. Use it for aggregate ghost variables that start from zero.
    ///
    /// Proofs that involve unknown existing storage hold only under the selected layout.
    pub storage_layout: SymbolicStorageLayout,
    /// Whether to enforce strict unbounded proof mode.
    ///
    /// When enabled, `PASS` is only reported when no execution path was silently truncated by
    /// `loop`, scoped to fixed dynamic ABI or helper lengths, bounded by `invariant_depth`, or
    /// modeled with unsound fallbacks such as empty-account unknown external call targets. Any
    /// such soundness boundary reports `Incomplete` instead of `PASS`, while confirmed
    /// counterexamples are still reported normally. The `--symbolic-unbounded` flag also enables
    /// this.
    #[serde(default)]
    pub unbounded: bool,
    /// Whether to summarize callees once and reuse symbolic summaries at call sites.
    ///
    /// When enabled, external calls (`CALL`, `STATICCALL`, `DELEGATECALL`, and `CALLCODE`) to
    /// known concrete contracts with a concrete 4-byte selector and concrete calldata length run
    /// inline the first time. The second matching call summarizes the callee into an exact
    /// transition relation over its bytecode, which that call and every later one instantiate.
    /// Callees that cannot be cleanly summarized (for example, because they use cheatcodes,
    /// contract creation, selfdestruct, un-summarized external calls, or exceed exploration
    /// bounds) fall back to inline symbolic execution. The `--symbolic-cse` flag also enables
    /// this.
    #[serde(default)]
    pub cse: bool,
}

impl Default for SymbolicConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            seed_corpus: false,
            use_fuzz_corpus: false,
            corpus_seed_limit: 32,
            use_fuzz_frontiers: false,
            check_invariant_frontiers: false,
            live: false,
            frontier_limit: 256,
            frontier_ids: Vec::new(),
            frontier_pcs: Vec::new(),
            frontier_selectors: Vec::new(),
            solver: "z3".to_string(),
            solver_command: None,
            solver_portfolio: Vec::new(),
            solver_portfolio_first_unsat: false,
            integer_encoding: SymbolicIntegerEncoding::default(),
            timeout: Some(30),
            loop_bound: None,
            depth: None,
            width: None,
            max_depth: 100_000,
            max_paths: 1_024,
            invariant_depth: 10,
            inductive: false,
            inductive_k: default_inductive_k(),
            exploration_order: SymbolicExplorationOrder::default(),
            max_solver_queries: 10_000,
            default_dynamic_length: 2,
            max_dynamic_length: 256,
            array_lengths: Vec::new(),
            dynamic_lengths: BTreeMap::new(),
            default_array_lengths: Vec::new(),
            default_bytes_lengths: Vec::new(),
            unbounded_dynamic_lengths: false,
            max_calldata_bytes: 4_096,
            symbolic_call_targets: false,
            dump_smt: false,
            storage_layout: SymbolicStorageLayout::Solidity,
            unbounded: false,
            cse: false,
        }
    }
}

impl SymbolicConfig {
    /// Returns the effective per-path opcode depth limit used by the symbolic executor.
    ///
    /// The Halmos-compatible `depth` alias takes precedence over `max_depth` so inline
    /// compatibility annotations and native Foundry config resolve to one internal limit.
    pub fn execution_depth(&self) -> u32 {
        self.depth.unwrap_or(self.max_depth)
    }

    /// Returns the effective symbolic path width limit used by the symbolic executor.
    ///
    /// The Halmos-compatible `width` alias takes precedence over `max_paths` so both
    /// configuration spellings feed the same path exploration budget.
    pub fn path_width(&self) -> u32 {
        self.width.unwrap_or(self.max_paths)
    }
}

const fn default_inductive_k() -> u32 {
    1
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_exploration_order_defaults_to_bfs() {
        let value = serde_json::json!({
            "enabled": false,
            "seed_corpus": false,
            "use_fuzz_corpus": false,
            "corpus_seed_limit": 32,
            "use_fuzz_frontiers": false,
            "frontier_limit": 256,
            "frontier_ids": [],
            "frontier_pcs": [],
            "frontier_selectors": [],
            "solver": "z3",
            "timeout": 30,
            "max_depth": 100000,
            "max_paths": 1024,
            "invariant_depth": 10,
            "max_solver_queries": 10000,
            "default_dynamic_length": 2,
            "max_dynamic_length": 256,
            "array_lengths": [],
            "max_calldata_bytes": 4096,
            "symbolic_call_targets": false,
            "dump_smt": false,
            "storage_layout": "solidity"
        });

        let config: SymbolicConfig = serde_json::from_value(value).unwrap();

        assert_eq!(config.exploration_order, SymbolicExplorationOrder::Bfs);
        assert_eq!(config.integer_encoding, SymbolicIntegerEncoding::Auto);
        assert!(!config.live);
        assert!(!config.unbounded);
        assert!(!config.unbounded_dynamic_lengths);
        assert!(!config.inductive);
        assert_eq!(config.inductive_k, 1);
        assert!(!config.cse);
    }
}
