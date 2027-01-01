//! Compositional symbolic execution (CSE) function summaries.
//!
//! Summarizes cleanly-summarizable callee functions once into an exact symbolic
//! transition relation over their bytecode, then instantiates that summary at
//! subsequent call sites with argument, environment, and pre-state storage
//! substitution.

use super::*;
use std::collections::BTreeSet;

/// Maximum number of feasible branches permitted in one cached function summary.
///
/// Functions that split into more branches fall back to inline symbolic execution so
/// summary construction stays bounded in time and memory.
const MAX_SUMMARY_BRANCHES: usize = 64;

/// Maximum wall-clock seconds spent extracting any single compositional function summary before
/// aborting extraction and falling back to inline execution.
const MAX_SUMMARY_EXTRACTION_SECS: u64 = 5;

/// Sentinel unsupported reason used to abort summary extraction immediately when an
/// unsummarizable operation is encountered.
pub(super) const SUMMARY_ABORTED_REASON: &str = "callee is not cleanly summarizable";

/// Cache key identifying a summarized callee entrypoint.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) struct SummaryKey {
    pub(crate) code_hash: B256,
    pub(crate) selector: [u8; 4],
    pub(crate) calldata_len: usize,
    pub(crate) is_static: bool,
}

/// Account target referenced by a summary's storage reads, writes, or logs.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(super) enum SummaryAccount {
    /// The callee's own effective execution or storage account (`to` for `CALL`,
    /// caller's `storage_address`/`address` for `DELEGATECALL`).
    Callee,
    /// A concrete external contract summarized bottom-up inside this summary.
    Concrete(Address),
}

impl SummaryAccount {
    fn from_extraction_account(account: Address, self_account: Address) -> Self {
        if account == self_account { Self::Callee } else { Self::Concrete(account) }
    }

    const fn resolve_storage(self, callee_storage: Address) -> Address {
        match self {
            Self::Callee => callee_storage,
            Self::Concrete(addr) => addr,
        }
    }
}

/// One pre-state storage or transient-storage read recorded on a summary branch.
#[derive(Clone, Debug)]
pub(super) enum SummaryPreRead {
    Storage { symbol: Symbol, account: SummaryAccount, key: SymExpr },
    Transient { symbol: Symbol, account: SummaryAccount, key: SymExpr },
}

impl SummaryPreRead {
    const fn symbol(&self) -> Symbol {
        match self {
            Self::Storage { symbol, .. } | Self::Transient { symbol, .. } => *symbol,
        }
    }
}

/// One ordered storage operation recorded on a summary branch for `vm.record()`
/// and storage hook callbacks.
#[derive(Clone, Debug)]
pub(super) enum SummaryStorageOp {
    Load { account: SummaryAccount, key: SymExpr, value: SymExpr },
    Store { account: SummaryAccount, key: SymExpr, value: SymExpr },
}

/// One log emitted on a summary branch.
#[derive(Clone, Debug)]
pub(super) struct SummaryLog {
    pub(super) emitter: SymExpr,
    pub(super) topics: Arc<[SymExpr]>,
    pub(super) data_len: SymExpr,
    pub(super) data: SymBytes,
}

/// Formal input and environment symbols bound during summary extraction.
#[derive(Clone, Debug)]
pub(super) struct SummaryFormalParams {
    pub(super) self_address: Symbol,
    pub(super) caller: Symbol,
    pub(super) origin: Symbol,
    pub(super) callvalue: Symbol,
    pub(super) selfbalance: Symbol,
    pub(super) arg_words: Vec<Symbol>,
    pub(super) arg_tail_bytes: Vec<Symbol>,
    pub(super) chain_id: Symbol,
    pub(super) coinbase: Symbol,
    pub(super) timestamp: Symbol,
    pub(super) number: Symbol,
    pub(super) difficulty: Symbol,
    pub(super) gaslimit: Symbol,
    pub(super) basefee: Symbol,
    pub(super) blob_basefee: Symbol,
    pub(super) slot_num: Symbol,
    pub(super) gas_price: Symbol,
}

impl SummaryFormalParams {
    fn new(cx: &mut SymCx, id: usize, calldata_len: usize) -> Self {
        let mut sym = |suffix: &str| cx.intern(&format!("__cse_s{id}_{suffix}"));
        let payload_len = calldata_len.saturating_sub(4);
        let word_count = payload_len / 32;
        let tail_len = payload_len % 32;
        let arg_words = (0..word_count).map(|idx| sym(&format!("arg_{idx}"))).collect();
        let arg_tail_bytes = (0..tail_len).map(|idx| sym(&format!("arg_tail_{idx}"))).collect();
        Self {
            self_address: sym("address"),
            caller: sym("caller"),
            origin: sym("origin"),
            callvalue: sym("callvalue"),
            selfbalance: sym("selfbalance"),
            arg_words,
            arg_tail_bytes,
            chain_id: sym("chain_id"),
            coinbase: sym("coinbase"),
            timestamp: sym("timestamp"),
            number: sym("number"),
            difficulty: sym("difficulty"),
            gaslimit: sym("gaslimit"),
            basefee: sym("basefee"),
            blob_basefee: sym("blob_basefee"),
            slot_num: sym("slot_num"),
            gas_price: sym("gas_price"),
        }
    }

    fn all_symbols(&self) -> HashSet<Symbol> {
        let mut set = HashSet::default();
        set.extend([
            self.self_address,
            self.caller,
            self.origin,
            self.callvalue,
            self.selfbalance,
            self.chain_id,
            self.coinbase,
            self.timestamp,
            self.number,
            self.difficulty,
            self.gaslimit,
            self.basefee,
            self.blob_basefee,
            self.slot_num,
            self.gas_price,
        ]);
        set.extend(self.arg_words.iter().copied());
        set.extend(self.arg_tail_bytes.iter().copied());
        set
    }
}

/// One feasible execution path of a summarized callee function.
#[derive(Clone, Debug)]
pub(super) struct SummaryBranch {
    pub(super) path_condition: Vec<SymBoolExpr>,
    pub(super) status: CallStatus,
    pub(super) return_data: SymReturnData,
    /// Pre-state storage and transient reads in chronological execution order.
    pub(super) pre_reads: Vec<SummaryPreRead>,
    /// Ordered storage writes committed when `status == CallStatus::Success`.
    pub(super) storage_writes: Vec<(SummaryAccount, SymExpr, SymExpr)>,
    /// Ordered transient storage writes committed when `status == CallStatus::Success`.
    pub(super) transient_writes: Vec<(SummaryAccount, SymExpr, SymExpr)>,
    /// Ordered `SLOAD` and `SSTORE` operations for `vm.record()` and storage hooks.
    pub(super) storage_ops: Vec<SummaryStorageOp>,
    /// Logs emitted on this branch.
    pub(super) logs: Vec<SummaryLog>,
    /// Whether `ORIGIN` was read along this branch.
    pub(super) reads_origin: bool,
}

/// Exact symbolic summary of one callee entrypoint over its bytecode.
#[derive(Clone, Debug)]
pub(super) struct FunctionSummary {
    pub(super) params: SummaryFormalParams,
    pub(super) branches: Vec<SummaryBranch>,
    pub(super) reads_selfbalance: bool,
    pub(super) emits_logs: bool,
    /// Concrete external contracts summarized bottom-up inside this summary, with the code hash
    /// observed when building the summary.
    pub(super) dependencies: Vec<(Address, B256)>,
    /// Concrete external accounts (other than `Callee`) whose storage or transient storage this
    /// summary reads or writes.
    pub(super) concrete_storage_accounts: Vec<Address>,
}

/// Active context while extracting a single compositional function summary.
#[derive(Debug)]
pub(crate) struct SummaryExtractionCtx {
    /// Synthetic transient-storage account address used for functional consistency of `TLOAD`.
    pub(crate) transient_account: Address,
    /// Formal `SELFBALANCE` symbol.
    pub(crate) selfbalance_symbol: Symbol,
    /// Whether `SELFBALANCE` executed during extraction.
    pub(crate) reads_selfbalance: bool,
    /// Whether `loop_bound` dropped an iteration during extraction.
    pub(crate) loop_truncated: bool,
    /// Reason extraction was aborted when an unsummarizable operation ran.
    pub(crate) aborted_reason: Option<&'static str>,
    /// External concrete contracts summarized bottom-up during extraction, with their code hashes.
    pub(crate) summarized_dependencies: HashMap<Address, B256>,
}

