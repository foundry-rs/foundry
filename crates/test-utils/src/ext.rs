use crate::{
    prj::{TestCommand, TestProject, setup_forge},
    util::copy_dir_filtered,
};
use foundry_compilers::PathStyle;
use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
};

/// External test builder
#[derive(Clone, Debug)]
#[must_use = "ExtTester does nothing unless you `run` it"]
pub struct ExtTester {
    pub org: &'static str,
    pub name: &'static str,
    pub rev: &'static str,
    pub style: PathStyle,
    pub fork_block: Option<u64>,
    pub fuzz_runs: u32,
    pub args: Vec<String>,
    pub envs: Vec<(String, String)>,
    pub install_commands: Vec<Vec<String>>,
    pub python_packages: Vec<String>,
    pub verbosity: String,
    /// Builds with the sibling Solar binary instead of solc.
    pub solar: bool,
}

impl ExtTester {
    /// Creates a new external test builder.
    pub fn new(org: &'static str, name: &'static str, rev: &'static str) -> Self {
        Self {
            org,
            name,
            rev,
            style: PathStyle::Dapptools,
            fork_block: None,
            fuzz_runs: 32,
            args: vec![],
            envs: vec![],
            install_commands: vec![],
            python_packages: vec![],
            verbosity: "-vvv".to_string(),
            solar: false,
        }
    }

    /// Sets the path style.
    pub const fn style(mut self, style: PathStyle) -> Self {
        self.style = style;
        self
    }

    /// Sets the fork block.
    pub const fn fork_block(mut self, fork_block: u64) -> Self {
        self.fork_block = Some(fork_block);
        self
    }

    /// Sets the number of fuzz runs.
    pub const fn fuzz_runs(mut self, fuzz_runs: u32) -> Self {
        self.fuzz_runs = fuzz_runs;
        self
    }

    /// Builds and tests the project with the sibling Solar binary instead of solc.
    pub const fn solar(mut self) -> Self {
        self.solar = true;
        self
    }

    /// Adds an argument to the forge command.
    pub fn arg(mut self, arg: impl Into<String>) -> Self {
        self.args.push(arg.into());
        self
    }

    /// Adds multiple arguments to the forge command.
    pub fn args<I, A>(mut self, args: I) -> Self
    where
        I: IntoIterator<Item = A>,
        A: Into<String>,
    {
        self.args.extend(args.into_iter().map(Into::into));
        self
    }

    /// Sets the verbosity
    pub fn verbosity(mut self, verbosity: usize) -> Self {
        self.verbosity = format!("-{}", "v".repeat(verbosity));
        self
    }

    /// Adds an environment variable to the forge command.
    pub fn env(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        self.envs.push((key.into(), value.into()));
        self
    }

    /// Adds multiple environment variables to the forge command.
    pub fn envs<I, K, V>(mut self, envs: I) -> Self
    where
        I: IntoIterator<Item = (K, V)>,
        K: Into<String>,
        V: Into<String>,
    {
        self.envs.extend(envs.into_iter().map(|(k, v)| (k.into(), v.into())));
        self
    }

    /// Adds a command to run after the project is cloned.
    ///
    /// Commands run in the project's root directory as alternatives, stopping at the first success.
    /// If commands are configured and all fail, the test fails before running Forge.
    pub fn install_command(mut self, command: &[&str]) -> Self {
        self.install_commands.push(command.iter().map(|s| s.to_string()).collect());
        self
    }

    /// Adds a Python package to install in a fixture-local virtual environment.
    pub fn python_package(mut self, package: impl Into<String>) -> Self {
        self.python_packages.push(package.into());
        self
    }

