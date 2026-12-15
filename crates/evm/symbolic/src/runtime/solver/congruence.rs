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
    /// left-to-right order, descending transitively into hash lengths and preimage bytes and
    /// deduplicating by solver symbol.
    fn from_constraints(constraints: &[SymBoolExpr]) -> Self {
        enum Node<'a> {
            Word(&'a SymExpr),
            Bool(&'a SymBoolExpr),
        }

        let mut out = Self::default();
        if constraints.is_empty() {
            return out;
        }

        let mut pending = constraints.iter().rev().map(Node::Bool).collect::<Vec<_>>();
        let mut visited_bools = HashSet::<&SymBoolExpr>::default();
        let mut visited_words = HashSet::<&SymExpr>::default();
        let mut seen_keccaks = HashSet::<Symbol>::default();
        let mut seen_hashes = HashSet::<Symbol>::default();

        while let Some(node) = pending.pop() {
            match node {
                Node::Bool(expr) => {
                    if !visited_bools.insert(expr) {
                        continue;
                    }
                    match expr.kind() {
                        SymBoolExprKind::Const(_) => {}
                        SymBoolExprKind::Not(value) => pending.push(Node::Bool(value)),
                        SymBoolExprKind::And(values) => {
                            pending.extend(values.iter().rev().map(Node::Bool));
                        }
                        SymBoolExprKind::Cmp(_, left, right) => {
                            pending.push(Node::Word(right));
                            pending.push(Node::Word(left));
                        }
                    }
                }
                Node::Word(expr) => {
                    if !visited_words.insert(expr) {
                        continue;
                    }
                    match expr.kind() {
                        SymExprKind::Const(_) | SymExprKind::Var(_) | SymExprKind::GasLeft(_) => {}
                        SymExprKind::Keccak { name, len, bytes } => {
                            if seen_keccaks.insert(*name) {
                                out.keccaks.push(KeccakNode {
                                    symbol: *name,
                                    len: len.clone(),
                                    bytes: bytes.clone(),
                                });
                            }
                            pending.extend(bytes.iter().rev().map(Node::Word));
                            pending.push(Node::Word(len));
                        }
                        SymExprKind::Hash { name, algorithm, bytes } => {
                            if seen_hashes.insert(*name) {
                                out.hashes.push(HashNode {
                                    symbol: *name,
                                    algorithm,
                                    bytes: bytes.clone(),
                                });
                            }
                            pending.extend(bytes.iter().rev().map(Node::Word));
                        }
                        SymExprKind::Not(value) => pending.push(Node::Word(value)),
                        SymExprKind::BinOp(_, left, right) => {
                            pending.push(Node::Word(right));
                            pending.push(Node::Word(left));
                        }
                        SymExprKind::TernOp(_, left, right, modulus) => {
                            pending.push(Node::Word(modulus));
                            pending.push(Node::Word(right));
                            pending.push(Node::Word(left));
                        }
                        SymExprKind::Ite(condition, left, right) => {
                            pending.push(Node::Word(right));
                            pending.push(Node::Word(left));
                            pending.push(Node::Bool(condition));
                        }
                    }
                }
            }
        }

        out
    }
}

/// Memoizes replacement of opaque `Keccak` and `Hash` leaves with their SMT symbol variables so
/// congruence antecedents never trigger `SymBoolExpr::eq`'s collision-resistance rewrites or
/// re-expand nested preimages.
#[derive(Default)]
struct HashLeafAbstractor {
    has_hash_words: HashMap<SymExpr, bool>,
    has_hash_bools: HashMap<SymBoolExpr, bool>,
    words: HashMap<SymExpr, SymExpr>,
    bools: HashMap<SymBoolExpr, SymBoolExpr>,
}

impl HashLeafAbstractor {
    fn abstract_word(&mut self, cx: &mut SymCx, root: &SymExpr) -> SymExpr {
        if !self.word_has_hash(root) {
            return root.clone();
        }
        if let Some(cached) = self.words.get(root) {
            return cached.clone();
        }

        #[derive(Clone)]
        enum Frame {
            Word(SymExpr),
            Bool(SymBoolExpr),
        }

        let mut stack = vec![(Frame::Word(root.clone()), false)];
        while let Some((frame, ready)) = stack.pop() {
            match &frame {
                Frame::Word(expr) => {
                    if self.words.contains_key(expr) {
                        continue;
                    }
                    if !self.word_has_hash(expr) {
                        self.words.insert(expr.clone(), expr.clone());
                        continue;
                    }
                    match expr.kind() {
                        SymExprKind::Keccak { name, .. } | SymExprKind::Hash { name, .. } => {
                            let var = SymExpr::get_var(cx, *name);
                            self.words.insert(expr.clone(), var);
                        }
                        SymExprKind::Const(_) | SymExprKind::Var(_) | SymExprKind::GasLeft(_) => {
                            self.words.insert(expr.clone(), expr.clone());
                        }
                        SymExprKind::Not(value) => {
                            if ready {
                                let value = self.words[value].clone();
                                let rebuilt = SymExpr::not(cx, value);
                                self.words.insert(expr.clone(), rebuilt);
                            } else {
                                stack.push((frame.clone(), true));
                                stack.push((Frame::Word(value.clone()), false));
                            }
                        }
                        SymExprKind::BinOp(op, left, right) => {
                            if ready {
                                let left = self.words[left].clone();
                                let right = self.words[right].clone();
                                let rebuilt = SymExpr::binop(cx, *op, left, right);
                                self.words.insert(expr.clone(), rebuilt);
                            } else {
                                stack.push((frame.clone(), true));
                                stack.push((Frame::Word(right.clone()), false));
                                stack.push((Frame::Word(left.clone()), false));
                            }
                        }
                        SymExprKind::TernOp(op, left, right, modulus) => {
                            if ready {
                                let left = self.words[left].clone();
                                let right = self.words[right].clone();
                                let modulus = self.words[modulus].clone();
                                let rebuilt = SymExpr::ternop(cx, *op, left, right, modulus);
                                self.words.insert(expr.clone(), rebuilt);
                            } else {
                                stack.push((frame.clone(), true));
                                stack.push((Frame::Word(modulus.clone()), false));
                                stack.push((Frame::Word(right.clone()), false));
                                stack.push((Frame::Word(left.clone()), false));
                            }
                        }
                        SymExprKind::Ite(condition, then_expr, else_expr) => {
                            if ready {
                                let condition = self.bools[condition].clone();
                                let then_expr = self.words[then_expr].clone();
                                let else_expr = self.words[else_expr].clone();
                                let rebuilt = SymExpr::ite(cx, condition, then_expr, else_expr);
                                self.words.insert(expr.clone(), rebuilt);
                            } else {
                                stack.push((frame.clone(), true));
                                stack.push((Frame::Word(else_expr.clone()), false));
                                stack.push((Frame::Word(then_expr.clone()), false));
                                stack.push((Frame::Bool(condition.clone()), false));
                            }
                        }
                    }
                }
                Frame::Bool(expr) => {
                    if self.bools.contains_key(expr) {
                        continue;
                    }
                    if !self.bool_has_hash(expr) {
                        self.bools.insert(expr.clone(), expr.clone());
                        continue;
                    }
                    match expr.kind() {
                        SymBoolExprKind::Const(_) => {
                            self.bools.insert(expr.clone(), expr.clone());
                        }
                        SymBoolExprKind::Not(value) => {
                            if ready {
                                let value = self.bools[value].clone();
                                let rebuilt = SymBoolExpr::not_bool(cx, value);
                                self.bools.insert(expr.clone(), rebuilt);
                            } else {
                                stack.push((frame.clone(), true));
                                stack.push((Frame::Bool(value.clone()), false));
                            }
                        }
                        SymBoolExprKind::And(values) => {
                            if ready {
                                let values =
                                    values.iter().map(|value| self.bools[value].clone()).collect();
                                let rebuilt = SymBoolExpr::and(cx, values);
                                self.bools.insert(expr.clone(), rebuilt);
                            } else {
                                stack.push((frame.clone(), true));
                                for value in values.iter().rev() {
                                    stack.push((Frame::Bool(value.clone()), false));
                                }
                            }
                        }
                        SymBoolExprKind::Cmp(op, left, right) => {
                            if ready {
                                let left = self.words[left].clone();
                                let right = self.words[right].clone();
                                let rebuilt = SymBoolExpr::cmp(cx, *op, left, right);
                                self.bools.insert(expr.clone(), rebuilt);
                            } else {
                                stack.push((frame.clone(), true));
                                stack.push((Frame::Word(right.clone()), false));
                                stack.push((Frame::Word(left.clone()), false));
                            }
                        }
                    }
                }
            }
        }

        self.words[root].clone()
    }

