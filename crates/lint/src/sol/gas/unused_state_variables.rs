use super::UnusedStateVariables;
use crate::{
    linter::{LateLintPass, LintContext},
    sol::{Severity, SolLint, analysis::ExprVisitor},
};
use solar::{
    ast::ContractKind,
    sema::{
        Gcx,
        hir::{self, Visit as _},
    },
};
use std::collections::HashSet;

declare_forge_lint!(
    UNUSED_STATE_VARIABLES,
    Severity::Gas,
    "unused-state-variables",
    "state variable is never used"
);

impl<'gcx> LateLintPass<'gcx> for UnusedStateVariables {
    fn check_contract(
        &mut self,
        ctx: &LintContext,
        gcx: Gcx<'gcx>,
        contract: &'gcx hir::Contract<'gcx>,
    ) {
        if contract.kind == ContractKind::Interface {
            return;
        }

        // Functions (including modifier call args) and state variable initializers cover every
        // variable reference in the contract.
        let mut used = HashSet::new();
        let mut collector =
            ExprVisitor { hir: &gcx.hir, f: |expr| used.extend(gcx.resolved_variable(expr)) };
        for func_id in contract.all_functions() {
            let _ = collector.visit_nested_function(func_id);
        }
        for var_id in contract.variables() {
            let _ = collector.visit_nested_var(var_id);
        }

        // Constants and immutables do not occupy storage slots.
        for var_id in contract.variables() {
            let var = gcx.hir.variable(var_id);
            if !var.is_constant() && !var.is_immutable() && !used.contains(&var_id) {
                ctx.emit(&UNUSED_STATE_VARIABLES, var.span);
            }
        }
    }
}
