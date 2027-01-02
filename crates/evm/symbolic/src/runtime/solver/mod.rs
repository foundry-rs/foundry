//! Solver orchestration, query scheduling, caching, and model validation.

use super::*;
use std::{
    collections::BTreeSet,
    io::Read,
    ops::ControlFlow,
    path::Path,
    process::{Child, ChildStdin},
    sync::{
        OnceLock, PoisonError,
        mpsc::{self, Receiver, RecvTimeoutError},
    },
};
use wait_timeout::ChildExt;

mod chc;
mod congruence;
mod fallback;
mod normalize;
mod reasoning;
mod smt;
mod storage;

pub(crate) use chc::{ChcBadQuery, ChcProblem, ChcResult, ChcTransition};

use congruence::{BrokenHashPairs, CongruencePlan};
use fallback::{checked_mul_guard_branch_model, hard_arith_fallback_first_vars};
use normalize::{
    NormalizationCache, constraints_are_directly_unsat, normalize_constraints_for_solver_cached,
    sorted_bool_exprs_are_subset,
};
use reasoning::{CheckedXorResult, checked_xor_result, product_monotonic_unsat_normalized};
use smt::{has_nonlinear_arithmetic, write_int_query, write_smt_assertions};
use storage::{
    MAX_STORAGE_CEGAR_ROUNDS, StorageConsistencyPlan, find_root, has_cross_group_storage_aliases,
    link_aliasing_storage_groups, model_storage_consistent, union_roots,
};

pub(crate) use fallback::{
    fallback_bounded_model, fallback_single_var_model, hard_arith_fallback_model,
};
pub(crate) use storage::{StorageRead, collect_storage_reads};

const SOLVER_QUERY_END: &str = "foundry-query-complete";
/// Up to this many models, the values of one more merged arm are joined with those of each.
const MAX_JOINED_ARM_MODELS: usize = 1 << 6;

/// Errors that arise when parsing or constructing solver commands from configuration.
#[derive(Debug, thiserror::Error)]
pub(crate) enum SolverConfigError {
    /// The command string parsed to an empty argv.
    #[error("symbolic solver command is empty")]
    EmptyCommand,
    /// The command string contains invalid shell quoting.
    #[error("invalid shell quoting in symbolic solver command")]
    InvalidShellQuoting,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) enum SolverOutcome {
    Cancelled,
    Error,
    NotStarted,
    SatAfterWinner,
    SatInvalid,
    SatValid,
    TimeoutOrUnknown,
    Unknown,
    UnknownAfterWinner,
    Unsat,
    UnsatAfterWinner,
    Unexpected,
}

