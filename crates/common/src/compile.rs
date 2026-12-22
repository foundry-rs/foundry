//! Support for compiling [foundry_compilers::Project]

use crate::{
    TestFunctionExt,
    external_compiler::{ExternalCompilation, is_builtin_compiler_source},
    fs::canonicalize_path,
    preprocessor::DynamicTestLinkingPreprocessor,
    shell,
    term::SpinnerReporter,
};
use alloy_json_abi::JsonAbi;
use comfy_table::{
    Cell, Color, Table,
    presets::{ASCII_FULL, ASCII_MARKDOWN},
};
use evm2::{
    SpecId,
    constants::{
        MAX_CODE_SIZE, MAX_CODE_SIZE_AMSTERDAM, MAX_INITCODE_SIZE, MAX_INITCODE_SIZE_AMSTERDAM,
    },
};
use eyre::{OptionExt, Result, WrapErr};
use foundry_block_explorers::contract::Metadata;
use foundry_compilers::{
    Artifact, ConfigurableArtifacts, Graph, Project, ProjectBuilder, ProjectCompileOutput,
    ProjectPathsConfig, SolcConfig,
    artifacts::{
        BytecodeObject, Contract, Error as SolcError, Metadata as SolcMetadata,
        SecondarySourceLocation, Severity, Source,
        output_selection::{ContractOutputSelection, OutputSelection},
        remappings::{RelativeRemapping, Remapping},
    },
    compilers::{
        CompilationError, Compiler,
        solc::{Solc, SolcCompiler},
    },
    error::SolcError as CompilerError,
    info::ContractInfo as CompilerContractInfo,
    multi::{MultiCompiler, MultiCompilerError, MultiCompilerParser, MultiCompilerSettings},
    project::Preprocessor,
    report::{BasicStdoutReporter, NoReporter, Report},
    solc::SolcSettings,
};
use foundry_config::{Config, INTERNAL_CALL_OUTPUT, providers::dependency_library_paths};
use itertools::Itertools;
use num_format::{Locale, ToFormattedString};
use path_slash::PathExt;
use semver::Version;
use solar::{
    ast::{Arena, ContractKind, ItemKind},
    interface::{Session, source_map::FileName},
    parse::Parser,
};
use std::{
    any::Any,
    borrow::Borrow,
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    fmt::Display,
    io::IsTerminal,
    path::{Component, Path, PathBuf},
    str::FromStr,
    sync::Arc,
    time::Instant,
};

/// A Solar compiler instance, to grant syntactic and semantic analysis capabilities.
pub type Analysis = Arc<solar::sema::Compiler>;

/// Builder type to configure how to compile a project.
///
/// This is merely a wrapper for [`Project::compile()`] which also prints to stdout depending on its
/// settings.
#[must_use = "ProjectCompiler does nothing unless you call a `compile*` method"]
pub struct ProjectCompiler {
    /// The root of the project.
    project_root: PathBuf,

    /// Whether to also print contract names.
    print_names: Option<bool>,

    /// Whether to also print contract sizes.
    print_sizes: Option<bool>,

    /// Whether to print anything at all. Overrides other `print` options.
    quiet: Option<bool>,

    /// Whether to print the resolved settings for each compiler invocation.
    print_compiler_settings: bool,

    /// Whether to bail on compiler errors.
    bail: Option<bool>,

    /// Whether to ignore the contract initcode size limit introduced by EIP-3860.
    ignore_eip_3860: bool,

    /// Contract size limits used when reporting compiled contract sizes.
    size_limits: ContractSizeLimits,

    /// Extra files to include, that are not necessarily in the project's source directory.
    files: Vec<PathBuf>,

    /// Whether an empty file selection should compile no built-in sources.
    allow_empty: bool,

    /// Preferred compiler versions for selected input paths in this compilation.
    input_versions: HashMap<PathBuf, Version>,

    /// Complete source roots to retry if filtering changed Solidity's inheritance ordering.
    source_order_fallback: Vec<PathBuf>,

    /// Paths used by external adapters to select compiler-native build units.
    selected_paths: Vec<PathBuf>,

    /// Whether to compile with dynamic linking tests and scripts.
    dynamic_test_linking: bool,

    /// Whether compiled contracts may depend on externally linked Solidity libraries.
    allow_linked_libraries: bool,

    /// Whether ABI acquisition may consult the compiler-owned ABI cache.
    abi_cache: bool,

    /// Whether ABI acquisition without dynamic test linking may reuse artifacts compiled with it.
    reuse_preprocessed_abis: bool,

    /// External compiler configuration.
    external_compilers: Option<Config>,

    /// Preserves the caller's artifact policy when ABI caching enables artifacts on a cloned
    /// project.
    external_writes: bool,
}

impl Default for ProjectCompiler {
    #[inline]
    fn default() -> Self {
        Self::new()
    }
}

impl ProjectCompiler {
    /// Create a new builder with the default settings.
    #[inline]
    pub fn new() -> Self {
        Self {
            project_root: PathBuf::new(),
            print_names: None,
            print_sizes: None,
            quiet: Some(crate::shell::is_quiet()),
            print_compiler_settings: false,
            bail: None,
            ignore_eip_3860: false,
            size_limits: ContractSizeLimits::default(),
            files: Vec::new(),
            allow_empty: false,
            input_versions: HashMap::new(),
            source_order_fallback: Vec::new(),
            selected_paths: Vec::new(),
            dynamic_test_linking: false,
            allow_linked_libraries: true,
            abi_cache: false,
            reuse_preprocessed_abis: false,
            external_compilers: None,
            external_writes: true,
        }
    }

    /// Sets whether to print contract names.
    #[inline]
    pub const fn print_names(mut self, yes: bool) -> Self {
        self.print_names = Some(yes);
        self
    }

    /// Sets whether to print contract sizes.
    #[inline]
    pub const fn print_sizes(mut self, yes: bool) -> Self {
        self.print_sizes = Some(yes);
        self
    }

    /// Sets whether to print anything at all. Overrides other `print` options.
    #[inline]
    #[doc(alias = "silent")]
    pub const fn quiet(mut self, yes: bool) -> Self {
        self.quiet = Some(yes);
        self
    }

    /// Sets whether to print the resolved settings for each compiler invocation.
    #[inline]
    pub const fn print_compiler_settings(mut self, yes: bool) -> Self {
        self.print_compiler_settings = yes;
        self
    }

    /// Sets whether to bail on compiler errors.
    #[inline]
    pub const fn bail(mut self, yes: bool) -> Self {
        self.bail = Some(yes);
        self
    }

    /// Sets whether to ignore EIP-3860 initcode size limits.
    #[inline]
    pub const fn ignore_eip_3860(mut self, yes: bool) -> Self {
        self.ignore_eip_3860 = yes;
        self
    }

    /// Sets the contract size limits for size reports.
    #[inline]
    pub const fn size_limits(mut self, limits: ContractSizeLimits) -> Self {
        self.size_limits = limits;
        self
    }

    /// Sets extra files to include, that are not necessarily in the project's source dir.
    #[inline]
    pub fn files(mut self, files: impl IntoIterator<Item = PathBuf>) -> Self {
        self.files.extend(files);
        self
    }

    /// Allow an explicitly empty built-in selection without falling back to all project files.
    /// External compiler discovery is independent of this selection.
    pub const fn allow_empty(mut self, yes: bool) -> Self {
        self.allow_empty = yes;
        self
    }

