//! Pairwise functional-congruence axioms for symbolic `Keccak` and precompile `Hash` terms.
//!
//! Top-level `SymBoolExpr::eq` rewrites `keccak(a) == keccak(b)` (and low-160-bit masked `CREATE2`
//! comparisons) to preimage equality, but any non-top-level occurrence of `SymExprKind::Keccak` or
//! `SymExprKind::Hash` (such as byte-sliced return data, nested EIP-712 digests whose inner struct
//! preimages have different expression shapes, or `ecrecover`) is lowered to SMT as an opaque
//! 256-bit variable. Before emitting an SMT query, we collect every transitively reachable `Keccak`
//! and `Hash` node and assert `(preimage_a == preimage_b) => (sym_a == sym_b)` over their
//! underlying solver symbols.

use super::{
    normalize::{ConstraintContext, normalize_bool_for_solver},
    *,
};
use std::{borrow::Cow, collections::BTreeMap};

/// Maximum number of pairwise hash-congruence axioms emitted for a single SMT query.
///
/// Dropping excess implications beyond this cap weakens uninterpreted hash congruence in the safe
/// over-approximate direction while preventing `O(K^2)` formula blowup on unrolled hash loops.
const MAX_CONGRUENCE_PAIRS: usize = 512;

/// Maximum number of candidate preimage-compatibility pair checks performed per query before
/// stopping axiom emission and conservatively coupling remaining same-bucket symbols.
const MAX_CONGRUENCE_PAIR_CHECKS: usize = 2_048;

struct KeccakNode {
    symbol: Symbol,
    len: SymExpr,
    bytes: Arc<[SymExpr]>,
}

struct HashNode {
    symbol: Symbol,
    algorithm: &'static str,
    bytes: Arc<[SymExpr]>,
}

#[derive(Default)]
struct CollectedHashes {
    keccaks: Vec<KeccakNode>,
    hashes: Vec<HashNode>,
}

impl CollectedHashes {
    /// Collects all reachable `Keccak` and `Hash` nodes in deterministic depth-first,
    /// left-to-right order, descending transitively into hash lengths and preimage bytes via
    /// `SymBoolExpr::visit_exprs` and deduplicating by solver symbol.
    fn from_constraints(constraints: &[SymBoolExpr]) -> Self {
        let mut out = Self::default();
        let mut seen_keccaks = HashSet::<Symbol>::default();
        let mut seen_hashes = HashSet::<Symbol>::default();
        let _ = visit_unique_many::<()>(std::iter::empty(), constraints, |expr| {
            match expr.kind() {
                SymExprKind::Keccak { name, len, bytes } if seen_keccaks.insert(*name) => {
                    out.keccaks.push(KeccakNode {
                        symbol: *name,
                        len: len.clone(),
                        bytes: bytes.clone(),
                    });
                }
                SymExprKind::Hash { name, algorithm, bytes } if seen_hashes.insert(*name) => {
                    out.hashes.push(HashNode { symbol: *name, algorithm, bytes: bytes.clone() });
                }
                _ => {}
            }
            ControlFlow::Continue(())
        });
        out
    }

    const fn is_empty(&self) -> bool {
        self.keccaks.is_empty() && self.hashes.is_empty()
    }
}

struct KeccakBuckets {
    by_const_len: BTreeMap<usize, Vec<usize>>,
    symbolic_len: Vec<usize>,
}

impl KeccakBuckets {
    fn new(keccaks: &[KeccakNode]) -> Self {
        let mut by_const_len = BTreeMap::<usize, Vec<usize>>::new();
        let mut symbolic_len = Vec::new();
        for (idx, node) in keccaks.iter().enumerate() {
            if let Some(const_len) = node.len.as_const() {
                if let Ok(len) = usize::try_from(const_len)
                    && len <= node.bytes.len()
                {
                    by_const_len.entry(len).or_default().push(idx);
                }
            } else {
                symbolic_len.push(idx);
            }
        }
        Self { by_const_len, symbolic_len }
    }
}

