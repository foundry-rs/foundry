use super::watch::WatchArgs;
use crate::Lockfile;
use clap::Parser;
use eyre::Result;
use forge_lint::{
    linter::Linter,
    sol::{DeniedLintDiagnostics, SolidityLinter},
};
use foundry_cli::{
    opts::{BuildOpts, configure_pcx_from_solc, get_solar_sources_from_compile_output},
    utils::{FoundryPathExt, Git, LoadConfig, cache_local_signatures},
};
use foundry_common::{
    compile::{ContractSizeLimits, ProjectCompiler},
    fs::canonicalize_path,
    shell,
};
use foundry_compilers::{
    CompilationError, FileFilter, Project, ProjectCompileOutput,
    compilers::{Language, multi::MultiCompilerLanguage},
    solc::SolcLanguage,
    utils::source_files_iter,
};
use foundry_config::{
    Config, SkipBuildFilters,
    figment::{
        self, Metadata, Profile, Provider,
        error::Kind::InvalidType,
        value::{Dict, Map, Value},
    },
    filter::{expand_globs, is_ignored_path},
};
use serde::Serialize;
use solar::{
    interface::{Session, config::CompileOpts},
    sema::Compiler,
};
use soldeer_core::install::DependencyStatus;
use std::{
    collections::HashMap,
    fmt::Write,
    path::{Component, Path, PathBuf},
};

foundry_config::merge_impl_figment_convert!(BuildArgs, build);

/// CLI arguments for `forge build`.
///
/// CLI arguments take the highest precedence in the Config/Figment hierarchy.
/// In order to override them in the foundry `Config` they need to be merged into an existing
/// `figment::Provider`, like `foundry_config::Config` is.
///
/// `BuildArgs` implements `figment::Provider` in which all config related fields are serialized and
/// then merged into an existing `Config`, effectively overwriting them.
///
/// Some arguments are marked as `#[serde(skip)]` and require manual processing in
/// `figment::Provider` implementation
#[derive(Clone, Debug, Default, Serialize, Parser)]
#[command(next_help_heading = "Build options", about = None, long_about = None)] // override doc
pub struct BuildArgs {
    /// Build source files from specified paths.
    ///
    /// Only explicitly named files override `lint.ignore` for post-build linting.
    #[serde(skip)]
    pub paths: Option<Vec<PathBuf>>,

    /// Print compiled contract names.
    #[arg(long)]
    #[serde(skip)]
    pub names: bool,

    /// Print compiled contract sizes.
    /// Constructor argument length is not included in the calculation of initcode size.
    #[arg(long)]
    #[serde(skip)]
    pub sizes: bool,

    /// Ignore initcode contract bytecode size limit introduced by EIP-3860.
    #[arg(long, alias = "ignore-initcode-size")]
    #[serde(skip)]
    pub ignore_eip_3860: bool,

    /// Skip the post-build lint step for this invocation.
    ///
    /// Equivalent to setting `lint_on_build = false` under `[lint]` in foundry.toml,
    /// but only for the current command.
    #[arg(long, visible_alias = "skip-lint")]
    #[serde(skip)]
    pub no_lint: bool,

    #[command(flatten)]
    #[serde(flatten)]
    pub build: BuildOpts,

    #[command(flatten)]
    #[serde(skip)]
    pub watch: WatchArgs,
}