impl SummaryExtractionCtx {
    pub(crate) fn abort(&mut self, reason: &'static str) -> SymbolicError {
        self.aborted_reason.get_or_insert(reason);
        SymbolicError::Unsupported(SUMMARY_ABORTED_REASON)
    }
}

#[derive(Clone, Debug)]
enum SummaryCacheEntry {
    Summarized(Arc<FunctionSummary>),
    Unsummarizable,
}

/// Run-scoped cache and counters for compositional function summaries.
#[derive(Debug, Default)]
pub(crate) struct SummaryCache {
    entries: HashMap<SummaryKey, SummaryCacheEntry>,
    seen_keys: HashSet<SummaryKey>,
    in_progress: HashSet<SummaryKey>,
    next_id: usize,
    pub(crate) summaries_built: usize,
    pub(crate) summary_hits: usize,
}

impl SummaryCache {
    pub(crate) fn clear(&mut self) {
        self.entries.clear();
        self.seen_keys.clear();
        self.in_progress.clear();
        self.next_id = 0;
        self.summaries_built = 0;
        self.summary_hits = 0;
    }

    const fn alloc_id(&mut self) -> usize {
        let id = self.next_id;
        self.next_id = self.next_id.saturating_add(1);
        id
    }
}

/// Memoized DAG substitutor mapping formal summary symbols to call-site expressions.
struct SummarySubstitutor {
    env: HashMap<Symbol, SymExpr>,
    words: HashMap<SymExpr, SymExpr>,
    bools: HashMap<SymBoolExpr, SymBoolExpr>,
    bytes: HashMap<SymBytes, SymBytes>,
}

impl SummarySubstitutor {
    fn new() -> Self {
        Self {
            env: HashMap::default(),
            words: HashMap::default(),
            bools: HashMap::default(),
            bytes: HashMap::default(),
        }
    }

    fn insert(&mut self, symbol: Symbol, expr: SymExpr) {
        self.env.insert(symbol, expr);
        // Extending the environment can change substitutions for any expression that references
        // `symbol`, so clear the DAG memo tables before the next pass.
        self.words.clear();
        self.bools.clear();
        self.bytes.clear();
    }

    fn insert_initial(&mut self, symbol: Symbol, expr: SymExpr) {
        self.env.insert(symbol, expr);
    }

    fn subst_expr(&mut self, cx: &mut SymCx, expr: &SymExpr) -> SymExpr {
        if let Some(cached) = self.words.get(expr) {
            return cached.clone();
        }
        let result = stacker::maybe_grow(EXPR_WALK_STACK_RED_ZONE, EXPR_WALK_STACK_GROWTH, || {
            match expr.kind() {
                SymExprKind::Const(_) => expr.clone(),
                SymExprKind::Var(symbol) => {
                    self.env.get(symbol).cloned().unwrap_or_else(|| expr.clone())
                }
                SymExprKind::GasLeft(_) => expr.clone(),
                SymExprKind::ArraySelect { array, index, is_byte } => {
                    let index = self.subst_expr(cx, index);
                    if *is_byte {
                        SymExpr::array_select_byte(cx, *array, index)
                    } else {
                        SymExpr::array_select_word(cx, *array, index)
                    }
                }
                SymExprKind::Keccak { len, bytes, .. } => {
                    let new_len = self.subst_expr(cx, len);
                    let new_bytes =
                        bytes.iter().map(|byte| self.subst_expr(cx, byte)).collect::<Vec<_>>();
                    keccak_word_with_len(cx, new_bytes, new_len)
                }
                SymExprKind::Hash { algorithm, bytes, .. } => {
                    let new_bytes =
                        bytes.iter().map(|byte| self.subst_expr(cx, byte)).collect::<Vec<_>>();
                    if let Some((len, payload)) = new_bytes.split_first() {
                        symbolic_hash_word_with_len(cx, algorithm, payload.to_vec(), len.clone())
                    } else {
                        expr.clone()
                    }
                }
                SymExprKind::Not(value) => {
                    let value = self.subst_expr(cx, value);
                    SymExpr::not(cx, value)
                }
                SymExprKind::BinOp(op, left, right) => {
                    let left = self.subst_expr(cx, left);
                    let right = self.subst_expr(cx, right);
                    SymExpr::binop(cx, *op, left, right)
                }
                SymExprKind::TernOp(op, a, b, c) => {
                    let a = self.subst_expr(cx, a);
                    let b = self.subst_expr(cx, b);
                    let c = self.subst_expr(cx, c);
                    SymExpr::ternop(cx, *op, a, b, c)
                }
                SymExprKind::Ite(cond, then_expr, else_expr) => {
                    let cond = self.subst_bool(cx, cond);
                    let then_expr = self.subst_expr(cx, then_expr);
                    let else_expr = self.subst_expr(cx, else_expr);
                    SymExpr::ite(cx, cond, then_expr, else_expr)
                }
            }
        });
        self.words.insert(expr.clone(), result.clone());
        result
    }

    fn subst_bool(&mut self, cx: &mut SymCx, expr: &SymBoolExpr) -> SymBoolExpr {
        if let Some(cached) = self.bools.get(expr) {
            return cached.clone();
        }
        let result = stacker::maybe_grow(EXPR_WALK_STACK_RED_ZONE, EXPR_WALK_STACK_GROWTH, || {
            match expr.kind() {
                SymBoolExprKind::Const(_) => expr.clone(),
                SymBoolExprKind::Not(inner) => self.subst_bool(cx, inner).not(cx),
                SymBoolExprKind::And(values) => {
                    let values = values.iter().map(|v| self.subst_bool(cx, v)).collect();
                    SymBoolExpr::and(cx, values)
                }
                SymBoolExprKind::Cmp(op, left, right) => {
                    let left = self.subst_expr(cx, left);
                    let right = self.subst_expr(cx, right);
                    SymBoolExpr::cmp(cx, *op, left, right)
                }
            }
        });
        self.bools.insert(expr.clone(), result.clone());
        result
    }