impl fmt::Display for SolverOutcome {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Cancelled => "cancelled",
            Self::Error => "error",
            Self::NotStarted => "not-started",
            Self::SatAfterWinner => "sat-after-winner",
            Self::SatInvalid => "sat-invalid",
            Self::SatValid => "sat-valid",
            Self::TimeoutOrUnknown => "timeout-or-unknown",
            Self::Unknown => "unknown",
            Self::UnknownAfterWinner => "unknown-after-winner",
            Self::Unsat => "unsat",
            Self::UnsatAfterWinner => "unsat-after-winner",
            Self::Unexpected => "unexpected",
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum GroupSplitMode {
    /// Split syntactically first; when cross-group storage aliases exist, partition into
    /// storage-coupled components and let each component try syntactic witness union before
    /// falling back to a coupled solve.
    All,
    /// Already one storage-coupled component: try syntactic sub-groups for fast UNSAT or a
    /// storage-consistent witness union, then fall through to a single coupled solve.
    SyntacticWitnesses,
    /// Do not split further.
    None,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum BranchFeasibility {
    Sat,
    Unsat,
    NeedsSolver,
}

impl BranchFeasibility {
    const fn into_result(self) -> Result<bool, SymbolicError> {
        match self {
            Self::Sat => Ok(true),
            Self::Unsat => Ok(false),
            Self::NeedsSolver => Err(SymbolicError::SolverUnknown),
        }
    }
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct SolverCommand {
    program: String,
    args: Vec<String>,
    display: String,
    smt_timeout: bool,
    /// Whether this built-in solver command can be kept alive across queries with `(reset)`.
    persistent_session: bool,
    /// Whether this command receives the integer (`QF_NIA`) encoding of queries with nonlinear
    /// arithmetic instead of their bit-vector query.
    int_encoding: bool,
}

impl SolverCommand {
    /// Constructs a solver command from a program plus arguments.
    pub(crate) fn new(parts: Vec<String>, smt_timeout: bool) -> Result<Self, SolverConfigError> {
        let mut parts = parts.into_iter();
        let Some(program) = parts.next().filter(|part| !part.is_empty()) else {
            return Err(SolverConfigError::EmptyCommand);
        };
        let args = parts.collect::<Vec<_>>();
        let display = std::iter::once(program.as_str())
            .chain(args.iter().map(String::as_str))
            .collect::<Vec<_>>()
            .join(" ");
        Ok(Self {
            program,
            args,
            display,
            smt_timeout,
            persistent_session: false,
            int_encoding: false,
        })
    }

    /// Returns whether this is z3 itself with its default arguments.
    fn is_plain_z3(&self) -> bool {
        self.program == "z3" && self.args == ["-in", "-smt2"]
    }

    /// Returns whether this runs an executable named z3, from any directory and with any arguments.
    fn is_z3(&self) -> bool {
        Path::new(&self.program).file_stem().is_some_and(|name| name == "z3")
    }

    /// Returns whether this is bitwuzla with standard model-producing arguments.
    fn is_plain_bitwuzla(&self) -> bool {
        self.program == "bitwuzla"
            && (self.args == ["--produce-models"]
                || self.args == ["--produce-models", "--abstraction"])
    }

    /// Returns whether this solver command can be kept alive across queries with `(reset)`.
    fn supports_session(&self) -> bool {
        if !self.persistent_session {
            return false;
        }
        (self.smt_timeout && self.is_plain_z3())
            || (self.is_plain_bitwuzla() && bitwuzla_supports_session())
    }
}

pub(crate) struct SmtLibSubprocessSolver {
    commands: Result<Vec<SolverCommand>, SolverConfigError>,
    timeout: Option<u32>,
    /// One timeout after the first query of the current call that the solver left undecided.
    /// Queries of the same call, such as for other constraint groups or refinement rounds, then
    /// share that time, and past it the call is undecided as well.
    unknown_deadline: Option<Instant>,
    max_queries: usize,
    queries: usize,
    shared_queries: usize,
    dump_smt: bool,
    portfolio_scheduler: PortfolioScheduler,
    heuristic_witnesses: usize,
    replayable_storage: SymbolicVars,
    normalization_cache: NormalizationCache,
    sat_cache: HashMap<Vec<SymBoolExpr>, bool>,
    /// Unsat constraint sets indexed by one anchor conjunct (the one with the smallest bucket at
    /// insertion time) so subset lookups only inspect sets sharing a conjunct with the query.
    unsat_by_anchor: HashMap<SymBoolExpr, Vec<Vec<SymBoolExpr>>>,
    unsat_index_entries: usize,
    model_cache: HashMap<Vec<SymBoolExpr>, SymbolicModel>,
    /// The solver's last model that only the values of real hashes refute.
    refuted_model: Option<SymbolicModel>,
    /// Joins the models of the constraint groups that the current call finds satisfiable.
    witness: SymbolicModel,
    /// Normalized constraint sets on which the hard-arithmetic witness search found nothing.
    hard_arith_fallback_misses: HashSet<Vec<SymBoolExpr>>,
    /// Whether a query of this run was undecided with its symbolic-length hash axioms. Later ones
    /// then go without them instead of waiting again.
    skip_symbolic_len_axioms: bool,
    broken_hash_pairs: BrokenHashPairs,
    /// Monotonic counter incremented whenever `sat_cache` or `broken_hash_pairs` changes so
    /// parallel predicate workers only receive cache snapshots when new solver facts exist.
    sat_cache_generation: u64,
    sat_queries: usize,
    model_queries: usize,
    sat_cache_hits: usize,
    model_cache_hits: usize,
    smt_queries: usize,
    solver_time: Duration,
    smt_input_bytes: u64,
    smt_max_query_bytes: u64,
    smt_build_time: Duration,
    smt_max_query_time: Duration,
    sessions: HashMap<String, Vec<SolverSession>>,
    /// Whether a configured portfolio lets the first `unsat` win immediately instead of waiting
    /// for every solver to finish cross-checking it.
    portfolio_first_unsat: bool,
    /// Whether queries with nonlinear arithmetic also race the integer encoding, from
    /// `integer_encoding = "auto"` without a configured portfolio or command.
    race_int_encoding: bool,
    int_encoding_races: usize,
    int_encoding_unsat: usize,
}

/// Shareable snapshot of a solver's SAT/UNSAT cache and stated broken hash pairs for parallel
/// predicate workers.
pub(crate) struct SolverCacheSnapshot {
    entries: Vec<(Vec<SymBoolExpr>, bool)>,
    broken_hash_pairs: BrokenHashPairs,
}

impl SmtLibSubprocessSolver {
    /// Constructs a subprocess solver from Foundry symbolic config.
    pub(crate) fn from_config(config: &SymbolicConfig) -> Self {
        // A configured portfolio keeps its own `unsat` policy, so the race only joins the single
        // configured solver.
        let race_int_encoding = config.integer_encoding == SymbolicIntegerEncoding::Auto
            && config.solver_command.as_deref().is_none_or(str::is_empty)
            && config.solver_portfolio.is_empty();
        Self {
            commands: solver_commands_for_config(config),
            timeout: config.timeout,
            unknown_deadline: None,
            max_queries: config.max_solver_queries as usize,
            queries: 0,
            shared_queries: 0,
            dump_smt: config.dump_smt,
            portfolio_scheduler: PortfolioScheduler::default(),
            heuristic_witnesses: 0,
            replayable_storage: SymbolicVars::default(),
            normalization_cache: NormalizationCache::default(),
            sat_cache: HashMap::default(),
            unsat_by_anchor: HashMap::default(),
            unsat_index_entries: 0,
            model_cache: HashMap::default(),
            refuted_model: None,
            witness: SymbolicModel::default(),
            hard_arith_fallback_misses: HashSet::default(),
            skip_symbolic_len_axioms: false,
            broken_hash_pairs: BrokenHashPairs::default(),
            sat_cache_generation: 0,
            sat_queries: 0,
            model_queries: 0,
            sat_cache_hits: 0,
            model_cache_hits: 0,
            smt_queries: 0,
            solver_time: Duration::ZERO,
            smt_input_bytes: 0,
            smt_max_query_bytes: 0,
            smt_build_time: Duration::ZERO,
            smt_max_query_time: Duration::ZERO,
            sessions: HashMap::default(),
            portfolio_first_unsat: config.solver_portfolio_first_unsat,
            race_int_encoding,
            int_encoding_races: 0,
            int_encoding_unsat: 0,
        }
    }

    /// Returns solver counters collected by this backend.
    pub(crate) fn stats(&self) -> SymbolicStats {
        let millis = |time: Duration| time.as_millis().try_into().unwrap_or(u64::MAX);
        SymbolicStats {
            paths: 0,
            solver_queries: self.queries,
            smt_queries: self.smt_queries,
            sat_queries: self.sat_queries,
            model_queries: self.model_queries,
            sat_cache_hits: self.sat_cache_hits,
            model_cache_hits: self.model_cache_hits,
            heuristic_witnesses: self.heuristic_witnesses,
            solver_time_ms: millis(self.solver_time),
            smt_input_bytes: self.smt_input_bytes,
            smt_max_query_bytes: self.smt_max_query_bytes,
            smt_build_time_ms: millis(self.smt_build_time),
            smt_max_query_time_ms: millis(self.smt_max_query_time),
            int_encoding_races: self.int_encoding_races,
            int_encoding_unsat: self.int_encoding_unsat,
            used_default_length: false,
            summaries_built: 0,
            summary_hits: 0,
        }
    }

    /// Clears cached expression keys and solver experience tied to a previous symbolic context.
    pub(crate) fn clear_context_caches(&mut self) {
        self.normalization_cache.clear();
        self.sat_cache.clear();
        self.unsat_by_anchor.clear();
        self.unsat_index_entries = 0;
        self.model_cache.clear();
        self.hard_arith_fallback_misses.clear();
        self.skip_symbolic_len_axioms = false;
        self.broken_hash_pairs.clear();
        self.sat_cache_generation = self.sat_cache_generation.wrapping_add(1);
    }

    /// Returns a monotonic generation counter for `sat_cache` and `broken_hash_pairs` changes.
    pub(crate) const fn sat_cache_generation(&self) -> u64 {
        self.sat_cache_generation
    }

    /// Moves live persistent solver sessions out so a capped worker pool can reuse one session per
    /// worker thread across batched predicates.
    pub(crate) fn take_sessions(&mut self) -> HashMap<String, Vec<SolverSession>> {
        std::mem::take(&mut self.sessions)
    }

    /// Installs persistent solver sessions borrowed from a worker thread.
    pub(crate) fn set_sessions(&mut self, sessions: HashMap<String, Vec<SolverSession>>) {
        self.sessions = sessions;
    }

    /// Accounts for shared handler solver queries against this predicate solver's query budget
    /// without double-counting them in [`Self::stats`].
    pub(crate) const fn set_shared_queries(&mut self, shared_queries: usize) {
        self.shared_queries = shared_queries;
    }

    /// Snapshots cached SAT/UNSAT results and stated broken hash pairs so parallel predicate
    /// workers inherit handler solver cache hits safely. UNSAT entries are ordered shortest-first
    /// so minimal cores index before supersets.
    pub(crate) fn sat_cache_snapshot(&self) -> SolverCacheSnapshot {
        let mut entries = self.sat_cache.iter().map(|(k, &v)| (k.clone(), v)).collect::<Vec<_>>();
        entries.sort_unstable_by_key(|(key, sat)| (*sat, key.len()));
        SolverCacheSnapshot { entries, broken_hash_pairs: self.broken_hash_pairs.clone() }
    }

    /// Merges handler SAT/UNSAT cache entries and broken hash pairs into a worker solver without
    /// re-introducing SAT entries invalidated by stronger hash congruence axioms.
    pub(crate) fn merge_sat_cache(&mut self, snapshot: &SolverCacheSnapshot) {
        let mut added_broken_pairs = false;
        for &pair in &snapshot.broken_hash_pairs {
            added_broken_pairs |= self.broken_hash_pairs.insert(pair);
        }
        if added_broken_pairs {
            self.sat_cache.retain(|_, sat| !*sat);
            self.model_cache.clear();
            self.sat_cache_generation = self.sat_cache_generation.wrapping_add(1);
        }
        let can_merge_sat =
            self.broken_hash_pairs.iter().all(|pair| snapshot.broken_hash_pairs.contains(pair));
        for (key, sat) in &snapshot.entries {
            if *sat && !can_merge_sat {
                continue;
            }
            match self.sat_cache.get(key).copied() {
                Some(false) => continue,
                Some(true) if *sat => continue,
                Some(true) => {
                    self.model_cache.remove(key);
                }
                None if self.sat_cache.len() >= SYMBOLIC_SOLVER_SAT_CACHE_MAX_ENTRIES => continue,
                None => {}
            }
            if !*sat && self.has_cached_unsat_subset(key) {
                self.cache_unsat_superset(key.clone());
            } else {
                self.cache_sat_result(key.clone(), *sat);
            }
        }
    }

    /// Returns when the time that the last call left to queries after one the solver left
    /// undecided ends, if it had such a query.
    pub(crate) const fn unknown_deadline(&self) -> Option<Instant> {
        self.unknown_deadline
    }

    /// Verifies that a configured solver can be invoked before exploration starts.
    ///
    /// A process checks each program until it works once: every test and invariant handler makes
    /// this call, and a program that disappears later fails its next query.
    pub(crate) fn check_available(&self) -> Result<(), SymbolicError> {
        static AVAILABLE: Mutex<BTreeSet<String>> = Mutex::new(BTreeSet::new());
        let available = || AVAILABLE.lock().unwrap_or_else(PoisonError::into_inner);
        let commands = self.commands()?;
        let mut errors = Vec::new();
        // Availability must not strand a joined live worker before exploration can check its
        // deadline. Share one budget across the portfolio and discard unneeded version output.
        let seconds = self.timeout.filter(|seconds| *seconds > 0).unwrap_or(30);
        let deadline = Instant::now() + Duration::from_secs(seconds.into());
        for command in commands {
            if available().contains(&command.program) {
                return Ok(());
            }
            let mut child = match spawn_version_check(&command.program) {
                Ok(child) => child,
                Err(err) => {
                    errors.push(format!("failed to execute `{}`: {err}", command.program));
                    continue;
                }
            };
            match child.child_mut().wait_timeout(deadline.saturating_duration_since(Instant::now()))
            {
                Ok(Some(status)) if status.success() => {
                    available().insert(command.program.clone());
                    return Ok(());
                }
                Ok(Some(_)) => errors
                    .push(format!("`{}` is not a usable SMT solver executable", command.program)),
                Ok(None) => return Err(SymbolicError::Timeout(seconds)),
                Err(err) => errors.push(format!("failed to wait for `{}`: {err}", command.program)),
            }
        }
        Err(SymbolicError::Solver(errors.join("; ")))
    }

    /// Returns satisfiability with path-local storage symbols that concrete replay can set.
    ///
    /// `witness` is a model of earlier constraints of the same path. If a model of `constraints`
    /// is found, it replaces `witness`.
    pub(crate) fn is_sat_with_replayable_storage(
        &mut self,
        cx: &mut SymCx,
        constraints: &[SymBoolExpr],
        replayable_storage: &SymbolicVars,
        witness: &mut Option<Arc<SymbolicModel>>,
    ) -> Result<bool, SymbolicError> {
        self.with_replayable_storage(replayable_storage, |solver| {
            solver
                .is_sat_inner(cx, constraints, witness, false)
                .and_then(BranchFeasibility::into_result)
        })
    }

    /// Returns branch feasibility with path-local storage symbols concrete replay can set, and
    /// updates `witness` like [`Self::is_sat_with_replayable_storage`].
    pub(crate) fn branch_feasibility_with_replayable_storage(
        &mut self,
        cx: &mut SymCx,
        constraints: &[SymBoolExpr],
        replayable_storage: &SymbolicVars,
        witness: &mut Option<Arc<SymbolicModel>>,
    ) -> Result<BranchFeasibility, SymbolicError> {
        self.with_replayable_storage(replayable_storage, |solver| {
            solver.is_sat_inner(cx, constraints, witness, true)
        })
    }

    /// Returns a model with path-local storage symbols that concrete replay can set.
    pub(crate) fn model_with_replayable_storage(
        &mut self,
        cx: &mut SymCx,
        constraints: &[SymBoolExpr],
        replayable_storage: &SymbolicVars,
    ) -> Result<SymbolicModel, SymbolicError> {
        self.with_replayable_storage(replayable_storage, |solver| solver.model(cx, constraints))
    }

    fn with_replayable_storage<T>(
        &mut self,
        replayable_storage: &SymbolicVars,
        operation: impl FnOnce(&mut Self) -> T,
    ) -> T {
        let previous = std::mem::replace(&mut self.replayable_storage, replayable_storage.clone());
        self.unknown_deadline = None;
        let result = operation(self);
        self.replayable_storage = previous;
        result
    }

    /// Returns variable assignments used to materialize inputs for concrete replay.
    pub(crate) fn model(
        &mut self,
        cx: &mut SymCx,
        constraints: &[SymBoolExpr],
    ) -> Result<SymbolicModel, SymbolicError> {
        self.model_queries += 1;
        // Local witnesses may decide the feasibility of gas-dependent branches, but a model assigns
        // `gasleft()` a concrete value the engine cannot replay faithfully, so fail closed here.
        if constraints.iter().any(SymBoolExpr::contains_gasleft) {
            return Err(SymbolicError::Unsupported("GAS/gasleft() not modeled"));
        }
        // A model of groups over disjoint variables is the union of their models. A group that
        // zeros satisfy keeps them, as a model of the whole conjunction would. The union is
        // checked against `constraints`, and a miss asks for a model of the whole conjunction.
        let normalized =
            normalize_constraints_for_solver_cached(cx, constraints, &mut self.normalization_cache);
        let mut congruence = (normalized.len() > 1).then(|| CongruencePlan::new(&normalized));
        let groups = congruence
            .as_ref()
            .map_or_else(Vec::new, |plan| independent_constraint_groups(&normalized, plan));
        if groups.len() > 1 {
            let mut model = SymbolicModel::default();
            for group in &groups {
                if let Some(zeros) = zero_model(group) {
                    // Name each variable, as a solver model does, so replay sets it.
                    model.merge_model(zeros);
                } else {
                    match self.model_with_real_hashes(cx, group, group, None) {
                        Ok(assignments) => model.merge_model(assignments),
                        // A group can miss a concrete witness (e.g. for an opaque Keccak) that
                        // the bounded search over the original constraints would find.
                        Err(
                            SymbolicError::Solver(_)
                            | SymbolicError::SolverUnknown
                            | SymbolicError::InvalidKeccakModel,
                        ) => {
                            return self.model_with_real_hashes(
                                cx,
                                constraints,
                                &normalized,
                                congruence,
                            );
                        }
                        Err(err) => return Err(err),
                    }
                }
            }
            let plan = StorageConsistencyPlan::prepare(cx, &normalized);
            if plan.validate_or_repair_model(constraints, &mut model)
                && model_storage_consistent(cx, &normalized, &model)
            {
                return Ok(model);
            }
        }
        self.model_with_real_hashes(cx, constraints, &normalized, congruence.take())
    }

    /// Returns a model like [`Self::model_normalized`].
    ///
    /// The solver gives a hash any value. If real hashes refute its model, this asks again with
    /// the inputs that the model gives to the innermost hashes, which fix their values, and goes
    /// on with the hashes of these hashes. The solver then finds the rest of the model, such as
    /// the siblings of a Merkle proof, for hashes that exist.
    fn model_with_real_hashes(
        &mut self,
        cx: &mut SymCx,
        constraints: &[SymBoolExpr],
        smt_constraints: &[SymBoolExpr],
        congruence: Option<CongruencePlan>,
    ) -> Result<SymbolicModel, SymbolicError> {
        self.refuted_model = None;
        let result = self.model_normalized(cx, constraints, smt_constraints, congruence);
        if !matches!(result, Err(SymbolicError::InvalidKeccakModel)) {
            return result;
        }

        let mut hashes = Vec::new();
        let _ = visit_unique::<()>(std::iter::empty(), constraints, |expr| {
            if matches!(expr.kind(), SymExprKind::Keccak { .. }) {
                let mut symbols = SymbolicVars::default();
                collect_unique_eval_vars([expr], std::iter::empty(), &mut symbols);
                hashes.push((expr.clone(), symbols));
            }
            ControlFlow::Continue(())
        });
        let mut pinned = constraints.to_vec();
        let mut inputs = SymbolicModel::default();
        while !hashes.is_empty() {
            let Some(mut model) = self.refuted_model.take() else { break };
            // Normalization can leave a pinned input out of the next model.
            model.merge_model(inputs.clone());
            for (hash, symbols) in &hashes {
                let depends_on_hash = visit_unique([hash], std::iter::empty(), |expr| {
                    if expr != hash && hashes.iter().any(|(other, _)| other == expr) {
                        ControlFlow::Break(())
                    } else {
                        ControlFlow::Continue(())
                    }
                })
                .is_break();
                if depends_on_hash {
                    continue;
                }
                for &symbol in symbols {
                    let value = model.get(&symbol).copied().unwrap_or_default();
                    if inputs.insert(symbol, value).is_none() {
                        let input = SymExpr::get_var(cx, symbol);
                        let value = SymExpr::constant(cx, value);
                        pinned.push(SymBoolExpr::eq(cx, input, value));
                    }
                }
            }
            hashes.retain(|(hash, symbols)| {
                let known = symbols.iter().all(|symbol| inputs.contains_key(symbol));
                if known && let Ok(value) = hash.eval_model(&model) {
                    // An equality with a hash that the run knows would only compare the inputs.
                    let value = SymExpr::constant(cx, value);
                    pinned.push(SymBoolExpr::cmp(cx, SymCmpOp::Ule, value.clone(), hash.clone()));
                    pinned.push(SymBoolExpr::cmp(cx, SymCmpOp::Ule, hash.clone(), value));
                }
                !known
            });
            let normalized =
                normalize_constraints_for_solver_cached(cx, &pinned, &mut self.normalization_cache);
            if let Ok(model) = self.model_normalized(cx, &pinned, &normalized, None) {
                return Ok(model);
            }
        }
        result
    }

    /// Returns values for the symbols of `words` that satisfy those of the `constraints` which
    /// compare no hash once they are simplified. Other ones may contradict them. Symbols without a
    /// value are zero.
    ///
    /// The `arms` are the conditions of branches that the path merged. Each one that these values
    /// do not meet adds values that do, also together with those of the arms before it, and the
    /// last ones meet all arms if they can. An arm that multiplies symbols is not worth its query.
    ///
    /// The `witness` of an earlier feasibility check saves most queries.
    pub(crate) fn models_of_words(
        &mut self,
        cx: &mut SymCx,
        constraints: &[SymBoolExpr],
        arms: &[SymBoolExpr],
        words: &HashSet<SymExpr>,
        witness: Option<&SymbolicModel>,
    ) -> Vec<SymbolicModel> {
        let compares_hash = |constraint: &SymBoolExpr| {
            constraint.contains_gasleft()
                || constraint.contains_keccak()
                || constraint.contains_symbolic_hash()
        };
        let mut constraints =
            normalize_constraints_for_solver_cached(cx, constraints, &mut self.normalization_cache);
        constraints.retain(|constraint| !compares_hash(constraint));
        let groups =
            independent_constraint_groups(&constraints, &CongruencePlan::new(&constraints))
                .into_iter()
                .map(|group| (collect_constraint_eval_vars(&group), group))
                .collect::<Vec<_>>();
        let mut vars = SymbolicVars::default();
        for word in words {
            word.collect_eval_vars(&mut vars);
        }
        let mut model = SymbolicModel::default();
        for (group_vars, group) in &groups {
            if group_vars.is_disjoint(&vars)
                || eval_model_constraints(group, &SymbolicModel::default())
            {
                continue;
            }
            if let Some(witness) = witness
                && eval_model_constraints(group, witness)
            {
                model.extend(group_vars.iter().filter_map(|var| Some((*var, *witness.get(var)?))));
            } else if let Ok(values) = self.model(cx, group) {
                model.merge_model(values);
            }
        }

        let mut all_arms = model.clone();
        let mut unmet_arms = Vec::new();
        let mut models = vec![model];
        for arm in arms.iter().collect::<IndexSet<_>>() {
            let is_linear = |constraint: &SymBoolExpr| {
                !has_nonlinear_arithmetic(std::slice::from_ref(constraint))
            };
            let mut group = normalize_constraints_for_solver_cached(
                cx,
                std::slice::from_ref(arm),
                &mut self.normalization_cache,
            );
            group.retain(|constraint| !compares_hash(constraint) && is_linear(constraint));
            let arm_vars = collect_constraint_eval_vars(&group);
            let mut names_word = !arm_vars.is_disjoint(&vars);
            let met = eval_model_constraints(&group, &models[0]);
            for (group_vars, constraints) in &groups {
                if !group_vars.is_disjoint(&arm_vars) {
                    names_word |= !group_vars.is_disjoint(&vars);
                    group.extend(constraints.iter().filter(|other| is_linear(other)).cloned());
                }
            }
            if !met
                && names_word
                && let Ok(values) = self.model(cx, &group)
            {
                let joined = if models.len() < MAX_JOINED_ARM_MODELS { models.len() } else { 1 };
                for index in 0..joined {
                    let mut model = models[index].clone();
                    model.extend(values.iter().map(|(var, value)| (*var, *value)));
                    if !models.iter().rev().any(|known| *known == model) {
                        models.push(model);
                    }
                }
                all_arms.merge_model(values);
                unmet_arms.extend(group);
            }
        }
        // Arms that each fix a part of one value only meet in a model of their own.
        if !eval_model_constraints(&unmet_arms, &all_arms)
            && let Ok(values) = self.model(cx, &unmet_arms)
        {
            all_arms.merge_model(values);
        }
        if !models.contains(&all_arms) {
            models.push(all_arms);
        }
        models
    }

    fn model_normalized(
        &mut self,
        cx: &mut SymCx,
        constraints: &[SymBoolExpr],
        smt_constraints: &[SymBoolExpr],
        mut congruence: Option<CongruencePlan>,
    ) -> Result<SymbolicModel, SymbolicError> {
        let cache_key = smt_constraints.to_vec();

        if self.sat_cache.get(&cache_key) == Some(&false) {
            self.model_cache.remove(&cache_key);
            trace!("model: normalized sat cache says unsat");
            return Err(self.path_unsat());
        }
        if self.has_cached_unsat_subset(&cache_key) {
            self.model_cache.remove(&cache_key);
            self.cache_unsat_superset(cache_key);
            trace!("model: normalized unsat subset cache hit");
            return Err(self.path_unsat());
        }

        if let Some(model) = self.model_cache.get(&cache_key) {
            if eval_model_constraints(constraints, model)
                && model_storage_consistent(cx, smt_constraints, model)
            {
                let model = model.clone();
                self.model_cache_hits += 1;
                trace!("model: normalized cache hit");
                self.cache_sat_result(cache_key.clone(), true);
                return Ok(model);
            }
            trace!("model: normalized cache hit failed validation");
        }
        if self.model_cache.remove(&cache_key).is_some() {
            self.sat_cache.remove(&cache_key);
        }

        self.begin_query()?;
        let _span = trace_span!(
            "solver_query",
            query_id = self.queries,
            constraint_count = constraints.len(),
            kind = "model"
        )
        .entered();
        trace!(query_id = self.queries, constraint_count = constraints.len(), "solver model");
        let plan = StorageConsistencyPlan::prepare(cx, smt_constraints);
        let mut working_smt = if plan.has_substitutions() {
            congruence = None;
            let substituted = plan.apply_substitutions(cx, smt_constraints);
            normalize_constraints_for_solver_cached(cx, &substituted, &mut self.normalization_cache)
        } else {
            smt_constraints.to_vec()
        };
        if constraints_are_directly_unsat(cx, &working_smt) {
            self.cache_sat_result(cache_key, false);
            return Err(self.path_unsat());
        }
        if let Some(result) = checked_xor_result(constraints) {
            match result {
                CheckedXorResult::Unsat => {
                    self.cache_sat_result(cache_key, false);
                    return Err(self.path_unsat());
                }
                CheckedXorResult::Model(mut model) => {
                    if plan.validate_or_repair_model(constraints, &mut model) {
                        self.cache_sat_model(cache_key, model.clone());
                        return Ok(model);
                    }
                }
            }
        }
        if let Some(model) = local_fallback_model(&working_smt, constraints, &plan) {
            self.cache_sat_model(cache_key, model.clone());
            return Ok(model);
        }
        if let Some(mut model) = checked_mul_guard_branch_model(
            cx,
            &working_smt,
            if plan.has_substitutions() { &working_smt } else { constraints },
            &self.replayable_storage,
        ) && plan.validate_or_repair_model(constraints, &mut model)
        {
            trace!("model: validated constructive checked-multiply guard model");
            self.cache_sat_result(cache_key.clone(), true);
            return Ok(model);
        }
        if hard_arith_fallback_first_vars(cx, &working_smt).is_some()
            && let Some(model) =
                self.hard_arith_fallback_witness(cx, &working_smt, constraints, &plan)
        {
            self.heuristic_witnesses += 1;
            trace!("model: validated hard arithmetic fallback model before solver");
            self.cache_sat_model(cache_key, model.clone());
            return Ok(model);
        }
        if let Some(mut model) = zero_model(constraints) {
            // Align model extraction with `is_sat_normalized`'s all-zero witness check before
            // invoking external SMT on deep zero-satisfiable hash chains.
            if plan.validate_or_repair_model(constraints, &mut model) {
                self.cache_sat_model(cache_key, model.clone());
                return Ok(model);
            }
        }
        if !plan.has_unresolved_aliases() {
            let validation = (!plan.has_substitutions()).then_some(constraints);
            let output =
                self.query_normalized(cx, &working_smt, true, validation, congruence.as_ref())?;
            return match first_line(&output) {
                "sat" => {
                    let mut model =
                        parse_model_for_plan(cx, &output, constraints, &working_smt, &plan)?;
                    plan.expand_model(&mut model);
                    self.validated_model(constraints, model).inspect(|model| {
                        self.cache_sat_model(cache_key, model.clone());
                    })
                }
                "unsat" => {
                    self.model_cache.remove(&cache_key);
                    self.cache_sat_result(cache_key, false);
                    Err(self.path_unsat())
                }
                "unknown" => Err(SymbolicError::SolverUnknown),
                other => Err(unexpected_response(other)),
            };
        }

        let mut added_pairs = HashSet::<(Symbol, Symbol)>::default();
        for round in 0..=MAX_STORAGE_CEGAR_ROUNDS {
            // Each refinement round is another solver query against the per-test budget.
            if round > 0 {
                self.begin_query()?;
            }
            let output = self.query_normalized(
                cx,
                &working_smt,
                true,
                None,
                (round == 0).then_some(congruence.as_ref()).flatten(),
            )?;
            match first_line(&output) {
                "sat" => {
                    let mut model =
                        parse_model_for_plan(cx, &output, constraints, &working_smt, &plan)?;
                    plan.expand_model(&mut model);
                    let conflicts = plan.find_conflicts(&model)?;
                    if conflicts.is_empty() {
                        let model = self.validated_model(constraints, model)?;
                        self.cache_sat_model(cache_key, model.clone());
                        return Ok(model);
                    }
                    if plan.try_repair_model(constraints, &conflicts, &mut model) {
                        self.cache_sat_model(cache_key, model.clone());
                        return Ok(model);
                    }
                    let lemmas = plan.emit_conflict_lemmas(cx, &conflicts, &mut added_pairs);
                    if lemmas.is_empty() {
                        return Err(SymbolicError::SolverUnknown);
                    }
                    working_smt.extend(lemmas);
                    working_smt = normalize_constraints_for_solver_cached(
                        cx,
                        &working_smt,
                        &mut self.normalization_cache,
                    );
                    if constraints_are_directly_unsat(cx, &working_smt) {
                        self.model_cache.remove(&cache_key);
                        self.cache_sat_result(cache_key, false);
                        return Err(self.path_unsat());
                    }
                }
                "unsat" => {
                    self.model_cache.remove(&cache_key);
                    self.cache_sat_result(cache_key, false);
                    return Err(self.path_unsat());
                }
                "unknown" => return Err(SymbolicError::SolverUnknown),
                other => {
                    return Err(unexpected_response(other));
                }
            }
        }
        Err(SymbolicError::SolverUnknown)
    }

    /// Returns `model` if it satisfies `constraints`, and keeps it if only real hashes refute it.
    fn validated_model(
        &mut self,
        constraints: &[SymBoolExpr],
        model: SymbolicModel,
    ) -> Result<SymbolicModel, SymbolicError> {
        match validate_parsed_model(constraints, &model) {
            Ok(()) => Ok(model),
            Err(err) => {
                self.refuted_model =
                    matches!(err, SymbolicError::InvalidKeccakModel).then_some(model);
                Err(err)
            }
        }
    }

    /// Decides the normalized groups of `constraints` that share no variable or congruent hash one
    /// at a time.
    ///
    /// Normalization rewrites each conjunct with the facts of the others, so a branch condition
    /// that names many words can reduce to a comparison over a few, and the groups are taken
    /// after it. Potentially congruent `Keccak` and `Hash` terms are linked into the same group,
    /// and the solver sees hashes across distinct groups as independent uninterpreted symbols, so
    /// the conjunction is satisfiable exactly when each group is. Each group then meets the
    /// caches, the local witnesses, and the solver on its own: a branch reuses the cached result
    /// of the groups it leaves unchanged, and a witness for one group no longer has to satisfy
    /// another group's conjuncts.
    fn is_sat_inner(
        &mut self,
        cx: &mut SymCx,
        constraints: &[SymBoolExpr],
        witness: &mut Option<Arc<SymbolicModel>>,
        defer_hard_arith_without_witness: bool,
    ) -> Result<BranchFeasibility, SymbolicError> {
        self.sat_queries += 1;
        if let Some(model) = witness
            && is_witness(cx, constraints, model)
        {
            self.sat_cache_hits += 1;
            trace!("is_sat: satisfied by the witness of the path");
            return Ok(BranchFeasibility::Sat);
        }
        // Groups this call does not solve again keep their values.
        self.witness = witness.as_deref().cloned().unwrap_or_default();
        let (normalized, congruence) = normalize_sat_constraints_with_congruence(
            cx,
            constraints,
            &mut self.normalization_cache,
        );
        let feasibility = self.is_sat_normalized(
            cx,
            constraints,
            &normalized,
            congruence,
            defer_hard_arith_without_witness,
            GroupSplitMode::All,
        )?;
        if matches!(feasibility, BranchFeasibility::Sat)
            && is_witness(cx, constraints, &self.witness)
        {
            *witness = Some(Arc::new(std::mem::take(&mut self.witness)));
        }
        Ok(feasibility)
    }

    fn is_sat_normalized(
        &mut self,
        cx: &mut SymCx,
        constraints: &[SymBoolExpr],
        smt_constraints: &[SymBoolExpr],
        congruence: Option<CongruencePlan>,
        defer_hard_arith_without_witness: bool,
        split_mode: GroupSplitMode,
    ) -> Result<BranchFeasibility, SymbolicError> {
        let cache_key = smt_constraints.to_vec();
        if let Some(result) = self.sat_cache.get(&cache_key) {
            self.sat_cache_hits += 1;
            trace!(result, "is_sat: normalized cache hit");
            if let Some(model) = self.model_cache.get(&cache_key) {
                self.witness.extend_from_model(model);
            }
            return Ok(if *result { BranchFeasibility::Sat } else { BranchFeasibility::Unsat });
        }
        if self.has_cached_unsat_subset(&cache_key) {
            self.sat_cache_hits += 1;
            trace!("is_sat: normalized unsat subset cache hit");
            self.cache_unsat_superset(cache_key);
            return Ok(BranchFeasibility::Unsat);
        }
        // Nearly every branch is asked about before its other side was decided, so only look for
        // the answer to that side up front when its query already ran.
        if defer_hard_arith_without_witness
            && split_mode == GroupSplitMode::All
            && let Some((condition, base)) = constraints.split_last()
            && self.normalization_cache.is_normalized(&branch_complement(cx, condition, base))
            && self.complement_is_unsat(cx, condition, base)
        {
            self.cache_derived_sat_result(cache_key, true);
            return Ok(BranchFeasibility::Sat);
        }

        let feasibility = self.decide_normalized(
            cx,
            constraints,
            smt_constraints,
            congruence,
            defer_hard_arith_without_witness,
            split_mode,
        );
        // Leaving the branch undecided can drop its path, so first look for any proof that decides
        // its other side. This includes errors such as an exhausted query budget or a timeout,
        // which the proof answers without a query.
        if defer_hard_arith_without_witness
            && matches!(feasibility, Ok(BranchFeasibility::NeedsSolver) | Err(_))
            && let Some((condition, base)) = constraints.split_last()
            && self.complement_is_unsat(cx, condition, base)
        {
            self.cache_derived_sat_result(cache_key, true);
            return Ok(BranchFeasibility::Sat);
        }
        feasibility
    }

    /// Decides a conjunction that no cached result answers.
    fn decide_normalized(
        &mut self,
        cx: &mut SymCx,
        constraints: &[SymBoolExpr],
        smt_constraints: &[SymBoolExpr],
        mut congruence: Option<CongruencePlan>,
        defer_hard_arith_without_witness: bool,
        split_mode: GroupSplitMode,
    ) -> Result<BranchFeasibility, SymbolicError> {
        let cache_key = smt_constraints.to_vec();
        let zero_witness = !constraints.is_empty()
            && eval_model_constraints(constraints, &SymbolicModel::default())
            && !constraints.iter().any(SymBoolExpr::contains_gasleft);
        // Keep a single query for a whole path witnessed by zeros, including ABI width bounds.
        if split_mode != GroupSplitMode::None && !zero_witness && smt_constraints.len() > 1 {
            let plan_ref = congruence.get_or_insert_with(|| CongruencePlan::new(smt_constraints));
            let groups = independent_constraint_groups(smt_constraints, plan_ref);
            if groups.len() > 1 {
                if split_mode == GroupSplitMode::All {
                    if !has_cross_group_storage_aliases(cx, &groups) {
                        return self.check_independent_sat_groups(
                            cx,
                            &cache_key,
                            &groups,
                            defer_hard_arith_without_witness,
                            GroupSplitMode::None,
                        );
                    }
                    let merged = storage_coupled_constraint_groups(cx, smt_constraints, plan_ref);
                    if merged.len() > 1 {
                        return self.check_independent_sat_groups(
                            cx,
                            &cache_key,
                            &merged,
                            defer_hard_arith_without_witness,
                            GroupSplitMode::SyntacticWitnesses,
                        );
                    }
                }

                // Single storage-coupled component that splits syntactically into `groups`: any
                // UNSAT syntactic sub-group decides the component immediately, and if every
                // sub-group has a witness whose union validates/repairs to a storage-consistent
                // model, we avoid calling the external solver on the merged component.
                let mut all_sat = true;
                let mut deferred = Vec::new();
                for group in &groups {
                    match self.is_sat_normalized(
                        cx,
                        group,
                        group,
                        None,
                        defer_hard_arith_without_witness,
                        GroupSplitMode::None,
                    ) {
                        Ok(BranchFeasibility::Unsat) => {
                            self.cache_unsat_superset(cache_key);
                            return Ok(BranchFeasibility::Unsat);
                        }
                        Ok(BranchFeasibility::Sat) => {}
                        Ok(BranchFeasibility::NeedsSolver) => deferred.push(group),
                        Err(SymbolicError::SolverUnknown) => all_sat = false,
                        Err(err) => return Err(err),
                    }
                }
                // Unless the component is deferred too, the solver gets its deferred groups first:
                // the answer for a group also serves the other combinations that contain it.
                if !deferred.is_empty() {
                    all_sat &= hard_arith_fallback_first_vars(cx, smt_constraints)
                        .is_none_or(|vars| vars > HARD_ARITH_DEFER_MAX_VARS);
                }
                for group in deferred {
                    if !all_sat {
                        break;
                    }
                    match self.is_sat_normalized(
                        cx,
                        group,
                        group,
                        None,
                        false,
                        GroupSplitMode::None,
                    ) {
                        Ok(BranchFeasibility::Unsat) => {
                            self.cache_unsat_superset(cache_key);
                            return Ok(BranchFeasibility::Unsat);
                        }
                        Ok(BranchFeasibility::Sat) => {}
                        Ok(BranchFeasibility::NeedsSolver) | Err(SymbolicError::SolverUnknown) => {
                            all_sat = false;
                        }
                        Err(err) => return Err(err),
                    }
                }
                if all_sat {
                    let mut combined = SymbolicModel::default();
                    let mut have_all_witnesses = true;
                    for group in &groups {
                        if eval_model_constraints(group, &SymbolicModel::default()) {
                            continue;
                        }
                        if let Some(group_model) = self.model_cache.get(group) {
                            combined.extend_from_model(group_model);
                        } else {
                            have_all_witnesses = false;
                            break;
                        }
                    }
                    if have_all_witnesses {
                        let plan = StorageConsistencyPlan::prepare(cx, smt_constraints);
                        if plan.validate_or_repair_model(constraints, &mut combined)
                            && model_storage_consistent(cx, smt_constraints, &combined)
                        {
                            self.cache_sat_model(cache_key, combined);
                            return Ok(BranchFeasibility::Sat);
                        }
                    }
                }
            }
        }

        if !zero_witness && self.refuted_by_ite_split(cx, smt_constraints) {
            trace!("is_sat: refuted by an ite split");
            self.cache_sat_result(cache_key, false);
            return Ok(BranchFeasibility::Unsat);
        }

        self.begin_query()?;
        let _span = trace_span!(
            "solver_query",
            query_id = self.queries,
            constraint_count = constraints.len(),
            kind = "is_sat"
        )
        .entered();
        trace!(query_id = self.queries, constraint_count = constraints.len(), "solver is_sat");
        let plan = StorageConsistencyPlan::prepare(cx, smt_constraints);
        let mut working_smt = if plan.has_substitutions() {
            let substituted = plan.apply_substitutions(cx, smt_constraints);
            let (normalized, substituted_congruence) = normalize_sat_constraints_with_congruence(
                cx,
                &substituted,
                &mut self.normalization_cache,
            );
            congruence = substituted_congruence;
            std::borrow::Cow::Owned(normalized)
        } else {
            std::borrow::Cow::Borrowed(smt_constraints)
        };
        if constraints_are_directly_unsat(cx, &working_smt) {
            trace!("is_sat: direct contradiction");
            self.cache_sat_result(cache_key, false);
            return Ok(BranchFeasibility::Unsat);
        }
        if product_monotonic_unsat_normalized(cx, &working_smt) {
            trace!("is_sat: monotonic product contradiction");
            self.cache_sat_result(cache_key, false);
            return Ok(BranchFeasibility::Unsat);
        }
        if let Some(result) = checked_xor_result(constraints) {
            match result {
                CheckedXorResult::Unsat => {
                    trace!(sat = false, "is_sat: checked XOR specialist");
                    self.cache_sat_result(cache_key, false);
                    return Ok(BranchFeasibility::Unsat);
                }
                CheckedXorResult::Model(mut model) => {
                    if plan.validate_or_repair_model(constraints, &mut model) {
                        trace!(sat = true, "is_sat: checked XOR specialist");
                        self.cache_sat_model(cache_key, model);
                        return Ok(BranchFeasibility::Sat);
                    }
                }
            }
        }
        if zero_witness {
            self.cache_sat_result(cache_key, true);
            if let Some(model) = zero_model(constraints) {
                self.witness.merge_model(model);
            }
            return Ok(BranchFeasibility::Sat);
        }
        if let Some(model) = local_fallback_model(&working_smt, constraints, &plan) {
            self.cache_sat_model(cache_key, model);
            return Ok(BranchFeasibility::Sat);
        }
        if let Some(mut model) = checked_mul_guard_branch_model(
            cx,
            &working_smt,
            if plan.has_substitutions() { &working_smt } else { constraints },
            &self.replayable_storage,
        ) && plan.validate_or_repair_model(constraints, &mut model)
        {
            trace!("is_sat: validated constructive checked-multiply guard model");
            self.cache_sat_model(cache_key, model);
            return Ok(BranchFeasibility::Sat);
        }
        if let Some(vars) = hard_arith_fallback_first_vars(cx, &working_smt) {
            if let Some(model) =
                self.hard_arith_fallback_witness(cx, &working_smt, constraints, &plan)
            {
                self.heuristic_witnesses += 1;
                trace!("is_sat: validated hard arithmetic fallback model before solver");
                self.cache_sat_result(cache_key.clone(), true);
                self.cache_model_result(cache_key, model);
                return Ok(BranchFeasibility::Sat);
            }
            // A search widened past `HARD_ARITH_DEFER_MAX_VARS` variables only adds witnesses: a
            // miss still asks the solver, which may prove the branch infeasible, where deferring
            // would leave a nested call incomplete.
            if defer_hard_arith_without_witness && vars <= HARD_ARITH_DEFER_MAX_VARS {
                trace!("is_sat: deferring hard arithmetic branch without local witness");
                return Ok(BranchFeasibility::NeedsSolver);
            }
        }
        if !plan.has_unresolved_aliases() {
            // A model of a satisfiable branch saves solving it again when the path asks for one.
            // z3 answers `unsat` before it fails the model request, which the solver tolerates.
            let want_model = self.commands()?.iter().all(SolverCommand::is_plain_z3);
            let output =
                self.query_normalized(cx, &working_smt, want_model, None, congruence.as_ref())?;
            return match first_line(&output) {
                "sat" => {
                    if want_model
                        && let Ok(mut model) =
                            parse_model_for_plan(cx, &output, constraints, &working_smt, &plan)
                    {
                        plan.expand_model(&mut model);
                        if eval_model_constraints(constraints, &model)
                            && model_storage_consistent(cx, smt_constraints, &model)
                        {
                            self.cache_model_result(cache_key.clone(), model);
                        }
                    }
                    self.cache_sat_result(cache_key, true);
                    Ok(BranchFeasibility::Sat)
                }
                "unsat" => {
                    self.cache_sat_result(cache_key, false);
                    Ok(BranchFeasibility::Unsat)
                }
                "unknown" => Err(SymbolicError::SolverUnknown),
                other => Err(unexpected_response(other)),
            };
        }

        let mut added_pairs = HashSet::<(Symbol, Symbol)>::default();
        for round in 0..=MAX_STORAGE_CEGAR_ROUNDS {
            // Each refinement round is another solver query against the per-test budget.
            if round > 0 {
                self.begin_query()?;
            }
            let output =
                self.query_normalized(cx, &working_smt, true, None, congruence.as_ref())?;
            match first_line(&output) {
                "sat" => {
                    let mut model =
                        parse_model_for_plan(cx, &output, constraints, &working_smt, &plan)?;
                    plan.expand_model(&mut model);
                    let conflicts = plan.find_conflicts(&model)?;
                    if conflicts.is_empty() {
                        if eval_model_constraints(constraints, &model) {
                            self.cache_model_result(cache_key.clone(), model);
                        }
                        self.cache_sat_result(cache_key, true);
                        return Ok(BranchFeasibility::Sat);
                    }
                    if plan.try_repair_model(constraints, &conflicts, &mut model) {
                        self.cache_sat_model(cache_key, model);
                        return Ok(BranchFeasibility::Sat);
                    }
                    let lemmas = plan.emit_conflict_lemmas(cx, &conflicts, &mut added_pairs);
                    if lemmas.is_empty() {
                        return Err(SymbolicError::SolverUnknown);
                    }
                    let mut refined = working_smt.into_owned();
                    refined.extend(lemmas);
                    let (normalized, refined_congruence) =
                        normalize_sat_constraints_with_congruence(
                            cx,
                            &refined,
                            &mut self.normalization_cache,
                        );
                    congruence = refined_congruence;
                    working_smt = std::borrow::Cow::Owned(normalized);
                    if constraints_are_directly_unsat(cx, &working_smt)
                        || product_monotonic_unsat_normalized(cx, &working_smt)
                    {
                        self.cache_sat_result(cache_key, false);
                        return Ok(BranchFeasibility::Unsat);
                    }
                }
                "unsat" => {
                    self.cache_sat_result(cache_key, false);
                    return Ok(BranchFeasibility::Unsat);
                }
                "unknown" => return Err(SymbolicError::SolverUnknown),
                other => {
                    return Err(unexpected_response(other));
                }
            }
        }
        Err(SymbolicError::SolverUnknown)
    }
    fn check_independent_sat_groups(
        &mut self,
        cx: &mut SymCx,
        cache_key: &[SymBoolExpr],
        groups: &[Vec<SymBoolExpr>],
        defer_hard_arith_without_witness: bool,
        child_split_mode: GroupSplitMode,
    ) -> Result<BranchFeasibility, SymbolicError> {
        let mut feasibility = Ok(BranchFeasibility::Sat);
        for group in groups {
            match self.is_sat_normalized(
                cx,
                group,
                group,
                None,
                defer_hard_arith_without_witness,
                child_split_mode,
            ) {
                Ok(BranchFeasibility::Unsat) => {
                    self.cache_unsat_superset(cache_key.to_vec());
                    return Ok(BranchFeasibility::Unsat);
                }
                Ok(BranchFeasibility::NeedsSolver) if feasibility.is_ok() => {
                    feasibility = Ok(BranchFeasibility::NeedsSolver);
                }
                // A later group can still prove the conjunction unsatisfiable.
                Err(SymbolicError::SolverUnknown) => {
                    feasibility = Err(SymbolicError::SolverUnknown)
                }
                Err(err) => return Err(err),
                Ok(_) => {}
            }
        }
        if matches!(feasibility, Ok(BranchFeasibility::Sat)) {
            self.cache_derived_sat_result(cache_key.to_vec(), true);
        }
        feasibility
    }

    /// Returns the resolved commands or the stored config error.
    pub(crate) fn commands(&self) -> Result<&[SolverCommand], SymbolicError> {
        self.commands
            .as_ref()
            .map(Vec::as_slice)
            .map_err(|err| SymbolicError::Solver(err.to_string()))
    }

    pub(crate) const fn reserve_query(&self) -> Result<(), SymbolicError> {
        if self.queries.saturating_add(self.shared_queries) >= self.max_queries {
            return Err(SymbolicError::SolverQueryLimit(self.max_queries));
        }
        Ok(())
    }

    /// Reserves the next solver query against the per-test budget and counts it.
    fn begin_query(&mut self) -> Result<(), SymbolicError> {
        self.reserve_query()?;
        self.queries += 1;
        Ok(())
    }

    /// Caches `key` as satisfiable with the witness `model`.
    fn cache_sat_model(&mut self, key: Vec<SymBoolExpr>, model: SymbolicModel) {
        self.cache_sat_result(key.clone(), true);
        self.cache_model_result(key, model);
    }

    /// Caches the result that a witness, a refutation or a solver query gave for `key`. The cache
    /// still takes these results after derived ones have filled it, because each later path would
    /// have to decide them again.
    fn cache_sat_result(&mut self, key: Vec<SymBoolExpr>, result: bool) {
        if !result && self.sat_cache.get(&key) != Some(&false) {
            self.index_unsat_key(&key);
        }
        cache_result(&mut self.sat_cache, key, result, SYMBOLIC_SOLVER_DECIDED_CACHE_MAX_ENTRIES);
        self.sat_cache_generation = self.sat_cache_generation.wrapping_add(1);
    }

    /// Caches a result for `key` that follows from the cached results of its parts.
    fn cache_derived_sat_result(&mut self, key: Vec<SymBoolExpr>, result: bool) {
        cache_result(&mut self.sat_cache, key, result, SYMBOLIC_SOLVER_SAT_CACHE_MAX_ENTRIES);
        self.sat_cache_generation = self.sat_cache_generation.wrapping_add(1);
    }

    /// Caches an exact `sat_cache` entry for a conjunction already known to have an unsat subset,
    /// without re-indexing the redundant superset in `unsat_by_anchor`.
    fn cache_unsat_superset(&mut self, key: Vec<SymBoolExpr>) {
        self.cache_derived_sat_result(key, false);
    }

    fn index_unsat_key(&mut self, key: &[SymBoolExpr]) {
        if self.unsat_index_entries >= SYMBOLIC_SOLVER_SAT_CACHE_MAX_ENTRIES {
            return;
        }
        let Some(anchor) = key
            .iter()
            .min_by_key(|expr| self.unsat_by_anchor.get(*expr).map_or(0, Vec::len))
            .cloned()
        else {
            return;
        };
        self.unsat_by_anchor.entry(anchor).or_default().push(key.to_vec());
        self.unsat_index_entries += 1;
    }

    fn cache_model_result(&mut self, key: Vec<SymBoolExpr>, model: SymbolicModel) {
        self.witness.extend_from_model(&model);
        cache_result(&mut self.model_cache, key, model, SYMBOLIC_SOLVER_MODEL_CACHE_MAX_ENTRIES);
    }

    /// Returns a validated hard-arithmetic witness, without repeating a search that already found
    /// none for the same normalized constraints.
    ///
    /// A miss decides nothing: the caller still defers the branch or asks the solver.
    fn hard_arith_fallback_witness(
        &mut self,
        cx: &SymCx,
        smt_constraints: &[SymBoolExpr],
        constraints: &[SymBoolExpr],
        plan: &StorageConsistencyPlan,
    ) -> Option<SymbolicModel> {
        if self.hard_arith_fallback_misses.contains(smt_constraints) {
            trace!("skipping repeated hard arithmetic witness search miss");
            return None;
        }
        if let Some(mut model) = hard_arith_fallback_model(cx, smt_constraints) {
            // Different original constraints can normalize to the same search key. Only the
            // search is reusable across them; validate each candidate against this caller.
            return plan.validate_or_repair_model(constraints, &mut model).then_some(model);
        }
        if self.hard_arith_fallback_misses.len() < SYMBOLIC_SOLVER_SAT_CACHE_MAX_ENTRIES {
            self.hard_arith_fallback_misses.insert(smt_constraints.to_vec());
        }
        None
    }

    /// Returns whether cached results prove that `base` is satisfiable, but not together with the
    /// negation of `condition`, so that `base` and `condition` are satisfiable.
    fn complement_is_unsat(
        &mut self,
        cx: &mut SymCx,
        condition: &SymBoolExpr,
        base: &[SymBoolExpr],
    ) -> bool {
        let normalized_base = normalize_sat_constraints(cx, base, &mut self.normalization_cache);
        if self.sat_cache.get(&normalized_base) != Some(&true) {
            return false;
        }
        let complement = branch_complement(cx, condition, base);
        let normalized_complement =
            normalize_sat_constraints(cx, &complement, &mut self.normalization_cache);
        if self.sat_cache.get(&normalized_complement) != Some(&false)
            && !self.has_cached_unsat_subset(&normalized_complement)
        {
            return false;
        }
        self.sat_cache_hits += 1;
        trace!("is_sat: branch complement unsat cache hit");
        true
    }

    /// Returns whether an already-proved unsat constraint set is a subset of `key`.
    fn has_cached_unsat_subset(&self, key: &[SymBoolExpr]) -> bool {
        if self.unsat_by_anchor.is_empty() {
            return false;
        }
        key.iter().any(|expr| {
            self.unsat_by_anchor.get(expr).is_some_and(|entries| {
                entries.iter().any(|cached_key| sorted_bool_exprs_are_subset(cached_key, key))
            })
        })
    }

    /// Sends already-normalized constraints with their hash congruence axioms to the configured
    /// solver portfolio.
    fn query_normalized(
        &mut self,
        cx: &mut SymCx,
        smt_constraints: &[SymBoolExpr],
        model: bool,
        validation_constraints: Option<&[SymBoolExpr]>,
        congruence: Option<&CongruencePlan>,
    ) -> Result<String, SymbolicError> {
        let mut timeout = self.query_timeout(cx)?;
        let build_started = Instant::now();
        let owned_congruence;
        let congruence = match congruence {
            Some(plan) => plan,
            None => {
                owned_congruence = CongruencePlan::new(smt_constraints);
                &owned_congruence
            }
        };
        let smt_constraints = congruence.with_hash_congruence_axioms(cx, smt_constraints);
        let extended = (!self.skip_symbolic_len_axioms).then(|| {
            congruence.with_symbolic_len_axioms(cx, &smt_constraints, &self.broken_hash_pairs)
        });
        self.smt_build_time += build_started.elapsed();
        if let Some(std::borrow::Cow::Owned(extended)) = extended {
            // These axioms can make a query too hard that is easy without them, so they get half of
            // its time. Dropping them is sound: it can only turn an infeasible query into a
            // feasible one.
            let half = timeout.map(|timeout| timeout.div_ceil(2));
            let mut output =
                self.query_portfolio(cx, &extended, half, model, validation_constraints);
            if !is_unknown(&output) {
                // Only the default z3 command answers a query for a model with `unsat`.
                while validation_constraints.is_some()
                    && let Ok(sat) = &output
                    && self.finds_broken_hash_pairs(cx, congruence, &smt_constraints, sat)
                    && self.commands()?.iter().all(SolverCommand::is_plain_z3)
                    && self.begin_query().is_ok()
                {
                    let refined = congruence.with_symbolic_len_axioms(
                        cx,
                        &smt_constraints,
                        &self.broken_hash_pairs,
                    );
                    let next =
                        self.query_portfolio(cx, &refined, half, model, validation_constraints);
                    if is_unknown(&next) {
                        self.skip_symbolic_len_axioms = true;
                        break;
                    }
                    output = next;
                }
                return output;
            }
            if self.begin_query().is_err() {
                return output;
            }
            self.skip_symbolic_len_axioms = true;
            timeout = self.query_timeout(cx)?;
        }
        let output =
            self.query_portfolio(cx, &smt_constraints, timeout, model, validation_constraints);
        if is_unknown(&output) && self.unknown_deadline.is_none() {
            self.unknown_deadline = self
                .timeout
                .filter(|timeout| *timeout > 0)
                .map(|timeout| Instant::now() + Duration::from_secs(timeout.into()));
        }
        output
    }

    /// Returns whether the model in `output` breaks hash pairs that no query stated so far, and
    /// does not satisfy `smt_constraints` with real hashes. All later queries state those pairs.
    fn finds_broken_hash_pairs(
        &mut self,
        cx: &mut SymCx,
        congruence: &CongruencePlan,
        smt_constraints: &[SymBoolExpr],
        output: &str,
    ) -> bool {
        if first_line(output) != "sat" {
            return false;
        }
        let vars = collect_constraint_vars(smt_constraints);
        let arrays = collect_constraint_arrays(smt_constraints);
        let found = parse_model_for_vars(cx, output, vars, arrays).is_ok_and(|model| {
            !eval_model_constraints(smt_constraints, &model)
                && congruence.add_broken_pairs(cx, &model, &mut self.broken_hash_pairs)
        });
        if found {
            // The new pairs may refute a set that was satisfiable without them.
            self.sat_cache.retain(|_, sat| !*sat);
            self.sat_cache_generation = self.sat_cache_generation.wrapping_add(1);
        }
        found
    }

    /// Returns how many hash pairs that models broke the queries of this run state from now on.
    pub(crate) fn stated_broken_hash_pairs(&self) -> usize {
        if self.skip_symbolic_len_axioms { 0 } else { self.broken_hash_pairs.len() }
    }

    /// Returns the error for a path without a model. A check may have accepted the path before the
    /// run found the hash pairs that refute it, and other paths may still have a model.
    fn path_unsat(&self) -> SymbolicError {
        if self.broken_hash_pairs.is_empty() {
            SymbolicError::Solver("counterexample path became unsat".to_string())
        } else {
            SymbolicError::InvalidKeccakModel
        }
    }

    /// Sends `smt_constraints` to the configured solver portfolio as they are.
    fn query_portfolio(
        &mut self,
        cx: &mut SymCx,
        smt_constraints: &[SymBoolExpr],
        timeout: Option<u32>,
        model: bool,
        validation_constraints: Option<&[SymBoolExpr]>,
    ) -> Result<String, SymbolicError> {
        self.smt_queries += 1;
        let build_started = Instant::now();
        self.query_timeout(cx)?;
        let vars = collect_constraint_vars(smt_constraints);
        let mut arrays = collect_constraint_arrays(smt_constraints).into_iter().collect::<Vec<_>>();
        arrays.sort_unstable_by_key(|(symbol, _)| symbol.id());
        self.query_timeout(cx)?;

        let configured_commands = self.commands()?.to_vec();
        let ordered_commands = self.portfolio_scheduler.ordered_commands(&configured_commands);
        let mut commands =
            ordered_commands.iter().map(|(_, command)| command.clone()).collect::<Vec<_>>();

        let mut body = String::with_capacity(256 + smt_constraints.len().saturating_mul(192));
        for &(array, is_byte) in &arrays {
            let name = cx.symbol_name(array);
            let elem_sort = if is_byte { "(_ BitVec 8)" } else { "(_ BitVec 256)" };
            let _ = writeln!(body, "(declare-fun {name} () (Array (_ BitVec 256) {elem_sort}))");
        }
        write_smt_assertions(
            cx,
            &mut body,
            &vars,
            smt_constraints,
            cx.deadline(),
            self.timeout.unwrap_or_default(),
        )?;
        body.push_str("(check-sat)\n");
        if model {
            body.push_str("(get-model)\n");
        }
        let logic = if arrays.is_empty() { "QF_BV" } else { "QF_ABV" };
        let mut smt = String::with_capacity(32 + body.len());
        let _ = writeln!(smt, "(set-logic {logic})");
        smt.push_str(&body);
        let z3_session = matches!(
            commands.as_slice(),
            [command] if command.persistent_session && command.smt_timeout && command.is_plain_z3()
        );
        let nonlinear = has_nonlinear_arithmetic(smt_constraints);
        let int_smt = if self.race_int_encoding
            && let Some(racer) = int_racer()
        {
            let int_smt =
                self.int_query(cx, &vars, smt_constraints, model).map(|int_smt| (racer, int_smt));
            self.query_timeout(cx)?;
            int_smt
        } else {
            None
        };
        // Race z3 on the integer query first and the configured solver on the bit-vector query
        // next. Without nonlinear arithmetic, the bit-vector query usually wins quickly, so the
        // z3 session first gets a short try alone, and a portfolio starts it first.
        let raced = int_smt.is_some();
        let session_first = raced && !nonlinear && z3_session;
        if let Some((racer, _)) = &int_smt {
            if nonlinear || session_first {
                commands.insert(0, (*racer).clone());
            } else {
                commands.push((*racer).clone());
            }
        }
        let int_smt = int_smt.map(|(_, int_smt)| int_smt);
        self.smt_build_time += build_started.elapsed();
        if self.dump_smt {
            let query = self.queries;
            let _ = writeln!(std::io::stderr(), "--- symbolic SMT query {query} ---\n{smt}");
            if let Some(int_smt) = &int_smt {
                let _ = writeln!(
                    std::io::stderr(),
                    "--- symbolic integer SMT query {query} ---\n{int_smt}"
                );
            }
        }
        let texts = commands
            .iter()
            .map(|command| match &int_smt {
                Some(int_smt) if command.int_encoding => int_smt.as_str(),
                _ => smt.as_str(),
            })
            .collect::<Vec<_>>();

        let started = Instant::now();
        let mut first_try = None;
        let mut capped_bytes = None;
        if session_first {
            // z3 enforces the timeout itself; the wall-clock limit only bounds an overshoot.
            let (outcome, delivered) = self.query_session(
                &commands[1],
                &smt,
                Some(Duration::from_secs(1)),
                Some(Duration::from_millis(LINEAR_SESSION_TIMEOUT_MS.into())),
            );
            if delivered {
                capped_bytes = Some(smt.len());
            }
            if let SolverProcessOutcome::Output(output) = outcome {
                first_try = Some(output);
            }
        }
        let mut result = match first_try {
            Some(output) if output.lines().next().is_some_and(|line| line.trim() != "unknown") => {
                SolverCommandRun {
                    output: Ok(output),
                    summaries: Vec::new(),
                    delivered: Vec::new(),
                }
            }
            // The remaining query gets only what the capped attempt left of the query's timeout.
            _ => {
                let timeout = timeout.filter(|timeout| *timeout > 0).map(|timeout| {
                    Duration::from_secs(timeout.into()).saturating_sub(started.elapsed())
                });
                run_solver_commands(
                    cx,
                    &commands,
                    &texts,
                    timeout,
                    validation_constraints,
                    raced || self.portfolio_first_unsat,
                    &mut self.sessions,
                )
            }
        };
        result.delivered.extend(capped_bytes);
        // Count only the queries that solvers received: an integer query that wins before the
        // staged bit-vector launch is the only one sent, and a solver that fails to start gets
        // none.
        for &bytes in &result.delivered {
            let bytes = bytes.try_into().unwrap_or(u64::MAX);
            self.smt_input_bytes = self.smt_input_bytes.saturating_add(bytes);
            self.smt_max_query_bytes = self.smt_max_query_bytes.max(bytes);
        }
        let query_time = started.elapsed();
        self.solver_time += query_time;
        self.smt_max_query_time = self.smt_max_query_time.max(query_time);
        if raced {
            if result.summaries.iter().any(|summary| {
                summary.index.is_some_and(|index| commands[index].int_encoding)
                    && summary.started_after.is_some()
            }) {
                self.int_encoding_races += 1;
            }
            if result.summaries.iter().any(|summary| {
                summary.winner
                    && summary.index.is_some_and(|index| commands[index].int_encoding)
                    && summary.outcome == SolverOutcome::Unsat
            }) {
                self.int_encoding_unsat += 1;
            }
        } else {
            self.portfolio_scheduler.record(&ordered_commands, &result.summaries);
        }
        if self.dump_smt && !result.summaries.is_empty() {
            let _ = write!(
                std::io::stderr(),
                "{}",
                format_solver_portfolio_summaries(&result.summaries)
            );
        }
        result.output
    }

    /// Returns the integer encoding of a query for the commands that take it, or `None` when an
    /// operator cannot be encoded.
    fn int_query(
        &self,
        cx: &SymCx,
        vars: &SymbolicVars,
        smt_constraints: &[SymBoolExpr],
        model: bool,
    ) -> Option<String> {
        let mut smt = String::with_capacity(512 + smt_constraints.len().saturating_mul(256));
        smt.push_str("(set-logic QF_NIA)\n");
        if let Err(reason) = write_int_query(cx, &mut smt, vars, smt_constraints, cx.deadline()) {
            trace!(reason, "integer encoding unsupported");
            return None;
        }
        smt.push_str("(check-sat)\n");
        if model {
            smt.push_str("(get-model)\n");
        }
        Some(smt)
    }

    fn query_session(
        &mut self,
        command: &SolverCommand,
        smt: &str,
        timeout: Option<Duration>,
        smt_timeout: Option<Duration>,
    ) -> (SolverProcessOutcome, bool) {
        let cancel = AtomicBool::new(false);
        let session = self.sessions.get_mut(&command.display).and_then(Vec::pop);
        let (outcome, delivered, returned) =
            run_solver_with_session(command, smt, timeout, smt_timeout, &cancel, session);
        if let Some(session) = returned {
            self.sessions.entry(command.display.clone()).or_default().push(session);
        }
        (outcome, delivered)
    }

    /// Returns the timeout in seconds for the next query: the configured one, capped by the time
    /// left before the run's deadline and the current call's unknown deadline. Past the run's
    /// deadline, the run has timed out. Past the unknown deadline, the query is undecided without
    /// asking the solver, so callers that would otherwise go on querying, such as one per
    /// constraint group, stop.
    fn query_timeout(&self, cx: &SymCx) -> Result<Option<u32>, SymbolicError> {
        let now = Instant::now();
        if cx.deadline().is_some_and(|deadline| now >= deadline) {
            return Err(SymbolicError::Timeout(self.timeout.unwrap_or_default()));
        }
        if self.unknown_deadline.is_some_and(|deadline| now >= deadline) {
            return Err(SymbolicError::SolverUnknown);
        }
        let Some(deadline) = cx.deadline().into_iter().chain(self.unknown_deadline).min() else {
            return Ok(self.timeout);
        };
        let left = deadline.saturating_duration_since(now);
        let left = u32::try_from(left.as_secs().saturating_add(1)).unwrap_or(u32::MAX);
        Ok(Some(
            self.timeout.filter(|timeout| *timeout > 0).map_or(left, |timeout| timeout.min(left)),
        ))
    }

    /// Returns whether the query is false under both values of the condition of its first `Ite`,
    /// as when it compares words from both arms of one merged branch. An `Ite` that a constraint
    /// compares with zero comes last, as it rarely decides another constraint.
    fn refuted_by_ite_split(&mut self, cx: &mut SymCx, smt_constraints: &[SymBoolExpr]) -> bool {
        let (zero_checks, others) = smt_constraints.iter().partition::<Vec<_>, _>(|constraint| {
            let check = match constraint.kind() {
                SymBoolExprKind::Not(check) => check,
                _ => constraint,
            };
            check
                .zero_check_operand()
                .is_some_and(|word| matches!(word.kind(), SymExprKind::Ite(..)))
        });
        let Some(condition) = others.into_iter().chain(zero_checks).find_map(|constraint| {
            constraint
                .visit_exprs(&mut |word| match word.kind() {
                    SymExprKind::Ite(condition, _, _) => ControlFlow::Break(condition.clone()),
                    _ => ControlFlow::Continue(()),
                })
                .break_value()
        }) else {
            return false;
        };
        let negated = condition.clone().not(cx);
        [condition, negated].into_iter().all(|branch| {
            let mut split = smt_constraints.to_vec();
            split.push(branch);
            normalize_constraints_for_solver_cached(cx, &split, &mut self.normalization_cache)
                .iter()
                .any(|constraint| constraint.as_const() == Some(false))
        })
    }
}

/// Returns the constraints of the other side of the branch on `condition` after `base`.
fn branch_complement(
    cx: &mut SymCx,
    condition: &SymBoolExpr,
    base: &[SymBoolExpr],
) -> Vec<SymBoolExpr> {
    let mut complement = Vec::with_capacity(base.len() + 1);
    complement.extend(base.iter().cloned());
    complement.push(condition.clone().not(cx));
    complement
}

fn cache_result<K, V>(cache: &mut HashMap<K, V>, key: K, value: V, max_entries: usize)
where
    K: Eq + std::hash::Hash,
{
    if cache.len() < max_entries || cache.contains_key(&key) {
        cache.insert(key, value);
    }
}

/// Returns whether `model` satisfies `constraints`, none of which depends on `gasleft()` or on a
/// hash that takes its value from the model, because equal inputs could then hash differently.
fn is_witness(cx: &SymCx, constraints: &[SymBoolExpr], model: &SymbolicModel) -> bool {
    eval_model_constraints(constraints, model)
        && !constraints
            .iter()
            .any(|constraint| constraint.contains_gasleft() || constraint.contains_symbolic_hash())
        && model_storage_consistent(cx, constraints, model)
}

/// Returns an all-zero assignment over every evaluation variable in `constraints` when zeros
/// satisfy `constraints` and no conjunct depends on `gasleft()`.
fn zero_model(constraints: &[SymBoolExpr]) -> Option<SymbolicModel> {
    if constraints.iter().any(SymBoolExpr::contains_gasleft)
        || !eval_model_constraints(constraints, &SymbolicModel::default())
    {
        return None;
    }
    Some(
        collect_constraint_eval_vars(constraints)
            .into_iter()
            .map(|var| (var, U256::ZERO))
            .collect(),
    )
}

/// Returns the single-variable or else the bounded fallback witness of `working_smt` that
/// validates against `constraints` and `plan`.
fn local_fallback_model(
    working_smt: &[SymBoolExpr],
    constraints: &[SymBoolExpr],
    plan: &StorageConsistencyPlan,
) -> Option<SymbolicModel> {
    let validated =
        |mut model| plan.validate_or_repair_model(constraints, &mut model).then_some(model);
    fallback_single_var_model(working_smt)
        .and_then(validated)
        .or_else(|| fallback_bounded_model(working_smt).and_then(validated))
}

/// Splits `constraints` into groups that share no variable or potentially congruent hash, each in
/// the given order. A group keeps each hash with its input variables.
fn independent_constraint_groups(
    constraints: &[SymBoolExpr],
    congruence: &CongruencePlan,
) -> Vec<Vec<SymBoolExpr>> {
    build_constraint_groups(constraints, congruence, |_, _| {})
}

/// Splits `constraints` into groups that share neither syntactic variables nor potentially-aliasing
/// storage reads on the same account (including constraints on their key variables).
fn storage_coupled_constraint_groups(
    cx: &mut SymCx,
    constraints: &[SymBoolExpr],
    congruence: &CongruencePlan,
) -> Vec<Vec<SymBoolExpr>> {
    build_constraint_groups(constraints, congruence, |first_with_var, parent| {
        link_aliasing_storage_groups(cx, constraints, first_with_var, parent);
    })
}

fn build_constraint_groups(
    constraints: &[SymBoolExpr],
    congruence: &CongruencePlan,
    link_extra: impl FnOnce(&HashMap<Symbol, usize>, &mut [usize]),
) -> Vec<Vec<SymBoolExpr>> {
    if constraints.len() <= 1 {
        return if constraints.is_empty() { Vec::new() } else { vec![constraints.to_vec()] };
    }

    let mut parent = (0..constraints.len()).collect::<Vec<_>>();
    let mut first_with_var = HashMap::<Symbol, usize>::default();
    let mut first_with_array = HashMap::<Symbol, usize>::default();
    for (index, constraint) in constraints.iter().enumerate() {
        let mut vars = SymbolicVars::default();
        constraint.collect_vars(&mut vars);
        for var in vars {
            let first = *first_with_var.entry(var).or_insert(index);
            union_roots(&mut parent, first, index);
        }
        let mut arrays = HashMap::<Symbol, bool>::default();
        constraint.collect_arrays(&mut arrays);
        for array in arrays.into_keys() {
            let first = *first_with_array.entry(array).or_insert(index);
            union_roots(&mut parent, first, index);
        }
    }
    if (1..parent.len()).any(|index| find_root(&mut parent, index) != 0) {
        congruence.link_congruent_hash_groups(&first_with_var, &mut parent);
        link_extra(&first_with_var, &mut parent);
    }

    let mut groups = Vec::<Vec<SymBoolExpr>>::new();
    let mut group_of_root = HashMap::<usize, usize>::default();
    for (index, constraint) in constraints.iter().enumerate() {
        let group = *group_of_root.entry(find_root(&mut parent, index)).or_insert_with(|| {
            groups.push(Vec::new());
            groups.len() - 1
        });
        groups[group].push(constraint.clone());
    }
    groups
}

/// Normalizes satisfiability constraints and removes soundly redundant constraints.
fn normalize_sat_constraints(
    cx: &mut SymCx,
    constraints: &[SymBoolExpr],
    normalization_cache: &mut NormalizationCache,
) -> Vec<SymBoolExpr> {
    normalize_sat_constraints_with_congruence(cx, constraints, normalization_cache).0
}

fn normalize_sat_constraints_with_congruence(
    cx: &mut SymCx,
    constraints: &[SymBoolExpr],
    normalization_cache: &mut NormalizationCache,
) -> (Vec<SymBoolExpr>, Option<CongruencePlan>) {
    let normalized = normalize_constraints_for_solver_cached(cx, constraints, normalization_cache);
    let constraints = normalization_cache.remove_implied_monotonic_constraints(normalized);
    remove_witnessed_isolated_hash_constraints(cx, constraints)
}

/// Removes independently satisfiable constraints over one uncoupled opaque hash symbol, returning
/// any `CongruencePlan` that stays valid for the surviving constraints.
///
/// SMT treats symbolic hashes as uninterpreted bit-vector symbols coupled only by functional
/// congruence axioms. If a constraint's only SMT symbol is a hash unused by other constraints and
/// not coupled to another hash, a concrete witness proves that it cannot affect conjunction
/// satisfiability. The witness is discarded because hash values are not replayable inputs.
fn remove_witnessed_isolated_hash_constraints(
    cx: &mut SymCx,
    constraints: Vec<SymBoolExpr>,
) -> (Vec<SymBoolExpr>, Option<CongruencePlan>) {
    if !constraints
        .iter()
        .any(|constraint| constraint.contains_keccak() || constraint.contains_symbolic_hash())
    {
        return (constraints, Some(CongruencePlan::default()));
    }

    let mut symbol_constraint_counts = HashMap::<Symbol, usize>::default();
    let hash_candidates = constraints
        .iter()
        .map(|constraint| {
            if constraint.contains_array_select() {
                return None;
            }
            let mut symbols = SymbolicVars::default();
            let contains_hash = collect_solver_vars(constraint, &mut symbols);
            for symbol in &symbols {
                *symbol_constraint_counts.entry(*symbol).or_default() += 1;
            }
            if contains_hash && symbols.len() == 1 { symbols.first().copied() } else { None }
        })
        .collect::<Vec<_>>();

    if !hash_candidates.iter().any(|candidate| {
        candidate.is_some_and(|sym| symbol_constraint_counts.get(&sym) == Some(&1))
    }) {
        return (constraints, None);
    }

    let plan = CongruencePlan::new(&constraints);
    let coupled = plan.coupled_hash_symbols();
    let filtered = constraints
        .into_iter()
        .zip(hash_candidates)
        .filter_map(|(constraint, candidate)| {
            let Some(symbol) = candidate.filter(|symbol| {
                symbol_constraint_counts.get(symbol) == Some(&1) && !coupled.contains(symbol)
            }) else {
                return Some(constraint);
            };
            let abstracted = constraint.fold_exprs(cx, &mut |cx, expr| match expr.kind() {
                SymExprKind::Keccak { name, .. } | SymExprKind::Hash { name, .. }
                    if *name == symbol =>
                {
                    SymExpr::get_var(cx, symbol)
                }
                _ => expr,
            });
            let removable = fallback_single_var_model(std::slice::from_ref(&abstracted)).is_some();
            (!removable).then_some(constraint)
        })
        .collect::<Vec<_>>();
    // Pruning only removes single-symbol constraints for uncoupled hashes, so every pair in
    // `plan` stays valid for `filtered` without rebuilding it.
    (filtered, Some(plan))
}

/// Collects variables as the SMT writer sees them, stopping at opaque hash leaves.
pub(super) fn collect_solver_vars(constraint: &SymBoolExpr, vars: &mut SymbolicVars) -> bool {
    let mut contains_hash = false;
    let _ = visit_unique_solver::<()>(std::iter::empty(), std::iter::once(constraint), |expr| {
        contains_hash |=
            matches!(expr.kind(), SymExprKind::Keccak { .. } | SymExprKind::Hash { .. });
        vars.extend(expr.kind().get_var());
        ControlFlow::Continue(())
    });
    contains_hash
}

/// Returns the variables that [`SymBoolExpr::collect_vars`] on each of `constraints` in turn
/// collects.
fn collect_constraint_vars<'a>(
    constraints: impl IntoIterator<Item = &'a SymBoolExpr>,
) -> SymbolicVars {
    let mut vars = SymbolicVars::default();
    for constraint in constraints {
        constraint.collect_vars(&mut vars);
    }
    vars
}

/// Returns the array symbols that `constraints` read, each with whether it holds bytes.
fn collect_constraint_arrays<'a>(
    constraints: impl IntoIterator<Item = &'a SymBoolExpr>,
) -> HashMap<Symbol, bool> {
    let mut arrays = HashMap::default();
    for constraint in constraints {
        constraint.collect_arrays(&mut arrays);
    }
    arrays
}

/// Returns the variables that [`SymBoolExpr::collect_eval_vars`] on each of `constraints` in turn
/// collects.
fn collect_constraint_eval_vars(constraints: &[SymBoolExpr]) -> SymbolicVars {
    let mut vars = SymbolicVars::default();
    for constraint in constraints {
        constraint.collect_eval_vars(&mut vars);
    }
    vars
}

#[derive(Clone, Debug, Default)]
struct PortfolioScheduler {
    history: Vec<VecDeque<PortfolioSchedulerSignal>>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PortfolioSchedulerSignal {
    Winner { speed_bonus: i64 },
    InvalidModel,
    Error,
    Unknown,
    Neutral,
}

impl PortfolioSchedulerSignal {
    /// Returns the scheduler signal represented by one solver run summary.
    fn from_summary(summary: &SolverRunSummary) -> Self {
        let speed_bonus = PORTFOLIO_SCHEDULER_MAX_SPEED_BONUS.saturating_sub(
            summary.elapsed.as_millis().min(PORTFOLIO_SCHEDULER_SPEED_BONUS_CAP_MS) as i64,
        );
        match (summary.winner, summary.outcome) {
            (true, SolverOutcome::SatValid | SolverOutcome::Unsat) => Self::Winner { speed_bonus },
            (_, SolverOutcome::SatInvalid) => Self::InvalidModel,
            (_, SolverOutcome::Error | SolverOutcome::Unexpected) => Self::Error,
            (_, SolverOutcome::Unknown | SolverOutcome::TimeoutOrUnknown) => Self::Unknown,
            _ => Self::Neutral,
        }
    }

