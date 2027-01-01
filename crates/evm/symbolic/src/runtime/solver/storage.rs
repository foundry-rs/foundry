//! Lazy CEGAR functional-consistency enforcement for symbolic storage reads.
//!
//! Initial symbolic storage reads remain flat `storage_*` variables in `SymExpr` rather than
//! eager `O(N^2)` ITE chains or SMT arrays/UFs. Before solving, pairs whose keys are proved equal
//! under the current constraint context are unified directly. Any remaining potentially-aliasing
//! pairs are refined lazily in pure `QF_BV` by checking each candidate model against concrete
//! storage slots (evaluating `Keccak` preimages) and adding Ackermann lemmas only for violated
//! pairs.

use super::{normalize::ConstraintContext, *};
use std::collections::BTreeMap;

/// Maximum number of lazy Ackermann refinement rounds per solver query.
pub(super) const MAX_STORAGE_CEGAR_ROUNDS: usize = 32;

/// Maximum number of distinct conflicting values in one colliding slot bucket before switching
/// from all-pairs lemmas to linear star lemmas.
const ALL_PAIRS_CONFLICT_BUCKET_LIMIT: usize = 6;

/// One initial symbolic storage read referenced by a constraint set.
#[derive(Clone)]
pub(crate) struct StorageRead {
    pub(crate) symbol: Symbol,
    pub(crate) address: Address,
    pub(crate) key: SymExpr,
}

/// A set of reads on the same account that evaluated to the same concrete slot with differing
/// values under a candidate model.
pub(super) struct StorageConflict {
    entries: Vec<(usize, U256)>,
}

/// Prepared storage-consistency state for one normalized solver query.
#[derive(Default)]
pub(super) struct StorageConsistencyPlan {
    /// Canonical storage reads (after context-implied unifications) on accounts that have at least
    /// two potentially-aliasing canonical reads.
    reads: Vec<StorageRead>,
    /// Context-implied unifications mapping each eliminated storage symbol to its canonical
    /// symbol.
    substitutions: HashMap<Symbol, Symbol>,
    /// Whether any pair of canonical reads on the same account still has an undecided key
    /// equality.
    unresolved_aliases: bool,
}

impl StorageConsistencyPlan {
    /// Builds a storage-consistency plan for `smt_constraints`.
    pub(super) fn prepare(cx: &mut SymCx, smt_constraints: &[SymBoolExpr]) -> Self {
        let mut all_reads = collect_storage_reads(cx, smt_constraints);
        if all_reads.len() < 2 {
            return Self::default();
        }

        let mut by_address = BTreeMap::<Address, Vec<usize>>::new();
        for (idx, read) in all_reads.iter().enumerate() {
            by_address.entry(read.address).or_default().push(idx);
        }

        let mut candidate_pairs = Vec::new();
        for indices in by_address.values() {
            if indices.len() < 2 {
                continue;
            }
            for a in 0..indices.len() {
                for b in (a + 1)..indices.len() {
                    let (i, j) = (indices[a], indices[b]);
                    let key_eq = all_reads[i].key.storage_key_eq(cx, &all_reads[j].key);
                    if key_eq.as_const() != Some(false) {
                        candidate_pairs.push((i, j, key_eq));
                    }
                }
            }
        }
        if candidate_pairs.is_empty() {
            return Self::default();
        }

        let context = ConstraintContext::new(smt_constraints);
        let mut parent = (0..all_reads.len()).collect::<Vec<_>>();
        let mut undecided_pairs = Vec::new();

        for (i, j, key_eq) in candidate_pairs {
            match context.decide_predicate(cx, &key_eq) {
                Some(true) => union_roots(&mut parent, i, j),
                Some(false) => {}
                None => undecided_pairs.push((i, j)),
            }
        }

        let mut substitutions = HashMap::default();
        unify_reads(cx, &mut parent, &mut all_reads, &mut substitutions);
        if !substitutions.is_empty() {
            // Substituting a storage symbol that appeared inside another read's key can make two
            // remaining keys syntactically identical.
            let mut merged_any = false;
            for &(i, j) in &undecided_pairs {
                let (ri, rj) = (find_root(&mut parent, i), find_root(&mut parent, j));
                if ri != rj && all_reads[ri].key == all_reads[rj].key {
                    union_roots(&mut parent, ri, rj);
                    merged_any = true;
                }
            }
            if merged_any {
                unify_reads(cx, &mut parent, &mut all_reads, &mut substitutions);
            }
        }

        let mut active_roots = HashSet::<usize>::default();
        let mut unresolved_aliases = false;
        for (i, j) in undecided_pairs {
            let (ri, rj) = (find_root(&mut parent, i), find_root(&mut parent, j));
            if ri != rj {
                unresolved_aliases = true;
                active_roots.insert(ri);
                active_roots.insert(rj);
            }
        }

        let reads = all_reads
            .into_iter()
            .enumerate()
            .filter_map(|(idx, read)| active_roots.contains(&idx).then_some(read))
            .collect();

        Self { reads, substitutions, unresolved_aliases }
    }