    fn subst_bytes(&mut self, cx: &mut SymCx, bytes: &SymBytes) -> SymBytes {
        if let Some(cached) = self.bytes.get(bytes) {
            return cached.clone();
        }
        let result = stacker::maybe_grow(EXPR_WALK_STACK_RED_ZONE, EXPR_WALK_STACK_GROWTH, || {
            match bytes.kind() {
                SymBytesKind::Concrete(_) => bytes.clone(),
                SymBytesKind::Exprs(exprs) => {
                    let exprs = exprs.iter().map(|e| self.subst_expr(cx, e)).collect();
                    SymBytes::exprs(cx, exprs)
                }
                SymBytesKind::Word(word) => {
                    let word = self.subst_expr(cx, word);
                    SymBytes::word(cx, word)
                }
                SymBytesKind::Concat(parts) => {
                    let parts = parts.iter().map(|p| self.subst_bytes(cx, p)).collect::<Vec<_>>();
                    SymBytes::concat(cx, parts)
                }
                SymBytesKind::Slice { bytes: inner, offset, len } => {
                    let inner = self.subst_bytes(cx, inner);
                    let offset = self.subst_expr(cx, offset);
                    SymBytes::slice(cx, inner, offset, *len)
                }
                SymBytesKind::Sized { bytes: inner, size, max_size } => {
                    let inner = self.subst_bytes(cx, inner);
                    let size = self.subst_expr(cx, size);
                    SymBytes::sized(cx, inner, size, *max_size)
                }
                SymBytesKind::ByteArray { array, len, padded_len } => {
                    let len = self.subst_expr(cx, len);
                    let padded_len = self.subst_expr(cx, padded_len);
                    SymBytes::byte_array(cx, *array, len, padded_len)
                }
                SymBytesKind::WordArray { array, elem_len, elem_kind } => {
                    let elem_len = self.subst_expr(cx, elem_len);
                    SymBytes::word_array(cx, *array, elem_len, *elem_kind)
                }
                SymBytesKind::SymbolicSlice { bytes: inner, offset, len } => {
                    let inner = self.subst_bytes(cx, inner);
                    let offset = self.subst_expr(cx, offset);
                    let len = self.subst_expr(cx, len);
                    SymBytes::symbolic_slice(cx, inner, offset, len)
                }
                SymBytesKind::SymbolicConcat(parts) => {
                    let parts = parts.iter().map(|p| self.subst_bytes(cx, p)).collect::<Vec<_>>();
                    SymBytes::concat(cx, parts)
                }
                SymBytesKind::Zeroed { bytes: inner, offset, len } => {
                    let inner = self.subst_bytes(cx, inner);
                    let offset = self.subst_expr(cx, offset);
                    let len = self.subst_expr(cx, len);
                    SymBytes::zero_range_symbolic(cx, inner, offset, len)
                }
                SymBytesKind::MemorySlice { writes, offset, len } => {
                    let writes = writes
                        .iter()
                        .map(|write| SymbolicMemoryWrite {
                            offset: self.subst_expr(cx, &write.offset),
                            bytes: self.subst_bytes(cx, &write.bytes),
                            minimum_offset: write.minimum_offset,
                        })
                        .collect::<Vec<_>>()
                        .into();
                    let offset = self.subst_expr(cx, offset);
                    let len = self.subst_expr(cx, len);
                    SymBytes::memory_slice(cx, writes, offset, len)
                }
            }
        });
        self.bytes.insert(bytes.clone(), result.clone());
        result
    }

    fn subst_return_data(&mut self, cx: &mut SymCx, data: &SymReturnData) -> SymReturnData {
        SymReturnData {
            len_word: self.subst_expr(cx, &data.len_word),
            bytes: self.subst_bytes(cx, &data.bytes),
        }
    }
}

/// Memoized symbol soundness checker guaranteeing no gas, precompile hash, or unbound symbols
/// appear anywhere in a summary branch.
struct SummarySymbolChecker<'a> {
    allowed: &'a HashSet<Symbol>,
    seen_words: HashSet<SymExpr>,
    seen_bools: HashSet<SymBoolExpr>,
    seen_bytes: HashSet<SymBytes>,
}

impl<'a> SummarySymbolChecker<'a> {
    fn new(allowed: &'a HashSet<Symbol>) -> Self {
        Self {
            allowed,
            seen_words: HashSet::default(),
            seen_bools: HashSet::default(),
            seen_bytes: HashSet::default(),
        }
    }

    fn check_expr(&mut self, expr: &SymExpr) -> bool {
        if !self.seen_words.insert(expr.clone()) {
            return true;
        }
        stacker::maybe_grow(EXPR_WALK_STACK_RED_ZONE, EXPR_WALK_STACK_GROWTH, || {
            match expr.kind() {
                SymExprKind::Const(_) => true,
                SymExprKind::Var(sym) => self.allowed.contains(sym),
                SymExprKind::GasLeft(_)
                | SymExprKind::Hash { .. }
                | SymExprKind::ArraySelect { .. } => false,
                SymExprKind::Keccak { len, bytes, .. } => {
                    self.check_expr(len) && bytes.iter().all(|b| self.check_expr(b))
                }
                SymExprKind::Not(v) => self.check_expr(v),
                SymExprKind::BinOp(_, l, r) => self.check_expr(l) && self.check_expr(r),
                SymExprKind::TernOp(_, a, b, c) => {
                    self.check_expr(a) && self.check_expr(b) && self.check_expr(c)
                }
                SymExprKind::Ite(c, t, e) => {
                    self.check_bool(c) && self.check_expr(t) && self.check_expr(e)
                }
            }
        })
    }

    fn check_bool(&mut self, expr: &SymBoolExpr) -> bool {
        if !self.seen_bools.insert(expr.clone()) {
            return true;
        }
        stacker::maybe_grow(EXPR_WALK_STACK_RED_ZONE, EXPR_WALK_STACK_GROWTH, || {
            match expr.kind() {
                SymBoolExprKind::Const(_) => true,
                SymBoolExprKind::Not(inner) => self.check_bool(inner),
                SymBoolExprKind::And(values) => values.iter().all(|v| self.check_bool(v)),
                SymBoolExprKind::Cmp(_, l, r) => self.check_expr(l) && self.check_expr(r),
            }
        })
    }

    fn check_bytes(&mut self, bytes: &SymBytes) -> bool {
        if !self.seen_bytes.insert(bytes.clone()) {
            return true;
        }
        stacker::maybe_grow(EXPR_WALK_STACK_RED_ZONE, EXPR_WALK_STACK_GROWTH, || {
            match bytes.kind() {
                SymBytesKind::Concrete(_) => true,
                SymBytesKind::Exprs(exprs) => exprs.iter().all(|e| self.check_expr(e)),
                SymBytesKind::Word(w) => self.check_expr(w),
                SymBytesKind::Concat(parts) => parts.iter().all(|p| self.check_bytes(p)),
                SymBytesKind::Slice { bytes: inner, offset, .. } => {
                    self.check_bytes(inner) && self.check_expr(offset)
                }
                SymBytesKind::Sized { bytes: inner, size, .. } => {
                    self.check_bytes(inner) && self.check_expr(size)
                }
                SymBytesKind::ByteArray { .. } | SymBytesKind::WordArray { .. } => false,
                SymBytesKind::SymbolicSlice { bytes: inner, offset, len }
                | SymBytesKind::Zeroed { bytes: inner, offset, len } => {
                    self.check_bytes(inner) && self.check_expr(offset) && self.check_expr(len)
                }
                SymBytesKind::SymbolicConcat(parts) => parts.iter().all(|p| self.check_bytes(p)),
                SymBytesKind::MemorySlice { writes, offset, len } => {
                    writes.iter().all(|w| self.check_expr(&w.offset) && self.check_bytes(&w.bytes))
                        && self.check_expr(offset)
                        && self.check_expr(len)
                }
            }
        })
    }
}

/// Checks whether a boolean expression references any symbol in `pending`.
fn bool_mentions_any(expr: &SymBoolExpr, pending: &HashSet<Symbol>) -> bool {
    !pending.is_empty()
        && expr.visit_bool(|node| node.kind().get_var().is_some_and(|sym| pending.contains(&sym)))
}

/// Extracts a concrete 4-byte selector from `input`, if known on `state`.
fn concrete_selector(cx: &mut SymCx, state: &PathState, input: &SymBytes) -> Option<[u8; 4]> {
    if input.concrete_len().is_none_or(|len| len < 4) {
        return None;
    }
    let mut selector = [0u8; 4];
    for (idx, slot) in selector.iter_mut().enumerate() {
        let byte = input.byte(cx, idx);
        let value = byte.as_const().or_else(|| state.constrained_word(cx, &byte))?;
        *slot = u8::try_from(value).ok()?;
    }
    Some(selector)
}

/// Derives deterministic synthetic addresses isolated from all real contract accounts.
fn synthetic_summary_accounts(id: usize) -> (Address, Address) {
    let self_hash = keccak256(format!("foundry_cse_summary_self_{id}"));
    let transient_hash = keccak256(format!("foundry_cse_summary_transient_{id}"));
    (Address::from_slice(&self_hash[12..]), Address::from_slice(&transient_hash[12..]))
}

