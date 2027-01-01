use alloy_dyn_abi::DynSolValue;
use alloy_json_abi::Function;
use alloy_network::TransactionBuilder;
use alloy_primitives::{
    Address, B256, Bytes, KECCAK256_EMPTY, Log, TxKind, U256, hex,
    map::{HashMap, HashSet},
};
use clap::{Parser, ValueHint};
use evm2::{EvmFeatures, SpecId, bytecode::Bytecode, interpreter::InstrStop};
use eyre::{Result, WrapErr, bail};
use foundry_cli::utils::parse_uint;
use foundry_common::{DEV_CHAIN_ID, sh_println, sh_warn, shell};
use foundry_config::{Config, FoundryHardfork, SymbolicConfig, SymbolicStorageLayout};
use foundry_evm::{
    backend::Backend,
    constants::{CHEATCODE_ADDRESS, TEST_CONTRACT_ADDRESS},
    core::evm::{EthEvmNetwork, EvmFactoryFor},
    executors::{Executor, ExecutorBuilder},
    opts::{EvmOpts, ExecutionSpecContext, resolve_execution_spec},
};
use foundry_evm_symbolic::{
    ExecutorView, SymbolicEquivalenceEnv, SymbolicEquivalenceInput, SymbolicEquivalenceResult,
    SymbolicExecutor, SymbolicStats, SymbolicStorageAssignment, is_valid_origin_code,
};
use serde_json::json;
use std::{
    collections::{BTreeMap, BTreeSet},
    path::PathBuf,
};

/// CLI arguments for `forge equivalence`.
#[derive(Clone, Debug, Parser)]
pub struct EquivalenceArgs {
    /// Runtime bytecode of the first contract, as hex.
    ///
    /// The `deployedBytecode` of `forge inspect` has zero in the place of every immutable.
    #[arg(long, value_name = "HEX", required_unless_present = "code_a_file")]
    pub code_a: Option<String>,

    /// File holding the runtime bytecode of the first contract, as hex.
    #[arg(long, value_name = "PATH", value_hint = ValueHint::FilePath, conflicts_with = "code_a")]
    pub code_a_file: Option<PathBuf>,

    /// Runtime bytecode of the second contract, as hex.
    #[arg(long, value_name = "HEX", required_unless_present = "code_b_file")]
    pub code_b: Option<String>,

    /// File holding the runtime bytecode of the second contract, as hex.
    #[arg(long, value_name = "PATH", value_hint = ValueHint::FilePath, conflicts_with = "code_b")]
    pub code_b_file: Option<PathBuf>,

    /// Only explore ABI-encoded calls of this function, such as `transfer(address,uint256)`.
    #[arg(long, value_name = "SIGNATURE")]
    pub sig: Option<String>,

    /// Explore raw calldata of exactly these lengths, in bytes, instead of a symbolic length.
    #[arg(long, value_name = "LENGTHS", value_delimiter = ',', conflicts_with = "sig")]
    pub calldata_lengths: Vec<usize>,

    /// Largest symbolic calldata, in bytes.
    #[arg(long, value_name = "BYTES", default_value_t = 1024)]
    pub max_calldata: usize,

    /// Largest return data of a call into unknown code, in bytes.
    #[arg(long, value_name = "BYTES", default_value_t = 256)]
    pub max_returndata: usize,

    /// Start from empty storage instead of arbitrary symbolic storage.
    #[arg(long)]
    pub empty_storage: bool,

    /// Fix the call value, in wei, instead of leaving it symbolic.
    #[arg(long, value_name = "WEI", value_parser = parse_uint::<U256>)]
    pub value: Option<U256>,

    /// Assume calls into unknown code never call back into the contracts, so state-changing
    /// calls into it are abstracted instead of stopping the check.
    #[arg(long)]
    pub promise_no_reent: bool,

    /// Compare the contracts modulo gas, like hevm: leave out inputs on which either contract
    /// runs out of gas instead of reporting them as a difference.
    #[arg(long)]
    pub ignore_out_of_gas: bool,

