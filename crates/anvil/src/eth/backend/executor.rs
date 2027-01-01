//! Block execution on evm2.
//!
//! [`AnvilBlockExecutor`] executes a block's transactions on one evm2 EVM: every transaction is
//! committed to the EVM's accepted overlay and recorded in a [`BlockStateAccumulator`], which the
//! caller applies to Anvil's database once the block is complete.

use crate::{
    eth::{
        backend::{
            cheats::CheatsManager,
            db::BlockChanges,
            evm::{
                AnvilEvmNetwork, ExecResult, TxContext, TxPayload, TypesFor, evm_tx, exec_result,
            },
        },
        error::{BlockchainError, InvalidTransactionError},
        pool::transactions::{PoolTransaction, TxMarker},
    },
    mem::inspector::{AnvilInspector, InspectorTxConfig},
};
use alloy_consensus::{
    Eip658Value, Receipt, Transaction, TransactionEnvelope, conditional::BlockConditionalAttributes,
};
use alloy_eips::{
    eip2935::HISTORY_SERVE_WINDOW,
    eip4895::Withdrawal,
    eip6110::DEPOSIT_REQUEST_TYPE,
    eip7002::WITHDRAWAL_REQUEST_TYPE,
    eip7251::CONSOLIDATION_REQUEST_TYPE,
    eip7685::Requests,
    eip7928::BlockAccessList,
    eip8282::{BUILDER_DEPOSIT_REQUEST_TYPE, BUILDER_EXIT_REQUEST_TYPE},
};
use alloy_hardforks::EthereumHardfork;
use alloy_primitives::{
    Address, B256, Bytes, Log, U256,
    map::{AddressMap, HashSet},
};
use alloy_rpc_types::erc4337::{AccountStorage, TransactionConditional};
use alloy_sol_types::{SolEvent, sol};
use anvil_core::eth::{
    transaction::{MaybeImpersonatedTransaction, TransactionInfo},
    validity::ValidityPredicate,
};
use evm2::{
    AccountInfo, Evm,
    evm::{
        AccountChangeRef, BEACON_ROOTS_ADDRESS, BUILDER_DEPOSIT_REQUEST_ADDRESS,
        BUILDER_EXIT_REQUEST_ADDRESS, BlockAccessIndex, BlockStateAccumulator,
        CONSOLIDATION_REQUEST_ADDRESS, HISTORY_STORAGE_ADDRESS, StateChangeSink, SystemTx,
        TxResult, WITHDRAWAL_REQUEST_ADDRESS,
    },
    interpreter::InstrStop,
};
use foundry_evm_hardforks::FoundryHardfork;
use foundry_primitives::{FoundryReceiptEnvelope, FoundryTxEnvelope, FoundryTxType};
use std::{fmt, mem, sync::Arc};
use tempo_precompiles::{NONCE_PRECOMPILE_ADDRESS, nonce::NonceManager};

#[cfg(any(feature = "base", feature = "optimism"))]
pub(crate) mod optimism;

sol! {
    event DepositEvent(
        bytes pubkey,
        bytes withdrawal_credentials,
        bytes amount,
        bytes signature,
        bytes index
    );
}

/// Determines whether an executor produces a complete block or a historical transaction prefix.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum BlockExecutionKind {
    /// Apply all pre- and post-block transitions.
    #[default]
    Complete,
    /// Apply block-start transitions, but do not drain post-block request queues.
    TransactionPrefix,
}

/// Ethereum consensus transition configuration for an Anvil block executor, also used for Tempo.
#[derive(Clone, Copy, Debug)]
pub(crate) struct EthereumBlockTransitions {
    pub(crate) hardfork: EthereumHardfork,
    pub(crate) deposit_contract_address: Address,
    pub(crate) parent_beacon_block_root: Option<B256>,
    /// Whether the EIP-2935 history call is the only system call, as on Tempo from T13
    /// (TIP-1119). Such blocks collect no execution requests.
    pub(crate) history_only: bool,
    /// Whether genesis predeploys only the EIP-2935 history contract, as Tempo's chainspecs do.
    pub(crate) history_predeploy_only: bool,
    /// Whether Cancun and later blocks call the EIP-4788 beacon roots contract. Chains without a
    /// beacon chain, such as Scroll, never do.
    pub(crate) eip4788: bool,
    pub(crate) execution_kind: BlockExecutionKind,
}

/// Length of the EIP-4788 beacon roots ring buffer.
///
/// See <https://eips.ethereum.org/EIPS/eip-4788>.
const BEACON_ROOTS_HISTORY_BUFFER_LENGTH: u64 = 8191;

/// Blocks and seconds per lookahead window of [`system_call_prefetch_keys`].
const SYSTEM_CALL_PREFETCH_WINDOW: u64 = 16;

/// Returns the accounts and storage slots the system calls of a block at `number` and `timestamp`
/// read, so that a fork can fetch them at once instead of one round trip per read.
///
/// The EIP-2935 call stores the parent hash in slot `(number - 1) % 8191`, the EIP-4788 call
/// stores the timestamp and the root in slots `timestamp % 8191` and `timestamp % 8191 + 8191`,
/// and the EIP-7002/7251 calls read their excess, count, queue head and queue tail (slots 0 to 3)
/// after the transactions.
///
/// The third value holds the ring buffer slots of later blocks, nearest first, up to the end of
/// the [`SYSTEM_CALL_PREFETCH_WINDOW`] after the block's.
#[allow(clippy::type_complexity)]
pub(crate) fn system_call_prefetch_keys(
    transitions: &EthereumBlockTransitions,
    number: u64,
    timestamp: u64,
) -> (Vec<Address>, Vec<(Address, U256)>, Vec<(Address, U256)>) {
    let mut accounts = Vec::new();
    let mut slots = Vec::new();
    let mut ahead = Vec::new();
    if number == 0 {
        return (accounts, slots, ahead);
    }
    let later = |value: u64| {
        let start = value - value % SYSTEM_CALL_PREFETCH_WINDOW;
        value.saturating_add(1)..start.saturating_add(2 * SYSTEM_CALL_PREFETCH_WINDOW)
    };
    let mut history = Vec::new();
    let mut beacon = Vec::new();
    let history_slot = |number: u64| {
        (HISTORY_STORAGE_ADDRESS, U256::from((number - 1) % HISTORY_SERVE_WINDOW as u64))
    };
    let beacon_slots = |timestamp: u64| {
        let slot = timestamp % BEACON_ROOTS_HISTORY_BUFFER_LENGTH;
        [
            (BEACON_ROOTS_ADDRESS, U256::from(slot)),
            (BEACON_ROOTS_ADDRESS, U256::from(slot + BEACON_ROOTS_HISTORY_BUFFER_LENGTH)),
        ]
    };
    if transitions.hardfork >= EthereumHardfork::Prague {
        accounts.push(HISTORY_STORAGE_ADDRESS);
        slots.push(history_slot(number));
        history.extend(later(number).map(history_slot));
    }
    if transitions.hardfork >= EthereumHardfork::Cancun
        && transitions.eip4788
        && transitions.parent_beacon_block_root.is_some()
    {
        accounts.push(BEACON_ROOTS_ADDRESS);
        slots.extend(beacon_slots(timestamp));
        beacon.extend(later(timestamp).map(beacon_slots));
    }
    for distance in 0..history.len().max(beacon.len()) {
        ahead.extend(history.get(distance));
        ahead.extend(beacon.get(distance).into_iter().flatten());
    }
    if transitions.hardfork >= EthereumHardfork::Prague
        && !transitions.history_only
        && transitions.execution_kind == BlockExecutionKind::Complete
    {
        for address in [WITHDRAWAL_REQUEST_ADDRESS, CONSOLIDATION_REQUEST_ADDRESS] {
            accounts.push(address);
            slots.extend((0..4u64).map(|slot| (address, U256::from(slot))));
        }
    }
    (accounts, slots, ahead)
}

