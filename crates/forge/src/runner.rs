//! The Forge test runner.

use crate::{
    MultiContractRunner, TestFilter,
    coverage::HitMaps,
    fuzz::{BaseCounterExample, FuzzTestResult},
    multi_runner::{
        FuzzMinimizeConfig, FuzzMinimizeMode, FuzzMinimizeObservation, LibraryDeployment,
        TestContract, TestFunctionMatcher, TestRunnerConfig,
        is_generated_symbolic_regression_contract,
    },
    progress::TestsProgress,
    result::{
        InvariantFailure, InvariantOutcome, InvariantPredicateResult, SetupOutcome, SetupStorage,
        SuiteResult, SymbolicArtifactRef, SymbolicCallTrace, SymbolicCorpusSeedMetadata,
        SymbolicCorpusSeedRef, SymbolicCounterexample, SymbolicCounterexampleArtifact,
        SymbolicCounterexampleArtifactKind, SymbolicCounterexampleCall,
        SymbolicCounterexampleMinimization, SymbolicCounterexampleReplaySemantics,
        SymbolicCounterexampleTestIdentity, SymbolicInductivePhase,
        SymbolicInvariantArtifactFailure, SymbolicInvariantFailureSite, SymbolicReplayMetadata,
        SymbolicReplayStatus, SymbolicResult, TestKind, TestResult, TestSetup, TestStatus,
        invariant_campaign_display_name, invariant_kind,
    },
    symbolic_minimizer::{
        MinimizedSequence, minimize_sequence_counterexample, minimize_single_call_counterexample,
    },
};
use alloy_dyn_abi::{DynSolValue, JsonAbiExt};
use alloy_json_abi::{Function, JsonAbi, StateMutability};
use alloy_network::TransactionBuilder;
use alloy_primitives::{
    Address, B256, Bytes, I256, Selector, U256, address, hex, keccak256,
    map::{Entry, HashMap, HashSet},
};
use evm2::{
    bytecode::Bytecode,
    evm::{Cache, InMemoryDB},
    interpreter::{InstrStop, op as opcode},
};
use eyre::{Result, ensure};
use foundry_common::{
    LIBRARY_DEPLOYER, TestFunctionExt, TestFunctionKind, contracts::ContractsByAddress,
};
use foundry_compilers::utils::canonicalized;
use foundry_config::{
    Config, FuzzConfig, FuzzCorpusConfig, FuzzDictionaryConfig, InlineConfig, InvariantConfig,
    InvariantDepthMode, SymbolicConfig,
};
use foundry_evm::{
    constants::{CALLER, MAGIC_ASSUME},
    core::evm::{BlockEnvFor, FoundryEvmNetwork},
    decode::{RevertDecoder, SkipReason},
    executors::{
        CallResult, DynamicTargetCtx, EvmError, Executor, ITest, InvariantReplayOptions,
        MinimizationReplayInput, RawCallResult, RawFailure, ShowmapOpts, ShowmapReplayTarget,
        StatelessReplayTarget, canonical_replay_dirs,
        fuzz::{FuzzedExecutor, comparison_result},
        invariant::{
            CandidateReplay, CheckSequenceFailureSite, CheckSequenceOptions, CheckSequenceOutcome,
            HandlerAssertionFailure, IInvariantTest, InvariantExecutor, InvariantFuzzError,
            LiveInvariantSolution, LiveInvariantSolver, ReplayErrorResult,
            apply_invariant_call_delay, candidates_cancelled, check_sequence, deadline_passed,
            did_fail_on_assert, execute_and_commit_tx, execute_tx, execute_tx_and_register_created,
            handler_edge_fingerprint, replay_error, replay_handler_failure_sequence, replay_run,
            reset_shrink_progress,
        },
        persist_corpus_seed, read_corpus_dir, replay_corpus_to_showmap,
        replay_sequence_for_minimization, should_ignore_revert,
    },
    fuzz::{
        BasicTxDetails, CallDetails, CounterExample, FuzzFixtures, fixture_name,
        invariant::{
            FuzzRunIdentifiedContracts, InvariantContract, InvariantSettings, SenderFilters,
            TargetedContracts, is_optimization_invariant,
        },
        strategies::EvmFuzzState,
    },
    inspectors::{
        CmpOperands, EdgeCovConfig, EdgeCovKind,
        cheatcodes::{Error as CheatcodeError, SymbolicReplay, Vm::AccountAccess},
    },
    traces::{TraceKind, TraceRequirements, load_contracts},
};
use foundry_evm_networks::NetworkVariant;
use foundry_evm_symbolic::{
    ExecutorView, SNAPSHOT_STORAGE_SELECTOR, SYMBOLIC_VM_COMPAT_ADDRESS, SymbolicBranchTarget,
    SymbolicConcreteInput, SymbolicExecutor, SymbolicInductivePrestate,
    SymbolicInvariantCandidateInput, SymbolicInvariantCounterexampleKind,
    SymbolicInvariantRunInput, SymbolicInvariantRunResult, SymbolicInvariantStep,
    SymbolicInvariantSuiteRunInput, SymbolicInvariantTarget, SymbolicRunInput, SymbolicRunResult,
    SymbolicStats, SymbolicStopReason, SymbolicStorageAssignment, is_symbolic_failure_revert,
    symbolic_vm_selectors,
};
use itertools::Itertools;
use proptest::test_runner::{RngAlgorithm, TestError, TestRng, TestRunner};
use rayon::prelude::*;
use serde::{Deserialize, Serialize};
use std::{
    borrow::Cow,
    collections::BTreeMap,
    ops::Deref,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, OnceLock},
    time::{Duration, Instant},
};
use tokio::signal;
use tracing::Span;

const FUZZ_BRANCH_FRONTIER_SCHEMA: &str = "foundry:fuzz.branch-frontiers@v1";
const STATEFUL_FUZZ_BRANCH_FRONTIER_SCHEMA: &str = "foundry:fuzz.branch-frontiers@v2";
const FUZZ_BRANCH_FRONTIER_FILE: &str = "branch-frontiers.json";

/// Longest time spent minimizing a counterexample of a symbolic run with a wall-clock deadline.
const MAX_SYMBOLIC_MINIMIZE_TIME: Duration = Duration::from_secs(5);

#[derive(Deserialize)]
struct FuzzBranchFrontierArtifact {
    schema: String,
    version: u32,
    test: String,
    #[serde(default)]
    sequences: Vec<Vec<BasicTxDetails>>,
    frontiers: Vec<FuzzBranchFrontierRecord>,
}

impl FuzzBranchFrontierArtifact {
    fn read(path: &Path, kind: &str, schema: &str, version: u32) -> Option<Self> {
        let artifact = foundry_common::fs::read_json_file::<Self>(path)
            .inspect_err(|err| {
                debug!(%err, path = %path.display(), "failed to read {kind} branch frontier artifact");
            })
            .ok()?;
        if artifact.schema != schema || artifact.version != version {
            warn!(
                schema = %artifact.schema,
                version = artifact.version,
                path = %path.display(),
                "unsupported {kind} branch frontier artifact"
            );
            return None;
        }
        Some(artifact)
    }
}

#[derive(Deserialize)]
struct FuzzBranchFrontierRecord {
    id: u64,
    #[serde(skip)]
    both_results_retained: bool,
    call_index: usize,
    #[serde(default)]
    sequence: Vec<BasicTxDetails>,
    sequence_index: Option<usize>,
    site: FuzzBranchFrontierSite,
    operands: FuzzBranchFrontierOperands,
}

impl FuzzBranchFrontierRecord {
    const fn target(&self) -> SymbolicBranchTarget {
        let FuzzBranchFrontierSite { address, pc, opcode } = self.site;
        SymbolicBranchTarget::new(address, pc, opcode, self.operands.result)
    }
}

#[derive(Clone, Copy, Deserialize)]
struct FuzzBranchFrontierSite {
    address: Address,
    pc: usize,
    opcode: u8,
}

#[derive(Deserialize)]
struct FuzzBranchFrontierOperands {
    result: bool,
}

fn select_stateful_frontiers(
    frontiers: Vec<FuzzBranchFrontierRecord>,
    limit: usize,
    explicit_selection: bool,
) -> Vec<FuzzBranchFrontierRecord> {
    if limit == 0 {
        return Vec::new();
    }

    if explicit_selection {
        return sample_stateful_frontiers(frontiers, limit);
    }

    let mut candidates = Vec::with_capacity(frontiers.len());
    let mut lower_priority = Vec::new();
    for frontier in frontiers {
        if frontier.both_results_retained {
            lower_priority.push(frontier);
        } else {
            candidates.push(frontier);
        }
    }

    let deep_context_index = if !candidates.is_empty() && limit > 1 {
        lower_priority
            .iter()
            .enumerate()
            .max_by_key(|(_, frontier)| (frontier.call_index, frontier.id))
            .map(|(index, _)| index)
    } else {
        None
    };
    let deep_context = deep_context_index.map(|index| lower_priority.swap_remove(index));
    let mut selected = select_context_diverse_frontiers(candidates, limit);
    selected.extend(select_context_diverse_frontiers(
        lower_priority,
        limit.saturating_sub(selected.len()),
    ));
    if let Some(deep_context) = deep_context {
        if selected.len() == limit {
            let mut context_counts = HashMap::<(Option<usize>, usize), usize>::default();
            for frontier in &selected {
                *context_counts
                    .entry((frontier.sequence_index, frontier.call_index))
                    .or_default() += 1;
            }
            let repeated_context = selected
                .iter()
                .enumerate()
                .filter(|(_, frontier)| {
                    context_counts
                        .get(&(frontier.sequence_index, frontier.call_index))
                        .is_some_and(|count| *count > 1)
                })
                .min_by_key(|(_, frontier)| frontier.id)
                .map(|(index, _)| index);
            if let Some(index) = repeated_context {
                selected.remove(index);
            } else {
                selected.pop();
            }
        }
        selected.push(deep_context);
    }
    selected
}

fn select_context_diverse_frontiers(
    mut frontiers: Vec<FuzzBranchFrontierRecord>,
    limit: usize,
) -> Vec<FuzzBranchFrontierRecord> {
    if limit == 0 {
        return Vec::new();
    }
    if frontiers.len() <= limit {
        return frontiers;
    }

    frontiers.sort_unstable_by_key(|frontier| {
        (frontier.sequence_index, frontier.call_index, frontier.id)
    });
    let mut representatives = Vec::<FuzzBranchFrontierRecord>::new();
    let mut remaining = Vec::new();
    for frontier in frontiers {
        let context = (frontier.sequence_index, frontier.call_index);
        if let Some(previous) = representatives.last_mut()
            && (previous.sequence_index, previous.call_index) == context
        {
            remaining.push(std::mem::replace(previous, frontier));
        } else {
            representatives.push(frontier);
        }
    }

    let mut selected = sample_stateful_frontiers(representatives, limit);
    selected.extend(sample_stateful_frontiers(remaining, limit - selected.len()));
    selected
}

fn sample_stateful_frontiers(
    mut frontiers: Vec<FuzzBranchFrontierRecord>,
    limit: usize,
) -> Vec<FuzzBranchFrontierRecord> {
    if limit == 0 {
        return Vec::new();
    }
    frontiers.sort_unstable_by_key(|frontier| (frontier.call_index, frontier.id));
    if frontiers.len() <= limit {
        return frontiers;
    }

    let total = frontiers.len();
    let denominator = 2 * limit as u128;
    let mut indexes =
        (0..limit).map(|index| (((2 * index + 1) as u128 * total as u128) / denominator) as usize);
    let mut next = indexes.next();
    frontiers
        .into_iter()
        .enumerate()
        .filter_map(|(index, frontier)| {
            (Some(index) == next).then(|| {
                next = indexes.next();
                frontier
            })
        })
        .collect()
}

fn frontier_comparison_flipped(
    site: FuzzBranchFrontierSite,
    observed_result: bool,
    comparisons: &[CmpOperands],
) -> bool {
    comparisons.iter().any(|comparison| {
        comparison.address == site.address
            && comparison.pc == site.pc
            && comparison.opcode == site.opcode
            && comparison_result(comparison).is_some_and(|result| result != observed_result)
    })
}

pub(crate) struct InvariantCampaignScope<'a> {
    pub config: &'a Config,
    pub inline_config: &'a InlineConfig,
    pub contract_name: &'a str,
    pub all_override_networks: &'a [NetworkVariant],
    pub pass_network: Option<&'a NetworkVariant>,
}

struct InvariantCampaignSelection<'a> {
    matched_boolean_invariant_fns: Vec<&'a Function>,
    merge_boolean_suite: bool,
    shared_boolean_namespace: bool,
    boolean_suite_anchor: Option<&'a Function>,
    optimization_anchors: usize,
}

impl InvariantCampaignSelection<'_> {
    const fn anchor_count(&self) -> usize {
        self.optimization_anchors
            + if self.matched_boolean_invariant_fns.is_empty() {
                0
            } else if self.merge_boolean_suite {
                1
            } else {
                self.matched_boolean_invariant_fns.len()
            }
    }
}

pub(crate) fn count_runnable_invariant_campaign_anchors(
    abi: &JsonAbi,
    filter: &dyn TestFilter,
    scope: InvariantCampaignScope<'_>,
) -> usize {
    let invariant_fns = abi.functions().filter(|func| func.is_invariant_test()).collect::<Vec<_>>();
    if invariant_fns.iter().any(|func| !func.inputs.is_empty()) {
        return 0;
    }

    let functions = abi
        .functions()
        .filter(|func| filter.matches_test_function_in_contract(scope.contract_name, func))
        .filter(|func| {
            function_matches_network_pass(
                scope.all_override_networks,
                scope.pass_network,
                scope.inline_config.network_for(
                    &scope.config.profile,
                    scope.contract_name,
                    &func.name,
                ),
            )
        })
        .collect::<Vec<_>>();

    select_invariant_campaigns(
        &invariant_fns,
        &functions,
        scope.config,
        scope.inline_config,
        scope.contract_name,
    )
    .anchor_count()
}

pub(crate) fn function_matches_network_pass(
    all_override_networks: &[NetworkVariant],
    pass_network: Option<&NetworkVariant>,
    func_network: Option<NetworkVariant>,
) -> bool {
    if all_override_networks.is_empty() {
        return true;
    }
    match pass_network {
        None => func_network.is_none_or(|network| !all_override_networks.contains(&network)),
        Some(target) => func_network.as_ref() == Some(target),
    }
}

pub(crate) fn inline_config_for(
    config: &Config,
    inline_config: &InlineConfig,
    contract_name: &str,
    func: Option<&Function>,
) -> Result<Config> {
    let function = func.map(|f| f.name.as_str()).unwrap_or("");
    let merged = config.merge_inline_provider(inline_config.provide(contract_name, function))?;
    // Each network pass resolves this check once, so an inline value would have no effect.
    ensure!(
        merged.deny_tempo_native_value == config.deny_tempo_native_value,
        "deny_tempo_native_value cannot be changed in inline config; set it in foundry.toml or \
         pass --tempo.deny-native-value"
    );
    Ok(merged)
}

/// Returns whether predicates can share a concrete campaign. Symbolic execution checks one
/// predicate at a time with its own symbolic configuration, result, and replay.
fn can_merge_invariant_suite(
    config: &Config,
    inline_config: &InlineConfig,
    contract_name: &str,
    funcs: &[&Function],
) -> bool {
    let Some((anchor, rest)) = funcs.split_first() else {
        return true;
    };
    let anchor_config = match inline_config_for(config, inline_config, contract_name, Some(anchor))
    {
        Ok(config) if !config.symbolic.enabled && !config.symbolic.inductive => config.invariant,
        _ => return false,
    };
    rest.iter().all(|func| {
        inline_config_for(config, inline_config, contract_name, Some(func)).is_ok_and(|config| {
            !config.symbolic.enabled
                && !config.symbolic.inductive
                && config.invariant == anchor_config
        })
    })
}

struct PrecomputedSymbolicInvariant {
    result: SymbolicInvariantRunResult,
    unused_length_keys: Vec<String>,
}

struct SymbolicInvariantSuiteBucket<'a> {
    functions: Vec<&'a Function>,
    results: OnceLock<Mutex<HashMap<String, PrecomputedSymbolicInvariant>>>,
}

/// Normalizes a predicate's effective [`Config`] to the fields that govern bounded symbolic
/// invariant exploration so predicates differing only in concrete-fuzzing settings still share
/// one symbolic handler exploration.
fn symbolic_invariant_suite_key(config: &Config) -> Option<Config> {
    if !config.symbolic.enabled
        || !SymbolicExecutor::shares_invariant_exploration(&config.symbolic)
        || config.symbolic.live
        || config.symbolic.use_fuzz_frontiers
        || config.symbolic.check_invariant_frontiers
        || config.invariant.corpus.corpus_dir.is_some()
        || config.invariant.corpus.frontier_dir.is_some()
    {
        return None;
    }
    let mut key = config.clone();
    key.invariant.runs = 0;
    key.invariant.shrink_run_limit = 0;
    key.invariant.timeout = None;
    key.invariant.show_metrics = false;
    key.invariant.gas_report_samples = 0;
    Some(key)
}

/// Groups boolean symbolic invariant predicates into buckets with compatible symbolic exploration
/// settings. Only buckets with at least two predicates share handler exploration.
fn build_symbolic_invariant_suite_buckets<'a>(
    config: &Config,
    inline_config: &InlineConfig,
    contract_name: &str,
    funcs: &[&'a Function],
) -> (Vec<SymbolicInvariantSuiteBucket<'a>>, HashMap<String, usize>) {
    let mut keys: Vec<(Config, Vec<&'a Function>)> = Vec::new();
    for &func in funcs {
        let Ok(eff_config) = inline_config_for(config, inline_config, contract_name, Some(func))
        else {
            continue;
        };
        let Some(key) = symbolic_invariant_suite_key(&eff_config) else {
            continue;
        };
        if let Some((_, group)) = keys.iter_mut().find(|(existing, _)| *existing == key) {
            group.push(func);
        } else {
            keys.push((key, vec![func]));
        }
    }
    let mut buckets = Vec::new();
    let mut by_sig = HashMap::default();
    for (_, group) in keys {
        if group.len() < 2 {
            continue;
        }
        let bucket_idx = buckets.len();
        for &func in &group {
            by_sig.insert(func.signature(), bucket_idx);
        }
        buckets.push(SymbolicInvariantSuiteBucket { functions: group, results: OnceLock::new() });
    }
    (buckets, by_sig)
}

fn select_invariant_campaigns<'a>(
    invariant_fns: &[&'a Function],
    functions: &[&'a Function],
    config: &Config,
    inline_config: &InlineConfig,
    contract_name: &str,
) -> InvariantCampaignSelection<'a> {
    let boolean_invariant_fns = invariant_fns
        .iter()
        .copied()
        .filter(|func| !is_optimization_invariant(func))
        .collect::<Vec<_>>();
    let matched_boolean_invariant_fns = functions
        .iter()
        .copied()
        .filter(|func| func.is_invariant_test() && !is_optimization_invariant(func))
        .collect::<Vec<_>>();
    let optimization_anchors = functions
        .iter()
        .filter(|func| func.is_invariant_test() && is_optimization_invariant(func))
        .count();

    // Merge compatible selected predicates even when an excluded predicate has different config.
    // Decide the corpus/frontier namespace separately from the full suite so filtering cannot
    // move an isolated campaign into the contract-level namespace.
    let canonical_boolean_anchor = boolean_invariant_fns.first().copied();
    let merge_boolean_suite = !matched_boolean_invariant_fns.is_empty()
        && can_merge_invariant_suite(
            config,
            inline_config,
            contract_name,
            &matched_boolean_invariant_fns,
        );
    let shared_boolean_namespace = merge_boolean_suite
        && can_merge_invariant_suite(config, inline_config, contract_name, &boolean_invariant_fns);
    let boolean_suite_anchor = merge_boolean_suite
        .then(|| {
            canonical_boolean_anchor
                .filter(|anchor| matched_boolean_invariant_fns.contains(anchor))
                .or_else(|| matched_boolean_invariant_fns.first().copied())
        })
        .flatten();

    InvariantCampaignSelection {
        matched_boolean_invariant_fns,
        merge_boolean_suite,
        shared_boolean_namespace,
        boolean_suite_anchor,
        optimization_anchors,
    }
}

/// A type that executes all tests of a contract
pub struct ContractRunner<'a, FEN: FoundryEvmNetwork> {
    /// The name of the contract.
    name: &'a str,
    /// The data of the contract.
    contract: &'a TestContract,
    /// The EVM executor.
    executor: Executor<FEN>,
    /// Overall test run progress.
    progress: Option<&'a TestsProgress>,
    /// The handle to the tokio runtime.
    tokio_handle: tokio::runtime::Handle,
    /// The span of the contract.
    span: tracing::Span,
    /// The contract-level configuration.
    tcfg: Cow<'a, TestRunnerConfig<FEN>>,
    /// The parent runner.
    mcr: &'a MultiContractRunner<FEN>,
    /// Number of matching invariant campaign anchors in the current test pass.
    num_invariant_campaign_anchors: usize,
    /// Whether setup records its CREATE2 deployments and Keccak preimages, which only symbolic
    /// execution reads.
    record_symbolic_setup: bool,
}

pub(crate) struct ContractRunnerContext<'a> {
    pub(crate) progress: Option<&'a TestsProgress>,
    pub(crate) tokio_handle: tokio::runtime::Handle,
    pub(crate) num_invariant_campaign_anchors: usize,
}

impl<'a, FEN: FoundryEvmNetwork> Deref for ContractRunner<'a, FEN> {
    type Target = Cow<'a, TestRunnerConfig<FEN>>;

    #[inline(always)]
    fn deref(&self) -> &Self::Target {
        &self.tcfg
    }
}

impl<'a, FEN: FoundryEvmNetwork> ContractRunner<'a, FEN> {
    pub(crate) fn new(
        name: &'a str,
        contract: &'a TestContract,
        executor: Executor<FEN>,
        tcfg: Cow<'a, TestRunnerConfig<FEN>>,
        span: Span,
        mcr: &'a MultiContractRunner<FEN>,
        context: ContractRunnerContext<'a>,
    ) -> Self {
        Self {
            name,
            contract,
            executor,
            progress: context.progress,
            tokio_handle: context.tokio_handle,
            span,
            tcfg,
            mcr,
            num_invariant_campaign_anchors: context.num_invariant_campaign_anchors,
            record_symbolic_setup: false,
        }
    }

    /// Returns `true` if `func` should run in the current multi-network pass.
    ///
    /// In single-pass mode (no inline network overrides) every function passes.
    /// In multi-pass mode:
    /// - Default pass (`pass_network = None`): includes functions *without* an override annotation.
    /// - Override pass (`pass_network = Some(v)`): includes only functions annotated with `v`.
    fn function_matches_network_pass(&self, func: &Function) -> bool {
        function_matches_network_pass(
            &self.mcr.tcfg.multi_network.all_override_networks,
            self.mcr.tcfg.multi_network.pass_network.as_ref(),
            self.mcr.inline_config.network_for(&self.tcfg.config.profile, self.name, &func.name),
        )
    }

    /// Deploys the test contract inside the runner from the sending account, and optionally runs
    /// the `setUp` function on the test contract.
    pub fn setup(&mut self, call_setup: bool) -> TestSetup {
        self.executor.set_collect_setup_storage(true, self.record_symbolic_setup);
        let result = self._setup(call_setup);
        self.executor.set_collect_setup_storage(false, false);
        result.unwrap_or_else(|err| {
            if matches!(err.downcast_ref::<EvmError<FEN>>(), Some(EvmError::Skip(_))) {
                TestSetup::skipped(err.to_string())
            } else {
                TestSetup::failed(err.to_string())
            }
        })
    }

    fn _setup(&mut self, call_setup: bool) -> Result<TestSetup> {
        trace!(call_setup, "setting up");

        self.apply_contract_inline_config()?;

        // We max out their balance so that they can deploy and make calls.
        self.executor.set_balance(self.sender, U256::MAX)?;
        self.executor.set_balance(CALLER, U256::MAX)?;

        // We set the nonce of the deployer accounts to 1 to get the same addresses as DappTools.
        self.executor.set_nonce(self.sender, 1)?;

        // Deploy libraries.
        self.executor.set_balance(LIBRARY_DEPLOYER, U256::MAX)?;

        let rd = &self.mcr.revert_decoder;
        let mut result = TestSetup::default();
        let mut pending_account_diffs = Vec::new();
        match self.mcr.library_deployment {
            LibraryDeployment::Nonce => {
                // Fork state may carry a nonzero deployer nonce.
                if !self.mcr.libs_to_deploy.is_empty() {
                    self.executor.set_account_nonce(LIBRARY_DEPLOYER, 0)?;
                }
                for (nonce, code) in self.mcr.libs_to_deploy.iter().enumerate() {
                    // Libraries are linked from nonce zero in the same order they are deployed.
                    let expected_address = LIBRARY_DEPLOYER.create(nonce as u64);
                    let (deploy_result, recorded_account_diffs) =
                        self.deploy_library(expected_address, |executor| {
                            executor.deploy(LIBRARY_DEPLOYER, code.clone(), U256::ZERO, Some(rd))
                        });

                    if let Ok(deployed) = &deploy_result {
                        result.deployed_libs.push(deployed.address);
                        if self.contract.library_addresses.contains(&deployed.address) {
                            pending_account_diffs.extend(recorded_account_diffs);
                        }
                    }

                    let (raw, reason) =
                        RawCallResult::from_evm_result(deploy_result.map(Into::into))?;
                    result.extend(
                        raw,
                        TraceKind::Deployment,
                        self.executor.backend().active_fork_id(),
                    );
                    if let Some(reason) = reason {
                        debug!(%reason, "deployment of library failed");
                        result.outcome = SetupOutcome::Failed(reason);
                        return Ok(result);
                    }
                }
            }
            LibraryDeployment::Create2 { deployer, salt } => {
                // Foundry only knows how to install the canonical factory locally. A custom
                // factory is usable only when it already exists in fork state. Tempo also
                // provides the factory as a predeploy, which must not be deployed again.
                if deployer == foundry_evm::constants::DEFAULT_CREATE2_DEPLOYER
                    && !self.evm_opts.networks.is_tempo()
                {
                    self.executor.deploy_create2_deployer()?;
                }
                for code in &self.mcr.libs_to_deploy {
                    let address = deployer.create2_from_code(salt, code);
                    if self.executor.is_empty_code(address)? {
                        let calldata = [salt.as_slice(), code.as_ref()].concat().into();
                        let (raw, recorded_account_diffs) =
                            self.deploy_library(address, |executor| {
                                executor.transact_raw(
                                    LIBRARY_DEPLOYER,
                                    deployer,
                                    calldata,
                                    U256::ZERO,
                                )
                            });
                        let raw = raw?;
                        let (raw, reason) = if raw.reverted {
                            RawCallResult::from_evm_result(Err(raw.into_evm_error(Some(rd))))?
                        } else {
                            (raw, None)
                        };
                        result.extend(
                            raw,
                            TraceKind::Deployment,
                            self.executor.backend().active_fork_id(),
                        );
                        if let Some(reason) = reason {
                            debug!(%reason, "CREATE2 deployment of library failed");
                            result.outcome = SetupOutcome::Failed(reason);
                            return Ok(result);
                        }
                        if self.executor.is_empty_code(address)? {
                            result.outcome = SetupOutcome::Failed(format!(
                                "CREATE2 library deployment succeeded but no code was found at {address}"
                            ));
                            return Ok(result);
                        }
                        pending_account_diffs.extend(recorded_account_diffs);
                    }
                    self.executor.backend_mut().add_persistent_account(address);
                    result.deployed_libs.push(address);
                }

                // Factory calls are test harness setup and must not be observable through the
                // last-call gas cheatcodes.
                if let Some(cheats) = self.executor.inspector_mut().cheatcodes.as_mut() {
                    cheats.gas_metering.last_call_gas = None;
                    cheats.gas_metering.last_frame_gas = None;
                }
            }
        }
        if !pending_account_diffs.is_empty()
            && let Some(cheats) = self.executor.inspector_mut().cheatcodes.as_deref_mut()
        {
            cheats.set_pending_account_diffs(pending_account_diffs);
        }

        // Explicitly configured libraries are trusted, even when solc has already resolved their
        // link references and they are absent from `library_addresses`.
        for address in self.mcr.libraries.libs.values().flat_map(|libraries| libraries.values()) {
            self.executor.backend_mut().allow_cheatcode_access(address.parse()?);
        }

        // Configured libraries may already exist and are not present in `libs_to_deploy`.
        for &address in &self.mcr.library_addresses {
            if !self.executor.is_empty_code(address)? {
                result.deployed_libs.push(address);
            }
        }
        result.deployed_libs.sort_unstable();
        result.deployed_libs.dedup();

        let address = self.sender.create(self.executor.get_nonce(self.sender)?);
        result.address = address;

        // Set the contracts initial balance before deployment, so it is available during
        // construction
        self.executor.set_balance(address, self.initial_balance())?;

        // Deploy the test contract
        let deploy_result =
            self.executor.deploy(self.sender, self.contract.bytecode.clone(), U256::ZERO, Some(rd));

        if let Ok(dr) = &deploy_result {
            debug_assert_eq!(dr.address, address);
        }
        let (raw, reason) = RawCallResult::from_evm_result(deploy_result.map(Into::into))?;
        result.extend(raw, TraceKind::Deployment, self.executor.backend().active_fork_id());
        if let Some(reason) = reason {
            debug!(%reason, "deployment of test contract failed");
            result.outcome = SetupOutcome::DeploymentFailed(reason);
            return Ok(result);
        }

        // Reset `self.sender`s, `CALLER`s and `LIBRARY_DEPLOYER`'s balance to the initial balance.
        self.executor.set_balance(self.sender, self.initial_balance())?;
        self.executor.set_balance(CALLER, self.initial_balance())?;
        self.executor.set_balance(LIBRARY_DEPLOYER, self.initial_balance())?;

        if matches!(self.mcr.library_deployment, LibraryDeployment::Nonce)
            && !self.evm_opts.networks.is_tempo()
        {
            self.executor.deploy_create2_deployer()?;
        }

        // Optionally call the `setUp` function
        if call_setup {
            trace!("calling setUp");
            // `setUp` runs concretely, where the `svm.*` helpers have no code, so a call to one
            // reverts with an explanation.
            if self.config.symbolic.enabled || self.config.symbolic.inductive {
                explain_svm_reverts(
                    &mut self.executor,
                    "svm.* symbolic helpers do not work in setUp, which runs concretely; \
                     call them in a check* or prove* test instead",
                );
            }
            let res = self.executor.setup(None, address, Some(rd));
            if let Some(cheats) = self.executor.inspector_mut().cheatcodes.as_deref_mut() {
                cheats.core.symbolic_helper_revert = None;
            }
            let (raw, reason) = RawCallResult::from_evm_result(res)?;
            result.extend(raw, TraceKind::Setup, self.executor.backend().active_fork_id());
            if let Some(reason) = reason {
                result.outcome = SetupOutcome::Failed(reason);
            }
        }

        Ok(result)
    }

    fn initial_balance(&self) -> U256 {
        self.evm_opts.initial_balance
    }

    /// Runs `deploy`, recording the account diffs of linked library deployments so cheatcodes
    /// can attribute them to the library.
    fn deploy_library<T>(
        &mut self,
        address: Address,
        deploy: impl FnOnce(&mut Executor<FEN>) -> T,
    ) -> (T, Vec<AccountAccess>) {
        let recording = self.contract.library_addresses.contains(&address)
            && self
                .executor
                .inspector_mut()
                .cheatcodes
                .as_deref_mut()
                .is_some_and(|cheats| cheats.start_internal_state_diff_recording());
        let result = deploy(&mut self.executor);
        let diffs = if recording {
            self.executor
                .inspector_mut()
                .cheatcodes
                .as_deref_mut()
                .map(|cheats| cheats.stop_internal_state_diff_recording())
                .unwrap_or_default()
        } else {
            Vec::new()
        };
        (result, diffs)
    }

    /// Configures this runner with the inline configuration for the contract.
    fn apply_contract_inline_config(&mut self) -> Result<()> {
        if self.inline_config.contains_contract(self.name) {
            // The multi-contract runner already resolved it, unless it failed to.
            if matches!(self.tcfg, Cow::Borrowed(_)) {
                let new_config = Arc::new(self.inline_config(None)?);
                self.tcfg.to_mut().reconfigure_with(new_config);
            }
            let prev_tracer = self.executor.inspector_mut().tracer.take();
            self.tcfg.configure_executor(&mut self.executor);
            // Don't set tracer here.
            self.executor.inspector_mut().set_tracer(prev_tracer);
        }
        Ok(())
    }

    /// Returns the configuration for a contract or function.
    fn inline_config(&self, func: Option<&Function>) -> Result<Config> {
        let mut config = inline_config_for(&self.config, &self.mcr.inline_config, self.name, func)?;
        config.networks = config.networks.with_execution_profile(self.tcfg.evm_opts.networks);
        Ok(config)
    }

    /// Collect fixtures from test contract.
    ///
    /// Fixtures can be defined:
    /// - as storage arrays in test contract, prefixed with `fixture`
    /// - as functions prefixed with `fixture` and followed by parameter name to be fuzzed
    ///
    /// Storage array fixtures:
    /// `uint256[] public fixture_amount = [1, 2, 3];`
    /// define an array of uint256 values to be used for fuzzing `amount` named parameter in scope
    /// of the current test.
    ///
    /// Function fixtures:
    /// `function fixture_owner() public returns (address[] memory){}`
    /// returns an array of addresses to be used for fuzzing `owner` named parameter in scope of the
    /// current test.
    fn fuzz_fixtures(&mut self, address: Address) -> FuzzFixtures {
        let mut fixtures = HashMap::default();
        let fixture_functions = self.contract.abi.functions().filter(|func| func.is_fixture());
        for func in fixture_functions {
            if func.inputs.is_empty() {
                // Read fixtures declared as functions.
                if let Ok(CallResult { raw: _, decoded_result }) =
                    self.executor.call(CALLER, address, func, &[], U256::ZERO, None)
                {
                    fixtures.insert(fixture_name(func.name.clone()), decoded_result);
                }
            } else {
                // For reading fixtures from storage arrays we collect values by calling the
                // function with incremented indexes until there's an error.
                let mut vals = Vec::new();
                let mut index = 0;
                loop {
                    if let Ok(CallResult { raw: _, decoded_result }) = self.executor.call(
                        CALLER,
                        address,
                        func,
                        &[DynSolValue::Uint(U256::from(index), 256)],
                        U256::ZERO,
                        None,
                    ) {
                        vals.push(decoded_result);
                    } else {
                        // No result returned for this index, we reached the end of storage
                        // array or the function is not a valid fixture.
                        break;
                    }
                    index += 1;
                }
                fixtures.insert(fixture_name(func.name.clone()), DynSolValue::Array(vals));
            };
        }
        FuzzFixtures::new(fixtures).with_enum_bounds(self.mcr.enum_bounds.clone())
    }

