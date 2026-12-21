use super::{CoverageItem, CoverageItemKind, RevertGuard, SourceLocation};
use alloy_primitives::map::{HashMap, HashSet};
use foundry_common::TestFunctionExt;
use foundry_compilers::ProjectCompileOutput;
use rayon::prelude::*;
use solar::{
    ast::{self, ExprKind, ItemKind, StmtKind, yul},
    data_structures::{
        Never,
        map::{FxHashMap, FxHashSet},
    },
    interface::{RelativeBytePos, Span, Symbol, sym},
    sema::{Gcx, builtins::Builtin, hir},
};
use std::{
    ops::{ControlFlow, Range},
    path::PathBuf,
    sync::Arc,
};

/// A visitor that walks the AST of a single contract and finds coverage items.
#[derive(Clone)]
struct SourceVisitor<'gcx> {
    /// The source ID of the contract.
    source_id: u32,
    /// The solar session for span resolution.
    gcx: Gcx<'gcx>,

    /// The name of the contract being walked.
    contract_name: Arc<str>,

    /// The current branch ID
    branch_id: u32,

    /// Coverage items
    items: Vec<CoverageItem>,
    unique_calls: Arc<FxHashMap<Span, hir::FunctionId>>,
    /// Sparse anchor hints keyed by the current visitor item index.
    anchor_hints: HashMap<usize, AnchorHints>,

    all_lines: Vec<u32>,
    /// Branch IDs whose anchors need more than their source span, with their kind.
    branch_kinds: Vec<(u32, BranchKind)>,
    /// Deferred calls with their lexical scope for the HIR resolution pass.
    function_calls: Vec<(Span, PendingFunctionCall)>,
    function_call_scopes: FxHashMap<Span, PendingFunctionCall>,
    /// The span of the statement that follows each `if` statement in its block.
    stmts_after_if: FxHashMap<Span, Span>,
    /// The coverage source ID of every HIR source.
    hir_source_ids: Arc<HashMap<hir::SourceId, u32>>,
    /// The byte range of every call by name and the functions it can call, as `(range,
    /// callees)`.
    callees: Vec<(Range<u32>, Vec<SourceLocation>)>,
    /// How many calls by name resolve to each function, as `(source ID, start, end)` of the
    /// function, with the function's name. A function that outside callers can reach counts twice
    /// per call, so it never counts as called once.
    callee_calls: HashMap<(usize, u32, u32), (u32, Arc<str>)>,
    /// How many member accesses that type checking did not resolve, such as `super.f` in a call,
    /// name each function. They count against every function with that name.
    member_calls: HashMap<Arc<str>, u32>,
    /// How many references to each function are not the callee of a call, such as a function
    /// pointer's value, by [`callee_key`]. The pointer can run the function from elsewhere.
    value_refs: HashMap<(usize, u32, u32), u32>,
    /// The spans of the callees that are bare names of calls, which `callee_calls` counts.
    callee_idents: FxHashSet<Span>,
    /// What each function can run through references, by the [`callee_key`] of the function
    /// that holds them, or `None` for references outside of any function.
    call_edges: Vec<(Option<FunctionKey>, Reference)>,
    /// The function that the HIR walk is in, when it has a body.
    hir_function: Option<FunctionKey>,
    /// Direct revert guards, resolved against HIR after collecting their source items.
    revert_guards: Vec<PendingRevertGuard>,
    current_function: Option<SourceLocation>,
}

/// Optional recovery evidence, kept outside ordinary report items.
#[derive(Clone, Debug, Default)]
pub(crate) struct AnchorHints {
    pub revert_guard: Option<RevertGuard>,
    pub alias_function: Option<SourceLocation>,
    pub unique_callee: Option<UniqueCallee>,
}

/// The enclosing caller and the native callee of a direct call.
#[derive(Clone, Debug)]
pub(crate) struct UniqueCallee {
    pub caller: SourceLocation,
    pub callee: SourceLocation,
}

#[derive(Clone)]
struct PendingFunctionCall {
    contract: Arc<str>,
    caller: Option<SourceLocation>,
}

#[derive(Clone)]
struct PendingRevertGuard {
    call: Span,
    condition: SourceLocation,
    body: SourceLocation,
    statement: SourceLocation,
    function: SourceLocation,
}

struct SourceVisitorCheckpoint {
    items: usize,
    all_lines: usize,
    function_calls: usize,
    branch_kinds: usize,
    revert_guards: usize,
}

/// The kind of a branch whose anchors depend on more than its source span.
#[derive(Clone, Debug)]
pub(crate) enum BranchKind {
    /// A `require` call. Path 0 is the failing side and path 1 the passing side.
    Require,
    /// A ternary expression. Its jumps must match the exact expression span.
    Ternary(TernaryArms),
    /// An `if` statement. Path 0 enters the then arm and path 1 the else arm.
    If(IfArms),
    /// A Yul `if` with the given body. Path 0 enters the body and path 1 skips it.
    YulIf(SourceLocation),
}

/// The source spans of the arms of an `if` statement.
#[derive(Clone, Debug)]
pub(crate) struct IfArms {
    /// The statement executed when the condition holds.
    pub(crate) then_arm: SourceLocation,
    /// The statement executed when it does not, if it has statements.
    pub(crate) else_arm: Option<SourceLocation>,
    /// The next statement of the enclosing block, which control reaches when the `if` does not
    /// leave it.
    pub(crate) after: Option<SourceLocation>,
    /// The functions that the then arm calls by name. A compiler can inline their code, which the
    /// source map attributes to them and not to the arm.
    pub(crate) then_callees: Vec<SourceLocation>,
    /// The functions that the else arm calls by name.
    pub(crate) else_callees: Vec<SourceLocation>,
}

/// The source spans of the arms of a ternary expression.
#[derive(Clone, Debug)]
pub(crate) struct TernaryArms {
    /// The expression evaluated when the condition holds.
    pub(crate) true_arm: SourceLocation,
    /// The expression evaluated when the condition does not hold.
    pub(crate) false_arm: SourceLocation,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum EmptySpecialFunctionKind {
    Constructor,
    Receive,
    Fallback,
}

struct ResolvedEmptySpecialFunction {
    contract_source_id: u32,
    contract_name: Arc<str>,
    function_source_id: u32,
    function_contract_name: Arc<str>,
    function_bytes: Range<u32>,
    kind: EmptySpecialFunctionKind,
}

fn resolve_empty_special_functions(
    gcx: Gcx<'_>,
    hir_source_ids: &HashMap<hir::SourceId, u32>,
) -> Vec<ResolvedEmptySpecialFunction> {
    let mut resolved = Vec::new();
    for contract_id in gcx.hir.contract_ids() {
        let contract = gcx.hir.contract(contract_id);
        let Some(&contract_source_id) = hir_source_ids.get(&contract.source) else { continue };
        let constructors = contract.linearized_bases.iter().filter_map(|&base_id| {
            gcx.hir
                .contract(base_id)
                .ctor
                .map(|function_id| (function_id, EmptySpecialFunctionKind::Constructor))
        });
        let runtime_functions = [
            (contract.receive, EmptySpecialFunctionKind::Receive),
            (contract.fallback, EmptySpecialFunctionKind::Fallback),
        ]
        .into_iter()
        .filter_map(|(function_id, kind)| function_id.map(|function_id| (function_id, kind)));
        for (function_id, kind) in constructors.chain(runtime_functions) {
            let function = gcx.hir.function(function_id);
            if !function.body.is_some_and(|body| body.is_empty()) {
                continue;
            }
            let Some(&function_source_id) = hir_source_ids.get(&function.source) else { continue };
            let Some(function_contract_id) = function.contract else { continue };
            let function_contract = gcx.hir.contract(function_contract_id);
            let function_bytes = gcx.sess.source_map().span_to_source(function.span).unwrap().data;
            resolved.push(ResolvedEmptySpecialFunction {
                contract_source_id,
                contract_name: contract.name.as_str().into(),
                function_source_id,
                function_contract_name: function_contract.name.as_str().into(),
                function_bytes: function_bytes.start as u32..function_bytes.end as u32,
                kind,
            });
        }
    }
    resolved
}

/// A function's source ID and byte range.
type FunctionKey = (usize, u32, u32);

/// What a function can run by referencing it.
#[derive(Clone, Debug)]
enum Reference {
    /// A function that type checking resolved.
    Function(FunctionKey),
    /// Every function with the name, as an override or an unresolved member can run.
    Name(Arc<str>),
}

const fn callee_key(loc: &SourceLocation) -> FunctionKey {
    (loc.source_id, loc.bytes.start, loc.bytes.end)
}

impl<'gcx> SourceVisitor<'gcx> {
    fn new(
        source_id: u32,
        gcx: Gcx<'gcx>,
        hir_source_ids: Arc<HashMap<hir::SourceId, u32>>,
        unique_calls: Arc<FxHashMap<Span, hir::FunctionId>>,
    ) -> Self {
        Self {
            source_id,
            gcx,
            contract_name: Arc::default(),
            branch_id: 0,
            branch_kinds: Default::default(),
            all_lines: Default::default(),
            function_calls: Default::default(),
            function_call_scopes: Default::default(),
            stmts_after_if: Default::default(),
            hir_source_ids,
            callees: Default::default(),
            callee_calls: Default::default(),
            member_calls: Default::default(),
            value_refs: Default::default(),
            callee_idents: Default::default(),
            call_edges: Default::default(),
            hir_function: None,
            revert_guards: Default::default(),
            current_function: None,
            items: Default::default(),
            unique_calls,
            anchor_hints: Default::default(),
        }
    }

    const fn checkpoint(&self) -> SourceVisitorCheckpoint {
        SourceVisitorCheckpoint {
            items: self.items.len(),
            all_lines: self.all_lines.len(),
            function_calls: self.function_calls.len(),
            branch_kinds: self.branch_kinds.len(),
            revert_guards: self.revert_guards.len(),
        }
    }

    fn restore_checkpoint(&mut self, checkpoint: SourceVisitorCheckpoint) {
        let SourceVisitorCheckpoint {
            items,
            all_lines,
            function_calls,
            branch_kinds,
            revert_guards,
        } = checkpoint;
        self.items.truncate(items);
        self.anchor_hints.retain(|&id, _| id < items);
        self.all_lines.truncate(all_lines);
        self.function_calls.truncate(function_calls);
        self.branch_kinds.truncate(branch_kinds);
        self.revert_guards.truncate(revert_guards);
    }

    fn visit_contract<'ast>(&mut self, contract: &'ast ast::ItemContract<'ast>) {
        let _ = ast::Visit::visit_item_contract(self, contract);
    }

