//! Tempo configurable account senders whose owners approve on separate machines.
//!
//! When the local owner keys of a configurable account sender do not reach its threshold,
//! `--broadcast` first simulates the remaining operations in order up to the account's last
//! transaction and fixes the gas limit of each of the account's transactions. It then sends the
//! operations before the account's first transaction, approves the account's remaining
//! transactions with the local owners and saves them as [`AwaitingOwners`] in the sequence
//! instead of sending them. The other owners sign the printed digests elsewhere. `--resume` adds
//! the approvals of the local owner keys it is given and those given with
//! `--tempo.owner-signature` and, once every saved transaction reaches the threshold, the
//! broadcast sends them in order with `0x05` signatures built from the approvals.

use crate::{
    broadcast::{
        SendTransactionKind, convert_tempo_aa_create, estimate_gas, remaining_operation_indices,
    },
    sequence::ScriptSequenceKind,
};
use alloy_consensus::{BlockHeader, SignableTransaction};
use alloy_eips::{
    BlockNumberOrTag,
    eip2718::{Decodable2718, Encodable2718},
};
use alloy_network::{BlockResponse, Network, NetworkTransactionBuilder, TransactionBuilder};
use alloy_primitives::{Address, B256, Bytes, TxHash, map::HashMap};
use alloy_provider::{Provider, RootProvider};
use alloy_rpc_types::simulate::{SimBlock, SimCallResult, SimulatePayload, SimulatedBlock};
use alloy_signer::Signature;
use eyre::{Context, ContextCompat, Result, bail};
use forge_script_sequence::{AwaitingOwners, ScriptSequence};
use foundry_cheatcodes::Wallets;
use foundry_cli::{opts::TempoOpts, utils::apply_gas_estimate_multiplier};
use foundry_common::{
    FoundryTransactionBuilder,
    provider::ProviderBuilder,
    shell,
    tempo::{
        configurable_account::{
            ConfigurableAccountOwnerKey, combine_approvals, decode_unsigned_tx, has_config,
            parse_owner_signature, prepare_request, select_owners, stored_owner_keys,
            updates_config,
        },
        resolve_and_set_fee_token,
    },
};
use foundry_config::Config;
use foundry_evm::hardforks::FoundryHardfork;
use foundry_wallets::wallet_multi::MultiWallet;
use itertools::Itertools;
use serde_json::Value;
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};
use tempo_alloy::{TempoNetwork, rpc::ConfigurableAccountSimulationSpec};
use tempo_primitives::{
    TempoTxEnvelope,
    transaction::{
        ConfigurableAccountConfig, PrimitiveSignature, TempoSignature, TempoTransaction,
        configurable_account_digest,
    },
};

/// The most blocks a node simulates in one `eth_simulateV1` request.
const MAX_SIMULATED_BLOCKS: usize = 256;

/// How to raise a node's limits on one `eth_simulateV1` request.
const GAS_CAP_HINT: &str = "the node may cap the gas of a whole simulation request, such as \
     reth's --rpc.gascap (50,000,000 by default), or its number of simulated blocks; raise them \
     or use an RPC without these limits";

/// A configurable account sender whose local owner keys do not form a quorum that Tempo accepts,
/// so that the other owners approve its transactions elsewhere.
#[derive(Clone, Debug)]
pub struct OfflineOwners {
    pub(crate) account: Address,
    pub(crate) config: ConfigurableAccountConfig,
    /// The largest quorum, which gas estimation models: the owners that will approve are not
    /// known yet.
    pub(crate) quorum: ConfigurableAccountSimulationSpec,
    /// The local owner keys, which approve when the transactions are saved.
    pub(crate) keys: Vec<ConfigurableAccountOwnerKey>,
}

impl OfflineOwners {
    /// Makes `tx` a Tempo transaction from the account.
    fn prepare_request<N: Network>(&self, tx: &mut N::TransactionRequest)
    where
        N::TransactionRequest: FoundryTransactionBuilder<N>,
    {
        prepare_request::<N>(tx, self.account, self.quorum.clone());
    }
}

/// Tells whether a saved transaction's approvals do not reach its threshold yet.
pub(crate) fn awaits_approvals<N: Network>(sequence: &ScriptSequenceKind<N>) -> bool
where
    N::TxEnvelope: for<'de> serde::Deserialize<'de> + serde::Serialize,
{
    // An entry that does not decode fails when it is sent.
    sequence.sequences().iter().flat_map(|deployment| &deployment.awaiting_owners).any(|entry| {
        decode_entry(entry).is_ok_and(|(_, config, _, approvals)| {
            select_owners(&config, |owner| approvals.contains_key(owner)).is_err()
        })
    })
}