    /// Add compiler preferences for absolute input paths. Later entries override the same path.
    ///
    /// Compatible inputs can share a preferred version, which may require a download unless
    /// offline. Relative paths and files included only as dependencies are ignored.
    pub fn input_versions(
        mut self,
        versions: impl IntoIterator<Item = (impl Into<PathBuf>, impl Borrow<Version>)>,
    ) -> Self {
        self.input_versions.extend(
            versions.into_iter().map(|(path, version)| (path.into(), version.borrow().clone())),
        );
        self
    }

    /// Sets paths used by external adapters to select compiler-native build units.
    pub fn selected_paths(mut self, paths: impl IntoIterator<Item = PathBuf>) -> Self {
        self.selected_paths.extend(paths);
        self
    }

    /// Selects targets for external adapters and built-in sources where applicable.
    pub fn target_files(mut self, paths: impl IntoIterator<Item = PathBuf>) -> Self {
        for path in paths {
            if is_builtin_compiler_source(&path) {
                self.files.push(path.clone());
            }
            self.selected_paths.push(path);
        }
        self
    }

    /// Sets if tests should be dynamically linked.
    #[inline]
    pub const fn dynamic_test_linking(mut self, preprocess: bool) -> Self {
        self.dynamic_test_linking = preprocess;
        self
    }

    /// Enables explicitly configured external compilers for this build.
    pub fn external_compilers(mut self, config: &Config) -> Self {
        self.external_compilers = Some(config.clone());
        self
    }

    /// Controls whether external artifacts and their cache may be published.
    pub const fn external_artifacts(mut self, write: bool) -> Self {
        self.external_writes = write;
        self
    }

    /// Reuses normal artifacts before consulting the compiler-owned ABI cache.
    ///
    /// The project must request ABI output and may include other contract outputs.
    /// The project's artifact policy controls writes to the secondary cache.
    pub const fn cache_abi(mut self) -> Self {
        self.abi_cache = true;
        self
    }

    /// Lets cached ABI acquisition without dynamic test linking reuse normal artifacts compiled
    /// with it, whose functions are the same but which add helper contracts and can list stale
    /// events and errors.
    pub const fn reuse_preprocessed_abis(mut self) -> Self {
        self.reuse_preprocessed_abis = true;
        self
    }

    /// Retries once with these roots if compilation fails because a base contract is defined
    /// after its derived contract. Removing roots can change traversal order in import cycles.
    pub fn source_order_fallback(mut self, files: impl IntoIterator<Item = PathBuf>) -> Self {
        self.source_order_fallback.extend(files);
        self
    }

    /// Sets whether compiled contracts may depend on externally linked Solidity libraries.
    ///
    /// This does not disable dynamic test linking. With `bail(false)`, violations are reported as
    /// compiler errors in the returned output.
    pub const fn allow_linked_libraries(mut self, allow: bool) -> Self {
        self.allow_linked_libraries = allow;
        self
    }

    /// Compiles the project.
    #[instrument(target = "forge::compile", skip_all)]
    pub fn compile<C: Compiler<CompilerContract = Contract>>(
        mut self,
        project: &Project<C>,
    ) -> Result<ProjectCompileOutput<C>>
    where
        DynamicTestLinkingPreprocessor: Preprocessor<C>,
    {
        self.project_root = project.root().to_path_buf();
        let explicit_selection =
            self.allow_empty || !self.files.is_empty() || !self.selected_paths.is_empty();

        // TODO: Avoid using std::process::exit(0).
        // Replacing this with a return (e.g., Ok(ProjectCompileOutput::default())) would be more
        // idiomatic, but it currently requires a `Default` bound on `C::Language`, which
        // breaks compatibility with downstream crates like `foundry-cli`. This would need a
        // broader refactor across the call chain. Leaving it as-is for now until a larger
        // refactor is feasible.
        if !explicit_selection
            && self
                .external_compilers
                .as_ref()
                .is_none_or(|config| config.external_compilers.is_empty())
            && !project.paths.has_input_files()
        {
            sh_println!("Nothing to compile")?;
            std::process::exit(0);
        }

        // Taking is fine since we don't need these in `compile_with`.
        let files = std::mem::take(&mut self.files);
        let fallback_files = std::mem::take(&mut self.source_order_fallback);
        let input_versions = std::mem::take(&mut self.input_versions);
        let selected_paths = std::mem::take(&mut self.selected_paths);
        let preprocess = self.dynamic_test_linking;
        let abi_cache = self.abi_cache;
        let reuse_preprocessed_abis = self.reuse_preprocessed_abis;
        let external_compilers = self.external_compilers.take();
        let external_writes = self.external_writes && !project.no_artifacts && !project.no_compile;
        self.compile_with(|| {
            let mut external = external_compilers
                .as_ref()
                .map(|config| {
                    ExternalCompilation::compile(
                        config,
                        &selected_paths,
                        external_writes,
                        project.no_compile,
                    )
                })
                .transpose()?;
            let sources = if explicit_selection {
                Source::read_all(files)?
            } else {
                project.paths.read_input_files()?
            };

            let preprocessor = DynamicTestLinkingPreprocessor::default();
            let compile = |preprocess| -> Result<ProjectCompileOutput<C>> {
                let compile_sources = |sources| {
                    let mut compiler =
                        foundry_compilers::project::ProjectCompiler::with_sources_and_versions(
                            project,
                            sources,
                            &input_versions,
                        )?;
                    if preprocess {
                        compiler = compiler.with_preprocessor(preprocessor.clone());
                    }
                    if reuse_preprocessed_abis {
                        compiler = compiler.reuse_preprocessed_abis();
                    }
                    if abi_cache { compiler.compile_abi_cached() } else { compiler.compile() }
                };
                let mut output = compile_sources(sources.clone())?;
                // Solc error 2449 can be introduced by filtering compilation roots in an import
                // cycle. Retry before reporting diagnostics or bailing on the filtered output.
                if !fallback_files.is_empty()
                    && output.output().errors.iter().any(|error| error.error_code() == Some(2449))
                {
                    output = compile_sources(Source::read_all(&fallback_files)?)?;
                }
                Ok(output)
            };
            let output = compile(preprocess);
            // Under `no_compile`, report stale external units together with stale built-in
            // sources.
            if let Some(external) = &mut external
                && !external.stale.is_empty()
            {
                let mut stale = std::mem::take(&mut external.stale);
                if let Err(err) = output {
                    let Some(CompilerError::StaleSources(files)) = err.downcast_ref() else {
                        return Err(err);
                    };
                    stale.extend(files.iter().cloned());
                }
                stale.sort();
                stale.dedup();
                return Err(CompilerError::StaleSources(stale).into());
            }
            let mut output = output?;
            // A retry can only help if DTL changed the compiler input.
            if preprocessor.rewrote_sources()
                && let Some(reason) =
                    dynamic_test_linking_failure(&output.output().errors, &preprocessor)
            {
                sh_warn!(
                    "dynamic test linking failed ({reason}); retrying with native test linking. \
                     Use --no-dynamic-test-linking to skip the failed attempt."
                )?;
                // The preprocessor is part of the cache identity: native compilation cannot
                // reuse DTL artifacts. Return only this attempt, including any compiler errors.
                output = compile(false)?;
            }
            // Drop deferred DTL-disable warnings on failure; solc's error already explains it.
            let disable_warnings = preprocessor.take_disable_warnings();
            if !output.has_compiler_errors() {
                for warning in disable_warnings {
                    sh_warn!("{warning}")?;
                }
            }
            if !output.has_compiler_errors()
                && let Some(external) = external
            {
                external.merge(&mut output)?;
            }
            add_scoped_alias_diagnostics(&mut output, &project.paths);
            Ok(output)
        })
    }