    /// Returns `true` if the contract has any test functions.
    fn has_tests(&self, checkpoint: &SourceVisitorCheckpoint) -> bool {
        self.items[checkpoint.items..].iter().any(|item| {
            if let CoverageItemKind::Function { name } = &item.kind {
                name.is_any_test()
            } else {
                false
            }
        })
    }

    /// Disambiguate overloaded functions that share a name within the same scope (a contract, or
    /// the file level for free functions). Keyed by scope so a contract method and a same-named
    /// free function are not treated as duplicates of each other.
    fn disambiguate_functions(&mut self) {
        let mut dups = HashMap::<_, Vec<usize>>::default();
        for (i, item) in self.items.iter().enumerate() {
            if let CoverageItemKind::Function { name } = &item.kind {
                dups.entry((item.loc.contract_name.clone(), name.clone())).or_default().push(i);
            }
        }
        for dups in dups.values() {
            if dups.len() > 1 {
                for (i, &dup) in dups.iter().enumerate() {
                    let item = &mut self.items[dup];
                    if let CoverageItemKind::Function { name } = &item.kind {
                        item.kind =
                            CoverageItemKind::Function { name: format!("{name}.{i}").into() };
                    }
                }
            }
        }
    }

    fn resolve_function_calls(&mut self, hir_source_id: hir::SourceId) {
        self.function_call_scopes = self.function_calls.iter().cloned().collect();
        let _ = hir::Visit::visit_nested_source(self, hir_source_id);
        // A function that a `using` directive binds to an operator runs from every use of the
        // operator, which is not a call that the walk sees.
        let hir = &self.gcx.hir;
        let operator_functions = hir
            .source(hir_source_id)
            .usings
            .iter()
            .chain(
                hir.contract_ids()
                    .map(|id| hir.contract(id))
                    .filter(|contract| contract.source == hir_source_id)
                    .flat_map(|contract| contract.usings),
            )
            .flat_map(|using| using.entries)
            .filter(|entry| entry.operator.is_some())
            .filter_map(|entry| match entry.kind {
                hir::UsingEntryKind::Functions(ids) => Some(ids),
                _ => None,
            })
            .flatten()
            .filter_map(|&id| self.function_key(hir.function(id)))
            .collect::<Vec<_>>();
        for key in operator_functions {
            *self.value_refs.entry(key).or_default() += 1;
            self.call_edges.push((None, Reference::Function(key)));
        }
        self.callees.sort_unstable_by_key(|(range, _)| range.start);
        let callees = std::mem::take(&mut self.callees);
        let callees_in = |arm: &SourceLocation| {
            let start = callees.partition_point(|(range, _)| range.start < arm.bytes.start);
            let mut found = callees[start..]
                .iter()
                .take_while(|(range, _)| range.start < arm.bytes.end)
                .filter(|(range, _)| range.end <= arm.bytes.end)
                .flat_map(|(_, callees)| callees.iter().cloned())
                // A recursive call names a function that holds the whole `if`, so its code says
                // nothing about the arm.
                .filter(|callee| {
                    callee.source_id != arm.source_id
                        || callee.bytes.start > arm.bytes.start
                        || arm.bytes.end > callee.bytes.end
                })
                .collect::<Vec<_>>();
            found.sort_by_key(|callee| (callee.source_id, callee.bytes.start, callee.bytes.end));
            found.dedup_by_key(|callee| (callee.source_id, callee.bytes.clone()));
            found
        };
        for (_, kind) in &mut self.branch_kinds {
            if let BranchKind::If(arms) = kind {
                arms.then_callees = callees_in(&arms.then_arm);
                arms.else_callees = arms.else_arm.as_ref().map(callees_in).unwrap_or_default();
            }
        }
    }

    fn sort(&mut self) {
        if self.anchor_hints.is_empty() {
            self.items.sort();
            return;
        }
        // Item IDs follow the final report order, not AST traversal order.
        let mut items = std::mem::take(&mut self.items).into_iter().enumerate().collect::<Vec<_>>();
        items.sort_by(|(_, lhs), (_, rhs)| lhs.cmp(rhs));
        let mut hints = std::mem::take(&mut self.anchor_hints);
        self.items = items
            .into_iter()
            .enumerate()
            .map(|(id, (old_id, item))| {
                if let Some(hint) = hints.remove(&old_id) {
                    self.anchor_hints.insert(id, hint);
                }
                item
            })
            .collect();
    }

    fn push_lines(&mut self) {
        self.all_lines.sort_unstable();
        self.all_lines.dedup();
        let mut lines = Vec::with_capacity(self.all_lines.len());
        // Items are already ordered by line, so advance through them only once.
        let mut items = self.items.iter().enumerate().peekable();
        for &line in &self.all_lines {
            while items.peek().is_some_and(|(_, item)| item.loc.lines.start < line) {
                items.next();
            }
            if let Some((mut reference_id, mut reference_item)) =
                items.next_if(|(_, item)| item.loc.lines.start == line)
            {
                // Anchor the line to its earliest source item, not the shortest span or a
                // statement in a conditional body that may never execute.
                while let Some((id, item)) = items.next_if(|(_, item)| item.loc.lines.start == line)
                {
                    if item.loc.bytes.start < reference_item.loc.bytes.start {
                        reference_id = id;
                        reference_item = item;
                    }
                }
                if let Some(hints) = self.anchor_hints.get(&reference_id).cloned() {
                    self.anchor_hints.insert(self.items.len() + lines.len(), hints);
                }
                lines.push(CoverageItem {
                    kind: CoverageItemKind::Line,
                    loc: reference_item.loc.clone(),
                    anchor_loc: None,
                    hits: 0,
                });
            }
        }
        self.items.extend(lines);
    }

    fn push_stmt(&mut self, span: Span) {
        self.push_item_kind(CoverageItemKind::Statement, span);
    }

    /// Creates a coverage item for a given kind and source location. Pushes item to the internal
    /// collection (plus additional coverage line if item is a statement).
    fn push_item_kind(&mut self, kind: CoverageItemKind, span: Span) -> &mut CoverageItem {
        let item =
            CoverageItem { kind, loc: self.source_location_for(span), anchor_loc: None, hits: 0 };

        debug_assert!(!matches!(item.kind, CoverageItemKind::Line));
        self.all_lines.push(item.loc.lines.start);

        self.items.push(item);
        self.items.last_mut().unwrap()
    }

    fn source_location_for(&self, span: Span) -> SourceLocation {
        self.location(span, self.source_id, self.contract_name.clone())
    }

    fn location(&self, span: Span, source_id: u32, contract_name: Arc<str>) -> SourceLocation {
        let files = self.gcx.sess.source_map().files();
        let source = files.span_to_source(span).unwrap();
        let mut bytes = source.data;
        // Statements' ranges in the solc source map do not include the semicolon.
        if let Some(snippet) = source.file.src.get(bytes.clone())
            && let Some(stripped) = snippet.strip_suffix(';')
        {
            bytes.end -= snippet.len() - stripped.trim_end().len();
        }

        // Coverage needs line numbers, not the character columns of every spanned line.
        assert!(!span.is_dummy());
        let first = source.file.lookup_line(RelativeBytePos::from_usize(bytes.start)).unwrap();
        let last = source.file.lookup_line(RelativeBytePos::from_usize(bytes.end)).unwrap();
        SourceLocation {
            source_id: source_id as usize,
            contract_name,
            bytes: bytes.start as u32..bytes.end as u32,
            lines: first as u32 + 1..last as u32 + 2,
        }
    }

    fn function_location(&self, function: &hir::Function<'_>) -> Option<SourceLocation> {
        let &source_id = self.hir_source_ids.get(&function.source)?;
        let contract = function.contract.map(|id| self.gcx.hir.contract(id).name.as_str());
        Some(self.location(function.span, source_id, contract.unwrap_or_default().into()))
    }

    /// Returns the [`callee_key`] of a function with a body.
    fn function_key(&self, function: &hir::Function<'_>) -> Option<(usize, u32, u32)> {
        function.body?;
        Some(callee_key(&self.function_location(function)?))
    }

    /// Returns a key for a function with a body that references can reach. Functions of sources
    /// that the report leaves out have no coverage items, so they take their key from the source
    /// they are in.
    fn reach_key(&self, function: &hir::Function<'_>) -> Option<FunctionKey> {
        function.body?;
        if let Some(key) = self.function_key(function) {
            return Some(key);
        }
        let bytes = self.gcx.sess.source_map().span_to_source(function.span).ok()?.data;
        Some((usize::MAX - function.source.index(), bytes.start as u32, bytes.end as u32))
    }

    /// Returns the name and [`Self::reach_key`] of every function with a body in the source.
    fn reachable_functions(&self, source: hir::SourceId) -> Vec<(Arc<str>, FunctionKey)> {
        let hir = &self.gcx.hir;
        hir.function_ids()
            .map(|id| hir.function(id))
            .filter(|function| function.source == source)
            .filter_map(|function| {
                Some((Arc::from(function.name?.as_str()), self.reach_key(function)?))
            })
            .collect()
    }

    /// Records the functions that a call by name can run, from the functions its callee names
    /// resolve to. An overloaded name resolves to every overload. A call of a contract that is
    /// dropped from the report, as a test's, only counts as a call to those functions.
    fn push_callees(&mut self, call: &hir::Expr<'_>, callee: &hir::Expr<'_>, record: bool) {
        let hir::ExprKind::Ident(res) = &callee.peel_parens().kind else { return };
        let functions = res
            .iter()
            .filter_map(|res| match res {
                hir::Res::Item(hir::ItemId::Function(id)) => Some(self.gcx.hir.function(*id)),
                _ => None,
            })
            .collect::<Vec<_>>();
        // A call that only names a function without a body runs an override of it, which the
        // call counts for by name.
        if let Some(function) = functions.first()
            && functions.iter().all(|function| function.body.is_none())
            && let Some(name) = &function.name
        {
            *self.member_calls.entry(Arc::from(name.as_str())).or_default() += 1;
        }
        for function in &functions {
            self.push_reference(function);
        }
        let callees = functions
            .into_iter()
            .filter(|function| function.body.is_some())
            .filter_map(|function| {
                let location = self.function_location(function)?;
                // A function that can be called from outside also runs from there, and one with
                // modifiers runs its body less often than it is called.
                let calls = if matches!(
                    function.visibility,
                    ast::Visibility::Internal | ast::Visibility::Private
                ) && function.modifiers.is_empty()
                {
                    1
                } else {
                    2
                };
                let name = function.name.as_ref().map_or("", |name| name.as_str());
                Some((location, calls, name))
            })
            .collect::<Vec<_>>();
        for (callee, calls, name) in &callees {
            self.callee_calls.entry(callee_key(callee)).or_insert((0, Arc::from(*name))).0 += calls;
        }
        let callees = callees.into_iter().map(|(callee, ..)| callee).collect::<Vec<_>>();
        if record && !callees.is_empty() {
            let bytes = self.gcx.sess.source_map().span_to_source(call.span).unwrap().data;
            self.callees.push((bytes.start as u32..bytes.end as u32, callees));
        }
    }

