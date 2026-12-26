use super::watch::WatchArgs;
use crate::Lockfile;
use alloy_primitives::{B256, Keccak256};
use clap::Parser;
use eyre::Result;
use forge_lint::{
    linter::Linter,
    sol::{DeniedLintDiagnostics, LintCapture, SolidityLinter, lint_policy_path},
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
    solc::{SolcLanguage, SolcVersionedInput},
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
use serde::{Deserialize, Serialize};
use solar::{
    interface::{Session, SourceMap, config::CompileOpts, source_map::FileName},
    sema::Compiler,
};
use soldeer_core::install::DependencyStatus;
use std::{
    collections::HashSet,
    fmt::Write,
    io::Write as _,
    path::{Path, PathBuf},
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
        let mut config = self.load_config()?;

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
            && let Err(err) = Self::lint(&project, &config, files, &selected_paths, &mut output)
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

            // Directory builds can discover files through either spelling of an ignored symlink.
            let mut ignored = Vec::new();
            for path in expand_globs(&config.root, config.lint.ignore.iter())? {
                if let Ok(resolved) = canonicalize_path(&path)
                    && resolved != path
                {
                    ignored.push(resolved);
                }
                ignored.push(path);
            }

            let skip = SkipBuildFilters::new(config.skip.clone(), config.root.clone());
            let curr_dir = std::env::current_dir()?;
            let input_files = if selected_paths.is_empty() {
                config
                    .project_paths::<SolcLanguage>()
                    .input_files_iter()
                    .filter(|p| skip.is_match(p) && !is_ignored_path(p, &ignored, &curr_dir))
                    .collect()
            } else {
                let mut targets = Vec::new();
                for file in files.into_iter().filter(|p| p.is_sol() && skip.is_match(p)) {
                    // Keep the compilation source name so relative imports resolve through it.
                    let path = curr_dir.join(&file);
                    if !ignored.is_empty()
                        && !selected_paths.contains(&file)
                        && is_ignored_build_entry(&path, &ignored, &curr_dir)?
                    {
                        continue;
                    }
                    targets.push(path);
                }
                // An empty target list would load the entire compilation graph.
                if targets.is_empty() {
                    return Ok(());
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
            let mut opts = CompileOpts::default();
            // A worker lints whole files. Workers beyond the number of linted files only spawn,
            // wake up and spin, which costs more than the lint itself on a cached build. Do not
            // cap the pool at one thread: solar runs such a pool on the current thread, so the
            // analysis of all imported sources would run serially.
            if input_files.len() > 1 {
                opts.threads = opts.threads().get().min(input_files.len()).into();
            }
            let cache = LintCache::new(config, &input_files, &solar_sources, format_json);
            // `--force` relints even when cleaning failed to remove the stored result.
            if !config.force
                && let Some(cache) = &cache
                && let Some(result) = cache.replay()
            {
                return result;
            }
            let linter = linter.with_capture(cache.as_ref().map(LintCache::capture));

            let mut compiler =
                Compiler::new(Session::builder().opts(opts).with_stderr_emitter().build());
            if let Some(cache) = &cache {
                let sess = compiler.sess();
                sess.dcx.set_emitter(Box::new(
                    cache.capture().human_emitter().source_map(Some(sess.clone_source_map())),
                ));
            }

            // Load the solar-compatible sources to the pcx before linting
            compiler.enter_mut(|compiler| {
                let mut pcx = compiler.parse();
                configure_pcx_from_solc(&mut pcx, &config.project_paths(), &solar_sources, true);
                pcx.set_resolve_imports(true);
                pcx.parse();
            });

            let result = linter.lint(&input_files, config.deny, &mut compiler);
            if let Some(cache) = &cache {
                cache.store(&compiler.sess().clone_source_map(), &result);
            }
            result?;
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
        let mut missing = Vec::new();
        let mut modified = Vec::new();
        for entry in &lockfile.entries {
            let dep = || format!("{}~{}", entry.name(), entry.version());

            // Use soldeer_core's integrity check
            match soldeer_core::install::check_dependency_integrity(entry, &deps_dir).await {
                Ok(DependencyStatus::Missing) => missing.push(dep()),
                Ok(DependencyStatus::FailedIntegrity) => modified.push(dep()),
                Ok(DependencyStatus::Installed) => {}
                Err(e) => {
                    sh_warn!("Dependency '{}' integrity check error: {}", entry.name(), e).ok();
                }
            }
        }

        if !missing.is_empty() {
            sh_warn!(
                "Soldeer dependencies listed in `soldeer.lock` are not installed: {}. Run `forge soldeer install` to install them.",
                missing.join(", ")
            )
            .ok();
        }
        if !modified.is_empty() {
            sh_warn!(
                "Soldeer dependencies do not match `soldeer.lock`: {}. Save any local changes before running `forge soldeer install` to reinstall them.",
                modified.join(", ")
            )
            .ok();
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

/// A directory entry can pass through an ignored directory before a symlink leads outside it.
fn is_ignored_build_entry(path: &Path, ignored: &[PathBuf], curr_dir: &Path) -> Result<bool> {
    if is_ignored_path(path, ignored, curr_dir) {
        return Ok(true);
    }
    for entry in path.ancestors() {
        let resolved = canonicalize_path(entry)?;
        if is_ignored_path(&resolved, ignored, curr_dir) {
            return Ok(true);
        }
        // A canonical prefix has no aliases left. A trailing `..` leaves its lexical parent.
        if resolved == entry || entry.ends_with("..") {
            break;
        }
    }
    Ok(false)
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

/// Stored output of a lint-on-build run.
#[derive(Serialize, Deserialize)]
struct LintCacheEntry {
    key: B256,
    output: String,
    denied: Option<String>,
}

/// Replays the last lint-on-build run while all of its inputs are unchanged.
///
/// Several lints analyze the whole project (inheritance, internal call graphs), so a result is
/// only reused when the entire source set, the project paths, the lint configuration and the
/// binary are unchanged. A new lint input, such as an environment variable or a CLI flag, must be
/// added to the key in [`Self::new`].
struct LintCache {
    path: PathBuf,
    key: B256,
    /// Sources whose contents are part of the key.
    sources: HashSet<PathBuf>,
    capture: LintCapture,
}

impl LintCache {
    /// Returns the cache for this run's inputs, or `None` when caching is off.
    fn new(
        config: &Config,
        input_files: &[PathBuf],
        solar_sources: &SolcVersionedInput,
        format_json: bool,
    ) -> Option<Self> {
        if !config.cache || std::env::var_os("FOUNDRY_LINT_UI_TESTING").is_some() {
            return None;
        }
        // Development builds can share a version string, so the binary is part of the key too.
        // Its path tells apart builds whose modification times are pinned, such as in Nix.
        let exe_path = std::env::current_exe().ok()?;
        let exe_path = foundry_common::fs::canonicalize_path(&exe_path).unwrap_or(exe_path);
        let exe = std::fs::metadata(&exe_path).ok()?;
        let mut hasher = Keccak256::new();
        let mut hash = |part: &str| {
            hasher.update((part.len() as u64).to_le_bytes());
            hasher.update(part);
        };
        hash(foundry_common::version::SHORT_VERSION);
        hash(&exe_path.to_string_lossy());
        hash(&format!("{} {:?}", exe.len(), exe.modified().ok()));
        hash(&format!("{:?}", std::env::current_dir().ok()));
        hash(&format!("{:?} {format_json}", LintCapture::stderr_color()));
        // On Windows, canonicalization only switches existing paths to `/` separators, so the
        // cache directory created by the first run would otherwise change the key.
        let mut project_paths = config.project_paths::<SolcLanguage>();
        project_paths.slash_paths();
        hash(&format!("{project_paths:?}"));
        hash(&format!("{:?} {:?}", config.lint, config.deny));
        hash(&format!("{:?}", solar_sources.cli_settings));
        hash(&format!("{input_files:?}"));
        // A retargeted directory symlink can change whether an input gets the test or script
        // rules.
        let path_config = config.project_paths();
        for path in input_files {
            hash(&format!("{:?}", lint_policy_path(&path_config, path)));
        }
        let mut sources = HashSet::new();
        for (path, source) in &solar_sources.input.sources {
            hash(&path.to_string_lossy());
            hash(&source.content);
            sources.insert(path.clone());
        }
        Some(Self {
            path: config.lint_cache_path(),
            key: hasher.finalize(),
            sources,
            capture: LintCapture::default(),
        })
    }

    /// The capture the linter must write into for [`Self::store`] to save the run.
    fn capture(&self) -> LintCapture {
        self.capture.clone()
    }

    /// Prints the stored run and returns its result, or `None` when no run with this key is
    /// stored.
    fn replay(&self) -> Option<Result<()>> {
        let entry = foundry_common::fs::read_json_file::<LintCacheEntry>(&self.path).ok()?;
        if entry.key != self.key {
            return None;
        }
        // Write the bytes the emitter wrote, bypassing the shell's own color handling.
        let mut stderr = std::io::stderr().lock();
        std::io::Write::write_all(&mut stderr, entry.output.as_bytes()).ok()?;
        Some(match entry.denied {
            Some(denied) => Err(DeniedLintDiagnostics::new(denied).into()),
            None => Ok(()),
        })
    }

    /// Stores a finished run. Runs that failed for other reasons than denied lints are not stored.
    fn store(&self, source_map: &SourceMap, result: &Result<()>) {
        let denied = match result {
            Ok(()) => None,
            Err(err) => match err.downcast_ref::<DeniedLintDiagnostics>() {
                Some(denied) => Some(denied.to_string()),
                None => return,
            },
        };
        // Solar resolves some imports from disk. Those files are not part of the key, and a new
        // file on another search path could change how they resolve, so such runs are not stored.
        if source_map
            .files()
            .iter()
            .any(|file| matches!(&file.name, FileName::Real(path) if !self.sources.contains(path)))
        {
            return;
        }
        let Some(output) = self.capture.output().and_then(|output| String::from_utf8(output).ok())
        else {
            return;
        };
        let Ok(bytes) = serde_json::to_vec(&LintCacheEntry { key: self.key, output, denied })
        else {
            return;
        };
        let Some(parent) = self.path.parent() else { return };
        let _ = std::fs::create_dir_all(parent);
        if let Ok(mut tmp) = tempfile::NamedTempFile::new_in(parent)
            && tmp.write_all(&bytes).is_ok()
        {
            let _ = tmp.persist(&self.path);
        }
    }
}