struct HashBuckets {
    sized_by_const_len: BTreeMap<(&'static str, usize), Vec<usize>>,
    sized_symbolic_len: BTreeMap<&'static str, Vec<usize>>,
    unsized_by_len: BTreeMap<(&'static str, usize), Vec<usize>>,
}

impl HashBuckets {
    fn new(hashes: &[HashNode]) -> Self {
        let mut sized_by_const_len = BTreeMap::<(&'static str, usize), Vec<usize>>::new();
        let mut sized_symbolic_len = BTreeMap::<&'static str, Vec<usize>>::new();
        let mut unsized_by_len = BTreeMap::<(&'static str, usize), Vec<usize>>::new();
        for (idx, node) in hashes.iter().enumerate() {
            if is_sized_hash_algorithm(node.algorithm) {
                let Some((len_expr, payload)) = node.bytes.split_first() else {
                    continue;
                };
                if let Some(const_len) = len_expr.as_const() {
                    if let Ok(len) = usize::try_from(const_len)
                        && len <= payload.len()
                    {
                        sized_by_const_len.entry((node.algorithm, len)).or_default().push(idx);
                    }
                } else {
                    sized_symbolic_len.entry(node.algorithm).or_default().push(idx);
                }
            } else {
                unsized_by_len.entry((node.algorithm, node.bytes.len())).or_default().push(idx);
            }
        }
        Self { sized_by_const_len, sized_symbolic_len, unsized_by_len }
    }
}

/// Visits unordered pairs within `bucket` while `*pair_checks < MAX_CONGRUENCE_PAIR_CHECKS`.
/// Returns `false` if the pair-check budget ran out before finishing `bucket`.
fn visit_bucket_pairs(
    bucket: &[usize],
    pair_checks: &mut usize,
    mut on_pair: impl FnMut(usize, usize),
) -> bool {
    for p in 0..bucket.len() {
        for q in (p + 1)..bucket.len() {
            if *pair_checks >= MAX_CONGRUENCE_PAIR_CHECKS {
                return false;
            }
            *pair_checks += 1;
            on_pair(bucket[p], bucket[q]);
        }
    }
    true
}

/// Visits cross-pairs between `symbolic` and `const_bucket` while
/// `*pair_checks < MAX_CONGRUENCE_PAIR_CHECKS`. Returns `false` if the budget ran out.
fn visit_cross_pairs(
    symbolic: &[usize],
    const_bucket: &[usize],
    pair_checks: &mut usize,
    mut on_pair: impl FnMut(usize, usize),
) -> bool {
    for &sym_idx in symbolic {
        for &const_idx in const_bucket {
            if *pair_checks >= MAX_CONGRUENCE_PAIR_CHECKS {
                return false;
            }
            *pair_checks += 1;
            on_pair(sym_idx.min(const_idx), sym_idx.max(const_idx));
        }
    }
    true
}

struct CongruencePairs {
    keccak_pairs: Vec<(usize, usize)>,
    hash_pairs: Vec<(usize, usize)>,
    exhausted_groups: Vec<Vec<Symbol>>,
    keccak_preimage_constrained: Vec<bool>,
}

/// Key describing why two same-bucket hashes can be forced to share a preimage in a query.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
enum CouplingKey {
    /// Active preimage has no symbolic inputs.
    ConstPreimage,
    /// Active preimages share a symbol that does not appear at top level in any constraint.
    PreimageSymbol(usize),
    /// Active preimages mention symbols linked by top-level constraints.
    PreimageComponent(usize),
    /// Output hash symbols are linked by top-level constraints and both active preimages mention
    /// at least one symbol constrained at top level.
    ConstrainedOutputComponent(usize),
}

/// Connected components of top-level solver variables across normalized constraints.
///
/// `preimage_parent` omits bare disequalities (`a != b`) so assuming two inputs are distinct does
/// not treat their hashes as coupled, while `output_parent` includes all constraints so hash
/// outputs compared by `!=` remain linked.
struct ConstraintSymbolGraph {
    symbol_index: HashMap<Symbol, usize>,
    preimage_parent: Vec<usize>,
    output_parent: Vec<usize>,
    unconstrained_ids: HashMap<Symbol, usize>,
}

struct NodeCouplingMeta {
    keys: Vec<CouplingKey>,
    is_const_preimage: bool,
    preimage_constrained: bool,
    output_component: Option<usize>,
}

impl ConstraintSymbolGraph {
    fn from_constraints(constraints: &[SymBoolExpr]) -> Self {
        let mut symbol_index = HashMap::<Symbol, usize>::default();
        let mut preimage_parent = Vec::<usize>::new();
        let mut output_parent = Vec::<usize>::new();
        let mut vars = SymbolicVars::default();

        for constraint in constraints {
            vars.clear();
            collect_solver_vars(constraint, &mut vars);
            let is_disequality = matches!(
                constraint.kind(),
                SymBoolExprKind::Not(inner)
                    if matches!(inner.kind(), SymBoolExprKind::Cmp(SymCmpOp::Eq, _, _))
            );
            let mut first = None;
            for &var in &vars {
                let idx = *symbol_index.entry(var).or_insert_with(|| {
                    let next = preimage_parent.len();
                    preimage_parent.push(next);
                    output_parent.push(next);
                    next
                });
                if let Some(first_idx) = first {
                    union_roots(&mut output_parent, first_idx, idx);
                    if !is_disequality {
                        union_roots(&mut preimage_parent, first_idx, idx);
                    }
                } else {
                    first = Some(idx);
                }
            }
        }

        // Compress every parent link once so lookups are immutable and `O(1)`.
        for idx in 0..preimage_parent.len() {
            let pre_root = find_root(&mut preimage_parent, idx);
            preimage_parent[idx] = pre_root;
            let out_root = find_root(&mut output_parent, idx);
            output_parent[idx] = out_root;
        }
        Self { symbol_index, preimage_parent, output_parent, unconstrained_ids: HashMap::default() }
    }

    fn preimage_component_of(&self, symbol: Symbol) -> Option<usize> {
        self.symbol_index.get(&symbol).map(|&idx| self.preimage_parent[idx])
    }

    fn output_component_of(&self, symbol: Symbol) -> Option<usize> {
        self.symbol_index.get(&symbol).map(|&idx| self.output_parent[idx])
    }

    fn coupling_meta(
        &mut self,
        output_symbol: Symbol,
        preimage_symbols: &[Symbol],
    ) -> NodeCouplingMeta {
        let is_const_preimage = preimage_symbols.is_empty();
        let output_component = self.output_component_of(output_symbol);
        let mut keys = Vec::with_capacity(preimage_symbols.len() + 2);
        let mut preimage_constrained = is_const_preimage;
        if is_const_preimage {
            keys.push(CouplingKey::ConstPreimage);
        } else {
            for &sym in preimage_symbols {
                if let Some(component) = self.preimage_component_of(sym) {
                    preimage_constrained = true;
                    keys.push(CouplingKey::PreimageComponent(component));
                } else {
                    let next_id = self.unconstrained_ids.len();
                    let id = *self.unconstrained_ids.entry(sym).or_insert(next_id);
                    keys.push(CouplingKey::PreimageSymbol(id));
                }
            }
        }
        if preimage_constrained && let Some(out_component) = output_component {
            keys.push(CouplingKey::ConstrainedOutputComponent(out_component));
        }
        keys.sort_unstable();
        keys.dedup();
        NodeCouplingMeta { keys, is_const_preimage, preimage_constrained, output_component }
    }
}

const fn find_root(parent: &mut [usize], mut index: usize) -> usize {
    while parent[index] != index {
        parent[index] = parent[parent[index]];
        index = parent[index];
    }
    index
}

fn union_roots(parent: &mut [usize], left: usize, right: usize) {
    let left = find_root(parent, left);
    let right = find_root(parent, right);
    parent[left.max(right)] = left.min(right);
}

fn collect_active_preimage_symbols(len: Option<&SymExpr>, bytes: &[SymExpr]) -> Vec<Symbol> {
    let active_bytes = match len.and_then(SymExpr::as_const) {
        Some(const_len) => {
            usize::try_from(const_len).ok().and_then(|n| bytes.get(..n)).unwrap_or(&[])
        }
        None => bytes,
    };
    let mut symbols = SymbolicVars::default();
    let _ = visit_unique_many::<()>(
        len.into_iter().chain(active_bytes.iter()),
        std::iter::empty(),
        |expr| {
            symbols.extend(expr.kind().get_var());
            ControlFlow::Continue(())
        },
    );
    symbols.into_iter().collect()
}

fn keccak_coupling_meta(graph: &mut ConstraintSymbolGraph, node: &KeccakNode) -> NodeCouplingMeta {
    let symbols = collect_active_preimage_symbols(Some(&node.len), &node.bytes);
    graph.coupling_meta(node.symbol, &symbols)
}

fn hash_coupling_meta(graph: &mut ConstraintSymbolGraph, node: &HashNode) -> NodeCouplingMeta {
    let symbols = if is_sized_hash_algorithm(node.algorithm) {
        if let Some((len, payload)) = node.bytes.split_first() {
            collect_active_preimage_symbols(Some(len), payload)
        } else {
            Vec::new()
        }
    } else {
        collect_active_preimage_symbols(None, &node.bytes)
    };
    graph.coupling_meta(node.symbol, &symbols)
}

fn shares_coupling_key(left: &[CouplingKey], right: &[CouplingKey]) -> bool {
    let (mut i, mut j) = (0, 0);
    while i < left.len() && j < right.len() {
        match left[i].cmp(&right[j]) {
            std::cmp::Ordering::Equal => return true,
            std::cmp::Ordering::Less => i += 1,
            std::cmp::Ordering::Greater => j += 1,
        }
    }
    false
}

fn const_preimage_couples_with(const_meta: &NodeCouplingMeta, other: &NodeCouplingMeta) -> bool {
    other.preimage_constrained
        || (const_meta.output_component.is_some()
            && const_meta.output_component == other.output_component)
}

fn nodes_couple(left: &NodeCouplingMeta, right: &NodeCouplingMeta) -> bool {
    shares_coupling_key(&left.keys, &right.keys)
        || (left.is_const_preimage && const_preimage_couples_with(left, right))
        || (right.is_const_preimage && const_preimage_couples_with(right, left))
}

/// Splits `bucket` into connected components of at least two indices that can couple. Uncoupled
/// hashes fall into singleton components and are skipped in `O(n)` with zero pair checks.
fn partition_bucket_by_coupling(bucket: &[usize], meta: &[NodeCouplingMeta]) -> Vec<Vec<usize>> {
    if bucket.len() < 2 {
        return Vec::new();
    }
    let mut parent = (0..bucket.len()).collect::<Vec<_>>();
    let mut first_with_key = HashMap::<CouplingKey, usize>::default();
    let mut first_const_pos = None::<usize>;
    let mut const_out_components = HashSet::<usize>::default();
    for (pos, &node_idx) in bucket.iter().enumerate() {
        let node_meta = &meta[node_idx];
        for &key in &node_meta.keys {
            if let Some(&first) = first_with_key.get(&key) {
                union_roots(&mut parent, first, pos);
            } else {
                first_with_key.insert(key, pos);
            }
        }
        if node_meta.is_const_preimage {
            first_const_pos.get_or_insert(pos);
            if let Some(comp) = node_meta.output_component {
                const_out_components.insert(comp);
            }
        }
    }
    if let Some(const_pos) = first_const_pos {
        // A hash whose preimage folded to constants can match any constrained or output-linked
        // symbolic preimage in the same bucket.
        for (pos, &node_idx) in bucket.iter().enumerate() {
            let node_meta = &meta[node_idx];
            if node_meta.is_const_preimage {
                continue;
            }
            if node_meta.preimage_constrained
                || node_meta
                    .output_component
                    .is_some_and(|comp| const_out_components.contains(&comp))
            {
                union_roots(&mut parent, const_pos, pos);
            }
        }
    }
    let mut components = Vec::<Vec<usize>>::new();
    let mut component_of_root = HashMap::<usize, usize>::default();
    for (pos, &node_idx) in bucket.iter().enumerate() {
        let root = find_root(&mut parent, pos);
        let comp = *component_of_root.entry(root).or_insert_with(|| {
            components.push(Vec::new());
            components.len() - 1
        });
        components[comp].push(node_idx);
    }
    components.retain(|component| component.len() >= 2);
    components
}

/// Filters `left` and `right` to the indices that can couple with at least one node on the other
/// side before running cross-bucket pair checks.
fn filter_coupled_cross_sides(
    left: &[usize],
    right: &[usize],
    meta: &[NodeCouplingMeta],
) -> (Vec<usize>, Vec<usize>) {
    let right_keys =
        right.iter().flat_map(|&idx| meta[idx].keys.iter().copied()).collect::<HashSet<_>>();
    let right_has_const = right.iter().any(|&idx| meta[idx].is_const_preimage);
    let right_const_out = right
        .iter()
        .filter(|&&idx| meta[idx].is_const_preimage)
        .filter_map(|&idx| meta[idx].output_component)
        .collect::<HashSet<_>>();
    let coupled_left = left
        .iter()
        .copied()
        .filter(|&idx| {
            let m = &meta[idx];
            m.keys.iter().any(|key| right_keys.contains(key))
                || (right_has_const
                    && (m.preimage_constrained
                        || m.output_component.is_some_and(|comp| right_const_out.contains(&comp))))
        })
        .collect::<Vec<_>>();
    if coupled_left.is_empty() {
        return (Vec::new(), Vec::new());
    }
    let left_keys =
        coupled_left.iter().flat_map(|&idx| meta[idx].keys.iter().copied()).collect::<HashSet<_>>();
    let left_has_constrained = coupled_left.iter().any(|&idx| meta[idx].preimage_constrained);
    let left_out =
        coupled_left.iter().filter_map(|&idx| meta[idx].output_component).collect::<HashSet<_>>();
    let coupled_right = right
        .iter()
        .copied()
        .filter(|&idx| {
            let m = &meta[idx];
            m.keys.iter().any(|key| left_keys.contains(key))
                || (m.is_const_preimage
                    && (left_has_constrained
                        || m.output_component.is_some_and(|comp| left_out.contains(&comp))))
        })
        .collect::<Vec<_>>();
    (coupled_left, coupled_right)
}

/// Computes compatible `(left, right)` candidate index pairs across all `Keccak` and `Hash`
/// buckets once, pairing only nodes whose preimages share a symbol/constraint component, whose
/// constrained outputs are linked by top-level constraints, or where a constant-preimage hash can
/// match a constrained or output-linked symbolic hash.
fn congruence_pairs(collected: &CollectedHashes, constraints: &[SymBoolExpr]) -> CongruencePairs {
    let mut keccak_pairs = Vec::new();
    let mut hash_pairs = Vec::new();
    let mut exhausted_groups = Vec::new();
    let mut pair_checks = 0usize;

    let mut graph = ConstraintSymbolGraph::from_constraints(constraints);
    let keccak_meta = collected
        .keccaks
        .iter()
        .map(|node| keccak_coupling_meta(&mut graph, node))
        .collect::<Vec<_>>();
    let keccak_preimage_constrained =
        keccak_meta.iter().map(|meta| meta.preimage_constrained).collect::<Vec<_>>();

    let keccak_buckets = KeccakBuckets::new(&collected.keccaks);
    for bucket in keccak_buckets.by_const_len.values() {
        for component in partition_bucket_by_coupling(bucket, &keccak_meta) {
            let finished = visit_bucket_pairs(&component, &mut pair_checks, |a, b| {
                if nodes_couple(&keccak_meta[a], &keccak_meta[b])
                    && may_have_equal_preimage(
                        (&collected.keccaks[a].len, &collected.keccaks[a].bytes),
                        (&collected.keccaks[b].len, &collected.keccaks[b].bytes),
                    )
                {
                    keccak_pairs.push((a, b));
                }
            });
            if !finished {
                exhausted_groups
                    .push(component.iter().map(|&idx| collected.keccaks[idx].symbol).collect());
            }
        }
    }

    if !keccak_buckets.symbolic_len.is_empty() {
        for component in partition_bucket_by_coupling(&keccak_buckets.symbolic_len, &keccak_meta) {
            let finished = visit_bucket_pairs(&component, &mut pair_checks, |a, b| {
                if nodes_couple(&keccak_meta[a], &keccak_meta[b])
                    && may_have_equal_preimage(
                        (&collected.keccaks[a].len, &collected.keccaks[a].bytes),
                        (&collected.keccaks[b].len, &collected.keccaks[b].bytes),
                    )
                {
                    keccak_pairs.push((a, b));
                }
            });
            if !finished {
                exhausted_groups
                    .push(component.iter().map(|&idx| collected.keccaks[idx].symbol).collect());
            }
        }
        for (&const_len, bucket) in &keccak_buckets.by_const_len {
            let compatible_sym = keccak_buckets
                .symbolic_len
                .iter()
                .copied()
                .filter(|&idx| const_len <= collected.keccaks[idx].bytes.len())
                .collect::<Vec<_>>();
            if compatible_sym.is_empty() {
                continue;
            }
            let (coupled_sym, coupled_const) =
                filter_coupled_cross_sides(&compatible_sym, bucket, &keccak_meta);
            if coupled_sym.is_empty() || coupled_const.is_empty() {
                continue;
            }
            let finished =
                visit_cross_pairs(&coupled_sym, &coupled_const, &mut pair_checks, |a, b| {
                    if nodes_couple(&keccak_meta[a], &keccak_meta[b])
                        && may_have_equal_preimage(
                            (&collected.keccaks[a].len, &collected.keccaks[a].bytes),
                            (&collected.keccaks[b].len, &collected.keccaks[b].bytes),
                        )
                    {
                        keccak_pairs.push((a, b));
                    }
                });
            if !finished {
                exhausted_groups.push(
                    coupled_sym
                        .iter()
                        .chain(coupled_const.iter())
                        .map(|&idx| collected.keccaks[idx].symbol)
                        .collect(),
                );
            }
        }
    }

    let hash_meta = collected
        .hashes
        .iter()
        .map(|node| hash_coupling_meta(&mut graph, node))
        .collect::<Vec<_>>();
    let hash_buckets = HashBuckets::new(&collected.hashes);
    for bucket in
        hash_buckets.unsized_by_len.values().chain(hash_buckets.sized_by_const_len.values())
    {
        for component in partition_bucket_by_coupling(bucket, &hash_meta) {
            let finished = visit_bucket_pairs(&component, &mut pair_checks, |a, b| {
                if nodes_couple(&hash_meta[a], &hash_meta[b])
                    && hash_nodes_may_congrue(&collected.hashes[a], &collected.hashes[b])
                {
                    hash_pairs.push((a, b));
                }
            });
            if !finished {
                exhausted_groups
                    .push(component.iter().map(|&idx| collected.hashes[idx].symbol).collect());
            }
        }
    }

    for (&alg, sym_bucket) in &hash_buckets.sized_symbolic_len {
        for component in partition_bucket_by_coupling(sym_bucket, &hash_meta) {
            let finished = visit_bucket_pairs(&component, &mut pair_checks, |a, b| {
                if nodes_couple(&hash_meta[a], &hash_meta[b])
                    && hash_nodes_may_congrue(&collected.hashes[a], &collected.hashes[b])
                {
                    hash_pairs.push((a, b));
                }
            });
            if !finished {
                exhausted_groups
                    .push(component.iter().map(|&idx| collected.hashes[idx].symbol).collect());
            }
        }
        for (&(_, const_len), bucket) in
            hash_buckets.sized_by_const_len.range((alg, 0)..=(alg, usize::MAX))
        {
            let compatible_sym = sym_bucket
                .iter()
                .copied()
                .filter(|&idx| const_len <= collected.hashes[idx].bytes.len().saturating_sub(1))
                .collect::<Vec<_>>();
            if compatible_sym.is_empty() {
                continue;
            }
            let (coupled_sym, coupled_const) =
                filter_coupled_cross_sides(&compatible_sym, bucket, &hash_meta);
            if coupled_sym.is_empty() || coupled_const.is_empty() {
                continue;
            }
            let finished =
                visit_cross_pairs(&coupled_sym, &coupled_const, &mut pair_checks, |a, b| {
                    if nodes_couple(&hash_meta[a], &hash_meta[b])
                        && hash_nodes_may_congrue(&collected.hashes[a], &collected.hashes[b])
                    {
                        hash_pairs.push((a, b));
                    }
                });
            if !finished {
                exhausted_groups.push(
                    coupled_sym
                        .iter()
                        .chain(coupled_const.iter())
                        .map(|&idx| collected.hashes[idx].symbol)
                        .collect(),
                );
            }
        }
    }

    CongruencePairs { keccak_pairs, hash_pairs, exhausted_groups, keccak_preimage_constrained }
}

/// Precomputed reachable hashes and candidate congruent pairs for one normalized constraint set,
/// shared across isolated-hash pruning, constraint-group splitting, and SMT axiom emission.
#[derive(Default)]
pub(super) struct CongruencePlan {
    collected: CollectedHashes,
    keccak_pairs: Vec<(usize, usize)>,
    hash_pairs: Vec<(usize, usize)>,
    exhausted_groups: Vec<Vec<Symbol>>,
    keccak_preimage_constrained: Vec<bool>,
}

impl CongruencePlan {
    pub(super) fn new(constraints: &[SymBoolExpr]) -> Self {
        let collected = CollectedHashes::from_constraints(constraints);
        if collected.is_empty() {
            return Self::default();
        }
        let CongruencePairs {
            keccak_pairs,
            hash_pairs,
            exhausted_groups,
            keccak_preimage_constrained,
        } = congruence_pairs(&collected, constraints);
        Self { collected, keccak_pairs, hash_pairs, exhausted_groups, keccak_preimage_constrained }
    }

    /// Returns the hash symbols in `constraints` that may participate in a congruence axiom, so
    /// isolated-hash pruning does not drop a constraint coupled through functional congruence.
    pub(super) fn coupled_hash_symbols(
        &self,
        cx: &SymCx,
        constraints: &[SymBoolExpr],
    ) -> HashSet<Symbol> {
        let mut coupled = HashSet::default();
        for &(a, b) in &self.keccak_pairs {
            coupled.insert(self.collected.keccaks[a].symbol);
            coupled.insert(self.collected.keccaks[b].symbol);
        }
        for &(a, b) in &self.hash_pairs {
            coupled.insert(self.collected.hashes[a].symbol);
            coupled.insert(self.collected.hashes[b].symbol);
        }
        for group in &self.exhausted_groups {
            coupled.extend(group.iter().copied());
        }
        if !self.collected.keccaks.is_empty() && !cx.concrete_keccak_preimages().is_empty() {
            let referenced_concrete = referenced_concrete_keccaks(cx, constraints);
            let symbol_constants = if referenced_concrete.is_empty() {
                HashMap::default()
            } else {
                collect_symbol_constants(constraints)
            };
            for (idx, keccak) in self.collected.keccaks.iter().enumerate() {
                if coupled.contains(&keccak.symbol) {
                    continue;
                }
                let preimage_constrained = self.keccak_preimage_constrained[idx];
                let own_constants = symbol_constants.get(&keccak.symbol);
                let matches_referenced = referenced_concrete.iter().any(|(hash, preimage)| {
                    (preimage_constrained
                        || own_constants
                            .is_some_and(|consts| concrete_hash_referenced(consts, *hash)))
                        && may_have_equal_concrete_preimage((&keccak.len, &keccak.bytes), preimage)
                });
                if matches_referenced
                    || syntactic_unreferenced_concrete_keccak(cx, keccak).is_some()
                {
                    coupled.insert(keccak.symbol);
                }
            }
        }
        if !coupled.is_empty() {
            // A hash symbol that appears at top level in only one constraint can still constrain
            // a coupled hash when nested inside that node's length or preimage bytes.
            let preimage_roots = self
                .collected
                .keccaks
                .iter()
                .filter(|node| coupled.contains(&node.symbol))
                .flat_map(|node| std::iter::once(&node.len).chain(node.bytes.iter()))
                .chain(
                    self.collected
                        .hashes
                        .iter()
                        .filter(|node| coupled.contains(&node.symbol))
                        .flat_map(|node| node.bytes.iter()),
                )
                .collect::<Vec<_>>();
            let _ = visit_unique_many::<()>(preimage_roots, std::iter::empty(), |expr| {
                if let SymExprKind::Keccak { name, .. } | SymExprKind::Hash { name, .. } =
                    expr.kind()
                {
                    coupled.insert(*name);
                }
                ControlFlow::Continue(())
            });
        }
        coupled
    }

    /// Unions constraint groups in `parent` that reference potentially congruent `Keccak` or `Hash`
    /// terms so group splitting cannot solve coupled uninterpreted hash symbols independently.
    pub(super) fn link_congruent_hash_groups(
        &self,
        first_with_var: &HashMap<Symbol, usize>,
        parent: &mut [usize],
    ) {
        for &(a, b) in &self.keccak_pairs {
            if let (Some(&ia), Some(&ib)) = (
                first_with_var.get(&self.collected.keccaks[a].symbol),
                first_with_var.get(&self.collected.keccaks[b].symbol),
            ) {
                union_roots(parent, ia, ib);
            }
        }
        for &(a, b) in &self.hash_pairs {
            if let (Some(&ia), Some(&ib)) = (
                first_with_var.get(&self.collected.hashes[a].symbol),
                first_with_var.get(&self.collected.hashes[b].symbol),
            ) {
                union_roots(parent, ia, ib);
            }
        }
        for group in &self.exhausted_groups {
            let mut iter = group.iter().filter_map(|symbol| first_with_var.get(symbol).copied());
            let Some(first) = iter.next() else {
                continue;
            };
            for next in iter {
                union_roots(parent, first, next);
            }
        }
    }

    /// Appends pairwise functional-congruence axioms for all `Keccak` and `Hash` nodes reachable
    /// from `smt_constraints`.
    pub(super) fn with_hash_congruence_axioms<'a>(
        &self,
        cx: &mut SymCx,
        smt_constraints: &'a [SymBoolExpr],
    ) -> Cow<'a, [SymBoolExpr]> {
        let has_recorded_concrete =
            !self.collected.keccaks.is_empty() && !cx.concrete_keccak_preimages().is_empty();
        if self.keccak_pairs.is_empty() && self.hash_pairs.is_empty() && !has_recorded_concrete {
            return Cow::Borrowed(smt_constraints);
        }

        // Partition recorded concrete hashes once by whether `smt_constraints` mentions the hash
        // (or its 160-bit address) before constructing any `preimage_equal` expressions.
        let referenced_concrete = if has_recorded_concrete {
            referenced_concrete_keccaks(cx, smt_constraints)
                .into_iter()
                .map(|(hash, preimage)| (hash, preimage.clone()))
                .collect::<Vec<_>>()
        } else {
            Vec::new()
        };

        let mut context = None::<ConstraintContext>;
        let mut abstracted = HashMap::<SymExpr, SymExpr>::default();
        let mut axioms = Vec::new();
        let mut seen_axioms = smt_constraints.iter().cloned().collect::<HashSet<_>>();
        let mut emitted_pairs = 0usize;

        for &(a, b) in &self.keccak_pairs {
            if emitted_pairs >= MAX_CONGRUENCE_PAIRS {
                break;
            }
            let left = &self.collected.keccaks[a];
            let right = &self.collected.keccaks[b];
            let Some(same) = preimage_equal(
                cx,
                (&left.len, &left.bytes),
                (&right.len, &right.bytes),
                &mut abstracted,
            ) else {
                continue;
            };
            let var_a = SymExpr::get_var(cx, left.symbol);
            let var_b = SymExpr::get_var(cx, right.symbol);
            let consequent = SymBoolExpr::eq(cx, var_a, var_b);
            let ctx = context.get_or_insert_with(|| ConstraintContext::new(smt_constraints));
            if let Some(axiom) = emit_implication(cx, ctx, same, consequent)
                && seen_axioms.insert(axiom.clone())
            {
                axioms.push(axiom);
                emitted_pairs += 1;
            }
        }

        if !referenced_concrete.is_empty() {
            let mut concrete_checks = 0usize;
            'ref_concrete: for keccak in &self.collected.keccaks {
                for (hash, preimage) in &referenced_concrete {
                    if emitted_pairs >= MAX_CONGRUENCE_PAIRS
                        || concrete_checks >= MAX_CONGRUENCE_PAIR_CHECKS
                    {
                        break 'ref_concrete;
                    }
                    concrete_checks += 1;
                    if !may_have_equal_concrete_preimage((&keccak.len, &keccak.bytes), preimage) {
                        continue;
                    }
                    let concrete_len = SymExpr::constant(cx, U256::from(preimage.len()));
                    let Some(same) = preimage_equal(
                        cx,
                        (&keccak.len, &keccak.bytes),
                        (&concrete_len, preimage),
                        &mut abstracted,
                    ) else {
                        continue;
                    };
                    let var = SymExpr::get_var(cx, keccak.symbol);
                    let consequent = SymBoolExpr::eq_word_const(cx, &var, *hash);
                    let ctx =
                        context.get_or_insert_with(|| ConstraintContext::new(smt_constraints));
                    if let Some(axiom) = emit_implication(cx, ctx, same, consequent)
                        && seen_axioms.insert(axiom.clone())
                    {
                        axioms.push(axiom);
                        emitted_pairs += 1;
                    }
                }
            }
        }

        if has_recorded_concrete && emitted_pairs < MAX_CONGRUENCE_PAIRS {
            for keccak in &self.collected.keccaks {
                if emitted_pairs >= MAX_CONGRUENCE_PAIRS {
                    break;
                }
                let Some(hash) = syntactic_unreferenced_concrete_keccak(cx, keccak) else {
                    continue;
                };
                let var = SymExpr::get_var(cx, keccak.symbol);
                let axiom = SymBoolExpr::eq_word_const(cx, &var, hash);
                if axiom.as_const() != Some(true) && seen_axioms.insert(axiom.clone()) {
                    axioms.push(axiom);
                    emitted_pairs += 1;
                }
            }
        }

        for &(a, b) in &self.hash_pairs {
            if emitted_pairs >= MAX_CONGRUENCE_PAIRS {
                break;
            }
            let left = &self.collected.hashes[a];
            let right = &self.collected.hashes[b];
            let Some(same) = hash_preimage_equal(cx, left, right, &mut abstracted) else {
                continue;
            };
            let var_a = SymExpr::get_var(cx, left.symbol);
            let var_b = SymExpr::get_var(cx, right.symbol);
            let consequent = SymBoolExpr::eq(cx, var_a, var_b);
            let ctx = context.get_or_insert_with(|| ConstraintContext::new(smt_constraints));
            if let Some(axiom) = emit_implication(cx, ctx, same, consequent)
                && seen_axioms.insert(axiom.clone())
            {
                axioms.push(axiom);
                emitted_pairs += 1;
            }
        }

        if axioms.is_empty() {
            return Cow::Borrowed(smt_constraints);
        }

        let mut out = Vec::with_capacity(smt_constraints.len() + axioms.len());
        out.extend_from_slice(smt_constraints);
        out.extend(axioms);
        Cow::Owned(out)
    }
}

/// Replaces opaque `Keccak` and `Hash` leaves with their SMT symbol variables via `SymExpr::fold`
/// so congruence antecedents never trigger `SymBoolExpr::eq`'s collision-resistance rewrites or
/// re-expand nested preimages.
fn abstract_hash_leaves(
    cx: &mut SymCx,
    expr: &SymExpr,
    cache: &mut HashMap<SymExpr, SymExpr>,
) -> SymExpr {
    if let Some(cached) = cache.get(expr) {
        return cached.clone();
    }
    let folded = expr.fold(cx, &mut |cx, node| match node.kind() {
        SymExprKind::Keccak { name, .. } | SymExprKind::Hash { name, .. } => {
            SymExpr::get_var(cx, *name)
        }
        _ => node,
    });
    cache.insert(expr.clone(), folded.clone());
    folded
}

fn is_sized_hash_algorithm(algorithm: &str) -> bool {
    matches!(algorithm, "ecrecover" | "sha256" | "ripemd160")
}

fn hash_nodes_may_congrue(left: &HashNode, right: &HashNode) -> bool {
    if left.symbol == right.symbol || left.algorithm != right.algorithm {
        return false;
    }
    if is_sized_hash_algorithm(left.algorithm) {
        let (Some((left_len, left_bytes)), Some((right_len, right_bytes))) =
            (left.bytes.split_first(), right.bytes.split_first())
        else {
            return false;
        };
        may_have_equal_preimage((left_len, left_bytes), (right_len, right_bytes))
    } else {
        left.bytes.len() == right.bytes.len()
            && !has_constant_byte_mismatch(&left.bytes, &right.bytes)
    }
}

fn may_have_equal_preimage(
    (len_a, bytes_a): (&SymExpr, &[SymExpr]),
    (len_b, bytes_b): (&SymExpr, &[SymExpr]),
) -> bool {
    match (len_a.as_const(), len_b.as_const()) {
        (Some(la), Some(lb)) => {
            if la != lb {
                return false;
            }
            let Ok(len) = usize::try_from(la) else {
                return false;
            };
            len <= bytes_a.len()
                && len <= bytes_b.len()
                && !has_constant_byte_mismatch(&bytes_a[..len], &bytes_b[..len])
        }
        (Some(la), None) | (None, Some(la)) => {
            let Ok(len) = usize::try_from(la) else {
                return false;
            };
            len <= bytes_a.len()
                && len <= bytes_b.len()
                && !has_constant_byte_mismatch(&bytes_a[..len], &bytes_b[..len])
        }
        (None, None) => true,
    }
}

fn may_have_equal_concrete_preimage(
    (len, bytes): (&SymExpr, &[SymExpr]),
    concrete: &[SymExpr],
) -> bool {
    let concrete_len = concrete.len();
    if let Some(len) = len.as_const()
        && len != U256::from(concrete_len)
    {
        return false;
    }
    concrete_len <= bytes.len() && !has_constant_byte_mismatch(&bytes[..concrete_len], concrete)
}

fn has_constant_byte_mismatch(left: &[SymExpr], right: &[SymExpr]) -> bool {
    left.iter().zip(right).any(|(a, b)| a.as_const().zip(b.as_const()).is_some_and(|(a, b)| a != b))
}

fn collect_query_constants(constraints: &[SymBoolExpr]) -> HashSet<U256> {
    let mut constants = HashSet::default();
    for constraint in constraints {
        let _ = constraint.visit_exprs::<()>(&mut |expr| {
            if let SymExprKind::Const(value) = expr.kind() {
                constants.insert(*value);
            }
            ControlFlow::Continue(())
        });
    }
    constants
}

/// Maps each top-level solver symbol to the constants appearing in constraints that mention it.
fn collect_symbol_constants(constraints: &[SymBoolExpr]) -> HashMap<Symbol, HashSet<U256>> {
    let mut out = HashMap::<Symbol, HashSet<U256>>::default();
    let mut vars = SymbolicVars::default();
    for constraint in constraints {
        vars.clear();
        if !collect_solver_vars(constraint, &mut vars) {
            continue;
        }
        let mut constants = HashSet::<U256>::default();
        let _ = constraint.visit_exprs::<()>(&mut |expr| {
            if let SymExprKind::Const(value) = expr.kind() {
                constants.insert(*value);
            }
            ControlFlow::Continue(())
        });
        if constants.is_empty() {
            continue;
        }
        for &var in &vars {
            out.entry(var).or_default().extend(constants.iter().copied());
        }
    }
    out
}

fn concrete_hash_referenced(constants: &HashSet<U256>, hash: U256) -> bool {
    let address = hash & ((U256::ONE << 160) - U256::ONE);
    constants.contains(&hash) || constants.contains(&address)
}

/// Returns the recorded concrete Keccak preimages whose 256-bit hash or low-160-bit address
/// appears as a constant in `constraints`.
fn referenced_concrete_keccaks<'a>(
    cx: &'a SymCx,
    constraints: &[SymBoolExpr],
) -> Vec<(U256, &'a Arc<[SymExpr]>)> {
    if cx.concrete_keccak_preimages().is_empty() {
        return Vec::new();
    }
    let constants = collect_query_constants(constraints);
    cx.concrete_keccak_preimages()
        .iter()
        .filter(|&(&hash, _)| concrete_hash_referenced(&constants, hash))
        .map(|(&hash, preimage)| (hash, preimage))
        .collect()
}

