use crate::{errors::convert_solar_errors, fs::normalize_path};
use foundry_compilers::{
    ProjectPathsConfig, SourceParser, Updates, apply_updates,
    artifacts::{EvmVersion, SolcLanguage},
    error::Result,
    multi::{MultiCompiler, MultiCompilerInput, MultiCompilerLanguage},
    project::{
        NativeDependencies, NativeDependencyState, Preprocessor, PreprocessorState,
        merge_native_dependencies,
    },
    resolver::{
        Graph,
        parse::{SolData, SolParser},
    },
    solc::{SolcCompiler, SolcVersionedInput},
};
use solar::parse::{ast::Span, interface::SourceMap};
use std::{
    collections::{BTreeSet, HashSet},
    ops::{ControlFlow, Range},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};

mod data;
use data::{collect_preprocessor_data, create_deploy_helpers};

pub use data::is_deploy_helper_path;

mod deps;
use deps::{ConstructorContext, PreprocessorDependencies, remove_bytecode_dependencies};

/// Preprocessor that replaces static bytecode linking in tests and scripts (`new Contract`) with
/// dynamic linkage through (`Vm.create*`).
///
/// This allows for more efficient caching when iterating on tests.
///
/// See <https://github.com/foundry-rs/foundry/pull/10010>.
#[derive(Clone, Debug, Default)]
pub struct DynamicTestLinkingPreprocessor {
    /// Source units that preprocessing changed or generated. Shared by clones.
    rewritten_sources: Arc<Mutex<HashSet<PathBuf>>>,
    /// One warning per compiler job that disabled DTL; printed after a successful compile.
    /// Skipping the print when solc fails avoids duplicating solc's own diagnostics
    /// (see <https://github.com/foundry-rs/foundry/issues/17913>).
    pending_disable_warnings: Arc<Mutex<Vec<String>>>,
}

impl DynamicTestLinkingPreprocessor {
    /// Returns whether preprocessing changed any compiler input.
    pub fn rewrote_sources(&self) -> bool {
        self.rewritten_sources.lock().is_ok_and(|sources| !sources.is_empty())
    }

    /// Returns whether preprocessing changed or generated the given source unit.
    pub fn rewrote_source(&self, source_unit: &Path) -> bool {
        self.rewritten_sources.lock().is_ok_and(|sources| sources.contains(source_unit))
    }

    /// Takes the pending "dynamic test linking disabled" warnings.
    pub fn take_disable_warnings(&self) -> Vec<String> {
        self.pending_disable_warnings
            .lock()
            .map(|mut g| std::mem::take(&mut *g))
            .unwrap_or_default()
    }
}

impl Preprocessor<SolcCompiler> for DynamicTestLinkingPreprocessor {
    fn cache_version(&self) -> u64 {
        16
    }

    fn preprocess(
        &self,
        solc: &SolcCompiler,
        input: &mut SolcVersionedInput,
        paths: &ProjectPathsConfig<SolcLanguage>,
        mocks: &mut HashSet<PathBuf>,
    ) -> Result<()> {
        let source_units = input.input.sources.keys().cloned().collect::<Vec<_>>();
        self.preprocess_with_dependencies(
            solc,
            input,
            paths,
            mocks,
            &mut PreprocessorState::untracked(),
            &source_units,
        )
    }