    /// Records that the function in the walk references `function`, as a call, a value or a
    /// modifier. A virtual function, and one without a body, can run as an override, so its name
    /// stands for every function with that name.
    fn push_reference(&mut self, function: &hir::Function<'_>) {
        let caller = self.hir_function;
        if let Some(key) = self.reach_key(function) {
            self.call_edges.push((caller, Reference::Function(key)));
        }
        if (function.virtual_ || function.body.is_none())
            && let Some(name) = &function.name
        {
            self.call_edges.push((caller, Reference::Name(Arc::from(name.as_str()))));
        }
    }

    const fn next_branch_id(&mut self) -> u32 {
        let id = self.branch_id;
        self.branch_id = id + 1;
        id
    }
}

impl<'ast> ast::Visit<'ast> for SourceVisitor<'_> {
    type BreakValue = Never;

    fn visit_item_contract(
        &mut self,
        contract: &'ast ast::ItemContract<'ast>,
    ) -> ControlFlow<Self::BreakValue> {
        self.contract_name = contract.name.as_str().into();
        self.walk_item_contract(contract)
    }

    #[expect(clippy::single_match)]
    fn visit_item(&mut self, item: &'ast ast::Item<'ast>) -> ControlFlow<Self::BreakValue> {
        match &item.kind {
            ItemKind::Function(func) => {
                // Empty modifiers have no bytecode of their own to anchor. Empty constructors,
                // receive functions, and fallbacks are handled separately.
                if func.kind == ast::FunctionKind::Modifier && !has_statements(func.body.as_ref()) {
                    return ControlFlow::Continue(());
                }

                let name = func.header.name.as_ref().map(|n| n.as_str()).unwrap_or_else(|| {
                    match func.kind {
                        ast::FunctionKind::Constructor => "constructor",
                        ast::FunctionKind::Receive => "receive",
                        ast::FunctionKind::Fallback => "fallback",
                        ast::FunctionKind::Function | ast::FunctionKind::Modifier => unreachable!(),
                    }
                });

                // Exclude function from coverage report if it is virtual without implementation.
                let exclude_func = func.header.virtual_() && !func.is_implemented();
                if !exclude_func {
                    self.push_item_kind(
                        CoverageItemKind::Function { name: name.into() },
                        item.span,
                    );
                }

                // Discover decisions without changing the ordinary statement/call traversal.
                TernaryVisitor(self).walk_item(item)?;
                let first = self.items.len();
                let location = self.source_location_for(item.span);
                let previous_function = self.current_function.replace(location.clone());
                self.walk_item(item)?;
                self.current_function = previous_function;
                if storage_alias_body(func) {
                    for id in first..self.items.len() {
                        self.anchor_hints.entry(id).or_default().alias_function =
                            Some(location.clone());
                    }
                }
            }
            _ => {}
        }
        // Only walk functions.
        ControlFlow::Continue(())
    }

    fn visit_block(&mut self, block: &'ast ast::Block<'ast>) -> ControlFlow<Self::BreakValue> {
        for stmts in block.windows(2) {
            if matches!(stmts[0].kind, StmtKind::If(..)) {
                self.stmts_after_if.insert(stmts[0].span, stmts[1].span);
            }
        }
        self.walk_block(block)
    }

    fn visit_stmt(&mut self, stmt: &'ast ast::Stmt<'ast>) -> ControlFlow<Self::BreakValue> {
        match &stmt.kind {
            StmtKind::Break | StmtKind::Continue | StmtKind::Emit(..) | StmtKind::Revert(..) => {
                self.push_stmt(stmt.span);
                // TODO(dani): these probably shouldn't be excluded.
                return ControlFlow::Continue(());
            }
            StmtKind::Return(_) | StmtKind::DeclSingle(_) | StmtKind::DeclMulti(..) => {
                self.push_stmt(stmt.span);
            }

            StmtKind::If(cond, then_stmt, else_stmt) => {
                let body = match &then_stmt.kind {
                    StmtKind::Block(block) if block.stmts.len() == 1 => &block.stmts[0],
                    _ => then_stmt,
                };
                if matches!(body.kind, StmtKind::Revert(..))
                    && else_stmt.is_none()
                    && let Some(function) = self.current_function.clone()
                {
                    self.revert_guards.push(PendingRevertGuard {
                        call: body.span,
                        condition: self.source_location_for(cond.span),
                        body: self.source_location_for(body.span),
                        statement: self.source_location_for(stmt.span),
                        function,
                    });
                }
                let branch_id = self.next_branch_id();

                // Add branch coverage items only if one of true/branch bodies contains statements.
                if stmt_has_statements(then_stmt)
                    || else_stmt.as_ref().is_some_and(|s| stmt_has_statements(s))
                {
                    // Report the branch at the condition, but count hits in the true body.
                    // Line coverage uses the reported span so it also sees false conditions.
                    let anchor_loc = self.source_location_for(then_stmt.span);
                    let after_span = self.stmts_after_if.get(&stmt.span).copied();
                    let after = after_span.map(|span| self.source_location_for(span));
                    let mut arms = IfArms {
                        then_arm: anchor_loc.clone(),
                        else_arm: None,
                        after,
                        then_callees: Vec::new(),
                        else_callees: Vec::new(),
                    };
                    self.push_item_kind(
                        CoverageItemKind::Branch { branch_id, path_id: 0, is_first_opcode: true },
                        stmt.span,
                    )
                    .anchor_loc = Some(anchor_loc);
                    if let Some(else_stmt) = else_stmt {
                        // An `else if` continues with the statement after the outer `if`.
                        if let Some(span) = after_span {
                            self.stmts_after_if.insert(else_stmt.span, span);
                        }
                        let is_first_opcode = stmt_has_statements(else_stmt);
                        let anchor_loc =
                            is_first_opcode.then(|| self.source_location_for(else_stmt.span));
                        arms.else_arm.clone_from(&anchor_loc);
                        self.push_item_kind(
                            CoverageItemKind::Branch { branch_id, path_id: 1, is_first_opcode },
                            stmt.span,
                        )
                        .anchor_loc = anchor_loc;
                    }
                    self.branch_kinds.push((branch_id, BranchKind::If(arms)));
                }
            }

            StmtKind::Try(ast::StmtTry { expr: _, clauses }) => {
                let branch_id = self.next_branch_id();

                let mut path_id = 0;
                for catch in clauses.iter() {
                    let ast::TryCatchClause { span, name: _, args, block } = catch;
                    let span = if path_id == 0 { stmt.span.to(*span) } else { *span };
                    if path_id == 0 || has_statements(Some(block)) {
                        self.push_item_kind(
                            CoverageItemKind::Branch { branch_id, path_id, is_first_opcode: true },
                            span,
                        );
                        path_id += 1;
                    } else if !args.is_empty() {
                        // Add coverage for clause with parameters and empty statements.
                        // (`catch (bytes memory reason) {}`).
                        // Catch all clause without statements is ignored (`catch {}`).
                        self.push_stmt(span);
                    }
                }
            }

            // Skip placeholder statements as they are never referenced in source maps.
            StmtKind::Assembly(_)
            | StmtKind::Block(_)
            | StmtKind::UncheckedBlock(_)
            | StmtKind::Placeholder
            | StmtKind::Expr(_)
            | StmtKind::While(..)
            | StmtKind::DoWhile(..)
            | StmtKind::For { .. } => {}
        }
        self.walk_stmt(stmt)
    }

    fn visit_expr(&mut self, expr: &'ast ast::Expr<'ast>) -> ControlFlow<Self::BreakValue> {
        match &expr.kind {
            ExprKind::Assign(..)
            | ExprKind::Unary(..)
            | ExprKind::Binary(..)
            | ExprKind::Ternary(..) => {
                self.push_stmt(expr.span);
                if matches!(expr.kind, ExprKind::Binary(..)) {
                    return self.walk_expr(expr);
                }
            }
            ExprKind::Call(callee, _args) => {
                self.function_calls.push((
                    expr.span,
                    PendingFunctionCall {
                        contract: self.contract_name.clone(),
                        caller: self
                            .unique_calls
                            .contains_key(&expr.span)
                            .then(|| self.current_function.clone())
                            .flatten(),
                    },
                ));

                if let ExprKind::Ident(ident) = &callee.kind {
                    // Might be a require call, add branch coverage.
                    // Asserts should not be considered branches: <https://github.com/foundry-rs/foundry/issues/9460>.
                    if ident.as_str() == "require" {
                        let branch_id = self.next_branch_id();
                        self.branch_kinds.push((branch_id, BranchKind::Require));
                        self.push_item_kind(
                            CoverageItemKind::Branch {
                                branch_id,
                                path_id: 0,
                                is_first_opcode: false,
                            },
                            expr.span,
                        );
                        self.push_item_kind(
                            CoverageItemKind::Branch {
                                branch_id,
                                path_id: 1,
                                is_first_opcode: false,
                            },
                            expr.span,
                        );
                    }
                }
            }
            _ => {}
        }
        // Intentionally do not walk all expressions.
        ControlFlow::Continue(())
    }

    fn visit_yul_stmt(&mut self, stmt: &'ast yul::Stmt<'ast>) -> ControlFlow<Self::BreakValue> {
        use yul::StmtKind;
        match &stmt.kind {
            StmtKind::VarDecl(..)
            | StmtKind::AssignSingle(..)
            | StmtKind::AssignMulti(..)
            | StmtKind::Leave
            | StmtKind::Break
            | StmtKind::Continue => {
                self.push_stmt(stmt.span);
                // Don't walk assignments.
                return ControlFlow::Continue(());
            }
            StmtKind::If(_, body) => {
                let branch_id = self.next_branch_id();
                let body = self.source_location_for(body.span);
                self.branch_kinds.push((branch_id, BranchKind::YulIf(body)));
                // Track both outcomes, including the implicit path that skips the body.
                for path_id in 0..2 {
                    self.push_item_kind(
                        CoverageItemKind::Branch { branch_id, path_id, is_first_opcode: false },
                        stmt.span,
                    );
                }
            }
            StmtKind::For(yul::StmtFor { body, .. }) => {
                self.push_stmt(body.span);
            }
            StmtKind::Switch(switch) => {
                for case in switch.cases.iter() {
                    self.push_stmt(case.span);
                    self.push_stmt(case.body.span);
                }
            }
            StmtKind::FunctionDef(func) => {
                let name = func.name.as_str();
                self.push_item_kind(CoverageItemKind::Function { name: name.into() }, stmt.span);
            }
            // TODO(dani): merge with Block below on next solar release: https://github.com/paradigmxyz/solar/pull/496
            StmtKind::Expr(_) => {
                self.push_stmt(stmt.span);
                return ControlFlow::Continue(());
            }
            StmtKind::Block(_) => {}
        }
        self.walk_yul_stmt(stmt)
    }

    fn visit_yul_expr(&mut self, expr: &'ast yul::Expr<'ast>) -> ControlFlow<Self::BreakValue> {
        use yul::ExprKind;
        match &expr.kind {
            ExprKind::Path(_) | ExprKind::Lit(_) => {}
            ExprKind::Call(_) => self.push_stmt(expr.span),
        }
        // Intentionally do not walk all expressions.
        ControlFlow::Continue(())
    }
}

