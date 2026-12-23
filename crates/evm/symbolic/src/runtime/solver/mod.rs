//! Solver orchestration, query scheduling, caching, and model validation.

use super::*;
use std::{
    io::{BufRead, BufReader, Read},
    ops::ControlFlow,
    process::{Child, ChildStdin},
    sync::{
        OnceLock,
        mpsc::{Receiver, RecvTimeoutError},
    },
    thread::JoinHandle,
};
use wait_timeout::ChildExt;

mod congruence;
mod fallback;
mod normalize;
mod reasoning;
mod smt;
mod storage;

use congruence::CongruencePlan;
use fallback::{checked_mul_guard_branch_model, hard_arith_fallback_first_vars};
use normalize::{
    NormalizationCache, constraints_are_directly_unsat, normalize_constraints_for_solver_cached,
    sorted_bool_exprs_are_subset,
};
use reasoning::{
    CheckedXorResult, checked_xor_result, product_monotonic_unsat_normalized,
    remove_implied_monotonic_constraints,
};
use smt::{has_nonlinear_arithmetic, write_int_query, write_smt_assertions};
use storage::{
    MAX_STORAGE_CEGAR_ROUNDS, StorageConsistencyPlan, find_root, has_cross_group_storage_aliases,
    link_aliasing_storage_groups, model_storage_consistent, union_roots,
};

pub(crate) use fallback::{
    fallback_bounded_model, fallback_single_var_model, hard_arith_fallback_model,
};

const Z3_QUERY_END: &str = "foundry-query-complete";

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
        Ok(Self { program, args, display, smt_timeout, int_encoding: false })
    }

    /// Returns whether this is z3 itself with its default arguments.
    fn is_plain_z3(&self) -> bool {
        self.program == "z3" && self.args == ["-in", "-smt2"]
    }
}

pub(crate) struct SmtLibSubprocessSolver {
    commands: Result<Vec<SolverCommand>, SolverConfigError>,
    timeout: Option<u32>,
    /// When the current run times out. Queries then stop, and the time left caps each one.
    deadline: Option<Instant>,
    /// One timeout after the first query of the current call that the solver left undecided.
    /// Queries of the same call, such as for other constraint groups or refinement rounds, then
    /// share that time, and past it the call is undecided as well.
    unknown_deadline: Option<Instant>,
    max_queries: usize,
    queries: usize,
    dump_smt: bool,
    portfolio_scheduler: PortfolioScheduler,
    heuristic_witnesses: usize,
    replayable_storage: SymbolicVars,
    normalization_cache: NormalizationCache,
    sat_cache: HashMap<Vec<SymBoolExpr>, bool>,
    model_cache: HashMap<Vec<SymBoolExpr>, SymbolicModel>,
    /// Normalized constraint sets on which the hard-arithmetic witness search found nothing.
    hard_arith_fallback_misses: HashSet<Vec<SymBoolExpr>>,
    /// Cumulative time spent in lazy symbolic-length Keccak congruence refinement for this run.
    symbolic_len_refine_elapsed: Duration,
    /// Normalized constraint sets whose symbolic-length Keccak refinement hit its budget, kept so
    /// a later `model()` call on the same path skips refinement instead of flipping a fallback
    /// `sat` into `unsat`.
    symbolic_len_refine_exhausted: HashSet<Vec<SymBoolExpr>>,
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
    z3_session: Option<Z3Session>,
    /// Whether queries with nonlinear arithmetic also race the integer encoding, from
    /// `integer_encoding = "auto"` without a configured portfolio or command.
    race_int_encoding: bool,
    int_encoding_races: usize,
    int_encoding_unsat: usize,
}

impl SmtLibSubprocessSolver {
    /// Constructs a subprocess solver from Foundry symbolic config.
    pub(crate) fn from_config(config: &SymbolicConfig) -> Self {
        // A configured portfolio keeps its own policy of trusting `unsat` only once every solver
        // finished, so the race only joins the single configured solver.
        let race_int_encoding = config.integer_encoding == SymbolicIntegerEncoding::Auto
            && config.solver_command.as_deref().is_none_or(str::is_empty)
            && config.solver_portfolio.is_empty();
        Self {
            commands: solver_commands_for_config(config),
            timeout: config.timeout,
            deadline: None,
            unknown_deadline: None,
            max_queries: config.max_solver_queries as usize,
            queries: 0,
            dump_smt: config.dump_smt,
            portfolio_scheduler: PortfolioScheduler::default(),
            heuristic_witnesses: 0,
            replayable_storage: SymbolicVars::default(),
            normalization_cache: NormalizationCache::default(),
            sat_cache: HashMap::default(),
            model_cache: HashMap::default(),
            hard_arith_fallback_misses: HashSet::default(),
            symbolic_len_refine_elapsed: Duration::ZERO,
            symbolic_len_refine_exhausted: HashSet::default(),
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
            z3_session: None,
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
        }
    }

    /// Clears cached expression keys tied to a previous symbolic context.
    pub(crate) fn clear_context_caches(&mut self) {
        self.normalization_cache.clear();
        self.sat_cache.clear();
        self.model_cache.clear();
        self.hard_arith_fallback_misses.clear();
        self.symbolic_len_refine_elapsed = Duration::ZERO;
        self.symbolic_len_refine_exhausted.clear();
    }

    /// Sets when the current run times out, or `None` for no wall-clock limit.
    pub(crate) const fn set_deadline(&mut self, deadline: Option<Instant>) {
        self.deadline = deadline;
    }

    /// Returns when the time that the last call left to queries after one the solver left
    /// undecided ends, if it had such a query.
    pub(crate) const fn unknown_deadline(&self) -> Option<Instant> {
        self.unknown_deadline
    }

    /// Verifies that a configured solver can be invoked before exploration starts.
    pub(crate) fn check_available(&self) -> Result<(), SymbolicError> {
        let commands = self.commands()?;
        let mut errors = Vec::new();
        // Availability must not strand a joined live worker before exploration can check its
        // deadline. Share one budget across the portfolio and discard unneeded version output.
        let seconds = self.timeout.filter(|seconds| *seconds > 0).unwrap_or(30);
        let deadline = Instant::now() + Duration::from_secs(seconds.into());
        for command in commands {
            let mut child = match spawn_version_check(&command.program) {
                Ok(child) => child,
                Err(err) => {
                    errors.push(format!("failed to execute `{}`: {err}", command.program));
                    continue;
                }
            };
            match child.child_mut().wait_timeout(deadline.saturating_duration_since(Instant::now()))
            {
                Ok(Some(status)) if status.success() => return Ok(()),
                Ok(Some(_)) => errors
                    .push(format!("`{}` is not a usable SMT solver executable", command.program)),
                Ok(None) => return Err(SymbolicError::Timeout(seconds)),
                Err(err) => errors.push(format!("failed to wait for `{}`: {err}", command.program)),
            }
        }
        Err(SymbolicError::Solver(errors.join("; ")))
    }