impl SymbolicExecutor {
    /// Attempts to resolve an external call using a cached or newly-built compositional function
    /// summary.
    ///
    /// Returns `Ok(Some(outcomes))` when a summary was applied, or `Ok(None)` when the call must
    /// fall back to normal inline symbolic execution.
    #[expect(clippy::too_many_arguments)]
    pub(super) fn try_apply_summary(
        &mut self,
        executor: &ExecutorView<'_>,
        caller_state: &PathState,
        child: &PathState,
        child_code: &SymCode,
        call_input: &SymBytes,
        in_size: &BoundedCopySize,
        kind: CallKind,
        code_address: Address,
        used_paths: usize,
    ) -> Result<Option<Vec<CallOutcome>>, SymbolicError> {
        if !self.config.cse || self.equivalence.is_some() {
            return Ok(None);
        }
        self.check_timeout()?;
        // Frontier branch-target searches need to observe internal comparison PCs directly.
        if caller_state.branch_target().is_some() && !caller_state.satisfies_branch_target() {
            return Ok(None);
        }
        let BoundedCopySize::Concrete(calldata_len) = *in_size else {
            return Ok(None);
        };
        if calldata_len < 4 || call_input.has_symbolic_len() {
            return Ok(None);
        }
        let Some(concrete_code) = child_code.bytes().as_concrete_slice() else {
            return Ok(None);
        };
        let Some(selector) = concrete_selector(&mut self.cx, caller_state, call_input) else {
            return Ok(None);
        };

        let code_hash = keccak256(concrete_code);
        let key = SummaryKey { code_hash, selector, calldata_len, is_static: child.is_static };

        let Some(summary) =
            self.get_or_build_summary(executor, key, child_code, &child.world, child.ffi_enabled)?
        else {
            return Ok(None);
        };

        if !self.summary_applicable_at_site(executor, child, &summary, kind, code_address)? {
            return Ok(None);
        }

        // Record bottom-up dependency when applying a nested summary inside another summary.
        if let Some(ctx) = &mut self.summary_extraction {
            ctx.summarized_dependencies.insert(code_address, code_hash);
            for &(dep_addr, dep_hash) in &summary.dependencies {
                ctx.summarized_dependencies.insert(dep_addr, dep_hash);
            }
        }

        let outcomes = self.instantiate_summary(
            executor, child, child_code, &summary, call_input, kind, used_paths,
        )?;
        self.summary_cache.summary_hits += 1;
        trace!(
            ?key,
            branches = summary.branches.len(),
            feasible_outcomes = outcomes.len(),
            hits = self.summary_cache.summary_hits,
            "applied compositional function summary"
        );
        Ok(Some(outcomes))
    }

    /// Checks whether `summary` can be soundly instantiated at `child`'s call site.
    fn summary_applicable_at_site(
        &mut self,
        executor: &ExecutorView<'_>,
        child: &PathState,
        summary: &FunctionSummary,
        kind: CallKind,
        code_address: Address,
    ) -> Result<bool, SymbolicError> {
        // Inside an outer summary extraction, a callee reading `SELFBALANCE` is only composable
        // when it shares the outer summary's own balance (`DELEGATECALL`/`CALLCODE`).
        if self.summary_extraction.is_some()
            && summary.reads_selfbalance
            && !matches!(kind, CallKind::DelegateCall | CallKind::CallCode)
        {
            return Ok(false);
        }
        // Summaries that emit logs fall back when `vm.expectEmit` is active so log-matching forks
        // run through `handle_log` directly.
        if summary.emits_logs && !child.expected_emits.is_empty() {
            return Ok(false);
        }
        // Fall back to inline execution whenever the callee or any transitive dependency has an
        // active `vm.mockCall`, `vm.mockFunction`, or `vm.expectCall` entry (including symbolic
        // targets that could alias them) so call mocks and expectations fire faithfully.
        if !child.call_mocks.is_empty()
            || !child.function_mocks.is_empty()
            || !child.expected_calls.is_empty()
        {
            let matches_any = |target: &SymExpr| {
                let concrete = target.as_const().map(word_to_address);
                let Some(concrete) = concrete else {
                    return true;
                };
                concrete == child.address
                    || concrete == code_address
                    || concrete == child.storage_address
                    || summary.dependencies.iter().any(|&(dep, _)| dep == concrete)
                    || summary.concrete_storage_accounts.contains(&concrete)
            };
            if child.call_mocks.iter().any(|mock| matches_any(&mock.callee))
                || child.function_mocks.iter().any(|mock| matches_any(mock.callee_expr()))
                || child.expected_calls.iter().any(|expected| matches_any(expected.callee_expr()))
            {
                return Ok(false);
            }
        }
        // Summaries with concrete external dependencies assumed `Callee != dep_addr`.
        if summary.concrete_storage_accounts.contains(&child.storage_address) {
            return Ok(false);
        }
        // Nested calls inside a summary would not observe an active prank queued on the path.
        if !summary.dependencies.is_empty() && child.pranks.has_active_pranks() {
            return Ok(false);
        }
        // Verify every bottom-up dependency still has the same runtime bytecode (e.g. not etched).
        for &(dep_addr, expected_hash) in &summary.dependencies {
            let mut world = child.world.clone();
            let dep_code = world.extcode(&mut self.cx, executor, dep_addr)?;
            let Some(bytes) = dep_code.bytes().as_concrete_slice() else {
                return Ok(false);
            };
            if keccak256(bytes) != expected_hash {
                return Ok(false);
            }
        }
        // Fall back for mapping storage hooks (which need exact 64-byte Keccak provenance chains)
        // and self-hooking storage callbacks (which may mutate the hooked account mid-call).
        if !child.storage_hook_active && child.summary_trace.is_none() {
            let touched_accounts = std::iter::once(child.storage_address)
                .chain(summary.concrete_storage_accounts.iter().copied());
            for account in touched_accounts {
                if child.mapping_storage_store_hooks.keys().any(|(hooked, _)| *hooked == account) {
                    return Ok(false);
                }
                if child
                    .storage_load_hooks
                    .get(&account)
                    .is_some_and(|hook| hook.callback_target == account)
                    || child
                        .storage_store_hooks
                        .get(&account)
                        .is_some_and(|hook| hook.callback_target == account)
                {
                    return Ok(false);
                }
            }
        }
        Ok(true)
    }

    /// Looks up `key` in the run-scoped summary cache or builds it once in isolation.
    fn get_or_build_summary(
        &mut self,
        executor: &ExecutorView<'_>,
        key: SummaryKey,
        code: &SymCode,
        caller_world: &SymbolicWorld,
        ffi_enabled: bool,
    ) -> Result<Option<Arc<FunctionSummary>>, SymbolicError> {
        if let Some(entry) = self.summary_cache.entries.get(&key) {
            return Ok(match entry {
                SummaryCacheEntry::Summarized(summary) => Some(Arc::clone(summary)),
                SummaryCacheEntry::Unsummarizable => None,
            });
        }
        // Extract lazily on the second top-level call to `key` so single-call callees (such as
        // early-revert entrypoints) execute inline with zero extraction overhead.
        if self.summary_extraction.is_none() && self.summary_cache.seen_keys.insert(key) {
            return Ok(None);
        }
        if !self.summary_cache.in_progress.insert(key) {
            // Recursion cycle: fall back to inline execution without poisoning the cache.
            return Ok(None);
        }

        let built = self.build_summary(executor, key, code, caller_world, ffi_enabled);
        self.summary_cache.in_progress.remove(&key);

        match built? {
            Some(summary) => {
                let summary = Arc::new(summary);
                self.summary_cache
                    .entries
                    .insert(key, SummaryCacheEntry::Summarized(Arc::clone(&summary)));
                self.summary_cache.summaries_built += 1;
                debug!(
                    ?key,
                    branches = summary.branches.len(),
                    summaries_built = self.summary_cache.summaries_built,
                    "built compositional function summary"
                );
                Ok(Some(summary))
            }
            None => {
                self.summary_cache.entries.insert(key, SummaryCacheEntry::Unsummarizable);
                trace!(?key, "callee not cleanly summarizable; falling back to inline execution");
                Ok(None)
            }
        }
    }