    /// Solver to use, such as z3, cvc5, yices or bitwuzla. Defaults to `symbolic.solver`.
    #[arg(long, value_name = "SOLVER")]
    pub solver: Option<String>,

    /// Timeout for the whole check, in seconds. Defaults to `symbolic.timeout`.
    #[arg(long, value_name = "SECONDS")]
    pub timeout: Option<u32>,
}

/// One concrete run of either contract on the counterexample.
struct ConcreteRun {
    success: bool,
    output: Bytes,
    /// Storage slots the run changed, of every account.
    storage: HashMap<(Address, U256), U256>,
    logs: Vec<Log>,
    balances: HashMap<Address, U256>,
    /// Nonce and code hash of every account the run touched.
    accounts: HashMap<Address, (u64, B256)>,
    /// Accounts the run self-destructed, which its transaction's end deleted.
    deleted: HashSet<Address>,
    /// Whether the run ran out of gas.
    out_of_gas: bool,
}

impl EquivalenceArgs {
    pub async fn run(self) -> Result<()> {
        let code_a = read_code(self.code_a.as_deref(), self.code_a_file.as_ref(), "--code-a")?;
        let code_b = read_code(self.code_b.as_deref(), self.code_b_file.as_ref(), "--code-b")?;
        let function = self
            .sig
            .as_deref()
            .map(|sig| Function::parse(sig).wrap_err_with(|| format!("invalid --sig `{sig}`")))
            .transpose()?;

        let config = Config::load()?;
        let mut symbolic = config.symbolic.clone();
        if let Some(solver) = self.solver {
            symbolic.solver = solver;
        }
        if let Some(timeout) = self.timeout {
            symbolic.timeout = Some(timeout);
        }
        symbolic.storage_layout = if self.empty_storage {
            SymbolicStorageLayout::ZeroInit
        } else {
            SymbolicStorageLayout::Generic
        };
        symbolic.max_calldata_bytes = symbolic.max_calldata_bytes.max(self.max_calldata as u32);

        // The check runs on the Ethereum executor, which would silently replace another family's
        // hardfork with `evm_version`.
        if let Some(hardfork) = config.hardfork
            && !matches!(hardfork, FoundryHardfork::Ethereum(_))
        {
            bail!(
                "forge equivalence only supports Ethereum hardforks, not `{}`",
                String::from(hardfork)
            );
        }
        let evm_opts = Config::figment().extract::<EvmOpts>()?;
        let (mut evm_env, tx_env, fork_context) =
            evm_opts.env_with_fork_context::<EthEvmNetwork>().await?;
        resolve_execution_spec::<EvmFactoryFor<EthEvmNetwork>>(
            config.evm_version,
            config.hardfork,
            &mut evm_env,
            ExecutionSpecContext::local_or_fork(
                fork_context.map(|context| context.source_chain_id),
                fork_context.and_then(|context| context.hardfork),
            ),
            None,
        );
        // The check leaves the chain ID open, so a configured one must not choose the precompiles.
        evm_env.set_chain_id(DEV_CHAIN_ID);
        let backend = Backend::<EthEvmNetwork>::spawn(None, evm_env)?;
        // Leave `LogCollector` disabled: `RawCallResult.logs` reads committed `LOG0..LOG4` events
        // directly from `evm2`, without intercepting `HARDHAT_CONSOLE_ADDRESS` calls.
        let mut executor = ExecutorBuilder::<EthEvmNetwork>::new()
            .gas_limit(evm_opts.gas_limit())
            .build(evm_env, tx_env, backend, evm_opts.networks);
        // `Executor::new` seeds a stub contract at the cheatcode address; clear it so concrete
        // replay treats that address as an ordinary external account.
        executor.set_code(CHEATCODE_ADDRESS, Bytecode::default())?;
        executor.set_code(TEST_CONTRACT_ADDRESS, Bytecode::new_raw(code_a.clone()))?;
        // The nonce of a contract starts at one since EIP-161.
        if executor.spec_id() >= SpecId::SPURIOUS_DRAGON {
            executor.set_account_nonce(TEST_CONTRACT_ADDRESS, 1)?;
        }

        let result = SymbolicExecutor::new(symbolic).run_equivalence(SymbolicEquivalenceInput {
            executor: ExecutorView::new(&executor),
            address: TEST_CONTRACT_ADDRESS,
            code_a: code_a.clone(),
            code_b: code_b.clone(),
            value: self.value,
            function: function.as_ref(),
            calldata_lengths: self.calldata_lengths.clone(),
            max_calldata: self.max_calldata,
            max_returndata: self.max_returndata,
            promise_no_reent: self.promise_no_reent,
            ignore_out_of_gas: self.ignore_out_of_gas,
        });

        let (
            calldata,
            args,
            storage,
            env,
            unknown_calls,
            reads_gas,
            reads_block_hashes,
            reads_blob_hashes,
            uses_transient_storage,
            reads_origin,
            unknown_codehash,
            stats,
        ) = match result {
            SymbolicEquivalenceResult::Equivalent { stats } => {
                if shell::is_json() {
                    sh_println!("{}", json!({ "status": "equivalent", "stats": stats }))?;
                } else {
                    sh_println!("Equivalent: no explored input distinguishes the two contracts.")?;
                    print_stats(&stats)?;
                }
                let default_length = SymbolicConfig::default().default_dynamic_length;
                if stats.used_default_length
                    && config.symbolic.default_dynamic_length == default_length
                {
                    sh_warn!(
                        "the check covered some `bytes`, `string` or array arguments only at \
                         length {default_length}; to cover other lengths, set \
                         `symbolic.default_bytes_lengths` and `symbolic.default_array_lengths`, or \
                         leave out `--sig`"
                    )?;
                }
                return Ok(());
            }
            SymbolicEquivalenceResult::Incomplete { kind, reason, .. } => {
                bail!("equivalence check incomplete ({kind:?}): {reason}")
            }
            SymbolicEquivalenceResult::Counterexample {
                calldata,
                args,
                storage,
                env,
                unknown_calls,
                reads_gas,
                reads_block_hashes,
                reads_blob_hashes,
                uses_transient_storage,
                reads_origin,
                unknown_codehash,
                stats,
            } => (
                calldata,
                args,
                storage,
                env,
                unknown_calls,
                reads_gas,
                reads_block_hashes,
                reads_blob_hashes,
                uses_transient_storage,
                reads_origin,
                unknown_codehash,
                stats,
            ),
        };

        prepare_replay(&mut executor, &env, &storage, &calldata)?;
        let run_a = replay(&mut executor, &env, &code_a, &calldata)?;
        let run_b = replay(&mut executor, &env, &code_b, &calldata)?;
        let slots = run_a
            .storage
            .keys()
            .chain(run_b.storage.keys())
            .copied()
            .collect::<BTreeSet<_>>()
            .into_iter()
            .map(|slot| {
                Ok((
                    slot,
                    final_slot(&executor, &run_a, slot)?,
                    final_slot(&executor, &run_b, slot)?,
                ))
            })
            .collect::<Result<Vec<_>>>()?
            .into_iter()
            .filter(|(_, a, b)| a != b)
            .collect::<Vec<_>>();
        let balances = run_a
            .balances
            .keys()
            .chain(run_b.balances.keys())
            .copied()
            .collect::<BTreeSet<_>>()
            .into_iter()
            .map(|account| {
                Ok((
                    account,
                    final_balance(&executor, &run_a, account)?,
                    final_balance(&executor, &run_b, account)?,
                ))
            })
            .collect::<Result<Vec<_>>>()?
            .into_iter()
            .filter(|(_, a, b)| a != b)
            .collect::<Vec<_>>();
        let accounts_differ = run_a
            .accounts
            .keys()
            .chain(run_b.accounts.keys())
            .copied()
            .collect::<BTreeSet<_>>()
            .into_iter()
            .map(|account| {
                Ok((
                    account,
                    final_account(&executor, &run_a, account)?,
                    final_account(&executor, &run_b, account)?,
                ))
            })
            .collect::<Result<Vec<_>>>()?
            .into_iter()
            // The contracts' own code differs by construction unless only one of them deleted
            // their account, and the sender's nonce is the transaction's.
            .filter(|(account, (nonce_a, code_a), (nonce_b, code_b))| {
                (nonce_a != nonce_b && *account != env.caller)
                    || (code_a != code_b
                        && (*account != env.address
                            || run_a.deleted.contains(account) != run_b.deleted.contains(account)))
            })
            .collect::<Vec<_>>();
        let both_succeeded = run_a.success && run_b.success;
        let logs_differ = both_succeeded && run_a.logs != run_b.logs;
        // The replay has less gas than the memory the check allows can cost.
        let ignored_out_of_gas = self.ignore_out_of_gas && (run_a.out_of_gas || run_b.out_of_gas);
        let separate_origin = reads_origin && env.origin != env.caller;
        let replayed = !separate_origin
            && !ignored_out_of_gas
            && (run_a.success != run_b.success
                || run_a.output != run_b.output
                || (both_succeeded
                    && (!slots.is_empty() || !balances.is_empty() || !accounts_differ.is_empty()))
                || logs_differ);
        // Only a model that replays concretely is a counterexample. One that answers calls into
        // unknown code, reads `GAS`, block or blob hashes or transient storage, or picks a separate
        // origin may not, so say why.
        if !replayed {
            let mut reasons = Vec::new();
            if unknown_calls > 0 {
                reasons.push(format!("answers {unknown_calls} calls into unknown code"));
            }
            if reads_gas {
                reasons.push("depends on GAS".to_string());
            }
            if reads_block_hashes {
                reasons.push("depends on block hashes".to_string());
            }
            if reads_blob_hashes {
                reasons.push("depends on blob hashes".to_string());
            }
            if uses_transient_storage {
                reasons.push("depends on transient storage at entry".to_string());
            }
            if unknown_codehash {
                reasons.push(
                    "constrains EXTCODEHASH of unknown non-empty code (replay installs \
                     zero-filled placeholder bytecode)"
                        .to_string(),
                );
            }
            if separate_origin {
                reasons.push("needs tx.origin to differ from the sender".to_string());
            }
            if ignored_out_of_gas {
                reasons.push("runs out of gas".to_string());
            }
            let reasons = if reasons.is_empty() {
                String::new()
            } else {
                format!("; it {}", reasons.join(", "))
            };
            bail!(
                "equivalence check incomplete (Error): the solver's counterexample {calldata} did \
                 not replay concretely{reasons}"
            );
        }

        if shell::is_json() {
            let side = |run: &ConcreteRun| {
                json!({
                    "success": run.success,
                    "output": run.output,
                    "logs": run.logs.iter().map(log_json).collect::<Vec<_>>(),
                })
            };
            let storage = slots
                .iter()
                .map(|((address, slot), a, b)| {
                    json!({ "address": address, "slot": slot, "code_a": a, "code_b": b })
                })
                .collect::<Vec<_>>();
            let balances = balances
                .iter()
                .map(|(account, a, b)| json!({ "address": account, "code_a": a, "code_b": b }))
                .collect::<Vec<_>>();
            sh_println!(
                "{}",
                json!({
                    "status": "not_equivalent",
                    "out_of_gas": run_a.out_of_gas != run_b.out_of_gas,
                    "calldata": calldata,
                    "args": args.iter().map(format_value).collect::<Vec<_>>(),
                    "env": env_json(&env),
                    "code_a": side(&run_a),
                    "code_b": side(&run_b),
                    "storage": storage,
                    "balances": balances,
                    "accounts": accounts_differ
                        .iter()
                        .map(|(account, (nonce_a, code_a), (nonce_b, code_b))| json!({
                            "address": account,
                            "code_a": { "nonce": nonce_a, "code_hash": code_a },
                            "code_b": { "nonce": nonce_b, "code_hash": code_b },
                        }))
                        .collect::<Vec<_>>(),
                    "stats": stats,
                })
            )?;
        } else {
            sh_println!("Not equivalent: the contracts differ on calldata {calldata}")?;
            if function.is_some() {
                let args = args.iter().map(format_value).collect::<Vec<_>>().join(", ");
                sh_println!("  args:   ({args})")?;
            }
            sh_println!(
                "  sender {}, value {}, block {}, timestamp {}",
                env.caller,
                env.value,
                env.number,
                env.timestamp
            )?;
            if executor.spec_id() >= SpecId::AMSTERDAM {
                sh_println!("  slot number {}", env.slot_num)?;
            }
            for (account, code) in &env.code {
                sh_println!("  pre-state code of {account}: {} bytes", code.len())?;
            }
            for (account, nonce) in &env.nonces {
                sh_println!("  pre-state nonce of {account}: {nonce}")?;
            }
            if run_a.out_of_gas != run_b.out_of_gas {
                sh_println!(
                    "  Only one contract runs out of gas here; pass --ignore-out-of-gas to \
                     compare them modulo gas, as hevm does."
                )?;
            }
            sh_println!("  code-a: {}", describe(&run_a))?;
            sh_println!("  code-b: {}", describe(&run_b))?;
            for ((address, slot), a, b) in &slots {
                if *address == env.address {
                    sh_println!("  storage slot {slot:#x}: code-a {a:#x}, code-b {b:#x}")?;
                } else {
                    sh_println!(
                        "  storage slot {slot:#x} of {address}: code-a {a:#x}, code-b {b:#x}"
                    )?;
                }
            }
            for (account, a, b) in &balances {
                sh_println!("  balance of {account}: code-a {a}, code-b {b}")?;
            }
            for (account, (nonce_a, code_a), (nonce_b, code_b)) in
                accounts_differ.iter().filter(|_| both_succeeded)
            {
                sh_println!(
                    "  account {account}: code-a nonce {nonce_a} code {code_a}, code-b nonce \
                     {nonce_b} code {code_b}"
                )?;
            }
            if logs_differ {
                sh_println!("  code-a logs:")?;
                print_logs(&run_a.logs)?;
                sh_println!("  code-b logs:")?;
                print_logs(&run_b.logs)?;
            }
            print_stats(&stats)?;
        }
        bail!("contracts are not equivalent")
    }
}