/// Checks in `O(1)` for symbolic preimages (and `O(len + log M)` for all-constant byte slices)
/// whether `keccak` syntactically matches a recorded concrete preimage in `cx`.
fn syntactic_unreferenced_concrete_keccak(cx: &SymCx, keccak: &KeccakNode) -> Option<U256> {
    let len = usize::try_from(keccak.len.as_const()?).ok()?;
    let prefix = keccak.bytes.get(..len)?;
    if let Some(first) = prefix.first() {
        u8::try_from(first.as_const()?).ok()?;
    }
    let mut raw = Vec::with_capacity(len);
    for byte in prefix {
        raw.push(u8::try_from(byte.as_const()?).ok()?);
    }
    let hash: U256 = keccak256(&raw).into();
    cx.concrete_keccak_preimages()
        .get(&hash)
        .filter(|recorded| recorded.as_ref() == prefix)
        .map(|_| hash)
}

fn hash_preimage_equal(
    cx: &mut SymCx,
    left: &HashNode,
    right: &HashNode,
    abstracted: &mut HashMap<SymExpr, SymExpr>,
) -> Option<SymBoolExpr> {
    if !hash_nodes_may_congrue(left, right) {
        return None;
    }
    if is_sized_hash_algorithm(left.algorithm) {
        let (left_len, left_bytes) = left.bytes.split_first()?;
        let (right_len, right_bytes) = right.bytes.split_first()?;
        preimage_equal(cx, (left_len, left_bytes), (right_len, right_bytes), abstracted)
    } else {
        if left.bytes.len() < 2 {
            let mut conditions = Vec::new();
            return congruence_bytes_eq(cx, &left.bytes, &right.bytes, abstracted, &mut conditions)
                .then(|| SymBoolExpr::and(cx, conditions));
        }
        // Chunked precompiles (`blake2f`, `modexp`) store `[input_len, chunk, input_bytes...]`;
        // split off the two header words so the input slice starts on a 32-byte word boundary.
        let mut conditions = Vec::new();
        for idx in 0..2 {
            let eq = congruence_word_eq(cx, &left.bytes[idx], &right.bytes[idx], abstracted);
            match eq.as_const() {
                Some(false) => return None,
                Some(true) => {}
                None => conditions.push(eq),
            }
        }
        congruence_bytes_eq(cx, &left.bytes[2..], &right.bytes[2..], abstracted, &mut conditions)
            .then(|| SymBoolExpr::and(cx, conditions))
    }
}