/// Outputs of a complete block execution.
#[derive(Debug, Default)]
pub struct BlockExecutionResult {
    /// Receipts of the executed transactions.
    pub receipts: Vec<FoundryReceiptEnvelope>,
    /// EIP-7685 requests.
    pub requests: Requests,
    /// Gas used by the block's transactions.
    pub gas_used: u64,
    /// Blob gas used by the block's transactions.
    pub blob_gas_used: u64,
}

/// Builds the receipt of a transaction type that does not require network-specific metadata.
///
/// `eip8130_committed_phases` is the committed phase count of a Base EIP-8130 transaction, and is
/// ignored for other transaction types.
pub(crate) fn build_receipt(
    tx_type: FoundryTxType,
    success: bool,
    logs: Vec<Log>,
    cumulative_gas_used: u64,
    eip8130_committed_phases: Option<u64>,
) -> FoundryReceiptEnvelope {
    #[cfg(not(feature = "base"))]
    let _ = eip8130_committed_phases;
    let receipt =
        Receipt { status: Eip658Value::Eip658(success), cumulative_gas_used, logs }.with_bloom();
    match tx_type {
        FoundryTxType::Legacy => FoundryReceiptEnvelope::Legacy(receipt),
        FoundryTxType::Eip2930 => FoundryReceiptEnvelope::Eip2930(receipt),
        FoundryTxType::Eip1559 => FoundryReceiptEnvelope::Eip1559(receipt),
        FoundryTxType::Eip4844 => FoundryReceiptEnvelope::Eip4844(receipt),
        FoundryTxType::Eip7702 => FoundryReceiptEnvelope::Eip7702(receipt),
        #[cfg(any(feature = "base", feature = "optimism"))]
        FoundryTxType::Deposit => {
            panic!("deposit receipts require fork-specific metadata")
        }
        #[cfg(feature = "optimism")]
        FoundryTxType::PostExec => FoundryReceiptEnvelope::PostExec(receipt),
        #[cfg(feature = "base")]
        FoundryTxType::Eip8130 => {
            FoundryReceiptEnvelope::Eip8130(alloy_consensus::ReceiptWithBloom {
                receipt: base_common_consensus::TxBaseReceipt::new(
                    receipt.receipt,
                    eip8130_committed_phases.unwrap_or_default(),
                ),
                logs_bloom: receipt.logs_bloom,
            })
        }
        FoundryTxType::Tempo => FoundryReceiptEnvelope::Tempo(receipt),
        FoundryTxType::Celo => FoundryReceiptEnvelope::Unknown(alloy_network::AnyReceiptEnvelope {
            inner: receipt,
            r#type: foundry_primitives::CIP64_TX_TYPE,
        }),
    }
}

/// Result of executing pool transactions against a block executor.
pub struct ExecutedPoolTransactions<T> {
    /// Successfully included transactions.
    pub included: Vec<Arc<PoolTransaction<T>>>,
    /// Transactions whose nonce was already consumed by the current state.
    pub stale: Vec<Arc<PoolTransaction<T>>>,
    /// Transactions that failed validation.
    pub invalid: Vec<Arc<PoolTransaction<T>>>,
    /// Transactions skipped because they're not yet valid (e.g., valid_after in the future), or
    /// because a fork read failed in transport. These remain in the pool and should be retried
    /// later.
    pub not_yet_valid: Vec<Arc<PoolTransaction<T>>>,
    /// Per-transaction execution info.
    pub tx_info: Vec<TransactionInfo>,
    /// The raw pending transactions that were included (in order).
    pub txs: Vec<MaybeImpersonatedTransaction<T>>,
    /// The first fork transport error that put a transaction in `not_yet_valid`.
    pub fork_error: Option<BlockchainError>,
}

/// Gas-related configuration for pool transaction execution.
pub struct PoolTxGasConfig {
    pub disable_block_gas_limit: bool,
    /// Resolved transaction gas cap, or `None` when the caller disables this check.
    pub enforced_tx_gas_limit_cap: Option<u64>,
    pub max_blob_gas_per_block: u64,
    pub is_cancun: bool,
}

/// Executes the transactions of one block on an evm2 EVM.
pub struct AnvilBlockExecutor<'a, N: AnvilEvmNetwork> {
    /// The EVM executing the block.
    pub(crate) evm: Evm<'a, TypesFor<N>>,
    /// State changes of the block.
    pub(crate) state: BlockStateAccumulator,
    /// Inspector lent to the EVM for each transaction.
    pub(crate) inspector: AnvilInspector,
    /// Parent block hash — needed for the EIP-2935 system call.
    parent_hash: B256,
    /// Canonical Ethereum consensus transitions, disabled for other networks.
    ethereum_transitions: Option<EthereumBlockTransitions>,
    /// Receipts of executed transactions.
    pub(crate) receipts: Vec<FoundryReceiptEnvelope>,
    /// Gas charged to the transactions in this block, as their receipts report it.
    pub(crate) gas_used: u64,
    /// Whether the block budgets regular and state gas separately (EIP-8037).
    separate_block_gas: bool,
    /// Regular gas used by the block, budgeted separately from state gas under EIP-8037.
    block_regular_gas_used: u64,
    /// State gas used by the block (EIP-8037).
    block_state_gas_used: u64,
    /// Blob gas used by the block.
    pub(crate) blob_gas_used: u64,
    /// Whether blob gas is accounted (Cancun and later).
    is_cancun: bool,
    /// Maximum blob gas available to transactions in this block.
    max_blob_gas_per_block: u64,
    /// Whether OP Jovian repurposes `blobGasUsed` for the DA footprint.
    #[cfg(feature = "optimism")]
    optimism_jovian: bool,
    /// The OP-stack hardfork that gates deposit receipt metadata.
    #[cfg(any(feature = "base", feature = "optimism"))]
    pub(crate) deposit_hardfork: Option<FoundryHardfork>,
    /// Whether an EIP-7928 block access list is built.
    bal: bool,
    /// EIP-4895 withdrawals credited in [`Self::finish`]. Empty for mined blocks.
    pub(crate) withdrawals: Vec<Withdrawal>,
    /// Cheat state applied to EIP-7702 authorizations.
    cheats: Option<CheatsManager>,
}

