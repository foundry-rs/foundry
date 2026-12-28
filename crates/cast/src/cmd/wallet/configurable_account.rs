//! Tempo configurable accounts (T14: TIP-1107, TIP-1113) in `cast wallet`, built on
//! [`foundry_common::tempo::configurable_account`].

use crate::{
    cmd::{
        confirm_continue,
        keychain::{KeychainRootSigner, send_precompile_tx_with_root_signer},
        send::SendTxArgs,
    },
    tempo::{ensure_no_pq_key, tempo_provider},
    tx::SendTxOpts,
};
use alloy_chains::Chain;
use alloy_eips::{BlockId, Decodable2718, Encodable2718};
use alloy_primitives::{Address, hex, keccak256};
use alloy_provider::Provider;
use alloy_signer::Signer;
use alloy_sol_types::SolCall;
use clap::Parser;
use eyre::{Context, Result};
use foundry_cli::{
    json::print_json_success,
    opts::{RpcOpts, TransactionOpts},
    utils::{LoadConfig, now},
};
use foundry_common::{
    provider::ProviderBuilder,
    shell,
    tempo::{
        active_tempo_hardfork,
        configurable_account::{
            ConfigurableAccountOwnerKey, ConfigurableAccountSigner, abi_owners, ca_error,
            combine_approvals, current_config, current_config_with_witness, decode_unsigned_tx,
            initial_approvers, largest_quorum_spec, parse_config, parse_owner_signature,
            select_owners,
        },
        is_tempo_hardfork_active,
    },
};
use foundry_config::{Config, FoundryHardfork};
use serde_json::{Value, json};
use std::{str::FromStr, sync::Arc, time::Duration};
use tempo_alloy::{
    TempoNetwork, chainspec::hardfork::TempoHardfork, rpc::ConfigurableAccountSimulationSpec,
};
use tempo_contracts::precompiles::{CONFIGURABLE_ACCOUNT_ADDRESS, IConfigurableAccount};
use tempo_primitives::transaction::{
    CONFIGURABLE_ACCOUNT_UPGRADE_DOMAIN, ConfigurableAccountConfig, ConfigurableAccountOwner,
    TempoSignature, TempoTxEnvelope,
};

/// Decides whether `cast wallet new` creates a configurable account.
///
/// It does unless `eoa` is set, when a Tempo signal is present and T14 is active there: `--chain`
/// (or `CHAIN` with `requested`), `chain` in `foundry.toml`, a Tempo network selected in
/// `foundry.toml`, or an RPC from `--rpc-url`, `ETH_RPC_URL` or `foundry.toml` that serves a Tempo
/// chain. An RPC is asked for its active hardfork; otherwise the compiled Tempo hardfork schedule
/// is read for the chain.
/// A non-Tempo `--chain` (or `CHAIN`) creates an EOA without reading the configuration. Without
/// `requested` (`--configurable-account`), a configuration or RPC URL that cannot be read also
/// creates an EOA; `requested` fails on it, and reports why it creates an EOA instead of an
/// account.
///
/// Warns when the new key is `post_quantum` and T15 is not active there, because it cannot sign
/// until then.
pub(crate) async fn new_wallet_is_configurable(
    eoa: bool,
    requested: bool,
    chain: Option<Chain>,
    rpc: &RpcOpts,
    post_quantum: bool,
) -> Result<bool> {
    // `CHAIN` is read only with `--configurable-account`, so a value set for other tools does not
    // break key generation.
    let chain = match chain {
        Some(chain) => Some(chain),
        None if requested => match std::env::var("CHAIN") {
            Ok(chain) => Some(
                chain
                    .parse()
                    .map_err(|_| eyre::eyre!("invalid CHAIN: `{chain}` is not a chain"))?,
            ),
            Err(std::env::VarError::NotPresent) => None,
            Err(err) => eyre::bail!("invalid CHAIN: {err}"),
        },
        None => None,
    };
    if eoa || chain.is_some_and(|chain| !chain.is_tempo()) {
        return Ok(false);
    }
    let loaded = rpc.load_config().map_err(Into::into).and_then(|config| {
        let url = rpc.url(Some(&config))?.is_some();
        eyre::Ok((config, url))
    });
    let (config, url) = match loaded {
        Ok(loaded) => loaded,
        Err(_) if !requested => return Ok(false),
        Err(err) => return Err(err),
    };
    let chain = chain.or(config.chain);

    let mut signal = None;
    if url {
        match rpc_tempo_hardfork(&config).await {
            Ok(rpc_signal) => signal = rpc_signal,
            Err(err) => {
                sh_warn!("Could not ask the RPC for its chain ({err}); using the configured chain")?
            }
        }
    }
    let signal = match signal {
        Some(signal) => Some(signal),
        None => match chain {
            Some(chain) => chain.is_tempo().then(|| scheduled_hardfork(chain)),
            None if config.networks.is_tempo() => Some(match config.hardfork {
                Some(FoundryHardfork::Tempo(hardfork)) => {
                    (format!("the configured hardfork {hardfork}"), Some(hardfork))
                }
                _ => scheduled_hardfork(Chain::from_id(TEMPO_MAINNET)),
            }),
            None => None,
        },
    };

    let Some((source, hardfork)) = signal else {
        if requested {
            sh_status!(
                "No Tempo chain was given (--chain, CHAIN, an RPC or foundry.toml); creating an EOA."
            )?;
        }
        return Ok(false);
    };
    if post_quantum && hardfork.is_none_or(|hardfork| hardfork < TempoHardfork::T15) {
        sh_warn!(
            "Tempo T15 is not active on {source}, and a post-quantum key cannot sign before it: \
             funds sent to the new address cannot move until T15 is active."
        )?;
    }
    if hardfork.is_some_and(|hardfork| hardfork >= TempoHardfork::T14) {
        return Ok(true);
    }
    if requested {
        sh_status!("Tempo T14 is not active on {source}; creating an EOA.")?;
    }
    Ok(false)
}