/// Returns the payload of operation `index` of `deployment` signed with its owners' approvals,
/// and its hash, when it was saved for its owners. The signature is rebuilt from the saved
/// approvals, as [`combine_approvals`] selects them the same way every time.
pub(crate) fn approved_payload<N: Network>(
    deployment: &ScriptSequence<N>,
    index: usize,
) -> Result<Option<(Bytes, TxHash)>> {
    let Some(entry) = deployment.awaiting_owners.iter().find(|entry| entry.index == index) else {
        return Ok(None);
    };
    let (tx, config, _, approvals) = decode_entry(entry)?;
    let signature = combine_approvals(
        entry.account,
        &config,
        tx.signature_hash(),
        approvals.into_values().collect(),
    )?;
    let payload = Bytes::from(
        TempoTxEnvelope::AA(tx.into_signed(TempoSignature::ConfigurableAccount(signature)))
            .encoded_2718(),
    );
    let hash = N::TxEnvelope::decode_2718_exact(&payload)
        .wrap_err("invalid transaction signed with owner approvals")?
        .trie_hash();
    Ok(Some((payload, hash)))
}

/// A transaction of a configurable account with offline owners whose gas limit is fixed, to be
/// saved for its owners once the operations before it are sent.
pub(crate) struct Awaiting<'a, N: Network> {
    request: N::TransactionRequest,
    index: usize,
    owners: &'a OfflineOwners,
}