impl BuildArgs {
    pub async fn run(self, locked: bool) -> Result<ProjectCompileOutput> {
        let config = self.load_config_unsanitized()?;
        let lint_dirs = [&config.test, &config.script].map(|dir| config.root.join(dir));
        let mut config = config.sanitized();

        if locked {
            self.check_foundry_lock_consistency(&config)?;
        }

        self.install_missing_dependencies(&mut config)?;

        self.check_soldeer_lock_consistency(&config).await;

        let project = config.project()?;

        // Collect sources to compile if build subdirectories specified.
        let mut files = vec![];
        let mut selected_paths = vec![];
        if let Some(paths) = &self.paths {
            for path in paths {
                let joined = project.root().join(path);
                let path = if joined.exists() { &joined } else { path };
                selected_paths.push(path.clone());
                files.extend(source_files_iter(path, MultiCompilerLanguage::FILE_EXTENSIONS));
            }
            if files.is_empty() && config.external_compilers.is_empty() {
                eyre::bail!("No source files found in specified build paths.");
            }
        }

        let format_json = shell::is_json();

        let mut output = ProjectCompiler::new()
            .allow_linked_libraries(config.allow_linked_libraries)
            .external_compilers(&config)
            .files(files.iter().cloned())
            .selected_paths(selected_paths.iter().cloned())
            .dynamic_test_linking(config.dynamic_test_linking)
            .print_compiler_settings(shell::verbosity() >= 2)
            .print_names(self.names)
            .print_sizes(self.sizes)
            .ignore_eip_3860(self.ignore_eip_3860)
            .size_limits(contract_size_limits(&config))
            .bail(!format_json)
            .compile(&project)?;

        // Cache project selectors.
        cache_local_signatures(&output)?;

        if format_json && (!self.names && !self.sizes || output.has_compiler_errors()) {
            sh_println!("{}", serde_json::to_string_pretty(&output.output())?)?;
        }
        if format_json && output.has_compiler_errors() {
            std::process::exit(1);
        }

        // Only run the `SolidityLinter` if lint on build and no compilation errors.
        if !self.no_lint
            && config.lint.lint_on_build
            && !output.output().errors.iter().any(|e| e.is_error())
            && let Err(err) =
                Self::lint(&project, &config, files, &selected_paths, &lint_dirs, &mut output)
        {
            if err.downcast_ref::<DeniedLintDiagnostics>().is_none() {
                emit_lint_failure_notice();
            }
            return Err(err.wrap_err("post-build lint step failed"));
        }

        Ok(output)
    }