/// Tempo mainnet's chain ID.
const TEMPO_MAINNET: u64 = 4217;

/// Asks the configured RPC for its Tempo hardfork. Returns `None` for a non-Tempo chain.
async fn rpc_tempo_hardfork(config: &Config) -> Result<Option<(String, Option<TempoHardfork>)>> {
    // Key generation stays fast with an unreachable or non-Tempo RPC: one short attempt each. The
    // chain ID comes first so that an unreachable RPC fails on one request, not on each query.
    let provider = ProviderBuilder::<TempoNetwork>::from_config(config)?
        .max_retry(0)
        .timeout(Duration::from_secs(5))
        .build()?;
    let chain = Chain::from_id(provider.get_chain_id().await?);
    if let Ok(hardfork) = active_tempo_hardfork(&provider).await {
        return Ok(Some(("the RPC chain".to_string(), Some(hardfork))));
    }
    Ok(chain.is_tempo().then(|| scheduled_hardfork(chain)))
}

/// Returns the hardfork that the compiled Tempo schedule activates on `chain` now, if known.
fn scheduled_hardfork(chain: Chain) -> (String, Option<TempoHardfork>) {
    let timestamp = now().as_secs();
    (format!("chain {chain}"), TempoHardfork::from_chain_and_timestamp(chain.id(), timestamp))
}

/// Parses an owner as `ADDRESS` or `ADDRESS:WEIGHT`.
fn parse_owner(value: &str) -> Result<ConfigurableAccountOwner> {
    let (owner, weight) = match value.split_once(':') {
        Some((owner, weight)) => (owner, weight.parse().wrap_err("invalid owner weight")?),
        None => (value, 1),
    };
    Ok(ConfigurableAccountOwner { owner: Address::from_str(owner)?, weight })
}

/// Warns that `account` may be locked until T15 when `config` becomes its configuration, given
/// whether T15 is active, or an error when the RPC does not tell. Returns whether it warned.
///
/// A post-quantum owner cannot sign before T15, and an owner's address does not tell its key type.
/// So this warns unless the owners that are known to sign before T15, as `signs` tells, reach the
/// threshold without the others.
fn warn_post_quantum_owners(
    account: Address,
    config: &ConfigurableAccountConfig,
    t15_active: &Result<bool>,
    signs: impl Fn(&Address) -> bool,
) -> Result<bool> {
    let status = match t15_active {
        Ok(true) => return Ok(false),
        Ok(false) => "Tempo T15 is not active on this chain",
        Err(_) => "The RPC does not tell whether Tempo T15 is active",
    };
    if select_owners(config, signs).is_ok() {
        return Ok(false);
    }
    sh_warn!(
        "{status}, and post-quantum owners cannot sign before it. If {account} needs one to reach \
         its threshold, neither its old nor its new owners can send from it until T15 is active."
    )?;
    Ok(true)
}

