use std::{cmp::Ordering, num::NonZeroU64, sync::Arc, time::Duration};

use crate::{
    ScriptArgs, ScriptConfig,
    build::LinkedBuildData,
    owner_approvals::{self, OfflineOwners},
    progress::ScriptProgress,
    receipts::is_mined_receipt_for,
    recovery::{AttemptKind, DelegatedStatus},
    sequence::{
        DelegatedResolution, ScriptSequenceKind, blocked_pending, completed_transaction_prefix,
        operation_ordinal,
    },
    session::{
        SignerScope, insert_session_access_key_for_remaining_transactions,
        script_session_expected_sender_if_configured,
    },
    verify::BroadcastedState,
};
use alloy_chains::{Chain, NamedChain};
use alloy_consensus::{SignableTransaction, Signed, transaction::SignerRecoverable};
use alloy_eips::eip2718::{Decodable2718, Encodable2718};
use alloy_network::{
    EthereumWallet, Network, NetworkTransactionBuilder, ReceiptResponse, TransactionBuilder,
    TransactionResponse,
};
use alloy_primitives::{
    Address, Bytes, TxHash, TxKind, U256, keccak256,
    map::{AddressHashMap, AddressHashSet, Entry, HashMap, HashSet},
    utils::format_units,
};
use alloy_provider::{
    Provider, RootProvider,
    transport::{RpcError, TransportError},
    utils::Eip1559Estimation,
};
use alloy_rpc_types::{BlockId, TransactionRequest};
use alloy_signer::{Signature, Signer};
use eyre::{Context, ContextCompat, Result, bail};
use forge_script_sequence::{ScriptSequence, TransactionWithMetadata};
use foundry_cheatcodes::Wallets;
use foundry_cli::utils::{
    apply_gas_estimate_multiplier, gas_cap_hardfork, has_batch_support, has_different_gas_calc,
};
use foundry_common::{
    FoundryTransactionBuilder, TransactionMaybeSigned,
    provider::{
        ProviderBuilder,
        fee::{estimate_eip1559_fees, resolve_broadcast_eip1559_fees},
        set_chain_poll_interval,
    },
    shell,
    tempo::{
        StoredFeeTokens, TempoSponsor, active_tempo_hardfork,
        configurable_account::{
            ConfigurableAccountSigner, detect_configurable_account, select_owners,
        },
        estimate_sponsored_gas, explain_fee_allowance_error, inferred_fee_token, is_lane_nonce_key,
        lane_nonce, maybe_print_fee_token, resolve_and_set_fee_token,
        resolve_and_set_fee_token_cached, sets_user_fee_token,
    },
};
use foundry_config::{Config, Eip1559FeeEstimatePreset};
use foundry_evm::{
    core::{
        constants::DEFAULT_CREATE2_DEPLOYER_CODEHASH,
        evm::{FoundryEvmNetwork, TempoEvmNetwork},
    },
    hardforks::FoundryHardfork,
    traces::CallKind,
};
use foundry_wallets::wallet_browser::{error::BrowserWalletError, signer::BrowserSigner};
use futures::{FutureExt, StreamExt, future::join_all, stream::FuturesUnordered};
use itertools::Itertools;
use tempo_alloy::{
    TempoNetwork,
    accounts::TempoAccountsWallet,
    chainspec::hardfork::TempoHardfork,
    rpc::{TempoTransactionReceipt, TempoTransactionRequest},
};
use tempo_primitives::transaction::{Call, TEMPO_EXPIRING_NONCE_KEY, TempoTxEnvelope};