    /// Returns whether context-implied unification eliminated any storage symbols.
    pub(super) fn has_substitutions(&self) -> bool {
        !self.substitutions.is_empty()
    }

    /// Returns whether any storage-read pair on the same account remains potentially aliasing.
    pub(super) const fn has_unresolved_aliases(&self) -> bool {
        self.unresolved_aliases
    }

    /// Rewrites `constraints` by replacing each unified storage symbol with its canonical symbol.
    pub(super) fn apply_substitutions(
        &self,
        cx: &mut SymCx,
        constraints: &[SymBoolExpr],
    ) -> Vec<SymBoolExpr> {
        if self.substitutions.is_empty() {
            return constraints.to_vec();
        }
        constraints
            .iter()
            .map(|constraint| {
                constraint
                    .fold_exprs(cx, &mut |cx, node| substitute_var(cx, node, &self.substitutions))
            })
            .collect()
    }

    /// Populates unified storage symbols in `model` from their canonical representatives.
    pub(super) fn expand_model(&self, model: &mut SymbolicModel) {
        for (&symbol, &rep) in &self.substitutions {
            let value = model.get(&rep).copied().unwrap_or_default();
            model.insert(symbol, value);
        }
    }

    /// Collects all variables referenced by active storage read keys so solver models retain
    /// key assignments needed for consistency validation and concrete replay.
    pub(super) fn collect_key_vars(&self, vars: &mut SymbolicVars) {
        for read in &self.reads {
            vars.insert(read.symbol);
            read.key.collect_eval_vars(vars);
        }
    }

    /// Finds all `(address, slot)` buckets where multiple active storage reads evaluate to the
    /// same concrete slot with conflicting values under `model`.
    pub(super) fn find_conflicts(
        &self,
        model: &SymbolicModel,
    ) -> Result<Vec<StorageConflict>, SymbolicError> {
        if self.reads.len() < 2 {
            return Ok(Vec::new());
        }
        let mut by_slot = BTreeMap::<(Address, U256), Vec<(usize, U256)>>::new();
        for (idx, read) in self.reads.iter().enumerate() {
            let slot = read.key.eval_model(model)?;
            let value = model.get(&read.symbol).copied().unwrap_or_default();
            by_slot.entry((read.address, slot)).or_default().push((idx, value));
        }
        Ok(by_slot
            .into_values()
            .filter(|entries| entries.iter().any(|(_, value)| *value != entries[0].1))
            .map(|entries| StorageConflict { entries })
            .collect())
    }

    /// Returns whether `model` has no storage-read consistency conflicts for this plan.
    pub(super) fn is_model_consistent(&self, model: &SymbolicModel) -> bool {
        self.find_conflicts(model).is_ok_and(|conflicts| conflicts.is_empty())
    }

    /// Expands unified storage symbols in `model` and checks whether `model` satisfies
    /// `constraints` and storage consistency, attempting cheap Rust-side repair on conflicts.
    pub(super) fn validate_or_repair_model(
        &self,
        constraints: &[SymBoolExpr],
        model: &mut SymbolicModel,
    ) -> bool {
        self.expand_model(model);
        eval_model_constraints(constraints, model)
            && self
                .find_conflicts(model)
                .is_ok_and(|conflicts| self.try_repair_model(constraints, &conflicts, model))
    }