    /// Symbolically executes `code` once from fresh formal inputs and extracts a sound
    /// [`FunctionSummary`], or returns `Ok(None)` if any soundness guard triggers.
    fn build_summary(
        &mut self,
        executor: &ExecutorView<'_>,
        key: SummaryKey,
        code: &SymCode,
        caller_world: &SymbolicWorld,
        ffi_enabled: bool,
    ) -> Result<Option<FunctionSummary>, SymbolicError> {
        let id = self.summary_cache.alloc_id();
        let (self_account, transient_account) = synthetic_summary_accounts(id);
        let params = SummaryFormalParams::new(&mut self.cx, id, key.calldata_len);

        // Build formal calldata: concrete 4-byte selector + symbolic 32-byte words + optional tail.
        let mut parts = Vec::with_capacity(1 + params.arg_words.len() + 1);
        parts.push(SymBytes::concrete(&mut self.cx, key.selector.to_vec()));
        for &word_sym in &params.arg_words {
            let word = SymExpr::get_var(&mut self.cx, word_sym);
            parts.push(SymBytes::word(&mut self.cx, word));
        }
        if !params.arg_tail_bytes.is_empty() {
            let tail = params
                .arg_tail_bytes
                .iter()
                .map(|&sym| SymExpr::get_var(&mut self.cx, sym))
                .collect();
            parts.push(SymBytes::exprs(&mut self.cx, tail));
        }
        let calldata_bytes = SymBytes::concat(&mut self.cx, parts);
        let calldata = SymCalldata::from_bytes(&mut self.cx, calldata_bytes);

        let address_word = SymExpr::get_var(&mut self.cx, params.self_address);
        let caller_word = SymExpr::get_var(&mut self.cx, params.caller);
        let origin_word = SymExpr::get_var(&mut self.cx, params.origin);
        let callvalue = SymExpr::get_var(&mut self.cx, params.callvalue);
        let coinbase_word = SymExpr::get_var(&mut self.cx, params.coinbase);

        let mut frame = CallFrame::new(
            &mut self.cx,
            self_account,
            self_account,
            Address::ZERO,
            callvalue,
            key.is_static,
            calldata,
        );
        frame.address_word = address_word.clone();
        frame.caller_word = caller_word.clone();

        let mut root = PathState::empty(&mut self.cx, self_account, Address::ZERO, ffi_enabled);
        root.call_depth = 1;
        root.frame = frame;
        root.origin_word = origin_word.clone();
        root.gas_price = SymExpr::get_var(&mut self.cx, params.gas_price);
        root.block = SymbolicBlock {
            chain_id: SymExpr::get_var(&mut self.cx, params.chain_id),
            coinbase: Address::ZERO,
            coinbase_word: Some(coinbase_word.clone()),
            timestamp: SymExpr::get_var(&mut self.cx, params.timestamp),
            number: SymExpr::get_var(&mut self.cx, params.number),
            difficulty: SymExpr::get_var(&mut self.cx, params.difficulty),
            gaslimit: SymExpr::get_var(&mut self.cx, params.gaslimit),
            basefee: SymExpr::get_var(&mut self.cx, params.basefee),
            basefee_set: false,
            blob_basefee: SymExpr::get_var(&mut self.cx, params.blob_basefee),
            slot_num: SymExpr::get_var(&mut self.cx, params.slot_num),
            block_hashes: HashMap::default(),
            blob_hashes: Vec::new(),
            p256_changed: false,
        };
        root.world.set_storage_layout(SymbolicStorageLayout::Generic);
        caller_world.copy_code_cache_into(&mut root.world, self_account);
        root.world.insert_code(self_account, code.clone());
        root.summary_trace = Some(SummaryPathTrace::default());

        // Constrain address-width and byte-width formal symbols to their EVM domains so
        // impossible branches (such as `msg.sender >= 2^160`) are pruned during extraction.
        let addr_limit = U256::ONE << 160;
        for addr_expr in [&address_word, &caller_word, &origin_word, &coinbase_word] {
            root.constraints.push(SymBoolExpr::cmp_word_const(
                &mut self.cx,
                SymCmpOp::Ult,
                addr_expr,
                addr_limit,
            ));
        }
        for &byte_sym in &params.arg_tail_bytes {
            let byte_expr = SymExpr::get_var(&mut self.cx, byte_sym);
            root.constraints.push(SymBoolExpr::cmp_word_const(
                &mut self.cx,
                SymCmpOp::Ult,
                &byte_expr,
                U256::from(256),
            ));
        }
        let initial_constraints_len = root.constraints.len();

        // Save executor state so an aborted summary leaves no side effects behind.
        let saved_deferred = self.deferred_incomplete.take();
        let saved_dropped_paths = std::mem::take(&mut self.dropped_paths);
        let saved_cut_loops_len = self.cut_loops.len();
        let saved_deadline = self.deadline;
        let saved_nested_mode = self.nested_deferred_mode;
        let saved_retry_safe = self.stateless_retry_safe;
        let saved_extraction = self.summary_extraction.take();
        let saved_ite_split = self.cx.suspend_recording_concrete_ite_split();

        let extraction_deadline =
            if let Some(timeout) = self.config.timeout.filter(|&secs| secs > 0) {
                let cap = Instant::now()
                    + Duration::from_secs(u64::from(timeout).min(MAX_SUMMARY_EXTRACTION_SECS));
                Some(saved_deadline.map_or(cap, |outer| outer.min(cap)))
            } else {
                saved_deadline
            };
        self.set_deadline(extraction_deadline);
        self.nested_deferred_mode = DeferredPathMode::Drain;
        self.summary_extraction = Some(SummaryExtractionCtx {
            transient_account,
            selfbalance_symbol: params.selfbalance,
            reads_selfbalance: false,
            loop_truncated: false,
            aborted_reason: None,
            summarized_dependencies: HashMap::default(),
        });

        let summary_path_limit = (self.config.path_width() as usize).min(MAX_SUMMARY_BRANCHES);
        let used_paths =
            self.config.path_width().saturating_sub(summary_path_limit as u32) as usize;

        let exec_result =
            stacker::maybe_grow(CALL_FRAME_STACK_RED_ZONE, CALL_FRAME_STACK_GROWTH, || {
                let mut worklist = VecDeque::from([root]);
                let mut deferred_worklist = VecDeque::new();
                self.execute_call_path_batch(
                    executor,
                    code,
                    &mut worklist,
                    &mut deferred_worklist,
                    CallPathBudget::External(used_paths),
                )
            });

        let extraction_ctx = self.summary_extraction.take().expect("extraction ctx set");
        let extraction_deferred = self.deferred_incomplete;

        // Restore outer executor state unconditionally.
        self.summary_extraction = saved_extraction;
        self.deferred_incomplete = saved_deferred;
        self.dropped_paths = saved_dropped_paths;
        self.cut_loops.truncate(saved_cut_loops_len);
        self.set_deadline(saved_deadline);
        self.nested_deferred_mode = saved_nested_mode;
        self.stateless_retry_safe = saved_retry_safe;
        self.cx.restore_recording_concrete_ite_split(saved_ite_split);

        let outcomes = match exec_result {
            Ok(outcomes) => outcomes,
            Err(SymbolicError::Timeout(secs)) if self.check_timeout().is_err() => {
                return Err(SymbolicError::Timeout(secs));
            }
            Err(err) => {
                trace!(?key, %err, "summary extraction stopped; falling back");
                return Ok(None);
            }
        };

        // Soundness guard: reject incomplete, aborted, loop-truncated, or empty explorations.
        if extraction_ctx.aborted_reason.is_some()
            || extraction_ctx.loop_truncated
            || extraction_deferred.is_some()
            || outcomes.is_empty()
            || outcomes.len() > MAX_SUMMARY_BRANCHES
        {
            return Ok(None);
        }

        let formal_symbols = params.all_symbols();
        let mut branches = Vec::with_capacity(outcomes.len());
        let mut emits_logs = false;
        let mut concrete_accounts = BTreeSet::new();

        for outcome in outcomes {
            if !matches!(
                outcome.status,
                CallStatus::Success | CallStatus::Revert | CallStatus::ExceptionalHalt
            ) {
                return Ok(None);
            }
            if outcome.state.assertion_failed
                || outcome.state.state_snapshot_failure
                || outcome.state.world.has_summary_disallowed_mutations()
            {
                return Ok(None);
            }

            let Some(trace) = outcome.state.summary_trace else {
                return Ok(None);
            };
            let path_condition = outcome
                .state
                .constraints
                .get(initial_constraints_len..)
                .unwrap_or_default()
                .to_vec();

            let mut pre_reads = Vec::with_capacity(trace.pre_reads.len());
            let mut allowed_symbols = formal_symbols.clone();
            for raw in trace.pre_reads {
                let (symbol, account, key, is_transient) = match raw {
                    SummaryPreReadRaw::Storage { symbol, account, key } => {
                        (symbol, account, key, false)
                    }
                    SummaryPreReadRaw::Transient { symbol, account, key } => {
                        (symbol, account, key, true)
                    }
                };
                let summary_account =
                    SummaryAccount::from_extraction_account(account, self_account);
                if let SummaryAccount::Concrete(addr) = summary_account {
                    concrete_accounts.insert(addr);
                }
                // Verify each read's key only references already-bound symbols (DAG order).
                let mut key_checker = SummarySymbolChecker::new(&allowed_symbols);
                if !key_checker.check_expr(&key) {
                    return Ok(None);
                }
                allowed_symbols.insert(symbol);
                pre_reads.push(if is_transient {
                    SummaryPreRead::Transient { symbol, account: summary_account, key }
                } else {
                    SummaryPreRead::Storage { symbol, account: summary_account, key }
                });
            }

            let mut storage_writes = Vec::new();
            let mut transient_writes = Vec::new();
            if outcome.status == CallStatus::Success {
                for write in outcome.state.world.storage_writes() {
                    if write.guard().is_some() {
                        return Ok(None);
                    }
                    let summary_account =
                        SummaryAccount::from_extraction_account(write.address(), self_account);
                    if let SummaryAccount::Concrete(addr) = summary_account {
                        concrete_accounts.insert(addr);
                    }
                    storage_writes.push((
                        summary_account,
                        write.key().clone(),
                        write.value().clone(),
                    ));
                }
                for write in outcome.state.world.transient_writes() {
                    if write.guard().is_some() {
                        return Ok(None);
                    }
                    let summary_account =
                        SummaryAccount::from_extraction_account(write.address(), self_account);
                    if let SummaryAccount::Concrete(addr) = summary_account {
                        concrete_accounts.insert(addr);
                    }
                    transient_writes.push((
                        summary_account,
                        write.key().clone(),
                        write.value().clone(),
                    ));
                }
            }

            let storage_ops = trace
                .storage_ops
                .into_iter()
                .map(|op| match op {
                    SummaryRawStorageOp::Load { account, key, value } => {
                        let summary_account =
                            SummaryAccount::from_extraction_account(account, self_account);
                        if let SummaryAccount::Concrete(addr) = summary_account {
                            concrete_accounts.insert(addr);
                        }
                        SummaryStorageOp::Load { account: summary_account, key, value }
                    }
                    SummaryRawStorageOp::Store { account, key, value } => {
                        let summary_account =
                            SummaryAccount::from_extraction_account(account, self_account);
                        if let SummaryAccount::Concrete(addr) = summary_account {
                            concrete_accounts.insert(addr);
                        }
                        SummaryStorageOp::Store { account: summary_account, key, value }
                    }
                })
                .collect::<Vec<_>>();

            let logs = if outcome.status == CallStatus::Success {
                trace
                    .logs
                    .into_iter()
                    .map(|log| {
                        let (topics, data_len, data, emitter) = log.into_parts();
                        SummaryLog { emitter, topics, data_len, data }
                    })
                    .collect::<Vec<_>>()
            } else {
                Vec::new()
            };
            emits_logs |= !logs.is_empty();

            let branch = SummaryBranch {
                path_condition,
                status: outcome.status,
                return_data: outcome.state.frame.return_data,
                pre_reads,
                storage_writes,
                transient_writes,
                storage_ops,
                logs,
                reads_origin: outcome.state.reads_origin,
            };

            // Final soundness check: every symbol in every expression must be bound by `params` or
            // `pre_reads`, and no `GasLeft` or `Hash` terms may escape into the summary.
            if !verify_branch_symbols(&branch, &allowed_symbols) {
                return Ok(None);
            }

            branches.push(branch);
        }

        let mut dependencies =
            extraction_ctx.summarized_dependencies.into_iter().collect::<Vec<_>>();
        dependencies.sort_by_key(|(addr, _)| *addr);
        let concrete_storage_accounts = concrete_accounts.into_iter().collect();

        Ok(Some(FunctionSummary {
            params,
            branches,
            reads_selfbalance: extraction_ctx.reads_selfbalance,
            emits_logs,
            dependencies,
            concrete_storage_accounts,
        }))
    }