/// Fixes the gas limits of the transactions of configurable accounts with offline owners, before
/// anything is sent.
///
/// `transactions` are the remaining operations of sequence `sequence_index`, in order. They are
/// simulated in order up to the last one with offline owners, in one block or else one per block,
/// so that each gas limit succeeds after the operations before it, which are not sent yet. Fails
/// when one of them fails, when they fit neither in one block nor in as many blocks as a node
/// simulates, when one would change its account's configuration before another transaction of
/// the account, or when an account already sent the nonce planned for its first transaction.
pub(crate) async fn prepare<'a, N: Network>(
    sequence: &ScriptSequenceKind<N>,
    sequence_index: usize,
    provider: &RootProvider<N>,
    transactions: &[(SendTransactionKind<'a, N>, bool, usize)],
    gas_estimate_multiplier: u64,
    hardfork: Option<FoundryHardfork>,
) -> Result<Vec<Awaiting<'a, N>>>
where
    N::TxEnvelope: for<'de> serde::Deserialize<'de> + serde::Serialize,
    N::TransactionRequest: FoundryTransactionBuilder<N> + serde::Serialize,
{
    let offline = |kind: &SendTransactionKind<'a, N>| match kind {
        SendTransactionKind::OfflineOwners(_, owners) => Some(*owners),
        _ => None,
    };
    let Some(last) = transactions.iter().rposition(|(kind, ..)| offline(kind).is_some()) else {
        return Ok(Vec::new());
    };
    let transactions = &transactions[..=last];

    let mut requests = Vec::with_capacity(transactions.len());
    let mut accounts = BTreeSet::new();
    for (position, (kind, is_fixed_gas_limit, index)) in transactions.iter().enumerate() {
        let planned = &sequence.sequences()[sequence_index].transactions[*index];
        let mut request = match kind {
            SendTransactionKind::OfflineOwners(tx, owners) => {
                let mut tx = tx.clone();
                owners.prepare_request::<N>(&mut tx);
                // The account's transactions sent before its first one here have lower nonces, so
                // a next nonce above the planned one means the account spent it elsewhere.
                // `export` checks that it is equal once they are sent.
                if accounts.insert(owners.account) {
                    let nonce = tx.nonce().context("transaction is missing its planned nonce")?;
                    let next = provider.get_transaction_count(owners.account).await?;
                    if nonce < next {
                        bail!(
                            "transaction {index} of {} was planned with nonce {nonce}, but the \
                             account already sent nonce {nonce}, as its next nonce is {next}; \
                             broadcast the script anew with --start-fresh",
                            owners.account
                        );
                    }
                }
                // The owners approve with the account's current configuration, which this
                // transaction would change for the ones after it.
                if updates_config(tx.to(), tx.input())
                    && transactions[position + 1..].iter().any(|(kind, ..)| {
                        offline(kind).is_some_and(|other| other.account == owners.account)
                    })
                {
                    bail!(
                        "transaction {index} changes the configuration of {}, whose owners \
                         approve on other machines, before its other transactions: their \
                         approvals would be void once it is sent, so it must be the account's \
                         last transaction in the script",
                        owners.account
                    );
                }
                tx
            }
            SendTransactionKind::ConfigurableAccount(tx, account) => {
                let mut tx = tx.clone();
                account.prepare_request::<N>(&mut tx);
                tx
            }
            SendTransactionKind::Raw(tx, _)
            | SendTransactionKind::Unlocked(tx)
            | SendTransactionKind::Browser(tx, _)
            | SendTransactionKind::AccessKey(tx, _) => tx.clone(),
            SendTransactionKind::Signed(tx) => tx.clone().into(),
            SendTransactionKind::PreparedRaw(payload, _) => {
                N::TxEnvelope::decode_2718_exact(payload)?.into()
            }
        };
        if let Some(from) = planned.tx().from() {
            request.set_from(from);
        }
        let from = request.from();
        resolve_and_set_fee_token(Some(provider), &mut request, from).await?;
        convert_tempo_aa_create::<N>(&mut request);
        if !is_fixed_gas_limit {
            request.reset_gas_limit();
        }
        requests.push(request);
    }
    // The gas limits that the owners approve, which are fixed here.
    let adjusted = transactions
        .iter()
        .map(|(kind, is_fixed_gas_limit, _)| offline(kind).is_some() && !is_fixed_gas_limit)
        .collect::<Vec<_>>();

    // Every simulation runs on the same block, so that the limits fixed stay valid.
    let latest = provider
        .get_block_by_number(BlockNumberOrTag::Latest)
        .await?
        .context("the latest block is missing")?;
    let (block, block_gas_limit) = (latest.header().number(), latest.header().gas_limit());
    for (position, request) in requests.iter().enumerate() {
        if offline(&transactions[position].0).is_some()
            && let Some(valid_before) = request.valid_before()
            && latest.header().timestamp() >= valid_before.get()
        {
            bail!(
                "transaction {} would be saved for owners to approve with the deadline \
                 {valid_before}, which has passed",
                transactions[position].2
            );
        }
    }
    // All of them run in one block, as they fit in one on a node with a large block gas limit.
    // When they do not, each runs in a block of its own, as a node simulates at most
    // `MAX_SIMULATED_BLOCKS` blocks.
    let mut per_call = false;
    let calls = match simulate(provider, &requests, block, false).await {
        Ok(calls) if calls.iter().all(|call| call.status) => Ok(calls),
        _ if requests.len() > 1 && requests.len() <= MAX_SIMULATED_BLOCKS => {
            per_call = true;
            simulate(provider, &requests, block, true).await
        }
        Err(error) if requests.len() > MAX_SIMULATED_BLOCKS => Err(error.wrap_err(format!(
            "the {} transactions do not fit in one simulated block, and a node simulates at \
             most {MAX_SIMULATED_BLOCKS} blocks; split the script so that at most \
             {MAX_SIMULATED_BLOCKS} operations run up to the last transaction of a configurable \
             account with offline owners",
            requests.len()
        ))),
        single => single,
    };
    let calls = match calls {
        Ok(calls) => calls,
        // A single transaction does not depend on unsent ones, so it can be estimated without
        // `eth_simulateV1`.
        Err(_) if requests.len() == 1 => {
            if adjusted[0] {
                estimate_gas(
                    &mut requests[0],
                    provider,
                    gas_estimate_multiplier,
                    hardfork,
                    false,
                    None,
                )
                .await?;
            }
            return Ok(awaiting(transactions, requests));
        }
        Err(error) => bail!(
            "cannot simulate the transactions in order to fix the gas limits of the ones \
             awaiting owner approvals, so no more transactions are sent: {error}"
        ),
    };
    // The first call that fails, as an error.
    let fails = |calls: &[SimCallResult]| {
        calls.iter().position(|call| !call.status).map(|position| {
            let message = calls[position].error.as_ref().map_or("reverted", |e| e.message.as_str());
            // A node can lower the gas limits to its cap for the whole request.
            let hint = if message.to_lowercase().contains("out of gas") {
                format!("; {GAS_CAP_HINT}")
            } else {
                String::new()
            };
            let error = eyre::eyre!(
                "transaction {} fails when simulated after the transactions before it, so no \
                 more transactions are sent or saved for owners to approve: {message}{hint}",
                transactions[position].2
            );
            (position, error)
        })
    };
    if let Some((_, error)) = fails(&calls) {
        return Err(error);
    }

    // Gas used is not the gas a call needs to start with, as calls keep back 1/64 of their gas,
    // so the limits are checked together, and the first one that fails is raised to the least
    // that succeeds until they all do.
    // The gas a call can be given: in one block, what the calls before it leave of it, up to the
    // node's per-transaction cap, which the chain ID does not reveal on a local node.
    let tx_gas_limit_cap = match hardfork {
        Some(FoundryHardfork::Tempo(hardfork)) => hardfork.tx_gas_limit_cap().unwrap_or(u64::MAX),
        _ => u64::MAX,
    };
    let room = |calls: &[SimCallResult], position: usize| {
        let used =
            if per_call { 0 } else { calls[..position].iter().map(|call| call.gas_used).sum() };
        block_gas_limit.saturating_sub(used).min(tx_gas_limit_cap)
    };
    for (position, call) in calls.iter().enumerate() {
        if adjusted[position] {
            let used = call.max_used_gas.unwrap_or_default().max(call.gas_used);
            let gas_limit = apply_gas_estimate_multiplier(
                used,
                Some(gas_estimate_multiplier),
                requests[position].chain_id(),
                hardfork,
            )?;
            requests[position].set_gas_limit(gas_limit.min(room(&calls, position)));
        }
    }
    // Each fixed limit succeeds after the ones before it, so the first failure moves forward.
    let mut fixed = None;
    loop {
        let calls = simulate(provider, &requests, block, per_call).await?;
        let Some((position, error)) = fails(&calls) else { break };
        let index = transactions[position].2;
        if !adjusted[position] || fixed.is_some_and(|fixed| position <= fixed) {
            return Err(error);
        }
        let gas_limit = least_gas_limit(
            provider,
            &mut requests[..=position],
            block,
            per_call,
            room(&calls, position),
            gas_estimate_multiplier,
            hardfork,
        )
        .await
        .wrap_err_with(|| format!("cannot fix the gas limit of transaction {index}"))?;
        requests[position].set_gas_limit(gas_limit);
        fixed = Some(position);
    }
    Ok(awaiting(transactions, requests))
}

