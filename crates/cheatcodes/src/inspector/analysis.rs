//! Cheatcode information, extracted from the syntactic and semantic analysis of the sources.

use alloy_primitives::map::HashSet;
use foundry_common::fmt::{StructDefinitions, TypeDefMap};
use solar::sema::{self, Compiler, Gcx, hir};
use std::sync::{Arc, OnceLock};
use thiserror::Error;

/// Represents a failure in one of the lazy analysis steps.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum AnalysisError {
    /// Indicates that the resolution of struct definitions failed.
    #[error("unable to resolve struct definitions")]
    StructDefinitionsResolutionFailed,
}

/// Provides cached, on-demand syntactic and semantic analysis of a completed `Compiler` instance.
///
/// This struct acts as a facade over the `Compiler`, offering lazy-loaded analysis for tools like
/// cheatcode inspectors. It assumes the compiler has already completed parsing and lowering.
///
/// # Adding with new analyses types
///
/// To add support for a new type of cached analysis, follow this pattern:
///
/// 1. Add a new `Arc<OnceLock<Result<T, AnalysisError>>>` field to `CheatcodeAnalysis`, where `T`
///    is the type of the data that you are adding support for. The `Arc` shares the cache with the
///    copies of the cheatcode state taken for each test and fuzz run.
///
/// 2. Implement a getter method for the new field. Inside the getter, use
///    `self.field.get_or_init()` to compute and cache the value on the first call.
///
/// 3. Inside the closure passed to `get_or_init()`, create a dedicated visitor to traverse the HIR
///    using `self.compiler.enter_sequential()` and collect the required data. The getter runs on
///    test runner threads, where `enter()` would wait for solar's thread pool and run other tests
///    in the meantime. Do not use parallel HIR iterators there.
///
/// This ensures all analyses remain lazy, efficient, and consistent with the existing design.
#[derive(Clone)]
pub struct CheatcodeAnalysis {
    /// A shared, thread-safe reference to solar's `Compiler` instance.
    pub compiler: Arc<Compiler>,

    /// Cached struct definitions in the sources.
    /// Used to keep field order when parsing JSON values.
    struct_defs: Arc<OnceLock<Result<StructDefinitions, AnalysisError>>>,
}

impl std::fmt::Debug for CheatcodeAnalysis {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CheatcodeAnalysis")
            .field("compiler", &"<compiler>")
            .field("struct_defs", &self.struct_defs)
            .finish()
    }
}

impl CheatcodeAnalysis {
    pub fn new(compiler: Arc<solar::sema::Compiler>) -> Self {
        Self { compiler, struct_defs: Arc::default() }
    }

    /// Lazily initializes and returns the struct definitions.
    pub fn struct_defs(&self) -> Result<&StructDefinitions, &AnalysisError> {
        self.struct_defs
            .get_or_init(|| {
                self.compiler.enter_sequential(|compiler| {
                    let gcx = compiler.gcx();

                    StructDefinitionResolver::new(gcx).process()
                })
            })
            .as_ref()
    }
}

// -- STRUCT DEFINITIONS -------------------------------------------------------

/// Generates a map of all struct definitions from the HIR using the resolved `Ty` system.
struct StructDefinitionResolver<'gcx> {
    gcx: Gcx<'gcx>,
    struct_defs: TypeDefMap,
    /// Structs whose resolution has started. A struct can hold itself through a dynamic array.
    visited: HashSet<hir::StructId>,
}

impl<'gcx> StructDefinitionResolver<'gcx> {
    /// Constructs a new generator.
    pub fn new(gcx: Gcx<'gcx>) -> Self {
        Self { gcx, struct_defs: TypeDefMap::new(), visited: HashSet::default() }
    }

    /// Processes the HIR to generate all the struct definitions.
    pub fn process(mut self) -> Result<StructDefinitions, AnalysisError> {
        for id in self.hir().strukt_ids() {
            self.resolve_struct_definition(id)?;
        }
        Ok(self.struct_defs.into())
    }

    #[inline]
    fn hir(&self) -> &'gcx hir::Hir<'gcx> {
        &self.gcx.hir
    }