    /// Compiles the project with the given closure
    fn compile_with<C: Compiler<CompilerContract = Contract>, F>(
        self,
        f: F,
    ) -> Result<ProjectCompileOutput<C>>
    where
        F: FnOnce() -> Result<ProjectCompileOutput<C>>,
    {
        let quiet = self.quiet.unwrap_or(false);
        let bail = self.bail.unwrap_or(true);

        let mut output = with_compilation_reporter_and_settings(
            quiet,
            Some(self.project_root.clone()),
            self.print_compiler_settings,
            || {
                tracing::debug!("compiling project");

                let timer = Instant::now();
                let r = f();
                let elapsed = timer.elapsed();

                tracing::debug!("finished compiling in {:.3}s", elapsed.as_secs_f64());
                r
            },
        )?;

        if bail && output.has_compiler_errors() {
            eyre::bail!("{output}");
        }

        let mut linking_error = (!self.allow_linked_libraries && !output.has_compiler_errors())
            .then(|| linked_libraries_error(&output, &self.project_root))
            .flatten();
        if !bail && let Some(message) = linking_error.take() {
            push_linked_libraries_error(&mut output, message);
        }

        if !quiet && !shell::is_json() {
            if output.is_unchanged() {
                sh_println!("No files changed, compilation skipped")?;
            } else {
                // print the compiler output / warnings
                sh_println!("{output}")?;
            }
        }

        if !quiet
            && !output.has_compiler_errors()
            && output
                .artifact_ids()
                .filter_map(|(_, artifact)| artifact.metadata.as_ref())
                .any(metadata_has_absolute_paths)
        {
            sh_warn!(
                "Solidity metadata contains absolute filesystem paths that may reveal information \
                 about your local system when published. Review the metadata before sharing or \
                 verifying these artifacts."
            )?;
        }

        // Report compiler warnings before the policy failure.
        if let Some(message) = linking_error {
            eyre::bail!("{message}");
        }

        // Quiet mode suppresses reports, but size limits still apply.
        if !(shell::is_json() && output.has_compiler_errors()) {
            self.handle_output(&output)?;
        }

        Ok(output)
    }

    /// Prints requested reports and checks contract size limits.
    fn handle_output<C: Compiler<CompilerContract = Contract>>(
        &self,
        output: &ProjectCompileOutput<C>,
    ) -> Result<()> {
        let quiet = self.quiet.unwrap_or(false);
        let print_names = self.print_names.unwrap_or(false) && !quiet;
        let print_sizes = self.print_sizes.unwrap_or(false);

        // print any sizes or names
        if print_names {
            let mut artifacts: BTreeMap<_, Vec<_>> = BTreeMap::new();
            for (name, (_, version)) in output.versioned_artifacts() {
                artifacts.entry(version).or_default().push(name);
            }

            if shell::is_json() {
                sh_println!("{}", serde_json::to_string(&artifacts).unwrap())?;
            } else {
                for (version, names) in artifacts {
                    sh_println!(
                        "  compiler version: {}.{}.{}",
                        version.major,
                        version.minor,
                        version.patch
                    )?;
                    for name in names {
                        sh_println!("    - {name}")?;
                    }
                }
            }
        }

        if print_sizes {
            // add extra newline if names were already printed
            if print_names && !shell::is_json() {
                sh_println!()?;
            }

            let mut size_report =
                SizeReport { contracts: BTreeMap::new(), limits: self.size_limits };

            let mut artifacts: BTreeMap<String, Vec<_>> = BTreeMap::new();
            for (id, artifact) in output.artifact_ids().filter(|(id, _)| {
                // filter out forge-std specific contracts
                !id.source.to_string_lossy().contains("/forge-std/src/")
            }) {
                artifacts.entry(id.name.clone()).or_default().push((id.source, artifact));
            }

            // Internal libraries are inlined into consumers and never deployed; skip them.
            // Only artifacts whose ABI has no functions can be internal libraries, so restrict the
            // solar parse to those sources to avoid a second full parse pass.
            let abs_source = |path: &Path| -> PathBuf {
                if path.is_absolute() { path.to_path_buf() } else { self.project_root.join(path) }
            };
            let source_paths = artifacts
                .values()
                .flatten()
                .filter(|(_, artifact)| {
                    artifact.abi.as_ref().is_some_and(|abi| abi.functions().next().is_none())
                })
                .map(|(path, _)| abs_source(path))
                .collect::<BTreeSet<_>>();
            let libraries = collect_libraries(&source_paths);

            for (name, artifact_list) in artifacts {
                // A library with no functions in its ABI is internal-only; fail open if the ABI is
                // missing. Filter first so the duplicate-name suffix below reflects kept contracts.
                let kept = artifact_list
                    .iter()
                    .filter(|(path, artifact)| {
                        let is_library = libraries
                            .get(&abs_source(path))
                            .is_some_and(|libs| libs.contains(&name));
                        let has_no_abi_functions = artifact
                            .abi
                            .as_ref()
                            .is_some_and(|abi| abi.functions().next().is_none());
                        !(is_library && has_no_abi_functions)
                    })
                    .collect::<Vec<_>>();

                for (path, artifact) in &kept {
                    let runtime_size = contract_size(*artifact, false).unwrap_or_default();
                    let init_size = contract_size(*artifact, true).unwrap_or_default();

                    let is_dev_contract = artifact.abi.as_ref().is_some_and(|abi| {
                        abi.functions().any(|f| {
                            f.test_function_kind().is_known()
                                || matches!(f.name.as_str(), "IS_TEST" | "IS_SCRIPT")
                        })
                    });

                    let unique_name = if kept.len() > 1 {
                        format!(
                            "{} ({})",
                            name,
                            path.strip_prefix(&self.project_root).unwrap_or(path).display()
                        )
                    } else {
                        name.clone()
                    };

                    size_report.contracts.insert(
                        unique_name,
                        ContractInfo { runtime_size, init_size, is_dev_contract },
                    );
                }
            }

            if !quiet {
                sh_println!("{size_report}")?;
            }

            let runtime_eip = match size_report.limits.runtime {
                CONTRACT_RUNTIME_SIZE_LIMIT => "EIP-170: ",
                AMSTERDAM_CONTRACT_RUNTIME_SIZE_LIMIT => "EIP-7954: ",
                _ => "",
            };
            eyre::ensure!(
                !size_report.exceeds_runtime_size_limit(),
                "some contracts exceed the runtime size limit ({runtime_eip}{} bytes)",
                size_report.limits.runtime
            );
            // Check size limits only if not ignoring EIP-3860
            let initcode_eip = match size_report.limits.initcode {
                CONTRACT_INITCODE_SIZE_LIMIT => "EIP-3860: ",
                AMSTERDAM_CONTRACT_INITCODE_SIZE_LIMIT => "EIP-7954: ",
                _ => "",
            };
            eyre::ensure!(
                self.ignore_eip_3860 || !size_report.exceeds_initcode_size_limit(),
                "some contracts exceed the initcode size limit ({initcode_eip}{} bytes)",
                size_report.limits.initcode
            );
        }

        Ok(())
    }
}

// https://eips.ethereum.org/EIPS/eip-170
const CONTRACT_RUNTIME_SIZE_LIMIT: usize = MAX_CODE_SIZE;

// https://eips.ethereum.org/EIPS/eip-3860
const CONTRACT_INITCODE_SIZE_LIMIT: usize = MAX_INITCODE_SIZE;