/// Walks all expression shapes, adding only ternary decisions. Statement coverage remains owned
/// by the enclosing statement or the ordinary expression visitor.
struct TernaryVisitor<'a, 'gcx>(&'a mut SourceVisitor<'gcx>);

impl<'ast> ast::Visit<'ast> for TernaryVisitor<'_, '_> {
    type BreakValue = Never;

    fn visit_expr(&mut self, expr: &'ast ast::Expr<'ast>) -> ControlFlow<Self::BreakValue> {
        if let ExprKind::Ternary(_, true_arm, false_arm) = &expr.kind {
            let branch_id = self.0.next_branch_id();
            let arms = TernaryArms {
                true_arm: self.0.source_location_for(true_arm.span),
                false_arm: self.0.source_location_for(false_arm.span),
            };
            self.0.branch_kinds.push((branch_id, BranchKind::Ternary(arms)));
            // Ternary path 0 is the false arm and path 1 the true arm. Which side of the jump each
            // is on depends on the compiler.
            for path_id in 0..2 {
                self.0.push_item_kind(
                    CoverageItemKind::Branch { branch_id, path_id, is_first_opcode: false },
                    expr.span,
                );
            }
        }
        self.walk_expr(expr)
    }
}

impl<'gcx> hir::Visit<'gcx> for SourceVisitor<'gcx> {
    type BreakValue = Never;

    fn hir(&self) -> &'gcx hir::Hir<'gcx> {
        &self.gcx.hir
    }

    fn visit_function(&mut self, func: &'gcx hir::Function<'gcx>) -> ControlFlow<Self::BreakValue> {
        let key = self.reach_key(func);
        let previous = std::mem::replace(&mut self.hir_function, key);
        for modifier in func.modifiers {
            if let hir::ItemId::Function(id) = modifier.id {
                self.push_reference(self.gcx.hir.function(id));
            }
        }
        let result = self.walk_function(func);
        self.hir_function = previous;
        result
    }

    fn visit_expr(&mut self, expr: &'gcx hir::Expr<'gcx>) -> ControlFlow<Self::BreakValue> {
        match &expr.kind {
            hir::ExprKind::Member(base, member) => {
                // `super` dispatches along the linearization of the most derived contract, which
                // can run another function than the one type checking resolves in this contract.
                let is_super = matches!(
                    base.peel_parens().kind,
                    hir::ExprKind::Ident([hir::Res::Builtin(Builtin::Super)])
                );
                match self.gcx.resolved_expr(expr) {
                    // Type checking selected the function that the access names.
                    Some(hir::Res::Item(hir::ItemId::Function(id))) if !is_super => {
                        let function = self.gcx.hir.function(id);
                        if let Some(key) = self.function_key(function) {
                            *self.value_refs.entry(key).or_default() += 1;
                        }
                        self.push_reference(function);
                    }
                    Some(_) if !is_super => {}
                    _ => {
                        *self.member_calls.entry(Arc::from(member.as_str())).or_default() += 1;
                        let name = Arc::from(member.as_str());
                        self.call_edges.push((self.hir_function, Reference::Name(name)));
                    }
                }
            }
            hir::ExprKind::Ident(res) if !self.callee_idents.contains(&expr.span) => {
                for res in *res {
                    if let hir::Res::Item(hir::ItemId::Function(id)) = res {
                        let function = self.gcx.hir.function(*id);
                        if let Some(key) = self.function_key(function) {
                            *self.value_refs.entry(key).or_default() += 1;
                        }
                        self.push_reference(function);
                    }
                }
            }
            _ => {}
        }
        if let Some((callee, args, _)) = expr.as_call()
            && args.is_empty()
            && let Some(hir::Res::Item(hir::ItemId::Error(error))) = self.gcx.resolved_expr(callee)
        {
            let selector = self.gcx.function_selector(error).0;
            for guard in &self.revert_guards {
                if guard.call != expr.span {
                    continue;
                }
                for (id, item) in self.items.iter().enumerate() {
                    if item.loc.contract_name == guard.body.contract_name
                        && (item.loc.bytes == guard.body.bytes
                            || (item.loc.bytes == guard.statement.bytes
                                && matches!(
                                    item.kind,
                                    CoverageItemKind::Branch { path_id: 0, .. }
                                )))
                    {
                        self.anchor_hints.entry(id).or_default().revert_guard = Some(RevertGuard {
                            condition: guard.condition.clone(),
                            statement: guard.statement.clone(),
                            function: guard.function.clone(),
                            selector,
                        });
                    }
                }
            }
        }
        if let hir::ExprKind::Call(lhs, ..) = &expr.kind
            && is_regular_call(lhs)
        {
            let scope = self.function_call_scopes.get(&expr.span).cloned();
            let record = scope.is_some();
            if let Some(scope) = scope {
                // Attribute the call with the scope captured where it was collected, not the
                // visitor's final scope (which leaks across free functions and contracts).
                let prev = std::mem::replace(&mut self.contract_name, scope.contract);
                let id = self.items.len();
                self.push_stmt(expr.span);
                if let Some(caller) = scope.caller
                    && let Some(&callee) = self.unique_calls.get(&expr.span)
                    && let Some(callee) = self.function_location(self.gcx.hir.function(callee))
                {
                    self.anchor_hints.entry(id).or_default().unique_callee =
                        Some(UniqueCallee { caller, callee });
                }
                self.contract_name = prev;
            }
            if matches!(lhs.peel_parens().kind, hir::ExprKind::Ident(_)) {
                self.callee_idents.insert(lhs.peel_parens().span);
            }
            self.push_callees(expr, lhs, record);
        }
        self.walk_expr(expr)
    }
}

// https://github.com/argotorg/solidity/blob/965166317bbc2b02067eb87f222a2dce9d24e289/libsolidity/ast/ASTAnnotations.h#L336-L341
// https://github.com/argotorg/solidity/blob/965166317bbc2b02067eb87f222a2dce9d24e289/libsolidity/analysis/TypeChecker.cpp#L2720
fn is_regular_call(lhs: &hir::Expr<'_>) -> bool {
    match lhs.peel_parens().kind {
        // StructConstructorCall
        hir::ExprKind::Ident([hir::Res::Item(hir::ItemId::Struct(_))]) => false,
        // TypeConversion
        hir::ExprKind::Type(_) => false,
        _ => true,
    }
}

/// Only source-level aliases, without calls, control flow, or modifiers, are mandatory on every
/// normal return. Bytecode must independently prove a side-effect-free, straight-line return.
fn storage_alias_body(function: &ast::ItemFunction<'_>) -> bool {
    if !matches!(
        function.header.visibility(),
        Some(ast::Visibility::Internal | ast::Visibility::Private)
    ) || !function.header.modifiers.is_empty()
        || function.header.returns().is_empty()
        || !function.header.returns().iter().all(|parameter| {
            parameter.name.is_some() && parameter.data_location == Some(ast::DataLocation::Storage)
        })
    {
        return false;
    }
    let Some(body) = &function.body else { return false };
    !body.is_empty()
        && body.iter().all(|statement| match &statement.kind {
            StmtKind::DeclSingle(variable) => {
                variable.initializer.as_ref().is_some_and(|initializer| {
                    matches!(initializer.peel_parens().kind, ExprKind::Ident(_) | ExprKind::Lit(..))
                })
            }
            StmtKind::Assembly(assembly) => assembly.block.iter().all(|statement| {
                let yul::StmtKind::AssignSingle(path, value) = &statement.kind else {
                    return false;
                };
                let [name, suffix] = path.segments() else { return false };
                suffix.name == sym::slot
                    && function
                        .header
                        .returns()
                        .iter()
                        .any(|parameter| parameter.name.is_some_and(|id| id.name == name.name))
                    && matches!(value.kind, yul::ExprKind::Path(_) | yul::ExprKind::Lit(_))
            }),
            _ => false,
        })
}

fn has_statements(block: Option<&ast::Block<'_>>) -> bool {
    block.is_some_and(|block| !block.is_empty())
}

fn stmt_has_statements(stmt: &ast::Stmt<'_>) -> bool {
    match &stmt.kind {
        StmtKind::Assembly(a) => !a.block.is_empty(),
        StmtKind::Block(b) | StmtKind::UncheckedBlock(b) => has_statements(Some(b)),
        _ => true,
    }
}

/// Count all function references and the declarations that can share a native call frame.
/// Pointer types taint only contracts (including bases), reachable libraries and free helpers
/// that can carry them. References through unknown members are conservatively overapproximated
/// by name; external function calls do not bring another contract's native code into the frame.
struct UniqueInternalCalls<'gcx> {
    gcx: Gcx<'gcx>,
    references: FxHashMap<hir::FunctionId, usize>,
    calls: FxHashMap<hir::FunctionId, Span>,
    unresolved_members: FxHashMap<Symbol, HashSet<hir::ItemId>>,
    scope: Option<hir::ItemId>,
    dependencies: FxHashMap<hir::ItemId, HashSet<hir::ItemId>>,
    pointer_scopes: HashSet<hir::ItemId>,
}