    /// Returns the numeric score contribution for adaptive portfolio ordering.
    const fn score(self) -> i64 {
        match self {
            Self::Winner { speed_bonus } => 1_000 + speed_bonus,
            Self::InvalidModel => -1_000,
            Self::Error => -750,
            Self::Unknown => -250,
            Self::Neutral => 0,
        }
    }
}

impl PortfolioScheduler {
    /// Returns configured commands ordered by recent portfolio performance.
    fn ordered_commands(&mut self, commands: &[SolverCommand]) -> Vec<(usize, SolverCommand)> {
        self.history.resize_with(commands.len(), VecDeque::new);
        let mut ordered = commands.iter().cloned().enumerate().collect::<Vec<_>>();
        ordered.sort_by(|(left_index, _), (right_index, _)| {
            self.score(*right_index)
                .cmp(&self.score(*left_index))
                .then_with(|| left_index.cmp(right_index))
        });
        ordered
    }

    /// Records one query's portfolio summaries against original configured solver indexes.
    fn record(
        &mut self,
        ordered_commands: &[(usize, SolverCommand)],
        summaries: &[SolverRunSummary],
    ) {
        let winner_run_index =
            summaries.iter().find(|summary| summary.winner).and_then(|summary| summary.index);
        for summary in summaries {
            let Some(run_index) = summary.index else { continue };
            let Some((configured_index, _)) = ordered_commands.get(run_index) else { continue };
            let Some(history) = self.history.get_mut(*configured_index) else { continue };
            let signal = PortfolioSchedulerSignal::from_summary(summary);
            // Decay stale wins for a solver that started ahead of the winner and was overtaken.
            let overtaken = winner_run_index.is_some_and(|winner| run_index < winner);
            if matches!(signal, PortfolioSchedulerSignal::Neutral) && !overtaken {
                continue;
            }
            history.push_back(signal);
            if history.len() > PORTFOLIO_SCHEDULER_HISTORY {
                history.pop_front();
            }
        }
    }

