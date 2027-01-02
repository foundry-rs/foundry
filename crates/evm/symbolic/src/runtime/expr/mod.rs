use super::*;

mod bool;
mod cx;
pub(super) mod hashcons;
#[path = "expr.rs"]
mod word;

pub(crate) use bool::*;
pub(crate) use cx::*;
pub(crate) use word::*;

struct NoopModel;

impl SymbolicModelLookup for NoopModel {
    fn value(&self, _name: Symbol) -> Option<U256> {
        None
    }
}

/// Results from one deterministic bottom-up expression fold.
///
/// Keys borrow the original DAG so the memo table does not add strong references to source nodes.
#[derive(Default)]
struct ExpressionFoldCache<'a> {
    words: HashMap<&'a SymExpr, SymExpr>,
    bools: HashMap<&'a SymBoolExpr, SymBoolExpr>,
}

/// Structural digests that identify expressions in stable symbol names.
///
/// Each distinct hash-consed node is digested once. Formatting a node with `Debug` instead
/// prints the DAG as a tree, which grows exponentially when subexpressions are shared, as in a
/// chain of hashes over the previous hash.
#[derive(Default)]
pub(crate) struct ExpressionDigests<'a> {
    words: HashMap<&'a SymExpr, B256>,
    bools: HashMap<&'a SymBoolExpr, B256>,
}

impl<'a> ExpressionDigests<'a> {
    /// Returns one digest that identifies a sequence of expressions.
    pub(crate) fn identity(exprs: impl IntoIterator<Item = &'a SymExpr>) -> B256 {
        let mut digests = Self::default();
        let mut hasher = Keccak256::new();
        for expr in exprs {
            hasher.update(digests.digest(DigestNode::Word(expr)));
        }
        hasher.finalize()
    }

    /// Digests a node in post-order with an explicit stack, because expressions can be deeper
    /// than the thread stack allows for recursion.
    fn digest(&mut self, root: DigestNode<'a>) -> B256 {
        let mut stack = vec![(root, false)];
        while let Some((node, children_done)) = stack.pop() {
            if self.get(node).is_some() {
                continue;
            }
            if !children_done {
                stack.push((node, true));
                stack.extend(node.children().into_iter().map(|child| (child, false)));
                continue;
            }
            let mut hasher = Keccak256::new();
            match node {
                DigestNode::Word(expr) => {
                    match expr.kind() {
                        SymExprKind::Const(value) => {
                            hasher.update([0]);
                            hasher.update(value.to_be_bytes::<32>());
                        }
                        SymExprKind::Var(symbol) => {
                            hasher.update([1]);
                            hasher.update(symbol.id().get().to_be_bytes());
                        }
                        SymExprKind::GasLeft(symbol) => {
                            hasher.update([2]);
                            hasher.update(symbol.id().get().to_be_bytes());
                        }
                        // A hash name is already a digest of its preimage.
                        SymExprKind::Keccak { name, .. } => {
                            hasher.update([3]);
                            hasher.update(name.id().get().to_be_bytes());
                        }
                        SymExprKind::Hash { name, algorithm, .. } => {
                            hasher.update([4]);
                            hasher.update(algorithm.as_bytes());
                            hasher.update(name.id().get().to_be_bytes());
                        }
                        SymExprKind::ArraySelect { array, is_byte, .. } => {
                            hasher.update([13, u8::from(*is_byte)]);
                            hasher.update(array.id().get().to_be_bytes());
                        }
                        SymExprKind::Not(_) => hasher.update([5]),
                        SymExprKind::BinOp(op, _, _) => hasher.update([6, *op as u8]),
                        SymExprKind::TernOp(op, _, _, _) => hasher.update([7, *op as u8]),
                        SymExprKind::Ite(_, _, _) => hasher.update([8]),
                    }
                }
                DigestNode::Bool(expr) => match expr.kind() {
                    SymBoolExprKind::Const(value) => hasher.update([9, u8::from(*value)]),
                    SymBoolExprKind::Not(_) => hasher.update([10]),
                    SymBoolExprKind::And(_) => hasher.update([11]),
                    SymBoolExprKind::Cmp(op, _, _) => hasher.update([12, *op as u8]),
                },
            }
            for child in node.children() {
                hasher.update(self.get(child).expect("children are digested first"));
            }
            let digest = hasher.finalize();
            match node {
                DigestNode::Word(expr) => self.words.insert(expr, digest),
                DigestNode::Bool(expr) => self.bools.insert(expr, digest),
            };
        }
        self.get(root).expect("root is digested")
    }