impl UniqueInternalCalls<'_> {
    fn dependency(&mut self, item: hir::ItemId) {
        if let Some(scope) = self.scope {
            self.dependencies.entry(scope).or_default().insert(item);
        }
    }

    fn native_dependency(&mut self, item: hir::ItemId) {
        let item = match item {
            hir::ItemId::Function(id) => {
                let function = self.gcx.hir.function(id);
                if !matches!(
                    function.visibility,
                    ast::Visibility::Internal | ast::Visibility::Private
                ) {
                    return;
                }
                if let Some(contract) = function.contract
                    && self.gcx.hir.contract(contract).kind == ast::ContractKind::Library
                {
                    contract.into()
                } else {
                    item
                }
            }
            // A contract-typed value refers to a separate EVM frame, not its native helpers.
            hir::ItemId::Contract(_) => return,
            _ => item,
        };
        self.dependency(item);
    }

    fn unsafe_scopes(&self) -> HashSet<hir::ItemId> {
        let mut callers = FxHashMap::<_, Vec<_>>::default();
        for (&scope, dependencies) in &self.dependencies {
            for &dependency in dependencies {
                callers.entry(dependency).or_default().push(scope);
            }
        }
        // First find execution roots that can reach any internal function-pointer type.
        let mut reaches_pointer = self.pointer_scopes.clone();
        let mut pending = self.pointer_scopes.iter().copied().collect::<Vec<_>>();
        while let Some(scope) = pending.pop() {
            if let Some(parents) = callers.get(&scope) {
                for &parent in parents {
                    if reaches_pointer.insert(parent) {
                        pending.push(parent);
                    }
                }
            }
        }
        let roots = self.gcx.hir.contract_ids().map(hir::ItemId::Contract).chain(
            self.gcx
                .hir
                .function_ids()
                .filter(|&id| self.gcx.hir.function(id).contract.is_none())
                .map(hir::ItemId::Function),
        );
        pending.extend(roots.filter(|root| reaches_pointer.contains(root)));
        // Every native declaration in such a frame is ambiguous, including inherited callees.
        // Traverse their union once, so shared libraries do not multiply project-wide walks.
        let mut unsafe_scopes = HashSet::default();
        while let Some(scope) = pending.pop() {
            if unsafe_scopes.insert(scope)
                && let Some(dependencies) = self.dependencies.get(&scope)
            {
                pending.extend(dependencies);
            }
        }
        unsafe_scopes
    }
}

impl<'gcx> hir::Visit<'gcx> for UniqueInternalCalls<'gcx> {
    type BreakValue = Never;

    fn hir(&self) -> &'gcx hir::Hir<'gcx> {
        &self.gcx.hir
    }

    fn visit_nested_item(&mut self, id: hir::ItemId) -> ControlFlow<Self::BreakValue> {
        self.dependency(id);
        let previous = self.scope.replace(id);
        let result = self.walk_nested_item(id);
        self.scope = previous;
        result
    }

    fn visit_contract(
        &mut self,
        contract: &'gcx hir::Contract<'gcx>,
    ) -> ControlFlow<Self::BreakValue> {
        for &base in contract.linearized_bases {
            self.dependency(base.into());
        }
        self.walk_contract(contract)
    }

    fn visit_modifier(
        &mut self,
        modifier: &'gcx hir::Modifier<'gcx>,
    ) -> ControlFlow<Self::BreakValue> {
        self.dependency(modifier.id);
        self.walk_modifier(modifier)
    }

    fn visit_ty(&mut self, ty: &'gcx hir::Type<'gcx>) -> ControlFlow<Self::BreakValue> {
        match ty.kind {
            hir::TypeKind::Function(function)
                if function.visibility != ast::Visibility::External =>
            {
                if let Some(scope) = self.scope {
                    self.pointer_scopes.insert(scope);
                }
            }
            hir::TypeKind::Custom(item) => self.native_dependency(item),
            _ => {}
        }
        self.walk_ty(ty)
    }

    fn visit_expr(&mut self, expression: &'gcx hir::Expr<'gcx>) -> ControlFlow<Self::BreakValue> {
        // Coverage name-resolves without expression type caches: count every overload candidate.
        match expression.kind {
            hir::ExprKind::Ident(candidates) => {
                for candidate in candidates {
                    if let hir::Res::Item(item) = *candidate {
                        if let hir::ItemId::Function(function) = item {
                            *self.references.entry(function).or_default() += 1;
                        }
                        self.native_dependency(item);
                    }
                }
            }
            hir::ExprKind::Member(_, name) => {
                if let Some(hir::Res::Item(item)) = self.gcx.resolve_path_expr(expression) {
                    if let hir::ItemId::Function(function) = item {
                        *self.references.entry(function).or_default() += 1;
                    }
                    self.native_dependency(item);
                } else if let Some(scope) = self.scope {
                    self.unresolved_members.entry(name.name).or_default().insert(scope);
                }
            }
            _ => {}
        }
        if let Some((callee, _, _)) = expression.as_call()
            && let Some(hir::Res::Item(hir::ItemId::Function(function))) =
                self.gcx.resolve_path_expr(callee.peel_parens())
        {
            self.calls.insert(function, expression.span);
        }
        self.walk_expr(expression)
    }
}

fn unique_internal_calls(gcx: Gcx<'_>) -> FxHashMap<Span, hir::FunctionId> {
    let mut visitor = UniqueInternalCalls {
        gcx,
        references: Default::default(),
        calls: Default::default(),
        unresolved_members: Default::default(),
        scope: None,
        dependencies: Default::default(),
        pointer_scopes: Default::default(),
    };
    for source in gcx.hir.source_ids() {
        let _ = hir::Visit::visit_nested_source(&mut visitor, source);
    }
    // Using directives are references even when no direct call resolves to their function.
    for using in gcx
        .hir
        .source_ids()
        .flat_map(|id| gcx.hir.source(id).usings.iter())
        .chain(gcx.hir.contract_ids().flat_map(|id| gcx.hir.contract(id).usings.iter()))
    {
        let dependencies = using
            .entries
            .iter()
            .flat_map(|entry| match entry.kind {
                hir::UsingEntryKind::Functions(functions) => functions.to_vec(),
                hir::UsingEntryKind::Library(contract) => {
                    gcx.hir.contract(contract).functions().collect()
                }
                hir::UsingEntryKind::Err(_) => Vec::new(),
            })
            .collect::<Vec<_>>();
        for &function in &dependencies {
            *visitor.references.entry(function).or_default() += 1;
        }
        let scopes = match using.contract {
            Some(contract) => vec![contract.into()],
            None => gcx.hir.source(using.source).items.to_vec(),
        };
        for scope in scopes {
            visitor.scope = Some(scope);
            for &function in &dependencies {
                visitor.native_dependency(function.into());
            }
        }
    }
    // An unresolved extension or overloaded operator can still reach a native library helper.
    for id in gcx.hir.function_ids() {
        let function = gcx.hir.function(id);
        if let Some(name) = function.name
            && let Some(scopes) = visitor.unresolved_members.get(&name.name).cloned()
        {
            for scope in scopes {
                visitor.scope = Some(scope);
                visitor.native_dependency(id.into());
            }
        }
    }
    let unsafe_scopes = visitor.unsafe_scopes();
    visitor
        .calls
        .into_iter()
        .filter_map(|(id, call)| {
            if visitor.references.get(&id).copied() != Some(1) || unsafe_scopes.contains(&id.into())
            {
                return None;
            }
            let function = gcx.hir.function(id);
            if !matches!(function.visibility, ast::Visibility::Internal | ast::Visibility::Private)
                || function.virtual_
                || function.override_
                || function
                    .name
                    .is_none_or(|name| visitor.unresolved_members.contains_key(&name.name))
            {
                return None;
            }
            Some((call, id))
        })
        .collect()
}

/// Coverage source analysis.
#[derive(Clone, Debug, Default)]
pub struct SourceAnalysis {
    /// All the coverage items.
    all_items: Vec<CoverageItem>,
    /// Recovery evidence only for items that need it, keyed by final report item ID.
    anchor_hints: HashMap<u32, AnchorHints>,
    /// Kinds of the branches that need special anchoring, by source and branch ID.
    branch_kinds: HashMap<(u32, u32), BranchKind>,
    /// How many calls by name resolve to each function, by [`callee_key`], with its name.
    callee_calls: HashMap<(usize, u32, u32), (u32, Arc<str>)>,
    /// How many member accesses that type checking did not resolve name each function.
    member_calls: HashMap<Arc<str>, u32>,
    /// How many references to each function are not the callee of a call, by [`callee_key`].
    value_refs: HashMap<(usize, u32, u32), u32>,
    /// What each function can run through references, by [`callee_key`], or `None` for what
    /// references outside of any function and operator bindings run.
    call_edges: HashMap<Option<FunctionKey>, Vec<Reference>>,
    /// The functions with a body, by name, also those without items, such as a test contract's.
    functions: HashMap<Arc<str>, Vec<FunctionKey>>,
    /// Source ID to `(offset, len)` into `all_items`.
    map: Vec<(u32, u32)>,
    /// Empty receive and fallback items keyed by coverage item ID.
    empty_special_functions: HashMap<u32, EmptySpecialFunctionKind>,
    /// Empty receive and fallback item IDs resolved for each contract, including inheritance.
    contract_empty_special_functions: HashMap<u32, HashMap<Arc<str>, Vec<u32>>>,
}