    /// Instantiates every feasible branch of `summary` at `child`'s call site.
    #[expect(clippy::too_many_arguments)]
    fn instantiate_summary(
        &mut self,
        executor: &ExecutorView<'_>,
        child: &PathState,
        code: &SymCode,
        summary: &FunctionSummary,
        call_input: &SymBytes,
        kind: CallKind,
        used_paths: usize,
    ) -> Result<Vec<CallOutcome>, SymbolicError> {
        let path_limit = self.config.path_width() as usize;
        let mut outcomes = Vec::new();

        // Precompute call-site expressions for the summary's formal inputs once.
        let coinbase_expr =
            child.block.coinbase_word.clone().unwrap_or_else(|| {
                SymExpr::constant(&mut self.cx, address_word(child.block.coinbase))
            });
        let arg_words = (0..summary.params.arg_words.len())
            .map(|idx| call_input.word_at(&mut self.cx, 4 + idx * 32))
            .collect::<Vec<_>>();
        let tail_offset = 4 + summary.params.arg_words.len() * 32;
        let arg_tail_bytes = (0..summary.params.arg_tail_bytes.len())
            .map(|idx| call_input.byte(&mut self.cx, tail_offset + idx))
            .collect::<Vec<_>>();

        let selfbalance_expr = if summary.reads_selfbalance {
            if let Some(ctx) = &mut self.summary_extraction {
                debug_assert!(matches!(kind, CallKind::DelegateCall | CallKind::CallCode));
                ctx.reads_selfbalance = true;
                Some(SymExpr::get_var(&mut self.cx, ctx.selfbalance_symbol))
            } else {
                let mut probe = child.clone();
                Some(probe.balance(&mut self.cx, executor, child.address)?)
            }
        } else {
            None
        };

        for branch in &summary.branches {
            self.check_timeout()?;
            let mut branch_child = child.clone();
            let base_constraint_count = branch_child.constraints.len();

            let mut subst = SummarySubstitutor::new();
            subst.insert_initial(summary.params.self_address, child.address_word.clone());
            subst.insert_initial(summary.params.caller, child.caller_word.clone());
            subst.insert_initial(summary.params.origin, child.origin().clone());
            subst.insert_initial(summary.params.callvalue, child.callvalue.clone());
            subst.insert_initial(summary.params.chain_id, child.block.chain_id.clone());
            subst.insert_initial(summary.params.coinbase, coinbase_expr.clone());
            subst.insert_initial(summary.params.timestamp, child.block.timestamp.clone());
            subst.insert_initial(summary.params.number, child.block.number.clone());
            subst.insert_initial(summary.params.difficulty, child.block.difficulty.clone());
            subst.insert_initial(summary.params.gaslimit, child.block.gaslimit.clone());
            subst.insert_initial(summary.params.basefee, child.block.basefee.clone());
            subst.insert_initial(summary.params.blob_basefee, child.block.blob_basefee.clone());
            subst.insert_initial(summary.params.slot_num, child.block.slot_num.clone());
            subst.insert_initial(summary.params.gas_price, child.gas_price.clone());
            if let Some(selfbalance) = &selfbalance_expr {
                subst.insert_initial(summary.params.selfbalance, selfbalance.clone());
            }
            for (&sym, expr) in summary.params.arg_words.iter().zip(&arg_words) {
                subst.insert_initial(sym, expr.clone());
            }
            for (&sym, expr) in summary.params.arg_tail_bytes.iter().zip(&arg_tail_bytes) {
                subst.insert_initial(sym, expr.clone());
            }

            let mut pending_reads: HashSet<Symbol> =
                branch.pre_reads.iter().map(SummaryPreRead::symbol).collect();
            let mut remaining_constraints: Vec<&SymBoolExpr> =
                branch.path_condition.iter().collect();

            // Interleave ready constraints with pre-state storage/transient reads so known slot
            // equalities are visible to `constrained_word` and infeasible branches prune early.
            if !self.flush_ready_summary_constraints(
                &mut branch_child,
                &mut subst,
                &pending_reads,
                &mut remaining_constraints,
            ) {
                continue;
            }

            let mut pruned = false;
            for pre_read in &branch.pre_reads {
                let (sym, actual_val) = match pre_read {
                    SummaryPreRead::Storage { symbol, account, key } => {
                        let actual_account = account.resolve_storage(branch_child.storage_address);
                        let actual_key = subst.subst_expr(&mut self.cx, key);
                        let actual_val = if branch_child.summary_trace.is_some() {
                            let (val, used_sym) = branch_child.world.summary_sload(
                                &mut self.cx,
                                actual_account,
                                actual_key.clone(),
                            );
                            if let Some(used_sym) = used_sym
                                && let Some(trace) = &mut branch_child.summary_trace
                            {
                                trace.record_storage_read(used_sym, actual_account, actual_key);
                            }
                            val
                        } else {
                            self.resolve_folded_slot(
                                executor,
                                &branch_child,
                                code,
                                Some(actual_account),
                                &actual_key,
                            );
                            let concrete_key =
                                branch_child.constrained_word(&mut self.cx, &actual_key);
                            let val = branch_child.world.sload(
                                &mut self.cx,
                                executor,
                                actual_account,
                                actual_key,
                                concrete_key,
                            )?;
                            branch_child.link_slot_symbols();
                            val
                        };
                        (*symbol, actual_val)
                    }
                    SummaryPreRead::Transient { symbol, account, key } => {
                        let actual_account = account.resolve_storage(branch_child.storage_address);
                        let actual_key = subst.subst_expr(&mut self.cx, key);
                        let actual_val = if branch_child.summary_trace.is_some() {
                            let outer_transient = self
                                .summary_extraction
                                .as_ref()
                                .expect("summary_trace implies summary_extraction")
                                .transient_account;
                            let (val, used_sym) = branch_child.world.summary_tload(
                                &mut self.cx,
                                actual_account,
                                outer_transient,
                                actual_key.clone(),
                            );
                            if let Some(used_sym) = used_sym
                                && let Some(trace) = &mut branch_child.summary_trace
                            {
                                trace.record_transient_read(used_sym, actual_account, actual_key);
                            }
                            val
                        } else {
                            branch_child.world.tload(&mut self.cx, actual_account, actual_key)
                        };
                        (*symbol, actual_val)
                    }
                };

                subst.insert(sym, actual_val);
                pending_reads.remove(&sym);
                if !self.flush_ready_summary_constraints(
                    &mut branch_child,
                    &mut subst,
                    &pending_reads,
                    &mut remaining_constraints,
                ) {
                    pruned = true;
                    break;
                }
            }
            if pruned {
                continue;
            }
            debug_assert!(remaining_constraints.is_empty());

            // Check SMT feasibility when this branch added any new symbolic constraints.
            if branch_child.constraints.len() > base_constraint_count {
                let feasible = if self.summary_extraction.is_some() {
                    self.is_sat_with_state(&branch_child, &branch_child.constraints)?
                } else {
                    self.branch_is_sat_or_defer(&branch_child, &branch_child.constraints)?
                };
                if !feasible {
                    continue;
                }
            }

            branch_child.reads_origin |= branch.reads_origin;
            if branch.reads_origin && self.summary_extraction.is_none() {
                self.observe_sender(branch_child.origin());
            }
            let substituted_return_data =
                subst.subst_return_data(&mut self.cx, &branch.return_data);
            branch_child.frame.return_data = substituted_return_data;

            // Record storage accesses for `vm.record()` / `vm.accesses()`.
            if branch_child.access_record.is_some() {
                for op in &branch.storage_ops {
                    match op {
                        SummaryStorageOp::Load { account, key, .. } => {
                            let actual_account =
                                account.resolve_storage(branch_child.storage_address);
                            let actual_key = subst.subst_expr(&mut self.cx, key);
                            branch_child.record_sload(actual_account, actual_key);
                        }
                        SummaryStorageOp::Store { account, key, .. } => {
                            let actual_account =
                                account.resolve_storage(branch_child.storage_address);
                            let actual_key = subst.subst_expr(&mut self.cx, key);
                            branch_child.record_sstore(actual_account, actual_key);
                        }
                    }
                }
            }

            let has_hooks = !branch_child.storage_hook_active
                && branch_child.summary_trace.is_none()
                && branch.storage_ops.iter().any(|op| match op {
                    SummaryStorageOp::Load { account, .. } => branch_child
                        .storage_load_hooks
                        .contains_key(&account.resolve_storage(branch_child.storage_address)),
                    SummaryStorageOp::Store { account, .. } => branch_child
                        .storage_store_hooks
                        .contains_key(&account.resolve_storage(branch_child.storage_address)),
                });

            let branch_outcomes = if has_hooks {
                self.apply_summary_branch_with_hooks(
                    executor,
                    branch_child,
                    branch,
                    &mut subst,
                    used_paths.saturating_add(outcomes.len()),
                )?
            } else {
                if branch.status == CallStatus::Success {
                    self.apply_summary_success_effects(&mut branch_child, branch, &mut subst);
                }
                vec![CallOutcome { status: branch.status, state: branch_child }]
            };

            for outcome in branch_outcomes {
                if used_paths.saturating_add(outcomes.len()) >= path_limit {
                    return Err(SymbolicError::PathLimit(path_limit));
                }
                outcomes.push(outcome);
            }
        }

        Ok(outcomes)
    }

