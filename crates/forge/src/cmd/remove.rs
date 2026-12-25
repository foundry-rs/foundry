use crate::Lockfile;
use clap::{Parser, ValueHint};
use eyre::Result;
use foundry_cli::{
    opts::Dependency,
    utils::{Git, LoadConfig},
};
use foundry_config::impl_figment_convert_basic;
use std::path::{Path, PathBuf};

/// CLI arguments for `forge remove`.
#[derive(Clone, Debug, Parser)]
pub struct RemoveArgs {
    /// The dependencies you want to remove.
    #[arg(required = true)]
    dependencies: Vec<Dependency>,

    /// The project's root path.
    ///
    /// By default root of the Git repository, if in one,
    /// or the current working directory.
    #[arg(long, value_hint = ValueHint::DirPath, value_name = "PATH")]
    root: Option<PathBuf>,

    /// Override the up-to-date check.
    #[arg(short, long)]
    force: bool,
}
impl_figment_convert_basic!(RemoveArgs);

impl RemoveArgs {
    /// Removes a dependency staged by project initialization.
    pub(super) fn remove_installed(root: &Path, dependency: Dependency) -> Result<()> {
        Self { dependencies: vec![dependency], root: Some(root.to_owned()), force: true }.run()
    }

    pub fn run(self) -> Result<()> {
        let config = self.load_config()?;
        let (root, paths, _) = super::update::dependencies_paths(&self.dependencies, &config)?;
        let git = Git::new(&root);
        let git_modules = git.git_path(Path::new("modules"))?;
        let mut lockfile = Lockfile::new(&config.root).with_git(&git);
        let _synced = lockfile.sync(config.install_lib_dir())?;

        // remove all the dependencies by invoking `git rm` only once with all the paths
        git.rm(self.force, &paths)?;

        for (Dependency { name, tag, .. }, path) in self.dependencies.iter().zip(&paths) {
            // Get the URL from git submodule config instead of using the parsed dependency URL
            let url = git.submodule_url(path).unwrap_or(None);
            sh_status!(
                "Removing '{name}' in {}, (url: {}, tag: {})",
                path.display(),
                url.as_deref().unwrap_or("None"),
                tag.as_deref().unwrap_or("None")
            )?;
            let _ = lockfile.remove(path);
            std::fs::remove_dir_all(git_modules.join(path))?;
            git.remove_submodule_config(path)?;
        }

        lockfile.write()?;

        Ok(())
    }
}
