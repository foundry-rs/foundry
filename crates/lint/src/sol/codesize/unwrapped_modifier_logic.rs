use super::UnwrappedModifierLogic;
use crate::{
    linter::{LateLintPass, LintContext, Suggestion},
    sol::{
        Severity, SolLint,
        analysis::{
            block_outcome, count_placeholders, for_each_lhs_var, referenced_item, stmt_expr,
            visit_stmts, write_target,
        },
    },
};
use solar::{
    ast::{ContractKind, FunctionKind, StateMutability},
    interface::{Ident, diagnostics::Applicability},
    sema::{
        Gcx,
        hir::{self, Expr, ExprKind, Function, ItemId, Stmt, StmtKind, Visit as _},
    },
};
use std::ops::ControlFlow;

declare_forge_lint!(
    UNWRAPPED_MODIFIER_LOGIC,
    Severity::CodeSize,
    "unwrapped-modifier-logic",
    "modifier logic can be wrapped to reduce code size"
);

impl<'gcx> LateLintPass<'gcx> for UnwrappedModifierLogic {
    fn check_function(&mut self, ctx: &LintContext, gcx: Gcx<'gcx>, func: &'gcx Function<'gcx>) {
        let (FunctionKind::Modifier, Some(body), Some(name)) = (func.kind, func.body, func.name)
        else {
            return;
        };
        if block_outcome(gcx, body).can_skip_placeholder() {
            return;
        }
        // Only a single, top-level placeholder can be split around: extracting a placeholder
        // nested in an `if`/loop/`try` into a helper would change behavior.
        if count_placeholders(body.stmts) != 1 {
            return;
        }
        let Some(idx) = body.stmts.iter().position(|s| matches!(s.kind, StmtKind::Placeholder))
        else {
            return;
        };
        let (before, after) = (&body.stmts[..idx], &body.stmts[idx + 1..]);
        let Some(wrap) = wrapping_sides(gcx, func, before, after) else { return };
        if let Some(suggestion) = snippet(ctx, gcx, func, name.as_str(), before, after, wrap) {
            ctx.emit_with_suggestion(
                &UNWRAPPED_MODIFIER_LOGIC,
                func.span.to(func.body_span),
                suggestion,
            );
        } else {
            ctx.emit(&UNWRAPPED_MODIFIER_LOGIC, func.span.to(func.body_span));
        }
    }
}

/// A call to a non-builtin function or to a library function: the only statement cheap enough to
/// leave inline.
fn is_plain_call(gcx: Gcx<'_>, expr: &Expr<'_>) -> bool {
    let ExprKind::Call(callee, ..) = &expr.kind else { return false };
    match &callee.kind {
        ExprKind::Ident(_) => gcx.resolved_builtin(callee).is_none(),
        ExprKind::Member(base, _) => {
            matches!(referenced_item(gcx, base), Some(ItemId::Contract(id))
            if gcx.hir.contract(id).kind == ContractKind::Library)
        }
        _ => false,
    }
}

/// Whether `stmts` should move into a helper: anything but a single plain call requires wrapping.
/// Inline assembly is left alone; its authors know how to manage code size and have a reason to
/// use it in a modifier.
fn requires_wrapping(gcx: Gcx<'_>, stmts: &[Stmt<'_>]) -> bool {
    let (mut calls, mut other) = (0, false);
    for stmt in stmts {
        match &stmt.kind {
            StmtKind::Placeholder => {}
            StmtKind::Expr(expr) if is_plain_call(gcx, expr) => calls += 1,
            StmtKind::AssemblyBlock(..) | StmtKind::Switch(_) | StmtKind::Err(_) => return false,
            _ => other = true,
        }
    }
    other || calls > 1
}