    fn get(&self, node: DigestNode<'a>) -> Option<B256> {
        match node {
            DigestNode::Word(expr) => self.words.get(expr).copied(),
            DigestNode::Bool(expr) => self.bools.get(expr).copied(),
        }
    }
}

#[derive(Clone, Copy)]
enum DigestNode<'a> {
    Word(&'a SymExpr),
    Bool(&'a SymBoolExpr),
}

impl<'a> DigestNode<'a> {
    /// Returns the operands that contribute to the digest. Hash preimages are left out, because
    /// the hash name already commits to them.
    fn children(self) -> Vec<Self> {
        match self {
            Self::Word(expr) => match expr.kind() {
                SymExprKind::Const(_)
                | SymExprKind::Var(_)
                | SymExprKind::GasLeft(_)
                | SymExprKind::Keccak { .. }
                | SymExprKind::Hash { .. } => vec![],
                SymExprKind::ArraySelect { index, .. } => vec![Self::Word(index)],
                SymExprKind::Not(value) => vec![Self::Word(value)],
                SymExprKind::BinOp(_, left, right) => vec![Self::Word(left), Self::Word(right)],
                SymExprKind::TernOp(_, first, second, third) => {
                    vec![Self::Word(first), Self::Word(second), Self::Word(third)]
                }
                SymExprKind::Ite(condition, then, otherwise) => {
                    vec![Self::Bool(condition), Self::Word(then), Self::Word(otherwise)]
                }
            },
            Self::Bool(expr) => match expr.kind() {
                SymBoolExprKind::Const(_) => vec![],
                SymBoolExprKind::Not(value) => vec![Self::Bool(value)],
                SymBoolExprKind::And(values) => values.iter().map(Self::Bool).collect(),
                SymBoolExprKind::Cmp(_, left, right) => vec![Self::Word(left), Self::Word(right)],
            },
        }
    }
}

/// Evaluates hash-consed expressions once per model.
///
/// Symbolic expressions form a DAG, so recursively evaluating both operands without caching can
/// revisit the same node exponentially many times. A caller that changes or removes an assignment
/// between evaluations must start over with a new evaluator. Adding assignments keeps the cache
/// valid as long as the evaluated expressions only read variables that were already assigned.
#[derive(Default)]
pub(crate) struct ModelEvaluator<'e> {
    words: HashMap<&'e SymExpr, U256>,
    bools: HashMap<&'e SymBoolExpr, bool>,
}

impl<'e> ModelEvaluator<'e> {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    pub(crate) fn eval_word<M: SymbolicModelLookup + ?Sized>(
        &mut self,
        model: &M,
        expr: &'e SymExpr,
    ) -> Result<U256, SymbolicError> {
        let kind = expr.kind();
        if let Some(var) = kind.get_eval_var() {
            if let Some(value) = model.value(var).or_else(|| self.words.get(expr).copied()) {
                return Ok(value);
            }
            // A SHA256 hash the model leaves free, such as one decided by its known preimage, takes
            // the value of its input.
            if let SymExprKind::Hash { algorithm: "sha256", bytes, .. } = kind
                && let Ok(len) = usize::try_from(self.eval_word(model, &bytes[0])?)
                && let Some(input) = bytes[1..].get(..len)
            {
                let input = input
                    .iter()
                    .map(|byte| Ok(self.eval_word(model, byte)?.byte(0)))
                    .collect::<Result<Vec<_>, SymbolicError>>()?;
                let value = sha256_word(&input);
                self.words.insert(expr, value);
                return Ok(value);
            }
            return Ok(U256::ZERO);
        }
        if let SymExprKind::Const(value) = kind {
            return Ok(*value);
        }
        if let Some(value) = self.words.get(expr) {
            return Ok(*value);
        }

        let value = ensure_sufficient_stack(|| self.eval_word_operands(model, kind))?;
        self.words.insert(expr, value);
        Ok(value)
    }