    /// Returns the recent-performance score for one configured solver index.
    fn score(&self, index: usize) -> i64 {
        self.history
            .get(index)
            .into_iter()
            .flatten()
            .rev()
            .enumerate()
            .map(|(age, signal)| {
                let recency = PORTFOLIO_SCHEDULER_HISTORY
                    .saturating_sub(age)
                    .max(PORTFOLIO_SCHEDULER_MIN_RECENCY_WEIGHT as usize)
                    as i64;
                recency * signal.score()
            })
            .sum()
    }
}

/// Returns the subprocess commands for the configured SMT solver setup.
pub(crate) fn solver_commands_for_config(
    config: &SymbolicConfig,
) -> Result<Vec<SolverCommand>, SolverConfigError> {
    if let Some(command) = config.solver_command.as_deref().filter(|command| !command.is_empty()) {
        return Ok(vec![SolverCommand::new(split_solver_command(command)?, false)?]);
    }

    let portfolio = config
        .solver_portfolio
        .iter()
        .map(|entry| entry.trim())
        .filter(|entry| !entry.is_empty())
        .collect::<Vec<_>>();
    if !portfolio.is_empty() {
        return portfolio.into_iter().map(solver_command_for_portfolio_entry).collect();
    }

    Ok(vec![named_solver_command(&config.solver)?])
}

/// Returns the default command for a known solver name.
pub(crate) fn named_solver_command(solver: &str) -> Result<SolverCommand, SolverConfigError> {
    let (parts, smt_timeout, persistent_session) = match solver {
        "z3" => (vec!["z3", "-in", "-smt2"], true, true),
        "yices" => (vec!["yices-smt2", "--bvconst-in-decimal"], false, false),
        "cvc5" => (
            vec![
                "cvc5",
                "--produce-models",
                "--lang",
                "smt2",
                "--bv-print-consts-as-indexed-symbols",
            ],
            false,
            false,
        ),
        "cvc5-int" => (
            vec![
                "cvc5",
                "--produce-models",
                "--lang",
                "smt2",
                "--bv-print-consts-as-indexed-symbols",
                "--solve-bv-as-int=iand",
                "--iand-mode=bitwise",
            ],
            false,
            false,
        ),
        "bitwuzla" => (vec!["bitwuzla", "--produce-models"], false, true),
        "bitwuzla-abs" => (vec!["bitwuzla", "--produce-models", "--abstraction"], false, true),
        // Preserve existing behavior for custom z3-compatible executable names/paths.
        custom => (vec![custom, "-in", "-smt2"], true, false),
    };
    let parts = parts.into_iter().map(str::to_string).collect::<Vec<_>>();
    let mut command = SolverCommand::new(parts, smt_timeout)?;
    command.persistent_session = persistent_session;
    Ok(command)
}

/// Returns whether a `bitwuzla --version` output string is `>= 0.10.0`.
///
/// Bitwuzla releases prior to `0.10.0` did not clear `d_decl_funs` on `(reset)`, causing a
/// use-after-free on subsequent `(get-model)` queries.
fn bitwuzla_version_supports_reset(version: &str) -> bool {
    for token in version.split_whitespace() {
        let token = token.trim_start_matches('v');
        let mut parts = token.split('.');
        let (Some(major), Some(minor)) = (parts.next(), parts.next()) else {
            continue;
        };
        let Ok(major) = major.parse::<u32>() else {
            continue;
        };
        let minor = minor.split(|ch: char| !ch.is_ascii_digit()).next().unwrap_or_default();
        let Ok(minor) = minor.parse::<u32>() else {
            continue;
        };
        return (major, minor) >= (0, 10);
    }
    false
}

/// Returns whether the installed `bitwuzla` binary is `>= 0.10.0` and safe to reuse with `(reset)`.
///
/// The first query that needs it checks `bitwuzla --version` once per process.
fn bitwuzla_supports_session() -> bool {
    static SUPPORTED: OnceLock<bool> = OnceLock::new();
    *SUPPORTED.get_or_init(|| {
        let Ok(child) = Command::new("bitwuzla")
            .arg("--version")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
        else {
            return false;
        };
        let mut child = SolverChild::new(child);
        let mut output = SolverOutput::new(child.child_mut());
        let started = Instant::now();
        let timeout = Duration::from_secs(5);
        loop {
            if output.closed() {
                match child.child_mut().try_wait() {
                    Ok(Some(status)) if status.success() => break,
                    Ok(Some(_)) | Err(_) => return false,
                    Ok(None) => {}
                }
            }
            let Some(wait) = solver_wait_duration(started.elapsed(), Some(timeout)) else {
                return false;
            };
            let waited = if output.closed() {
                child.child_mut().wait_timeout(wait)
            } else {
                output.read(wait).map(|()| None)
            };
            match waited {
                Ok(Some(status)) if status.success() => break,
                Ok(Some(_)) | Err(_) => return false,
                Ok(None) => {}
            }
        }
        output.finish().ok().is_some_and(|(stdout, _)| bitwuzla_version_supports_reset(&stdout))
    })
}

/// Returns z3 on the integer encoding for `integer_encoding = "auto"`, or `None` when z3 is not
/// installed.
///
/// The first query that needs it checks z3 once per process.
fn int_racer() -> Option<&'static SolverCommand> {
    static RACER: OnceLock<Option<SolverCommand>> = OnceLock::new();
    RACER
        .get_or_init(|| {
            let mut command = named_solver_command("z3").expect("known solver name");
            command.int_encoding = true;
            command.display = "z3-int".to_string();
            let mut child = spawn_version_check(&command.program).ok()?;
            matches!(
                child.child_mut().wait_timeout(Duration::from_secs(5)),
                Ok(Some(status)) if status.success()
            )
            .then_some(command)
        })
        .as_ref()
}

/// Returns the command for one configured portfolio entry.
pub(crate) fn solver_command_for_portfolio_entry(
    entry: &str,
) -> Result<SolverCommand, SolverConfigError> {
    if entry.chars().any(|ch| ch.is_whitespace() || matches!(ch, '"' | '\'' | '\\')) {
        SolverCommand::new(split_solver_command(entry)?, false)
    } else {
        named_solver_command(entry)
    }
}

/// Splits a shell-like solver command into argv parts.
pub(crate) fn split_solver_command(command: &str) -> Result<Vec<String>, SolverConfigError> {
    let parts = shlex::split(command).ok_or(SolverConfigError::InvalidShellQuoting)?;
    if parts.is_empty() {
        return Err(SolverConfigError::EmptyCommand);
    }

    Ok(parts)
}

#[derive(Debug)]
enum SolverProcessOutcome {
    Output(String),
    Unknown,
    Cancelled,
    Error(String),
}

impl SolverProcessOutcome {
    fn into_result(self) -> Result<String, SymbolicError> {
        match self {
            Self::Output(output) => Ok(output),
            Self::Unknown => Err(SymbolicError::SolverUnknown),
            Self::Cancelled => {
                warn!("solver query was cancelled");
                Err(SymbolicError::Solver("solver query was cancelled".to_string()))
            }
            Self::Error(err) => Err(SymbolicError::Solver(err)),
        }
    }
}

struct SolverProcessResult {
    index: usize,
    display: String,
    scheduled_after: Duration,
    started_after: Duration,
    elapsed: Duration,
    outcome: SolverProcessOutcome,
    /// Whether the solver received the whole query.
    delivered: bool,
    session: Option<SolverSession>,
}

#[derive(Debug)]
struct ScheduledSolver {
    index: usize,
    command: SolverCommand,
    launch_after: Duration,
}

#[derive(Debug)]
struct SolverCommandRun {
    output: Result<String, SymbolicError>,
    summaries: Vec<SolverRunSummary>,
    /// Byte lengths of the queries that solvers received.
    delivered: Vec<usize>,
}

#[derive(Debug)]
pub(crate) struct SolverRunSummary {
    index: Option<usize>,
    display: String,
    scheduled_after: Option<Duration>,
    started_after: Option<Duration>,
    elapsed: Duration,
    outcome: SolverOutcome,
    detail: Option<String>,
    winner: bool,
}

impl SolverRunSummary {
    /// Builds a portfolio run summary with no detail or winner marker.
    pub(crate) const fn new(display: String, elapsed: Duration, outcome: SolverOutcome) -> Self {
        Self {
            index: None,
            display,
            scheduled_after: None,
            started_after: None,
            elapsed,
            outcome,
            detail: None,
            winner: false,
        }
    }