// https://eips.ethereum.org/EIPS/eip-7954
const AMSTERDAM_CONTRACT_RUNTIME_SIZE_LIMIT: usize = MAX_CODE_SIZE_AMSTERDAM;
const AMSTERDAM_CONTRACT_INITCODE_SIZE_LIMIT: usize = MAX_INITCODE_SIZE_AMSTERDAM;

const CONTRACT_RUNTIME_SIZE_WARN_THRESHOLD: usize = 18_000;
const CONTRACT_INITCODE_SIZE_WARN_THRESHOLD: usize = 36_000;

/// Runtime and initcode byte-size limits for compiled contract size reports.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ContractSizeLimits {
    /// Maximum deployed runtime bytecode size.
    pub runtime: usize,
    /// Maximum initcode bytecode size.
    pub initcode: usize,
}

impl ContractSizeLimits {
    /// Creates a new set of contract size limits.
    pub const fn new(runtime: usize, initcode: usize) -> Self {
        Self { runtime, initcode }
    }

    /// Creates limits from a runtime code-size limit, using the EIP-3860 2x initcode ratio.
    pub const fn with_runtime_limit(runtime: usize) -> Self {
        Self { runtime, initcode: runtime.saturating_mul(2) }
    }

    /// Returns the protocol limits active for an EVM specification.
    pub const fn for_spec_id(spec_id: SpecId) -> Self {
        if spec_id.enables(SpecId::AMSTERDAM) {
            Self::new(AMSTERDAM_CONTRACT_RUNTIME_SIZE_LIMIT, AMSTERDAM_CONTRACT_INITCODE_SIZE_LIMIT)
        } else {
            Self::new(CONTRACT_RUNTIME_SIZE_LIMIT, CONTRACT_INITCODE_SIZE_LIMIT)
        }
    }

    const fn runtime_warning_threshold(self) -> usize {
        scaled_threshold(
            self.runtime,
            CONTRACT_RUNTIME_SIZE_WARN_THRESHOLD,
            CONTRACT_RUNTIME_SIZE_LIMIT,
        )
    }

    const fn initcode_warning_threshold(self) -> usize {
        scaled_threshold(
            self.initcode,
            CONTRACT_INITCODE_SIZE_WARN_THRESHOLD,
            CONTRACT_INITCODE_SIZE_LIMIT,
        )
    }
}

impl Default for ContractSizeLimits {
    fn default() -> Self {
        Self::new(CONTRACT_RUNTIME_SIZE_LIMIT, CONTRACT_INITCODE_SIZE_LIMIT)
    }
}

const fn scaled_threshold(limit: usize, threshold: usize, default_limit: usize) -> usize {
    limit.saturating_mul(threshold) / default_limit
}

/// Contracts with info about their size
pub struct SizeReport {
    /// `contract name -> info`
    pub contracts: BTreeMap<String, ContractInfo>,
    /// Size limits used to calculate margins and failures.
    pub limits: ContractSizeLimits,
}

impl SizeReport {
    /// Returns the maximum runtime code size, excluding dev contracts.
    pub fn max_runtime_size(&self) -> usize {
        self.contracts
            .values()
            .filter(|c| !c.is_dev_contract)
            .map(|c| c.runtime_size)
            .max()
            .unwrap_or(0)
    }

    /// Returns the maximum initcode size, excluding dev contracts.
    pub fn max_init_size(&self) -> usize {
        self.contracts
            .values()
            .filter(|c| !c.is_dev_contract)
            .map(|c| c.init_size)
            .max()
            .unwrap_or(0)
    }

    /// Returns true if any contract exceeds the runtime size limit, excluding dev contracts.
    pub fn exceeds_runtime_size_limit(&self) -> bool {
        self.max_runtime_size() > self.limits.runtime
    }

    /// Returns true if any contract exceeds the initcode size limit, excluding dev contracts.
    pub fn exceeds_initcode_size_limit(&self) -> bool {
        self.max_init_size() > self.limits.initcode
    }
}

impl Display for SizeReport {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> Result<(), std::fmt::Error> {
        if shell::is_json() {
            writeln!(f, "{}", self.format_json_output())?;
        } else {
            writeln!(f, "\n{}", self.format_table_output())?;
        }
        Ok(())
    }
}

impl SizeReport {
    fn format_json_output(&self) -> String {
        let contracts = self
            .contracts
            .iter()
            .filter(|(_, c)| !c.is_dev_contract && (c.runtime_size > 0 || c.init_size > 0))
            .map(|(name, contract)| {
                (
                    name.clone(),
                    serde_json::json!({
                        "runtime_size": contract.runtime_size,
                        "init_size": contract.init_size,
                        "runtime_margin": self.limits.runtime as isize - contract.runtime_size as isize,
                        "init_margin": self.limits.initcode as isize - contract.init_size as isize,
                    }),
                )
            })
            .collect::<serde_json::Map<_, _>>();

        serde_json::to_string(&contracts).unwrap()
    }

    fn format_table_output(&self) -> Table {
        let mut table = Table::new();
        if shell::is_markdown() {
            table.load_style(ASCII_MARKDOWN);
        } else {
            table.load_style(ASCII_FULL.with_rounded_corners());
        }

        table.set_header(vec![
            Cell::new("Contract"),
            Cell::new("Runtime Size (B)"),
            Cell::new("Initcode Size (B)"),
            Cell::new("Runtime Margin (B)"),
            Cell::new("Initcode Margin (B)"),
        ]);

        // Filters out dev contracts (Test or Script)
        let contracts = self
            .contracts
            .iter()
            .filter(|(_, c)| !c.is_dev_contract && (c.runtime_size > 0 || c.init_size > 0));
        let runtime_warning_threshold = self.limits.runtime_warning_threshold();
        let initcode_warning_threshold = self.limits.initcode_warning_threshold();
        for (name, contract) in contracts {
            let runtime_margin = self.limits.runtime as isize - contract.runtime_size as isize;
            let init_margin = self.limits.initcode as isize - contract.init_size as isize;

            let runtime_color = if contract.runtime_size < runtime_warning_threshold {
                Color::Reset
            } else if contract.runtime_size <= self.limits.runtime {
                Color::Yellow
            } else {
                Color::Red
            };

            let init_color = if contract.init_size < initcode_warning_threshold {
                Color::Reset
            } else if contract.init_size <= self.limits.initcode {
                Color::Yellow
            } else {
                Color::Red
            };

            let locale = &Locale::en;
            table.add_row([
                Cell::new(name),
                Cell::new(contract.runtime_size.to_formatted_string(locale)).fg(runtime_color),
                Cell::new(contract.init_size.to_formatted_string(locale)).fg(init_color),
                Cell::new(runtime_margin.to_formatted_string(locale)).fg(runtime_color),
                Cell::new(init_margin.to_formatted_string(locale)).fg(init_color),
            ]);
        }

        table
    }
}

/// Parses each source file with solar and returns the library names declared in it.
///
/// Files that fail to parse are skipped, so a missing entry means "unknown", not "no libraries".
fn collect_libraries(sources: &BTreeSet<PathBuf>) -> HashMap<PathBuf, HashSet<String>> {
    let mut result: HashMap<PathBuf, HashSet<String>> = HashMap::new();
    let sess = Session::builder().with_silent_emitter(None).build();
    let _ = sess.enter(|| -> solar::interface::Result<()> {
        for path in sources {
            let arena = Arena::new();
            let Ok(mut parser) =
                Parser::from_lazy_source_code(&sess, &arena, FileName::from(path.clone()), || {
                    std::fs::read_to_string(path)
                })
            else {
                continue;
            };
            let Ok(ast) = parser.parse_file() else { continue };
            let libs = ast
                .items
                .iter()
                .filter_map(|item| match &item.kind {
                    ItemKind::Contract(c) if c.kind == ContractKind::Library => {
                        Some(c.name.as_str().to_string())
                    }
                    _ => None,
                })
                .collect::<HashSet<_>>();
            if !libs.is_empty() {
                result.insert(path.clone(), libs);
            }
        }
        Ok(())
    });
    result
}