    /// Classifies test functions with the current contract-level configuration.
    fn test_matcher(&self) -> TestFunctionMatcher<'_> {
        TestFunctionMatcher::new(
            &self.config,
            &self.mcr.inline_config,
            self.mcr.tcfg.symbolic_artifact_replay.as_ref(),
        )
    }

    /// Returns whether a test of `kind` may run symbolic execution, which compares its CREATE2
    /// addresses with those setup created. Any fuzz or invariant test counts, whichever symbolic
    /// modes are on, so a new mode cannot skip recording.
    const fn may_run_symbolically(&self, kind: TestFunctionKind) -> bool {
        self.mcr.tcfg.symbolic_artifact_replay.is_some()
            || matches!(
                kind,
                TestFunctionKind::SymbolicTest
                    | TestFunctionKind::FuzzTest { .. }
                    | TestFunctionKind::InvariantTest
            )
    }

    /// Returns the test functions selected by `filter` that run in the current network pass.
    fn matching_test_functions(
        &self,
        filter: &dyn TestFilter,
        test_matcher: &TestFunctionMatcher<'_>,
    ) -> Vec<&'a Function> {
        test_matcher
            .test_functions(self.name.to_string(), &self.contract.abi, |contract_id, func, kind| {
                filter.matches_test_function_kind_in_contract(contract_id, func, kind)
                    && self.function_matches_network_pass(func)
            })
            .collect()
    }

    /// Runs all tests for a contract whose names match the provided regular expression
    pub fn run_tests(mut self, filter: &dyn TestFilter) -> SuiteResult {
        let start = Instant::now();
        let mut warnings = Vec::new();
        let generated_symbolic_regression =
            is_generated_symbolic_regression_contract(&self.contract.abi);
        // Classified before `setUp`; the full function list is built after setup so
        // contract-level inline config can still affect symbolic entrypoint discovery.
        let test_matcher = self.test_matcher();
        // Skip suites with no selected tests in this network pass before deploying the
        // contract or executing `setUp`. Fuzz-only mode also excludes unit and symbolic tests.
        let selected_functions = self.matching_test_functions(filter, &test_matcher);
        if !selected_functions.iter().any(|func| {
            !self.mcr.tcfg.fuzz_only
                || matches!(
                    test_matcher.test_function_kind(self.name, func, generated_symbolic_regression),
                    TestFunctionKind::FuzzTest { .. } | TestFunctionKind::InvariantTest
                )
        }) {
            return SuiteResult::new(start.elapsed(), BTreeMap::new(), warnings);
        }

        // Check if `setUp` function with valid signature declared.
        let setup_fns: Vec<_> =
            self.contract.abi.functions().filter(|func| func.name.is_setup()).collect();
        let call_setup = setup_fns.len() == 1 && setup_fns[0].name == "setUp";
        // There is a single miss-cased `setUp` function, so we add a warning
        for &setup_fn in &setup_fns {
            if setup_fn.name != "setUp" {
                warnings.push(format!(
                    "Found invalid setup function \"{}\" did you mean \"setUp()\"?",
                    setup_fn.signature()
                ));
            }
        }

        // There are multiple setUp function, so we return a single test result for `setUp`
        if setup_fns.len() > 1 {
            return self.failed_suite(
                start,
                warnings,
                &selected_functions,
                [("setUp()".to_string(), TestResult::fail("multiple setUp functions".to_string()))],
            );
        }

        // Check if `afterInvariant` function with valid signature declared.
        let after_invariant_fns: Vec<_> =
            self.contract.abi.functions().filter(|func| func.name.is_after_invariant()).collect();
        if after_invariant_fns.len() > 1 {
            return self.failed_suite(
                start,
                warnings,
                &selected_functions,
                [(
                    "afterInvariant()".to_string(),
                    TestResult::fail("multiple afterInvariant functions".to_string()),
                )],
            );
        }
        let call_after_invariant = after_invariant_fns.first().is_some_and(|after_invariant_fn| {
            let match_sig = after_invariant_fn.name == "afterInvariant";
            if !match_sig {
                warnings.push(format!(
                    "Found invalid afterInvariant function \"{}\" did you mean \"afterInvariant()\"?",
                    after_invariant_fn.signature()
                ));
            }
            match_sig
        });

        let invariant_fns = self
            .contract
            .abi
            .functions()
            .filter(|func| {
                test_matcher
                    .test_function_kind(self.name, func, generated_symbolic_regression)
                    .is_invariant_test()
            })
            .collect::<Vec<_>>();

        // Validate signatures up front: invariant functions must take no parameters. Without
        // this, parameterized `invariant_*` functions would slip into contract-level campaigns
        // and fail with a confusing "selector not found" / decode error mid-campaign. Reject
        // here with a per-function result so the failure is obvious to the user.
        let invalid_invariants = invariant_fns
            .iter()
            .filter(|f| !f.inputs.is_empty())
            .map(|f| {
                let signature = f.signature();
                let reason = format!("invariant `{signature}` must take no parameters");
                (signature, TestResult::fail(reason))
            })
            .collect::<Vec<_>>();
        if !invalid_invariants.is_empty() {
            return self.failed_suite(start, warnings, &selected_functions, invalid_invariants);
        }

        for invariant in &invariant_fns {
            if invariant.outputs.len() == 1 && invariant.outputs[0].ty == "bool" {
                warnings.push(format!(
                    "Invariant function `{}` returns `bool`, but its return value is ignored; use assertions or revert to indicate failure.",
                    invariant.signature()
                ));
            }
        }

        // Recording keeps each distinct initcode and hash input, so only a suite whose selected
        // tests may run symbolic execution records them.
        let record_symbolic_setup = selected_functions.iter().any(|func| {
            let kind =
                test_matcher.test_function_kind(self.name, func, generated_symbolic_regression);
            self.may_run_symbolically(kind)
        });

        // Invariant testing requires tracing to figure out what contracts were created.
        // For regular test runs we disable debug-level setup traces as an optimization.
        // In `forge test --debug`, keep setup traces in debug mode so setup failures are
        // inspectable in the debugger.
        let has_invariants = !invariant_fns.is_empty();

        let should_override_setup_tracing =
            !self.tcfg.debug && (self.executor.inspector().tracer.is_some() || has_invariants);

        // The call-level requirements also install a revert diagnostic; `set_tracer` drops it again
        // with the tracer, so tests of a contract with invariants do not run the diagnostic.
        let prev_tracer = should_override_setup_tracing.then(|| {
            let prev_tracer = self.executor.inspector_mut().tracer.take();
            self.executor.set_trace_requirements(TraceRequirements::none().with_calls(true));
            prev_tracer
        });

        self.record_symbolic_setup = record_symbolic_setup;
        let setup_time = Instant::now();
        let mut setup = self.setup(call_setup);
        debug!("finished setting up in {:?}", setup_time.elapsed());

        if let Some(prev_tracer) = prev_tracer {
            self.executor.inspector_mut().set_tracer(prev_tracer);
        }

        if !setup.outcome.is_success() {
            // The setup was skipped or failed, so we return a single test result for `setUp`.
            let name = setup.outcome.function_name();
            let skipped = matches!(setup.outcome, SetupOutcome::Skipped(_));
            let results = [(name.to_string(), TestResult::setup_result(setup))];
            // A skipped suite is not a failure, so it does not trip fail-fast.
            return if skipped {
                SuiteResult::new(start.elapsed(), results.into(), warnings)
            } else {
                self.failed_suite(start, warnings, &selected_functions, results)
            };
        }
        // A failed setup returns one result that owns the logs, so share them only now.
        setup.logs.share_setup();

        // Filter out functions sequentially since it's very fast and there is no need to do it
        // in parallel.
        let find_timer = Instant::now();
        let functions = self.matching_test_functions(filter, &self.test_matcher());
        debug!(
            "Found {} test functions out of {} in {:?}",
            functions.len(),
            self.contract.abi.functions().count(),
            find_timer.elapsed(),
        );

        let identified_contracts = has_invariants.then(|| {
            load_contracts(setup.traces.iter().map(|(_, t)| &t.arena), &self.mcr.known_contracts)
        });

        if let Some(replay) = &self.mcr.tcfg.symbolic_artifact_replay {
            let artifact = &replay.artifact;
            let target = &artifact.test;
            let replay_functions =
                functions.iter().filter(|func| func.signature() == target.test).collect::<Vec<_>>();
            let func = match replay_functions[..] {
                [] if !self.mcr.tcfg.multi_network.all_override_networks.is_empty() => {
                    return SuiteResult::new(start.elapsed(), BTreeMap::new(), warnings);
                }
                [] => {
                    let reason = format!(
                        "symbolic artifact target `{}` was not found in `{}`",
                        target.test, target.contract
                    );
                    let results = [(target.test.clone(), TestResult::fail(reason))];
                    return SuiteResult::new(start.elapsed(), results.into(), warnings);
                }
                [func] => *func,
                _ => {
                    let reason = format!(
                        "symbolic artifact target `{}` matched {} functions in `{}`",
                        target.test,
                        replay_functions.len(),
                        target.contract
                    );
                    let results = [(target.test.clone(), TestResult::fail(reason))];
                    return SuiteResult::new(start.elapsed(), results.into(), warnings);
                }
            };

            let is_sequence = artifact.kind == SymbolicCounterexampleArtifactKind::Sequence;
            let kind = if is_sequence {
                func.test_function_kind()
            } else {
                TestFunctionKind::SymbolicTest
            };
            let test_start = Instant::now();
            let mut res = if is_sequence && !kind.is_invariant_test() {
                TestResult::fail(format!(
                    "sequence symbolic artifact must target an invariant test, but matched {} function `{}`",
                    kind.name(),
                    func.signature(),
                ))
            } else {
                let invariants = if is_sequence { std::slice::from_ref(&func) } else { &[][..] };
                FunctionRunner::new(&self, &setup).run_symbolic_artifact_replay(
                    func,
                    invariants,
                    call_after_invariant,
                )
            };
            res.duration = test_start.elapsed();
            debug!(%kind, path = %replay.path.display(), "replayed symbolic artifact");
            return SuiteResult::new(start.elapsed(), [(func.signature(), res)].into(), warnings);
        }

        let test_fail_results = functions
            .iter()
            .filter(|func| func.test_function_kind().is_any_test_fail())
            .map(|func| {
                let reason = "`testFail*` has been removed. Consider changing to test_Revert[If|When]_Condition and expecting a revert";
                (func.signature(), TestResult::fail(reason.to_string()))
            })
            .collect::<Vec<_>>();
        if !test_fail_results.is_empty() {
            return self.failed_suite(start, warnings, &functions, test_fail_results);
        }

        if functions.iter().any(|func| {
            matches!(
                func.test_function_kind(),
                TestFunctionKind::FuzzTest { .. }
                    | TestFunctionKind::TableTest
                    | TestFunctionKind::InvariantTest
            )
        }) {
            setup.fuzz_fixtures = self.fuzz_fixtures(setup.address);
        }

        let early_exit = &self.tcfg.early_exit;
        let test_matcher = self.test_matcher();
        if self.progress.is_some() {
            let interrupt = early_exit.clone();
            self.tokio_handle.spawn(async move {
                signal::ctrl_c().await.expect("Failed to listen for Ctrl+C");
                interrupt.record_ctrl_c();
            });
        }

        let InvariantCampaignSelection {
            matched_boolean_invariant_fns,
            merge_boolean_suite: merge_invariant_suite,
            shared_boolean_namespace,
            boolean_suite_anchor: invariant_suite_anchor,
            optimization_anchors: _,
        } = select_invariant_campaigns(
            &invariant_fns,
            &functions,
            &self.config,
            &self.mcr.inline_config,
            self.name,
        );

        let (symbolic_suite_buckets, symbolic_bucket_by_sig) = if !self.evm_opts.deny_native_value
            && self.mcr.tcfg.symbolic_artifact_replay.is_none()
            && self.mcr.tcfg.showmap.is_none()
            && self.mcr.tcfg.fuzz_minimize.is_none()
            && !self.mcr.tcfg.fuzz_only
            && !self.mcr.tcfg.fuzz_failure_replay
            && !self.contract.abi.functions().any(|func| func.name.is_before_test_setup())
        {
            build_symbolic_invariant_suite_buckets(
                &self.config,
                &self.mcr.inline_config,
                self.name,
                &matched_boolean_invariant_fns,
            )
        } else {
            (Vec::new(), HashMap::default())
        };

        let test_results = functions
            .par_iter()
            .filter_map(|&func| {
                // Early exit if we're running with fail-fast and a test already failed.
                if early_exit.should_stop() {
                    return None;
                }
                // Invariant tests run either as a shared boolean suite or as individual
                // campaigns; other test kinds keep their original invariant set.
                let invariants: &[&Function] = if func.is_invariant_test() {
                    if is_optimization_invariant(func) {
                        std::slice::from_ref(&func)
                    } else if merge_invariant_suite {
                        // Only the suite anchor runs the merged boolean campaign.
                        if invariant_suite_anchor != Some(func) {
                            return None;
                        }
                        matched_boolean_invariant_fns.as_slice()
                    } else {
                        std::slice::from_ref(&func)
                    }
                } else {
                    invariant_fns.as_slice()
                };

                // Skip invariant anchors that have no predicates to execute.
                if func.is_invariant_test() && invariants.is_empty() {
                    return None;
                }

                let start = Instant::now();

                let _guard = self.tokio_handle.enter();

                let _guard;
                let current_span = tracing::Span::current();
                if current_span.is_none() || current_span.id() != self.span.id() {
                    _guard = self.span.enter();
                }

                let sig = func.signature();
                let kind =
                    test_matcher.test_function_kind(self.name, func, generated_symbolic_regression);

                let _guard = debug_span!(
                    "test",
                    %kind,
                    name = %if enabled!(tracing::Level::TRACE) { &sig } else { &func.name },
                )
                .entered();

                let symbolic_suite_bucket =
                    symbolic_bucket_by_sig.get(&sig).map(|&idx| &symbolic_suite_buckets[idx]);
                let mut res = FunctionRunner::new(&self, &setup).run(
                    func,
                    invariants,
                    shared_boolean_namespace,
                    kind,
                    call_after_invariant,
                    identified_contracts.as_ref(),
                    symbolic_suite_bucket,
                );
                res.duration = start.elapsed();

                // Record test failure for early exit (only triggers if fail-fast is enabled).
                if res.status.is_failure() {
                    early_exit.record_failure();
                }

                Some((sig, res))
            })
            .collect::<BTreeMap<_, _>>();

        SuiteResult::new(start.elapsed(), test_results, warnings)
    }

    /// Returns a suite that failed before its tests could run, tripping the global fail-fast
    /// flag so sibling parallel suites (notably long-running invariant campaigns) observe
    /// `should_stop()` and exit at their next run boundary instead of running to their timeout.
    ///
    /// When the suite failed, the runnable `selected` tests without a result are recorded as
    /// blocked so `--rerun` runs them again. A skipped suite blocks nothing.
    fn failed_suite(
        &self,
        start: Instant,
        warnings: Vec<String>,
        selected: &[&Function],
        results: impl IntoIterator<Item = (String, TestResult)>,
    ) -> SuiteResult {
        self.tcfg.early_exit.record_failure();
        let mut suite = SuiteResult::new(start.elapsed(), results.into_iter().collect(), warnings);
        if suite.failed() == 0 {
            return suite;
        }
        // In showmap replay mode and `forge fuzz`, only fuzz and invariant tests are runnable.
        let fuzz_engine_only = self.mcr.tcfg.fuzz_only || self.mcr.tcfg.showmap.is_some();
        let test_matcher = self.test_matcher();
        let generated_symbolic_regression =
            is_generated_symbolic_regression_contract(&self.contract.abi);
        suite.blocked_tests = selected
            .iter()
            .filter(|func| {
                !fuzz_engine_only
                    || matches!(
                        test_matcher.test_function_kind(
                            self.name,
                            func,
                            generated_symbolic_regression
                        ),
                        TestFunctionKind::FuzzTest { .. } | TestFunctionKind::InvariantTest
                    )
            })
            .map(|func| func.signature())
            .filter(|signature| !suite.test_results.contains_key(signature))
            .collect();
        suite
    }
}

/// Executes a single test function, returning a [`TestResult`].
struct FunctionRunner<'a, FEN: FoundryEvmNetwork> {
    /// The function-level configuration.
    tcfg: Cow<'a, TestRunnerConfig<FEN>>,
    /// The EVM executor.
    executor: Cow<'a, Executor<FEN>>,
    /// The parent runner.
    cr: &'a ContractRunner<'a, FEN>,
    /// The address of the test contract.
    address: Address,
    /// The test setup result.
    setup: &'a TestSetup,
    /// Setup storage observations, extended by function-specific setup without changing siblings.
    fuzz_storage: Cow<'a, SetupStorage>,
    /// The test result. Returned after running the test.
    result: TestResult,
}

/// A replayed and shrunk invariant counterexample.
struct ReplayedInvariantSequence {
    call_sequence: Vec<BaseCounterExample>,
    artifact: Option<SymbolicArtifactRef>,
    minimization: Option<SymbolicCounterexampleMinimization>,
    fork_block_number: Option<u64>,
    /// Failure reasons of replaying the original and the minimized sequence.
    reasons: Option<SequenceReasons>,
}

/// An invariant failure confirmed while solving a captured fuzz frontier.
struct ConfirmedFrontierInvariantFailure {
    invariant_idx: usize,
    call_sequence: Vec<BasicTxDetails>,
    replay: CheckSequenceOutcome,
}

/// A stateful call sequence replay target shared by symbolic minimization and failure checks.
#[derive(Clone, Copy)]
struct SequenceReplay<'a> {
    invariant_config: &'a InvariantConfig,
    invariant_contract: &'a InvariantContract<'a>,
    target_invariant: &'a Function,
    assertion_failure: bool,
    storage: &'a [SymbolicStorageAssignment],
    inductive_prestate: Option<&'a SymbolicInductivePrestate>,
    inductive_step: bool,
    campaign_failure: Option<(CheckSequenceFailureSite, &'a RawFailure)>,
    /// Invariants that the campaign did not check after any call of the failing sequence.
    unchecked_invariants: &'a [String],
    /// When shrinking the failure must stop, for a timed campaign.
    shrink_deadline: Option<Instant>,
}

/// Metadata for the symbolic artifact persisted with a replayed invariant sequence.
struct SequenceArtifactSpec<'a> {
    file_name: &'a str,
    fail_on_revert: bool,
    failure: Option<SymbolicInvariantArtifactFailure>,
    inductive_phase: Option<SymbolicInductivePhase>,
}

/// Failure reasons of replaying an original sequence and its minimized form.
type SequenceReasons = (Option<String>, Option<String>);

/// How to report a failing invariant sequence, see
/// [`FunctionRunner::minimize_invariant_sequence`].
enum SequenceMinimization {
    /// The minimized sequence, with the failure reasons of the original and the minimized
    /// sequence.
    Minimized(MinimizedSequence, SequenceReasons),
    /// Replaying the original or the minimized sequence did not reproduce the campaign's failure,
    /// so replays cannot tell whether a smaller sequence preserves it.
    KeepOriginal,
    /// Leave the original sequence to the shrinker that removes calls, within the shrink budget.
    RemoveCalls,
}

/// Returns the reason to show for a minimized sequence, whose values can differ from the
/// campaign's: the minimized replay's reason when replaying the original sequence reproduced the
/// campaign reason, otherwise the campaign reason.
fn minimized_reason(campaign: Option<String>, reasons: Option<SequenceReasons>) -> Option<String> {
    match reasons {
        Some((original, minimized)) if original == campaign => minimized,
        _ => campaign,
    }
}

/// Returns `true` if two sequence replays failed in the same way at the same site.
///
/// Reasons are not compared because assertion messages embed the values being minimized.
fn same_sequence_failure(actual: &CheckSequenceOutcome, expected: &CheckSequenceOutcome) -> bool {
    actual.replayed_entirely == expected.replayed_entirely
        && actual.failure_identity.is_some()
        && actual.failure_identity == expected.failure_identity
        && actual.failure_site == expected.failure_site
        && actual.sequence_assertion_failure == expected.sequence_assertion_failure
}

impl<'a, FEN: FoundryEvmNetwork> Deref for FunctionRunner<'a, FEN> {
    type Target = Cow<'a, TestRunnerConfig<FEN>>;

    #[inline(always)]
    fn deref(&self) -> &Self::Target {
        &self.tcfg
    }
}

impl<'a, FEN: FoundryEvmNetwork> FunctionRunner<'a, FEN> {
    fn new(cr: &'a ContractRunner<'a, FEN>, setup: &'a TestSetup) -> Self {
        Self {
            tcfg: Cow::Borrowed(cr.tcfg.as_ref()),
            executor: Cow::Borrowed(&cr.executor),
            cr,
            address: setup.address,
            setup,
            fuzz_storage: Cow::Borrowed(&setup.fuzz_storage),
            result: TestResult::new(setup),
        }
    }