impl<N: AnvilEvmNetwork> fmt::Debug for AnvilBlockExecutor<'_, N> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AnvilBlockExecutor")
            .field("parent_hash", &self.parent_hash)
            .field("ethereum_transitions", &self.ethereum_transitions)
            .field("gas_used", &self.gas_used)
            .field("blob_gas_used", &self.blob_gas_used)
            .field("receipts", &self.receipts.len())
            .finish_non_exhaustive()
    }
}

impl<'a, N: AnvilEvmNetwork> AnvilBlockExecutor<'a, N> {
    /// Creates an executor over `evm`, inspecting with `inspector`.
    pub(crate) fn new(
        evm: Evm<'a, TypesFor<N>>,
        inspector: AnvilInspector,
        parent_hash: B256,
        is_cancun: bool,
        ethereum_transitions: Option<EthereumBlockTransitions>,
    ) -> Self {
        Self {
            evm,
            state: BlockStateAccumulator::new(),
            inspector,
            parent_hash,
            ethereum_transitions,
            receipts: Vec::new(),
            gas_used: 0,
            // Tempo also charges EIP-8037 state gas but budgets its blocks by regular gas, so this
            // follows the Ethereum hardfork instead of the EVM feature.
            separate_block_gas: ethereum_transitions
                .is_some_and(|transitions| transitions.hardfork >= EthereumHardfork::Amsterdam),
            block_regular_gas_used: 0,
            block_state_gas_used: 0,
            blob_gas_used: 0,
            is_cancun,
            max_blob_gas_per_block: u64::MAX,
            #[cfg(feature = "optimism")]
            optimism_jovian: false,
            #[cfg(any(feature = "base", feature = "optimism"))]
            deposit_hardfork: None,
            bal: false,
            withdrawals: Vec::new(),
            cheats: None,
        }
    }

    /// Applies the active block blob gas limit.
    pub(crate) const fn with_max_blob_gas_per_block(mut self, limit: u64) -> Self {
        self.max_blob_gas_per_block = limit;
        self
    }

    /// Applies ecrecover cheat overrides to EIP-7702 authorizations.
    pub(crate) fn with_cheats(mut self, cheats: CheatsManager) -> Self {
        self.cheats = Some(cheats);
        self
    }

    /// Builds an EIP-7928 block access list while executing.
    pub(crate) fn with_block_access_list(mut self) -> Self {
        self.bal = true;
        self.evm.state_mut().enable_bal_builder();
        self.evm.state_mut().set_bal_index(BlockAccessIndex::new(0));
        self
    }

    /// Configures OP-specific block accounting.
    #[cfg(any(feature = "base", feature = "optimism"))]
    pub(crate) fn with_deposit_hardfork(mut self, hardfork: FoundryHardfork) -> Self {
        #[cfg(feature = "optimism")]
        {
            self.optimism_jovian = matches!(hardfork, FoundryHardfork::Optimism(_))
                && foundry_evm_hardforks::OpHardfork::from(hardfork)
                    >= foundry_evm_hardforks::OpHardfork::Jovian;
        }
        self.deposit_hardfork = Some(hardfork);
        self
    }

    /// Returns the account at `address` as seen by the next transaction.
    pub(crate) fn account(&mut self, address: Address) -> Result<AccountInfo, BlockchainError> {
        Ok(self.evm.read_account_info(&address)?.unwrap_or_default())
    }

    /// Returns the storage slot as seen by the next transaction.
    pub(crate) fn storage(
        &mut self,
        address: Address,
        slot: U256,
    ) -> Result<U256, BlockchainError> {
        Ok(self.evm.state_mut().storage_slot_untracked(&address, &slot)?)
    }