    fn lint(
        project: &Project,
        config: &Config,
        files: Vec<PathBuf>,
        selected_paths: &[PathBuf],
        lint_dirs: &[PathBuf; 2],
        output: &mut ProjectCompileOutput,
    ) -> Result<()> {
        let format_json = shell::is_json();
        if project.compiler.solc.is_some() && !shell::is_quiet() {
            let linter = SolidityLinter::new(config.project_paths())
                .with_json_emitter(format_json)
                .with_description(!format_json)
                .with_severity(if config.lint.severity.is_empty() {
                    None
                } else {
                    Some(config.lint.severity.clone())
                })
                .without_lints(if config.lint.exclude_lints.is_empty() {
                    None
                } else {
                    Some(
                        config
                            .lint
                            .exclude_lints
                            .iter()
                            .filter_map(|s| s.parse::<forge_lint::sol::SolLint>().ok())
                            .collect(),
                    )
                })
                .with_lint_specific(&config.lint.lint_specific);

            // Expand ignore globs and canonicalize from the get go
            let ignored = expand_globs(&config.root, config.lint.ignore.iter())?
                .iter()
                .flat_map(canonicalize_path)
                .collect::<Vec<_>>();

            let skip = SkipBuildFilters::new(config.skip.clone(), config.root.clone());
            let curr_dir = std::env::current_dir()?;
            let mut policy_paths = HashMap::new();
            let input_files = if selected_paths.is_empty() {
                config
                    .project_paths::<SolcLanguage>()
                    .input_files_iter()
                    .filter(|p| skip.is_match(p) && !is_ignored_path(p, &ignored, &curr_dir))
                    .collect()
            } else {
                let mut targets = Vec::new();
                for file in files.into_iter().filter(|p| p.is_sol() && skip.is_match(p)) {
                    let source = curr_dir.join(&file);
                    let path = lint_target_path(source.clone(), project.root())?;
                    if !ignored.is_empty()
                        && !selected_paths.contains(&file)
                        && (is_ignored_path(&path, &ignored, &curr_dir)
                            || is_ignored_path(&canonicalize_path(&path)?, &ignored, &curr_dir))
                    {
                        continue;
                    }
                    if path != source {
                        policy_paths.insert(source.clone(), path);
                    }
                    targets.push(source);
                }
                // An empty target list would load the entire compilation graph.
                if targets.is_empty() {
                    return Ok(());
                }
                // Match the configured directories for lint policy. Keep compilation source names
                // for Solar so it resolves relative imports from the same directory as solc.
                for (dir, canonical) in lint_dirs.iter().zip([&config.test, &config.script]) {
                    if dir != canonical && dir.is_dir() {
                        let dir = lint_target_path(dir.clone(), project.root())?;
                        for source in &targets {
                            let path = policy_paths.get(source).unwrap_or(source);
                            if let Some(prefix) = path.ancestors().find(|p| {
                                *p == dir
                                    || (p.as_os_str().eq_ignore_ascii_case(dir.as_os_str())
                                        && canonicalize_path(p).as_ref().ok() == Some(canonical))
                            }) {
                                let policy_path = canonical.join(path.strip_prefix(prefix)?);
                                policy_paths.insert(source.clone(), policy_path);
                            }
                        }
                    }
                }
                targets
            };

            let solar_sources =
                get_solar_sources_from_compile_output(config, output, Some(&input_files), None)?;
            if solar_sources.input.sources.is_empty() {
                if !input_files.is_empty() {
                    sh_warn!("unable to lint. Solar only supports Solidity versions >=0.8.0")?;
                }
                return Ok(());
            }

            // NOTE(rusowsky): Once solar can drop unsupported versions, rather than creating a new
            // compiler, we should reuse the parser from the project output.
            let opts = CompileOpts::default();
            let mut compiler =
                Compiler::new(Session::builder().opts(opts).with_stderr_emitter().build());

            // Load the solar-compatible sources to the pcx before linting
            compiler.enter_mut(|compiler| {
                let mut pcx = compiler.parse();
                configure_pcx_from_solc(&mut pcx, &config.project_paths(), &solar_sources, true);
                pcx.set_resolve_imports(true);
                pcx.parse();
            });

            let linter = linter.with_policy_paths(policy_paths);
            linter.lint(&input_files, config.deny, &mut compiler)?;
        }

        Ok(())
    }

    /// Returns the `Project` for the current workspace
    ///
    /// This loads the `foundry_config::Config` for the current workspace (see
    /// [`foundry_config::utils::find_project_root`] and merges the cli `BuildArgs` into it before
    /// returning [`foundry_config::Config::project()`]
    pub fn project(&self) -> Result<Project> {
        self.build.project()
    }

    /// Returns whether `BuildArgs` was configured with `--watch`
    pub const fn is_watch(&self) -> bool {
        self.watch.watch.is_some()
    }

    /// Returns the [`watchexec::Config`] necessary to bootstrap a new watch loop.
    pub(crate) fn watchexec_config(&self) -> Result<watchexec::Config> {
        // Use the path arguments or if none where provided the `src`, `test` and `script`
        // directories as well as the `foundry.toml` configuration file.
        self.watch.watchexec_config(|| {
            let config = self.load_config()?;
            let foundry_toml: PathBuf = config.root.join(Config::FILE_NAME);
            Ok([config.src, config.test, config.script, foundry_toml])
        })
    }

    /// Check soldeer.lock file consistency using soldeer_core APIs
    async fn check_soldeer_lock_consistency(&self, config: &Config) {
        let soldeer_lock_path = config.root.join("soldeer.lock");
        if !soldeer_lock_path.exists() {
            return;
        }

        // Note: read_lockfile returns Ok with empty entries for malformed files
        let Ok(lockfile) = soldeer_core::lock::read_lockfile(&soldeer_lock_path) else {
            return;
        };

        let deps_dir = config.root.join("dependencies");
        for entry in &lockfile.entries {
            let dep_name = entry.name();

            // Use soldeer_core's integrity check
            match soldeer_core::install::check_dependency_integrity(entry, &deps_dir).await {
                Ok(status) => {
                    // Check if status indicates a problem
                    if matches!(
                        status,
                        DependencyStatus::Missing | DependencyStatus::FailedIntegrity
                    ) {
                        sh_warn!("Dependency '{}' integrity check failed: {:?}", dep_name, status)
                            .ok();
                    }
                }
                Err(e) => {
                    sh_warn!("Dependency '{}' integrity check error: {}", dep_name, e).ok();
                }
            }
        }
    }