    const fn revert_decoder(&self) -> &'a RevertDecoder {
        &self.cr.mcr.revert_decoder
    }

    /// Creates the progress bar for a fuzz or invariant campaign, if progress is shown.
    fn fuzz_progress(
        &self,
        test_name: &str,
        timeout: Option<u32>,
        runs: u32,
    ) -> Option<indicatif::ProgressBar> {
        self.cr.progress?.inner.lock().start_fuzz_progress(self.cr.name, test_name, timeout, runs)
    }

    fn fuzz_minimize_target_id(&self, test_name: &str) -> String {
        let network = self
            .cr
            .mcr
            .tcfg
            .multi_network
            .pass_network
            .as_ref()
            .map(|network| format!("{network:?}"))
            .unwrap_or_else(|| "default".to_string());
        format!("{network}:{}::{test_name}", self.cr.name)
    }

    /// Builds a symbolic counterexample artifact for this test.
    fn symbolic_artifact(
        &self,
        test_name: &str,
        kind: SymbolicCounterexampleArtifactKind,
        symbolic: &SymbolicResult,
        fail_on_revert: bool,
        calls: Vec<SymbolicCounterexampleCall>,
    ) -> SymbolicCounterexampleArtifact {
        SymbolicCounterexampleArtifact::new(
            kind,
            SymbolicCounterexampleTestIdentity {
                contract: self.cr.name.to_string(),
                test: test_name.to_string(),
            },
            symbolic,
            SymbolicCounterexampleReplaySemantics { fail_on_revert },
            calls,
        )
    }

    /// Writes `artifact` to the stable per-test path, so the latest counterexample replaces
    /// older ones, and returns a reference to it.
    fn write_symbolic_artifact(
        &self,
        file_name: &str,
        artifact: &SymbolicCounterexampleArtifact,
    ) -> Option<SymbolicArtifactRef> {
        let dir = self
            .config
            .cache_path
            .join("symbolic")
            .join(sanitize_symbolic_artifact_component(self.cr.name));
        let path = dir.join(symbolic_artifact_file_name(self.cr.name, file_name, artifact.kind));
        if let Err(err) = foundry_common::fs::create_dir_all(&dir) {
            tracing::error!(%err, path = %dir.display(), "Failed to create symbolic artifact dir");
            return None;
        }
        if let Err(err) = foundry_common::fs::write_json_file(&path, artifact) {
            tracing::error!(%err, path = %path.display(), "Failed to write symbolic artifact");
            return None;
        }
        Some(SymbolicArtifactRef::new(path))
    }

    /// Persists a replay-confirmed stateful counterexample as a sequence artifact.
    #[expect(clippy::too_many_arguments)]
    fn persist_sequence_artifact(
        &self,
        test_name: &str,
        file_name: &str,
        calls: Vec<SymbolicCounterexampleCall>,
        fail_on_revert: bool,
        storage: &[SymbolicStorageAssignment],
        inductive_prestate: Option<&SymbolicInductivePrestate>,
        failure: Option<SymbolicInvariantArtifactFailure>,
        inductive_phase: Option<SymbolicInductivePhase>,
    ) -> Option<SymbolicArtifactRef> {
        if calls.is_empty() || (!self.config.symbolic.enabled && !self.config.symbolic.inductive) {
            return None;
        }
        let symbolic = SymbolicResult::incomplete(
            &self.config.symbolic,
            SymbolicStopReason::Error,
            "concrete replay confirmed stateful counterexample",
            SymbolicStats::default(),
            SymbolicReplayMetadata::confirmed(),
            SymbolicCallTrace::none(),
            None,
        );
        let mut artifact = self.symbolic_artifact(
            test_name,
            SymbolicCounterexampleArtifactKind::Sequence,
            &symbolic,
            fail_on_revert,
            calls,
        );
        if !storage.is_empty() {
            artifact = artifact.with_storage(storage.to_vec());
        }
        if let Some(prestate) = inductive_prestate {
            artifact = artifact.with_inductive_prestate(prestate.clone());
        }
        if let Some(failure) = failure {
            artifact = artifact.with_invariant_failure(failure);
        }
        if let Some(phase) = inductive_phase {
            artifact = artifact.with_inductive_phase(phase);
        }
        self.write_symbolic_artifact(file_name, &artifact)
    }

    /// Converts a counterexample sequence into artifact calls.
    fn sequence_calls(
        &self,
        call_sequence: &[BaseCounterExample],
    ) -> Vec<SymbolicCounterexampleCall> {
        call_sequence
            .iter()
            .map(|counterexample| {
                SymbolicCounterexampleCall::from_base_counterexample(
                    counterexample,
                    CALLER,
                    self.address,
                )
            })
            .collect()
    }

    /// Replays a single call with its failure identity recorded and checks that it fails, the
    /// same way as `expected_identity` when given, see [`RawCallResult::failure_identity`]. A
    /// replay that runs out of gas only counts when it does so at the modeled memory halt. The
    /// replay is cancelled at `deadline`, if set.
    fn replay_confirmed_symbolic_single_call(
        &self,
        call: &SymbolicCounterexampleCall,
        expected_identity: Option<B256>,
        memory_halt_pc: Option<usize>,
        deadline: Option<Instant>,
    ) -> Result<(RawCallResult<FEN>, Option<String>), String> {
        let mut executor = self
            .clone_single_call_replay_executor(&call.svm_returns, &call.random_returns, &[])
            .map_err(|err| err.to_string())?;
        if let Some(deadline) = deadline {
            executor.inspector_mut().set_execution_deadline(self.tcfg.early_exit.clone(), deadline);
        }
        executor.inspector_mut().collect_failure_identity(true);
        let raw = execute_tx(&mut executor, &call.to_basic_tx_details())
            .map_err(|err| err.to_string())?;
        if symbolic_replay_diverged(&raw) {
            return Err("candidate replay diverged from the recorded values".to_string());
        }
        if replay_ran_out_of_gas(&raw)
            && !memory_halt_pc.is_some_and(|pc| {
                replayed_memory_halt(&raw, executor.evm_env().version.memory_limit, pc)
            })
        {
            return Err("candidate replay ran out of gas".to_string());
        }
        if executor.is_raw_call_success(self.address, Cow::Borrowed(&raw.state_changeset), &raw) {
            return Err("candidate replay succeeded".to_string());
        }
        if let Some(reason) = raw.skip_reason() {
            return Err(format!("vm.skip during concrete replay: {reason}"));
        }

        if expected_identity.is_some_and(|expected| raw.failure_identity != Some(expected)) {
            return Err("candidate replay failed a different way".to_string());
        }
        let reason = (raw.reverted || raw.exit_reason.is_some_and(|reason| !reason.is_success()))
            .then(|| self.revert_decoder().decode(&raw.result, raw.exit_reason));
        Ok((raw, reason))
    }

    /// Replays `calldata` on the test contract and returns whether it ran out of gas at `pc` on a
    /// memory access beyond `memory_limit`.
    fn replays_memory_halt(
        &self,
        calldata: &Bytes,
        svm_returns: &[Bytes],
        random_returns: &[Bytes],
        storage: &[SymbolicStorageAssignment],
        pc: usize,
    ) -> bool {
        let Ok(mut executor) =
            self.clone_single_call_replay_executor(svm_returns, random_returns, storage)
        else {
            return false;
        };
        executor.inspector_mut().collect_failure_identity(true);
        let memory_limit = executor.evm_env().version.memory_limit;
        executor
            .call_raw(self.sender, self.address, calldata.clone(), U256::ZERO)
            .is_ok_and(|raw| replayed_memory_halt(&raw, memory_limit, pc))
    }

    /// Shrinks and replays a failing invariant call sequence, persisting the confirmed
    /// counterexample as a symbolic artifact.
    #[expect(clippy::too_many_arguments)]
    fn replay_invariant_error_sequence(
        &mut self,
        replay: SequenceReplay<'_>,
        original_calls: &[BasicTxDetails],
        inner_sequence: Option<Vec<Option<BasicTxDetails>>>,
        identified_contracts: &ContractsByAddress,
        current_settings: &InvariantSettings,
        artifact: SequenceArtifactSpec<'_>,
        progress: Option<&indicatif::ProgressBar>,
        position: Option<(usize, usize)>,
    ) -> Result<ReplayedInvariantSequence> {
        reset_shrink_progress(
            replay.invariant_config,
            progress,
            &replay.target_invariant.name,
            position,
        );
        let mut replay_config = replay.invariant_config.clone();
        let (minimization, reasons) = match self.minimize_invariant_sequence(
            replay,
            original_calls,
            identified_contracts,
            current_settings,
            progress,
        ) {
            SequenceMinimization::Minimized(minimization, reasons) => {
                (Some(minimization), Some(reasons))
            }
            SequenceMinimization::KeepOriginal => {
                replay_config.shrink_run_limit = 0;
                (None, None)
            }
            SequenceMinimization::RemoveCalls => (None, None),
        };
        let minimized_txes;
        let replay_calls = if let Some(minimization) = &minimization {
            minimized_txes = minimization
                .minimized_calls
                .iter()
                .map(SymbolicCounterexampleCall::to_basic_tx_details)
                .collect::<Vec<_>>();
            replay_config.shrink_run_limit = 0;
            minimized_txes.as_slice()
        } else {
            original_calls
        };

        let ReplayErrorResult { counterexample_sequence: call_sequence, fork_block_number, .. } =
            self.replay_error(
                replay_config,
                self.clone_executor_for_replay(replay)?,
                replay_calls,
                inner_sequence,
                replay.assertion_failure,
                None,
                &[],
                replay.invariant_contract,
                replay.target_invariant,
                identified_contracts,
                progress,
                replay.shrink_deadline,
                position,
            )?;

        let test_name = replay.target_invariant.signature();
        let calls = self.sequence_calls(&call_sequence);
        let (artifact_ref, minimization) = match minimization {
            None => (
                self.persist_sequence_artifact(
                    &test_name,
                    artifact.file_name,
                    calls,
                    artifact.fail_on_revert,
                    replay.storage,
                    replay.inductive_prestate,
                    artifact.failure,
                    artifact.inductive_phase,
                ),
                None,
            ),
            Some(minimization) => {
                let original = self.persist_sequence_artifact(
                    &test_name,
                    &format!("original__{}", artifact.file_name),
                    minimization.original_calls.clone(),
                    artifact.fail_on_revert,
                    replay.storage,
                    replay.inductive_prestate,
                    artifact.failure.clone(),
                    artifact.inductive_phase,
                );
                let minimized = self.persist_sequence_artifact(
                    &test_name,
                    artifact.file_name,
                    calls,
                    artifact.fail_on_revert,
                    replay.storage,
                    replay.inductive_prestate,
                    artifact.failure,
                    artifact.inductive_phase,
                );
                // Schema v1 cannot persist an empty sequence; retain the confirmed original
                // artifact.
                let primary = if call_sequence.is_empty() { &original } else { &minimized };
                let primary = primary.clone();
                let metadata = original.zip(minimized).map(|(original, minimized)| {
                    SymbolicCounterexampleMinimization::new(
                        original,
                        minimized,
                        minimization.attempts,
                        minimization.accepted,
                        minimization.original_calldata_bytes(),
                        minimization.minimized_calldata_bytes(),
                    )
                    .with_sequence_lengths(
                        minimization.original_calls.len(),
                        minimization.minimized_calls.len(),
                    )
                });
                (primary, metadata)
            }
        };

        Ok(ReplayedInvariantSequence {
            call_sequence,
            artifact: artifact_ref,
            minimization,
            fork_block_number,
            reasons,
        })
    }

    /// Shrinks and replays a failing call sequence, collecting logs, traces and coverage into
    /// the test result. Returns the counterexample, the terminal check outcome when shrinking
    /// re-checked the sequence, and the fork block number.
    #[expect(clippy::too_many_arguments)]
    fn replay_error(
        &mut self,
        config: InvariantConfig,
        executor: Executor<FEN>,
        calls: &[BasicTxDetails],
        inner_sequence: Option<Vec<Option<BasicTxDetails>>>,
        expect_assertion_failure: bool,
        target_value: Option<I256>,
        targets: &[Address],
        invariant_contract: &InvariantContract<'_>,
        target_invariant: &Function,
        identified_contracts: &ContractsByAddress,
        progress: Option<&indicatif::ProgressBar>,
        shrink_deadline: Option<Instant>,
        position: Option<(usize, usize)>,
    ) -> Result<ReplayErrorResult> {
        replay_error(
            config,
            executor,
            calls,
            inner_sequence,
            expect_assertion_failure,
            target_value.is_none().then(|| self.revert_decoder()),
            target_value,
            targets,
            invariant_contract,
            target_invariant,
            &self.cr.mcr.known_contracts,
            identified_contracts.clone(),
            &mut self.result.logs.execution,
            &mut self.result.traces,
            &mut self.result.debug_bytecodes,
            &mut self.result.line_coverage,
            &mut self.result.deprecated_cheatcodes,
            progress,
            &self.tcfg.early_exit,
            shrink_deadline,
            position,
        )
    }

    /// Minimizes the calls, arguments, senders and values of a failing sequence.
    ///
    /// Without a shrink budget, calls, or the campaign's failure to compare with, such as for
    /// persisted failures, the sequence is not replayed here. It is kept as is when replaying it
    /// or its minimized form does not reproduce the campaign's failure, and left to the shrinker
    /// that removes calls when the failure cannot be identified.
    fn minimize_invariant_sequence(
        &self,
        replay: SequenceReplay<'_>,
        calls: &[BasicTxDetails],
        identified_contracts: &ContractsByAddress,
        current_settings: &InvariantSettings,
        progress: Option<&indicatif::ProgressBar>,
    ) -> SequenceMinimization {
        let Some((campaign_site, campaign_failure)) = replay.campaign_failure else {
            return SequenceMinimization::RemoveCalls;
        };
        // With the shrink budget spent, skip the replays that set up and confirm minimization.
        if replay.invariant_config.shrink_run_limit == 0
            || calls.is_empty()
            || deadline_passed(replay.shrink_deadline)
        {
            return SequenceMinimization::RemoveCalls;
        }

        let original_calls = self.sequence_calls(&base_counterexamples(
            calls,
            identified_contracts,
            replay.invariant_config.show_solidity,
        ));
        let Ok(mut executor) = self.clone_executor_for_replay(replay) else {
            return SequenceMinimization::KeepOriginal;
        };
        // Candidate replays must not add steps to the debugger's recording.
        executor.inspector_mut().debug_recorder = None;
        if let Some(deadline) = replay.shrink_deadline {
            executor.inspector_mut().set_execution_deadline(self.tcfg.early_exit.clone(), deadline);
        }
        let mut checked_executor = executor.clone();
        let candidate_replay = |executor, between_calls| {
            CandidateReplay::new(
                executor,
                replay.invariant_contract.address,
                replay.target_invariant.selector().into(),
                CheckSequenceOptions {
                    accumulate_warp_roll: false,
                    fail_on_revert: replay.invariant_config.fail_on_revert,
                    expect_assertion_failure: replay.assertion_failure,
                    call_after_invariant: replay.invariant_contract.call_after_invariant,
                    rd: Some(self.revert_decoder()),
                },
                campaign_site,
                between_calls,
                replay.invariant_config.check_interval != 0,
            )
        };
        let mut candidates = candidate_replay(&mut executor, Vec::new());
        // The campaign checks every invariant between calls, unless its `check_interval` is 0, and
        // after the last call, and these checks can have effects outside the EVM too. Replaying
        // them costs a call per invariant and sequence call, so only the original and the
        // candidates that preserve the failure without them replay them. Invariants that the
        // campaign did not check after any call of the sequence are left out. The replay also runs
        // checks the campaign skips, such as after every call for any other interval, after
        // reverted calls, and of invariants that broke during the sequence, which can only reject
        // more candidates or leave the original to call removal.
        let mut checked = candidate_replay(
            &mut checked_executor,
            (0..replay.invariant_contract.invariant_fns.len())
                .filter(|&idx| {
                    let name = &replay.invariant_contract.invariant_fns[idx].0.name;
                    !replay.unchecked_invariants.contains(name)
                })
                .map(|idx| replay.invariant_contract.invariant_calldata(idx))
                .collect(),
        );
        let replay_sequence = |candidates: &mut CandidateReplay<'_, FEN>,
                               calls: &[SymbolicCounterexampleCall]| {
            let txes = calls.iter().map(SymbolicCounterexampleCall::to_basic_tx_details).collect();
            candidates.check(txes).ok().filter(|outcome| !outcome.success)
        };
        let expected = replay_sequence(&mut checked, &original_calls);
        // A replay that skipped effects outside the EVM, such as `vm.setEnv` or `vm.unixTime`, can
        // read state the campaign left behind, fail elsewhere, or pass, so only call removal
        // applies, as without minimization.
        if checked.skipped_host_effects {
            return SequenceMinimization::RemoveCalls;
        }
        let Some(expected) = expected else {
            return SequenceMinimization::KeepOriginal;
        };
        // Reproducing some failure is insufficient: it must be the campaign's failure, which the
        // provenance in the raw failure tells apart from other failures with the same outcome.
        if expected.failure_site != Some(campaign_site) {
            // The campaign stops checking an invariant once it breaks, but replays check it, so
            // a later `afterInvariant` failure can replay as that earlier failure. Call removal
            // finds the hook failure, as without minimization.
            if matches!(campaign_site, CheckSequenceFailureSite::AfterInvariant { .. }) {
                return SequenceMinimization::RemoveCalls;
            }
            return SequenceMinimization::KeepOriginal;
        }
        // The failure is unidentified after a snapshot restore as well.
        if expected.failure_identity.is_none() {
            return SequenceMinimization::RemoveCalls;
        }
        if expected.raw_failure.as_ref() != Some(campaign_failure) {
            return SequenceMinimization::KeepOriginal;
        }
        let mut replay_candidate = |candidate: &[SymbolicCounterexampleCall]| {
            let actual = replay_sequence(&mut candidates, candidate)
                .filter(|actual| same_sequence_failure(actual, &expected))?;
            // With one call and one invariant, the checked replay skips the checks before the first
            // call and the invariant's own check before the final checks, so it would repeat this
            // one.
            if candidate.len() == 1 && replay.invariant_contract.invariant_fns.len() == 1 {
                return Some(actual);
            }
            replay_sequence(&mut checked, candidate)
                .filter(|actual| same_sequence_failure(actual, &expected))
        };
        let cancelled = || candidates_cancelled(&self.tcfg.early_exit, replay.shrink_deadline);
        // How many candidate replays preserved the failure and were not cancelled, and the reason
        // of the last one.
        let mut preserved = (0, None);
        let preserves = |candidate: &[SymbolicCounterexampleCall]| {
            if self.tcfg.early_exit.should_stop() {
                return false;
            }
            if let Some(progress) = progress {
                progress.inc(1);
            }
            let Some(outcome) = replay_candidate(candidate).filter(|_| !cancelled()) else {
                return false;
            };
            preserved = (preserved.0 + 1, Some(outcome.reason));
            true
        };

        let minimization = minimize_sequence_counterexample(
            &original_calls,
            &self.symbolic_sequence_sender_candidates(current_settings),
            replay.invariant_config.shrink_run_limit as usize,
            replay.shrink_deadline,
            preserves,
        )
        .expect("the sequence has calls");
        // A cancelled replay cannot confirm the minimized form.
        let confirmed = (!cancelled())
            .then(|| replay_candidate(&minimization.minimized_calls))
            .flatten()
            .filter(|_| !cancelled())
            .map(|outcome| outcome.reason);
        // Every accepted candidate was confirmed before replays were cancelled, so a minimization
        // that accepted one is then kept with the reason of its last accepted replay, without the
        // confirming replay. One that accepted none leaves the original sequence as the only
        // artifact. The last preserving replay is the last accepted one unless the minimizer
        // rejected a replay at the deadline.
        let (preserved_count, last_reason) = preserved;
        let last_accepted =
            last_reason.filter(|_| cancelled() && preserved_count == minimization.accepted);
        let Some(reason) = confirmed.or(last_accepted) else {
            return SequenceMinimization::KeepOriginal;
        };
        SequenceMinimization::Minimized(minimization, (expected.reason, reason))
    }

    fn symbolic_sequence_sender_candidates(
        &self,
        current_settings: &InvariantSettings,
    ) -> Vec<Address> {
        let mut candidates = if current_settings.target_senders.is_empty() {
            vec![self.sender, CALLER, address!("0x0000000000000000000000000000000000000100")]
        } else {
            current_settings.target_senders.clone()
        };

        candidates.retain(|sender| {
            !current_settings.excluded_senders.contains(sender)
                && (current_settings.target_senders.is_empty()
                    || current_settings.target_senders.contains(sender))
        });
        candidates.sort_unstable();
        candidates.dedup();
        candidates
    }

    /// Verifies concretely on `revm` that the pre-state (and any intermediate states for
    /// `k > 1`) of an inductive-step counterexample satisfies the target invariant predicate.
    fn verify_inductive_prestate(
        &self,
        replay: SequenceReplay<'_>,
        calls: &[SymbolicCounterexampleCall],
    ) -> Result<(), &'static str> {
        let pre_executor = self
            .clone_executor_with_inductive_prestate(replay.storage, replay.inductive_prestate)
            .map_err(|_| "failed to apply inductive pre-state")?;
        let pre_outcome = check_sequence(
            pre_executor.clone(),
            &[],
            &[],
            replay.invariant_contract.address,
            replay.target_invariant.selector().into(),
            CheckSequenceOptions {
                accumulate_warp_roll: false,
                fail_on_revert: false,
                expect_assertion_failure: false,
                call_after_invariant: false,
                rd: Some(self.revert_decoder()),
            },
        )
        .map_err(|_| "inductive counterexample pre-state check errored")?;
        if !pre_outcome.success {
            return Err("inductive counterexample pre-state did not satisfy invariant");
        }

        if calls.len() > 1 {
            let txes = calls
                .iter()
                .map(SymbolicCounterexampleCall::to_basic_tx_details)
                .collect::<Vec<_>>();
            for prefix_len in 1..txes.len() {
                let sequence = (0..prefix_len).collect::<Vec<_>>();
                let outcome = check_sequence(
                    pre_executor.clone(),
                    &txes[..prefix_len],
                    &sequence,
                    replay.invariant_contract.address,
                    replay.target_invariant.selector().into(),
                    CheckSequenceOptions {
                        accumulate_warp_roll: false,
                        fail_on_revert: true,
                        expect_assertion_failure: false,
                        call_after_invariant: false,
                        rd: Some(self.revert_decoder()),
                    },
                )
                .map_err(|_| "inductive counterexample intermediate check errored")?;
                if !outcome.success {
                    return Err(
                        "inductive counterexample intermediate state did not satisfy invariant",
                    );
                }
            }
        }
        Ok(())
    }

    /// Replays `calls` concretely and returns the outcome if the sequence still fails, with the
    /// provenance of the failing call.
    fn symbolic_sequence_failure(
        &self,
        replay: SequenceReplay<'_>,
        calls: &[SymbolicCounterexampleCall],
    ) -> Option<CheckSequenceOutcome> {
        let txes =
            calls.iter().map(SymbolicCounterexampleCall::to_basic_tx_details).collect::<Vec<_>>();
        let sequence = (0..txes.len()).collect::<Vec<_>>();
        let mut executor = self.clone_executor_for_replay(replay).ok()?;
        executor.inspector_mut().collect_failure_provenance(true);
        if let Some(deadline) = replay.shrink_deadline {
            executor.inspector_mut().set_execution_deadline(self.tcfg.early_exit.clone(), deadline);
        }
        let outcome = check_sequence(
            executor,
            &txes,
            &sequence,
            replay.invariant_contract.address,
            replay.target_invariant.selector().into(),
            CheckSequenceOptions {
                accumulate_warp_roll: false,
                fail_on_revert: replay.invariant_config.fail_on_revert,
                expect_assertion_failure: replay.assertion_failure,
                call_after_invariant: replay.invariant_contract.call_after_invariant,
                rd: Some(self.revert_decoder()),
            },
        )
        .ok()?;
        (!outcome.success).then_some(outcome)
    }

    /// Converts a persisted counterexample into transactions (applying `show_solidity` in
    /// place) and replays it through `check_sequence`.
    fn replay_persisted_call_sequence(
        &self,
        invariant_contract: &InvariantContract<'_>,
        call_sequence: &mut [BaseCounterExample],
        expect_assertion_failure: bool,
        storage: &[SymbolicStorageAssignment],
    ) -> Result<(Vec<BasicTxDetails>, CheckSequenceOutcome)> {
        let config = &self.config.invariant;
        let txes = base_counterexamples_to_txes(call_sequence, config.show_solidity);
        // Replay the whole persisted sequence: it was produced under the depth of an earlier run,
        // and cutting it to the current depth would turn a still-failing sequence into a pass.
        let sequence = (0..txes.len()).collect::<Vec<_>>();
        let outcome = check_sequence(
            self.clone_executor_with_symbolic_storage(storage)?,
            &txes,
            &sequence,
            invariant_contract.address,
            invariant_contract.anchor().selector().into(),
            CheckSequenceOptions {
                accumulate_warp_roll: config.has_delay(),
                fail_on_revert: config.fail_on_revert,
                expect_assertion_failure,
                call_after_invariant: invariant_contract.call_after_invariant,
                rd: Some(self.revert_decoder()),
            },
        )?;
        Ok((txes, outcome))
    }

    /// Replays persisted handler-side assertion bugs. A file is kept only if the anchor still
    /// asserts at the same `(reverter, selector)` site; stale files (anchor no longer asserts,
    /// asserts at a different site, or earlier call asserts) are deleted in place.
    fn replay_persisted_handler_failures(
        &self,
        handlers_dir: &Path,
        current_settings: &InvariantSettings,
    ) -> (HandlerFailureMap, SymbolicHandlerStorageMap) {
        let mut replayed = HandlerFailureMap::new();
        let mut replayed_storage = SymbolicHandlerStorageMap::default();
        let entries = match std::fs::read_dir(handlers_dir) {
            Ok(entries) => entries,
            Err(err) => {
                if err.kind() != std::io::ErrorKind::NotFound {
                    error!(%err, "Failed to read handler failure dir");
                }
                return (replayed, replayed_storage);
            }
        };
        let config = &self.config.invariant;
        let mut replayed_canonical_files = std::collections::HashSet::<PathBuf>::new();
        let mut legacy_files = Vec::new();
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|s| s.to_str()) != Some("json") {
                continue;
            }
            let Some(InvariantPersistedFailure {
                mut call_sequence,
                storage,
                failure_site,
                fingerprint_provenance,
                fork_block_number,
                ..
            }) = persisted_call_sequence(&path, current_settings)
            else {
                continue;
            };
            if call_sequence.is_empty() {
                let _ = std::fs::remove_file(&path);
                continue;
            }
            // Keep files that `forge fuzz replay` cannot judge because the fork block changed.
            let keep_stale = self.cr.mcr.tcfg.fuzz_failure_replay
                && warn_fork_block_mismatch(
                    path.display(),
                    fork_block_number,
                    self.setup.fork_block_number,
                );
            let expected_site = failure_site.and_then(|site| match site {
                SymbolicInvariantFailureSite::SequenceCall { target, selector, fingerprint } => {
                    Some((target, selector, fingerprint))
                }
                _ => None,
            });
            let edge_fingerprinted =
                expected_site.is_some_and(|(target, selector, fingerprint)| {
                    fingerprint != handler_edge_fingerprint(None, target, selector)
                });
            let txes = base_counterexamples_to_txes(&mut call_sequence, config.show_solidity);
            let sequence = (0..txes.len()).collect::<Vec<_>>();
            let mut replay_executor = match self.clone_executor_with_symbolic_storage(&storage) {
                Ok(executor) => executor,
                Err(err) => {
                    error!(%err, "Failed to apply symbolic storage for handler-side assertion replay");
                    continue;
                }
            };
            if let Some(provenance) = fingerprint_provenance {
                replay_executor
                    .inspector_mut()
                    .collect_edge_coverage_with_edge_config(provenance.edge_config());
            }
            match replay_handler_failure_sequence(
                replay_executor,
                &txes,
                &sequence,
                config.has_delay(),
                Some(self.revert_decoder()),
            ) {
                Ok(outcome) if outcome.anchor_asserted => {
                    let _ = sh_warn!(
                        "Replayed handler-side assertion bug from {path:?}. \nRun `forge clean` or remove file to ignore."
                    );
                    if let Some((target, selector, _)) = expected_site {
                        let canonical_handler = target == outcome.handler_target;
                        let legacy_handler = target == outcome.reverter;
                        let different_handler =
                            (!canonical_handler && !legacy_handler) || selector != outcome.selector;
                        // The same handler still asserts, so keep the failure even if its edge
                        // fingerprint changed, as it does when the handler is recompiled with
                        // other metadata. It is persisted again with the new fingerprint.
                        if different_handler {
                            if !keep_stale {
                                let _ = std::fs::remove_file(&path);
                            }
                            continue;
                        }
                        if canonical_handler {
                            replayed_canonical_files.insert(path);
                        } else {
                            legacy_files.push((
                                path,
                                handler_failure_file(
                                    handlers_dir,
                                    outcome.handler_target,
                                    outcome.selector,
                                ),
                            ));
                        }
                    }
                    // Legacy edge fingerprints have no reproducible provenance. Retain their
                    // identity after the handler site reproduces instead of replacing or deleting
                    // them based on an unverifiable fingerprint.
                    let fingerprint = if edge_fingerprinted && fingerprint_provenance.is_none() {
                        expected_site.expect("edge fingerprint has a site").2
                    } else {
                        outcome.anchor_fingerprint
                    };
                    let failure = HandlerAssertionFailure::from_replayed_sequence(
                        txes,
                        outcome.handler_target,
                        outcome.selector,
                        fingerprint,
                        outcome.revert_reason.unwrap_or_default(),
                    );
                    let site = (failure.reverter, failure.selector);
                    // On collision keep the shorter reproducer.
                    let already_shorter = replayed
                        .get(&site)
                        .and_then(InvariantFuzzError::as_handler_assertion)
                        .is_some_and(|existing| {
                            existing.call_sequence.len() <= failure.call_sequence.len()
                        });
                    if !already_shorter {
                        replayed_storage.insert(
                            (failure.reverter, failure.selector, failure.edge_fingerprint),
                            SymbolicHandlerReplayStorage {
                                call_sequence: failure.call_sequence.clone(),
                                assignments: storage,
                                fingerprint_provenance,
                            },
                        );
                        replayed.insert(site, InvariantFuzzError::HandlerAssertion(failure));
                    }
                }
                // Stale: anchor doesn't assert or earlier call asserts.
                Ok(_) => {
                    if !keep_stale {
                        let _ = std::fs::remove_file(&path);
                    }
                }
                Err(err) => {
                    error!(%err, "Failed to replay handler-side assertion bug");
                }
            }
        }
        // A legacy symbolic handler identity is removed only after its canonical replacement has
        // itself replayed successfully. This keeps migration safe across interrupted/failed writes
        // and independent of directory iteration order.
        for (legacy, canonical) in legacy_files {
            if replayed_canonical_files.contains(&canonical) {
                let _ = std::fs::remove_file(legacy);
            }
        }
        (replayed, replayed_storage)
    }

    /// Configures this runner with the inline configuration for the contract.
    fn apply_function_inline_config(&mut self, func: &Function) -> Result<()> {
        if self.inline_config.contains_function(self.cr.name, &func.name) {
            let new_config = Arc::new(self.cr.inline_config(Some(func))?);
            self.tcfg.to_mut().reconfigure_with(new_config);
            self.tcfg.configure_executor(self.executor.to_mut());
        }
        Ok(())
    }

    #[expect(clippy::too_many_arguments)]
    fn run(
        mut self,
        func: &Function,
        invariants: &[&Function],
        shared_invariant_namespace: bool,
        kind: TestFunctionKind,
        call_after_invariant: bool,
        identified_contracts: Option<&ContractsByAddress>,
        symbolic_suite_bucket: Option<&SymbolicInvariantSuiteBucket<'_>>,
    ) -> TestResult {
        if let Err(e) = self.apply_function_inline_config(func) {
            self.result.single_fail(Some(e.to_string()));
            return self.result;
        }
        let kind = effective_test_function_kind(kind, &self.config, func);

        // In showmap replay mode and `forge fuzz`, only fuzz/invariant tests are runnable.
        if (self.cr.mcr.tcfg.showmap.is_some() || self.cr.mcr.tcfg.fuzz_only)
            && matches!(
                kind,
                TestFunctionKind::UnitTest { .. }
                    | TestFunctionKind::TableTest
                    | TestFunctionKind::SymbolicTest
            )
        {
            if let Some(showmap) = self.cr.mcr.tcfg.showmap.as_ref() {
                let mode = if showmap.emit_files { "showmap" } else { "replay" };
                self.result.replay_skip(format!("not runnable in {mode} mode"));
            } else if self.cr.mcr.tcfg.fuzz_failure_replay {
                self.result
                    .single_skip(SkipReason(Some("not runnable in replay mode".to_string())));
            } else {
                self.result.single_skip(SkipReason(Some("not runnable in fuzz mode".to_string())));
            }
            return self.result;
        }

        if self.evm_opts.deny_native_value
            && (kind.is_symbolic_test()
                || (kind.is_invariant_test()
                    && (self.config.symbolic.enabled || self.config.symbolic.inductive)
                    && !is_optimization_invariant(func)))
        {
            self.result.single_fail(Some(
                "deny_tempo_native_value (--tempo.deny-native-value) is not supported with \
                 symbolic execution"
                    .into(),
            ));
            return self.result;
        }

        match kind {
            TestFunctionKind::UnitTest { .. } => self.run_unit_test(func),
            TestFunctionKind::FuzzTest { .. } => self.run_fuzz_test(func),
            TestFunctionKind::TableTest => self.run_table_test(func),
            TestFunctionKind::SymbolicTest => self.run_symbolic_test(func),
            TestFunctionKind::InvariantTest => {
                let fail_on_revert_for = |f: &Function| {
                    if self.inline_config.contains_function(self.cr.name, &f.name)
                        && let Ok(config) = self.cr.inline_config(Some(f))
                    {
                        return config.invariant.fail_on_revert;
                    }
                    self.config.invariant.fail_on_revert
                };
                let invariant_fns: Vec<_> =
                    invariants.iter().copied().map(|f| (f, fail_on_revert_for(f))).collect();
                self.run_invariant_test(
                    func,
                    invariant_fns,
                    shared_invariant_namespace,
                    call_after_invariant,
                    identified_contracts.unwrap(),
                    symbolic_suite_bucket,
                )
            }
            _ => unreachable!(),
        }
    }

    /// Runs a single unit test.
    ///
    /// Applies before test txes (if any), runs current test and returns the `TestResult`.
    ///
    /// Before test txes are applied in order and state modifications committed to the EVM database
    /// (therefore the unit test call will be made on modified state).
    /// State modifications of before test txes and unit test function call are discarded after
    /// test ends, similar to `eth_call`.
    fn run_unit_test(mut self, func: &Function) -> TestResult {
        // Prepare unit test execution.
        if self.prepare_test(func).is_err() {
            return self.result;
        }

        // Run current unit test.
        let Ok((raw_call_result, reason)) = self.call_test(func, &[]) else {
            return self.result;
        };
        // Borrow the state: the result reads the accounts it loaded to explain a failure.
        let success = self.executor.is_raw_call_success(
            self.address,
            Cow::Borrowed(&raw_call_result.state_changeset),
            &raw_call_result,
        );
        self.result.single_result(success, reason, raw_call_result);
        self.result
    }

    /// Calls `func` on the test contract, returning the raw result and revert reason. Skipped
    /// and failed calls are recorded in the test result and returned as `Err`.
    fn call_test(
        &mut self,
        func: &Function,
        args: &[DynSolValue],
    ) -> Result<(RawCallResult<FEN>, Option<String>), ()> {
        match self.executor.call(
            self.sender,
            self.address,
            func,
            args,
            U256::ZERO,
            Some(self.revert_decoder()),
        ) {
            Ok(res) => Ok((res.raw, None)),
            Err(EvmError::Execution(err)) => Ok((err.raw, Some(err.reason))),
            Err(EvmError::Skip(reason)) => {
                self.result.single_skip(reason);
                Err(())
            }
            Err(err) => {
                self.result.single_fail(Some(err.to_string()));
                Err(())
            }
        }
    }

    /// Builds the symbolic executor input for one run of `func`.
    fn symbolic_run_input<'f>(
        &'f self,
        func: &'f Function,
        sender: Address,
        collect_success_input: bool,
        corpus_seeds: Vec<SymbolicConcreteInput>,
        branch_target: Option<SymbolicBranchTarget>,
    ) -> SymbolicRunInput<'f> {
        SymbolicRunInput {
            executor: ExecutorView::new(self.executor.as_ref())
                .with_project(
                    &self.cr.mcr.known_contracts,
                    &self.cr.mcr.fuzz_literals,
                    &self.cr.mcr.source_constants,
                )
                .with_legacy_failed_target(
                    self.executor.legacy_assertions().then_some(self.address),
                ),
            target: self.address,
            sender,
            function: func,
            value: U256::ZERO,
            ffi_enabled: self.config.ffi,
            collect_success_input,
            corpus_seeds,
            branch_target,
            fuzz_fail_on_revert: None,
        }
    }

    /// Sets the per-test corpus directory in `fuzz_config` and returns the test path name, the
    /// legacy corpus directory and the persisted failure `(dir, file)` paths.
    fn fuzz_test_paths<'f>(
        &self,
        func: &'f Function,
        fuzz_config: &mut FuzzConfig,
    ) -> (Cow<'f, str>, Option<PathBuf>, (PathBuf, PathBuf)) {
        let test_name = fuzz_test_path_name(&self.cr.contract.abi, func, fuzz_config, self.cr.name);
        let legacy_corpus_dir = legacy_fuzz_corpus_dir(
            fuzz_config.corpus.corpus_dir.as_deref(),
            self.cr.name,
            func,
            &test_name,
        );
        let failure_paths = test_paths(
            &mut fuzz_config.corpus,
            fuzz_config.failure_persist_dir.clone().unwrap(),
            self.cr.name,
            &test_name,
        );
        (test_name, legacy_corpus_dir, failure_paths)
    }

    /// Imports persisted fuzz corpus entries as symbolic path-priority hints.
    fn import_symbolic_fuzz_corpus(
        &self,
        func: &Function,
    ) -> (Vec<SymbolicConcreteInput>, Option<SymbolicCorpusSeedMetadata>) {
        let mut inputs = Vec::new();
        if !should_symbolically_import_fuzz_corpus(&self.config, func) {
            return (inputs, None);
        }

        let mut fuzz_config = self.config.fuzz.clone();
        let (_, legacy_corpus_dir, _) = self.fuzz_test_paths(func, &mut fuzz_config);
        let corpus_dir = legacy_corpus_dir.or(fuzz_config.corpus.corpus_dir);
        let limit = self.config.symbolic.corpus_seed_limit;
        let mut metadata = SymbolicCorpusSeedMetadata {
            corpus_dir: corpus_dir.clone(),
            limit,
            loaded: 0,
            skipped: 0,
            used: Vec::new(),
        };
        let Some(corpus_dir) = corpus_dir else {
            let _ = sh_warn!(
                "`--symbolic-use-fuzz-corpus` requires `--fuzz-corpus-dir` or `fuzz.corpus_dir`; \
                 running without imported corpus seeds"
            );
            return (inputs, Some(metadata));
        };
        if limit == 0 {
            return (inputs, Some(metadata));
        }

        'dirs: for replay_dir in canonical_replay_dirs(&corpus_dir) {
            let mut entries = read_corpus_dir(&replay_dir).collect::<Vec<_>>();
            entries.sort_by(|left, right| left.path.cmp(&right.path));
            for entry in entries {
                if inputs.len() >= limit {
                    break 'dirs;
                }
                metadata.loaded += 1;
                let input = match entry.read_tx_seq() {
                    Ok(tx_seq) => self.symbolic_corpus_seed_input(func, &tx_seq),
                    Err(err) => {
                        debug!(%err, path = %entry.path.display(), "failed to read symbolic corpus seed");
                        None
                    }
                };
                let Some(input) = input else {
                    metadata.skipped += 1;
                    continue;
                };
                metadata.used.push(SymbolicCorpusSeedRef {
                    path: entry.path,
                    calldata: input.calldata.clone(),
                });
                inputs.push(input);
            }
        }

        debug!(
            test = %func.signature(),
            corpus_dir = %corpus_dir.display(),
            loaded = metadata.loaded,
            skipped = metadata.skipped,
            imported = inputs.len(),
            "imported symbolic fuzz corpus seeds"
        );
        (inputs, Some(metadata))
    }

    /// Imports persisted fuzz branch frontiers as `(id, sender, branch target, input)` seeds.
    fn import_symbolic_fuzz_frontiers(
        &self,
        func: &Function,
        fuzz_config: &FuzzConfig,
    ) -> Vec<(u64, Address, SymbolicBranchTarget, SymbolicConcreteInput)> {
        let Some((frontier_path, artifact)) = self.read_symbolic_frontiers(
            fuzz_config.corpus.frontier_dir.as_ref(),
            "`--symbolic-use-fuzz-frontiers` requires `--fuzz-frontier-dir` or \
             `fuzz.frontier_dir`; running without targeted frontier seeds",
            "fuzz",
            FUZZ_BRANCH_FRONTIER_SCHEMA,
            1,
        ) else {
            return Vec::new();
        };
        let limit = self.config.symbolic.frontier_limit;
        let signature = func.signature();
        if artifact.test != signature {
            warn!(
                artifact_test = %artifact.test,
                test = %signature,
                path = %frontier_path.display(),
                "fuzz branch frontier artifact does not match symbolic target"
            );
            return Vec::new();
        }

        let selection = FrontierSelection::new(&self.config.symbolic, &signature);
        let mut skipped_by_selection = 0usize;
        let mut imported_ids = Vec::new();
        let mut imported_pcs = Vec::new();
        let mut imported_selectors = Vec::new();
        let mut imported = Vec::with_capacity(limit.min(artifact.frontiers.len()));
        for frontier in artifact.frontiers {
            let selector = frontier_selector(&frontier);
            if !selection.matches_site(&frontier) || !selection.matches_selector(selector) {
                skipped_by_selection += 1;
                continue;
            }
            if imported.len() == limit {
                if selection.is_active() {
                    continue;
                }
                break;
            }
            if !is_supported_frontier_opcode(frontier.site.opcode) {
                debug!(
                    opcode = frontier.site.opcode,
                    id = frontier.id,
                    "skipping unsupported fuzz branch frontier opcode"
                );
                continue;
            }
            let ([call], 0) = (frontier.sequence.as_slice(), frontier.call_index) else {
                debug!(
                    id = frontier.id,
                    sequence_len = frontier.sequence.len(),
                    call_index = frontier.call_index,
                    "skipping non-stateless fuzz branch frontier"
                );
                continue;
            };
            let Some(input) = self.symbolic_corpus_seed_input(func, std::slice::from_ref(call))
            else {
                debug!(id = frontier.id, "skipping fuzz branch frontier with incompatible call");
                continue;
            };
            imported.push((frontier.id, call.sender, frontier.target(), input));
            imported_ids.push(frontier.id);
            imported_pcs.push(frontier.site.pc);
            imported_selectors.extend(selector);
        }

        warn_unimported_frontiers("id", selection.ids, &imported_ids, &signature, &frontier_path);
        warn_unimported_frontiers("pc", selection.pcs, &imported_pcs, &signature, &frontier_path);
        warn_unimported_frontiers(
            "selector",
            &selection.parsed_selectors,
            &imported_selectors,
            &signature,
            &frontier_path,
        );
        if selection.is_active() {
            let _ = sh_status!(
                "Symbolic frontier selection for {signature}: imported {}, skipped {} by target \
                 filters (ids: {}; pcs: {}; selectors: {}; limit: {limit})",
                imported.len(),
                skipped_by_selection,
                frontier_filter_display(selection.ids),
                frontier_filter_display(selection.pcs),
                frontier_filter_display(selection.selectors),
            );
        }

        debug!(
            test = %signature,
            path = %frontier_path.display(),
            imported = imported.len(),
            limit,
            skipped_by_selection,
            requested_ids = ?selection.ids,
            requested_pcs = ?selection.pcs,
            requested_selectors = ?selection.selectors,
            "imported fuzz branch frontiers for targeted symbolic seeding"
        );
        imported
    }

    fn import_symbolic_invariant_frontiers(
        &self,
        invariant_contract: &InvariantContract<'_>,
        invariant_config: &InvariantConfig,
    ) -> Vec<(FuzzBranchFrontierRecord, Arc<[BasicTxDetails]>)> {
        let Some((frontier_path, artifact)) = self.read_symbolic_frontiers(
            invariant_config.corpus.frontier_dir.as_ref(),
            "Symbolic invariant frontier seeding requires `--invariant-frontier-dir` or \
             `invariant.frontier_dir`; running without targeted frontier seeds",
            "invariant",
            STATEFUL_FUZZ_BRANCH_FRONTIER_SCHEMA,
            2,
        ) else {
            return Vec::new();
        };
        let signature = invariant_contract.anchor().signature();
        // Boolean frontiers describe handler execution, so their recorded predicate anchor is
        // provenance; candidates are replayed against the currently selected predicates.
        if invariant_contract.is_optimization() && artifact.test != signature {
            warn!(
                artifact_test = %artifact.test,
                test = %signature,
                path = %frontier_path.display(),
                "invariant branch frontier artifact does not match campaign anchor"
            );
            return Vec::new();
        }

        let selection = FrontierSelection::new(&self.config.symbolic, &signature);

        let FuzzBranchFrontierArtifact { sequences, mut frontiers, .. } = artifact;
        let sequences =
            sequences.into_iter().map(Arc::<[BasicTxDetails]>::from).collect::<Vec<_>>();
        let mut observed_results = HashMap::<(Address, usize, u8), u8>::default();
        for frontier in &frontiers {
            let key = (frontier.site.address, frontier.site.pc, frontier.site.opcode);
            let result_bit = if frontier.operands.result { 2 } else { 1 };
            *observed_results.entry(key).or_default() |= result_bit;
        }
        for frontier in &mut frontiers {
            frontier.both_results_retained = observed_results
                .get(&(frontier.site.address, frontier.site.pc, frontier.site.opcode))
                .is_some_and(|results| *results == 3);
        }
        frontiers.retain(|frontier| {
            if !selection.matches_site(frontier)
                || !is_supported_frontier_opcode(frontier.site.opcode)
            {
                return false;
            }
            let Some(sequence) = frontier.sequence_index.and_then(|index| sequences.get(index))
            else {
                debug!(id = frontier.id, "skipping invariant frontier with missing sequence");
                return false;
            };
            let Some(call) = sequence.get(frontier.call_index) else {
                debug!(
                    id = frontier.id,
                    call_index = frontier.call_index,
                    sequence_len = sequence.len(),
                    "skipping invariant frontier with invalid call index"
                );
                return false;
            };
            if call.warp.is_some_and(|warp| !warp.is_zero())
                || call.roll.is_some_and(|roll| !roll.is_zero())
                || call.call_details.value.is_some_and(|value| !value.is_zero())
            {
                return false;
            }
            selection
                .matches_selector(call.call_details.calldata.get(..4).map(Selector::from_slice))
        });
        let limit = self.config.symbolic.frontier_limit;
        let frontiers = select_stateful_frontiers(frontiers, limit, selection.is_active());

        let mut imported = Vec::with_capacity(frontiers.len());
        for frontier in frontiers {
            let sequence = sequences
                .get(frontier.sequence_index.expect("frontier sequence index was validated"))
                .expect("frontier sequence was validated");
            imported.push((frontier, Arc::clone(sequence)));
        }

        debug!(
            test = %signature,
            path = %frontier_path.display(),
            imported = imported.len(),
            limit,
            "imported invariant branch frontiers for targeted symbolic seeding"
        );
        imported
    }

    /// Reads the frontier artifact in `frontier_dir` for targeted symbolic seeding, warning with
    /// `missing_dir_warning` when no directory is configured.
    fn read_symbolic_frontiers(
        &self,
        frontier_dir: Option<&PathBuf>,
        missing_dir_warning: &str,
        kind: &str,
        schema: &str,
        version: u32,
    ) -> Option<(PathBuf, FuzzBranchFrontierArtifact)> {
        if self.config.symbolic.frontier_limit == 0 {
            return None;
        }
        let Some(frontier_dir) = frontier_dir else {
            let _ = sh_warn!("{missing_dir_warning}");
            return None;
        };
        let frontier_path = frontier_dir.join(FUZZ_BRANCH_FRONTIER_FILE);
        let artifact = FuzzBranchFrontierArtifact::read(&frontier_path, kind, schema, version)?;
        Some((frontier_path, artifact))
    }

    fn symbolic_corpus_seed_input(
        &self,
        func: &Function,
        tx_seq: &[BasicTxDetails],
    ) -> Option<SymbolicConcreteInput> {
        let [tx] = tx_seq else {
            return None;
        };
        if tx.call_details.target != self.address
            || !tx.call_details.value.unwrap_or_default().is_zero()
        {
            return None;
        }
        let calldata = &tx.call_details.calldata;
        if calldata.get(..4) != Some(func.selector().as_slice()) {
            return None;
        }
        let args = func.abi_decode_input(&calldata[4..]).ok()?;
        Some(SymbolicConcreteInput { args, calldata: calldata.clone() })
    }

    /// Runs a symbolic test and replays any discovered counterexample concretely.
    fn run_symbolic_test(mut self, func: &Function) -> TestResult {
        if self.prepare_test(func).is_err() {
            return self.result;
        }

        let (corpus_seeds, mut corpus_seed_metadata) = self.import_symbolic_fuzz_corpus(func);
        if let Some(metadata) = corpus_seed_metadata.as_mut() {
            match SymbolicExecutor::modeled_corpus_seed_indexes(
                &self.config.symbolic,
                func,
                &corpus_seeds,
            ) {
                Ok(indexes) => {
                    let mut indexes = indexes.into_iter().peekable();
                    metadata.used = std::mem::take(&mut metadata.used)
                        .into_iter()
                        .enumerate()
                        .filter_map(|(idx, seed)| indexes.next_if_eq(&idx).map(|_| seed))
                        .collect();
                }
                Err(err) => {
                    debug!(
                        %err,
                        test = %func.signature(),
                        "failed to model imported symbolic corpus seeds"
                    );
                }
            }
        }
        let symbolic_config = self.config.symbolic.clone();
        let mut symbolic = SymbolicExecutor::new(symbolic_config.clone());
        // A fuzz test run symbolically keeps failing on reverts, as in a fuzz campaign.
        let input = SymbolicRunInput {
            fuzz_fail_on_revert: func
                .test_function_kind()
                .is_fuzz_test()
                .then_some(self.config.fuzz.fail_on_revert),
            ..self.symbolic_run_input(func, self.sender, false, corpus_seeds, None)
        };
        let mut result = symbolic.run(input);
        let run_deadline = symbolic.deadline();

        let (status, reason, counterexample, symbolic_result) = match result {
            SymbolicRunResult::Safe { stats, .. } => {
                self.warn_unused_length_keys(func, &symbolic);
                (TestStatus::Success, None, None, SymbolicResult::pass(&symbolic_config, stats))
            }
            // Like a concrete test that calls `vm.skip(true)`, the test is skipped, but it is not
            // a proof.
            SymbolicRunResult::Skipped { reason, stats } => (
                TestStatus::Skipped,
                reason,
                None,
                SymbolicResult::incomplete(
                    &symbolic_config,
                    SymbolicStopReason::Stuck,
                    "every symbolic path skipped the test",
                    stats,
                    SymbolicReplayMetadata::not_required(),
                    SymbolicCallTrace::none(),
                    None,
                ),
            ),
            SymbolicRunResult::Incomplete { kind, reason, stats } => (
                TestStatus::Failure,
                Some(format!("incomplete symbolic execution ({kind:?}): {reason}")),
                None,
                SymbolicResult::incomplete(
                    &symbolic_config,
                    kind,
                    reason,
                    stats,
                    SymbolicReplayMetadata::not_required(),
                    SymbolicCallTrace::none(),
                    None,
                ),
            ),
            SymbolicRunResult::Counterexample { ref mut fallback, .. } => {
                let fallback = fallback.take().map(|fallback| (*fallback, self.result.clone()));
                let replayed = self.replay_symbolic_counterexample(
                    func,
                    result,
                    &symbolic_config,
                    run_deadline,
                );
                // The engine preferred this candidate to one that needs nonzero unwritten
                // storage, which may still replay where this one does not.
                match fallback {
                    Some((fallback @ SymbolicRunResult::Counterexample { .. }, before))
                        if replayed.3.replay.status != SymbolicReplayStatus::Confirmed =>
                    {
                        self.result = before;
                        self.replay_symbolic_counterexample(
                            func,
                            fallback,
                            &symbolic_config,
                            run_deadline,
                        )
                    }
                    _ => replayed,
                }
            }
        };
        let symbolic_result = match corpus_seed_metadata {
            Some(metadata) => symbolic_result.with_corpus_seeds(metadata),
            None => symbolic_result,
        };
        self.result.symbolic_result(status, reason, counterexample, symbolic_result);
        self.result
    }

    /// Warns about length keys of a proven test that set no length, such as a misspelled parameter
    /// name, since the proof then covers other lengths than the ones asked for.
    ///
    /// Keys that the contract's configuration also has are shared by tests with other parameters.
    fn warn_unused_length_keys(&self, func: &Function, symbolic: &SymbolicExecutor) {
        self.warn_unused_length_keys_iter(func, symbolic.unused_length_keys());
    }

    fn warn_unused_length_keys_iter<'b>(
        &self,
        func: &Function,
        unused: impl Iterator<Item = &'b str>,
    ) {
        for key in unused {
            if !self.cr.config.symbolic.dynamic_lengths.contains_key(key) {
                let _ = sh_warn!(
                    "`symbolic.dynamic_lengths` key `{key}` of `{}` matches no dynamic input and \
                     has no effect",
                    func.signature()
                );
            }
        }
    }

    /// Replays a symbolic counterexample concretely, minimizing and persisting it when it
    /// reproduces. `counterexample` must be a [`SymbolicRunResult::Counterexample`], and
    /// `run_deadline` is the wall-clock deadline of the run that found it, if it had one.
    fn replay_symbolic_counterexample(
        &mut self,
        func: &Function,
        counterexample: SymbolicRunResult,
        symbolic_config: &SymbolicConfig,
        run_deadline: Option<Instant>,
    ) -> (TestStatus, Option<String>, Option<CounterExample>, SymbolicResult) {
        let SymbolicRunResult::Counterexample {
            args,
            calldata,
            svm_returns,
            random_returns,
            memory_halt_pc,
            mut storage,
            test_frame_failure,
            from_loop_invariant,
            needs_unwritten_storage,
            stats,
            ..
        } = counterexample
        else {
            unreachable!("only counterexamples are replayed");
        };
        // Arbitrary storage never draws a slot again once setUp fixed it with `vm.store` or a
        // read, which a copy caches under its source, so the artifact leaves those slots out.
        if let Some(cheats) = self.executor.inspector().cheatcodes.as_ref() {
            storage.retain(|assignment| {
                let cached_address = if cheats.has_arbitrary_storage(&assignment.address) {
                    assignment.address
                } else {
                    cheats
                        .arbitrary_storage_copied_target_sources()
                        .find(|(target, _)| *target == assignment.address)
                        .map_or(assignment.address, |(_, source)| source)
                };
                !cheats.is_arbitrary_storage_slot_explicit(assignment.address, assignment.slot)
                    && cheats
                        .cached_arbitrary_storage_value(cached_address, assignment.slot)
                        .is_none()
            });
        }
        let symbolic_counterexample = SymbolicCounterexample {
            svm_returns: svm_returns.clone(),
            random_returns: random_returns.clone(),
            ..SymbolicCounterexample::from(&BaseCounterExample::from_fuzz_call(
                calldata.clone(),
                args.clone(),
                None,
            ))
        };
        let incomplete = |reason: String, replay, call_trace| {
            SymbolicResult::incomplete(
                symbolic_config,
                SymbolicStopReason::Error,
                reason,
                stats,
                replay,
                call_trace,
                Some(symbolic_counterexample.clone()),
            )
        };

        let replay = self
            .clone_single_call_replay_executor(&svm_returns, &random_returns, &storage)
            .map_err(EvmError::from)
            .and_then(|executor| {
                executor.call(
                    self.sender,
                    self.address,
                    func,
                    &args,
                    U256::ZERO,
                    Some(self.revert_decoder()),
                )
            });
        let (raw, reason) = match replay {
            Ok(res) => (res.raw, None),
            Err(EvmError::Execution(err)) => (err.raw, Some(err.reason)),
            Err(EvmError::Skip(reason)) => {
                let replay_reason = format!("vm.skip during concrete replay: {reason}");
                let symbolic_result = incomplete(
                    "concrete replay skipped the symbolic counterexample".to_string(),
                    SymbolicReplayMetadata::skipped(replay_reason),
                    SymbolicCallTrace::none(),
                );
                return (TestStatus::Skipped, reason.0, None, symbolic_result);
            }
            Err(err) => {
                let reason = err.to_string();
                let symbolic_result = incomplete(
                    reason.clone(),
                    SymbolicReplayMetadata::error(reason.clone()),
                    SymbolicCallTrace::none(),
                );
                return (TestStatus::Failure, Some(reason), None, symbolic_result);
            }
        };

        let base_counterexample =
            BaseCounterExample::from_fuzz_call(calldata, args, raw.traces.clone());
        // Concrete replay rejected the input as an assumption, as fuzzing does.
        let rejected_by_assume = raw.result.as_ref() == MAGIC_ASSUME;
        // A replay that diverges from the recorded values left the solver path, so its failure
        // proves nothing.
        let replay_diverged = symbolic_replay_diverged(&raw);
        // Concrete execution charges gas for a memory access before it checks `memory_limit`, so
        // a model that halts on that access may replay as out of gas, but only at that access.
        let out_of_gas = replay_ran_out_of_gas(&raw)
            && memory_halt_pc.is_none_or(|pc| {
                !self.replays_memory_halt(
                    &base_counterexample.calldata,
                    &svm_returns,
                    &random_returns,
                    &storage,
                    pc,
                )
            });
        // A path the test frame itself failed must not replay into a revert the engine prunes. A
        // failure the engine reports inside a call, which Forge returns to the test as a
        // catchable revert, can replay into any later revert. A fuzz test passes or fails as in a
        // fuzz campaign, where a revert fails it unless `fail_on_revert` ignores its reverter.
        let fuzz_test = func.test_function_kind().is_fuzz_test();
        let pruned_revert =
            !fuzz_test && test_frame_failure && replay_reverted_without_symbolic_failure(&raw);
        if rejected_by_assume
            || replay_diverged
            || out_of_gas
            || pruned_revert
            || (fuzz_test
                && should_ignore_revert(
                    self.config.fuzz.fail_on_revert,
                    self.address,
                    raw.reverter,
                    self.executor.inspector().extra_cheatcode_addresses(),
                ))
            || self.executor.is_raw_call_success(
                self.address,
                Cow::Borrowed(&raw.state_changeset),
                &raw,
            )
        {
            // The solver model is not a user-facing counterexample until replay confirms it, so
            // report the mismatch as an incomplete run instead.
            let call_trace = SymbolicCallTrace::test_result_traces(raw.traces.is_some());
            self.result.extend(raw);
            let reason = if from_loop_invariant {
                "loop invariant violation (or body assertion failure from havoc'd loop state) did \
                 not concretely replay from initial state; strengthen the loop invariant or fix \
                 the loop body"
            } else if rejected_by_assume {
                "symbolic counterexample did not replay: rejected by `vm.assume`"
            } else if replay_diverged {
                "symbolic counterexample did not replay: diverged from the recorded values"
            } else if out_of_gas {
                "symbolic counterexample did not replay: ran out of gas"
            } else if pruned_revert {
                "symbolic counterexample did not replay: reverted outside the modeled failure"
            } else if needs_unwritten_storage && self.executor.backend().active_fork_id().is_none()
            {
                "symbolic counterexample did not replay: it needs a nonzero value in storage that \
                 was never written, which `symbolic.storage_layout = \"zero_init\"` reads as zero"
            } else {
                "symbolic counterexample did not replay"
            }
            .to_string();
            let display_reason = format!(
                "incomplete symbolic execution ({:?}): {reason}",
                SymbolicStopReason::Error
            );
            let symbolic_result =
                incomplete(reason.clone(), SymbolicReplayMetadata::mismatch(reason), call_trace);
            return (TestStatus::Failure, Some(display_reason), None, symbolic_result);
        }

        let original_call = SymbolicCounterexampleCall {
            svm_returns,
            random_returns,
            ..SymbolicCounterexampleCall::from_base_counterexample(
                &base_counterexample,
                self.sender,
                self.address,
            )
        };
        let mut final_call = original_call.clone();
        let mut final_raw = raw;
        let mut final_reason = reason;
        let mut minimization = None;
        let minimize_deadline = symbolic_minimize_deadline(symbolic_config, run_deadline);
        // Recording the identity skips cheatcodes with host effects, so it uses its own replay,
        // which must reproduce the reported failure. Storage is keyed by concrete slots that a
        // smaller input can move off, leaving it to read fresh arbitrary values, so a
        // counterexample that needs storage is not minimized.
        if final_reason.is_some()
            && storage.is_empty()
            && let Some(identity) = self
                .replay_confirmed_symbolic_single_call(&original_call, None, memory_halt_pc, None)
                .ok()
                .filter(|(_, reason)| *reason == final_reason)
                .and_then(|(raw, _)| raw.failure_identity)
            && let Some(candidate) = minimize_single_call_counterexample(
                func,
                &original_call,
                self.tcfg.config.invariant.shrink_run_limit as usize,
                minimize_deadline,
                |candidate| {
                    self.replay_confirmed_symbolic_single_call(
                        candidate,
                        Some(identity),
                        memory_halt_pc,
                        minimize_deadline,
                    )
                    .is_ok()
                },
            )
        {
            if candidate.changed() {
                match self.replay_confirmed_symbolic_single_call(
                    &candidate.minimized_call,
                    Some(identity),
                    memory_halt_pc,
                    None,
                ) {
                    Ok((raw, reason)) => {
                        final_call = candidate.minimized_call.clone();
                        final_raw = raw;
                        final_reason = reason;
                        minimization = Some(candidate);
                    }
                    Err(err) => {
                        warn!(
                            %err,
                            "discarding symbolic counterexample minimization result that no longer replays"
                        );
                    }
                }
            } else {
                minimization = Some(candidate);
            }
        }

        let call_trace = SymbolicCallTrace::test_result_traces(final_raw.traces.is_some());
        let mut base_counterexample = final_call.to_base_counterexample();
        base_counterexample.traces = final_raw.traces.clone();
        self.result.extend(final_raw);

        let signature = func.signature();
        let fail_on_revert = self.config.invariant.fail_on_revert;
        let kind = SymbolicCounterexampleArtifactKind::SingleCall;
        let mut symbolic_result = SymbolicResult::fail_counterexample(
            symbolic_config,
            stats,
            call_trace,
            SymbolicCounterexample {
                svm_returns: final_call.svm_returns.clone(),
                random_returns: final_call.random_returns.clone(),
                ..SymbolicCounterexample::from(&base_counterexample)
            },
        );
        let minimized_artifact = self.write_symbolic_artifact(
            &signature,
            &self
                .symbolic_artifact(
                    &signature,
                    kind,
                    &symbolic_result,
                    fail_on_revert,
                    vec![final_call],
                )
                .with_storage(storage),
        );
        if let Some(artifact) = minimized_artifact.clone() {
            symbolic_result = symbolic_result.with_artifact(artifact);
        }
        if let Some(minimization) = minimization {
            let original_result = SymbolicResult::fail_counterexample(
                symbolic_config,
                stats,
                SymbolicCallTrace::none(),
                symbolic_counterexample,
            );
            let original_artifact = self.write_symbolic_artifact(
                &format!("original__{signature}"),
                &self.symbolic_artifact(
                    &signature,
                    kind,
                    &original_result,
                    fail_on_revert,
                    vec![minimization.original_call.clone()],
                ),
            );
            if let Some((original, minimized)) = original_artifact.zip(minimized_artifact) {
                symbolic_result =
                    symbolic_result.with_minimization(SymbolicCounterexampleMinimization::new(
                        original,
                        minimized,
                        minimization.attempts,
                        minimization.accepted,
                        minimization.original_call.calldata.len(),
                        minimization.minimized_call.calldata.len(),
                    ));
            }
        }
        (
            TestStatus::Failure,
            final_reason,
            Some(CounterExample::Single(base_counterexample)),
            symbolic_result,
        )
    }

    /// Replays a durable symbolic counterexample artifact against this freshly set up test.
    fn run_symbolic_artifact_replay(
        mut self,
        func: &Function,
        invariants: &[&Function],
        call_after_invariant: bool,
    ) -> TestResult {
        if let Err(reason) = self.replay_symbolic_artifact(func, invariants, call_after_invariant) {
            self.result.single_fail(Some(reason));
        }
        self.result
    }

    /// Replays a persisted symbolic counterexample artifact against `func`, failing with the
    /// mismatch reason when the recorded outcome does not reproduce.
    fn replay_symbolic_artifact(
        &mut self,
        func: &Function,
        invariants: &[&Function],
        call_after_invariant: bool,
    ) -> Result<(), String> {
        let Some(replay) = &self.cr.mcr.tcfg.symbolic_artifact_replay else {
            return Err("missing symbolic artifact replay config".to_string());
        };
        let artifact = &replay.artifact;
        self.apply_function_inline_config(func).map_err(|e| e.to_string())?;

        match artifact.kind {
            SymbolicCounterexampleArtifactKind::SingleCall => {
                if artifact.replay.status != SymbolicReplayStatus::Confirmed {
                    return Err(format!(
                        "single-call symbolic artifact replay status must be confirmed, got {:?}",
                        artifact.replay.status
                    ));
                }
                let Some(call) = artifact.calls.first() else {
                    return Err("symbolic artifact has no calls".to_string());
                };
                if artifact.calls.len() != 1 {
                    return Err(
                        "single-call symbolic artifact must contain exactly one call".to_string()
                    );
                }
                // Single-call artifacts are concrete replay inputs: sender, value, warp, and roll
                // are intentionally taken from the artifact. Validation only checks that the call
                // still targets this test function.
                if call.target != self.address {
                    return Err(format!(
                        "single-call symbolic artifact target {} does not match test contract {}",
                        call.target, self.address
                    ));
                }
                if call.calldata.get(..4).is_none_or(|selector| func.selector() != selector) {
                    return Err(format!(
                        "single-call symbolic artifact calldata does not match `{}` selector",
                        func.signature()
                    ));
                }

                if self.prepare_test(func).is_err() {
                    return Ok(());
                }

                let counterexample = || CounterExample::Single(call.to_base_counterexample());
                let (executor, raw) = match self
                    .clone_single_call_replay_executor(
                        &call.svm_returns,
                        &call.random_returns,
                        &artifact.storage,
                    )
                    .and_then(|mut executor| {
                        let raw = execute_tx(&mut executor, &call.to_basic_tx_details())?;
                        Ok((executor, raw))
                    }) {
                    Ok(replay) => replay,
                    Err(err) => {
                        self.result.counterexample = Some(counterexample());
                        return Err(err.to_string());
                    }
                };
                if symbolic_replay_diverged(&raw) {
                    self.result.counterexample = Some(counterexample());
                    return Err(
                        "symbolic artifact replay diverged from the recorded values".to_string()
                    );
                }
                if executor.is_raw_call_success(
                    self.address,
                    Cow::Borrowed(&raw.state_changeset),
                    &raw,
                ) {
                    self.result.single_result(true, None, raw);
                    return Ok(());
                }
                match raw.into_evm_error(Some(self.revert_decoder())) {
                    EvmError::Execution(err) => {
                        let reason = if err.reason.is_empty() {
                            artifact.replay.reason.clone()
                        } else {
                            Some(err.reason.clone())
                        };
                        self.result.single_result(false, reason, err.raw);
                        self.result.counterexample = Some(counterexample());
                    }
                    EvmError::Skip(reason) => self.result.single_skip(reason),
                    err => {
                        self.result.counterexample = Some(counterexample());
                        return Err(err.to_string());
                    }
                }
            }
            SymbolicCounterexampleArtifactKind::Sequence => {
                let Some(invariant) = invariants.first() else {
                    return Err(
                        "sequence symbolic artifact must target an invariant test".to_string()
                    );
                };
                if artifact.calls.is_empty() {
                    return Err("symbolic artifact has no calls".to_string());
                }

                let calls = artifact
                    .calls
                    .iter()
                    .map(SymbolicCounterexampleCall::to_base_counterexample)
                    .collect::<Vec<_>>();
                let txes = artifact
                    .calls
                    .iter()
                    .map(SymbolicCounterexampleCall::to_basic_tx_details)
                    .collect::<Vec<_>>();
                let setup_contracts = load_contracts(
                    self.setup.traces.iter().map(|(_, trace)| &trace.arena),
                    &self.cr.mcr.known_contracts,
                );
                let mut evm = InvariantExecutor::new_with_fuzz_seed(
                    self.clone_executor(),
                    self.invariant_runner(),
                    self.config.fuzz.seed,
                    self.config.invariant.clone(),
                    &setup_contracts,
                    &self.cr.mcr.known_contracts,
                    self.cr.num_invariant_campaign_anchors,
                );
                let (sender_filters, targeted, _) =
                    match evm.select_contracts_and_senders(self.address) {
                        Ok(selected) => selected,
                        Err(err) => {
                            self.result.invariant_setup_fail(err);
                            return Ok(());
                        }
                    };
                let is_inductive_step_artifact =
                    artifact.inductive_phase == Some(SymbolicInductivePhase::InductiveStep);
                let artifact_executor = match if is_inductive_step_artifact {
                    self.clone_executor_with_inductive_prestate(
                        &artifact.storage,
                        artifact.inductive_prestate.as_ref(),
                    )
                } else {
                    self.clone_executor_with_symbolic_storage(&artifact.storage)
                } {
                    Ok(executor) => executor,
                    Err(err) => {
                        self.result.counterexample =
                            Some(CounterExample::Sequence(calls.len(), calls));
                        return Err(err.to_string());
                    }
                };
                if is_inductive_step_artifact {
                    let pre_ok = check_sequence(
                        artifact_executor.clone(),
                        &[],
                        &[],
                        self.setup.address,
                        invariant.selector().into(),
                        CheckSequenceOptions {
                            accumulate_warp_roll: false,
                            fail_on_revert: false,
                            expect_assertion_failure: false,
                            call_after_invariant: false,
                            rd: Some(self.revert_decoder()),
                        },
                    )
                    .map_err(|err| format!("inductive artifact pre-state check failed: {err}"))?;
                    if !pre_ok.success {
                        return Err(
                            "inductive artifact pre-state did not satisfy invariant".to_string()
                        );
                    }
                }

                let dynamic_target_ctx = evm.dynamic_target_ctx();
                let mut validation_executor =
                    targeted.is_updatable.then(|| artifact_executor.clone());
                let mut validation_created_contracts = Vec::new();
                for (idx, tx) in txes.iter().enumerate() {
                    let Some(selector) = tx.call_details.calldata.get(..4) else {
                        return Err(format!(
                            "sequence symbolic artifact call {} has calldata shorter than a selector",
                            idx + 1
                        ));
                    };
                    if !targeted.targets().can_replay(tx) {
                        return Err(format!(
                            "sequence symbolic artifact call {} targets unknown function {} on {}",
                            idx + 1,
                            hex::encode_prefixed(selector),
                            tx.call_details.target
                        ));
                    }
                    if !sender_filters.allows(tx.sender) {
                        return Err(format!(
                            "sequence symbolic artifact call {} uses forbidden sender {}",
                            idx + 1,
                            tx.sender
                        ));
                    }
                    if let Some(validation_executor) = validation_executor.as_mut() {
                        execute_tx_and_register_created(
                            validation_executor,
                            tx,
                            &targeted,
                            &dynamic_target_ctx,
                            &mut validation_created_contracts,
                        )
                        .map_err(|err| {
                            format!(
                                "sequence symbolic artifact call {} failed during target validation: {err}",
                                idx + 1
                            )
                        })?;
                    }
                }

                let artifact_failure = artifact.invariant_failure.as_ref();
                if matches!(
                    artifact_failure,
                    Some(SymbolicInvariantArtifactFailure::Predicate { site: None, .. })
                ) {
                    return Err(
                        "sequence symbolic artifact does not identify an exact predicate failure site"
                            .to_string(),
                    );
                }
                let is_handler_artifact = matches!(
                    artifact_failure,
                    Some(SymbolicInvariantArtifactFailure::Handler { .. })
                );
                let sequence = (0..txes.len()).collect::<Vec<_>>();
                let outcome = match check_sequence(
                    artifact_executor,
                    &txes,
                    &sequence,
                    self.setup.address,
                    invariant.selector().into(),
                    CheckSequenceOptions {
                        // Artifact replay executes every stored call in order, so each call's
                        // warp/roll delta is applied directly. Accumulation is only needed when a
                        // shrink candidate skips calls and must fold removed delays forward.
                        accumulate_warp_roll: false,
                        fail_on_revert: is_handler_artifact
                            || artifact.replay_semantics.fail_on_revert,
                        expect_assertion_failure: is_handler_artifact,
                        call_after_invariant,
                        rd: Some(self.revert_decoder()),
                    },
                ) {
                    Ok(outcome) => outcome,
                    Err(err) => {
                        self.result.counterexample =
                            Some(CounterExample::Sequence(calls.len(), calls));
                        return Err(err.to_string());
                    }
                };
                if outcome.success {
                    self.result.invariant_replay_success(outcome.calls_count, outcome.reverts);
                    return Ok(());
                }
                match artifact_failure {
                    Some(SymbolicInvariantArtifactFailure::Handler {
                        name,
                        reverter,
                        selector,
                        fingerprint,
                    }) => {
                        let Some(CheckSequenceFailureSite::SequenceCall {
                            target: actual_target,
                            selector: actual_selector,
                            fingerprint: actual_fingerprint,
                        }) = outcome.failure_site
                        else {
                            return Err(format!(
                                "sequence symbolic artifact replayed a non-handler failure site: \
                                 {:?}",
                                outcome.failure_site
                            ));
                        };
                        let canonical_handler = *reverter == actual_target
                            && *selector == actual_selector
                            && *fingerprint == actual_fingerprint;
                        let legacy_handler = outcome.sequence_reverter == Some(*reverter)
                            && *reverter != actual_target
                            && *selector == actual_selector
                            && (*fingerprint == actual_fingerprint
                                || *fingerprint
                                    == handler_edge_fingerprint(None, *reverter, *selector));
                        if !canonical_handler && !legacy_handler {
                            return Err(format!(
                                "sequence symbolic artifact replayed a different handler \
                                 failure site than the stored artifact: expected \
                                 {reverter}::{selector} at {fingerprint}, got {:?}",
                                outcome.failure_site
                            ));
                        }
                        let handler_name = if legacy_handler {
                            invariant_handler_failure_name(
                                &setup_contracts,
                                actual_target,
                                actual_selector,
                            )
                        } else {
                            name.clone().unwrap_or_else(|| {
                                invariant_handler_failure_name(
                                    &setup_contracts,
                                    actual_target,
                                    actual_selector,
                                )
                            })
                        };
                        self.result.invariant_result(
                            invariant_kind(1, outcome.calls_count, outcome.reverts),
                            InvariantOutcome {
                                handler_failures: vec![InvariantFailure::Handler {
                                    name: handler_name,
                                    reverter: actual_target,
                                    selector: actual_selector,
                                    reason: outcome
                                        .reason
                                        .or_else(|| artifact.replay.reason.clone())
                                        .unwrap_or_else(|| {
                                            "symbolic handler counterexample".to_string()
                                        }),
                                    counterexample: Some(CounterExample::Sequence(
                                        calls.len(),
                                        calls,
                                    )),
                                    artifact: Some(SymbolicArtifactRef::new(replay.path.clone())),
                                }],
                                ..Default::default()
                            },
                        );
                    }
                    _ => {
                        if let Some(SymbolicInvariantArtifactFailure::Predicate { site, .. }) =
                            artifact_failure
                            && outcome.failure_site.map(SymbolicInvariantFailureSite::from) != *site
                        {
                            return Err(format!(
                                "sequence symbolic artifact replayed a different failure \
                                 origin than the stored predicate: got {:?}",
                                outcome.failure_site
                            ));
                        }
                        let signature = invariant.signature();
                        let invariant_name = match artifact_failure {
                            Some(SymbolicInvariantArtifactFailure::Predicate { name, .. }) => {
                                name.as_str()
                            }
                            _ => signature.as_str(),
                        };
                        self.result.invariant_replay_fail(
                            outcome,
                            invariant_name,
                            artifact.replay.reason.clone(),
                            calls,
                        );
                    }
                }
            }
        }
        Ok(())
    }

    /// Solves the recorded branch frontiers of a fuzz test and writes the inputs that flip them to
    /// the corpus. Returns the calldata of the first input that the test fails with.
    fn try_seed_fuzz_corpus_from_frontiers(
        &self,
        func: &Function,
        fuzz_config: &FuzzConfig,
    ) -> Option<Bytes> {
        if !self.config.symbolic.use_fuzz_frontiers || !func.test_function_kind().is_fuzz_test() {
            return None;
        }
        if fuzz_config.corpus.corpus_dir.is_none() {
            let _ = sh_warn!(
                "`--symbolic-use-fuzz-frontiers` requires `--fuzz-corpus-dir` or \
                 `fuzz.corpus_dir`; skipping targeted frontier seeding"
            );
            return None;
        }

        let mut failure = None;
        for (id, sender, target, input) in self.import_symbolic_fuzz_frontiers(func, fuzz_config) {
            let mut symbolic = SymbolicExecutor::new(self.config.symbolic.clone());
            let result = symbolic.run(SymbolicRunInput {
                fuzz_fail_on_revert: Some(fuzz_config.fail_on_revert),
                ..self.symbolic_run_input(func, sender, true, vec![input], Some(target))
            });

            let (inputs, expect_failure) = match result {
                SymbolicRunResult::Safe { success_input: Some(input), .. } => (vec![input], false),
                SymbolicRunResult::Safe { success_input: None, .. } => {
                    warn!(
                        id,
                        test = %func.signature(),
                        "targeted symbolic frontier produced no branch-flipping input"
                    );
                    continue;
                }
                SymbolicRunResult::Incomplete { kind, reason, .. } => {
                    warn!(
                        id,
                        ?kind,
                        %reason,
                        test = %func.signature(),
                        "targeted symbolic frontier incomplete"
                    );
                    continue;
                }
                SymbolicRunResult::Skipped { .. } => {
                    warn!(id, test = %func.signature(), "targeted symbolic frontier skipped");
                    continue;
                }
                SymbolicRunResult::Counterexample { args, calldata, fallback, .. } => {
                    (counterexample_inputs(args, calldata, fallback), true)
                }
            };

            let Some(input) = inputs.into_iter().find(|input| {
                self.symbolic_fuzz_seed_replay(sender, input, fuzz_config) == Some(!expect_failure)
            }) else {
                warn!(
                    id,
                    test = %func.signature(),
                    "targeted symbolic frontier seed did not replay with the expected outcome"
                );
                continue;
            };
            // The fuzz run replays the failure with its own sender.
            if expect_failure
                && (sender == self.sender
                    || self.symbolic_fuzz_seed_replay(self.sender, &input, fuzz_config)
                        == Some(false))
            {
                failure.get_or_insert_with(|| input.calldata.clone());
            }

            match self.persist_symbolic_fuzz_seed(&fuzz_config.corpus, sender, input.calldata) {
                Ok(Some(path)) => {
                    debug!(
                        id,
                        path = %path.display(),
                        test = %func.signature(),
                        "persisted targeted symbolic frontier seed"
                    );
                }
                Ok(None) => {}
                Err(err) => {
                    warn!(
                        %err,
                        id,
                        test = %func.signature(),
                        "failed to persist targeted symbolic frontier seed"
                    );
                }
            }
        }
        failure
    }

    fn replay_invariant_sequence(
        &self,
        invariant_contract: &InvariantContract<'_>,
        invariant_idx: usize,
        sequence: &[BasicTxDetails],
        replay_order: &[usize],
        call_after_invariant: bool,
    ) -> Option<CheckSequenceOutcome> {
        let policy = invariant_contract.invariant_fns[invariant_idx].1;
        let outcome = check_sequence(
            self.clone_invariant_executor(),
            sequence,
            replay_order,
            invariant_contract.address,
            invariant_contract.invariant_calldata(invariant_idx),
            CheckSequenceOptions {
                accumulate_warp_roll: false,
                fail_on_revert: policy,
                expect_assertion_failure: false,
                call_after_invariant,
                rd: Some(self.revert_decoder()),
            },
        )
        .ok()?;
        (!outcome.success && outcome.replayed_entirely).then_some(outcome)
    }

    fn replay_invariant_checkpoints(
        &self,
        invariant_contract: &InvariantContract<'_>,
        invariant_config: &InvariantConfig,
        sequence: &[BasicTxDetails],
        terminal_checkpoint: bool,
    ) -> (Vec<(usize, CheckSequenceOutcome)>, Option<CheckSequenceOutcome>) {
        let mut broken_invariants = Vec::new();
        let mut remaining_invariants = vec![true; invariant_contract.invariant_fns.len()];
        let replay_order = (0..sequence.len()).collect::<Vec<_>>();

        if !invariant_contract.is_optimization() {
            for accepted_calls in 1..=sequence.len() {
                let should_check = invariant_config.check_interval == 1
                    || (invariant_config.check_interval > 1
                        && accepted_calls.is_multiple_of(invariant_config.check_interval as usize))
                    || (terminal_checkpoint && accepted_calls == sequence.len());
                if !should_check {
                    continue;
                }

                for (invariant_idx, pending) in remaining_invariants.iter_mut().enumerate() {
                    if !*pending {
                        continue;
                    }
                    let Some(replay) = self.replay_invariant_sequence(
                        invariant_contract,
                        invariant_idx,
                        &sequence[..accepted_calls],
                        &replay_order[..accepted_calls],
                        false,
                    ) else {
                        continue;
                    };
                    if matches!(
                        replay.failure_site,
                        Some(CheckSequenceFailureSite::Invariant { selector, .. })
                            if selector == invariant_contract.invariant_fns[invariant_idx].0.selector()
                    ) {
                        *pending = false;
                        broken_invariants.push((invariant_idx, replay));
                    }
                }
            }
        }

        let after_invariant_failure = if terminal_checkpoint
            && invariant_contract.call_after_invariant
            && broken_invariants.is_empty()
        {
            invariant_contract
                .abi
                .functions()
                .find(|function| {
                    function.name == "afterInvariant" && function.inputs.is_empty()
                })
                .and_then(|after_invariant| {
                    let calldata = after_invariant.abi_encode_input(&[]).ok()?.into();
                    let mut replay = check_sequence(
                        self.clone_invariant_executor(),
                        sequence,
                        &replay_order,
                        invariant_contract.address,
                        calldata,
                        CheckSequenceOptions {
                            accumulate_warp_roll: false,
                            fail_on_revert: false,
                            expect_assertion_failure: false,
                            call_after_invariant: false,
                            rd: Some(self.revert_decoder()),
                        },
                    )
                    .ok()?;
                    if replay.success || !replay.replayed_entirely {
                        return None;
                    }
                    let Some(CheckSequenceFailureSite::Invariant {
                        target,
                        selector,
                        fingerprint,
                    }) = replay.failure_site
                    else {
                        return None;
                    };
                    if selector != after_invariant.selector() {
                        return None;
                    }
                    replay.failure_site = Some(CheckSequenceFailureSite::AfterInvariant {
                        target,
                        selector,
                        fingerprint,
                    });
                    Some(replay)
                })
        } else {
            None
        };

        (broken_invariants, after_invariant_failure)
    }

    fn solve_invariants_from_frontier_prefix(
        &self,
        invariant_contract: &InvariantContract<'_>,
        invariant_indexes: &[usize],
        prefix_executor: &Executor<FEN>,
        target: &SymbolicInvariantTarget,
        sender: Address,
        prefix: &[BasicTxDetails],
    ) -> Vec<(usize, CheckSequenceOutcome, Vec<BasicTxDetails>)> {
        let after_invariant = invariant_contract
            .call_after_invariant
            .then(|| {
                invariant_contract.abi.functions().find(|function| {
                    function.name == "afterInvariant" && function.inputs.is_empty()
                })
            })
            .flatten();

        let invariants = invariant_indexes
            .iter()
            .map(|&idx| invariant_contract.invariant_fns[idx].0)
            .collect::<Vec<_>>();
        let mut symbolic = SymbolicExecutor::new(self.config.symbolic.clone());
        let result = symbolic.search_invariant_candidates(SymbolicInvariantCandidateInput {
            executor: ExecutorView::new(prefix_executor).with_project(
                &self.cr.mcr.known_contracts,
                &self.cr.mcr.invariant_literals,
                &self.cr.mcr.source_constants,
            ),
            invariant_address: invariant_contract.address,
            invariants: &invariants,
            after_invariant,
            target,
            handler_sender: sender,
            ffi_enabled: self.config.ffi,
        });
        if let Some(limitation) = &result.limitation {
            debug!(
                ?limitation.kind,
                reason = %limitation.reason,
                candidates = result.candidates.len(),
                "symbolic invariant frontier candidate search incomplete"
            );
        }

        result
            .candidates
            .into_iter()
            .filter_map(|candidate| {
                if !candidate.storage.is_empty() {
                    return None;
                }
                let invariant_idx = invariant_indexes[candidate.invariant_idx];
                let call = BasicTxDetails {
                    warp: None,
                    roll: None,
                    sender: candidate.step.sender,
                    call_details: CallDetails {
                        target: candidate.step.address,
                        calldata: candidate.step.calldata,
                        value: None,
                        gas_price: None,
                        gas_starvation: None,
                    },
                };
                let mut sequence = Vec::with_capacity(prefix.len() + 1);
                sequence.extend_from_slice(prefix);
                sequence.push(call);
                let replay_order = (0..sequence.len()).collect::<Vec<_>>();
                let replay = self.replay_invariant_sequence(
                    invariant_contract,
                    invariant_idx,
                    &sequence,
                    &replay_order,
                    after_invariant.is_some(),
                )?;
                let exact_failure = match replay.failure_site? {
                    CheckSequenceFailureSite::Invariant { selector, .. } => {
                        selector == invariant_contract.invariant_fns[invariant_idx].0.selector()
                    }
                    CheckSequenceFailureSite::AfterInvariant { .. } => true,
                    CheckSequenceFailureSite::SequenceCall { .. } => false,
                };
                exact_failure.then_some((invariant_idx, replay, sequence))
            })
            .collect()
    }

    fn try_seed_invariant_corpus_from_frontiers(
        &self,
        invariant_contract: &InvariantContract<'_>,
        invariant_config: &InvariantConfig,
        sender_filters: &SenderFilters,
        targeted_contracts: &FuzzRunIdentifiedContracts,
        dynamic_target_ctx: &DynamicTargetCtx<'_>,
        confirmed_invariants: &HashSet<usize>,
    ) -> Vec<ConfirmedFrontierInvariantFailure> {
        if !self.config.symbolic.use_fuzz_frontiers
            && !self.config.symbolic.check_invariant_frontiers
        {
            return Vec::new();
        }
        if invariant_config.corpus.corpus_dir.is_none() {
            let _ = sh_warn!(
                "Symbolic invariant frontier seeding requires `--invariant-corpus-dir` or \
                 `invariant.corpus_dir`; skipping targeted invariant frontier seeding"
            );
            return Vec::new();
        }

        let mut checked_property_calls = HashSet::<(usize, usize)>::default();
        let mut reported_invariants = confirmed_invariants.clone();
        let mut after_invariant_reported = false;
        let mut confirmed_failures = Vec::new();
        let is_optimization = invariant_contract.is_optimization();
        let fail_on_revert = invariant_contract.invariant_fns.iter().any(|(_, policy)| *policy);
        for (frontier, sequence) in
            self.import_symbolic_invariant_frontiers(invariant_contract, invariant_config)
        {
            let id = frontier.id;
            let call_index = frontier.call_index;
            let run_depths = invariant_config.run_depths();
            let max_depth = *run_depths.end();
            if call_index >= max_depth as usize {
                debug!(
                    id,
                    call_index,
                    depth = max_depth,
                    "skipping invariant frontier beyond campaign depth"
                );
                continue;
            }
            let Some(call) = sequence.get(call_index) else {
                continue;
            };
            let accepted_calls = call_index + 1;
            let terminal_checkpoint = run_depths.contains(&(accepted_calls as u32));
            let Some(selector) = call.call_details.calldata.get(..4).map(Selector::from_slice)
            else {
                continue;
            };
            let mut prefix_executor = self.clone_invariant_executor();
            let mut created_contracts = Vec::new();
            let prefix_targets = FuzzRunIdentifiedContracts::new(
                targeted_contracts.targets().clone(),
                targeted_contracts.is_updatable,
            );
            let prefix_result = sequence[..call_index].iter().try_for_each(|prefix_call| {
                if !prefix_targets.targets().can_replay(prefix_call)
                    || !sender_filters.allows(prefix_call.sender)
                {
                    return Err(eyre::eyre!(
                        "frontier prefix call is not eligible for this campaign"
                    ));
                }
                execute_tx_and_register_created(
                    &mut prefix_executor,
                    prefix_call,
                    &prefix_targets,
                    dynamic_target_ctx,
                    &mut created_contracts,
                )
            });
            if let Err(err) = prefix_result {
                debug!(%err, id, "failed to replay invariant frontier prefix");
                continue;
            }
            if !sender_filters.allows(call.sender) {
                debug!(id, sender = %call.sender, "skipping invariant frontier with forbidden sender");
                continue;
            }
            let invariant_target = {
                let targets = prefix_targets.targets();
                targets.get(&call.call_details.target).and_then(|contract| {
                    contract.fuzzed_function_by_selector(selector).map(|function| {
                        SymbolicInvariantTarget {
                            address: call.call_details.target,
                            contract_name: Some(contract.identifier.clone()),
                            function: function.clone(),
                        }
                    })
                })
            };
            let Some(invariant_target) = invariant_target else {
                debug!(id, selector = %selector, "skipping invariant frontier with unknown target function");
                continue;
            };
            let function = &invariant_target.function;
            let Ok(args) = function.abi_decode_input(&call.call_details.calldata[4..]) else {
                debug!(id, selector = %selector, "skipping invariant frontier with invalid calldata");
                continue;
            };

            let input =
                SymbolicConcreteInput { args, calldata: call.call_details.calldata.clone() };
            let property_target_reported = if invariant_contract.call_after_invariant {
                reported_invariants.contains(&invariant_contract.anchor_idx)
                    || after_invariant_reported
            } else {
                reported_invariants.len() == invariant_contract.invariant_fns.len()
            };
            if !is_optimization
                && self.config.symbolic.check_invariant_frontiers
                && !property_target_reported
                && checked_property_calls.insert((
                    frontier.sequence_index.expect("frontier sequence index was validated"),
                    call_index,
                ))
            {
                let mut invariant_indexes = if invariant_contract.call_after_invariant {
                    vec![invariant_contract.anchor_idx]
                } else {
                    (0..invariant_contract.invariant_fns.len())
                        .filter(|idx| !reported_invariants.contains(idx))
                        .collect::<Vec<_>>()
                };
                if invariant_indexes.len() > 1 {
                    let rotation = (checked_property_calls.len() - 1) % invariant_indexes.len();
                    invariant_indexes.rotate_left(rotation);
                }
                for (_, _, solved_sequence) in self.solve_invariants_from_frontier_prefix(
                    invariant_contract,
                    &invariant_indexes,
                    &prefix_executor,
                    &invariant_target,
                    call.sender,
                    &sequence[..call_index],
                ) {
                    let (broken_invariants, after_invariant_failure) = self
                        .replay_invariant_checkpoints(
                            invariant_contract,
                            invariant_config,
                            &solved_sequence,
                            terminal_checkpoint,
                        );
                    for (invariant_idx, replay) in broken_invariants {
                        if reported_invariants.insert(invariant_idx) {
                            confirmed_failures.push(ConfirmedFrontierInvariantFailure {
                                invariant_idx,
                                call_sequence: solved_sequence.clone(),
                                replay,
                            });
                        }
                    }
                    if let Some(replay) = after_invariant_failure
                        && !after_invariant_reported
                    {
                        after_invariant_reported = true;
                        confirmed_failures.push(ConfirmedFrontierInvariantFailure {
                            invariant_idx: invariant_contract.anchor_idx,
                            call_sequence: solved_sequence.clone(),
                            replay,
                        });
                    }
                    match persist_corpus_seed(&invariant_config.corpus, solved_sequence) {
                        Ok(path) => {
                            if let Some(path) = path {
                                debug!(id, path = %path.display(), "persisted property-directed invariant frontier seed");
                            }
                        }
                        Err(err) => {
                            warn!(%err, id, "failed to persist property-directed invariant frontier seed");
                        }
                    }
                }
            }

            let mut symbolic = SymbolicExecutor::new(self.config.symbolic.clone());
            let target = frontier.target();
            let search = symbolic.search_branch_target(SymbolicRunInput {
                executor: ExecutorView::new(&prefix_executor).with_project(
                    &self.cr.mcr.known_contracts,
                    &self.cr.mcr.invariant_literals,
                    &self.cr.mcr.source_constants,
                ),
                target: call.call_details.target,
                sender: call.sender,
                function,
                value: U256::ZERO,
                ffi_enabled: self.config.ffi,
                collect_success_input: false,
                corpus_seeds: vec![input],
                branch_target: Some(target),
                fuzz_fail_on_revert: None,
            });
            if let SymbolicRunResult::Incomplete { kind, reason, .. } = &search.execution {
                debug!(
                    id,
                    ?kind,
                    %reason,
                    candidates = search.candidates.len(),
                    "targeted invariant frontier incomplete"
                );
            } else if search.candidates.is_empty() {
                debug!(id, "targeted invariant frontier produced no branch-flipping input");
            }

            let mut selected_branch_seed = None;
            let mut selected_failure_seed = false;
            for solved_input in search.candidates {
                let mut solved_sequence = sequence[..=call_index].to_vec();
                solved_sequence[call_index].call_details.calldata = solved_input.calldata;
                let mut replay_executor = prefix_executor.clone();
                replay_executor.inspector_mut().collect_evm_cmp_log(true);
                let replay_result =
                    match execute_tx(&mut replay_executor, &solved_sequence[call_index]) {
                        Ok(result) => result,
                        Err(err) => {
                            debug!(%err, id, "failed to replay solved invariant frontier");
                            continue;
                        }
                    };
                let comparisons = replay_result.evm_cmp_values.as_deref().unwrap_or_default();
                let branch_flipped = frontier_comparison_flipped(
                    frontier.site,
                    frontier.operands.result,
                    comparisons,
                );
                let assertion_failure =
                    did_fail_on_assert(&replay_result, &replay_result.state_changeset);
                let accepted = replay_result.result.as_ref() != MAGIC_ASSUME
                    && (!replay_result.reverted || fail_on_revert || assertion_failure);
                if !branch_flipped || !accepted {
                    debug!(
                        id,
                        branch_flipped,
                        reverted = replay_result.reverted,
                        fail_on_revert,
                        "solved invariant frontier was not eligible during concrete replay"
                    );
                    continue;
                }
                let (broken_invariants, after_invariant_failure) = self
                    .replay_invariant_checkpoints(
                        invariant_contract,
                        invariant_config,
                        &solved_sequence,
                        terminal_checkpoint,
                    );
                let newly_broken_invariants = broken_invariants
                    .iter()
                    .filter(|(idx, _)| reported_invariants.insert(*idx))
                    .collect::<Vec<_>>();
                let after_invariant_failure =
                    after_invariant_failure.filter(|_| !after_invariant_reported);
                if !newly_broken_invariants.is_empty() || after_invariant_failure.is_some() {
                    for (invariant_idx, replay) in newly_broken_invariants {
                        confirmed_failures.push(ConfirmedFrontierInvariantFailure {
                            invariant_idx: *invariant_idx,
                            call_sequence: solved_sequence.clone(),
                            replay: replay.clone(),
                        });
                    }
                    if let Some(replay) = after_invariant_failure.clone() {
                        after_invariant_reported = true;
                        confirmed_failures.push(ConfirmedFrontierInvariantFailure {
                            invariant_idx: invariant_contract.anchor_idx,
                            call_sequence: solved_sequence.clone(),
                            replay,
                        });
                    }
                    match persist_corpus_seed(&invariant_config.corpus, solved_sequence.clone()) {
                        Ok(path) => {
                            if let Some(path) = path {
                                debug!(
                                    id,
                                    ?broken_invariants,
                                    ?after_invariant_failure,
                                    path = %path.display(),
                                    "persisted property-breaking branch frontier seed"
                                );
                            }
                        }
                        Err(err) => {
                            warn!(%err, id, "failed to persist property-breaking branch frontier seed");
                        }
                    }
                }

                if assertion_failure || replay_result.reverted {
                    if !selected_failure_seed {
                        selected_branch_seed = Some(solved_sequence);
                        selected_failure_seed = true;
                    }
                } else {
                    selected_branch_seed.get_or_insert(solved_sequence);
                }
            }
            if let Some(sequence) = selected_branch_seed {
                match persist_corpus_seed(&invariant_config.corpus, sequence) {
                    Ok(Some(path)) => {
                        debug!(id, path = %path.display(), "persisted targeted invariant frontier seed");
                    }
                    Ok(None) => {}
                    Err(err) => {
                        warn!(%err, id, "failed to persist targeted invariant frontier seed");
                    }
                }
            }
        }
        confirmed_failures
    }

    /// Runs a fuzz test symbolically and writes the input it finds to the corpus. Returns the
    /// calldata of that input when the test fails with it.
    fn try_seed_fuzz_corpus_symbolically(
        &self,
        func: &Function,
        fuzz_config: &FuzzConfig,
    ) -> Option<Bytes> {
        if !self.config.symbolic.seed_corpus || !func.test_function_kind().is_fuzz_test() {
            return None;
        }
        if fuzz_config.corpus.corpus_dir.is_none() {
            let _ = sh_warn!(
                "`--symbolic-seed-corpus` requires `--fuzz-corpus-dir` or `fuzz.corpus_dir`; \
                 skipping symbolic corpus seeding"
            );
            return None;
        }

        let mut symbolic = SymbolicExecutor::new(self.config.symbolic.clone());
        let result = symbolic.run(SymbolicRunInput {
            fuzz_fail_on_revert: Some(fuzz_config.fail_on_revert),
            ..self.symbolic_run_input(func, self.sender, true, Vec::new(), None)
        });

        let (inputs, expect_failure) = match result {
            SymbolicRunResult::Safe { success_input: Some(input), .. } => (vec![input], false),
            SymbolicRunResult::Safe { success_input: None, .. } => {
                warn!(test = %func.signature(), "symbolic fuzz corpus seeding found no successful input");
                return None;
            }
            SymbolicRunResult::Incomplete { kind, reason, .. } => {
                warn!(?kind, %reason, test = %func.signature(), "symbolic fuzz corpus seeding incomplete");
                return None;
            }
            SymbolicRunResult::Skipped { .. } => {
                warn!(test = %func.signature(), "symbolic fuzz corpus seeding skipped");
                return None;
            }
            SymbolicRunResult::Counterexample { args, calldata, fallback, .. } => {
                (counterexample_inputs(args, calldata, fallback), true)
            }
        };

        let Some(input) = inputs.into_iter().find(|input| {
            self.symbolic_fuzz_seed_replay(self.sender, input, fuzz_config) == Some(!expect_failure)
        }) else {
            warn!(test = %func.signature(), "symbolic fuzz corpus seed did not replay with the expected outcome");
            return None;
        };

        if let Err(err) = self.persist_symbolic_fuzz_seed(
            &fuzz_config.corpus,
            self.sender,
            input.calldata.clone(),
        ) {
            warn!(%err, test = %func.signature(), "failed to persist symbolic fuzz corpus seed");
        }
        expect_failure.then_some(input.calldata)
    }

    /// Persists a concretely confirmed symbolic input as a fuzz corpus seed.
    fn persist_symbolic_fuzz_seed(
        &self,
        corpus: &FuzzCorpusConfig,
        sender: Address,
        calldata: Bytes,
    ) -> foundry_common::fs::Result<Option<PathBuf>> {
        persist_corpus_seed(
            corpus,
            vec![BasicTxDetails {
                warp: None,
                roll: None,
                sender,
                call_details: CallDetails {
                    target: self.address,
                    calldata,
                    value: Some(U256::ZERO),
                    gas_price: None,
                    gas_starvation: None,
                },
            }],
        )
    }

    /// Replays a symbolic seed concretely: `Some(success)`, or `None` if the input was rejected.
    fn symbolic_fuzz_seed_replay(
        &self,
        sender: Address,
        input: &SymbolicConcreteInput,
        fuzz_config: &FuzzConfig,
    ) -> Option<bool> {
        let raw = self
            .clone_executor()
            .call_raw(sender, self.address, input.calldata.clone(), U256::ZERO)
            .ok()?;
        if raw.result.as_ref() == MAGIC_ASSUME {
            return None;
        }
        Some(
            should_ignore_revert(
                fuzz_config.fail_on_revert,
                self.address,
                raw.reverter,
                self.executor.inspector().extra_cheatcode_addresses(),
            ) || self.executor.is_raw_call_success(
                self.address,
                Cow::Borrowed(&raw.state_changeset),
                &raw,
            ),
        )
    }

    /// Runs a table test.
    /// The parameters dataset (table) is created from defined parameter fixtures, therefore each
    /// test table parameter should have the same number of fixtures defined.
    /// E.g. for table test
    /// - `table_test(uint256 amount, bool swap)` fixtures are defined as
    /// - `uint256[] public fixtureAmount = [2, 5]`
    /// - `bool[] public fixtureSwap = [true, false]` The `table_test` is then called with the pair
    ///   of args `(2, true)` and `(5, false)`.
    fn run_table_test(mut self, func: &Function) -> TestResult {
        // Prepare unit test execution.
        if self.prepare_test(func).is_err() {
            return self.result;
        }

        // Extract and validate fixtures for the first table test parameter.
        let Some(first_param) = func.inputs.first() else {
            self.result.single_fail(Some("Table test should have at least one parameter".into()));
            return self.result;
        };

        let Some(first_param_fixtures) =
            &self.setup.fuzz_fixtures.param_fixtures(first_param.name())
        else {
            self.result.single_fail(Some("Table test should have fixtures defined".into()));
            return self.result;
        };

        if first_param_fixtures.is_empty() {
            self.result.single_fail(Some("Table test should have at least one fixture".into()));
            return self.result;
        }

        let fixtures_len = first_param_fixtures.len();
        let mut table_fixtures = vec![&first_param_fixtures[..]];

        // Collect fixtures for remaining parameters.
        for param in &func.inputs[1..] {
            let param_name = param.name();
            let Some(fixtures) = &self.setup.fuzz_fixtures.param_fixtures(param.name()) else {
                self.result.single_fail(Some(format!("No fixture defined for param {param_name}")));
                return self.result;
            };

            if fixtures.len() != fixtures_len {
                self.result.single_fail(Some(format!(
                    "{} fixtures defined for {param_name} (expected {})",
                    fixtures.len(),
                    fixtures_len
                )));
                return self.result;
            }

            table_fixtures.push(&fixtures[..]);
        }

        let progress = self.fuzz_progress(&func.name, None, fixtures_len as u32);

        let mut result = FuzzTestResult::default();

        for i in 0..fixtures_len {
            if self.tcfg.early_exit.should_stop() {
                self.result.table_result(result);
                self.result.interrupt();
                return self.result;
            }

            // Increment progress bar.
            if let Some(progress) = progress.as_ref() {
                progress.inc(1);
            }

            let args = table_fixtures.iter().map(|row| row[i].clone()).collect_vec();
            let Ok((mut raw_call_result, reason)) = self.call_test(func, &args) else {
                return self.result;
            };

            result.gas_by_case.push((raw_call_result.gas_used, raw_call_result.stipend));
            result.logs.extend(raw_call_result.logs.clone());
            Arc::make_mut(&mut result.labels).extend((*raw_call_result.labels).clone());
            HitMaps::merge_opt(&mut result.line_coverage, raw_call_result.line_coverage.clone());

            let is_success =
                self.executor.is_raw_call_mut_success(self.address, &mut raw_call_result);
            // Record counterexample if test fails.
            if !is_success {
                result.counterexample =
                    Some(CounterExample::Single(BaseCounterExample::from_fuzz_call(
                        Bytes::from(func.abi_encode_input(&args).unwrap()),
                        args,
                        raw_call_result.traces.clone(),
                    )));
                result.reason = reason;
            }
            // Stop on the first failure, or after the last row using its call result for logs
            // and traces.
            if !is_success || i == fixtures_len - 1 {
                result.success = is_success;
                result.traces = raw_call_result.traces;
                result.debug_bytecodes = raw_call_result.debug_bytecodes;
                self.result.table_result(result);
                return self.result;
            }
        }

        self.result
    }

    fn has_reproducing_persisted_invariant_failure(
        &self,
        failure_dir: &Path,
        predicate: &Function,
        fail_on_revert: bool,
        current_settings: &InvariantSettings,
        call_after_invariant: bool,
    ) -> bool {
        let Some(InvariantPersistedFailure {
            mut call_sequence,
            assertion_failure,
            storage,
            failure_site,
            ..
        }) = persisted_invariant_failure_with_warnings(
            failure_dir,
            predicate,
            current_settings,
            false,
        )
        else {
            return false;
        };
        let replay_contract = InvariantContract::new(
            self.address,
            self.cr.name,
            vec![(predicate, fail_on_revert)],
            0,
            call_after_invariant,
            &self.cr.contract.abi,
        );
        let Ok((_, replay)) = self.replay_persisted_call_sequence(
            &replay_contract,
            &mut call_sequence,
            assertion_failure,
            &storage,
        ) else {
            return false;
        };
        if replay.success {
            return false;
        }
        let Some(confirmed_failure_site) =
            replay.failure_site.map(SymbolicInvariantFailureSite::from)
        else {
            return false;
        };
        failure_site.is_none_or(|expected| expected == confirmed_failure_site)
    }

    #[expect(clippy::too_many_arguments)]
    fn take_precomputed_symbolic_invariant(
        &self,
        bucket: &SymbolicInvariantSuiteBucket<'_>,
        anchor: &Function,
        evm: &InvariantExecutor<'_, FEN>,
        targeted: &FuzzRunIdentifiedContracts,
        sender_filters: &SenderFilters,
        symbolic_targets: &[SymbolicInvariantTarget],
        after_invariant: Option<&Function>,
        anchor_fail_on_revert: bool,
        invariant_config: &InvariantConfig,
        symbolic_config: &SymbolicConfig,
        current_settings: &InvariantSettings,
        shared_invariant_namespace: bool,
        execution_profile: &str,
        execution_pass: &str,
        call_after_invariant: bool,
    ) -> Option<PrecomputedSymbolicInvariant> {
        let map = bucket.results.get_or_init(|| {
            let mut results = HashMap::default();
            if self.cr.tcfg.early_exit.should_stop() {
                return Mutex::new(results);
            }
            let eligible = bucket
                .functions
                .iter()
                .copied()
                .filter(|&pred| {
                    if self.invariant_skip_reason(pred).is_some() {
                        return false;
                    }
                    if pred != anchor
                        && let Some(persist_dir) = invariant_config.failure_persist_dir.clone()
                    {
                        let mut corpus = invariant_config.corpus.clone();
                        let pred_isolated =
                            (!shared_invariant_namespace).then_some(pred.name.as_str());
                        let pred_failure_dir = invariant_suite_paths(
                            &mut corpus,
                            persist_dir,
                            self.cr.name,
                            pred_isolated,
                            execution_profile,
                            execution_pass,
                        );
                        if self.has_reproducing_persisted_invariant_failure(
                            &pred_failure_dir,
                            pred,
                            anchor_fail_on_revert,
                            current_settings,
                            call_after_invariant,
                        ) {
                            return false;
                        }
                    }
                    true
                })
                .collect::<Vec<_>>();
            if eligible.len() < 2 {
                return Mutex::new(results);
            }

            let executor = &evm.executor;
            let make_executor = || {
                ExecutorView::new(executor).with_project(
                    &self.cr.mcr.known_contracts,
                    &self.cr.mcr.invariant_literals,
                    &self.cr.mcr.source_constants,
                )
            };
            let should_stop = || self.cr.tcfg.early_exit.should_stop();
            let mut symbolic = SymbolicExecutor::new(symbolic_config.clone());
            let suite_results = symbolic.run_invariant_suite(SymbolicInvariantSuiteRunInput {
                executor: make_executor(),
                make_executor: &make_executor,
                invariant_address: self.address,
                sender: self.sender,
                invariants: eligible.clone(),
                after_invariant,
                targets: symbolic_targets.to_vec(),
                senders: sender_filters.targeted.clone(),
                excluded_senders: sender_filters.excluded.clone(),
                depth: symbolic_config.invariant_depth as usize,
                min_depth: match invariant_config.depth_mode {
                    InvariantDepthMode::Fixed => symbolic_config.invariant_depth,
                    InvariantDepthMode::Random => *invariant_config.run_depths().start(),
                } as usize,
                check_interval: invariant_config.check_interval,
                fail_on_revert: anchor_fail_on_revert,
                ffi_enabled: self.config.ffi,
                max_workers: Some(rayon::current_num_threads()),
                should_stop: Some(&should_stop),
                dynamic_targets: targeted.is_updatable.then(|| evm.dynamic_target_ctx()),
                excluded_targets: targeted.targets().excluded.clone(),
            });
            if should_stop() {
                return Mutex::new(results);
            }
            for (idx, (pred, result)) in eligible.into_iter().zip(suite_results).enumerate() {
                let unused_length_keys = symbolic
                    .unused_length_keys_for_suite_predicate(idx)
                    .map(str::to_owned)
                    .collect();
                results.insert(
                    pred.signature(),
                    PrecomputedSymbolicInvariant { result, unused_length_keys },
                );
            }
            Mutex::new(results)
        });
        map.lock().unwrap_or_else(std::sync::PoisonError::into_inner).remove(&anchor.signature())
    }

    fn run_invariant_test(
        mut self,
        func: &Function,
        invariants: Vec<(&Function, bool)>,
        shared_invariant_namespace: bool,
        call_after_invariant: bool,
        identified_contracts: &ContractsByAddress,
        symbolic_suite_bucket: Option<&SymbolicInvariantSuiteBucket<'_>>,
    ) -> TestResult {
        let fuzz_failure_replay = self.cr.mcr.tcfg.fuzz_failure_replay;
        let mut invariant_config = self.config.invariant.clone();
        if fuzz_failure_replay {
            invariant_config.runs = 0;
        }
        let invariant_config = &invariant_config;
        let is_optimization = is_optimization_invariant(func);
        let isolated_campaign =
            (is_optimization || !shared_invariant_namespace).then_some(func.name.as_str());

        let mut live_invariants = Vec::new();
        let mut skipped_predicate_results = Vec::new();
        for (invariant, fail_on_revert) in invariants {
            if let Some(reason) = self.invariant_skip_reason(invariant) {
                skipped_predicate_results.push(InvariantPredicateResult {
                    name: invariant.name.clone(),
                    status: TestStatus::Skipped,
                    reason: reason.0,
                });
            } else {
                live_invariants.push((invariant, fail_on_revert));
            }
        }

        if live_invariants.is_empty() {
            let skip_reason = skipped_predicate_results
                .iter()
                .find(|predicate| predicate.name == func.name)
                .and_then(|predicate| predicate.reason.clone());
            self.result
                .invariant_skip_with_predicates(SkipReason(skip_reason), skipped_predicate_results);
            return self.result;
        }
        // Predicates stay in source declaration order; `func` anchors the campaign when it is
        // live.
        let anchor_idx =
            live_invariants.iter().position(|(invariant, _)| *invariant == func).unwrap_or(0);

        // Target discovery runs under the project limit like `setUp`; the campaign cap is set
        // once the targets are selected.
        let mut executor = self.clone_executor();
        self.explain_campaign_svm_reverts(&mut executor);
        if invariant_config.gas_report_samples == 0 {
            // The campaign never reads its call traces or revert diagnostics: a failure and the
            // last run are replayed on a fresh clone of the test executor, which keeps them. The
            // gas report samples are the one consumer, so the tracer stays only while samples
            // are requested. This also drops the revert diagnostic that the setUp pass installed
            // with its temporary tracer, which otherwise runs on every campaign opcode.
            executor.set_trace_requirements(TraceRequirements::none());
        } else {
            // Every campaign call would append its steps to the shared step table. The replays
            // that the debugger shows run on clones of the test executor, which keeps its
            // recorder.
            executor.inspector_mut().debug_recorder = None;
        }
        // Enable edge coverage if running with coverage guided fuzzing or with edge coverage
        // metrics (useful for benchmarking the fuzzer).
        executor.inspector_mut().collect_edge_coverage_with_config(&invariant_config.corpus);
        executor
            .inspector_mut()
            .collect_sancov_edges(invariant_config.corpus.collect_sancov_edges());
        executor
            .inspector_mut()
            .collect_sancov_trace_cmp(invariant_config.corpus.collect_sancov_trace_cmp());
        let mut config = invariant_config.clone();
        if config.call_override && config.corpus.capture_branch_frontiers() {
            let _ = sh_warn!(
                "Invariant frontier capture does not support `invariant.call_override`; running \
                 the campaign without writing frontier artifacts."
            );
            config.corpus.frontier_dir = None;
        }
        let execution_profile = self.tcfg.evm_opts.networks.execution_profile_name();
        let execution_pass = if self.cr.mcr.tcfg.multi_network.all_override_networks.is_empty() {
            "single"
        } else if self.cr.mcr.tcfg.multi_network.pass_network.is_some() {
            "override"
        } else {
            "default"
        };
        let failure_dir = invariant_suite_paths(
            &mut config.corpus,
            invariant_config.failure_persist_dir.clone().unwrap(),
            self.cr.name,
            isolated_campaign,
            execution_profile,
            execution_pass,
        );
        // Snapshot the per-test corpus dir before `config` is moved into `InvariantExecutor`.
        let resolved_corpus_dir = config.corpus.corpus_dir.clone();

        let mut evm = InvariantExecutor::new_with_fuzz_seed(
            executor,
            self.invariant_runner(),
            self.config.fuzz.seed,
            config,
            identified_contracts,
            &self.cr.mcr.known_contracts,
            self.cr.num_invariant_campaign_anchors,
        );

        let predicate_count = live_invariants.len() + skipped_predicate_results.len();
        let invariant_contract = InvariantContract::new(
            self.address,
            self.cr.name,
            live_invariants,
            anchor_idx,
            call_after_invariant,
            &self.cr.contract.abi,
        );
        let anchor = invariant_contract.anchor();
        let is_campaign = predicate_count > 1;
        let invariant_count = is_campaign.then_some(predicate_count);
        let invariant_display_name = if is_campaign {
            Cow::Owned(invariant_campaign_display_name(self.cr.name))
        } else {
            Cow::Borrowed(func.name.as_str())
        };

        // Select the per-test targets once; the campaign, replay and symbolic paths all need the
        // same selection and settings.
        let selection = evm.select_contracts_and_senders(self.address);
        let (sender_filters, targeted, dynamic_targets) = match selection {
            Ok(selected) => selected,
            Err(e) => {
                self.result.invariant_setup_fail(e);
                return self.result;
            }
        };
        if let Some(limit) = self.config.invariant.call_gas_limit {
            evm.executor.set_gas_limit(limit.min(evm.executor.gas_limit()));
        }
        let current_settings = InvariantSettings::new(
            &targeted.targets(),
            dynamic_targets,
            &sender_filters,
            invariant_config.fail_on_revert,
        );
        let setup_fork_block = self.setup.fork_block_number;

        let showmap = self.cr.mcr.tcfg.showmap.as_ref();
        let minimize = self.cr.mcr.tcfg.fuzz_minimize.as_ref();
        if showmap.is_some() || minimize.is_some() {
            let dynamic = evm.dynamic_target_ctx();
            let replay_target = ShowmapReplayTarget {
                stateless: None,
                fuzz_fail_on_revert: false,
                fuzzed_contracts: Some(&targeted),
                invariant_address: Some(self.address),
                invariant_fns: &invariant_contract.invariant_fns,
                invariant_replay: InvariantReplayOptions {
                    check_interval: invariant_config.check_interval,
                    call_after_invariant,
                    is_optimization,
                },
                dynamic: Some(&dynamic),
            };
            // Showmap replay mode: replay the persisted corpus and emit coverage files instead
            // of running the invariant campaign.
            if let Some(showmap) = showmap {
                let corpus_dir = showmap
                    .corpus_dir
                    .clone()
                    .map(|corpus_dir| {
                        let target_dir =
                            invariant_corpus_dir(&corpus_dir, self.cr.name, isolated_campaign);
                        narrow_generated_corpus_root(corpus_dir, target_dir)
                    })
                    .or(resolved_corpus_dir);
                return self.run_showmap(func, &func.name, corpus_dir, showmap, replay_target);
            }
            if let Some(minimize) = minimize {
                let target = self.fuzz_minimize_target_id(&invariant_display_name);
                replay_fuzz_minimize(
                    &mut self.result,
                    minimize,
                    target,
                    &evm.executor,
                    &invariant_config.corpus,
                    replay_target,
                );
                return self.result;
            }
        }

        let progress = self.fuzz_progress(
            &invariant_display_name,
            invariant_config.timeout,
            invariant_config.runs,
        );
        let primary_failure_file = invariant_failure_file(&failure_dir, anchor);

        // Try to replay recorded failure if any. `forge fuzz replay` checks each selected
        // predicate as the replay anchor because merged invariant suites persist failures per
        // predicate, while campaign runs use a stable suite anchor.
        let mut replayed_persisted_invariant = false;
        let mut replayed_predicate_failures = Vec::new();
        let mut confirmed_persisted_invariants = HashSet::default();
        // Normal campaigns must collect secondaries before the anchor's early exit.
        let replay_candidates = invariant_contract
            .invariant_fns
            .iter()
            .copied()
            .sorted_by_key(|(invariant, _)| (*invariant == anchor) != fuzz_failure_replay)
            .collect::<Vec<_>>();
        for (replay_invariant, fail_on_revert) in replay_candidates {
            let Some(InvariantPersistedFailure {
                mut call_sequence,
                assertion_failure,
                storage,
                failure_site,
                fork_block_number,
                ..
            }) = persisted_invariant_failure(&failure_dir, replay_invariant, &current_settings)
            else {
                continue;
            };
            if fuzz_failure_replay {
                warn_fork_block_mismatch(
                    &replay_invariant.name,
                    fork_block_number,
                    setup_fork_block,
                );
            }
            replayed_persisted_invariant = true;
            let replay_anchor_idx = invariant_contract
                .invariant_fns
                .iter()
                .position(|(invariant, _)| *invariant == replay_invariant)
                .expect("replay anchor must be present in invariant_fns");
            let replay_contract = InvariantContract::new(
                self.address,
                self.cr.name,
                invariant_contract.invariant_fns.clone(),
                replay_anchor_idx,
                call_after_invariant,
                &self.cr.contract.abi,
            );
            let Ok((txes, mut replay)) = self.replay_persisted_call_sequence(
                &replay_contract,
                &mut call_sequence,
                assertion_failure,
                &storage,
            ) else {
                continue;
            };
            if replay.success {
                continue;
            }
            let Some(confirmed_failure_site) =
                replay.failure_site.map(SymbolicInvariantFailureSite::from)
            else {
                continue;
            };
            if failure_site.is_some_and(|expected| expected != confirmed_failure_site) {
                continue;
            }
            let is_anchor = replay_invariant == anchor;
            if !fuzz_failure_replay && (!is_anchor || is_campaign) {
                let is_revert = match confirmed_failure_site {
                    SymbolicInvariantFailureSite::SequenceCall { .. }
                        if fail_on_revert && !replay.sequence_assertion_failure =>
                    {
                        true
                    }
                    SymbolicInvariantFailureSite::Invariant { selector, .. }
                        if selector == replay_invariant.selector() =>
                    {
                        false
                    }
                    _ if is_anchor => false,
                    _ => continue,
                };
                confirmed_persisted_invariants.insert(replay_anchor_idx);
                replayed_predicate_failures.push((
                    replay_invariant.name.clone(),
                    InvariantFuzzError::from_replayed_invariant(
                        self.address,
                        replay_invariant,
                        txes,
                        replay.reason,
                        invariant_config,
                        fail_on_revert,
                        assertion_failure,
                        is_revert,
                    ),
                    storage,
                    confirmed_failure_site,
                ));
                if !is_anchor {
                    continue;
                }
                evm.skip_fresh_runs();
                break;
            }
            let warn = "Replayed invariant failure from persisted file. \nRun `forge clean` or remove file to ignore failure and to continue invariant test campaign.";
            if let Some(progress) = &progress {
                progress.set_prefix(format!("{invariant_display_name}\n{warn}\n"));
            } else {
                let _ = sh_warn!("{warn}");
            }

            // If sequence still fails then replay error to collect traces and exit without
            // executing new runs.
            let trace_executor = match self.clone_executor_with_symbolic_storage(&storage) {
                Ok(executor) => executor,
                Err(err) => {
                    error!(%err, "Failed to apply symbolic storage for invariant error replay");
                    self.result.single_fail(Some(err.to_string()));
                    return self.result;
                }
            };
            let mut replay_config = invariant_config.clone();
            // The persisted replay was confirmed at `confirmed_failure_site`; generic shrinking
            // only preserves failure and could append diagnostics from a different failure before
            // the later site check rejects it. This also applies to legacy entries without a site.
            replay_config.shrink_run_limit = 0;
            match self.replay_error(
                replay_config,
                trace_executor,
                &txes,
                None,
                assertion_failure,
                None,
                &[],
                &replay_contract,
                replay_invariant,
                identified_contracts,
                progress.as_ref(),
                None,
                None,
            ) {
                Ok(ReplayErrorResult {
                    counterexample_sequence: sequence, check_result, ..
                }) if !sequence.is_empty() => {
                    call_sequence = sequence;
                    if let Some(updated) = check_result {
                        if updated.failure_site.map(SymbolicInvariantFailureSite::from)
                            != Some(confirmed_failure_site)
                        {
                            continue;
                        }
                        replay = updated;
                    }
                    record_invariant_failure(
                        &invariant_failure_file(&failure_dir, replay_invariant),
                        &call_sequence,
                        &current_settings,
                        assertion_failure,
                        &storage,
                        Some(confirmed_failure_site),
                        None,
                        setup_fork_block,
                    );
                }
                Ok(_) => {}
                Err(err) => {
                    error!(%err, "Failed to replay invariant error");
                }
            }

            self.result.invariant_replay_fail(
                replay,
                &replay_invariant.name,
                None,
                call_sequence.clone(),
            );
            let signature = replay_invariant.signature();
            if let Some(artifact) = self.persist_sequence_artifact(
                &signature,
                &format!("{signature}-replay"),
                self.sequence_calls(&call_sequence),
                self.config.invariant.fail_on_revert,
                &storage,
                None,
                Some(SymbolicInvariantArtifactFailure::Predicate {
                    name: replay_invariant.name.clone(),
                    site: Some(confirmed_failure_site),
                }),
                None,
            ) {
                self.result.add_counterexample_artifact(artifact);
            }
            return self.result;
        }

        if (self.config.symbolic.use_fuzz_frontiers
            || self.config.symbolic.check_invariant_frontiers)
            && !fuzz_failure_replay
        {
            let seeding_config = evm.config();
            let dynamic_target_ctx = evm.dynamic_target_ctx();
            let fresh_failures = self.try_seed_invariant_corpus_from_frontiers(
                &invariant_contract,
                &seeding_config,
                &sender_filters,
                &targeted,
                &dynamic_target_ctx,
                &confirmed_persisted_invariants,
            );
            let mut reported_fresh_invariants = confirmed_persisted_invariants.clone();
            for ConfirmedFrontierInvariantFailure { invariant_idx, call_sequence: txes, replay } in
                fresh_failures
            {
                let replay_invariant = invariant_contract.invariant_fns[invariant_idx].0;
                let fail_on_revert = invariant_contract.invariant_fns[invariant_idx].1;
                let call_sequence = base_counterexamples(
                    &txes,
                    identified_contracts,
                    invariant_config.show_solidity,
                );
                let failure_site = replay
                    .failure_site
                    .map(SymbolicInvariantFailureSite::from)
                    .expect("confirmed frontier failure has a failure site");
                // The result map keeps the first failure per predicate; persist that same one.
                if !reported_fresh_invariants.insert(invariant_idx) {
                    continue;
                }

                record_invariant_failure(
                    &invariant_failure_file(&failure_dir, replay_invariant),
                    &call_sequence,
                    &current_settings,
                    false,
                    &[],
                    Some(failure_site),
                    None,
                    setup_fork_block,
                );
                replayed_predicate_failures.push((
                    replay_invariant.name.clone(),
                    InvariantFuzzError::from_replayed_invariant(
                        self.address,
                        replay_invariant,
                        txes,
                        replay.reason,
                        invariant_config,
                        fail_on_revert,
                        false,
                        false,
                    ),
                    Vec::new(),
                    failure_site,
                ));
            }
        }

        // Replay persisted handler bugs; feed still-reproducing ones into the campaign,
        // delete stale files in place.
        let (mut persisted_handler_failures, mut symbolic_handler_storage) = self
            .replay_persisted_handler_failures(&failure_dir.join("handlers"), &current_settings);

        // `forge fuzz replay` (without `--corpus-dir`) only replays persisted failures and
        // must never start a fresh campaign. If handler bugs still reproduce, surface them
        // through the normal invariant result path below; otherwise report a skip.
        if fuzz_failure_replay && persisted_handler_failures.is_empty() {
            let reason = if replayed_persisted_invariant {
                "no persisted invariant failure reproduced for selected invariants".to_string()
            } else {
                format!("no persisted invariant failure reproduced for {}", anchor.name)
            };
            self.result.single_skip(SkipReason(Some(reason)));
            return self.result;
        }

        let confirmed_anchor_failure =
            replayed_predicate_failures.iter().any(|(name, ..)| name == &anchor.name);
        // A proof mode that an early exit skipped must not leave the campaign's result as a pass.
        let requires_proof = self.config.symbolic.inductive || self.config.symbolic.unbounded;
        // Do not record a symbolic PASS for an anchor already confirmed to fail concretely.
        if (self.config.symbolic.enabled || self.config.symbolic.inductive)
            && !is_optimization
            && !confirmed_anchor_failure
            && (requires_proof || !self.cr.tcfg.early_exit.should_stop())
        {
            let anchor_fail_on_revert = invariant_contract.invariant_fns[anchor_idx].1;
            let after_invariant = call_after_invariant
                .then(|| {
                    self.cr
                        .contract
                        .abi
                        .functions()
                        .find(|func| func.name == "afterInvariant" && func.inputs.is_empty())
                })
                .flatten();
            let symbolic_targets = targeted
                .targets()
                .iter()
                .flat_map(|(address, contract)| {
                    let contract_name = Some(contract.identifier.clone());
                    contract.abi_fuzzed_functions().map(move |function| SymbolicInvariantTarget {
                        address: *address,
                        contract_name: contract_name.clone(),
                        function: function.clone(),
                    })
                })
                .collect::<Vec<_>>();
            // `targetContract` only selects from the contracts that Forge identified in `setUp`,
            // and of these only the ones with a function that changes state.
            let drops_target = self
                .executor
                .call_sol_default(self.address, &IInvariantTest::targetContractsCall {})
                .iter()
                .any(|address| {
                    let targets = targeted.targets();
                    !targets.contains_key(address)
                        && !targets.excluded.contains(address)
                        && identified_contracts.get(address).map_or_else(
                            || !matches!(self.executor.is_empty_code(*address), Ok(true)),
                            |(_, abi)| {
                                abi.fallback.is_some()
                                    && abi.functions().all(|function| {
                                        matches!(
                                            function.state_mutability,
                                            StateMutability::Pure | StateMutability::View
                                        )
                                    })
                            },
                        )
                });
            let unsupported_domain_reason = symbolic_invariant_unsupported_domain_reason(
                invariant_config,
                &symbolic_targets,
                drops_target,
                evm.executor.legacy_assertions(),
            );

            let mut symbolic_invariant_config = invariant_config.clone();
            symbolic_invariant_config.fail_on_revert = anchor_fail_on_revert;
            let symbolic_config = self.config.symbolic.clone();
            let is_inductive = symbolic_config.inductive;
            let incomplete = |kind, reason: &str, stats, replay| {
                SymbolicResult::incomplete(
                    &symbolic_config,
                    kind,
                    reason,
                    stats,
                    replay,
                    SymbolicCallTrace::none(),
                    None,
                )
            };
            let precomputed_symbolic = symbolic_suite_bucket.and_then(|bucket| {
                self.take_precomputed_symbolic_invariant(
                    bucket,
                    anchor,
                    &evm,
                    &targeted,
                    &sender_filters,
                    &symbolic_targets,
                    after_invariant,
                    anchor_fail_on_revert,
                    invariant_config,
                    &symbolic_config,
                    &current_settings,
                    shared_invariant_namespace,
                    execution_profile,
                    execution_pass,
                    call_after_invariant,
                )
            });
            let mut symbolic = SymbolicExecutor::new(symbolic_config.clone());
            let (sym_result, precomputed_unused) = match precomputed_symbolic {
                Some(precomputed) => (precomputed.result, Some(precomputed.unused_length_keys)),
                None if self.cr.tcfg.early_exit.should_stop() => (
                    SymbolicInvariantRunResult::Incomplete {
                        kind: SymbolicStopReason::Timeout,
                        reason: "symbolic execution stopped early".to_string(),
                        stats: SymbolicStats::default(),
                    },
                    None,
                ),
                None => (
                    symbolic.run_invariant(SymbolicInvariantRunInput {
                        executor: ExecutorView::new(&evm.executor).with_project(
                            &self.cr.mcr.known_contracts,
                            &self.cr.mcr.invariant_literals,
                            &self.cr.mcr.source_constants,
                        ),
                        invariant_address: self.address,
                        sender: self.sender,
                        invariant: anchor,
                        after_invariant,
                        targets: symbolic_targets,
                        senders: sender_filters.targeted.clone(),
                        excluded_senders: sender_filters.excluded.clone(),
                        depth: symbolic_config.invariant_depth as usize,
                        min_depth: if is_inductive {
                            *invariant_config.run_depths().start()
                        } else {
                            match invariant_config.depth_mode {
                                InvariantDepthMode::Fixed => symbolic_config.invariant_depth,
                                InvariantDepthMode::Random => {
                                    *invariant_config.run_depths().start()
                                }
                            }
                        } as usize,
                        inductive: is_inductive,
                        inductive_k: symbolic_config.inductive_k as usize,
                        check_interval: invariant_config.check_interval,
                        fail_on_revert: anchor_fail_on_revert,
                        ffi_enabled: self.config.ffi,
                        dynamic_targets: targeted.is_updatable.then(|| evm.dynamic_target_ctx()),
                        excluded_targets: targeted.targets().excluded.clone(),
                    }),
                    None,
                ),
            };
            match sym_result {
                SymbolicInvariantRunResult::Safe(stats) => {
                    if is_inductive {
                        match unsupported_domain_reason {
                            Some(reason) => {
                                let symbolic_result = incomplete(
                                    SymbolicStopReason::Stuck,
                                    reason,
                                    stats,
                                    SymbolicReplayMetadata::not_required(),
                                );
                                self.result.symbolic_result(
                                    TestStatus::Failure,
                                    Some(format!(
                                        "incomplete symbolic execution ({:?}): {reason}",
                                        SymbolicStopReason::Stuck
                                    )),
                                    None,
                                    symbolic_result,
                                );
                                return self.result;
                            }
                            None if replayed_predicate_failures.is_empty()
                                && persisted_handler_failures.is_empty() =>
                            {
                                self.warn_unused_length_keys(anchor, &symbolic);
                                self.result.symbolic_result(
                                    TestStatus::Success,
                                    None,
                                    None,
                                    SymbolicResult::pass(&symbolic_config, stats),
                                );
                                return self.result;
                            }
                            None => {
                                self.warn_unused_length_keys(anchor, &symbolic);
                                self.result
                                    .record_symbolic(SymbolicResult::pass(&symbolic_config, stats));
                            }
                        }
                    } else {
                        match unsupported_domain_reason {
                            Some(reason) if symbolic_config.unbounded => {
                                let symbolic_result = incomplete(
                                    SymbolicStopReason::Stuck,
                                    reason,
                                    stats,
                                    SymbolicReplayMetadata::not_required(),
                                );
                                self.result.symbolic_result(
                                    TestStatus::Failure,
                                    Some(format!(
                                        "incomplete symbolic execution ({:?}): {reason}",
                                        SymbolicStopReason::Stuck
                                    )),
                                    None,
                                    symbolic_result,
                                );
                                return self.result;
                            }
                            Some(reason) => self.result.record_symbolic(incomplete(
                                SymbolicStopReason::Stuck,
                                reason,
                                stats,
                                SymbolicReplayMetadata::not_required(),
                            )),
                            None => {
                                match &precomputed_unused {
                                    Some(unused) => self.warn_unused_length_keys_iter(
                                        anchor,
                                        unused.iter().map(String::as_str),
                                    ),
                                    None => self.warn_unused_length_keys(anchor, &symbolic),
                                }
                                self.result
                                    .record_symbolic(SymbolicResult::pass(&symbolic_config, stats));
                            }
                        }
                    }
                }
                SymbolicInvariantRunResult::Incomplete { kind, reason, stats } => {
                    let symbolic_result =
                        incomplete(kind, &reason, stats, SymbolicReplayMetadata::not_required());
                    if is_inductive || symbolic_config.unbounded {
                        self.result.symbolic_result(
                            TestStatus::Failure,
                            Some(format!("incomplete symbolic execution ({kind:?}): {reason}")),
                            None,
                            symbolic_result,
                        );
                        return self.result;
                    }
                    self.result.record_symbolic(symbolic_result);
                }
                SymbolicInvariantRunResult::Counterexample {
                    kind,
                    sequence,
                    storage,
                    inductive_prestate,
                    inductive_step,
                    from_loop_invariant,
                    needs_unwritten_storage,
                    stats,
                } => 'counterexample: {
                    let is_handler = matches!(kind, SymbolicInvariantCounterexampleKind::Handler);
                    let inductive_phase = is_inductive.then_some(if inductive_step {
                        SymbolicInductivePhase::InductiveStep
                    } else {
                        SymbolicInductivePhase::BaseCase
                    });
                    let symbolic_calls = symbolic_invariant_counterexample_calls(
                        &sequence,
                        identified_contracts,
                        invariant_config.show_solidity,
                    );
                    if inductive_step {
                        // Preserve the exact confirmed inductive transition sequence during replay.
                        symbolic_invariant_config.shrink_run_limit = 0;
                    }
                    let check = SequenceReplay {
                        invariant_config: &symbolic_invariant_config,
                        invariant_contract: &invariant_contract,
                        target_invariant: anchor,
                        assertion_failure: false,
                        storage: &storage,
                        inductive_prestate: inductive_prestate.as_deref(),
                        inductive_step,
                        campaign_failure: None,
                        unchecked_invariants: &[],
                        shrink_deadline: None,
                    };
                    if inductive_step
                        && let Err(reason) = self.verify_inductive_prestate(check, &symbolic_calls)
                    {
                        let res = incomplete(
                            SymbolicStopReason::Error,
                            reason,
                            stats,
                            SymbolicReplayMetadata::mismatch(reason.to_string()),
                        );
                        self.result.symbolic_result(
                            TestStatus::Failure,
                            Some(format!(
                                "incomplete symbolic execution ({:?}): {reason}",
                                SymbolicStopReason::Error
                            )),
                            None,
                            res,
                        );
                        return self.result;
                    }
                    let on_fork = self.executor.backend().active_fork_id().is_some();
                    let replay_mismatch_reason = if from_loop_invariant {
                        "loop invariant violation (or body assertion/revert from havoc'd loop \
                         state) did not concretely replay from initial state; strengthen the loop \
                         invariant or fix the loop body"
                    } else if needs_unwritten_storage && !on_fork {
                        "symbolic invariant counterexample did not replay: it needs a nonzero \
                         value in storage that was never written, which \
                         `symbolic.storage_layout = \"zero_init\"` reads as zero"
                    } else {
                        "symbolic invariant counterexample did not replay"
                    };
                    let replayed = self
                        .symbolic_sequence_failure(check, &symbolic_calls)
                        .ok_or(replay_mismatch_reason)
                        .and_then(|failure| {
                            let handler_site = match failure.failure_site {
                                Some(CheckSequenceFailureSite::SequenceCall {
                                    target,
                                    selector,
                                    fingerprint,
                                }) if is_handler => Some((target, selector, fingerprint)),
                                _ => None,
                            };
                            if is_handler && handler_site.is_none() {
                                return Err("symbolic handler counterexample replayed at a \
                                            non-handler failure site");
                            }
                            Ok((failure, handler_site))
                        });
                    let (failure, handler_site) = match replayed {
                        Ok(replayed) => replayed,
                        Err(reason) => {
                            let res = incomplete(
                                SymbolicStopReason::Error,
                                reason,
                                stats,
                                SymbolicReplayMetadata::mismatch(reason.to_string()),
                            );
                            if is_inductive || symbolic_config.unbounded {
                                self.result.symbolic_result(
                                    TestStatus::Failure,
                                    Some(format!(
                                        "incomplete symbolic execution ({:?}): {reason}",
                                        SymbolicStopReason::Error
                                    )),
                                    None,
                                    res,
                                );
                                return self.result;
                            }
                            self.result.record_symbolic(res);
                            break 'counterexample;
                        }
                    };

                    let txes = symbolic_calls
                        .iter()
                        .map(SymbolicCounterexampleCall::to_basic_tx_details)
                        .collect::<Vec<_>>();
                    let original_sequence_len = txes.len();
                    let failure_site = failure.failure_site.map(SymbolicInvariantFailureSite::from);
                    let (artifact_file_name, artifact_failure) = match handler_site {
                        Some((reverter, selector, fingerprint)) => (
                            format!("handler-{reverter}-{selector}"),
                            SymbolicInvariantArtifactFailure::Handler {
                                name: Some(invariant_handler_failure_name(
                                    identified_contracts,
                                    reverter,
                                    selector,
                                )),
                                reverter,
                                selector,
                                fingerprint,
                            },
                        ),
                        None => (
                            anchor.signature(),
                            SymbolicInvariantArtifactFailure::Predicate {
                                name: anchor.name.clone(),
                                site: failure_site,
                            },
                        ),
                    };
                    let replayed = match self.replay_invariant_error_sequence(
                        SequenceReplay {
                            assertion_failure: is_handler,
                            campaign_failure: failure
                                .failure_site
                                .zip(failure.raw_failure.as_ref()),
                            ..check
                        },
                        &txes,
                        None,
                        identified_contracts,
                        &current_settings,
                        SequenceArtifactSpec {
                            file_name: &artifact_file_name,
                            fail_on_revert: is_handler || anchor_fail_on_revert,
                            failure: Some(artifact_failure),
                            inductive_phase,
                        },
                        progress.as_ref(),
                        Some((1, 1)),
                    ) {
                        Ok(replayed) => replayed,
                        Err(err) => {
                            let reason = format!("symbolic invariant replay failed: {err}");
                            let res = incomplete(
                                SymbolicStopReason::Error,
                                &reason,
                                stats,
                                SymbolicReplayMetadata::error(reason.clone()),
                            );
                            if is_inductive || symbolic_config.unbounded {
                                self.result.symbolic_result(
                                    TestStatus::Failure,
                                    Some(format!(
                                        "incomplete symbolic execution ({:?}): {reason}",
                                        SymbolicStopReason::Error
                                    )),
                                    None,
                                    res,
                                );
                                return self.result;
                            }
                            self.result.record_symbolic(res);
                            break 'counterexample;
                        }
                    };
                    let ReplayedInvariantSequence {
                        call_sequence,
                        artifact,
                        minimization,
                        fork_block_number,
                        reasons,
                    } = replayed;
                    let mut symbolic_result = SymbolicResult::fail_counterexample_sequence(
                        &symbolic_config,
                        stats,
                        SymbolicCallTrace::test_result_traces(!self.result.traces.is_empty()),
                    );
                    if let Some(phase) = inductive_phase {
                        symbolic_result = symbolic_result.with_inductive_phase(phase);
                    }
                    if let Some(artifact) = artifact.clone() {
                        symbolic_result = symbolic_result.with_artifact(artifact);
                    }
                    if let Some(minimization) = minimization.clone() {
                        symbolic_result = symbolic_result.with_minimization(minimization);
                    }
                    let base_reason =
                        minimized_reason(failure.reason, reasons).unwrap_or_else(|| {
                            if is_handler {
                                "symbolic handler counterexample".to_string()
                            } else {
                                "symbolic invariant counterexample".to_string()
                            }
                        });
                    let reason = if inductive_step {
                        format!(
                            "inductive step counterexample (from arbitrary invariant-satisfying \
                             pre-state): {base_reason}"
                        )
                    } else {
                        base_reason
                    };

                    if let Some((reverter, selector, fingerprint)) = handler_site {
                        let call_sequence =
                            call_sequence.iter().map(base_counterexample_to_tx).collect::<Vec<_>>();
                        if inductive_step {
                            let handler_name = invariant_handler_failure_name(
                                identified_contracts,
                                reverter,
                                selector,
                            );
                            let counterexample = (!call_sequence.is_empty()).then(|| {
                                CounterExample::Sequence(
                                    original_sequence_len,
                                    base_counterexamples(
                                        &call_sequence,
                                        identified_contracts,
                                        invariant_config.show_solidity,
                                    ),
                                )
                            });
                            self.result.invariant_result(
                                invariant_kind(1, failure.calls_count, failure.reverts),
                                InvariantOutcome {
                                    fork_block_number,
                                    handler_failures: vec![InvariantFailure::Handler {
                                        name: handler_name,
                                        reverter,
                                        selector,
                                        reason,
                                        counterexample,
                                        artifact,
                                    }],
                                    invariant_count,
                                    ..Default::default()
                                },
                            );
                            self.result.record_symbolic(symbolic_result);
                            return self.result;
                        }
                        symbolic_handler_storage.insert(
                            (reverter, selector, fingerprint),
                            SymbolicHandlerReplayStorage {
                                call_sequence: call_sequence.clone(),
                                assignments: storage,
                                fingerprint_provenance: None,
                            },
                        );
                        persisted_handler_failures.insert(
                            (reverter, selector),
                            InvariantFuzzError::HandlerAssertion(HandlerAssertionFailure {
                                reverter,
                                selector,
                                call_sequence,
                                original_sequence_len,
                                revert_reason: reason,
                                fork_block_number: None,
                                edge_fingerprint: fingerprint,
                            }),
                        );
                        self.result.record_symbolic(symbolic_result);
                        break 'counterexample;
                    }

                    if !inductive_step {
                        record_invariant_failure(
                            &primary_failure_file,
                            &call_sequence,
                            &current_settings,
                            false,
                            &storage,
                            failure_site,
                            None,
                            setup_fork_block,
                        );
                    }
                    let mut invariant_failures = vec![InvariantFailure::Predicate {
                        name: anchor.name.clone(),
                        reason,
                        counterexample: Some(CounterExample::Sequence(
                            original_sequence_len,
                            call_sequence,
                        )),
                        artifact,
                        minimization,
                        persisted_path: primary_failure_file,
                        is_anchor: true,
                    }];
                    for (invariant, _) in &invariant_contract.invariant_fns {
                        if let Some((_, error, _, _)) = replayed_predicate_failures
                            .iter()
                            .find(|(name, ..)| name == &invariant.name)
                            && let Some(calls) = failed_invariant_calls(error)
                        {
                            invariant_failures.push(InvariantFailure::Predicate {
                                name: invariant.name.clone(),
                                reason: error.revert_reason().unwrap_or_default(),
                                counterexample: Some(CounterExample::Sequence(
                                    calls.len(),
                                    base_counterexamples(
                                        calls,
                                        identified_contracts,
                                        invariant_config.show_solidity,
                                    ),
                                )),
                                artifact: None,
                                minimization: None,
                                persisted_path: invariant_failure_file(&failure_dir, invariant),
                                is_anchor: false,
                            });
                        }
                    }
                    let invariant_predicate_results = if is_campaign {
                        self.sort_predicate_results(
                            invariant_failures
                                .iter()
                                .map(|failure| InvariantPredicateResult {
                                    name: failure.name().to_string(),
                                    status: TestStatus::Failure,
                                    reason: Some(failure.reason().to_string()),
                                })
                                .chain(skipped_predicate_results),
                        )
                    } else {
                        Vec::new()
                    };
                    self.result.invariant_result(
                        invariant_kind(1, failure.calls_count, failure.reverts),
                        InvariantOutcome {
                            fork_block_number,
                            failures: invariant_failures,
                            predicate_results: invariant_predicate_results,
                            failure_dir: (!inductive_step).then_some(failure_dir),
                            invariant_count,
                            ..Default::default()
                        },
                    );
                    self.result.record_symbolic(symbolic_result);
                    return self.result;
                }
            }
        }

        if self.config.symbolic.live && !is_optimization {
            if invariant_config.call_override {
                let _ = sh_warn!(
                    "Live symbolic assistance does not support invariant.call_override; running concrete campaign only."
                );
            } else {
                let executor = self.clone_invariant_executor();
                let targets = targeted.targets().clone();
                let senders = sender_filters.clone();
                let config = self.config.symbolic.clone();
                let ffi_enabled = self.config.ffi;
                let runtime = tokio::runtime::Handle::current();
                let solver = LiveInvariantSolver::spawn(
                    executor,
                    &self.config.symbolic,
                    move |executor, frontier, deadline, queries| {
                        let _guard = runtime.enter();
                        solve_live_invariant_frontier(
                            executor,
                            &targets,
                            &senders,
                            &config,
                            ffi_enabled,
                            frontier,
                            deadline,
                            queries,
                        )
                    },
                );
                match solver {
                    Ok(solver) => evm.set_live_solver(solver),
                    Err(err) => {
                        self.result.invariant_setup_fail(err);
                        return self.result;
                    }
                }
            }
        }
        let mut invariant_result = match evm.invariant_fuzz(
            invariant_contract.clone(),
            sender_filters,
            &targeted,
            &self.setup.fuzz_fixtures,
            self.build_fuzz_state(true, None),
            progress.as_ref(),
            &self.tcfg.early_exit,
            persisted_handler_failures,
        ) {
            Ok(x) => x,
            Err(e) if replayed_predicate_failures.is_empty() => {
                self.result.invariant_setup_fail(e);
                return self.result;
            }
            Err(e) => {
                warn!(%e, "invariant campaign setup failed after replay-confirmed frontier failure");
                Default::default()
            }
        };
        self.result.symbolic_live = invariant_result.symbolic_live.take();
        let mut replayed_predicate_metadata = BTreeMap::new();
        for (name, failure, storage, failure_site) in replayed_predicate_failures {
            if let Entry::Vacant(entry) = invariant_result.errors.entry(name) {
                replayed_predicate_metadata.insert(entry.key().clone(), (storage, failure_site));
                entry.insert(failure);
            }
        }
        // Merge coverage collected during invariant run with test setup coverage.
        self.result.merge_coverages(invariant_result.line_coverage);

        let mut counterexample = None;
        // Success requires zero predicate breaks *and* zero handler-side assertion bugs.
        let success =
            invariant_result.errors.is_empty() && invariant_result.handler_errors.is_empty();
        let single_failure =
            invariant_result.errors.len() + invariant_result.handler_errors.len() == 1;
        let mut fork_block_number = invariant_result.fork_block_number;
        let mut invariant_failures = Vec::new();
        let mut any_failure_persisted = false;

        if success {
            let replay_start = self.result.traces.len();
            if let Some(best_value) = invariant_result.optimization_best_value {
                // Optimization mode: replay and shrink to find shortest best sequence.
                let targets = targeted.targets().keys().copied().collect::<Vec<_>>();
                match self.replay_error(
                    evm.config(),
                    self.clone_invariant_executor(),
                    &invariant_result.optimization_best_sequence,
                    None,
                    false,
                    Some(best_value),
                    &targets,
                    &invariant_contract,
                    anchor,
                    identified_contracts,
                    progress.as_ref(),
                    invariant_result.shrink_deadline,
                    None,
                ) {
                    Ok(ReplayErrorResult {
                        counterexample_sequence: sequence,
                        optimization_value,
                        ..
                    }) if !sequence.is_empty() => {
                        if !invariant_result.gas_report_traces.is_empty() {
                            self.result.gas_report_skip =
                                replay_start..replay_start + sequence.len();
                        }
                        counterexample = Some(CounterExample::Sequence(
                            invariant_result.optimization_best_sequence.len(),
                            sequence,
                        ));
                        // Shrinking can reach a higher value than the campaign did.
                        if let Some(value) = optimization_value
                            && value > best_value
                        {
                            invariant_result.optimization_best_value = Some(value);
                        }
                    }
                    Err(err) => {
                        error!(%err, "Failed to replay optimization best sequence");
                    }
                    _ => {}
                }
            } else if let Err(err) = replay_run(
                // Standard check mode: replay last run for traces.
                &invariant_contract,
                anchor,
                self.clone_invariant_executor(),
                &self.cr.mcr.known_contracts,
                identified_contracts.clone(),
                &mut self.result.logs.execution,
                &mut self.result.traces,
                &mut self.result.debug_bytecodes,
                &mut self.result.line_coverage,
                &mut self.result.deprecated_cheatcodes,
                &invariant_result.last_run_inputs,
                invariant_config.show_solidity,
            ) {
                error!(%err, "Failed to replay last invariant run");
            } else if !invariant_result.gas_report_traces.is_empty() {
                // Replay adds one trace per input before the invariant and afterInvariant.
                self.result.gas_report_skip =
                    replay_start..replay_start + invariant_result.last_run_inputs.len();
            }
        } else {
            // Total broken invariants in this campaign, used to decorate the shrink progress bar
            // with `[i/N]`. `errors` keys cover both the anchor and any broken secondaries.
            let total_broken = invariant_result.errors.len();
            // The anchor is shrunk first (as `[1/N]`); secondaries follow and only advance the
            // counter when they are actually shrunk so it matches user-visible progress.
            let mut next_position = 2usize;
            let order = std::iter::once(anchor_idx).chain(
                (0..invariant_contract.invariant_fns.len()).filter(|idx| *idx != anchor_idx),
            );
            for idx in order {
                let is_anchor = idx == anchor_idx;
                let invariant = invariant_contract.invariant_fns[idx].0;
                let Some(error) = invariant_result.errors.get(&invariant.name) else {
                    continue;
                };
                let persisted_path = invariant_failure_file(&failure_dir, invariant);
                let (case_data, calls) = match error {
                    InvariantFuzzError::BrokenInvariant(case_data)
                    | InvariantFuzzError::Revert(case_data) => {
                        (case_data, failed_invariant_calls(error).unwrap_or_default())
                    }
                    // Non-replayable anchor errors (e.g. `MaxAssumeRejects`) still get an entry,
                    // without a counterexample, so the reason is rendered.
                    _ if is_anchor => {
                        invariant_failures.push(InvariantFailure::Predicate {
                            name: invariant.name.clone(),
                            reason: error.revert_reason().unwrap_or_default(),
                            counterexample: None,
                            artifact: None,
                            minimization: None,
                            persisted_path,
                            is_anchor,
                        });
                        continue;
                    }
                    _ => continue,
                };
                let replayed_metadata = replayed_predicate_metadata.get(&invariant.name);

                // On Ctrl+C: skip the (potentially long) secondary replay+shrink, but still
                // persist the un-shrunk sequence so the next run targeting this invariant picks
                // it up and shrinks from the saved counterexample. The current run's output
                // still gets a terse `name: reason` line via the no-counterexample path.
                let replayed = if !is_anchor && self.tcfg.early_exit.should_stop() {
                    if replayed_metadata.is_none() {
                        record_invariant_failure(
                            &persisted_path,
                            &base_counterexamples(
                                calls,
                                identified_contracts,
                                invariant_config.show_solidity,
                            ),
                            &current_settings,
                            case_data.assertion_failure,
                            &[],
                            None,
                            None,
                            setup_fork_block,
                        );
                    }
                    any_failure_persisted = true;
                    None
                } else {
                    let position = if is_anchor {
                        1
                    } else {
                        next_position += 1;
                        next_position - 1
                    };
                    let mut replay_config = invariant_config.clone();
                    if replayed_metadata.is_some() {
                        // The persisted failure site was validated before entering the
                        // campaign. The generic shrinker only preserves failure, not its site,
                        // so shrinking here could misattribute a different failure to this
                        // predicate.
                        replay_config.shrink_run_limit = 0;
                    }
                    let (storage, artifact_failure) = match replayed_metadata {
                        Some((storage, site)) => (
                            storage.as_slice(),
                            Some(SymbolicInvariantArtifactFailure::Predicate {
                                name: invariant.name.clone(),
                                site: Some(*site),
                            }),
                        ),
                        None => (&[][..], None),
                    };
                    let signature = invariant.signature();
                    match self.replay_invariant_error_sequence(
                        SequenceReplay {
                            invariant_config: &replay_config,
                            invariant_contract: &invariant_contract,
                            target_invariant: invariant,
                            assertion_failure: case_data.assertion_failure,
                            storage,
                            inductive_prestate: None,
                            inductive_step: false,
                            campaign_failure: case_data
                                .campaign_failure
                                .as_ref()
                                .map(|(site, failure)| (*site, failure)),
                            unchecked_invariants: &case_data.unchecked_invariants,
                            shrink_deadline: invariant_result.shrink_deadline,
                        },
                        calls,
                        Some(case_data.inner_sequence.clone()),
                        identified_contracts,
                        &current_settings,
                        SequenceArtifactSpec {
                            file_name: &signature,
                            fail_on_revert: self.config.invariant.fail_on_revert,
                            failure: artifact_failure,
                            inductive_phase: None,
                        },
                        progress.as_ref(),
                        Some((position, total_broken)),
                    ) {
                        // An `afterInvariant` failure can need no calls, so its empty sequence is
                        // still persisted when replaying it fails in that hook.
                        Ok(replayed)
                            if !replayed.call_sequence.is_empty()
                                || (case_data.after_invariant
                                    && self
                                        .replay_persisted_call_sequence(
                                            &invariant_contract,
                                            &mut [],
                                            false,
                                            storage,
                                        )
                                        .is_ok_and(|(_, outcome)| {
                                            matches!(
                                                outcome.failure_site,
                                                Some(
                                                    CheckSequenceFailureSite::AfterInvariant { .. }
                                                )
                                            )
                                        })) =>
                        {
                            if single_failure {
                                fork_block_number =
                                    replayed.fork_block_number.or(fork_block_number);
                            }
                            // Keep all replay metadata for a seeded persisted failure. A fresh
                            // campaign error takes precedence and is persisted normally.
                            if replayed_metadata.is_none() {
                                record_invariant_failure(
                                    &persisted_path,
                                    &replayed.call_sequence,
                                    &current_settings,
                                    case_data.assertion_failure,
                                    &[],
                                    None,
                                    None,
                                    setup_fork_block,
                                );
                            }
                            any_failure_persisted = true;
                            Some(replayed)
                        }
                        Ok(_) => None,
                        Err(err) => {
                            error!(%err, "Failed to replay invariant error");
                            None
                        }
                    }
                };
                let (counterexample, artifact, minimization, reasons) = match replayed {
                    Some(replayed) => (
                        Some(CounterExample::Sequence(calls.len(), replayed.call_sequence)),
                        replayed.artifact,
                        replayed.minimization,
                        replayed.reasons,
                    ),
                    None => (None, None, None, None),
                };
                invariant_failures.push(InvariantFailure::Predicate {
                    name: invariant.name.clone(),
                    reason: minimized_reason(error.revert_reason(), reasons).unwrap_or_default(),
                    counterexample,
                    artifact,
                    minimization,
                    persisted_path,
                    is_anchor,
                });
            }
        }

        let invariant_failure_dir = any_failure_persisted.then(|| failure_dir.clone());
        let invariant_predicate_results = if is_campaign {
            let failures_by_name = invariant_failures
                .iter()
                .map(|failure| (failure.name(), failure))
                .collect::<BTreeMap<_, _>>();
            self.sort_predicate_results(
                invariant_contract
                    .invariant_fns
                    .iter()
                    .map(|(invariant, _)| {
                        let failure = failures_by_name.get(invariant.name.as_str());
                        InvariantPredicateResult {
                            name: invariant.name.clone(),
                            status: if failure.is_some() {
                                TestStatus::Failure
                            } else {
                                TestStatus::Success
                            },
                            reason: failure.map(|failure| failure.reason().to_string()),
                        }
                    })
                    .chain(skipped_predicate_results),
            )
        } else {
            Vec::new()
        };

        // Convert handler-side assertion bugs into render-ready entries. The name is a
        // best-effort `Contract::function` from `identified_contracts`, falling back to
        // `0xreverter::0xselector`. Map is keyed by `(reverter, selector)` site so multiple
        // code paths through the same function collapse to one entry, rendered in the
        // dedicated handler assertions section.
        let invariant_handler_failures = invariant_result
            .handler_errors
            .iter()
            // Stable order across runs: sort by `(reverter, selector)` site directly.
            .sorted_by(|(a, _), (b, _)| a.cmp(b))
            .filter_map(|(_, err)| err.as_handler_assertion())
            .map(|failure| {
                let (reverter, selector) = (failure.reverter, failure.selector);
                let name = invariant_handler_failure_name(identified_contracts, reverter, selector);
                let symbolic_replay = symbolic_handler_storage
                    .get(&(reverter, selector, failure.edge_fingerprint))
                    .filter(|storage| storage.call_sequence == failure.call_sequence);
                let symbolic_storage =
                    symbolic_replay.map_or(&[][..], |storage| &storage.assignments);
                let fingerprint_provenance = if let Some(replay) = symbolic_replay {
                    replay.fingerprint_provenance
                } else if failure.edge_fingerprint
                    != handler_edge_fingerprint(None, reverter, selector)
                {
                    PersistedFingerprintProvenance::from_corpus(&invariant_config.corpus)
                } else {
                    None
                };
                let calls = base_counterexamples(
                    &failure.call_sequence,
                    identified_contracts,
                    invariant_config.show_solidity,
                );

                // Persist for next-run replay (skip if nothing to record).
                if !calls.is_empty() {
                    record_handler_failure(
                        &failure_dir,
                        reverter,
                        selector,
                        failure.edge_fingerprint,
                        &calls,
                        &current_settings,
                        symbolic_storage,
                        fingerprint_provenance,
                        setup_fork_block,
                    );
                }
                let artifact = self.persist_sequence_artifact(
                    &anchor.signature(),
                    &format!("handler-{reverter}-{selector}"),
                    self.sequence_calls(&calls),
                    true,
                    symbolic_storage,
                    None,
                    Some(SymbolicInvariantArtifactFailure::Handler {
                        name: Some(name.clone()),
                        reverter,
                        selector,
                        fingerprint: failure.edge_fingerprint,
                    }),
                    None,
                );
                // Preserve pre-shrink length for `(original: N, shrunk: M)` rendering.
                let counterexample = (!calls.is_empty())
                    .then(|| CounterExample::Sequence(failure.original_sequence_len, calls));

                InvariantFailure::Handler {
                    name,
                    reverter,
                    selector,
                    reason: failure.revert_reason.clone(),
                    counterexample,
                    artifact,
                }
            })
            .collect::<Vec<_>>();

        let interrupted = success && invariant_result.interrupted;
        self.result.invariant_result(
            TestKind::Invariant {
                runs: invariant_result.runs,
                calls: invariant_result.calls,
                reverts: invariant_result.reverts,
                workers: invariant_result.workers.max(1),
                metrics: invariant_result.metrics,
                failed_corpus_replays: invariant_result.failed_corpus_replays,
                optimization_best_value: invariant_result.optimization_best_value,
            },
            InvariantOutcome {
                success,
                fork_block_number,
                failures: invariant_failures,
                handler_failures: invariant_handler_failures,
                predicate_results: invariant_predicate_results,
                failure_dir: invariant_failure_dir,
                invariant_count,
                counterexample,
                gas_report_traces: invariant_result.gas_report_traces,
            },
        );
        if interrupted {
            self.result.interrupt();
        }
        self.result
    }

    /// Orders predicate results by their declaration position in the test contract ABI.
    fn sort_predicate_results(
        &self,
        results: impl Iterator<Item = InvariantPredicateResult>,
    ) -> Vec<InvariantPredicateResult> {
        results
            .sorted_by_key(|predicate| {
                self.cr
                    .contract
                    .abi
                    .functions()
                    .position(|func| func.name == predicate.name)
                    .unwrap_or(usize::MAX)
            })
            .collect()
    }

    fn invariant_skip_reason(&self, func: &Function) -> Option<SkipReason> {
        match self.executor.call(
            self.sender,
            self.address,
            func,
            &[],
            U256::ZERO,
            Some(self.revert_decoder()),
        ) {
            Err(EvmError::Skip(reason)) => Some(reason),
            _ => None,
        }
    }

    /// Runs a fuzzed test.
    ///
    /// Applies the before test txes (if any), fuzzes the current function and returns the
    /// `TestResult`.
    ///
    /// Before test txes are applied in order and state modifications committed to the EVM database
    /// (therefore the fuzz test will use the modified state).
    /// State modifications of before test txes and fuzz test are discarded after test ends,
    /// similar to `eth_call`.
    fn run_fuzz_test(mut self, func: &Function) -> TestResult {
        // Prepare fuzz test execution.
        if self.prepare_test(func).is_err() {
            return self.result;
        }
        // Includes forks selected or rolled by `beforeTestSetup` calls.
        let fork_block_number = self.result.fork_block_number;

        let runner = self.fuzz_runner();
        let mut fuzz_config = self.config.fuzz.clone();
        let (test_name, legacy_corpus_dir, (failure_dir, failure_file)) =
            self.fuzz_test_paths(func, &mut fuzz_config);
        let fuzz_input = self.cr.mcr.tcfg.fuzz_input.as_ref();
        let is_explicit_target = fuzz_input
            .is_some_and(|input| input.contract == self.cr.name && input.test == func.signature());
        if is_explicit_target && fuzz_config.run.is_some() {
            self.result.fuzz_setup_fail(eyre::eyre!(
                "`--fuzz-input-file` cannot be combined with `fuzz.run`"
            ));
            return self.result;
        }

        let replay_target = ShowmapReplayTarget {
            stateless: Some(StatelessReplayTarget { function: func, address: self.address }),
            fuzz_fail_on_revert: fuzz_config.fail_on_revert,
            fuzzed_contracts: None,
            invariant_address: None,
            invariant_fns: &[],
            invariant_replay: InvariantReplayOptions::default(),
            dynamic: None,
        };
        // Showmap replay mode: replay the persisted corpus and emit coverage
        // files instead of running the fuzz campaign.
        if let Some(showmap) = self.cr.mcr.tcfg.showmap.as_ref() {
            let corpus_dir = showmap
                .corpus_dir
                .clone()
                .map(|corpus_dir| {
                    legacy_fuzz_corpus_dir(Some(&corpus_dir), self.cr.name, func, &test_name)
                        .unwrap_or_else(|| {
                            let target_dir = corpus_dir
                                .join(contract_short_name(self.cr.name))
                                .join(&*test_name);
                            narrow_generated_corpus_root(corpus_dir, target_dir)
                        })
                })
                .or(legacy_corpus_dir)
                .or_else(|| fuzz_config.corpus.corpus_dir.clone());
            return self.run_showmap(func, &test_name, corpus_dir, showmap, replay_target);
        }
        if let Some(minimize) = self.cr.mcr.tcfg.fuzz_minimize.as_ref() {
            let target = self.fuzz_minimize_target_id(&func.signature());
            replay_fuzz_minimize(
                &mut self.result,
                minimize,
                target,
                &self.executor,
                &fuzz_config.corpus,
                replay_target,
            );
            return self.result;
        }

        // Load the validated explicit input for its unique target, or fall back to this test's
        // canonical cache.
        let mut persisted_failure = if is_explicit_target {
            fuzz_input.map(|input| input.failure.as_ref().clone())
        } else {
            foundry_common::fs::read_json_file::<BaseCounterExample>(&failure_file).ok().or_else(
                || {
                    if test_name == func.name {
                        return None;
                    }
                    let legacy_file = canonicalized(failure_dir.join(&func.name));
                    let failure =
                        foundry_common::fs::read_json_file::<BaseCounterExample>(&legacy_file)
                            .ok()?;
                    failure
                        .calldata
                        .get(..4)
                        .is_some_and(|selector| func.selector() == selector)
                        .then_some(failure)
                },
            )
        };
        if self.cr.mcr.tcfg.fuzz_failure_replay {
            let skip_reason = match &persisted_failure {
                None => {
                    Some(format!("no persisted fuzz failure found at {}", failure_file.display()))
                }
                Some(failure)
                    if failure
                        .calldata
                        .get(..4)
                        .is_none_or(|selector| func.selector() != selector) =>
                {
                    Some(format!("persisted fuzz failure selector does not match {}", func.name))
                }
                Some(failure) => {
                    warn_fork_block_mismatch(
                        &func.name,
                        failure.fork_block_number,
                        fork_block_number,
                    );
                    None
                }
            };
            if let Some(reason) = skip_reason {
                self.result.fuzz_result(FuzzTestResult {
                    skipped: true,
                    reason: Some(reason),
                    ..Default::default()
                });
                return self.result;
            }
            fuzz_config.corpus.corpus_dir = None;
        }

        let frontier_failure = self.try_seed_fuzz_corpus_from_frontiers(func, &fuzz_config);
        let seeded_failure = self.try_seed_fuzz_corpus_symbolically(func, &fuzz_config);
        if let Some(calldata) = seeded_failure.or(frontier_failure)
            && !is_explicit_target
            && !persisted_failure.as_ref().is_some_and(|failure| {
                let input =
                    SymbolicConcreteInput { args: Vec::new(), calldata: failure.calldata.clone() };
                input.calldata.get(..4).is_some_and(|selector| func.selector() == selector)
                    && self.symbolic_fuzz_seed_replay(self.sender, &input, &fuzz_config)
                        == Some(false)
            })
        {
            // The fuzz run only mutates corpus entries, but it starts with the persisted failure,
            // which stays until it is fixed.
            persisted_failure =
                Some(BaseCounterExample::from_fuzz_call(calldata, Vec::new(), None));
        }

        let progress = self.fuzz_progress(
            &func.name,
            fuzz_config.timeout,
            if fuzz_config.run.is_some() { 1 } else { fuzz_config.runs },
        );

        let state = self.build_fuzz_state(false, Some(func));
        let shrink_run_limit = self.config.invariant.shrink_run_limit as usize;
        // Replays would print live logs again.
        let minimizes = shrink_run_limit > 0 && !self.config.live_logs;
        let (sender, address) = (self.tcfg.sender, self.address);
        let minimize = |counterexample: &BaseCounterExample,
                        still_fails: &mut dyn FnMut(&Bytes) -> bool| {
            let call = SymbolicCounterexampleCall::from_base_counterexample(
                counterexample,
                sender,
                address,
            );
            minimize_single_call_counterexample(func, &call, shrink_run_limit, None, |candidate| {
                still_fails(&candidate.calldata)
            })
            .filter(|minimized| minimized.changed())
            .map(|minimized| minimized.minimized_call.calldata)
        };
        let mut executor = self.executor.into_owned();
        // Enable edge coverage if running with coverage guided fuzzing or with edge coverage
        // metrics (useful for benchmarking the fuzzer).
        executor.inspector_mut().collect_edge_coverage_with_config(&fuzz_config.corpus);
        executor.inspector_mut().collect_evm_cmp_log(fuzz_config.corpus.collect_evm_cmp_log());
        executor.inspector_mut().collect_sancov_edges(fuzz_config.corpus.collect_sancov_edges());
        executor
            .inspector_mut()
            .collect_sancov_trace_cmp(fuzz_config.corpus.collect_sancov_trace_cmp());
        let mut fuzzed_executor = FuzzedExecutor::new(
            executor,
            runner,
            self.tcfg.sender,
            fuzz_config,
            persisted_failure,
            legacy_corpus_dir,
        );
        let result = if self.cr.mcr.tcfg.fuzz_failure_replay {
            fuzzed_executor.replay_persisted_failure(
                func,
                self.address,
                &self.cr.mcr.revert_decoder,
            )
        } else {
            fuzzed_executor.fuzz(
                func,
                &self.setup.fuzz_fixtures,
                state,
                self.address,
                &self.cr.mcr.revert_decoder,
                progress.as_ref(),
                &self.tcfg.early_exit,
                &self.cr.tokio_handle,
                minimizes.then_some(&minimize),
            )
        };
        let result = match result {
            Ok(result) => result,
            Err(e) => {
                self.result.fuzz_setup_fail(e);
                return self.result;
            }
        };

        // Record counterexample.
        if !self.cr.mcr.tcfg.fuzz_failure_replay
            && let Some(CounterExample::Single(counterexample)) = &result.counterexample
        {
            let counterexample = BaseCounterExample { fork_block_number, ..counterexample.clone() };
            if let Err(err) = foundry_common::fs::create_dir_all(failure_dir) {
                error!(%err, "Failed to create fuzz failure dir");
            } else if let Err(err) =
                foundry_common::fs::write_json_file(&failure_file, &counterexample)
            {
                error!(%err, "Failed to record call sequence");
            }
        }

        self.result.fuzz_result(result);
        self.result
    }

    fn prepare_test(&mut self, func: &Function) -> Result<(), ()> {
        let address = self.setup.address;

        // Apply before test configured functions (if any).
        if self.cr.contract.abi.functions().any(|func| func.name.is_before_test_setup()) {
            // `beforeTestSetup` only changes this test's state, so only a test that may run
            // symbolically records its CREATE2 deployments and Keccak preimages.
            let generated = is_generated_symbolic_regression_contract(&self.cr.contract.abi);
            let kind = self.cr.test_matcher().test_function_kind(self.cr.name, func, generated);
            let record_symbolic_setup = self.cr.may_run_symbolically(kind);
            for calldata in self.executor.call_sol_default(
                address,
                &ITest::beforeTestSetupCall { testSelector: func.selector() },
            ) {
                debug!(?calldata, spec=?self.executor.spec_id(), "applying before_test_setup");
                // Apply before test configured calldata.
                let executor = self.executor.to_mut();
                executor.set_collect_setup_storage(true, record_symbolic_setup);
                let call_result =
                    executor.transact_raw(self.tcfg.sender, address, calldata, U256::ZERO);
                executor.set_collect_setup_storage(false, false);
                let Ok(call_result) = call_result else {
                    self.result.single_fail(None);
                    return Err(());
                };
                let reverted = call_result.reverted;
                self.fuzz_storage
                    .to_mut()
                    .extend(self.executor.backend().active_fork_id(), &call_result);
                // Merge tx result traces in unit test result.
                self.result.extend_setup(call_result);
                // To continue unit test execution the call should not revert.
                if reverted {
                    self.result.single_fail(None);
                    return Err(());
                }
            }
        }
        Ok(())
    }

    fn fuzz_runner(&self) -> TestRunner {
        let config = &self.config.fuzz;
        fuzzer_with_cases(config.seed, config.runs, config.max_test_rejects)
    }

    /// Replays the persisted corpus and writes AFL-`afl-showmap`-style files.
    fn run_showmap(
        mut self,
        func: &Function,
        test_name: &str,
        corpus_dir: Option<PathBuf>,
        showmap: &crate::multi_runner::ShowmapConfig,
        target: ShowmapReplayTarget<'_>,
    ) -> TestResult {
        let Some(corpus_dir) = corpus_dir else {
            self.result.replay_skip("no corpus_dir configured for this test");
            return self.result;
        };

        // Configure executor with the requested coverage collectors. Showmap
        // ignores fuzz config defaults: the CLI domain is the source of truth.
        // For EVM we enable line coverage rather than edge coverage so the IDs
        // (bytecode_hash, pc) are deterministic across forge processes —
        // `EdgeCovInspector` uses a per-process random hash and would yield
        // non-comparable IDs across approaches. Invariant corpus entries replay under the
        // campaign's call gas limit, like the campaign that found them.
        let mut executor = if func.is_invariant_test() {
            self.clone_invariant_executor()
        } else {
            self.clone_executor()
        };
        let domain = showmap.domain;
        executor.inspector_mut().collect_line_coverage(domain.includes_evm());
        executor.inspector_mut().collect_sancov_edges(domain.includes_sancov());

        // Fold test identity into the approach dir so each `<approach>/` contains
        // trials of a single test — what `differential-coverage` expects. The
        // (anchor) function name is included for invariant tests too so contracts
        // with multiple invariant campaigns don't collide on the same approach dir
        // (which `File::create_new` would reject). Distinct anchors sharing one
        // corpus simply produce equivalent, separately-named approach dirs.
        let safe_id = self.cr.name.replace(['/', '\\', ':'], "_");
        let safe_fn = test_name.replace(['/', '\\', ':', '(', ')', ',', ' '], "_");
        let approach = format!("{}__{safe_id}__{safe_fn}", showmap.approach);
        let opts = ShowmapOpts {
            out_dir: showmap.out_dir.clone(),
            approach,
            trial: showmap.trial.clone(),
            per_input: showmap.per_input,
            domain,
            emit_files: showmap.emit_files,
        };

        let start = std::time::Instant::now();
        let result = replay_corpus_to_showmap(&executor, &corpus_dir, target, &opts);
        let duration = start.elapsed();
        match result {
            Ok(stats) => {
                if stats.sancov_requested && !stats.sancov_observed && stats.corpus_entries > 0 {
                    let _ = sh_warn!(
                        "{}::{}: sancov coverage requested but no hits observed (build is likely not sancov-instrumented)",
                        self.cr.name,
                        func.name,
                    );
                }
                if stats.unreadable_entries > 0 {
                    self.result.single_fail(Some(format!(
                        "failed to read {} corpus entries from {}",
                        stats.unreadable_entries,
                        corpus_dir.display()
                    )));
                } else if !showmap.emit_files && stats.corpus_entries == 0 {
                    self.result.replay_skip(format!(
                        "replayed 0 corpus entries from {}",
                        corpus_dir.display()
                    ));
                } else {
                    self.result.replay_result(
                        stats.corpus_entries,
                        stats.showmap_files,
                        stats.skipped_entries,
                        duration,
                    );
                }
            }
            Err(e) => {
                self.result.single_fail(Some(e.to_string()));
            }
        }
        self.result
    }

    fn invariant_runner(&self) -> TestRunner {
        let config = &self.config.invariant;
        fuzzer_with_cases(self.config.fuzz.seed, config.runs, config.max_assume_rejects)
    }

    fn clone_executor(&self) -> Executor<FEN> {
        self.executor.clone().into_owned()
    }

    /// Clones the executor for a single-call symbolic replay: applies the counterexample's
    /// `storage` and answers the `svm.*` helper calls with `svm_returns` and the `vm.random*` calls
    /// with `random_returns` in order, as the symbolic path did.
    fn clone_single_call_replay_executor(
        &self,
        svm_returns: &[Bytes],
        random_returns: &[Bytes],
        storage: &[SymbolicStorageAssignment],
    ) -> Result<Executor<FEN>> {
        let mut executor = self.clone_executor();
        apply_symbolic_storage(&mut executor, storage)?;
        // Like the symbolic model, the helper address reports one byte of code.
        executor
            .set_code(SYMBOLIC_VM_COMPAT_ADDRESS, Bytecode::new_raw(Bytes::from_static(&[0])))?;
        if let Some(cheats) = executor.inspector_mut().cheatcodes.as_mut() {
            cheats.core.symbolic_replay = Some(SymbolicReplay::new(
                SYMBOLIC_VM_COMPAT_ADDRESS,
                symbolic_vm_selectors(),
                SNAPSHOT_STORAGE_SELECTOR,
                svm_returns,
                random_returns,
            ));
        }
        Ok(executor)
    }

    /// Clones the executor for an invariant campaign or a replay of its calls. `setUp` already
    /// ran under the project limit; the campaign's calls, and every replay and shrink of them,
    /// run under `call_gas_limit` so a counterexample keeps the semantics it was found under.
    fn clone_invariant_executor(&self) -> Executor<FEN> {
        let mut executor = self.clone_executor();
        if let Some(limit) = self.config.invariant.call_gas_limit {
            executor.set_gas_limit(limit.min(executor.gas_limit()));
        }
        self.explain_campaign_svm_reverts(&mut executor);
        executor
    }

    /// Lets the campaign's calls to `svm.*` helpers, which have no code there, revert with an
    /// explanation.
    fn explain_campaign_svm_reverts(&self, executor: &mut Executor<FEN>) {
        if self.config.symbolic.enabled {
            explain_svm_reverts(
                executor,
                "svm.* symbolic helpers do not work in the invariant campaign, which runs \
                 concretely; use vm.random* instead",
            );
        }
    }

    /// Clones the invariant executor with the storage of a symbolic counterexample applied.
    fn clone_executor_with_symbolic_storage(
        &self,
        storage: &[SymbolicStorageAssignment],
    ) -> Result<Executor<FEN>> {
        let mut executor = self.clone_invariant_executor();
        apply_symbolic_storage(&mut executor, storage)?;
        Ok(executor)
    }

    /// Clones the invariant executor with inductive pre-state storage, ETH balances, and block
    /// environment applied directly to the backend so replay evaluates the exact arbitrary
    /// pre-state model.
    fn clone_executor_with_inductive_prestate(
        &self,
        storage: &[SymbolicStorageAssignment],
        prestate: Option<&SymbolicInductivePrestate>,
    ) -> Result<Executor<FEN>> {
        let mut executor = self.clone_invariant_executor();
        apply_inductive_storage(&mut executor, storage)?;
        if let Some(prestate) = prestate {
            apply_inductive_prestate(&mut executor, prestate)?;
        }
        Ok(executor)
    }

    /// Clones the invariant executor with the appropriate storage mode for `replay`.
    fn clone_executor_for_replay(&self, replay: SequenceReplay<'_>) -> Result<Executor<FEN>> {
        if replay.inductive_step {
            self.clone_executor_with_inductive_prestate(replay.storage, replay.inductive_prestate)
        } else {
            self.clone_executor_with_symbolic_storage(replay.storage)
        }
    }

    fn build_fuzz_state(&self, invariant: bool, func: Option<&Function>) -> EvmFuzzState {
        let config =
            if invariant { self.config.invariant.dictionary } else { self.config.fuzz.dictionary };
        let has_function_inline_config =
            func.is_some_and(|func| self.inline_config.contains_function(self.cr.name, &func.name));
        let can_reuse_setup_state = !invariant
            && config == self.cr.config.fuzz.dictionary
            && !has_function_inline_config
            && !self.cr.contract.abi.functions().any(|func| func.name.is_before_test_setup());
        if can_reuse_setup_state {
            return self
                .setup
                .fuzz_state
                .get_or_init(|| self.build_fuzz_state_uncached(false, config))
                .fork();
        }

        self.build_fuzz_state_uncached(invariant, config)
    }

    fn build_fuzz_state_uncached(
        &self,
        invariant: bool,
        config: FuzzDictionaryConfig,
    ) -> EvmFuzzState {
        let literals =
            if invariant { &self.cr.mcr.invariant_literals } else { &self.cr.mcr.fuzz_literals };
        // Seed from the state setup accepted, including function-specific setup.
        let backend = self.executor.backend();
        let mut db = InMemoryDB::default();
        if let Some(cache) = &backend.lifecycle().active().cache {
            db.cache = Cache::clone(cache);
        }
        // evm2 can leave loaded-but-unchanged slots implicit in the execution cache. Retain their
        // keys for guidance in this seed-only copy, resolving values from the accepted state,
        // not from an earlier setup call. Like other dictionary hints, unavailable reads are
        // skipped.
        if config.include_storage {
            for ((fork, address), slots) in &self.fuzz_storage.slots {
                if !slots.is_empty()
                    && (*fork == backend.active_fork_id() || backend.is_persistent(address))
                    && let Ok(Some(_)) = backend.basic(*address)
                {
                    for &slot in slots {
                        if !db
                            .cache
                            .storage
                            .get(address)
                            .is_some_and(|s| s.slots.contains_key(&slot))
                            && let Ok(value) = backend.storage(*address, slot)
                        {
                            db.insert_account_storage(address, &slot, &value);
                        }
                    }
                }
            }
        }
        EvmFuzzState::new(&self.setup.deployed_libs, &db, config, Some(literals))
    }
}