fn preimage_equal(
    cx: &mut SymCx,
    (len_a, bytes_a): (&SymExpr, &[SymExpr]),
    (len_b, bytes_b): (&SymExpr, &[SymExpr]),
    abstracted: &mut HashMap<SymExpr, SymExpr>,
) -> Option<SymBoolExpr> {
    if !may_have_equal_preimage((len_a, bytes_a), (len_b, bytes_b)) {
        return None;
    }

    if let Some(const_len) = len_a.as_const().or_else(|| len_b.as_const()) {
        let len = usize::try_from(const_len).ok()?;
        let mut conditions = Vec::new();
        if len_a.as_const().is_none() || len_b.as_const().is_none() {
            let eq = congruence_word_eq(cx, len_a, len_b, abstracted);
            match eq.as_const() {
                Some(false) => return None,
                Some(true) => {}
                None => conditions.push(eq),
            }
        }
        congruence_bytes_eq(cx, &bytes_a[..len], &bytes_b[..len], abstracted, &mut conditions)
            .then(|| SymBoolExpr::and(cx, conditions))
    } else {
        let max_common = bytes_a.len().min(bytes_b.len());
        let len_a_abs = abstract_hash_leaves(cx, len_a, abstracted);
        let len_b_abs = abstract_hash_leaves(cx, len_b, abstracted);
        let len_eq = SymBoolExpr::eq(cx, len_a_abs.clone(), len_b_abs);
        if len_eq.as_const() == Some(false) {
            return None;
        }
        let in_bounds =
            SymBoolExpr::cmp_word_const(cx, SymCmpOp::Ule, &len_a_abs, U256::from(max_common));
        if in_bounds.as_const() == Some(false) {
            return None;
        }
        let mut conditions = vec![len_eq, in_bounds];
        let mut index = 0;
        while index < max_common {
            if bytes_a[index] == bytes_b[index] {
                index += 1;
                continue;
            }
            if index + 32 <= max_common
                && let Some(left_word) = congruence_word_at(cx, &bytes_a[index..index + 32])
                && let Some(right_word) = congruence_word_at(cx, &bytes_b[index..index + 32])
            {
                let end = index + 32;
                let word_eq = congruence_word_eq(cx, &left_word, &right_word, abstracted);
                if word_eq.as_const() != Some(true) {
                    let mut tail_conditions = Vec::new();
                    for idx in index..end {
                        if bytes_a[idx] == bytes_b[idx] {
                            continue;
                        }
                        let eq = congruence_word_eq(cx, &bytes_a[idx], &bytes_b[idx], abstracted);
                        if eq.as_const() == Some(true) {
                            continue;
                        }
                        let past_len = SymBoolExpr::cmp_word_const(
                            cx,
                            SymCmpOp::Ule,
                            &len_a_abs,
                            U256::from(idx),
                        );
                        tail_conditions.push(SymBoolExpr::or(cx, vec![past_len, eq]));
                    }
                    if !tail_conditions.is_empty() {
                        let lt_end = SymBoolExpr::cmp_word_const(
                            cx,
                            SymCmpOp::Ult,
                            &len_a_abs,
                            U256::from(end),
                        );
                        conditions.push(SymBoolExpr::or(cx, vec![lt_end, word_eq]));
                        let le_start = SymBoolExpr::cmp_word_const(
                            cx,
                            SymCmpOp::Ule,
                            &len_a_abs,
                            U256::from(index),
                        );
                        let ge_end = SymBoolExpr::cmp_word_const(
                            cx,
                            SymCmpOp::Uge,
                            &len_a_abs,
                            U256::from(end),
                        );
                        let tail_eq = SymBoolExpr::and(cx, tail_conditions);
                        conditions.push(SymBoolExpr::or(cx, vec![le_start, ge_end, tail_eq]));
                    }
                }
                index = end;
                continue;
            }
            let eq = congruence_word_eq(cx, &bytes_a[index], &bytes_b[index], abstracted);
            if eq.as_const() != Some(true) {
                let past_len =
                    SymBoolExpr::cmp_word_const(cx, SymCmpOp::Ule, &len_a_abs, U256::from(index));
                conditions.push(SymBoolExpr::or(cx, vec![past_len, eq]));
            }
            index += 1;
        }
        Some(SymBoolExpr::and(cx, conditions))
    }
}