impl SourceAnalysis {
    /// Analyzes the sources held by the source analyzer.
    ///
    /// Coverage items are found by:
    /// - Walking the AST of each contract (except interfaces)
    /// - Walking file-level (free) functions
    /// - Recording the items found
    ///
    /// Each coverage item contains relevant information to find opcodes corresponding to them: the
    /// source ID the item is in, the source code range of the item, and the contract name the item
    /// is in.
    ///
    /// Note: Source IDs are only unique per compilation job, so report-level source identity must
    /// also include the compiler build ID.
    #[instrument(name = "SourceAnalysis::new", skip_all)]
    pub fn new(data: &SourceFiles, output: &ProjectCompileOutput) -> eyre::Result<Self> {
        let mut resolved_empty_special_functions = Vec::new();
        let mut excluded_counts = Vec::new();
        let mut sourced_items = output.parser().solc().compiler().enter(|compiler| {
            // Type checking resolves member accesses and overrides, which the walk counts by
            // function. Without it they count by name, which is coarser.
            if !compiler.gcx().has_typeck_results() {
                let _ = compiler.analysis();
            }
            let hir_source_ids = Arc::new(
                data.sources
                    .iter()
                    .map(|(&source_id, path)| {
                        let (hir_source_id, _) = compiler.gcx().get_hir_source(path).unwrap();
                        (hir_source_id, source_id)
                    })
                    .collect::<HashMap<_, _>>(),
            );
            resolved_empty_special_functions =
                resolve_empty_special_functions(compiler.gcx(), &hir_source_ids);
            let unique_calls = Arc::new(unique_internal_calls(compiler.gcx()));
            // Sources that the report leaves out, such as libraries and tests, still call the
            // functions of the reported ones.
            let excluded = compiler
                .gcx()
                .hir
                .source_ids()
                .filter(|id| !hir_source_ids.contains_key(id))
                .collect::<Vec<_>>();
            excluded_counts = excluded
                .par_iter()
                .map(|&hir_source_id| {
                    let mut visitor = SourceVisitor::new(
                        u32::MAX,
                        compiler.gcx(),
                        hir_source_ids.clone(),
                        unique_calls.clone(),
                    );
                    visitor.resolve_function_calls(hir_source_id);
                    let functions = visitor.reachable_functions(hir_source_id);
                    (
                        visitor.callee_calls,
                        visitor.member_calls,
                        visitor.value_refs,
                        visitor.call_edges,
                        functions,
                    )
                })
                .collect::<Vec<_>>();
            data.sources
                .par_iter()
                .map(|(&source_id, path)| {
                    let _guard = debug_span!("SourceAnalysis::new::visit", ?path).entered();

                    let (_, source) = compiler.gcx().get_ast_source(path).unwrap();
                    let ast = source.ast.as_ref().unwrap();
                    let (hir_source_id, _) = compiler.gcx().get_hir_source(path).unwrap();

                    let mut visitor = SourceVisitor::new(
                        source_id,
                        compiler.gcx(),
                        hir_source_ids.clone(),
                        unique_calls.clone(),
                    );
                    for item in ast.items.iter() {
                        match &item.kind {
                            // Contracts: walk their functions, dropping test contracts.
                            ItemKind::Contract(contract) => {
                                // Skip interfaces which have no function implementations.
                                if contract.kind.is_interface() {
                                    continue;
                                }

                                let checkpoint = visitor.checkpoint();
                                visitor.visit_contract(contract);
                                if visitor.has_tests(&checkpoint) {
                                    visitor.restore_checkpoint(checkpoint);
                                }
                            }
                            // File-level (free) functions are covered too, not only functions
                            // defined inside a contract. Without this, a file of only free
                            // functions gets no coverage record at all.
                            ItemKind::Function(_) => {
                                // A free function is not scoped to any contract. Clear any scope
                                // left by a previously visited contract so it is attributed at
                                // file level, not as `Contract.freeFn`.
                                visitor.contract_name = Arc::default();
                                let _ = ast::Visit::visit_item(&mut visitor, item);
                            }
                            _ => {}
                        }
                    }

                    // Every source is walked, also one without calls: a reference to a function
                    // that is not a call, as a function pointer's value, runs the function too.
                    visitor.resolve_function_calls(hir_source_id);

                    // Functions of test contracts have no items but still run what they call.
                    let functions = visitor.reachable_functions(hir_source_id);
                    if !visitor.items.is_empty() {
                        visitor.disambiguate_functions();
                        visitor.sort();
                        visitor.push_lines();
                        visitor.sort();
                    }
                    (
                        source_id,
                        visitor.items,
                        visitor.anchor_hints,
                        visitor.branch_kinds,
                        visitor.callee_calls,
                        visitor.member_calls,
                        visitor.value_refs,
                        visitor.call_edges,
                        functions,
                    )
                })
                .collect::<Vec<_>>()
        });

        // Create mapping and merge items.
        sourced_items
            .sort_by_key(|(id, items, ..)| (*id, items.first().map(|i| i.loc.bytes.start)));
        let Some(&(max_idx, ..)) = sourced_items.last() else { return Ok(Self::default()) };
        let len = max_idx + 1;
        let mut all_items = Vec::new();
        let mut anchor_hints = HashMap::default();
        let mut map = vec![(u32::MAX, 0); len as usize];
        let mut branch_kinds = HashMap::default();
        let mut callee_calls = HashMap::<_, (u32, Arc<str>)>::default();
        let mut member_calls = HashMap::<_, u32>::default();
        let mut value_refs = HashMap::<_, u32>::default();
        let mut call_edges = HashMap::<_, Vec<_>>::default();
        let mut functions = HashMap::<Arc<str>, Vec<FunctionKey>>::default();
        let mut merge_counts = |calls: HashMap<_, (u32, Arc<str>)>,
                                members: HashMap<_, u32>,
                                refs: HashMap<_, u32>| {
            for (function, count) in refs {
                *value_refs.entry(function).or_default() += count;
            }
            for (callee, (count, name)) in calls {
                callee_calls.entry(callee).or_insert((0, name)).0 += count;
            }
            for (name, count) in members {
                *member_calls.entry(name).or_default() += count;
            }
        };
        for (calls, members, refs, edges, named) in excluded_counts {
            merge_counts(calls, members, refs);
            for (caller, reference) in edges {
                call_edges.entry(caller).or_default().push(reference);
            }
            for (name, key) in named {
                functions.entry(name).or_default().push(key);
            }
        }
        for (idx, items, hints, branches, calls, members, refs, edges, named) in sourced_items {
            merge_counts(calls, members, refs);
            for (name, key) in named {
                functions.entry(name).or_default().push(key);
            }
            for (caller, callee) in edges {
                call_edges.entry(caller).or_default().push(callee);
            }
            let base = all_items.len() as u32;
            anchor_hints.extend(hints.into_iter().map(|(id, hint)| (base + id as u32, hint)));
            branch_kinds.extend(branches.into_iter().map(|(branch, kind)| ((idx, branch), kind)));
            // Assumes that all `idx` items are consecutive, guaranteed by the sort above.
            let idx = idx as usize;
            if map[idx].0 == u32::MAX {
                map[idx].0 = all_items.len() as u32;
            }
            map[idx].1 += items.len() as u32;
            all_items.extend(items);
        }

        let mut empty_special_functions = HashMap::default();
        let mut contract_empty_special_functions =
            HashMap::<u32, HashMap<Arc<str>, Vec<u32>>>::default();
        for resolved in resolved_empty_special_functions {
            let item_ids = all_items
                .iter()
                .enumerate()
                .filter(|(_, item)| {
                    item.loc.source_id == resolved.function_source_id as usize
                        && item.loc.contract_name == resolved.function_contract_name
                        && item.loc.bytes == resolved.function_bytes
                })
                .map(|(item_id, _)| item_id as u32)
                .collect::<Vec<_>>();
            empty_special_functions
                .extend(item_ids.iter().map(|&item_id| (item_id, resolved.kind)));
            contract_empty_special_functions
                .entry(resolved.contract_source_id)
                .or_default()
                .entry(resolved.contract_name)
                .or_default()
                .extend(item_ids);
        }

        Ok(Self {
            all_items,
            anchor_hints,
            map,
            branch_kinds,
            callee_calls,
            member_calls,
            value_refs,
            call_edges,
            functions,
            empty_special_functions,
            contract_empty_special_functions,
        })
    }

    pub(crate) fn anchor_hints(&self, item_id: u32) -> Option<&AnchorHints> {
        self.anchor_hints.get(&item_id)
    }

    /// Returns how many calls by name in the analyzed sources resolve to the function at `loc`.
    pub(crate) fn callee_calls(&self, loc: &SourceLocation) -> u32 {
        let key = callee_key(loc);
        self.callee_calls.get(&key).map_or(0, |(count, name)| {
            count
                + self.member_calls.get(name).copied().unwrap_or_default()
                + self.value_refs.get(&key).copied().unwrap_or_default()
        })
    }

    /// Returns whether a function named `name` can run the function that holds `loc`, through
    /// calls, references to its value, and the modifiers that functions apply. An overloaded or
    /// virtual name stands for every function with that name, and functions of sources that the
    /// report leaves out take part with their references.
    pub(crate) fn function_reaches(&self, name: &str, loc: &SourceLocation) -> bool {
        let Some(target) = self.function_holding(loc) else { return false };
        let named = self.functions_by_name();
        let starts = named.get(name).cloned().unwrap_or_default();
        self.reaches_function(starts, target, &named)
    }

    /// Returns whether the function with the body that holds the source range can run the
    /// function that holds `loc`, as [`Self::function_reaches`], or `None` when no function holds
    /// the range.
    pub(crate) fn span_reaches(
        &self,
        source: usize,
        bytes: &Range<u32>,
        loc: &SourceLocation,
    ) -> Option<bool> {
        let owner = self
            .functions
            .values()
            .flatten()
            .filter(|key| key.0 == source && key.1 <= bytes.start && key.2 >= bytes.end)
            .min_by_key(|key| key.2 - key.1)
            .copied()?;
        let target = self.function_holding(loc)?;
        Some(self.reaches_function(vec![owner], target, &self.functions_by_name()))
    }

    /// Returns the key of the innermost function item that holds `loc`.
    fn function_holding(&self, loc: &SourceLocation) -> Option<FunctionKey> {
        self.items_for_source(loc.source_id as u32)
            .1
            .iter()
            .filter(|item| matches!(item.kind, CoverageItemKind::Function { .. }))
            .filter(|item| {
                item.loc.bytes.start <= loc.bytes.start && item.loc.bytes.end >= loc.bytes.end
            })
            .min_by_key(|item| item.loc.bytes.len())
            .map(|item| callee_key(&item.loc))
    }

    /// Returns the keys of the functions by name, from the items and from every function with a
    /// body.
    fn functions_by_name(&self) -> HashMap<&str, Vec<FunctionKey>> {
        let mut named = HashMap::<&str, Vec<FunctionKey>>::default();
        for source in 0..self.map.len() {
            for item in self.items_for_source(source as u32).1 {
                if let CoverageItemKind::Function { name } = &item.kind {
                    let name = name.split('.').next().unwrap_or_default();
                    named.entry(name).or_default().push(callee_key(&item.loc));
                }
            }
        }
        for (name, keys) in &self.functions {
            named.entry(name).or_default().extend(keys);
        }
        named
    }

    /// Returns whether any of the `starts` can run the `target`, by the references of functions.
    fn reaches_function(
        &self,
        mut pending: Vec<FunctionKey>,
        target: FunctionKey,
        named: &HashMap<&str, Vec<FunctionKey>>,
    ) -> bool {
        let expand = |references: &[Reference], pending: &mut Vec<FunctionKey>| {
            for reference in references {
                match reference {
                    Reference::Function(function) => pending.push(*function),
                    Reference::Name(name) => {
                        pending.extend(named.get(&**name).into_iter().flatten().copied());
                    }
                }
            }
        };
        expand(self.call_edges.get(&None).map_or(&[], Vec::as_slice), &mut pending);
        let mut seen = FxHashSet::default();
        while let Some(function) = pending.pop() {
            if function == target {
                return true;
            }
            if seen.insert(function) {
                expand(
                    self.call_edges.get(&Some(function)).map_or(&[], Vec::as_slice),
                    &mut pending,
                );
            }
        }
        false
    }

    pub(crate) fn branch_kind(&self, source_id: u32, branch_id: u32) -> Option<&BranchKind> {
        self.branch_kinds.get(&(source_id, branch_id))
    }

    /// Returns all the coverage items.
    pub fn all_items(&self) -> &[CoverageItem] {
        &self.all_items
    }

    /// Returns all the mutable coverage items.
    pub const fn all_items_mut(&mut self) -> &mut Vec<CoverageItem> {
        &mut self.all_items
    }