/// The transactions with offline owners among `transactions`, with their prepared requests.
fn awaiting<'a, N: Network>(
    transactions: &[(SendTransactionKind<'a, N>, bool, usize)],
    requests: Vec<N::TransactionRequest>,
) -> Vec<Awaiting<'a, N>> {
    transactions
        .iter()
        .zip(requests)
        .filter_map(|((kind, _, index), request)| match kind {
            SendTransactionKind::OfflineOwners(_, owners) => {
                Some(Awaiting { request, index: *index, owners })
            }
            _ => None,
        })
        .collect()
}

/// Saves the transactions of configurable accounts with offline owners that [`prepare`] fixed,
/// approved by their local owners, for the other owners to approve instead of sending them.
/// Other operations are left for `--resume`.
pub(crate) async fn export<N: Network>(
    sequence: &mut ScriptSequenceKind<N>,
    sequence_index: usize,
    provider: &RootProvider<N>,
    awaiting: Vec<Awaiting<'_, N>>,
) -> Result<()>
where
    N::TxEnvelope: for<'de> serde::Deserialize<'de> + serde::Serialize,
    N::TransactionRequest: FoundryTransactionBuilder<N>,
    N::UnsignedTx: SignableTransaction<Signature>,
{
    let mut next_nonces = HashMap::<Address, u64>::default();
    let mut saved = Vec::with_capacity(awaiting.len());
    for Awaiting { request, index, owners } in awaiting {
        let account = owners.account;
        // The operations before it are sent by now.
        let nonce = request.nonce().context("transaction is missing its planned nonce")?;
        let expected = match next_nonces.get(&account) {
            Some(nonce) => *nonce,
            None => provider.get_transaction_count(account).await?,
        };
        if nonce != expected {
            bail!(
                "transaction {index} of {account} was planned with nonce {nonce}, but the \
                 account's next nonce is {expected}"
            );
        }
        next_nonces.insert(account, nonce + 1);

        let unsigned = request.build_unsigned().map_err(|error| eyre::eyre!("{}", error.error))?;
        let unsigned_tx = unsigned.encoded_for_signing();
        let digest =
            configurable_account_digest(unsigned.signature_hash(), account, owners.config.version);
        // A `0x05` signature only signs Tempo (`0x76`) transactions.
        decode_unsigned_tx(&unsigned_tx)?;
        let mut approvals = Vec::with_capacity(owners.keys.len());
        for key in &owners.keys {
            let approval = key.sign(&digest).await.wrap_err_with(|| {
                format!("owner {} failed to approve transaction {index}", key.address())
            })?;
            approvals.push(approval.to_bytes());
        }
        saved.push(AwaitingOwners {
            index,
            account,
            config: (&owners.config).into(),
            unsigned_tx: unsigned_tx.into(),
            digest,
            approvals,
        });
    }

    sequence.sequences_mut()[sequence_index].awaiting_owners.extend(saved);
    sequence.save(true, false)?;
    report(sequence)
}

