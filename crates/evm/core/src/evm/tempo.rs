//! Tempo execution integration.

use super::{
    EvmEnv, FoundryEvmExt, FoundryEvmFactory, FoundryEvmNetwork, FoundryExecutionHooks,
    FoundryTxConversion, FoundryTxResultExt, PrecompileStorageAccess, SendableExt,
    TransactionRequestFor, TxEnvelopeFor, TxPayload, placeholder_signature,
};
use crate::{
    constants::{CALLER, SYSTEM_PRECOMPILE_STUB, TEST_CONTRACT_ADDRESS},
    edgecov,
    tempo::{PATH_USD_ADDRESS, initialize_tempo_test_genesis_inner, install_fork_zone_contracts},
};
use alloy_consensus::{SignableTransaction, transaction::Recovered};
use alloy_eips::Typed2718;
use alloy_network::{
    AnyRpcTransaction, AnyTxEnvelope, NetworkTransactionBuilder, TransactionBuilder,
};
use alloy_primitives::{Address, Bytes};
use evm2::{
    Evm, EvmConfig, ExecutionConfig, OpcodeConfig, SpecId, TxResult, Version,
    bytecode::Bytecode,
    evm::{AccountInfo, CacheDB, DynDatabase, precompile::PrecompileProvider},
    registry::TxRegistry,
};
use foundry_common::sh_warn;
use foundry_evm_hardforks::FoundryHardfork;
use foundry_evm_networks::TEMPO_PRECOMPILE_ADDRESSES;
use std::sync::Arc;
use tempo_alloy::{TempoNetwork, primitives::TEMPO_TX_TYPE_ID};
use tempo_evm::{
    TempoEvmExt, TempoEvmFactory, TempoEvmTypes, TempoTx, TempoTxEnv, TempoTxResultExt,
    tempo_execution_config, tempo_opcode_config, tempo_tx_registry,
};
use tempo_hardfork::TempoHardfork;
use tempo_precompiles::{
    TempoPrecompiles,
    storage::{StorageAction, StorageActions, StorageCtx},
};

/// Tempo EVM network.
#[derive(Clone, Copy, Debug, Default)]
pub struct TempoEvmNetwork;

/// Tempo envelope of Foundry's RPC types.
type TempoNetworkTxEnvelope = TxEnvelopeFor<TempoEvmNetwork>;

impl FoundryEvmExt<TempoTxEnv> for TempoEvmExt {
    fn for_transaction(&mut self, _tx: &Recovered<TempoTxEnv>) {
        // Bounds the storage actions retained where no inspector drains them.
        self.actions.clear();
    }

    fn for_block(
        &mut self,
        _grandparent: &[Recovered<TempoTxEnv>],
        _parent: &[Recovered<TempoTxEnv>],
        _current: &[Recovered<TempoTxEnv>],
        _index: usize,
    ) {
        self.actions.clear();
    }

    fn resume_context(&mut self, _ext: Self) {
        // Tempo has no context state: the EVM kind, fee manager and pool flags are the same in
        // every context, and the resolved fee token, key expiry, storage actions and
        // non-creditable slots belong to the running transaction, the last two shared with its
        // precompiles.
    }

    fn replace_while_executing(&mut self, ext: Self) {
        // The running EVM's precompiles keep recording into this storage-action recorder.
        let actions = std::mem::replace(&mut self.actions, StorageActions::disabled());
        *self = Self { actions, ..ext };
    }
}

// SAFETY: `detached` allocates fresh transaction-local state instead of cloning or reading the
// `Rc` handles; every other field is `Send + Sync`.
unsafe impl SendableExt for TempoEvmExt {
    fn detached(&self) -> Self {
        Self {
            fee_manager: Arc::clone(&self.fee_manager),
            actions: if self.actions.is_enabled() {
                StorageActions::enabled()
            } else {
                StorageActions::disabled()
            },
            skip_valid_after_check: self.skip_valid_after_check,
            skip_liquidity_check: self.skip_liquidity_check,
            resolved_fee_token: self.resolved_fee_token,
            key_expiry: self.key_expiry,
            ..Self::default()
        }
    }
}

impl FoundryTxResultExt for TempoTxResultExt {}

impl FoundryEvmNetwork for TempoEvmNetwork {
    type Network = TempoNetwork;
    type EvmFactory = TempoEvmFactory;
}

