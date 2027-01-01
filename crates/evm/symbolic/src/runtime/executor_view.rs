use super::*;
use alloy_primitives::map::B256HashMap;
use evm2::{
    Evm, EvmTypes,
    evm::{AccountInfo, EmptyDB},
    interpreter::Message,
};
use foundry_common::contracts::ContractsByArtifact;
use foundry_config::Chain;
use foundry_evm::{
    core::{
        backend::Backend,
        evm::{EvmEnv, EvmFactoryFor, FoundryEvmFactory, bsc_p256},
    },
    fuzz::strategies::LiteralsDictionary,
    inspectors::cheatcodes::{CheatcodesCore, Prank, RecordAccess, StorageHook},
};
use std::{cell::RefCell, collections::BTreeMap};

/// Reads of a backend's accepted state, independent of its network.
///
/// Backend failures surface as [`SymbolicError::Backend`].
pub(crate) trait AcceptedState {
    /// Returns an account, with its code.
    fn basic(&self, address: Address) -> Result<Option<AccountInfo>, SymbolicError>;

    /// Returns a storage slot.
    fn storage(&self, address: Address, slot: U256) -> Result<U256, SymbolicError>;

    /// Returns the cached storage slots of an account, with their values, in slot order.
    fn storage_slots(&self, address: Address) -> Vec<(U256, U256)>;

    /// Returns a block hash.
    fn block_hash(&self, number: U256) -> Result<B256, SymbolicError>;

    /// Returns whether Forge runs the cheatcodes that `address` calls while a fork is active.
    fn has_cheatcode_access(&self, address: Address) -> bool;
}

impl<FEN: FoundryEvmNetwork> AcceptedState for Backend<FEN> {
    fn basic(&self, address: Address) -> Result<Option<AccountInfo>, SymbolicError> {
        Self::basic(self, address).map_err(backend_error)
    }

    fn storage(&self, address: Address, slot: U256) -> Result<U256, SymbolicError> {
        Self::storage(self, address, slot).map_err(backend_error)
    }

    fn storage_slots(&self, address: Address) -> Vec<(U256, U256)> {
        let mut slots = self
            .lifecycle()
            .active()
            .cache
            .as_ref()
            .and_then(|cache| cache.storage.get(&address))
            .into_iter()
            .flat_map(|storage| storage.slots.iter().map(|(slot, value)| (*slot, *value)))
            .collect::<Vec<_>>();
        slots.sort_unstable();
        slots
    }

    fn block_hash(&self, number: U256) -> Result<B256, SymbolicError> {
        Self::block_hash(self, number).map_err(backend_error)
    }

    fn has_cheatcode_access(&self, address: Address) -> bool {
        Self::has_cheatcode_access(self, &address)
    }
}

fn backend_error(err: impl std::fmt::Display) -> SymbolicError {
    SymbolicError::Backend(err.to_string())
}

/// A token of Base, which runs a precompile for all addresses with this prefix.
const BASE_TOKEN_ADDRESS: Address = address!("0xb200000000000000000000000000000000000000");

/// The precompiles that calls run on the configured network, independent of its EVM types.
pub(crate) trait NetworkPrecompiles {
    /// Returns whether a call to `address` runs a precompile, which the network need not list.
    fn contains(&self, address: Address) -> bool;

    /// Runs the precompile at `address` on `input` with at most `gas` gas, without any state.
    ///
    /// Returns `None` when it fails, including when it runs out of gas.
    fn run(&self, address: Address, input: &[u8], gas: u64) -> Option<Bytes>;
}

impl<T: EvmTypes> NetworkPrecompiles for RefCell<Evm<'_, T>> {
    fn contains(&self, address: Address) -> bool {
        self.borrow().precompiles().contains(&address)
    }

    fn run(&self, address: Address, input: &[u8], gas: u64) -> Option<Bytes> {
        let evm = &mut *self.borrow_mut();
        let message = Message::<T> {
            call_target: address,
            code_address: address,
            input: Bytes::copy_from_slice(input).into(),
            ..Default::default()
        };
        let mut precompiles = evm.take_precompiles();
        let result = precompiles.execute(evm, &message, &mut GasTracker::new(gas));
        evm.set_boxed_precompiles(precompiles);
        Some(result?.ok()?.into_bytes())
    }
}