    /// Substitutes and checks all constraints in `remaining` that do not reference any symbol in
    /// `pending_reads`. Returns `false` if any constraint is syntactically or contextually false.
    fn flush_ready_summary_constraints(
        &mut self,
        state: &mut PathState,
        subst: &mut SummarySubstitutor,
        pending_reads: &HashSet<Symbol>,
        remaining: &mut Vec<&SymBoolExpr>,
    ) -> bool {
        let mut idx = 0;
        while idx < remaining.len() {
            if bool_mentions_any(remaining[idx], pending_reads) {
                idx += 1;
                continue;
            }
            let constraint = remaining.remove(idx);
            let substituted = subst.subst_bool(&mut self.cx, constraint);
            match substituted
                .as_const()
                .or_else(|| state.constrained_bool(&mut self.cx, &substituted))
            {
                Some(false) => return false,
                Some(true) => {}
                None => {
                    if !state.constraints.contains(&substituted) {
                        state.constraints.push(substituted);
                    }
                }
            }
        }
        true
    }

    /// Applies a successful summary branch's storage writes, transient writes, storage ops trace,
    /// and logs when no storage hooks are registered on touched accounts.
    fn apply_summary_success_effects(
        &mut self,
        state: &mut PathState,
        branch: &SummaryBranch,
        subst: &mut SummarySubstitutor,
    ) {
        for (account, key, value) in &branch.storage_writes {
            let actual_account = account.resolve_storage(state.storage_address);
            let actual_key = subst.subst_expr(&mut self.cx, key);
            let actual_value = subst.subst_expr(&mut self.cx, value);
            state.world.sstore(actual_account, actual_key, actual_value);
        }
        for (account, key, value) in &branch.transient_writes {
            let actual_account = account.resolve_storage(state.storage_address);
            let actual_key = subst.subst_expr(&mut self.cx, key);
            let actual_value = subst.subst_expr(&mut self.cx, value);
            state.world.tstore(actual_account, actual_key, actual_value);
        }
        let storage_address = state.storage_address;
        if let Some(trace) = &mut state.summary_trace {
            for op in &branch.storage_ops {
                let raw = match op {
                    SummaryStorageOp::Load { account, key, value } => SummaryRawStorageOp::Load {
                        account: account.resolve_storage(storage_address),
                        key: subst.subst_expr(&mut self.cx, key),
                        value: subst.subst_expr(&mut self.cx, value),
                    },
                    SummaryStorageOp::Store { account, key, value } => SummaryRawStorageOp::Store {
                        account: account.resolve_storage(storage_address),
                        key: subst.subst_expr(&mut self.cx, key),
                        value: subst.subst_expr(&mut self.cx, value),
                    },
                };
                trace.storage_ops.push(raw);
            }
        }
        for log in &branch.logs {
            let emitter = subst.subst_expr(&mut self.cx, &log.emitter);
            let topics = log.topics.iter().map(|t| subst.subst_expr(&mut self.cx, t)).collect();
            let data_len = subst.subst_expr(&mut self.cx, &log.data_len);
            let data = subst.subst_bytes(&mut self.cx, &log.data);
            let sym_log = SymbolicLog::new(topics, data_len, data, emitter);
            if let Some(trace) = &mut state.summary_trace {
                trace.logs.push(sym_log);
            } else {
                state.record_log(sym_log);
            }
        }
    }

