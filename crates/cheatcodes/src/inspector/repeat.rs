//! Whether a call that ran before would run the same way again.

use super::{Cheatcodes, GasMetering};
use crate::{
    Vm::VmCalls,
    spec::{Cheatcode, Group, Mutability},
};
use foundry_evm_core::evm::FoundryEvmNetwork;

/// Returns whether `cheatcode`, called as `call`, depends only on its arguments, the block and the
/// accounts and storage the EVM loads for it, and has no effect that outlives the call.
pub(super) const fn is_repeatable(call: &VmCalls, cheatcode: &Cheatcode<'_>) -> bool {
    // Assertions and string helpers. Pure cheatcodes of other groups can read files, such as
    // `deriveKey` and `eip712HashType`.
    matches!(cheatcode.func.mutability, Mutability::Pure)
        && matches!(cheatcode.group, Group::Testing | Group::String)
        || matches!(
            call,
            VmCalls::getBlockNumber(_) | VmCalls::getBlockTimestamp(_) | VmCalls::load(_)
        )
}

impl<FEN: FoundryEvmNetwork> Cheatcodes<FEN> {
    /// Returns whether earlier cheatcodes leave the next call alone, apart from setting its
    /// [`Self::block`].
    ///
    /// While this returns `true`, a call that is not [`Self::unrepeatable`] depends on nothing but
    /// its environment, that block and the accounts and storage it loads.
    pub fn is_inert(&self) -> bool {
        // Destructured so that a new field has to be sorted into one of the groups below.
        let Self {
            core,
            // Sets the block of the next call.
            block: _,
            // Change how the next call executes.
            gas_price,
            active_delegations,
            active_blob_sidecar,
            next_call_gas_prices,
            origin_override,
            pranks,
            expected_revert,
            assume_no_revert,
            expected_emits,
            expected_creates,
            allowed_mem_writes,
            broadcast,
            gas_metering,
            storage_hooks_registered,
            execution_evm_version,
            env_overrides,
            block_hashes_set,
            // Only record what executed, or are read only by cheatcodes that are not repeatable.
            fork_block_number_override: _,
            fee_token: _,
            state_epoch: _,
            fork_epoch: _,
            fork_revert_diagnostic: _,
            accesses: _,
            recording_accesses: _,
            recorded_account_diffs_stack: _,
            pending_account_diffs: _,
            recorded_account_diffs_prefix: _,
            created_accounts: _,
            created_account_bindings: _,
            created_account_changes: _,
            created_accounts_frames: _,
            created_accounts_snapshots: _,
            record_debug_steps_info: _,
            broadcastable_transactions: _,
            skip_payloads: _,
            failed_assertion: _,
            native_value_revert: _,
            unexpected_native_value: _,
            failure_trace: _,
            failure_provenance: _,
            had_host_effects: _,
            unrepeatable: _,
            gas_snapshots: _,
            pc: _,
            breakpoints: _,
            chain_labels: _,
            rpc_failures: _,
            ignored_traces: _,
            deprecated: _,
            signatures_identifier: _,
            fork_block_number_override_snapshots: _,
            // Fixed for all calls of an executor.
            extra_cheatcode_addresses: _,
            skip_host_effects: _,
            script_address: _,
            // Track a running transaction, so they are reset before or by the next one.
            pending_origin_override: _,
            pending_gas_price: _,
            pending_emit_failure: _,
            snapshot_restores: _,
            root_call_target: _,
            root_depth: _,
            tx_warm_addresses: _,
            persistent_writes: _,
            frame_rollback: _,
            persistent_write_snapshots: _,
            storage_load_hooks: _,
            storage_store_hooks: _,
            mapping_storage_store_hooks: _,
            storage_hook_mapping_slots: _,
            pending_mapping_hash: _,
            pending_storage_hook: _,
            active_storage_hook: _,
            fixed_gas_limit: _,
            in_isolation_context: _,
            isolation_env: _,
            isolation_loaded: _,
            isolation_loaded_in_place: _,
            in_replay: _,
            deploy_code_depth: _,
            deploy_code_create_state_gas: _,
            deploy_code_output: _,
            halted_frame_gas: _,
            applied_access_list: _,
            unrun_create_depth: _,
            env_handoff_creator: _,
            pending_create2_redirects: _,
            create2_deployer_call: _,
        } = self;
        core.is_inert()
            && gas_price.is_none()
            && active_delegations.is_empty()
            && active_blob_sidecar.is_none()
            && next_call_gas_prices.pending.is_empty()
            && origin_override.is_none()
            && pranks.is_empty()
            && expected_revert.is_none()
            && assume_no_revert.is_none()
            && expected_emits.is_empty()
            && expected_creates.is_empty()
            && allowed_mem_writes.is_empty()
            && broadcast.is_none()
            && gas_metering.is_inert()
            && !storage_hooks_registered
            && execution_evm_version.is_none()
            && !env_overrides.is_any_set()
            && !block_hashes_set
    }
}

impl GasMetering {
    /// See [`Cheatcodes::is_inert`].
    const fn is_inert(&self) -> bool {
        let Self {
            paused,
            reset,
            // Only used while paused.
            paused_frames: _,
            // Record gas for snapshots and the `last*Gas` cheatcodes.
            active_gas_snapshot: _,
            last_call_gas: _,
            last_call_snapshot_gas_used: _,
            last_frame_gas: _,
            last_frame_snapshot_gas_used: _,
            isolated_snapshot_gas_used: _,
            pending_isolated_region_gas: _,
            recording: _,
            last_gas_used: _,
            gas_records: _,
        } = self;
        !*paused && !*reset
    }
}