    pub fn setup_forge_prj(&self, recursive: bool) -> (TestProject, TestCommand) {
        let (prj, mut test_cmd) = setup_forge(self.name, self.style.clone());

        // Wipe the default structure.
        prj.wipe();

        // Clone the external repository.
        let repo_url = format!("https://github.com/{}/{}.git", self.org, self.name);
        let root = prj.root().to_str().unwrap();
        clone_fixture(&repo_url, root);

        // Checkout the revision.
        if self.rev.is_empty() {
            let mut git = Command::new("git");
            git.current_dir(root).args(["log", "-n", "1"]);
            test_debug!("$ {git:?}");
            let output = git.output().unwrap();
            assert!(output.status.success(), "git log failed: {output:?}");
            let stdout = String::from_utf8(output.stdout).unwrap();
            let commit = stdout.lines().next().unwrap().split_whitespace().nth(1).unwrap();
            panic!("pin to latest commit: {commit}");
        }
        checkout_revision(root, self.rev, recursive);

        // Put fixture-local Python packages and the sibling forge binary first on PATH.
        let mut new_paths = Vec::new();
        if let Some(python_bin_dir) = self.install_python_packages(root) {
            new_paths.push(python_bin_dir);
        }
        let forge_bin = prj.foundry_bin_path("forge");
        let forge_dir = forge_bin.parent().expect("forge path should have a parent");
        new_paths.push(forge_dir.to_path_buf());
        let existing_path = std::env::var_os("PATH").unwrap_or_default();
        new_paths.extend(std::env::split_paths(&existing_path));

        let joined_path = std::env::join_paths(new_paths).expect("failed to join PATH");
        test_cmd.env("PATH", joined_path);

        (prj, test_cmd)
    }

    fn install_python_packages(&self, root: &str) -> Option<PathBuf> {
        if self.python_packages.is_empty() {
            return None;
        }

        let venv = Path::new(root).join(".foundry-ext-venv");
        let mut venv_cmd = Command::new("python3");
        venv_cmd.args(["-m", "venv"]).arg(&venv);
        test_debug!("cd {root}; {venv_cmd:?}");
        let status = venv_cmd.current_dir(root).status().expect("failed to create Python venv");
        assert!(status.success(), "python venv creation failed: {status}");

        let bin_dir = venv.join(if cfg!(windows) { "Scripts" } else { "bin" });
        let pip = bin_dir.join(if cfg!(windows) { "pip.exe" } else { "pip" });
        for package in &self.python_packages {
            let mut pip_cmd = Command::new(&pip);
            pip_cmd.args(["install", "--disable-pip-version-check"]).arg(package).current_dir(root);
            test_debug!("cd {root}; {pip_cmd:?}");
            let status = pip_cmd.status().expect("failed to install Python package");
            assert!(status.success(), "Python package install failed: {status}");
        }

        Some(bin_dir)
    }

    pub fn run_install_commands(&self, root: &str) {
        for install_command in &self.install_commands {
            let mut install_cmd = Command::new(&install_command[0]);
            install_cmd.args(&install_command[1..]).current_dir(root);
            test_debug!("cd {root}; {install_cmd:?}");
            match install_cmd.status() {
                Ok(s) => {
                    test_debug!("\n\n{install_cmd:?}: {s}");
                    if s.success() {
                        return;
                    }
                }
                Err(e) => {
                    eprintln!("\n\n{install_cmd:?}: {e}");
                }
            }
        }
        assert!(self.install_commands.is_empty(), "all dependency installation commands failed");
    }