    #[instrument(name = "DynamicTestLinkingPreprocessor::preprocess", skip_all)]
    fn preprocess_with_dependencies(
        &self,
        solc: &SolcCompiler,
        input: &mut SolcVersionedInput,
        paths: &ProjectPathsConfig<SolcLanguage>,
        mocks: &mut HashSet<PathBuf>,
        preprocessor_state: &mut PreprocessorState,
        source_units: &[PathBuf],
    ) -> Result<()> {
        // Skip if we are not preprocessing any Solidity tests or scripts. Avoids unnecessary AST
        // parsing, and Solar cannot parse Yul.
        if input.input.language != SolcLanguage::Solidity
            || !input.input.sources.iter().any(|(path, _)| paths.is_test_or_script(path))
        {
            trace!("no Solidity tests or scripts to preprocess");
            return Ok(());
        }

        let mut parser_paths = paths.clone();
        parser_paths.include_paths.extend(input.cli_settings.include_paths.iter().cloned());

        // External functions of the generated interface take `memory` parameters, which Solidity
        // supports since 0.6.9. Older sources stay native and can embed any of their imports.
        if input.version < semver::Version::new(0, 6, 9) {
            trace!(version = %input.version, "compiler does not support dynamic test linking");
            track_native_imports(&parser_paths, &input.input.sources, mocks, preprocessor_state);
            return Ok(());
        }

        let constructor_context = ConstructorContext {
            abi_coder_v2: input.version >= semver::Version::new(0, 8, 0),
            // Without an explicit target, preserve native validation rather than guessing the
            // selected compiler's default EVM version.
            supports_create2: input
                .input
                .settings
                .evm_version
                .is_some_and(|version| version >= EvmVersion::Constantinople),
            // A generated free function encodes the constructor arguments.
            supports_free_functions: input.version >= semver::Version::new(0, 7, 1),
        };
        // Avoid the via-IR address-return stack error with uint160, retaining canonical ABI checks.
        // Keep this compatibility workaround scoped to the verified compiler releases.
        // Specific compiler selection normalizes away prerelease metadata in the input version.
        let use_uint160_return = input.input.settings.via_ir == Some(true)
            && input.version.pre.is_empty()
            && !matches!(solc, SolcCompiler::Specific(solc) if !solc.version.pre.is_empty())
            && matches!(
                (input.version.major, input.version.minor, input.version.patch),
                (0, 8, 15..=25)
            );
        let original_sources = input.input.sources.clone();
        let mut updates = Updates::default();
        let mut compiler =
            foundry_compilers::resolver::parse::SolParser::new(parser_paths.with_language_ref())
                .into_compiler();
        // Solc validates the input version; Solar only analyzes deployment dependencies.
        compiler.dcx().set_allowed_diagnostic_codes(["5333".into()]);
        let result = compiler.enter_mut(|compiler| -> solar::interface::Result {
            let mut pcx = compiler.parse();

            // Add the sources into the context.
            // Include all sources in the source map so as to not re-load them from disk, but only
            // parse and preprocess tests and scripts.
            let mut preprocessed_paths = vec![];
            let mut script_paths = HashSet::new();
            let sources = &mut input.input.sources;
            for (path, source) in sources.iter() {
                if let Ok(src_file) = compiler
                    .sess()
                    .source_map()
                    .new_source_file(path.clone(), source.content.as_str())
                    && paths.is_test_or_script(path)
                {
                    pcx.add_file(src_file);
                    if paths.is_script(path) {
                        script_paths.insert(path.clone());
                    }
                    preprocessed_paths.push(path.clone());
                }
            }

            // Parse and preprocess.
            pcx.parse();
            let ControlFlow::Continue(()) = compiler.lower_asts()? else { return Ok(()) };
            compiler.dcx().has_errors()?;
            let gcx = compiler.gcx();
            // Collect tests and scripts dependencies and identify mock contracts.
            // Script paths are passed separately so salted new-expressions are left untouched
            // (Foundry's broadcast redirects native CREATE2 through the deterministic factory,
            // but vm.deployCode runs at a deeper depth and bypasses that redirect).
            let deps = PreprocessorDependencies::new(
                gcx,
                constructor_context,
                &preprocessed_paths,
                &script_paths,
                paths,
                source_units,
                mocks,
                preprocessor_state,
            );
            // Collect data of source contracts referenced in tests and scripts.
            let data = collect_preprocessor_data(
                gcx,
                &deps.referenced_contracts,
                &paths.root,
                source_units,
            );

            // Extend existing sources with preprocessor deploy helper sources. A compiler without
            // free functions can't parse them and doesn't need them, because deployments with
            // constructor arguments stay native there.
            if constructor_context.supports_free_functions {
                sources.extend(create_deploy_helpers(gcx, constructor_context, &data));
            }

            // Generate and apply preprocessor source updates.
            updates =
                remove_bytecode_dependencies(gcx, &deps, &data, &paths.root, use_uint160_return);
            apply_updates(sources, updates.clone());

            Ok(())
        });

        let diagnostics = convert_solar_errors(compiler.dcx());
        if result.is_err() || diagnostics.is_err() {
            let reason = diagnostics.err().map(|err| err.to_string());
            if let Some(err) = &reason {
                warn!(%err, "dynamic test linking analysis failed; using native bytecode");
            } else {
                warn!("dynamic test linking analysis failed; using native bytecode");
            }
            input.input.sources = original_sources;
            let affected = track_native_imports(
                &parser_paths,
                &input.input.sources,
                mocks,
                preprocessor_state,
            );
            if affected > 0 {
                let reason = reason
                    .as_deref()
                    .and_then(solar_error_summary)
                    .unwrap_or_else(|| "Solar analysis failed".to_string());
                // Defer printing until after solc succeeds so a source error is not
                // reported twice (Solar wording here, then solc with a location).
                if let Ok(mut warnings) = self.pending_disable_warnings.lock() {
                    warnings.push(format!(
                        "dynamic test linking disabled for {affected} files: {reason}"
                    ));
                }
            }
        } else {
            // Lets source locations reported by the compiler be mapped back to the files on disk.
            preprocessor_state.record_source_updates(&updates);
            if let Ok(mut rewritten) = self.rewritten_sources.lock() {
                rewritten.extend(
                    input
                        .input
                        .sources
                        .iter()
                        .filter(|(path, source)| original_sources.get(*path) != Some(*source))
                        .map(|(path, _)| path.clone()),
                );
            }
        }

        Ok(())
    }

    fn is_source_context_sensitive(
        &self,
        source: &Path,
        paths: &ProjectPathsConfig<SolcLanguage>,
    ) -> bool {
        // Context changes can alter rewriting eligibility even for previously native deployments.
        paths.is_test_or_script(source)
    }

    fn is_source_context_change_relevant(
        &self,
        previous: &BTreeSet<PathBuf>,
        current: &BTreeSet<PathBuf>,
    ) -> bool {
        // Rewriting reads source units only to require a unique artifact path suffix and to avoid
        // deploy helper path collisions. An added or removed unit affects neither unless it is a
        // helper path or ends with the path of another previous unit, since a cached test can
        // only depend on previous units. An unchanged test cannot reference a new unit without an
        // import change, which invalidates it anyway.
        let is_relevant = |unit: &PathBuf| {
            let mut suffix = unit.components();
            is_deploy_helper_path(unit)
                || std::iter::from_fn(|| suffix.next().map(|_| suffix.as_path()))
                    .any(|suffix| !suffix.as_os_str().is_empty() && previous.contains(suffix))
        };
        current.symmetric_difference(previous).any(is_relevant)
    }
}

impl Preprocessor<MultiCompiler> for DynamicTestLinkingPreprocessor {
    fn cache_version(&self) -> u64 {
        <Self as Preprocessor<SolcCompiler>>::cache_version(self)
    }

    fn preprocess(
        &self,
        compiler: &MultiCompiler,
        input: &mut MultiCompilerInput,
        paths: &ProjectPathsConfig<MultiCompilerLanguage>,
        mocks: &mut HashSet<PathBuf>,
    ) -> Result<()> {
        let source_units = match input {
            MultiCompilerInput::Solc(input) => {
                input.input.sources.keys().cloned().collect::<Vec<_>>()
            }
            _ => Vec::new(),
        };
        self.preprocess_with_dependencies(
            compiler,
            input,
            paths,
            mocks,
            &mut PreprocessorState::untracked(),
            &source_units,
        )
    }