fn fuzzer_with_cases(seed: Option<U256>, cases: u32, max_global_rejects: u32) -> TestRunner {
    let config = proptest::test_runner::Config {
        cases,
        max_global_rejects,
        // Disable proptest shrink: for fuzz tests we provide single counterexample,
        // for invariant tests we shrink outside proptest.
        max_shrink_iters: 0,
        ..Default::default()
    };

    if let Some(seed) = seed {
        trace!(target: "forge::test", %seed, "building deterministic fuzzer");
        let rng = TestRng::from_seed(RngAlgorithm::ChaCha, &seed.to_be_bytes::<32>());
        TestRunner::new_with_rng(config, rng)
    } else {
        trace!(target: "forge::test", "building stochastic fuzzer");
        TestRunner::new(config)
    }
}

/// Holds data about a persisted invariant failure.
#[derive(Serialize, Deserialize)]
struct InvariantPersistedFailure {
    /// Recorded counterexample.
    call_sequence: Vec<BaseCounterExample>,
    /// Invariant settings when the counterexample was generated.
    /// Used to determine if the counterexample is still valid.
    settings: InvariantSettings,
    /// Whether the persisted failure came from a handler assertion instead of the invariant body.
    #[serde(default)]
    assertion_failure: bool,
    /// Concrete setup-storage assignments required before replaying this failure.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    storage: Vec<SymbolicStorageAssignment>,
    /// Exact failure site required to accept a persisted symbolic handler rerun.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    failure_site: Option<SymbolicInvariantFailureSite>,
    /// Versioned configuration used to produce a reproducible edge fingerprint.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    fingerprint_provenance: Option<PersistedFingerprintProvenance>,
    /// Active fork block after setup when the counterexample was recorded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    fork_block_number: Option<u64>,
}

