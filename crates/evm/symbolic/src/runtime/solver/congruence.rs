//! Pairwise functional-congruence axioms for symbolic `Keccak` and precompile `Hash` terms.
//!
//! Top-level `SymBoolExpr::eq` rewrites `keccak(a) == keccak(b)` (and low-160-bit masked `CREATE2`
//! comparisons) to preimage equality, but any non-top-level occurrence of `SymExprKind::Keccak` or
//! `SymExprKind::Hash` (such as byte-sliced return data, nested EIP-712 digests whose inner struct
//! preimages have different expression shapes, or `ecrecover`) is lowered to SMT as an opaque
//! 256-bit variable. Before emitting an SMT query, we collect every transitively reachable hash
//! node with a constant-length preimage and assert `(preimage_a == preimage_b) => (sym_a == sym_b)`
//! over their underlying solver symbols. Bounded symbolic-length `Keccak` nodes (preimage buffer at
//! most [`MAX_SYMBOLIC_LEN_CONGRUENCE_BYTES`] bytes) are planned in a separate bucket and refined
//! lazily only when a solver model violates a candidate pair. Symbolic-length `Keccak` buffers
//! above [`MAX_SYMBOLIC_LEN_CONGRUENCE_BYTES`] and symbolic-length precompile hashes get no axioms,
//! which only leaves them unconstrained.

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

/// Maximum number of candidate preimage-compatibility pair checks performed per planning round.
const MAX_CONGRUENCE_PAIR_CHECKS: usize = 2_048;

/// Maximum preimage buffer size for symbolic-length `Keccak` congruence axioms.
const MAX_SYMBOLIC_LEN_CONGRUENCE_BYTES: usize = 128;

/// Maximum number of candidate symbolic-length `Keccak` congruence pair checks per planning round.
const MAX_SYMBOLIC_LEN_CONGRUENCE_PAIR_CHECKS: usize = 2_048;

/// Maximum number of lazy symbolic-length `Keccak` congruence axioms emitted across CEGAR rounds.
const MAX_SYMBOLIC_LEN_CONGRUENCE_PAIRS: usize = 8;

/// Maximum number of lazy symbolic-length vs symbolic-length `Keccak` congruence axioms emitted
/// across CEGAR rounds. Each such pair adds up to [`MAX_SYMBOLIC_LEN_CONGRUENCE_BYTES`]
/// length-guarded byte clauses, so capping them deterministically prevents bit-vector blowup
/// without relying on wall-clock budgets.
const MAX_SYMBOLIC_LEN_SYM_SYM_PAIRS: usize = 4;

/// Maximum number of lazy symbolic-length vs symbolic-length `Keccak` congruence axioms emitted in
/// a single refinement round, so a model that collapses unrelated hashes (e.g. at length 0) tries
/// the highest-priority pairs before adding cross-pairs.
const MAX_SYMBOLIC_LEN_SYM_SYM_PAIRS_PER_ROUND: usize = 2;

/// A reachable `Keccak` or `Hash` node whose preimage is constant-length or a bounded
/// symbolic-length `Keccak` buffer.
struct HashNode {
    symbol: Symbol,
    /// `keccak256` for `Keccak` nodes, otherwise the precompile name.
    algorithm: &'static str,
    bytes: Arc<[SymExpr]>,
    /// The range of `bytes` the hash reads (or the full bounded buffer when `sym_len` is `Some`).
    preimage: std::ops::Range<usize>,
    /// Symbolic length for bounded symbolic-length `Keccak` nodes, or `None` when constant-length.
    sym_len: Option<SymExpr>,
}