/// Simulates `requests` in order on top of `block`, so that each runs on the state the ones
/// before it leave: all in one block, or each in a block of its own when `per_call` is set.
async fn simulate<N: Network>(
    provider: &RootProvider<N>,
    requests: &[N::TransactionRequest],
    block: u64,
    per_call: bool,
) -> Result<Vec<SimCallResult>>
where
    N::TransactionRequest: FoundryTransactionBuilder<N> + serde::Serialize,
{
    let block_state_calls = if per_call {
        requests
            .iter()
            .map(|request| SimBlock { calls: vec![request.clone()], ..Default::default() })
            .collect()
    } else {
        vec![SimBlock { calls: requests.to_vec(), ..Default::default() }]
    };
    let payload = SimulatePayload { block_state_calls, ..Default::default() };
    let calls = provider
        .raw_request::<_, Vec<SimulatedBlock<Value>>>(
            "eth_simulateV1".into(),
            (payload, BlockNumberOrTag::Number(block)),
        )
        .await
        .map_err(|error| match error.as_error_resp() {
            Some(response) if response.code == -38026 => eyre::eyre!(
                "eth_simulateV1 failed with -38026 ({}): the transactions use more gas or \
                 blocks than the RPC allows in one request; {GAS_CAP_HINT}",
                response.message
            ),
            _ => error.into(),
        })?
        .into_iter()
        .flat_map(|block| block.calls)
        .collect::<Vec<_>>();
    if calls.len() != requests.len() {
        bail!("eth_simulateV1 returned an unexpected number of results");
    }
    Ok(calls)
}

/// Returns the least gas limit with which the last of `requests` succeeds after the ones before
/// it, found as `eth_estimateGas` does and raised by `multiplier` percent, up to `cap` and the
/// transaction gas cap of the chain or of `hardfork`. The last request fails with its current gas
/// limit.
async fn least_gas_limit<N: Network>(
    provider: &RootProvider<N>,
    requests: &mut [N::TransactionRequest],
    block: u64,
    per_call: bool,
    cap: u64,
    multiplier: u64,
    hardfork: Option<FoundryHardfork>,
) -> Result<u64>
where
    N::TransactionRequest: FoundryTransactionBuilder<N> + serde::Serialize,
{
    let succeeds = async |requests: &mut [N::TransactionRequest], gas: u64| -> Result<bool> {
        requests.last_mut().expect("a request").set_gas_limit(gas);
        Ok(simulate(provider, requests, block, per_call).await?.last().expect("a result").status)
    };
    let mut low = requests.last().and_then(|request| request.gas_limit()).unwrap_or_default();
    if low >= cap || !succeeds(requests, cap).await? {
        bail!(
            "it fails after the transactions before it even with gas limit {cap}, the most gas \
             it can have in the block; \
             {GAS_CAP_HINT}"
        );
    }
    let mut high = cap;
    // Within 1% of the least gas limit, as `eth_estimateGas` does.
    while high - low > (low / 100).max(1) {
        let middle = low + (high - low) / 2;
        if succeeds(requests, middle).await? {
            high = middle;
        } else {
            low = middle;
        }
    }
    let chain_id = requests.last().and_then(|request| request.chain_id());
    Ok(apply_gas_estimate_multiplier(high, Some(multiplier), chain_id, hardfork)?
        .max(high)
        .min(cap))
}