/// Prints a configuration as a table, or as JSON in `--json` mode.
fn print_config(account: Address, config: &ConfigurableAccountConfig) -> Result<()> {
    if shell::is_json() {
        return print_json_success(config_json(account, config)?);
    }
    sh_println!("Account:    {account}")?;
    sh_println!("Version:    {}", config.version)?;
    sh_println!("Threshold:  {}", config.threshold)?;
    sh_println!("Salt:       {}", config.salt)?;
    sh_println!("Commitment: {}", config.commitment().map_err(ca_error)?)?;
    sh_println!("Owners:")?;
    for owner in &config.owners {
        sh_println!("  {} (weight {})", owner.owner, owner.weight)?;
    }
    Ok(())
}

fn config_json(account: Address, config: &ConfigurableAccountConfig) -> Result<Value> {
    Ok(json!({
        "account": account,
        "version": config.version,
        "threshold": config.threshold,
        "salt": config.salt,
        "commitment": config.commitment().map_err(ca_error)?,
        "owners": config.owners.iter().map(|owner| json!({
            "owner": owner.owner,
            "weight": owner.weight,
        })).collect::<Vec<_>>(),
    }))
}

/// `cast wallet owners`: shows or changes the owners of a configurable account.
#[derive(Debug, Parser)]
#[command(args_conflicts_with_subcommands = true, subcommand_negates_reqs = true)]
pub struct OwnersArgs {
    #[command(subcommand)]
    command: Option<OwnersSubcommand>,

    /// The configurable account.
    #[arg(required = true)]
    account: Option<Address>,

    #[command(flatten)]
    rpc: RpcOpts,
}

/// Owner changes, each sent as an `updateConfig` transaction from the account itself.
///
/// The current owners authorize the change. Use `--tempo.owner` for additional signing keys.
/// If the local keys cannot reach quorum, the command prints the transaction for the multi-party
/// flow: `cast mktx --raw-unsigned --tempo.digest`, `cast wallet sign --no-hash` on each owner's
/// machine, `cast wallet assemble`, then `cast publish`.
#[derive(Clone, Debug, Parser)]
pub enum OwnersSubcommand {
    /// Add an owner.
    Add {
        /// The configurable account.
        account: Address,

        /// The new owner's address.
        owner: Address,

        /// The new owner's weight.
        #[arg(long, default_value_t = 1)]
        weight: u8,

        /// The new threshold. Defaults to the current threshold.
        #[arg(long)]
        threshold: Option<u8>,

        #[command(flatten)]
        send: OwnerSendArgs,
    },

    /// Remove an owner.
    #[command(visible_alias = "rm")]
    Remove {
        /// The configurable account.
        account: Address,

        /// The owner to remove.
        owner: Address,

        /// The new threshold. Defaults to the current threshold.
        #[arg(long)]
        threshold: Option<u8>,

        #[command(flatten)]
        send: OwnerSendArgs,
    },

    /// Change the threshold.
    Threshold {
        /// The configurable account.
        account: Address,

        /// The new threshold: the total owner weight that must approve a transaction.
        threshold: u8,

        #[command(flatten)]
        send: OwnerSendArgs,
    },

    /// Replace all owners, their weights, and the approval threshold in one transaction.
    Set {
        /// The configurable account.
        account: Address,

        /// An owner in the replacement set, as ADDRESS or ADDRESS:WEIGHT (default weight 1).
        /// Repeat for every owner to retain or add. Omitted owners lose authority.
        #[arg(long = "owner", value_name = "OWNER", value_parser = parse_owner, required = true)]
        owners: Vec<ConfigurableAccountOwner>,

        /// The total owner weight required after the rotation.
        #[arg(long)]
        threshold: u8,

        #[command(flatten)]
        send: OwnerSendArgs,
    },
}

/// Transaction options for an owner change.
#[derive(Clone, Debug, Parser)]
pub struct OwnerSendArgs {
    /// Skip the confirmations of a change that may lock the account until T15, and of the EIP-7702
    /// authorization disclosure.
    #[arg(long)]
    force: bool,

    #[command(flatten)]
    tx: TransactionOpts,

    #[command(flatten)]
    send_tx: SendTxOpts,
}

impl OwnersArgs {
    pub async fn run(self) -> Result<()> {
        let Some(command) = self.command else {
            let account = self.account.expect("required by clap");
            let (_, provider) = tempo_provider(&self.rpc)?;
            let Some(config) = current_config(&provider, account, &[]).await? else {
                eyre::bail!(
                    "{account} is not a registered configurable account. An account registers on \
                     its first transaction; until then its configuration is only known to its \
                     owners."
                );
            };
            return print_config(account, &config);
        };

        update_config(command).await
    }
}