/// Returns the deployed or init size of the contract.
fn contract_size<T: Artifact>(artifact: &T, initcode: bool) -> Option<usize> {
    let bytecode = if initcode {
        artifact.get_bytecode_object()?
    } else {
        artifact.get_deployed_bytecode_object()?
    };

    let size = match bytecode.as_ref() {
        BytecodeObject::Bytecode(bytes) => bytes.len(),
        BytecodeObject::Unlinked(unlinked) => {
            // we don't need to account for placeholders here, because library placeholders take up
            // 40 characters: `__$<library hash>$__` which is the same as a 20byte address in hex.
            let mut size = unlinked.len();
            if unlinked.starts_with("0x") {
                size -= 2;
            }
            // hex -> bytes
            size / 2
        }
    };

    Some(size)
}

/// How big the contract is and whether it is a dev contract where size limits can be neglected
#[derive(Clone, Copy, Debug)]
pub struct ContractInfo {
    /// Size of the runtime code in bytes
    pub runtime_size: usize,
    /// Size of the initcode in bytes
    pub init_size: usize,
    /// A development contract is either a Script or a Test contract.
    pub is_dev_contract: bool,
}

/// Compiles target file path.
///
/// If `quiet` is set, the compilation reporter's progress/status output is suppressed.
/// (When not suppressed, that output is emitted to stderr; see `with_compilation_reporter`.)
///
/// **Note:** this expects the `target_path` to be absolute
pub fn compile_target<C: Compiler<CompilerContract = Contract>>(
    target_path: &Path,
    project: &Project<C>,
    quiet: bool,
) -> Result<ProjectCompileOutput<C>>
where
    DynamicTestLinkingPreprocessor: Preprocessor<C>,
{
    ProjectCompiler::new().quiet(quiet).files([target_path.into()]).compile(project)
}

/// Compiles the project requesting only ABI output.
pub fn compile_abi_project<C: Compiler<CompilerContract = Contract>>(
    project: &mut Project<C>,
    mut compiler: ProjectCompiler,
) -> Result<ProjectCompileOutput<C>>
where
    DynamicTestLinkingPreprocessor: Preprocessor<C>,
{
    project.update_output_selection(|selection| {
        // Request ABI so compilers populate `contracts` without producing bytecode outputs.
        *selection = OutputSelection::common_output_selection(["abi".to_string()]);
    });
    // Cached ABI artifacts do not retain compiler diagnostics.
    compiler.abi_cache = (compiler.abi_cache || project.no_artifacts)
        && project.compiler_severity_filter == Severity::Error;
    compiler.compile(project)
}

/// Acquires ABI output with compiler-owned persistence separate from normal artifacts.
///
/// Requests for additional files or full build info retain their existing output behavior.
pub fn compile_abi_project_cached<C: Compiler<CompilerContract = Contract>>(
    project: &mut Project<C>,
    mut compiler: ProjectCompiler,
) -> Result<ProjectCompileOutput<C>>
where
    DynamicTestLinkingPreprocessor: Preprocessor<C>,
{
    if !project.cached
        || project.build_info
        || project.artifacts.additional_files != Default::default()
        || project.compiler_severity_filter != Severity::Error
    {
        return compile_abi_project(project, compiler);
    }
    let mut cached_project = project.clone();
    cached_project.no_artifacts = false;
    compiler.abi_cache = true;
    compiler.external_writes &= !project.no_artifacts;
    compile_abi_project(&mut cached_project, compiler)
}

/// Compiles the target contract requesting only ABI output and returns its ABI.
pub fn compile_target_abi(
    project: &mut Project<MultiCompiler>,
    target_path: &Path,
    target_name: &str,
) -> Result<JsonAbi> {
    let target_path = canonicalize_path(target_path)
        .wrap_err_with(|| format!("could not resolve `{}`", target_path.display()))?;
    let output = compile_abi_project(
        project,
        ProjectCompiler::new().quiet(true).files([target_path.clone()]),
    )?;

    let artifact = output
        .find(&target_path, target_name)
        .ok_or_eyre("failed to find target artifact when compiling for abi")?;
    artifact.abi.clone().ok_or_eyre("target artifact does not have an ABI")
}

/// Returns whether dynamic test linking leaves the target's bytecode native.
///
/// Dynamic test linking rewrites test sources (script sources keep native bytecode references),
/// and a contract embeds the code of the sources it imports, so the target and all of its imports
/// must be outside the test directory. Returns `false` when the target's imports cannot be
/// resolved.
pub fn dynamic_test_linking_keeps_native(project: &Project, target_path: &Path) -> bool {
    Source::read_all([target_path.to_path_buf()])
        .ok()
        .and_then(|sources| {
            Graph::<MultiCompilerParser>::resolve_sources(&project.paths, sources).ok()
        })
        .is_some_and(|graph| !graph.nodes.iter().any(|node| project.paths.is_test(node.path())))
}

/// Creates a [Project] from an Etherscan source.
pub fn etherscan_project(metadata: &Metadata, target_path: &Path) -> Result<Project> {
    let target_path = canonicalize_path(target_path)?;
    let sources_path = target_path.join(&metadata.contract_name);
    metadata.source_tree()?.write_to(&target_path)?;

    let mut settings = metadata.settings()?;

    // make remappings absolute with our root
    //
    // The remappings come from the explorer's copy of the contract's compiler settings, which is
    // attacker controlled: a target of `../../..` would otherwise point the compiler at sources
    // outside the checkout and let a verified contract pull arbitrary local files into the build.
    for remapping in &mut settings.remappings {
        let new_path = sources_path.join(sanitize_relative_path(remapping.path.as_ref()));
        remapping.path = new_path.display().to_string();
    }

    // add missing remappings
    if !settings.remappings.iter().any(|remapping| remapping.name.starts_with("@openzeppelin/")) {
        let oz = Remapping {
            context: None,
            name: "@openzeppelin/".into(),
            path: sources_path.join("@openzeppelin").display().to_string(),
        };
        settings.remappings.push(oz);
    }

    // root/
    //   ContractName/
    //     [source code]
    let paths = ProjectPathsConfig::builder()
        .sources(sources_path.clone())
        .remappings(settings.remappings.clone())
        .build_with_root(sources_path);

    // TODO: detect vyper
    let v = metadata.compiler_version()?;
    let solc = Solc::find_or_install(&v)?;

    let compiler = MultiCompiler::new(Some(SolcCompiler::Specific(solc)), None)?;

    // The debugger decodes internal calls with the function tables, and reads the stack layout
    // from the metadata.
    let artifacts = ConfigurableArtifacts::new(
        [ContractOutputSelection::Metadata].into_iter().chain(INTERNAL_CALL_OUTPUT),
        [],
    );
    let settings = settings.with_extra_output(artifacts.output_selection());

    Ok(ProjectBuilder::<MultiCompiler>::default()
        .settings(MultiCompilerSettings {
            solc: SolcSettings {
                settings: SolcConfig::builder().settings(settings).build(),
                ..Default::default()
            },
            ..Default::default()
        })
        .artifacts(artifacts)
        .paths(paths)
        .ephemeral()
        .no_artifacts()
        .build(compiler)?)
}