/// Reads hex bytecode from a flag or a file.
fn read_code(hex_code: Option<&str>, file: Option<&PathBuf>, flag: &str) -> Result<Bytes> {
    let text = match (hex_code, file) {
        (Some(code), _) => code.to_string(),
        (None, Some(path)) => std::fs::read_to_string(path)
            .wrap_err_with(|| format!("failed to read {flag}-file {}", path.display()))?,
        (None, None) => bail!("{flag} or {flag}-file is required"),
    };
    let text = text.split_whitespace().collect::<String>();
    let code =
        hex::decode(&text).map(Bytes::from).wrap_err_with(|| format!("{flag} is not valid hex"))?;
    // `forge inspect` prints empty code for an interface or an abstract contract.
    if code.is_empty() {
        bail!("{flag} is empty");
    }
    let bytecode = Bytecode::new_raw_checked(code.clone())
        .wrap_err_with(|| format!("{flag} is not valid runtime bytecode"))?;
    // Execution would follow the delegation, while the check compares the codes themselves.
    if bytecode.is_eip7702() {
        bail!("{flag} is an EIP-7702 delegation designator; pass the code it delegates to instead");
    }
    Ok(code)
}

/// Puts the counterexample's pre-state and block environment into the concrete executor.
fn prepare_replay(
    executor: &mut Executor<EthEvmNetwork>,
    env: &SymbolicEquivalenceEnv,
    storage: &[SymbolicStorageAssignment],
    calldata: &Bytes,
) -> Result<()> {
    for (account, balance) in &env.balances {
        executor.set_balance(*account, *balance)?;
    }
    for (account, nonce) in &env.nonces {
        executor.set_account_nonce(*account, *nonce)?;
    }
    for (account, code) in &env.code {
        executor.set_code(*account, Bytecode::new_raw(code.clone()))?;
    }
    let spec_id = executor.spec_id();
    if executor
        .backend()
        .basic(env.origin)?
        .and_then(|info| info.code)
        .is_some_and(|code| !is_valid_origin_code(spec_id, &code))
    {
        bail!(
            "equivalence check incomplete (Error): the solver's counterexample {calldata} did not \
             replay concretely; tx.origin {} has deployed code invalid for the selected hardfork",
            env.origin
        );
    }
    for assignment in storage {
        executor.set_storage_slot(assignment.address, assignment.slot, assignment.value)?;
    }
    let evm_env = executor.evm_env_mut();
    evm_env.set_chain_id(env.chain_id.saturating_to());
    // Gas is not priced in the symbolic model, so the replay charges no fees either. The model
    // already requires the sender to hold the call value.
    evm_env.set_feature(EvmFeatures::FEE_CHARGE, false);
    evm_env.set_feature(EvmFeatures::BALANCE_CHECK, false);
    evm_env.set_feature(EvmFeatures::BALANCE_TOP_UP, false);
    evm_env.set_feature(EvmFeatures::BASE_FEE_CHECK, false);
    // The replayed call may use more gas than the model's block gas limit.
    evm_env.set_feature(EvmFeatures::BLOCK_GAS_LIMIT_CHECK, false);
    let block = &mut evm_env.block;
    block.number = env.number;
    block.timestamp = env.timestamp;
    block.slot_num = env.slot_num;
    block.beneficiary = env.coinbase;
    block.difficulty = env.prevrandao;
    block.prevrandao = env.prevrandao;
    block.blob_basefee = env.blob_basefee;
    Ok(())
}