impl HashNode {
    /// Returns the node for `expr` when it is a constant-length hash or a bounded
    /// symbolic-length `Keccak` hash.
    fn new(expr: &SymExpr) -> Option<Self> {
        match expr.kind() {
            SymExprKind::Keccak { name, len, bytes } => {
                if let Some(const_len) = len.as_const() {
                    let end = usize::try_from(const_len).ok()?;
                    return (end <= bytes.len()).then(|| Self {
                        symbol: *name,
                        algorithm: "keccak256",
                        bytes: bytes.clone(),
                        preimage: 0..end,
                        sym_len: None,
                    });
                }
                (bytes.len() <= MAX_SYMBOLIC_LEN_CONGRUENCE_BYTES).then(|| Self {
                    symbol: *name,
                    algorithm: "keccak256",
                    bytes: bytes.clone(),
                    preimage: 0..bytes.len(),
                    sym_len: Some(len.clone()),
                })
            }
            // Sized precompiles store `[len, payload...]`.
            SymExprKind::Hash { name, algorithm, bytes }
                if matches!(*algorithm, "ecrecover" | "sha256" | "ripemd160") =>
            {
                let const_len = bytes.first()?.as_const()?;
                let end = 1 + usize::try_from(const_len).ok()?;
                (end <= bytes.len()).then(|| Self {
                    symbol: *name,
                    algorithm,
                    bytes: bytes.clone(),
                    preimage: 1..end,
                    sym_len: None,
                })
            }
            // Chunked precompiles (`blake2f`, `modexp`) read every stored byte.
            SymExprKind::Hash { name, algorithm, bytes } => Some(Self {
                symbol: *name,
                algorithm,
                bytes: bytes.clone(),
                preimage: 0..bytes.len(),
                sym_len: None,
            }),
            _ => None,
        }
    }

    fn preimage(&self) -> &[SymExpr] {
        &self.bytes[self.preimage.clone()]
    }

    /// Returns the variables in the preimage and symbolic length as the SMT writer sees them, with
    /// nested hashes as their output symbols.
    fn preimage_symbols(&self) -> Vec<Symbol> {
        let mut symbols = SymbolicVars::default();
        let _ = visit_unique_solver::<()>(
            self.preimage().iter().chain(self.sym_len.iter()),
            std::iter::empty(),
            |expr| {
                symbols.extend(expr.kind().get_var());
                ControlFlow::Continue(())
            },
        );
        symbols.into_iter().collect()
    }
}

/// Collects all reachable hash nodes with constant-length preimages or bounded symbolic-length
/// `Keccak` preimages in deterministic depth-first order, descending transitively into preimage
/// bytes and lengths and deduplicating by solver symbol.
fn collect_hashes(constraints: &[SymBoolExpr]) -> Vec<HashNode> {
    let mut nodes = Vec::<HashNode>::new();
    let mut seen = HashSet::<Symbol>::default();
    let _ = visit_unique::<()>(std::iter::empty(), constraints, |expr| {
        if let Some(node) = HashNode::new(expr)
            && seen.insert(node.symbol)
        {
            nodes.push(node);
        }
        ControlFlow::Continue(())
    });
    nodes
}

type HashPair = (usize, usize);