    /// Attaches the configured portfolio order and launch delay to this summary.
    pub(crate) const fn with_schedule(
        mut self,
        index: usize,
        scheduled_after: Duration,
        started_after: Option<Duration>,
    ) -> Self {
        self.index = Some(index);
        self.scheduled_after = Some(scheduled_after);
        self.started_after = started_after;
        self
    }

    fn with_detail(mut self, detail: String) -> Self {
        self.detail = Some(detail);
        self
    }

    /// Marks this solver run as the portfolio result winner.
    pub(crate) const fn winner(mut self) -> Self {
        self.winner = true;
        self
    }
}

/// Runs one or more solver commands, each on its query in `texts`, and returns the first decisive
/// SMT-LIB response.
///
/// A `sat` wins at once, after validating its model when `model_constraints` is set. An `unsat`
/// wins at once with `first_unsat` (in the integer encoding race or when
/// `solver_portfolio_first_unsat` is enabled), and otherwise only after every solver finished
/// without a winning `sat`.
fn run_solver_commands(
    cx: &SymCx,
    commands: &[SolverCommand],
    texts: &[&str],
    timeout: Option<Duration>,
    model_constraints: Option<&[SymBoolExpr]>,
    first_unsat: bool,
    sessions: &mut HashMap<String, Vec<SolverSession>>,
) -> SolverCommandRun {
    if commands.is_empty() {
        return SolverCommandRun {
            output: Err(SymbolicError::Solver("symbolic solver portfolio is empty".to_string())),
            summaries: Vec::new(),
            delivered: Vec::new(),
        };
    }
    if commands.len() == 1 {
        let (outcome, delivered) = if commands[0].supports_session() {
            let session = sessions.get_mut(&commands[0].display).and_then(Vec::pop);
            let (outcome, delivered, returned) = run_solver_with_session(
                &commands[0],
                texts[0],
                timeout,
                timeout,
                &AtomicBool::new(false),
                session,
            );
            if let Some(session) = returned {
                sessions.entry(commands[0].display.clone()).or_default().push(session);
            }
            (outcome, delivered)
        } else {
            run_solver_process(&commands[0], texts[0], timeout, &AtomicBool::new(false))
        };
        let delivered = if delivered { vec![texts[0].len()] } else { Vec::new() };
        return SolverCommandRun {
            output: outcome.into_result(),
            summaries: Vec::new(),
            delivered,
        };
    }

    let cancel = Arc::new(AtomicBool::new(false));
    let (tx, rx) = mpsc::channel();
    thread::scope(|scope| {
        let started_at = Instant::now();
        let mut pending = scheduled_portfolio(commands);
        let mut running = 0usize;

        let mut saw_unknown = false;
        let mut saw_unsat = false;
        let mut saw_invalid_sat_model = false;
        let mut errors = Vec::new();
        // The first invalid model's error and output, and how many later ones repeated the error.
        let mut invalid_model = None::<(SymbolicError, String)>;
        let mut repeated_invalid_models = 0;
        let mut decisive = None;
        let mut summaries = Vec::new();
        let mut delivered = Vec::new();

        while running > 0 || !pending.is_empty() {
            if decisive.is_none() {
                let now = started_at.elapsed();
                let mut launched = false;
                while pending
                    .front()
                    .is_some_and(|solver| solver.launch_after <= now || (running == 0 && !launched))
                {
                    let solver = pending.pop_front().expect("pending solver exists");
                    let started_after = started_at.elapsed();
                    // A staged solver gets only what is left of the query's timeout, and none
                    // starts once it is spent.
                    let timeout = timeout.map(|timeout| timeout.saturating_sub(started_after));
                    if timeout.is_some_and(|timeout| timeout.is_zero()) {
                        summaries.push(summary_for_unstarted_solver(solver));
                        saw_unknown = true;
                        continue;
                    }
                    let smt = texts[solver.index];
                    let tx = tx.clone();
                    let cancel = Arc::clone(&cancel);
                    let use_session = solver.command.supports_session();
                    let session = use_session
                        .then(|| sessions.get_mut(&solver.command.display).and_then(Vec::pop))
                        .flatten();
                    running += 1;
                    launched = true;
                    scope.spawn(move || {
                        let start = Instant::now();
                        let (outcome, delivered, session) = if use_session {
                            run_solver_with_session(
                                &solver.command,
                                smt,
                                timeout,
                                timeout,
                                &cancel,
                                session,
                            )
                        } else {
                            let (outcome, delivered) =
                                run_solver_process(&solver.command, smt, timeout, &cancel);
                            (outcome, delivered, None)
                        };
                        let _ = tx.send(SolverProcessResult {
                            index: solver.index,
                            display: solver.command.display,
                            scheduled_after: solver.launch_after,
                            started_after,
                            elapsed: start.elapsed(),
                            outcome,
                            delivered,
                            session,
                        });
                    });
                }
            }

            if running == 0 {
                continue;
            }

            let result = if decisive.is_none() {
                next_portfolio_launch_wait(started_at, &pending)
                    .map_or_else(|| rx.recv().ok(), |wait| rx.recv_timeout(wait).ok())
            } else {
                rx.recv().ok()
            };
            let Some(result) = result else {
                continue;
            };
            running = running.saturating_sub(1);
            let SolverProcessResult {
                index,
                display,
                scheduled_after,
                started_after,
                elapsed,
                outcome,
                delivered: received,
                session,
            } = result;
            if received {
                delivered.push(texts[index].len());
            }
            let summary = |display, outcome| {
                SolverRunSummary::new(display, elapsed, outcome).with_schedule(
                    index,
                    scheduled_after,
                    Some(started_after),
                )
            };
            if decisive.is_some() {
                let (outcome, detail) = match outcome {
                    SolverProcessOutcome::Output(output) => match first_line(&output) {
                        "sat" => (SolverOutcome::SatAfterWinner, None),
                        "unsat" => (SolverOutcome::UnsatAfterWinner, None),
                        "unknown" => (SolverOutcome::UnknownAfterWinner, None),
                        line => (SolverOutcome::Unexpected, Some(line.to_string())),
                    },
                    SolverProcessOutcome::Unknown => (SolverOutcome::TimeoutOrUnknown, None),
                    SolverProcessOutcome::Cancelled => (SolverOutcome::Cancelled, None),
                    SolverProcessOutcome::Error(err) => (SolverOutcome::Error, Some(err)),
                };
                if !matches!(outcome, SolverOutcome::Unexpected)
                    && let Some(session) = session
                {
                    sessions.entry(display.clone()).or_default().push(session);
                }
                summaries.push(SolverRunSummary { detail, ..summary(display, outcome) });
                continue;
            }
            let mut keep_session = session;
            match outcome {
                SolverProcessOutcome::Output(output) if first_line(&output) == "sat" => {
                    if let Some(constraints) = model_constraints
                        && let Err(err) = parse_and_validate_model(cx, &output, constraints)
                    {
                        if !matches!(err, SymbolicError::InvalidKeccakModel) {
                            keep_session = None;
                        }
                        if let Some(session) = keep_session {
                            sessions.entry(display.clone()).or_default().push(session);
                        }
                        summaries.push(
                            summary(display.clone(), SolverOutcome::SatInvalid)
                                .with_detail(err.to_string()),
                        );
                        saw_invalid_sat_model = true;
                        errors.push(format!("{display}: {err}"));
                        match &invalid_model {
                            Some((first, _)) if first.to_string() == err.to_string() => {
                                repeated_invalid_models += 1;
                            }
                            Some(_) => {}
                            None => invalid_model = Some((err, output)),
                        }
                        continue;
                    }
                    if let Some(session) = keep_session {
                        sessions.entry(display.clone()).or_default().push(session);
                    }
                    summaries.push(summary(display, SolverOutcome::SatValid).winner());
                    decisive = Some(output);
                    cancel.store(true, Ordering::SeqCst);
                    while let Some(solver) = pending.pop_front() {
                        summaries.push(summary_for_unstarted_solver(solver));
                    }
                }
                SolverProcessOutcome::Output(output) if first_line(&output) == "unsat" => {
                    if let Some(session) = keep_session {
                        sessions.entry(display.clone()).or_default().push(session);
                    }
                    let summary = summary(display, SolverOutcome::Unsat);
                    // After an invalid model the solvers disagree, and the query fails below.
                    if first_unsat && !saw_invalid_sat_model {
                        summaries.push(summary.winner());
                        decisive = Some(output);
                        cancel.store(true, Ordering::SeqCst);
                        while let Some(solver) = pending.pop_front() {
                            summaries.push(summary_for_unstarted_solver(solver));
                        }
                    } else {
                        summaries.push(summary);
                        saw_unsat = true;
                    }
                }
                SolverProcessOutcome::Output(output) if first_line(&output) == "unknown" => {
                    if let Some(session) = keep_session {
                        sessions.entry(display.clone()).or_default().push(session);
                    }
                    summaries.push(summary(display, SolverOutcome::Unknown));
                    saw_unknown = true;
                }
                SolverProcessOutcome::Output(output) => {
                    let first_line = first_line(&output).to_string();
                    summaries.push(
                        summary(display.clone(), SolverOutcome::Unexpected)
                            .with_detail(first_line.clone()),
                    );
                    errors.push(format!("{display}: unexpected solver response `{first_line}`"));
                }
                SolverProcessOutcome::Unknown => {
                    summaries.push(summary(display, SolverOutcome::TimeoutOrUnknown));
                    saw_unknown = true;
                }
                SolverProcessOutcome::Cancelled => {
                    summaries.push(summary(display, SolverOutcome::Cancelled));
                }
                SolverProcessOutcome::Error(err) => {
                    summaries.push(
                        summary(display.clone(), SolverOutcome::Error).with_detail(err.clone()),
                    );
                    errors.push(format!("{display}: {err}"));
                }
            }
        }

        if decisive.is_none()
            && saw_unsat
            && !saw_invalid_sat_model
            && let Some(summary) =
                summaries.iter_mut().find(|summary| summary.outcome == SolverOutcome::Unsat)
        {
            summary.winner = true;
        }

        let output = if let Some(output) = decisive {
            Ok(output)
        } else if saw_invalid_sat_model {
            // One message serves when several solvers' models failed the same check and nothing
            // else went wrong. A solver that answered unsat disagrees with a model that only
            // contradicts the Keccak heuristic, so that disagreement stays a solver error.
            // Otherwise such a model goes to the caller, which validates it again and can use it.
            match invalid_model {
                Some((SymbolicError::InvalidKeccakModel, _)) if saw_unsat => {
                    Err(SymbolicError::Solver(errors.join("; ")))
                }
                Some((SymbolicError::InvalidKeccakModel, output))
                    if repeated_invalid_models + 1 == errors.len() =>
                {
                    Ok(output)
                }
                Some((err, _))
                    if repeated_invalid_models > 0
                        && repeated_invalid_models + 1 == errors.len() =>
                {
                    Err(err)
                }
                _ => Err(SymbolicError::Solver(errors.join("; "))),
            }
        } else if saw_unsat {
            Ok("unsat\n".to_string())
        } else if saw_unknown {
            Err(SymbolicError::SolverUnknown)
        } else {
            Err(SymbolicError::Solver(errors.join("; ")))
        };

        SolverCommandRun { output, summaries, delivered }
    })
}

/// Returns the staged launch plan for a configured portfolio.
fn scheduled_portfolio(commands: &[SolverCommand]) -> VecDeque<ScheduledSolver> {
    commands
        .iter()
        .cloned()
        .enumerate()
        .map(|(index, command)| ScheduledSolver {
            index,
            command,
            launch_after: portfolio_launch_delay(index),
        })
        .collect()
}

/// Returns when the solver at `index` should be started, relative to query start.
const fn portfolio_launch_delay(index: usize) -> Duration {
    match index {
        0 => Duration::ZERO,
        1 => SECOND_PORTFOLIO_SOLVER_DELAY,
        index => RESCUE_PORTFOLIO_SOLVER_DELAY.saturating_mul(index.saturating_sub(1) as u32),
    }
}

/// Returns how long the supervisor can wait before the next pending solver is due.
fn next_portfolio_launch_wait(
    started_at: Instant,
    pending: &VecDeque<ScheduledSolver>,
) -> Option<Duration> {
    pending.front().map(|solver| {
        solver.launch_after.checked_sub(started_at.elapsed()).unwrap_or(Duration::ZERO)
    })
}

/// Summarizes a solver that was never launched because the portfolio already won.
fn summary_for_unstarted_solver(solver: ScheduledSolver) -> SolverRunSummary {
    SolverRunSummary::new(solver.command.display, Duration::ZERO, SolverOutcome::NotStarted)
        .with_schedule(solver.index, solver.launch_after, None)
}

/// Formats solver portfolio outcome diagnostics.
fn format_solver_portfolio_summaries(summaries: &[SolverRunSummary]) -> String {
    let mut output = String::new();
    let _ = writeln!(output, "--- symbolic solver portfolio outcomes ---");
    for summary in summaries {
        let marker = if summary.winner { " winner" } else { "" };
        let schedule = summary.index.zip(summary.scheduled_after).map(|(index, delay)| {
            let started = summary
                .started_after
                .map(|started| format!(" started +{started:.3?}"))
                .unwrap_or_default();
            format!("#{} scheduled +{delay:.3?}{started} ", index + 1)
        });
        let _ = write!(
            output,
            "{}{}: {} in {:.3?}{}",
            schedule.as_deref().unwrap_or_default(),
            summary.display,
            summary.outcome,
            summary.elapsed,
            marker
        );
        if let Some(detail) = summary.detail.as_deref().filter(|detail| !detail.is_empty()) {
            let _ = write!(output, " ({detail})");
        }
        let _ = writeln!(output);
    }
    output
}

pub(crate) struct SolverSession {
    child: SolverChild,
    stdin: SolverInput,
    output: SolverOutput,
}

fn is_query_end_line(line: &str) -> bool {
    let line = line.trim();
    line == SOLVER_QUERY_END
        || line
            .strip_prefix('"')
            .and_then(|inner| inner.strip_suffix('"'))
            .is_some_and(|inner| inner == SOLVER_QUERY_END)
}

/// Scans newly arrived complete lines in `bytes` starting at `*scanned`, returning the byte offset
/// where the [`SOLVER_QUERY_END`] marker line begins.
fn find_query_end_line(bytes: &[u8], scanned: &mut usize) -> Option<usize> {
    while let Some(rel_nl) = bytes[*scanned..].iter().position(|&byte| byte == b'\n') {
        let line_start = *scanned;
        let line_end = line_start + rel_nl;
        *scanned = line_end + 1;
        if let Ok(line) = std::str::from_utf8(&bytes[line_start..line_end])
            && is_query_end_line(line)
        {
            return Some(line_start);
        }
    }
    None
}

impl SolverSession {
    fn spawn(command: &SolverCommand) -> Result<Self, String> {
        let mut child = spawn_solver_process(command)?;
        let stdin = child.child_mut().stdin.take().expect("piped solver stdin is available");
        let output = SolverOutput::new(child.child_mut());
        Ok(Self { child, stdin: SolverInput::Open(stdin), output })
    }