/// Sends the `updateConfig` transaction that `command` describes.
async fn update_config(command: OwnersSubcommand) -> Result<()> {
    let (account, OwnerSendArgs { force, mut tx, send_tx }) = match &command {
        OwnersSubcommand::Add { account, send, .. }
        | OwnersSubcommand::Remove { account, send, .. }
        | OwnersSubcommand::Threshold { account, send, .. }
        | OwnersSubcommand::Set { account, send, .. } => (*account, send.clone()),
    };
    eyre::ensure!(
        tx.tempo.session_id()?.is_none(),
        "configuration updates need an owner key; Tempo Accounts sessions cannot sign them"
    );
    eyre::ensure!(
        !send_tx.browser.browser,
        "browser wallets cannot approve as a configurable account owner"
    );
    ensure_no_pq_key(&tx.tempo, "cast wallet owners; pass owner keys with --tempo.owner")?;
    let (_, provider) = tempo_provider(&send_tx.eth)?;
    // The positional account is the sender. Resolve the wallet separately as an owner key.
    let mut wallet = send_tx.eth.wallet.clone();
    wallet.from = None;
    let (signer, access_key) = wallet.maybe_signer().await?;
    eyre::ensure!(
        access_key.is_none() && tx.tempo.configurable_access_key.is_none(),
        "configuration updates must be signed by the account's owners"
    );
    let signer = signer.map(Arc::new);
    tx.tempo.configurable.account.get_or_insert(account);
    let (_, current, keys) = tx
        .tempo
        .configurable_account_owners(
            &provider,
            Some(account),
            None,
            signer.as_slice(),
            BlockId::latest(),
        )
        .await?
        .ok_or_else(|| eyre::eyre!("{account} is not a Tempo configurable account"))?;
    let mut next = current.clone();
    match command {
        OwnersSubcommand::Add { owner, weight, threshold, .. } => {
            eyre::ensure!(
                next.owner_weight(owner).is_none(),
                "{owner} is already an owner of {account}"
            );
            next.owners.push(ConfigurableAccountOwner { owner, weight });
            next.threshold = threshold.unwrap_or(next.threshold);
        }
        OwnersSubcommand::Remove { owner, threshold, .. } => {
            eyre::ensure!(
                next.owner_weight(owner).is_some(),
                "{owner} is not an owner of {account}"
            );
            next.owners.retain(|entry| entry.owner != owner);
            next.threshold = threshold.unwrap_or(next.threshold);
        }
        OwnersSubcommand::Threshold { threshold, .. } => next.threshold = threshold,
        OwnersSubcommand::Set { owners, threshold, .. } => {
            next.owners = owners;
            next.threshold = threshold;
        }
    }
    next.owners.sort_by_key(|owner| owner.owner);
    next.version = current.version.checked_add(1).ok_or_else(|| eyre::eyre!("version overflow"))?;
    next.validate().map_err(|err| eyre::eyre!("invalid new configuration: {err}"))?;
    // The offline flow in the hint can lock the account too, so this comes before the signer.
    let t15_active = is_tempo_hardfork_active(&provider, TempoHardfork::T15).await;
    let may_lock = warn_post_quantum_owners(account, &next, &t15_active, |owner| {
        keys.iter().any(|key| {
            !matches!(key, ConfigurableAccountOwnerKey::PostQuantum(_)) && key.address() == *owner
        })
    })?;
    let calldata = hex::encode_prefixed(
        IConfigurableAccount::updateConfigCall {
            current: IConfigurableAccount::ConfigurableAccountConfig {
                salt: current.salt,
                version: current.version,
                threshold: current.threshold,
                owners: abi_owners(&current),
            },
            threshold: next.threshold,
            owners: abi_owners(&next),
        }
        .abi_encode(),
    );

    let hint = format!(
        "Pass additional signing keys with --tempo.owner, or collect the owners' approvals:\n  \
         cast mktx {CONFIGURABLE_ACCOUNT_ADDRESS} {calldata} --from {account} --raw-unsigned \
         --tempo.digest\nthen `cast wallet sign --no-hash <DIGEST>` (adding `--p256` for a raw \
         P-256 owner or `--key-type` for a post-quantum owner) on each owner's machine, `cast \
         wallet assemble`, and `cast publish`"
    );
    let signer = ConfigurableAccountSigner::new(account, current, keys, &hint)?;
    if may_lock && !force {
        if shell::is_quiet() {
            eyre::bail!(
                "the owner change may lock {account} until T15 and requires confirmation; pass \
                 `--force` with `--quiet`"
            );
        }
        if !confirm_continue()? {
            return Ok(());
        }
    }
    SendTxArgs::send_with_account_signer(
        CONFIGURABLE_ACCOUNT_ADDRESS,
        calldata,
        send_tx,
        tx,
        force,
        signer.into(),
    )
    .await
}