    /// Checks foundry.lock file consistency with Git submodules.
    fn check_foundry_lock_consistency(&self, config: &Config) -> Result<()> {
        let git = Git::new(&config.root);
        let mut lockfile = Lockfile::new(&config.root).with_git(&git);
        let mismatches = lockfile.check()?;
        if mismatches.is_empty() {
            return Ok(());
        }

        let mut message = String::from("foundry.lock does not match installed dependencies:");
        for mismatch in mismatches {
            write!(message, "\n  {mismatch}")?;
        }
        Err(eyre::eyre!(message))
    }
}

fn contract_size_limits(config: &Config) -> ContractSizeLimits {
    config
        .code_size_limit
        .map(ContractSizeLimits::with_runtime_limit)
        .or_else(|| {
            config
                .networks
                .contract_size_limits()
                .map(|limits| ContractSizeLimits::new(limits.runtime, limits.initcode))
        })
        .unwrap_or_else(|| ContractSizeLimits::for_spec_id(config.evm_spec_id()))
}
/// Notice shown on lint-on-build failure; printed separately so it survives single-line
/// cause-chain rendering.
const LINT_FAILURE_NOTICE: &str = "\
note: internal lint engine failure (compilation itself succeeded).
note: please file a bug report at
      https://github.com/foundry-rs/foundry/issues/new?template=BUG-FORM.yml
      and attach the full output above.
help: rerun with `--no-lint` to skip linting for this build, or consider temporarily
      disabling forge lint on build:
      https://getfoundry.sh/forge/linting#disable-linting-on-build
";

fn emit_lint_failure_notice() {
    if shell::is_json() {
        return;
    }
    let _ = sh_eprintln!("\n{LINT_FAILURE_NOTICE}");
}

/// Uses on-disk path names for lint policy while preserving symlinks within the project.
fn lint_target_path(path: PathBuf, root: &Path) -> Result<PathBuf> {
    if canonicalize_path(&path)? == path {
        return Ok(path);
    }
    let mut target = PathBuf::new();
    for component in path.components() {
        match component {
            Component::ParentDir if target.is_symlink() => {
                target = canonicalize_path(target.join(".."))?;
            }
            Component::ParentDir => {
                target.pop();
            }
            Component::Normal(name) => {
                target.push(name);
                let resolved = canonicalize_path(&target)?;
                if resolved == root && !target.starts_with(root) {
                    target = resolved;
                } else if let Some(actual) = resolved.file_name()
                    && actual != name
                    && !target.is_symlink()
                {
                    target.set_file_name(actual);
                }
            }
            _ => target.push(component),
        }
    }
    Ok(target)
}

// Make this args a `figment::Provider` so that it can be merged into the `Config`
impl Provider for BuildArgs {
    fn metadata(&self) -> Metadata {
        Metadata::named("Build Args Provider")
    }

    fn data(&self) -> Result<Map<Profile, Dict>, figment::Error> {
        let value = Value::serialize(self)?;
        let error = InvalidType(value.to_actual(), "map".into());
        let mut dict = value.into_dict().ok_or(error)?;

        if self.names {
            dict.insert("names".to_string(), true.into());
        }

        if self.sizes {
            dict.insert("sizes".to_string(), true.into());
        }

        if self.ignore_eip_3860 {
            dict.insert("ignore_eip_3860".to_string(), true.into());
        }

        Ok(Map::from([(Config::selected_profile(), dict)]))
    }
}