/// Network-independent, read-only view of a concrete Foundry executor.
///
/// The view is built by the caller of the public entry points so the symbolic executor does not
/// have to be monomorphized for every [`FoundryEvmNetwork`].
pub struct ExecutorView<'a> {
    pub(crate) backend: &'a dyn AcceptedState,
    pub(crate) spec_id: SpecId,
    /// The precompiles of the configured network, hardfork and chain, which calls run.
    pub(crate) precompiles: Box<dyn NetworkPrecompiles + 'a>,
    /// Those the network lists, in address order. Like Forge's, cheatcodes only reject these.
    pub(crate) precompile_addresses: Vec<Address>,
    /// Precompiles the configured network adds to those of `spec_id`, listed or not.
    pub(crate) network_precompiles: Vec<Address>,
    /// Whether the network has others, such as the tokens of Tempo and Base.
    pub(crate) unlisted_precompiles: bool,
    /// BSC's `P256VERIFY` in `precompiles`, as [`bsc_p256`] describes it. No other precompile that
    /// is modeled depends on the chain or the time.
    pub(crate) bsc_p256: Option<Option<bool>>,
    /// Whether calls run on an Arbitrum chain, where Forge itself answers calls to ArbSys.
    pub(crate) arbitrum: bool,
    pub(crate) chain_id: u64,
    pub(crate) memory_limit: u64,
    /// Gas limit of the calls and deployments the executor runs.
    pub(crate) gas_limit: u64,
    pub(crate) max_code_size: usize,
    /// Initcode size limit of CREATE, CREATE2, and `vm.deployCode`, or `usize::MAX` before
    /// EIP-3860.
    pub(crate) max_initcode_size: usize,
    /// Whether calls to EIP-7702 delegated accounts run the delegate's code.
    pub(crate) eip7702_delegations: bool,
    pub(crate) active_fork_id: Option<U256>,
    /// The block of the active fork, which ArbSys returns there.
    pub(crate) fork_block_number: Option<u64>,
    /// Addresses cached by the active context, including committed-session reads.
    pub(crate) account_addresses: Vec<Address>,
    pub(crate) block: ExecutorBlock,
    pub(crate) gas_price: u128,
    pub(crate) isolate: bool,
    /// Forge's `always_use_create_2_factory` setting, which routes a CREATE2 from a root frame, or
    /// from a frame with a prank at its own depth, through the CREATE2 factory.
    pub(crate) always_use_create_2_factory: bool,
    /// Whether `vm.expectRevert` may be satisfied by an internal call below the next call.
    pub(crate) internal_expect_revert: bool,
    /// Whether a failed assertion cheatcode reverts its call instead of setting the fail slot.
    pub(crate) assertions_revert: bool,
    pub(crate) blob_hashes: Vec<B256>,
    /// Whether a fork is active while a cheatcode overrides an environment opcode, which Forge's
    /// `failed()` call under `legacy_assertions` looks up without the fork.
    pub(crate) env_overrides_on_fork: bool,
    pub(crate) arbitrary_storage_targets: Vec<(Address, bool)>,
    pub(crate) arbitrary_storage_copies: Vec<(Address, Address)>,
    /// Slots of arbitrary storage and copies that `setUp` wrote with `vm.store`.
    pub(crate) arbitrary_storage_explicit_slots: Vec<(Address, U256)>,
    /// Slots of arbitrary storage that hold a value `setUp` drew.
    pub(crate) arbitrary_storage_cached_slots: Vec<(Address, U256)>,
    pub(crate) storage_load_hooks: Vec<(Address, StorageHook)>,
    pub(crate) storage_store_hooks: Vec<(Address, StorageHook)>,
    pub(crate) mapping_storage_store_hooks: Vec<((Address, U256), StorageHook)>,
    /// Cheatcode state that `setUp` left behind, which Forge keeps for the test.
    pub(crate) cheatcodes: Option<&'a CheatcodesCore>,
    /// Pranks by the depth Forge keeps them at.
    pub(crate) pranks: BTreeMap<usize, Prank>,
    /// The `tx.origin` that a prank in `setUp` left.
    pub(crate) origin_override: Option<Address>,
    /// Whether `setUp` left a broadcast active.
    pub(crate) broadcasting: bool,
    pub(crate) accesses: Option<&'a RecordAccess>,
    pub(crate) recording_accesses: bool,
    /// Project artifacts, used to find the storage layouts of deployed contracts.
    pub(crate) known_contracts: Option<&'a ContractsByArtifact>,
    /// Source literals, used as candidate keys of constant-folded mapping slots.
    pub(crate) literals: Option<&'a LiteralsDictionary>,
    /// Constants that the sources and the dependencies spell, used to tell constant-folded slots
    /// and their keys apart from the others.
    pub(crate) source_constants: Option<&'a SourceConstants>,
    pub(crate) expects_safe_memory: bool,
    /// Accounts the backend marks persistent across fork switches, which `vm.isPersistent` sees.
    pub(crate) persistent_accounts: Vec<Address>,
    /// The test contract whose `failed()` Forge also calls under `legacy_assertions`.
    pub(crate) legacy_failed_target: Option<Address>,
    /// Cheatcode addresses of the network besides the standard one, whose reverts Forge never
    /// ignores under `fuzz.fail_on_revert = false`.
    pub(crate) extra_cheatcode_addresses: &'static [Address],
    /// The id the backend gives its next state snapshot, which the test's snapshots continue from.
    pub(crate) next_snapshot_id: u64,
    /// State snapshots the backend holds, such as those `setUp` took.
    pub(crate) backend_snapshots: Vec<U256>,
}