    const fn is_alive(&self) -> bool {
        self.output.pipes[0].is_some()
    }

    fn query(
        &mut self,
        command: &SolverCommand,
        smt: &str,
        timeout: Option<Duration>,
        smt_timeout: Option<Duration>,
        cancel: &AtomicBool,
    ) -> (SolverProcessOutcome, bool) {
        let started_at = Instant::now();
        self.output.bytes[0].clear();
        self.output.bytes[1].clear();
        // `(reset)` keeps options in z3, so set or clear `:timeout` on every query.
        let smt = if command.smt_timeout {
            let timeout_ms = smt_timeout
                .map(|timeout| timeout.as_millis().clamp(1, u32::MAX as u128) as u32)
                .unwrap_or(0);
            format!(
                "(reset)\n(set-option :timeout {timeout_ms})\n{smt}(echo \"{SOLVER_QUERY_END}\")\n"
            )
        } else {
            format!("(reset)\n{smt}(echo \"{SOLVER_QUERY_END}\")\n")
        };
        if let Err(err) = self.stdin.write(&smt, true) {
            return (
                SolverProcessOutcome::Error(format!("failed to write solver query: {err}")),
                false,
            );
        }
        let mut scanned = 0;
        loop {
            let delivered = match self.stdin.written(Duration::ZERO) {
                Ok(delivered) => delivered,
                Err(err) => {
                    return (
                        SolverProcessOutcome::Error(format!("failed to write solver query: {err}")),
                        false,
                    );
                }
            };
            if cancel.load(Ordering::SeqCst) {
                return (SolverProcessOutcome::Cancelled, delivered);
            }
            if let Some(marker_start) = find_query_end_line(&self.output.bytes[0], &mut scanned) {
                match self.stdin.written(SOLVER_WRITE_GRACE) {
                    Ok(true) => {}
                    Ok(false) => {
                        return (
                            SolverProcessOutcome::Error(format!(
                                "failed to write solver query: {}",
                                std::io::Error::from(std::io::ErrorKind::TimedOut)
                            )),
                            false,
                        );
                    }
                    Err(err) => {
                        return (
                            SolverProcessOutcome::Error(format!(
                                "failed to write solver query: {err}"
                            )),
                            false,
                        );
                    }
                }
                let output =
                    String::from_utf8_lossy(&self.output.bytes[0][..marker_start]).into_owned();
                self.output.bytes[0].clear();
                self.output.bytes[1].clear();
                return (SolverProcessOutcome::Output(output), true);
            }
            if self.output.pipes[0].is_none() {
                if self.output.pipes[1].is_some() {
                    let _ = self.output.read(SOLVER_EXIT_GRACE);
                }
                let stdout = String::from_utf8_lossy(&self.output.bytes[0]).into_owned();
                let stderr = String::from_utf8_lossy(&self.output.bytes[1]).into_owned();
                let outcome = match self.child.child_mut().wait_timeout(SOLVER_EXIT_GRACE) {
                    Ok(Some(status)) => SolverProcessOutcome::Error(solver_exit_error(
                        command, status, &stdout, &stderr,
                    )),
                    Ok(None) => SolverProcessOutcome::Error(
                        "solver stdout closed before the query completed".to_string(),
                    ),
                    Err(err) => SolverProcessOutcome::Error(format!(
                        "failed to query solver process status: {err}"
                    )),
                };
                return (outcome, delivered);
            }
            let Some(wait) = solver_wait_duration(started_at.elapsed(), timeout) else {
                return (SolverProcessOutcome::Unknown, delivered);
            };
            if let Err(err) = self.output.read(wait) {
                return (
                    SolverProcessOutcome::Error(format!("failed to read solver output: {err}")),
                    delivered,
                );
            }
        }
    }
}

impl Drop for SolverSession {
    fn drop(&mut self) {
        // Close stdin before killing the child so wrapper descendants observe EOF rather than
        // blocking; `SolverOutput` reads on the calling thread and drops without joining.
        self.stdin = SolverInput::Closed;
        self.child.terminate();
    }
}

/// Runs `smt` on an existing or newly spawned [`SolverSession`], falling back to a one-shot
/// process if the session fails. Returns the healthy session when it can be reused.
fn run_solver_with_session(
    command: &SolverCommand,
    smt: &str,
    timeout: Option<Duration>,
    smt_timeout: Option<Duration>,
    cancel: &AtomicBool,
    session: Option<SolverSession>,
) -> (SolverProcessOutcome, bool, Option<SolverSession>) {
    let mut session = match session {
        Some(session) => session,
        None => match SolverSession::spawn(command) {
            Ok(session) => session,
            Err(err) => return (SolverProcessOutcome::Error(err), false, None),
        },
    };
    let started = Instant::now();
    let (outcome, delivered) = session.query(command, smt, timeout, smt_timeout, cancel);
    match outcome {
        SolverProcessOutcome::Output(output) => {
            let reusable =
                session.is_alive() && matches!(first_line(&output), "sat" | "unsat" | "unknown");
            (SolverProcessOutcome::Output(output), delivered, reusable.then_some(session))
        }
        SolverProcessOutcome::Error(_) if !cancel.load(Ordering::SeqCst) => {
            drop(session);
            // The fresh process gets only what the session left of the timeout.
            let remaining = timeout.map(|timeout| timeout.saturating_sub(started.elapsed()));
            if remaining.is_some_and(|remaining| remaining.is_zero()) {
                return (SolverProcessOutcome::Unknown, delivered, None);
            }
            let (outcome, fallback_delivered) = run_solver_process(command, smt, remaining, cancel);
            (outcome, delivered || fallback_delivered, None)
        }
        other => (other, delivered, None),
    }
}

/// Spawns `program --version` with no standard streams, to check that it runs.
fn spawn_version_check(program: &str) -> std::io::Result<SolverChild> {
    Command::new(program)
        .arg("--version")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map(SolverChild::new)
}

fn spawn_solver_process(command: &SolverCommand) -> Result<SolverChild, String> {
    Command::new(&command.program)
        .args(&command.args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map(SolverChild::new)
        .map_err(|err| format!("failed to spawn `{}`: {err}", command.display))
}

/// Runs one solver process to completion, timeout, or cooperative cancellation, and returns its
/// outcome and whether it received the whole query.
fn run_solver_process(
    command: &SolverCommand,
    smt: &str,
    timeout: Option<Duration>,
    cancel: &AtomicBool,
) -> (SolverProcessOutcome, bool) {
    let mut child = match spawn_solver_process(command) {
        Ok(child) => child,
        Err(err) => return (SolverProcessOutcome::Error(err), false),
    };
    let mut output = SolverOutput::new(child.child_mut());
    let write_error = |err| {
        let err = format!("failed to write solver query: {err}");
        (SolverProcessOutcome::Error(err), false)
    };

    let started_at = Instant::now();
    let stdin = child.child_mut().stdin.take().expect("piped solver stdin is available");
    let mut input = SolverInput::Open(stdin);
    let query = if command.smt_timeout
        && let Some(timeout) = timeout
    {
        let timeout_ms = timeout.as_millis().clamp(1, u32::MAX as u128) as u32;
        std::borrow::Cow::Owned(format!("(set-option :timeout {timeout_ms})\n{smt}"))
    } else {
        std::borrow::Cow::Borrowed(smt)
    };
    if let Err(err) = input.write(&query, false) {
        return write_error(err);
    }
    let status = loop {
        let delivered = match input.written(Duration::ZERO) {
            Ok(delivered) => delivered,
            Err(err) => return write_error(err),
        };
        if cancel.load(Ordering::SeqCst) {
            return (SolverProcessOutcome::Cancelled, delivered);
        }

        // A solver that finished during the last wait counts even if the timeout just passed.
        if output.closed() {
            match child.child_mut().try_wait() {
                Ok(Some(status)) => break status,
                Ok(None) => {}
                Err(err) => {
                    let err = format!("failed to wait for solver process: {err}");
                    return (SolverProcessOutcome::Error(err), delivered);
                }
            }
        }

        let Some(wait) = solver_wait_duration(started_at.elapsed(), timeout) else {
            return (SolverProcessOutcome::Unknown, delivered);
        };

        // Read the output until every writer closes it, since a wrapper may hand it to a solver
        // that outlives the wrapper, and then wait for the process itself.
        let waited = if output.closed() {
            child.child_mut().wait_timeout(wait)
        } else {
            output.read(wait).map(|()| None)
        };
        match waited {
            Ok(Some(status)) => break status,
            Ok(None) => {}
            Err(err) => {
                let err = format!("failed to wait for solver process: {err}");
                return (SolverProcessOutcome::Error(err), delivered);
            }
        }
    };
    // The solver is gone, so the write ends now unless a descendant keeps the pipe open.
    match input.written(SOLVER_WRITE_GRACE) {
        Ok(true) => {}
        Ok(false) => return write_error(std::io::ErrorKind::TimedOut.into()),
        Err(err) => return write_error(err),
    }
    let (stdout, stderr) = match output.finish() {
        Ok(output) => output,
        Err(err) => {
            let err = format!("failed to read solver output: {err}");
            return (SolverProcessOutcome::Error(err), true);
        }
    };
    if !status.success() && !is_z3_model_unavailable(command, smt, status, &stdout, &stderr) {
        let err = solver_exit_error(command, status, &stdout, &stderr);
        return (SolverProcessOutcome::Error(err), true);
    }
    (SolverProcessOutcome::Output(stdout), true)
}

/// Returns whether z3 itself answered `unsat` or `unknown` and then failed only the query's
/// `(get-model)`, which it reports on standard output with exit status 1. The answer then stands;
/// any other failure, including from a configured wrapper, stays an error.
fn is_z3_model_unavailable(
    command: &SolverCommand,
    smt: &str,
    status: std::process::ExitStatus,
    stdout: &str,
    stderr: &str,
) -> bool {
    let mut lines = stdout.lines().map(str::trim).filter(|line| !line.is_empty());
    command.is_z3()
        && smt.contains("(get-model)")
        && status.code() == Some(1)
        && stderr.trim().is_empty()
        && lines.next().is_some_and(|answer| matches!(answer, "unsat" | "unknown"))
        && lines.next().is_some_and(|line| {
            line.starts_with("(error ") && line.contains("model is not available")
        })
        && lines.next().is_none()
}

/// Standard input of a running solver process.
enum SolverInput {
    Open(ChildStdin),
    /// A thread still writes the query and then sends the pipe back if it stays open. Nobody joins
    /// it, since a solver that does not read its input blocks it.
    Writing(Receiver<std::io::Result<Option<ChildStdin>>>),
    Closed,
}

impl SolverInput {
    /// Sends `query` to the solver without waiting for the solver to read it, and then closes the
    /// input unless `keep_open` is set. The solver must have read the previous query.
    fn write(&mut self, query: &str, keep_open: bool) -> std::io::Result<()> {
        self.written(SOLVER_WRITE_GRACE)?;
        let Self::Open(mut stdin) = std::mem::replace(self, Self::Closed) else {
            return Err(std::io::ErrorKind::BrokenPipe.into());
        };
        let (head, tail) = query.as_bytes().split_at(query.len().min(SOLVER_PIPE_CAPACITY));
        stdin.write_all(head)?;
        if !tail.is_empty() {
            let tail = tail.to_vec();
            let (tx, rx) = mpsc::channel();
            thread::spawn(move || {
                let _ = tx.send(stdin.write_all(&tail).map(|()| keep_open.then_some(stdin)));
            });
            *self = Self::Writing(rx);
        } else if keep_open {
            *self = Self::Open(stdin);
        }
        Ok(())
    }

    /// Waits up to `wait` for the end of the last write, and returns whether it ended.
    fn written(&mut self, wait: Duration) -> std::io::Result<bool> {
        let Self::Writing(writer) = self else { return Ok(true) };
        let result = match writer.recv_timeout(wait) {
            Ok(result) => result,
            Err(RecvTimeoutError::Timeout) => return Ok(false),
            Err(RecvTimeoutError::Disconnected) => Err(std::io::ErrorKind::BrokenPipe.into()),
        };
        *self = Self::Closed;
        if let Some(stdin) = result? {
            *self = Self::Open(stdin);
        }
        Ok(true)
    }
}

/// Standard output and error of a running solver process, read on the waiting thread while it
/// runs, so output larger than a pipe buffer cannot block it, and dropped on a timeout without
/// leaving a reader behind, even when a wrapper's descendants keep the pipes open.
struct SolverOutput {
    pipes: [Option<std::fs::File>; 2],
    bytes: [Vec<u8>; 2],
}

impl SolverOutput {
    fn new(child: &mut Child) -> Self {
        #[cfg(unix)]
        type Pipe = std::os::fd::OwnedFd;
        #[cfg(windows)]
        type Pipe = std::os::windows::io::OwnedHandle;
        let pipe = |pipe: Option<Pipe>| pipe.map(std::fs::File::from);
        Self {
            pipes: [
                pipe(child.stdout.take().map(Into::into)),
                pipe(child.stderr.take().map(Into::into)),
            ],
            bytes: Default::default(),
        }
    }

    /// Whether every writer closed both pipes.
    fn closed(&self) -> bool {
        self.pipes.iter().all(Option::is_none)
    }

    /// Waits up to `wait` for output and reads what arrived.
    #[cfg(unix)]
    fn read(&mut self, wait: Duration) -> std::io::Result<()> {
        use rustix::event::{PollFd, PollFlags, Timespec, poll};

        let mut fds = self
            .pipes
            .iter()
            .flatten()
            .map(|pipe| PollFd::new(pipe, PollFlags::IN))
            .collect::<Vec<_>>();
        let timeout = Timespec::try_from(wait).ok();
        match poll(&mut fds, timeout.as_ref()) {
            Ok(_) => {}
            Err(rustix::io::Errno::INTR) => return Ok(()),
            Err(err) => return Err(err.into()),
        }
        let ready = fds.iter().map(|fd| !fd.revents().is_empty()).collect::<Vec<_>>();
        let mut ready = ready.into_iter();
        for index in 0..self.pipes.len() {
            if self.pipes[index].is_some() && ready.next().unwrap_or_default() {
                self.read_pipe(index)?;
            }
        }
        Ok(())
    }

    /// Waits up to `wait` for output and reads what arrived. Anonymous pipes cannot be polled on
    /// Windows, so this peeks at each pipe and sleeps briefly between peeks.
    #[cfg(windows)]
    fn read(&mut self, wait: Duration) -> std::io::Result<()> {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::{
            Foundation::{ERROR_BROKEN_PIPE, GetLastError},
            System::Pipes::PeekNamedPipe,
        };

        let deadline = Instant::now() + wait;
        loop {
            let mut progressed = false;
            for index in 0..self.pipes.len() {
                let Some(pipe) = &self.pipes[index] else { continue };
                let mut available = 0u32;
                // SAFETY: the handle is an open pipe owned by `pipe`, and the call reads no data.
                let peeked = unsafe {
                    PeekNamedPipe(
                        pipe.as_raw_handle(),
                        std::ptr::null_mut(),
                        0,
                        std::ptr::null_mut(),
                        &mut available,
                        std::ptr::null_mut(),
                    )
                };
                if peeked == 0 {
                    // SAFETY: reads the calling thread's last error code.
                    if unsafe { GetLastError() } != ERROR_BROKEN_PIPE {
                        return Err(std::io::Error::last_os_error());
                    }
                    self.pipes[index] = None;
                    progressed = true;
                } else if available > 0 {
                    self.read_pipe(index)?;
                    progressed = true;
                }
            }
            let now = Instant::now();
            if progressed || self.closed() || now >= deadline {
                return Ok(());
            }
            thread::sleep((deadline - now).min(Duration::from_millis(5)));
        }
    }

    /// Reads from a pipe that has data or reached its end, so the read does not block.
    fn read_pipe(&mut self, index: usize) -> std::io::Result<()> {
        let Some(pipe) = &mut self.pipes[index] else { return Ok(()) };
        let mut chunk = [0; 1 << 16];
        match pipe.read(&mut chunk) {
            Ok(0) => self.pipes[index] = None,
            Ok(read) => self.bytes[index].extend_from_slice(&chunk[..read]),
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => {}
            Err(err) => return Err(err),
        }
        Ok(())
    }

    fn finish(self) -> std::io::Result<(String, String)> {
        Ok(self.bytes.map(|bytes| String::from_utf8_lossy(&bytes).into_owned()).into())
    }
}

fn solver_wait_duration(elapsed: Duration, timeout: Option<Duration>) -> Option<Duration> {
    let Some(timeout) = timeout else {
        return Some(SOLVER_CANCEL_CHECK_INTERVAL);
    };
    let remaining = timeout.checked_sub(elapsed)?;
    if remaining.is_zero() { None } else { Some(remaining.min(SOLVER_CANCEL_CHECK_INTERVAL)) }
}

struct SolverChild {
    child: Option<Child>,
}

impl SolverChild {
    const fn new(child: Child) -> Self {
        Self { child: Some(child) }
    }

    const fn child_mut(&mut self) -> &mut Child {
        self.child.as_mut().expect("solver child exists")
    }

    fn terminate(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

impl Drop for SolverChild {
    fn drop(&mut self) {
        self.terminate();
    }
}

fn solver_exit_error(
    command: &SolverCommand,
    status: std::process::ExitStatus,
    stdout: &str,
    stderr: &str,
) -> String {
    let mut message = format!("`{}` exited with {status}", command.display);
    if !stderr.trim().is_empty() {
        message.push_str(": ");
        message.push_str(stderr.trim());
    }
    if !stdout.trim().is_empty() {
        message.push_str("; stdout: ");
        message.push_str(stdout.trim());
    }
    message
}

fn parse_and_validate_model(
    cx: &SymCx,
    output: &str,
    constraints: &[SymBoolExpr],
) -> Result<(), SymbolicError> {
    let vars = collect_constraint_vars(constraints);
    let arrays = collect_constraint_arrays(constraints);
    validate_parsed_model(constraints, &parse_model_for_vars(cx, output, vars, arrays)?)
}

fn parse_model_for_plan(
    cx: &SymCx,
    output: &str,
    constraints: &[SymBoolExpr],
    working_smt: &[SymBoolExpr],
    plan: &StorageConsistencyPlan,
) -> Result<SymbolicModel, SymbolicError> {
    let mut vars = collect_constraint_vars(constraints.iter().chain(working_smt));
    let arrays = collect_constraint_arrays(constraints.iter().chain(working_smt));
    plan.collect_key_vars(&mut vars);
    parse_model_for_vars(cx, output, vars, arrays)
}

/// Parses the values that a solver model assigns to `vars` and `arrays`.
fn parse_model_for_vars(
    cx: &SymCx,
    output: &str,
    vars: SymbolicVars,
    arrays: HashMap<Symbol, bool>,
) -> Result<SymbolicModel, SymbolicError> {
    let symbols =
        vars.into_iter().map(|symbol| (cx.symbol_name(symbol), symbol)).collect::<HashMap<_, _>>();
    let array_symbols = arrays
        .into_keys()
        .map(|symbol| (cx.symbol_name(symbol), symbol))
        .collect::<HashMap<_, _>>();
    let mut values = SymbolicModel::default();
    parse_model_values(output, &symbols, &array_symbols, &mut values)?;
    Ok(values)
}

fn validate_parsed_model(
    constraints: &[SymBoolExpr],
    model: &SymbolicModel,
) -> Result<(), SymbolicError> {
    if eval_model_constraints(constraints, model) {
        return Ok(());
    }
    // Blame the hash heuristics only when every constraint the model fails depends on them, so an
    // unrelated encoding bug on a path that also hashes still fails loudly. A SHA256 hash the model
    // leaves free evaluates to the hash of its input, which the solver does not know.
    let keccak_only = constraints
        .iter()
        .filter(|constraint| !eval_model_constraints(std::slice::from_ref(constraint), model))
        .all(|constraint| {
            constraint.visit_bool(|expr| {
                matches!(
                    expr.kind(),
                    SymExprKind::Keccak { .. } | SymExprKind::Hash { algorithm: "sha256", .. }
                )
            })
        });
    debug!(
        constraint_count = constraints.len(),
        keccak_only, "solver model does not satisfy path constraints"
    );
    if keccak_only {
        Err(SymbolicError::InvalidKeccakModel)
    } else {
        Err(SymbolicError::Solver("solver model does not satisfy path constraints".to_string()))
    }
}

fn parse_model_values(
    output: &str,
    symbols: &HashMap<&str, Symbol>,
    array_symbols: &HashMap<&str, Symbol>,
    values: &mut SymbolicModel,
) -> Result<(), SymbolicError> {
    let mut tokens = Vec::new();
    let mut atom_start = None;
    for (idx, c) in output.char_indices() {
        if c.is_whitespace() || matches!(c, '(' | ')') {
            if let Some(start) = atom_start.take() {
                tokens.push(&output[start..idx]);
            }
            if !c.is_whitespace() {
                tokens.push(&output[idx..idx + c.len_utf8()]);
            }
        } else if atom_start.is_none() {
            atom_start = Some(idx);
        }
    }
    if let Some(start) = atom_start {
        tokens.push(&output[start..]);
    }
    let mut tokens = tokens.into_iter();
    let mut sexps = Vec::new();
    while let Some(sexp) = ModelSexp::parse(&mut tokens) {
        sexps.push(sexp);
    }
    let mut unary_fns = HashMap::<&str, (&str, &ModelSexp<'_>)>::default();
    for sexp in &sexps {
        sexp.collect_unary_fns(&mut unary_fns);
    }
    for sexp in &sexps {
        sexp.visit_definitions(&unary_fns, symbols, array_symbols, values)?;
    }
    Ok(())
}

/// A model S-expression: solvers print each value as `(define-fun <name> () <sort> <term>)`, and
/// Yices before 2.7 as `(= <name> <term>)`.
enum ModelSexp<'a> {
    Atom(&'a str),
    List(Vec<Self>),
}

impl<'a> ModelSexp<'a> {
    /// Parses one S-expression; returns `None` at the end of the tokens or at a closing paren.
    fn parse(tokens: &mut impl Iterator<Item = &'a str>) -> Option<Self> {
        match tokens.next()? {
            "(" => ensure_sufficient_stack(|| {
                let mut items = Vec::new();
                while let Some(item) = Self::parse(tokens) {
                    items.push(item);
                }
                Some(Self::List(items))
            }),
            ")" => None,
            atom => Some(Self::Atom(atom)),
        }
    }

    /// Collects unary helper definitions `(define-fun <name> ((<param> <sort>)) <ret> <body>)`
    /// that `(_ as-array <name>)` may reference.
    fn collect_unary_fns<'s>(&'s self, out: &mut HashMap<&'a str, (&'a str, &'s Self)>) {
        let Self::List(items) = self else { return };
        if let [Self::Atom("define-fun"), Self::Atom(name), Self::List(args), _, body] =
            items.as_slice()
            && let [Self::List(arg)] = args.as_slice()
            && let [Self::Atom(param), _] = arg.as_slice()
        {
            out.insert(name, (param, body));
            return;
        }
        for item in items {
            item.collect_unary_fns(out);
        }
    }

    /// Inserts the value of each constant or array definition.
    ///
    /// Solvers echo the query's helper definitions, whose terms are not literals, and share
    /// subterms through `let`; neither may take the value of the next definition.
    fn visit_definitions(
        &self,
        unary_fns: &HashMap<&'a str, (&'a str, &Self)>,
        symbols: &HashMap<&str, Symbol>,
        array_symbols: &HashMap<&str, Symbol>,
        values: &mut SymbolicModel,
    ) -> Result<(), SymbolicError> {
        let Self::List(items) = self else { return Ok(()) };
        match items.as_slice() {
            [Self::Atom("define-fun"), Self::Atom(name), Self::List(args), sort, term]
                if args.is_empty() =>
            {
                if sort.is_array_sort() {
                    if let Some(&symbol) = array_symbols.get(name)
                        && let Some(array) = term.array_value(
                            unary_fns,
                            &mut HashMap::default(),
                            &mut HashMap::default(),
                        )?
                    {
                        values.insert_array(symbol, array);
                    }
                } else if let (Self::Atom("Int"), Self::Atom(value)) = (sort, term) {
                    // The integer encoding bounds every word to `[0, 2^256)`, so word values are
                    // nonnegative decimals; other integers belong to helper definitions.
                    if let Some(&symbol) = symbols.get(name)
                        && let Ok(value) = U256::from_str_radix(value, 10)
                    {
                        values.insert(symbol, value);
                    }
                } else if let Some(&symbol) = symbols.get(name)
                    && let Some(value) = term.value(&mut HashMap::default())?
                {
                    values.insert(symbol, value);
                }
            }
            // The body of a helper with arguments compares terms, not a name with its value.
            [Self::Atom("define-fun"), ..] => {}
            [Self::Atom("="), Self::Atom(name), term] => {
                if let Some(&symbol) = symbols.get(name)
                    && let Some(value) = term.value(&mut HashMap::default())?
                {
                    values.insert(symbol, value);
                }
            }
            _ => {
                for item in items {
                    item.visit_definitions(unary_fns, symbols, array_symbols, values)?;
                }
            }
        }
        Ok(())
    }

    fn is_array_sort(&self) -> bool {
        matches!(self, Self::List(items) if matches!(items.first(), Some(Self::Atom("Array"))))
    }

    /// Evaluates an SMT-LIB array term (`(as const ...)`, `store`, `let`, `lambda`, or
    /// `(_ as-array fn)`).
    fn array_value(
        &self,
        unary_fns: &HashMap<&'a str, (&'a str, &Self)>,
        bv_bindings: &mut HashMap<&'a str, U256>,
        array_bindings: &mut HashMap<&'a str, SymbolicArrayModel>,
    ) -> Result<Option<SymbolicArrayModel>, SymbolicError> {
        match self {
            Self::Atom(atom) => Ok(array_bindings.get(atom).cloned()),
            Self::List(items) => match items.as_slice() {
                // `((as const (Array ...)) default)`
                [Self::List(as_const), default]
                    if matches!(
                        as_const.as_slice(),
                        [Self::Atom("as"), Self::Atom("const"), _]
                    ) =>
                {
                    let Some(default) = default.value(bv_bindings)? else {
                        return Ok(None);
                    };
                    Ok(Some(SymbolicArrayModel { default, entries: HashMap::default() }))
                }
                // `(store base index value)`
                [Self::Atom("store"), base, index, value] => {
                    let Some(mut array) =
                        base.array_value(unary_fns, bv_bindings, array_bindings)?
                    else {
                        return Ok(None);
                    };
                    let Some(index) = index.value(bv_bindings)? else {
                        return Ok(None);
                    };
                    let Some(value) = value.value(bv_bindings)? else {
                        return Ok(None);
                    };
                    array.entries.insert(index, value);
                    Ok(Some(array))
                }
                // `(_ as-array fn_name)`
                [Self::Atom("_"), Self::Atom("as-array"), Self::Atom(fn_name)] => {
                    let Some(&(param, body)) = unary_fns.get(fn_name) else {
                        return Ok(None);
                    };
                    body.eval_ite_array_body(param, bv_bindings)
                }
                // `(lambda ((x (_ BitVec 256))) body)`
                [Self::Atom("lambda"), Self::List(args), body]
                    if let [Self::List(arg)] = args.as_slice()
                        && let [Self::Atom(param), _] = arg.as_slice() =>
                {
                    body.eval_ite_array_body(param, bv_bindings)
                }
                // `(let ((name term) ...) body)`
                [Self::Atom("let"), Self::List(pairs), body] => {
                    let mut local_bvs = bv_bindings.clone();
                    let mut local_arrays = array_bindings.clone();
                    for pair in pairs {
                        if let Self::List(pair) = pair
                            && let [Self::Atom(name), term] = pair.as_slice()
                        {
                            if let Some(array) =
                                term.array_value(unary_fns, &mut local_bvs, &mut local_arrays)?
                            {
                                local_arrays.insert(name, array);
                            } else if let Some(val) = term.value(&mut local_bvs)? {
                                local_bvs.insert(name, val);
                            }
                        }
                    }
                    body.array_value(unary_fns, &mut local_bvs, &mut local_arrays)
                }
                _ => Ok(None),
            },
        }
    }

    /// Evaluates a lambda / `as-array` helper body of nested `(ite (= param idx) val else)`.
    fn eval_ite_array_body(
        &self,
        param: &'a str,
        bv_bindings: &mut HashMap<&'a str, U256>,
    ) -> Result<Option<SymbolicArrayModel>, SymbolicError> {
        if let Some(default) = self.value(bv_bindings)? {
            return Ok(Some(SymbolicArrayModel { default, entries: HashMap::default() }));
        }
        let Self::List(items) = self else { return Ok(None) };
        match items.as_slice() {
            [Self::Atom("ite"), cond, then_term, else_term] => {
                let Some(mut array) = else_term.eval_ite_array_body(param, bv_bindings)? else {
                    return Ok(None);
                };
                let Some(value) = then_term.value(bv_bindings)? else {
                    return Ok(None);
                };
                let mut indices = Vec::new();
                if cond.collect_param_eq_indices(param, bv_bindings, &mut indices)? {
                    for index in indices {
                        array.entries.insert(index, value);
                    }
                    Ok(Some(array))
                } else {
                    Ok(None)
                }
            }
            [Self::Atom("let"), Self::List(pairs), body] => {
                let mut local_bvs = bv_bindings.clone();
                for pair in pairs {
                    if let Self::List(pair) = pair
                        && let [Self::Atom(name), term] = pair.as_slice()
                        && let Some(val) = term.value(&mut local_bvs)?
                    {
                        local_bvs.insert(name, val);
                    }
                }
                body.eval_ite_array_body(param, &mut local_bvs)
            }
            _ => Ok(None),
        }
    }

    fn collect_param_eq_indices(
        &self,
        param: &'a str,
        bv_bindings: &mut HashMap<&'a str, U256>,
        out: &mut Vec<U256>,
    ) -> Result<bool, SymbolicError> {
        let Self::List(items) = self else { return Ok(false) };
        match items.as_slice() {
            [Self::Atom("="), Self::Atom(lhs), rhs] if *lhs == param => {
                let Some(idx) = rhs.value(bv_bindings)? else { return Ok(false) };
                out.push(idx);
                Ok(true)
            }
            [Self::Atom("="), lhs, Self::Atom(rhs)] if *rhs == param => {
                let Some(idx) = lhs.value(bv_bindings)? else { return Ok(false) };
                out.push(idx);
                Ok(true)
            }
            [Self::Atom("or"), disjuncts @ ..] if !disjuncts.is_empty() => {
                for disjunct in disjuncts {
                    if !disjunct.collect_param_eq_indices(param, bv_bindings, out)? {
                        return Ok(false);
                    }
                }
                Ok(true)
            }
            _ => Ok(false),
        }
    }

    /// Evaluates a literal, a `let`-bound name, or a `let` over such terms.
    fn value(&self, bindings: &mut HashMap<&'a str, U256>) -> Result<Option<U256>, SymbolicError> {
        match self {
            Self::Atom(atom) => {
                if let Some(hex) = atom.strip_prefix("#x") {
                    if hex.len() > 64 {
                        return Err(SymbolicError::Solver(
                            "solver hex model value exceeds 256 bits".to_string(),
                        ));
                    }
                    let mut bytes = [0u8; 32];
                    let decoded = alloy_primitives::hex::decode(hex).map_err(|err| {
                        SymbolicError::Solver(format!("invalid solver hex model value: {err}"))
                    })?;
                    let start = 32usize.saturating_sub(decoded.len());
                    bytes[start..start + decoded.len()].copy_from_slice(&decoded);
                    return Ok(Some(U256::from_be_bytes(bytes)));
                }
                if let Some(binary) = atom.strip_prefix("#b") {
                    if binary.len() > 256 {
                        return Err(SymbolicError::Solver(
                            "solver binary model value exceeds 256 bits".to_string(),
                        ));
                    }
                    let parsed = U256::from_str_radix(binary, 2).map_err(|err| {
                        SymbolicError::Solver(format!("invalid solver binary model value: {err}"))
                    })?;
                    return Ok(Some(parsed));
                }
                Ok(bindings.get(atom).copied())
            }
            Self::List(items) => match items.as_slice() {
                [Self::Atom("_"), Self::Atom(bv), _width] if bv.starts_with("bv") => {
                    let parsed = U256::from_str_radix(&bv[2..], 10).map_err(|err| {
                        SymbolicError::Solver(format!("invalid solver decimal model value: {err}"))
                    })?;
                    Ok(Some(parsed))
                }
                [Self::Atom("let"), Self::List(pairs), body] => {
                    for pair in pairs {
                        if let Self::List(pair) = pair
                            && let [Self::Atom(name), term] = pair.as_slice()
                            && let Some(value) = term.value(bindings)?
                        {
                            bindings.insert(name, value);
                        }
                    }
                    ensure_sufficient_stack(|| body.value(bindings))
                }
                _ => Ok(None),
            },
        }
    }
}

fn first_line(output: &str) -> &str {
    output.lines().next().unwrap_or_default().trim()
}

fn is_unknown(output: &Result<String, SymbolicError>) -> bool {
    match output {
        Ok(output) => first_line(output) == "unknown",
        Err(err) => matches!(err, SymbolicError::SolverUnknown),
    }
}

fn unexpected_response(response: &str) -> SymbolicError {
    SymbolicError::Solver(format!("unexpected solver response `{response}`"))
}