/// Represents how to send a single transaction.
#[derive(Clone)]
pub enum SendTransactionKind<'a, N: Network> {
    Unlocked(N::TransactionRequest),
    Raw(N::TransactionRequest, &'a EthereumWallet),
    Browser(N::TransactionRequest, &'a BrowserSigner<N>),
    Signed(N::TxEnvelope),
    AccessKey(N::TransactionRequest, Box<TempoAccountsWallet>),
    ConfigurableAccount(N::TransactionRequest, &'a ConfigurableAccountSigner),
    /// A configurable account transaction that is saved for its owners to approve, not sent.
    OfflineOwners(N::TransactionRequest, &'a OfflineOwners),
    PreparedRaw(Bytes, TxHash),
}

impl<'a, N: Network> SendTransactionKind<'a, N>
where
    N::TxEnvelope: From<Signed<N::UnsignedTx>>,
    N::UnsignedTx: SignableTransaction<Signature>,
    N::TransactionRequest: FoundryTransactionBuilder<N>,
{
    /// Prepares the transaction for broadcasting by synchronizing nonce and estimating gas.
    ///
    /// This method performs two key operations:
    /// 1. Nonce synchronization: Waits for the provider's nonce to catch up to the expected
    ///    transaction nonce when doing sequential broadcast
    /// 2. Gas estimation: Re-estimates gas right before broadcasting for chains that require it
    ///
    /// A Tempo fee payer's stored fee token is taken from `fee_tokens` once it was read.
    #[allow(clippy::too_many_arguments)]
    pub async fn prepare(
        &mut self,
        provider: &RootProvider<N>,
        sequential_broadcast: bool,
        is_fixed_gas_limit: bool,
        estimate_via_rpc: bool,
        estimate_multiplier: u64,
        hardfork: Option<FoundryHardfork>,
        tempo_sponsor: Option<&TempoSponsor>,
        fee_tokens: &mut StoredFeeTokens,
    ) -> Result<()> {
        let browser = matches!(self, Self::Browser(..));
        let (tx, tempo_wallet) = match self {
            Self::Raw(tx, _) | Self::Unlocked(tx) | Self::Browser(tx, _) => (tx, None),
            Self::AccessKey(tx, wallet) => (tx, Some(wallet)),
            Self::ConfigurableAccount(tx, account) => {
                // The estimate models the owners' approvals.
                account.prepare_request::<N>(tx);
                (tx, None)
            }
            Self::Signed(_) | Self::PreparedRaw(..) => return Ok(()),
            Self::OfflineOwners(..) => bail!("a transaction awaiting owner approvals is not sent"),
        };

        reject_access_key_create::<N>(tx, tempo_wallet.is_some())?;

        // An expiring nonce is a TIP-1106 discriminator rather than a position in the sender's
        // nonce sequence, so there is no provider nonce to wait for. A 2D nonce lane has its
        // own counter.
        let nonce_key = tx.nonce_key().unwrap_or_default();
        if sequential_broadcast && nonce_key != TEMPO_EXPIRING_NONCE_KEY {
            let from = tx.from().expect("no sender");

            let tx_nonce = tx.nonce().expect("no nonce");
            for attempt in 0..5 {
                let nonce = if is_lane_nonce_key(nonce_key) {
                    lane_nonce(provider, from, nonce_key).await?
                } else {
                    provider.get_transaction_count(from).await?
                };
                match nonce.cmp(&tx_nonce) {
                    Ordering::Greater => {
                        bail!(
                            "EOA nonce changed unexpectedly while sending transactions. Expected {tx_nonce} got {nonce} from provider."
                        );
                    }
                    Ordering::Less => {
                        if attempt == 4 {
                            bail!(
                                "After 5 attempts, provider nonce ({nonce}) is still behind expected nonce ({tx_nonce})."
                            );
                        }
                        warn!(
                            "Expected nonce ({tx_nonce}) is ahead of provider nonce ({nonce}). Retrying in 1 second..."
                        );
                        tokio::time::sleep(std::time::Duration::from_millis(1000)).await;
                    }
                    Ordering::Equal => {
                        // Nonces are equal, we can proceed.
                        break;
                    }
                }
            }
        }

        if let Some(wallet) = tempo_wallet {
            **wallet = tx.prepare_with_tempo_wallet(provider, wallet).await?;
        }

        // A fee token inferred from the calls is pinned only if it covers the fee, which needs the
        // gas limit that `--skip-simulation` leaves unset.
        if tempo_sponsor.is_none()
            && tx.gas_limit().is_none()
            && tx.fee_token().is_none()
            && inferred_fee_token::<N>(tx).is_some()
        {
            estimate_gas(tx, provider, estimate_multiplier, hardfork, browser, false, None).await?;
        }

        let fee_token = if let Some(sponsor) = tempo_sponsor {
            let fee_payer = Some(sponsor.sponsor());
            resolve_and_set_fee_token_cached(Some(provider), tx, fee_payer, Some(fee_tokens))
                .await?;
            None
        } else {
            resolve_and_set_fee_token_cached(Some(provider), tx, tx.from(), Some(fee_tokens))
                .await?
        };

        // A fee token, sponsor, validity window, or other Tempo field selects
        // the AA transaction type. AA requests carry CREATE as their first
        // call rather than as the Ethereum transaction `to` field.
        convert_tempo_aa_create::<N>(tx);

        // Chains which use `eth_estimateGas` are being sent sequentially and require their
        // gas to be re-estimated right before broadcasting.
        if !is_fixed_gas_limit && estimate_via_rpc {
            let sponsor = tempo_sponsor.map(TempoSponsor::sponsor);
            estimate_gas(
                tx,
                provider,
                estimate_multiplier,
                hardfork,
                browser,
                sponsor.is_some(),
                sponsor,
            )
            .await?;
        }

        if let Some(sponsor) = tempo_sponsor {
            let from = tx.from().expect("no sender");
            sponsor.attach_and_print::<N>(tx, from).await?;
        } else {
            maybe_print_fee_token(Some(provider), fee_token).await?;
        }

        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    async fn prepare_for_durable_send(
        mut self,
        provider: &RootProvider<N>,
        sequential_broadcast: bool,
        is_fixed_gas_limit: bool,
        estimate_via_rpc: bool,
        estimate_multiplier: u64,
        hardfork: Option<FoundryHardfork>,
        tempo_sponsor: Option<&TempoSponsor>,
        fee_tokens: &mut StoredFeeTokens,
    ) -> Result<PreparedTransaction<'a, N>> {
        self.prepare(
            provider,
            sequential_broadcast,
            is_fixed_gas_limit,
            estimate_via_rpc,
            estimate_multiplier,
            hardfork,
            tempo_sponsor,
            fee_tokens,
        )
        .await?;
        if let Self::Unlocked(tx) = &mut self {
            tx.prep_for_submission();
        }
        Ok(match self {
            Self::Raw(tx, signer) => {
                let signed = tx.build(signer).await?;
                PreparedTransaction::Raw(Bytes::from(signed.encoded_2718()), signed.trie_hash())
            }
            Self::Signed(tx) => {
                let hash = tx.trie_hash();
                PreparedTransaction::Raw(Bytes::from(tx.encoded_2718()), hash)
            }
            Self::AccessKey(tx, wallet) => {
                let payload = Bytes::from(tx.sign_with_tempo_wallet(&wallet).await?);
                let envelope = N::TxEnvelope::decode_2718_exact(&payload)?;
                PreparedTransaction::Raw(payload, envelope.trie_hash())
            }
            Self::ConfigurableAccount(tx, account) => {
                let payload = Bytes::from(tx.sign_with_configurable_account(account).await?);
                let envelope = N::TxEnvelope::decode_2718_exact(&payload)?;
                PreparedTransaction::Raw(payload, envelope.trie_hash())
            }
            Self::PreparedRaw(payload, hash) => PreparedTransaction::Raw(payload, hash),
            Self::Unlocked(request) => PreparedTransaction::Unlocked(request),
            Self::Browser(request, signer) => PreparedTransaction::Browser(request, signer),
            Self::OfflineOwners(..) => unreachable!("rejected by `prepare`"),
        })
    }

    /// CREATE uses the protocol account nonce even when the signed nonce is a discriminator or a
    /// 2D nonce lane's nonce that Forge assigned to a transaction it planned.
    async fn validate_expiring_create_nonce(
        &self,
        provider: &RootProvider<N>,
        planned: &TransactionWithMetadata<N>,
    ) -> Result<()> {
        if planned.tx().to().is_some() {
            return Ok(());
        }
        let nonce_key = match self {
            Self::Raw(tx, _)
            | Self::Unlocked(tx)
            | Self::Browser(tx, _)
            | Self::AccessKey(tx, _)
            | Self::ConfigurableAccount(tx, _)
            | Self::OfflineOwners(tx, _) => tx.nonce_key(),
            Self::Signed(tx) => {
                <N::TransactionRequest as From<N::TxEnvelope>>::from(tx.clone()).nonce_key()
            }
            Self::PreparedRaw(payload, _) => <N::TransactionRequest as From<N::TxEnvelope>>::from(
                N::TxEnvelope::decode_2718_exact(payload)?,
            )
            .nonce_key(),
        };
        if nonce_key == Some(TEMPO_EXPIRING_NONCE_KEY)
            || (matches!(planned.tx(), TransactionMaybeSigned::Unsigned(_))
                && nonce_key.is_some_and(is_lane_nonce_key))
        {
            let sender = planned.tx().from().context("CREATE is missing its planned sender")?;
            let expected = match planned.tx() {
                TransactionMaybeSigned::Signed { .. } => {
                    planned.contract_address.context("CREATE is missing its planned address")?
                }
                TransactionMaybeSigned::Unsigned(tx) => sender
                    .create(tx.nonce().context("CREATE is missing its planned account nonce")?),
            };
            let actual = sender.create(provider.get_transaction_count(sender).await?);
            if actual != expected {
                bail!(
                    "CREATE address changed unexpectedly while sending transactions. Expected {expected} got {actual} from provider nonce."
                );
            }
        }
        Ok(())
    }
}

/// A prepared submission, with local signatures fixed before checkpointing and sending.
#[derive(Clone)]
enum PreparedTransaction<'a, N: Network> {
    Raw(Bytes, TxHash),
    Unlocked(N::TransactionRequest),
    Browser(N::TransactionRequest, &'a BrowserSigner<N>),
}

impl<N: Network> PreparedTransaction<'_, N>
where
    N::TransactionRequest: FoundryTransactionBuilder<N>,
{
    const fn delegated_request(&self) -> Option<&N::TransactionRequest> {
        match self {
            Self::Unlocked(request) | Self::Browser(request, _) => Some(request),
            _ => None,
        }
    }

    fn validate_delegated_submission(&self) -> Result<()> {
        let Self::Browser(request, signer) = self else { return Ok(()) };
        if request.from().is_some_and(|from| from != signer.address()) {
            bail!("Transaction `from` address does not match connected wallet address");
        }
        if request.chain_id().is_some_and(|chain_id| chain_id != signer.chain_id()) {
            bail!("Transaction `chainId` does not match connected wallet chain ID");
        }
        Ok(())
    }

    fn is_definite_non_submission(&self, error: &eyre::Report) -> bool {
        match self {
            Self::Browser(..) => is_definite_browser_non_submission(error),
            Self::Unlocked(_) => is_definite_unlocked_non_submission(error),
            _ => false,
        }
    }

    async fn send(self, provider: Arc<RootProvider<N>>) -> Result<TxHash> {
        match self {
            Self::Raw(payload, _) => {
                let pending = provider.send_raw_transaction(&payload).await?;
                Ok(*pending.tx_hash())
            }
            Self::Unlocked(tx) => {
                debug!("sending transaction from unlocked account {:?}", tx);
                let pending = provider.send_transaction(tx).await?;
                Ok(*pending.tx_hash())
            }
            Self::Browser(tx, signer) => {
                debug!("sending transaction: {:?}", tx);
                Ok(signer.send_transaction_via_browser(tx).await?)
            }
        }
    }
}

/// Returns whether Tempo `transactions` need `eth_estimateGas` right before each is sent, which
/// also sends them one at a time.
///
/// Simulation runs Tempo's gas schedule at its own hardfork, which a pinned `hardfork` can set
/// below the chain's, so its gas matches the chain only when `simulated_hardfork` is the chain's
/// active one and the sender signs with a secp256k1 key. It cannot see the intrinsic gas of other
/// signers, such as access keys, configurable account owners, browser wallets and sponsors, nor of
/// 2D nonce keys, which are only set when broadcasting. A transaction that sets its sender's fee
/// token must also land before the fee tokens of later transactions are resolved.
fn tempo_needs_rpc_estimate<N: Network>(
    transactions: &[(SendTransactionKind<'_, N>, bool, usize)],
    sponsored: bool,
    simulated_hardfork: Option<FoundryHardfork>,
    chain_hardfork: Option<TempoHardfork>,
) -> bool
where
    N::TransactionRequest: FoundryTransactionBuilder<N> + From<N::TxEnvelope>,
{
    !matches!(
        simulated_hardfork,
        Some(FoundryHardfork::Tempo(fork)) if Some(fork) == chain_hardfork
    ) || sponsored
        || transactions.iter().any(|(kind, ..)| match kind {
            SendTransactionKind::Raw(tx, _) => {
                tx.nonce_key().is_some_and(|key| !key.is_zero())
                    || sets_user_fee_token(&tx.tempo_calls())
            }
            SendTransactionKind::Signed(tx) => sets_user_fee_token(
                &<N::TransactionRequest as From<N::TxEnvelope>>::from(tx.clone()).tempo_calls(),
            ),
            SendTransactionKind::PreparedRaw(payload, _) => {
                N::TxEnvelope::decode_2718_exact(payload).is_ok_and(|tx| {
                    sets_user_fee_token(
                        &<N::TransactionRequest as From<N::TxEnvelope>>::from(tx).tempo_calls(),
                    )
                })
            }
            SendTransactionKind::Unlocked(_)
            | SendTransactionKind::Browser(..)
            | SendTransactionKind::AccessKey(..)
            | SendTransactionKind::ConfigurableAccount(..)
            | SendTransactionKind::OfflineOwners(..) => true,
        })
}

fn is_definite_browser_non_submission(error: &eyre::Report) -> bool {
    let Some(alloy_signer::Error::Other(error)) = error.downcast_ref::<alloy_signer::Error>()
    else {
        return false;
    };
    matches!(
        error.downcast_ref::<BrowserWalletError>(),
        Some(BrowserWalletError::Rejected { .. } | BrowserWalletError::NotConnected)
    )
}

fn is_definite_unlocked_non_submission(error: &eyre::Report) -> bool {
    matches!(
        error.downcast_ref::<TransportError>(),
        Some(RpcError::ErrorResp(error))
            if is_unlocked_non_submission(error.code, &error.message)
    )
}

fn is_unlocked_non_submission(code: i64, message: &str) -> bool {
    code == -32602 && message == "No Signer available"
}

fn tempo_batch_calls(
    sequence: &ScriptSequence<TempoNetwork>,
    first_operation: usize,
) -> Result<Vec<Call>> {
    sequence
        .transactions()
        .skip(first_operation)
        .enumerate()
        .map(|(call_index, tx)| {
            if tx.authorization_list().is_some_and(|list| !list.is_empty()) {
                bail!(
                    "--batch does not support EIP-7702 authorization lists \
                     (found at transaction {}); use regular broadcast instead.",
                    call_index + first_operation + 1
                );
            }
            if let TransactionMaybeSigned::Unsigned(inner) = tx
                && inner.blob_sidecar().is_some()
            {
                bail!(
                    "--batch does not support blob (EIP-4844) transactions \
                     (found at transaction {}); use regular broadcast instead.",
                    call_index + first_operation + 1
                );
            }
            let to = tx.to().map(TxKind::Call).ok_or_else(|| {
                eyre::eyre!(
                    "Unexpected raw CREATE in --batch mode at position {} — \
                     this is a bug; CREATEs should have been rewritten by the inspector.",
                    call_index + first_operation + 1
                )
            })?;
            Ok(Call {
                to,
                value: tx.value().unwrap_or(U256::ZERO),
                input: tx.input().cloned().unwrap_or_default(),
            })
        })
        .collect()
}

fn validate_tempo_batch_request(
    request: &TempoTransactionRequest,
    sender: Address,
    chain: u64,
    calls: &[Call],
) -> Result<()> {
    if request.inner.from != Some(sender) {
        bail!("batch request does not match its planned sender");
    }
    let expected = request
        .clone()
        .build_aa()
        .map_err(|error| eyre::eyre!("invalid persisted batch request: {error}"))?;
    if expected.chain_id != chain || expected.calls != calls {
        bail!("batch request does not match its planned operations");
    }
    Ok(())
}

fn validate_tempo_batch_payload(
    request: &TempoTransactionRequest,
    payload: &[u8],
    sender: Address,
    chain: u64,
    calls: &[Call],
) -> Result<TxHash> {
    validate_tempo_batch_request(request, sender, chain, calls)?;
    let expected = request
        .clone()
        .build_aa()
        .map_err(|error| eyre::eyre!("invalid persisted batch request: {error}"))?;
    let envelope = TempoTxEnvelope::decode_2718_exact(payload)
        .wrap_err("recovery plan contains an invalid signed batch payload")?;
    validate_tempo_batch_envelope(&envelope, sender, chain, calls)?;
    let TempoTxEnvelope::AA(signed) = &envelope else {
        unreachable!();
    };
    if signed.tx() != &expected {
        bail!("signed batch payload does not match its persisted request");
    }
    Ok(envelope.trie_hash())
}

fn validate_tempo_batch_envelope(
    envelope: &TempoTxEnvelope,
    sender: Address,
    chain: u64,
    calls: &[Call],
) -> Result<()> {
    let TempoTxEnvelope::AA(signed) = envelope else {
        bail!("recovered batch transaction is not a Tempo transaction");
    };
    if signed.recover_signer().wrap_err("recovered batch transaction has an invalid signature")?
        != sender
    {
        bail!("recovered batch transaction does not match its planned sender");
    }
    if signed.tx().chain_id != chain || signed.tx().calls != calls {
        bail!("recovered batch transaction does not match its planned operations");
    }
    Ok(())
}

pub(crate) fn remaining_unsigned_transactions_for_recovery<N: Network>(
    sequence: &ScriptSequenceKind<N>,
) -> Vec<SignerScope>
where
    N::TxEnvelope: for<'de> serde::Deserialize<'de> + serde::Serialize,
{
    sequence
        .sequences()
        .iter()
        .enumerate()
        .filter(|(sequence_index, _)| sequence.batch_attempt(*sequence_index).is_none())
        .flat_map(|(sequence_index, deployment)| {
            remaining_operation_indices(sequence, sequence_index).into_iter().filter_map(
                move |index| {
                    let tx = deployment.transactions[index].tx();
                    // A transaction saved for its owners is signed by their approvals.
                    (tx.is_unsigned()
                        && sequence.signed_payload(sequence_index, index).is_none()
                        && !deployment.awaiting_owners.iter().any(|entry| entry.index == index))
                    .then(|| SignerScope {
                        chain: deployment.chain,
                        sender: tx.from().expect("missing from"),
                    })
                },
            )
        })
        .collect()
}

/// Returns the operations of the sequence that are left to send or recover. From the first sequence
/// with a recorded revert on, the script never reached operations that were not yet submitted, so
/// only operations that were already submitted are left.
pub(crate) fn remaining_operation_indices<N: Network>(
    sequence: &ScriptSequenceKind<N>,
    sequence_index: usize,
) -> Vec<usize>
where
    N::TxEnvelope: for<'de> serde::Deserialize<'de> + serde::Serialize,
{
    let after_revert = sequence.sequences()[..=sequence_index]
        .iter()
        .any(|deployment| !deployment.reverted.is_empty());
    (0..sequence.sequences()[sequence_index].transactions.len())
        .filter(|&index| {
            !is_operation_completed(sequence, sequence_index, index)
                && (!after_revert || is_operation_submitted(sequence, sequence_index, index))
        })
        .collect()
}

/// Returns the error for operations that resume must not send: the script stops at a failed call,
/// so it never reached the operations without a submission in the first sequence with a recorded
/// revert or in a later one.
pub(crate) fn refused_after_revert<N: Network>(
    sequence: &ScriptSequenceKind<N>,
) -> Option<eyre::Report>
where
    N::TxEnvelope: for<'de> serde::Deserialize<'de> + serde::Serialize,
{
    let reverted =
        sequence.sequences().iter().position(|deployment| !deployment.reverted.is_empty())?;
    let refused = (reverted..sequence.sequences().len()).any(|index| {
        (0..sequence.sequences()[index].transactions.len()).any(|operation| {
            !is_operation_completed(sequence, index, operation)
                && !is_operation_submitted(sequence, index, operation)
        })
    });
    refused.then(|| {
        sequence.label_error(
            reverted,
            eyre::eyre!(
                "transaction {} reverted, so the script would not have sent the operations after it; resume will not send them. Pass `--broadcast --start-fresh` to archive this broadcast and run the script again",
                sequence.sequences()[reverted].reverted.iter().format(", ")
            ),
        )
    })
}

/// Returns true if the operation has a receipt or a recorded revert for its own hash.
fn is_operation_completed<N: Network>(
    sequence: &ScriptSequenceKind<N>,
    sequence_index: usize,
    index: usize,
) -> bool
where
    N::TxEnvelope: for<'de> serde::Deserialize<'de> + serde::Serialize,
{
    let deployment = &sequence.sequences()[sequence_index];
    let transaction = &deployment.transactions[index];
    let hash = sequence
        .signed_payload(sequence_index, index)
        .map(|signed| signed.hash)
        .or_else(|| match sequence.delegated_status(sequence_index, index) {
            Some(DelegatedStatus::Pending { hash }) => Some(hash),
            _ => None,
        })
        .or(transaction.hash)
        .or_else(|| match transaction.tx() {
            TransactionMaybeSigned::Signed { tx, .. } => Some(tx.trie_hash()),
            TransactionMaybeSigned::Unsigned(_) => None,
        });
    hash.is_some_and(|hash| {
        deployment.reverted.contains(&hash)
            || deployment.receipts.iter().any(|receipt| receipt.transaction_hash() == hash)
    })
}

/// Returns true if the operation was already submitted, or may have been: it has a recorded hash or
/// a saved signed or delegated attempt.
fn is_operation_submitted<N: Network>(
    sequence: &ScriptSequenceKind<N>,
    sequence_index: usize,
    index: usize,
) -> bool
where
    N::TxEnvelope: for<'de> serde::Deserialize<'de> + serde::Serialize,
{
    sequence.sequences()[sequence_index].transactions[index].hash.is_some()
        || sequence.signed_payload(sequence_index, index).is_some()
        || sequence.delegated_status(sequence_index, index).is_some()
}

fn remaining_sender_addresses<N: Network>(sequence: &ScriptSequenceKind<N>) -> AddressHashSet
where
    N::TxEnvelope: for<'de> serde::Deserialize<'de> + serde::Serialize,
{
    sequence
        .sequences()
        .iter()
        .enumerate()
        .flat_map(|(sequence_index, deployment)| {
            remaining_operation_indices(sequence, sequence_index)
                .into_iter()
                .filter_map(|index| deployment.transactions[index].tx().from())
        })
        .collect()
}

/// Rejects preparing new transactions without the Tempo sponsor recorded when the deployment was
/// created, so that resume never changes who pays.
fn ensure_recorded_sponsor(recorded: Option<Address>, current: Option<Address>) -> Result<()> {
    if let Some(recorded) = recorded
        && current != Some(recorded)
    {
        eyre::bail!(
            "this deployment is sponsored by {recorded}; pass `--tempo.sponsor {recorded}` with `--tempo.sponsor-signer` or `--tempo.sponsor-sig` to prepare its remaining transactions"
        );
    }
    Ok(())
}

const fn should_broadcast_sequentially(
    estimate_via_rpc: bool,
    slow: bool,
    required_signers: usize,
    ordering_senders: usize,
    batch_supported: bool,
) -> bool {
    estimate_via_rpc || slow || required_signers == 0 || ordering_senders != 1 || !batch_supported
}

/// Fees chosen once per sequence for its remaining unsigned operations.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FeePlan {
    /// Every remaining operation already has a signed payload, so no fees are set.
    PreSigned,
    /// Legacy transactions pay this gas price.
    Legacy(u128),
    /// EIP-1559 transactions pay these fees.
    Eip1559(Eip1559Estimation),
}

impl FeePlan {
    /// Sets the planned fees on an unsigned operation.
    ///
    /// # Panics
    ///
    /// Panics for `FeePlan::PreSigned`, which has no unsigned operation to price.
    fn apply<N: Network>(self, tx: &mut N::TransactionRequest) {
        match self {
            Self::Legacy(gas_price) => tx.set_gas_price(gas_price),
            Self::Eip1559(fees) => {
                tx.set_max_priority_fee_per_gas(fees.max_priority_fee_per_gas);
                tx.set_max_fee_per_gas(fees.max_fee_per_gas);
            }
            Self::PreSigned => unreachable!("pre-signed operations are not priced"),
        }
    }
}

/// Represents how to send _all_ transactions
pub enum SendTransactionsKind<N: Network> {
    /// Send via `eth_sendTransaction` and rely on the  `from` address being unlocked.
    Unlocked(AddressHashSet),
    /// Send a signed transaction via `eth_sendRawTransaction`, or via browser
    Raw {
        eth_wallets: AddressHashMap<EthereumWallet>,
        browser: Option<BrowserSigner<N>>,
        access_keys: HashMap<SignerScope, TempoAccountsWallet>,
        configurable_accounts: HashMap<SignerScope, ConfigurableAccountSigner>,
        offline_owners: HashMap<SignerScope, OfflineOwners>,
    },
}

impl<N: Network> SendTransactionsKind<N> {
    /// Returns the [`SendTransactionKind`] for the given address
    ///
    /// Returns an error if no matching signer is found or the address is not unlocked
    pub fn for_sender(
        &self,
        chain: u64,
        addr: &Address,
        tx: N::TransactionRequest,
    ) -> Result<SendTransactionKind<'_, N>> {
        match self {
            Self::Unlocked(unlocked) => {
                if !unlocked.contains(addr) {
                    bail!("Sender address {:?} is not unlocked", addr);
                }
                Ok(SendTransactionKind::Unlocked(tx))
            }
            Self::Raw {
                eth_wallets,
                browser,
                access_keys,
                configurable_accounts,
                offline_owners,
            } => {
                let scope = SignerScope::new(chain, *addr);
                if let Some(wallet) = access_keys.get(&scope) {
                    Ok(SendTransactionKind::AccessKey(tx, Box::new(wallet.clone())))
                } else if let Some(account) = configurable_accounts.get(&scope) {
                    Ok(SendTransactionKind::ConfigurableAccount(tx, account))
                } else if let Some(owners) = offline_owners.get(&scope) {
                    Ok(SendTransactionKind::OfflineOwners(tx, owners))
                } else if let Some(wallet) = eth_wallets.get(addr) {
                    Ok(SendTransactionKind::Raw(tx, wallet))
                } else if let Some(b) = browser
                    && b.address() == *addr
                {
                    Ok(SendTransactionKind::Browser(tx, b))
                } else {
                    bail!("No matching signer for {:?} found", addr);
                }
            }
        }
    }
}

/// State after we have bundled all
/// [`TransactionWithMetadata`] objects into a single [`ScriptSequenceKind`] object containing one
/// or more script sequences.
pub struct BundledState<FEN: FoundryEvmNetwork> {
    pub args: ScriptArgs,
    pub script_config: ScriptConfig<FEN>,
    pub script_wallets: Wallets,
    pub browser_wallet: Option<BrowserSigner<FEN::Network>>,
    pub build_data: LinkedBuildData,
    pub sequence: ScriptSequenceKind<FEN::Network>,
    /// Error from the script run that `--resume` performed to collect missing signers.
    pub resume_script_error: Option<String>,
}

impl<FEN: FoundryEvmNetwork> BundledState<FEN> {
    pub async fn wait_for_pending(mut self) -> Result<Self> {
        let progress = ScriptProgress::default();
        let progress_ref = &progress;
        let config = &self.script_config.config;
        let submission_hashes = (0..self.sequence.sequences().len())
            .map(|sequence| {
                (
                    self.sequence.submission_hashes(sequence),
                    blocked_pending(self.sequence.sequences(), sequence),
                )
            })
            .collect::<Vec<_>>();
        let rpc_urls = (0..self.sequence.sequences().len())
            .map(|sequence| self.sequence.rpc_url(sequence).to_owned())
            .collect::<Vec<_>>();
        let rpc_urls = &rpc_urls;
        let futs = self
            .sequence
            .sequences_mut()
            .iter_mut()
            .zip(submission_hashes)
            .enumerate()
            .map(|(sequence_idx, (sequence, ((durable_hashes, replayable_hashes), blocked)))| async move {
                let rpc_url = &rpc_urls[sequence_idx];
                let provider =
                    Arc::new(ProviderBuilder::from_config_with_url(config, rpc_url)?.build()?);
                set_chain_poll_interval(&*provider, sequence.chain);
                progress_ref
                    .wait_for_pending(
                        sequence_idx,
                        sequence,
                        &provider,
                        self.script_config.config.transaction_timeout,
                        self.args.confirmations,
                        (&durable_hashes, &replayable_hashes),
                        &blocked,
                    )
                    .await
            })
            .collect::<Vec<_>>();

        let errors = join_all(futs)
            .await
            .into_iter()
            .enumerate()
            .filter_map(|(sequence_idx, result)| {
                result.err().map(|err| self.sequence.label_error(sequence_idx, err))
            })
            .collect::<Vec<_>>();

        self.sequence.save(true, false)?;

        if !errors.is_empty() {
            return Err(crate::joined(errors));
        }

        Ok(self)
    }

    /// Broadcasts transactions from all sequences.
    pub async fn broadcast(mut self) -> Result<BroadcastedState<FEN>> {
        let tempo = &self.script_config.tempo;
        let lane = !tempo.expiring_nonce && tempo.nonce_key.is_some_and(is_lane_nonce_key);
        if tempo.expiring_nonce || lane {
            reject_expiring_call_before_create(
                self.sequence.sequences(),
                lane,
                |sequence, index| !is_operation_submitted(&self.sequence, sequence, index),
            )?;
        }
        // Transactions saved for their owners are signed with their approvals before anything is
        // sent, and are sent in order below.
        owner_approvals::assemble(
            &mut self.sequence,
            &self.args.tempo_owner_signatures,
            &self.script_wallets,
            &self.script_config.tempo,
            &self.script_config.config,
        )
        .await?;
        // Only operations without a saved or delegated attempt are sponsored again.
        let needs_sponsorship =
            self.sequence.sequences().iter().enumerate().any(|(sequence_index, deployment)| {
                remaining_operation_indices(&self.sequence, sequence_index).into_iter().any(
                    |index| {
                        deployment.transactions[index].tx().is_unsigned()
                            && self.sequence.signed_payload(sequence_index, index).is_none()
                            && self.sequence.delegated_status(sequence_index, index).is_none()
                    },
                )
            });
        if needs_sponsorship {
            ensure_recorded_sponsor(self.sequence.sponsor(), self.script_config.tempo.sponsor)?;
        }
        let remaining_transactions = remaining_unsigned_transactions_for_recovery(&self.sequence);
        let ordering_addresses = remaining_sender_addresses(&self.sequence);
        let has_unprepared_transactions =
            self.sequence.sequences().iter().enumerate().any(|(sequence_index, _)| {
                remaining_operation_indices(&self.sequence, sequence_index)
                    .into_iter()
                    .any(|index| self.sequence.signed_payload(sequence_index, index).is_none())
            });
        let required_addresses =
            remaining_transactions.iter().map(|tx| tx.sender).collect::<AddressHashSet>();

        if required_addresses.contains(&Config::DEFAULT_SENDER) {
            eyre::bail!(
                "You seem to be using Foundry's default sender. Be sure to set your own --sender."
            );
        }

        let send_kind = if required_addresses.is_empty() {
            SendTransactionsKind::Raw {
                eth_wallets: AddressHashMap::default(),
                browser: None,
                access_keys: HashMap::default(),
                configurable_accounts: HashMap::default(),
                offline_owners: HashMap::default(),
            }
        } else if self.args.unlocked {
            SendTransactionsKind::Unlocked(required_addresses.clone())
        } else {
            let expected_session_sender = script_session_expected_sender_if_configured(
                &self.script_config.tempo,
                &required_addresses,
            )?;

            // For addresses without an explicit signer, try the Tempo Accounts store.
            let mut access_keys: HashMap<SignerScope, TempoAccountsWallet> = HashMap::default();
            if let Some(expected_session_sender) = expected_session_sender
                && let Some(session) =
                    self.script_config.tempo.session_signer_for_multi_wallet_any_chain(
                        &self.args.wallets,
                        Some(expected_session_sender),
                    )?
            {
                insert_session_access_key_for_remaining_transactions(
                    &mut access_keys,
                    session,
                    &remaining_transactions,
                )?;
            }

            let signers: Vec<Address> = self
                .script_wallets
                .signers()
                .map_err(|e| eyre::eyre!("{e}"))?
                .into_iter()
                .chain(self.browser_wallet.as_ref().map(|b| b.address()))
                .collect();

            let accounts_wallet = self
                .script_config
                .evm_opts
                .networks
                .is_tempo()
                .then(TempoAccountsWallet::try_from_default_store)
                .transpose()?
                .flatten();

            let mut missing_scopes = Vec::new();
            for tx in &remaining_transactions {
                let scope = *tx;
                if !signers.contains(&tx.sender) && !access_keys.contains_key(&scope) {
                    if let Some(wallet) = accounts_wallet.as_ref()
                        && wallet.has_account(tx.sender)?
                    {
                        access_keys.insert(scope, wallet.clone().with_chain_id(tx.chain));
                    } else {
                        missing_scopes.push(scope);
                    }
                }
            }
            missing_scopes.sort_unstable_by_key(|scope| (scope.chain, scope.sender));
            missing_scopes.dedup();

            // A sender without its own signer may be a configurable account whose owners are
            // among the wallets: they sign its transactions together. A sender with its own key
            // may be an upgraded EOA, whose root key no longer signs once it has owners.
            let wallet_signers = self
                .script_wallets
                .into_multi_wallet()
                .into_signers()?
                .into_values()
                .map(Arc::new)
                .collect::<Vec<_>>();
            let mut configurable_accounts = HashMap::default();
            let mut offline_owners = HashMap::default();
            if self.script_config.evm_opts.networks.is_tempo() {
                let tempo = &self.script_config.tempo;
                // `--tempo.configurable-account` and `--tempo.config` describe one account: a
                // sender with its own key that is not that account is only checked against the
                // chain, and signs with the owners among the wallets and `--tempo.owner`.
                let mut own_key_tempo = tempo.clone();
                own_key_tempo.configurable.account = None;
                own_key_tempo.configurable.config = None;
                let mut own_key_scopes = remaining_transactions
                    .iter()
                    .copied()
                    .filter(|scope| {
                        signers.contains(&scope.sender) && !access_keys.contains_key(scope)
                    })
                    .collect::<Vec<_>>();
                own_key_scopes.sort_unstable_by_key(|scope| (scope.chain, scope.sender));
                own_key_scopes.dedup();
                let candidates = std::mem::take(&mut missing_scopes)
                    .into_iter()
                    .map(|scope| (scope, true))
                    .chain(own_key_scopes.into_iter().map(|scope| (scope, false)));
                for (scope, missing) in candidates {
                    let rpc_url = (0..self.sequence.sequences().len())
                        .find(|&i| self.sequence.sequences()[i].chain == scope.chain)
                        .map(|i| self.sequence.rpc_url(i).to_owned());
                    let account = match rpc_url {
                        Some(rpc_url)
                            if tempo.configurable.account.is_none_or(|a| a == scope.sender) =>
                        {
                            let provider = ProviderBuilder::<TempoNetwork>::from_config_with_url(
                                &self.script_config.config,
                                &rpc_url,
                            )?
                            .build()?;
                            let explicit =
                                missing || tempo.configurable.account == Some(scope.sender);
                            // A sender with its own key signs with it unless the chain says it
                            // is a configurable account, such as an upgraded EOA.
                            let own_key_is_account = !explicit
                                && detect_configurable_account(
                                    &provider,
                                    scope.sender,
                                    &signers,
                                    None,
                                    false,
                                    BlockId::latest(),
                                )
                                .await?
                                .is_some();
                            if explicit || own_key_is_account {
                                let tempo = if explicit { tempo } else { &own_key_tempo };
                                tempo
                                    .configurable_account_owners(
                                        &provider,
                                        Some(scope.sender),
                                        None,
                                        &wallet_signers,
                                        BlockId::latest(),
                                    )
                                    .await?
                            } else {
                                None
                            }
                        }
                        _ => None,
                    };
                    // Owners that are not local approve the account's transactions elsewhere.
                    match account {
                        Some((account, config, keys)) => {
                            if select_owners(&config, |owner| {
                                keys.iter().any(|key| key.address() == *owner)
                            })
                            .is_ok()
                            {
                                configurable_accounts.insert(
                                    scope,
                                    ConfigurableAccountSigner::new(account, config, keys, "")?,
                                );
                            } else {
                                offline_owners
                                    .insert(scope, OfflineOwners { account, config, keys });
                            }
                        }
                        None if missing => missing_scopes.push(scope),
                        None => {}
                    }
                }
            }

            let mut missing_addresses =
                missing_scopes.iter().map(|scope| scope.sender).collect::<Vec<_>>();
            missing_addresses.sort_unstable();
            missing_addresses.dedup();

            if !missing_addresses.is_empty() {
                let mut message = format!(
                    "No associated wallet for addresses: {missing_addresses:?}. Unlocked wallets: {signers:?}"
                );
                if let Some(error) = &self.resume_script_error {
                    message = format!("{message}\n{}", resume_script_failure(error));
                }
                eyre::bail!(message);
            }

            // An owner key that a configurable account holds cannot also sign as a plain wallet
            // for a sender, which `for_sender` picks for a scope without another signer.
            let mut eth_wallets = AddressHashMap::<EthereumWallet>::default();
            for signer in wallet_signers {
                let address = signer.address();
                match Arc::into_inner(signer) {
                    Some(signer) => {
                        eth_wallets.insert(address, signer.into());
                    }
                    None if remaining_transactions.iter().any(|scope| {
                        scope.sender == address
                            && !access_keys.contains_key(scope)
                            && !configurable_accounts.contains_key(scope)
                            && !offline_owners.contains_key(scope)
                    }) =>
                    {
                        eyre::bail!(
                            "{address} signs both as a sender and as an owner of a Tempo \
                             configurable account in this script, which is not supported; \
                             broadcast them in separate scripts"
                        )
                    }
                    None => {}
                }
            }

            // Checked before any chain is sent to, with the nonce key that each transaction is
            // sent with: the one of the Tempo options, or else the planned one.
            let tempo = &self.script_config.tempo;
            let offline_nonce_keys = self
                .sequence
                .sequences()
                .iter()
                .enumerate()
                .flat_map(|(i, sequence)| {
                    remaining_operation_indices(&self.sequence, i).into_iter().filter_map(|index| {
                        match sequence.transactions[index].tx() {
                            TransactionMaybeSigned::Unsigned(tx)
                                if tx.from().is_some_and(|from| {
                                    offline_owners
                                        .contains_key(&SignerScope::new(sequence.chain, from))
                                }) =>
                            {
                                Some(tempo.nonce_key.or(tx.nonce_key()).unwrap_or_default())
                            }
                            _ => None,
                        }
                    })
                })
                .collect::<Vec<_>>();
            let expiring_nonce =
                tempo.expiring_nonce || offline_nonce_keys.contains(&TEMPO_EXPIRING_NONCE_KEY);
            if !offline_owners.is_empty() && (tempo.sponsor.is_some() || expiring_nonce) {
                bail!(
                    "the owners of a Tempo configurable account sender approve its transactions \
                     on other machines, so they cannot be sponsored with --tempo.sponsor or use \
                     the expiring nonce key (--tempo.expiring-nonce, --tempo.expires or \
                     --tempo.nonce-key {TEMPO_EXPIRING_NONCE_KEY:#x}), whose validity window is too \
                     short for them"
                );
            }
            // Their nonces are fixed and checked against the account's protocol nonce.
            if let Some(key) = offline_nonce_keys.iter().find(|key| !key.is_zero()) {
                bail!(
                    "the owners of a Tempo configurable account sender approve its transactions \
                     on other machines, so its transactions use the protocol nonce, not \
                     --tempo.nonce-key {key:#x}"
                );
            }

            SendTransactionsKind::Raw {
                eth_wallets,
                browser: self.browser_wallet,
                access_keys,
                configurable_accounts,
                offline_owners,
            }
        };
        if let Some(error) = &self.resume_script_error {
            sh_warn!("{}", resume_script_failure(error))?;
        }

        let tempo_sponsor = if has_unprepared_transactions {
            self.script_config.tempo.sponsor_config().await?.map(Arc::new)
        } else {
            None
        };
        if tempo_sponsor.is_some()
            && self.script_config.tempo.sponsor_sig.is_some()
            && remaining_transactions.len() > 1
        {
            eyre::bail!(
                "--tempo.sponsor-sig can only sponsor one remaining script transaction; use --tempo.sponsor-signer for multi-transaction scripts"
            );
        }

        let progress = ScriptProgress::default();

        for i in 0..self.sequence.sequences().len() {
            // In multichain runs, errors from a sequence are prefixed with its chain.
            let broadcast_sequence = async {
                let sequence_offset = operation_ordinal(self.sequence.sequences(), i, 0);
                let remaining_indices = remaining_operation_indices(&self.sequence, i);
                // Whether nothing was submitted on this chain before, in this run or an earlier
                // one, so that a rejection of the first send cannot depend on an earlier
                // transaction or an earlier attempt of it.
                let chain = self.sequence.sequences()[i].chain;
                let first_on_chain =
                    (0..=i).filter(|&s| self.sequence.sequences()[s].chain == chain).all(|s| {
                        (0..self.sequence.sequences()[s].transactions.len())
                            .all(|index| !is_operation_submitted(&self.sequence, s, index))
                    });
                // A transaction signed with its owners' approvals is recorded as a submission
                // attempt only when it is sent, in order.
                let signed_payloads = (0..self.sequence.sequences()[i].transactions.len())
                    .map(|index| match self.sequence.signed_payload(i, index) {
                        Some(signed) => Ok(Some((signed.payload.clone(), signed.hash))),
                        None if remaining_indices.contains(&index) => {
                            owner_approvals::approved_payload(&self.sequence.sequences()[i], index)
                        }
                        None => Ok(None),
                    })
                    .collect::<Result<Vec<_>>>()?;
                let rpc_url = self.sequence.rpc_url(i).to_owned();
                let mut sequence = self.sequence.sequences_mut().get_mut(i).unwrap();

                let provider = Arc::new(
                    ProviderBuilder::from_config_with_url(&self.script_config.config, &rpc_url)?
                        .build()?,
                );
                set_chain_poll_interval(&*provider, sequence.chain);
                let unlocked_submission_provider = Arc::new(
                    ProviderBuilder::from_config_with_url(&self.script_config.config, &rpc_url)?
                        .max_retry(0)
                        .build()?,
                );

                let seq_progress = progress.get_sequence_progress(i, sequence);

                if !remaining_indices.is_empty() {
                    let is_legacy = Chain::from(sequence.chain).is_legacy() || self.args.legacy;
                    // Make a one-time gas price estimation
                    let all_signed =
                        remaining_indices.iter().all(|index| signed_payloads[*index].is_some());
                    let fee_plan = match (
                        all_signed,
                        is_legacy,
                        self.args.with_gas_price,
                        self.args.priority_gas_price,
                    ) {
                        (true, _, _, _) => FeePlan::PreSigned,
                        (false, true, Some(gas_price), _) => FeePlan::Legacy(gas_price.to()),
                        (false, true, None, _) => FeePlan::Legacy(provider.get_gas_price().await?),
                        (false, false, Some(max_fee_per_gas), Some(max_priority_fee_per_gas)) => {
                            let max_fee: u128 = max_fee_per_gas.to();
                            let max_priority: u128 = max_priority_fee_per_gas.to();
                            if max_priority > max_fee {
                                eyre::bail!(
                                    "--priority-gas-price ({max_priority}) cannot be higher than --with-gas-price ({max_fee})"
                                );
                            }
                            FeePlan::Eip1559(Eip1559Estimation {
                                max_fee_per_gas: max_fee,
                                max_priority_fee_per_gas: max_priority,
                            })
                        }
                        (false, false, _, _) => {
                            let fee_estimate = self.script_config.config.eip1559_fee_estimate;
                            let mut fees = estimate_eip1559_fees(&provider, fee_estimate)
                            .await
                            .wrap_err("Failed to estimate EIP1559 fees. This chain might not support EIP1559, try adding --legacy to your command.")?;
                            let tempo = self.script_config.evm_opts.networks.is_tempo();
                            if tempo {
                                fees = fees.for_tempo(fee_estimate);
                            }

                            // Browser wallets may suggest their own tip; query it best-effort,
                            // unless the preset sends no tip on Tempo.
                            let browser_suggested_tip = if matches!(
                                &send_kind,
                                SendTransactionsKind::Raw { browser: Some(_), .. }
                            ) && (!tempo
                                || fee_estimate == Eip1559FeeEstimatePreset::Aggressive)
                            {
                                provider.get_max_priority_fee_per_gas().await.ok()
                            } else {
                                None
                            };

                            let fees = resolve_broadcast_eip1559_fees(
                                fees,
                                self.args.with_gas_price.map(|p| p.to()),
                                self.args.priority_gas_price.map(|p| p.to()),
                                browser_suggested_tip,
                            )?;

                            FeePlan::Eip1559(fees.estimation())
                        }
                    };

                    // TIP-1106: from T12 the nonce of an expiring nonce transaction is an opaque
                    // discriminator. Each transaction gets its ordinal in the complete script plan,
                    // which is monotonic and stable across `--resume`, so that
                    // otherwise identical transactions keep distinct signing and replay
                    // hashes. Earlier hardforks only accept 0, which is also the
                    // fallback when the hardfork cannot be determined.
                    let tempo_hardfork = if self.script_config.evm_opts.networks.is_tempo() {
                        active_tempo_hardfork(provider.as_ref()).await.ok()
                    } else {
                        None
                    };
                    let expiring_nonce_discriminators = self.script_config.tempo.expiring_nonce
                        && tempo_hardfork.is_some_and(|fork| fork >= TempoHardfork::T12);
                    // The hardfork also caps gas estimate margins on chains whose schedule is
                    // unknown, such as local and development Tempo nodes.
                    let reported_hardfork = tempo_hardfork.map(FoundryHardfork::from);

                    // Iterate through transactions, matching the `from` field with the associated
                    // wallet. Then send the transaction. Panics if we find a unknown `from`
                    let sequence_chain = sequence.chain;
                    // The planned nonces count the protocol nonce, which a 2D nonce lane does not
                    // use: each sender's lane nonce is read once and assigned in order, after the
                    // lane nonces of transactions signed earlier that may not have landed yet. A
                    // lane nonce used twice is rejected before anything is sent.
                    let mut lane_nonces = HashMap::<(Address, U256), u64>::default();
                    let mut used_lane_nonces = HashSet::<(Address, U256, u64)>::default();
                    let mut transactions = Vec::with_capacity(remaining_indices.len());
                    for index in remaining_indices {
                        let tx_with_metadata = &sequence.transactions[index];
                        let is_fixed_gas_limit = tx_with_metadata.is_fixed_gas_limit;

                        let signed = match (&signed_payloads[index], tx_with_metadata.tx()) {
                            (Some((payload, _)), _) => Some(
                                <FEN::Network as Network>::TxEnvelope::decode_2718_exact(payload)?,
                            ),
                            (None, TransactionMaybeSigned::Signed { tx, .. }) => Some(tx.clone()),
                            (None, TransactionMaybeSigned::Unsigned(_)) => None,
                        };
                        if let Some(signed) = signed
                            && let Some(from) = tx_with_metadata.tx().from()
                            && let request =
                                <<FEN::Network as Network>::TransactionRequest as From<
                                    <FEN::Network as Network>::TxEnvelope,
                                >>::from(signed)
                            && let Some(key) = request.nonce_key()
                            && is_lane_nonce_key(key)
                        {
                            let nonce = request.nonce().unwrap_or_default();
                            if !used_lane_nonces.insert((from, key, nonce)) {
                                bail!(
                                    "transaction {index} reuses nonce {nonce} of Tempo nonce key {key} from {from}, which an earlier transaction of this script already uses"
                                );
                            }
                            let next = nonce + 1;
                            lane_nonces
                                .entry((from, key))
                                .and_modify(|nonce| *nonce = (*nonce).max(next))
                                .or_insert(next);
                        }

                        let kind = match (&signed_payloads[index], tx_with_metadata.tx().clone()) {
                            (Some((payload, hash)), _) => {
                                SendTransactionKind::PreparedRaw(payload.clone(), *hash)
                            }
                            (None, TransactionMaybeSigned::Signed { tx, .. }) => {
                                if tempo_sponsor.is_some() {
                                    eyre::bail!(
                                        "cannot attach Tempo sponsor signature to an already signed script transaction"
                                    );
                                }
                                SendTransactionKind::Signed(tx)
                            }
                            (None, TransactionMaybeSigned::Unsigned(mut tx)) => {
                                let from = tx.from().expect("No sender for onchain transaction!");

                                tx.set_chain_id(sequence_chain);

                                // Set TxKind::Create explicitly to satisfy `check_reqd_fields` in
                                // alloy
                                if tx.kind().is_none() {
                                    tx.set_create();
                                }

                                fee_plan.apply::<FEN::Network>(&mut tx);

                                // `vm.attachBlob` transactions also need a blob fee.
                                if tx.blob_sidecar().is_some()
                                    && tx.max_fee_per_blob_gas().is_none()
                                {
                                    tx.set_max_fee_per_blob_gas(
                                        provider.get_blob_base_fee().await?,
                                    );
                                }

                                self.script_config.tempo.apply::<FEN::Network>(
                                    &mut tx,
                                    expiring_nonce_discriminators
                                        .then_some((sequence_offset + index) as u64),
                                );
                                if let Some(key) = tx.nonce_key()
                                    && is_lane_nonce_key(key)
                                {
                                    let next = match lane_nonces.entry((from, key)) {
                                        Entry::Occupied(entry) => entry.into_mut(),
                                        Entry::Vacant(entry) => entry.insert(
                                            lane_nonce(provider.as_ref(), from, key).await?,
                                        ),
                                    };
                                    tx.set_nonce(*next);
                                    used_lane_nonces.insert((from, key, *next));
                                    *next += 1;
                                }

                                send_kind.for_sender(sequence_chain, &from, tx)?
                            }
                        };
                        transactions.push((kind, is_fixed_gas_limit, index));
                    }
                    // The transactions saved for owners on other machines are checked and their
                    // gas limits fixed before anything is sent, and nothing is sent from the
                    // first of them.
                    let awaiting_owners = owner_approvals::prepare(
                        &self.sequence,
                        i,
                        &provider,
                        &transactions,
                        self.args.gas_estimate_multiplier,
                        reported_hardfork,
                    )
                    .await?;
                    sequence = self.sequence.sequences_mut().get_mut(i).unwrap();
                    let offline = transactions
                        .iter()
                        .position(|(kind, ..)| {
                            matches!(kind, SendTransactionKind::OfflineOwners(..))
                        })
                        .unwrap_or(transactions.len());
                    let transactions = &transactions[..offline];

                    let estimate_via_rpc = self.args.skip_simulation
                        || if self.script_config.evm_opts.networks.is_tempo() {
                            tempo_needs_rpc_estimate(
                                transactions,
                                tempo_sponsor.is_some(),
                                self.script_config.hardfork,
                                tempo_hardfork,
                            )
                        } else {
                            has_different_gas_calc(sequence.chain)
                        };

                    // We only wait for a transaction receipt before sending the next transaction,
                    // if there is more than one signer. There would be no way of assuring their
                    // order otherwise.
                    // Or if the chain does not support batched transactions (eg. Arbitrum).
                    // Or if we need to invoke eth_estimateGas before sending transactions.
                    let sequential_broadcast = should_broadcast_sequentially(
                        estimate_via_rpc,
                        self.args.slow,
                        required_addresses.len(),
                        ordering_addresses.len(),
                        has_batch_support(sequence.chain),
                    ) || transactions.iter().any(|(kind, _, _)| {
                        matches!(
                            kind,
                            SendTransactionKind::Browser(..) | SendTransactionKind::Unlocked(..)
                        )
                    });

                    // We send transactions and wait for receipts in batches of 100, since some
                    // networks cannot handle more than that.
                    let batch_size = if sequential_broadcast { 1 } else { 100 };
                    // A Tempo transaction is signed and sent only once the node accepted the
                    // previous one, so a rejection leaves none of the sender's later nonces in a
                    // pool behind the gap, where they would run once it is filled, and leaves
                    // them unsigned for `--resume`. Other batches are signed before any of them
                    // is sent, and sent all at once.
                    let ordered = self.script_config.evm_opts.networks.is_tempo();

                    for (batch_number, batch) in transactions.chunks(batch_size).enumerate() {
                        seq_progress.inner.write().set_status(&format!(
                            "Sending transactions [{} - {}]",
                            batch_number * batch_size,
                            batch_number * batch_size + std::cmp::min(batch_size, batch.len()) - 1
                        ));

                        // Each fee payer's stored fee token is read once per batch, so a change
                        // confirmed before the next batch is picked up. A transaction that sets
                        // its sender's fee token is sent in a batch of its own.
                        let mut fee_tokens = StoredFeeTokens::default();
                        let mut unsent = batch.iter();
                        let mut buffer = FuturesUnordered::new();
                        let mut fail_fast_index = None;
                        'send: loop {
                            let mut prepared = Vec::new();
                            while (!ordered || buffer.is_empty() && prepared.is_empty())
                                && let Some((kind, is_fixed_gas_limit, index)) = unsent.next()
                            {
                                // A pending operation can be confirmed while waiting on an earlier
                                // batch.
                                if is_operation_completed(&self.sequence, i, *index) {
                                    continue;
                                }
                                kind.validate_expiring_create_nonce(
                                    &provider,
                                    &self.sequence.sequences()[i].transactions[*index],
                                )
                                .await?;
                                let mut kind = kind
                                    .clone()
                                    .prepare_for_durable_send(
                                        &provider,
                                        sequential_broadcast,
                                        *is_fixed_gas_limit,
                                        estimate_via_rpc,
                                        self.args.gas_estimate_multiplier,
                                        reported_hardfork,
                                        tempo_sponsor.as_deref(),
                                        &mut fee_tokens,
                                    )
                                    .await?;
                                if let PreparedTransaction::Raw(payload, hash) = &mut kind {
                                    *hash = self.sequence.persist_signed_payload(
                                        i,
                                        *index,
                                        payload.clone(),
                                        tempo_hardfork
                                            .is_none_or(|fork| fork >= TempoHardfork::T1B),
                                    )?;
                                }
                                prepared.push((kind, *index));
                            }

                            if batch_number == 0 && first_on_chain && fail_fast_index.is_none() {
                                fail_fast_index = prepared.first().map(|(_, index)| *index);
                            }
                            for (kind, index) in prepared {
                                if let Some(request) = kind.delegated_request() {
                                    kind.validate_delegated_submission()?;
                                    self.sequence.persist_delegated_request(
                                        i,
                                        index,
                                        request.clone(),
                                    )?;
                                }
                                let provider = if matches!(kind, PreparedTransaction::Unlocked(_)) {
                                    unlocked_submission_provider.clone()
                                } else {
                                    provider.clone()
                                };
                                let mut pending = async move {
                                    let res = kind.clone().send(provider).await;
                                    (res, kind, 0, None, index)
                                }
                                .boxed();
                                if let Some(result) = pending.as_mut().now_or_never() {
                                    buffer.push(futures::future::ready(result).boxed());
                                } else {
                                    buffer.push(pending);
                                }
                            }

                            let Some((mut res, kind, attempt, original_res, index)) =
                                buffer.next().await
                            else {
                                break;
                            };
                            if res.is_err()
                                && let PreparedTransaction::Raw(_, hash) = kind
                                && provider
                                    .get_transaction_by_hash(hash)
                                    .await
                                    .is_ok_and(|transaction| transaction.is_some())
                            {
                                res = Ok(hash);
                            }
                            if kind.delegated_request().is_some()
                                && let Err(error) = res
                            {
                                if kind.is_definite_non_submission(&error) {
                                    self.sequence.clear_delegated_request(i, index)?;
                                    return Err(error);
                                }
                                self.sequence.persist_delegated_status(
                                    i,
                                    index,
                                    DelegatedStatus::OutcomeUnknown,
                                )?;
                                bail!(
                                    "submission outcome for delegated operation {index} is unknown; refusing to risk a duplicate transaction"
                                );
                            }
                            // A JSON-RPC error response to the first send of the first transaction
                            // on a chain means the node rejected the payload itself, for example
                            // for a gas limit above the chain's cap, so resending it fails again.
                            // Any other rejection may depend on an earlier transaction the node
                            // has not caught up with, such as a pool's in-flight limit for an
                            // EIP-7702 delegated sender, or on an earlier attempt of this one that
                            // landed, so it is retried. The transport retries errors it classifies
                            // as transient itself and reports exhausted retries as transport
                            // errors.
                            if attempt <= 3
                                && let Err(error) = &res
                                && (attempt > 0
                                    || Some(index) != fail_fast_index
                                    || !matches!(
                                        error.downcast_ref::<TransportError>(),
                                        Some(RpcError::ErrorResp(_))
                                    ))
                            {
                                // Try to resubmit the transaction
                                let provider = provider.clone();
                                let progress = seq_progress.inner.clone();
                                buffer.push(Box::pin(async move {
                                    debug!(err=?res, ?attempt, "retrying transaction ");
                                    let attempt = attempt + 1;
                                    progress.write().set_status(&format!(
                                        "retrying transaction {res:?} (attempt {attempt})"
                                    ));
                                    tokio::time::sleep(Duration::from_millis(1000 * attempt)).await;
                                    let r = kind.clone().send(provider).await;
                                    (r, kind, attempt, original_res.or(Some(res)), index)
                                }));

                                continue 'send;
                            }

                            if ordered && res.is_err() {
                                let not_sent = transactions
                                    .iter()
                                    .map(|(_, _, other)| *other)
                                    .filter(|&other| other > index)
                                    .collect::<Vec<_>>();
                                if !not_sent.is_empty() {
                                    sh_warn!(
                                        "Transactions {} on chain {sequence_chain} were not sent after transaction {index} failed. Add `--resume` to your command to retry transaction {index} and send them.",
                                        not_sent.iter().format(", ")
                                    )?;
                                }
                            }

                            // Preserve the original error if any
                            let tx_hash = res.wrap_err_with(|| {
                                    if let Some(original_res) = original_res {
                                        format!(
                                            "Failed to send transaction after {attempt} attempts {original_res:?}"
                                        )
                                    } else {
                                        "Failed to send transaction".to_string()
                                    }
                                })?;
                            if let PreparedTransaction::Raw(_, expected) = kind
                                && expected != tx_hash
                            {
                                bail!("RPC returned hash {tx_hash} for signed payload {expected}");
                            }
                            if kind.delegated_request().is_some() {
                                self.sequence.persist_delegated_status(
                                    i,
                                    index,
                                    DelegatedStatus::Pending { hash: tx_hash },
                                )?;
                            }
                            sequence = self.sequence.sequences_mut().get_mut(i).unwrap();
                            sequence.add_pending(index, tx_hash);

                            // Checkpoint save
                            self.sequence.save(true, false)?;

                            seq_progress.inner.write().tx_sent(tx_hash);
                        }

                        // Checkpoint save
                        self.sequence.save(true, false)?;
                        let (durable_hashes, replayable_hashes) =
                            self.sequence.submission_hashes(i);
                        let blocked = blocked_pending(self.sequence.sequences(), i);
                        sequence = self.sequence.sequences_mut().get_mut(i).unwrap();

                        let result = progress
                            .wait_for_pending(
                                i,
                                sequence,
                                &provider,
                                self.script_config.config.transaction_timeout,
                                self.args.confirmations,
                                (&durable_hashes, &replayable_hashes),
                                &blocked,
                            )
                            .await;
                        // Checkpoint save, including reverts recorded before a failure.
                        self.sequence.save(true, false)?;
                        result?;
                        self.sequence.ensure_delegated_outcomes_known(i)?;
                        sequence = self.sequence.sequences_mut().get_mut(i).unwrap();
                    }

                    if !awaiting_owners.is_empty() {
                        seq_progress.inner.write().set_status("Awaiting owner approvals");
                        seq_progress.inner.write().finish();
                        owner_approvals::export(&mut self.sequence, i, &provider, awaiting_owners)
                            .await?;
                        return Ok(true);
                    }
                }

                let (total_gas, avg_gas_price, total_paid) = fee_totals(
                    sequence.receipts.iter().map(|r| (r.gas_used(), r.effective_gas_price())),
                );
                let paid = format_units(total_paid, 18).unwrap_or_else(|_| "N/A".to_string());
                let avg_gas_price = avg_gas_price
                    .and_then(|avg| format_units(avg, 9).ok())
                    .unwrap_or_else(|| "N/A".to_string());

                let token_symbol = NamedChain::try_from(sequence.chain)
                    .unwrap_or_default()
                    .native_currency_symbol()
                    .unwrap_or("ETH");
                // Reverted transactions have no stored receipt, so their fees are not included.
                let excluded = match sequence.reverted.len() {
                    0 => String::new(),
                    1 => ", excluding 1 reverted transaction".to_string(),
                    n => format!(", excluding {n} reverted transactions"),
                };
                seq_progress.inner.write().set_status(&format!(
                    "Total Paid: {} {} ({} gas * avg {} gwei{excluded})\n",
                    paid.trim_end_matches('0'),
                    token_symbol,
                    total_gas,
                    avg_gas_price.trim_end_matches('0').trim_end_matches('.')
                ));
                seq_progress.inner.write().finish();
                Ok::<_, eyre::Report>(false)
            };
            // Later operations wait for the transactions saved for their owners.
            if broadcast_sequence.await.map_err(|err| self.sequence.label_error(i, err))? {
                return Ok(BroadcastedState {
                    args: self.args,
                    script_config: self.script_config,
                    build_data: self.build_data,
                    sequence: self.sequence,
                });
            }
        }

        // Submitted operations can lack a receipt when the endpoint stopped returning them.
        let unresolved = self
            .sequence
            .sequences()
            .iter()
            .enumerate()
            .filter_map(|(i, deployment)| {
                let hashes = remaining_operation_indices(&self.sequence, i)
                    .into_iter()
                    .filter_map(|index| deployment.transactions[index].hash)
                    .collect::<Vec<_>>();
                (!hashes.is_empty())
                    .then(|| format!("chain {}: {}", deployment.chain, hashes.iter().format(", ")))
            })
            .collect::<Vec<_>>();
        // Saved attempts after a recorded revert are recovered above, but the new work is refused
        // once they are resolved. Until then, the warning below points to `--resume`.
        if unresolved.is_empty()
            && let Some(err) = refused_after_revert(&self.sequence)
        {
            return Err(err);
        }
        if !shell::is_json() {
            sh_println!("\n\n==========================")?;
        }
        // Resume skips recorded reverts, so completing the remaining work is not a success.
        let reverted = self
            .sequence
            .sequences()
            .iter()
            .filter(|deployment| !deployment.reverted.is_empty())
            .map(|deployment| {
                format!("chain {}: {}", deployment.chain, deployment.reverted.iter().format(", "))
            })
            .collect::<Vec<_>>();
        if !unresolved.is_empty() {
            sh_warn!(
                "ONCHAIN EXECUTION INCOMPLETE: submitted transactions have no receipt:\n{}\nAdd `--resume` to your command to check them again and replay dropped signed transactions.",
                unresolved.join("\n")
            )?;
        } else if !reverted.is_empty() {
            sh_warn!(
                "ONCHAIN EXECUTION COMPLETE WITH REVERTED TRANSACTIONS:\n{}",
                reverted.join("\n")
            )?;
        } else if !shell::is_json() {
            sh_println!("\nONCHAIN EXECUTION COMPLETE & SUCCESSFUL.")?;
        }

        Ok(BroadcastedState {
            args: self.args,
            script_config: self.script_config,
            build_data: self.build_data,
            sequence: self.sequence,
        })
    }

    pub async fn verify_preflight_check(&self) -> Result<()> {
        if self.args.verify_external && self.script_config.config.offline {
            bail!("External contract verification is unavailable in offline mode");
        }

        for sequence in self.sequence.sequences() {
            let chain: Chain = sequence.chain.into();
            // Resolve the API key: CLI arg first, then per-chain config, then global fallback.
            let etherscan_key = self
                .script_config
                .config
                .get_etherscan_api_key(Some(chain))
                .or_else(|| self.script_config.config.etherscan_api_key.clone());
            let api_key =
                self.args.verifier.resolve_api_key(etherscan_key.as_deref()).map(str::to_owned);
            let has_url = self.args.verifier.verifier_url.is_some();
            let is_explicit = self.args.verifier.is_explicitly_set();
            // Presence check: use the fully-resolved provider type so that implicit Etherscan
            // selection (key from env/config, no explicit --verifier flag) is validated too.
            self.args
                .verifier
                .resolve(api_key.as_deref(), Some(chain))
                .client(api_key.as_deref(), Some(chain), has_url, is_explicit)
                .wrap_err_with(|| {
                    format!("Verification preflight check failed for chain {}", sequence.chain)
                })?;
            // Connectivity check: validates credentials are actually accepted by the verifier.
            self.args
                .verifier
                .check_credentials(api_key.as_deref(), chain, &self.script_config.config)
                .await
                .wrap_err_with(|| {
                    format!("Verification preflight check failed for chain {}", sequence.chain)
                })?;
        }

        Ok(())
    }
}

impl BundledState<TempoEvmNetwork> {
    /// Broadcasts all transactions as a single Tempo batch transaction (type 0x76).
    ///
    /// This method collects all individual transactions from the script and combines them
    /// into a single batch transaction for atomic execution on Tempo.
    pub async fn broadcast_batch(mut self) -> Result<BroadcastedState<TempoEvmNetwork>> {
        // Batch mode only supports single chain for now
        if self.sequence.sequences().len() != 1 {
            bail!(
                "--batch mode only supports single-chain scripts. \
                 Use --multi without --batch for multi-chain."
            );
        }

        let batch_resolution = if let Some(hash) = self.args.resume_tx_hash {
            self.sequence
                .restore_delegated_pending(DelegatedResolution::new(
                    self.args.resume_attempt,
                    Some(hash),
                    false,
                )?)?
                .map(|(_, _, attempt, hash)| (attempt, hash))
        } else {
            None
        };
        let mut recovered_batch = self
            .sequence
            .batch_attempt(0)
            .map(|(first, attempt, kind)| (first, attempt, kind.clone()));

        let sequence = self.sequence.sequences().first().unwrap();
        let total_transactions = sequence.transactions.len();
        let completed_prefix = completed_transaction_prefix(sequence)?;
        let batch_start =
            recovered_batch.as_ref().map(|(first, _, _)| *first).unwrap_or(completed_prefix);

        if batch_start == total_transactions {
            sh_println!("No transactions to broadcast in batch mode.")?;
            return Ok(BroadcastedState {
                args: self.args,
                script_config: self.script_config,
                build_data: self.build_data,
                sequence: self.sequence,
            });
        }

        // Reject pre-signed transactions: a batch is a single atomic tx from one sender,
        // so any tx already signed by another key would silently be re-attributed.
        if let Some((idx, _)) =
            sequence.transactions().enumerate().find(|(_, tx)| !tx.is_unsigned())
        {
            bail!(
                "--batch cannot include pre-signed transactions (found at position {}); \
                 batch mode signs a single atomic transaction from one sender.",
                idx + 1
            );
        }

        // Collect sender addresses - batch mode requires single sender
        let senders: AddressHashSet = sequence
            .transactions()
            .skip(batch_start)
            .filter(|tx| tx.is_unsigned())
            .filter_map(|tx| tx.from())
            .collect();

        if senders.len() != 1 {
            bail!(
                "--batch mode requires all transactions to have the same sender. \
                 Found {} unique senders: {:?}",
                senders.len(),
                senders
            );
        }

        let sender = *senders.iter().next().unwrap();
        let chain_id = sequence.chain;
        let calls = tempo_batch_calls(sequence, batch_start)?;
        if let Some((_, _, kind)) = &recovered_batch {
            match kind {
                AttemptKind::Signed { request: Some(request), payload } => {
                    let hash = validate_tempo_batch_payload(
                        request,
                        &payload.payload,
                        sender,
                        chain_id,
                        &calls,
                    )?;
                    if hash != payload.hash {
                        bail!("recovery plan batch payload does not match its hash");
                    }
                }
                AttemptKind::Delegated { request, .. } => {
                    validate_tempo_batch_request(request, sender, chain_id, &calls)?;
                }
                AttemptKind::Legacy { .. } => {}
                AttemptKind::Signed { request: None, .. } => {
                    bail!("recovery plan batch payload has no persisted request");
                }
            }
        }

        let rpc_url = self.sequence.rpc_url(0).to_owned();
        if let Some((attempt_id, hash)) = batch_resolution {
            let provider = ProviderBuilder::<TempoNetwork>::from_config_with_url(
                &self.script_config.config,
                &rpc_url,
            )?
            .build()?;
            let transaction = provider
                .get_transaction_by_hash(hash)
                .await?
                .context("resolved transaction is not available from the recovery endpoint")?;
            self.sequence.resolve_delegated_hash(attempt_id, hash, &transaction)?;
            recovered_batch = self
                .sequence
                .batch_attempt(0)
                .map(|(first, attempt, kind)| (first, attempt, kind.clone()));
        }

        let recovered_hash = recovered_batch.as_ref().and_then(|(_, _, kind)| match kind {
            AttemptKind::Signed { payload, .. } => Some(payload.hash),
            AttemptKind::Delegated { status: DelegatedStatus::Pending { hash }, .. }
            | AttemptKind::Legacy { hash } => Some(*hash),
            AttemptKind::Delegated { .. } => None,
        });
        if completed_prefix == total_transactions
            || recovered_hash
                .is_some_and(|hash| self.sequence.sequences()[0].reverted.contains(&hash))
        {
            sh_println!("No transactions to broadcast in batch mode.")?;
            return Ok(BroadcastedState {
                args: self.args,
                script_config: self.script_config,
                build_data: self.build_data,
                sequence: self.sequence,
            });
        }

        if matches!(
            recovered_batch,
            Some((_, _, AttemptKind::Delegated { status: DelegatedStatus::OutcomeUnknown, .. }))
        ) {
            bail!(
                "submission outcome for delegated Tempo batch is unknown; refusing to risk a duplicate transaction"
            );
        }

        let sequence = self.sequence.sequences_mut().get_mut(0).unwrap();

        if sender == Config::DEFAULT_SENDER {
            bail!(
                "You seem to be using Foundry's default sender. Be sure to set your own --sender."
            );
        }

        let provider = Arc::new(
            ProviderBuilder::<TempoNetwork>::from_config_with_url(
                &self.script_config.config,
                &rpc_url,
            )?
            .build()?,
        );

        if let Some((_, _, AttemptKind::Legacy { hash })) = &recovered_batch {
            let transaction = provider
                .get_transaction_by_hash(*hash)
                .await?
                .context("legacy batch transaction is not available for validation")?;
            if transaction.tx_hash() != *hash {
                bail!("legacy batch endpoint returned a transaction with the wrong hash");
            }
            validate_tempo_batch_envelope(transaction.as_ref(), sender, chain_id, &calls)?;
        }

        // Resume detection happens before signer resolution, gas estimation, and sponsor attachment
        // so that recovering an already-submitted batch tx never requires the original
        // signer/sponsor or a fresh estimate.
        if recovered_batch.is_none()
            && (!sequence.pending.is_empty()
                || sequence.transactions.iter().skip(batch_start).any(|tx| tx.hash.is_some()))
        {
            bail!("batch progress exists without a durable submission attempt");
        }

        if let Some(hash) = recovered_hash {
            let mut changed = false;
            for tx in sequence.transactions.iter_mut().skip(batch_start) {
                if tx.hash != Some(hash) {
                    tx.hash = Some(hash);
                    changed = true;
                }
            }
            if !sequence.receipts.iter().any(|receipt| receipt.transaction_hash() == hash)
                && !sequence.pending.contains(&hash)
            {
                sequence.pending.push(hash);
                changed = true;
            }
            if changed {
                self.sequence.save(true, false)?;
            }
        }

        if let Some((_, _, AttemptKind::Signed { payload, .. })) = &recovered_batch
            && provider.get_transaction_receipt(payload.hash).await?.is_none()
            && provider.get_transaction_by_hash(payload.hash).await?.is_none()
        {
            send_tempo_batch_payload(provider.as_ref(), &payload.payload, payload.hash).await?;
        }

        if let Some(tx_hash) = recovered_hash {
            sh_println!(
                "Resuming batch: tx {tx_hash:#x} already submitted, waiting for receipt..."
            )?;

            let timeout = self.script_config.config.transaction_timeout;
            let receipt_result = tokio::time::timeout(
                Duration::from_secs(timeout),
                wait_for_batch_receipt(provider.as_ref(), tx_hash, self.args.confirmations),
            )
            .await;

            match receipt_result {
                Ok(Ok(Some(receipt))) => {
                    Self::finish_batch(&mut self.sequence, receipt, tx_hash, batch_start, true)?;
                    return Ok(BroadcastedState {
                        args: self.args,
                        script_config: self.script_config,
                        build_data: self.build_data,
                        sequence: self.sequence,
                    });
                }
                Ok(Ok(None)) => {
                    bail!(
                        "Tempo batch {tx_hash:#x} is not currently visible; its pending hash remains checkpointed"
                    );
                }
                Ok(Err(e)) => return Err(e),
                Err(_) => {
                    return Err(eyre::eyre!(
                        "Timeout waiting for batch transaction receipt (tx: {tx_hash:#x}). \
                         The transaction hash remains checkpointed; run with --resume to retry."
                    ));
                }
            }
        }

        ensure_recorded_sponsor(self.sequence.sponsor(), self.script_config.tempo.sponsor)?;

        // Reborrow after the potential save above.
        let sequence = self.sequence.sequences_mut().get_mut(0).unwrap();

        let tempo_sponsor = self.script_config.tempo.sponsor_config().await?;

        // Get wallet for signing
        enum BatchSigner {
            Unlocked,
            Wallet(EthereumWallet),
            TempoKeychain(Box<TempoAccountsWallet>),
        }

        let mut batch_signer = if self.args.unlocked {
            BatchSigner::Unlocked
        } else if let Some(session) = self.script_config.tempo.session_signer_for_multi_wallet(
            &self.args.wallets,
            Some(sender),
            chain_id,
        )? {
            BatchSigner::TempoKeychain(Box::new(session.access_key))
        } else {
            let mut signers = self.script_wallets.into_multi_wallet().into_signers()?;
            if let Some(signer) = signers.remove(&sender) {
                BatchSigner::Wallet(EthereumWallet::new(signer))
            } else {
                // Try the Tempo Accounts store only for Tempo broadcasts.
                if self.script_config.evm_opts.networks.is_tempo()
                    && let Some(wallet) = TempoAccountsWallet::try_from_default_store()?
                    && wallet.has_account(sender)?
                {
                    BatchSigner::TempoKeychain(Box::new(wallet.with_chain_id(chain_id)))
                } else {
                    let mut message = format!("No wallet found for sender {sender}");
                    if let Some(error) = &self.resume_script_error {
                        message = format!("{message}\n{}", resume_script_failure(error));
                    }
                    bail!(message);
                }
            }
        };
        if let Some(error) = &self.resume_script_error {
            sh_warn!("{}", resume_script_failure(error))?;
        }

        // CREATE2 deployer must exist on-chain for any rewritten CREATEs.
        let create2_deployer = self.script_config.evm_opts.create2_deployer;
        let needs_factory =
            sequence.transactions.iter().skip(batch_start).any(|tx| tx.call_kind.is_any_create());
        if needs_factory {
            let code = provider.get_code_at(create2_deployer).await?;
            if keccak256(&code) != DEFAULT_CREATE2_DEPLOYER_CODEHASH {
                bail!(
                    "CREATE2 deployer {create2_deployer:#x} is not deployed on this Tempo network; \
                     --batch requires it. Deploy it first and retry."
                );
            }
        }

        sh_println!(
            "\n## Broadcasting batch transaction with {} call(s) to chain {}...",
            calls.len(),
            sequence.chain
        )?;

        // Build the batch transaction request
        let nonce = provider.get_transaction_count(sender).await?;

        // Batch transactions are Tempo-only and always use EIP-1559 style fees.
        let fee_estimate = self.script_config.config.eip1559_fee_estimate;
        let fees = estimate_eip1559_fees(&provider, fee_estimate).await?.for_tempo(fee_estimate);
        let fees = resolve_broadcast_eip1559_fees(
            fees,
            self.args.with_gas_price.map(|p| p.to()),
            self.args.priority_gas_price.map(|p| p.to()),
            None,
        )?;
        let max_fee_per_gas = fees.max_fee_per_gas;
        let max_priority_fee_per_gas = fees.max_priority_fee_per_gas;

        let mut batch_tx = TempoTransactionRequest {
            inner: TransactionRequest {
                from: Some(sender),
                to: None,
                value: None,
                input: Default::default(),
                nonce: Some(nonce),
                chain_id: Some(chain_id),
                max_fee_per_gas: Some(max_fee_per_gas),
                max_priority_fee_per_gas: Some(max_priority_fee_per_gas),
                ..Default::default()
            },
            // Keep the fee token recorded with the remaining calls; `apply` overrides it with
            // `--tempo.fee-token`.
            fee_token: match sequence.transactions[batch_start].tx() {
                TransactionMaybeSigned::Unsigned(tx) => tx.fee_token,
                TransactionMaybeSigned::Signed { .. } => None,
            },
            calls: calls.clone(),
            nonce_key: self.script_config.tempo.expiring_nonce.then_some(U256::MAX),
            valid_before: self.script_config.tempo.valid_before.and_then(NonZeroU64::new),
            ..Default::default()
        };
        self.script_config.tempo.apply::<TempoNetwork>(&mut batch_tx, None);
        if let Some(key) = batch_tx.nonce_key
            && is_lane_nonce_key(key)
        {
            batch_tx.set_nonce(lane_nonce(provider.as_ref(), sender, key).await?);
        }
        let multiplier = self.args.gas_estimate_multiplier;
        // A sponsored estimate reads the hardfork for its marker and caps the margin with it.
        let hardfork = if tempo_sponsor.is_some() {
            None
        } else {
            gas_cap_hardfork(provider.as_ref(), Some(chain_id), Some(multiplier), None).await
        };
        // A fee token inferred from the calls is pinned only if it covers the fee, which needs the
        // gas limit.
        if tempo_sponsor.is_none()
            && batch_tx.fee_token.is_none()
            && inferred_fee_token::<TempoNetwork>(&batch_tx).is_some()
        {
            estimate_gas(
                &mut batch_tx,
                provider.as_ref(),
                multiplier,
                hardfork,
                false,
                false,
                None,
            )
            .await?;
        }
        let fee_token = if let Some(sponsor) = &tempo_sponsor {
            sponsor.resolve_and_set_fee_token(Some(provider.as_ref()), &mut batch_tx).await?;
            None
        } else {
            resolve_and_set_fee_token(Some(provider.as_ref()), &mut batch_tx, Some(sender)).await?
        };

        if let BatchSigner::TempoKeychain(wallet) = &mut batch_signer {
            **wallet = batch_tx.prepare_with_tempo_wallet(provider.as_ref(), wallet).await?;
        }

        // Estimate gas for the batch transaction
        estimate_gas(
            &mut batch_tx,
            provider.as_ref(),
            multiplier,
            hardfork,
            false,
            tempo_sponsor.is_some(),
            tempo_sponsor.as_ref().map(TempoSponsor::sponsor),
        )
        .await?;

        sh_println!("Estimated gas: {}", batch_tx.inner.gas.unwrap_or(0))?;

        if let Some(sponsor) = &tempo_sponsor {
            sponsor.attach_and_print::<TempoNetwork>(&mut batch_tx, sender).await?;
        } else {
            maybe_print_fee_token(Some(provider.as_ref()), fee_token).await?;
        }
        batch_tx.prep_for_submission();

        let _ = sequence;

        // Sign and send.
        let signed_payload = match &batch_signer {
            BatchSigner::Wallet(wallet) => {
                Some(Bytes::from(batch_tx.clone().build(wallet).await?.encoded_2718()))
            }
            BatchSigner::TempoKeychain(wallet) => {
                Some(Bytes::from(batch_tx.clone().sign_with_tempo_wallet(wallet).await?))
            }
            BatchSigner::Unlocked => None,
        };
        let tx_hash = if let Some(payload) = signed_payload {
            validate_tempo_batch_payload(&batch_tx, &payload, sender, chain_id, &calls)?;
            let expected = self.sequence.persist_batch_signed_payload(
                0,
                batch_start,
                batch_tx,
                payload.clone(),
            )?;
            send_tempo_batch_payload(provider.as_ref(), &payload, expected).await?;
            expected
        } else {
            let provider = ProviderBuilder::<TempoNetwork>::from_config_with_url(
                &self.script_config.config,
                &rpc_url,
            )?
            .max_retry(0)
            .build()?;
            self.sequence.persist_batch_delegated_request(0, batch_start, batch_tx.clone())?;
            let (_, attempt_id, _) = self.sequence.batch_attempt(0).unwrap();
            let pending = match provider.send_transaction(batch_tx).await {
                Ok(pending) => pending,
                Err(error) => {
                    let error = eyre::Report::from(error);
                    if is_definite_unlocked_non_submission(&error) {
                        self.sequence.clear_delegated_request(0, batch_start)?;
                        return Err(error);
                    }
                    self.sequence.persist_delegated_status(
                        0,
                        batch_start,
                        DelegatedStatus::OutcomeUnknown,
                    )?;
                    return Err(error.wrap_err(format!(
                        "submission outcome for delegated Tempo batch attempt {attempt_id} is unknown; resolve it with --resume-attempt and --resume-tx-hash, or use --resume-retry only after proving it was not submitted"
                    )));
                }
            };
            let hash = *pending.tx_hash();
            self.sequence.persist_delegated_status(
                0,
                batch_start,
                DelegatedStatus::Pending { hash },
            )?;
            hash
        };

        sh_println!("Batch transaction sent: {:#x}", tx_hash)?;

        // Checkpoint: stamp the batch hash on all remaining transactions (so that resume
        // detection finds it regardless of which tx it inspects first), register one entry
        // in sequence.pending for drop/timeout tracking, then save.
        let sequence = self.sequence.sequences_mut().get_mut(0).unwrap();
        for tx in sequence.transactions.iter_mut().skip(batch_start) {
            tx.hash = Some(tx_hash);
        }
        if !sequence.pending.contains(&tx_hash) {
            sequence.pending.push(tx_hash);
        }
        self.sequence.save(true, false)?;

        // Wait for receipt
        let timeout = self.script_config.config.transaction_timeout;
        let receipt = tokio::time::timeout(
            Duration::from_secs(timeout),
            wait_for_batch_receipt(provider.as_ref(), tx_hash, self.args.confirmations),
        )
        .await
        .map_err(|_| eyre::eyre!("Timeout waiting for batch transaction receipt (tx: {tx_hash:#x}). Run with --resume to retry."))??
        .ok_or_else(|| eyre::eyre!("Batch transaction {tx_hash:#x} was dropped from the mempool. Run with --resume to retry."))?;

        Self::finish_batch(&mut self.sequence, receipt, tx_hash, batch_start, false)?;
        Ok(BroadcastedState {
            args: self.args,
            script_config: self.script_config,
            build_data: self.build_data,
            sequence: self.sequence,
        })
    }

    fn finish_batch(
        sequences: &mut ScriptSequenceKind<TempoNetwork>,
        receipt: TempoTransactionReceipt,
        tx_hash: TxHash,
        batch_start: usize,
        resumed: bool,
    ) -> Result<()> {
        let sequence = sequences.sequences_mut().get_mut(0).unwrap();
        sequence.remove_pending(tx_hash);
        if !receipt.status() {
            if !sequence.reverted.contains(&tx_hash) {
                sequence.reverted.push(tx_hash);
            }
            sequences.save(true, false)?;
            bail!("Batch transaction failed (reverted)");
        }
        sh_println!("Batch transaction confirmed in block {}", receipt.block_number.unwrap_or(0))?;

        // Receipts are pushed 1:1 with the remaining (not-yet-receipted) transactions.
        let remaining_len = sequence.transactions.len() - batch_start;
        // Only carry through contract_address for actual deployments; plain calls also
        // store the callee in `contract_address`, which would otherwise be copied into
        // the receipt and treated as a fresh deployment by downstream consumers
        // (broadcast JSON, verifier).
        let per_tx_addresses: Vec<Option<Address>> = sequence
            .transactions
            .iter()
            .skip(batch_start)
            .map(|tx| match tx.call_kind {
                CallKind::Create | CallKind::Create2 => tx.contract_address,
                _ => None,
            })
            .collect();

        for (idx, addr) in per_tx_addresses.iter().enumerate() {
            if let Some(addr) = addr {
                sh_println!("  call[{idx}] deployed at: {addr:#x}")?;
            }
        }

        // gasUsed reflects the whole batch; per-call attribution is unavailable from the receipt.
        for addr in &per_tx_addresses {
            let mut tx_receipt = receipt.clone();
            tx_receipt.contract_address = *addr;
            sequence.receipts.push(tx_receipt);
        }

        let chain = sequence.chain;
        let _ = sequence;

        sequences.save(true, false)?;

        let total_gas = receipt.gas_used();
        let gas_price = receipt.effective_gas_price();
        let total_paid = u128::from(total_gas).saturating_mul(gas_price);
        let paid = format_units(total_paid, 18).unwrap_or_else(|_| "N/A".to_string());
        let gas_price_gwei = format_units(gas_price, 9).unwrap_or_else(|_| "N/A".to_string());

        let token_symbol = NamedChain::try_from(chain)
            .unwrap_or_default()
            .native_currency_symbol()
            .unwrap_or("ETH");
        let resumed =
            resumed.then(|| format!("\n(resumed from previous run, {remaining_len} tx(s))"));
        sh_println!(
            "\nTotal Paid: {} {} ({} gas * {} gwei){}",
            paid.trim_end_matches('0'),
            token_symbol,
            total_gas,
            gas_price_gwei.trim_end_matches('0').trim_end_matches('.'),
            resumed.as_deref().unwrap_or_default(),
        )?;

        if !shell::is_json() {
            sh_println!("\n\n==========================")?;
            sh_println!("\nBATCH EXECUTION COMPLETE & SUCCESSFUL.")?;
            sh_println!(
                "All {} calls executed atomically in a single transaction.",
                remaining_len
            )?;
        }

        Ok(())
    }
}

async fn send_tempo_batch_payload(
    provider: &RootProvider<TempoNetwork>,
    payload: &[u8],
    expected: TxHash,
) -> Result<()> {
    match provider.send_raw_transaction(payload).await {
        Ok(pending) if *pending.tx_hash() == expected => Ok(()),
        Ok(pending) => {
            bail!("RPC returned hash {} for signed batch payload {expected}", pending.tx_hash())
        }
        Err(error) => {
            if provider.get_transaction_receipt(expected).await.ok().flatten().is_some()
                || provider.get_transaction_by_hash(expected).await.ok().flatten().is_some()
            {
                Ok(())
            } else {
                Err(error.into())
            }
        }
    }
}

async fn wait_for_batch_receipt<N: Network>(
    provider: &RootProvider<N>,
    tx_hash: TxHash,
    confirmations: u64,
) -> Result<Option<N::ReceiptResponse>> {
    loop {
        if let Some(receipt) = provider.get_transaction_receipt(tx_hash).await?
            && is_mined_receipt_for(&receipt, tx_hash)
            && let Some(receipt_block) = receipt.block_number()
        {
            let latest_block = provider.get_block_number().await?;
            if latest_block >= receipt_block.saturating_add(confirmations.saturating_sub(1)) {
                return Ok(Some(receipt));
            }
        }

        if provider.get_transaction_by_hash(tx_hash).await?.is_none() {
            return Ok(None);
        }

        tokio::time::sleep(Duration::from_millis(500)).await;
    }
}

/// Estimates and sets the gas limit of `tx`, which a Tempo fee payer signs afterwards when
/// `sponsored`. The margin is capped as [`apply_gas_estimate_multiplier`] does, with `hardfork`,
/// the one the node reports, for chains whose hardfork schedule is unknown. Without `hardfork`, a
/// sponsored estimate uses the one its fee payer marker reads. The estimate runs with the
/// fee token `sponsor` pays with, when known.
pub async fn estimate_gas<N: Network, P: Provider<N>>(
    tx: &mut N::TransactionRequest,
    provider: &P,
    estimate_multiplier: u64,
    hardfork: Option<FoundryHardfork>,
    browser: bool,
    sponsored: bool,
    sponsor: Option<Address>,
) -> Result<()>
where
    N::TransactionRequest: FoundryTransactionBuilder<N>,
{
    // if already set, some RPC endpoints might simply return the gas value that is already
    // set in the request and omit the estimate altogether, so we remove it here
    tx.reset_gas_limit();

    let request = if browser { tx.browser_wallet_gas_estimation_request() } else { tx.clone() };
    // The marker's lookup also caps the margin when the caller has no hardfork.
    let (estimate, resolved) = if sponsored {
        estimate_sponsored_gas(provider, request, sponsor, None)
            .await
            .wrap_err("Failed to estimate gas for tx")?
    } else {
        match provider.estimate_gas(request.clone()).await {
            Ok(estimate) => (estimate, None),
            Err(err) => {
                let explanation = explain_fee_allowance_error(provider, &request, &err).await;
                return Err(eyre::Report::new(err).wrap_err(explanation.map_or_else(
                    || "Failed to estimate gas for tx".to_string(),
                    |explanation| format!("Failed to estimate gas for tx: {explanation}"),
                )));
            }
        }
    };
    tx.set_gas_limit(apply_gas_estimate_multiplier(
        estimate,
        Some(estimate_multiplier),
        tx.chain_id(),
        hardfork.or(resolved.map(Into::into)),
    )?);
    Ok(())
}

fn reject_access_key_create<N: Network>(
    tx: &N::TransactionRequest,
    uses_access_key: bool,
) -> Result<()>
where
    N::TransactionRequest: FoundryTransactionBuilder<N>,
{
    if uses_access_key && tx.tempo_calls().iter().any(|(to, _)| to.is_create()) {
        bail!("Tempo access-key transactions cannot use CREATE");
    }
    Ok(())
}

pub(crate) fn convert_tempo_aa_create<N: Network>(tx: &mut N::TransactionRequest)
where
    N::TransactionRequest: FoundryTransactionBuilder<N>,
{
    if tx.is_tempo_aa() {
        tx.convert_create_to_call();
    }
}

/// Collection increments the sender's protocol nonce for CALLs, but expiring and 2D nonce lane
/// CALLs do not. Reject a subsequent CREATE before submitting anything, since its simulated
/// address is stale. Called only when expiring nonce mode or a nonce `lane` is selected; with a
/// lane, only the operations `unsent` by an earlier run take this run's lane.
fn reject_expiring_call_before_create<N: Network>(
    sequences: &[ScriptSequence<N>],
    lane: bool,
    unsent: impl Fn(usize, usize) -> bool,
) -> Result<()>
where
    N::TransactionRequest: FoundryTransactionBuilder<N>,
{
    let mut called = HashSet::new();
    for (sequence_index, sequence) in sequences.iter().enumerate() {
        for (index, transaction) in sequence.transactions.iter().enumerate() {
            let tx = transaction.tx();
            if let Some(sender) = tx.from()
                && (!lane || unsent(sequence_index, index))
            {
                let scope = (sequence.chain, sender);
                if tx.to().is_none() && called.contains(&scope) {
                    if lane {
                        bail!(
                            "Tempo nonce lane scripts cannot use CREATE after a CALL from the same sender on the same chain; use CREATE2 or the protocol nonce"
                        );
                    }
                    bail!(
                        "Tempo expiring nonce scripts cannot use CREATE after a CALL from the same sender on the same chain; use CREATE2 or disable --tempo.expiring-nonce"
                    );
                }
                let expiring = match tx {
                    TransactionMaybeSigned::Unsigned(request) => request.supports_fee_token(),
                    // A presigned CALL already ran with its own nonce key in simulation, so it
                    // only desynchronizes the protocol nonce in expiring nonce mode.
                    TransactionMaybeSigned::Signed { tx, .. } => {
                        !lane
                            && <N::TransactionRequest as From<N::TxEnvelope>>::from(tx.clone())
                                .nonce_key()
                                == Some(TEMPO_EXPIRING_NONCE_KEY)
                    }
                };
                if expiring && tx.to().is_some() {
                    called.insert(scope);
                }
            }
        }
    }
    Ok(())
}

/// Returns the total gas used, the average gas price and the total fee paid in wei for the given
/// `(gas_used, effective_gas_price)` receipt pairs.
fn fee_totals(receipts: impl IntoIterator<Item = (u64, u128)>) -> (u64, Option<u128>, u128) {
    let (count, total_gas, total_gas_price, total_paid) =
        receipts.into_iter().fold((0u128, 0u64, 0u128, 0u128), |acc, (gas_used, gas_price)| {
            (
                acc.0 + 1,
                acc.1 + gas_used,
                acc.2.saturating_add(gas_price),
                acc.3.saturating_add(u128::from(gas_used).saturating_mul(gas_price)),
            )
        });
    (total_gas, total_gas_price.checked_div(count), total_paid)
}

/// Describes the failed script run that `--resume` performed to collect missing signers.
fn resume_script_failure(error: &str) -> String {
    format!("Resume re-ran the script to collect signers, but it failed: {error}")
}

impl<FEN: FoundryEvmNetwork> BroadcastedState<FEN> {
    /// Prints recorded creations with successful receipts, including factory deployments.
    pub(crate) fn print_deployed_contracts(&self) -> Result<()> {
        if shell::is_json() {
            return Ok(());
        }

        for sequence in self.sequence.sequences() {
            let mined = sequence
                .receipts
                .iter()
                .map(|receipt| receipt.transaction_hash())
                .collect::<HashSet<_>>();
            let rows = sequence
                .transactions
                .iter()
                .filter(|tx| tx.hash.is_some_and(|hash| mined.contains(&hash)))
                .flat_map(|tx| {
                    let direct = tx.call_kind.is_any_create().then_some(tx).and_then(|tx| {
                        Some((
                            tx.label.as_deref(),
                            tx.contract_name.as_deref(),
                            tx.contract_address?,
                        ))
                    });
                    direct.into_iter().chain(tx.additional_contracts.iter().map(|contract| {
                        (
                            contract.label.as_deref(),
                            contract.contract_name.as_deref(),
                            contract.address,
                        )
                    }))
                })
                .map(|(label, name, address)| {
                    (label, name.filter(|name| !name.is_empty()).unwrap_or("-"), address)
                })
                .collect::<Vec<_>>();
            if rows.is_empty() {
                continue;
            }

            let has_labels = rows.iter().any(|(label, ..)| label.is_some());
            let label_width = rows
                .iter()
                .map(|(label, ..)| label.map_or(1, |label| label.chars().count()))
                .max()
                .unwrap_or(0);
            let name_width =
                rows.iter().map(|(_, name, _)| name.chars().count()).max().unwrap_or(0);
            sh_status!("\nDeployed contracts (chain {}):", sequence.chain)?;
            for (label, name, address) in rows {
                if has_labels {
                    sh_status!(
                        "  {:<label_width$}  {name:<name_width$}  {address}",
                        label.unwrap_or("-")
                    )?;
                } else {
                    sh_status!("  {name:<name_width$}  {address}")?;
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sequence::DelegatedAction;
    use alloy_consensus::{Eip658Value, Receipt, ReceiptEnvelope, ReceiptWithBloom, TxEnvelope};
    use alloy_network::Ethereum;
    use alloy_primitives::{B256, Bloom, address, hex};
    use alloy_provider::mock::Asserter;
    use alloy_rpc_types::TransactionReceipt;
    use foundry_common::tempo::PATH_USD_ADDRESS;
    use foundry_evm::{backend::Backend, core::evm::EthEvmNetwork, opts::EvmOpts};

    const ROOT_PRIVATE_KEY: &str =
        "0xac0974bec39a17e36ba4a6b4d238ff944bacb478cbed5efcae784d7bf4f2ff80";
    const ACCESS_KEY_PRIVATE_KEY: &str =
        "0x59c6995e998f97a5a004497e5da3b5d2b2b66a87f064d39c44da0b6d6e4f8ff0";
    const SIGNED_TX: &[u8] = &hex!(
        "02f86b0180843b9aca008502540be4008252089400000000000000000000000000000000000000016480c001a070d55e79ed3ac9fc8f51e78eb91fd054720d943d66633f2eb1bc960f0126b0eca052eda05a792680de3181e49bab4093541f75b49d1ecbe443077b3660c836016a"
    );
    const OTHER_SIGNED_TX: &[u8] = &hex!(
        "02f86b0180843b9aca008502540be4008252089400000000000000000000000000000000000000018080c001a0cce9a61187b5d18a89ecd27ec675e3b3f10d37f165627ef89a15a7fe76395ce8a07537f5bffb358ffbef22cda84b1c92f7211723f9e09ae037e81686805d3e5505"
    );

    #[tokio::test(flavor = "multi_thread")]
    async fn next_nonce_uses_exact_fork_hash() {
        let (_api, handle) = anvil::spawn(anvil::NodeConfig::test()).await;
        let provider = handle.http_provider();
        let sender = handle.dev_accounts().next().unwrap();
        let recipient = Address::with_last_byte(1);

        let receipt = provider
            .send_transaction(
                TransactionRequest::default().from(sender).to(recipient).value(U256::ONE).into(),
            )
            .await
            .unwrap()
            .get_receipt()
            .await
            .unwrap();
        let block_number = receipt.block_number.unwrap();
        let evm_opts = EvmOpts {
            fork_url: Some(handle.http_endpoint()),
            fork_block_number: Some(block_number),
            ..Default::default()
        };
        let (env, _, _) = evm_opts.env_with_fork_context::<EthEvmNetwork>().await.unwrap();
        let backend = Backend::<EthEvmNetwork>::spawn(
            evm_opts.get_fork(&Config::default(), 31337, None),
            env,
        )
        .unwrap();
        assert_eq!(backend.transaction_count(sender).await.unwrap(), 1);

        provider
            .raw_request::<_, ()>("anvil_reorg".into(), (1_u64, Vec::<serde_json::Value>::new()))
            .await
            .unwrap();
        assert_eq!(provider.get_transaction_count(sender).number(block_number).await.unwrap(), 0);

        match backend.transaction_count(sender).await {
            Ok(0) => panic!("the exact lookup fell back to the replacement block"),
            Ok(1) | Err(_) => {}
            Ok(nonce) => panic!("unexpected nonce: {nonce}"),
        }
    }

    #[test]
    fn access_key_signer_takes_precedence_over_same_sender_wallet() {
        let root = foundry_wallets::utils::create_private_key_signer(ROOT_PRIVATE_KEY).unwrap();
        let root_address = root.address();
        let access_key =
            foundry_wallets::utils::create_local_signer(ACCESS_KEY_PRIVATE_KEY).unwrap();
        let access_key_address = access_key.address();
        let mut eth_wallets = AddressHashMap::default();
        eth_wallets.insert(root_address, EthereumWallet::new(root));
        let mut access_keys = HashMap::default();
        access_keys.insert(
            SignerScope::new(4217, root_address),
            TempoAccountsWallet::from_secp256k1(root_address, access_key, None).with_chain_id(4217),
        );
        let send_kind = SendTransactionsKind::<Ethereum>::Raw {
            eth_wallets,
            browser: None,
            access_keys,
            configurable_accounts: HashMap::default(),
            offline_owners: HashMap::default(),
        };

        let tx = TransactionRequest { from: Some(root_address), ..Default::default() };
        let sender = send_kind.for_sender(4217, &root_address, tx).unwrap();

        match sender {
            SendTransactionKind::AccessKey(_, wallet) => {
                assert_eq!(wallet.key_id().unwrap(), access_key_address);
                assert_eq!(wallet.account(), root_address);
            }
            _ => panic!("expected access key signer"),
        }
    }

    #[test]
    fn access_key_signer_is_scoped_to_chain() {
        let root = foundry_wallets::utils::create_private_key_signer(ROOT_PRIVATE_KEY).unwrap();
        let root_address = root.address();
        let access_key =
            foundry_wallets::utils::create_local_signer(ACCESS_KEY_PRIVATE_KEY).unwrap();
        let mut eth_wallets = AddressHashMap::default();
        eth_wallets.insert(root_address, EthereumWallet::new(root));
        let mut access_keys = HashMap::default();
        access_keys.insert(
            SignerScope::new(4217, root_address),
            TempoAccountsWallet::from_secp256k1(root_address, access_key, None).with_chain_id(4217),
        );
        let send_kind = SendTransactionsKind::<Ethereum>::Raw {
            eth_wallets,
            browser: None,
            access_keys,
            configurable_accounts: HashMap::default(),
            offline_owners: HashMap::default(),
        };

        let tx = TransactionRequest { from: Some(root_address), ..Default::default() };
        let sender = send_kind.for_sender(1, &root_address, tx).unwrap();

        match sender {
            SendTransactionKind::Raw(_, wallet) => {
                assert_eq!(wallet.default_signer().address(), root_address);
            }
            _ => panic!("expected root wallet signer for non-session chain"),
        }
    }

    #[test]
    fn recovered_signed_payload_does_not_require_a_signer() {
        let dir = tempfile::tempdir().unwrap();
        let mut sequence = ScriptSequence::<Ethereum> {
            chain: 1,
            transactions: [planned_tx(SIGNED_TX)].into(),
            ..Default::default()
        };
        sequence.paths = Some((dir.path().join("broadcast.json"), dir.path().join("cache.json")));
        let mut sequence = ScriptSequenceKind::new_single(sequence, false, None).unwrap();
        let payload = Bytes::from_static(SIGNED_TX);
        sequence.persist_signed_payload(0, 0, payload, true).unwrap();

        assert!(remaining_unsigned_transactions_for_recovery(&sequence).is_empty());
    }

    #[test]
    fn recovered_batch_attempt_does_not_require_a_signer() {
        let dir = tempfile::tempdir().unwrap();
        let sender = Address::repeat_byte(0x22);
        let mut deployment = ScriptSequence::<Ethereum> {
            chain: 1,
            transactions: [script_tx(sender)].into(),
            ..Default::default()
        };
        deployment.paths = Some((dir.path().join("broadcast.json"), dir.path().join("cache.json")));
        let mut sequence = ScriptSequenceKind::new_single(deployment, true, None).unwrap();
        sequence.persist_batch_delegated_request(0, 0, Default::default()).unwrap();

        assert!(remaining_unsigned_transactions_for_recovery(&sequence).is_empty());
    }

    #[test]
    fn batch_retry_clears_the_shared_delegated_attempt() {
        let dir = tempfile::tempdir().unwrap();
        let recovery_path = dir.path().join("cache.json.recovery.json");
        let mut deployment = ScriptSequence::<Ethereum> {
            chain: 1,
            transactions: [script_tx(Address::ZERO), script_tx(Address::ZERO)].into(),
            ..Default::default()
        };
        deployment.paths = Some((dir.path().join("broadcast.json"), dir.path().join("cache.json")));
        let mut sequence = ScriptSequenceKind::new_single(deployment, true, None).unwrap();
        sequence.persist_batch_delegated_request(0, 0, Default::default()).unwrap();
        let (_, attempt, _) = sequence.batch_attempt(0).unwrap();

        sequence
            .restore_delegated_pending(DelegatedResolution::Attempt {
                attempt,
                action: Some(DelegatedAction::Retry),
            })
            .unwrap();

        assert!(sequence.batch_attempt(0).is_none());
        drop(sequence);
        let recovery: serde_json::Value =
            foundry_common::fs::read_json_file(&recovery_path).unwrap();
        assert_eq!(recovery["deployments"][0]["operations"].as_array().unwrap().len(), 2);
        assert!(recovery["deployments"][0].get("attempts").is_none());
    }

    #[test]
    fn recovered_sender_still_requires_sequential_ordering() {
        let dir = tempfile::tempdir().unwrap();
        let unsigned = Address::repeat_byte(0x22);
        let mut sequence = ScriptSequence::<Ethereum> {
            chain: 1,
            transactions: [planned_tx(SIGNED_TX), script_tx(unsigned)].into(),
            ..Default::default()
        };
        sequence.paths = Some((dir.path().join("broadcast.json"), dir.path().join("cache.json")));
        let mut sequence = ScriptSequenceKind::new_single(sequence, false, None).unwrap();
        sequence.persist_signed_payload(0, 0, Bytes::from_static(SIGNED_TX), true).unwrap();

        let required = remaining_unsigned_transactions_for_recovery(&sequence);
        assert_eq!(required.iter().map(|tx| tx.sender).collect::<Vec<_>>(), [unsigned]);
        assert_eq!(remaining_sender_addresses(&sequence).len(), 2);
    }

    #[test]
    fn signed_only_sequences_remain_sequential() {
        assert!(should_broadcast_sequentially(false, false, 0, 1, true));
        assert!(!should_broadcast_sequentially(false, false, 1, 1, true));
    }

    #[test]
    fn browser_rejections_are_definite_non_submissions() {
        let rejected =
            eyre::Report::new(alloy_signer::Error::other(BrowserWalletError::Rejected {
                operation: "Transaction",
                reason: "Rejected by user".to_string(),
            }));
        assert!(is_definite_browser_non_submission(&rejected));
        let send_error = eyre::Report::new(alloy_signer::Error::other(
            BrowserWalletError::ServerError("replacement transaction underpriced".to_string()),
        ));
        assert!(!is_definite_browser_non_submission(&send_error));
        let not_connected =
            eyre::Report::new(alloy_signer::Error::other(BrowserWalletError::NotConnected));
        assert!(is_definite_browser_non_submission(&not_connected));
        let timeout = eyre::Report::new(alloy_signer::Error::other(BrowserWalletError::Timeout {
            operation: "Transaction",
        }));
        assert!(!is_definite_browser_non_submission(&timeout));
    }

    #[test]
    fn only_anvil_no_signer_errors_are_definite_non_submissions() {
        assert!(is_unlocked_non_submission(-32602, "No Signer available"));
        assert!(!is_unlocked_non_submission(-32603, "No Signer available"));
        assert!(!is_unlocked_non_submission(-32602, "transaction rejected"));
    }

    #[test]
    fn recovered_completion_is_matched_by_hash() {
        let dir = tempfile::tempdir().unwrap();
        let mut deployment = ScriptSequence::<Ethereum> {
            chain: 1,
            transactions: [planned_tx(SIGNED_TX), planned_tx(OTHER_SIGNED_TX)].into(),
            ..Default::default()
        };
        deployment.paths = Some((dir.path().join("broadcast.json"), dir.path().join("cache.json")));
        let mut sequence = ScriptSequenceKind::new_single(deployment, false, None).unwrap();
        sequence.persist_signed_payload(0, 0, Bytes::from_static(SIGNED_TX), true).unwrap();
        let second_hash = sequence
            .persist_signed_payload(0, 1, Bytes::from_static(OTHER_SIGNED_TX), true)
            .unwrap();
        let mut second_receipt = receipt();
        second_receipt.transaction_hash = second_hash;
        sequence.sequences_mut()[0].receipts.push(second_receipt);

        assert_eq!(remaining_operation_indices(&sequence, 0), [0]);
    }

    #[test]
    fn recorded_revert_leaves_only_submitted_operations() {
        let dir = tempfile::tempdir().unwrap();
        let mut deployment = ScriptSequence::<Ethereum> {
            chain: 1,
            transactions: [planned_tx(SIGNED_TX), planned_tx(OTHER_SIGNED_TX)].into(),
            ..Default::default()
        };
        deployment.paths = Some((dir.path().join("broadcast.json"), dir.path().join("cache.json")));
        let mut sequence = ScriptSequenceKind::new_single(deployment, false, None).unwrap();
        let reverted =
            sequence.persist_signed_payload(0, 0, Bytes::from_static(SIGNED_TX), true).unwrap();
        sequence.sequences_mut()[0].reverted.push(reverted);
        assert!(remaining_operation_indices(&sequence, 0).is_empty());
        assert!(refused_after_revert(&sequence).is_some());

        // An attempt saved before the revert was recorded is recovered, and nothing is refused.
        sequence.persist_signed_payload(0, 1, Bytes::from_static(OTHER_SIGNED_TX), true).unwrap();
        assert_eq!(remaining_operation_indices(&sequence, 0), [1]);
        assert!(refused_after_revert(&sequence).is_none());
    }

    #[test]
    fn externally_signed_completion_uses_the_persisted_hash() {
        let dir = tempfile::tempdir().unwrap();
        let sender = Address::repeat_byte(0x11);
        let mut deployment = ScriptSequence::<Ethereum> {
            chain: 1,
            transactions: [script_tx(sender), script_tx(sender)].into(),
            receipts: vec![receipt()],
            ..Default::default()
        };
        deployment.transactions[1].hash = Some(deployment.receipts[0].transaction_hash());
        deployment.paths = Some((dir.path().join("broadcast.json"), dir.path().join("cache.json")));
        let sequence = ScriptSequenceKind::new_single(deployment, false, None).unwrap();

        assert_eq!(remaining_operation_indices(&sequence, 0), [0]);
    }

    #[test]
    fn duplicate_receipts_do_not_complete_an_unsigned_operation() {
        let dir = tempfile::tempdir().unwrap();
        let mut deployment = ScriptSequence::<Ethereum> {
            chain: 1,
            transactions: [planned_tx(SIGNED_TX), planned_tx(OTHER_SIGNED_TX)].into(),
            ..Default::default()
        };
        deployment.paths = Some((dir.path().join("broadcast.json"), dir.path().join("cache.json")));
        let mut sequence = ScriptSequenceKind::new_single(deployment, false, None).unwrap();
        let first_hash =
            sequence.persist_signed_payload(0, 0, Bytes::from_static(SIGNED_TX), true).unwrap();
        let mut first_receipt = receipt();
        first_receipt.transaction_hash = first_hash;
        sequence.sequences_mut()[0].receipts = vec![first_receipt.clone(), first_receipt];

        assert_eq!(remaining_operation_indices(&sequence, 0), [1]);
    }

    #[test]
    fn completed_prefix_rejects_receipt_holes() {
        let hash = B256::repeat_byte(0x44);
        let mut later = script_tx(Address::ZERO);
        later.hash = Some(hash);
        let mut receipt = receipt();
        receipt.transaction_hash = hash;
        let sequence = ScriptSequence::<Ethereum> {
            transactions: [script_tx(Address::ZERO), later].into(),
            receipts: vec![receipt],
            ..Default::default()
        };

        assert!(completed_transaction_prefix(&sequence).is_err());
    }

    #[tokio::test]
    async fn access_key_sets_key_id_before_estimation() {
        let root_address = Address::repeat_byte(0x11);
        let access_key =
            foundry_wallets::utils::create_local_signer(ACCESS_KEY_PRIVATE_KEY).unwrap();
        let access_key_address = access_key.address();
        let access_key_wallet =
            TempoAccountsWallet::from_secp256k1(root_address, access_key, None).with_chain_id(4217);
        // An explicit fee token keeps preparation from querying the unreachable endpoint.
        let mut sender = SendTransactionKind::<TempoNetwork>::AccessKey(
            TempoTransactionRequest {
                inner: TransactionRequest { from: Some(root_address), ..Default::default() },
                fee_token: Some(PATH_USD_ADDRESS),
                ..Default::default()
            },
            Box::new(access_key_wallet),
        );
        let provider =
            RootProvider::<TempoNetwork>::new_http("http://localhost:8545".parse().unwrap());

        sender
            .prepare(
                &provider,
                false,
                true,
                false,
                100,
                None,
                None,
                &mut StoredFeeTokens::default(),
            )
            .await
            .unwrap();

        match sender {
            SendTransactionKind::AccessKey(tx, _) => {
                assert_eq!(tx.key_id, Some(access_key_address));
            }
            _ => panic!("expected access key transaction"),
        }
    }

    #[test]
    fn tempo_aa_create_moves_deployment_into_calls() {
        let mut tx = TempoTransactionRequest {
            inner: TransactionRequest { to: Some(TxKind::Create), ..Default::default() },
            fee_token: Some(address!("0x20c0000000000000000000000000000000000000")),
            ..Default::default()
        };

        convert_tempo_aa_create::<TempoNetwork>(&mut tx);

        assert!(tx.inner.to.is_none());
        assert_eq!(tx.calls.len(), 1);
        assert!(tx.calls[0].to.is_create());
    }

    #[tokio::test]
    async fn signed_tempo_batch_is_bound_to_its_calls() {
        let signer = foundry_wallets::utils::create_private_key_signer(ROOT_PRIVATE_KEY).unwrap();
        let sender = signer.address();
        let wallet = EthereumWallet::new(signer);
        let calls = vec![Call {
            to: TxKind::Call(Address::repeat_byte(0x11)),
            value: U256::ONE,
            input: Bytes::new(),
        }];
        let request = TempoTransactionRequest {
            inner: TransactionRequest {
                from: Some(sender),
                nonce: Some(0),
                chain_id: Some(4217),
                gas: Some(21_000),
                max_fee_per_gas: Some(1),
                max_priority_fee_per_gas: Some(1),
                ..Default::default()
            },
            calls: calls.clone(),
            ..Default::default()
        };
        let payload = request.clone().build(&wallet).await.unwrap().encoded_2718();

        assert!(validate_tempo_batch_payload(&request, &payload, sender, 4217, &calls).is_ok());
        let other_calls =
            vec![Call { to: TxKind::Call(Address::repeat_byte(0x22)), ..calls[0].clone() }];
        assert!(
            validate_tempo_batch_payload(&request, &payload, sender, 4217, &other_calls).is_err()
        );

        let other_signer =
            foundry_wallets::utils::create_private_key_signer(ACCESS_KEY_PRIVATE_KEY).unwrap();
        let mut other_request = request.clone();
        other_request.inner.from = Some(other_signer.address());
        let other_payload =
            other_request.build(&EthereumWallet::new(other_signer)).await.unwrap().encoded_2718();
        assert!(
            validate_tempo_batch_payload(&request, &other_payload, sender, 4217, &calls).is_err()
        );
        let other_envelope = TempoTxEnvelope::decode_2718_exact(&other_payload).unwrap();
        assert!(validate_tempo_batch_envelope(&other_envelope, sender, 4217, &calls).is_err());
    }

    #[test]
    fn tempo_access_key_create_is_rejected_before_preparation() {
        let tx = TempoTransactionRequest {
            inner: TransactionRequest { to: Some(TxKind::Create), ..Default::default() },
            ..Default::default()
        };

        let error = reject_access_key_create::<TempoNetwork>(&tx, true).unwrap_err();

        assert!(error.to_string().contains("Tempo access-key transactions cannot use CREATE"));
    }

    #[test]
    fn expiring_nonce_create_preflight_tracks_chain_and_sender_across_sequences() {
        let sender = Address::with_last_byte(1);
        let transaction = |sender, to| {
            TransactionWithMetadata::from_tx_request(TransactionMaybeSigned::<TempoNetwork>::new(
                TempoTransactionRequest {
                    inner: TransactionRequest { from: Some(sender), to, ..Default::default() },
                    ..Default::default()
                },
            ))
        };
        let mut sequences = [
            ScriptSequence {
                chain: 4217,
                transactions: [transaction(sender, Some(TxKind::Call(Address::with_last_byte(2))))]
                    .into(),
                ..Default::default()
            },
            ScriptSequence {
                chain: 4218,
                transactions: [transaction(sender, None)].into(),
                ..Default::default()
            },
            ScriptSequence {
                chain: 4217,
                transactions: [transaction(sender, None)].into(),
                ..Default::default()
            },
        ];
        assert_eq!(
            reject_expiring_call_before_create(&sequences, false, |_, _| true)
                .unwrap_err()
                .to_string(),
            "Tempo expiring nonce scripts cannot use CREATE after a CALL from the same sender on the same chain; use CREATE2 or disable --tempo.expiring-nonce"
        );
        // A lane CALL is rejected the same way, unless an earlier run already sent it.
        assert_eq!(
            reject_expiring_call_before_create(&sequences, true, |_, _| true)
                .unwrap_err()
                .to_string(),
            "Tempo nonce lane scripts cannot use CREATE after a CALL from the same sender on the same chain; use CREATE2 or the protocol nonce"
        );
        reject_expiring_call_before_create(&sequences, true, |sequence, _| sequence != 0).unwrap();
        // A presigned expiring CALL already left the protocol nonce unchanged in simulation, so
        // only expiring nonce mode counts it.
        let presigned = sequences[0].transactions[0].clone();
        let TransactionMaybeSigned::Unsigned(mut request) = presigned.tx().clone() else {
            unreachable!()
        };
        request.inner.nonce = Some(0);
        request.inner.chain_id = Some(4217);
        request.inner.gas = Some(100_000);
        request.inner.max_fee_per_gas = Some(10);
        request.inner.max_priority_fee_per_gas = Some(1);
        request.nonce_key = Some(TEMPO_EXPIRING_NONCE_KEY);
        request.valid_before = NonZeroU64::new(100);
        let tx = TempoTxEnvelope::AA(
            request.build_aa().unwrap().into_signed(tempo_primitives::TempoSignature::default()),
        );
        let unsigned_call = std::mem::replace(
            &mut sequences[0].transactions[0],
            TransactionWithMetadata::from_tx_request(TransactionMaybeSigned::Signed {
                tx,
                from: sender,
            }),
        );
        reject_expiring_call_before_create(&sequences, true, |_, _| true).unwrap();
        assert!(reject_expiring_call_before_create(&sequences, false, |_, _| true).is_err());
        sequences[0].transactions[0] = unsigned_call;
        sequences[2].chain = 4219;
        reject_expiring_call_before_create(&sequences, false, |_, _| true).unwrap();
        sequences[2].chain = 4217;
        sequences[2].transactions[0] = transaction(Address::with_last_byte(3), None);
        reject_expiring_call_before_create(&sequences, false, |_, _| true).unwrap();
        sequences[2].transactions[0] =
            transaction(sender, Some(TxKind::Call(Address::with_last_byte(2))));
        reject_expiring_call_before_create(&sequences, false, |_, _| true).unwrap();

        let mut ethereum = ScriptSequence::<Ethereum> {
            chain: 1,
            transactions: [script_tx(sender), script_tx(sender)].into(),
            ..Default::default()
        };
        ethereum.transactions[0]
            .tx_mut()
            .as_unsigned_mut()
            .unwrap()
            .set_to(Address::with_last_byte(2));
        reject_expiring_call_before_create(&[ethereum], false, |_, _| true).unwrap();
    }

    #[test]
    fn fee_totals_do_not_overflow_u64() {
        let gwei = 1_000_000_000;
        let receipts = [(30_000_000, 1_000 * gwei), (30_000_000, 2_000 * gwei)];

        assert_eq!(
            fee_totals(receipts),
            (60_000_000, Some(1_500 * gwei), 90_000_000_000_000_000_000)
        );
    }

    #[tokio::test]
    async fn batch_receipt_watcher_rejects_foreign_or_incomplete_receipts() {
        let hash = B256::repeat_byte(0x42);
        let receipt = |field: &str, value: serde_json::Value| {
            let mut receipt = serde_json::json!({
                "type": "0x02", "status": "0x1", "cumulativeGasUsed": "0x5208", "logs": [],
                "transactionHash": hash, "logsBloom": format!("{:#x}", Bloom::ZERO),
                "transactionIndex": "0x0", "blockHash": B256::ZERO, "blockNumber": "0x10",
                "gasUsed": "0x5208", "effectiveGasPrice": "0x1",
                "from": Address::ZERO, "to": Address::ZERO, "contractAddress": null
            });
            receipt[field] = value;
            receipt
        };
        // Bad receipts fall through to the transaction lookup; valid ones to the block number.
        let wait = async |receipt: serde_json::Value, next: serde_json::Value| {
            let asserter = Asserter::new();
            let provider: RootProvider<Ethereum> =
                alloy_provider::ProviderBuilder::default().connect_mocked_client(asserter.clone());
            asserter.push_success(&receipt);
            asserter.push_success(&next);
            wait_for_batch_receipt(&provider, hash, 1).await.unwrap()
        };

        for (field, value) in [
            ("transactionHash", serde_json::json!(B256::repeat_byte(0x99))),
            ("blockHash", serde_json::Value::Null),
            ("transactionIndex", serde_json::Value::Null),
            ("blockNumber", serde_json::Value::Null),
        ] {
            let result = wait(receipt(field, value), serde_json::Value::Null).await;
            assert!(result.is_none(), "accepted receipt with bad {field}");
        }
        let accepted =
            wait(receipt("status", serde_json::json!("0x1")), serde_json::json!("0x10")).await;
        let accepted = accepted.unwrap();
        assert_eq!(accepted.transaction_hash(), hash);
    }

    fn script_tx(from: Address) -> TransactionWithMetadata<Ethereum> {
        TransactionWithMetadata::from_tx_request(TransactionMaybeSigned::new(TransactionRequest {
            from: Some(from),
            ..Default::default()
        }))
    }

    fn planned_tx(payload: &[u8]) -> TransactionWithMetadata<Ethereum> {
        let envelope = TxEnvelope::decode_2718_exact(payload).unwrap();
        let from = envelope.recover_signer().unwrap();
        let mut request: TransactionRequest = envelope.into();
        request.from = Some(from);
        TransactionWithMetadata::from_tx_request(TransactionMaybeSigned::new(request))
    }

    fn receipt() -> TransactionReceipt {
        TransactionReceipt {
            inner: ReceiptEnvelope::Legacy(ReceiptWithBloom {
                receipt: Receipt {
                    status: Eip658Value::success(),
                    cumulative_gas_used: 0,
                    logs: vec![],
                },
                logs_bloom: Bloom::ZERO,
            }),
            transaction_hash: Default::default(),
            transaction_index: None,
            block_hash: None,
            block_number: None,
            gas_used: 0,
            effective_gas_price: 0,
            blob_gas_used: None,
            blob_gas_price: None,
            from: Address::ZERO,
            to: None,
            contract_address: None,
        }
    }

    #[tokio::test]
    async fn expiring_create_checks_planned_nonce_including_durable_payloads() {
        let request = TempoTransactionRequest {
            inner: TransactionRequest {
                from: Some(Address::with_last_byte(1)),
                to: Some(TxKind::Create),
                nonce: Some(7),
                chain_id: Some(4217),
                gas: Some(100_000),
                max_fee_per_gas: Some(10),
                max_priority_fee_per_gas: Some(1),
                ..Default::default()
            },
            nonce_key: Some(TEMPO_EXPIRING_NONCE_KEY),
            valid_before: NonZeroU64::new(100),
            ..Default::default()
        };
        let planned = TransactionWithMetadata::from_tx_request(TransactionMaybeSigned::<
            TempoNetwork,
        >::new(request.clone()));
        let mut request = request;
        // The discriminator differs from the planned protocol nonce.
        request.inner.nonce = Some(0);
        let envelope = TempoTxEnvelope::AA(
            request
                .clone()
                .build_aa()
                .unwrap()
                .into_signed(tempo_primitives::TempoSignature::default()),
        );
        let kinds = [
            SendTransactionKind::Unlocked(request.clone()),
            SendTransactionKind::Signed(envelope.clone()),
            SendTransactionKind::PreparedRaw(
                Bytes::from(envelope.encoded_2718()),
                envelope.trie_hash(),
            ),
        ];
        let sender = request.inner.from.unwrap();
        let mut signed_plan =
            TransactionWithMetadata::from_tx_request(TransactionMaybeSigned::Signed {
                tx: envelope,
                from: sender,
            });
        signed_plan.contract_address = Some(sender.create(7));
        for kind in kinds {
            for planned in [&planned, &signed_plan] {
                for actual in [6, 7, 8] {
                    let asserter = Asserter::new();
                    let provider = alloy_provider::ProviderBuilder::<_, _, TempoNetwork>::default()
                        .connect_mocked_client(asserter.clone());
                    asserter.push_success(&format!("{actual:#x}"));
                    let result = kind.validate_expiring_create_nonce(&provider, planned).await;
                    if actual == 7 {
                        result.unwrap();
                    } else {
                        let expected = format!(
                            "CREATE address changed unexpectedly while sending transactions. Expected {} got {} from provider nonce.",
                            sender.create(7),
                            sender.create(actual)
                        );
                        assert_eq!(result.unwrap_err().to_string(), expected);
                    }
                }
            }
        }
        // Expiring CALLs have no protocol nonce to synchronize.
        request.inner.to = Some(TxKind::Call(Address::with_last_byte(2)));
        let provider = alloy_provider::ProviderBuilder::<_, _, TempoNetwork>::default()
            .connect_mocked_client(Asserter::new());
        SendTransactionKind::Unlocked(request.clone())
            .validate_expiring_create_nonce(
                &provider,
                &TransactionWithMetadata::from_tx_request(TransactionMaybeSigned::new(request)),
            )
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn preparation_preserves_signed_payload_without_rpc() {
        let envelope = TxEnvelope::decode_2718_exact(SIGNED_TX).unwrap();
        let hash = envelope.trie_hash();
        let provider = alloy_provider::ProviderBuilder::new()
            .disable_recommended_fillers()
            .connect_mocked_client(Asserter::new());
        for input in [
            SendTransactionKind::<Ethereum>::Signed(envelope),
            SendTransactionKind::PreparedRaw(Bytes::from_static(SIGNED_TX), hash),
        ] {
            let prepared = input
                .prepare_for_durable_send(
                    &provider,
                    true,
                    false,
                    true,
                    130,
                    None,
                    None,
                    &mut StoredFeeTokens::default(),
                )
                .await
                .unwrap();
            let PreparedTransaction::Raw(payload, prepared_hash) = prepared else {
                panic!("signed transactions must become fixed raw submissions");
            };
            assert_eq!(payload.as_ref(), SIGNED_TX);
            assert_eq!(prepared_hash, hash);
        }
    }

    #[tokio::test]
    async fn estimate_gas_multiplies_large_estimates_without_overflow() {
        for (estimate, multiplier, expected) in
            [(u64::MAX / 2, 130, Some(11_990_383_647_911_208_549)), (u64::MAX, 200, None)]
        {
            let asserter = Asserter::new();
            let provider: RootProvider<Ethereum> =
                alloy_provider::ProviderBuilder::default().connect_mocked_client(asserter.clone());
            asserter.push_success(&alloy_primitives::U64::from(estimate));
            let mut tx = alloy_rpc_types::TransactionRequest::default();

            let result =
                estimate_gas(&mut tx, &provider, multiplier, None, false, false, None).await;

            assert_eq!(result.is_ok(), expected.is_some());
            assert_eq!(tx.gas, expected);
        }
    }

    // A sponsored estimate on a chain without a known schedule gets its gas cap only from the
    // hardfork the fee payer marker reads.
    #[tokio::test]
    async fn sponsored_estimate_gas_caps_margin_with_the_marker_hardfork() {
        let asserter = Asserter::new();
        asserter.push_success(&serde_json::json!({ "active": "T14", "schedule": [] }));
        asserter.push_success(&alloy_primitives::U64::from(24_461_632));
        let provider = alloy_provider::ProviderBuilder::<_, _, TempoNetwork>::default()
            .connect_mocked_client(asserter.clone());
        let mut tx = TempoTransactionRequest::default();
        tx.inner.chain_id = Some(31337);

        estimate_gas(&mut tx, &provider, 130, None, false, true, None).await.unwrap();

        assert_eq!(tx.inner.gas, Some(30_000_000));
        assert!(asserter.read_q().is_empty());
    }
}