/// Adds the owner approvals in `signatures`, then those of the local owner keys among `wallets`
/// and `tempo`'s owners where they are still needed, to the transactions awaiting their owners,
/// and checks that every one of them that was not sent yet reaches its threshold and can still be
/// sent. The broadcast then sends them in order, signed with the approvals, recording each as a
/// submission attempt only then.
///
/// The valid approvals are saved first, so that they can be collected over several runs, and the
/// same signatures can be given again. Fails before anything is sent when a signature approves
/// none of the transactions, when one of them lacks approvals, or when the account spent a planned
/// nonce. When the account's configuration changed, a deadline passed, or the base fee rose above
/// the fee the owners approved, the unsent transactions of that sequence are dropped, so that the
/// broadcast saves them again for the owners to approve with new digests.
pub(crate) async fn assemble<N: Network>(
    sequence: &mut ScriptSequenceKind<N>,
    signatures: &[String],
    wallets: &Wallets,
    tempo: &TempoOpts,
    config: &Config,
) -> Result<()>
where
    N::TxEnvelope: for<'de> serde::Deserialize<'de> + serde::Serialize,
{
    if sequence.sequences().iter().all(|deployment| deployment.awaiting_owners.is_empty()) {
        if !signatures.is_empty() {
            bail!("--tempo.owner-signature is given, but no transaction awaits owner approvals");
        }
        return Ok(());
    }
    let signatures = signatures
        .iter()
        .enumerate()
        .map(|(position, value)| {
            parse_owner_signature(value)
                .wrap_err_with(|| format!("invalid --tempo.owner-signature {}", position + 1))
        })
        .collect::<Result<Vec<_>>>()?;

    let mut used = vec![false; signatures.len()];
    for deployment in sequence.sequences_mut() {
        for entry in &mut deployment.awaiting_owners {
            let (_, owners_config, digest, mut approvals) = decode_entry(entry)?;
            for (signature, used) in signatures.iter().zip(&mut used) {
                if let Ok(owner) = signature.recover_signer(&digest)
                    && owners_config.owner_weight(owner).is_some()
                {
                    approvals.insert(owner, signature.clone());
                    *used = true;
                }
            }
            entry.approvals = approvals.values().map(PrimitiveSignature::to_bytes).collect();
        }
    }
    sequence.save(true, false)?;
    if let Some(position) = used.iter().position(|used| !used) {
        bail!(
            "--tempo.owner-signature {} is not an owner's approval of any transaction awaiting \
             owner approvals: it must sign one of their digests with an owner key\n{}",
            position + 1,
            describe(sequence)?
        );
    }
    // Local owner keys are opened only for transactions that the signatures leave short of their
    // threshold, so that a resume that the signatures complete does not need them.
    if awaits_approvals(sequence) {
        approve_with_local_owners(sequence, wallets, tempo).await?;
        sequence.save(true, false)?;
    }

    // Every transaction left to send is checked, as its account may have sent others since. One
    // with a recorded submission attempt is recovered like any other sent transaction.
    for sequence_index in 0..sequence.sequences().len() {
        let remaining = remaining_operation_indices(sequence, sequence_index);
        let unsent = sequence.sequences()[sequence_index]
            .awaiting_owners
            .iter()
            .map(|entry| entry.index)
            .filter(|&index| {
                remaining.contains(&index)
                    && sequence.signed_payload(sequence_index, index).is_none()
            })
            .collect::<BTreeSet<_>>();
        if unsent.is_empty() {
            continue;
        }
        let provider = ProviderBuilder::<TempoNetwork>::from_config_with_url(
            config,
            sequence.rpc_url(sequence_index),
        )?
        .build()?;
        let entries = || {
            sequence.sequences()[sequence_index]
                .awaiting_owners
                .iter()
                .filter(|entry| unsent.contains(&entry.index))
        };
        // The next nonce of each account, or `None` when its configuration changed. The unsent
        // transactions of an account share one configuration, as one export saved them together
        // and a void drops all of them, so it is read once per account.
        let mut next_nonces = HashMap::<_, _>::default();
        for entry in entries() {
            if next_nonces.contains_key(&entry.account) {
                continue;
            }
            let (_, owners_config, ..) = decode_entry(entry)?;
            let next_nonce = if has_config(&provider, entry.account, &owners_config).await? {
                Some(provider.get_transaction_count(entry.account).await?)
            } else {
                None
            };
            next_nonces.insert(entry.account, next_nonce);
        }
        // Read after the accounts, so that a deadline that passes meanwhile is not missed.
        let latest = provider
            .get_block_by_number(BlockNumberOrTag::Latest)
            .await?
            .context("the latest block is missing")?;
        for entry in entries() {
            if let Some(reason) = void_reason(entry, next_nonces[&entry.account], latest.header())?
            {
                sh_warn!(
                    "{reason} after transaction {} was saved for the owners of {}, so their \
                     approvals are void; the unsent transactions are saved again for the owners \
                     to approve, with new digests, when --resume is given the local owner keys \
                     and Tempo options of the original --broadcast",
                    entry.index,
                    entry.account
                )?;
                sequence.sequences_mut()[sequence_index]
                    .awaiting_owners
                    .retain(|entry| !unsent.contains(&entry.index));
                sequence.save(true, false)?;
                break;
            }
        }
    }

    if awaits_approvals(sequence) {
        bail!(
            "transactions await more owner approvals, so nothing was sent\n{}",
            describe(sequence)?
        );
    }
    Ok(())
}