/// Decide which sides can be extracted independently of whether we can suggest an edit.
fn wrapping_sides<'gcx>(
    gcx: Gcx<'gcx>,
    func: &'gcx Function<'gcx>,
    before: &'gcx [Stmt<'gcx>],
    after: &'gcx [Stmt<'gcx>],
) -> Option<(bool, bool)> {
    let hir = &gcx.hir;
    let (wrap_before, wrap_after) = (requires_wrapping(gcx, before), requires_wrapping(gcx, after));
    if !(wrap_before || wrap_after) {
        return None;
    }

    // Extracted helpers only receive the modifier's parameters, so a local declared before the
    // placeholder and used after it, or a parameter mutated before it and read after it (the
    // helper would only mutate its by-value copy), makes the rewrite unsafe. Only top-level
    // declarations matter: nested ones are scoped to their block.
    let mut shared = Vec::new();
    for stmt in before {
        match &stmt.kind {
            StmtKind::DeclSingle(id) => shared.push(*id),
            StmtKind::DeclMulti(ids, _) => shared.extend(ids.iter().flatten()),
            _ => {}
        }
    }
    if wrap_before {
        any_expr(hir, before, |expr| {
            if let Some(lvalue) = write_target(expr) {
                for_each_lhs_var(gcx, lvalue, &mut |v| {
                    if func.parameters.contains(&v) && !shared.contains(&v) {
                        shared.push(v);
                    }
                });
            }
            false
        });
    }
    if any_expr(hir, after, |expr| gcx.resolved_variable(expr).is_some_and(|v| shared.contains(&v)))
    {
        return None;
    }

    Some((wrap_before, wrap_after))
}

fn snippet<'gcx>(
    ctx: &LintContext,
    gcx: Gcx<'gcx>,
    func: &'gcx Function<'gcx>,
    name: &str,
    before: &'gcx [Stmt<'gcx>],
    after: &'gcx [Stmt<'gcx>],
    (wrap_before, wrap_after): (bool, bool),
) -> Option<Suggestion> {
    let hir = &gcx.hir;
    let (mut param_list, mut param_decls) = (Vec::new(), Vec::new());
    for &var_id in func.parameters {
        let var = hir.variable(var_id);
        // Unnamed parameters cannot be forwarded to the helper.
        let Some(ident) = var.name else { continue };
        param_list.push(ident.to_string());
        param_decls.push(ctx.span_to_snippet(var.span)?);
    }
    let (param_list, param_decls) = (param_list.join(", "), param_decls.join(", "));
    let body_indent = " ".repeat(
        ctx.get_span_indentation(before.first().or(after.first()).map_or(func.span, |s| s.span)),
    );
    let mod_indent = " ".repeat(ctx.get_span_indentation(func.span));

    // An internal helper is also visible in derived contracts.
    let contract = func.contract?;
    let scopes = hir
        .contracts_enumerated()
        .filter(|(_, c)| c.linearized_bases.contains(&contract))
        .collect::<Vec<_>>();
    let items = scopes.iter().flat_map(|&(id, _)| hir.contract_items(id));
    // Keep short names unless they could be generated by another modifier in the same
    // batch, e.g. guardBefore, guardBeforeBase (virtual) or guard_ (a name conflict).
    let mut tails = items.clone().filter_map(|item| match item {
        hir::Item::Function(f) if f.kind.is_modifier() => name.strip_prefix(f.name?.as_str()),
        _ => None,
    });
    let split = wrap_before && wrap_after
        || func.virtual_
        || tails.any(|s| s.starts_with("Before") || s.starts_with("After") || s.starts_with('_'));
    let (before_suffix, after_suffix) = if split { ("Before", "After") } else { ("", "") };
    let owner = if func.virtual_ { hir.contract(contract).name.as_str() } else { "" };
    let params = func.parameters.iter().map(|&id| hir.item(id));
    let taken = |ident| {
        items.clone().chain(params.clone()).any(|item| item.name() == Some(ident))
            || scopes
                .iter()
                .any(|(_, c)| gcx.source_path_resolutions(&[ident], c.source, None).is_some())
    };

    // A side that needs wrapping becomes a helper call plus the helper definition; the other side
    // is preserved verbatim so the rewrite never drops statements.
    let side = |stmts: &'gcx [Stmt<'gcx>], wrap: bool, suffix: &str| {
        if !wrap {
            let lines = stmts
                .iter()
                .map(|s| Some(format!("{body_indent}{}", ctx.span_to_snippet(s.span)?)))
                .collect::<Option<_>>()?;
            return Some((lines, String::new()));
        }
        let mutability = helper_mutability(gcx, stmts)?;
        let mut helper = format!("_{name}{suffix}{owner}");
        while taken(Ident::from_str(&helper)) {
            helper.push('_');
        }
        let body = stmts
            .iter()
            .map(|s| Some(format!("\n{body_indent}{}", ctx.span_to_snippet(s.span)?)))
            .collect::<Option<String>>()?;
        Some((
            vec![format!("{body_indent}{helper}({param_list});")],
            format!(
                "\n\n{mod_indent}function {helper}({param_decls}) internal{mutability} {{{body}\n{mod_indent}}}"
            ),
        ))
    };
    let (before_lines, before_helper) = side(before, wrap_before, before_suffix)?;
    let (after_lines, after_helper) = side(after, wrap_after, after_suffix)?;
    let body = before_lines
        .into_iter()
        .chain([format!("{body_indent}_;")])
        .chain(after_lines)
        .collect::<Vec<_>>()
        .join("\n");
    // Keep unnamed parameters, virtual/override specifiers and any trailing line comment.
    let header = ctx.span_to_snippet(func.span.until(func.body_span))?;
    let replacement = format!("{header}{{\n{body}\n{mod_indent}}}{before_helper}{after_helper}");
    Some(
        Suggestion::fix(replacement, Applicability::MaybeIncorrect)
            .with_desc("wrap modifier logic to reduce code size"),
    )
}