/// Reproducible edge-fingerprint algorithms and their capture configuration.
#[derive(Clone, Copy, Serialize, Deserialize)]
#[serde(tag = "algorithm", rename_all = "snake_case")]
enum PersistedFingerprintProvenance {
    CollisionFreeV1 { include_call_depth: bool },
    HashV1 { include_call_depth: bool },
}

impl PersistedFingerprintProvenance {
    fn from_corpus(config: &FuzzCorpusConfig) -> Option<Self> {
        config.collect_evm_edge_coverage().then(|| {
            let include_call_depth = config.evm_edge_coverage_include_call_depth();
            if config.evm_edge_coverage_collision_free() {
                Self::CollisionFreeV1 { include_call_depth }
            } else {
                Self::HashV1 { include_call_depth }
            }
        })
    }

    const fn edge_config(self) -> EdgeCovConfig {
        match self {
            Self::CollisionFreeV1 { include_call_depth } => {
                EdgeCovConfig::new(EdgeCovKind::CollisionFree, include_call_depth)
            }
            Self::HashV1 { include_call_depth } => {
                EdgeCovConfig::new(EdgeCovKind::Hash, include_call_depth)
            }
        }
    }
}

/// Persisted handler-side assertion bugs keyed by `(reverter, selector)`.
type HandlerFailureMap = std::collections::HashMap<(Address, Selector), InvariantFuzzError>;
/// Symbolic replay storage for handler bugs keyed by `(reverter, selector, fingerprint)`.
type SymbolicHandlerStorageMap = HashMap<(Address, Selector, B256), SymbolicHandlerReplayStorage>;

