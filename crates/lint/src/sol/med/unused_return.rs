use super::UnusedReturn;
use crate::{
    linter::{LateLintPass, LintContext},
    sol::{
        Severity, SolLint,
        analysis::{is_elementary, tuple_elems},
    },
};
use solar::sema::{
    Gcx,
    hir::{Expr, ExprKind, Stmt, StmtKind},
    ty::{TyFnKind, TyKind},
};

declare_forge_lint!(
    UNUSED_RETURN,
    Severity::Med,
    "unused-return",
    "return value of an external call is not used"
);

impl<'gcx> LateLintPass<'gcx> for UnusedReturn {
    fn check_stmt(&mut self, ctx: &LintContext, gcx: Gcx<'gcx>, stmt: &'gcx Stmt<'gcx>) {
        let (call, span) = match stmt.kind {
            StmtKind::Expr(expr) => match expr.peel_parens().kind {
                // `(x, ) = call()` with an ignored slot.
                ExprKind::Assign(lhs, None, rhs)
                    if tuple_elems(lhs).is_some_and(|e| e.iter().any(Option::is_none)) =>
                {
                    (rhs, expr.span)
                }
                _ => (expr, expr.span),
            },
            StmtKind::DeclMulti(vars, expr) if vars.iter().any(Option::is_none) => {
                (expr, expr.span)
            }
            StmtKind::Try(t)
                if t.clauses[0].args.is_empty()
                    || t.clauses[0].args.iter().any(|&v| gcx.hir.variable(v).name.is_none()) =>
            {
                (&t.expr, t.expr.span)
            }
            _ => return,
        };
        if is_unused_return_call(gcx, call) {
            ctx.emit(&UNUSED_RETURN, span);
        }
    }
}

/// True if `expr` is an external call whose selected function has return values, excluding ERC20
/// `transfer`/`transferFrom` member calls (covered by `erc20-unchecked-transfer`).
fn is_unused_return_call<'gcx>(gcx: Gcx<'gcx>, expr: &Expr<'gcx>) -> bool {
    let Some((callee, ..)) = expr.peel_parens().as_call() else { return false };
    let Some(TyKind::Fn(function_ty)) = gcx.type_of_expr(callee.id).map(|ty| ty.kind) else {
        return false;
    };
    if !matches!(function_ty.kind(), TyFnKind::External | TyFnKind::DelegateCall)
        || function_ty.returns.is_empty()
    {
        return false;
    }

    let ExprKind::Member(_, name) = &callee.kind else { return true };
    let Some(fid) = gcx.resolved_function(callee) else { return false };
    let params: &[&str] = match name.as_str() {
        "transfer" => &["address", "uint256"],
        "transferFrom" => &["address", "address", "uint256"],
        _ => return true,
    };
    let f = gcx.hir.function(fid);

    let sig = |vars: &[_], expected: &[&str]| {
        vars.len() == expected.len()
            && vars.iter().zip(expected).all(|(&id, &ty)| is_elementary(&gcx.hir, id, ty))
    };
    !(sig(f.returns, &["bool"]) && sig(f.parameters, params))
}