impl FoundryExecutionHooks for TempoEvmTypes {
    fn tx_call_depth_offset(tx: &TempoTxEnv) -> u16 {
        u16::from(tx.is_aa())
    }

    fn track_precompile_storage_accesses(
        evm: &Evm<'_, Self>,
        mut on_access: impl FnMut(PrecompileStorageAccess),
    ) {
        let Some(mut actions) = evm.ext().actions.take() else { return };
        for &action in &actions {
            let address = action.address();
            let access = match action {
                StorageAction::Sload(_, slot, _)
                | StorageAction::FeeTokenBalanceCheck(_, slot, ..)
                | StorageAction::FeeAmmLiquidityCheck(slot, ..) => {
                    PrecompileStorageAccess::Read { address, slot }
                }
                StorageAction::Sstore(_, slot, ..)
                | StorageAction::Sinc(_, slot, ..)
                | StorageAction::Sdec(_, slot, ..)
                | StorageAction::FeeAmmSwap(slot, ..) => {
                    PrecompileStorageAccess::Write { address, slot }
                }
                // Account configuration commitments and fee hook markers touch no storage slot.
                StorageAction::ConfigCommitment(..) | StorageAction::Marker(_) => continue,
            };
            on_access(access);
        }
        // Returning the buffer spares the next recording precompile a reallocation.
        actions.clear();
        evm.ext().actions.replace(actions);
    }
}

impl FoundryTxConversion<TempoNetwork> for TempoEvmTypes {
    fn evm_tx(
        envelope: TempoNetworkTxEnvelope,
        sender: Address,
        payload: TxPayload,
    ) -> eyre::Result<Recovered<TempoTxEnv>> {
        tempo_tx(envelope, sender, payload, None)
    }

    fn tx_from_request(
        request: TransactionRequestFor<TempoEvmNetwork>,
    ) -> eyre::Result<Recovered<TempoTxEnv>> {
        let sender =
            request.from().ok_or_else(|| eyre::eyre!("transaction request has no sender"))?;
        // The access key only prices simulations; the signed envelope carries its own key.
        let key_id = request.key_id;
        let unsigned =
            request.build_unsigned().map_err(|err| eyre::eyre!(err.error.to_string()))?;
        let envelope = TempoNetworkTxEnvelope::from(unsigned.into_signed(placeholder_signature()));
        tempo_tx(envelope, sender, TxPayload::Simulated, key_id)
    }

    fn envelope_from_any_rpc(tx: &AnyRpcTransaction) -> eyre::Result<TempoNetworkTxEnvelope> {
        match &*tx.inner.inner {
            AnyTxEnvelope::Ethereum(envelope) => TempoNetworkTxEnvelope::try_from(envelope.clone())
                .map_err(|_| super::unknown_transaction_type(tx, "TempoTxEnv")),
            AnyTxEnvelope::Unknown(unknown) if unknown.ty() == TEMPO_TX_TYPE_ID => {
                // Tempo AA transactions only deserialize through Tempo's own envelope.
                let rpc_tx = serde_json::from_value::<
                    alloy_rpc_types::Transaction<TempoNetworkTxEnvelope>,
                >(serde_json::to_value(tx)?)
                .map_err(|err| eyre::eyre!("cannot decode Tempo AA transaction: {err}"))?;
                Ok(rpc_tx.inner.into_inner())
            }
            AnyTxEnvelope::Unknown(_) => Err(super::unknown_transaction_type(tx, "TempoTxEnv")),
        }
    }
}

/// Converts a Tempo network envelope into Tempo's evm2 transaction.
fn tempo_tx(
    envelope: TempoNetworkTxEnvelope,
    sender: Address,
    payload: TxPayload,
    key_id: Option<Address>,
) -> eyre::Result<Recovered<TempoTxEnv>> {
    let mut tx = TempoTxEnv::from(Recovered::new_unchecked(envelope, sender));
    if payload.is_simulated() {
        let id = tx.unique_tx_identifier();
        tx = tx.with_simulation_overrides(id, None, key_id);
    }
    Ok(Recovered::new_unchecked(tx, sender))
}

impl FoundryEvmFactory for TempoEvmFactory {
    type Types = TempoEvmTypes;