/// Symbolic storage assignments that only apply when replaying the exact recorded sequence.
struct SymbolicHandlerReplayStorage {
    call_sequence: Vec<BasicTxDetails>,
    assignments: Vec<SymbolicStorageAssignment>,
    fingerprint_provenance: Option<PersistedFingerprintProvenance>,
}

/// Helper function to load failed call sequence from file.
/// Ignores failure if generated with different invariant settings than the current ones.
fn persisted_call_sequence(
    path: &Path,
    current_settings: &InvariantSettings,
) -> Option<InvariantPersistedFailure> {
    persisted_call_sequence_with_warnings(path, current_settings, true)
}

fn persisted_call_sequence_with_warnings(
    path: &Path,
    current_settings: &InvariantSettings,
    warn: bool,
) -> Option<InvariantPersistedFailure> {
    let persisted = foundry_common::fs::read_json_file::<InvariantPersistedFailure>(path).ok()?;
    let targets = persisted.call_sequence.iter().filter_map(|call| call.addr);
    if let Some(diff) = persisted.settings.diff(current_settings, targets) {
        if warn {
            let _ = sh_warn!(
                "Failure from {path:?} file was ignored because invariant test settings have changed: {diff}"
            );
        }
        return None;
    }
    Some(persisted)
}

/// Warns when a persisted failure is replayed on a different fork block than it was recorded on.
/// Returns whether the blocks differ.
fn warn_fork_block_mismatch(
    label: impl std::fmt::Display,
    recorded: Option<u64>,
    current: Option<u64>,
) -> bool {
    let Some(recorded) = recorded else { return false };
    if current == Some(recorded) {
        return false;
    }
    let current = current.map_or_else(|| "without a fork".to_string(), |b| format!("at block {b}"));
    let _ = sh_warn!(
        "Persisted failure for {label} was recorded at fork block {recorded} but is replayed \
         {current}; pin the fork block (e.g. `--fork-block-number {recorded}` or a block in \
         `vm.createSelectFork`) to replay it against the recorded state."
    );
    true
}

