use clap::Parser;
use eyre::Result;
use foundry_cli::{opts::ProjectPathOpts, utils::LoadConfig};
use foundry_compilers::{
    Graph,
    resolver::{Charset, TreeOptions, print},
};

/// CLI arguments for `forge tree`.
#[derive(Clone, Debug, Parser)]
pub struct TreeArgs {
    /// Do not de-duplicate (repeats all shared dependencies)
    #[arg(long)]
    no_dedupe: bool,

    /// Character set to use in output.
    ///
    /// [possible values: utf8, ascii]
    #[arg(long, default_value = "utf8")]
    charset: Charset,

    #[command(flatten)]
    project_paths: ProjectPathOpts,
}

foundry_config::impl_figment_convert!(TreeArgs, project_paths);

impl TreeArgs {
    pub fn run(self) -> Result<()> {
        let config = self.load_config_with_dependencies()?;
        let graph = <Graph>::resolve(&config.project_paths())?;
        let opts = TreeOptions { charset: self.charset, no_dedupe: self.no_dedupe };
        // `Graph::print_with_options` panics when the write fails, for example on a closed pipe.
        print(&graph, &opts, &mut std::io::stdout().lock())?;

        Ok(())
    }
}