/// Block environment values exposed to symbolic execution.
pub(crate) struct ExecutorBlock {
    pub(crate) coinbase: Address,
    pub(crate) timestamp: U256,
    pub(crate) number: U256,
    pub(crate) difficulty: U256,
    pub(crate) gas_limit: U256,
    pub(crate) basefee: U256,
    /// Whether `vm.fee` set the base fee.
    pub(crate) basefee_set: bool,
    pub(crate) blob_basefee: U256,
    pub(crate) slot_num: U256,
}

impl<'a> ExecutorView<'a> {
    /// Snapshots the environment, backend, and cheatcode configuration of `executor`.
    pub fn new<FEN: FoundryEvmNetwork>(executor: &'a Executor<FEN>) -> Self {
        let backend = executor.backend();
        let mut evm_env = *executor.evm_env();
        let cheats = executor.inspector().cheatcodes.as_deref();
        // Concrete calls use the version last requested with `vm.setEvmVersion`. The executor's
        // environment only takes it over when `setUp` returns, and loses it again when the test
        // function has inline configuration.
        if let Some(spec) = cheats.and_then(|cheats| cheats.execution_evm_version)
            && spec != evm_env.spec
        {
            evm_env = EvmFactoryFor::<FEN>::default().env_with_spec(evm_env, spec);
        }
        let block = cheats.and_then(|cheats| cheats.block.as_ref()).unwrap_or(&evm_env.block);
        let difficulty = if evm_env.version.feature(EvmFeatures::EIP4399) {
            block.prevrandao
        } else {
            block.difficulty
        };
        // Environment cheatcodes the running transaction cannot apply override their opcodes.
        let overrides =
            cheats.and_then(|cheats| cheats.env_overrides.get(backend.active_fork_id()));
        let tx = executor.tx();
        let next_snapshot_id = backend.lifecycle().next_snapshot_id().saturating_to::<u64>();

        let account_addresses = backend
            .lifecycle()
            .active()
            .cache
            .as_ref()
            .map(|cache| cache.accounts.keys().copied().collect())
            .unwrap_or_default();

        let evm =
            backend.factory().new_evm(EmptyDB::default(), EvmEnv { block: *block, ..evm_env });
        let mut precompile_addresses = evm.precompiles().addresses();
        precompile_addresses.sort_unstable();
        let network_precompiles =
            backend.networks().precompiles(None).into_values().collect::<Vec<_>>();
        let unlisted_precompiles =
            network_precompiles.iter().chain([&BASE_TOKEN_ADDRESS]).any(|address| {
                evm.precompiles().contains(address) && !precompile_addresses.contains(address)
            });

        Self {
            backend,
            spec_id: evm_env.spec.into(),
            precompiles: Box::new(RefCell::new(evm)),
            precompile_addresses,
            network_precompiles,
            unlisted_precompiles,
            bsc_p256: bsc_p256(evm_env.chain_id(), block.timestamp.saturating_to()),
            arbitrum: Chain::from_id(evm_env.chain_id()).is_arbitrum(),
            chain_id: overrides
                .and_then(|overrides| overrides.chain_id)
                .unwrap_or(evm_env.chain_id()),
            memory_limit: evm_env.version.memory_limit,
            gas_limit: executor.gas_limit(),
            max_code_size: evm_env.version.max_code_size,
            max_initcode_size: if evm_env.version.feature(EvmFeatures::EIP3860) {
                evm_env.version.max_initcode_size
            } else {
                usize::MAX
            },
            eip7702_delegations: evm_env.version.feature(EvmFeatures::EIP7702),
            active_fork_id: backend.active_fork_id(),
            fork_block_number: backend.active_fork_block_number(),
            account_addresses,
            block: ExecutorBlock {
                coinbase: block.beneficiary,
                timestamp: block.timestamp,
                number: block.number,
                difficulty,
                gas_limit: block.gas_limit,
                basefee: overrides
                    .and_then(|overrides| overrides.basefee_override())
                    .map_or(block.basefee, U256::from),
                basefee_set: overrides
                    .is_some_and(|overrides| overrides.basefee_override().is_some()),
                blob_basefee: block.blob_basefee,
                slot_num: block.slot_num,
            },
            gas_price: overrides
                .and_then(|overrides| overrides.gas_price_override())
                .or_else(|| cheats.and_then(|cheats| cheats.gas_price))
                .unwrap_or_else(|| {
                    tx.gas_price().or_else(|| tx.max_fee_per_gas()).unwrap_or_default()
                }),
            isolate: cheats.is_some_and(|cheats| cheats.core.config.isolate),
            always_use_create_2_factory: cheats
                .is_some_and(|cheats| cheats.core.config.always_use_create_2_factory),
            internal_expect_revert: cheats
                .is_some_and(|cheats| cheats.core.config.internal_expect_revert),
            assertions_revert: cheats.is_none_or(|cheats| cheats.core.config.assertions_revert),
            blob_hashes: overrides
                .and_then(|overrides| overrides.blob_hashes.clone())
                .unwrap_or_else(|| tx.blob_versioned_hashes().unwrap_or_default().to_vec()),
            env_overrides_on_fork: backend.active_fork_id().is_some()
                && cheats.is_some_and(|cheats| cheats.env_overrides.is_any_set()),
            arbitrary_storage_targets: cheats
                .into_iter()
                .flat_map(|cheats| cheats.arbitrary_storage_target_overwrite_modes())
                .collect(),
            arbitrary_storage_copies: cheats
                .into_iter()
                .flat_map(|cheats| cheats.arbitrary_storage_copied_target_sources())
                .collect(),
            arbitrary_storage_explicit_slots: cheats
                .into_iter()
                .flat_map(|cheats| cheats.arbitrary_storage_explicit_slots())
                .collect(),
            arbitrary_storage_cached_slots: cheats
                .into_iter()
                .flat_map(|cheats| cheats.arbitrary_storage_cached_slots())
                .collect(),
            storage_load_hooks: cheats
                .into_iter()
                .flat_map(|cheats| cheats.storage_load_hooks())
                .collect(),
            storage_store_hooks: cheats
                .into_iter()
                .flat_map(|cheats| cheats.storage_store_hooks())
                .collect(),
            mapping_storage_store_hooks: cheats
                .into_iter()
                .flat_map(|cheats| cheats.mapping_storage_store_hooks())
                .map(|(target, root, hook)| ((target, root.into()), hook))
                .collect(),
            cheatcodes: cheats.map(|cheats| &cheats.core),
            pranks: cheats.map(|cheats| cheats.pranks.clone()).unwrap_or_default(),
            origin_override: cheats.and_then(|cheats| cheats.origin_override),
            broadcasting: cheats.is_some_and(|cheats| cheats.broadcast.is_some()),
            accesses: cheats.map(|cheats| &cheats.accesses),
            recording_accesses: cheats.is_some_and(|cheats| cheats.recording_accesses),
            known_contracts: None,
            literals: None,
            source_constants: None,
            expects_safe_memory: cheats.is_some_and(|cheats| !cheats.allowed_mem_writes.is_empty()),
            persistent_accounts: backend.lifecycle().forks().persistent_accounts().collect(),
            legacy_failed_target: None,
            extra_cheatcode_addresses: executor.inspector().extra_cheatcode_addresses(),
            next_snapshot_id,
            backend_snapshots: (0..next_snapshot_id)
                .map(U256::from)
                .filter(|&id| backend.lifecycle().has_snapshot(id))
                .collect(),
        }
    }