/// Runs `code` at the counterexample's address on `calldata` without committing state.
///
/// Fees are not charged, so balances only move by value transfers and self-destructs, as in the
/// symbolic model.
fn replay(
    executor: &mut Executor<EthEvmNetwork>,
    env: &SymbolicEquivalenceEnv,
    code: &Bytes,
    calldata: &Bytes,
) -> Result<ConcreteRun> {
    executor.set_code(env.address, Bytecode::new_raw(code.clone()))?;
    let (mut evm_env, mut tx_env) = executor.prepare_call_env(
        env.caller,
        TxKind::Call(env.address),
        calldata.clone(),
        env.value,
    );
    evm_env.block.gas_limit = env.gas_limit;
    evm_env.block.basefee = env.basefee;
    // Enforce EIP-3607 when the transaction originates at `env.caller`, while still allowing a
    // contract `msg.sender` to be replayed directly when `msg.sender != tx.origin`.
    evm_env.set_feature(EvmFeatures::EIP3607, env.caller == env.origin);
    tx_env.set_gas_price(env.gas_price.saturating_to());
    let result = executor.call_with_env(evm_env, tx_env)?;
    let storage = result
        .state_changeset
        .account_changes()
        .flat_map(|account| {
            account
                .storage
                .changed_slots()
                .map(move |(key, slot)| ((account.address, *key), slot.current))
        })
        .collect();
    let balances = result
        .state_changeset
        .account_changes()
        .filter(|account| account.touched)
        .map(|account| (account.address, account.current.map_or(U256::ZERO, |info| info.balance)))
        .collect();
    let accounts = result
        .state_changeset
        .account_changes()
        .filter(|account| account.touched)
        .map(|account| {
            let state =
                account.current.map_or((0, KECCAK256_EMPTY), |info| (info.nonce, info.code_hash));
            (account.address, state)
        })
        .collect();
    let deleted = result
        .state_changeset
        .account_changes()
        .filter(|account| account.selfdestructed)
        .map(|account| account.address)
        .collect();
    Ok(ConcreteRun {
        success: !result.reverted,
        output: result.result,
        storage,
        logs: result.logs,
        balances,
        accounts,
        deleted,
        out_of_gas: result.exit_reason.is_some_and(InstrStop::is_out_of_gas),
    })
}

