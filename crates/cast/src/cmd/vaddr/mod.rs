use alloy_primitives::Address;
use clap::Parser;
use foundry_cli::opts::RpcOpts;

mod create;
mod resolve;
mod watch;

/// TIP-1022 virtual address registry operations (Tempo).
///
/// Virtual addresses are deterministic 20-byte aliases (masterId || VIRTUAL_MAGIC || userTag)
/// that auto-forward TIP-20 deposits to a registered master wallet at the protocol level,
/// with no on-chain sweep transaction required.
///
/// See: <https://docs.tempo.xyz/protocol/tips/tip-1022>
#[derive(Debug, Parser, Clone)]
pub enum VaddrSubcommand {
    /// Mine a TIP-1022 proof-of-work salt, register as a virtual address master, and print
    /// derived virtual addresses for the given owner.
    #[command(visible_alias = "c")]
    Create(create::CreateArgs),

    /// Resolve a virtual address to its registered master and decode its components.
    #[command(visible_alias = "r")]
    Resolve {
        /// The virtual address to resolve.
        #[arg(value_name = "ADDRESS")]
        addr: Address,

        #[command(flatten)]
        rpc: RpcOpts,
    },

    /// Watch (tail) incoming TIP-20 transfers to a virtual address.
    #[command(visible_alias = "w")]
    Watch {
        /// The virtual address to monitor.
        #[arg(value_name = "ADDRESS")]
        addr: Address,

        /// Filter on a specific TIP-20 token address. Watches all tokens if omitted.
        #[arg(long, value_name = "ADDRESS")]
        token: Option<Address>,

        /// Block number to start from. Defaults to the current latest block.
        #[arg(long, value_name = "BLOCK")]
        from_block: Option<u64>,

        #[command(flatten)]
        rpc: RpcOpts,
    },
}

impl VaddrSubcommand {
    pub async fn run(self) -> eyre::Result<()> {
        match self {
            Self::Create(args) => args.run().await?,
            Self::Resolve { addr, rpc } => resolve::run(addr, rpc).await?,
            Self::Watch { addr, token, from_block, rpc } => {
                watch::run(addr, token, from_block, rpc).await?
            }
        }
        Ok(())
    }
}