/// Returns the current invariant failure cache path.
fn invariant_failure_file(failure_dir: &Path, invariant: &Function) -> PathBuf {
    canonicalized(failure_dir.join("invariants").join(&invariant.name))
}

/// Loads a persisted invariant failure from the new cache path, falling back to the legacy path.
fn persisted_invariant_failure(
    failure_dir: &Path,
    invariant: &Function,
    current_settings: &InvariantSettings,
) -> Option<InvariantPersistedFailure> {
    persisted_invariant_failure_with_warnings(failure_dir, invariant, current_settings, true)
}

fn persisted_invariant_failure_with_warnings(
    failure_dir: &Path,
    invariant: &Function,
    current_settings: &InvariantSettings,
    warn: bool,
) -> Option<InvariantPersistedFailure> {
    persisted_call_sequence_with_warnings(
        &invariant_failure_file(failure_dir, invariant),
        current_settings,
        warn,
    )
    .or_else(|| {
        // Older Foundry versions stored invariant failures directly under the failure root.
        let legacy_path = canonicalized(failure_dir.join(&invariant.name));
        let persisted =
            persisted_call_sequence_with_warnings(&legacy_path, current_settings, warn)?;
        if warn {
            let _ = sh_warn!(
                "Using legacy invariant failure cache at {}; new failures will be persisted under {}/invariants.",
                legacy_path.display(),
                failure_dir.display(),
            );
        }
        Some(persisted)
    })
}

/// Converts a persisted counterexample to `BasicTxDetails`, setting `show_solidity` in place.
fn base_counterexamples_to_txes(
    call_sequence: &mut [BaseCounterExample],
    show_solidity: bool,
) -> Vec<BasicTxDetails> {
    call_sequence
        .iter_mut()
        .map(|seq| {
            seq.show_solidity = show_solidity;
            base_counterexample_to_tx(seq)
        })
        .collect()
}

/// Converts campaign transactions into displayable counterexample calls.
fn base_counterexamples(
    calls: &[BasicTxDetails],
    identified_contracts: &ContractsByAddress,
    show_solidity: bool,
) -> Vec<BaseCounterExample> {
    calls
        .iter()
        .map(|tx| {
            BaseCounterExample::from_invariant_call(tx, identified_contracts, None, show_solidity)
        })
        .collect()
}

/// Returns the failing call sequence of a replayable invariant error.
fn failed_invariant_calls(error: &InvariantFuzzError) -> Option<&[BasicTxDetails]> {
    match error {
        InvariantFuzzError::BrokenInvariant(case_data) | InvariantFuzzError::Revert(case_data) => {
            let TestError::Fail(_, calls) = &case_data.test_error else {
                unreachable!("FailedInvariantCaseData::new always sets TestError::Fail")
            };
            Some(calls)
        }
        _ => None,
    }
}

fn base_counterexample_to_tx(seq: &BaseCounterExample) -> BasicTxDetails {
    BasicTxDetails {
        warp: seq.warp,
        roll: seq.roll,
        sender: seq.sender.unwrap_or_default(),
        call_details: CallDetails {
            target: seq.addr.unwrap_or_default(),
            calldata: seq.calldata.clone(),
            value: seq.value,
            gas_price: seq.gas_price,
            gas_starvation: seq.gas_starvation,
        },
    }
}

/// Returns when to stop minimizing a single-call counterexample.
///
/// A run with a wall-clock deadline leaves minimization at most the time that remains, capped at
/// [`MAX_SYMBOLIC_MINIMIZE_TIME`]. Any other run gets one more `symbolic.timeout`, if set.
fn symbolic_minimize_deadline(
    config: &SymbolicConfig,
    run_deadline: Option<Instant>,
) -> Option<Instant> {
    let now = Instant::now();
    match run_deadline {
        Some(deadline) => Some(deadline.min(now + MAX_SYMBOLIC_MINIMIZE_TIME)),
        None => config
            .timeout
            .filter(|seconds| *seconds > 0)
            .map(|seconds| now + Duration::from_secs(seconds.into())),
    }
}

fn symbolic_invariant_counterexample_calls(
    steps: &[SymbolicInvariantStep],
    identified_contracts: &ContractsByAddress,
    show_solidity: bool,
) -> Vec<SymbolicCounterexampleCall> {
    steps
        .iter()
        .map(|step| {
            let tx = BasicTxDetails {
                warp: None,
                roll: None,
                sender: step.sender,
                call_details: CallDetails {
                    target: step.address,
                    calldata: step.calldata.clone(),
                    value: None,
                    gas_price: None,
                    gas_starvation: None,
                },
            };
            let counterexample = BaseCounterExample::from_invariant_call(
                &tx,
                identified_contracts,
                None,
                show_solidity,
            );
            SymbolicCounterexampleCall::from_base_counterexample(
                &counterexample,
                step.sender,
                step.address,
            )
        })
        .collect()
}

/// Returns whether a symbolic replay made an `svm.*` or `vm.random*` call that the counterexample
/// has no fitting value for.
fn symbolic_replay_diverged<FEN: FoundryEvmNetwork>(raw: &RawCallResult<FEN>) -> bool {
    raw.cheatcodes
        .as_ref()
        .and_then(|cheats| cheats.core.symbolic_replay.as_ref())
        .is_none_or(|replay| replay.diverged)
}

/// Returns whether a replay ran out of gas without failing an assertion first. The symbolic engine
/// does not model gas, so such a halt is not the failure the solver model was found for.
/// `MemoryLimitOOG` and `InvalidOperandOOG` are memory exceptions the engine does model.
fn replay_ran_out_of_gas<FEN: FoundryEvmNetwork>(raw: &RawCallResult<FEN>) -> bool {
    raw.failed_assertion.is_none()
        && raw.exit_reason.is_some_and(|reason| {
            reason.is_out_of_gas()
                && !matches!(reason, InstrStop::MemoryLimitOOG | InstrStop::InvalidOperandOOG)
        })
}

/// Returns whether a replay reverted in a way symbolic execution prunes, such as a `require` the
/// concrete inputs fail before the modeled failure, so it does not confirm the counterexample. A
/// failed `vm.assert*`, or a failure that `vm.revertToState` restored away, still fails the test
/// when the call reverts afterwards.
fn replay_reverted_without_symbolic_failure<FEN: FoundryEvmNetwork>(
    raw: &RawCallResult<FEN>,
) -> bool {
    raw.failed_assertion.is_none()
        && !raw.has_state_snapshot_failure
        && raw.exit_reason == Some(InstrStop::Revert)
        && !is_symbolic_failure_revert(&raw.result)
}

/// Returns whether a replay ran out of gas at `pc` on a memory access that ends beyond
/// `memory_limit`, the halt the symbolic engine modeled there.
fn replayed_memory_halt<FEN: FoundryEvmNetwork>(
    raw: &RawCallResult<FEN>,
    memory_limit: u64,
    pc: usize,
) -> bool {
    replay_ran_out_of_gas(raw)
        && raw
            .failure_halt
            .is_some_and(|(halt_pc, end)| halt_pc == pc && end > U256::from(memory_limit))
}

/// Returns the failing inputs of a symbolic counterexample, in the order to replay them.
fn counterexample_inputs(
    args: Vec<DynSolValue>,
    calldata: Bytes,
    fallback: Option<Box<SymbolicRunResult>>,
) -> Vec<SymbolicConcreteInput> {
    let mut inputs = vec![SymbolicConcreteInput { args, calldata }];
    // The engine preferred this input to one that needs nonzero unwritten storage, which may still
    // fail on replay where this one does not.
    if let Some(SymbolicRunResult::Counterexample { args, calldata, .. }) =
        fallback.map(|fallback| *fallback)
    {
        inputs.push(SymbolicConcreteInput { args, calldata });
    }
    inputs
}

/// Applies the setup storage of a symbolic counterexample. Arbitrary storage draws the modeled
/// values instead of random ones, keeping its own rules for when a slot is drawn; other storage,
/// such as under the generic layout, is written directly.
fn apply_symbolic_storage<FEN: FoundryEvmNetwork>(
    executor: &mut Executor<FEN>,
    storage: &[SymbolicStorageAssignment],
) -> Result<()> {
    for assignment in storage {
        if let Some(cheats) = executor.inspector_mut().cheatcodes.as_mut()
            && (assignment.marked_in_test
                || cheats.has_arbitrary_storage(&assignment.address)
                || cheats.is_arbitrary_storage_copy(&assignment.address))
        {
            cheats.set_arbitrary_storage_replay_value(
                assignment.address,
                assignment.slot,
                assignment.value,
            );
        } else {
            executor.set_storage_slot(assignment.address, assignment.slot, assignment.value)?;
        }
    }
    Ok(())
}

/// Applies the pre-state storage assignments of an inductive-step counterexample directly to the
/// concrete backend, and also seeds arbitrary-storage replay values when `setUp()` enabled
/// `vm.setArbitraryStorage` on that account.
fn apply_inductive_storage<FEN: FoundryEvmNetwork>(
    executor: &mut Executor<FEN>,
    storage: &[SymbolicStorageAssignment],
) -> Result<()> {
    for assignment in storage {
        executor.set_storage_slot(assignment.address, assignment.slot, assignment.value)?;
        if let Some(cheats) = executor.inspector_mut().cheatcodes.as_mut()
            && (cheats.has_arbitrary_storage(&assignment.address)
                || cheats.is_arbitrary_storage_copy(&assignment.address))
        {
            cheats.set_arbitrary_storage_replay_value(
                assignment.address,
                assignment.slot,
                assignment.value,
            );
        }
    }
    Ok(())
}