/// Returns a slot's value after `run`, falling back to the shared pre-state.
fn final_slot(
    executor: &Executor<EthEvmNetwork>,
    run: &ConcreteRun,
    (address, slot): (Address, U256),
) -> Result<U256> {
    match run.storage.get(&(address, slot)) {
        Some(value) if run.success => Ok(*value),
        _ => Ok(executor.backend().storage(address, slot)?),
    }
}

/// Returns an account's balance after `run`, falling back to the shared pre-state.
fn final_balance(
    executor: &Executor<EthEvmNetwork>,
    run: &ConcreteRun,
    account: Address,
) -> Result<U256> {
    match run.balances.get(&account) {
        Some(balance) if run.success => Ok(*balance),
        _ => Ok(executor.get_balance(account)?),
    }
}

/// Returns an account's nonce and code hash after `run`, falling back to the shared pre-state.
fn final_account(
    executor: &Executor<EthEvmNetwork>,
    run: &ConcreteRun,
    account: Address,
) -> Result<(u64, B256)> {
    match run.accounts.get(&account) {
        Some(state) if run.success => Ok(*state),
        _ => Ok(executor
            .backend()
            .basic(account)?
            .map_or((0, KECCAK256_EMPTY), |info| (info.nonce, info.code_hash))),
    }
}