fn congruence_bytes_eq(
    cx: &mut SymCx,
    left: &[SymExpr],
    right: &[SymExpr],
    abstracted: &mut HashMap<SymExpr, SymExpr>,
    conditions: &mut Vec<SymBoolExpr>,
) -> bool {
    debug_assert_eq!(left.len(), right.len());
    let mut index = 0;
    while index < left.len() {
        if left[index] == right[index] {
            index += 1;
            continue;
        }
        let eq = if let Some(left_word) = congruence_word_at(cx, &left[index..])
            && let Some(right_word) = congruence_word_at(cx, &right[index..])
        {
            index += 32;
            congruence_word_eq(cx, &left_word, &right_word, abstracted)
        } else {
            let eq = congruence_word_eq(cx, &left[index], &right[index], abstracted);
            index += 1;
            eq
        };
        match eq.as_const() {
            Some(false) => return false,
            Some(true) => {}
            None => conditions.push(eq),
        }
    }
    true
}

fn congruence_word_at(cx: &mut SymCx, bytes: &[SymExpr]) -> Option<SymExpr> {
    SymExpr::word_of_bytes(cx, bytes)
        .or_else(|| word_from_extracted_bytes(bytes))
        .or_else(|| low_masked_word_from_extracted_bytes(cx, bytes))
}