/// Infer mutability per helper. Solar checks expressions, but `emit` itself writes state.
fn helper_mutability<'gcx>(gcx: Gcx<'gcx>, stmts: &'gcx [Stmt<'gcx>]) -> Option<&'static str> {
    let mut effect = StateMutability::Pure;
    visit_stmts(&gcx.hir, stmts, |stmt| {
        if matches!(stmt.kind, StmtKind::AssemblyBlock(..)) {
            return ControlFlow::Break(());
        } else if matches!(stmt.kind, StmtKind::Emit(_)) {
            effect = StateMutability::NonPayable;
        } else if let Some(expr) = stmt_expr(&gcx.hir, stmt) {
            effect = effect.max(gcx.expr_state_mutability(expr));
        }
        ControlFlow::Continue(())
    })
    .continue_value()?;
    match effect {
        StateMutability::Pure => Some(" pure"),
        StateMutability::View => Some(" view"),
        StateMutability::NonPayable => Some(""),
        StateMutability::Payable => None,
    }
}

/// Visits every expression under `stmts`, stopping as soon as `f` returns `true`.
fn any_expr<'gcx>(
    hir: &'gcx hir::Hir<'gcx>,
    stmts: &'gcx [Stmt<'gcx>],
    f: impl FnMut(&'gcx Expr<'gcx>) -> bool,
) -> bool {
    let mut finder = ExprFinder { hir, f };
    stmts.iter().any(|stmt| finder.visit_stmt(stmt).is_break())
}

struct ExprFinder<'gcx, F> {
    hir: &'gcx hir::Hir<'gcx>,
    f: F,
}

impl<'gcx, F: FnMut(&'gcx Expr<'gcx>) -> bool> hir::Visit<'gcx> for ExprFinder<'gcx, F> {
    type BreakValue = ();

    fn hir(&self) -> &'gcx hir::Hir<'gcx> {
        self.hir
    }

    fn visit_expr(&mut self, expr: &'gcx Expr<'gcx>) -> ControlFlow<()> {
        if (self.f)(expr) {
            return ControlFlow::Break(());
        }
        self.walk_expr(expr)
    }
}