/// Applies the pre-state balance, nonce, and block/transaction environment overrides of an
/// inductive-step counterexample directly to the concrete executor.
fn apply_inductive_prestate<FEN: FoundryEvmNetwork>(
    executor: &mut Executor<FEN>,
    prestate: &SymbolicInductivePrestate,
) -> Result<()> {
    for &(address, balance) in &prestate.balances {
        executor.set_balance(address, balance)?;
    }
    for &(address, nonce) in &prestate.nonces {
        executor.set_account_nonce(address, nonce)?;
    }
    if let Some(chain_id) = prestate.chain_id {
        let chain_id = u64::try_from(chain_id)
            .map_err(|_| eyre::eyre!("inductive prestate chain_id exceeds u64::MAX"))?;
        executor.evm_env_mut().set_chain_id(chain_id);
        let active_fork_id = executor.backend().active_fork_id();
        if let Some(cheats) = executor.inspector_mut().cheatcodes.as_mut() {
            cheats.env_overrides.update(active_fork_id, |o| o.chain_id = Some(chain_id));
        }
    }
    if let Some(gas_price) = prestate.gas_price {
        let gas_price = u128::try_from(gas_price)
            .map_err(|_| eyre::eyre!("inductive prestate gas_price exceeds u128::MAX"))?;
        executor.tx_mut().set_gas_price(gas_price);
        let active_fork_id = executor.backend().active_fork_id();
        if let Some(cheats) = executor.inspector_mut().cheatcodes.as_mut() {
            cheats.env_overrides.update(active_fork_id, |o| o.gas_price = Some(gas_price));
        }
    }
    let has_block_override = prestate.block_timestamp.is_some()
        || prestate.block_number.is_some()
        || prestate.block_basefee.is_some()
        || prestate.block_prevrandao.is_some()
        || prestate.block_gaslimit.is_some()
        || prestate.block_coinbase.is_some()
        || prestate.block_blob_basefee.is_some();
    if has_block_override {
        let apply_block = |block: &mut BlockEnvFor<FEN>| {
            if let Some(timestamp) = prestate.block_timestamp {
                block.timestamp = timestamp;
            }
            if let Some(number) = prestate.block_number {
                block.number = number;
            }
            if let Some(basefee) = prestate.block_basefee {
                block.basefee = basefee;
            }
            if let Some(prevrandao) = prestate.block_prevrandao {
                block.difficulty = prevrandao;
                block.prevrandao = prevrandao;
            }
            if let Some(gaslimit) = prestate.block_gaslimit {
                block.gas_limit = gaslimit;
            }
            if let Some(coinbase) = prestate.block_coinbase {
                block.beneficiary = coinbase;
            }
            if let Some(blob_basefee) = prestate.block_blob_basefee {
                block.blob_basefee = blob_basefee;
            }
        };
        apply_block(&mut executor.evm_env_mut().block);
        let updated_block = executor.evm_env().block;
        if let Some(cheats) = executor.inspector_mut().cheatcodes.as_mut() {
            if let Some(block) = cheats.block.as_mut() {
                apply_block(block);
            } else {
                cheats.block = Some(updated_block);
            }
        }
    }
    Ok(())
}

/// Lets calls to `svm.*` helpers revert with `reason` in concrete runs, where they have no code.
fn explain_svm_reverts<FEN: FoundryEvmNetwork>(executor: &mut Executor<FEN>, reason: &'static str) {
    if let Some(cheats) = executor.inspector_mut().cheatcodes.as_deref_mut() {
        cheats.core.symbolic_helper_revert = Some((
            SYMBOLIC_VM_COMPAT_ADDRESS,
            symbolic_vm_selectors().collect(),
            CheatcodeError::encode(reason),
        ));
    }
}

fn frontier_selector(frontier: &FuzzBranchFrontierRecord) -> Option<Selector> {
    frontier
        .sequence
        .get(frontier.call_index)
        .and_then(|call| call.call_details.calldata.get(..4))
        .map(Selector::from_slice)
}

/// The `symbolic.frontier_*` filters that select which recorded frontiers to import.
struct FrontierSelection<'a> {
    ids: &'a [u64],
    pcs: &'a [usize],
    selectors: &'a [String],
    parsed_selectors: Vec<Selector>,
}

impl<'a> FrontierSelection<'a> {
    fn new(config: &'a SymbolicConfig, signature: &str) -> Self {
        Self {
            ids: &config.frontier_ids,
            pcs: &config.frontier_pcs,
            selectors: &config.frontier_selectors,
            parsed_selectors: parse_frontier_selectors(&config.frontier_selectors, signature),
        }
    }

    const fn is_active(&self) -> bool {
        !self.ids.is_empty() || !self.pcs.is_empty() || !self.selectors.is_empty()
    }

    fn matches_site(&self, frontier: &FuzzBranchFrontierRecord) -> bool {
        (self.ids.is_empty() || self.ids.contains(&frontier.id))
            && (self.pcs.is_empty() || self.pcs.contains(&frontier.site.pc))
    }

    fn matches_selector(&self, selector: Option<Selector>) -> bool {
        self.selectors.is_empty()
            || selector.is_some_and(|selector| self.parsed_selectors.contains(&selector))
    }
}

/// Returns whether symbolic seeding can flip a branch frontier recorded at `opcode`.
const fn is_supported_frontier_opcode(opcode: u8) -> bool {
    matches!(
        opcode,
        opcode::EQ | opcode::LT | opcode::GT | opcode::SLT | opcode::SGT | opcode::ISZERO
    )
}

fn parse_frontier_selectors(selectors: &[String], signature: &str) -> Vec<Selector> {
    selectors
        .iter()
        .filter_map(|selector| {
            let parsed = hex::decode(selector)
                .ok()
                .filter(|bytes| bytes.len() == 4)
                .map(|bytes| Selector::from_slice(&bytes));
            if parsed.is_none() {
                let _ = sh_warn!(
                    "invalid symbolic frontier selector `{selector}` for {signature}; expected \
                     a 4-byte hex selector like 0x12345678"
                );
            }
            parsed
        })
        .collect()
}

/// Warns about requested frontier `label`s that the frontier file at `path` did not provide.
fn warn_unimported_frontiers<T: std::fmt::Display + PartialEq>(
    label: &str,
    requested: &[T],
    imported: &[T],
    signature: &str,
    path: &Path,
) {
    for value in requested.iter().filter(|value| !imported.contains(value)) {
        warn!(
            %value,
            label,
            test = %signature,
            path = %path.display(),
            "requested fuzz branch frontier was not imported"
        );
        let _ = sh_warn!(
            "requested fuzz branch frontier {label} {value} was not imported for {signature}"
        );
    }
}

fn frontier_filter_display<T: std::fmt::Display>(values: &[T]) -> String {
    if values.is_empty() { "any".to_string() } else { values.iter().format(", ").to_string() }
}

/// Returns the contract name without the file path prefix.
fn contract_short_name(contract_name: &str) -> &str {
    contract_name.split(':').next_back().unwrap()
}

/// Returns a stable path component that distinguishes overloaded fuzz tests.
fn fuzz_test_path_name<'a>(
    abi: &JsonAbi,
    func: &'a Function,
    config: &FuzzConfig,
    contract_name: &str,
) -> Cow<'a, str> {
    let test_name = format!("{}-{:x}", func.name, func.selector());
    let overloaded = abi.functions.get(&func.name).is_some_and(|functions| functions.len() > 1);
    let contract = contract_short_name(contract_name);
    let has_qualified_artifact = config
        .failure_persist_dir
        .as_ref()
        .is_some_and(|dir| dir.join("failures").join(contract).join(&test_name).exists())
        || [&config.corpus.corpus_dir, &config.corpus.frontier_dir]
            .into_iter()
            .flatten()
            .any(|dir| dir.join(contract).join(&test_name).exists());

    if overloaded || has_qualified_artifact {
        Cow::Owned(test_name)
    } else {
        Cow::Borrowed(&func.name)
    }
}

/// Returns whether any canonical replay directory under `dir` holds a corpus entry.
fn corpus_has_entries(dir: &Path) -> bool {
    canonical_replay_dirs(dir).iter().any(|dir| read_corpus_dir(dir).next().is_some())
}

/// Returns the legacy unqualified corpus when the qualified corpus has no entries.
fn legacy_fuzz_corpus_dir(
    root: Option<&Path>,
    contract_name: &str,
    func: &Function,
    test_name: &str,
) -> Option<PathBuf> {
    if test_name == func.name {
        return None;
    }
    let contract = root?.join(contract_short_name(contract_name));
    if corpus_has_entries(&contract.join(test_name)) {
        return None;
    }
    let legacy = contract.join(&func.name);
    corpus_has_entries(&legacy).then(|| canonicalized(legacy))
}

/// Helper function to set test corpus dir and to compose persisted failure paths.
fn test_paths(
    corpus_config: &mut FuzzCorpusConfig,
    persist_dir: PathBuf,
    contract_name: &str,
    test_name: &str,
) -> (PathBuf, PathBuf) {
    let contract = contract_short_name(contract_name);
    // Update config with corpus dir for current test.
    corpus_config.with_test(contract, test_name);

    let failures_dir = canonicalized(persist_dir.join("failures").join(contract));
    let failure_file = canonicalized(failures_dir.join(test_name));
    (failures_dir, failure_file)
}

/// Returns the corpus directory of a shared contract campaign or an isolated campaign.
fn invariant_corpus_dir(
    root: &Path,
    contract_name: &str,
    isolated_campaign: Option<&str>,
) -> PathBuf {
    let dir = root.join(contract_short_name(contract_name));
    if let Some(name) = isolated_campaign { dir.join(name) } else { dir }
}

/// Returns the collision-free directory for one stateful frontier campaign.
fn invariant_frontier_dir(
    root: &Path,
    contract_name: &str,
    isolated_campaign: Option<&str>,
    execution_profile: &str,
    execution_pass: &str,
) -> PathBuf {
    let contract = stable_hashed_component(contract_short_name(contract_name), contract_name);
    let campaign = if let Some(name) = isolated_campaign {
        PathBuf::from("isolated").join(sanitize_symbolic_artifact_component(name))
    } else {
        PathBuf::from("shared")
    };
    root.join("v2").join(contract).join(execution_profile).join(execution_pass).join(campaign)
}

/// Sets the invariant corpus directory and returns the contract-level failure directory.
fn invariant_suite_paths(
    corpus_config: &mut FuzzCorpusConfig,
    persist_dir: PathBuf,
    contract_name: &str,
    isolated_campaign: Option<&str>,
    execution_profile: &str,
    execution_pass: &str,
) -> PathBuf {
    if let Some(root) = &corpus_config.corpus_dir {
        corpus_config.corpus_dir =
            Some(canonicalized(invariant_corpus_dir(root, contract_name, isolated_campaign)));
    }
    if let Some(root) = &corpus_config.frontier_dir {
        corpus_config.frontier_dir = Some(canonicalized(invariant_frontier_dir(
            root,
            contract_name,
            isolated_campaign,
            execution_profile,
            execution_pass,
        )));
    }
    canonicalized(persist_dir.join("failures").join(contract_short_name(contract_name)))
}

/// Narrows a generated corpus root to the per-test directory when it exists.
fn narrow_generated_corpus_root(corpus_dir: PathBuf, target_dir: PathBuf) -> PathBuf {
    let target_is_dir =
        std::fs::symlink_metadata(&target_dir).is_ok_and(|metadata| metadata.file_type().is_dir());
    if target_is_dir { canonicalized(target_dir) } else { corpus_dir }
}

fn sanitize_symbolic_artifact_component(value: &str) -> String {
    let sanitized = value
        .chars()
        .map(|ch| if ch.is_ascii_alphanumeric() || ch == '-' || ch == '_' { ch } else { '_' })
        .collect::<String>();
    if sanitized.is_empty() { "_".to_string() } else { sanitized }
}

fn stable_hashed_component(label: &str, identity: &str) -> String {
    let hash = keccak256(identity.as_bytes());
    let hash = hex::encode(&hash[..16]);
    format!("{}-{hash}", sanitize_symbolic_artifact_component(label))
}

fn symbolic_artifact_file_name(
    contract_id: &str,
    value: &str,
    kind: SymbolicCounterexampleArtifactKind,
) -> String {
    let identity = format!("{contract_id}\0{value}\0{kind:?}");
    format!("{}.json", stable_hashed_component(value, &identity))
}

/// Persists an invariant failure, with any symbolic replay storage and confirmed failure site.
#[expect(clippy::too_many_arguments)]
fn record_invariant_failure(
    failure_file: &Path,
    call_sequence: &[BaseCounterExample],
    settings: &InvariantSettings,
    assertion_failure: bool,
    storage: &[SymbolicStorageAssignment],
    failure_site: Option<SymbolicInvariantFailureSite>,
    fingerprint_provenance: Option<PersistedFingerprintProvenance>,
    fork_block_number: Option<u64>,
) {
    if let Some(parent) = failure_file.parent()
        && let Err(err) = foundry_common::fs::create_dir_all(parent)
    {
        error!(%err, "Failed to create invariant failure file parent dir");
        return;
    }

    if let Err(err) = foundry_common::fs::write_json_file(
        failure_file,
        &InvariantPersistedFailure {
            call_sequence: call_sequence.to_owned(),
            settings: settings.clone(),
            assertion_failure,
            storage: storage.to_vec(),
            failure_site,
            fingerprint_provenance,
            fork_block_number,
        },
    ) {
        error!(%err, "Failed to record call sequence");
    }
}

/// Persists a handler-side assertion bug with symbolic replay storage.
#[expect(clippy::too_many_arguments)]
fn record_handler_failure(
    failure_dir: &Path,
    reverter: Address,
    selector: Selector,
    fingerprint: B256,
    call_sequence: &[BaseCounterExample],
    settings: &InvariantSettings,
    storage: &[SymbolicStorageAssignment],
    fingerprint_provenance: Option<PersistedFingerprintProvenance>,
    fork_block_number: Option<u64>,
) {
    let handlers_dir = failure_dir.join("handlers");
    let file = handler_failure_file(&handlers_dir, reverter, selector);
    record_invariant_failure(
        &file,
        call_sequence,
        settings,
        true,
        storage,
        Some(SymbolicInvariantFailureSite::SequenceCall {
            target: reverter,
            selector,
            fingerprint,
        }),
        fingerprint_provenance,
        fork_block_number,
    );
}

fn handler_failure_file(handlers_dir: &Path, reverter: Address, selector: Selector) -> PathBuf {
    let mut buf = [0u8; 24];
    buf[..20].copy_from_slice(reverter.as_slice());
    buf[20..].copy_from_slice(selector.as_slice());
    handlers_dir.join(format!("{:x}.json", keccak256(buf)))
}

fn invariant_handler_failure_name(
    identified_contracts: &ContractsByAddress,
    reverter: Address,
    selector: Selector,
) -> String {
    identified_contracts
        .get(&reverter)
        .and_then(|(contract_name, abi)| {
            abi.functions()
                .find(|f| f.selector() == selector)
                .map(|f| format!("{contract_name}::{}", f.name))
        })
        .unwrap_or_else(|| format!("{reverter}::{selector}"))
}

fn should_symbolically_import_fuzz_corpus(config: &Config, func: &Function) -> bool {
    config.symbolic.use_fuzz_corpus && func.test_function_kind().is_fuzz_test()
}

pub(crate) fn effective_test_function_kind(
    kind: TestFunctionKind,
    config: &Config,
    func: &Function,
) -> TestFunctionKind {
    if should_symbolically_import_fuzz_corpus(config, func) {
        TestFunctionKind::SymbolicTest
    } else {
        kind
    }
}

fn symbolic_invariant_unsupported_domain_reason(
    invariant_config: &InvariantConfig,
    symbolic_targets: &[SymbolicInvariantTarget],
    drops_target: bool,
    legacy_assertions: bool,
) -> Option<&'static str> {
    if legacy_assertions {
        return Some("symbolic execution does not model the legacy_assertions failed() call");
    }
    if invariant_config.has_delay() {
        return Some("symbolic invariant execution does not model warp/roll delays");
    }
    if invariant_config.max_gas_price.is_some_and(|max| max > 0) {
        return Some("symbolic invariant execution does not model fuzzed gas prices");
    }
    if invariant_config.gas_starvation_weight > 0 {
        return Some("symbolic invariant execution does not model gas starvation");
    }
    if invariant_config.call_override {
        return Some("symbolic invariant execution does not model call override targets");
    }
    if invariant_config.corpus.payable_value_weight > 0
        && symbolic_targets
            .iter()
            .any(|target| target.function.state_mutability == StateMutability::Payable)
    {
        return Some("symbolic invariant execution does not model payable call values");
    }
    if drops_target {
        return Some(
            "Forge calls no state-changing function of a `targetContract` address; name them with \
             `targetInterface`",
        );
    }
    None
}

/// Solves a live comparison from its concrete prefix. Only the campaign can turn the returned
/// sequence into a reported failure or a coverage-winning corpus entry.
#[expect(clippy::too_many_arguments)]
fn solve_live_invariant_frontier<FEN: FoundryEvmNetwork>(
    mut executor: Executor<FEN>,
    targets: &TargetedContracts,
    senders: &SenderFilters,
    config: &SymbolicConfig,
    ffi_enabled: bool,
    frontier: &foundry_evm::executors::fuzz::FuzzBranchFrontier,
    deadline: Instant,
    queries: u32,
) -> LiveInvariantSolution {
    let sequence = frontier.sequence();
    let call = sequence.last().expect("frontier has a call");
    let (cmp, result) = frontier.comparison();
    let mut outcome = LiveInvariantSolution::default();
    if Instant::now() >= deadline
        || queries == 0
        || call.call_details.value.is_some_and(|value| !value.is_zero())
        || sequence.iter().any(|tx| !senders.allows(tx.sender) || !targets.can_replay(tx))
    {
        return outcome;
    }
    let Some(selector) = call.call_details.calldata.get(..4).map(Selector::from_slice) else {
        return outcome;
    };
    let function = targets
        .get(&call.call_details.target)
        .and_then(|target| target.fuzzed_function_by_selector(selector).cloned());
    let Some(function) = function else { return outcome };
    let Ok(args) = function.abi_decode_input(&call.call_details.calldata[4..]) else {
        return outcome;
    };
    for tx in &sequence[..sequence.len() - 1] {
        if execute_and_commit_tx(&mut executor, tx).is_err() || Instant::now() >= deadline {
            return outcome;
        }
    }
    // Each attempt yields within a short slice; the worker additionally enforces campaign-wide
    // time, query and job budgets. A zero timeout would disable the symbolic deadline.
    if Instant::now() >= deadline {
        return outcome;
    }
    // The campaign advances the block by the call's delays before it executes the call, so the
    // search and the candidate replays below see the same timestamp and number.
    apply_invariant_call_delay(&mut executor, call);
    let mut config = config.clone();
    config.timeout = Some(1);
    config.max_solver_queries = queries;
    let mut symbolic = SymbolicExecutor::new(config);
    let search = symbolic.search_branch_target(SymbolicRunInput {
        executor: ExecutorView::new(&executor),
        target: call.call_details.target,
        sender: call.sender,
        function: &function,
        value: U256::ZERO,
        ffi_enabled,
        collect_success_input: false,
        corpus_seeds: vec![SymbolicConcreteInput {
            args,
            calldata: call.call_details.calldata.clone(),
        }],
        branch_target: Some(SymbolicBranchTarget::new(cmp.address, cmp.pc, cmp.opcode, result)),
        fuzz_fail_on_revert: None,
    });
    let stats = match &search.execution {
        SymbolicRunResult::Safe { stats, .. }
        | SymbolicRunResult::Counterexample { stats, .. }
        | SymbolicRunResult::Incomplete { stats, .. }
        | SymbolicRunResult::Skipped { stats, .. } => stats,
    };
    outcome.solver_queries = stats.solver_queries;
    outcome.solver_time_ms = stats.solver_time_ms;
    for candidate in search.candidates {
        let mut solved = call.clone();
        solved.call_details.calldata = candidate.calldata;
        let mut replay = executor.clone();
        replay.inspector_mut().collect_evm_cmp_log(true);
        // The delay is already applied; the campaign applies it again from the returned call.
        let probe = BasicTxDetails { warp: None, roll: None, ..solved.clone() };
        let Ok(raw) = execute_tx(&mut replay, &probe) else { continue };
        let site = FuzzBranchFrontierSite { address: cmp.address, pc: cmp.pc, opcode: cmp.opcode };
        if !raw.execution_cancelled
            && raw.result.as_ref() != MAGIC_ASSUME
            && frontier_comparison_flipped(
                site,
                result,
                raw.evm_cmp_values.as_deref().unwrap_or_default(),
            )
        {
            let mut sequence = sequence.to_vec();
            *sequence.last_mut().expect("frontier has a call") = solved;
            outcome.sequence = Some(sequence);
            break;
        }
    }
    outcome
}

/// Replays one corpus-minimization candidate and records its coverage observation.
fn replay_fuzz_minimize<FEN: FoundryEvmNetwork>(
    result: &mut TestResult,
    minimize: &FuzzMinimizeConfig,
    target: String,
    executor: &Executor<FEN>,
    corpus: &FuzzCorpusConfig,
    replay_target: ShowmapReplayTarget<'_>,
) {
    let Ok(mut evm_edge_indices_by_target) = minimize.evm_edge_indices.lock() else {
        result.single_fail(Some("minimize edge index lock poisoned".to_string()));
        return;
    };
    let evm_edge_indices = evm_edge_indices_by_target
        .entry(target.clone())
        .or_insert_with(|| Arc::new(Mutex::new(Default::default())))
        .clone();
    drop(evm_edge_indices_by_target);
    let Ok(mut evm_edge_indices) = evm_edge_indices.lock() else {
        result.single_fail(Some("minimize edge index lock poisoned".to_string()));
        return;
    };
    match replay_sequence_for_minimization(
        executor,
        MinimizationReplayInput {
            sequence: minimize.input.as_ref(),
            evm_edge_indices: &mut evm_edge_indices,
            corpus,
            stop_at_campaign_end: matches!(minimize.mode, FuzzMinimizeMode::Tmin),
        },
        replay_target,
    ) {
        Ok(observation) => {
            let replayed = observation.replayed;
            let skipped = observation.skipped + observation.unmatched;
            let Ok(mut observations) = minimize.observations.lock() else {
                result.single_fail(Some("minimize observations lock poisoned".to_string()));
                return;
            };
            observations.push(FuzzMinimizeObservation { target, observation });
            result.replay_result(replayed, 0, skipped, std::time::Duration::ZERO);
        }
        Err(e) => result.single_fail(Some(e.to_string())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cmd::test::{FilterArgs, RerunFailure};
    use foundry_common::EmptyTestFilter;
    use foundry_config::NatSpec;

    const CONTRACT_NAME: &str = "src/Test.t.sol:InvariantTest";

    fn stateful_frontier_record(
        id: u64,
        sequence_index: usize,
        call_index: usize,
        both_results_retained: bool,
    ) -> FuzzBranchFrontierRecord {
        FuzzBranchFrontierRecord {
            id,
            both_results_retained,
            call_index,
            sequence: Vec::new(),
            sequence_index: Some(sequence_index),
            site: FuzzBranchFrontierSite {
                address: Address::ZERO,
                pc: id as usize,
                opcode: opcode::EQ,
            },
            operands: FuzzBranchFrontierOperands { result: false },
        }
    }

    #[test]
    fn symbolic_artifact_file_name_hashes_full_identity() {
        let single = symbolic_artifact_file_name(
            "src/A.t.sol:Contract",
            "test_collision()",
            SymbolicCounterexampleArtifactKind::SingleCall,
        );
        let same_file_component_different_contract = symbolic_artifact_file_name(
            "src/B.t.sol:Contract",
            "test_collision()",
            SymbolicCounterexampleArtifactKind::SingleCall,
        );
        let same_contract_different_kind = symbolic_artifact_file_name(
            "src/A.t.sol:Contract",
            "test_collision()",
            SymbolicCounterexampleArtifactKind::Sequence,
        );

        assert_ne!(single, same_file_component_different_contract);
        assert_ne!(single, same_contract_different_kind);

        let hash = single
            .strip_prefix("test_collision__-")
            .and_then(|value| value.strip_suffix(".json"))
            .expect("file name should include sanitized value prefix and json suffix");
        assert_eq!(hash.len(), 32);
    }

    #[test]
    fn stateful_frontier_paths_include_artifact_pass_and_campaign() {
        let root = Path::new("/tmp/frontiers");
        let first =
            invariant_frontier_dir(root, "src/a/Same.t.sol:Same", None, "ethereum", "single");
        let other_artifact =
            invariant_frontier_dir(root, "src/b/Same.t.sol:Same", None, "ethereum", "single");
        let other_profile =
            invariant_frontier_dir(root, "src/a/Same.t.sol:Same", None, "tempo", "override");
        let default_pass =
            invariant_frontier_dir(root, "src/a/Same.t.sol:Same", None, "ethereum", "default");
        let override_pass =
            invariant_frontier_dir(root, "src/a/Same.t.sol:Same", None, "ethereum", "override");
        let isolated = invariant_frontier_dir(
            root,
            "src/a/Same.t.sol:Same",
            Some("invariant_one"),
            "ethereum",
            "single",
        );

        assert_ne!(first, other_artifact);
        assert_ne!(first, other_profile);
        assert_ne!(default_pass, override_pass);
        assert_ne!(first, isolated);
        assert!(first.ends_with("ethereum/single/shared"));
        assert!(isolated.ends_with("ethereum/single/isolated/invariant_one"));

        let mut corpus = FuzzCorpusConfig {
            corpus_dir: Some(PathBuf::from("/tmp/corpus")),
            frontier_dir: Some(root.to_path_buf()),
            ..Default::default()
        };
        let failures = invariant_suite_paths(
            &mut corpus,
            PathBuf::from("/tmp/persist"),
            "src/a/Same.t.sol:Same",
            Some("invariant_one"),
            "ethereum",
            "single",
        );
        assert_eq!(
            corpus.corpus_dir,
            Some(canonicalized(PathBuf::from("/tmp/corpus/Same/invariant_one")))
        );
        assert_eq!(corpus.frontier_dir, Some(canonicalized(isolated)));
        assert_eq!(failures, canonicalized(PathBuf::from("/tmp/persist/failures/Same")));
    }

    #[test]
    fn symbolic_sequence_failure_identity_includes_failure_site() {
        let outcome =
            |site: CheckSequenceFailureSite, reason: &str, kind: u8| CheckSequenceOutcome {
                success: false,
                replayed_entirely: false,
                reason: Some(reason.to_string()),
                calls_count: 1,
                reverts: 0,
                failure_site: Some(site),
                sequence_assertion_failure: true,
                sequence_reverter: None,
                raw_failure: None,
                failure_identity: Some(B256::repeat_byte(kind)),
            };
        let site = |target: u8, fingerprint: u8| CheckSequenceFailureSite::SequenceCall {
            target: Address::with_last_byte(target),
            selector: Selector::from([0, 0, 0, 1]),
            fingerprint: B256::repeat_byte(fingerprint),
        };
        let expected = outcome(site(1, 1), "1001 != 0", 1);

        assert!(same_sequence_failure(&outcome(site(1, 1), "1001 != 0", 1), &expected));
        assert!(same_sequence_failure(&outcome(site(1, 1), "5 != 0", 1), &expected));
        assert!(!same_sequence_failure(&outcome(site(1, 1), "1001 != 0", 2), &expected));
        assert!(!same_sequence_failure(&outcome(site(2, 1), "1001 != 0", 1), &expected));
        assert!(!same_sequence_failure(&outcome(site(1, 2), "1001 != 0", 1), &expected));
        let unknown = CheckSequenceOutcome { failure_identity: None, ..expected };
        assert!(!same_sequence_failure(&unknown, &unknown));
    }

    #[test]
    fn stateful_frontiers_sample_sequence_depth() {
        let frontiers =
            [(6, 7), (0, 1), (8, 9), (3, 4), (9, 9), (2, 3), (5, 6), (1, 2), (7, 8), (4, 5)]
                .into_iter()
                .map(|(id, call_index)| {
                    stateful_frontier_record(id, id as usize, call_index, false)
                })
                .collect();

        let ids = select_stateful_frontiers(frontiers, 5, false)
            .into_iter()
            .map(|frontier| frontier.id)
            .collect::<Vec<_>>();

        assert_eq!(ids, [1, 3, 5, 7, 9]);
    }

    #[test]
    fn stateful_frontiers_reserve_deep_retained_context() {
        let frontiers = || {
            (0..12)
                .map(|id| stateful_frontier_record(id, id as usize, id as usize, id >= 10))
                .collect()
        };

        let single_id = select_stateful_frontiers(frontiers(), 1, false)[0].id;
        assert_eq!(single_id, 5);

        let ids = select_stateful_frontiers(frontiers(), 5, false)
            .into_iter()
            .map(|frontier| frontier.id)
            .collect::<Vec<_>>();

        assert_eq!(ids, [1, 3, 5, 7, 11]);
    }

    #[test]
    fn stateful_frontiers_prioritize_distinct_call_contexts() {
        let frontiers = [(0, 0, 0), (1, 0, 0), (2, 1, 1), (3, 1, 1), (4, 2, 2)]
            .into_iter()
            .map(|(id, sequence_index, call_index)| {
                stateful_frontier_record(id, sequence_index, call_index, false)
            })
            .collect();

        let ids = select_stateful_frontiers(frontiers, 3, false)
            .into_iter()
            .map(|frontier| frontier.id)
            .collect::<Vec<_>>();

        assert_eq!(ids, [1, 3, 4]);
    }

    #[test]
    fn stateful_frontier_reservation_keeps_primary_contexts() {
        let frontiers = [
            (0, 0, 0, false),
            (1, 0, 0, false),
            (2, 1, 1, false),
            (3, 2, 2, false),
            (4, 3, 3, true),
        ]
        .into_iter()
        .map(|(id, sequence_index, call_index, both_results_retained)| {
            stateful_frontier_record(id, sequence_index, call_index, both_results_retained)
        })
        .collect();

        let ids = select_stateful_frontiers(frontiers, 4, false)
            .into_iter()
            .map(|frontier| frontier.id)
            .collect::<Vec<_>>();

        assert_eq!(ids, [1, 2, 3, 4]);
    }

    #[test]
    fn stateful_frontier_reservation_keeps_fallback_contexts() {
        let frontiers =
            [(0, 0, 0, false), (1, 1, 1, true), (2, 1, 1, true), (3, 2, 2, true), (4, 3, 3, true)]
                .into_iter()
                .map(|(id, sequence_index, call_index, both_results_retained)| {
                    stateful_frontier_record(id, sequence_index, call_index, both_results_retained)
                })
                .collect();

        let ids = select_stateful_frontiers(frontiers, 4, false)
            .into_iter()
            .map(|frontier| frontier.id)
            .collect::<Vec<_>>();

        assert_eq!(ids, [0, 2, 3, 4]);
    }

    #[test]
    fn stateful_frontiers_fill_from_retained_outcomes() {
        let frontiers =
            (0..5).map(|id| stateful_frontier_record(id, id as usize, id as usize, true)).collect();

        let ids = select_stateful_frontiers(frontiers, 4, false)
            .into_iter()
            .map(|frontier| frontier.id)
            .collect::<Vec<_>>();

        assert_eq!(ids, [0, 1, 3, 4]);
    }

    #[test]
    fn stateful_frontier_replay_requires_opposite_result_at_same_site() {
        let address = Address::with_last_byte(1);
        let site = FuzzBranchFrontierSite { address, pc: 7, opcode: opcode::LT };
        let comparison = |address, pc, op1, op2| CmpOperands {
            address,
            pc,
            opcode: opcode::LT,
            op1: U256::from(op1),
            op2: U256::from(op2),
        };

        assert!(frontier_comparison_flipped(site, true, &[comparison(address, 7, 2, 1)]));
        assert!(!frontier_comparison_flipped(site, true, &[comparison(address, 7, 1, 2)]));
        assert!(!frontier_comparison_flipped(
            site,
            true,
            &[comparison(Address::with_last_byte(2), 7, 2, 1)]
        ));
        assert!(!frontier_comparison_flipped(site, true, &[comparison(address, 8, 2, 1)]));
    }

    fn anchor_count(abi: &JsonAbi, inline_config: &InlineConfig, filter: &dyn TestFilter) -> usize {
        let config = Config::default();
        count_runnable_invariant_campaign_anchors(
            abi,
            filter,
            InvariantCampaignScope {
                config: &config,
                inline_config,
                contract_name: CONTRACT_NAME,
                all_override_networks: &[],
                pass_network: None,
            },
        )
    }

    /// Returns inline config that applies `docs` to `function` of the test contract.
    fn function_inline_config(function: &str, docs: &str) -> InlineConfig {
        let mut inline_config = InlineConfig::new();
        inline_config
            .insert(&NatSpec {
                contract: CONTRACT_NAME.to_string(),
                function: Some(function.to_string()),
                line: "1:1".to_string(),
                docs: docs.to_string(),
            })
            .unwrap();
        inline_config
    }

    #[test]
    fn runnable_campaign_anchor_count_merges_boolean_suite_and_counts_optimizations() {
        let abi = JsonAbi::parse([
            "function invariantOne() external",
            "function invariantTwo() external",
            "function invariantOptimizeA() external returns (int256)",
            "function invariantOptimizeB() external returns (int256)",
        ])
        .unwrap();

        let inline_config = InlineConfig::new();
        assert_eq!(anchor_count(&abi, &inline_config, &EmptyTestFilter::default()), 3);

        let mut filter = FilterArgs::default().merge_with_config(&Config::default());
        filter.set_rerun_failures(vec![RerunFailure {
            contract: CONTRACT_NAME.to_owned(),
            test: "invariantOptimizeA()".to_owned(),
        }]);
        assert_eq!(anchor_count(&abi, &inline_config, &filter), 1);
    }

    #[test]
    fn runnable_campaign_anchor_count_splits_boolean_suite_when_configs_differ() {
        let abi = JsonAbi::parse([
            "function invariantOne() external",
            "function invariantTwo() external",
        ])
        .unwrap();
        let inline_config =
            function_inline_config("invariantTwo", "forge-config: default.invariant.depth = 1");

        assert_eq!(anchor_count(&abi, &inline_config, &EmptyTestFilter::default()), 2);
    }

    #[test]
    fn selected_campaign_merges_without_changing_namespace() {
        let abi = JsonAbi::parse([
            "function invariantOne() external",
            "function invariantTwo() external",
            "function invariantThree() external",
        ])
        .unwrap();
        let functions = abi.functions().collect::<Vec<_>>();
        let selected = functions
            .iter()
            .copied()
            .filter(|func| func.name != "invariantThree")
            .collect::<Vec<_>>();
        let inline_config = function_inline_config(
            "invariantThree",
            "forge-config: default.invariant.fail-on-revert = true",
        );
        let config = Config::default();
        let selection = select_invariant_campaigns(
            &functions,
            &selected,
            &config,
            &inline_config,
            CONTRACT_NAME,
        );
        assert_eq!(selection.anchor_count(), 1);
        assert!(selection.merge_boolean_suite);
        assert!(!selection.shared_boolean_namespace);

        let uniform = select_invariant_campaigns(
            &functions,
            &selected,
            &config,
            &InlineConfig::new(),
            CONTRACT_NAME,
        );
        assert_eq!(uniform.anchor_count(), 1);
        assert!(uniform.merge_boolean_suite);
        assert!(uniform.shared_boolean_namespace);
    }

    #[test]
    fn runnable_campaign_anchor_count_splits_boolean_suite_when_corpus_weight_provenance_differs() {
        let abi = JsonAbi::parse([
            "function invariantOne() external",
            "function invariantTwo() external",
        ])
        .unwrap();
        let inline_config = function_inline_config(
            "invariantTwo",
            "forge-config: default.invariant.corpus_random_sequence_weight = 10",
        );

        assert_eq!(anchor_count(&abi, &inline_config, &EmptyTestFilter::default()), 2);
    }

    #[test]
    fn runnable_campaign_anchor_count_respects_network_pass() {
        let abi = JsonAbi::parse(["function invariantTempoOnly() external"]).unwrap();
        let inline_config = function_inline_config(
            "invariantTempoOnly",
            r#"forge-config: default.networks.network = "tempo""#,
        );
        let config = Config::default();
        let override_networks = [NetworkVariant::Tempo];

        let default_pass = count_runnable_invariant_campaign_anchors(
            &abi,
            &EmptyTestFilter::default(),
            InvariantCampaignScope {
                config: &config,
                inline_config: &inline_config,
                contract_name: CONTRACT_NAME,
                all_override_networks: &override_networks,
                pass_network: None,
            },
        );
        let tempo_pass = count_runnable_invariant_campaign_anchors(
            &abi,
            &EmptyTestFilter::default(),
            InvariantCampaignScope {
                config: &config,
                inline_config: &inline_config,
                contract_name: CONTRACT_NAME,
                all_override_networks: &override_networks,
                pass_network: Some(&NetworkVariant::Tempo),
            },
        );

        assert_eq!(default_pass, 0);
        assert_eq!(tempo_pass, 1);
    }
}