/// Approves the saved transactions that do not reach their threshold yet with the local keys of
/// their owners: the wallets, `--tempo.owner` and the Tempo Accounts store, as the broadcast that
/// saved them did. An owner who resumes with their own key thus approves without signing the
/// digests separately.
async fn approve_with_local_owners<N: Network>(
    sequence: &mut ScriptSequenceKind<N>,
    wallets: &Wallets,
    tempo: &TempoOpts,
) -> Result<()>
where
    N::TxEnvelope: for<'de> serde::Deserialize<'de> + serde::Serialize,
{
    // The wallets' signers are taken out to approve, and put back for the broadcast.
    let signers = std::mem::take(&mut wallets.inner.lock().multi_wallet)
        .into_signers()?
        .into_values()
        .map(Arc::new)
        .collect::<Vec<_>>();
    let keys = signers
        .iter()
        .cloned()
        .map(ConfigurableAccountOwnerKey::Wallet)
        .chain(tempo.configurable.owner_keys().await?)
        .collect::<Vec<_>>();
    for deployment in sequence.sequences_mut() {
        let chain = deployment.chain;
        for entry in &mut deployment.awaiting_owners {
            let (_, config, digest, mut approvals) = decode_entry(entry)?;
            for key in keys.iter().cloned().chain(stored_owner_keys(chain, &config)) {
                let owner = key.address();
                if select_owners(&config, |owner| approvals.contains_key(owner)).is_ok() {
                    break;
                }
                if config.owner_weight(owner).is_none() || approvals.contains_key(&owner) {
                    continue;
                }
                let approval = key.sign(&digest).await.wrap_err_with(|| {
                    format!("owner {owner} failed to approve transaction {}", entry.index)
                })?;
                approvals.insert(owner, approval);
            }
            entry.approvals = approvals.values().map(PrimitiveSignature::to_bytes).collect();
        }
    }
    drop(keys);
    wallets.inner.lock().multi_wallet = MultiWallet::new(
        Vec::new(),
        signers
            .into_iter()
            .map(|signer| Arc::into_inner(signer).expect("the owner keys are dropped"))
            .collect(),
    );
    Ok(())
}

/// Tells why a saved transaction can no longer be sent with its owners' approvals: its
/// account's configuration or nonce, its deadline or the base fee changed on chain.
/// `next_nonce` is the account's next nonce, or `None` when its configuration changed, and
/// `latest` the latest block, read after them.
///
/// The account's planned nonces cannot change, so a spent nonce fails here.
fn void_reason(
    entry: &AwaitingOwners,
    next_nonce: Option<u64>,
    latest: &impl BlockHeader,
) -> Result<Option<String>> {
    let (tx, ..) = decode_entry(entry)?;
    let account = entry.account;
    let Some(next_nonce) = next_nonce else {
        return Ok(Some(format!("the configuration of {account} changed")));
    };
    if next_nonce > tx.nonce {
        bail!(
            "{account} sent nonce {} after transaction {} was saved for its owners, so their \
             approvals are void, and the remaining transactions cannot be sent with the nonces \
             the script planned; broadcast the script anew with --start-fresh",
            tx.nonce,
            entry.index
        );
    }
    if let Some(valid_before) = tx.valid_before
        && latest.timestamp() >= valid_before.get()
    {
        return Ok(Some(format!("its deadline {valid_before} passed")));
    }
    if let Some(base_fee) = latest.base_fee_per_gas()
        && u128::from(base_fee) > tx.max_fee_per_gas
    {
        return Ok(Some(format!(
            "the base fee rose to {base_fee}, above its max fee per gas {}",
            tx.max_fee_per_gas
        )));
    }
    Ok(None)
}

/// Decodes a saved transaction, its configuration and the owners' approvals, and checks its
/// digest.
fn decode_entry(
    entry: &AwaitingOwners,
) -> Result<(
    TempoTransaction,
    ConfigurableAccountConfig,
    B256,
    BTreeMap<Address, PrimitiveSignature>,
)> {
    let tx = decode_unsigned_tx(&entry.unsigned_tx)?;
    let config = ConfigurableAccountConfig::try_from(entry.config.clone())?;
    let digest = configurable_account_digest(tx.signature_hash(), entry.account, config.version);
    if digest != entry.digest {
        bail!("the saved digest of transaction {} does not match its transaction", entry.index);
    }
    let mut approvals = BTreeMap::new();
    for approval in &entry.approvals {
        let approval = PrimitiveSignature::from_bytes(approval)
            .map_err(|error| eyre::eyre!("invalid saved approval: {error}"))?;
        let owner = approval.recover_signer(&digest).map_err(|_| {
            eyre::eyre!("a saved approval of transaction {} is invalid", entry.index)
        })?;
        approvals.insert(owner, approval);
    }
    Ok((tx, config, digest, approvals))
}

