//! Dependency selection for one batch of `forge test --watch` events.
//!
//! Resolve the current sources on every rerun. Imports can change even if the set of paths
//! stays the same. Never reuse the previous selection when a batch cannot be resolved.

use crate::cmd::test::match_path_glob;
use alloy_primitives::map::{HashMap, HashSet};
use foundry_cli::utils::FoundryPathExt;
use foundry_common::{TestFunctionKind, fs::canonicalize_path};
use foundry_compilers::{
    Graph,
    compilers::multi::{MultiCompilerParsedSource, MultiCompilerParser},
};
use foundry_config::{Config, filter::GlobMatcher, fs_permissions::FsAccessKind};
use solar::{
    ast::{
        ContractKind, Expr, ExprKind, Item, ItemContract, ItemFunction, ItemKind, Visibility,
        visit::Visit,
    },
    interface::Symbol,
};
use std::ops::ControlFlow;
use watchexec_events::{
    Event, Tag,
    filekind::{AccessKind, FileEventKind},
};

/// Returns one literal path glob, or `None` to run the original command.
pub(super) fn affected_tests(config: &Config, events: &[Event]) -> Option<String> {
    if !config.external_compilers.is_empty() || events.iter().any(Event::is_empty) {
        return None;
    }
    let mut changed = HashSet::<_>::default();
    for event in events {
        // Linux reports reads alongside writes in the same batch.
        if event.tags.iter().any(|tag| {
            matches!(tag, Tag::FileEventKind(FileEventKind::Access(AccessKind::Open(_))))
        }) {
            continue;
        }
        for (path, _) in event.paths() {
            if !path.is_sol() {
                // Editors can report swap and backup files alongside a Solidity save.
                // Other missing or hidden paths may be real inputs, including deleted fixtures.
                if let Some(name) = path.file_name().and_then(|name| name.to_str())
                    && let Some((stem, suffix)) = name.rsplit_once(".sol")
                    && (matches!(suffix, "~" | "___jb_tmp___" | "___jb_old___")
                        || (stem.starts_with('.')
                            && matches!(suffix, ".swp" | ".swo" | ".swn" | ".swx")))
                {
                    continue;
                }
                return None;
            }
            changed.insert(canonicalize_path(config.root.join(path)).ok()?);
        }
    }
    if changed.is_empty() {
        return None;
    }

    // Match the source and test roots of an unfiltered test run. Unrelated scripts can
    // use dynamic deployment helpers without affecting any test.
    let paths = config.project_paths();
    let mut sources = paths.read_sources().ok()?;
    sources.extend(paths.read_tests().ok()?);
    let graph = Graph::<MultiCompilerParser>::resolve_sources(&paths, sources).ok()?;
    if graph.nodes.iter().any(|node| {
        !matches!(&node.data, MultiCompilerParsedSource::Solc(data) if data.parse_result.is_ok())
    }) {
        return None;
    }

    let (_, edges) = graph.into_sources();
    if !edges.unresolved_imports().is_empty() || changed.iter().any(|path| !edges.contains(path)) {
        return None;
    }

    // GraphEdges::importers returns only direct importers. Visit each once, including cycles
    // and test files that other tests import.
    let mut pending = changed.iter().map(|path| path.as_path()).collect::<Vec<_>>();
    let mut affected = HashSet::<_>::default();
    while let Some(path) = pending.pop() {
        if affected.insert(path) {
            pending.extend(edges.importers(path));
        }
    }

    let can_read_source =
        changed.iter().any(|path| config.fs_permissions.is_path_allowed(path, FsAccessKind::Read))
            || config.fs_permissions.is_path_allowed(&config.out, FsAccessKind::Read);
    let mut roots = edges.parser().solc().compiler().enter(|compiler| {
        let mut dynamic = DynamicInputs { can_read_source, ..Default::default() };
        let mut roots = Vec::new();
        for source in compiler.sources().iter() {
            let ast = source.ast.as_ref()?;
            if dynamic.visit_source_unit(ast).is_break() {
                return None;
            }
            let path = source.file.name.as_real()?;
            if !affected.contains(path) || !edges.is_input_file(path) {
                continue;
            }

            // Forge also discovers suites outside *.t.sol. Keep possible inherited tests and
            // let the child's ABI filter decide which contracts actually have tests.
            if path.is_sol_test() || ast.items.iter().any(may_contain_tests) {
                roots.push(path.strip_prefix(&config.root).ok()?.to_str()?.to_owned());
            }
        }
        // Follow references across sources and overloads. Remove each name once to break cycles.
        while let Some(name) = dynamic.references.pop() {
            for helper in dynamic.helpers.remove(&name).unwrap_or_default() {
                if dynamic.walk_item_function(helper).is_break() {
                    return None;
                }
            }
        }
        Some(roots)
    })?;
    // Inheritance alone is not evidence that a file contains a test.
    if !roots.iter().any(FoundryPathExt::is_sol_test) {
        return None;
    }
    roots.sort_unstable();
    let pattern = match_path_glob(roots.iter());
    let matcher = pattern.parse::<GlobMatcher>().ok()?;
    roots.iter().all(|path| matcher.is_match(path.as_ref())).then_some(pattern)
}