/// Normalizes an untrusted path relative to the source root, discarding leading separators,
/// drive prefixes, and parent components that would escape that root.
fn sanitize_relative_path(path: &Path) -> PathBuf {
    let mut normalized = PathBuf::new();
    for component in path.components() {
        match component {
            Component::Normal(part) => normalized.push(part),
            Component::ParentDir => {
                normalized.pop();
            }
            _ => {}
        }
    }
    normalized
}

/// Adds `storageLayout` to the compiler output selection for the given project.
pub fn add_storage_layout_output<C: Compiler<CompilerContract = Contract>>(
    project: &mut Project<C>,
) {
    project.artifacts.additional_values.storage_layout = true;
    project.update_output_selection(|selection| {
        for contract_selection in selection.0.values_mut() {
            for selection in contract_selection.values_mut() {
                selection.push("storageLayout".to_string());
            }
        }
    })
}

/// Configures the reporter and runs the given closure.
///
/// In TTY mode, [`SpinnerReporter`] paints the progress to stderr. The non-TTY fallback
/// still writes to stdout via `BasicStdoutReporter`; migrating that path to stderr is
/// part of the per-command stdout migration tracked in `docs/dev/output-channels.md`
/// (it would shift many existing snapshot tests at once).
pub fn with_compilation_reporter<O>(
    quiet: bool,
    project_root: Option<PathBuf>,
    f: impl FnOnce() -> O,
) -> O {
    with_compilation_reporter_and_settings(quiet, project_root, false, f)
}

fn with_compilation_reporter_and_settings<O>(
    quiet: bool,
    project_root: Option<PathBuf>,
    print_compiler_settings: bool,
    f: impl FnOnce() -> O,
) -> O {
    #[expect(clippy::collapsible_else_if)]
    let reporter = if quiet || shell::is_json() {
        Report::new(NoReporter::default())
    } else {
        if std::io::stderr().is_terminal() {
            Report::new(
                SpinnerReporter::spawn(project_root)
                    .with_compiler_settings(print_compiler_settings),
            )
        } else {
            Report::new(
                BasicStdoutReporter::default().with_compiler_settings(print_compiler_settings),
            )
        }
    };

    foundry_compilers::report::with_scoped(&reporter, f)
}

/// Container type for parsing contract identifiers from CLI.
///
/// Passed string can be of the following forms:
/// - `src/Counter.sol` - path to the contract file, in the case where it only contains one contract
/// - `src/Counter.sol:Counter` - path to the contract file and the contract name
/// - `Counter` - contract name only
#[derive(Clone, PartialEq, Eq)]
pub enum PathOrContractInfo {
    /// Non-canonicalized path provided via CLI.
    Path(PathBuf),
    /// Contract info provided via CLI.
    ContractInfo(CompilerContractInfo),
}

impl PathOrContractInfo {
    /// Returns the path to the contract file if provided.
    pub fn path(&self) -> Option<PathBuf> {
        match self {
            Self::Path(path) => Some(path.clone()),
            Self::ContractInfo(info) => info.path.as_ref().map(PathBuf::from),
        }
    }

    /// Returns the contract name if provided.
    pub fn name(&self) -> Option<&str> {
        match self {
            Self::Path(_) => None,
            Self::ContractInfo(info) => Some(&info.name),
        }
    }
}

impl FromStr for PathOrContractInfo {
    type Err = eyre::Error;

    fn from_str(s: &str) -> Result<Self> {
        if let Ok(contract) = CompilerContractInfo::from_str(s) {
            return Ok(Self::ContractInfo(contract));
        }
        let path = PathBuf::from(s);
        if path.extension().is_some_and(|ext| ext == "sol" || ext == "vy") {
            return Ok(Self::Path(path));
        }
        Err(eyre::eyre!("Invalid contract identifier, file is not *.sol or *.vy: {}", s))
    }
}

impl std::fmt::Debug for PathOrContractInfo {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Path(path) => write!(f, "Path({})", path.display()),
            Self::ContractInfo(info) => {
                write!(f, "ContractInfo({info})")
            }
        }
    }
}

/// Describes the Solidity library dependencies in creation or runtime bytecode, if any.
///
/// Includes cached artifacts and permits internal libraries and dynamic test linking helpers.
fn linked_libraries_error<C: Compiler<CompilerContract = Contract>>(
    output: &ProjectCompileOutput<C>,
    root: &Path,
) -> Option<String> {
    let violations = output
        .artifact_ids()
        .flat_map(|(id, artifact)| {
            let contract = id.with_stripped_file_prefixes(root).identifier();
            artifact.all_link_references().into_iter().flat_map(move |(file, libs)| {
                let contract = contract.clone();
                libs.into_keys().map(move |lib| format!("{contract} links {file}:{lib}"))
            })
        })
        .collect::<BTreeSet<_>>();
    (!violations.is_empty()).then(|| {
        format!(
            "Linked libraries are not allowed (`allow_linked_libraries = false`):\n  {}\n\
             help: make the library functions `internal` to inline them, or set \
             `allow_linked_libraries = true`",
            violations.into_iter().collect::<Vec<_>>().join("\n  ")
        )
    })
}

/// Appends a linked-library policy error to solc or multi-compiler diagnostics.
fn push_linked_libraries_error<C: Compiler<CompilerContract = Contract>>(
    output: &mut ProjectCompileOutput<C>,
    message: String,
) {
    let error = SolcError {
        source_location: None,
        secondary_source_locations: Vec::new(),
        r#type: "LinkedLibraryError".to_string(),
        component: "foundry".to_string(),
        severity: Severity::Error,
        error_code: None,
        message,
        formatted_message: None,
    };
    // CompilationError has no constructor; downcast to the concrete diagnostics instead.
    let errors = &mut output.output_mut().errors as &mut dyn Any;
    if let Some(errors) = errors.downcast_mut::<Vec<SolcError>>() {
        errors.push(error);
    } else if let Some(errors) = errors.downcast_mut::<Vec<MultiCompilerError>>() {
        errors.push(MultiCompilerError::Solc(error));
    }
}

/// Recognizes only solc code-generation failures that DTL's source rewrites can introduce.
/// Unrelated errors (including other languages) must not trigger a retry.
fn dynamic_test_linking_failure<E: CompilationError>(
    errors: &[E],
    preprocessor: &DynamicTestLinkingPreprocessor,
) -> Option<&'static str> {
    let mut reason = None;
    for error in errors.iter().filter(|error| error.is_error()) {
        // CompilationError has no structured message/type accessors. Inspect the concrete solc
        // diagnostic rather than its Display output, which can include source snippets.
        let error = error as &dyn Any;
        let error = if let Some(error) = error.downcast_ref::<SolcError>() {
            error
        } else if let Some(MultiCompilerError::Solc(error)) =
            error.downcast_ref::<MultiCompilerError>()
        {
            error
        } else {
            return None;
        };
        reason = Some(match error.r#type.as_str() {
            "YulException" if error.message.contains("too deep in the stack") => "stack too deep",
            "CompilerError" if error.message.contains("Stack too deep") => {
                // Legacy codegen compiles each function separately, so native linking fails the
                // same way in a source that DTL did not change. A `YulException` can come from
                // inlined or generated Yul in either pipeline, so it always retries.
                if let Some(location) = &error.source_location
                    && !preprocessor.rewrote_source(Path::new(&location.file))
                {
                    continue;
                }
                "stack too deep"
            }
            "InternalCompilerError"
                if error.message.contains("Tag too large for reserved space") =>
            {
                "Tag too large for reserved space"
            }
            _ => return None,
        });
    }
    reason
}

