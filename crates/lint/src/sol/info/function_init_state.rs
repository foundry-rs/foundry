use super::FunctionInitState;
use crate::{
    linter::{LateLintPass, LintContext},
    sol::{Severity, SolLint, analysis::ExprVisitor},
};
use solar::{
    ast::StateMutability,
    sema::{
        Gcx,
        hir::{ContractId, Expr, Visit},
    },
};

declare_forge_lint!(
    FUNCTION_INIT_STATE,
    Severity::Info,
    "function-init-state",
    "state variable initializer depends on a non-pure function or another state variable"
);

impl<'gcx> LateLintPass<'gcx> for FunctionInitState {
    fn check_nested_contract(&mut self, ctx: &LintContext, gcx: Gcx<'gcx>, id: ContractId) {
        // State variable initializers run at construction, before the constructor body, in
        // base-to-derived order: reading another non-constant state variable or calling a
        // non-pure function there observes that partial state. Constants are fixed at compile
        // time, so both constant declarations and references to constants are fine.
        let contract = gcx.hir.contract(id);
        for item_id in contract.items {
            let Some(variable) = item_id.as_variable().map(|v| gcx.hir.variable(v)) else {
                continue;
            };
            if variable.is_state_variable()
                && !variable.is_constant()
                && let Some(initializer) = variable.initializer
            {
                let mut found = false;
                let mut finder =
                    ExprVisitor { hir: &gcx.hir, f: |expr| found |= is_impure_ref(gcx, expr) };
                let _ = finder.visit_expr(initializer);
                if found {
                    ctx.emit(&FUNCTION_INIT_STATE, variable.span);
                }
            }
        }
    }
}

/// A reference to a non-constant state variable or a non-pure function. Treat a synthesized
/// getter as a read of its variable so a public constant stays fine.
fn is_impure_ref(gcx: Gcx<'_>, expr: &Expr<'_>) -> bool {
    let is_state_read = |id| {
        let variable = gcx.hir.variable(id);
        variable.is_state_variable() && !variable.is_constant()
    };
    if let Some(id) = gcx.resolved_variable(expr) {
        return is_state_read(id);
    }
    gcx.resolved_function(expr).is_some_and(|id| {
        let function = gcx.hir.function(id);
        match function.gettee {
            Some(id) => is_state_read(id),
            None => function.state_mutability != StateMutability::Pure,
        }
    })
}