/// A concrete contract may inherit tests even when it declares none of its own.
fn may_contain_tests(item: &Item<'_>) -> bool {
    let ItemKind::Contract(contract) = &item.kind else { return false };
    contract.kind == ContractKind::Contract
        && (!contract.bases.is_empty()
            || contract
                .body
                .iter()
                .filter_map(Item::name)
                .any(|name| TestFunctionKind::classify(name.as_str(), false, true).is_any_test()))
}

/// Inspect expressions, so declarations in Vm.sol alone do not disable selection.
#[derive(Default)]
struct DynamicInputs<'ast> {
    helpers: HashMap<Symbol, Vec<&'ast ItemFunction<'ast>>>,
    references: Vec<Symbol>,
    can_read_source: bool,
}

impl<'ast> Visit<'ast> for DynamicInputs<'ast> {
    type BreakValue = ();

    fn visit_item_contract(
        &mut self,
        contract: &'ast ItemContract<'ast>,
    ) -> ControlFlow<Self::BreakValue> {
        // Solidity 0.4 constructors can be internal functions named after the contract.
        self.references.push(contract.name.name);
        self.walk_item_contract(contract)
    }

    fn visit_item_function(
        &mut self,
        function: &'ast ItemFunction<'ast>,
    ) -> ControlFlow<Self::BreakValue> {
        // Importing Test.sol brings in unused deployment and file helpers from StdCheats.
        if let Some(name) = function.header.name
            && matches!(
                function.header.visibility(),
                Some(Visibility::Internal | Visibility::Private)
            )
        {
            self.helpers.entry(name.name).or_default().push(function);
            return ControlFlow::Continue(());
        }
        self.walk_item_function(function)
    }

    fn visit_expr(&mut self, expr: &'ast Expr<'ast>) -> ControlFlow<Self::BreakValue> {
        if let ExprKind::Member(_, name) | ExprKind::Ident(name) = &expr.kind {
            match name.as_str() {
                "getCode"
                | "getDeployedCode"
                | "deployCode"
                | "deployCodeTo"
                | "getSelectors"
                | "getArtifactPathByCode"
                | "getArtifactPathByDeployedCode"
                | "ffi"
                | "tryFfi"
                | "ffiBytes"
                | "ffiString"
                | "ffiUint" => return ControlFlow::Break(()),
                "readFile" | "readFileBinary" | "readLine" if self.can_read_source => {
                    return ControlFlow::Break(());
                }
                _ => self.references.push(name.name),
            }
        }
        self.walk_expr(expr)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cmd::watch::tests::path_event;
    use std::{fs, path::Path};

    #[test]
    fn resolves_each_batch_including_cycles_and_remapped_dependencies() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        for path in ["src", "test", "lib/pkg"] {
            fs::create_dir_all(root.join(path)).unwrap();
        }
        fs::write(root.join("lib/pkg/B.sol"), "library B {}").unwrap();
        fs::write(root.join("src/Mid.sol"), r#"import "pkg/B.sol"; import "./Cycle.sol";"#)
            .unwrap();
        fs::write(root.join("src/Cycle.sol"), r#"import "./Mid.sol";"#).unwrap();
        fs::write(root.join("test/A.t.sol"), "contract A {}").unwrap();
        fs::write(root.join("test/B.t.sol"), r#"import "pkg/B.sol";"#).unwrap();
        let mid = root.join("test/Mid,1.t.sol");
        fs::write(&mid, r#"import "../src/Cycle.sol";"#).unwrap();
        fs::write(root.join("remappings.txt"), "pkg/=lib/pkg/\n").unwrap();
        let config = Config::load_with_root(root).unwrap().sanitized();
        let select = |paths: &[&str]| {
            affected_tests(&config, &paths.iter().map(|p| path_event(p)).collect::<Vec<_>>())
                .map(|pattern| pattern.replace('\\', "/"))
        };
        assert_eq!(select(&["test/A.t.sol"]).as_deref(), Some("{test/A.t.sol}"));
        let both = "{test/B.t.sol,test/Mid[,]1.t.sol}";
        assert_eq!(select(&["lib/pkg/B.sol"]).as_deref(), Some(both));
        assert_eq!(
            select(&["src/Mid.sol", "test/B.t.sol", "src/Cycle.sol"]).as_deref(),
            Some(both)
        );
        let matcher = both.parse::<GlobMatcher>().unwrap();
        assert!(matcher.is_match(Path::new("test/Mid,1.t.sol")));
        assert!(!matcher.is_match(Path::new("test/A.t.sol")));

        fs::write(&mid, r#"import "./A.t.sol";"#).unwrap();
        assert_eq!(select(&["lib/pkg/B.sol"]).as_deref(), Some("{test/B.t.sol}"));
        assert_eq!(select(&["test/A.t.sol"]).as_deref(), Some("{test/A.t.sol,test/Mid[,]1.t.sol}"));
        assert_eq!(select(&["src/Cycle.sol"]), None);
        // A nonstandard test contract can inherit the test functions from a fixture.
        fs::write(
            root.join("test/Inherited.sol"),
            r#"import "./A.t.sol"; contract Derived is A {}"#,
        )
        .unwrap();
        assert_eq!(
            select(&["test/A.t.sol"]).as_deref(),
            Some("{test/A.t.sol,test/Inherited.sol,test/Mid[,]1.t.sol}")
        );
        fs::remove_file(&mid).unwrap();
        assert_eq!(select(&["test/Mid,1.t.sol", "test/B.t.sol"]), None);
    }

    #[test]
    fn follows_referenced_helpers_only() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::create_dir(root.join("test")).unwrap();
        fs::create_dir_all(root.join("lib/forge-std/src")).unwrap();
        fs::write(root.join("remappings.txt"), "forge-std/=lib/forge-std/src/\n").unwrap();
        fs::write(
            root.join("lib/forge-std/src/Test.sol"),
            r#"
            abstract contract Test {
                function deployFromArtifact() internal {}
                function deployFromArtifact(string memory path) internal { vm.getCode(path); }
                function load() internal { read(); }
                function read() private { vm.readFile("out/A.json"); }
            }
        "#,
        )
        .unwrap();
        let config = Config::load_with_root(root).unwrap().sanitized();
        let a = path_event("test/A.t.sol");
        fs::write(
            root.join("test/A.t.sol"),
            r#"import "forge-std/Test.sol"; contract A is Test {}"#,
        )
        .unwrap();
        for call in ["", "load();", r#"deployFromArtifact("A");"#] {
            let source = format!(
                r#"
                import "forge-std/Test.sol";
                contract B is Test {{ function testB() public {{ {call} }} }}
            "#
            );
            fs::write(root.join("test/B.t.sol"), source).unwrap();
            let selected = affected_tests(&config, std::slice::from_ref(&a));
            assert_eq!(selected.as_deref(), call.is_empty().then_some("{test/A.t.sol}"), "{call}");
        }
    }

    #[test]
    fn widens_on_unknown_inputs_and_incomplete_graphs() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir(dir.path().join("test")).unwrap();
        let config = Config::with_root(dir.path()).sanitized();
        let test = config.test.join("A.t.sol");
        fs::write(&test, "contract A {}").unwrap();
        let a = path_event("test/A.t.sol");
        fs::write(config.test.join(".A.t.sol.swp"), "").unwrap();
        let mut batch = vec![a.clone()];
        batch.extend(
            [
                "test/.A.t.sol.swp",
                "test/.A.t.sol.swx",
                "test/.A.t.sol.swo",
                "test/.A.t.sol.swn",
                "test/A.t.sol~",
                "test/A.t.sol___jb_tmp___",
                "test/A.t.sol___jb_old___",
            ]
            .map(path_event),
        );
        assert_eq!(affected_tests(&config, &batch).as_deref(), Some("{test/A.t.sol}"));
        for path in ["foundry.toml", "remappings.txt", ".env", "test/data.json", "old.sol"] {
            assert_eq!(affected_tests(&config, &[a.clone(), path_event(path)]), None);
        }
        let other = config.test.join("Other.t.sol");
        for source in [
            r#"import "./missing.sol";"#,
            "contract Broken {",
            r#"contract Base { function Base() internal { vm.getCode("A"); } } contract B is Base {}"#,
            r#"contract D { function test() public { vm.getCode("A.sol"); } }"#,
            "contract D { function test() public { vm.ffi(args); } }",
            "contract D { function test() public { vm.readFile(file); } }",
        ] {
            fs::write(&other, source).unwrap();
            assert_eq!(affected_tests(&config, std::slice::from_ref(&a)), None, "{source}");
        }
        fs::write(&other, "interface Vm { function getCode(string memory path) external; }")
            .unwrap();
        assert!(affected_tests(&config, &[a]).is_some());
    }
}