/// `cast wallet upgrade`: converts an EOA into a configurable account in place (TIP-1113).
#[derive(Debug, Parser)]
pub struct UpgradeArgs {
    /// An owner of the upgraded account, as `ADDRESS` or `ADDRESS:WEIGHT` (weight 1 by default).
    /// Repeat for several owners. Defaults to the account's own key.
    #[arg(long = "owner", value_name = "OWNER", value_parser = parse_owner)]
    owners: Vec<ConfigurableAccountOwner>,

    /// The total owner weight that must approve a transaction.
    #[arg(long, default_value_t = 1)]
    threshold: u8,

    /// Upgrade without asking for confirmation.
    #[arg(long)]
    force: bool,

    #[command(flatten)]
    tx: TransactionOpts,

    #[command(flatten)]
    send_tx: SendTxOpts,
}

impl UpgradeArgs {
    pub async fn run(self) -> Result<()> {
        let Self { mut owners, threshold, force, tx, send_tx } = self;
        eyre::ensure!(
            tx.tempo.session_id()?.is_none(),
            "the upgrade needs the account's own key; Tempo Accounts sessions cannot sign it"
        );
        let signer = send_tx.eth.wallet.signer().await?;
        let account = signer.address();
        if let Some(from) = send_tx.eth.wallet.from {
            eyre::ensure!(
                from == account,
                "--from {from} does not match the signer {account}; the upgrade converts the \
                 signer's account"
            );
        }
        if owners.is_empty() {
            owners.push(ConfigurableAccountOwner { owner: account, weight: 1 });
        }
        owners.sort_by_key(|owner| owner.owner);
        let config = ConfigurableAccountConfig {
            salt: keccak256([CONFIGURABLE_ACCOUNT_UPGRADE_DOMAIN, account.as_slice()].concat()),
            version: 1,
            threshold,
            owners,
        };
        config.validate().map_err(|err| eyre::eyre!("invalid configuration: {err}"))?;

        let (_, provider) = tempo_provider(&send_tx.eth)?;
        if current_config(&provider, account, &[]).await?.is_some() {
            eyre::bail!("{account} is already a configurable account");
        }

        sh_status!("Upgrading {account} to a configurable account:")?;
        sh_status!("  Threshold: {}", config.threshold)?;
        for owner in &config.owners {
            sh_status!("  Owner:     {} (weight {})", owner.owner, owner.weight)?;
        }
        // TIP-1166 lets configurable accounts open payment channels as voucher signers from T15.
        let t15_active = is_tempo_hardfork_active(&provider, TempoHardfork::T15).await;
        let reopen = match &t15_active {
            Ok(true) => {
                "Reopen them afterwards with the account's configuration commitment as the salt."
            }
            Ok(false) => {
                "Before T15 the account cannot open channels as their voucher signer: use a \
                 separate key as the channel's authorized signer."
            }
            Err(_) => {
                "From T15, reopen them with the account's configuration commitment as the salt; \
                 before T15 the account cannot open channels as their voucher signer, so use a \
                 separate key as the channel's authorized signer."
            }
        };
        sh_warn!(
            "The upgrade is irreversible: the key of {account} can no longer sign for it, only \
             its owners can. Close the payment channels it signs vouchers for first: until they \
             close, the old key can still sign vouchers for their deposits, and topping them up \
             reverts with RootKeyRetired. {reopen}"
        )?;
        warn_post_quantum_owners(account, &config, &t15_active, |owner| *owner == account)?;
        if !force {
            if shell::is_quiet() {
                eyre::bail!("the upgrade requires confirmation; pass `--force` with `--quiet`");
            }
            if !confirm_continue()? {
                return Ok(());
            }
        }

        let calldata = IConfigurableAccount::upgradeAccountCall {
            threshold: config.threshold,
            owners: abi_owners(&config),
        }
        .abi_encode();
        send_precompile_tx_with_root_signer(
            CONFIGURABLE_ACCOUNT_ADDRESS,
            calldata,
            tx,
            &send_tx,
            KeychainRootSigner::Wallet(Box::new(signer)),
            force,
            || Ok(()),
        )
        .await?;
        Ok(())
    }
}