/// Prints the transactions awaiting owner approvals and how to approve and send them.
fn report<N: Network>(sequence: &ScriptSequenceKind<N>) -> Result<()>
where
    N::TxEnvelope: for<'de> serde::Deserialize<'de> + serde::Serialize,
{
    if shell::is_json() {
        let transactions = sequence
            .sequences()
            .iter()
            .flat_map(|deployment| {
                deployment.awaiting_owners.iter().map(
                    |entry| serde_json::json!({ "chain": deployment.chain, "transaction": entry }),
                )
            })
            .collect::<Vec<_>>();
        sh_println!(
            "{}",
            serde_json::json!({ "status": "awaiting_owner_approvals", "transactions": transactions })
        )?;
        return Ok(());
    }
    sh_println!("\n{}", describe(sequence)?)?;
    Ok(())
}

/// Describes the transactions awaiting owner approvals: for each, its digest and the owners that
/// approved it, then how the other owners sign and how to send the transactions.
fn describe<N: Network>(sequence: &ScriptSequenceKind<N>) -> Result<String>
where
    N::TxEnvelope: for<'de> serde::Deserialize<'de> + serde::Serialize,
{
    let mut lines = vec!["==========================".to_string()];
    // For each account, its configuration and the owners missing from any of its transactions.
    let mut accounts = BTreeMap::<Address, (ConfigurableAccountConfig, Vec<Address>)>::new();
    for (sequence_index, deployment) in sequence.sequences().iter().enumerate() {
        let remaining = remaining_operation_indices(sequence, sequence_index);
        for entry in
            deployment.awaiting_owners.iter().filter(|entry| remaining.contains(&entry.index))
        {
            let (tx, config, digest, approvals) = decode_entry(entry)?;
            let approved = approvals.into_keys().collect::<Vec<_>>();
            if !accounts.contains_key(&entry.account) {
                lines.push(format!(
                "\nTransactions of the Tempo configurable account {} on chain {} await approvals \
                 from its owners, with threshold {}:",
                entry.account, deployment.chain, config.threshold
            ));
            }
            let (_, missing) =
                accounts.entry(entry.account).or_insert_with(|| (config.clone(), Vec::new()));
            missing.extend(
                config
                    .owners
                    .iter()
                    .map(|owner| owner.owner)
                    .filter(|owner| !approved.contains(owner)),
            );
            let weight = approved
                .iter()
                .unique()
                .filter_map(|owner| config.owner_weight(*owner))
                .map(u16::from)
                .sum::<u16>();
            let approved = if approved.is_empty() {
                "no approvals yet".to_string()
            } else {
                format!("approved by {}", approved.iter().join(", "))
            };
            lines.push(format!(
                "  transaction {} (nonce {}, gas limit {}): digest {digest}, {approved} (weight \
             {weight} of {})",
                entry.index, tx.nonce, tx.gas_limit, config.threshold
            ));
        }
    }
    for (account, (config, missing)) in accounts {
        let missing = missing
            .into_iter()
            .unique()
            .map(|owner| format!("{owner} (weight {})", config.owner_weight(owner).unwrap_or(0)))
            .join(", ");
        lines.push(format!(
            "\nOwners of {account} that have not approved every transaction: {missing}"
        ));
    }
    lines.push(
        "\nEach owner signs every digest without hashing it again, with `cast wallet sign \
         --no-hash <DIGEST>` and their wallet options (`--p256 --private-key <KEY>` for a raw \
         P-256 owner, `--key-type <TYPE> --private-key <KEY>` for a post-quantum owner), or with a passkey: a WebAuthn assertion whose challenge is the digest, \
         saved as JSON with the credential's public key. Then send \
         the transactions by running the same command with `--resume` instead of `--broadcast`, \
         adding `--tempo.owner-signature <SIGNATURE>` for each approval. An owner can also \
         resume with their own key, given with `--tempo.owner`, `--private-key` or a keystore, \
         which approves the transactions directly. Approvals are kept once given, so they can be \
         collected over several runs."
            .to_string(),
    );
    Ok(lines.join("\n"))
}
