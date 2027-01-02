//! Cheatcode information, extracted from the syntactic and semantic analysis of the sources.

use alloy_primitives::{B256, keccak256, map::HashSet};
use foundry_common::fmt::{StructDefinitions, TypeDefMap};
use solar::sema::{self, Compiler, Gcx, hir};
use std::{
    path::{Path, PathBuf},
    sync::{Arc, OnceLock},
};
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

/// Returns the field names of all structs in the lowered sources of `compiler`, for a script.
///
/// `sources` holds the path and the keccak256 hash of each source that solc compiled for the
/// script. Returns `None` unless solar read exactly these sources without an error, as its structs
/// are otherwise not the ones that the script can decode into. Every struct is kept, as the
/// cheatcodes cannot see which one that is. The types of the fields are left out: a script takes
/// their order, and arrays stay encoded as before. `is_library` tells whether a file belongs to a
/// library of the project.
pub fn script_struct_defs(
    compiler: &Compiler,
    sources: &[(PathBuf, B256)],
    is_library: impl Fn(&Path) -> bool,
) -> Option<StructDefinitions> {
    compiler.enter_sequential(|compiler| {
        compiler.dcx().has_errors().ok()?;
        let gcx = compiler.gcx();
        // Pair the files that solar read with `sources` by path. What is left on either side has to
        // be the same content under other names, as solc names a library file that is imported
        // through an include path.
        let files = || gcx.sources.iter().map(|source| &source.file);
        let read = |path: &PathBuf| files().any(|f| f.name.as_real() == Some(path.as_path()));
        let other_files = files()
            .filter(|f| !sources.iter().any(|(path, _)| f.name.as_real() == Some(path.as_path())))
            .map(|f| keccak256(f.src.as_bytes()));
        let other_sources = sources.iter().filter(|(path, _)| !read(path)).map(|(_, hash)| *hash);
        if other_files.collect::<HashSet<_>>() != other_sources.collect() {
            return None;
        }

        let resolver = StructDefinitionResolver::new(gcx);
        let mut defs = TypeDefMap::new();
        for id in gcx.hir.strukt_ids() {
            let names = gcx.hir.strukt(id).fields.iter().map(|&f| gcx.hir.variable(f).name);
            let fields = names.map(|name| Some((name?.to_string(), String::new())));
            let fields = fields.collect::<Option<Vec<_>>>()?;
            // The first struct with the keys of an object gives the order of its fields, and the
            // key decides which one that is. The structs of the project come before those of its
            // libraries, so that a library struct, such as `VmSafe.Rpc` of forge-std, does not
            // override a struct with the same keys that the script declares. In both groups, the
            // structs in alphabetical order come first: a script has always got the fields in that
            // order, so one that declares its struct that way, as documented, keeps its values.
            let alphabetical = fields.is_sorted_by_key(|(name, _)| name);
            let source = &gcx.sources[gcx.hir.strukt(id).source].file;
            let library = source.name.as_real().is_some_and(&is_library);
            let name = resolver.get_fully_qualified_name(id);
            let key = |alphabetical: bool| {
                format!("{}{}{name}", u8::from(library), u8::from(!alphabetical))
            };
            // Structs can share a qualified name, and nothing looks up the key: the first one keeps
            // the name, and a later one gets its index.
            let later = defs.contains_key(&key(true)) || defs.contains_key(&key(false));
            let key = key(alphabetical);
            defs.insert(if later { format!("{key}#{}", id.index()) } else { key }, fields);
        }
        Some(defs.into())
    })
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

    /// Parses and lowers the given sources, as `forge script` does for a target and its imports.
    /// Returns the compiler, and for each source the path and the hash that solc would report.
    fn script_compiler(sources: &[&str]) -> (Compiler, Vec<(PathBuf, B256)>) {
        let mut compiler =
            Compiler::new(Session::builder().with_buffer_emitter(Default::default()).build());
        compiler
            .enter_mut(|c| -> std::io::Result<()> {
                let mut pcx = c.parse();
                pcx.set_resolve_imports(false);
                for (i, source) in sources.iter().enumerate() {
                    let name = FileName::Real(format!("{i}.sol").into());
                    pcx.add_file(c.sess().source_map().new_source_file(name, *source)?);
                }
                pcx.parse();
                let _ = c.lower_asts();
                Ok(())
            })
            .unwrap();
        let hashes = sources.iter().map(keccak256);
        let sources = (0..).map(|i| format!("{i}.sol").into()).zip(hashes).collect();
        (compiler, sources)
    }

    #[test]
    fn script_struct_defs_keep_every_struct_and_field_name() {
        // Nine structs first, so that the second `S` has an index of two digits.
        let fillers = (0..9).map(|i| format!("struct F{i} {{ bool f; }}")).collect::<String>();
        let (compiler, sources) = script_compiler(&[
            fillers.as_str(),
            "struct S { uint256 y; function() external hook; uint256[2] x; }",
            "struct S { mapping(uint256 => uint256) y; S[] x; }",
            // `Y` is before `x` among the keys of a parsed object.
            "contract Z { struct Sorted { bool Y; bool x; } struct Other { bool x; bool Y; } }",
        ]);
        let defs = script_struct_defs(&compiler, &sources, |_| false).unwrap();

        let fields = |fields: &[(String, String)]| {
            fields.iter().map(|(name, ty)| format!("{ty}{name}")).collect::<Vec<_>>()
        };
        // The structs with their fields in alphabetical order are first, whatever their names: the
        // nine `F`, then `Sorted`. The first `S` stays before the second one.
        assert_eq!(
            defs.values().map(fields).skip(9).collect::<Vec<_>>(),
            [vec!["Y", "x"], vec!["y", "hook", "x"], vec!["y", "x"], vec!["x", "Y"]]
        );
    }

    #[test]
    fn script_struct_defs_put_project_structs_before_library_structs() {
        let (compiler, sources) = script_compiler(&[
            "struct S { bool d; bool c; } struct B { bool e; bool f; }",
            "struct S { bool h; bool g; } struct T { bool i; bool j; }",
        ]);
        let is_library = |path: &Path| path == Path::new("0.sol");
        let defs = script_struct_defs(&compiler, &sources, is_library).unwrap();

        // The structs of the project, `T` and the second `S`, are before those of the library,
        // also with a qualified name that the library has too. In both groups, the struct with
        // its fields in alphabetical order is first.
        let names = |fields: &[(String, String)]| fields.iter().map(|f| f.0.clone()).collect();
        assert_eq!(
            defs.values().map(names).collect::<Vec<Vec<_>>>(),
            [["i", "j"], ["h", "g"], ["e", "f"], ["d", "c"]]
        );
    }

    #[test]
    fn script_struct_defs_need_the_compiled_sources_without_errors() {
        for source in [
            // Not parsed.
            "struct Unparsed { uint256 }",
            // Parsed, and reported when lowered.
            "struct Unresolved { Missing[] y; uint256 x; }",
        ] {
            let (compiler, sources) = script_compiler(&["struct S { uint256 x; }", source]);
            assert!(script_struct_defs(&compiler, &sources, |_| false).is_none(), "{source}");
        }

        let (compiler, sources) =
            script_compiler(&["struct S { uint256 x; }", "struct T { bool y; }"]);
        let [first, second] = &sources[..] else { unreachable!() };
        let other = (PathBuf::from("other.sol"), keccak256("struct S { uint256 y; uint256 x; }"));
        // A source counts under its path, also with other content, or under its content.
        let renamed = (PathBuf::from("src/1.sol"), second.1);
        let defs = |sources: &[(PathBuf, B256)]| script_struct_defs(&compiler, sources, |_| false);
        assert!(defs(&[(first.0.clone(), other.1), renamed]).is_some());
        // Solar read a file that was not compiled, missed one, or read another one in its place.
        assert!(defs(&sources[..1]).is_none());
        let more = [first.clone(), second.clone(), other.clone()];
        assert!(defs(&more).is_none());
        assert!(defs(&[first.clone(), other]).is_none());
    }
}