    fn preprocess_with_dependencies(
        &self,
        compiler: &MultiCompiler,
        input: &mut MultiCompilerInput,
        paths: &ProjectPathsConfig<MultiCompilerLanguage>,
        mocks: &mut HashSet<PathBuf>,
        preprocessor_state: &mut PreprocessorState,
        source_units: &[PathBuf],
    ) -> Result<()> {
        // Preprocess only Solc compilers.
        let MultiCompilerInput::Solc(input) = input else { return Ok(()) };

        let Some(solc) = &compiler.solc else { return Ok(()) };

        let paths = paths.clone().with_language::<SolcLanguage>();
        <Self as Preprocessor<SolcCompiler>>::preprocess_with_dependencies(
            self,
            solc,
            input,
            &paths,
            mocks,
            preprocessor_state,
            source_units,
        )
    }

    fn is_source_context_sensitive(
        &self,
        source: &Path,
        paths: &ProjectPathsConfig<MultiCompilerLanguage>,
    ) -> bool {
        <Self as Preprocessor<SolcCompiler>>::is_source_context_sensitive(
            self,
            source,
            paths.with_language_ref(),
        )
    }

    fn is_source_context_change_relevant(
        &self,
        previous: &BTreeSet<PathBuf>,
        current: &BTreeSet<PathBuf>,
    ) -> bool {
        <Self as Preprocessor<SolcCompiler>>::is_source_context_change_relevant(
            self, previous, current,
        )
    }
}

/// Records transitive imports of unmodified tests and scripts, so that they compile again when an
/// import changes. Returns the number of tests and scripts.
fn track_native_imports(
    paths: &ProjectPathsConfig<SolcLanguage>,
    sources: &foundry_compilers::artifacts::Sources,
    mocks: &mut HashSet<PathBuf>,
    preprocessor_state: &mut PreprocessorState,
) -> usize {
    let dependencies = native_import_dependencies(paths, sources);
    let affected = dependencies.len();
    for (path, state) in dependencies {
        if preprocessor_state.update(path.clone(), Some(state)) {
            mocks.remove(&path);
        }
    }
    affected
}

/// Returns transitive imports of unmodified tests and scripts.
fn native_import_dependencies(
    paths: &ProjectPathsConfig<SolcLanguage>,
    sources: &foundry_compilers::artifacts::Sources,
) -> NativeDependencies {
    let Ok(graph) = Graph::<SolParser>::resolve_sources(paths, sources.clone()) else {
        return sources
            .keys()
            .filter(|path| paths.is_test_or_script(path))
            .map(|path| {
                (normalize_path(&paths.root.join(path)), NativeDependencyState::Conservative)
            })
            .collect();
    };

    // Keep conservative invalidation only where import extraction itself is incomplete.
    let mut incomplete = HashSet::new();
    if graph.nodes.iter().any(|node| node.data.parse_result.is_err()) {
        incomplete.extend(
            graph
                .nodes
                .iter()
                .filter(|node| SolData::parse(node.content(), node.path()).parse_result.is_err())
                .map(|node| normalize_path(node.path())),
        );
    }
    let graph_paths = graph.files().keys().cloned().collect::<HashSet<_>>();
    let (_, edges) = graph.into_sources();
    incomplete.extend(edges.unresolved_imports().iter().map(|(_, path)| normalize_path(path)));

    let mut dependencies = NativeDependencies::new();
    for path in sources.keys().filter(|path| paths.is_test_or_script(path)) {
        let graph_path = paths.root.join(path);
        let path = normalize_path(&graph_path);
        let state = if graph_paths.contains(&graph_path) {
            let imports =
                edges.imports(&graph_path).into_iter().map(normalize_path).collect::<BTreeSet<_>>();
            if incomplete.contains(&path) || incomplete.iter().any(|path| imports.contains(path)) {
                NativeDependencyState::Conservative
            } else {
                NativeDependencyState::Known(imports)
            }
        } else {
            NativeDependencyState::Conservative
        };
        merge_native_dependencies(&mut dependencies, NativeDependencies::from([(path, state)]));
    }
    dependencies
}

/// Extracts the first rendered Solar error header without ANSI codes.
fn solar_error_summary(reason: &str) -> Option<String> {
    anstream::adapter::strip_str(reason)
        .to_string()
        .lines()
        .map(str::trim)
        .find(|line| line.starts_with("error:") || line.starts_with("error["))
        .map(str::to_string)
}