    /// Attempts cheap Rust-side repair of storage conflicts either by separating colliding key
    /// variables (for unconstrained keys) or by unifying each colliding slot bucket onto one of
    /// its assigned values, accepting a candidate only when it satisfies `constraints` and has no
    /// remaining conflicts.
    pub(super) fn try_repair_model(
        &self,
        constraints: &[SymBoolExpr],
        conflicts: &[StorageConflict],
        model: &mut SymbolicModel,
    ) -> bool {
        if conflicts.is_empty() {
            return true;
        }

        let try_candidate = |mut candidate: SymbolicModel| -> Option<SymbolicModel> {
            self.expand_model(&mut candidate);
            (eval_model_constraints(constraints, &candidate)
                && self.is_model_consistent(&candidate))
            .then_some(candidate)
        };

        // Strategy 1: separate colliding keys by perturbing a variable unique to each conflicting
        // read's key (preferring variables not constrained/assigned in `model`). Bitwise XOR keeps
        // values within any power-of-two bitwidth bound such as `x < 2^160` even when `x = 2^160 -
        // 1`.
        for base_offset in [1u64, 2, 17] {
            let mut candidate = model.clone();
            let mut changed = false;
            let mut step = base_offset;
            for conflict in conflicts {
                let Some(&(first_idx, first_val)) = conflict.entries.first() else {
                    continue;
                };
                let mut first_vars = SymbolicVars::default();
                self.reads[first_idx].key.collect_eval_vars(&mut first_vars);
                for &var in &first_vars {
                    candidate.entry(var).or_insert(U256::ZERO);
                }

                for &(idx, value) in &conflict.entries[1..] {
                    let mut vars = SymbolicVars::default();
                    self.reads[idx].key.collect_eval_vars(&mut vars);
                    for &var in &vars {
                        candidate.entry(var).or_insert(U256::ZERO);
                    }
                    if value == first_val {
                        continue;
                    }
                    let target_var = vars
                        .iter()
                        .copied()
                        .find(|var| !model.contains_key(var) && !first_vars.contains(var))
                        .or_else(|| vars.iter().copied().find(|var| !first_vars.contains(var)))
                        .or_else(|| vars.iter().copied().find(|var| !model.contains_key(var)))
                        .or_else(|| vars.first().copied());
                    if let Some(var) = target_var {
                        let current = candidate.get(&var).copied().unwrap_or_default();
                        candidate.insert(var, current ^ U256::from(step));
                        step = step.saturating_add(1);
                        changed = true;
                    }
                }
            }
            if changed && let Some(repaired) = try_candidate(candidate) {
                *model = repaired;
                return true;
            }
        }

        // Strategy 2: unify colliding don't-care storage values onto one assigned value.
        // Single colliding slot: try each distinct assigned value (non-zero first).
        if let [conflict] = conflicts {
            let mut values = Vec::new();
            for &(_, value) in &conflict.entries {
                if !values.contains(&value) {
                    values.push(value);
                }
            }
            values.sort_by_key(|value| value.is_zero());
            for value in values.into_iter().take(4) {
                let mut candidate = model.clone();
                for &(idx, _) in &conflict.entries {
                    candidate.insert(self.reads[idx].symbol, value);
                }
                if let Some(repaired) = try_candidate(candidate) {
                    *model = repaired;
                    return true;
                }
            }
            return false;
        }

        // Multiple colliding slots: try assigning each bucket its first non-zero value, then zero.
        for prefer_nonzero in [true, false] {
            let mut candidate = model.clone();
            for conflict in conflicts {
                let value = if prefer_nonzero {
                    conflict
                        .entries
                        .iter()
                        .find_map(|&(_, value)| (!value.is_zero()).then_some(value))
                        .unwrap_or_default()
                } else {
                    U256::ZERO
                };
                for &(idx, _) in &conflict.entries {
                    candidate.insert(self.reads[idx].symbol, value);
                }
            }
            if let Some(repaired) = try_candidate(candidate) {
                *model = repaired;
                return true;
            }
        }

        false
    }

    /// Emits Ackermann consistency lemmas `storage_key_eq(k_i, k_j) => s_i == s_j` for `conflicts`
    /// not yet present in `added_pairs`.
    pub(super) fn emit_conflict_lemmas(
        &self,
        cx: &mut SymCx,
        conflicts: &[StorageConflict],
        added_pairs: &mut HashSet<(Symbol, Symbol)>,
    ) -> Vec<SymBoolExpr> {
        let mut lemmas = Vec::new();
        for conflict in conflicts {
            let mut value_reps = Vec::<(U256, usize)>::new();
            for &(idx, value) in &conflict.entries {
                if !value_reps.iter().any(|(existing, _)| *existing == value) {
                    value_reps.push((value, idx));
                }
            }
            if value_reps.len() < 2 {
                continue;
            }

            let mut pairs = Vec::new();
            if value_reps.len() <= ALL_PAIRS_CONFLICT_BUCKET_LIMIT {
                for a in 0..value_reps.len() {
                    for b in (a + 1)..value_reps.len() {
                        pairs.push((value_reps[a].1, value_reps[b].1));
                    }
                }
            } else {
                for b in 1..value_reps.len() {
                    pairs.push((value_reps[0].1, value_reps[b].1));
                }
            }

            for (idx_a, idx_b) in pairs {
                let sym_a = self.reads[idx_a].symbol;
                let sym_b = self.reads[idx_b].symbol;
                if sym_a == sym_b || !added_pairs.insert(canonical_symbol_pair(sym_a, sym_b)) {
                    continue;
                }
                let key_eq = self.reads[idx_a].key.storage_key_eq(cx, &self.reads[idx_b].key);
                if key_eq.as_const() == Some(false) {
                    continue;
                }
                let var_a = SymExpr::get_var(cx, sym_a);
                let var_b = SymExpr::get_var(cx, sym_b);
                let val_eq = SymBoolExpr::eq(cx, var_a, var_b);
                let not_key_eq = key_eq.not(cx);
                let lemma = SymBoolExpr::or(cx, vec![not_key_eq, val_eq]);
                if lemma.as_const() != Some(true) {
                    lemmas.push(lemma);
                }
            }
        }
        lemmas
    }
}