/// Returns the innermost dependency directory that contains `file`, relative to the root.
///
/// Nested dependencies live in the library directories their parent configures. An npm scope such
/// as `node_modules/@scope/` holds packages, so its owner is the package. Other `@` directories,
/// such as Soldeer's `dependencies/@name-version/`, are packages themselves.
fn dependency_owner<L>(paths: &ProjectPathsConfig<L>, file: &Path) -> Option<PathBuf> {
    let mut libs = paths.libraries.iter().map(|lib| paths.root.join(lib)).collect::<Vec<_>>();
    let mut owner = None;
    loop {
        let mut next = None;
        for lib in &libs {
            let Ok(rest) = file.strip_prefix(lib) else { continue };
            let mut parts = rest.iter();
            let Some(name) = parts.next() else { break };
            let mut package = lib.join(name);
            if lib.ends_with("node_modules") && name.to_string_lossy().starts_with('@') {
                let Some(name) = parts.next() else { break };
                package.push(name);
            }
            // A file directly in a library directory belongs to no package there.
            if parts.next().is_some() {
                next = Some(package);
            }
            break;
        }
        let Some(package) = next else { break };
        libs = dependency_library_paths(&package);
        owner = Some(package);
    }
    owner?.strip_prefix(&paths.root).ok().map(Path::to_path_buf)
}

/// Finds aliases restricted to dependency contexts that would resolve an import.
///
/// Root files get root remappings. Dependency files get remappings scoped to their innermost
/// dependency, so the fix does not redirect the alias for the root or other dependencies.
fn remapping_candidates<L: Clone>(
    paths: &ProjectPathsConfig<L>,
    import: &Path,
    file: &Path,
) -> BTreeMap<String, BTreeSet<String>> {
    let file = paths.root.join(file);
    let mut candidates = BTreeMap::<_, BTreeSet<_>>::new();
    let Some(cwd) = file.parent() else { return candidates };
    let owner = dependency_owner(paths, &file);
    // Library directories are a fallback of the source graph that the compiler does not share.
    let mut candidate_paths = paths.clone();
    candidate_paths.libraries.clear();
    if !file.starts_with(&paths.root)
        || (owner.is_none()
            && paths.libraries.iter().any(|lib| file.starts_with(paths.root.join(lib))))
        // An applicable root or CLI mapping remains authoritative, even if its target is missing.
        || candidate_paths.resolve_library_import(cwd, import).is_some()
    {
        return candidates;
    }
    let scope = owner.map(|owner| format!("{}/:", owner.to_slash_lossy())).unwrap_or_default();

    for remapping in &paths.remappings {
        if let Some(context) = &remapping.context
            && paths
                .libraries
                .iter()
                .any(|lib| paths.root.join(context).starts_with(paths.root.join(lib)))
        {
            let mut global = remapping.clone();
            global.context = None;
            candidate_paths.remappings = vec![global.clone()];
            if candidate_paths
                .resolve_library_import(cwd, import)
                .is_some_and(|target| target.is_file())
            {
                candidates.entry(global.name.clone()).or_default().insert(format!(
                    "{scope}{}",
                    RelativeRemapping::new(global, &paths.root).to_relative_remapping()
                ));
            }
        }
    }
    candidates
}

/// Returns the import a compiler failed to find: solc reports it as 6275, Solar without a code.
fn missing_import(error: &SolcError) -> Option<&str> {
    let (import, _) = match error.error_code {
        Some(6275) => error.message.strip_prefix("Source \"")?.split_once("\" not found")?,
        None => error.message.strip_prefix("couldn't read ")?.split_once(": ")?,
        _ => return None,
    };
    Some(import)
}

/// Adds actionable alias migration help to existing import errors, including JSON diagnostics.
fn add_scoped_alias_diagnostics<C: Compiler<CompilerContract = Contract>>(
    output: &mut ProjectCompileOutput<C>,
    paths: &ProjectPathsConfig<C::Language>,
) {
    for error in &mut output.output_mut().errors {
        // CompilationError has no mutable diagnostic accessors; reuse concrete solc errors.
        let error = error as &mut dyn Any;
        let error = if error.is::<SolcError>() {
            error.downcast_mut::<SolcError>().unwrap()
        } else if let Some(MultiCompilerError::Solc(error)) =
            error.downcast_mut::<MultiCompilerError>()
        {
            error
        } else {
            continue;
        };
        // The compiler may reject an import that the source graph resolved through a fallback, so
        // take the missing import from the error itself.
        if let Some(import) = missing_import(error).map(PathBuf::from)
            && let Some(location) = &error.source_location
            && let file = paths.root.join(&location.file)
            && let aliases = remapping_candidates(paths, &import, &file)
            && !aliases.is_empty()
        {
            let importer = dependency_owner(paths, &file).map_or_else(
                || "the root project".to_string(),
                |owner| format!("`{}/`", owner.to_slash_lossy()),
            );
            for (alias, mappings) in aliases {
                let action = if mappings.len() == 1 {
                    "add a remapping to foundry.toml or remappings.txt"
                } else {
                    "choose a remapping in foundry.toml or remappings.txt"
                };
                // Text rendering restyles later `note:message` lines, which would corrupt
                // remappings containing `:`, so list them on the help line.
                let help = format!(
                    "help: this file imports the alias {alias:?}, which is scoped to a dependency. \
                     To use it from {importer}, {action}: {}",
                    mappings.iter().map(|mapping| format!("`{mapping}`")).join(" or ")
                );
                error.secondary_source_locations.push(SecondarySourceLocation {
                    file: None,
                    start: None,
                    end: None,
                    message: Some(help.clone()),
                });
                // Keep the original message intact so text rendering does not print help twice.
                let message = error.formatted_message.as_mut().unwrap_or(&mut error.message);
                message.truncate(message.trim_end().len());
                message.push_str("\n\n");
                message.push_str(&help);
                message.push('\n');
            }
        }
    }
}