/// Returns the range of the given span in the source map.
#[track_caller]
fn span_to_range(source_map: &SourceMap, span: Span) -> Range<usize> {
    source_map.span_to_range(span).unwrap()
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy_primitives::keccak256;
    use foundry_compilers::{
        Compiler, CompilerInput,
        artifacts::Source,
        solc::{Solc, SolcSettings},
    };
    use semver::Version;

    fn input() -> (tempfile::TempDir, ProjectPathsConfig<SolcLanguage>, SolcVersionedInput) {
        let root = tempfile::tempdir().unwrap();
        let paths = ProjectPathsConfig::builder().root(root.path()).build().unwrap();
        let sources = [
            ("src/Dep.sol", "contract Dep {}"),
            ("test/Mock.sol", "import '../src/Dep.sol'; contract Mock is Dep {}"),
            (
                "test/Deploy.sol",
                "import '../src/Dep.sol'; contract Deploy { bytes constant CODE = type(Dep).creationCode; bytes32 constant CODE_HASH = keccak256(type(Dep).creationCode); bytes32 immutable codeHash = keccak256(type(Dep).creationCode); function deploy() public returns (Dep) { return new Dep(); } function native() public pure returns (bytes memory) { return type(Dep).creationCode; } }",
            ),
        ]
        .into_iter()
        .map(|(path, content)| (PathBuf::from(path), Source::new(content)))
        .collect();
        let input = SolcVersionedInput::build(
            sources,
            SolcSettings::default(),
            SolcLanguage::Solidity,
            Version::new(0, 8, 30),
        );
        (root, paths, input)
    }

    fn assert_preprocessed(
        paths: &ProjectPathsConfig<SolcLanguage>,
        input: &SolcVersionedInput,
        mocks: &HashSet<PathBuf>,
    ) {
        let source = &input.input.sources[&PathBuf::from("test/Deploy.sol")].content;
        assert!(!source.contains("return new Dep();"), "eligible deployment was not rewritten");
        assert!(source.contains("type(Dep).creationCode"), "native dependency was lost");
        assert!(
            source.contains("bytes constant CODE = type(Dep).creationCode"),
            "constant creation code was rewritten"
        );
        assert!(
            source.contains("bytes32 constant CODE_HASH = keccak256(type(Dep).creationCode)"),
            "constant creation code hash was rewritten"
        );
        assert!(
            !source.contains("immutable codeHash = keccak256(type(Dep).creationCode)"),
            "constant preservation leaked into the immutable initializer"
        );
        assert!(
            source.contains("immutable codeHash = keccak256(VmContractHelper"),
            "immutable creation code was not rewritten"
        );
        assert!(mocks.contains(&paths.root.join("test/Mock.sol")));
    }

    #[test]
    fn helper_sources_are_stable_across_compiler_jobs() {
        let (_root, paths, mut input) = input();
        input.input.sources = [
            ("src/Dep.sol", "contract Dep { constructor(uint256 value) {} }".to_string()),
            ("test/Deploy.sol", "import '../src/Dep.sol'; contract Deploy { function deploy() public { new Dep(7); } }".to_string()),
        ].into_iter().map(|(path, source)| (PathBuf::from(path), Source::new(source))).collect();
        let mut wider = input.clone();
        // These declarations would also affect collision avoidance if it inspected unrelated files.
        let dep_id = format!("{:x}", keccak256("src/Dep.sol:Dep"));
        let test_id = format!("{:x}", keccak256("test/Deploy.sol:Deploy"));
        wider.input.sources.insert(PathBuf::from("test/AAA.sol"), Source::new(format!(
            "contract Extra {{}} interface VmContractHelper{test_id} {{}} contract DeployHelper{dep_id} {{}} function encodeArgs{dep_id}() pure {{}}"
        )));
        for input in [&mut input, &mut wider] {
            <DynamicTestLinkingPreprocessor as Preprocessor<SolcCompiler>>::preprocess(
                &DynamicTestLinkingPreprocessor::default(),
                &SolcCompiler::default(),
                input,
                &paths,
                &mut HashSet::new(),
            )
            .unwrap();
        }
        for (path, source) in &input.input.sources {
            assert_eq!(source.content, wider.input.sources[path].content, "{path:?}");
        }
    }

    #[test]
    fn direct_solc_preprocess_tracks_mocks_without_cache_context() {
        let (_root, paths, mut input) = input();
        let mut mocks = HashSet::new();
        <DynamicTestLinkingPreprocessor as Preprocessor<SolcCompiler>>::preprocess(
            &DynamicTestLinkingPreprocessor::default(),
            &SolcCompiler::default(),
            &mut input,
            &paths,
            &mut mocks,
        )
        .unwrap();
        assert_preprocessed(&paths, &input, &mocks);
    }

    #[test]
    fn direct_multi_preprocess_tracks_mocks_without_cache_context() {
        let (_root, paths, input) = input();
        let mut input = MultiCompilerInput::Solc(Box::new(input));
        let mut mocks = HashSet::new();
        <DynamicTestLinkingPreprocessor as Preprocessor<MultiCompiler>>::preprocess(
            &DynamicTestLinkingPreprocessor::default(),
            &MultiCompiler::new(Some(SolcCompiler::default()), None).unwrap(),
            &mut input,
            paths.with_language_ref(),
            &mut mocks,
        )
        .unwrap();
        let MultiCompilerInput::Solc(input) = input else { unreachable!() };
        assert_preprocessed(&paths, &input, &mocks);
    }

    #[test]
    fn constructor_abi_context_preserves_source_pragmas_and_version_defaults() {
        for (minor, pragma, native) in [
            (7, "", true),
            (8, "", false),
            (8, "pragma abicoder /* comment */ v1;", true),
            (7, "pragma abicoder v2;", false),
            (7, "pragma experimental ABIEncoderV2;", false),
        ] {
            let (_root, paths, mut input) = input();
            input.version = Version::new(0, minor, 6);
            input.input.sources = [
                ("src/Dep.sol", "contract Dep { constructor(uint256 n) {} }".to_string()),
                ("test/Deploy.sol", format!("{pragma} import '../src/Dep.sol'; contract Deploy {{ function deploy() public {{ new Dep(7); }} }}")),
                // A pragma in another source must not change this source's ABI context.
                ("test/Other.sol", "pragma abicoder v2; import '../src/Dep.sol'; contract Other { function deploy() public { new Dep(7); } }".to_string()),
            ].into_iter().map(|(path, source)| (PathBuf::from(path), Source::new(source))).collect();
            <DynamicTestLinkingPreprocessor as Preprocessor<SolcCompiler>>::preprocess(
                &DynamicTestLinkingPreprocessor::default(),
                &SolcCompiler::default(),
                &mut input,
                &paths,
                &mut HashSet::new(),
            )
            .unwrap();
            let source = &input.input.sources[&PathBuf::from("test/Deploy.sol")].content;
            assert_eq!(source.contains("new Dep(7)"), native, "0.{minor}.6 {pragma}");
            let other = &input.input.sources[&PathBuf::from("test/Other.sol")].content;
            assert!(!other.contains("new Dep(7)"), "unrelated v2 source was not rewritten");
        }
    }

    #[test]
    fn constructor_salt_uses_compiler_evm_target() {
        for (evm_version, native) in [
            (None, true),
            (Some(EvmVersion::Byzantium), true),
            (Some(EvmVersion::Constantinople), false),
            (Some(EvmVersion::Prague), false),
        ] {
            let (_root, paths, mut input) = input();
            input.input.settings.evm_version = evm_version;
            input.input.sources.insert(
                PathBuf::from("test/Deploy.sol"),
                Source::new("pragma abicoder v1; import '../src/Dep.sol'; contract Deploy { function deploy() public { new Dep{salt: bytes32(0)}(); } function plain() public { new Dep(); } }"),
            );
            <DynamicTestLinkingPreprocessor as Preprocessor<SolcCompiler>>::preprocess(
                &DynamicTestLinkingPreprocessor::default(),
                &SolcCompiler::default(),
                &mut input,
                &paths,
                &mut HashSet::new(),
            )
            .unwrap();
            let source = &input.input.sources[&PathBuf::from("test/Deploy.sol")].content;
            assert_eq!(source.contains("new Dep{salt:"), native, "{evm_version:?}");
            assert!(
                !source.contains("new Dep();"),
                "ordinary parameterless CREATE was not rewritten"
            );
        }
    }

    #[test]
    fn constructor_call_options_are_preserved() {
        let (_root, paths, mut input) = input();
        input.input.sources.insert(
            PathBuf::from("src/Dep.sol"),
            Source::new("contract Dep { constructor() payable {} }"),
        );
        input.input.sources.insert(
            PathBuf::from("test/Deploy.sol"),
            Source::new("import '../src/Dep.sol'; contract Deploy { function deploy() public { new Dep{value: 1, salt: bytes32(7)}(); } }"),
        );
        <DynamicTestLinkingPreprocessor as Preprocessor<SolcCompiler>>::preprocess(
            &DynamicTestLinkingPreprocessor::default(),
            &SolcCompiler::default(),
            &mut input,
            &paths,
            &mut HashSet::new(),
        )
        .unwrap();
        let source = &input.input.sources[&PathBuf::from("test/Deploy.sol")].content;
        assert!(!source.contains("new Dep{value:"), "deployment was not rewritten");
        assert!(source.contains("_value: 1"), "value option was not preserved");
        assert!(source.contains("_salt: bytes32(7)"), "salt option was not preserved");
    }

    #[test]
    fn return_data_fallback_follows_helpers_without_disabling_unrelated_contracts() {
        for (helper, declarations, expression) in [
            (
                "function size(uint256) view returns (uint256 n) { assembly { n := returndatasize() } }",
                "import * as R from '../src/Read.sol';",
                "R.size(0)",
            ),
            (
                "function size(uint256) view returns (uint256 n) { assembly { n := returndatasize() } }",
                "import {size} from '../src/Read.sol'; using {size} for uint256;",
                "uint256(0).size()",
            ),
            (
                "function size(uint256) view returns (uint256 n) { assembly { n := returndatasize() } }",
                "import {size as readSize} from '../src/Read.sol'; using {readSize} for uint256;",
                "uint256(0).readSize()",
            ),
            (
                "library R { function size(uint256) internal view returns (uint256 n) { assembly { n := returndatasize() } } }",
                "import {R} from '../src/Read.sol'; using R for uint256;",
                "uint256(0).size()",
            ),
            (
                "library R { function size(uint256) internal view returns (uint256 n) { assembly { n := returndatasize() } } }",
                "import {R} from '../src/Read.sol';",
                "R.size(0)",
            ),
            (
                "library R { function size(uint256) internal pure returns (uint256 n) { assembly { n := returndatasize() } } }",
                "import {R} from '../src/Read.sol';",
                "(R).size(0)",
            ),
            (
                "type Word is uint256; using {size as -} for Word global; function size(Word) pure returns (Word) { uint256 n; assembly { n := returndatasize() } return Word.wrap(n); }",
                "import {Word} from '../src/Read.sol';",
                "Word.unwrap(-Word.wrap(0))",
            ),
            (
                "type Word is uint256; using {size as +} for Word global; function size(Word, Word) pure returns (Word) { uint256 n; assembly { n := returndatasize() } return Word.wrap(n); }",
                "import {Word} from '../src/Read.sol';",
                "Word.unwrap(Word.wrap(0) + Word.wrap(0))",
            ),
        ] {
            let (_root, paths, mut input) = input();
            input.input.sources.insert(PathBuf::from("src/Read.sol"), Source::new(helper));
            let observer = format!(
                "{declarations} import '../src/Dep.sol'; contract Observer {{ function observe() public {{ new Dep(); require({expression} == 0); }} }}"
            );
            let safe = "import '../src/Read.sol'; import '../src/Dep.sol'; contract Safe { function deploy() public { new Dep(); } }";
            input.input.sources.insert(PathBuf::from("test/Observer.sol"), Source::new(&observer));
            input.input.sources.insert(PathBuf::from("test/Safe.sol"), Source::new(safe));
            <DynamicTestLinkingPreprocessor as Preprocessor<SolcCompiler>>::preprocess(
                &DynamicTestLinkingPreprocessor::default(),
                &SolcCompiler::default(),
                &mut input,
                &paths,
                &mut HashSet::new(),
            )
            .unwrap();
            assert_eq!(
                input.input.sources[&PathBuf::from("test/Observer.sol")].content.as_str(),
                observer
            );
            assert_ne!(input.input.sources[&PathBuf::from("test/Safe.sol")].content.as_str(), safe);
        }
    }

    #[test]
    fn return_data_fallback_includes_inherited_observers() {
        assert_return_data_scope_native(
            "abstract contract Base { function make() internal virtual; function observe() public { make(); uint256 n; assembly { n := returndatasize() } require(n == 0); } } contract Derived is Base { function make() internal override { new Dep(); } }",
        );
    }

    #[test]
    fn return_data_fallback_collects_using_before_initializers() {
        assert_return_data_scope_native(
            "library Reader { function size(uint256) internal view returns (uint256 n) { assembly { n := returndatasize() } } } contract Initializer { using Reader for uint256; Dep target = new Dep(); uint256 observed = uint256(0).size(); function observe() public view { require(observed == 0); } }",
        );
    }

    fn assert_return_data_scope_native(declarations: &str) {
        let (_root, paths, mut input) = input();
        let observer = format!("import '../src/Dep.sol'; {declarations}");
        let safe =
            "import '../src/Dep.sol'; contract Safe { function deploy() public { new Dep(); } }";
        input.input.sources.insert(PathBuf::from("test/Observer.sol"), Source::new(&observer));
        input.input.sources.insert(PathBuf::from("test/Safe.sol"), Source::new(safe));
        <DynamicTestLinkingPreprocessor as Preprocessor<SolcCompiler>>::preprocess(
            &DynamicTestLinkingPreprocessor::default(),
            &SolcCompiler::default(),
            &mut input,
            &paths,
            &mut HashSet::new(),
        )
        .unwrap();
        assert_eq!(
            input.input.sources[&PathBuf::from("test/Observer.sol")].content.as_str(),
            observer
        );
        assert_ne!(input.input.sources[&PathBuf::from("test/Safe.sol")].content.as_str(), safe);
    }

    #[test]
    fn return_data_namespace_resolution_selects_exports() {
        for (namespace, expression, native) in [
            ("Read", "R.identity(7)", false),
            ("Read", "R.size(0)", true),
            ("Export", "R.identity(7)", false),
            ("Export", "R.observe(0)", true),
            ("Nested", "R.Inner.identity(7)", false),
            ("Nested", "R.Inner.observe(0)", true),
            ("Read", "R.Reader.identity(7)", false),
            ("Read", "R.Reader.size(0)", true),
            ("Export", "R.Renamed.identity(7)", false),
            ("Export", "R.Renamed.size(0)", true),
        ] {
            let (_root, paths, mut input) = input();
            for (path, source) in [
                (
                    "src/Read.sol",
                    "function identity(uint256 n) pure returns (uint256) { return n; } function size(uint256) view returns (uint256 n) { assembly { n := returndatasize() } } library Reader { function identity(uint256 n) internal pure returns (uint256) { return n; } function size(uint256) internal view returns (uint256 n) { assembly { n := returndatasize() } } }",
                ),
                (
                    "src/Export.sol",
                    "import {size as observe, identity, Reader as Renamed} from './Read.sol';",
                ),
                ("src/Nested.sol", "import * as Inner from './Export.sol';"),
            ] {
                input.input.sources.insert(PathBuf::from(path), Source::new(source));
            }
            let source = format!(
                "import '../src/Dep.sol'; import * as R from '../src/{namespace}.sol'; contract Case {{ function run() public {{ new Dep(); {expression}; }} }}"
            );
            input.input.sources.insert(PathBuf::from("test/Case.sol"), Source::new(&source));
            <DynamicTestLinkingPreprocessor as Preprocessor<SolcCompiler>>::preprocess(
                &DynamicTestLinkingPreprocessor::default(),
                &SolcCompiler::default(),
                &mut input,
                &paths,
                &mut HashSet::new(),
            )
            .unwrap();
            let actual = &input.input.sources[&PathBuf::from("test/Case.sol")].content;
            assert_eq!(actual.contains("new Dep();"), native, "{namespace}: {expression}");
        }
    }

    #[test]
    fn analysis_fallback_tracks_transitive_imports() {
        let (_root, mut paths, mut input) = input();
        paths.remappings.push("dep/=lib/dep/".parse().unwrap());
        input.input.sources = [
            ("lib/dep/Leaf.sol", "contract Leaf {}"),
            ("src/Middle.sol", "import 'dep/Leaf.sol'; contract Middle {}"),
            ("src/Unrelated.sol", "contract Unrelated {}"),
            ("test/Fallback.sol", "import '../src/Middle.sol'; contract Fallback is Missing {}"),
            ("test/Independent.sol", "contract Independent {}"),
            ("script/Deploy.sol", "import '../src/Middle.sol'; contract Deploy {}"),
        ]
        .into_iter()
        .map(|(path, source)| (PathBuf::from(path), Source::new(source)))
        .collect();
        for (path, source) in &input.input.sources {
            let path = paths.root.join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, source.content.as_str()).unwrap();
        }
        let original = input.input.sources.clone();
        let mut mocks = HashSet::from([paths.root.join("test/Fallback.sol")]);
        <DynamicTestLinkingPreprocessor as Preprocessor<SolcCompiler>>::preprocess(
            &DynamicTestLinkingPreprocessor::default(),
            &SolcCompiler::default(),
            &mut input,
            &paths,
            &mut mocks,
        )
        .unwrap();
        assert_eq!(input.input.sources, original);
        assert!(mocks.is_empty());
        let dependencies = native_import_dependencies(&paths, &input.input.sources);
        let imports = BTreeSet::from([
            paths.root.join("src/Middle.sol"),
            paths.root.join("lib/dep/Leaf.sol"),
        ]);
        assert_eq!(
            dependencies,
            NativeDependencies::from([
                (
                    paths.root.join("test/Fallback.sol"),
                    NativeDependencyState::Known(imports.clone())
                ),
                (paths.root.join("script/Deploy.sol"), NativeDependencyState::Known(imports)),
                (
                    paths.root.join("test/Independent.sol"),
                    NativeDependencyState::Known(BTreeSet::new())
                ),
            ])
        );
    }

    #[test]
    fn analysis_fallback_limits_incomplete_imports_to_consumers() {
        let (_root, paths, mut input) = input();
        input.input.sources = [
            ("src/AHealthy.sol", "contract AHealthy {}"),
            (
                "test/Fallback.sol",
                "import /* Solar's regex fallback cannot recover this */ '../src/AHealthy.sol'; contract Fallback { function fail() public { throw; } }",
            ),
            (
                "test/Healthy.sol",
                "import '../src/AHealthy.sol'; contract Healthy is AHealthy {}",
            ),
            ("test/Independent.sol", "contract Independent {}"),
        ]
        .into_iter()
        .map(|(path, source)| (PathBuf::from(path), Source::new(source)))
        .collect();
        for (path, source) in &input.input.sources {
            let path = paths.root.join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, source.content.as_str()).unwrap();
        }
        let dependencies = native_import_dependencies(&paths, &input.input.sources);
        assert_eq!(
            dependencies,
            NativeDependencies::from([
                (paths.root.join("test/Fallback.sol"), NativeDependencyState::Conservative),
                (
                    paths.root.join("test/Healthy.sol"),
                    NativeDependencyState::Known(BTreeSet::from([paths
                        .root
                        .join("src/AHealthy.sol")]))
                ),
                (
                    paths.root.join("test/Independent.sol"),
                    NativeDependencyState::Known(BTreeSet::new())
                ),
            ])
        );
    }

    #[test]
    fn analysis_fallback_merges_normalized_graph_paths() {
        let (_root, mut paths, mut input) = input();
        paths.remappings.push("test/z/:src/=lib/alternate/".parse().unwrap());
        input.input.sources = [
            ("src/Dep.sol", "contract Dep {}"),
            ("lib/alternate/Dep.sol", "contract Dep {}"),
            ("test/A.sol", "import '../src/Dep.sol'; contract A is Dep {}"),
            ("test/z/../A.sol", "import '../src/Dep.sol'; contract A is Dep {}"),
        ]
        .into_iter()
        .map(|(path, source)| (PathBuf::from(path), Source::new(source)))
        .collect();
        for (path, source) in &input.input.sources {
            let path = paths.root.join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, source.content.as_str()).unwrap();
        }
        let dependencies = native_import_dependencies(&paths, &input.input.sources);
        assert_eq!(
            dependencies,
            NativeDependencies::from([(
                paths.root.join("test/A.sol"),
                NativeDependencyState::Known(BTreeSet::from([
                    paths.root.join("src/Dep.sol"),
                    paths.root.join("lib/alternate/Dep.sol")
                ]))
            )])
        );
    }

    #[test]
    fn solar_error_summary_accepts_coded_and_colored_errors() {
        assert_eq!(
            solar_error_summary(
                "solar reported errors:\n\n\u{1b}[1;91merror\u{1b}[0m\u{1b}[1m: boom\u{1b}[0m"
            ),
            Some("error: boom".to_string())
        );
        assert_eq!(
            solar_error_summary("solar reported errors:\n\n\u{1b}[31merror[1234]: boom\u{1b}[0m"),
            Some("error[1234]: boom".to_string())
        );
        assert_eq!(
            solar_error_summary("solar reported errors:\n\nerror: boom"),
            Some("error: boom".to_string())
        );
        assert_eq!(solar_error_summary("solar reported 1 error"), None);
    }

    #[test]
    fn deploy_helper_preserves_target_abi_coder() {
        for (minor, patch, pragma, needs_v2) in [
            (7, 6, "", false),
            (7, 6, "pragma abicoder v2;", true),
            (7, 6, "pragma experimental ABIEncoderV2;", true),
            (8, 0, "", false),
            (8, 37, "", false),
            (8, 37, "pragma abicoder v2;", false),
            (8, 37, "pragma experimental ABIEncoderV2;", false),
            (8, 37, "pragma abicoder v1;", false),
        ] {
            let (_root, paths, mut input) = input();
            input.version = Version::new(0, minor, patch);
            input.input.sources = [
                ("src/Dep.sol", format!("{pragma} contract Dep {{ constructor(uint256 n) {{}} }}")),
                ("test/Deploy.sol", "pragma experimental ABIEncoderV2; import '../src/Dep.sol'; contract Deploy { function deploy() public { new Dep(7); } }".to_string()),
            ].into_iter().map(|(path, source)| (PathBuf::from(path), Source::new(source))).collect();
            <DynamicTestLinkingPreprocessor as Preprocessor<SolcCompiler>>::preprocess(
                &DynamicTestLinkingPreprocessor::default(),
                &SolcCompiler::default(),
                &mut input,
                &paths,
                &mut HashSet::new(),
            )
            .unwrap();
            let helpers = input
                .input
                .sources
                .iter()
                .filter(|(path, _)| is_deploy_helper_path(path))
                .collect::<Vec<_>>();
            assert_eq!(helpers.len(), 1);
            assert_eq!(
                helpers[0].1.content.matches("pragma experimental ABIEncoderV2;").count(),
                usize::from(needs_v2),
                "0.{minor}.{patch} {pragma}"
            );
            let source = &input.input.sources[&PathBuf::from("test/Deploy.sol")].content;
            assert_eq!(source.matches("new Dep(7)").count(), 0);
            assert_eq!(source.matches(".deployCode({").count(), 1);
        }
    }

    #[test]
    fn preprocessor_cache_versions_match() {
        assert_eq!(
            <DynamicTestLinkingPreprocessor as Preprocessor<SolcCompiler>>::cache_version(
                &DynamicTestLinkingPreprocessor::default()
            ),
            <DynamicTestLinkingPreprocessor as Preprocessor<MultiCompiler>>::cache_version(
                &DynamicTestLinkingPreprocessor::default()
            )
        );
    }

    #[test]
    fn uint160_deployment_returns_follow_compiler_settings() {
        for (version, via_ir, specific, workaround) in [
            ("0.8.14", Some(true), false, false),
            ("0.8.15", Some(true), false, true),
            ("0.8.24+commit.e11b9ed9", Some(true), false, true),
            ("0.8.25", Some(true), false, true),
            ("0.8.26", Some(true), false, false),
            ("0.8.24", Some(false), false, false),
            ("0.8.24", None, false, false),
            ("0.8.24-dev", Some(true), false, false),
            ("0.8.24-dev", Some(true), true, false),
            ("0.8.24+commit.e11b9ed9", Some(true), true, true),
        ] {
            let (_root, paths, mut input) = input();
            input.version = version.parse().unwrap();
            input.input.settings.via_ir = via_ir;
            let compiler = if specific {
                let compiler = SolcCompiler::Specific(Solc::new_with_version(
                    paths.root.join("absent-solc"),
                    input.version.clone(),
                ));
                // Compiler selection strips metadata before constructing the versioned input.
                let selected = compiler.available_versions(&SolcLanguage::Solidity).pop().unwrap();
                assert!(selected.as_ref().pre.is_empty());
                let mut settings = SolcSettings::default();
                settings.settings.via_ir = via_ir;
                input = SolcVersionedInput::build(
                    input.input.sources,
                    settings,
                    SolcLanguage::Solidity,
                    selected.as_ref().clone(),
                );
                compiler
            } else {
                SolcCompiler::default()
            };
            <DynamicTestLinkingPreprocessor as Preprocessor<SolcCompiler>>::preprocess(
                &DynamicTestLinkingPreprocessor::default(),
                &compiler,
                &mut input,
                &paths,
                &mut HashSet::new(),
            )
            .unwrap();
            let source = &input.input.sources[&PathBuf::from("test/Deploy.sol")].content;
            assert_eq!(
                source.matches("external returns (uint160);").count(),
                if workaround { 8 } else { 0 },
                "{version}, via_ir={via_ir:?}, specific={specific}"
            );
            assert_eq!(
                source.matches("external returns (address);").count(),
                if workaround { 0 } else { 8 }
            );
            assert_eq!(source.matches("payable(address(").count(), usize::from(workaround));
        }
    }

    #[test]
    fn rewriting_requires_compiler_support() {
        // External functions accept `memory` parameters since 0.6.9, which the generated interface
        // needs, and free functions, which encode constructor arguments, exist since 0.7.1.
        for (version, rewrites, rewrites_arguments) in [
            ("0.4.26", false, false),
            ("0.5.17", false, false),
            ("0.6.8", false, false),
            ("0.6.9", true, false),
            ("0.7.0", true, false),
            ("0.7.1", true, true),
        ] {
            let (_root, paths, mut input) = input();
            input.version = version.parse().unwrap();
            input.input.sources = [
                ("src/Dep.sol", "contract Dep {}"),
                ("src/Args.sol", "contract Args { constructor(uint256 n) public {} }"),
                (
                    "test/Deploy.sol",
                    "pragma experimental ABIEncoderV2; import '../src/Dep.sol'; import '../src/Args.sol'; contract Deploy { function deploy() public returns (bytes memory) { new Dep(); new Args(7); return type(Dep).creationCode; } }",
                ),
            ]
            .into_iter()
            .map(|(path, source)| (PathBuf::from(path), Source::new(source)))
            .collect();
            let original = input.input.sources.clone();
            <DynamicTestLinkingPreprocessor as Preprocessor<SolcCompiler>>::preprocess(
                &DynamicTestLinkingPreprocessor::default(),
                &SolcCompiler::default(),
                &mut input,
                &paths,
                &mut HashSet::new(),
            )
            .unwrap();
            let source = &input.input.sources[&PathBuf::from("test/Deploy.sol")].content;
            assert_eq!(!source.contains("new Dep()"), rewrites, "{version}");
            assert_eq!(!source.contains("type(Dep).creationCode"), rewrites, "{version}");
            assert_eq!(!source.contains("new Args(7)"), rewrites_arguments, "{version}");
            assert_eq!(input.input.sources != original, rewrites, "{version}");
        }
    }

    #[test]
    fn source_context_sensitivity_uses_configured_directories() {
        let root = tempfile::tempdir().unwrap();
        let mut paths = ProjectPathsConfig::builder().root(root.path()).build().unwrap();
        paths.tests = paths.root.join("src/spec");
        paths.scripts = paths.root.join("ops");
        let multi_paths = paths.clone().with_language::<MultiCompilerLanguage>();
        let preprocessor = DynamicTestLinkingPreprocessor::default();
        for (source, expected) in [
            ("src/spec/Helper.sol", true),
            ("ops/Utility.sol", true),
            ("test/Default.t.sol", false),
            ("src/LooksLikeTest.t.sol", false),
            ("lib/Spec.t.sol", false),
        ] {
            let source = paths.root.join(source);
            assert_eq!(
                <DynamicTestLinkingPreprocessor as Preprocessor<SolcCompiler>>::is_source_context_sensitive(
                    &preprocessor, &source, &paths,
                ),
                expected,
                "{}", source.display(),
            );
            assert_eq!(
                <DynamicTestLinkingPreprocessor as Preprocessor<MultiCompiler>>::is_source_context_sensitive(
                    &preprocessor, &source, &multi_paths,
                ),
                expected,
                "{}", source.display(),
            );
        }
    }
}