/// Checks whether `model` assigns equal values to any two storage reads in `constraints` on the
/// same account whose concrete keys evaluate to the same slot.
pub(super) fn model_storage_consistent(
    cx: &SymCx,
    constraints: &[SymBoolExpr],
    model: &SymbolicModel,
) -> bool {
    let reads = collect_storage_reads(cx, constraints);
    if reads.len() < 2 {
        return true;
    }
    let mut by_slot = HashMap::<(Address, U256), U256>::default();
    reads.iter().all(|read| {
        let value = model.get(&read.symbol).copied().unwrap_or_default();
        read.key
            .eval_model(model)
            .is_ok_and(|slot| *by_slot.entry((read.address, slot)).or_insert(value) == value)
    })
}

/// Returns whether any syntactic group split in `groups` separates potentially-aliasing storage
/// reads on the same account or separates a potentially-aliasing read from a constraint on its
/// key variables.
pub(super) fn has_cross_group_storage_aliases(cx: &mut SymCx, groups: &[Vec<SymBoolExpr>]) -> bool {
    if !cx.has_storage_reads() || groups.len() < 2 {
        return false;
    }

    let mut group_of_var = HashMap::<Symbol, usize>::default();
    let mut by_address = BTreeMap::<Address, Vec<(StorageRead, usize)>>::new();
    for (group_idx, group) in groups.iter().enumerate() {
        for constraint in group {
            let mut vars = SymbolicVars::default();
            constraint.collect_vars(&mut vars);
            for var in vars {
                group_of_var.entry(var).or_insert(group_idx);
            }
        }
        for read in collect_storage_reads(cx, group) {
            by_address.entry(read.address).or_default().push((read, group_idx));
        }
    }

    for entries in by_address.values() {
        if entries.len() < 2 {
            continue;
        }
        let mut may_alias = vec![false; entries.len()];
        for a in 0..entries.len() {
            for b in (a + 1)..entries.len() {
                if entries[a].0.symbol == entries[b].0.symbol {
                    if entries[a].1 != entries[b].1 {
                        return true;
                    }
                    continue;
                }
                if entries[a].0.key.storage_key_eq(cx, &entries[b].0.key).as_const() != Some(false)
                {
                    if entries[a].1 != entries[b].1 {
                        return true;
                    }
                    may_alias[a] = true;
                    may_alias[b] = true;
                }
            }
        }
        for (idx, (read, group_idx)) in entries.iter().enumerate() {
            if !may_alias[idx] {
                continue;
            }
            if key_vars(cx, &read.key)
                .iter()
                .any(|var| group_of_var.get(var).is_some_and(|other| other != group_idx))
            {
                return true;
            }
        }
    }
    false
}

