use crate::{
    cmd::tip20::mine::{self, RegisterMessages},
    tx::{SendTxOpts, TxParams},
};
use alloy_primitives::{Address, B256};
use clap::Parser;
use eyre::Result;
use foundry_cli::json::print_json_success;
use foundry_common::shell;
use serde_json::json;
use tempo_primitives::{TempoAddressExt, UserTag};

const MESSAGES: RegisterMessages = RegisterMessages {
    no_signer: "cast vaddr create requires a signer (for example --private-key or --from)",
    mismatch: "signer mismatch: salt is for",
    submitting: "...",
};

/// Largest 6-byte user tag.
const MAX_USER_TAG: u64 = 0x0000_FFFF_FFFF_FFFF;

/// CLI arguments for `cast vaddr create`.
#[derive(Clone, Debug, Parser)]
pub struct CreateArgs {
    /// The master (owner) address that will control all virtual addresses under this
    /// registration. Must not be the zero address, a virtual address, or a TIP-20 token.
    #[arg(long, value_name = "ADDRESS")]
    owner: Address,

    /// Use this salt directly instead of mining one. Must satisfy the 32-bit PoW requirement.
    #[arg(long, conflicts_with_all = ["seed", "no_random"], value_name = "HEX")]
    salt: Option<B256>,

    /// Starting user tag for the derived virtual address output (hex-encoded 6 bytes).
    #[arg(long, default_value = "0", value_name = "U64")]
    tag: u64,

    /// Number of virtual addresses to derive and print.
    #[arg(long, default_value = "1", value_name = "N")]
    count: u32,

    /// Number of threads to use for mining. Defaults to number of logical cores.
    #[arg(long, short = 'j', visible_alias = "jobs")]
    threads: Option<usize>,

    /// Seed for the random number generator used to initialize the salt search.
    #[arg(long, value_name = "HEX")]
    seed: Option<B256>,

    /// Start salt search from zero instead of a random value.
    #[arg(long, conflicts_with = "seed")]
    no_random: bool,

    /// Mine and print the salt and derived virtual addresses without submitting the
    /// registerVirtualMaster transaction.
    #[arg(long)]
    no_register: bool,

    #[command(flatten)]
    send_tx: Box<SendTxOpts>,

    #[command(flatten)]
    tx: Box<TxParams>,
}

impl CreateArgs {
    pub(super) async fn run(self) -> Result<()> {
        let Self { owner, salt, tag, count, threads, seed, no_random, no_register, send_tx, tx } =
            self;
        if count == 0 {
            return Ok(());
        }

        let json = shell::is_json();
        let (output, elapsed) =
            mine::find_salt(owner, salt, threads, seed, no_random, json, "owner")?;
        if let Some(elapsed) = elapsed
            && !json
        {
            sh_status!("Found salt in {elapsed:?}")?;
        }

        let mut virtual_addresses = Vec::with_capacity(count as usize);
        for i in 0..count {
            let tag_value = tag
                .checked_add(i as u64)
                .filter(|&t| t <= MAX_USER_TAG)
                .ok_or_else(|| eyre::eyre!("tag overflow: tag + count exceeds the 6-byte user tag range (max {MAX_USER_TAG:#x})"))?;
            let user_tag = UserTag::new(tag_value.to_be_bytes()[2..].try_into().unwrap());
            virtual_addresses.push((user_tag, Address::new_virtual(output.master_id, user_tag)));
        }

        let mut payload = json!({
            "salt": format!("{}", output.salt),
            "registration_hash": format!("{}", output.registration_hash),
            "master_id": format!("{}", output.master_id),
            "virtual_addresses": virtual_addresses.iter().map(|(tag, addr)| json!({
                "tag": format!("{tag}"),
                "address": format!("{addr}"),
            })).collect::<Vec<_>>(),
        });

        if !json {
            sh_println!(
                "Salt:              {}\nRegistration hash: {}\nMaster ID:         {}",
                output.salt,
                output.registration_hash,
                output.master_id,
            )?;
            sh_println!("\nVirtual addresses:")?;
            for (tag, vaddr) in &virtual_addresses {
                sh_println!("  tag={tag}  {vaddr}")?;
            }
        }

        if !no_register {
            let tx_hash =
                mine::register_virtual_master(owner, output.salt, *send_tx, *tx, json, &MESSAGES)
                    .await?;
            payload["registration_tx_hash"] = json!(format!("{tx_hash:#x}"));
        }
        if json {
            print_json_success(payload)?;
        }
        Ok(())
    }
}