    /// Runs the test, reusing compiler artifacts when `FOUNDRY_EXTERNAL_TEST_CACHE` is set.
    ///
    /// Fixtures must use the default `out` and `cache` directories. Sources and test-state caches
    /// are refreshed for every run; Forge still validates compiler settings and source hashes.
    pub fn run(&self) {
        let (prj, mut test_cmd) = self.setup_forge_prj(true);

        // Stable paths preserve compiler-cache remappings across fresh fixture checkouts.
        // Solar runs keep their own cache, so they do not replace the solc artifacts.
        let cache_key =
            if self.solar { format!("{}-solar", self.rev) } else { self.rev.to_string() };
        let cached_root = std::env::var_os("FOUNDRY_EXTERNAL_TEST_CACHE")
            .map(|root| PathBuf::from(root).join(self.org).join(self.name).join(cache_key));
        let mut cache_lock = cached_root.as_ref().map(|root| {
            fs::create_dir_all(root.parent().unwrap()).unwrap();
            crate::fd_lock::new_lock(root.with_extension("lock"))
        });
        let _cache_guard = cache_lock.as_mut().map(|lock| lock.write().unwrap());
        let root = if let Some(root) = &cached_root {
            prepare_cached_project(prj.root(), root);
            root.as_path()
        } else {
            prj.root()
        };
        test_cmd.current_dir(root);

        // Run installation command.
        self.run_install_commands(root.to_str().unwrap());

        // Run the tests.
        test_cmd.arg("test");
        test_cmd.args(&self.args);
        if self.solar {
            test_cmd.arg("--use").arg(prj.ensure_foundry_bin("solar"));
        }
        test_cmd.args([
            format!("--fuzz-runs={}", self.fuzz_runs),
            "--ffi".to_string(),
            self.verbosity.clone(),
        ]);

        test_cmd.envs(self.envs.iter().map(|(k, v)| (k, v)));
        if let Some(fork_block) = self.fork_block {
            test_cmd.env("FOUNDRY_ETH_RPC_URL", crate::rpc::next_http_archive_rpc_url());
            test_cmd.env("FOUNDRY_FORK_BLOCK_NUMBER", fork_block.to_string());
        }
        test_cmd.env("FOUNDRY_INVARIANT_DEPTH", "15");
        test_cmd.env("FOUNDRY_ALLOW_INTERNAL_EXPECT_REVERT", "true");

        test_cmd.assert_success();
        if let Some(root) = &cached_root {
            retain_compiler_artifacts(root);
        }
    }
}

/// Refreshes a cached fixture, retaining only compiler artifacts and their cache metadata.
fn prepare_cached_project(source: &Path, target: &Path) {
    retain_compiler_artifacts(target);
    copy_dir_filtered(source, target).unwrap();
}

fn retain_compiler_artifacts(target: &Path) {
    fs::create_dir_all(target).unwrap();
    for entry in fs::read_dir(target).unwrap() {
        let entry = entry.unwrap();
        if entry.file_name() != "out" && entry.file_name() != "cache" {
            remove_cache_entry(&entry);
        }
    }
    let cache = target.join("cache");
    if cache.is_dir() {
        for entry in fs::read_dir(&cache).unwrap() {
            let entry = entry.unwrap();
            if entry.file_name() != "solidity-files-cache.json" {
                remove_cache_entry(&entry);
            }
        }
    }
}

fn remove_cache_entry(entry: &fs::DirEntry) {
    if entry.file_type().unwrap().is_dir() {
        fs::remove_dir_all(entry.path()).unwrap();
    } else {
        fs::remove_file(entry.path()).unwrap();
    }
}

/// Clones fixture history without downloading unused file contents or default-branch submodules.
fn clone_fixture(repo_url: &str, root: &str) {
    let mut git = Command::new("git");
    git.args(["clone", "--filter=blob:none", "--no-checkout", "--no-recurse-submodules"])
        .args([repo_url, root]);
    test_debug!("$ {git:?}");
    let status = git.status().unwrap();
    assert!(status.success(), "git clone failed: {status}");
}

/// Checks out a fixture revision and restores its pinned submodule revisions.
fn checkout_revision(root: &str, rev: &str, recursive: bool) {
    checkout_revision_inner(root, rev, recursive, None);
}