/// Unions constraint components in `parent` that reference potentially-aliasing storage reads on
/// the same account, together with any constraints referencing variables in their keys.
pub(super) fn link_aliasing_storage_groups(
    cx: &mut SymCx,
    constraints: &[SymBoolExpr],
    first_with_var: &HashMap<Symbol, usize>,
    parent: &mut [usize],
) {
    if !cx.has_storage_reads() {
        return;
    }

    // Collect every storage read reachable from `constraints` along with the first constraint
    // index that reaches it (transitively through storage keys).
    let mut read_entries = Vec::<(StorageRead, usize)>::new();
    let mut seen_symbols = HashSet::<Symbol>::default();
    for (index, constraint) in constraints.iter().enumerate() {
        let mut vars = SymbolicVars::default();
        constraint.collect_eval_vars(&mut vars);
        for read in storage_reads(cx, vars) {
            if seen_symbols.insert(read.symbol) {
                read_entries.push((read, index));
            }
        }
    }
    if read_entries.len() < 2 {
        return;
    }

    let mut by_address = BTreeMap::<Address, Vec<usize>>::new();
    for (entry_idx, (read, _)) in read_entries.iter().enumerate() {
        by_address.entry(read.address).or_default().push(entry_idx);
    }

    let mut may_alias = vec![false; read_entries.len()];
    for indices in by_address.values() {
        if indices.len() < 2 {
            continue;
        }
        for a in 0..indices.len() {
            for b in (a + 1)..indices.len() {
                let (ea, eb) = (indices[a], indices[b]);
                let key_eq = read_entries[ea].0.key.storage_key_eq(cx, &read_entries[eb].0.key);
                if key_eq.as_const() != Some(false) {
                    union_roots(parent, read_entries[ea].1, read_entries[eb].1);
                    may_alias[ea] = true;
                    may_alias[eb] = true;
                }
            }
        }
    }

    for (entry_idx, (read, constraint_idx)) in read_entries.iter().enumerate() {
        if !may_alias[entry_idx] {
            continue;
        }
        // The recorded constraint may only reach the read through another read's key.
        if let Some(&direct_idx) = first_with_var.get(&read.symbol) {
            union_roots(parent, *constraint_idx, direct_idx);
        }
        for var in key_vars(cx, &read.key) {
            if let Some(&other_idx) = first_with_var.get(&var) {
                union_roots(parent, *constraint_idx, other_idx);
            }
        }
    }
}

/// Returns the storage reads that `constraints` mention, also in the keys of other reads.
pub(crate) fn collect_storage_reads(cx: &SymCx, constraints: &[SymBoolExpr]) -> Vec<StorageRead> {
    if !cx.has_storage_reads() {
        return Vec::new();
    }
    storage_reads(cx, collect_constraint_eval_vars(constraints))
}

/// Returns the storage reads among `vars` and, transitively, the variables of their keys.
fn storage_reads(cx: &SymCx, mut vars: SymbolicVars) -> Vec<StorageRead> {
    close_over_storage_keys(cx, &mut vars);
    vars.into_iter()
        .filter_map(|symbol| {
            let (address, key) = cx.storage_read(symbol)?;
            Some(StorageRead { symbol, address, key: key.clone() })
        })
        .collect()
}

/// Returns the variables of `key`, including those of the keys of nested storage reads.
fn key_vars(cx: &SymCx, key: &SymExpr) -> SymbolicVars {
    let mut vars = SymbolicVars::default();
    key.collect_eval_vars(&mut vars);
    close_over_storage_keys(cx, &mut vars);
    vars
}

/// Appends the variables of the keys of the storage reads in `vars`, transitively.
fn close_over_storage_keys(cx: &SymCx, vars: &mut SymbolicVars) {
    let mut cursor = 0;
    while cursor < vars.len() {
        if let Some((_, key)) = cx.storage_read(vars[cursor]) {
            key.collect_eval_vars(vars);
        }
        cursor += 1;
    }
}

/// Maps each read that `parent` unified with another to its root read's symbol, and rewrites
/// every key with that mapping when it is not empty.
fn unify_reads(
    cx: &mut SymCx,
    parent: &mut [usize],
    reads: &mut [StorageRead],
    substitutions: &mut HashMap<Symbol, Symbol>,
) {
    substitutions.clear();
    for i in 0..reads.len() {
        let rep = find_root(parent, i);
        if rep != i {
            substitutions.insert(reads[i].symbol, reads[rep].symbol);
        }
    }
    if !substitutions.is_empty() {
        for read in reads {
            read.key = read.key.fold(cx, &mut |cx, node| substitute_var(cx, node, substitutions));
        }
    }
}

fn substitute_var(
    cx: &mut SymCx,
    node: SymExpr,
    substitutions: &HashMap<Symbol, Symbol>,
) -> SymExpr {
    match node.kind() {
        SymExprKind::Var(symbol) => {
            substitutions.get(symbol).map_or(node, |replacement| SymExpr::get_var(cx, *replacement))
        }
        _ => node,
    }
}

pub(super) const fn find_root(parent: &mut [usize], mut index: usize) -> usize {
    while parent[index] != index {
        parent[index] = parent[parent[index]];
        index = parent[index];
    }
    index
}

pub(super) fn union_roots(parent: &mut [usize], left: usize, right: usize) {
    let left = find_root(parent, left);
    let right = find_root(parent, right);
    parent[left.max(right)] = left.min(right);
}

fn canonical_symbol_pair(left: Symbol, right: Symbol) -> (Symbol, Symbol) {
    if left.id() <= right.id() { (left, right) } else { (right, left) }
}
