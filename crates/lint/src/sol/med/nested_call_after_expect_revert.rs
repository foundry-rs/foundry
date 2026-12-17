use super::NestedCallAfterExpectRevert;
use crate::{
    linter::{LateLintPass, LintContext},
    sol::{
        Severity, SolLint,
        analysis::{for_each_child, is_cheatcode_address, stmt_expr, visit_stmts},
    },
};
use solar::{
    interface::Symbol,
    sema::{
        Gcx,
        builtins::Builtin,
        hir::{Expr, ExprKind, Function, Stmt, StmtKind},
        ty::{TyFnKind, TyKind},
    },
};
use std::ops::ControlFlow;

declare_forge_lint!(
    NESTED_CALL_AFTER_EXPECT_REVERT,
    Severity::Med,
    "nested-call-after-expect-revert",
    "`vm.expectRevert` applies to this nested call, not to the outer call"
);

impl<'gcx> LateLintPass<'gcx> for NestedCallAfterExpectRevert {
    fn check_function(&mut self, ctx: &LintContext, gcx: Gcx<'gcx>, func: &'gcx Function<'gcx>) {
        let Some(body) = func.body else { return };
        check_stmts(ctx, gcx, body.stmts);
        let _ = visit_stmts(&gcx.hir, body.stmts, |stmt| {
            match stmt.kind {
                StmtKind::Block(block) | StmtKind::UncheckedBlock(block) => {
                    check_stmts(ctx, gcx, block.stmts)
                }
                StmtKind::Try(stmt) => {
                    for clause in stmt.clauses {
                        check_stmts(ctx, gcx, clause.block.stmts);
                    }
                }
                _ => {}
            }
            ControlFlow::Continue(())
        });
    }
}

fn check_stmts<'gcx>(ctx: &LintContext, gcx: Gcx<'gcx>, stmts: &'gcx [Stmt<'gcx>]) {
    for (i, stmt) in stmts.iter().enumerate() {
        if let StmtKind::Expr(expr) = stmt.kind
            && let Some(cheatcode) = expect_revert(gcx, expr)
            && let ControlFlow::Break(Some(call)) =
                stmts[i + 1..].iter().try_for_each(|stmt| next_call_in_stmt(gcx, stmt))
        {
            ctx.emit_with_msg(
                &NESTED_CALL_AFTER_EXPECT_REVERT,
                call.span,
                format!("`vm.{cheatcode}` applies to this nested call, not to the outer call"),
            );
        }
    }
}

/// The name of the cheatcode if `expr` is a call to `vm.expectRevert` or `vm.expectPartialRevert`.
fn expect_revert(gcx: Gcx<'_>, expr: &Expr<'_>) -> Option<Symbol> {
    let ExprKind::Call(callee, _) = &expr.peel_parens().kind else { return None };
    let ExprKind::Member(receiver, name) = &callee.peel_parens().kind else { return None };
    (matches!(name.as_str(), "expectRevert" | "expectPartialRevert")
        && is_cheatcode_address(gcx, receiver))
    .then_some(name.name)
}

/// Breaks at the call a pending `vm.expectRevert` applies to, with that call if it is nested in
/// another one. Also breaks where control flow makes the next call unknown.
fn next_call_in_stmt<'gcx>(
    gcx: Gcx<'gcx>,
    stmt: &'gcx Stmt<'gcx>,
) -> ControlFlow<Option<&'gcx Expr<'gcx>>> {
    if let Some(expr) = stmt_expr(&gcx.hir, stmt) {
        next_call(gcx, expr, false)?;
    }
    match stmt.kind {
        StmtKind::DeclSingle(_)
        | StmtKind::DeclMulti(..)
        | StmtKind::Emit(_)
        | StmtKind::Expr(_) => ControlFlow::Continue(()),
        _ => ControlFlow::Break(None),
    }
}

/// Like [`next_call_in_stmt`], for `expr`. `nested` is true inside another external call.
fn next_call<'gcx>(
    gcx: Gcx<'gcx>,
    expr: &'gcx Expr<'gcx>,
    nested: bool,
) -> ControlFlow<Option<&'gcx Expr<'gcx>>> {
    let kind = match &expr.kind {
        ExprKind::Call(callee, _) => call_kind(gcx, callee),
        _ => CallKind::None,
    };
    let nested_child = nested || matches!(kind, CallKind::External | CallKind::Cheatcode);
    let mut flow = ControlFlow::Continue(());
    for_each_child(expr, &mut |child| {
        if flow.is_continue() {
            flow = next_call(gcx, child, nested_child);
        }
    });
    flow?;
    match kind {
        CallKind::External => ControlFlow::Break(nested.then_some(expr)),
        // An internal function may itself make the call that is expected to revert.
        CallKind::Internal if !nested => ControlFlow::Break(None),
        _ => ControlFlow::Continue(()),
    }
}

enum CallKind {
    /// Runs in a new call frame, which `vm.expectRevert` applies to.
    External,
    /// A cheatcode, which `vm.expectRevert` skips.
    Cheatcode,
    Internal,
    /// A cast, constructor of a struct or a builtin without a call frame.
    None,
}

fn call_kind<'gcx>(gcx: Gcx<'gcx>, callee: &Expr<'gcx>) -> CallKind {
    let (callee, _) = callee.split_call_options();
    if let ExprKind::Member(receiver, _) = &callee.peel_parens().kind
        && is_cheatcode_address(gcx, receiver)
    {
        return CallKind::Cheatcode;
    }
    if matches!(
        gcx.resolved_builtin(callee),
        Some(
            Builtin::AddressPayableSend
                | Builtin::AddressPayableTransfer
                | Builtin::EcRecover
                | Builtin::Ripemd160
                | Builtin::Sha256
        )
    ) {
        return CallKind::External;
    }
    let Some(TyKind::Fn(function)) = gcx.type_of_expr(callee.id).map(|ty| ty.kind) else {
        return CallKind::None;
    };
    match function.kind() {
        TyFnKind::Internal | TyFnKind::InternalWithSelector => CallKind::Internal,
        TyFnKind::External
        | TyFnKind::DelegateCall
        | TyFnKind::BareCall
        | TyFnKind::BareDelegateCall
        | TyFnKind::BareStaticCall
        | TyFnKind::Creation => CallKind::External,
        TyFnKind::Builtin | TyFnKind::Declaration => CallKind::None,
    }
}