    fn eval_word_operands<M: SymbolicModelLookup + ?Sized>(
        &mut self,
        model: &M,
        kind: &'e SymExprKind,
    ) -> Result<U256, SymbolicError> {
        Ok(match kind {
            SymExprKind::Const(_)
            | SymExprKind::Var(_)
            | SymExprKind::GasLeft(_)
            | SymExprKind::Hash { .. } => unreachable!("symbolic eval leaf handled above"),
            SymExprKind::Keccak { len, bytes, .. } => {
                let len = usize::try_from(self.eval_word(model, len)?)
                    .ok()
                    .filter(|len| *len <= bytes.len())
                    .ok_or_else(|| {
                        SymbolicError::Solver(
                            "solver model uses an invalid keccak length".to_string(),
                        )
                    })?;
                let input = bytes[..len]
                    .iter()
                    .map(|byte| Ok(self.eval_word(model, byte)?.byte(0)))
                    .collect::<Result<Vec<_>, SymbolicError>>()?;
                keccak256(input).into()
            }
            SymExprKind::Not(value) => !self.eval_word(model, value)?,
            SymExprKind::ArraySelect { array, index, is_byte } => {
                let index = self.eval_word(model, index)?;
                let raw = model.array_value(*array, index).unwrap_or(U256::ZERO);
                if *is_byte { raw & U256::from(0xff) } else { raw }
            }
            SymExprKind::BinOp(op, left, right) => {
                op.eval(self.eval_word(model, left)?, self.eval_word(model, right)?)
            }
            SymExprKind::TernOp(op, left, right, modulus) => op.eval(
                self.eval_word(model, left)?,
                self.eval_word(model, right)?,
                self.eval_word(model, modulus)?,
            ),
            SymExprKind::Ite(condition, then_expr, else_expr) => {
                if self.eval_bool(model, condition)? {
                    self.eval_word(model, then_expr)?
                } else {
                    self.eval_word(model, else_expr)?
                }
            }
        })
    }

    pub(crate) fn eval_bool<M: SymbolicModelLookup + ?Sized>(
        &mut self,
        model: &M,
        expr: &'e SymBoolExpr,
    ) -> Result<bool, SymbolicError> {
        let kind = expr.kind();
        if let SymBoolExprKind::Const(value) = kind {
            return Ok(*value);
        }
        // `Not` and `Cmp` cheaply recombine child results, so memoizing them adds one-use entries
        // for ordinary path constraints. Conjunctions can share additional Boolean work.
        let cache_result = matches!(kind, SymBoolExprKind::And(_));
        if cache_result && let Some(value) = self.bools.get(expr) {
            return Ok(*value);
        }

        let value = ensure_sufficient_stack(|| self.eval_bool_operands(model, kind))?;
        if cache_result {
            self.bools.insert(expr, value);
        }
        Ok(value)
    }

    fn eval_bool_operands<M: SymbolicModelLookup + ?Sized>(
        &mut self,
        model: &M,
        kind: &'e SymBoolExprKind,
    ) -> Result<bool, SymbolicError> {
        Ok(match kind {
            SymBoolExprKind::Const(_) => unreachable!("symbolic eval leaf handled above"),
            SymBoolExprKind::Not(value) => !self.eval_bool(model, value)?,
            // The first false or failing conjunct decides the conjunction.
            SymBoolExprKind::And(values) => values
                .iter()
                .map(|value| self.eval_bool(model, value))
                .find(|value| !matches!(value, Ok(true)))
                .unwrap_or(Ok(true))?,
            SymBoolExprKind::Cmp(op, left, right) => {
                op.eval(self.eval_word(model, left)?, self.eval_word(model, right)?)
            }
        })
    }

    /// Evaluates `expr` when `model` assigns every variable and array that its evaluation can read.
    pub(crate) fn eval_word_if_complete<M: SymbolicModelLookup + ?Sized>(
        &mut self,
        model: &M,
        expr: &'e SymExpr,
    ) -> Result<Option<U256>, SymbolicError> {
        if let Some(value) = expr.as_const() {
            return Ok(Some(value));
        }
        let arrays_complete = if expr.contains_array_select() {
            let mut arrays = HashMap::default();
            expr.collect_arrays(&mut arrays);
            arrays.keys().copied().all(|array| model.contains_array(array))
        } else {
            true
        };
        if arrays_complete && expr.eval_vars().iter().all(|&var| model.contains_name(var)) {
            self.eval_word(model, expr).map(Some)
        } else {
            Ok(None)
        }
    }
}

pub(crate) fn eval_model_constraints<M: SymbolicModelLookup + ?Sized>(
    constraints: &[SymBoolExpr],
    model: &M,
) -> bool {
    let mut evaluator = ModelEvaluator::new();
    constraints.iter().all(|constraint| evaluator.eval_bool(model, constraint).unwrap_or(false))
}

/// Runs one step of a recursive walk over an expression, growing the native stack on demand.
pub(crate) fn ensure_sufficient_stack<R>(step: impl FnOnce() -> R) -> R {
    stacker::maybe_grow(EXPR_WALK_STACK_RED_ZONE, EXPR_WALK_STACK_GROWTH, step)
}
