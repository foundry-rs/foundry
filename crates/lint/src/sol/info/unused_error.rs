use crate::{
    linter::{Lint, ProjectLintEmitter, ProjectLintPass, ProjectSource},
    sol::{
        Severity, SolLint,
        analysis::{ExprVisitor, project_source_indices},
        info::UnusedError,
    },
};
use solar::{
    ast::ContractKind,
    sema::hir::{self, Visit as _},
};
use std::collections::HashSet;

declare_forge_lint!(UNUSED_ERROR, Severity::Info, "unused-error", "custom error is never used");

impl<'ast> ProjectLintPass<'ast> for UnusedError {
    fn check_project(&mut self, ctx: &ProjectLintEmitter<'_, '_>, sources: &[ProjectSource<'ast>]) {
        if !ctx.is_lint_enabled(UNUSED_ERROR.id()) {
            return;
        }
        let gcx = ctx.gcx();

        // Only errors declared in user-provided files are reported, while uses are collected
        // across the whole unit, so an error declared here and reverted in a dependency (or the
        // other way around) is attributed correctly.
        let input_source_idx = project_source_indices(gcx, sources);
        if input_source_idx.is_empty() {
            return;
        }

        let mut used = HashSet::new();
        let mut collector = ExprVisitor {
            hir: &gcx.hir,
            f: |expr| {
                if let Some(hir::Res::Item(hir::ItemId::Error(error_id))) = gcx.resolved_expr(expr)
                {
                    used.insert(error_id);
                }
            },
        };
        for source_id in gcx.hir.source_ids() {
            let _ = collector.visit_nested_source(source_id);
        }

        for error_id in gcx.hir.error_ids() {
            let error = gcx.hir.error(error_id);
            let Some(&src_idx) = input_source_idx.get(&error.source) else { continue };
            // Errors declared in interfaces and abstract contracts are ABI surface meant for
            // implementers and off-chain consumers, which may live outside the compiled sources.
            let abi_surface = error.contract.is_some_and(|id| {
                matches!(
                    gcx.hir.contract(id).kind,
                    ContractKind::Interface | ContractKind::AbstractContract
                )
            });
            if !abi_surface && !used.contains(&error_id) {
                ctx.emit(&sources[src_idx], &UNUSED_ERROR, error.span);
            }
        }
    }
}