    /// Returns an iterator over the coverage items and their IDs for the given source.
    pub fn items_for_source_enumerated(
        &self,
        source_id: u32,
    ) -> impl Iterator<Item = (u32, &CoverageItem)> {
        let (base_id, items) = self.items_for_source(source_id);
        items.iter().enumerate().map(move |(idx, item)| (base_id + idx as u32, item))
    }

    /// Returns the base item ID and all the coverage items for the given source.
    pub fn items_for_source(&self, source_id: u32) -> (u32, &[CoverageItem]) {
        let (mut offset, len) = self.map.get(source_id as usize).copied().unwrap_or_default();
        if offset == u32::MAX {
            offset = 0;
        }
        (offset, &self.all_items[offset as usize..][..len as usize])
    }

    /// Returns the coverage item for the given item ID.
    #[inline]
    pub fn get(&self, item_id: u32) -> Option<&CoverageItem> {
        self.all_items.get(item_id as usize)
    }

    pub(crate) fn empty_special_function_kind(
        &self,
        item_id: u32,
    ) -> Option<EmptySpecialFunctionKind> {
        self.empty_special_functions.get(&item_id).copied()
    }

    pub(crate) fn empty_special_function_ids(
        &self,
        source_id: u32,
        contract_name: &str,
    ) -> impl Iterator<Item = u32> + '_ {
        self.contract_empty_special_functions
            .get(&source_id)
            .and_then(|contracts| contracts.get(contract_name))
            .into_iter()
            .flatten()
            .copied()
    }

    /// Creates an analysis of source 0 from `items`, with the given branch kinds by branch ID.
    #[cfg(test)]
    pub(crate) fn for_test(items: Vec<CoverageItem>, branch_kinds: Vec<(u32, BranchKind)>) -> Self {
        Self {
            map: vec![(0, items.len() as u32)],
            all_items: items,
            branch_kinds: branch_kinds.into_iter().map(|(id, kind)| ((0, id), kind)).collect(),
            ..Default::default()
        }
    }

    /// Sets how many calls by name resolve to the function at `loc`.
    #[cfg(test)]
    pub(crate) fn with_callee_calls(mut self, loc: &SourceLocation, calls: u32) -> Self {
        self.callee_calls.insert(callee_key(loc), (calls, Arc::from("")));
        self
    }
}

/// A list of sources from one compiler build.
#[derive(Default)]
pub struct SourceFiles {
    /// The sources keyed by their IDs within the compiler build.
    pub sources: HashMap<u32, PathBuf>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use evm2::interpreter::op as opcode;
    use foundry_compilers::artifacts::sourcemap;
    use foundry_evm_core::ic::IcPcMap;

    fn item(start: u32, line: u32) -> CoverageItem {
        CoverageItem {
            kind: CoverageItemKind::Statement,
            loc: SourceLocation {
                source_id: 0,
                contract_name: "T".into(),
                bytes: start..start + 1,
                lines: line..line + 1,
            },
            anchor_loc: None,
            hits: 0,
        }
    }

    #[test]
    fn hints_follow_sorting_lines_and_checkpoint_reuse() {
        let session = solar::interface::Session::builder()
            .with_buffer_emitter(solar::interface::ColorChoice::Never)
            .build();
        let compiler = solar::sema::Compiler::new(session);
        compiler.enter(|compiler| {
            let mut visitor =
                SourceVisitor::new(0, compiler.gcx(), Default::default(), Default::default());
            visitor.items = vec![item(30, 3), item(10, 1), item(20, 2)];
            visitor.all_lines = vec![3, 1, 2];
            visitor.anchor_hints.insert(
                0,
                AnchorHints { alias_function: Some(item(30, 3).loc), ..Default::default() },
            );
            visitor.anchor_hints.insert(
                2,
                AnchorHints {
                    revert_guard: Some(RevertGuard {
                        condition: item(20, 2).loc,
                        statement: item(20, 2).loc,
                        function: item(20, 2).loc,
                        selector: [1, 2, 3, 4],
                    }),
                    ..Default::default()
                },
            );
            visitor.sort();
            visitor.push_lines();
            visitor.sort();
            assert_eq!(visitor.items.len(), 6);
            assert_eq!(visitor.anchor_hints.len(), 4);
            for (id, covered) in visitor.items.iter().enumerate() {
                match covered.loc.bytes.start {
                    10 => assert!(!visitor.anchor_hints.contains_key(&id)),
                    20 => assert_eq!(
                        visitor.anchor_hints[&id].revert_guard.as_ref().unwrap().condition.bytes,
                        covered.loc.bytes
                    ),
                    30 => assert_eq!(
                        visitor.anchor_hints[&id].alias_function.as_ref().unwrap().bytes,
                        covered.loc.bytes
                    ),
                    _ => unreachable!(),
                }
            }
            // Discarded test contracts must not leave hints on a later item reusing that ID.
            let checkpoint = visitor.checkpoint();
            let reused = visitor.items.len();
            visitor.items.push(item(40, 4));
            visitor.anchor_hints.insert(
                reused,
                AnchorHints { alias_function: Some(item(40, 4).loc), ..Default::default() },
            );
            visitor.restore_checkpoint(checkpoint);
            visitor.items.push(item(50, 5));
            assert!(!visitor.anchor_hints.contains_key(&reused));
            visitor.sort();
            assert_eq!(visitor.anchor_hints.len(), 4);
        });
    }

    #[test]
    fn codeless_if_keeps_shared_revert_recovery() {
        let location = |bytes| SourceLocation { bytes, ..item(0, 1).loc };
        let statement = location(10..40);
        let mut analysis = SourceAnalysis {
            all_items: vec![CoverageItem {
                kind: CoverageItemKind::Branch { branch_id: 0, path_id: 0, is_first_opcode: false },
                loc: statement.clone(),
                anchor_loc: None,
                hits: 0,
            }],
            branch_kinds: [(
                (0, 0),
                BranchKind::If(IfArms {
                    then_arm: location(30..40),
                    else_arm: None,
                    // A nested block ends at the guard; its continuation is outside the block.
                    after: None,
                    then_callees: vec![],
                    else_callees: vec![],
                }),
            )]
            .into_iter()
            .collect(),
            anchor_hints: [(
                0,
                AnchorHints {
                    revert_guard: Some(RevertGuard {
                        condition: location(10..20),
                        statement,
                        function: location(0..100),
                        selector: [0xe3, 0x37, 0x2e, 0x2d],
                    }),
                    ..Default::default()
                },
            )]
            .into_iter()
            .collect(),
            map: vec![(0, 1)],
            ..Default::default()
        };
        let bytecode = [
            opcode::PUSH0,
            opcode::ISZERO,
            opcode::PUSH1,
            7,
            opcode::JUMPI,
            opcode::POP,
            opcode::STOP,
            opcode::JUMPDEST,
            opcode::PUSH4,
            0xe3,
            0x37,
            0x2e,
            0x2d,
            opcode::PUSH0,
            opcode::MSTORE,
            opcode::PUSH1,
            4,
            opcode::PUSH1,
            28,
            opcode::REVERT,
        ];
        let source_map = sourcemap::parse("10:10:0;;;;50:10:0;-1:-1:-1;;;;;;;;").unwrap();
        let ic_pc_map = IcPcMap::new(&bytecode);
        let anchors =
            crate::anchors::find_anchors(&bytecode, &source_map, &ic_pc_map, &analysis, &[]);
        assert_eq!(anchors.anchors.len(), 1);
        assert_eq!(anchors.anchors[0].instruction, 7);
        assert_eq!(anchors.jumps.get(&0), Some(&4));

        analysis.anchor_hints.clear();
        let anchors =
            crate::anchors::find_anchors(&bytecode, &source_map, &ic_pc_map, &analysis, &[]);
        assert!(
            anchors.anchors.is_empty(),
            "an ambiguous arm without recovery evidence stays unanchored"
        );
    }

    #[test]
    fn callee_entry_is_a_fallback_for_codeless_items() {
        let mut analysis = SourceAnalysis::for_test(vec![item(100, 1), item(120, 2)], vec![]);
        let hint = UniqueCallee {
            caller: SourceLocation { bytes: 90..140, ..item(90, 1).loc },
            callee: SourceLocation { bytes: 10..30, ..item(10, 3).loc },
        };
        for id in 0..2 {
            analysis.anchor_hints.insert(
                id,
                AnchorHints { unique_callee: Some(hint.clone()), ..Default::default() },
            );
        }
        let bytecode = [
            opcode::PUSH0,
            opcode::POP,
            opcode::PUSH1,
            6,
            opcode::JUMP,
            opcode::INVALID,
            opcode::JUMPDEST,
            opcode::STOP,
        ];
        let source_map = sourcemap::parse("100:1:0;110:3:0;;;-1:-1:-1;10:20:0;12:1:0").unwrap();
        let ic_pc_map = IcPcMap::new(&bytecode);
        let anchors =
            crate::anchors::find_anchors(&bytecode, &source_map, &ic_pc_map, &analysis, &[]);
        assert_eq!(
            anchors.anchors.iter().map(|a| (a.item_id, a.instruction)).collect::<Vec<_>>(),
            [(0, 0), (1, 6)],
        );
    }

    fn recover(main: &str, support: &str) -> Vec<(String, SourceLocation)> {
        let session = solar::interface::Session::builder()
            .with_buffer_emitter(solar::interface::ColorChoice::Never)
            .build();
        let mut compiler = solar::sema::Compiler::new(session);
        let mut result = Vec::new();
        compiler.enter_mut(|compiler| {
            let mut parsing = compiler.parse();
            for (name, text) in [("Main.sol", main), ("Support.sol", support)] {
                parsing.add_file(
                    compiler
                        .sess()
                        .source_map()
                        .new_source_file(PathBuf::from(name), text.to_owned())
                        .unwrap(),
                );
            }
            parsing.parse();
            assert_eq!(compiler.lower_asts().unwrap(), ControlFlow::Continue(()));
            let gcx = compiler.gcx();
            let main_id = gcx.get_hir_source(PathBuf::from("Main.sol")).unwrap().0;
            let support_id = gcx.get_hir_source(PathBuf::from("Support.sol")).unwrap().0;
            let source_ids = Arc::new([(main_id, 17), (support_id, 29)].into_iter().collect());
            let calls = Arc::new(unique_internal_calls(gcx));
            // Hints belong directly to the call statements created by the ordinary HIR walk.
            let mut visitor = SourceVisitor::new(17, gcx, source_ids, calls.clone());
            let (_, source) = gcx.get_ast_source(PathBuf::from("Main.sol")).unwrap();
            for item in source.ast.as_ref().unwrap().items.iter() {
                match &item.kind {
                    ItemKind::Contract(contract) => visitor.visit_contract(contract),
                    ItemKind::Function(_) => {
                        visitor.contract_name = Arc::default();
                        let _ = ast::Visit::visit_item(&mut visitor, item);
                    }
                    _ => {}
                }
            }
            visitor.resolve_function_calls(main_id);
            let expected = calls
                .keys()
                .filter(|&&call| {
                    gcx.sess.source_map().span_to_source(call).unwrap().file.name
                        == source.file.name
                })
                .count();
            assert_eq!(
                visitor.anchor_hints.values().filter(|hints| hints.unique_callee.is_some()).count(),
                expected
            );
            for (&id, hints) in &visitor.anchor_hints {
                if let Some(hint) = &hints.unique_callee {
                    let item = &visitor.items[id];
                    assert!(matches!(item.kind, CoverageItemKind::Statement));
                    assert!(calls.iter().any(|(&call, &callee)| {
                        let call = gcx.sess.source_map().span_to_source(call).unwrap();
                        let callee = visitor.function_location(gcx.hir.function(callee)).unwrap();
                        call.file.name == source.file.name
                            && call.data == item.loc.bytes()
                            && callee.bytes == hint.callee.bytes
                            && callee.source_id == hint.callee.source_id
                    }));
                    assert_eq!(hint.caller.source_id, item.loc.source_id);
                    assert_eq!(hint.caller.contract_name, item.loc.contract_name);
                    assert!(hint.caller.bytes.start <= item.loc.bytes.start);
                    assert!(hint.caller.bytes.end >= item.loc.bytes.end);
                    result.push((main[item.loc.bytes()].to_owned(), hint.callee.clone()));
                }
            }
        });
        result
    }