    /// The recursive core of the generator. Resolves a single struct and adds it to the cache.
    fn resolve_struct_definition(&mut self, id: hir::StructId) -> Result<(), AnalysisError> {
        let qualified_name = self.get_fully_qualified_name(id);
        if !self.visited.insert(id) || self.struct_defs.contains_key(&qualified_name) {
            return Ok(());
        }

        let hir = self.hir();
        let strukt = hir.strukt(id);
        let mut fields = Vec::with_capacity(strukt.fields.len());

        for &field_id in strukt.fields {
            let var = hir.variable(field_id);
            let name =
                var.name.ok_or(AnalysisError::StructDefinitionsResolutionFailed)?.to_string();
            if let Some(ty_str) = self.ty_to_string(self.gcx.type_of_hir_ty(&var.ty)) {
                fields.push((name, ty_str));
            }
        }

        // Only insert if there are fields, to avoid adding empty entries
        if !fields.is_empty() {
            self.struct_defs.insert(qualified_name, fields);
        }

        Ok(())
    }

    /// Converts a resolved `Ty` into its canonical string representation.
    fn ty_to_string(&mut self, ty: sema::Ty<'gcx>) -> Option<String> {
        let ty = ty.peel_refs();
        let res = match ty.kind {
            sema::ty::TyKind::Elementary(e) => e.to_string(),
            sema::ty::TyKind::Array(ty, size) => {
                let inner_type = self.ty_to_string(ty)?;
                format!("{inner_type}[{size}]")
            }
            sema::ty::TyKind::DynArray(ty) => {
                let inner_type = self.ty_to_string(ty)?;
                format!("{inner_type}[]")
            }
            sema::ty::TyKind::Struct(id) => {
                // Ensure the nested struct is resolved before proceeding.
                self.resolve_struct_definition(id).ok()?;
                self.get_fully_qualified_name(id)
            }
            sema::ty::TyKind::Udvt(ty, _) => self.ty_to_string(ty)?,
            // For now, map enums to `uint8`
            sema::ty::TyKind::Enum(_) => "uint8".to_string(),
            // For now, map contracts to `address`
            sema::ty::TyKind::Contract(_) => "address".to_string(),
            // Explicitly disallow unsupported types
            _ => return None,
        };

        Some(res)
    }

    /// Helper to get the fully qualified name `Contract.Struct`.
    fn get_fully_qualified_name(&self, id: hir::StructId) -> String {
        let hir = self.hir();
        let strukt = hir.strukt(id);
        if let Some(contract_id) = strukt.contract {
            format!("{}.{}", hir.contract(contract_id).name.as_str(), strukt.name.as_str())
        } else {
            strukt.name.as_str().into()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use solar::interface::{Session, source_map::FileName};
    use std::sync::atomic::{AtomicBool, Ordering};

    #[test]
    fn struct_defs_resolve_once_without_running_other_jobs() {
        // With more than one thread, `Session::enter` would go through solar's thread pool.
        let mut compiler = Compiler::new(
            Session::builder().with_buffer_emitter(Default::default()).threads(2).build(),
        );
        compiler
            .enter_mut(|c| -> std::io::Result<()> {
                let mut pcx = c.parse();
                pcx.set_resolve_imports(false);
                pcx.add_file(c.sess().source_map().new_source_file(
                    FileName::Stdin,
                    "contract C { struct S { uint256 b; address a; } }",
                )?);
                pcx.parse();
                let _ = c.lower_asts();
                Ok(())
            })
            .unwrap();
        let analysis = CheatcodeAnalysis::new(Arc::new(compiler));
        let copy = analysis.clone();

        // Resolve on a test runner thread with another job queued, as during `forge test`. The
        // pool's only thread runs this closure, so the job can only run if resolution runs it.
        rayon::ThreadPoolBuilder::new().num_threads(1).build().unwrap().install(|| {
            let ran_other_job = Arc::new(AtomicBool::new(false));
            let flag = ran_other_job.clone();
            rayon::spawn(move || flag.store(true, Ordering::SeqCst));
            let defs = copy.struct_defs().unwrap();
            assert!(!ran_other_job.load(Ordering::SeqCst));
            assert_eq!(
                defs.get("C.S").unwrap().unwrap(),
                [
                    ("b".to_string(), "uint256".to_string()),
                    ("a".to_string(), "address".to_string())
                ]
            );
        });

        // Copies taken before the first resolution share its result.
        assert!(std::ptr::eq(analysis.struct_defs().unwrap(), copy.struct_defs().unwrap()));
    }
}