    /// Returns whether all `predicates` hold for the next transaction of this block.
    fn validity_holds(
        &mut self,
        predicates: &[ValidityPredicate],
    ) -> Result<bool, BlockchainError> {
        for predicate in predicates {
            let holds = match *predicate {
                ValidityPredicate::Balance { address, op, value } => {
                    op.matches(self.account(address)?.balance, value)
                }
                ValidityPredicate::Nonce { address, op, value } => {
                    op.matches(U256::from(self.account(address)?.nonce), value)
                }
                ValidityPredicate::Storage { address, slot, mask, op, value } => {
                    op.matches(self.storage(address, slot)? & mask, value)
                }
                ValidityPredicate::BlockNumber { op, value } => {
                    op.matches(self.evm.block().number, value)
                }
            };
            if !holds {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// Returns the attributes of this block that a transaction condition is checked against.
    fn conditional_attributes(&self) -> BlockConditionalAttributes {
        let block = self.evm.block();
        BlockConditionalAttributes::new(
            block.number.saturating_to(),
            block.timestamp.saturating_to(),
        )
    }

    /// Returns whether the `knownAccounts` of `conditional` match the state the next transaction
    /// of this block runs on.
    fn known_accounts_match(
        &mut self,
        conditional: &TransactionConditional,
    ) -> Result<bool, BlockchainError> {
        for (&address, storage) in &conditional.known_accounts {
            // Submission rejects storage-root conditions, so only slots reach the pool.
            let AccountStorage::Slots(slots) = storage else { return Ok(false) };
            for (&slot, &value) in slots {
                if B256::from(self.storage(address, slot)?) != value {
                    return Ok(false);
                }
            }
        }
        Ok(true)
    }

    /// Returns the ecrecover cheat overrides that the block executes with.
    #[cfg_attr(not(feature = "monad"), allow(dead_code))]
    pub(crate) const fn cheats(&self) -> Option<&CheatsManager> {
        self.cheats.as_ref()
    }

    /// Executes and commits a system call without checking its outcome.
    ///
    /// A failed call commits no state, as evm2 rolls it back.
    fn unchecked_system_call(
        &mut self,
        address: Address,
        data: Bytes,
    ) -> Result<TxResult<TypesFor<N>>, BlockchainError> {
        let Ok(result) = self
            .evm
            .system_call(SystemTx::new(address, data))?
            .commit_with(&mut BlockChanges::new(&mut self.state));
        Ok(result)
    }

    /// Executes and commits a system call to the `name` contract, failing if it does not succeed.
    fn system_call(
        &mut self,
        name: &'static str,
        address: Address,
        data: Bytes,
    ) -> Result<Bytes, BlockchainError> {
        let result = self.unchecked_system_call(address, data)?;
        if result.stop.is_revert() {
            return Err(BlockchainError::Message(format!(
                "failed to apply {name} contract call: execution reverted: {}",
                result.output
            )));
        }
        if !result.status {
            return Err(BlockchainError::Message(format!(
                "failed to apply {name} contract call: execution halted: {}",
                halt_reason_debug(result.stop)
            )));
        }
        Ok(result.output)
    }

    /// Applies canonical Ethereum block-start transitions in consensus order.
    ///
    /// A failing block-start system call does not invalidate the block (EIP-2935, EIP-4788).
    pub(crate) fn apply_pre_execution_changes(&mut self) -> Result<(), BlockchainError> {
        let Some(transitions) = self.ethereum_transitions else { return Ok(()) };
        if transitions.hardfork >= EthereumHardfork::Prague {
            let _ =
                self.unchecked_system_call(HISTORY_STORAGE_ADDRESS, Bytes::from(self.parent_hash))?;
        }
        if transitions.eip4788 && transitions.hardfork >= EthereumHardfork::Cancun {
            let root = transitions.parent_beacon_block_root.ok_or_else(|| {
                BlockchainError::Message("missing parent beacon block root".to_string())
            })?;
            let _ = self.unchecked_system_call(BEACON_ROOTS_ADDRESS, Bytes::from(root))?;
        }
        Ok(())
    }

    /// Executes and commits one transaction, returning its network-neutral result.
    ///
    /// The logs and EIP-8130 phase statuses of the result are moved into the receipt.
    pub(crate) fn execute_transaction(
        &mut self,
        tx: &FoundryTxEnvelope,
        sender: Address,
        impersonated: bool,
        context: &TxContext,
        inspector_config: &InspectorTxConfig,
    ) -> Result<ExecResult, BlockchainError> {
        if let Some(block_available_gas) = self.unavailable_block_gas(tx.gas_limit()) {
            return Err(InvalidTransactionError::GasTooHigh(crate::eth::error::ErrDetail {
                detail: format!(
                    "transaction gas limit {} exceeds available block gas {block_available_gas}",
                    tx.gas_limit()
                ),
            })
            .into());
        }

        // The deposit nonce reported in the receipt is the sender nonce before the deposit ran.
        #[cfg(any(feature = "base", feature = "optimism"))]
        let depositor_nonce =
            if tx.is_deposit() { Some(self.account(sender)?.nonce) } else { None };
        #[cfg(not(any(feature = "base", feature = "optimism")))]
        let depositor_nonce = None::<u64>;

        #[cfg(feature = "optimism")]
        let blob_gas_used = optimism::blob_gas_used(&mut self.evm, tx, self.optimism_jovian)?;
        #[cfg(not(feature = "optimism"))]
        let blob_gas_used = tx.blob_gas_used().unwrap_or_default();
        #[cfg(feature = "optimism")]
        let blob_gas_limit = block_blob_gas_limit(
            self.optimism_jovian,
            self.evm.block().gas_limit.saturating_to(),
            self.max_blob_gas_per_block,
        );
        #[cfg(not(feature = "optimism"))]
        let blob_gas_limit = self.max_blob_gas_per_block;
        if self.blob_gas_used.saturating_add(blob_gas_used) > blob_gas_limit {
            return Err(BlockchainError::Message("block blob gas limit exceeded".to_string()));
        }

        // Drop the ecrecover overrides that a failed transaction used before this one.
        if let Some(cheats) = &self.cheats {
            cheats.take_used_recover_overrides();
        }
        let payload = if impersonated { TxPayload::Impersonated } else { TxPayload::Signed };
        let evm_tx = evm_tx::<N>(tx, sender, payload, self.cheats.as_ref())?;
        N::set_tx_context(&mut self.evm, &evm_tx, context);
        if self.bal {
            // EIP-7928 block access index 0 holds the pre-block system writes, transaction `i` is
            // index `i + 1` and the post-block system writes follow the last transaction.
            self.evm
                .state_mut()
                .set_bal_index(BlockAccessIndex::new(self.receipts.len() as u64 + 1));
        }
        let mut result = match self.evm.transact_with_inspector(&evm_tx, &mut self.inspector) {
            Ok(executed) => {
                let Ok(result) = executed.commit_with(&mut BlockChanges::new(&mut self.state));
                exec_result::<N>(result)
            }
            Err(err) => {
                self.inspector.discard_transaction();
                return Err(err.into());
            }
        };
        // Replays of the mined transaction apply the same overrides and console logs.
        if let Some(cheats) = &self.cheats {
            result.ext.recover_overrides = cheats.take_used_recover_overrides();
        }
        result.ext.console_log = self.inspector.log_collector.is_some();

        let gas_used = result.ext.charged_gas;
        self.gas_used += gas_used;
        self.block_regular_gas_used += result.execution_gas_spent();
        self.block_state_gas_used += result.state_gas_spent();
        if self.is_cancun {
            self.blob_gas_used = self.blob_gas_used.saturating_add(blob_gas_used);
        }

        let receipt = match depositor_nonce {
            #[cfg(any(feature = "base", feature = "optimism"))]
            Some(depositor_nonce) => optimism::build_deposit_receipt(
                result.status,
                mem::take(&mut result.logs),
                self.deposit_hardfork,
                depositor_nonce,
                self.gas_used,
            ),
            _ => build_receipt(
                tx.tx_type(),
                result.status,
                mem::take(&mut result.logs),
                self.gas_used,
                result.ext.eip8130_committed_phases.take(),
            ),
        };
        self.receipts.push(receipt);

        self.inspector.finish_transaction(inspector_config);
        Ok(result)
    }

    /// Credits withdrawals at the post-block access index, before system calls.
    ///
    /// Mirrors evm2's private `apply_balance_increments`.
    fn credit_withdrawals(&mut self) -> Result<(), BlockchainError> {
        let Some(transitions) = self.ethereum_transitions else { return Ok(()) };
        if transitions.hardfork < EthereumHardfork::Shanghai || self.withdrawals.is_empty() {
            return Ok(());
        }
        let mut increments: AddressMap<U256> = AddressMap::default();
        for withdrawal in &self.withdrawals {
            let balance = increments.entry(withdrawal.address).or_default();
            *balance = balance.saturating_add(withdrawal.amount_wei());
        }

        let mut changes = Vec::with_capacity(increments.len());
        for (address, increment) in increments {
            let original = self.evm.read_account_info(&address)?;
            // A zero credit only touches the account, which EIP-161 removes when empty.
            let current =
                if increment.is_zero() && original.as_ref().is_none_or(AccountInfo::is_empty) {
                    None
                } else {
                    let mut info = original.clone().unwrap_or_else(AccountInfo::empty);
                    info.balance = info.balance.saturating_add(increment);
                    Some(info)
                };
            if original == current {
                // Zero-value withdrawals still count as account accesses in the BAL.
                let _ = self.evm.overlay_db_mut().account_read(address, original.as_ref());
                continue;
            }
            changes.push((address, original, current));
        }

        let mut recorded = BlockChanges::new(&mut self.state);
        for (address, original, current) in &changes {
            let change = AccountChangeRef {
                address: *address,
                original: original.as_ref(),
                current: current.as_ref(),
                created: false,
                selfdestructed: false,
            };
            let _ = self.evm.overlay_db_mut().account(change);
            let _ = recorded.account(change);
        }
        Ok(())
    }

    /// Applies post-block transitions and returns the block's outputs, state changes and access
    /// list.
    pub(crate) fn finish(
        mut self,
    ) -> Result<
        (BlockExecutionResult, BlockStateAccumulator, Option<BlockAccessList>),
        BlockchainError,
    > {
        if self.bal {
            self.evm
                .state_mut()
                .set_bal_index(BlockAccessIndex::new(self.receipts.len() as u64 + 1));
        }
        // Withdrawals run first at the system calls' index, as in geth's PostExecution.
        self.credit_withdrawals()?;
        let requests = match self.ethereum_transitions {
            Some(transitions)
                if transitions.execution_kind == BlockExecutionKind::Complete
                    && transitions.hardfork >= EthereumHardfork::Prague
                    && !transitions.history_only =>
            {
                let mut requests = Requests::default();
                append_deposit_requests(
                    transitions.deposit_contract_address,
                    &self.receipts,
                    &mut requests,
                )?;
                let request_contracts = [
                    ("withdrawal requests", WITHDRAWAL_REQUEST_ADDRESS, WITHDRAWAL_REQUEST_TYPE),
                    (
                        "consolidation requests",
                        CONSOLIDATION_REQUEST_ADDRESS,
                        CONSOLIDATION_REQUEST_TYPE,
                    ),
                ];
                let builder_request_contracts = [
                    (
                        "builder deposit requests",
                        BUILDER_DEPOSIT_REQUEST_ADDRESS,
                        BUILDER_DEPOSIT_REQUEST_TYPE,
                    ),
                    (
                        "builder exit requests",
                        BUILDER_EXIT_REQUEST_ADDRESS,
                        BUILDER_EXIT_REQUEST_TYPE,
                    ),
                ];
                let amsterdam = transitions.hardfork >= EthereumHardfork::Amsterdam;
                for (name, address, request_type) in request_contracts
                    .into_iter()
                    .chain(builder_request_contracts.into_iter().filter(|_| amsterdam))
                {
                    let request = self.system_call(name, address, Bytes::new())?;
                    if !request.is_empty() {
                        requests.push_request_with_type(request_type, request);
                    }
                }
                requests
            }
            _ => Requests::default(),
        };
        let bal =
            if self.bal { self.evm.overlay_db_mut().bal_context.take_alloy_bal() } else { None };
        Ok((
            BlockExecutionResult {
                receipts: self.receipts,
                requests,
                // EIP-8037 headers report the larger of regular and state gas, while receipts keep
                // the gas charged to each transaction.
                gas_used: if self.separate_block_gas {
                    self.block_regular_gas_used.max(self.block_state_gas_used)
                } else {
                    self.gas_used
                },
                blob_gas_used: self.blob_gas_used,
            },
            self.state,
            bal,
        ))
    }

    /// Executes pool transactions, handling validation, execution, commit and result collection.
    ///
    /// This is the shared core of mining and pending-block construction. `context` returns the
    /// network context of a candidate, and `rollback_context` undoes it when the candidate is not
    /// included.
    #[allow(clippy::too_many_arguments, clippy::type_complexity)]
    pub(crate) fn execute_pool_transactions(
        &mut self,
        pool_transactions: &[Arc<PoolTransaction<FoundryTxEnvelope>>],
        gas_config: &PoolTxGasConfig,
        inspector_config: &InspectorTxConfig,
        validator: &dyn Fn(
            &PoolTransaction<FoundryTxEnvelope>,
            &AccountInfo,
        ) -> Result<(), InvalidTransactionError>,
        context: &mut dyn FnMut(&PoolTransaction<FoundryTxEnvelope>) -> TxContext,
        rollback_context: &mut dyn FnMut(),
    ) -> ExecutedPoolTransactions<FoundryTxEnvelope> {
        let timestamp = self.evm.block().timestamp;

        let mut included = Vec::new();
        let mut stale = Vec::new();
        let mut invalid = Vec::new();
        let mut not_yet_valid = Vec::new();
        let mut tx_info = Vec::<TransactionInfo>::new();
        let mut transactions = Vec::new();
        let mut blob_gas_used = 0u64;
        let mut unavailable_markers = HashSet::<TxMarker>::default();
        let mut fork_error = None;
        // Senders of transactions deferred by a fork error.
        let mut deferred_senders = HashSet::<Address>::default();

        for pool_tx in pool_transactions {
            let pending = &pool_tx.pending_transaction;
            let sender = *pending.sender();
            if pool_tx.requires.iter().any(|marker| unavailable_markers.contains(marker)) {
                trace!(target: "backend", "[{:?}] dependency was not included, skipping transaction", pool_tx.hash());
                unavailable_markers.extend(pool_tx.provides.iter().cloned());
                continue;
            }

            let transaction = pending.transaction.as_ref();
            let state = self.account(sender).and_then(|account| {
                let state_nonce = match transaction {
                    FoundryTxEnvelope::Tempo(tx) if tx.tx().nonce_key == U256::MAX => None,
                    FoundryTxEnvelope::Tempo(tx) if !tx.tx().nonce_key.is_zero() => {
                        let slot = NonceManager::new().nonces[sender][tx.tx().nonce_key].slot();
                        Some(self.storage(NONCE_PRECOMPILE_ADDRESS, slot)?.saturating_to::<u64>())
                    }
                    #[cfg(feature = "base")]
                    FoundryTxEnvelope::Eip8130(_) => None,
                    #[cfg(any(feature = "base", feature = "optimism"))]
                    FoundryTxEnvelope::Deposit(_) => None,
                    #[cfg(feature = "optimism")]
                    FoundryTxEnvelope::PostExec(_) => None,
                    _ => Some(account.nonce),
                };
                Ok((account, state_nonce))
            });
            let (account, state_nonce) = match state {
                Ok(state) => state,
                Err(err) => {
                    trace!(target: "backend", ?err, "db error for tx {:?}, skipping", pool_tx.hash());
                    if err.is_fork_transport_error() {
                        not_yet_valid.push(pool_tx.clone());
                        deferred_senders.insert(sender);
                        fork_error.get_or_insert(err);
                    }
                    unavailable_markers.extend(pool_tx.provides.iter().cloned());
                    continue;
                }
            };
            if state_nonce.is_some_and(|nonce| transaction.nonce() < nonce) {
                warn!(target: "backend", "Skipping stale tx [{:?}]", pool_tx.hash());
                stale.push(pool_tx.clone());
                continue;
            }

            // An expired transaction is invalid even when a fork error deferred an earlier one,
            // since running that one can't reopen its validity window.
            if is_expired(pool_tx, self.evm.block().number, timestamp) {
                warn!(target: "backend", "Skipping expired tx [{:?}]", pool_tx.hash());
                invalid.push(pool_tx.clone());
                unavailable_markers.extend(pool_tx.provides.iter().cloned());
                continue;
            }

            if let FoundryTxEnvelope::Tempo(aa_tx) = transaction
                && let Some(valid_after) = aa_tx.tx().valid_after
                && U256::from(valid_after.get()) > timestamp
            {
                trace!(target: "backend", "[{:?}] transaction not valid yet, will retry later", pool_tx.hash());
                not_yet_valid.push(pool_tx.clone());
                unavailable_markers.extend(pool_tx.provides.iter().cloned());
                continue;
            }

            // A transaction whose predicates don't hold, or whose condition's minimum block number
            // or timestamp isn't reached, stays in the pool and is retried later, since
            // later blocks or state changes may satisfy them.
            let holds = self.validity_holds(&pool_tx.validity).map(|holds| {
                holds
                    && pool_tx.conditional.as_ref().is_none_or(|conditional| {
                        conditional.matches_block_attributes(&self.conditional_attributes())
                    })
            });
            match holds {
                Ok(true) => {}
                Ok(false) => {
                    trace!(target: "backend", "[{:?}] validity predicates not satisfied, will retry later", pool_tx.hash());
                    not_yet_valid.push(pool_tx.clone());
                    unavailable_markers.extend(pool_tx.provides.iter().cloned());
                    continue;
                }
                Err(err) => {
                    warn!(target: "backend", ?err, "[{:?}] failed to read validity predicates, will retry later", pool_tx.hash());
                    not_yet_valid.push(pool_tx.clone());
                    if err.is_fork_transport_error() {
                        deferred_senders.insert(sender);
                        fork_error.get_or_insert(err);
                    }
                    unavailable_markers.extend(pool_tx.provides.iter().cloned());
                    continue;
                }
            }

            // Storage rarely changes back, so like a sequencer, drop a transaction whose
            // `knownAccounts` don't match instead of retrying it in empty blocks.
            if let Some(conditional) = &pool_tx.conditional {
                match self.known_accounts_match(conditional) {
                    Ok(true) => {}
                    Ok(false) => {
                        warn!(target: "backend", "Skipping tx with unmatched known accounts [{:?}]", pool_tx.hash());
                        invalid.push(pool_tx.clone());
                        unavailable_markers.extend(pool_tx.provides.iter().cloned());
                        continue;
                    }
                    Err(err) => {
                        warn!(target: "backend", ?err, "[{:?}] failed to read known accounts, will retry later", pool_tx.hash());
                        not_yet_valid.push(pool_tx.clone());
                        if err.is_fork_transport_error() {
                            deferred_senders.insert(sender);
                            fork_error.get_or_insert(err);
                        }
                        unavailable_markers.extend(pool_tx.provides.iter().cloned());
                        continue;
                    }
                }
            }

            // Gas limit checks.
            if !gas_config.disable_block_gas_limit
                && self.unavailable_block_gas(pending.transaction.gas_limit()).is_some()
            {
                trace!(target: "backend", tx_gas_limit = %pending.transaction.gas_limit(), tx_hash = ?pool_tx.hash(), "block gas limit exhausting, skipping transaction");
                unavailable_markers.extend(pool_tx.provides.iter().cloned());
                continue;
            }

            // Osaka EIP-7825 tx gas limit cap check.
            if let Some(tx_gas_limit_cap) = gas_config.enforced_tx_gas_limit_cap
                && pending.transaction.gas_limit() > tx_gas_limit_cap
            {
                trace!(target: "backend", tx_gas_limit = %pending.transaction.gas_limit(), tx_hash = ?pool_tx.hash(), "transaction gas limit exhausting, skipping transaction");
                unavailable_markers.extend(pool_tx.provides.iter().cloned());
                continue;
            }

            // Reject declared blob gas before execution. Network-specific accounting is checked
            // again against the execution result below.
            let declared_blob_gas = pending.transaction.blob_gas_used().unwrap_or(0);
            if blob_gas_used.saturating_add(declared_blob_gas) > gas_config.max_blob_gas_per_block {
                trace!(target: "backend", blob_gas = %declared_blob_gas, tx_hash = ?pool_tx.hash(), "block blob gas limit exhausting, skipping transaction");
                unavailable_markers.extend(pool_tx.provides.iter().cloned());
                continue;
            }

            // Validate.
            if let Err(err) = validator(pool_tx, &account) {
                // An invalid transaction consumes no nonce, so its dependents cannot run either.
                unavailable_markers.extend(pool_tx.provides.iter().cloned());
                if is_fee_cap_too_low(&err) {
                    trace!(target: "backend", "[{:?}] fee cap below the block's base fee, keeping it for a later block", pool_tx.hash());
                    continue;
                }
                warn!(target: "backend", "Skipping invalid tx execution [{:?}] {}", pool_tx.hash(), err);
                // It may only be invalid because a deferred transaction from its sender didn't
                // run, so it is retried with it.
                if !deferred_senders.contains(&sender) {
                    invalid.push(pool_tx.clone());
                }
                continue;
            }

            let nonce = account.nonce;
            trace!(target: "backend", "[{:?}] executing", pool_tx.hash());
            let tx_context = context(pool_tx);
            match self.execute_transaction(
                transaction,
                sender,
                pending.transaction.is_impersonated(),
                &tx_context,
                inspector_config,
            ) {
                Ok(result) => {
                    if gas_config.is_cancun {
                        blob_gas_used = blob_gas_used.saturating_add(declared_blob_gas);
                    }
                    let gas_used = result.ext.charged_gas;
                    if result.stop.is_out_of_gas() {
                        warn!(target: "backend", "[{:?}] executed with out of gas", pool_tx.hash());
                    }
                    trace!(target: "backend::executor", "transacted [{:?}], result: {:?} gas {}", pool_tx.hash(), result.stop, gas_used);

                    let info = transaction_info(
                        pool_tx.hash(),
                        tx_info.len() as u64,
                        sender,
                        transaction,
                        nonce,
                        &result,
                        self.evm.version().chain_id,
                    );
                    included.push(pool_tx.clone());
                    tx_info.push(info);
                    transactions.push(pending.transaction.clone());
                }
                Err(err) => {
                    rollback_context();
                    unavailable_markers.extend(pool_tx.provides.iter().cloned());
                    if let BlockchainError::InvalidTransaction(err) = &err
                        && is_fee_cap_too_low(err)
                    {
                        trace!(target: "backend", "[{:?}] fee cap below the block's base fee, keeping it for a later block", pool_tx.hash());
                    } else if matches!(err, BlockchainError::InvalidTransaction(_)) {
                        warn!(target: "backend", "Skipping invalid tx [{:?}]: {}", pool_tx.hash(), err);
                        if !deferred_senders.contains(&sender) {
                            invalid.push(pool_tx.clone());
                        }
                    } else {
                        trace!(target: "backend", ?err, "tx execution error, skipping {:?}", pool_tx.hash());
                        if err.is_fork_transport_error() {
                            not_yet_valid.push(pool_tx.clone());
                            deferred_senders.insert(sender);
                            fork_error.get_or_insert(err);
                        }
                    }
                }
            }
        }

        ExecutedPoolTransactions {
            included,
            stale,
            invalid,
            not_yet_valid,
            tx_info,
            txs: transactions,
            fork_error,
        }
    }

    /// Returns the block gas left for a transaction with `gas_limit` if the transaction doesn't
    /// fit in it.
    ///
    /// Under EIP-8037 the regular gas a transaction can use, capped by the transaction gas limit
    /// cap, must fit the block's remaining regular gas and its whole gas limit the remaining state
    /// gas.
    fn unavailable_block_gas(&self, gas_limit: u64) -> Option<u64> {
        let block_gas_limit = self.evm.block().gas_limit.saturating_to::<u64>();
        if !self.separate_block_gas {
            let available = block_gas_limit.saturating_sub(self.gas_used);
            return (gas_limit > available).then_some(available);
        }
        let regular_available = block_gas_limit.saturating_sub(self.block_regular_gas_used);
        let state_available = block_gas_limit.saturating_sub(self.block_state_gas_used);
        if gas_limit.min(self.evm.version().tx_gas_limit_cap) > regular_available {
            Some(regular_available)
        } else {
            (gas_limit > state_available).then_some(state_available)
        }
    }
}

/// Returns whether the validity window of `pool_tx` closed before block `number` at `timestamp`.
pub(crate) fn is_expired(
    pool_tx: &PoolTransaction<FoundryTxEnvelope>,
    number: U256,
    timestamp: U256,
) -> bool {
    if ValidityPredicate::last_block(&pool_tx.validity)
        .is_some_and(|(_, last_block)| last_block < number)
        || pool_tx.conditional.as_ref().is_some_and(|conditional| {
            conditional.has_exceeded_block_attributes(&BlockConditionalAttributes::new(
                number.saturating_to(),
                timestamp.saturating_to(),
            ))
        })
    {
        return true;
    }
    match pool_tx.pending_transaction.transaction.as_ref() {
        FoundryTxEnvelope::Tempo(tx) => tx
            .tx()
            .valid_before
            .is_some_and(|valid_before| U256::from(valid_before.get()) <= timestamp),
        #[cfg(feature = "base")]
        FoundryTxEnvelope::Eip8130(tx) => {
            tx.tx().is_expired_at(timestamp.saturating_to::<u64>().saturating_mul(1_000))
        }
        _ => false,
    }
}

/// Builds the stored execution info of an included transaction.
pub(crate) fn transaction_info(
    transaction_hash: B256,
    transaction_index: u64,
    sender: Address,
    transaction: &FoundryTxEnvelope,
    nonce: u64,
    result: &ExecResult,
    chain_id: u64,
) -> TransactionInfo {
    let contract_address = transaction.to().is_none().then(|| sender.create(nonce));
    TransactionInfo {
        transaction_hash,
        transaction_index,
        from: sender,
        to: transaction.to(),
        contract_address,
        traces: Vec::new(),
        exit: result.stop,
        out: (!result.stop.is_halt()).then(|| result.output.clone()),
        nonce,
        gas_used: result.ext.charged_gas,
        chain_id: Some(chain_id),
        recover_overrides: result.ext.recover_overrides.clone(),
        console_log: Some(result.ext.console_log),
        l1_fee: result.ext.l1_fee,
    }
}

/// Collects EIP-6110 deposit requests from the deposit contract's logs.
pub(crate) fn append_deposit_requests(
    deposit_contract_address: Address,
    receipts: &[FoundryReceiptEnvelope],
    requests: &mut Requests,
) -> Result<(), BlockchainError> {
    let mut deposits = Vec::new();
    for log in receipts.iter().flat_map(|receipt| receipt.logs()) {
        if log.address != deposit_contract_address
            || log.topics().first() != Some(&DepositEvent::SIGNATURE_HASH)
        {
            continue;
        }
        let event = DepositEvent::decode_log_data(&log.data).map_err(|err| {
            BlockchainError::Message(format!("failed to decode deposit request: {err}"))
        })?;
        deposits.extend_from_slice(&event.pubkey);
        deposits.extend_from_slice(&event.withdrawal_credentials);
        deposits.extend_from_slice(&event.amount);
        deposits.extend_from_slice(&event.signature);
        deposits.extend_from_slice(&event.index);
    }
    if !deposits.is_empty() {
        requests.push_request_with_type(DEPOSIT_REQUEST_TYPE, deposits);
    }
    Ok(())
}

/// Returns the block's blob gas budget.
///
/// OP Jovian repurposes the block gas limit as the DA-footprint budget. Every other execution
/// profile uses the active EIP-4844 limit.
pub(crate) const fn block_blob_gas_limit(
    optimism_jovian: bool,
    block_gas_limit: u64,
    max_blob_gas_per_block: u64,
) -> u64 {
    if optimism_jovian { block_gas_limit } else { max_blob_gas_per_block }
}

/// Formats an exceptional halt for system call errors, such as `OutOfGas(Basic)`.
fn halt_reason_debug(stop: InstrStop) -> String {
    let out_of_gas = match stop {
        InstrStop::OutOfGas => "Basic",
        InstrStop::MemoryOOG => "Memory",
        InstrStop::MemoryLimitOOG => "MemoryLimit",
        InstrStop::PrecompileOOG => "Precompile",
        InstrStop::InvalidOperandOOG => "InvalidOperand",
        InstrStop::ReentrancySentryOOG => "ReentrancySentry",
        InstrStop::InvalidImmediateEncoding => return "OpcodeNotFound".to_string(),
        stop => return format!("{stop:?}"),
    };
    format!("OutOfGas({out_of_gas})")
}

/// Returns whether `err` only rejects a transaction's fee cap for the block's base fee.
///
/// Like other nodes, the pool keeps such a transaction for a block with a lower base fee.
const fn is_fee_cap_too_low(err: &InvalidTransactionError) -> bool {
    matches!(
        err,
        InvalidTransactionError::FeeCapTooLow | InvalidTransactionError::BlobFeeCapTooLow(..)
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::eth::backend::{
        db::{DatabaseRef, Db},
        env::{BlockEnv, CfgEnv, EvmEnv, SpecId},
        evm::{EthEvmNetwork, EvmOptions, build_evm},
        mem::in_memory_db::MemDb,
    };
    use alloy_consensus::{Signed, TxLegacy};
    use alloy_eips::eip6110::MAINNET_DEPOSIT_CONTRACT_ADDRESS;
    use alloy_primitives::{Signature, TxKind};

    #[derive(Clone, Debug, ephyra::Arbitrary)]
    struct Transfer {
        from_second_account: bool,
        self_transfer: bool,
        amount: u8,
        future_nonce: bool,
    }

    #[ephyra::test(tests = 256)]
    fn transfers_match_account_model(capacity: u8, transfers: Vec<Transfer>) {
        const GAS: u64 = 21_000;
        let capacity = u64::from(capacity % 8) + 1;
        let env = EvmEnv {
            cfg_env: CfgEnv { spec: SpecId::PRAGUE, ..Default::default() },
            block_env: BlockEnv { gas_limit: GAS * capacity, basefee: 0, ..Default::default() },
        };
        let opts = EvmOptions {
            hardfork: FoundryHardfork::Ethereum(EthereumHardfork::Prague),
            ..Default::default()
        };
        let addresses = [Address::repeat_byte(0xaa), Address::repeat_byte(0xbb)];
        let initial = U256::from(128);
        let mut balances = [initial; 2];
        let mut nonces = [0u64; 2];
        let mut db = MemDb::default();
        for address in addresses {
            db.insert_account(address, AccountInfo { balance: initial, ..Default::default() });
        }
        let evm = build_evm::<EthEvmNetwork>(&db, &env, &opts).unwrap();
        let mut executor = AnvilBlockExecutor::<EthEvmNetwork>::new(
            evm,
            Default::default(),
            B256::ZERO,
            true,
            None,
        );
        let inspector = InspectorTxConfig {
            print_logs: false,
            print_traces: false,
            call_trace_decoder: Default::default(),
            defer_output: false,
        };
        let mut included = 0;
        for Transfer { from_second_account, self_transfer, amount, future_nonce } in transfers {
            let from = usize::from(from_second_account);
            let to = if self_transfer { from } else { 1 - from };
            let value = U256::from(amount);
            let tx = TxLegacy {
                chain_id: Some(1),
                nonce: nonces[from] + u64::from(future_nonce),
                gas_limit: GAS,
                to: TxKind::Call(addresses[to]),
                value,
                ..Default::default()
            };
            let tx =
                FoundryTxEnvelope::Legacy(Signed::new_unhashed(tx, Signature::test_signature()));
            let result = executor.execute_transaction(
                &tx,
                addresses[from],
                false,
                &TxContext::default(),
                &inspector,
            );
            let accepted = !future_nonce && included < capacity && balances[from] >= value;
            assert_eq!(result.is_ok(), accepted);
            if accepted {
                assert!(result.unwrap().status);
                balances[from] -= value;
                balances[to] += value;
                nonces[from] += 1;
                included += 1;
                assert_eq!(executor.receipts.last().unwrap().cumulative_gas_used(), included * GAS);
            }
            assert_eq!(executor.gas_used, included * GAS);
            assert_eq!(executor.receipts.len() as u64, included);
            for (i, address) in addresses.iter().enumerate() {
                let account = executor.account(*address).unwrap();
                assert_eq!((account.balance, account.nonce), (balances[i], nonces[i]));
            }
        }
        let (block, changes, _) = executor.finish().unwrap();
        assert_eq!(block.gas_used, included * GAS);
        db.commit(&changes);
        for (i, address) in addresses.iter().enumerate() {
            let account = db.basic_ref(*address).unwrap().unwrap();
            assert_eq!((account.balance, account.nonce), (balances[i], nonces[i]));
        }
    }

    fn deposit_log(address: Address) -> Log {
        let event = DepositEvent {
            pubkey: Bytes::from(vec![0x11; 48]),
            withdrawal_credentials: Bytes::from(vec![0x22; 32]),
            amount: Bytes::from(vec![0x33; 8]),
            signature: Bytes::from(vec![0x44; 96]),
            index: Bytes::from(vec![0x55; 8]),
        };
        DepositEvent::encode_log(&Log { address, data: event })
    }

    #[test]
    fn prague_requests_use_consensus_order() {
        let receipt = Receipt {
            status: Eip658Value::Eip658(true),
            cumulative_gas_used: 0,
            logs: vec![deposit_log(MAINNET_DEPOSIT_CONTRACT_ADDRESS)],
        }
        .with_bloom();
        let receipts = [FoundryReceiptEnvelope::Legacy(receipt)];
        let mut requests = Requests::default();

        append_deposit_requests(MAINNET_DEPOSIT_CONTRACT_ADDRESS, &receipts, &mut requests)
            .unwrap();
        requests.push_request_with_type(WITHDRAWAL_REQUEST_TYPE, [0xaa]);
        requests.push_request_with_type(CONSOLIDATION_REQUEST_TYPE, [0xbb]);

        assert_eq!(
            requests.iter().map(|request| request[0]).collect::<Vec<_>>(),
            [DEPOSIT_REQUEST_TYPE, WITHDRAWAL_REQUEST_TYPE, CONSOLIDATION_REQUEST_TYPE]
        );
    }

    #[test]
    fn deposit_requests_use_configured_contract_address() {
        let configured_address = Address::repeat_byte(0x42);
        let receipt = Receipt {
            status: Eip658Value::Eip658(true),
            cumulative_gas_used: 0,
            logs: vec![
                deposit_log(MAINNET_DEPOSIT_CONTRACT_ADDRESS),
                deposit_log(configured_address),
            ],
        }
        .with_bloom();
        let receipts = [FoundryReceiptEnvelope::Legacy(receipt)];
        let mut requests = Requests::default();

        append_deposit_requests(configured_address, &receipts, &mut requests).unwrap();

        let request = requests.first().expect("configured deposit should be collected");
        assert_eq!(request[0], DEPOSIT_REQUEST_TYPE);
        assert_eq!(request.len(), 1 + 48 + 32 + 8 + 96 + 8);
    }

    #[test]
    fn system_call_prefetch_keys_follow_the_system_contracts() {
        let transitions = |hardfork, execution_kind| EthereumBlockTransitions {
            hardfork,
            deposit_contract_address: Address::ZERO,
            parent_beacon_block_root: Some(B256::ZERO),
            history_only: false,
            history_predeploy_only: false,
            eip4788: true,
            execution_kind,
        };

        let (accounts, slots, ahead) = system_call_prefetch_keys(
            &transitions(EthereumHardfork::Prague, BlockExecutionKind::Complete),
            100,
            8191 * 2 + 5,
        );
        assert_eq!(
            accounts,
            [
                HISTORY_STORAGE_ADDRESS,
                BEACON_ROOTS_ADDRESS,
                WITHDRAWAL_REQUEST_ADDRESS,
                CONSOLIDATION_REQUEST_ADDRESS,
            ]
        );
        let mut expected = vec![
            (HISTORY_STORAGE_ADDRESS, U256::from(99)),
            (BEACON_ROOTS_ADDRESS, U256::from(5)),
            (BEACON_ROOTS_ADDRESS, U256::from(5 + 8191)),
        ];
        for address in [WITHDRAWAL_REQUEST_ADDRESS, CONSOLIDATION_REQUEST_ADDRESS] {
            expected.extend((0..4u64).map(|slot| (address, U256::from(slot))));
        }
        assert_eq!(slots, expected);
        assert_eq!(ahead.len(), 27 + 2 * 28);
        assert_eq!(
            ahead[..3],
            [
                (HISTORY_STORAGE_ADDRESS, U256::from(100)),
                (BEACON_ROOTS_ADDRESS, U256::from(6)),
                (BEACON_ROOTS_ADDRESS, U256::from(6 + 8191)),
            ]
        );
        assert!(ahead.iter().all(|key| !slots.contains(key)));

        let keys = |number, timestamp| {
            let (_, slots, ahead) = system_call_prefetch_keys(
                &transitions(EthereumHardfork::Prague, BlockExecutionKind::Complete),
                number,
                timestamp,
            );
            (slots.into_iter().collect::<HashSet<_>>(), ahead.into_iter().collect::<HashSet<_>>())
        };
        let (own, ahead) = keys(100, 8191 * 2 + 5);
        let window = own.union(&ahead).copied().collect::<HashSet<_>>();
        for later in 1..12 {
            let (own, _) = keys(100 + later, 8191 * 2 + 5 + later);
            assert!(own.is_subset(&window), "block {later}");
        }

        // A transaction prefix does not drain the request queues.
        let (_, slots, _) = system_call_prefetch_keys(
            &transitions(EthereumHardfork::Prague, BlockExecutionKind::TransactionPrefix),
            100,
            5,
        );
        assert_eq!(slots.len(), 3);

        // Before Prague there is no block hash history nor request queues.
        let (accounts, slots, ahead) = system_call_prefetch_keys(
            &transitions(EthereumHardfork::Cancun, BlockExecutionKind::Complete),
            100,
            5,
        );
        assert_eq!(accounts, [BEACON_ROOTS_ADDRESS]);
        assert_eq!((slots.len(), ahead.len()), (2, 2 * 26));

        // The genesis block runs no system calls.
        let (accounts, slots, ahead) = system_call_prefetch_keys(
            &transitions(EthereumHardfork::Prague, BlockExecutionKind::Complete),
            0,
            5,
        );
        assert!(accounts.is_empty() && slots.is_empty() && ahead.is_empty());
    }
}