    /// Returns satisfiability with path-local storage symbols that concrete replay can set.
    pub(crate) fn is_sat_with_replayable_storage(
        &mut self,
        cx: &mut SymCx,
        constraints: &[SymBoolExpr],
        replayable_storage: &SymbolicVars,
    ) -> Result<bool, SymbolicError> {
        self.with_replayable_storage(replayable_storage, |solver| {
            solver.is_sat_inner(cx, constraints, false).and_then(BranchFeasibility::into_result)
        })
    }

    /// Returns branch feasibility with path-local storage symbols concrete replay can set.
    pub(crate) fn branch_feasibility_with_replayable_storage(
        &mut self,
        cx: &mut SymCx,
        constraints: &[SymBoolExpr],
        replayable_storage: &SymbolicVars,
    ) -> Result<BranchFeasibility, SymbolicError> {
        self.with_replayable_storage(replayable_storage, |solver| {
            solver.is_sat_inner(cx, constraints, true)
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
                    model.extend(zeros);
                } else {
                    match self.model_normalized(cx, group, group, None) {
                        Ok(assignments) => model.extend(assignments),
                        // A group can miss a concrete witness (e.g. for an opaque Keccak) that
                        // the bounded search over the original constraints would find.
                        Err(
                            SymbolicError::Solver(_)
                            | SymbolicError::SolverUnknown
                            | SymbolicError::InvalidKeccakModel,
                        ) => {
                            return self.model_normalized(cx, constraints, &normalized, congruence);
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
        self.model_normalized(cx, constraints, &normalized, congruence.take())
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
            return Err(path_unsat());
        }
        if self.has_cached_unsat_subset(&cache_key) {
            self.cache_sat_result(cache_key.clone(), false);
            self.model_cache.remove(&cache_key);
            trace!("model: normalized unsat subset cache hit");
            return Err(path_unsat());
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
            return Err(path_unsat());
        }
        if let Some(result) = checked_xor_result(constraints) {
            match result {
                CheckedXorResult::Unsat => {
                    self.cache_sat_result(cache_key, false);
                    return Err(path_unsat());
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
                    validate_parsed_model(constraints, model).inspect(|model| {
                        self.cache_sat_model(cache_key, model.clone());
                    })
                }
                "unsat" => {
                    self.model_cache.remove(&cache_key);
                    self.cache_sat_result(cache_key, false);
                    Err(path_unsat())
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
                        let model = validate_parsed_model(constraints, model)?;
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
                        return Err(path_unsat());
                    }
                }
                "unsat" => {
                    self.model_cache.remove(&cache_key);
                    self.cache_sat_result(cache_key, false);
                    return Err(path_unsat());
                }
                "unknown" => return Err(SymbolicError::SolverUnknown),
                other => {
                    return Err(unexpected_response(other));
                }
            }
        }
        Err(SymbolicError::SolverUnknown)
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
        defer_hard_arith_without_witness: bool,
    ) -> Result<BranchFeasibility, SymbolicError> {
        self.sat_queries += 1;
        let (normalized, congruence) = normalize_sat_constraints_with_congruence(
            cx,
            constraints,
            &mut self.normalization_cache,
        );
        self.is_sat_normalized(
            cx,
            constraints,
            &normalized,
            congruence,
            defer_hard_arith_without_witness,
            GroupSplitMode::All,
        )
    }

    fn is_sat_normalized(
        &mut self,
        cx: &mut SymCx,
        constraints: &[SymBoolExpr],
        smt_constraints: &[SymBoolExpr],
        mut congruence: Option<CongruencePlan>,
        defer_hard_arith_without_witness: bool,
        split_mode: GroupSplitMode,
    ) -> Result<BranchFeasibility, SymbolicError> {
        let cache_key = smt_constraints.to_vec();
        if let Some(result) = self.sat_cache.get(&cache_key) {
            self.sat_cache_hits += 1;
            trace!(result, "is_sat: normalized cache hit");
            return Ok(if *result { BranchFeasibility::Sat } else { BranchFeasibility::Unsat });
        }
        if self.has_cached_unsat_subset(&cache_key) {
            self.sat_cache_hits += 1;
            trace!("is_sat: normalized unsat subset cache hit");
            self.cache_sat_result(cache_key, false);
            return Ok(BranchFeasibility::Unsat);
        }
        if defer_hard_arith_without_witness
            && let Some((condition, base)) = constraints.split_last()
            && {
                let normalized_base =
                    normalize_sat_constraints(cx, base, &mut self.normalization_cache);
                self.sat_cache.get(&normalized_base) == Some(&true)
            }
            && {
                let mut complement = Vec::with_capacity(constraints.len());
                complement.extend(base.iter().cloned());
                complement.push(condition.clone().not(cx));
                let normalized_complement =
                    normalize_sat_constraints(cx, &complement, &mut self.normalization_cache);
                self.has_cached_unsat_subset(&normalized_complement)
            }
        {
            self.sat_cache_hits += 1;
            trace!("is_sat: branch complement unsat cache hit");
            self.cache_sat_result(cache_key, true);
            return Ok(BranchFeasibility::Sat);
        }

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
                            self.cache_sat_result(cache_key, false);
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
                            combined.extend(group_model.iter().map(|(&k, &v)| (k, v)));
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
                    self.cache_sat_result(cache_key.to_vec(), false);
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
            self.cache_sat_result(cache_key.to_vec(), true);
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
        if self.queries >= self.max_queries {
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

    fn cache_sat_result(&mut self, key: Vec<SymBoolExpr>, result: bool) {
        cache_result(&mut self.sat_cache, key, result, SYMBOLIC_SOLVER_SAT_CACHE_MAX_ENTRIES);
    }

    fn cache_model_result(&mut self, key: Vec<SymBoolExpr>, model: SymbolicModel) {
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

    /// Returns whether an already-proved unsat constraint set is a subset of `key`.
    fn has_cached_unsat_subset(&self, key: &[SymBoolExpr]) -> bool {
        self.sat_cache
            .iter()
            .any(|(cached_key, result)| !*result && sorted_bool_exprs_are_subset(cached_key, key))
    }

    /// Returns whether an already-exhausted symbolic-length refinement constraint set is a subset
    /// of `key`.
    fn has_exhausted_symbolic_len_refinement(&self, key: &[SymBoolExpr]) -> bool {
        self.symbolic_len_refine_exhausted.contains(key)
            || self
                .symbolic_len_refine_exhausted
                .iter()
                .any(|exhausted| sorted_bool_exprs_are_subset(exhausted, key))
    }

    fn record_exhausted_symbolic_len_refinement(&mut self, key: Vec<SymBoolExpr>) {
        if self.symbolic_len_refine_exhausted.len() < SYMBOLIC_SOLVER_SAT_CACHE_MAX_ENTRIES {
            self.symbolic_len_refine_exhausted.insert(key);
        }
    }

    /// Validates a `sat` output returned by `query_normalized` when the caller supplied
    /// `validation_constraints`, retrying through `run_normalized_query` when racing solvers
    /// could have produced a non-bit-vector invalid model.
    fn finish_symbolic_len_sat_output(
        &mut self,
        cx: &mut SymCx,
        retry_constraints: &[SymBoolExpr],
        output: String,
        model: bool,
        validation_constraints: Option<&[SymBoolExpr]>,
        may_race: bool,
    ) -> Result<String, SymbolicError> {
        if let Some(validation) = validation_constraints {
            match parse_and_validate_model(cx, &output, validation) {
                Ok(_) => return Ok(output),
                Err(err) => {
                    if may_race {
                        self.begin_query()?;
                        return self.run_normalized_query(
                            cx,
                            retry_constraints,
                            model,
                            Some(validation),
                            None,
                        );
                    }
                    return Err(err);
                }
            }
        }
        Ok(output)
    }

    /// Charges any elapsed symbolic-length refinement time, marks `smt_constraints` exhausted so
    /// a follow-up `model()` call skips refinement, and returns `output` after validating it when
    /// requested.
    #[expect(clippy::too_many_arguments)]
    fn fallback_symbolic_len_refinement(
        &mut self,
        cx: &mut SymCx,
        smt_constraints: &[SymBoolExpr],
        base_constraints: &[SymBoolExpr],
        refine_started: Option<Instant>,
        output: String,
        model: bool,
        validation_constraints: Option<&[SymBoolExpr]>,
        may_race: bool,
    ) -> Result<String, SymbolicError> {
        if let Some(started) = refine_started {
            self.symbolic_len_refine_elapsed =
                self.symbolic_len_refine_elapsed.saturating_add(started.elapsed());
        }
        self.record_exhausted_symbolic_len_refinement(smt_constraints.to_vec());
        self.finish_symbolic_len_sat_output(
            cx,
            base_constraints,
            output,
            model,
            validation_constraints,
            may_race,
        )
    }

    /// Sends already-normalized constraints to the configured solver portfolio, lazily refining
    /// bounded symbolic-length `Keccak` congruence axioms only when a solver model violates one.
    fn query_normalized(
        &mut self,
        cx: &mut SymCx,
        smt_constraints: &[SymBoolExpr],
        model: bool,
        validation_constraints: Option<&[SymBoolExpr]>,
        congruence: Option<&CongruencePlan>,
    ) -> Result<String, SymbolicError> {
        const MAX_SYMBOLIC_LEN_CEGAR_ROUNDS: usize = 8;
        const MAX_SYMBOLIC_LEN_QUERY_BUDGET: Duration = Duration::from_secs(2);
        const MAX_SYMBOLIC_LEN_RUN_BUDGET: Duration = Duration::from_secs(4);

        let owned_congruence;
        let congruence = match congruence {
            Some(plan) => plan,
            None => {
                owned_congruence = CongruencePlan::new(smt_constraints);
                &owned_congruence
            }
        };
        let base_constraints = congruence.with_const_congruence_axioms(cx, smt_constraints);
        let run_budget = self
            .timeout
            .filter(|timeout| *timeout > 0)
            .map(|timeout| Duration::from_secs(u64::from(timeout)) / 4)
            .map_or(MAX_SYMBOLIC_LEN_RUN_BUDGET, |quarter| {
                MAX_SYMBOLIC_LEN_RUN_BUDGET.min(quarter)
            });
        if !congruence.has_symbolic_len_pairs()
            || self.symbolic_len_refine_elapsed >= run_budget
            || self.has_exhausted_symbolic_len_refinement(smt_constraints)
        {
            return self.run_normalized_query(
                cx,
                base_constraints.as_ref(),
                model,
                validation_constraints,
                None,
            );
        }

        // Plain `z3` tolerates `(get-model)` after `unsat`, so request the model in one call; for
        // any other solver command (including z3 invoked by path or wrapper), check satisfiability
        // first and only request a model once `sat` is confirmed.
        let fetch_model_eagerly = self.commands()?.iter().all(SolverCommand::is_plain_z3);
        let may_race =
            self.commands()?.len() > 1 || (self.race_int_encoding && int_racer().is_some());
        let ctx = normalize::ConstraintContext::new(base_constraints.as_ref());
        let mut working = base_constraints.as_ref().to_vec();
        let mut added_pairs = HashSet::<(usize, usize)>::default();
        let mut seen_axioms = working.iter().cloned().collect::<HashSet<_>>();
        let mut abstracted = HashMap::<SymExpr, SymExpr>::default();
        let mut last_sat: Option<String> = None;
        let mut refine_started: Option<(Instant, Duration)> = None;

        let remaining_budget = |started: Instant,
                                query_budget: Duration,
                                prior_elapsed: Duration| {
            let query_elapsed = started.elapsed();
            let query_left = query_budget.saturating_sub(query_elapsed);
            let run_left = run_budget.saturating_sub(prior_elapsed.saturating_add(query_elapsed));
            query_left.min(run_left)
        };

        for round in 0..=MAX_SYMBOLIC_LEN_CEGAR_ROUNDS {
            let timeout_cap = if let Some((started, query_budget)) = refine_started {
                let left =
                    remaining_budget(started, query_budget, self.symbolic_len_refine_elapsed);
                if left.is_zero() || self.begin_query().is_err() {
                    let sat = last_sat.take().expect("refinement round has prior sat");
                    return self.fallback_symbolic_len_refinement(
                        cx,
                        smt_constraints,
                        base_constraints.as_ref(),
                        Some(started),
                        sat,
                        model,
                        validation_constraints,
                        may_race,
                    );
                }
                Some(left)
            } else {
                None
            };

            let mut output = match self.run_normalized_query(
                cx,
                &working,
                fetch_model_eagerly,
                None,
                timeout_cap,
            ) {
                Ok(output) => output,
                Err(SymbolicError::SolverUnknown | SymbolicError::Timeout(_))
                    if round > 0
                        && !self.deadline.is_some_and(|deadline| Instant::now() >= deadline) =>
                {
                    let sat = last_sat.take().expect("refinement round has prior sat");
                    return self.fallback_symbolic_len_refinement(
                        cx,
                        smt_constraints,
                        base_constraints.as_ref(),
                        refine_started.map(|(started, _)| started),
                        sat,
                        model,
                        validation_constraints,
                        may_race,
                    );
                }
                Err(err) => {
                    if let Some((started, _)) = refine_started {
                        self.symbolic_len_refine_elapsed =
                            self.symbolic_len_refine_elapsed.saturating_add(started.elapsed());
                    }
                    return Err(err);
                }
            };
            let status = first_line(&output);
            if status != "sat" {
                if status == "unknown"
                    && round > 0
                    && !self.deadline.is_some_and(|deadline| Instant::now() >= deadline)
                    && let Some(sat) = last_sat.take()
                {
                    return self.fallback_symbolic_len_refinement(
                        cx,
                        smt_constraints,
                        base_constraints.as_ref(),
                        refine_started.map(|(started, _)| started),
                        sat,
                        model,
                        validation_constraints,
                        may_race,
                    );
                }
                if let Some((started, _)) = refine_started {
                    self.symbolic_len_refine_elapsed =
                        self.symbolic_len_refine_elapsed.saturating_add(started.elapsed());
                }
                return Ok(output);
            }
            if !fetch_model_eagerly {
                let model_cap = refine_started.map(|(started, query_budget)| {
                    remaining_budget(started, query_budget, self.symbolic_len_refine_elapsed)
                });
                let model_result = if model_cap.is_some_and(|left| left.is_zero()) {
                    Err(SymbolicError::SolverUnknown)
                } else {
                    match self.begin_query() {
                        Ok(()) => self.run_normalized_query(cx, &working, true, None, model_cap),
                        Err(err) => Err(err),
                    }
                };
                output = match model_result {
                    Ok(output) if first_line(&output) == "sat" => output,
                    Ok(output) if first_line(&output) != "unknown" => {
                        if let Some((started, _)) = refine_started {
                            self.symbolic_len_refine_elapsed =
                                self.symbolic_len_refine_elapsed.saturating_add(started.elapsed());
                        }
                        return Ok(output);
                    }
                    Ok(_) | Err(SymbolicError::SolverUnknown | SymbolicError::Timeout(_))
                        if round > 0
                            && !self
                                .deadline
                                .is_some_and(|deadline| Instant::now() >= deadline) =>
                    {
                        let sat = last_sat.take().expect("refinement round has prior sat");
                        return self.fallback_symbolic_len_refinement(
                            cx,
                            smt_constraints,
                            base_constraints.as_ref(),
                            refine_started.map(|(started, _)| started),
                            sat,
                            model,
                            validation_constraints,
                            may_race,
                        );
                    }
                    Err(SymbolicError::SolverQueryLimit(_)) if round > 0 => {
                        let sat = last_sat.take().expect("refinement round has prior sat");
                        return self.fallback_symbolic_len_refinement(
                            cx,
                            smt_constraints,
                            base_constraints.as_ref(),
                            refine_started.map(|(started, _)| started),
                            sat,
                            model,
                            validation_constraints,
                            may_race,
                        );
                    }
                    Ok(_) | Err(SymbolicError::SolverUnknown) => {
                        // Round 0 check-only query answered `sat`, but the model fetch returned
                        // `unknown`. Only a check-only caller can consume the model-less `"sat"`.
                        if !model && validation_constraints.is_none() {
                            return Ok(output);
                        }
                        return Err(SymbolicError::SolverUnknown);
                    }
                    Err(err) => {
                        if let Some((started, _)) = refine_started {
                            self.symbolic_len_refine_elapsed =
                                self.symbolic_len_refine_elapsed.saturating_add(started.elapsed());
                        }
                        return Err(err);
                    }
                };
            }
            let mut vars = SymbolicVars::default();
            for constraint in &working {
                constraint.collect_vars(&mut vars);
            }
            congruence.collect_symbolic_len_vars(&mut vars);
            let parsed = match parse_model_for_vars(cx, &output, vars) {
                Ok(parsed) => parsed,
                Err(err) => {
                    if let Some((started, _)) = refine_started {
                        self.symbolic_len_refine_elapsed =
                            self.symbolic_len_refine_elapsed.saturating_add(started.elapsed());
                    }
                    return Err(err);
                }
            };
            let new_axioms = congruence.violated_symbolic_len_axioms(
                cx,
                &ctx,
                &parsed,
                &mut abstracted,
                &mut added_pairs,
                &mut seen_axioms,
            );
            if new_axioms.is_empty() {
                if let Some((started, _)) = refine_started {
                    self.symbolic_len_refine_elapsed =
                        self.symbolic_len_refine_elapsed.saturating_add(started.elapsed());
                }
                return self.finish_symbolic_len_sat_output(
                    cx,
                    &working,
                    output,
                    model,
                    validation_constraints,
                    may_race,
                );
            }
            // Start the refinement clock at the first violated symbolic-length pair so an
            // ordinary slow base query does not eat into the refinement budget, and also cap
            // each query to a quarter of the remaining run deadline under short timeouts.
            let (started, query_budget) = *refine_started.get_or_insert_with(|| {
                let started = Instant::now();
                let query_budget = self
                    .deadline
                    .map(|deadline| deadline.saturating_duration_since(started) / 4)
                    .map_or(MAX_SYMBOLIC_LEN_QUERY_BUDGET, |quarter| {
                        MAX_SYMBOLIC_LEN_QUERY_BUDGET.min(quarter)
                    });
                (started, query_budget)
            });
            let budget_exhausted = round == MAX_SYMBOLIC_LEN_CEGAR_ROUNDS
                || remaining_budget(started, query_budget, self.symbolic_len_refine_elapsed)
                    .is_zero();
            if budget_exhausted {
                return self.fallback_symbolic_len_refinement(
                    cx,
                    smt_constraints,
                    base_constraints.as_ref(),
                    Some(started),
                    output,
                    model,
                    validation_constraints,
                    may_race,
                );
            }
            last_sat = Some(output);
            working.extend(new_axioms);
        }
        unreachable!("loop returns on final round")
    }

    /// Runs a single SMT query with `smt_constraints` already expanded with congruence axioms.
    fn run_normalized_query(
        &mut self,
        cx: &mut SymCx,
        smt_constraints: &[SymBoolExpr],
        model: bool,
        validation_constraints: Option<&[SymBoolExpr]>,
        timeout_cap: Option<Duration>,
    ) -> Result<String, SymbolicError> {
        let timeout = self.query_timeout()?;
        let mut timeout_duration = timeout
            .filter(|timeout| *timeout > 0)
            .map(|timeout| Duration::from_secs(u64::from(timeout)));
        if let Some(cap) = timeout_cap {
            if cap.is_zero() {
                return Err(SymbolicError::SolverUnknown);
            }
            timeout_duration = Some(timeout_duration.map_or(cap, |duration| duration.min(cap)));
        }
        let timeout_ms = timeout_duration
            .map(|duration| u32::try_from(duration.as_millis().max(1)).unwrap_or(u32::MAX));
        self.smt_queries += 1;
        let build_started = Instant::now();
        let mut vars = SymbolicVars::default();
        for constraint in smt_constraints {
            constraint.collect_vars(&mut vars);
        }

        let configured_commands = self.commands()?.to_vec();
        let ordered_commands = self.portfolio_scheduler.ordered_commands(&configured_commands);
        let mut commands =
            ordered_commands.iter().map(|(_, command)| command.clone()).collect::<Vec<_>>();

        let mut body = String::with_capacity(256 + smt_constraints.len().saturating_mul(192));
        for &var in &vars {
            let name = cx.symbol_name(var);
            let _ = writeln!(body, "(declare-fun {name} () (_ BitVec 256))");
        }
        write_smt_assertions(cx, &mut body, smt_constraints)?;
        body.push_str("(check-sat)\n");
        if model {
            body.push_str("(get-model)\n");
        }
        let bv_query = |timeout_ms: Option<u32>| {
            let mut smt = String::with_capacity(64 + body.len());
            smt.push_str("(set-logic QF_BV)\n");
            if let Some(timeout_ms) = timeout_ms {
                let _ = writeln!(smt, "(set-option :timeout {timeout_ms})");
            }
            smt.push_str(&body);
            smt
        };
        let smt =
            bv_query(timeout_ms.filter(|_| commands.iter().all(|command| command.smt_timeout)));
        let z3_session = matches!(
            commands.as_slice(),
            [command] if command.smt_timeout && command.is_plain_z3()
        );
        let nonlinear = has_nonlinear_arithmetic(smt_constraints);
        let int_smt = if self.race_int_encoding
            && let Some(racer) = int_racer()
        {
            self.int_query(cx, racer.smt_timeout, timeout_ms, &vars, smt_constraints, model)
                .map(|int_smt| (racer, int_smt))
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
            let session_ms = timeout_ms
                .map_or(LINEAR_SESSION_TIMEOUT_MS, |ms| ms.min(LINEAR_SESSION_TIMEOUT_MS));
            let capped = bv_query(Some(session_ms));
            let wall_cap = timeout_duration
                .map_or(Duration::from_secs(1), |duration| duration.min(Duration::from_secs(1)));
            // z3 enforces the timeout itself; the wall-clock limit only bounds an overshoot.
            let outcome = self.query_z3(&commands[1], &capped, Some(wall_cap));
            if !matches!(outcome, SolverProcessOutcome::Error(_)) {
                capped_bytes = Some(capped.len());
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
            _ if z3_session && !raced => {
                let output = self.query_z3(&commands[0], texts[0], timeout_duration).into_result();
                SolverCommandRun { output, summaries: Vec::new(), delivered: vec![texts[0].len()] }
            }
            // The race gets only what the capped attempt left of the query's timeout.
            _ => {
                let remaining =
                    timeout_duration.map(|duration| duration.saturating_sub(started.elapsed()));
                run_solver_commands(cx, &commands, &texts, remaining, validation_constraints, raced)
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
        } else if timeout_cap.is_none() {
            self.portfolio_scheduler.record(&ordered_commands, &result.summaries);
        }
        if self.dump_smt && !result.summaries.is_empty() {
            let _ = write!(
                std::io::stderr(),
                "{}",
                format_solver_portfolio_summaries(&result.summaries)
            );
        }
        let unknown = match &result.output {
            Ok(output) => output.lines().next().is_some_and(|line| line.trim() == "unknown"),
            Err(err) => matches!(err, SymbolicError::SolverUnknown),
        };
        if timeout_cap.is_none() && unknown && self.unknown_deadline.is_none() {
            self.unknown_deadline = self
                .timeout
                .filter(|timeout| *timeout > 0)
                .map(|timeout| Instant::now() + Duration::from_secs(timeout.into()));
        }
        result.output
    }

    /// Returns the integer encoding of a query for the commands that take it, or `None` when an
    /// operator cannot be encoded.
    fn int_query(
        &self,
        cx: &SymCx,
        smt_timeout: bool,
        timeout_ms: Option<u32>,
        vars: &SymbolicVars,
        smt_constraints: &[SymBoolExpr],
        model: bool,
    ) -> Option<String> {
        let mut smt = String::with_capacity(512 + smt_constraints.len().saturating_mul(256));
        smt.push_str("(set-logic QF_NIA)\n");
        if smt_timeout && let Some(timeout_ms) = timeout_ms {
            let _ = writeln!(smt, "(set-option :timeout {timeout_ms})");
        }
        if let Err(reason) = write_int_query(cx, &mut smt, vars, smt_constraints) {
            trace!(reason, "integer encoding unsupported");
            return None;
        }
        smt.push_str("(check-sat)\n");
        if model {
            smt.push_str("(get-model)\n");
        }
        Some(smt)
    }

    fn query_z3(
        &mut self,
        command: &SolverCommand,
        smt: &str,
        timeout: Option<Duration>,
    ) -> SolverProcessOutcome {
        let mut session = match self.z3_session.take() {
            Some(session) => session,
            None => match Z3Session::spawn(command) {
                Ok(session) => session,
                Err(err) => return SolverProcessOutcome::Error(err),
            },
        };
        let started = Instant::now();
        let outcome = session.query(command, smt, timeout);
        match outcome {
            output @ SolverProcessOutcome::Output(_) => {
                self.z3_session = Some(session);
                output
            }
            SolverProcessOutcome::Error(_) => {
                drop(session);
                // The fresh process gets only what the session left of the timeout.
                let timeout = timeout.map(|duration| duration.saturating_sub(started.elapsed()));
                run_solver_process(command, smt, timeout, &AtomicBool::new(false)).0
            }
            other => other,
        }
    }

    /// Returns the timeout in seconds for the next query: the configured one, capped by the time
    /// left before the run's deadline and the current call's unknown deadline. Past the run's
    /// deadline, the run has timed out. Past the unknown deadline, the query is undecided without
    /// asking the solver, so callers that would otherwise go on querying, such as one per
    /// constraint group, stop.
    fn query_timeout(&self) -> Result<Option<u32>, SymbolicError> {
        let now = Instant::now();
        if self.deadline.is_some_and(|deadline| now >= deadline) {
            return Err(SymbolicError::Timeout(self.timeout.unwrap_or_default()));
        }
        if self.unknown_deadline.is_some_and(|deadline| now >= deadline) {
            return Err(SymbolicError::SolverUnknown);
        }
        let Some(deadline) = self.deadline.into_iter().chain(self.unknown_deadline).min() else {
            return Ok(self.timeout);
        };
        let left = deadline.saturating_duration_since(now);
        let left = u32::try_from(left.as_secs().saturating_add(1)).unwrap_or(u32::MAX);
        Ok(Some(
            self.timeout.filter(|timeout| *timeout > 0).map_or(left, |timeout| timeout.min(left)),
        ))
    }

    /// Returns whether the query is false under both values of the condition of its first `Ite`,
    /// as when it compares words from both arms of one merged branch.
    fn refuted_by_ite_split(&mut self, cx: &mut SymCx, smt_constraints: &[SymBoolExpr]) -> bool {
        let Some(condition) = smt_constraints.iter().find_map(|constraint| {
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
            normalize_sat_constraints(cx, &split, &mut self.normalization_cache)
                .iter()
                .any(|constraint| constraint.as_const() == Some(false))
        })
    }
}

fn cache_result<K, V>(cache: &mut HashMap<K, V>, key: K, value: V, max_entries: usize)
where
    K: Eq + std::hash::Hash,
{
    if cache.len() < max_entries || cache.contains_key(&key) {
        cache.insert(key, value);
    }
}

/// Returns an all-zero assignment over every evaluation variable in `constraints` when zeros
/// satisfy `constraints` and no conjunct depends on `gasleft()`.
fn zero_model(constraints: &[SymBoolExpr]) -> Option<SymbolicModel> {
    if constraints.iter().any(SymBoolExpr::contains_gasleft)
        || !eval_model_constraints(constraints, &SymbolicModel::default())
    {
        return None;
    }
    let mut vars = SymbolicVars::default();
    for constraint in constraints {
        constraint.collect_eval_vars(&mut vars);
    }
    Some(vars.into_iter().map(|var| (var, U256::ZERO)).collect())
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
    for (index, constraint) in constraints.iter().enumerate() {
        let mut vars = SymbolicVars::default();
        constraint.collect_vars(&mut vars);
        for var in vars {
            let first = *first_with_var.entry(var).or_insert(index);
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
    let constraints = remove_implied_monotonic_constraints(
        normalize_constraints_for_solver_cached(cx, constraints, normalization_cache),
    );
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
    if !constraints.iter().any(|constraint| {
        constraint.visit_bool(|expr| {
            matches!(expr.kind(), SymExprKind::Keccak { .. } | SymExprKind::Hash { .. })
        })
    }) {
        return (constraints, Some(CongruencePlan::default()));
    }

    let mut symbol_constraint_counts = HashMap::<Symbol, usize>::default();
    let hash_candidates = constraints
        .iter()
        .map(|constraint| {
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
    fn visit_bool(expr: &SymBoolExpr, vars: &mut SymbolicVars) -> bool {
        match expr.kind() {
            SymBoolExprKind::Const(_) => false,
            SymBoolExprKind::Not(expr) => visit_bool(expr, vars),
            SymBoolExprKind::And(exprs) => {
                let mut contains_hash = false;
                for expr in exprs.iter() {
                    contains_hash |= visit_bool(expr, vars);
                }
                contains_hash
            }
            SymBoolExprKind::Cmp(_, left, right) => {
                visit_word(left, vars) | visit_word(right, vars)
            }
        }
    }

    fn visit_word(expr: &SymExpr, vars: &mut SymbolicVars) -> bool {
        match expr.kind() {
            SymExprKind::Const(_) => false,
            SymExprKind::Var(symbol) | SymExprKind::GasLeft(symbol) => {
                vars.insert(*symbol);
                false
            }
            SymExprKind::Keccak { name, .. } | SymExprKind::Hash { name, .. } => {
                vars.insert(*name);
                true
            }
            SymExprKind::Not(expr) => visit_word(expr, vars),
            SymExprKind::BinOp(_, left, right) => visit_word(left, vars) | visit_word(right, vars),
            SymExprKind::TernOp(_, left, right, modulus) => {
                visit_word(left, vars) | visit_word(right, vars) | visit_word(modulus, vars)
            }
            SymExprKind::Ite(condition, then_expr, else_expr) => {
                visit_bool(condition, vars)
                    | visit_word(then_expr, vars)
                    | visit_word(else_expr, vars)
            }
        }
    }

    visit_bool(constraint, vars)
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
        for summary in summaries {
            let Some(run_index) = summary.index else { continue };
            let Some((configured_index, _)) = ordered_commands.get(run_index) else { continue };
            let Some(history) = self.history.get_mut(*configured_index) else { continue };
            let signal = PortfolioSchedulerSignal::from_summary(summary);
            if matches!(signal, PortfolioSchedulerSignal::Neutral) {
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
    let (parts, smt_timeout) = match solver {
        "z3" => (vec!["z3", "-in", "-smt2"], true),
        "yices" => (vec!["yices-smt2", "--bvconst-in-decimal"], false),
        "cvc5" => (
            vec![
                "cvc5",
                "--produce-models",
                "--lang",
                "smt2",
                "--bv-print-consts-as-indexed-symbols",
            ],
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
        ),
        "bitwuzla" => (vec!["bitwuzla", "--produce-models"], false),
        "bitwuzla-abs" => (vec!["bitwuzla", "--produce-models", "--abstraction"], false),
        // Preserve existing behavior for custom z3-compatible executable names/paths.
        custom => (vec![custom, "-in", "-smt2"], true),
    };
    let parts = parts.into_iter().map(str::to_string).collect::<Vec<_>>();
    SolverCommand::new(parts, smt_timeout)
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

#[derive(Debug)]
struct SolverProcessResult {
    index: usize,
    display: String,
    scheduled_after: Duration,
    started_after: Duration,
    elapsed: Duration,
    outcome: SolverProcessOutcome,
    /// Whether the solver received the whole query.
    delivered: bool,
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
/// wins at once with `first_unsat`, as in the integer encoding race, and otherwise only after
/// every solver finished without a winning `sat`.
fn run_solver_commands(
    cx: &SymCx,
    commands: &[SolverCommand],
    texts: &[&str],
    timeout: Option<Duration>,
    model_constraints: Option<&[SymBoolExpr]>,
    first_unsat: bool,
) -> SolverCommandRun {
    if commands.is_empty() {
        return SolverCommandRun {
            output: Err(SymbolicError::Solver("symbolic solver portfolio is empty".to_string())),
            summaries: Vec::new(),
            delivered: Vec::new(),
        };
    }
    if commands.len() == 1 {
        let (outcome, delivered) =
            run_solver_process(&commands[0], texts[0], timeout, &AtomicBool::new(false));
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
        // The first invalid model's error, and how many later ones repeated it.
        let mut invalid_model = None::<SymbolicError>;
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
                    running += 1;
                    launched = true;
                    scope.spawn(move || {
                        let start = Instant::now();
                        let (outcome, delivered) =
                            run_solver_process(&solver.command, smt, timeout, &cancel);
                        let _ = tx.send(SolverProcessResult {
                            index: solver.index,
                            display: solver.command.display,
                            scheduled_after: solver.launch_after,
                            started_after,
                            elapsed: start.elapsed(),
                            outcome,
                            delivered,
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
                summaries.push(SolverRunSummary { detail, ..summary(display, outcome) });
                continue;
            }
            match outcome {
                SolverProcessOutcome::Output(output) if first_line(&output) == "sat" => {
                    if let Some(constraints) = model_constraints
                        && let Err(err) = parse_and_validate_model(cx, &output, constraints)
                    {
                        summaries.push(
                            summary(display.clone(), SolverOutcome::SatInvalid)
                                .with_detail(err.to_string()),
                        );
                        saw_invalid_sat_model = true;
                        errors.push(format!("{display}: {err}"));
                        match &invalid_model {
                            Some(first) if first.to_string() == err.to_string() => {
                                repeated_invalid_models += 1;
                            }
                            Some(_) => {}
                            None => invalid_model = Some(err),
                        }
                        continue;
                    }
                    summaries.push(summary(display, SolverOutcome::SatValid).winner());
                    decisive = Some(output);
                    cancel.store(true, Ordering::SeqCst);
                    while let Some(solver) = pending.pop_front() {
                        summaries.push(summary_for_unstarted_solver(solver));
                    }
                }
                SolverProcessOutcome::Output(output) if first_line(&output) == "unsat" => {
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
            match invalid_model {
                Some(SymbolicError::InvalidKeccakModel) if saw_unsat => {
                    Err(SymbolicError::Solver(errors.join("; ")))
                }
                Some(SymbolicError::InvalidKeccakModel)
                    if repeated_invalid_models + 1 == errors.len() =>
                {
                    Err(SymbolicError::InvalidKeccakModel)
                }
                Some(err)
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

struct Z3Session {
    child: SolverChild,
    stdin: ChildStdin,
    stdout: Receiver<Result<String, String>>,
    stderr: Receiver<String>,
    stdout_thread: Option<JoinHandle<()>>,
    stderr_thread: Option<JoinHandle<()>>,
}

impl Z3Session {
    fn spawn(command: &SolverCommand) -> Result<Self, String> {
        let mut child = spawn_solver_process(command)?;
        let stdin = child.child_mut().stdin.take().expect("piped solver stdin is available");
        let stdout = child.child_mut().stdout.take().expect("piped solver stdout is available");
        let stderr = child.child_mut().stderr.take().expect("piped solver stderr is available");

        let (stdout_tx, stdout_rx) = mpsc::channel();
        let stdout_thread = thread::spawn(move || {
            for line in BufReader::new(stdout).lines() {
                let line = line.map_err(|err| format!("failed to read solver output: {err}"));
                let failed = line.is_err();
                if stdout_tx.send(line).is_err() || failed {
                    break;
                }
            }
        });
        let (stderr_tx, stderr_rx) = mpsc::channel();
        let stderr_thread = thread::spawn(move || {
            let mut stderr = BufReader::new(stderr);
            let mut output = String::new();
            let _ = stderr.read_to_string(&mut output);
            let _ = stderr_tx.send(output);
        });

        Ok(Self {
            child,
            stdin,
            stdout: stdout_rx,
            stderr: stderr_rx,
            stdout_thread: Some(stdout_thread),
            stderr_thread: Some(stderr_thread),
        })
    }

    fn query(
        &mut self,
        command: &SolverCommand,
        smt: &str,
        timeout: Option<Duration>,
    ) -> SolverProcessOutcome {
        if let Err(err) = self
            .stdin
            // `(reset)` keeps options, so clear a timeout an earlier query set.
            .write_all(b"(reset)\n(set-option :timeout 0)\n")
            .and_then(|_| self.stdin.write_all(smt.as_bytes()))
            .and_then(|_| writeln!(self.stdin, "(echo \"{Z3_QUERY_END}\")"))
            .and_then(|_| self.stdin.flush())
        {
            return SolverProcessOutcome::Error(format!("failed to write solver query: {err}"));
        }

        let started_at = Instant::now();
        let mut output = String::new();
        loop {
            let Some(wait) = solver_wait_duration(started_at.elapsed(), timeout) else {
                return SolverProcessOutcome::Unknown;
            };
            match self.stdout.recv_timeout(wait) {
                Ok(Ok(line)) if line == Z3_QUERY_END => {
                    return SolverProcessOutcome::Output(output);
                }
                Ok(Ok(line)) => {
                    output.push_str(&line);
                    output.push('\n');
                }
                Ok(Err(err)) => return SolverProcessOutcome::Error(err),
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => {
                    let stderr =
                        self.stderr.recv_timeout(SOLVER_CANCEL_CHECK_INTERVAL).unwrap_or_default();
                    return match self.child.child_mut().try_wait() {
                        Ok(Some(status)) => SolverProcessOutcome::Error(solver_exit_error(
                            command, status, &output, &stderr,
                        )),
                        Ok(None) => SolverProcessOutcome::Error(
                            "solver stdout closed before the query completed".to_string(),
                        ),
                        Err(err) => SolverProcessOutcome::Error(format!(
                            "failed to query solver process status: {err}"
                        )),
                    };
                }
            }
        }
    }
}

impl Drop for Z3Session {
    fn drop(&mut self) {
        self.child.terminate();
        if let Some(thread) = self.stdout_thread.take() {
            let _ = thread.join();
        }
        if let Some(thread) = self.stderr_thread.take() {
            let _ = thread.join();
        }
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

    if let Some(mut stdin) = child.child_mut().stdin.take()
        && let Err(err) = stdin.write_all(smt.as_bytes())
    {
        let err = format!("failed to write solver query: {err}");
        return (SolverProcessOutcome::Error(err), false);
    }

    let started_at = Instant::now();
    let status = loop {
        if cancel.load(Ordering::SeqCst) {
            return (SolverProcessOutcome::Cancelled, true);
        }

        // A solver that finished during the last wait counts even if the timeout just passed.
        if output.closed() {
            match child.child_mut().try_wait() {
                Ok(Some(status)) => break status,
                Ok(None) => {}
                Err(err) => {
                    let err = format!("failed to wait for solver process: {err}");
                    return (SolverProcessOutcome::Error(err), true);
                }
            }
        }

        let Some(wait) = solver_wait_duration(started_at.elapsed(), timeout) else {
            return (SolverProcessOutcome::Unknown, true);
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
                return (SolverProcessOutcome::Error(err), true);
            }
        }
    };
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
    command.is_plain_z3()
        && smt.contains("(get-model)")
        && status.code() == Some(1)
        && stderr.trim().is_empty()
        && lines.next().is_some_and(|answer| matches!(answer, "unsat" | "unknown"))
        && lines.next().is_some_and(|line| {
            line.starts_with("(error ") && line.contains("model is not available")
        })
        && lines.next().is_none()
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
) -> Result<SymbolicModel, SymbolicError> {
    let mut vars = SymbolicVars::default();
    for constraint in constraints {
        constraint.collect_vars(&mut vars);
    }
    validate_parsed_model(constraints, parse_model_for_vars(cx, output, vars)?)
}

fn parse_model_for_plan(
    cx: &SymCx,
    output: &str,
    constraints: &[SymBoolExpr],
    working_smt: &[SymBoolExpr],
    plan: &StorageConsistencyPlan,
) -> Result<SymbolicModel, SymbolicError> {
    let mut vars = SymbolicVars::default();
    for constraint in constraints.iter().chain(working_smt) {
        constraint.collect_vars(&mut vars);
    }
    plan.collect_key_vars(&mut vars);
    parse_model_for_vars(cx, output, vars)
}

/// Parses the values that a solver model assigns to `vars`.
fn parse_model_for_vars(
    cx: &SymCx,
    output: &str,
    vars: SymbolicVars,
) -> Result<SymbolicModel, SymbolicError> {
    let symbols =
        vars.into_iter().map(|symbol| (cx.symbol_name(symbol), symbol)).collect::<HashMap<_, _>>();
    let mut values = SymbolicModel::default();
    parse_model_values(output, |name, value| {
        if let Some(&symbol) = symbols.get(name) {
            values.insert(symbol, value);
        }
    })?;
    Ok(values)
}

fn validate_parsed_model(
    constraints: &[SymBoolExpr],
    model: SymbolicModel,
) -> Result<SymbolicModel, SymbolicError> {
    if eval_model_constraints(constraints, &model) {
        return Ok(model);
    }
    // Blame the hash heuristics only when every constraint the model fails depends on them, so an
    // unrelated encoding bug on a path that also hashes still fails loudly. A SHA256 hash the model
    // leaves free evaluates to the hash of its input, which the solver does not know.
    let keccak_only = constraints
        .iter()
        .filter(|constraint| !eval_model_constraints(std::slice::from_ref(constraint), &model))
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
    mut insert_value: impl FnMut(&str, U256),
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
    while let Some(sexp) = ModelSexp::parse(&mut tokens) {
        sexp.visit_definitions(&mut insert_value)?;
    }
    Ok(())
}

/// A model S-expression: solvers print each value as `(define-fun <name> () <sort> <term>)`.
enum ModelSexp<'a> {
    Atom(&'a str),
    List(Vec<Self>),
}

impl<'a> ModelSexp<'a> {
    /// Parses one S-expression; returns `None` at the end of the tokens or at a closing paren.
    fn parse(tokens: &mut impl Iterator<Item = &'a str>) -> Option<Self> {
        match tokens.next()? {
            "(" => {
                let mut items = Vec::new();
                while let Some(item) = Self::parse(tokens) {
                    items.push(item);
                }
                Some(Self::List(items))
            }
            ")" => None,
            atom => Some(Self::Atom(atom)),
        }
    }

    /// Inserts the value of each constant definition whose term evaluates to a literal.
    ///
    /// Solvers echo the query's helper definitions, whose terms are not literals, and share
    /// subterms through `let`; neither may take the value of the next definition.
    fn visit_definitions(
        &self,
        insert_value: &mut impl FnMut(&str, U256),
    ) -> Result<(), SymbolicError> {
        let Self::List(items) = self else { return Ok(()) };
        if let [Self::Atom("define-fun"), Self::Atom(name), Self::List(args), sort, term] =
            items.as_slice()
            && args.is_empty()
        {
            // The integer encoding bounds every word to `[0, 2^256)`, so word values are
            // nonnegative decimals; other integers belong to helper definitions.
            if let (Self::Atom("Int"), Self::Atom(value)) = (sort, term) {
                if let Ok(value) = U256::from_str_radix(value, 10) {
                    insert_value(name, value);
                }
            } else if let Some(value) = term.value(&mut HashMap::default())? {
                insert_value(name, value);
            }
            return Ok(());
        }
        for item in items {
            item.visit_definitions(insert_value)?;
        }
        Ok(())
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
                    body.value(bindings)
                }
                _ => Ok(None),
            },
        }
    }
}

fn first_line(output: &str) -> &str {
    output.lines().next().unwrap_or_default().trim()
}

fn path_unsat() -> SymbolicError {
    SymbolicError::Solver("counterexample path became unsat".to_string())
}

fn unexpected_response(response: &str) -> SymbolicError {
    SymbolicError::Solver(format!("unexpected solver response `{response}`"))
}
