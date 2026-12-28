use crate::linter::ProjectSource;
use solar::{
    interface::source_map::FileName,
    sema::{Gcx, hir::SourceId},
};
use std::collections::HashMap;

/// Maps the HIR sources that are user-provided project files to their index in `sources`.
pub fn project_source_indices(
    gcx: Gcx<'_>,
    sources: &[ProjectSource<'_>],
) -> HashMap<SourceId, usize> {
    gcx.hir
        .sources_enumerated()
        .filter_map(|(sid, src)| {
            let FileName::Real(path) = &src.file.name else { return None };
            Some((sid, sources.iter().position(|s| &s.path == path)?))
        })
        .collect()
}