/// Reconstructs `source & ((1 << 8*k) - 1)` when an ABI-encoded narrow word (such as an `address`)
/// has `32 - k` leading zero bytes followed by bytes `32 - k..32` extracted from `source`.
fn low_masked_word_from_extracted_bytes(cx: &mut SymCx, bytes: &[SymExpr]) -> Option<SymExpr> {
    let chunk = bytes.get(..32)?;
    let first_non_zero = chunk.iter().position(|byte| byte.as_const() != Some(U256::ZERO))?;
    if first_non_zero == 0 {
        return None;
    }
    let source = chunk[first_non_zero].extracted_byte_source(first_non_zero)?;
    for (idx, byte) in chunk.iter().enumerate().skip(first_non_zero + 1) {
        if byte.as_const().is_none() {
            if byte.extracted_byte_source(idx) != Some(source.clone()) {
                return None;
            }
        } else if source.known_byte(idx) != byte.as_const().map(|value| value.to::<u8>()) {
            return None;
        }
    }
    let bits = (32 - first_non_zero) * 8;
    let mask = SymExpr::constant(cx, (U256::ONE << bits) - U256::ONE);
    Some(SymExpr::binop(cx, SymBinOp::And, source, mask))
}

fn congruence_word_eq(
    cx: &mut SymCx,
    left: &SymExpr,
    right: &SymExpr,
    abstracted: &mut HashMap<SymExpr, SymExpr>,
) -> SymBoolExpr {
    let left = abstract_hash_leaves(cx, left, abstracted);
    let right = abstract_hash_leaves(cx, right, abstracted);
    SymBoolExpr::eq(cx, left, right)
}

fn emit_implication(
    cx: &mut SymCx,
    context: &ConstraintContext,
    same_preimage: SymBoolExpr,
    consequent: SymBoolExpr,
) -> Option<SymBoolExpr> {
    if consequent.as_const() == Some(true) {
        return None;
    }
    let same_preimage = normalize_bool_for_solver(cx, same_preimage);
    match context.decide_predicate(cx, &same_preimage) {
        Some(false) => None,
        Some(true) => Some(consequent),
        None => {
            let negated = same_preimage.not(cx);
            let axiom = SymBoolExpr::or(cx, vec![negated, consequent]);
            (axiom.as_const() != Some(true)).then_some(axiom)
        }
    }
}
