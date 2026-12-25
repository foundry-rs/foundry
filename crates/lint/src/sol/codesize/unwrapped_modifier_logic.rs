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
        if let Some(suggestion) = snippet(ctx, gcx, func, name.as_str(), before, after) {
            ctx.emit_with_suggestion(
                &UNWRAPPED_MODIFIER_LOGIC,
                func.span.to(func.body_span),
                suggestion,
            );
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

fn snippet<'gcx>(
    ctx: &LintContext,
    gcx: Gcx<'gcx>,
    func: &'gcx Function<'gcx>,
    name: &str,
    before: &'gcx [Stmt<'gcx>],
    after: &'gcx [Stmt<'gcx>],
) -> Option<Suggestion> {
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

    let (mut param_list, mut param_decls) = (Vec::new(), Vec::new());
    for &var_id in func.parameters {
        let var = hir.variable(var_id);
        // Unnamed parameters cannot be forwarded to the helper.
        let Some(ident) = var.name else { continue };
        param_list.push(ident.to_string());
        param_decls.push(ctx.span_to_snippet(var.span)?);
    }
    let (args, param_decls) = (param_list.join(", "), param_decls.join(", "));
    let body_indent = " ".repeat(
        ctx.get_span_indentation(before.first().or(after.first()).map_or(func.span, |s| s.span)),
    );
    let mod_indent = " ".repeat(ctx.get_span_indentation(func.span));
    let (before_suffix, after_suffix) =
        if wrap_before && wrap_after { ("Before", "After") } else { ("", "") };
    let contract = func.contract?;

    // A side that needs wrapping becomes a helper call plus the helper definition; the other side
    // is preserved verbatim so the rewrite never drops statements.
    let side = |stmts: &'gcx [Stmt<'gcx>], wrap: bool, suffix: &str| {
        if !wrap {
            let lines = stmts
                .iter()
                .map(|s| Some(format!("{body_indent}{}", ctx.span_to_snippet(s.span)?)))
                .collect::<Option<Vec<_>>>()?;
            return Some((lines, String::new()));
        }

        // Virtual modifiers and their overrides could introduce the same helper twice.
        // Check file scope as well as inherited items, including private base functions.
        let stem = Ident::from_str(&format!("{name}{suffix}"));
        let helper = format!("_{stem}");
        let ident = Ident::from_str(&helper);
        let conflicts = |item: hir::Item<'_, '_>| {
            // Both `guard` and `guardBefore` could generate `_guardBefore` in the same batch.
            item.name() == Some(ident)
                || (!suffix.is_empty()
                    && matches!(item, hir::Item::Function(f) if f.kind.is_modifier() && f.name == Some(stem)))
        };
        if func.virtual_
            || param_list.contains(&helper)
            || hir
                .contracts_enumerated()
                .filter(|(_, c)| c.linearized_bases.contains(&contract))
                .any(|(id, c)| {
                    gcx.source_path_resolutions(&[ident], c.source, None).is_some()
                        || hir.contract_items(id).any(conflicts)
                })
        {
            return None;
        }
        let mutability = helper_mutability(gcx, stmts)?;
        let body = stmts
            .iter()
            .map(|s| Some(format!("\n{body_indent}{}", ctx.span_to_snippet(s.span)?)))
            .collect::<Option<String>>()?;
        Some((
            vec![format!("{body_indent}{helper}({args});")],
            format!(
                "\n\n{mod_indent}function {helper}({param_decls}) internal{mutability} {{{body}\n{mod_indent}}}"
            ),
        ))
    };
    let (Some((before_lines, before_helper)), Some((after_lines, after_helper))) =
        (side(before, wrap_before, before_suffix), side(after, wrap_after, after_suffix))
    else {
        return Some(Suggestion::example(
            "check helper names and state mutability before extracting modifier logic".into(),
        ));
    };
    let body = before_lines
        .into_iter()
        .chain([format!("{body_indent}_;")])
        .chain(after_lines)
        .collect::<Vec<_>>()
        .join("\n");
    // Keep the original modifier header, including unnamed parameters and overrides.
    let replacement = format!("{{\n{body}\n{mod_indent}}}{before_helper}{after_helper}");
    Some(
        Suggestion::fix(replacement, Applicability::MaybeIncorrect)
            .with_span(func.body_span)
            .with_desc("wrap modifier logic to reduce code size"),
    )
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

/// Infer each side of the placeholder independently. An `emit` writes state even when
/// evaluating its arguments has no side effects.
fn helper_mutability<'gcx>(gcx: Gcx<'gcx>, stmts: &'gcx [Stmt<'gcx>]) -> Option<&'static str> {
    let mut mode = StateMutability::Pure;
    visit_stmts(&gcx.hir, stmts, |stmt| {
        match stmt.kind {
            StmtKind::AssemblyBlock(..) | StmtKind::Switch(_) | StmtKind::Err(_) => {
                return ControlFlow::Break(());
            }
            StmtKind::Emit(_) => mode = StateMutability::NonPayable,
            _ => {
                if let Some(expr) = stmt_expr(&gcx.hir, stmt) {
                    mode = mode.max(gcx.expr_state_mutability(expr));
                }
            }
        }
        ControlFlow::Continue(())
    })
    .continue_value()?;
    match mode {
        StateMutability::Pure => Some(" pure"),
        StateMutability::View => Some(" view"),
        StateMutability::NonPayable => Some(""),
        // A read of `msg.value` can mask writes in the same expression.
        StateMutability::Payable => None,
    }
}