    fn version(&self, spec: TempoHardfork, chain_id: u64) -> Version {
        let mut version = *tempo_execution_config(spec, chain_id).version();
        // Match Tempo's node: the execution config keeps Ethereum's cap, and Tempo raises it.
        version.tx_gas_limit_cap = spec.tx_gas_limit_cap().unwrap_or(u64::MAX);
        version
    }

    fn execution_config(
        &self,
        spec: TempoHardfork,
        version: Version,
    ) -> ExecutionConfig<TempoEvmTypes> {
        evm2::spec_to_generic!(SpecId::from(spec), |BASE_SPEC_ID| edgecov::select_config::<
            _,
            InstrumentedTempoConfig<BASE_SPEC_ID, false>,
            InstrumentedTempoConfig<BASE_SPEC_ID, true>,
        >()
        .with_version(version))
    }

    fn evm_ext(&self, _env: &EvmEnv<TempoEvmTypes>) -> TempoEvmExt {
        // Precompiles record into this shared recorder for `track_precompile_storage_accesses`.
        TempoEvmExt { actions: StorageActions::enabled(), ..Default::default() }
    }

    fn tx_registry(
        &self,
        spec: TempoHardfork,
    ) -> TxRegistry<TempoEvmTypes, TxResult<TempoEvmTypes>> {
        tempo_tx_registry(spec.into())
    }

    fn precompiles(
        &self,
        env: &EvmEnv<TempoEvmTypes>,
        ext: &TempoEvmExt,
    ) -> Box<dyn PrecompileProvider<TempoEvmTypes>> {
        Box::new(TempoPrecompiles::new(
            env.spec,
            ext.actions.clone(),
            ext.non_creditable_slots.clone(),
        ))
    }

    fn initialize_evm(&self, evm: &mut Evm<'_, TempoEvmTypes>, is_forked: bool) {
        if is_forked {
            // On Tempo networks these accounts hold only the sentinel code, with no balance or
            // nonce (Anvil's Tempo genesis sets nonce 1, which execution does not read), so they
            // are seeded without fetching each one from the fork; their storage still reads from
            // the fork. PathUSD is in every Tempo genesis, unlike later tokens.
            let sentinel = Bytecode::new_legacy(Bytes::from_static(SYSTEM_PRECOMPILE_STUB));
            let db = evm.overlay_db_mut();
            for address in TEMPO_PRECOMPILE_ADDRESSES.iter().chain([&PATH_USD_ADDRESS]) {
                // An account cached as absent is seeded too, so the precompile has code.
                if !matches!(db.cache.accounts.get(address), Some(Some(_))) {
                    db.insert_account_info(
                        address,
                        AccountInfo::default().with_code(sentinel.clone()),
                    );
                }
            }
            return;
        }
        let result = StorageCtx::enter_evm(evm, || {
            initialize_tempo_test_genesis_inner(TEST_CONTRACT_ADDRESS, CALLER)
        });
        result.expect("tempo genesis initialization failed");
        evm.state_mut().commit_transaction();
    }

    fn upgrade_fork(
        &self,
        db: &mut CacheDB<Box<dyn DynDatabase + '_>>,
        spec: TempoHardfork,
        fork_hardfork: Option<FoundryHardfork>,
    ) {
        // The node already installed the contracts of the fork's own hardfork, so only a later one
        // reads them from the fork.
        if matches!(fork_hardfork, Some(FoundryHardfork::Tempo(active)) if active >= spec) {
            return;
        }
        if let Err(err) = install_fork_zone_contracts(db, spec) {
            let _ = sh_warn!("could not install the zone contracts of {spec:?} on the fork: {err}");
        }
    }
}

/// Tempo's opcode table of `BASE_SPEC_ID` with the [`edgecov`] instrumentation.
struct InstrumentedTempoConfig<const BASE_SPEC_ID: u32, const CANCELLABLE: bool>;

impl<const BASE_SPEC_ID: u32, const CANCELLABLE: bool> EvmConfig<TempoEvmTypes>
    for InstrumentedTempoConfig<BASE_SPEC_ID, CANCELLABLE>
{
    const BASE_SPEC_ID: SpecId =
        SpecId::try_from_u32(BASE_SPEC_ID).expect("invalid Tempo base spec id");
    const OPCODE_CONFIG: &'static OpcodeConfig<TempoEvmTypes> =
        &edgecov::with_instrumentation(tempo_opcode_config::<BASE_SPEC_ID>(), CANCELLABLE);
}