/// Computes candidate `(left, right)` pairs of same-algorithm hashes whose preimages can coincide
/// and that share a symbol, constraint component, or class of possibly congruent nested hashes,
/// whose constrained outputs are linked by top-level constraints, or where a constant-preimage hash
/// can match a constrained or output-linked symbolic hash.
///
/// Nested hashes join a class when they are paired, so outer hashes over differently shaped but
/// possibly congruent inner hashes still couple, while a chain such as `keccak(keccak(x) + 1)`
/// does not couple each link with every other through `x`. Outer hashes whose nested hash outputs
/// constraints restrict also couple, since separate bounds can force distinct nested hashes equal.
///
/// Returns `(const_pairs, sym_pairs)` with separate pair-check budgets, so checking bounded
/// symbolic-length `Keccak` pairs does not spend the budget of constant-length pairs. Classes
/// joined by symbolic-length pairs can still add constant-length outer candidates.
/// Symbolic/constant pairs always place the symbolic-length node first.
fn congruence_pairs(
    nodes: &[HashNode],
    constraints: &[SymBoolExpr],
) -> (Vec<HashPair>, Vec<HashPair>) {
    let mut graph = ConstraintSymbolGraph::from_constraints(constraints);
    let node_of_symbol =
        nodes.iter().enumerate().map(|(idx, node)| (node.symbol, idx)).collect::<HashMap<_, _>>();
    let preimages = nodes
        .iter()
        .map(|node| {
            let symbols = node.preimage_symbols();
            let nested = symbols.iter().filter_map(|symbol| node_of_symbol.get(symbol).copied());
            let nested = nested.collect::<Vec<_>>();
            (symbols, nested)
        })
        .collect::<Vec<_>>();
    let mut const_buckets = BTreeMap::<(&'static str, usize), Vec<usize>>::new();
    let mut sym_keccak = Vec::new();
    for (idx, node) in nodes.iter().enumerate() {
        if node.sym_len.is_some() {
            debug_assert_eq!(node.algorithm, "keccak256");
            sym_keccak.push(idx);
        } else {
            const_buckets.entry((node.algorithm, node.preimage.len())).or_default().push(idx);
        }
    }
    let mut nested_nodes =
        preimages.iter().flat_map(|(_, nested)| nested).copied().collect::<Vec<_>>();
    nested_nodes.sort_unstable();
    nested_nodes.dedup();

    // Each round re-plans with the classes of the nested hashes paired so far. Keys only depend on
    // which nested hashes share a class, so planning stops once a round joins no two of them.
    let mut classes = (0..nodes.len()).collect::<Vec<_>>();
    let mut const_pairs = IndexSet::<HashPair>::default();
    let mut sym_pairs = IndexSet::<HashPair>::default();
    loop {
        let meta = nodes
            .iter()
            .zip(&preimages)
            .map(|(node, (symbols, nested))| {
                let nested_symbols =
                    nested.iter().map(|&idx| nodes[idx].symbol).collect::<Vec<_>>();
                let nested_classes = nested.iter().map(|&idx| find_root(&mut classes, idx));
                let nested_classes = nested_classes.collect::<Vec<_>>();
                graph.coupling_meta(node.symbol, symbols, &nested_symbols, &nested_classes)
            })
            .collect::<Vec<_>>();
        const_pairs.extend(bucket_pairs(nodes, &const_buckets, &meta));
        sym_pairs.extend(symbolic_len_pairs(nodes, &const_buckets, &sym_keccak, &meta));
        let roots_before =
            nested_nodes.iter().map(|&idx| find_root(&mut classes, idx)).collect::<Vec<_>>();
        for &(a, b) in const_pairs.iter().chain(&sym_pairs) {
            union_roots(&mut classes, a, b);
        }
        let mut root_before_of = HashMap::<usize, usize>::default();
        let joined = nested_nodes.iter().zip(roots_before).any(|(&idx, before)| {
            *root_before_of.entry(find_root(&mut classes, idx)).or_insert(before) != before
        });
        if !joined {
            return (const_pairs.into_iter().collect(), sym_pairs.into_iter().collect());
        }
    }
}

/// Pairs coupled constant-length hashes within each bucket under the pair-check cap.
fn bucket_pairs(
    nodes: &[HashNode],
    buckets: &BTreeMap<(&'static str, usize), Vec<usize>>,
    meta: &[NodeCouplingMeta],
) -> Vec<HashPair> {
    let mut pairs = Vec::new();
    let mut pair_checks = 0usize;
    for bucket in buckets.values() {
        for component in partition_bucket_by_coupling(bucket, meta) {
            for (pos, &a) in component.iter().enumerate() {
                for &b in &component[pos + 1..] {
                    if pair_checks >= MAX_CONGRUENCE_PAIR_CHECKS {
                        return pairs;
                    }
                    pair_checks += 1;
                    if nodes_couple(&meta[a], &meta[b])
                        && !has_constant_byte_mismatch(nodes[a].preimage(), nodes[b].preimage())
                    {
                        pairs.push((a, b));
                    }
                }
            }
        }
    }
    pairs
}

/// Pairs coupled bounded symbolic-length `Keccak` hashes with constant-length `Keccak` hashes and
/// with each other under their own pair-check cap, placing the symbolic-length node first.
fn symbolic_len_pairs(
    nodes: &[HashNode],
    const_buckets: &BTreeMap<(&'static str, usize), Vec<usize>>,
    sym_keccak: &[usize],
    meta: &[NodeCouplingMeta],
) -> Vec<HashPair> {
    let mut pairs = Vec::new();
    if sym_keccak.is_empty() {
        return pairs;
    }
    let mut pair_checks = 0usize;
    // Symbolic/constant `Keccak` pairs first (cheaper antecedents and smaller budgets).
    for (&(algorithm, const_len), const_bucket) in const_buckets {
        if algorithm != "keccak256" || const_len > MAX_SYMBOLIC_LEN_CONGRUENCE_BYTES {
            continue;
        }
        let eligible_sym = sym_keccak
            .iter()
            .copied()
            .filter(|&idx| nodes[idx].preimage.len() >= const_len)
            .collect::<Vec<_>>();
        if eligible_sym.is_empty() {
            continue;
        }
        let mut combined = Vec::with_capacity(eligible_sym.len() + const_bucket.len());
        combined.extend_from_slice(&eligible_sym);
        combined.extend_from_slice(const_bucket);
        for component in partition_bucket_by_coupling(&combined, meta) {
            let (comp_sym, comp_const) =
                component.into_iter().partition::<Vec<_>, _>(|&idx| nodes[idx].sym_len.is_some());
            for &sym_idx in &comp_sym {
                for &const_idx in &comp_const {
                    if pair_checks >= MAX_SYMBOLIC_LEN_CONGRUENCE_PAIR_CHECKS {
                        return pairs;
                    }
                    pair_checks += 1;
                    if nodes_couple(&meta[sym_idx], &meta[const_idx])
                        && !has_constant_byte_mismatch(
                            &nodes[sym_idx].preimage()[..const_len],
                            nodes[const_idx].preimage(),
                        )
                    {
                        pairs.push((sym_idx, const_idx));
                    }
                }
            }
        }
    }

    // Symbolic/symbolic `Keccak` pairs: prefer pairs with identical length expressions so
    // corresponding hashes refine before coincidental equal-length cross-pairs (e.g. both 0).
    let mut same_len = Vec::new();
    let mut diff_len = Vec::new();
    for component in partition_bucket_by_coupling(sym_keccak, meta) {
        for (pos, &a) in component.iter().enumerate() {
            for &b in &component[pos + 1..] {
                if pair_checks >= MAX_SYMBOLIC_LEN_CONGRUENCE_PAIR_CHECKS {
                    pairs.extend(same_len);
                    pairs.extend(diff_len);
                    return pairs;
                }
                pair_checks += 1;
                if nodes_couple(&meta[a], &meta[b]) {
                    if nodes[a].sym_len == nodes[b].sym_len {
                        same_len.push((a, b));
                    } else {
                        diff_len.push((a, b));
                    }
                }
            }
        }
    }
    pairs.extend(same_len);
    pairs.extend(diff_len);
    pairs
}

/// Precomputed reachable hashes and candidate congruent pairs for one normalized constraint set,
/// shared across isolated-hash pruning, constraint-group splitting, and SMT axiom emission.
///
/// Constant-length pairs are emitted eagerly before solving, while bounded symbolic-length
/// `Keccak` pairs are refined lazily only when a solver model violates one.
#[derive(Default)]
pub(super) struct CongruencePlan {
    nodes: Vec<HashNode>,
    const_pairs: Vec<(usize, usize)>,
    sym_pairs: Vec<(usize, usize)>,
}

impl CongruencePlan {
    pub(super) fn new(constraints: &[SymBoolExpr]) -> Self {
        let nodes = collect_hashes(constraints);
        if nodes.len() < 2 {
            return Self::default();
        }
        let (const_pairs, sym_pairs) = congruence_pairs(&nodes, constraints);
        Self { nodes, const_pairs, sym_pairs }
    }

    /// Returns whether this plan includes candidate symbolic-length `Keccak` congruence pairs.
    pub(super) const fn has_symbolic_len_pairs(&self) -> bool {
        !self.sym_pairs.is_empty()
    }

    /// Returns the hash symbols that may participate in a congruence axiom, so isolated-hash
    /// pruning does not drop a constraint coupled through functional congruence.
    pub(super) fn coupled_hash_symbols(&self) -> HashSet<Symbol> {
        let mut coupled = self
            .const_pairs
            .iter()
            .chain(&self.sym_pairs)
            .flat_map(|&(a, b)| [self.nodes[a].symbol, self.nodes[b].symbol])
            .collect::<HashSet<_>>();
        // A hash symbol that appears at top level in only one constraint can still constrain a
        // coupled hash when nested inside that node's preimage.
        let preimages = self
            .nodes
            .iter()
            .filter(|node| coupled.contains(&node.symbol))
            .flat_map(|node| node.preimage().iter().chain(node.sym_len.iter()))
            .collect::<Vec<_>>();
        let _ = visit_unique::<()>(preimages, std::iter::empty(), |expr| {
            if let SymExprKind::Keccak { name, .. } | SymExprKind::Hash { name, .. } = expr.kind() {
                coupled.insert(*name);
            }
            ControlFlow::Continue(())
        });
        coupled
    }

    /// Unions constraint groups in `parent` that reference potentially congruent `Keccak` or `Hash`
    /// terms so group splitting cannot solve coupled uninterpreted hash symbols independently.
    pub(super) fn link_congruent_hash_groups(
        &self,
        first_with_var: &HashMap<Symbol, usize>,
        parent: &mut [usize],
    ) {
        for &(a, b) in self.const_pairs.iter().chain(&self.sym_pairs) {
            if let (Some(&ia), Some(&ib)) = (
                first_with_var.get(&self.nodes[a].symbol),
                first_with_var.get(&self.nodes[b].symbol),
            ) {
                union_roots(parent, ia, ib);
            }
        }
    }

    /// Collects all solver symbols referenced by symbolic-length congruence pairs so model parsing
    /// captures every hash output, length, and preimage input needed to detect violations.
    pub(super) fn collect_symbolic_len_vars(&self, vars: &mut SymbolicVars) {
        let mut visited_nodes = HashSet::<usize>::default();
        for &pair in &self.sym_pairs {
            for idx in <[usize; 2]>::from(pair) {
                if !visited_nodes.insert(idx) {
                    continue;
                }
                let node = &self.nodes[idx];
                vars.insert(node.symbol);
                let _ = visit_unique::<()>(
                    node.preimage().iter().chain(node.sym_len.iter()),
                    std::iter::empty(),
                    |expr| {
                        vars.extend(expr.kind().get_var());
                        ControlFlow::Continue(())
                    },
                );
            }
        }
    }

    /// Appends eager pairwise functional-congruence axioms for constant-length hash pairs.
    pub(super) fn with_const_congruence_axioms<'a>(
        &self,
        cx: &mut SymCx,
        smt_constraints: &'a [SymBoolExpr],
    ) -> Cow<'a, [SymBoolExpr]> {
        if self.const_pairs.is_empty() {
            return Cow::Borrowed(smt_constraints);
        }

        let mut context = None::<ConstraintContext>;
        let mut abstracted = HashMap::<SymExpr, SymExpr>::default();
        let mut axioms = Vec::new();
        let mut seen_axioms = smt_constraints.iter().cloned().collect::<HashSet<_>>();
        for &(a, b) in &self.const_pairs {
            if axioms.len() >= MAX_CONGRUENCE_PAIRS {
                break;
            }
            let (left, right) = (&self.nodes[a], &self.nodes[b]);
            let mut conditions = Vec::new();
            if !congruence_pair_eq(cx, left, right, &mut abstracted, &mut conditions) {
                continue;
            }
            let same = SymBoolExpr::and(cx, conditions);
            let var_a = SymExpr::get_var(cx, left.symbol);
            let var_b = SymExpr::get_var(cx, right.symbol);
            let consequent = SymBoolExpr::eq(cx, var_a, var_b);
            let ctx = context.get_or_insert_with(|| ConstraintContext::new(smt_constraints));
            if let Some(axiom) = emit_implication(cx, ctx, same, consequent)
                && seen_axioms.insert(axiom.clone())
            {
                axioms.push(axiom);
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

    /// Evaluates candidate symbolic-length `Keccak` pairs under `model` and returns congruence
    /// axioms only for pairs whose concrete preimages coincide while their solver hash symbols
    /// differ, plus whether any violated pair was skipped because the per-query axiom cap was
    /// reached.
    pub(super) fn violated_symbolic_len_axioms(
        &self,
        cx: &mut SymCx,
        ctx: &ConstraintContext,
        model: &SymbolicModel,
        abstracted: &mut HashMap<SymExpr, SymExpr>,
        added_pairs: &mut HashSet<(usize, usize)>,
        seen_axioms: &mut HashSet<SymBoolExpr>,
    ) -> (Vec<SymBoolExpr>, bool) {
        let mut axioms = Vec::new();
        let mut capped = false;
        let mut evaluator = ModelEvaluator::new(model);
        let mut sym_sym_added = added_pairs
            .iter()
            .filter(|&&(a, b)| self.nodes[a].sym_len.is_some() && self.nodes[b].sym_len.is_some())
            .count();
        let mut sym_sym_this_round = 0usize;
        for &(a, b) in &self.sym_pairs {
            if added_pairs.contains(&(a, b)) {
                continue;
            }
            let (left, right) = (&self.nodes[a], &self.nodes[b]);
            let is_sym_sym = left.sym_len.is_some() && right.sym_len.is_some();
            if added_pairs.len() >= MAX_SYMBOLIC_LEN_CONGRUENCE_PAIRS {
                if pair_violated_by_model(cx, left, right, model, &mut evaluator, abstracted) {
                    capped = true;
                    break;
                }
                continue;
            }
            if is_sym_sym && sym_sym_added >= MAX_SYMBOLIC_LEN_SYM_SYM_PAIRS {
                if pair_violated_by_model(cx, left, right, model, &mut evaluator, abstracted) {
                    capped = true;
                }
                continue;
            }
            if is_sym_sym && sym_sym_this_round >= MAX_SYMBOLIC_LEN_SYM_SYM_PAIRS_PER_ROUND {
                continue;
            }
            if !pair_violated_by_model(cx, left, right, model, &mut evaluator, abstracted) {
                continue;
            }
            added_pairs.insert((a, b));
            if is_sym_sym {
                sym_sym_added += 1;
                sym_sym_this_round += 1;
            }
            let mut conditions = Vec::new();
            if !congruence_pair_eq(cx, left, right, abstracted, &mut conditions) {
                continue;
            }
            let same = SymBoolExpr::and(cx, conditions);
            let var_a = SymExpr::get_var(cx, left.symbol);
            let var_b = SymExpr::get_var(cx, right.symbol);
            let consequent = SymBoolExpr::eq(cx, var_a, var_b);
            if let Some(axiom) = emit_implication(cx, ctx, same, consequent)
                && seen_axioms.insert(axiom.clone())
            {
                axioms.push(axiom);
            }
        }
        (axioms, capped)
    }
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
    /// Active preimages contain nested hashes from the same class of possibly congruent hashes.
    NestedHashClass(usize),
    /// Active preimages both contain nested hashes whose outputs constraints restrict, which can
    /// force distinct nested hashes to equal values, such as two outputs each masked into `[7, 7]`.
    BoundedNestedHash,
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
    /// Symbols that a constraint other than a bare disequality restricts.
    bounded: HashSet<Symbol>,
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
        let mut bounded = HashSet::<Symbol>::default();

        for constraint in constraints {
            vars.clear();
            collect_solver_vars(constraint, &mut vars);
            let is_disequality = matches!(
                constraint.kind(),
                SymBoolExprKind::Not(inner)
                    if matches!(inner.kind(), SymBoolExprKind::Cmp(SymCmpOp::Eq, _, _))
            );
            if !is_disequality {
                bounded.extend(vars.iter().copied());
            }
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
        Self {
            symbol_index,
            preimage_parent,
            output_parent,
            bounded,
            unconstrained_ids: HashMap::default(),
        }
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
        nested_hash_symbols: &[Symbol],
        nested_hash_classes: &[usize],
    ) -> NodeCouplingMeta {
        let is_const_preimage = preimage_symbols.is_empty();
        let output_component = self.output_component_of(output_symbol);
        let mut keys = Vec::with_capacity(preimage_symbols.len() + nested_hash_classes.len() + 2);
        keys.extend(nested_hash_classes.iter().copied().map(CouplingKey::NestedHashClass));
        if nested_hash_symbols.iter().any(|symbol| self.bounded.contains(symbol)) {
            keys.push(CouplingKey::BoundedNestedHash);
        }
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

fn has_constant_byte_mismatch(left: &[SymExpr], right: &[SymExpr]) -> bool {
    left.iter().zip(right).any(|(a, b)| a.as_const().zip(b.as_const()).is_some_and(|(a, b)| a != b))
}

/// Returns whether `model` assigns distinct output symbols to `left` and `right` while their
/// SMT-abstracted preimages evaluate to the same active length (within both buffers) and identical
/// active bytes.
fn pair_violated_by_model(
    cx: &mut SymCx,
    left: &HashNode,
    right: &HashNode,
    model: &SymbolicModel,
    evaluator: &mut ModelEvaluator<'_, SymbolicModel>,
    abstracted: &mut HashMap<SymExpr, SymExpr>,
) -> bool {
    let val_a = model.get(&left.symbol).copied().unwrap_or(U256::ZERO);
    let val_b = model.get(&right.symbol).copied().unwrap_or(U256::ZERO);
    if val_a == val_b {
        return false;
    }
    let eval_len = |node: &HashNode,
                    cx: &mut SymCx,
                    evaluator: &mut ModelEvaluator<'_, SymbolicModel>,
                    abstracted: &mut HashMap<SymExpr, SymExpr>|
     -> Option<usize> {
        match &node.sym_len {
            None => Some(node.preimage.len()),
            Some(sym_len) => {
                let abs = abstract_hash_leaves(cx, sym_len, abstracted);
                usize::try_from(evaluator.eval_word(&abs).ok()?).ok()
            }
        }
    };
    let Some(len_a) = eval_len(left, cx, evaluator, abstracted) else {
        return false;
    };
    let Some(len_b) = eval_len(right, cx, evaluator, abstracted) else {
        return false;
    };
    let min_cap = left.preimage.len().min(right.preimage.len());
    if len_a != len_b || len_a > min_cap {
        return false;
    }
    let left_bytes = left.preimage();
    let right_bytes = right.preimage();
    for idx in 0..len_a {
        let lb = match &left.sym_len {
            Some(sym_len) => sized_in_range_byte(&left_bytes[idx], idx, sym_len),
            None => &left_bytes[idx],
        };
        let rb = match &right.sym_len {
            Some(sym_len) => sized_in_range_byte(&right_bytes[idx], idx, sym_len),
            None => &right_bytes[idx],
        };
        if lb == rb {
            continue;
        }
        let abs_l = abstract_hash_leaves(cx, lb, abstracted);
        let abs_r = abstract_hash_leaves(cx, rb, abstracted);
        let Ok(lv) = evaluator.eval_word(&abs_l) else {
            return false;
        };
        let Ok(rv) = evaluator.eval_word(&abs_r) else {
            return false;
        };
        if lv.byte(0) != rv.byte(0) {
            return false;
        }
    }
    true
}

/// Appends preimage-equality antecedent conjuncts for a candidate `(left, right)` hash pair,
/// returning `false` when the pair is trivially incompatible.
fn congruence_pair_eq(
    cx: &mut SymCx,
    left: &HashNode,
    right: &HashNode,
    abstracted: &mut HashMap<SymExpr, SymExpr>,
    conditions: &mut Vec<SymBoolExpr>,
) -> bool {
    match (&left.sym_len, &right.sym_len) {
        (None, None) => {
            congruence_bytes_eq(cx, left.preimage(), right.preimage(), abstracted, conditions)
        }
        (Some(sym_len), None) => congruence_sym_const_eq(
            cx,
            sym_len,
            left.preimage(),
            right.preimage(),
            abstracted,
            conditions,
        ),
        (None, Some(_)) => {
            unreachable!("symbolic/constant congruence pairs always place the symbolic node first")
        }
        (Some(left_len), Some(right_len)) => congruence_sym_sym_eq(
            cx,
            left_len,
            left.preimage(),
            right_len,
            right.preimage(),
            abstracted,
            conditions,
        ),
    }
}

/// Strips the `ite(idx < len, source, _)` guard that `SymBytesKind::Sized` wraps around byte
/// `idx`.
///
/// Soundness: callers may only invoke this under an antecedent that implies `idx < len` (either
/// `len == const_len` with `idx < const_len`, or guarded by `len <= idx || ...`).
fn sized_in_range_byte<'a>(byte: &'a SymExpr, idx: usize, len: &SymExpr) -> &'a SymExpr {
    if let SymExprKind::Ite(cond, then_expr, _) = byte.kind()
        && let SymBoolExprKind::Cmp(op, left, right) = cond.kind()
        && let Some((small, large, true)) = op.unsigned_order(left, right)
        && small.as_const() == Some(U256::from(idx))
        && large == len
    {
        return then_expr;
    }
    byte
}

/// Builds the preimage-equality antecedent comparing a bounded symbolic-length `Keccak` against a
/// constant-length `Keccak`: `sym_len == const_len` and equality of bytes `0..const_len`.
fn congruence_sym_const_eq(
    cx: &mut SymCx,
    sym_len: &SymExpr,
    sym_bytes: &[SymExpr],
    const_bytes: &[SymExpr],
    abstracted: &mut HashMap<SymExpr, SymExpr>,
    conditions: &mut Vec<SymBoolExpr>,
) -> bool {
    let const_len = const_bytes.len();
    if sym_bytes.len() < const_len {
        return false;
    }
    let abs_len = abstract_hash_leaves(cx, sym_len, abstracted);
    let len_eq = SymBoolExpr::eq_word_const(cx, &abs_len, U256::from(const_len));
    match len_eq.as_const() {
        Some(false) => return false,
        Some(true) => {}
        None => conditions.push(len_eq),
    }
    let unwrapped = (0..const_len)
        .map(|idx| sized_in_range_byte(&sym_bytes[idx], idx, sym_len).clone())
        .collect::<Vec<_>>();
    congruence_bytes_eq(cx, &unwrapped, const_bytes, abstracted, conditions)
}

/// Builds the preimage-equality antecedent comparing two bounded symbolic-length `Keccak` nodes:
/// `left_len == right_len`, `left_len <= min_cap`, and `left_len <= idx || byte_eq(idx)` for each
/// `idx < min_cap`.
fn congruence_sym_sym_eq(
    cx: &mut SymCx,
    left_len: &SymExpr,
    left_bytes: &[SymExpr],
    right_len: &SymExpr,
    right_bytes: &[SymExpr],
    abstracted: &mut HashMap<SymExpr, SymExpr>,
    conditions: &mut Vec<SymBoolExpr>,
) -> bool {
    let min_cap = left_bytes.len().min(right_bytes.len());
    let abs_left_len = abstract_hash_leaves(cx, left_len, abstracted);
    let abs_right_len = abstract_hash_leaves(cx, right_len, abstracted);
    let len_eq = SymBoolExpr::eq(cx, abs_left_len.clone(), abs_right_len);
    match len_eq.as_const() {
        Some(false) => return false,
        Some(true) => {}
        None => conditions.push(len_eq),
    }
    let in_cap = SymBoolExpr::cmp_word_const(cx, SymCmpOp::Ule, &abs_left_len, U256::from(min_cap));
    match in_cap.as_const() {
        Some(false) => return false,
        Some(true) => {}
        None => conditions.push(in_cap),
    }
    for idx in 0..min_cap {
        let left_byte = sized_in_range_byte(&left_bytes[idx], idx, left_len);
        let right_byte = sized_in_range_byte(&right_bytes[idx], idx, right_len);
        if left_byte == right_byte {
            continue;
        }
        let eq = congruence_word_eq(cx, left_byte, right_byte, abstracted);
        if eq.as_const() == Some(true) {
            continue;
        }
        let out_of_range =
            SymBoolExpr::cmp_word_const(cx, SymCmpOp::Ule, &abs_left_len, U256::from(idx));
        let cond = SymBoolExpr::or(cx, vec![out_of_range, eq]);
        match cond.as_const() {
            Some(false) => return false,
            Some(true) => {}
            None => conditions.push(cond),
        }
    }
    true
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