    fn word_has_hash(&mut self, root: &SymExpr) -> bool {
        if let Some(&has_hash) = self.has_hash_words.get(root) {
            return has_hash;
        }
        self.compute_has_hash(Some(root), None);
        self.has_hash_words[root]
    }

    fn bool_has_hash(&mut self, root: &SymBoolExpr) -> bool {
        if let Some(&has_hash) = self.has_hash_bools.get(root) {
            return has_hash;
        }
        self.compute_has_hash(None, Some(root));
        self.has_hash_bools[root]
    }

    fn compute_has_hash(&mut self, word: Option<&SymExpr>, condition: Option<&SymBoolExpr>) {
        #[derive(Clone)]
        enum Frame {
            Word(SymExpr),
            Bool(SymBoolExpr),
        }

        let mut stack = Vec::new();
        if let Some(word) = word {
            stack.push((Frame::Word(word.clone()), false));
        }
        if let Some(condition) = condition {
            stack.push((Frame::Bool(condition.clone()), false));
        }

        while let Some((frame, ready)) = stack.pop() {
            match &frame {
                Frame::Word(expr) => {
                    if self.has_hash_words.contains_key(expr) {
                        continue;
                    }
                    match expr.kind() {
                        SymExprKind::Keccak { .. } | SymExprKind::Hash { .. } => {
                            self.has_hash_words.insert(expr.clone(), true);
                        }
                        SymExprKind::Const(_) | SymExprKind::Var(_) | SymExprKind::GasLeft(_) => {
                            self.has_hash_words.insert(expr.clone(), false);
                        }
                        SymExprKind::Not(value) => {
                            if ready {
                                let has = self.has_hash_words[value];
                                self.has_hash_words.insert(expr.clone(), has);
                            } else {
                                stack.push((frame.clone(), true));
                                stack.push((Frame::Word(value.clone()), false));
                            }
                        }
                        SymExprKind::BinOp(_, left, right) => {
                            if ready {
                                let has = self.has_hash_words[left] || self.has_hash_words[right];
                                self.has_hash_words.insert(expr.clone(), has);
                            } else {
                                stack.push((frame.clone(), true));
                                stack.push((Frame::Word(right.clone()), false));
                                stack.push((Frame::Word(left.clone()), false));
                            }
                        }
                        SymExprKind::TernOp(_, left, right, modulus) => {
                            if ready {
                                let has = self.has_hash_words[left]
                                    || self.has_hash_words[right]
                                    || self.has_hash_words[modulus];
                                self.has_hash_words.insert(expr.clone(), has);
                            } else {
                                stack.push((frame.clone(), true));
                                stack.push((Frame::Word(modulus.clone()), false));
                                stack.push((Frame::Word(right.clone()), false));
                                stack.push((Frame::Word(left.clone()), false));
                            }
                        }
                        SymExprKind::Ite(cond, then_expr, else_expr) => {
                            if ready {
                                let has = self.has_hash_bools[cond]
                                    || self.has_hash_words[then_expr]
                                    || self.has_hash_words[else_expr];
                                self.has_hash_words.insert(expr.clone(), has);
                            } else {
                                stack.push((frame.clone(), true));
                                stack.push((Frame::Word(else_expr.clone()), false));
                                stack.push((Frame::Word(then_expr.clone()), false));
                                stack.push((Frame::Bool(cond.clone()), false));
                            }
                        }
                    }
                }
                Frame::Bool(expr) => {
                    if self.has_hash_bools.contains_key(expr) {
                        continue;
                    }
                    match expr.kind() {
                        SymBoolExprKind::Const(_) => {
                            self.has_hash_bools.insert(expr.clone(), false);
                        }
                        SymBoolExprKind::Not(value) => {
                            if ready {
                                let has = self.has_hash_bools[value];
                                self.has_hash_bools.insert(expr.clone(), has);
                            } else {
                                stack.push((frame.clone(), true));
                                stack.push((Frame::Bool(value.clone()), false));
                            }
                        }
                        SymBoolExprKind::And(values) => {
                            if ready {
                                let has = values.iter().any(|value| self.has_hash_bools[value]);
                                self.has_hash_bools.insert(expr.clone(), has);
                            } else {
                                stack.push((frame.clone(), true));
                                for value in values.iter().rev() {
                                    stack.push((Frame::Bool(value.clone()), false));
                                }
                            }
                        }
                        SymBoolExprKind::Cmp(_, left, right) => {
                            if ready {
                                let has = self.has_hash_words[left] || self.has_hash_words[right];
                                self.has_hash_bools.insert(expr.clone(), has);
                            } else {
                                stack.push((frame.clone(), true));
                                stack.push((Frame::Word(right.clone()), false));
                                stack.push((Frame::Word(left.clone()), false));
                            }
                        }
                    }
                }
            }
        }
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
/// Returns `Continue(false)` if the pair-check budget was exhausted before finishing `bucket`.
fn visit_bucket_pairs(
    bucket: &[usize],
    pair_checks: &mut usize,
    mut on_pair: impl FnMut(usize, usize) -> ControlFlow<()>,
) -> ControlFlow<(), bool> {
    for p in 0..bucket.len() {
        for q in (p + 1)..bucket.len() {
            if *pair_checks >= MAX_CONGRUENCE_PAIR_CHECKS {
                return ControlFlow::Continue(false);
            }
            *pair_checks += 1;
            on_pair(bucket[p], bucket[q])?;
        }
    }
    ControlFlow::Continue(true)
}

/// Visits cross-pairs between `symbolic` and `const_bucket` while
/// `*pair_checks < MAX_CONGRUENCE_PAIR_CHECKS`. Returns `Continue(false)` if the budget ran out.
fn visit_cross_pairs(
    symbolic: &[usize],
    const_bucket: &[usize],
    pair_checks: &mut usize,
    mut on_pair: impl FnMut(usize, usize) -> ControlFlow<()>,
) -> ControlFlow<(), bool> {
    for &sym_idx in symbolic {
        for &const_idx in const_bucket {
            if *pair_checks >= MAX_CONGRUENCE_PAIR_CHECKS {
                return ControlFlow::Continue(false);
            }
            *pair_checks += 1;
            let (left, right) = (sym_idx.min(const_idx), sym_idx.max(const_idx));
            on_pair(left, right)?;
        }
    }
    ControlFlow::Continue(true)
}

/// Returns the hash symbols in `constraints` that may participate in a congruence axiom, so
/// isolated-hash pruning does not drop a constraint coupled through functional congruence.
pub(super) fn coupled_hash_symbols(cx: &SymCx, constraints: &[SymBoolExpr]) -> HashSet<Symbol> {
    let collected = CollectedHashes::from_constraints(constraints);
    let mut coupled = HashSet::default();
    let mut pair_checks = 0usize;

    let keccak_buckets = KeccakBuckets::new(&collected.keccaks);
    for bucket in keccak_buckets.by_const_len.values() {
        if bucket.len() < 2 {
            continue;
        }
        let finished = visit_bucket_pairs(bucket, &mut pair_checks, |a, b| {
            if may_have_equal_preimage(
                (&collected.keccaks[a].len, &collected.keccaks[a].bytes),
                (&collected.keccaks[b].len, &collected.keccaks[b].bytes),
            ) {
                coupled.insert(collected.keccaks[a].symbol);
                coupled.insert(collected.keccaks[b].symbol);
            }
            ControlFlow::Continue(())
        });
        if matches!(finished, ControlFlow::Continue(false)) {
            for &idx in bucket {
                coupled.insert(collected.keccaks[idx].symbol);
            }
        }
    }

    if !keccak_buckets.symbolic_len.is_empty() {
        if keccak_buckets.symbolic_len.len() >= 2 {
            let finished =
                visit_bucket_pairs(&keccak_buckets.symbolic_len, &mut pair_checks, |a, b| {
                    if may_have_equal_preimage(
                        (&collected.keccaks[a].len, &collected.keccaks[a].bytes),
                        (&collected.keccaks[b].len, &collected.keccaks[b].bytes),
                    ) {
                        coupled.insert(collected.keccaks[a].symbol);
                        coupled.insert(collected.keccaks[b].symbol);
                    }
                    ControlFlow::Continue(())
                });
            if matches!(finished, ControlFlow::Continue(false)) {
                for &idx in &keccak_buckets.symbolic_len {
                    coupled.insert(collected.keccaks[idx].symbol);
                }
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
            let finished = visit_cross_pairs(&compatible_sym, bucket, &mut pair_checks, |a, b| {
                if may_have_equal_preimage(
                    (&collected.keccaks[a].len, &collected.keccaks[a].bytes),
                    (&collected.keccaks[b].len, &collected.keccaks[b].bytes),
                ) {
                    coupled.insert(collected.keccaks[a].symbol);
                    coupled.insert(collected.keccaks[b].symbol);
                }
                ControlFlow::Continue(())
            });
            if matches!(finished, ControlFlow::Continue(false)) {
                for &idx in compatible_sym.iter().chain(bucket.iter()) {
                    coupled.insert(collected.keccaks[idx].symbol);
                }
            }
        }
    }

    if !collected.keccaks.is_empty() && !cx.concrete_keccak_preimages().is_empty() {
        let referenced_concrete = referenced_concrete_keccaks(cx, constraints);
        for keccak in &collected.keccaks {
            if coupled.contains(&keccak.symbol) {
                continue;
            }
            let matches_referenced = referenced_concrete.iter().any(|(_, preimage)| {
                may_have_equal_concrete_preimage((&keccak.len, &keccak.bytes), preimage)
            });
            if matches_referenced || syntactic_unreferenced_concrete_keccak(cx, keccak).is_some() {
                coupled.insert(keccak.symbol);
            }
        }
    }

    let hash_buckets = HashBuckets::new(&collected.hashes);
    for bucket in
        hash_buckets.unsized_by_len.values().chain(hash_buckets.sized_by_const_len.values())
    {
        if bucket.len() < 2 {
            continue;
        }
        let finished = visit_bucket_pairs(bucket, &mut pair_checks, |a, b| {
            if hash_nodes_may_congrue(&collected.hashes[a], &collected.hashes[b]) {
                coupled.insert(collected.hashes[a].symbol);
                coupled.insert(collected.hashes[b].symbol);
            }
            ControlFlow::Continue(())
        });
        if matches!(finished, ControlFlow::Continue(false)) {
            for &idx in bucket {
                coupled.insert(collected.hashes[idx].symbol);
            }
        }
    }

    for (&alg, sym_bucket) in &hash_buckets.sized_symbolic_len {
        if sym_bucket.len() >= 2 {
            let finished = visit_bucket_pairs(sym_bucket, &mut pair_checks, |a, b| {
                if hash_nodes_may_congrue(&collected.hashes[a], &collected.hashes[b]) {
                    coupled.insert(collected.hashes[a].symbol);
                    coupled.insert(collected.hashes[b].symbol);
                }
                ControlFlow::Continue(())
            });
            if matches!(finished, ControlFlow::Continue(false)) {
                for &idx in sym_bucket {
                    coupled.insert(collected.hashes[idx].symbol);
                }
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
            let finished = visit_cross_pairs(&compatible_sym, bucket, &mut pair_checks, |a, b| {
                if hash_nodes_may_congrue(&collected.hashes[a], &collected.hashes[b]) {
                    coupled.insert(collected.hashes[a].symbol);
                    coupled.insert(collected.hashes[b].symbol);
                }
                ControlFlow::Continue(())
            });
            if matches!(finished, ControlFlow::Continue(false)) {
                for &idx in compatible_sym.iter().chain(bucket.iter()) {
                    coupled.insert(collected.hashes[idx].symbol);
                }
            }
        }
    }

    coupled
}

/// Unions constraint groups in `parent` that reference potentially congruent `Keccak` or `Hash`
/// terms so group splitting cannot solve coupled uninterpreted hash symbols independently.
pub(super) fn link_congruent_hash_groups(
    constraints: &[SymBoolExpr],
    first_with_var: &HashMap<Symbol, usize>,
    parent: &mut [usize],
) {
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

    fn union_all<'a>(
        indices: impl IntoIterator<Item = &'a usize>,
        symbol_of: impl Fn(usize) -> Symbol,
        first_with_var: &HashMap<Symbol, usize>,
        parent: &mut [usize],
    ) {
        let mut iter =
            indices.into_iter().filter_map(|&idx| first_with_var.get(&symbol_of(idx)).copied());
        let Some(first) = iter.next() else {
            return;
        };
        for next in iter {
            union_roots(parent, first, next);
        }
    }

    let collected = CollectedHashes::from_constraints(constraints);
    let mut pair_checks = 0usize;

    let keccak_buckets = KeccakBuckets::new(&collected.keccaks);
    for bucket in keccak_buckets.by_const_len.values() {
        if bucket.len() < 2 {
            continue;
        }
        let finished = visit_bucket_pairs(bucket, &mut pair_checks, |a, b| {
            if may_have_equal_preimage(
                (&collected.keccaks[a].len, &collected.keccaks[a].bytes),
                (&collected.keccaks[b].len, &collected.keccaks[b].bytes),
            ) && let (Some(&ia), Some(&ib)) = (
                first_with_var.get(&collected.keccaks[a].symbol),
                first_with_var.get(&collected.keccaks[b].symbol),
            ) {
                union_roots(parent, ia, ib);
            }
            ControlFlow::Continue(())
        });
        if matches!(finished, ControlFlow::Continue(false)) {
            union_all(bucket, |idx| collected.keccaks[idx].symbol, first_with_var, parent);
        }
    }

    if !keccak_buckets.symbolic_len.is_empty() {
        if keccak_buckets.symbolic_len.len() >= 2 {
            let finished =
                visit_bucket_pairs(&keccak_buckets.symbolic_len, &mut pair_checks, |a, b| {
                    if may_have_equal_preimage(
                        (&collected.keccaks[a].len, &collected.keccaks[a].bytes),
                        (&collected.keccaks[b].len, &collected.keccaks[b].bytes),
                    ) && let (Some(&ia), Some(&ib)) = (
                        first_with_var.get(&collected.keccaks[a].symbol),
                        first_with_var.get(&collected.keccaks[b].symbol),
                    ) {
                        union_roots(parent, ia, ib);
                    }
                    ControlFlow::Continue(())
                });
            if matches!(finished, ControlFlow::Continue(false)) {
                union_all(
                    &keccak_buckets.symbolic_len,
                    |idx| collected.keccaks[idx].symbol,
                    first_with_var,
                    parent,
                );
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
            let finished = visit_cross_pairs(&compatible_sym, bucket, &mut pair_checks, |a, b| {
                if may_have_equal_preimage(
                    (&collected.keccaks[a].len, &collected.keccaks[a].bytes),
                    (&collected.keccaks[b].len, &collected.keccaks[b].bytes),
                ) && let (Some(&ia), Some(&ib)) = (
                    first_with_var.get(&collected.keccaks[a].symbol),
                    first_with_var.get(&collected.keccaks[b].symbol),
                ) {
                    union_roots(parent, ia, ib);
                }
                ControlFlow::Continue(())
            });
            if matches!(finished, ControlFlow::Continue(false)) {
                union_all(
                    compatible_sym.iter().chain(bucket.iter()),
                    |idx| collected.keccaks[idx].symbol,
                    first_with_var,
                    parent,
                );
            }
        }
    }

    let hash_buckets = HashBuckets::new(&collected.hashes);
    for bucket in
        hash_buckets.unsized_by_len.values().chain(hash_buckets.sized_by_const_len.values())
    {
        if bucket.len() < 2 {
            continue;
        }
        let finished = visit_bucket_pairs(bucket, &mut pair_checks, |a, b| {
            if hash_nodes_may_congrue(&collected.hashes[a], &collected.hashes[b])
                && let (Some(&ia), Some(&ib)) = (
                    first_with_var.get(&collected.hashes[a].symbol),
                    first_with_var.get(&collected.hashes[b].symbol),
                )
            {
                union_roots(parent, ia, ib);
            }
            ControlFlow::Continue(())
        });
        if matches!(finished, ControlFlow::Continue(false)) {
            union_all(bucket, |idx| collected.hashes[idx].symbol, first_with_var, parent);
        }
    }

    for (&alg, sym_bucket) in &hash_buckets.sized_symbolic_len {
        if sym_bucket.len() >= 2 {
            let finished = visit_bucket_pairs(sym_bucket, &mut pair_checks, |a, b| {
                if hash_nodes_may_congrue(&collected.hashes[a], &collected.hashes[b])
                    && let (Some(&ia), Some(&ib)) = (
                        first_with_var.get(&collected.hashes[a].symbol),
                        first_with_var.get(&collected.hashes[b].symbol),
                    )
                {
                    union_roots(parent, ia, ib);
                }
                ControlFlow::Continue(())
            });
            if matches!(finished, ControlFlow::Continue(false)) {
                union_all(sym_bucket, |idx| collected.hashes[idx].symbol, first_with_var, parent);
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
            let finished = visit_cross_pairs(&compatible_sym, bucket, &mut pair_checks, |a, b| {
                if hash_nodes_may_congrue(&collected.hashes[a], &collected.hashes[b])
                    && let (Some(&ia), Some(&ib)) = (
                        first_with_var.get(&collected.hashes[a].symbol),
                        first_with_var.get(&collected.hashes[b].symbol),
                    )
                {
                    union_roots(parent, ia, ib);
                }
                ControlFlow::Continue(())
            });
            if matches!(finished, ControlFlow::Continue(false)) {
                union_all(
                    compatible_sym.iter().chain(bucket.iter()),
                    |idx| collected.hashes[idx].symbol,
                    first_with_var,
                    parent,
                );
            }
        }
    }
}

/// Appends pairwise functional-congruence axioms for all `Keccak` and `Hash` nodes reachable from
/// `smt_constraints`.
pub(super) fn with_hash_congruence_axioms<'a>(
    cx: &mut SymCx,
    smt_constraints: &'a [SymBoolExpr],
) -> Cow<'a, [SymBoolExpr]> {
    let collected = CollectedHashes::from_constraints(smt_constraints);
    let has_recorded_concrete =
        !collected.keccaks.is_empty() && !cx.concrete_keccak_preimages().is_empty();
    let can_pair_keccaks = collected.keccaks.len() >= 2 || has_recorded_concrete;
    if !can_pair_keccaks && collected.hashes.len() < 2 {
        return Cow::Borrowed(smt_constraints);
    }

    // Partition recorded concrete hashes once by whether `smt_constraints` mentions the hash (or
    // its 160-bit address) before constructing any `preimage_equal` expressions.
    let referenced_concrete = if has_recorded_concrete {
        referenced_concrete_keccaks(cx, smt_constraints)
            .into_iter()
            .map(|(hash, preimage)| (hash, preimage.clone()))
            .collect::<Vec<_>>()
    } else {
        Vec::new()
    };

    let mut context = None::<ConstraintContext>;
    let mut abstractor = HashLeafAbstractor::default();
    let mut axioms = Vec::new();
    let mut seen_axioms = smt_constraints.iter().cloned().collect::<HashSet<_>>();
    let mut emitted_pairs = 0usize;
    let mut pair_checks = 0usize;

    let mut try_emit_keccak_pair = |a: usize, b: usize, cx: &mut SymCx| -> ControlFlow<()> {
        if emitted_pairs >= MAX_CONGRUENCE_PAIRS {
            return ControlFlow::Break(());
        }
        let left = &collected.keccaks[a];
        let right = &collected.keccaks[b];
        let Some(same) = preimage_equal(
            cx,
            (&left.len, &left.bytes),
            (&right.len, &right.bytes),
            &mut abstractor,
        ) else {
            return ControlFlow::Continue(());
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
        if emitted_pairs >= MAX_CONGRUENCE_PAIRS {
            ControlFlow::Break(())
        } else {
            ControlFlow::Continue(())
        }
    };

    let keccak_buckets = KeccakBuckets::new(&collected.keccaks);
    'keccak_pairs: {
        for bucket in keccak_buckets.by_const_len.values() {
            if bucket.len() < 2 {
                continue;
            }
            let status =
                visit_bucket_pairs(bucket, &mut pair_checks, |a, b| try_emit_keccak_pair(a, b, cx));
            if !matches!(status, ControlFlow::Continue(true)) {
                break 'keccak_pairs;
            }
        }
        if !keccak_buckets.symbolic_len.is_empty() {
            if keccak_buckets.symbolic_len.len() >= 2 {
                let status =
                    visit_bucket_pairs(&keccak_buckets.symbolic_len, &mut pair_checks, |a, b| {
                        try_emit_keccak_pair(a, b, cx)
                    });
                if !matches!(status, ControlFlow::Continue(true)) {
                    break 'keccak_pairs;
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
                let status =
                    visit_cross_pairs(&compatible_sym, bucket, &mut pair_checks, |a, b| {
                        try_emit_keccak_pair(a, b, cx)
                    });
                if !matches!(status, ControlFlow::Continue(true)) {
                    break 'keccak_pairs;
                }
            }
        }
    }

    if !referenced_concrete.is_empty() {
        'ref_concrete: for keccak in &collected.keccaks {
            for (hash, preimage) in &referenced_concrete {
                if emitted_pairs >= MAX_CONGRUENCE_PAIRS
                    || pair_checks >= MAX_CONGRUENCE_PAIR_CHECKS
                {
                    break 'ref_concrete;
                }
                pair_checks += 1;
                if !may_have_equal_concrete_preimage((&keccak.len, &keccak.bytes), preimage) {
                    continue;
                }
                let concrete_len = SymExpr::constant(cx, U256::from(preimage.len()));
                let Some(same) = preimage_equal(
                    cx,
                    (&keccak.len, &keccak.bytes),
                    (&concrete_len, preimage),
                    &mut abstractor,
                ) else {
                    continue;
                };
                let var = SymExpr::get_var(cx, keccak.symbol);
                let consequent = SymBoolExpr::eq_word_const(cx, &var, *hash);
                let ctx = context.get_or_insert_with(|| ConstraintContext::new(smt_constraints));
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
        for keccak in &collected.keccaks {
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

    let mut try_emit_hash_pair = |a: usize, b: usize, cx: &mut SymCx| -> ControlFlow<()> {
        if emitted_pairs >= MAX_CONGRUENCE_PAIRS {
            return ControlFlow::Break(());
        }
        let left = &collected.hashes[a];
        let right = &collected.hashes[b];
        let Some(same) = hash_preimage_equal(cx, left, right, &mut abstractor) else {
            return ControlFlow::Continue(());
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
        if emitted_pairs >= MAX_CONGRUENCE_PAIRS {
            ControlFlow::Break(())
        } else {
            ControlFlow::Continue(())
        }
    };

    let hash_buckets = HashBuckets::new(&collected.hashes);
    'hash_pairs: {
        for bucket in
            hash_buckets.unsized_by_len.values().chain(hash_buckets.sized_by_const_len.values())
        {
            if bucket.len() < 2 {
                continue;
            }
            let status =
                visit_bucket_pairs(bucket, &mut pair_checks, |a, b| try_emit_hash_pair(a, b, cx));
            if !matches!(status, ControlFlow::Continue(true)) {
                break 'hash_pairs;
            }
        }
        for (&alg, sym_bucket) in &hash_buckets.sized_symbolic_len {
            if sym_bucket.len() >= 2 {
                let status = visit_bucket_pairs(sym_bucket, &mut pair_checks, |a, b| {
                    try_emit_hash_pair(a, b, cx)
                });
                if !matches!(status, ControlFlow::Continue(true)) {
                    break 'hash_pairs;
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
                let status =
                    visit_cross_pairs(&compatible_sym, bucket, &mut pair_checks, |a, b| {
                        try_emit_hash_pair(a, b, cx)
                    });
                if !matches!(status, ControlFlow::Continue(true)) {
                    break 'hash_pairs;
                }
            }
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
    abstractor: &mut HashLeafAbstractor,
) -> Option<SymBoolExpr> {
    if !hash_nodes_may_congrue(left, right) {
        return None;
    }
    if is_sized_hash_algorithm(left.algorithm) {
        let (left_len, left_bytes) = left.bytes.split_first()?;
        let (right_len, right_bytes) = right.bytes.split_first()?;
        preimage_equal(cx, (left_len, left_bytes), (right_len, right_bytes), abstractor)
    } else {
        if left.bytes.len() < 2 {
            let mut conditions = Vec::new();
            return congruence_bytes_eq(cx, &left.bytes, &right.bytes, abstractor, &mut conditions)
                .then(|| SymBoolExpr::and(cx, conditions));
        }
        // Chunked precompiles (`blake2f`, `modexp`) store `[input_len, chunk, input_bytes...]`;
        // split off the two header words so the input slice starts on a 32-byte word boundary.
        let mut conditions = Vec::new();
        for idx in 0..2 {
            let eq = congruence_word_eq(cx, &left.bytes[idx], &right.bytes[idx], abstractor);
            match eq.as_const() {
                Some(false) => return None,
                Some(true) => {}
                None => conditions.push(eq),
            }
        }
        congruence_bytes_eq(cx, &left.bytes[2..], &right.bytes[2..], abstractor, &mut conditions)
            .then(|| SymBoolExpr::and(cx, conditions))
    }
}

fn preimage_equal(
    cx: &mut SymCx,
    (len_a, bytes_a): (&SymExpr, &[SymExpr]),
    (len_b, bytes_b): (&SymExpr, &[SymExpr]),
    abstractor: &mut HashLeafAbstractor,
) -> Option<SymBoolExpr> {
    if !may_have_equal_preimage((len_a, bytes_a), (len_b, bytes_b)) {
        return None;
    }

    if let Some(const_len) = len_a.as_const().or_else(|| len_b.as_const()) {
        let len = usize::try_from(const_len).ok()?;
        let mut conditions = Vec::new();
        if len_a.as_const().is_none() || len_b.as_const().is_none() {
            let eq = congruence_word_eq(cx, len_a, len_b, abstractor);
            match eq.as_const() {
                Some(false) => return None,
                Some(true) => {}
                None => conditions.push(eq),
            }
        }
        congruence_bytes_eq(cx, &bytes_a[..len], &bytes_b[..len], abstractor, &mut conditions)
            .then(|| SymBoolExpr::and(cx, conditions))
    } else {
        let max_common = bytes_a.len().min(bytes_b.len());
        let len_a_abs = abstractor.abstract_word(cx, len_a);
        let len_b_abs = abstractor.abstract_word(cx, len_b);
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
                let word_eq = congruence_word_eq(cx, &left_word, &right_word, abstractor);
                if word_eq.as_const() != Some(true) {
                    let mut tail_conditions = Vec::new();
                    for idx in index..end {
                        if bytes_a[idx] == bytes_b[idx] {
                            continue;
                        }
                        let eq = congruence_word_eq(cx, &bytes_a[idx], &bytes_b[idx], abstractor);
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
            let eq = congruence_word_eq(cx, &bytes_a[index], &bytes_b[index], abstractor);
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
    abstractor: &mut HashLeafAbstractor,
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
            congruence_word_eq(cx, &left_word, &right_word, abstractor)
        } else {
            let eq = congruence_word_eq(cx, &left[index], &right[index], abstractor);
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
    SymExpr::word_of_bytes(cx, bytes).or_else(|| word_from_extracted_bytes(bytes))
}

fn congruence_word_eq(
    cx: &mut SymCx,
    left: &SymExpr,
    right: &SymExpr,
    abstractor: &mut HashLeafAbstractor,
) -> SymBoolExpr {
    let left = abstractor.abstract_word(cx, left);
    let right = abstractor.abstract_word(cx, right);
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
            let same_preimage = context.normalize_bool(cx, same_preimage, true);
            match same_preimage.as_const() {
                Some(false) => None,
                Some(true) => Some(consequent),
                None => {
                    let negated = same_preimage.not(cx);
                    let axiom = SymBoolExpr::or(cx, vec![negated, consequent]);
                    (axiom.as_const() != Some(true)).then_some(axiom)
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn emits_nontautological_keccak_and_hash_congruence_axioms() {
        let mut cx = SymCx::new();
        let x = SymExpr::var(&mut cx, "x");
        let mask160 = SymExpr::constant(&mut cx, (U256::ONE << 160) - U256::ONE);
        let masked_x = SymExpr::binop(&mut cx, SymBinOp::And, x.clone(), mask160);

        let masked_bytes = masked_x.into_byte_exprs(&mut cx);
        let k_a = keccak_word(&mut cx, masked_bytes);
        let x_bytes = x.clone().into_byte_exprs(&mut cx);
        let k_b = keccak_word(&mut cx, x_bytes);
        assert_ne!(k_a, k_b);
        let sym_a = k_a.kind().get_var().expect("keccak symbol");
        let sym_b = k_b.kind().get_var().expect("keccak symbol");

        // Compare only low bytes so top-level `SymBoolExpr::eq` does not rewrite the hashes.
        let low_a = k_a.low_byte(&mut cx);
        let low_b = k_b.low_byte(&mut cx);
        let mismatch = SymBoolExpr::eq(&mut cx, low_a, low_b).not(&mut cx);

        let augmented = with_hash_congruence_axioms(&mut cx, std::slice::from_ref(&mismatch));
        assert_eq!(augmented.len(), 2);
        let mut vars = SymbolicVars::default();
        augmented[1].collect_vars(&mut vars);
        assert_ne!(augmented[1].as_const(), Some(true));
        assert!(vars.contains(&sym_a));
        assert!(vars.contains(&sym_b));
        drop(augmented);

        let var_a = SymExpr::get_var(&mut cx, sym_a);
        let var_b = SymExpr::get_var(&mut cx, sym_b);
        let var_eq = SymBoolExpr::eq(&mut cx, var_a, var_b);

        // When the context already bounds `x < 2^160`, `(x & mask160) == x` holds unconditionally,
        // so the axiom simplifies directly to `Var(sym_a) == Var(sym_b)`.
        let bound = SymBoolExpr::cmp_word_const(&mut cx, SymCmpOp::Ult, &x, U256::ONE << 160);
        let bounded_query = [bound, mismatch];
        let bounded = with_hash_congruence_axioms(&mut cx, &bounded_query);
        assert_eq!(bounded.last(), Some(&var_eq));
        drop(bounded);

        // Distinct precompile algorithms or lengths emit no spurious congruence axioms.
        let len32 = SymExpr::constant(&mut cx, U256::from(32));
        let sha_bytes = x.clone().into_byte_exprs(&mut cx);
        let sha = symbolic_hash_word_with_len(&mut cx, "sha256", sha_bytes, len32.clone());
        let rip_bytes = x.into_byte_exprs(&mut cx);
        let rip = symbolic_hash_word_with_len(&mut cx, "ripemd160", rip_bytes, len32);
        let sha_low = sha.low_byte(&mut cx);
        let rip_low = rip.low_byte(&mut cx);
        let diff_alg = SymBoolExpr::eq(&mut cx, sha_low, rip_low).not(&mut cx);
        let unchanged = with_hash_congruence_axioms(&mut cx, std::slice::from_ref(&diff_alg));
        assert_eq!(unchanged.len(), 1);
    }

    #[test]
    fn collects_nested_eip712_and_ecrecover_hashes_transitively() {
        let mut cx = SymCx::new();
        let owner = SymExpr::var(&mut cx, "owner");
        let domain = SymExpr::var(&mut cx, "domain");
        let v = SymExpr::var(&mut cx, "v");
        let r = SymExpr::var(&mut cx, "r");
        let s = SymExpr::var(&mut cx, "s");
        let mask160 = SymExpr::constant(&mut cx, (U256::ONE << 160) - U256::ONE);
        let owner_masked = SymExpr::binop(&mut cx, SymBinOp::And, owner.clone(), mask160);
        let v_masked = v.clone().low_byte(&mut cx);

        let owner_masked_bytes = owner_masked.into_byte_exprs(&mut cx);
        let struct_a = keccak_word(&mut cx, owner_masked_bytes);
        let owner_bytes = owner.into_byte_exprs(&mut cx);
        let struct_b = keccak_word(&mut cx, owner_bytes);

        let build_digest = |cx: &mut SymCx, domain: &SymExpr, struct_hash: &SymExpr| {
            let mut preimage =
                vec![SymExpr::constant(cx, U256::from(0x19)), SymExpr::constant(cx, U256::from(1))];
            preimage.extend(domain.clone().into_byte_exprs(cx));
            preimage.extend(struct_hash.clone().into_byte_exprs(cx));
            keccak_word(cx, preimage)
        };
        let digest_a = build_digest(&mut cx, &domain, &struct_a);
        let digest_b = build_digest(&mut cx, &domain, &struct_b);

        let build_ecrecover = |cx: &mut SymCx, digest: &SymExpr, v_word: &SymExpr| {
            let mut input = Vec::with_capacity(128);
            input.extend(digest.clone().into_byte_exprs(cx));
            input.extend(v_word.clone().into_byte_exprs(cx));
            input.extend(r.clone().into_byte_exprs(cx));
            input.extend(s.clone().into_byte_exprs(cx));
            let len = SymExpr::constant(cx, U256::from(128));
            symbolic_hash_word_with_len(cx, "ecrecover", input, len)
        };
        let ec_a = build_ecrecover(&mut cx, &digest_a, &v_masked);
        let ec_b = build_ecrecover(&mut cx, &digest_b, &v);

        let byte_a = ec_a.extracted_byte(&mut cx, 31);
        let byte_b = ec_b.extracted_byte(&mut cx, 31);
        let query = SymBoolExpr::eq(&mut cx, byte_a, byte_b).not(&mut cx);
        let augmented = with_hash_congruence_axioms(&mut cx, std::slice::from_ref(&query));
        // Query + inner struct Keccak axiom + outer EIP-712 Keccak axiom + ecrecover Hash axiom.
        assert_eq!(augmented.len(), 4);
    }

    #[test]
    fn couples_disjoint_hash_constraints_and_concrete_preimages() {
        let mut cx = SymCx::new();
        let x = SymExpr::var(&mut cx, "x");
        let y = SymExpr::var(&mut cx, "y");

        // Record concrete preimage for `[0; 32]`.
        let zero_bytes = vec![SymExpr::zero(&mut cx); 32];
        let concrete_zero_hash = keccak_word(&mut cx, zero_bytes);
        assert!(concrete_zero_hash.as_const().is_some());

        let x_bytes = x.into_byte_exprs(&mut cx);
        let k_x = keccak_word(&mut cx, x_bytes);
        let y_bytes = y.into_byte_exprs(&mut cx);
        let k_y = keccak_word(&mut cx, y_bytes);
        let sym_x = k_x.kind().get_var().expect("keccak x");
        let sym_y = k_y.kind().get_var().expect("keccak y");

        let k_x_low = k_x.low_byte(&mut cx);
        let c_x = SymBoolExpr::eq_word_const(&mut cx, &k_x_low, U256::ONE);
        let k_y_low = k_y.low_byte(&mut cx);
        let c_y = SymBoolExpr::eq_word_const(&mut cx, &k_y_low, U256::from(2));
        let constraints = [c_x, c_y];

        let coupled = coupled_hash_symbols(&cx, &constraints);
        assert!(coupled.contains(&sym_x));
        assert!(coupled.contains(&sym_y));

        let groups = super::super::independent_constraint_groups(&constraints);
        assert_eq!(groups.len(), 1);

        // Symbolic-length Keccak vs referenced concrete preimage emits a guarded congruence axiom.
        let sym_len = SymExpr::var(&mut cx, "len");
        let dyn_bytes = vec![SymExpr::zero(&mut cx); 40];
        let k_dyn = keccak_word_with_len(&mut cx, dyn_bytes, sym_len.clone());
        let dyn_sym = k_dyn.kind().get_var().expect("dynamic keccak");
        let xor_with_known = SymExpr::binop(&mut cx, SymBinOp::Xor, k_dyn, concrete_zero_hash);
        let dyn_query = [xor_with_known.nonzero_bool(&mut cx)];
        let dyn_augmented = with_hash_congruence_axioms(&mut cx, &dyn_query);
        assert!(dyn_augmented.len() >= 2);
        let mut vars = SymbolicVars::default();
        for expr in dyn_augmented.iter().skip(1) {
            expr.collect_vars(&mut vars);
        }
        assert!(vars.contains(&dyn_sym));
        assert!(vars.contains(&sym_len.kind().get_var().unwrap()));
    }

    #[test]
    fn buckets_and_caps_pairwise_axioms_and_skips_unreferenced_concrete_hashes() {
        let mut cx = SymCx::new();

        // Record an unreferenced concrete hash; symbolic Keccak queries that do not mention it
        // must neither couple to it nor emit spurious concrete-hash implications.
        let unreferenced_preimage = vec![SymExpr::constant(&mut cx, U256::from(0xaa)); 32];
        let unreferenced_hash = keccak_word(&mut cx, unreferenced_preimage.clone());
        assert!(unreferenced_hash.as_const().is_some());

        let x = SymExpr::var(&mut cx, "x");
        let x_bytes = x.into_byte_exprs(&mut cx);
        let k_x = keccak_word(&mut cx, x_bytes);
        let sym_x = k_x.kind().get_var().expect("keccak x");
        let k_x_low = k_x.low_byte(&mut cx);
        let single_query = [SymBoolExpr::eq_word_const(&mut cx, &k_x_low, U256::ONE)];
        assert!(!coupled_hash_symbols(&cx, &single_query).contains(&sym_x));
        assert_eq!(with_hash_congruence_axioms(&mut cx, &single_query).len(), 1);

        // An unreferenced symbolic Keccak node whose bytes syntactically match a recorded concrete
        // preimage still resolves directly to `Var(sym) == concrete_hash`.
        let raw_sym = cx.intern("keccak_syntactic_const");
        let len32 = SymExpr::constant(&mut cx, U256::from(32));
        let k_const =
            SymExpr::keccak_symbol(&mut cx, raw_sym, len32.clone(), unreferenced_preimage);
        let k_const_low = k_const.low_byte(&mut cx);
        let syntactic_query = [SymBoolExpr::eq_word_const(&mut cx, &k_const_low, U256::ONE)];
        assert!(coupled_hash_symbols(&cx, &syntactic_query).contains(&raw_sym));
        let syntactic_aug = with_hash_congruence_axioms(&mut cx, &syntactic_query);
        assert_eq!(syntactic_aug.len(), 2);
        drop(syntactic_aug);

        // Symbolic-length 32-byte word-chunk fast path reduces to pure word equality when path
        // constraints establish `len >= 32`.
        let sym_len = SymExpr::var(&mut cx, "sym_len");
        let w_a = SymExpr::var(&mut cx, "w_a");
        let mask160 = SymExpr::constant(&mut cx, (U256::ONE << 160) - U256::ONE);
        let w_a_masked = SymExpr::binop(&mut cx, SymBinOp::And, w_a.clone(), mask160);
        let bytes_a = w_a.clone().into_byte_exprs(&mut cx);
        let bytes_b = w_a_masked.into_byte_exprs(&mut cx);
        let dyn_a = keccak_word_with_len(&mut cx, bytes_a, sym_len.clone());
        let dyn_b = keccak_word_with_len(&mut cx, bytes_b, sym_len.clone());
        let dyn_sym_a = dyn_a.kind().get_var().expect("dyn_a");
        let dyn_sym_b = dyn_b.kind().get_var().expect("dyn_b");
        let dyn_low_a = dyn_a.low_byte(&mut cx);
        let dyn_low_b = dyn_b.low_byte(&mut cx);
        let dyn_diff = SymBoolExpr::eq(&mut cx, dyn_low_a, dyn_low_b).not(&mut cx);
        let len_is_32 = SymBoolExpr::eq(&mut cx, sym_len, len32);
        let w_a_fits = SymBoolExpr::cmp_word_const(&mut cx, SymCmpOp::Ult, &w_a, U256::ONE << 160);
        let var_dyn_a = SymExpr::get_var(&mut cx, dyn_sym_a);
        let var_dyn_b = SymExpr::get_var(&mut cx, dyn_sym_b);
        let expected_eq = SymBoolExpr::eq(&mut cx, var_dyn_a, var_dyn_b);
        let chunk_query = [len_is_32, w_a_fits, dyn_diff];
        let chunk_aug = with_hash_congruence_axioms(&mut cx, &chunk_query);
        assert_eq!(chunk_aug.last(), Some(&expected_eq));
        drop(chunk_aug);

        // 40 distinct same-length symbolic Keccaks form 40 * 39 / 2 = 780 pairs, which must be
        // capped cleanly at `MAX_CONGRUENCE_PAIRS` while distinct concrete lengths stay isolated.
        let mut terms = Vec::new();
        for idx in 0..40 {
            let v = SymExpr::var(&mut cx, &format!("cap_v_{idx}"));
            let v_bytes = v.into_byte_exprs(&mut cx);
            let k = keccak_word(&mut cx, v_bytes);
            let low = k.low_byte(&mut cx);
            terms.push(SymBoolExpr::eq_word_const(&mut cx, &low, U256::ONE));
        }
        let other_len_v = SymExpr::var(&mut cx, "other_len_v");
        let mut bytes64 = other_len_v.into_byte_exprs(&mut cx);
        bytes64.extend(vec![SymExpr::zero(&mut cx); 32]);
        let k64 = keccak_word(&mut cx, bytes64);
        let sym64 = k64.kind().get_var().expect("k64");
        let k64_low = k64.low_byte(&mut cx);
        terms.push(SymBoolExpr::eq_word_const(&mut cx, &k64_low, U256::ONE));

        assert!(!coupled_hash_symbols(&cx, &terms).contains(&sym64));
        let capped = with_hash_congruence_axioms(&mut cx, &terms);
        assert_eq!(capped.len(), terms.len() + MAX_CONGRUENCE_PAIRS);
    }
}