fn env_json(env: &SymbolicEquivalenceEnv) -> serde_json::Value {
    let mut out = json!({
        "address": env.address,
        "caller": env.caller,
        "origin": env.origin,
        "value": env.value,
        "timestamp": env.timestamp,
        "number": env.number,
        "slot_num": env.slot_num,
        "prevrandao": env.prevrandao,
        "gas_limit": env.gas_limit,
        "basefee": env.basefee,
        "blob_basefee": env.blob_basefee,
        "chain_id": env.chain_id,
        "coinbase": env.coinbase,
        "gas_price": env.gas_price,
    });
    if !env.code.is_empty() {
        let code_sizes = env
            .code
            .iter()
            .map(|(address, code)| (*address, code.len()))
            .collect::<BTreeMap<_, _>>();
        out["code_sizes"] = json!(code_sizes);
    }
    if !env.nonces.is_empty() {
        out["nonces"] = json!(env.nonces.iter().copied().collect::<BTreeMap<_, _>>());
    }
    out
}

fn log_json(log: &Log) -> serde_json::Value {
    json!({ "address": log.address, "topics": log.topics(), "data": log.data.data })
}

fn print_logs(logs: &[Log]) -> Result<()> {
    if logs.is_empty() {
        sh_println!("    (none)")?;
    }
    for log in logs {
        let topics = log.topics().iter().map(ToString::to_string).collect::<Vec<_>>().join(", ");
        sh_println!("    {} topics [{topics}] data {}", log.address, log.data.data)?;
    }
    Ok(())
}

fn describe(run: &ConcreteRun) -> String {
    if run.out_of_gas {
        return "ran out of gas".to_string();
    }
    let verb = if run.success { "returned" } else { "reverted with" };
    if run.output.is_empty() { format!("{verb} no data") } else { format!("{verb} {}", run.output) }
}

fn format_value(value: &DynSolValue) -> String {
    foundry_common::fmt::format_token(value)
}

fn print_stats(stats: &SymbolicStats) -> Result<()> {
    sh_println!("Explored {} paths with {} solver queries.", stats.paths, stats.solver_queries)?;
    Ok(())
}