fn checkout_revision_inner(root: &str, rev: &str, recursive: bool, allowed_protocol: Option<&str>) {
    let mut git = Command::new("git");
    if let Some(protocol) = allowed_protocol {
        git.env("GIT_ALLOW_PROTOCOL", protocol);
    }
    git.current_dir(root).args(["checkout", rev]);
    test_debug!("$ {git:?}");
    let status = git.status().unwrap();
    assert!(status.success(), "git checkout failed: {status}");

    if recursive {
        // Initialize submodules only after selecting the fixture revision. Sync each parent's
        // URLs before updating its children, including when revisiting an existing checkout.
        // Filter blobs rather than history so install/update regressions can resolve branch refs.
        for args in [
            &["-c", "submodule.recurse=false", "submodule", "sync"][..],
            &[
                "-c",
                "submodule.recurse=false",
                "submodule",
                "update",
                "--init",
                "--checkout",
                "--filter=blob:none",
            ][..],
            &[
                "submodule",
                "foreach",
                "--recursive",
                "git -c submodule.recurse=false submodule sync && git -c submodule.recurse=false \
                 submodule update --init --checkout --filter=blob:none",
            ][..],
        ] {
            let mut git = Command::new("git");
            if let Some(protocol) = allowed_protocol {
                git.env("GIT_ALLOW_PROTOCOL", protocol);
            }
            git.current_dir(root).args(args);
            test_debug!("$ {git:?}");
            let status = git.status().unwrap();
            assert!(status.success(), "git {args:?} failed: {status}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use reqwest::Url;

    #[cfg(unix)]
    use std::os::unix::fs::symlink;

    fn git(root: &Path, args: &[&str]) -> String {
        let output = Command::new("git")
            .current_dir(root)
            .args([
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.com",
                "-c",
                "commit.gpgsign=false",
            ])
            .args(args)
            .output()
            .unwrap();
        assert!(output.status.success(), "{args:?}: {}", String::from_utf8_lossy(&output.stderr));
        String::from_utf8(output.stdout).unwrap().trim().to_string()
    }

    #[test]
    fn checkout_revision_restores_pinned_submodule() {
        let temp = tempfile::tempdir().unwrap();
        let dependency = temp.path().join("dependency");
        let fixture = temp.path().join("fixture");
        fs::create_dir(&dependency).unwrap();
        fs::create_dir(&fixture).unwrap();
        git(&dependency, &["init"]);
        fs::write(dependency.join("draft.sol"), "old interface").unwrap();
        git(&dependency, &["add", "."]);
        git(&dependency, &["commit", "-m", "old interface"]);
        let pinned_dependency = git(&dependency, &["rev-parse", "HEAD"]);

        git(&fixture, &["init"]);
        git(
            &fixture,
            &[
                "-c",
                "protocol.file.allow=always",
                "submodule",
                "add",
                dependency.to_str().unwrap(),
                "lib/dependency",
            ],
        );
        git(&fixture, &["commit", "-am", "pin old dependency"]);
        let pinned_fixture = git(&fixture, &["rev-parse", "HEAD"]);
        git(&fixture, &["config", "submodule.recurse", "false"]);

        let submodule = fixture.join("lib/dependency");
        git(&submodule, &["mv", "draft.sol", "interface.sol"]);
        git(&submodule, &["commit", "-m", "rename interface"]);
        git(&fixture, &["commit", "-am", "update dependency"]);
        let updated_fixture = git(&fixture, &["rev-parse", "HEAD"]);

        // Checking out only the parent leaves the dependency at the newer revision.
        checkout_revision(fixture.to_str().unwrap(), &pinned_fixture, false);
        assert!(!submodule.join("draft.sol").exists());
        assert!(submodule.join("interface.sol").exists());

        checkout_revision(fixture.to_str().unwrap(), &updated_fixture, false);
        git(&fixture, &["config", "submodule.lib/dependency.update", "merge"]);
        checkout_revision(fixture.to_str().unwrap(), &pinned_fixture, true);
        assert_eq!(git(&submodule, &["rev-parse", "HEAD"]), pinned_dependency);
        assert!(submodule.join("draft.sol").exists());
        assert!(!submodule.join("interface.sol").exists());
        assert!(git(&fixture, &["status", "--porcelain"]).is_empty());
    }

    #[test]
    fn checkout_revision_syncs_nested_submodule_after_parent_checkout() {
        let temp = tempfile::tempdir().unwrap();
        let old_nested = temp.path().join("old-nested");
        let new_nested = temp.path().join("new-nested");
        let dependency = temp.path().join("dependency");
        let fixture = temp.path().join("fixture");

        for (repository, file) in [(&old_nested, "old.sol"), (&new_nested, "new.sol")] {
            fs::create_dir(repository).unwrap();
            git(repository, &["init"]);
            fs::write(repository.join(file), file).unwrap();
            git(repository, &["add", "."]);
            git(repository, &["commit", "-m", file]);
        }
        let pinned_nested = git(&old_nested, &["rev-parse", "HEAD"]);

        fs::create_dir(&dependency).unwrap();
        git(&dependency, &["init"]);
        git(
            &dependency,
            &[
                "-c",
                "protocol.file.allow=always",
                "submodule",
                "add",
                old_nested.to_str().unwrap(),
                "lib/nested",
            ],
        );
        git(&dependency, &["commit", "-am", "pin old nested dependency"]);
        let pinned_dependency = git(&dependency, &["rev-parse", "HEAD"]);

        fs::create_dir(&fixture).unwrap();
        git(&fixture, &["init"]);
        git(
            &fixture,
            &[
                "-c",
                "protocol.file.allow=always",
                "submodule",
                "add",
                dependency.to_str().unwrap(),
                "lib/dependency",
            ],
        );
        git(&fixture, &["commit", "-am", "pin old dependency"]);
        let pinned_fixture = git(&fixture, &["rev-parse", "HEAD"]);

        git(
            &dependency,
            &[
                "config",
                "--file",
                ".gitmodules",
                "submodule.lib/nested.url",
                new_nested.to_str().unwrap(),
            ],
        );
        git(&dependency, &["submodule", "sync"]);
        let nested = dependency.join("lib/nested");
        let updated_nested = git(&new_nested, &["rev-parse", "HEAD"]);
        git(&nested, &["fetch", "origin"]);
        git(&nested, &["checkout", &updated_nested]);
        git(&dependency, &["add", "."]);
        git(&dependency, &["commit", "-m", "use new nested dependency"]);
        let updated_dependency = git(&dependency, &["rev-parse", "HEAD"]);
        let fixture_dependency = fixture.join("lib/dependency");
        git(&fixture_dependency, &["fetch", "origin"]);
        git(&fixture_dependency, &["checkout", &updated_dependency]);
        git(&fixture, &["add", "lib/dependency"]);
        git(&fixture, &["commit", "-m", "update dependency"]);

        for recursive in [false, true] {
            let checkout = temp.path().join(format!("checkout-{recursive}"));
            if recursive {
                git(
                    temp.path(),
                    &[
                        "-c",
                        "protocol.file.allow=always",
                        "clone",
                        "--recursive",
                        fixture.to_str().unwrap(),
                        checkout.to_str().unwrap(),
                    ],
                );
            } else {
                clone_fixture(fixture.to_str().unwrap(), checkout.to_str().unwrap());
            }
            git(&checkout, &["config", "submodule.recurse", "false"]);

            checkout_revision_inner(
                checkout.to_str().unwrap(),
                &pinned_fixture,
                true,
                Some("file"),
            );

            let checked_out_dependency = checkout.join("lib/dependency");
            let checked_out_nested = checked_out_dependency.join("lib/nested");
            assert_eq!(git(&checked_out_dependency, &["rev-parse", "HEAD"]), pinned_dependency);
            assert_eq!(git(&checked_out_nested, &["rev-parse", "HEAD"]), pinned_nested);
            assert_eq!(
                git(&checked_out_nested, &["remote", "get-url", "origin"]),
                old_nested.to_str().unwrap()
            );
            assert!(checked_out_nested.join("old.sol").exists());
            assert!(!checked_out_nested.join("new.sol").exists());
            assert!(git(&checkout, &["status", "--porcelain"]).is_empty());
        }
    }

    #[test]
    fn clone_fixture_skips_default_branch_submodules() {
        let temp = tempfile::tempdir().unwrap();
        let dependency = temp.path().join("dependency");
        let fixture = temp.path().join("fixture");
        let checkout = temp.path().join("checkout");
        fs::create_dir(&dependency).unwrap();
        fs::create_dir(&fixture).unwrap();
        git(&dependency, &["init"]);
        fs::write(dependency.join("pinned.sol"), "pinned dependency").unwrap();
        git(&dependency, &["add", "."]);
        git(&dependency, &["commit", "-m", "pinned dependency"]);
        let pinned_dependency = git(&dependency, &["rev-parse", "HEAD"]);
        git(&dependency, &["branch", "v1"]);
        git(&dependency, &["config", "uploadpack.allowFilter", "true"]);
        // Use the file protocol so Git honors clone filters instead of making a local hardlink
        // copy.
        let dependency_url = Url::from_directory_path(&dependency).unwrap();

        git(&fixture, &["init"]);
        git(
            &fixture,
            &[
                "-c",
                "protocol.file.allow=always",
                "submodule",
                "add",
                dependency_url.as_str(),
                "lib/dependency",
            ],
        );
        git(&fixture, &["commit", "-am", "pin dependency"]);
        let pinned_fixture = git(&fixture, &["rev-parse", "HEAD"]);

        // The default branch points at an unavailable dependency, which must never be cloned.
        git(
            &fixture,
            &[
                "config",
                "--file",
                ".gitmodules",
                "submodule.lib/dependency.url",
                temp.path().join("missing").to_str().unwrap(),
            ],
        );
        git(&fixture, &["commit", "-am", "change default branch dependency"]);

        clone_fixture(fixture.to_str().unwrap(), checkout.to_str().unwrap());
        assert!(!checkout.join("lib").exists());
        checkout_revision_inner(checkout.to_str().unwrap(), &pinned_fixture, true, Some("file"));

        let submodule = checkout.join("lib/dependency");
        assert_eq!(git(&submodule, &["rev-parse", "HEAD"]), pinned_dependency);
        assert_eq!(fs::read_to_string(submodule.join("pinned.sol")).unwrap(), "pinned dependency");
        // Install/update fixtures need named branches as well as the pinned commit.
        git(&submodule, &["checkout", "v1"]);
        assert_eq!(git(&submodule, &["rev-parse", "HEAD"]), pinned_dependency);
        assert!(git(&checkout, &["status", "--porcelain"]).is_empty());
    }

    #[test]
    fn cached_project_retains_only_compiler_state() {
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("source");
        let target = temp.path().join("cached");
        fs::create_dir_all(source.join("src")).unwrap();
        fs::write(source.join("src/Current.sol"), "fresh source").unwrap();
        prepare_cached_project(&source, &target);

        for dir in ["out", "cache/invariant", "cache/fuzz", "src", "node_modules", "broadcast"] {
            fs::create_dir_all(target.join(dir)).unwrap();
            fs::write(target.join(dir).join("old"), "stale state").unwrap();
        }
        fs::write(target.join("cache/solidity-files-cache.json"), "compiler metadata").unwrap();
        fs::write(target.join("src/Current.sol"), "modified by previous test").unwrap();
        fs::write(target.join("unexpected"), "test side effect").unwrap();

        prepare_cached_project(&source, &target);

        assert_eq!(fs::read_to_string(target.join("src/Current.sol")).unwrap(), "fresh source");
        assert_eq!(fs::read_to_string(target.join("out/old")).unwrap(), "stale state");
        assert_eq!(
            fs::read_to_string(target.join("cache/solidity-files-cache.json")).unwrap(),
            "compiler metadata"
        );
        for path in
            ["cache/invariant", "cache/fuzz", "src/old", "node_modules", "broadcast", "unexpected"]
        {
            assert!(!target.join(path).exists(), "retained test state: {path}");
        }
        retain_compiler_artifacts(&target);
        assert!(!target.join("src").exists());
        assert!(target.join("out/old").exists());
        assert!(target.join("cache/solidity-files-cache.json").exists());
    }

    #[test]
    #[cfg(unix)]
    fn cached_project_skips_fixture_python_environment() {
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("source");
        let target = temp.path().join("cached");
        let venv = source.join(".foundry-ext-venv");
        fs::create_dir_all(venv.join("lib")).unwrap();
        symlink("lib", venv.join("lib64")).unwrap();
        fs::write(source.join("Current.sol"), "fresh source").unwrap();

        prepare_cached_project(&source, &target);

        assert_eq!(fs::read_to_string(target.join("Current.sol")).unwrap(), "fresh source");
        assert!(!target.join(".foundry-ext-venv").exists());
        assert_eq!(fs::read_link(venv.join("lib64")).unwrap(), Path::new("lib"));
    }
}