/// `cast wallet assemble`: combines owner approvals with an unsigned transaction.
#[derive(Debug, Parser)]
pub struct AssembleArgs {
    /// The unsigned transaction, as printed by `cast mktx --raw-unsigned --tempo.digest`.
    unsigned_tx: String,

    /// Owner approvals of the digest that `cast mktx --tempo.digest` prints.
    ///
    /// Each one is a hex signature from `cast wallet sign --no-hash` (`--p256` for a raw P-256
    /// owner, `--key-type` for a post-quantum owner), a hex Tempo P-256 or WebAuthn signature, a
    /// JSON signature, or a WebAuthn assertion made with a passkey in a browser: a JSON object
    /// with `authenticatorData`, `clientDataJSON` and `signature` (top-level or under `response`)
    /// and the credential's `publicKey`, as base64url or hex.
    /// The assertion's challenge is the digest. A value naming a file is read from it.
    #[arg(required = true, value_name = "SIGNATURE")]
    signatures: Vec<String>,

    /// The configurable account that sends the transaction.
    #[arg(long, value_name = "ACCOUNT")]
    from: Address,

    /// The current configuration (JSON or file). Supply it for an unregistered configurable
    /// account.
    #[arg(long = "tempo.config", value_name = "CONFIG", value_parser = parse_config)]
    config: Option<ConfigurableAccountConfig>,

    #[command(flatten)]
    rpc: RpcOpts,
}

impl AssembleArgs {
    pub async fn run(self) -> Result<()> {
        let Self { unsigned_tx, signatures, from: account, config, rpc } = self;
        let tx = decode_unsigned_tx(
            &hex::decode(unsigned_tx.trim()).wrap_err("invalid hex transaction")?,
        )?;
        let approvals = signatures
            .iter()
            .enumerate()
            .map(|(index, value)| {
                parse_owner_signature(value)
                    .wrap_err_with(|| format!("invalid signature {}", index + 1))
            })
            .collect::<Result<Vec<_>>>()?;

        let inner = tx.signature_hash();
        // Without a witness, try the 1-of-1, salt-zero account of each recovered owner.
        let keys = if config.is_none() {
            initial_approvers(account, inner, &approvals)
        } else {
            Vec::new()
        };
        let (_, provider) = tempo_provider(&rpc)?;
        let config = current_config_with_witness(&provider, account, &keys, config)
            .await?
            .ok_or_else(|| eyre::eyre!(
                "{account} is not a registered configurable account, and no approval derives it. \
                 Pass its initial configuration with --tempo.config"
            ))?;

        let signature = combine_approvals(account, &config, inner, approvals)?;
        let raw =
            TempoTxEnvelope::AA(tx.into_signed(TempoSignature::ConfigurableAccount(signature)))
                .encoded_2718();
        // The envelope must decode as the node will.
        TempoTxEnvelope::decode_2718_exact(&raw)?;
        crate::cmd::print_result_line(hex::encode_prefixed(raw))
    }
}

/// Returns the owner digest and the configuration-change quorum for `account`, used by
/// `cast mktx --tempo.digest`.
///
/// For an unregistered account, `--tempo.config` supplies the quorum for gas estimation.
/// Without it, the caller must provide the gas limit.
pub(crate) async fn digest_context(
    eth: &impl LoadConfig,
    account: Address,
    tx: &TransactionOpts,
) -> Result<(u64, Option<ConfigurableAccountSimulationSpec>)> {
    let config = tx.tempo.configurable.config.as_deref().map(parse_config).transpose()?;
    let (_, provider) = tempo_provider(eth)?;
    match current_config_with_witness(&provider, account, &[], config).await? {
        Some(config) => {
            let spec = largest_quorum_spec(&provider, account, &config).await;
            Ok((config.version, Some(spec)))
        }
        None => {
            eyre::ensure!(
                provider.get_transaction_count(account).await? == 0,
                "{account} is not a configurable account"
            );
            eyre::ensure!(
                tx.gas_limit.is_some(),
                "{account} is not registered yet. Pass --tempo.config to estimate its \
                 registration gas, or set --gas-limit"
            );
            sh_warn!("{account} is not registered yet: the digest is for configuration version 0")?;
            Ok((0, None))
        }
    }
}