    #[test]
    fn unique_calls_preserve_exact_call_and_callee_spans() {
        let target = "function target() internal {}";
        for (extra, eligible) in [
            ("", true),
            ("function twice() public { target(); }", false),
            // No function-typed slot: the extra references alone make this ambiguous.
            ("function reference() public { (true ? target : target)(); }", false),
            ("function take() public { function() internal p = target; }", false),
            ("function raw() public { function() internal p; assembly { p := 42 } p(); }", false),
            ("function arrayPointer() public { function() internal[] memory pointers; }", false),
        ] {
            let main = format!(
                "import './Support.sol'; contract Target {{ {target} function run() external {{ target(); }} {extra} }}"
            );
            let calls = recover(&main, "");
            if eligible {
                assert_eq!(calls.len(), 1);
                assert_eq!(calls[0].0, "target()");
                let location = &calls[0].1;
                assert_eq!(location.source_id, 17);
                assert_eq!(&*location.contract_name, "Target");
                let start = main.find(target).unwrap() as u32;
                assert_eq!(location.bytes, start..start + target.len() as u32);
            } else {
                assert!(calls.is_empty(), "{extra}");
            }
        }
    }

    /// Returns which of the named functions can run the function `target`, as
    /// [`SourceAnalysis::function_reaches`] decides.
    fn reaching(main: &str, target: &str, functions: &[&str]) -> Vec<(String, bool)> {
        let session = solar::interface::Session::builder()
            .with_buffer_emitter(solar::interface::ColorChoice::Never)
            .build();
        let mut compiler = solar::sema::Compiler::new(session);
        let mut result = Vec::new();
        compiler.enter_mut(|compiler| {
            let mut parsing = compiler.parse();
            parsing.add_file(
                compiler
                    .sess()
                    .source_map()
                    .new_source_file(PathBuf::from("Main.sol"), main.to_owned())
                    .unwrap(),
            );
            parsing.parse();
            assert_eq!(compiler.lower_asts().unwrap(), ControlFlow::Continue(()));
            let gcx = compiler.gcx();
            let main_id = gcx.get_hir_source(PathBuf::from("Main.sol")).unwrap().0;
            let source_ids = Arc::new([(main_id, 0)].into_iter().collect());
            let calls = Arc::new(unique_internal_calls(gcx));
            let mut visitor = SourceVisitor::new(0, gcx, source_ids, calls);
            let (_, source) = gcx.get_ast_source(PathBuf::from("Main.sol")).unwrap();
            for item in source.ast.as_ref().unwrap().items.iter() {
                match &item.kind {
                    ItemKind::Contract(contract) => visitor.visit_contract(contract),
                    ItemKind::Function(_) => {
                        visitor.contract_name = Arc::default();
                        let _ = ast::Visit::visit_item(&mut visitor, item);
                    }
                    _ => {}
                }
            }
            visitor.resolve_function_calls(main_id);
            let mut call_edges = HashMap::<_, Vec<_>>::default();
            for (caller, reference) in visitor.call_edges {
                call_edges.entry(caller).or_default().push(reference);
            }
            let analysis = SourceAnalysis {
                map: vec![(0, visitor.items.len() as u32)],
                all_items: visitor.items,
                call_edges,
                ..Default::default()
            };
            let loc = analysis
                .all_items
                .iter()
                .find(|item| matches!(&item.kind, CoverageItemKind::Function { name } if &**name == target))
                .unwrap()
                .loc
                .clone();
            result.extend(
                functions.iter().map(|name| (name.to_string(), analysis.function_reaches(name, &loc))),
            );
        });
        result
    }

    #[test]
    fn function_reach_follows_references() {
        let main = "
            struct S { uint256 n; }
            function shared(S storage s) { s.n += 1; }
            library L { function wrap(S storage s) internal { shared(s); } }
            contract C {
                using L for S;
                S s;
                uint256 public t;
                function target() internal { t += 1; }
                modifier m() { target(); _; }
                function none() external { t += 2; }
                function viaCall() external { target(); }
                function viaPointer() external { function() internal p = target; p(); }
                function viaModifier() external m {}
                function viaLibrary() external { L.wrap(s); }
                function viaBound() external { s.wrap(); }
            }
            abstract contract Base {
                function hook() internal virtual;
                function run() external { hook(); }
            }
            contract Impl is Base {
                uint256 public u;
                function hook() internal override { u += 1; }
            }
        ";
        let functions =
            ["none", "viaCall", "viaPointer", "viaModifier", "viaLibrary", "viaBound", "run"];
        for (target, expected) in [
            ("target", vec!["viaCall", "viaPointer", "viaModifier"]),
            ("shared", vec!["viaLibrary", "viaBound"]),
            ("hook", vec!["run"]),
        ] {
            for (name, reached) in reaching(main, target, &functions) {
                assert_eq!(reached, expected.contains(&name.as_str()), "{name} reaches {target}");
            }
        }
    }

    #[test]
    fn left_out_functions_reach_through_their_references() {
        let hook = CoverageItem {
            kind: CoverageItemKind::Function { name: "_hook".into() },
            loc: SourceLocation {
                source_id: 0,
                contract_name: "Impl".into(),
                bytes: 0..10,
                lines: 1..2,
            },
            anchor_loc: None,
            hits: 0,
        };
        // Functions of a left-out base: `run` calls the abstract `_hook`, `other` does not.
        let run = (usize::MAX, 0, 5);
        let other = (usize::MAX, 10, 15);
        let analysis = SourceAnalysis {
            map: vec![(0, 1)],
            all_items: vec![hook.clone()],
            call_edges: [(Some(run), vec![Reference::Name("_hook".into())])].into_iter().collect(),
            functions: [("run".into(), vec![run]), ("other".into(), vec![other])]
                .into_iter()
                .collect(),
            ..Default::default()
        };
        assert!(analysis.function_reaches("run", &hook.loc));
        assert!(!analysis.function_reaches("other", &hook.loc));
    }

    #[test]
    fn non_virtual_override_is_ineligible() {
        let main = "
            contract Base {
                function run() external { hook(); }
                function hook() internal virtual {}
            }
            contract Impl is Base {
                function direct() external { hook(); }
                function hook() internal override {}
            }
        ";
        assert!(recover(main, "").is_empty());
    }

    #[test]
    fn imported_test_helpers_do_not_disable_unrelated_contracts() {
        let main = "import './Support.sol'; contract Target { function target() internal {} function run() external { target(); } } contract TargetTest is TestBase { function testRun() public { Target t = new Target(); t.run(); } }";
        // Like forge-std's console helper: a function-typed parameter and assembly conversion.
        let support = "abstract contract TestBase { function _castToPure(function(bytes memory) internal view f) internal pure returns (function(bytes memory) internal pure g) { assembly { g := f } } }";
        let calls = recover(main, support);
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].0, "target()");
        assert_eq!(&*calls[0].1.contract_name, "Target");
        assert_eq!(calls[0].1.source_id, 17);
    }

    #[test]
    fn pointer_bails_follow_native_execution_contexts() {
        let pointer =
            "function raw() internal { function() internal p; assembly { p := 42 } p(); }";
        for (prelude, parent, field, run, suffix, support, eligible) in [
            (
                "",
                "",
                "",
                "target();",
                format!("contract Other {{ {pointer} }}"),
                String::new(),
                true,
            ),
            (
                "",
                "is Parent",
                "",
                "target();",
                String::new(),
                format!("contract Parent {{ {pointer} }}"),
                false,
            ),
            (
                "",
                "",
                "",
                "target();",
                format!("contract Derived is Target {{ {pointer} }}"),
                String::new(),
                false,
            ),
            ("", "", "", "target();", String::new(), format!("library Lib {{ {pointer} }}"), true),
            (
                "",
                "",
                "",
                "Lib.raw(); target();",
                String::new(),
                format!("library Lib {{ {pointer} }}"),
                false,
            ),
            (
                "",
                "",
                "",
                "raw(); target();",
                String::new(),
                pointer.replace("function raw() internal", "function raw()"),
                false,
            ),
            (
                "",
                "",
                "",
                "target();",
                String::new(),
                pointer.replace("function raw() internal", "function raw()"),
                true,
            ),
            (
                "",
                "",
                "Callback cb;",
                "target();",
                String::new(),
                "struct Callback { function() internal p; }".to_string(),
                false,
            ),
            (
                "",
                "",
                "",
                "target();",
                String::new(),
                "struct Callback { function() internal p; }".to_string(),
                true,
            ),
            (
                "using {raw} for uint;",
                "",
                "",
                "target();",
                String::new(),
                "function raw(uint self) { function() internal p; assembly { p := 42 } p(); }"
                    .to_string(),
                false,
            ),
        ] {
            let main = format!(
                "import './Support.sol'; {prelude} contract Target {parent} {{ {field} function target() internal {{}} function run() external {{ {run} }} }} {suffix}"
            );
            let calls = recover(&main, &support);
            let start = main.find("function target() internal {}").unwrap() as u32;
            let target = calls
                .iter()
                .find(|(_, location)| location.source_id == 17 && location.bytes.start == start);
            assert_eq!(target.is_some(), eligible, "{main}\n{support}");
            if let Some((call, location)) = target {
                assert_eq!(call, "target()");
                assert_eq!(&*location.contract_name, "Target");
            }
        }
    }
}