    /// Attaches the project artifacts and source literals that register the constant-folded
    /// mapping slots of deployed contracts before a run, and the constants of all sources.
    pub const fn with_project(
        mut self,
        known_contracts: &'a ContractsByArtifact,
        literals: &'a LiteralsDictionary,
        source_constants: &'a SourceConstants,
    ) -> Self {
        self.known_contracts = Some(known_contracts);
        self.literals = Some(literals);
        self.source_constants = Some(source_constants);
        self
    }

    /// Attaches the test contract whose `failed()` Forge also calls under `legacy_assertions`.
    pub const fn with_legacy_failed_target(mut self, target: Option<Address>) -> Self {
        self.legacy_failed_target = target;
        self
    }

    /// Returns whether cheatcodes reject `address` as a precompile.
    pub(crate) fn is_listed_precompile(&self, address: Address) -> bool {
        self.precompile_addresses.binary_search(&address).is_ok()
    }

    /// Returns whether Forge treats `address` as a CREATE2 deployer.
    pub(crate) fn is_create2_deployer(&self, address: Address) -> bool {
        address == DEFAULT_CREATE2_DEPLOYER
            || self
                .cheatcodes
                .is_some_and(|cheats| cheats.config.evm_opts.create2_deployer == address)
    }

    /// Returns the CREATE2 deployments setup made, as address, deployer, salt, and initcode.
    pub(crate) fn setup_create2_deployments(&self) -> &[(Address, Address, B256, Bytes)] {
        self.cheatcodes.map_or(&[], |cheats| &cheats.create2_deployments.deployments)
    }

    /// Largest runtime bytecode size modeled for an unknown external account, or `None` on
    /// pre-Spurious Dragon forks where the EVM imposed no code-size limit.
    pub(crate) fn max_symbolic_code_size(&self) -> Option<usize> {
        (self.spec_id >= SpecId::SPURIOUS_DRAGON).then(|| Version::new(self.spec_id).max_code_size)
    }

    /// Returns whether an account that the run does not know and that is no precompile is empty in
    /// a concrete run. A fork may have code there, and Arbitrum has ArbSys. `chain_id` is the
    /// path's chain ID, which `vm.chainId` changes for later calls.
    pub(crate) fn unknown_accounts_are_empty(&self, chain_id: &SymExpr) -> bool {
        self.active_fork_id.is_none()
            && !self.arbitrum
            && chain_id
                .as_const()
                .is_some_and(|chain_id| !Chain::from_id(chain_id.saturating_to()).is_arbitrum())
    }

    /// Returns the inputs of the Keccak hashes that setup computed, by hash.
    pub(crate) fn setup_keccak_preimages(&self) -> Option<&B256HashMap<Bytes>> {
        self.cheatcodes.map(|cheats| &*cheats.setup_keccak_preimages)
    }
}