/// Checks emitted source names and remappings, not internal absolute compiler paths.
fn metadata_has_absolute_paths(metadata: &SolcMetadata) -> bool {
    // Recognize Windows paths even when reading metadata produced on another platform.
    let is_absolute = |path: &str| {
        path.starts_with('/')
            || path.starts_with(r"\\")
            || matches!(path.as_bytes(), [drive, b':', b'/' | b'\\', ..] if drive.is_ascii_alphabetic())
    };
    metadata.language == "Solidity"
        && (metadata.sources.inner.keys().any(|path| is_absolute(path))
            || metadata.settings.remappings.iter().any(|remapping| {
                // Recover a Windows context split at its drive colon. Virtual names alone aren't
                // paths; the remaining context separator must also be present.
                is_absolute(&remapping.path)
                    || remapping.context.as_deref().is_some_and(|context| {
                        is_absolute(context)
                            || (matches!(context.as_bytes(), [drive] if drive.is_ascii_alphabetic())
                                && remapping.name.starts_with(['/', '\\'])
                                && remapping.name.contains(':'))
                    })
            }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use foundry_compilers::multi::MultiCompilerLanguage;
    use std::fs;
    use tempfile::tempdir;

    #[test]
    fn parse_contract_identifiers() {
        let t = ["src/Counter.sol", "src/Counter.sol:Counter", "Counter"];

        let i1 = PathOrContractInfo::from_str(t[0]).unwrap();
        assert_eq!(i1, PathOrContractInfo::Path(PathBuf::from(t[0])));

        let i2 = PathOrContractInfo::from_str(t[1]).unwrap();
        assert_eq!(
            i2,
            PathOrContractInfo::ContractInfo(CompilerContractInfo {
                path: Some("src/Counter.sol".to_string()),
                name: "Counter".to_string()
            })
        );

        let i3 = PathOrContractInfo::from_str(t[2]).unwrap();
        assert_eq!(
            i3,
            PathOrContractInfo::ContractInfo(CompilerContractInfo {
                path: None,
                name: "Counter".to_string()
            })
        );
    }

    #[test]
    fn size_report_uses_configured_limits() {
        let mut contracts = BTreeMap::new();
        contracts.insert(
            "LargeContract".to_string(),
            ContractInfo { runtime_size: 30_000, init_size: 60_000, is_dev_contract: false },
        );

        let default_report =
            SizeReport { contracts: contracts.clone(), limits: ContractSizeLimits::default() };
        assert!(default_report.exceeds_runtime_size_limit());
        assert!(default_report.exceeds_initcode_size_limit());

        let custom_report =
            SizeReport { contracts, limits: ContractSizeLimits::new(131_072, 262_144) };
        assert!(!custom_report.exceeds_runtime_size_limit());
        assert!(!custom_report.exceeds_initcode_size_limit());
        let output: serde_json::Value =
            serde_json::from_str(&custom_report.format_json_output()).unwrap();
        assert_eq!(
            output,
            serde_json::json!({
                "LargeContract": {
                    "runtime_size": 30000,
                    "init_size": 60000,
                    "runtime_margin": 101072,
                    "init_margin": 202144,
                }
            })
        );
    }

    #[test]
    fn contract_size_limits_derive_initcode_limit_from_runtime_limit() {
        assert_eq!(
            ContractSizeLimits::with_runtime_limit(50_000),
            ContractSizeLimits::new(50_000, 100_000)
        );
    }

    #[test]
    fn contract_size_limits_follow_evm_spec() {
        assert_eq!(ContractSizeLimits::for_spec_id(SpecId::OSAKA), ContractSizeLimits::default());
        assert_eq!(
            ContractSizeLimits::for_spec_id(SpecId::AMSTERDAM),
            ContractSizeLimits::new(65_536, 131_072)
        );
    }

    #[test]
    fn sanitized_remapping_paths_stay_inside_the_root() {
        let root = Path::new("/tmp/sources");
        for path in ["../../../etc", "a/../../../etc", "/etc", "./a/../b"] {
            let joined = root.join(sanitize_relative_path(Path::new(path)));
            assert!(
                joined.starts_with(root) && !joined.components().any(|c| c == Component::ParentDir),
                "{path} escaped the root: {}",
                joined.display()
            );
        }

        for (path, expected) in [("src/../lib/", "lib"), ("./a/../b", "b"), ("a/../../lib", "lib")]
        {
            assert_eq!(sanitize_relative_path(Path::new(path)), Path::new(expected));
        }

        // Ordinary relative paths are left alone.
        assert_eq!(
            sanitize_relative_path(Path::new("lib/openzeppelin")),
            Path::new("lib/openzeppelin")
        );
    }

    #[test]
    fn remapping_candidates_respect_targets_choices_and_importers() {
        let temp = tempdir().unwrap();
        let root = temp.path().join("project");
        fs::create_dir_all(root.join("lib/a/src")).unwrap();
        fs::write(root.join("lib/a/src/Target.sol"), "contract Target {}\n").unwrap();
        // A dependency can keep its nested dependencies in a directory the root does not use.
        fs::create_dir_all(root.join("lib/d")).unwrap();
        fs::write(root.join("lib/d/foundry.toml"), "[profile.default]\nlibs = [\"./vendor\"]\n")
            .unwrap();
        // The source graph resolves `File.sol` to this loose copy, but the compiler does not.
        fs::write(root.join("lib/File.sol"), "contract Loose {}\n").unwrap();
        let root = dunce::canonicalize(root).unwrap();
        let paths = ProjectPathsConfig::builder()
            .root(&root)
            .lib(root.join("lib"))
            .lib(root.join("node_modules"))
            .remapping(Remapping::from_str("lib/a/:@alias/=lib/a/src/").unwrap())
            .remapping(Remapping::from_str("lib/a/:File.sol=lib/a/src/Target.sol").unwrap())
            .build::<MultiCompilerLanguage>()
            .unwrap();
        let file = root.join("src/Root.sol");
        let import = Path::new("@alias/Target.sol");

        assert_eq!(
            remapping_candidates(&paths, Path::new("File.sol"), &file),
            BTreeMap::from([(
                "File.sol".to_string(),
                BTreeSet::from(["File.sol=lib/a/src/Target.sol".to_string()])
            )])
        );

        // Dependency importers get a remapping scoped to their own innermost dependency.
        for (importer, scoped) in [
            ("lib/b/src/nested/Dep.sol", "lib/b/:@alias/=lib/a/src/"),
            // Nested dependencies own their files; a loose nested file belongs to its parent.
            ("lib/b/lib/c/src/C.sol", "lib/b/lib/c/:@alias/=lib/a/src/"),
            ("lib/b/lib/Loose.sol", "lib/b/:@alias/=lib/a/src/"),
            ("lib/d/vendor/c/src/C.sol", "lib/d/vendor/c/:@alias/=lib/a/src/"),
            ("lib/d/lib/c/src/C.sol", "lib/d/:@alias/=lib/a/src/"),
            ("node_modules/@scope/c/src/Dep.sol", "node_modules/@scope/c/:@alias/=lib/a/src/"),
            // Soldeer packages start with `@` but are not npm scopes.
            ("lib/@pkg-1.0.0/src/Dep.sol", "lib/@pkg-1.0.0/:@alias/=lib/a/src/"),
            ("lib/@pkg-1.0.0/Dep.sol", "lib/@pkg-1.0.0/:@alias/=lib/a/src/"),
        ] {
            fs::create_dir_all(root.join(importer).parent().unwrap()).unwrap();
            assert_eq!(
                remapping_candidates(&paths, import, &root.join(importer)),
                BTreeMap::from([("@alias/".to_string(), BTreeSet::from([scoped.to_string()]))])
            );
        }

        for (import, file) in [
            (Path::new("@alias/Missing.sol"), file.clone()),
            (import, root.join("lib/Loose.sol")),
            (import, root.join("lib/a/src/Target.sol")),
            (import, temp.path().join("Outside.sol")),
        ] {
            assert_eq!(remapping_candidates(&paths, import, &file), BTreeMap::new());
        }

        for explicit in ["@alias/=missing/", "src/:@alias/=missing/"] {
            let mut paths = paths.clone();
            paths.remappings.push(Remapping::from_str(explicit).unwrap());
            assert_eq!(remapping_candidates(&paths, import, &file), BTreeMap::new());
        }
    }

    #[test]
    fn input_versions_accumulate_across_calls() {
        let a = PathBuf::from("A.sol");
        let b = PathBuf::from("B.sol");
        let old = Version::new(0, 8, 20);
        let new = Version::new(0, 8, 25);
        let first = HashMap::from([(a.clone(), old.clone()), (b.clone(), old.clone())]);
        let compiler = ProjectCompiler::new()
            .input_versions(&first)
            .input_versions([(b.clone(), new.clone())]);

        assert_eq!(compiler.input_versions, HashMap::from([(a, old), (b, new)]));
    }
}