    /// Replays a summary branch's storage operations in order while firing registered storage load
    /// and store hooks, rolling back to a revert outcome if any hook reverts.
    fn apply_summary_branch_with_hooks(
        &mut self,
        executor: &ExecutorView<'_>,
        branch_child: PathState,
        branch: &SummaryBranch,
        subst: &mut SummarySubstitutor,
        used_paths: usize,
    ) -> Result<Vec<CallOutcome>, SymbolicError> {
        let mut active = VecDeque::from([branch_child]);
        let mut reverted = Vec::new();

        for op in &branch.storage_ops {
            let mut next_active = VecDeque::new();
            while let Some(mut state) = active.pop_front() {
                match op {
                    SummaryStorageOp::Load { account, key, value } => {
                        let actual_account = account.resolve_storage(state.storage_address);
                        if let Some(hook) = state.storage_load_hooks.get(&actual_account).copied() {
                            let actual_key = subst.subst_expr(&mut self.cx, key);
                            let actual_value = subst.subst_expr(&mut self.cx, value);
                            let account_word =
                                SymExpr::constant(&mut self.cx, address_word(actual_account));
                            let calldata = self.storage_hook_calldata(
                                hook.callback_selector,
                                [account_word, actual_key, actual_value],
                            );
                            let mut hook_siblings = VecDeque::new();
                            let outcome = self.invoke_storage_hook(
                                executor,
                                &mut state,
                                &mut hook_siblings,
                                used_paths.saturating_add(reverted.len() + next_active.len()),
                                hook,
                                calldata,
                            )?;
                            self.collect_hook_step_outcomes(
                                outcome,
                                state,
                                hook_siblings,
                                &mut next_active,
                                &mut reverted,
                            );
                        } else {
                            next_active.push_back(state);
                        }
                    }
                    SummaryStorageOp::Store { account, key, value } => {
                        let actual_account = account.resolve_storage(state.storage_address);
                        let actual_key = subst.subst_expr(&mut self.cx, key);
                        let actual_value = subst.subst_expr(&mut self.cx, value);
                        let hook = state.storage_store_hooks.get(&actual_account).copied();
                        let old_value = if hook.is_some() {
                            let concrete_key = state.constrained_word(&mut self.cx, &actual_key);
                            let fresh = state.fresh_word(&mut self.cx, "untracked_storage");
                            let old = state.world.sload_untracked(
                                &mut self.cx,
                                executor,
                                actual_account,
                                actual_key.clone(),
                                concrete_key,
                                fresh,
                            )?;
                            state.link_slot_symbols();
                            Some(old)
                        } else {
                            None
                        };
                        state.world.sstore(
                            actual_account,
                            actual_key.clone(),
                            actual_value.clone(),
                        );
                        if let Some(hook) = hook
                            && let Some(old_value) = old_value
                        {
                            let account_word =
                                SymExpr::constant(&mut self.cx, address_word(actual_account));
                            let calldata = self.storage_hook_calldata(
                                hook.callback_selector,
                                [account_word, actual_key, old_value, actual_value],
                            );
                            let mut hook_siblings = VecDeque::new();
                            let outcome = self.invoke_storage_hook(
                                executor,
                                &mut state,
                                &mut hook_siblings,
                                used_paths.saturating_add(reverted.len() + next_active.len()),
                                hook,
                                calldata,
                            )?;
                            self.collect_hook_step_outcomes(
                                outcome,
                                state,
                                hook_siblings,
                                &mut next_active,
                                &mut reverted,
                            );
                        } else {
                            next_active.push_back(state);
                        }
                    }
                }
            }
            active = next_active;
        }

        let mut results = reverted;
        for mut state in active {
            if branch.status == CallStatus::Success {
                for (account, key, value) in &branch.transient_writes {
                    let actual_account = account.resolve_storage(state.storage_address);
                    let actual_key = subst.subst_expr(&mut self.cx, key);
                    let actual_value = subst.subst_expr(&mut self.cx, value);
                    state.world.tstore(actual_account, actual_key, actual_value);
                }
                for log in &branch.logs {
                    let emitter = subst.subst_expr(&mut self.cx, &log.emitter);
                    let topics =
                        log.topics.iter().map(|t| subst.subst_expr(&mut self.cx, t)).collect();
                    let data_len = subst.subst_expr(&mut self.cx, &log.data_len);
                    let data = subst.subst_bytes(&mut self.cx, &log.data);
                    state.record_log(SymbolicLog::new(topics, data_len, data, emitter));
                }
            }
            results.push(CallOutcome { status: branch.status, state });
        }
        Ok(results)
    }

    fn collect_hook_step_outcomes(
        &self,
        outcome: StepOutcome,
        state: PathState,
        siblings: VecDeque<PathState>,
        next_active: &mut VecDeque<PathState>,
        reverted: &mut Vec<CallOutcome>,
    ) {
        match outcome {
            StepOutcome::Continue => next_active.push_back(state),
            StepOutcome::Revert => reverted.push(CallOutcome { status: CallStatus::Revert, state }),
            StepOutcome::AssumeRejected => {}
            _ => reverted.push(CallOutcome { status: CallStatus::Failure, state }),
        }
        for mut sibling in siblings {
            if std::mem::take(&mut sibling.pending_storage_hook_revert) {
                reverted.push(CallOutcome { status: CallStatus::Revert, state: sibling });
            } else {
                next_active.push_back(sibling);
            }
        }
    }
}

/// Verifies that every expression in `branch` uses only symbols in `allowed` and contains no
/// `GasLeft` or precompile `Hash` terms.
fn verify_branch_symbols(branch: &SummaryBranch, allowed: &HashSet<Symbol>) -> bool {
    let mut checker = SummarySymbolChecker::new(allowed);
    if !branch.path_condition.iter().all(|c| checker.check_bool(c)) {
        return false;
    }
    if !checker.check_expr(&branch.return_data.len_word)
        || !checker.check_bytes(&branch.return_data.bytes)
    {
        return false;
    }
    for (_, k, v) in &branch.storage_writes {
        if !checker.check_expr(k) || !checker.check_expr(v) {
            return false;
        }
    }
    for (_, k, v) in &branch.transient_writes {
        if !checker.check_expr(k) || !checker.check_expr(v) {
            return false;
        }
    }
    for op in &branch.storage_ops {
        match op {
            SummaryStorageOp::Load { key, value, .. }
            | SummaryStorageOp::Store { key, value, .. } => {
                if !checker.check_expr(key) || !checker.check_expr(value) {
                    return false;
                }
            }
        }
    }
    for log in &branch.logs {
        if !checker.check_expr(&log.emitter)
            || !log.topics.iter().all(|t| checker.check_expr(t))
            || !checker.check_expr(&log.data_len)
            || !checker.check_bytes(&log.data)
        {
            return false;
        }
    }
    true
}
